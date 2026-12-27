//! 输出处理模块：把一次执行的结果渲染成返回给代理的文本（spec 2 返回文本格式、1.5）。
//!
//! - `collect`：输出流的有界采集（头窗、滚动尾窗、编码判定、总量统计）
//! - `decode`：按判定的编码解码，尾窗起点重新对齐
//! - `clean`：去掉 CSI/OSC，折叠 `\r` 覆盖行
//! - `budget`：按 `max_output_bytes` 组装返回文本（头尾裁剪、标记行）
//! - `spill`：落盘文件（随机命名、32 MiB 硬上限）

mod budget;
mod clean;
mod collect;
mod decode;
mod spill;

pub use budget::push_line;
pub use collect::Collector;

/// 返回文本的预算 `max_output_bytes`（UTF-8 字节，含标记行）：缺省值、下限、上限（spec 2）。
pub const BUDGET_DEFAULT: usize = 8_800;
pub const BUDGET_MIN: usize = 512;
pub const BUDGET_MAX: usize = 10_000;

/// 返回值文件的内容。`truncated`：Node 侧或读取时在 32 MiB 处截断过。
#[derive(Debug, Clone)]
pub struct ReturnValue {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

use std::time::Duration;

use crate::config;

use budget::{Marker, Note};
use collect::SpillOutcome;

/// 监管层与运行时可产生的故障发生阶段（ADR 0001：类型归属 `output`，由 `mcp` 映射到 `stats::Stage`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FaultStage {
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
    #[allow(dead_code)]
    Render,
}

/// 监管层与运行时可产生的精确故障类型（与 Spec §3 逐路径受控码一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FaultKind {
    // Node 探测
    NodeNotFound,
    NodeVersionTooOld,
    NodeVersionUnparseable,
    NodeProbeTimeout,
    NodeProbeJobFailed,
    NodeProbeSpawnFailed,
    NodeProbeReadFailed,
    NodeProbeWaitFailed,

    // 运行时定位
    RuntimeMissingDefault,
    RuntimeOverrideMissing,
    CurrentExeFailed,

    // 工作目录
    CwdNotFound,
    ServerCwdFailed,

    // 启动链路
    RunDirCreateFailed,
    JobCreateFailed,
    PipeCreateFailed,
    ProcAttrFailed,
    NodeSpawnFailed,

    // 管道泵
    PumpStdinWriteFailed,
    PumpPipeReadFailed,
    PumpWaitFailed,
    PumpThreadPanic,

    // 结果协议读取
    MetaMissing,
    MetaReadFailed,
    MetaCorrupt,
    MetaUnknownStatus,
    RuntimeVersionMismatch,
    ReturnFileMissing,
    ReturnReadFailed,

    // 运行时上报（meta.json status/errorCode）
    UnsupportedPayloadKind,
    RuntimeInternalError,
    ReturnWriteFailed,
    RuntimeErrorUnclassified,
    CmdSpawnFailed,
    UnattributedUncaught,
    PwshNotFound,
    PwshSpawnFailed,
    BashNotFound,
    BashSystemDir,
    BashScriptIoError,
    BashSpawnFailed,
    JsSyntaxError,
    CmdNotFoundEnoent,
    CmdNotExecutableEnoexec,
    HelperCwdNotFound,
    CmdNewlineInArgs,
    PwshScriptTooLong,
    HelperInvalidArgs,
    StashInvalidKey,
    StashNotSerializable,
    StashQuotaExceeded,
    StashIoError,
    StashCorrupt,
    ProgramUnfinished,
    UserRuntimeError,

    // 负载/超时上限
    Timeout,
    QueueTimeout,
}

