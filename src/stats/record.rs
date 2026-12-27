//! 统计记录模型（JSONL `v: 1` 契约）、归因枚举与 4096 字节整行硬上限序列化。

use std::path::Path;

use serde_json::{Map, Value, json};

use super::time::parse_rfc3339_utc;

/// 当前落盘 JSONL schema 版本号。
pub const SCHEMA_VERSION: u32 = 1;
/// 单条 JSONL 记录（含末尾 `\n`）的硬上限字节数。
pub const MAX_LINE_BYTES: usize = 4_096;
/// 读取单行 JSONL 的安全上限（超长行直接跳过，防止损坏文件 OOM）。
pub const MAX_READ_LINE_BYTES: usize = 64 * 1024;
/// `build` 字段允许的最大字节数。
pub const MAX_BUILD_BYTES: usize = 64;
/// 调试上下文 `cwd_name` 的最大 UTF-8 字节数。
pub const CWD_NAME_MAX_BYTES: usize = 256;
/// 调试上下文 `error_head` 的最大 UTF-8 字节数（spec §7）。
pub const ERROR_HEAD_MAX_BYTES: usize = 300;
/// 调试上下文 `input_preview` 的最大 UTF-8 字节数（spec §7）。
pub const INPUT_PREVIEW_MAX_BYTES: usize = 500;

/// `run` 工具 `exe` 受控白名单（spec §7）；不在白名单内一律归为 `other`。
const EXE_WHITELIST: &[&str] = &[
    "git",
    "rg",
    "fd",
    "cargo",
    "rustc",
    "rustup",
    "node",
    "npm",
    "npx",
    "pnpm",
    "yarn",
    "bun",
    "python",
    "py",
    "pip",
    "uv",
    "pytest",
    "go",
    "java",
    "mvn",
    "gradle",
    "dotnet",
    "cmake",
    "make",
    "pwsh",
    "powershell",
    "bash",
    "sh",
    "cmd",
    "curl",
    "tar",
    "7z",
    "gh",
    "docker",
    "kubectl",
    "tsc",
    "eslint",
    "prettier",
    "vitest",
    "jest",
    "biome",
    "ruff",
    "mypy",
    "clippy",
    "agy",
    "codex",
    "claude",
    "wrangler",
    "cf",
    "deno",
    "esbuild",
    "vite",
    "tsx",
    "playwright",
    "jq",
    "sqlite3",
    "ffmpeg",
    "ssh",
    "scp",
    "wsl",
    "adb",
    "where",
    "tasklist",
    "robocopy",
    "winget",
    "scoop",
    "clang",
    "gcc",
    "ninja",
    "zig",
];

/// 工具类别（未知工具统一归一化为 `unknown`，不落盘原始工具名）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Run,
    RunCode,
    Unknown,
}

impl Tool {
    pub fn as_str(self) -> &'static str {
        match self {
            Tool::Run => "run",
            Tool::RunCode => "run_code",
            Tool::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "run" => Some(Tool::Run),
            "run_code" => Some(Tool::RunCode),
            "unknown" => Some(Tool::Unknown),
            _ => None,
        }
    }
}

/// 调用结果枚举（JSONL `outcome` 字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    Completed,
    Exited,
    Failed,
    Timeout,
    QueueTimeout,
    Cancelled,
    InvalidParams,
    UnknownTool,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Completed => "completed",
            Outcome::Exited => "exited",
            Outcome::Failed => "failed",
            Outcome::Timeout => "timeout",
            Outcome::QueueTimeout => "queue_timeout",
            Outcome::Cancelled => "cancelled",
            Outcome::InvalidParams => "invalid_params",
            Outcome::UnknownTool => "unknown_tool",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "completed" => Some(Outcome::Completed),
            "exited" => Some(Outcome::Exited),
            "failed" => Some(Outcome::Failed),
            "timeout" => Some(Outcome::Timeout),
            "queue_timeout" => Some(Outcome::QueueTimeout),
            "cancelled" => Some(Outcome::Cancelled),
            "invalid_params" => Some(Outcome::InvalidParams),
            "unknown_tool" => Some(Outcome::UnknownTool),
            _ => None,
        }
    }
}

