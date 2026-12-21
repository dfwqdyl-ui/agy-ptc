//! 定位 Node 可执行文件与运行时单文件。

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use super::job::JobGuard;
use super::process;
use crate::config;
use crate::output::{Fault, FaultKind, FaultStage};

/// 定位/探测失败的对外消息与结构化故障。
pub(crate) struct LocateError {
    pub(crate) message: String,
    pub(crate) fault: Fault,
}

impl LocateError {
    fn new(message: String, kind: FaultKind, stage: FaultStage, os_error: Option<u32>) -> Self {
        LocateError { message, fault: Fault::new(kind, stage).with_os_error(os_error) }
    }
}

/// 运行环境要求（spec 3）：Node 版本不低于 24。
const MIN_NODE_MAJOR: u64 = 24;
/// 查询 `node --version` 的等待上限。
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

fn install_hint() -> String {
    format!(
        "install Node.js {MIN_NODE_MAJOR} or later (https://nodejs.org/), or set {} to the full path of a node.exe of version {MIN_NODE_MAJOR}+",
        config::NODE
    )
}

/// Node：环境变量覆写，否则在 PATH 上找 `node.exe`（不经 Command，见 process.rs 顶部说明）；
/// 找到后确认版本不低于 24。出错时的消息带安装或配置指引。
/// 版本探测不阻塞 async 运行时；future 被丢弃（取消、截止时间到）时探测进程随 Job 守卫析构被终止。
pub(crate) async fn locate_node() -> Result<PathBuf, LocateError> {
    let node = find_node()?;
    check_version(&node).await?;
    Ok(node)
}

fn find_node_in_path(path: &OsStr) -> Option<PathBuf> {
    // 跳过空项与相对路径，避免 PATH 含 `;;` 或 `.` 时误命中 cwd 下的同名可执行文件
    std::env::split_paths(path)
        .filter(|d| !d.as_os_str().is_empty() && d.is_absolute())
        .map(|d| d.join("node.exe"))
        .find(|p| p.is_file())
}

fn find_node() -> Result<PathBuf, LocateError> {
    if let Some(p) = config::node_override() {
        return if p.is_file() {
            Ok(p)
        } else {
            Err(LocateError::new(
                format!("{} points to a missing file: {}; {}", config::NODE, p.display(), install_hint()),
                FaultKind::NodeNotFound,
                FaultStage::NodeProbe,
                None,
            ))
        };
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    find_node_in_path(&path).ok_or_else(|| {
        LocateError::new(
            format!("Node.js not found: node.exe is not on PATH; {}", install_hint()),
            FaultKind::NodeNotFound,
            FaultStage::NodeProbe,
            None,
        )
    })
}

/// 版本检查：同一个文件（路径、修改时间、大小都相同）通过一次后不再查询；没通过的每次都重查，
/// 用户升级或改配置后不用重启服务。
async fn check_version(node: &Path) -> Result<(), LocateError> {
    type Key = (PathBuf, Option<SystemTime>, u64);
    static PASSED: Mutex<Vec<Key>> = Mutex::new(Vec::new());
    let key: Key = {
        let m = std::fs::metadata(node).ok();
        (node.to_path_buf(), m.as_ref().and_then(|m| m.modified().ok()), m.map_or(0, |m| m.len()))
    };
    if PASSED.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
        return Ok(());
    }
    let printed = probe_version(node).await?;
    match parse_major(&printed) {
        Some(major) if major >= MIN_NODE_MAJOR => {
            PASSED.lock().unwrap_or_else(|e| e.into_inner()).push(key);
            Ok(())
        }
        Some(_) => Err(LocateError::new(
            format!(
                "Node.js {printed} at {} is too old: agy-ptc needs Node.js {MIN_NODE_MAJOR} or later; {}",
                node.display(),
                install_hint()
            ),
            FaultKind::NodeVersionTooOld,
            FaultStage::NodeProbe,
            None,
        )),
        None => Err(LocateError::new(
            format!(
                "cannot determine the Node.js version of {} (`--version` printed {printed:?}); \
                 agy-ptc needs Node.js {MIN_NODE_MAJOR} or later; {}",
                node.display(),
                install_hint()
            ),
            FaultKind::NodeVersionUnparseable,
            FaultStage::NodeProbe,
            None,
        )),
    }
}