impl FaultKind {
    /// PTC 环境/插件/基础设施级不可恢复故障：建议代理直接回退到原生 `run_command`。
    pub fn suggests_native_fallback(self) -> bool {
        match self {
            FaultKind::NodeNotFound
            | FaultKind::NodeVersionTooOld
            | FaultKind::NodeVersionUnparseable
            | FaultKind::NodeProbeTimeout
            | FaultKind::NodeProbeJobFailed
            | FaultKind::NodeProbeSpawnFailed
            | FaultKind::NodeProbeReadFailed
            | FaultKind::NodeProbeWaitFailed
            | FaultKind::RuntimeMissingDefault
            | FaultKind::RuntimeOverrideMissing
            | FaultKind::CurrentExeFailed
            | FaultKind::RunDirCreateFailed
            | FaultKind::JobCreateFailed
            | FaultKind::PipeCreateFailed
            | FaultKind::ProcAttrFailed
            | FaultKind::NodeSpawnFailed
            | FaultKind::PumpStdinWriteFailed
            | FaultKind::PumpPipeReadFailed
            | FaultKind::PumpWaitFailed
            | FaultKind::PumpThreadPanic
            | FaultKind::MetaMissing
            | FaultKind::MetaReadFailed
            | FaultKind::MetaCorrupt
            | FaultKind::MetaUnknownStatus
            | FaultKind::RuntimeVersionMismatch
            | FaultKind::ReturnFileMissing
            | FaultKind::ReturnReadFailed
            | FaultKind::UnsupportedPayloadKind
            | FaultKind::RuntimeInternalError
            | FaultKind::ReturnWriteFailed
            | FaultKind::PwshNotFound
            | FaultKind::PwshSpawnFailed
            | FaultKind::BashNotFound
            | FaultKind::BashSystemDir
            | FaultKind::BashScriptIoError
            | FaultKind::BashSpawnFailed
            | FaultKind::ServerCwdFailed => true,
            FaultKind::JsSyntaxError
            | FaultKind::UserRuntimeError
            | FaultKind::CmdNotFoundEnoent
            | FaultKind::CmdNotExecutableEnoexec
            | FaultKind::CwdNotFound
            | FaultKind::HelperCwdNotFound
            | FaultKind::CmdNewlineInArgs
            | FaultKind::PwshScriptTooLong
            | FaultKind::HelperInvalidArgs
            // run_command 替代不了会话暂存：文案引导修正用法或重新生成中间结果
            | FaultKind::StashInvalidKey
            | FaultKind::StashNotSerializable
            | FaultKind::StashQuotaExceeded
            | FaultKind::StashIoError
            | FaultKind::StashCorrupt
            | FaultKind::ProgramUnfinished
            | FaultKind::UnattributedUncaught
            | FaultKind::RuntimeErrorUnclassified
            | FaultKind::CmdSpawnFailed
            | FaultKind::Timeout
            | FaultKind::QueueTimeout => false,
        }
    }
}

/// `user_runtime_error` 的受控细分（ADR 0001：与 `stats::record::ErrorSubcode` 同形，由 `mcp` 映射）。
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

/// 非 `ok` 执行的结构化故障描述。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    pub kind: FaultKind,
    pub stage: FaultStage,
    pub os_error: Option<u32>,
    pub error_line: Option<u32>,
    /// 仅 `FaultKind::UserRuntimeError` 时可能有值。
    pub error_subcode: Option<ErrorSubcode>,
}

impl Fault {
    pub fn new(kind: FaultKind, stage: FaultStage) -> Self {
        Fault { kind, stage, os_error: None, error_line: None, error_subcode: None }
    }

    pub fn with_os_error(mut self, os_error: Option<u32>) -> Self {
        self.os_error = os_error;
        self
    }

    pub fn with_error_line(mut self, error_line: Option<u32>) -> Self {
        self.error_line = error_line;
        self
    }
}

/// `run_code` 内子命令辅助统计（与 `stats::record::HelperStats` 同形，零反向依赖）。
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
    /// 进过等待队列的命令数；旧运行时没有上报时为 None。
    pub queued: Option<u64>,
    /// 同时占用槽位数的最大值；旧运行时没有上报时为 None。
    pub peak_concurrency: Option<u64>,
}

/// `store()`/`load()` 成功次数（与 `stats::record::StashStats` 同形，零反向依赖）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StashStats {
    pub writes: u64,
    pub reads: u64,
    pub hits: u64,
    pub deletes: u64,
}

/// 一次执行的结果。
pub struct Execution {
    /// Node 进程 stdout 上的输出（程序的 console 输出），有界采集。
    pub console: Collector,
    /// 返回值文件的内容；程序没有返回值时为 None。
    pub return_value: Option<ReturnValue>,
    pub outcome: Outcome,
    /// 进入 `execute` 到获得并发槽位的毫秒数（排队超时时记录实际等待耗时）。
    pub queue_ms: u64,
    /// 获得槽位到执行结束的毫秒数（含探测、启动、执行与超时收尾；排队超时时为 None）。
    pub exec_ms: Option<u64>,
    /// 写元数据前发生过至少一次单条子命令超时。
    pub unclean: bool,
    /// 正常完成尝试清除 `KILL_ON_JOB_CLOSE` 放行失败、回退为终止 Job。
    pub job_release_failed: bool,
    /// 合法完成且返回文件就绪的前提下同时发生管道读/写或等待异常。
    pub pump_io_error: bool,
    /// `run_code` 内子命令辅助统计。
    pub helpers: Option<HelperStats>,
    /// 会话暂存成功次数；没用过暂存时为 None。
    pub stash: Option<StashStats>,
    /// 结构化故障描述（`Completed`/`Exited` 为 `None`）。
    pub fault: Option<Fault>,
}

