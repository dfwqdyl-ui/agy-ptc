//! 启动清理（spec 1.5"清理"）：按同一阈值（默认 24 小时）删除
//! - 落盘目录和临时脚本目录下过期的直接文件；
//! - 结果目录 `runs\` 下过期的子目录（监管进程崩溃时留下的；按子目录自身的修改时间判断，整个删除）。
//!
//! 不跟随链接；目录不存在或任何出错都静默跳过，绝不写 stdout。

use std::time::SystemTime;

use crate::config;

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
}
