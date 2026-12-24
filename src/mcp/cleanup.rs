//! 启动清理（spec 1.5"清理"）：按同一阈值（默认 24 小时）删除
//! - 落盘目录和临时脚本目录下过期的直接文件；
//! - 结果目录 `runs\` 下过期的子目录（监管进程崩溃时留下的；按子目录自身的修改时间判断，整个删除）；
//! - 暂存目录 `stash\` 下没有所有者且过期的会话目录。
//!
//! 不跟随链接；目录不存在或任何出错都静默跳过，绝不写 stdout。

use std::fs::{Metadata, OpenOptions};
use std::io::ErrorKind;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::SystemTime;

use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT};

use crate::{config, supervisor};

pub fn remove_stale_files() {
    let Some(cutoff) = SystemTime::now().checked_sub(config::cleanup_age()) else { return };
    let stale = |m: &std::fs::Metadata| m.modified().is_ok_and(|t| t < cutoff);
    let dirs = [(config::spill_dir(), false), (config::script_dir(), false), (config::runs_dir(), true)];
    for (dir, subdirs) in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            // DirEntry::metadata 不跟随链接
            let Ok(m) = e.metadata() else { continue };
            if !stale(&m) {
                continue;
            }
            if subdirs && m.is_dir() {
                // remove_dir_all 不跟随目录里的链接
                let _ = std::fs::remove_dir_all(e.path());
            } else if !subdirs && m.is_file() {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    remove_stale_stash_sessions(cutoff);
}

/// 删除崩溃的 MCP 进程留下的暂存会话：`.owner.lock` 没人持有，且会话目录和其下各 cwd 目录都早于 `cutoff`。
/// 查不清楚的一律保留；全程不跟随重解析点。
fn remove_stale_stash_sessions(cutoff: SystemTime) {
    let root = config::stash_dir();
    if plain_dir(&root).is_none() {
        return;
    }
    for e in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        let session = e.path();
        let Some(own) = plain_dir(&session) else { continue };
        if has_owner(&session) {
            continue;
        }
        let stale = |m: &Metadata| m.modified().is_ok_and(|t| t < cutoff);
        // 不用 DirEntry 自带的时间：父目录索引里子目录的修改时间可能没更新
        let old_child = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| !m.is_dir() || stale(&m));
        // 遍历句柄在这一句结束时关闭，不妨碍下面删目录
        let all_old = std::fs::read_dir(&session)
            .is_ok_and(|mut children| children.all(|c| c.is_ok_and(|c| old_child(&c.path()))));
        if stale(&own) && all_old {
            let _ = std::fs::remove_dir_all(&session);
        }
    }
}

/// 不是重解析点的目录才返回元数据。
fn plain_dir(path: &Path) -> Option<Metadata> {
    let m = std::fs::symlink_metadata(path).ok()?;
    (m.is_dir() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0).then_some(m)
}

/// 会话是否还有所有者。所有者独占打开 `.owner.lock` 直到退出；除了文件不存在，打不开就当作有。
/// 它是符号链接时只打开链接本身，不看目标。探测句柄在返回前关闭，否则接下来删不掉这个目录。
fn has_owner(session: &Path) -> bool {
    let mut options = OpenOptions::new();
    options.read(true).share_mode(0).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    match options.open(session.join(supervisor::OWNER_LOCK)) {
        Ok(_) => false,
        Err(e) => e.kind() != ErrorKind::NotFound,
    }
}