pub enum Outcome {
    /// 元数据明确写着正常完成。
    Completed,
    /// 执行没有正常完成，附带给代理看的消息。
    Failed(String),
    /// 整段超时：Job 已被终止，console 是截止时已采集的输出。
    TimedOut(Duration),
    /// 排队等并发槽位期间到了截止时间，程序没有运行。
    QueueTimedOut(Duration),
    /// 程序以非零码显式调用 `process.exit()`，或 `run` 工具的命令以非零码退出：按干净结束处理，
    /// 渲染成 `[exit N]`，不算错误。
    Exited(i64),
}

impl Execution {
    pub(crate) fn new(console: Collector, return_value: Option<ReturnValue>, outcome: Outcome) -> Self {
        Execution {
            console,
            return_value,
            outcome,
            queue_ms: 0,
            exec_ms: None,
            unclean: false,
            job_release_failed: false,
            pump_io_error: false,
            helpers: None,
            stash: None,
            fault: None,
        }
    }

    pub(crate) fn failed_with(msg: impl Into<String>, fault: Fault) -> Self {
        let mut exec = Self::new(Collector::default(), None, Outcome::Failed(msg.into()));
        exec.fault = Some(fault);
        exec
    }
}

/// 渲染好的工具结果与字节/裁剪/落盘指标。
pub struct Rendered {
    pub text: String,
    pub is_error: bool,
    pub raw_bytes: Option<u64>,
    pub returned_bytes: u64,
    pub truncated: bool,
    pub error_truncated: bool,
    pub spilled: bool,
    pub spill_truncated: bool,
    pub spill_failed: bool,
    pub return_truncated: bool,
}

/// `clamped`：被钳位的参数（`参数=实际值`），每项一行 `[clamped: ...]`。
/// `budget`：返回文本的 UTF-8 字节上限（已钳位的 `max_output_bytes`），标记行也计入。
pub fn render(exec: &Execution, clamped: &[String], budget: usize) -> Rendered {
    let mut stream = exec.console.clone();
    if let Some(ret) = &exec.return_value {
        stream.push_return(&ret.bytes);
    }
    let ret_cut = exec.return_value.as_ref().is_some_and(|r| r.truncated);
    let mut markers = Vec::new();
    let is_error = match &exec.outcome {
        Outcome::Completed => false,
        Outcome::Exited(code) => {
            markers.push(Marker::fixed(format!("[exit {code}]")));
            false
        }
        Outcome::Failed(msg) => {
            let text = if exec.fault.is_some_and(|f| f.kind.suggests_native_fallback()) {
                append_fallback_hint(msg)
            } else {
                msg.clone()
            };
            markers.push(Marker::error(&text));
            true
        }
        Outcome::TimedOut(d) => {
            markers.push(Marker::fixed(format!("[timeout after {}s]", secs(d))));
            true
        }
        Outcome::QueueTimedOut(d) => {
            markers.push(Marker::fixed(format!("[queue timeout after {}s]", secs(d))));
            true
        }
    };
    if ret_cut {
        // 与预览裁不裁剪无关，返回值被截断就注明
        markers.push(Marker::fixed(format!("[return value truncated at {} MiB]", config::HARD_CAP >> 20)));
    }
    markers.extend(clamped.iter().map(|c| Marker::fixed(format!("[clamped: {c}]"))));
    let (view, total, lines) = (stream.view(), stream.total(), stream.lines());
    let mut spill = SpillOutcome::default();
    let c = budget::compose(&view, total, lines, &markers, budget, || {
        let out = stream.close_spill();
        let note = Note { path: out.path.clone(), extras: out.extra.clone().into_iter().collect() };
        spill = out;
        note
    });
    let spilled = c.truncated && c.path_shown && spill.path.is_some();
    if !spilled {
        // 清洗后放得下：原样内联，不留落盘文件；路径连预算都放不下时文件也没人找得到，同样删掉
        stream.discard_spill();
    }
    let returned_bytes = c.text.len() as u64;
    Rendered {
        text: c.text,
        is_error,
        raw_bytes: Some(total),
        returned_bytes,
        truncated: c.truncated,
        error_truncated: c.error_truncated,
        spilled,
        spill_truncated: spilled && spill.cap_hit,
        spill_failed: c.truncated && spill.failed,
        return_truncated: ret_cut,
    }
}