/// 6 类互斥归因枚举（JSONL `blame` 字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Blame {
    Ok,
    PluginDefect,
    EnvSetup,
    CallerMisuse,
    CallerCodeError,
    WorkloadLimit,
}

impl Blame {
    pub fn as_str(self) -> &'static str {
        match self {
            Blame::Ok => "ok",
            Blame::PluginDefect => "plugin_defect",
            Blame::EnvSetup => "env_setup",
            Blame::CallerMisuse => "caller_misuse",
            Blame::CallerCodeError => "caller_code_error",
            Blame::WorkloadLimit => "workload_limit",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ok" => Some(Blame::Ok),
            "plugin_defect" => Some(Blame::PluginDefect),
            "env_setup" => Some(Blame::EnvSetup),
            "caller_misuse" => Some(Blame::CallerMisuse),
            "caller_code_error" => Some(Blame::CallerCodeError),
            "workload_limit" => Some(Blame::WorkloadLimit),
            _ => None,
        }
    }
}

/// 证据强度（仅 `plugin_defect` 时设置）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Confidence {
    Confirmed,
    Suspect,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::Confirmed => "confirmed",
            Confidence::Suspect => "suspect",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "confirmed" => Some(Confidence::Confirmed),
            "suspect" => Some(Confidence::Suspect),
            _ => None,
        }
    }
}

/// 故障发生阶段枚举（非 `ok` 时设置）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum Stage {
    McpParse,
    Queue,
    NodeProbe,
    RuntimeLocate,
    CwdResolve,
    Spawn,
    Pump,
    MetaRead,
    ReturnRead,
    RuntimeCompile,
    RuntimeExec,
    RuntimeHelper,
    RuntimeResult,
    Render,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::McpParse => "mcp_parse",
            Stage::Queue => "queue",
            Stage::NodeProbe => "node_probe",
            Stage::RuntimeLocate => "runtime_locate",
            Stage::CwdResolve => "cwd_resolve",
            Stage::Spawn => "spawn",
            Stage::Pump => "pump",
            Stage::MetaRead => "meta_read",
            Stage::ReturnRead => "return_read",
            Stage::RuntimeCompile => "runtime_compile",
            Stage::RuntimeExec => "runtime_exec",
            Stage::RuntimeHelper => "runtime_helper",
            Stage::RuntimeResult => "runtime_result",
            Stage::Render => "render",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "mcp_parse" => Some(Stage::McpParse),
            "queue" => Some(Stage::Queue),
            "node_probe" => Some(Stage::NodeProbe),
            "runtime_locate" => Some(Stage::RuntimeLocate),
            "cwd_resolve" => Some(Stage::CwdResolve),
            "spawn" => Some(Stage::Spawn),
            "pump" => Some(Stage::Pump),
            "meta_read" => Some(Stage::MetaRead),
            "return_read" => Some(Stage::ReturnRead),
            "runtime_compile" => Some(Stage::RuntimeCompile),
            "runtime_exec" => Some(Stage::RuntimeExec),
            "runtime_helper" => Some(Stage::RuntimeHelper),
            "runtime_result" => Some(Stage::RuntimeResult),
            "render" => Some(Stage::Render),
            _ => None,
        }
    }
}

/// `user_runtime_error` 的受控细分（JSONL `error_subcode` 字段，封闭白名单，不含任何错误原文）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorSubcode {
    ModuleNotFound,
    FsError,
    AssertionError,
    ChildProcessError,
    SyntaxError,
    TypeError,
    ReferenceError,
    RangeError,
    ThrownError,
    Other,
}

