//! 主接缝黑盒测试的公共部分：以子进程启动真实的 `agy-ptc.exe mcp`，用最小 JSON-RPC 客户端驱动。
//!
//! 约定（后续 ticket 只追加，不改写已有函数的语义）：
//! - 每个用例自己启动一个服务端进程，`Client` 析构时强杀它。
//! - 默认给服务端设 `AGY_PTC_RUNTIME`（指向仓库里提交的运行时单文件）和
//!   `AGY_PTC_TEST_TEMP_DIR`（指向 cargo 的 target 临时目录，避免往系统临时目录写）。
//! - 协议契约专项覆盖两条握手路径：用 `for h in Handshake::ALL { ... }`；
//!   其余业务用例用 `for &h in Handshake::matrix() { ... }`（默认跑 `server/discover`，设 `AGY_PTC_TEST_ALL_HANDSHAKES=1` 展开双握手矩阵）。
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// 被测二进制。
pub fn exe_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_agy-ptc"))
}

/// 仓库根目录。
pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// 仓库里提交的运行时单文件（插件分发布局：与 exe 同目录）。
pub fn runtime_path() -> PathBuf {
    repo_root().join("plugin").join("bin").join("agy-ptc-runtime.cjs")
}

/// 将普通 ASCII 小写 Windows 盘符前缀（如 `e:\`、`e:/`）规范化为大写；
/// 保留后续中文、空格与 emoji 片段，不改写 UNC 与 `\\?\` 扩展前缀。
pub fn normalize_drive_letter(p: PathBuf) -> PathBuf {
    let mut s = p.to_string_lossy().into_owned();
    let b = s.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_lowercase() && b[1] == b':' && matches!(b[2], b'\\' | b'/') {
        s[..1].make_ascii_uppercase();
        return PathBuf::from(s);
    }
    p
}

/// 测试专用的临时根目录（在 target 下，E 盘），每次调用返回一个新的子目录。
pub fn test_temp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let d = normalize_drive_letter(PathBuf::from(env!("CARGO_TARGET_TMPDIR")))
        .join(format!("{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// 两条握手路径。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handshake {
    /// `server/discover` 成功后直接调用（2026-07-28 无状态协议，宿主实际走的路径）。
    Discover,
    /// `initialize`（2025-11-25）加 `notifications/initialized`。
    Initialize,
}

impl Handshake {
    pub const ALL: [Handshake; 2] = [Handshake::Discover, Handshake::Initialize];
    const DEFAULT: [Handshake; 1] = [Handshake::Discover];

    /// 默认返回宿主实际使用的 `Discover` 单路径；仅当 `AGY_PTC_TEST_ALL_HANDSHAKES=1` 时返回完整双握手矩阵。
    /// 协议契约专项测试（工具发现、基础调用、取消、在途断连、优雅关闭、跨调用会话、统计与子码守卫）直接遍历 `Handshake::ALL`。
    pub fn matrix() -> &'static [Handshake] {
        static USE_ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *USE_ALL.get_or_init(|| std::env::var("AGY_PTC_TEST_ALL_HANDSHAKES").ok().as_deref() == Some("1")) {
            &Self::ALL
        } else {
            &Self::DEFAULT
        }
    }
}

const PV: &str = "2026-07-28";

/// 测试临时根：与 `test_temp_dir` 一样建在 target 下，析构时整个删除（落盘文件等不在 target/tmp 里越积越多）。
pub struct TempRoot(pub PathBuf);

impl std::ops::Deref for TempRoot {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        // 刚退出的进程可能还没放开文件句柄：重试几次，删不掉就算了（不让用例因此失败）
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// 当前真实 UTC 年月（`YYYY-MM`）；测试里不引入日期库，按 Unix 天数换算公历。
pub fn current_utc_month() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}")
}

/// 新建一个析构时自动删除的测试临时根。持有它的变量要先于用到它的 `Client` 声明（后析构）。
pub fn temp_root(tag: &str) -> TempRoot {
    TempRoot(test_temp_dir(tag))
}

