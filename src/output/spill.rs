//! 落盘文件（spec 1.5"落盘"）：原始、未清洗的输出流（含补的换行和返回值）写进 `<临时根>\spill\` 下一个随机命名的
//! 新文件。单文件达到硬上限（默认 32 MiB）后停止写盘，之后的字节只计数、不落盘。写盘出错时同样停止写盘，不影响读管道。

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use crate::config;

#[derive(Debug)]
pub struct Spill {
    /// 写满硬上限、写盘出错或已收尾后为 None。
    file: Option<File>,
    path: PathBuf,
    written: u64,
    cap: u64,
    /// 有字节没写进去：区分触达硬上限（`cap_hit`）与写盘 I/O 失败（`write_failed`）。
    cap_hit: bool,
    write_failed: bool,
    /// 路径已经交出去（截断标记里）或文件已删除。否则析构时删掉文件（例如调用被取消），不留孤儿。
    settled: bool,
}

/// 关闭落盘文件后的状态汇总。
pub struct SpillClosed {
    pub path: String,
    pub extra: Option<String>,
    pub cap_hit: bool,
    pub write_failed: bool,
}

impl Spill {
    /// 在落盘目录下建一个随机命名的新文件（只创建新文件，不覆盖已有文件）。
    pub fn create() -> std::io::Result<Spill> {
        let dir = config::spill_dir();
        std::fs::create_dir_all(&dir)?;
        loop {
            let path = dir.join(format!("{}.txt", random_name()));
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(Spill {
                        file: Some(file),
                        path,
                        written: 0,
                        cap: config::spill_cap(),
                        cap_hit: false,
                        write_failed: false,
                        settled: false,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// 追加原始字节：超过硬上限的部分丢弃并记下截断。
    pub fn write(&mut self, bytes: &[u8]) {
        if self.write_failed {
            return;
        }
        let room = (self.cap - self.written).min(bytes.len() as u64) as usize;
        if room < bytes.len() {
            self.cap_hit = true;
        }
        let Some(f) = self.file.as_mut() else { return };
        if f.write_all(&bytes[..room]).is_err() {
            // 停止写盘，不影响读管道；标记里给出实际写入的字节数
            self.file = None;
            self.write_failed = true;
            return;
        }
        self.written += room as u64;
        if self.written >= self.cap {
            self.file = None;
        }
    }

    /// 关闭文件（刷出并释放句柄），返回截断标记里要用的路径、附注及截断/写失败状态。
    pub fn close(&mut self) -> SpillClosed {
        self.file.take();
        self.settled = true;
        let cut = self.cap_hit || self.write_failed;
        let extra =
            cut.then(|| format!("spill truncated at {} MiB，落盘文件 {} 字节", config::HARD_CAP >> 20, self.written));
        SpillClosed {
            path: self.path.to_string_lossy().into_owned(),
            extra,
            cap_hit: self.cap_hit,
            write_failed: self.write_failed,
        }
    }

    /// 清洗后放得下：先关句柄再删文件。
    pub fn discard(&mut self) {
        self.file.take();
        self.settled = true;
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for Spill {
    fn drop(&mut self) {
        if !self.settled {
            self.discard();
        }
    }
}

/// 128 位随机文件名。熵来自标准库 `RandomState` 的系统随机种子，不另加依赖。
fn random_name() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    (0..2u8)
        .map(|i| {
            let mut h = std::hash::RandomState::new().build_hasher();
            h.write_u8(i);
            h.write_u64(seq);
            h.write_u128(nanos);
            h.write_u32(std::process::id());
            format!("{:016x}", h.finish())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_names_are_distinct_hex() {
        let a = random_name();
        let b = random_name();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