impl ErrorSubcode {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorSubcode::ModuleNotFound => "module_not_found",
            ErrorSubcode::FsError => "fs_error",
            ErrorSubcode::AssertionError => "assertion_error",
            ErrorSubcode::ChildProcessError => "child_process_error",
            ErrorSubcode::SyntaxError => "syntax_error",
            ErrorSubcode::TypeError => "type_error",
            ErrorSubcode::ReferenceError => "reference_error",
            ErrorSubcode::RangeError => "range_error",
            ErrorSubcode::ThrownError => "thrown_error",
            ErrorSubcode::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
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
}

/// `store()`/`load()` 成功次数（JSONL `stash` 对象，全零时省略；不含键名和内容）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StashStats {
    pub writes: u64,
    pub reads: u64,
    pub hits: u64,
    pub deletes: u64,
}

impl StashStats {
    fn to_json(self) -> Value {
        json!({ "writes": self.writes, "reads": self.reads, "hits": self.hits, "deletes": self.deletes })
    }

    /// 非对象、缺字段、非法值或 `hits > reads` 视为损坏；全零等同没有。
    fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let s = StashStats {
            writes: obj.get("writes")?.as_u64()?,
            reads: obj.get("reads")?.as_u64()?,
            hits: obj.get("hits")?.as_u64()?,
            deletes: obj.get("deletes")?.as_u64()?,
        };
        (s.hits <= s.reads && s != StashStats::default()).then_some(s)
    }
}

/// `run_code` 内子命令辅助统计（JSONL `helpers` 对象，供后续票填充与汇总）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HelperStats {
    pub run: u64,
    pub pwsh: u64,
    pub bash: u64,
    pub non_zero: u64,
    pub spawn_error: u64,
    pub timed_out: u64,
    pub truncated: u64,
    pub helper_bytes: u64,
    /// 进过等待队列的命令数；`Some(0)` 是真实的 0，`None` 表示旧日志没有这一项。
    pub queued: Option<u64>,
    /// 同时占用槽位数的最大值；`None` 含义同上。
    pub peak_concurrency: Option<u64>,
}

impl HelperStats {
    /// `run`、`pwsh`、`bash` 三种命令的合计。
    pub(super) fn total_commands(&self) -> u64 {
        self.run.saturating_add(self.pwsh).saturating_add(self.bash)
    }

    fn to_json(self) -> Value {
        let mut v = json!({
            "run": self.run,
            "pwsh": self.pwsh,
            "bash": self.bash,
            "non_zero": self.non_zero,
            "spawn_error": self.spawn_error,
            "timed_out": self.timed_out,
            "truncated": self.truncated,
            "helper_bytes": self.helper_bytes,
        });
        for (k, n) in [("queued", self.queued), ("peak_concurrency", self.peak_concurrency)] {
            if let Some(n) = n {
                v[k] = Value::from(n);
            }
        }
        v
    }

    fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        // 缺失是旧日志；存在但不是非负整数时整个对象视为损坏
        let optional = |k: &str| match obj.get(k) {
            None => Some(None),
            Some(n) => n.as_u64().map(Some),
        };
        Some(HelperStats {
            run: obj.get("run")?.as_u64()?,
            pwsh: obj.get("pwsh")?.as_u64()?,
            bash: obj.get("bash")?.as_u64()?,
            non_zero: obj.get("non_zero")?.as_u64()?,
            spawn_error: obj.get("spawn_error")?.as_u64()?,
            timed_out: obj.get("timed_out")?.as_u64()?,
            truncated: obj.get("truncated")?.as_u64()?,
            helper_bytes: obj.get("helper_bytes")?.as_u64()?,
            queued: optional("queued")?,
            peak_concurrency: optional("peak_concurrency")?,
        })
    }
}