/// 所有会派生 `agy-ptc` 子进程的测试辅助共用的统计环境隔离：
/// 清除父进程继承的 `AGY_PTC_STATS*` 变量，并将 `LOCALAPPDATA` 重定向到独立夹具目录。
pub fn isolate_stats_env(cmd: &mut Command, local_app_data: &Path) {
    let _ = std::fs::create_dir_all(local_app_data);
    for var in [
        "AGY_PTC_STATS",
        "AGY_PTC_STATS_DIR",
        "AGY_PTC_STATS_CAPTURE_CONTEXT",
        "AGY_PTC_TEST_STATS_DIR",
        "AGY_PTC_TEST_STATS_NOW_FILE",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("LOCALAPPDATA", local_app_data);
}

pub struct Client {
    /// 服务端默认的临时根，析构时（服务端进程退出后）删除。
    _temp: TempRoot,
    child: Child,
    exited: bool,
    stdin: Option<ChildStdin>,
    rx: Receiver<Result<Value, String>>,
    pending: Vec<Value>,
    stateless: bool,
    next_id: i64,
}

/// 启动参数。
pub struct Spawn {
    pub exe: PathBuf,
    pub envs: Vec<(String, String)>,
    pub env_removes: Vec<String>,
    pub default_runtime: bool,
    /// 服务端进程的创建标志（例如 `DETACHED_PROCESS` 模拟没有控制台的 GUI 宿主）；默认 0。
    pub creation_flags: u32,
    /// 服务端进程的工作目录；`None` 时继承测试进程当前目录。
    pub current_dir: Option<PathBuf>,
}

impl Default for Spawn {
    fn default() -> Self {
        Spawn {
            exe: exe_path(),
            envs: vec![],
            env_removes: vec![],
            default_runtime: true,
            creation_flags: 0,
            current_dir: None,
        }
    }
}

impl Spawn {
    pub fn env(mut self, k: &str, v: impl Into<String>) -> Self {
        self.envs.push((k.to_string(), v.into()));
        self
    }

    pub fn env_remove(mut self, k: &str) -> Self {
        self.env_removes.push(k.to_string());
        self
    }

    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(dir.into());
        self
    }
}

impl Client {
    /// 以默认设置启动服务端（不握手）。
    pub fn spawn() -> Self {
        Self::spawn_with(Spawn::default())
    }

