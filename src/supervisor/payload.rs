//! 任务负载与结果文件。字段含义与 runtime/src/payload.cjs、runtime/src/result.cjs 一一对应。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::Task;
use crate::config;
use crate::output::{ErrorSubcode, HelperStats, StashStats};

/// 元数据文件读取上限（1 MiB），防止异常或损坏文件导致无界内存读取。
const META_MAX_BYTES: u64 = 1024 * 1024;
/// `RunDir::create` 排他创建撞名时的最大重试次数。
const RUN_DIR_CREATE_RETRIES: usize = 16;

pub(super) fn random_hex_suffix(pid: u32, seq: u64, attempt: usize) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(pid);
    hasher.write_u64(seq);
    hasher.write_usize(attempt);
    hasher.write_u128(nanos);
    format!("{:016x}", hasher.finish())
}

/// 一次执行的结果目录（元数据文件与返回值文件），析构时删除。
pub struct RunDir {
    dir: PathBuf,
}

impl RunDir {
    pub fn create() -> std::io::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = config::runs_dir();
        std::fs::create_dir_all(&root)?;
        let pid = std::process::id();
        let mut last_err = None;
        for attempt in 0..RUN_DIR_CREATE_RETRIES {
            let n = SEQ.fetch_add(1, Ordering::SeqCst);
            let suffix = random_hex_suffix(pid, n, attempt);
            let dir = root.join(format!("{pid}-{n}-{suffix}"));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(RunDir { dir }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::AlreadyExists, "run dir collision")))
    }

    pub fn meta_path(&self) -> PathBuf {
        self.dir.join("meta.json")
    }

    pub fn return_path(&self) -> PathBuf {
        self.dir.join("return.txt")
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 按任务生成负载。`run` 工具的 argv 由引导脚本以与 `run()` 相同的逻辑直启，输出直通 Node 的 stdout；
/// `scriptDir`、`helperConcurrency` 与 `stash*` 只在 code 任务里出现。
/// `stash_dir` 为 None（没有会话或初始化失败）时下发 null，脚本真正调用 `store()`/`load()` 才报错。
pub fn payload(task: &Task, run: &RunDir, node_options: Option<&str>, stash_dir: Option<&Path>) -> Vec<u8> {
    let mut v = json!({
        "metaPath": path_str(&run.meta_path()),
        "returnPath": path_str(&run.return_path()),
        "nodeOptions": node_options,
    });
    match task {
        Task::Code(code) => {
            v["kind"] = json!("code");
            v["code"] = json!(code);
            v["scriptDir"] = json!(path_str(&config::script_dir()));
            v["helperConcurrency"] = json!(config::helper_concurrency());
            // 路径不是合法 Unicode 时同样按不可用处理，不下发有损的路径
            v["stashDir"] = json!(stash_dir.and_then(Path::to_str));
            v["stashKeyCap"] = json!(config::stash_key_cap());
            v["stashDirCap"] = json!(config::stash_dir_cap());
            v["stashMaxKeys"] = json!(config::stash_max_keys());
        }
        Task::Argv(argv) => {
            v["kind"] = json!("argv");
            v["argv"] = json!(argv);
        }
    }
    serde_json::to_vec(&v).expect("payload json")
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// 元数据文件的内容。
pub struct Meta {
    pub status: String,
    pub runtime_version: String,
    pub has_return: bool,
    pub message: Option<String>,
    /// 错误在用户程序里的行号；与用户代码无关时为 None。
    pub line: Option<u64>,
    /// 程序显式调用 `process.exit()` 时的退出码，或 `run` 工具里命令的退出码；其余情况为 None。
    pub exit_code: Option<i64>,
    /// 返回值在 Node 侧被截断过（`returnTruncated`）。
    pub return_truncated: bool,
    /// 发生过单条命令超时（`unclean`）：即使正常完成也终止整个 Job。
    pub unclean: bool,
    /// 运行时上报的受控错误码（仅 `status == "error"` 时写出；旧版缺失时为 None）。
    pub error_code: Option<String>,
    /// `user_runtime_error` 的细分子码；白名单外的值为 None，是否采用由 `finish` 按主码决定。
    pub error_subcode: Option<ErrorSubcode>,
    /// `run_code` 模式子命令辅助统计（旧版缺失或损坏时静默降级为 None）。
    pub stats: Option<HelperStats>,
    /// 会话暂存成功次数（没用过、旧版缺失或损坏时为 None）。
    pub stash: Option<StashStats>,
}

/// 读取元数据文件的细分失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaError {
    Missing { os_error: Option<u32> },
    ReadFailed { os_error: Option<u32> },
    Corrupt,
}

/// 读取返回值文件的细分失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnReadError {
    Missing { os_error: Option<u32> },
    ReadFailed { os_error: Option<u32> },
}