/// 单条 MCP 调用统计记录（JSONL `v: 1`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallRecord {
    pub v: u32,
    pub ts: String,
    pub build: String,
    pub tool: Tool,
    pub outcome: Outcome,
    pub blame: Blame,
    pub total_ms: u64,

    // 可选/条件字段（无值或不适用时省略）
    pub error_code: Option<String>,
    pub error_subcode: Option<ErrorSubcode>,
    pub stage: Option<Stage>,
    pub confidence: Option<Confidence>,
    pub os_error: Option<u32>,
    pub exit_code: Option<i64>,
    pub queue_ms: Option<u64>,
    pub exec_ms: Option<u64>,
    pub raw_bytes: Option<u64>,
    pub returned_bytes: Option<u64>,
    pub truncated: bool,
    pub error_truncated: bool,
    pub spilled: bool,
    pub spill_truncated: bool,
    pub spill_failed: bool,
    pub return_truncated: bool,
    pub unclean: bool,
    pub job_release_failed: bool,
    pub pump_io_error: bool,
    pub clamped: Vec<String>,
    pub env_keys: Option<u64>,
    pub exe: Option<String>,
    pub code_bytes: Option<u64>,
    pub code_lines: Option<u64>,
    pub helpers: Option<HelperStats>,
    pub stash: Option<StashStats>,
    pub error_line: Option<u32>,

    // 显式调试上下文字段（默认绝不落盘）
    pub cwd_name: Option<String>,
    pub error_head: Option<String>,
    pub input_preview: Option<String>,
}

/// 单行记录的详细程度，由少到多；整行超限时从 `Full` 逐级往下降。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Detail {
    /// 只留核心字段。
    Core,
    /// 去掉调试上下文和排队/峰值/stash 埋点。
    NoGauges,
    /// 只去掉调试上下文。
    NoContext,
    Full,
}

impl CallRecord {
    /// 构造仅填 7 个必填核心字段的基础记录。
    pub fn new_minimal(ts: String, build: String, tool: Tool, outcome: Outcome, blame: Blame, total_ms: u64) -> Self {
        CallRecord {
            v: SCHEMA_VERSION,
            ts,
            build,
            tool,
            outcome,
            blame,
            total_ms,
            error_code: None,
            error_subcode: None,
            stage: None,
            confidence: None,
            os_error: None,
            exit_code: None,
            queue_ms: None,
            exec_ms: None,
            raw_bytes: None,
            returned_bytes: None,
            truncated: false,
            error_truncated: false,
            spilled: false,
            spill_truncated: false,
            spill_failed: false,
            return_truncated: false,
            unclean: false,
            job_release_failed: false,
            pump_io_error: false,
            clamped: Vec::new(),
            env_keys: None,
            exe: None,
            code_bytes: None,
            code_lines: None,
            helpers: None,
            stash: None,
            error_line: None,
            cwd_name: None,
            error_head: None,
            input_preview: None,
        }
    }

    /// 是否带有需要归入缺陷视图的独立辅助异常标志。
    pub fn has_aux_anomaly(&self) -> bool {
        self.unclean || self.spill_failed || self.job_release_failed || self.pump_io_error
    }

    /// 是否只是"正常完成但有单条命令超时"：默认文本摘录据此降噪，`--defects` 与 JSON 视图不受影响。
    pub fn is_ok_only_unclean(&self) -> bool {
        self.blame == Blame::Ok && self.unclean && !self.spill_failed && !self.job_release_failed && !self.pump_io_error
    }

    /// 是否只是“调用方代码/参数错且顺带发生过单条子命令超时”：非插件/环境缺陷，默认文本摘录降噪。
    pub fn is_caller_only_unclean(&self) -> bool {
        matches!(self.blame, Blame::CallerCodeError | Blame::CallerMisuse)
            && self.unclean
            && !self.spill_failed
            && !self.job_release_failed
            && !self.pump_io_error
    }

    /// 显式开启调试开关后，是否满足上下文捕获条件（非 `ok` 或带辅助异常标志）。
    pub fn should_capture_context(&self) -> bool {
        self.blame != Blame::Ok || self.has_aux_anomaly()
    }