    pub fn spawn_with(s: Spawn) -> Self {
        let mut cmd = Command::new(&s.exe);
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, s.creation_flags);
        cmd.arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        if let Some(dir) = &s.current_dir {
            cmd.current_dir(dir);
        }
        let temp = temp_root("srv");
        isolate_stats_env(&mut cmd, &temp.join("localappdata"));
        cmd.env_remove("AGY_PTC_RUNTIME");
        if s.default_runtime {
            cmd.env("AGY_PTC_RUNTIME", runtime_path());
        }
        cmd.env("AGY_PTC_TEST_TEMP_DIR", &*temp);
        for (k, v) in &s.envs {
            cmd.env(k, v);
        }
        for k in &s.env_removes {
            cmd.env_remove(k);
        }
        let mut child = cmd.spawn().expect("spawn agy-ptc");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let msg = match line {
                    Err(e) => Err(format!("read stdout: {e}")),
                    // stdout 纯净度：每一行都必须是合法的 JSON-RPC 消息
                    Ok(line) => match serde_json::from_str::<Value>(&line) {
                        Ok(v) if v["jsonrpc"] == "2.0" => Ok(v),
                        Ok(_) => Err(format!("non JSON-RPC line on stdout: {line:?}")),
                        Err(e) => Err(format!("non-JSON line on stdout: {line:?} ({e})")),
                    },
                };
                let stop = msg.is_err();
                if tx.send(msg).is_err() || stop {
                    break;
                }
            }
        });
        Client {
            _temp: temp,
            child,
            exited: false,
            stdin: Some(stdin),
            rx,
            pending: vec![],
            stateless: false,
            next_id: 100,
        }
    }

    /// 启动并按指定路径握手。
    pub fn connect(h: Handshake) -> Self {
        Self::connect_with(h, Spawn::default())
    }

    pub fn connect_with(h: Handshake, s: Spawn) -> Self {
        let mut c = Self::spawn_with(s);
        let r = match h {
            Handshake::Discover => c.handshake_discover(),
            Handshake::Initialize => c.handshake_initialize(),
        };
        assert!(r.get("result").is_some(), "handshake {h:?} failed: {r}");
        c
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    fn meta() -> Value {
        json!({ "io.modelcontextprotocol/protocolVersion": PV, "io.modelcontextprotocol/clientCapabilities": {} })
    }

    pub fn send(&mut self, v: Value) {
        let s = serde_json::to_string(&v).unwrap();
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        stdin.write_all(s.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    /// 等待指定 id 的响应；超时返回 None。
    pub fn wait(&mut self, id: i64, timeout: Duration) -> Option<Value> {
        if let Some(i) = self.pending.iter().position(|m| m["id"] == id) {
            return Some(self.pending.remove(i));
        }
        let end = Instant::now() + timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Ok(m)) if m["id"] == id && (m.get("result").is_some() || m.get("error").is_some()) => {
                    return Some(m);
                }
                Ok(Ok(m)) => self.pending.push(m),
                Ok(Err(e)) => panic!("{e}"),
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => panic!("server stdout closed while waiting for id {id}"),
            }
        }
    }

    /// 关闭服务端 stdin，读完剩余的所有 stdout 行（每行都要是合法 JSON-RPC），并等待进程退出。
    pub fn shutdown(mut self, timeout: Duration) -> Vec<Value> {
        drop(self.stdin.take());
        let end = Instant::now() + timeout;
        let mut rest = std::mem::take(&mut self.pending);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Ok(m)) => rest.push(m),
                Ok(Err(e)) => panic!("{e}"),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("server did not close stdout within {timeout:?}"),
            }
        }
        rest
    }

    /// 路径 A：server/discover，之后每个请求都带 _meta。
    pub fn handshake_discover(&mut self) -> Value {
        self.stateless = true;
        let mut m = Self::meta();
        m["io.modelcontextprotocol/clientInfo"] = json!({ "name": "test", "version": "0" });
        self.send(json!({ "jsonrpc": "2.0", "id": 0, "method": "server/discover", "params": { "_meta": m } }));
        self.wait(0, Duration::from_secs(10)).expect("discover response")
    }

    /// 路径 B：initialize + notifications/initialized。
    pub fn handshake_initialize(&mut self) -> Value {
        self.stateless = false;
        self.send(json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "test", "version": "0" } } }));
        let r = self.wait(0, Duration::from_secs(10)).expect("initialize response");
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        r
    }

    fn params(&self, mut p: Value) -> Value {
        if self.stateless {
            p["_meta"] = Self::meta();
        }
        p
    }

    pub fn alloc_id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn send_call(&mut self, id: i64, tool: &str, args: Value) {
        let p = self.params(json!({ "name": tool, "arguments": args }));
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": p }));
    }

    pub fn call(&mut self, tool: &str, args: Value, timeout: Duration) -> Value {
        let id = self.alloc_id();
        self.send_call(id, tool, args);
        self.wait(id, timeout).expect("tools/call response")
    }

    /// 调用任意工具（60 秒超时），返回 (文本, isError)。
    pub fn call_text(&mut self, tool: &str, args: Value) -> (String, bool) {
        text_of(&self.call(tool, args, Duration::from_secs(60)))
    }

    /// 调用 `run_code`（高层简写默认注入仓库根目录作为绝对 `cwd`），返回 (文本, isError)。
    pub fn run_code(&mut self, code: &str) -> (String, bool) {
        let r = self.call(
            "run_code",
            json!({ "code": code, "cwd": repo_root().to_string_lossy() }),
            Duration::from_secs(60),
        );
        text_of(&r)
    }

    pub fn list(&mut self) -> Value {
        let id = self.alloc_id();
        let p = self.params(json!({}));
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list", "params": p }));
        self.wait(id, Duration::from_secs(10)).expect("tools/list response")
    }

    /// 关闭服务端 stdin，读完剩余的所有 stdout 行（每行都要是合法 JSON-RPC），并在剩余 deadline 内等待进程自然退出；
    /// 仅超时才回退强杀，避免 Drop::kill 抢杀服务端退出排空线程。返回 `(剩余消息, 是否自然退出)`。
    pub fn shutdown_graceful(mut self, timeout: Duration) -> (Vec<Value>, bool) {
        drop(self.stdin.take());
        let end = Instant::now() + timeout;
        let mut rest = std::mem::take(&mut self.pending);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(Ok(m)) => rest.push(m),
                Ok(Err(e)) => panic!("{e}"),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    self.kill();
                    panic!("server did not close stdout within {timeout:?}");
                }
            }
        }
        let mut natural = false;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    self.exited = true;
                    natural = true;
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= end {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        if !natural {
            self.kill();
        }
        (rest, natural)
    }

    /// 强杀服务端进程（模拟监管进程崩溃）。
    pub fn kill(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.exited = true;
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `agy-ptc stats` CLI 黑盒测试输出。
#[derive(Debug)]
pub struct StatsOut {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// `agy-ptc stats` CLI 测试构造器：默认清除父进程 `AGY_PTC_STATS*` 并重定向 `LOCALAPPDATA` 到独立夹具目录。
pub struct StatsCmd {
    exe: PathBuf,
    args: Vec<String>,
    envs: Vec<(String, String)>,
    env_removes: Vec<String>,
}

impl Default for StatsCmd {
    fn default() -> Self {
        StatsCmd { exe: exe_path(), args: Vec::new(), envs: Vec::new(), env_removes: Vec::new() }
    }
}

impl StatsCmd {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn arg(mut self, a: impl Into<String>) -> Self {
        self.args.push(a.into());
        self
    }

    pub fn args<I, S>(mut self, it: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.args.extend(it.into_iter().map(|s| s.as_ref().to_string()));
        self
    }

    pub fn env(mut self, k: &str, v: impl Into<String>) -> Self {
        self.envs.push((k.to_string(), v.into()));
        self
    }

    pub fn env_remove(mut self, k: &str) -> Self {
        self.env_removes.push(k.to_string());
        self
    }

    pub fn stats_dir(self, dir: &Path) -> Self {
        self.env("AGY_PTC_TEST_STATS_DIR", dir.to_string_lossy())
    }

    pub fn run(self) -> StatsOut {
        let temp = temp_root("stats-cli");
        let mut cmd = Command::new(&self.exe);
        cmd.arg("stats").args(&self.args);
        isolate_stats_env(&mut cmd, &temp.join("localappdata"));
        for (k, v) in &self.envs {
            cmd.env(k, v);
        }
        for k in &self.env_removes {
            cmd.env_remove(k);
        }
        let o = cmd.output().expect("run agy-ptc stats");
        StatsOut {
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            code: o.status.code().unwrap_or(-1),
        }
    }
}

/// 取出 content[0].text 与 isError。
pub fn text_of(resp: &Value) -> (String, bool) {
    let r = &resp["result"];
    assert!(r.is_object(), "expected result, got {resp}");
    (r["content"][0]["text"].as_str().unwrap_or("").to_string(), r["isError"].as_bool().unwrap_or(false))
}

/// JS 字符串字面量（用于把路径等嵌进程序正文）。
pub fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}

pub fn path_js(p: &Path) -> String {
    js_str(&p.to_string_lossy())
}

/// 轮询等待条件成立。
pub fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub mod proc {
    //! 真实 OS 进程状态的检查。PID 一拿到就打开并持有句柄，避免 PID 复用误判。
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;

    use windows_sys::Win32::Foundation::{FILETIME, WAIT_TIMEOUT};
    use windows_sys::Win32::System::JobObjects::{IsProcessInJob, OpenJobObjectW};
    use windows_sys::Win32::System::SystemServices::JOB_OBJECT_QUERY;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        TerminateProcess, WaitForSingleObject,
    };

    /// 持有进程句柄；析构时如果进程还活着就强杀（用例失败时也不污染本机）。
    pub struct Tracked {
        pub pid: u32,
        h: OwnedHandle,
    }

    impl Tracked {
        pub fn open(pid: u32) -> Option<Tracked> {
            let h = unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid)
            };
            if h.is_null() { None } else { Some(Tracked { pid, h: unsafe { OwnedHandle::from_raw_handle(h) } }) }
        }

        /// 按 `*.pid` 文件打开进程句柄，仅当进程创建时间不晚于文件写入时间时返回 `Tracked`。
        /// 防止清理已退出进程的陈旧 `.pid` 文件时，误杀 Windows 复用同 PID 的并行测试进程。
        pub fn open_pid_file(path: &Path) -> Option<Tracked> {
            let pid: u32 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
            let written_at = std::fs::metadata(path).ok()?.last_write_time();
            let h = unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid)
            };
            if h.is_null() {
                return None;
            }
            let h = unsafe { OwnedHandle::from_raw_handle(h) };
            let mut creation = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let mut exit = creation;
            let mut kernel = creation;
            let mut user = creation;
            let ok = unsafe { GetProcessTimes(h.as_raw_handle(), &mut creation, &mut exit, &mut kernel, &mut user) };
            if ok == 0 {
                return None;
            }
            let created_at = (u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime);
            if created_at > written_at {
                return None;
            }
            Some(Tracked { pid, h })
        }

        pub fn alive(&self) -> bool {
            unsafe { WaitForSingleObject(self.h.as_raw_handle(), 0) == WAIT_TIMEOUT }
        }

        /// 是否属于指定名字的 Job（测试专用命名 Job，见 `AGY_PTC_TEST_JOB_NAME_PREFIX`）。
        pub fn in_named_job(&self, name: &str) -> bool {
            let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let job = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY, 0, w.as_ptr()) };
            assert!(!job.is_null(), "OpenJobObjectW({name}) failed: {}", std::io::Error::last_os_error());
            let job = unsafe { OwnedHandle::from_raw_handle(job) };
            let mut r = 0;
            let ok = unsafe { IsProcessInJob(self.h.as_raw_handle(), job.as_raw_handle(), &mut r) };
            assert!(ok != 0, "IsProcessInJob failed: {}", std::io::Error::last_os_error());
            r != 0
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            if self.alive() {
                unsafe { TerminateProcess(self.h.as_raw_handle(), 9) };
            }
        }
    }
}