/// 将 `; fallback: use native run_command` 插入首行主错误末尾、`（第 L 行）` 与 `\n<stderr>` 之前；
/// 首行已含 `run_command` 时不重复附加。
fn append_fallback_hint(msg: &str) -> String {
    let (first_line, rest) = match msg.find('\n') {
        Some(i) => (&msg[..i], &msg[i..]),
        None => (msg, ""),
    };
    if first_line.contains("run_command") {
        return msg.to_string();
    }
    if let Some(suffix) = budget::line_suffix(first_line) {
        let head = &first_line[..first_line.len() - suffix.len()];
        format!("{head}{}{suffix}{rest}", budget::FALLBACK_SUFFIX)
    } else {
        format!("{first_line}{}{rest}", budget::FALLBACK_SUFFIX)
    }
}

/// 标记里的秒数：整数写成 `120`，否则写成 `2.5`。
fn secs(d: &std::time::Duration) -> f64 {
    d.as_millis() as f64 / 1000.0
}

/// 参数错误等未执行程序就失败的情况：错误消息同样按预算截断（字符边界上）。
pub fn render_error(msg: &str, budget: usize) -> Rendered {
    let empty = Collector::default();
    let c = budget::compose(&empty.view(), 0, 0, &[Marker::error(msg)], budget, Note::default);
    let returned_bytes = c.text.len() as u64;
    Rendered {
        text: c.text,
        is_error: true,
        raw_bytes: None,
        returned_bytes,
        truncated: false,
        error_truncated: c.error_truncated,
        spilled: false,
        spill_truncated: false,
        spill_failed: false,
        return_truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use crate::config::doc_facts::{assert_number, thousands};

    /// README 里写的预算默认值和可调范围必须与常量一致。
    #[test]
    fn readme_budget_numbers_match_constants() {
        for doc in ["README.md", "README.zh-CN.md"] {
            for (name, value) in [
                ("BUDGET_DEFAULT", super::BUDGET_DEFAULT),
                ("BUDGET_MIN", super::BUDGET_MIN),
                ("BUDGET_MAX", super::BUDGET_MAX),
            ] {
                assert_number(doc, &format!("output::{name} (src/output/mod.rs)"), &thousands(value as u64), "");
            }
        }
    }

    #[test]
    fn render_error_metrics_report_none_raw_bytes_and_accurate_error_truncated() {
        let short = super::render_error("bad param", 512);
        assert!(short.is_error);
        assert_eq!(short.raw_bytes, None);
        assert_eq!(short.returned_bytes, short.text.len() as u64);
        assert!(!short.truncated);
        assert!(!short.error_truncated);
        assert!(!short.spilled);
        assert!(!short.spill_truncated);
        assert!(!short.spill_failed);
        assert!(!short.return_truncated);

        let long_msg = "x".repeat(1000);
        let long = super::render_error(&long_msg, 512);
        assert!(long.is_error);
        assert_eq!(long.raw_bytes, None);
        assert_eq!(long.returned_bytes, long.text.len() as u64);
        assert!(!long.truncated);
        assert!(long.error_truncated);
    }

    #[test]
    fn render_discards_spill_when_path_does_not_fit_tiny_budget() {
        let mut console = super::Collector::default();
        console.push(&b"abcdefghij\n".repeat(40));
        let exec = super::Execution::new(console, None, super::Outcome::Completed);
        // 预算只有 80 字节：放得下无路径截断标记，但放不下带落盘路径的标记，落盘文件会被主动删掉，spilled 必须为 false
        let r = super::render(&exec, &[], 80);
        assert!(r.truncated);
        assert!(!r.spilled);
        assert!(!r.spill_truncated);
        assert!(!r.spill_failed);
        assert_eq!(r.raw_bytes, Some(440));
        assert_eq!(r.returned_bytes, r.text.len() as u64);
    }

    #[test]
    fn append_fallback_hint_places_hint_before_line_and_stderr() {
        assert_eq!(
            super::append_fallback_hint("pwsh failed（第 1 行）"),
            "pwsh failed; fallback: use native run_command（第 1 行）"
        );
        assert_eq!(
            super::append_fallback_hint("runtime exited\nstderr details"),
            "runtime exited; fallback: use native run_command\nstderr details"
        );
        assert_eq!(super::append_fallback_hint("odd"), "odd; fallback: use native run_command");
        assert_eq!(
            super::append_fallback_hint("use run_command directly\nstderr details"),
            "use run_command directly\nstderr details"
        );
        assert!(super::FaultKind::ServerCwdFailed.suggests_native_fallback());
    }

    #[test]
    fn stash_faults_never_suggest_native_fallback() {
        use super::FaultKind as K;
        for kind in
            [K::StashInvalidKey, K::StashNotSerializable, K::StashQuotaExceeded, K::StashIoError, K::StashCorrupt]
        {
            assert!(!kind.suggests_native_fallback(), "{kind:?}");
        }
    }
}