    /// 剥离所有显式调试上下文字段（用于 CLI 未允许上下文回显时的输出防护）。
    pub fn strip_context(&mut self) {
        self.cwd_name = None;
        self.error_head = None;
        self.input_preview = None;
    }

    /// 按 4096 字节整行硬上限（含末尾 `\n`）序列化为单行 JSON（不含末尾 `\n`）。
    /// 超限时依次省略：调试上下文 → 排队/峰值/stash 埋点 → 全部可选字段，核心字段始终完整落盘。
    pub fn serialize_line(&self) -> String {
        let max_json_bytes = MAX_LINE_BYTES - 1;
        for detail in [Detail::Full, Detail::NoContext, Detail::NoGauges] {
            let line = self.to_json_string(detail);
            if line.len() <= max_json_bytes {
                return line;
            }
        }
        self.to_json_string(Detail::Core)
    }

    fn to_json_string(&self, detail: Detail) -> String {
        let mut obj = Map::new();
        obj.insert("v".into(), Value::from(self.v));
        obj.insert("ts".into(), Value::from(self.ts.as_str()));
        obj.insert("build".into(), Value::from(truncate_utf8(&self.build, MAX_BUILD_BYTES)));
        obj.insert("tool".into(), Value::from(self.tool.as_str()));
        obj.insert("outcome".into(), Value::from(self.outcome.as_str()));
        obj.insert("blame".into(), Value::from(self.blame.as_str()));
        obj.insert("total_ms".into(), Value::from(self.total_ms));

        if let Some(code) = &self.error_code {
            obj.insert("error_code".into(), Value::from(truncate_utf8(code, 64)));
        }
        if let Some(sub) = self.error_subcode {
            obj.insert("error_subcode".into(), Value::from(sub.as_str()));
        }
        if let Some(stage) = self.stage {
            obj.insert("stage".into(), Value::from(stage.as_str()));
        }
        if let Some(conf) = self.confidence {
            obj.insert("confidence".into(), Value::from(conf.as_str()));
        }

        if detail >= Detail::NoGauges {
            if let Some(os) = self.os_error {
                obj.insert("os_error".into(), Value::from(os));
            }
            if let Some(exit) = self.exit_code.filter(|&c| c != 0) {
                obj.insert("exit_code".into(), Value::from(exit));
            }
            if let Some(q) = self.queue_ms {
                obj.insert("queue_ms".into(), Value::from(q));
            }
            if let Some(e) = self.exec_ms {
                obj.insert("exec_ms".into(), Value::from(e));
            }
            if let Some(raw) = self.raw_bytes {
                obj.insert("raw_bytes".into(), Value::from(raw));
            }
            if let Some(ret) = self.returned_bytes {
                obj.insert("returned_bytes".into(), Value::from(ret));
            }
            for (k, flag) in [
                ("truncated", self.truncated),
                ("error_truncated", self.error_truncated),
                ("spilled", self.spilled),
                ("spill_truncated", self.spill_truncated),
                ("spill_failed", self.spill_failed),
                ("return_truncated", self.return_truncated),
                ("unclean", self.unclean),
                ("job_release_failed", self.job_release_failed),
                ("pump_io_error", self.pump_io_error),
            ] {
                if flag {
                    obj.insert(k.into(), Value::Bool(true));
                }
            }
            if !self.clamped.is_empty() {
                obj.insert("clamped".into(), Value::from(self.clamped.clone()));
            }
            if let Some(n) = self.env_keys.filter(|&n| n > 0) {
                obj.insert("env_keys".into(), Value::from(n));
            }
            if let Some(exe) = &self.exe {
                obj.insert("exe".into(), Value::from(exe.as_str()));
            }
            if let Some(cb) = self.code_bytes {
                obj.insert("code_bytes".into(), Value::from(cb));
            }
            if let Some(cl) = self.code_lines {
                obj.insert("code_lines".into(), Value::from(cl));
            }
            if let Some(mut h) = self.helpers {
                if detail < Detail::NoContext {
                    (h.queued, h.peak_concurrency) = (None, None);
                }
                obj.insert("helpers".into(), h.to_json());
            }
            if let Some(s) = self.stash.filter(|_| detail >= Detail::NoContext) {
                obj.insert("stash".into(), s.to_json());
            }
            if let Some(line) = self.error_line {
                obj.insert("error_line".into(), Value::from(line));
            }
        }

        if detail == Detail::Full {
            if let Some(cwd) = &self.cwd_name {
                obj.insert("cwd_name".into(), Value::from(truncate_utf8(cwd, CWD_NAME_MAX_BYTES)));
            }
            if let Some(head) = &self.error_head {
                obj.insert("error_head".into(), Value::from(truncate_utf8(head, ERROR_HEAD_MAX_BYTES)));
            }
            if let Some(prev) = &self.input_preview {
                obj.insert("input_preview".into(), Value::from(truncate_utf8(prev, INPUT_PREVIEW_MAX_BYTES)));
            }
        }

        serde_json::to_string(&Value::Object(obj)).unwrap_or_default()
    }