fn raw_os(e: &std::io::Error) -> Option<u32> {
    e.raw_os_error().map(|c| c as u32)
}

fn parse_helper_stats(v: &Value) -> Option<HelperStats> {
    let obj = v.as_object()?;
    let get = |camel: &str, snake: &str| obj.get(camel).or_else(|| obj.get(snake));
    let get_u64 = |camel: &str, snake: &str| get(camel, snake).and_then(Value::as_u64);
    // 缺失是旧运行时；存在但不是非负整数时整个统计对象视为损坏
    let optional = |camel: &str, snake: &str| match get(camel, snake) {
        None => Some(None),
        Some(n) => n.as_u64().map(Some),
    };
    Some(HelperStats {
        run: get_u64("run", "run")?,
        pwsh: get_u64("pwsh", "pwsh")?,
        bash: get_u64("bash", "bash")?,
        non_zero: get_u64("nonZero", "non_zero")?,
        spawn_error: get_u64("spawnError", "spawn_error")?,
        timed_out: get_u64("timedOut", "timed_out")?,
        truncated: get_u64("truncated", "truncated")?,
        helper_bytes: get_u64("helperBytes", "helper_bytes")?,
        queued: optional("queued", "queued")?,
        peak_concurrency: optional("peakConcurrency", "peak_concurrency")?,
    })
}

/// 非对象、缺字段、非法值或 `hits > reads` 视为损坏；全零等同没有。
fn parse_stash_stats(v: &Value) -> Option<StashStats> {
    let obj = v.as_object()?;
    let get = |k: &str| obj.get(k).and_then(Value::as_u64);
    let s = StashStats { writes: get("writes")?, reads: get("reads")?, hits: get("hits")?, deletes: get("deletes")? };
    (s.hits <= s.reads && s != StashStats::default()).then_some(s)
}

fn parse_error_subcode(s: &str) -> Option<ErrorSubcode> {
    match s {
        "module_not_found" => Some(ErrorSubcode::ModuleNotFound),
        "fs_error" => Some(ErrorSubcode::FsError),
        "assertion_error" => Some(ErrorSubcode::AssertionError),
        "child_process_error" => Some(ErrorSubcode::ChildProcessError),
        "syntax_error" => Some(ErrorSubcode::SyntaxError),
        "type_error" => Some(ErrorSubcode::TypeError),
        "reference_error" => Some(ErrorSubcode::ReferenceError),
        "range_error" => Some(ErrorSubcode::RangeError),
        "thrown_error" => Some(ErrorSubcode::ThrownError),
        "other" => Some(ErrorSubcode::Other),
        _ => None,
    }
}

/// 读取元数据：细分缺失、读 I/O 失败与损坏（超限、非法 JSON 或缺少字符串 `status`）。
pub fn read_meta(run: &RunDir) -> Result<Meta, MetaError> {
    let file = std::fs::File::open(run.meta_path()).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MetaError::Missing { os_error: raw_os(&e) }
        } else {
            MetaError::ReadFailed { os_error: raw_os(&e) }
        }
    })?;
    let mut bytes = Vec::new();
    file.take(META_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| MetaError::ReadFailed { os_error: raw_os(&e) })?;
    if bytes.len() as u64 > META_MAX_BYTES {
        return Err(MetaError::Corrupt);
    }
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| MetaError::Corrupt)?;
    let obj = v.as_object().ok_or(MetaError::Corrupt)?;
    let status = obj.get("status").and_then(Value::as_str).ok_or(MetaError::Corrupt)?.to_string();
    Ok(Meta {
        status,
        runtime_version: obj.get("runtimeVersion").and_then(Value::as_str).unwrap_or("").to_string(),
        has_return: obj.get("hasReturn").and_then(Value::as_bool).unwrap_or(false),
        message: obj.get("message").and_then(Value::as_str).map(str::to_string),
        line: obj.get("line").and_then(Value::as_u64),
        exit_code: obj.get("exitCode").and_then(Value::as_i64),
        return_truncated: obj.get("returnTruncated") == Some(&Value::Bool(true)),
        unclean: obj.get("unclean") == Some(&Value::Bool(true)),
        error_code: obj.get("errorCode").and_then(Value::as_str).map(str::to_string),
        error_subcode: obj.get("errorSubcode").and_then(Value::as_str).and_then(parse_error_subcode),
        stats: obj.get("stats").and_then(parse_helper_stats),
        stash: obj.get("stash").and_then(parse_stash_stats),
    })
}

