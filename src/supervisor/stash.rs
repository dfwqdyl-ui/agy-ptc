//! `store()`/`load()` 暂存目录的会话归属：一个 MCP 进程一个会话目录，其下按真实 cwd 分目录。
//!
//! 会话目录里的 `.owner.lock` 由本进程独占打开到退出：别的 MCP 进程启动清理时打不开它，就知道会话还活着
//! （见 `mcp::cleanup`）。`<cwd 哈希>` 目录和其中的文件由 Node 运行时建立（runtime/src/stash.cjs）。

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use super::payload::random_hex_suffix;
use crate::config;

/// 会话目录里表示"所有者还活着"的文件。
pub const OWNER_LOCK: &str = ".owner.lock";
const REMOVE_ATTEMPTS: u32 = 3;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(20);

struct Session {
    root: PathBuf,
    lock: Mutex<Option<File>>,
}

/// 本 MCP 进程的暂存会话；只由 `mcp::run()` 创建。会话目录到第一次执行 `run_code` 时才建立。
#[derive(Default)]
pub struct SessionStashOwner {
    /// 初始化只做一次；失败（None）后本会话不再提供暂存。
    session: OnceLock<Option<Session>>,
}

impl SessionStashOwner {
    /// `cwd` 对应的暂存目录（不创建）。cwd 的真实身份取不到，或会话目录建不起来时为 None。
    pub(super) fn dir_for(&self, cwd: &Path) -> Option<PathBuf> {
        let id = cwd_id(&std::fs::canonicalize(cwd).ok()?);
        let session = self.session.get_or_init(|| create_session().ok()).as_ref()?;
        Some(session.root.join(id))
    }

    /// 关闭 `.owner.lock` 并尽力删除本会话目录；没删掉的留给以后的启动清理。之后不会再建会话。
    pub fn close(&self) {
        let Some(session) = self.session.get_or_init(|| None) else { return };
        // 显式关句柄：进程里可能还有别的克隆没析构
        drop(session.lock.lock().unwrap_or_else(PoisonError::into_inner).take());
        for attempt in 1..=REMOVE_ATTEMPTS {
            if std::fs::remove_dir_all(&session.root).is_ok() {
                return;
            }
            if attempt < REMOVE_ATTEMPTS {
                std::thread::sleep(REMOVE_RETRY_DELAY);
            }
        }
    }
}

fn create_session() -> std::io::Result<Session> {
    let parent = config::stash_dir();
    std::fs::create_dir_all(&parent)?;
    let pid = std::process::id();
    let root = parent.join(format!("{pid}-{}", random_hex_suffix(pid, 0, 0)));
    std::fs::create_dir(&root)?;
    let lock = OpenOptions::new().write(true).create_new(true).share_mode(0).open(root.join(OWNER_LOCK));
    match lock {
        Ok(f) => Ok(Session { root, lock: Mutex::new(Some(f)) }),
        Err(e) => {
            let _ = std::fs::remove_dir(&root);
            Err(e)
        }
    }
}

/// 目录身份的哈希：SHA-256 的前 128 位，32 个小写十六进制字符。
fn cwd_id(canonical: &Path) -> String {
    // 按 UTF-16 码元取字节，不经有损转换
    let bytes: Vec<u8> = normalize(canonical).encode_wide().flat_map(u16::to_le_bytes).collect();
    sha256(&bytes)[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// `canonicalize` 的结果写成唯一形式：`\\?\d:\x` → `D:\x`，`\\?\UNC\Srv\Share\x` → `\\srv\share\x`，
/// 去掉非根的结尾 `\`。其余部分的大小写原样保留（内核已给出真实大小写，大小写敏感目录下不能合并）；
/// 其他前缀整个原样保留。
fn normalize(canonical: &Path) -> OsString {
    let mut rest = canonical.components();
    let mut out = match rest.next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::VerbatimDisk(d) => OsString::from(format!("{}:", d.to_ascii_uppercase() as char)),
            Prefix::VerbatimUNC(server, share) => {
                let mut s = OsString::from(r"\\");
                s.push(server.to_ascii_lowercase());
                s.push(r"\");
                s.push(share.to_ascii_lowercase());
                s
            }
            _ => return canonical.into(),
        },
        _ => return canonical.into(),
    };
    let rest = rest.as_path().as_os_str();
    out.push(if rest.is_empty() { r"\".as_ref() } else { rest });
    out
}

/// 标准 SHA-256（FIPS 180-4）。
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    msg.resize((msg.len() + 8).next_multiple_of(64) - 8, 0);
    msg.extend((data.len() as u64 * 8).to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (x, b) in w.iter_mut().zip(block.chunks_exact(4)) {
            *x = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let [a, b, c, d, e, f, g, hh] = v;
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let t1 = hh.wrapping_add(s1).wrapping_add((e & f) ^ (!e & g)).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            v = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
        }
        for (x, y) in h.iter_mut().zip(v) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0; 32];
    for (o, x) in out.chunks_exact_mut(4).zip(h) {
        o.copy_from_slice(&x.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vectors() {
        let hex = |d: &[u8]| sha256(d).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let cases: [(Vec<u8>, &str); 7] = [
            (b"".to_vec(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            (b"abc".to_vec(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            (vec![b'a'; 55], "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"),
            (vec![b'a'; 56], "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"),
            (vec![b'a'; 63], "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34"),
            (vec![b'a'; 64], "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"),
            (vec![b'a'; 1000], "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"),
        ];
        for (data, want) in cases {
            assert_eq!(hex(&data), want, "len {}", data.len());
        }
    }

    #[test]
    fn canonical_paths_normalize_to_one_identity() {
        let n = |p: &str| normalize(Path::new(p)).into_string().unwrap();
        for (canonical, want) in [
            (r"\\?\d:\Work\Repo", r"D:\Work\Repo"),
            (r"\\?\D:\Work\Repo\", r"D:\Work\Repo"),
            (r"\\?\D:\", r"D:\"),
            (r"\\?\d:\", r"D:\"),
            (r"\\?\UNC\FileSrv\Share\Repo", r"\\filesrv\share\Repo"),
            (r"\\?\UNC\filesrv\SHARE\Repo\", r"\\filesrv\share\Repo"),
            (r"\\?\UNC\Srv\Share\", r"\\srv\share\"),
            (r"\\?\UNC\Srv\Share", r"\\srv\share\"),
            // 其他前缀原样保留
            (r"\\?\Volume{ABC}\Repo", r"\\?\Volume{ABC}\Repo"),
        ] {
            assert_eq!(n(canonical), want, "{canonical}");
        }
        // 盘符和主机名以外的大小写有意义：大小写敏感目录下是两个目录
        assert_ne!(cwd_id(Path::new(r"\\?\D:\Repo")), cwd_id(Path::new(r"\\?\D:\repo")));
        // UTF-16LE 的 `D:\Repo` 的 SHA-256 前 128 位
        assert_eq!(cwd_id(Path::new(r"\\?\d:\Repo")), "fdf17444cf0e3550eea0c2418a9738a9");
    }

    /// 真实身份取不到时不回退到字面量路径，也不建会话目录。
    #[test]
    fn unresolvable_cwd_has_no_stash_dir() {
        let owner = SessionStashOwner::default();
        let missing = std::env::temp_dir().join(format!("agy-ptc-no-such-dir-{}", std::process::id()));
        assert_eq!(owner.dir_for(&missing), None);
        assert!(owner.session.get().is_none());
    }
}