    /// 从单行原始字节容错解析 `v: 1` 记录；非法 UTF-8、超长、坏 JSON 或未知 `v` 返回 `None`。
    pub fn from_json_bytes(raw: &[u8]) -> Option<Self> {
        if raw.len() > MAX_READ_LINE_BYTES {
            return None;
        }
        let text = std::str::from_utf8(raw).ok()?;
        let val: Value = serde_json::from_str(text).ok()?;
        let obj = val.as_object()?;

        let v = u32::try_from(obj.get("v")?.as_u64()?).ok()?;
        if v != SCHEMA_VERSION {
            return None;
        }
        let ts = obj.get("ts")?.as_str()?.to_string();
        parse_rfc3339_utc(&ts)?;
        let build = obj.get("build")?.as_str()?.to_string();
        let tool = Tool::parse(obj.get("tool")?.as_str()?)?;
        let outcome = Outcome::parse(obj.get("outcome")?.as_str()?)?;
        let blame = Blame::parse(obj.get("blame")?.as_str()?)?;
        let total_ms = obj.get("total_ms")?.as_u64()?;

        let mut rec = CallRecord::new_minimal(ts, build, tool, outcome, blame, total_ms);
        rec.error_code = obj.get("error_code").and_then(Value::as_str).map(str::to_string);
        // 子码只跟 `user_runtime_error` 走；白名单外的值置空，防止被改过的日志带入原文
        if rec.error_code.as_deref() == Some("user_runtime_error") {
            rec.error_subcode = obj.get("error_subcode").and_then(Value::as_str).and_then(ErrorSubcode::parse);
        }
        rec.stage = obj.get("stage").and_then(Value::as_str).and_then(Stage::parse);
        rec.confidence = obj.get("confidence").and_then(Value::as_str).and_then(Confidence::parse);
        rec.os_error = obj.get("os_error").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
        rec.exit_code = obj.get("exit_code").and_then(Value::as_i64).filter(|&c| c != 0);
        rec.queue_ms = obj.get("queue_ms").and_then(Value::as_u64);
        rec.exec_ms = obj.get("exec_ms").and_then(Value::as_u64);
        rec.raw_bytes = obj.get("raw_bytes").and_then(Value::as_u64);
        rec.returned_bytes = obj.get("returned_bytes").and_then(Value::as_u64);
        rec.truncated = obj.get("truncated").and_then(Value::as_bool).unwrap_or(false);
        rec.error_truncated = obj.get("error_truncated").and_then(Value::as_bool).unwrap_or(false);
        rec.spilled = obj.get("spilled").and_then(Value::as_bool).unwrap_or(false);
        rec.spill_truncated = obj.get("spill_truncated").and_then(Value::as_bool).unwrap_or(false);
        rec.spill_failed = obj.get("spill_failed").and_then(Value::as_bool).unwrap_or(false);
        rec.return_truncated = obj.get("return_truncated").and_then(Value::as_bool).unwrap_or(false);
        rec.unclean = obj.get("unclean").and_then(Value::as_bool).unwrap_or(false);
        rec.job_release_failed = obj.get("job_release_failed").and_then(Value::as_bool).unwrap_or(false);
        rec.pump_io_error = obj.get("pump_io_error").and_then(Value::as_bool).unwrap_or(false);
        if let Some(arr) = obj.get("clamped").and_then(Value::as_array) {
            rec.clamped = arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
        }
        rec.env_keys = obj.get("env_keys").and_then(Value::as_u64).filter(|&n| n > 0);
        rec.exe = obj.get("exe").and_then(Value::as_str).map(str::to_string);
        rec.code_bytes = obj.get("code_bytes").and_then(Value::as_u64);
        rec.code_lines = obj.get("code_lines").and_then(Value::as_u64);
        rec.helpers = obj.get("helpers").and_then(HelperStats::from_json);
        rec.stash = obj.get("stash").and_then(StashStats::from_json);
        rec.error_line = obj.get("error_line").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
        rec.cwd_name = obj.get("cwd_name").and_then(Value::as_str).map(str::to_string);
        rec.error_head = obj.get("error_head").and_then(Value::as_str).map(str::to_string);
        rec.input_preview = obj.get("input_preview").and_then(Value::as_str).map(str::to_string);
        Some(rec)
    }
}