impl Client {
    /// 发送 `notifications/cancelled`（两条握手路径都不带 `_meta`，与 rmcp 实测帧一致）。
    pub fn cancel(&mut self, id: i64) {
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id, "reason": "test" } }));
    }
}

#[allow(dead_code)]
pub mod mem {
    //! 进程内存检查（ticket 10：监管进程内存有界）。
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    /// 进程的峰值工作集（字节）。
    pub fn peak_working_set(pid: u32) -> usize {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            assert!(!h.is_null(), "OpenProcess({pid}) failed: {}", std::io::Error::last_os_error());
            let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            let ok = GetProcessMemoryInfo(h, &mut c, c.cb);
            CloseHandle(h);
            assert!(ok != 0, "GetProcessMemoryInfo failed: {}", std::io::Error::last_os_error());
            c.PeakWorkingSetSize
        }
    }
}

/// 在 PATH 上找可执行文件（例如 `node.exe`）。
pub fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

/// PATH 上的 `node.exe`（测试环境必须有）。
pub fn node_exe() -> PathBuf {
    on_path("node.exe").expect("node.exe on PATH")
}

/// 本机 PowerShell 7：PATH 上的 `pwsh.exe`，再找 `%ProgramFiles%\PowerShell\7\pwsh.exe`。
pub fn find_pwsh7() -> Option<PathBuf> {
    on_path("pwsh.exe")
        .or_else(|| std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join(r"PowerShell\7\pwsh.exe")))
        .filter(|p| p.is_file())
}

/// 析构时（包括用例失败时）强杀目录树里所有 `*.pid` 文件记录的进程（Tracked 析构时强杀）。
pub struct Reaper(pub PathBuf);