/// `node --version` 的输出（去掉首尾空白）。在一个独立的 Job 里运行，超时就终止。
/// Job 守卫由本 future 持有，阻塞线程只读管道：future 被丢弃时守卫析构终止探测进程，读线程随即读到 EOF。
async fn probe_version(node: &Path) -> Result<String, LocateError> {
    let fail = |e: &dyn std::fmt::Display| {
        format!("cannot run {} to check its version: {e}; {}", node.display(), install_hint())
    };
    let job = JobGuard::new(None)
        .map_err(|e| LocateError::new(fail(&e), FaultKind::NodeProbeJobFailed, FaultStage::NodeProbe, raw_os(&e)))?;
    let env = process::node_env(&[]);
    let cwd = node.parent().filter(|d| d.is_dir()).map_or_else(std::env::temp_dir, Path::to_path_buf);
    let args: [&OsStr; 2] = [node.as_os_str(), OsStr::new("--version")];
    let child = process::spawn_in_job(node, &args, &cwd, Some(&env.block), &job).map_err(|e| {
        LocateError::new(fail(&e), FaultKind::NodeProbeSpawnFailed, FaultStage::NodeProbe, e.os_error())
    })?;
    let process::Spawned { process, stdout, .. } = child; // stdin、stderr 随即关闭
    let reader = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, (FaultKind, std::io::Error)> {
        let mut out = Vec::new();
        (&stdout).take(64 * 1024).read_to_end(&mut out).map_err(|e| (FaultKind::NodeProbeReadFailed, e))?;
        drop(stdout);
        process::wait_exit(&process).map_err(|e| (FaultKind::NodeProbeWaitFailed, e))?;
        Ok(out)
    });
    let out = match tokio::time::timeout(VERSION_PROBE_TIMEOUT, reader).await {
        Ok(Ok(Ok(out))) => out,
        Ok(Ok(Err((kind, e)))) => return Err(LocateError::new(fail(&e), kind, FaultStage::NodeProbe, raw_os(&e))),
        Ok(Err(e)) => {
            return Err(LocateError::new(fail(&e), FaultKind::NodeProbeWaitFailed, FaultStage::NodeProbe, None));
        }
        Err(_) => {
            job.terminate();
            return Err(LocateError::new(
                fail(&format_args!("`--version` did not finish within {}s", VERSION_PROBE_TIMEOUT.as_secs())),
                FaultKind::NodeProbeTimeout,
                FaultStage::NodeProbe,
                None,
            ));
        }
    };
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

fn raw_os(e: &std::io::Error) -> Option<u32> {
    e.raw_os_error().map(|c| c as u32)
}

/// `v24.21.0` → 24。
fn parse_major(v: &str) -> Option<u64> {
    let rest = v.strip_prefix('v')?;
    let major = rest.split('.').next()?;
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    major.parse().ok()
}

/// Node 进程的工作目录：请求里给了 cwd 就按字面量使用（必须是已存在的目录），否则用服务进程自己的 cwd。
pub(crate) fn working_dir(requested: Option<&Path>) -> Result<PathBuf, LocateError> {
    match requested {
        Some(p) if p.is_dir() => Ok(p.to_path_buf()),
        Some(p) => Err(LocateError::new(
            format!("cwd does not exist or is not a directory: {}", p.display()),
            FaultKind::CwdNotFound,
            FaultStage::CwdResolve,
            None,
        )),
        None => std::env::current_dir().map_err(|e| {
            LocateError::new(
                format!("cannot determine working directory: {e}"),
                FaultKind::ServerCwdFailed,
                FaultStage::CwdResolve,
                raw_os(&e),
            )
        }),
    }
}

/// 运行时：环境变量覆写（相对路径先按服务端进程当前工作目录固定为绝对路径），否则是 exe 同目录下的 `agy-ptc-runtime.cjs`。
pub(crate) fn locate_runtime() -> Result<PathBuf, LocateError> {
    let (p, from_override) = match config::runtime_override() {
        Some(p) if !p.is_absolute() => {
            let abs = std::path::absolute(&p).map_err(|e| {
                LocateError::new(
                    format!("cannot determine working directory: {e}"),
                    FaultKind::ServerCwdFailed,
                    FaultStage::RuntimeLocate,
                    raw_os(&e),
                )
            })?;
            (abs, true)
        }
        Some(p) => (p, true),
        None => {
            let exe = std::env::current_exe().map_err(|e| {
                LocateError::new(
                    format!("cannot locate agy-ptc.exe: {e}"),
                    FaultKind::CurrentExeFailed,
                    FaultStage::RuntimeLocate,
                    raw_os(&e),
                )
            })?;
            (exe.with_file_name(config::RUNTIME_FILE_NAME), false)
        }
    };
    if p.is_file() {
        Ok(p)
    } else {
        let kind = if from_override { FaultKind::RuntimeOverrideMissing } else { FaultKind::RuntimeMissingDefault };
        Err(LocateError::new(
            format!("runtime file missing: {} (reinstall the plugin, or set {})", p.display(), config::RUNTIME),
            kind,
            FaultStage::RuntimeLocate,
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::config::doc_facts::assert_contains;

    /// README 和安装说明里写的 Node 最低版本必须与 `MIN_NODE_MAJOR` 一致。
    #[test]
    fn docs_node_version_matches_constant() {
        for doc in ["README.md", "README.zh-CN.md", "plugin/INSTALL.md"] {
            assert_contains(
                doc,
                "supervisor::node::MIN_NODE_MAJOR (src/supervisor/node.rs)",
                &format!("Node.js {}", super::MIN_NODE_MAJOR),
            );
        }
    }

    #[test]
    fn find_node_skips_empty_and_relative_entries() {
        let base = std::env::temp_dir().join(format!("agy-ptc-node-path-test-{}", std::process::id()));
        let abs_dir = base.join("abs");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&abs_dir).unwrap();
        let abs_node = abs_dir.join("node.exe");
        std::fs::write(&abs_node, b"").unwrap();

        let only_bad = std::env::join_paths(["", ".", "relative/dir"]).unwrap();
        assert_eq!(super::find_node_in_path(&only_bad), None);

        let mixed = std::env::join_paths(["", ".", abs_dir.to_str().unwrap()]).unwrap();
        assert_eq!(super::find_node_in_path(&mixed), Some(abs_node));

        let _ = std::fs::remove_dir_all(&base);
    }
}