/// 在 UTF-8 字符边界安全截断字符串，结果字节长度 ≤ `max_bytes`。
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 将 `run` 工具 `argv[0]` 规范化为受控白名单标签，不在白名单内一律返回 `"other"`。
/// 规则：剥离路径分隔符（`/`、`\`）与前导 Windows 驱动器盘符（如 `C:`），转小写并去掉 `.exe`/`.cmd`/`.bat` 后缀。
pub fn normalize_exe(raw: &str) -> &'static str {
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let no_drive = match tail.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &tail[2..],
        _ => tail,
    };
    if no_drive.is_empty() {
        return "other";
    }
    let lower = no_drive.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    EXE_WHITELIST.iter().copied().find(|&allowed| allowed == stem).unwrap_or("other")
}

/// 提取路径的末级目录名并做 UTF-8 安全截断（绝不保留祖先路径）。
pub fn format_cwd_name(raw: &Path) -> Option<String> {
    let leaf = raw.file_name()?.to_string_lossy();
    let trimmed = leaf.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cut = truncate_utf8(trimmed, CWD_NAME_MAX_BYTES);
    (!cut.is_empty()).then(|| cut.to_string())
}

/// 提取报错首条非空行并在 UTF-8 字符边界截断至 ≤ 300 字节。
pub fn format_error_head(raw: &str) -> Option<String> {
    let first = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let cut = truncate_utf8(first, ERROR_HEAD_MAX_BYTES);
    (!cut.is_empty()).then(|| cut.to_string())
}

/// 折叠换行为单个空格并在 UTF-8 字符边界截断至 ≤ 500 字节（有界扫描，避免大输入全量拷贝）。
pub fn format_input_preview(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(trimmed.len().min(INPUT_PREVIEW_MAX_BYTES));
    let mut pending_break = false;
    for ch in trimmed.chars() {
        if ch == '\r' || ch == '\n' {
            pending_break = true;
            continue;
        }
        if pending_break {
            if !out.is_empty() {
                if out.len() + 1 > INPUT_PREVIEW_MAX_BYTES {
                    break;
                }
                out.push(' ');
            }
            pending_break = false;
        }
        let clen = ch.len_utf8();
        if out.len() + clen > INPUT_PREVIEW_MAX_BYTES {
            break;
        }
        out.push(ch);
    }
    let final_s = out.trim_end();
    (!final_s.is_empty()).then(|| final_s.to_string())
}