impl Drop for Reaper {
    fn drop(&mut self) {
        fn walk(d: &Path) {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p);
                } else if p.extension().is_some_and(|x| x == "pid") {
                    drop(proc::Tracked::open_pid_file(&p));
                }
            }
        }
        walk(&self.0);
    }
}

/// `run_json` 的参数：程序正文、（正文, env），或完整的参数对象。
pub trait CallArgs {
    fn into_args(self) -> Value;
}

impl CallArgs for &str {
    fn into_args(self) -> Value {
        json!({ "code": self, "cwd": repo_root().to_string_lossy() })
    }
}

impl CallArgs for &String {
    fn into_args(self) -> Value {
        json!({ "code": self, "cwd": repo_root().to_string_lossy() })
    }
}

impl CallArgs for (&str, Value) {
    fn into_args(self) -> Value {
        json!({ "code": self.0, "env": self.1, "cwd": repo_root().to_string_lossy() })
    }
}

impl CallArgs for (&String, Value) {
    fn into_args(self) -> Value {
        json!({ "code": self.0, "env": self.1, "cwd": repo_root().to_string_lossy() })
    }
}

impl CallArgs for Value {
    fn into_args(self) -> Value {
        self
    }
}

/// 调用 `run_code`，要求不是错误，并把返回文本解析成 JSON。
pub fn run_json(c: &mut Client, args: impl CallArgs) -> Value {
    let (text, is_error) = text_of(&c.call("run_code", args.into_args(), Duration::from_secs(60)));
    assert!(!is_error, "{text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

/// 以 `temp` 为临时根（`AGY_PTC_TEST_TEMP_DIR`）启动服务端，外加若干环境变量。
pub fn connect_in(h: Handshake, temp: &Path, extra: &[(&str, &str)]) -> Client {
    let mut s = Spawn::default().env("AGY_PTC_TEST_TEMP_DIR", temp.to_string_lossy());
    for (k, v) in extra {
        s = s.env(k, *v);
    }
    Client::connect_with(h, s)
}

/// 假的 node.exe（测试时用 rustc 现编，只编一次）：
/// - `--version`：闸门文件 `FAKE_NODE_HANG` 存在时把自身 pid 写进 `<闸门>.pid` 并睡 60 秒（模拟卡住的版本探测）；
///   否则打印 `FAKE_NODE_VERSION`。
/// - 其余参数：设了 `FAKE_NODE_REAL` 时转交给那个真 node（继承标准句柄，退出码照搬），否则什么都不做。
/// - `FAKE_EXIT`：设了时不做上面的事，直接以这个退出码退出；`FAKE_SLEEP_MS`：先睡这么久（冒充 taskkill 等用）。
pub fn fake_node() -> PathBuf {
    static FAKE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    FAKE.get_or_init(|| {
        let dir = test_temp_dir("fake-node");
        let src = dir.join("fake_node.rs");
        std::fs::write(&src, FAKE_NODE_SRC).unwrap();
        let exe = dir.join("node.exe");
        // cargo 运行测试时设 CARGO；rustc 与它同目录（rustup 代理或工具链 bin）
        let rustc = std::env::var_os("CARGO")
            .map(|c| PathBuf::from(c).with_file_name("rustc.exe"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("rustc"));
        let out = Command::new(rustc).arg(&src).arg("-o").arg(&exe).current_dir(&dir).output().expect("run rustc");
        assert!(out.status.success(), "rustc failed: {}", String::from_utf8_lossy(&out.stderr));
        exe
    })
    .clone()
}

const FAKE_NODE_SRC: &str = r#"fn main() {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if let Some(ms) = env("FAKE_SLEEP_MS").and_then(|v| v.parse().ok()) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    if let Some(code) = env("FAKE_EXIT").and_then(|v| v.parse().ok()) {
        std::process::exit(code);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version") {
        if let Some(gate) = env("FAKE_NODE_HANG") {
            if std::path::Path::new(&gate).exists() {
                std::fs::write(format!("{gate}.pid"), std::process::id().to_string()).unwrap();
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
        println!("{}", env("FAKE_NODE_VERSION").unwrap_or_default());
        return;
    }
    if let Some(real) = env("FAKE_NODE_REAL") {
        let st = std::process::Command::new(real).args(&args).status().unwrap();
        std::process::exit(st.code().unwrap_or(1));
    }
}
"#;

// ---- 验收测试（tests/accept_*.rs）用到的辅助 ----
//
// 测试开关（只由测试读取，监管进程和运行时都不读；登记在 src/config.rs）：
// - `AGY_PTC_TEST_HEAVY`：设置后才跑重量级用例（大输出并发、浸泡）；不设时打印 `SKIPPED:` 并返回。
// - `AGY_PTC_TEST_PERF`：`1` 时跑性能回归判定；`record` 时重新测量并写入 `perf/baseline.json`；
//   同时控制 `tests/it/stats_cli_and_perf.rs` 里统计开关 A/B 的 P95 对照（设为 `1` 或 `record` 时运行）。
// - `AGY_PTC_TEST_REQUIRE_ALL`：缺少 pwsh 或 Git Bash 时直接失败，而不是跳过。

pub const MB: usize = 1024 * 1024;

/// 重量级用例的开关。未设置时打印 `SKIPPED:` 并返回 false。
pub fn heavy(what: &str) -> bool {
    if std::env::var_os("AGY_PTC_TEST_HEAVY").is_some() {
        return true;
    }
    eprintln!("SKIPPED: {what} (set AGY_PTC_TEST_HEAVY=1 to run)");
    false
}

/// 本机缺少某个运行时时跳过（设了 `AGY_PTC_TEST_REQUIRE_ALL` 时直接失败）。
pub fn require<T>(what: &str, found: Option<T>) -> Option<T> {
    if found.is_none() {
        assert!(std::env::var_os("AGY_PTC_TEST_REQUIRE_ALL").is_none(), "{what} is required but missing");
        eprintln!("SKIPPED: {what} not found");
    }
    found
}

/// 本机 PowerShell 7，缺少时按 `require` 跳过或失败。
pub fn pwsh7() -> Option<PathBuf> {
    require("PowerShell 7 (pwsh.exe)", find_pwsh7())
}

/// 本机 Git for Windows 的安装根（含 `bin\bash.exe` 与 `git-bash.exe`），缺少时按 `require` 跳过或失败。
pub fn git_root() -> Option<PathBuf> {
    let is_root = |d: &Path| d.join(r"bin\bash.exe").is_file() && d.join("git-bash.exe").is_file();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path)
        .filter(|d| d.join("git.exe").is_file())
        .find_map(|d| d.ancestors().find(|a| is_root(a)).map(Path::to_path_buf))
        .or_else(|| std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join("Git")).filter(|d| is_root(d)));
    require("Git for Windows (bin\\bash.exe)", found)
}

/// 本机 Git for Windows 的 `bin\bash.exe`，缺少时按 `require` 跳过或失败。
pub fn git_bash() -> Option<PathBuf> {
    git_root().map(|r| r.join(r"bin\bash.exe"))
}

pub fn pid_in(f: &Path) -> Option<u32> {
    std::fs::read_to_string(f).ok()?.trim().parse().ok()
}

/// 命令行里含 `marker` 的进程 PID（按本用例临时目录这类唯一字符串过滤，不会误伤其他 worktree 的测试进程）。
/// 用 Windows PowerShell 查 CIM；标记经环境变量传入，避免任何引号转义问题。
pub fn pids_with_marker(marker: &str) -> Vec<u32> {
    let script = "Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -and \
                  $_.CommandLine.Contains($env:AGY_PTC_ACCEPT_MARK) } | ForEach-Object { $_.ProcessId }";
    let out = Command::new("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script])
        .env("AGY_PTC_ACCEPT_MARK", marker)
        .output()
        .expect("powershell.exe");
    assert!(out.status.success(), "CIM query failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect()
}

/// 等到命令行含 `marker` 的进程全部消失；返回仍存活的 PID（空表示已清干净）。
pub fn wait_marker_gone(marker: &str, within: Duration) -> Vec<u32> {
    let end = Instant::now() + within;
    loop {
        let left = pids_with_marker(marker);
        if left.is_empty() || Instant::now() >= end {
            return left;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// 强杀命令行含 `marker` 的进程（用例收尾兜底，只按本用例的唯一标记过滤）。
pub fn kill_marked(marker: &str) {
    for pid in pids_with_marker(marker) {
        drop(proc::Tracked::open(pid)); // Tracked 析构时强杀
    }
}

/// `Reaper` 之外再按命令行标记兜底：析构时强杀 `*.pid` 记录的进程，以及命令行含该目录路径的进程。
pub struct MarkedReaper(pub PathBuf);

impl Drop for MarkedReaper {
    fn drop(&mut self) {
        drop(Reaper(self.0.clone()));
        kill_marked(&self.0.to_string_lossy());
    }
}

pub mod stats {
    //! 进程句柄数与内存计数。
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{
        GetProcessHandleCount, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    #[derive(Clone, Copy, Debug)]
    pub struct Sample {
        pub handles: u32,
        pub working_set: usize,
        pub peak_working_set: usize,
        /// 提交的私有内存（PagefileUsage）。
        pub private: usize,
    }

    pub fn sample(pid: u32) -> Sample {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            assert!(!h.is_null(), "OpenProcess({pid}) failed: {}", std::io::Error::last_os_error());
            let mut handles = 0u32;
            let ok1 = GetProcessHandleCount(h, &mut handles);
            let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            let ok2 = GetProcessMemoryInfo(h, &mut c, c.cb);
            CloseHandle(h);
            assert!(ok1 != 0 && ok2 != 0, "process counters failed: {}", std::io::Error::last_os_error());
            Sample {
                handles,
                working_set: c.WorkingSetSize,
                peak_working_set: c.PeakWorkingSetSize,
                private: c.PagefileUsage,
            }
        }
    }
}

// ---- 截断标记解析（tests/it/replay_hermetic.rs、accept_output.rs、spill_limits.rs 共用） ----

/// 截断标记 `[truncated: 省略 X 字节；完整输出 Y 字节 / Z 行：路径；附注...]` 的各部分。
#[derive(Debug)]
pub struct Truncated {
    pub omitted: u64,
    pub total: u64,
    pub lines: u64,
    /// 落盘路径；预算连路径都放不下时为 None。
    pub path: Option<PathBuf>,
    pub notes: Vec<String>,
}

/// 从返回文本里找出截断标记并解析；没有标记时返回 None。
pub fn truncated_marker(text: &str) -> Option<Truncated> {
    let i = text.find("[truncated: 省略 ")?;
    let end = text[i..].find("]\n").unwrap_or_else(|| text[i..].rfind(']').unwrap_or(text.len() - i));
    let m = &text[i..i + end];
    let num = |k: &str| -> u64 {
        let s = &m[m.find(k).unwrap_or_else(|| panic!("{k} missing in {m}")) + k.len()..];
        s.split(|c: char| !c.is_ascii_digit()).next().unwrap().parse().unwrap()
    };
    let (path, notes) = match m.find(" 行：") {
        Some(p) => {
            let mut rest = m[p + " 行：".len()..].split('；');
            (rest.next().map(PathBuf::from), rest.map(String::from).collect())
        }
        None => (None, vec![]),
    };
    Some(Truncated { omitted: num("省略 "), total: num("完整输出 "), lines: num(" 字节 / "), path, notes })
}

impl Truncated {
    /// 落盘路径；标记里没有路径时直接失败（用在预算足够放下路径的用例里）。
    pub fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| panic!("截断标记里没有落盘路径: {self:?}"))
    }
}

/// 同 `truncated_marker`，但文本里没有截断标记时直接失败。
pub fn expect_truncated(text: &str) -> Truncated {
    truncated_marker(text).unwrap_or_else(|| panic!("no truncated marker: {text}"))
}

/// 原始流的行数：换行数，最后一行没有换行结尾时再加一（与截断标记里的行数同一口径）。
pub fn count_lines(b: &[u8]) -> u64 {
    let n = b.iter().filter(|&&x| x == b'\n').count() as u64;
    n + u64::from(b.last().is_some_and(|&x| x != b'\n'))
}

// ---- stats JSON 顶层契约校验（tests/it/stats_cli_and_perf.rs、stats_build_version.rs 共用） ----

/// `agy-ptc stats --json`（`schema_version: 1`）冻结的顶层 9 键（按字典序）。
#[allow(dead_code)]
pub const FROZEN_TOP_KEYS: &[&str] = &[
    "blame_breakdown",
    "by_version",
    "defects",
    "meta",
    "query",
    "schema_version",
    "summary",
    "top_errors",
    "top_executables",
];

/// 校验 `agy-ptc stats --json` 输出的顶层 9 键未漂移且 `schema_version == 1`。
#[allow(dead_code)]
pub fn assert_frozen_top_level(v: &Value) {
    let obj = v.as_object().expect("top-level json must be an object");
    let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    assert_eq!(keys, FROZEN_TOP_KEYS, "frozen top-level keys drifted: {v}");
    assert_eq!(v["schema_version"], 1);
}

/// 统计目录里的全部记录；目录还没建时为空。末尾没写完的一行（服务端异步写盘）不算，完整的坏行直接失败。
pub fn read_stats(dir: &Path) -> Vec<Value> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let text: String = files
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    let lines = text.split_inclusive('\n').filter(|l| l.ends_with('\n'));
    lines.map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}"))).collect()
}

// ---- run_code 用例底座（tests/it/helper_queue.rs、stash.rs、stash_lock.rs） ----

/// 一个用例的工作目录、服务端临时根、统计目录和服务端。
pub struct Case {
    pub client: Client,
    /// 默认 cwd，也放闸门文件。
    pub dir: PathBuf,
    pub temp: PathBuf,
    stats: PathBuf,
    /// 每段程序前面的 JS；能用 `fs`、`path`、`DIR`（工作目录）、`TEMP`（临时根）。
    prelude: &'static str,
    _root: TempRoot,
}

impl Case {
    pub fn new(h: Handshake, tag: &str, prelude: &'static str, s: Spawn) -> Case {
        let root = temp_root(tag);
        let (dir, temp, stats) = (root.join("work"), root.join("temp"), root.join("stats"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&temp).unwrap();
        let s = s
            .env("AGY_PTC_TEST_TEMP_DIR", temp.to_string_lossy())
            .env("AGY_PTC_TEST_STATS_DIR", stats.to_string_lossy());
        Case { client: Client::connect_with(h, s), dir, temp, stats, prelude, _root: root }
    }

    fn program(&self, body: &str) -> String {
        format!(
            r#"const fs = require("node:fs"), path = require("node:path"), DIR = {dir}, TEMP = {temp};
            {prelude}
            {body}"#,
            prelude = self.prelude,
            dir = path_js(&self.dir),
            temp = path_js(&self.temp),
        )
    }

    pub fn args(&self, body: &str) -> Value {
        json!({ "code": self.program(body), "cwd": self.dir.to_string_lossy() })
    }

    pub fn start(&mut self, body: &str) -> i64 {
        let (id, args) = (self.client.alloc_id(), self.args(body));
        self.client.send_call(id, "run_code", args);
        id
    }

    pub fn finish(&mut self, id: i64) -> (String, bool) {
        text_of(&self.client.wait(id, Duration::from_secs(60)).expect("run_code response"))
    }

    pub fn run(&mut self, body: &str) -> (String, bool) {
        let id = self.start(body);
        self.finish(id)
    }

    /// 执行并要求不报错。
    pub fn ok(&mut self, body: &str) {
        let (text, is_error) = self.run(body);
        assert!(!is_error, "{text}");
    }

    pub fn json(&mut self, body: &str) -> Value {
        let args = self.args(body);
        run_json(&mut self.client, args)
    }

    pub fn go(&self, name: &str) {
        std::fs::write(self.dir.join(name), "").unwrap();
    }

    /// 等统计里出现 `n` 条记录后返回全部记录（服务端异步写盘）。
    pub fn records(&self, n: usize) -> Vec<Value> {
        assert!(wait_until(Duration::from_secs(10), || read_stats(&self.stats).len() >= n), "统计记录不足 {n} 条");
        read_stats(&self.stats)
    }
}

// ---- 暂存（store/load）用例共用（tests/it/stash.rs、stash_lock.rs） ----

/// `mark(n)`/`until(n)` 经工作目录里的文件与测试同步（都阻塞 Node 主线程）；
/// `hook(方法, fn)` 包装 `fs` 的同步方法，`fn` 的第一个参数是原方法。
const STASH_PRELUDE: &str = r#"const real = { ...fs };
            const pause = (ms) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
            const mark = (n) => real.writeFileSync(path.join(DIR, n), "");
            const until = (n) => {
              for (const end = Date.now() + 30000; !real.existsSync(path.join(DIR, n)); pause(5))
                if (Date.now() > end) throw new Error("gate timeout: " + n);
            };
            const hook = (name, fn) => { const orig = fs[name]; fs[name] = (...a) => fn(orig, ...a); };"#;

impl Case {
    pub fn stash(h: Handshake, tag: &str, extra: &[(&str, &str)]) -> Case {
        Case::new(h, tag, STASH_PRELUDE, extra.iter().fold(Spawn::default(), |s, (k, v)| s.env(k, *v)))
    }

    pub fn marked(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }

    pub fn wait_mark(&self, name: &str) {
        assert!(wait_until(Duration::from_secs(20), || self.marked(name)), "程序没有走到 {name}");
    }

    /// 会话目录（`<临时根>\stash\*`）。
    pub fn sessions(&self) -> Vec<PathBuf> {
        subdirs(&self.temp.join("stash"))
    }

    /// 唯一会话下唯一的 `<cwd 哈希>` 目录。
    pub fn stash_dir(&self) -> PathBuf {
        let sessions = self.sessions();
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        let dirs = subdirs(&sessions[0]);
        assert_eq!(dirs.len(), 1, "{dirs:?}");
        dirs[0].clone()
    }

    /// 拆出服务端去做退出测试；返回的临时根目录在持有期间不会被删。
    pub fn into_client(self) -> (Client, TempDirOf) {
        (self.client, TempDirOf { temp: self.temp, _root: self._root })
    }
}

/// `Case` 拆开后剩下的临时根（解引用为服务端的临时根路径）。
pub struct TempDirOf {
    temp: PathBuf,
    _root: TempRoot,
}

impl std::ops::Deref for TempDirOf {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.temp
    }
}

pub fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|e| e.path()).filter(|p| p.is_dir()).collect()
}