/// 读返回值文件，最多读 32 MiB（spec 1.2，与 Node 侧的截断上限一致）。Node 侧截断过（`node_truncated`，来自元数据）
/// 或文件超过上限时置截断标志；读取时的截断落在 UTF-8 字符边界上。细分文件缺失与读 I/O 失败。
pub fn read_return(run: &RunDir, node_truncated: bool) -> Result<crate::output::ReturnValue, ReturnReadError> {
    use std::io::Read;
    let cap = config::return_cap();
    let mut bytes = Vec::new();
    let file = std::fs::File::open(run.return_path()).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ReturnReadError::Missing { os_error: raw_os(&e) }
        } else {
            ReturnReadError::ReadFailed { os_error: raw_os(&e) }
        }
    })?;
    file.take(cap + 1).read_to_end(&mut bytes).map_err(|e| ReturnReadError::ReadFailed { os_error: raw_os(&e) })?;
    let mut truncated = node_truncated;
    if bytes.len() as u64 > cap {
        let mut end = cap as usize;
        while end > 0 && (bytes[end] & 0xC0) == 0x80 {
            end -= 1;
        }
        bytes.truncate(end);
        truncated = true;
    }
    Ok(crate::output::ReturnValue { bytes, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: Vec<u8>) -> Value {
        serde_json::from_slice(&bytes).unwrap()
    }

    /// 锁住负载 JSON 的字段与取值：与 runtime/src/payload.cjs 的约定一致，`scriptDir`、`helperConcurrency`、`stash*` 只在 code 时出现。
    #[test]
    fn payload_fields_match_runtime_contract() {
        // 不建真实目录；ManuallyDrop 让析构不去删这个路径
        let run = std::mem::ManuallyDrop::new(RunDir { dir: PathBuf::from(r"C:\agy-ptc-payload-test") });
        let meta = path_str(&run.meta_path());
        let ret = path_str(&run.return_path());
        let script = path_str(&config::script_dir());

        let stash = Path::new(r"C:\agy-ptc-payload-test\stash");
        for (dir, sent) in [(Some(stash), json!(r"C:\agy-ptc-payload-test\stash")), (None, Value::Null)] {
            let code = parse(payload(&Task::Code("return 1".into()), &run, Some("--x"), dir));
            assert_eq!(
                code,
                json!({ "kind": "code", "code": "return 1", "metaPath": meta, "returnPath": ret,
                        "nodeOptions": "--x", "scriptDir": script, "helperConcurrency": config::helper_concurrency(),
                        "stashDir": sent, "stashKeyCap": 33_554_432, "stashDirCap": 134_217_728, "stashMaxKeys": 64 })
            );
        }

        let argv = parse(payload(&Task::Argv(vec!["rg".into(), "-n".into()]), &run, None, Some(stash)));
        assert_eq!(
            argv,
            json!({ "kind": "argv", "argv": ["rg", "-n"], "metaPath": meta, "returnPath": ret, "nodeOptions": null })
        );
    }

    #[test]
    fn read_meta_rejects_oversized_file() {
        let dir = std::env::temp_dir().join(format!("agy-ptc-meta-cap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = RunDir { dir: dir.clone() };
        let oversized = vec![b' '; (META_MAX_BYTES + 1) as usize];
        std::fs::write(run.meta_path(), oversized).unwrap();
        assert!(matches!(read_meta(&run), Err(MetaError::Corrupt)));
    }

    #[test]
    fn run_dir_create_uses_unique_hex_suffix() {
        let a = RunDir::create().unwrap();
        let b = RunDir::create().unwrap();
        assert_ne!(a.dir, b.dir);
        assert!(a.dir.is_dir() && b.dir.is_dir());
        let name = a.dir.file_name().unwrap().to_string_lossy();
        let parts: Vec<&str> = name.split('-').collect();
        assert_eq!(parts.len(), 3, "unexpected run dir name: {name}");
        assert_eq!(parts[0], std::process::id().to_string());
        assert_eq!(parts[2].len(), 16);
        assert!(parts[2].bytes().all(|c| c.is_ascii_hexdigit()));
    }
}