/// 目录里的文件名（排序）。
pub fn names_in(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<String> = entries.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// 把文件或目录的修改时间设为 `age` 之前。
pub fn set_age(path: &Path, age: Duration) {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_WRITE_ATTRIBUTES；打开目录要 FILE_FLAG_BACKUP_SEMANTICS
    let f = std::fs::OpenOptions::new().access_mode(0x100).custom_flags(0x0200_0000).open(path).unwrap();
    f.set_modified(std::time::SystemTime::now() - age).unwrap();
}

impl Client {
    /// 断开服务端 stdout 的读端，stdin 保持打开。之后收不到任何响应。
    pub fn break_stdout(&mut self) {
        // 读线程转发失败就退出并关闭管道：发一个请求让它读到一行响应
        self.rx = channel().1;
        self.list_no_wait();
    }

    fn list_no_wait(&mut self) {
        let id = self.alloc_id();
        let p = self.params(json!({}));
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list", "params": p }));
    }

    /// 原样写一段文本；服务端已退出时忽略写失败。
    pub fn send_lossy(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        let _ = stdin.write_all(line.as_bytes()).and_then(|()| stdin.flush());
    }

    /// 等服务端自行退出（不关 stdin、不强杀）。
    pub fn wait_exit(&mut self, timeout: Duration) -> bool {
        self.exited = self.exited || wait_until(timeout, || matches!(self.child.try_wait(), Ok(Some(_))));
        self.exited
    }
}
