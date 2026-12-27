//! ServerHandler：握手信息、tools/list、tools/call 分发。

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
};

use super::tools;
use crate::{config, output, stats, supervisor};

pub struct Ptc {
    supervisor: supervisor::Supervisor,
    stats: stats::StatsWriter,
}

impl Ptc {
    pub fn new(stats: stats::StatsWriter, stash: Arc<supervisor::SessionStashOwner>) -> Self {
        Ptc { supervisor: supervisor::Supervisor::with_stash(stash), stats }
    }
}

fn text_result(text: String, is_error: bool) -> CallToolResult {
    let content = vec![ContentBlock::text(text)];
    if is_error { CallToolResult::error(content) } else { CallToolResult::success(content) }
}

fn count_lines(s: &str) -> u64 {
    if s.is_empty() { 0 } else { s.lines().count() as u64 }
}

fn raw_abs_cwd_name(args: &rmcp::model::JsonObject) -> Option<String> {
    let raw = args.get("cwd").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())?;
    let path = Path::new(raw);
    path.is_absolute().then(|| stats::record::format_cwd_name(path)).flatten()
}

fn raw_argv_exe(args: &rmcp::model::JsonObject) -> Option<String> {
    let first = args.get("argv")?.as_array()?.first()?.as_str()?;
    (!first.is_empty()).then(|| stats::record::normalize_exe(first).to_string())
}

fn raw_input_preview(tool: stats::Tool, args: &rmcp::model::JsonObject) -> Option<String> {
    match tool {
        stats::Tool::RunCode => {
            args.get("code").and_then(serde_json::Value::as_str).and_then(stats::record::format_input_preview)
        }
        stats::Tool::Run => {
            let arr = args.get("argv")?.as_array()?;
            let joined = arr.iter().filter_map(serde_json::Value::as_str).collect::<Vec<_>>().join(" ");
            stats::record::format_input_preview(&joined)
        }
        stats::Tool::Unknown => None,
    }
}

impl ServerHandler for Ptc {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("agy-ptc", env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        _r: Option<PaginatedRequestParams>,
        _c: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools::list()))
    }

    async fn call_tool(
        &self,
        req: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let ts = stats::time::UtcTimestamp::now().format_rfc3339();
        let started = Instant::now();
        let build = stats::build_id().to_string();
        let capture_context = config::stats_capture_context();
        let args = req.arguments.unwrap_or_default();

        // 两个工具只在参数解析上不同，之后走同一条执行与渲染路径
        let (tool, parsed) = match req.name.as_ref() {
            tools::RUN_CODE => (stats::Tool::RunCode, tools::parse_run_code(&args)),
            tools::RUN => (stats::Tool::Run, tools::parse_run(&args)),
            other => {
                let err_msg = format!("unknown tool {other}");
                let mut rec = stats::CallRecord::new_minimal(
                    ts,
                    build,
                    stats::Tool::Unknown,
                    stats::Outcome::UnknownTool,
                    stats::Blame::CallerMisuse,
                    started.elapsed().as_millis() as u64,
                );
                rec.error_code = Some("unknown_tool".into());
                rec.stage = Some(stats::Stage::McpParse);
                if capture_context && rec.should_capture_context() {
                    rec.cwd_name = raw_abs_cwd_name(&args);
                    rec.error_head = stats::record::format_error_head(&err_msg);
                    rec.input_preview = stats::record::format_input_preview(other);
                }
                self.stats.try_send(rec);
                return Err(McpError::invalid_params(err_msg, None));
            }
        };

        let tools::Parsed { request, clamped, budget } = match parsed {
            Err(msg) => {
                let r = output::render_error(&msg, tools::error_budget(&args));
                let mut rec = stats::CallRecord::new_minimal(
                    ts,
                    build,
                    tool,
                    stats::Outcome::InvalidParams,
                    stats::Blame::CallerMisuse,
                    started.elapsed().as_millis() as u64,
                );
                rec.error_code = Some("invalid_params".into());
                rec.stage = Some(stats::Stage::McpParse);
                rec.raw_bytes = r.raw_bytes;
                rec.returned_bytes = Some(r.returned_bytes);
                rec.error_truncated = r.error_truncated;
                rec.env_keys =
                    args.get("env").and_then(serde_json::Value::as_object).map(|o| o.len() as u64).filter(|&n| n > 0);
                if tool == stats::Tool::Run {
                    rec.exe = raw_argv_exe(&args);
                }
                if capture_context && rec.should_capture_context() {
                    rec.cwd_name = raw_abs_cwd_name(&args);
                    rec.error_head = stats::record::format_error_head(&msg);
                    rec.input_preview = raw_input_preview(tool, &args);
                }
                self.stats.try_send(rec);
                return Ok(text_result(r.text, r.is_error).into());
            }
            Ok(p) => p,
        };

        let env_keys = (!request.env.is_empty()).then_some(request.env.len() as u64);
        let (exe, code_bytes, code_lines) = match &request.task {
            supervisor::Task::Code(code) => (None, Some(code.len() as u64), Some(count_lines(code))),
            supervisor::Task::Argv(argv) => {
                let label = argv.first().map(|a| stats::record::normalize_exe(a).to_string());
                (label, None, None)
            }
        };
        let (dbg_cwd_name, dbg_input_preview) = if capture_context {
            let cwd_name = request.cwd.as_deref().and_then(stats::record::format_cwd_name);
            let preview = match &request.task {
                supervisor::Task::Code(code) => stats::record::format_input_preview(code),
                supervisor::Task::Argv(argv) => stats::record::format_input_preview(&argv.join(" ")),
            };
            (cwd_name, preview)
        } else {
            (None, None)
        };

        // 先在独立作用域里等待取消或执行结果：取消分支必须先退出作用域（销毁执行 future、
        // 释放并发槽位并触发 Job 杀树），再非阻塞提交统计记录（spec 6）。
        let maybe_exec = {
            tokio::select! {
                biased;
                _ = ctx.ct.cancelled() => None,
                exec = self.supervisor.execute(request) => Some(exec),
            }
        };

        let Some(exec) = maybe_exec else {
            let mut rec = stats::CallRecord::new_minimal(
                ts,
                build,
                tool,
                stats::Outcome::Cancelled,
                stats::Blame::WorkloadLimit,
                started.elapsed().as_millis() as u64,
            );
            rec.error_code = Some("cancelled".into());
            rec.stage = Some(stats::Stage::Pump);
            rec.env_keys = env_keys;
            rec.exe = exe;
            rec.code_bytes = code_bytes;
            rec.code_lines = code_lines;
            rec.clamped = clamped;
            if capture_context && rec.should_capture_context() {
                rec.cwd_name = dbg_cwd_name;
                rec.error_head = Some("cancelled".into());
                rec.input_preview = dbg_input_preview;
            }
            self.stats.try_send(rec);
            return Ok(CallToolResult::error(vec![]).into());
        };

        let r = output::render(&exec, &clamped, budget);
        let (outcome, blame, error_code, stage, confidence, os_error, exit_code, error_line) = match &exec.outcome {
            output::Outcome::Completed => {
                (stats::Outcome::Completed, stats::Blame::Ok, None, None, None, None, None, None)
            }
            output::Outcome::Exited(code) => {
                (stats::Outcome::Exited, stats::Blame::Ok, None, None, None, None, (*code != 0).then_some(*code), None)
            }
            output::Outcome::TimedOut(_) => {
                let stage = exec.fault.map(|f| map_stage(f.stage)).unwrap_or(stats::Stage::Pump);
                (
                    stats::Outcome::Timeout,
                    stats::Blame::WorkloadLimit,
                    Some("timeout"),
                    Some(stage),
                    None,
                    None,
                    None,
                    None,
                )
            }
            output::Outcome::QueueTimedOut(_) => (
                stats::Outcome::QueueTimeout,
                stats::Blame::WorkloadLimit,
                Some("queue_timeout"),
                Some(stats::Stage::Queue),
                None,
                None,
                None,
                None,
            ),
            output::Outcome::Failed(_) => {
                let fault = exec.fault.unwrap_or_else(|| {
                    output::Fault::new(output::FaultKind::RuntimeErrorUnclassified, output::FaultStage::RuntimeExec)
                });
                let (blame, code, conf) = map_fault_kind(fault.kind);
                (
                    stats::Outcome::Failed,
                    blame,
                    Some(code),
                    Some(map_stage(fault.stage)),
                    conf,
                    fault.os_error,
                    None,
                    fault.error_line,
                )
            }
        };

        let mut rec =
            stats::CallRecord::new_minimal(ts, build, tool, outcome, blame, started.elapsed().as_millis() as u64);
        rec.error_code = error_code.map(str::to_string);
        rec.error_subcode = exec.fault.and_then(|f| f.error_subcode).map(map_error_subcode);
        rec.stage = stage;
        rec.confidence = confidence;
        rec.os_error = os_error;
        rec.exit_code = exit_code;
        rec.queue_ms = Some(exec.queue_ms);
        rec.exec_ms = exec.exec_ms;
        rec.raw_bytes = r.raw_bytes;
        rec.returned_bytes = Some(r.returned_bytes);
        rec.truncated = r.truncated;
        rec.error_truncated = r.error_truncated;
        rec.spilled = r.spilled;
        rec.spill_truncated = r.spill_truncated;
        rec.spill_failed = r.spill_failed;
        rec.return_truncated = r.return_truncated;
        rec.unclean = exec.unclean;
        rec.job_release_failed = exec.job_release_failed;
        rec.pump_io_error = exec.pump_io_error;
        rec.env_keys = env_keys;
        rec.exe = exe;
        rec.code_bytes = code_bytes;
        rec.code_lines = code_lines;
        rec.helpers = if tool == stats::Tool::RunCode { exec.helpers.map(map_helpers) } else { None };
        rec.stash = exec.stash.map(map_stash);
        rec.error_line = error_line;
        rec.clamped = clamped;
        if capture_context && rec.should_capture_context() {
            rec.cwd_name = dbg_cwd_name;
            rec.error_head = match &exec.outcome {
                output::Outcome::Failed(msg) => stats::record::format_error_head(msg),
                _ => stats::record::format_error_head(&r.text),
            };
            rec.input_preview = dbg_input_preview;
        }
        self.stats.try_send(rec);

        Ok(text_result(r.text, r.is_error).into())
    }
}

fn map_stage(stage: output::FaultStage) -> stats::Stage {
    match stage {
        output::FaultStage::Queue => stats::Stage::Queue,
        output::FaultStage::NodeProbe => stats::Stage::NodeProbe,
        output::FaultStage::RuntimeLocate => stats::Stage::RuntimeLocate,
        output::FaultStage::CwdResolve => stats::Stage::CwdResolve,
        output::FaultStage::Spawn => stats::Stage::Spawn,
        output::FaultStage::Pump => stats::Stage::Pump,
        output::FaultStage::MetaRead => stats::Stage::MetaRead,
        output::FaultStage::ReturnRead => stats::Stage::ReturnRead,
        output::FaultStage::RuntimeCompile => stats::Stage::RuntimeCompile,
        output::FaultStage::RuntimeExec => stats::Stage::RuntimeExec,
        output::FaultStage::RuntimeHelper => stats::Stage::RuntimeHelper,
        output::FaultStage::RuntimeResult => stats::Stage::RuntimeResult,
        output::FaultStage::Render => stats::Stage::Render,
    }
}

fn map_helpers(h: output::HelperStats) -> stats::HelperStats {
    stats::HelperStats {
        run: h.run,
        pwsh: h.pwsh,
        bash: h.bash,
        non_zero: h.non_zero,
        spawn_error: h.spawn_error,
        timed_out: h.timed_out,
        truncated: h.truncated,
        helper_bytes: h.helper_bytes,
        queued: h.queued,
        peak_concurrency: h.peak_concurrency,
    }
}

fn map_stash(s: output::StashStats) -> stats::StashStats {
    stats::StashStats { writes: s.writes, reads: s.reads, hits: s.hits, deletes: s.deletes }
}

fn map_error_subcode(sub: output::ErrorSubcode) -> stats::ErrorSubcode {
    use output::ErrorSubcode as O;
    use stats::ErrorSubcode as S;
    match sub {
        O::ModuleNotFound => S::ModuleNotFound,
        O::FsError => S::FsError,
        O::AssertionError => S::AssertionError,
        O::ChildProcessError => S::ChildProcessError,
        O::SyntaxError => S::SyntaxError,
        O::TypeError => S::TypeError,
        O::ReferenceError => S::ReferenceError,
        O::RangeError => S::RangeError,
        O::ThrownError => S::ThrownError,
        O::Other => S::Other,
    }
}

/// 将 `output::FaultKind` 精确映射到 6 类 `Blame`、受控 `error_code` 与证据强度 `Confidence`（Spec §3）。
fn map_fault_kind(kind: output::FaultKind) -> (stats::Blame, &'static str, Option<stats::Confidence>) {
    use output::FaultKind as K;
    use stats::{Blame as B, Confidence as C};
    match kind {
        // plugin_defect (confirmed)
        K::UnsupportedPayloadKind => (B::PluginDefect, "unsupported_payload_kind", Some(C::Confirmed)),
        K::RuntimeVersionMismatch => (B::PluginDefect, "runtime_version_mismatch", Some(C::Confirmed)),
        K::RuntimeMissingDefault => (B::PluginDefect, "runtime_missing_default", Some(C::Confirmed)),
        K::MetaCorrupt => (B::PluginDefect, "meta_corrupt", Some(C::Confirmed)),
        K::MetaUnknownStatus => (B::PluginDefect, "meta_unknown_status", Some(C::Confirmed)),
        K::ReturnFileMissing => (B::PluginDefect, "return_file_missing", Some(C::Confirmed)),
        K::PumpThreadPanic => (B::PluginDefect, "pump_thread_panic", Some(C::Confirmed)),
        K::RuntimeInternalError => (B::PluginDefect, "runtime_internal_error", Some(C::Confirmed)),

        // plugin_defect (suspect)
        K::MetaMissing => (B::PluginDefect, "meta_missing", Some(C::Suspect)),
        K::MetaReadFailed => (B::PluginDefect, "meta_read_failed", Some(C::Suspect)),
        K::ReturnWriteFailed => (B::PluginDefect, "return_write_failed", Some(C::Suspect)),
        K::ReturnReadFailed => (B::PluginDefect, "return_read_failed", Some(C::Suspect)),
        K::RuntimeErrorUnclassified => (B::PluginDefect, "runtime_error_unclassified", Some(C::Suspect)),
        K::NodeProbeJobFailed => (B::PluginDefect, "node_probe_job_failed", Some(C::Suspect)),
        K::NodeProbeSpawnFailed => (B::PluginDefect, "node_probe_spawn_failed", Some(C::Suspect)),
        K::NodeProbeReadFailed => (B::PluginDefect, "node_probe_read_failed", Some(C::Suspect)),
        K::NodeProbeWaitFailed => (B::PluginDefect, "node_probe_wait_failed", Some(C::Suspect)),
        K::CurrentExeFailed => (B::PluginDefect, "current_exe_failed", Some(C::Suspect)),
        K::RunDirCreateFailed => (B::PluginDefect, "run_dir_create_failed", Some(C::Suspect)),
        K::JobCreateFailed => (B::PluginDefect, "job_create_failed", Some(C::Suspect)),
        K::PipeCreateFailed => (B::PluginDefect, "pipe_create_failed", Some(C::Suspect)),
        K::ProcAttrFailed => (B::PluginDefect, "proc_attr_failed", Some(C::Suspect)),
        K::NodeSpawnFailed => (B::PluginDefect, "node_spawn_failed", Some(C::Suspect)),
        K::PumpStdinWriteFailed => (B::PluginDefect, "pump_stdin_write_failed", Some(C::Suspect)),
        K::PumpPipeReadFailed => (B::PluginDefect, "pump_pipe_read_failed", Some(C::Suspect)),
        K::PumpWaitFailed => (B::PluginDefect, "pump_wait_failed", Some(C::Suspect)),
        K::CmdSpawnFailed => (B::PluginDefect, "cmd_spawn_failed", Some(C::Suspect)),
        K::UnattributedUncaught => (B::PluginDefect, "unattributed_uncaught", Some(C::Suspect)),
        K::StashCorrupt => (B::PluginDefect, "stash_corrupt", Some(C::Suspect)),

        // env_setup
        K::NodeNotFound => (B::EnvSetup, "node_not_found", None),
        K::NodeVersionTooOld => (B::EnvSetup, "node_version_too_old", None),
        K::NodeVersionUnparseable => (B::EnvSetup, "node_version_unparseable", None),
        K::NodeProbeTimeout => (B::EnvSetup, "node_probe_timeout", None),
        K::RuntimeOverrideMissing => (B::EnvSetup, "runtime_override_missing", None),
        K::ServerCwdFailed => (B::EnvSetup, "server_cwd_failed", None),
        K::PwshNotFound => (B::EnvSetup, "pwsh_not_found", None),
        K::PwshSpawnFailed => (B::EnvSetup, "pwsh_spawn_failed", None),
        K::BashNotFound => (B::EnvSetup, "bash_not_found", None),
        K::BashSystemDir => (B::EnvSetup, "bash_system_dir", None),
        K::BashScriptIoError => (B::EnvSetup, "bash_script_io_error", None),
        K::BashSpawnFailed => (B::EnvSetup, "bash_spawn_failed", None),
        K::StashIoError => (B::EnvSetup, "stash_io_error", None),

        // caller_misuse
        K::CwdNotFound => (B::CallerMisuse, "cwd_not_found", None),
        K::JsSyntaxError => (B::CallerMisuse, "js_syntax_error", None),
        K::CmdNotFoundEnoent => (B::CallerMisuse, "cmd_not_found_enoent", None),
        K::CmdNotExecutableEnoexec => (B::CallerMisuse, "cmd_not_executable_enoexec", None),
        K::HelperCwdNotFound => (B::CallerMisuse, "helper_cwd_not_found", None),
        K::CmdNewlineInArgs => (B::CallerMisuse, "cmd_newline_in_args", None),
        K::PwshScriptTooLong => (B::CallerMisuse, "pwsh_script_too_long", None),
        K::HelperInvalidArgs => (B::CallerMisuse, "helper_invalid_args", None),
        K::StashInvalidKey => (B::CallerMisuse, "stash_invalid_key", None),
        K::StashNotSerializable => (B::CallerMisuse, "stash_not_serializable", None),
        K::StashQuotaExceeded => (B::CallerMisuse, "stash_quota_exceeded", None),
        K::ProgramUnfinished => (B::CallerMisuse, "program_unfinished", None),

        // caller_code_error
        K::UserRuntimeError => (B::CallerCodeError, "user_runtime_error", None),

        // workload_limit
        K::Timeout => (B::WorkloadLimit, "timeout", None),
        K::QueueTimeout => (B::WorkloadLimit, "queue_timeout", None),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn fault_kind_mapping_covers_all_variants_with_unique_codes_and_valid_confidence() {
        use output::FaultKind as K;
        use stats::{Blame as B, Confidence as C};

        let all = [
            // plugin_defect confirmed (8)
            (K::UnsupportedPayloadKind, B::PluginDefect, "unsupported_payload_kind", Some(C::Confirmed)),
            (K::RuntimeVersionMismatch, B::PluginDefect, "runtime_version_mismatch", Some(C::Confirmed)),
            (K::RuntimeMissingDefault, B::PluginDefect, "runtime_missing_default", Some(C::Confirmed)),
            (K::MetaCorrupt, B::PluginDefect, "meta_corrupt", Some(C::Confirmed)),
            (K::MetaUnknownStatus, B::PluginDefect, "meta_unknown_status", Some(C::Confirmed)),
            (K::ReturnFileMissing, B::PluginDefect, "return_file_missing", Some(C::Confirmed)),
            (K::PumpThreadPanic, B::PluginDefect, "pump_thread_panic", Some(C::Confirmed)),
            (K::RuntimeInternalError, B::PluginDefect, "runtime_internal_error", Some(C::Confirmed)),
            // plugin_defect suspect (21)
            (K::MetaMissing, B::PluginDefect, "meta_missing", Some(C::Suspect)),
            (K::MetaReadFailed, B::PluginDefect, "meta_read_failed", Some(C::Suspect)),
            (K::ReturnWriteFailed, B::PluginDefect, "return_write_failed", Some(C::Suspect)),
            (K::ReturnReadFailed, B::PluginDefect, "return_read_failed", Some(C::Suspect)),
            (K::RuntimeErrorUnclassified, B::PluginDefect, "runtime_error_unclassified", Some(C::Suspect)),
            (K::NodeProbeJobFailed, B::PluginDefect, "node_probe_job_failed", Some(C::Suspect)),
            (K::NodeProbeSpawnFailed, B::PluginDefect, "node_probe_spawn_failed", Some(C::Suspect)),
            (K::NodeProbeReadFailed, B::PluginDefect, "node_probe_read_failed", Some(C::Suspect)),
            (K::NodeProbeWaitFailed, B::PluginDefect, "node_probe_wait_failed", Some(C::Suspect)),
            (K::CurrentExeFailed, B::PluginDefect, "current_exe_failed", Some(C::Suspect)),
            (K::RunDirCreateFailed, B::PluginDefect, "run_dir_create_failed", Some(C::Suspect)),
            (K::JobCreateFailed, B::PluginDefect, "job_create_failed", Some(C::Suspect)),
            (K::PipeCreateFailed, B::PluginDefect, "pipe_create_failed", Some(C::Suspect)),
            (K::ProcAttrFailed, B::PluginDefect, "proc_attr_failed", Some(C::Suspect)),
            (K::NodeSpawnFailed, B::PluginDefect, "node_spawn_failed", Some(C::Suspect)),
            (K::PumpStdinWriteFailed, B::PluginDefect, "pump_stdin_write_failed", Some(C::Suspect)),
            (K::PumpPipeReadFailed, B::PluginDefect, "pump_pipe_read_failed", Some(C::Suspect)),
            (K::PumpWaitFailed, B::PluginDefect, "pump_wait_failed", Some(C::Suspect)),
            (K::CmdSpawnFailed, B::PluginDefect, "cmd_spawn_failed", Some(C::Suspect)),
            (K::UnattributedUncaught, B::PluginDefect, "unattributed_uncaught", Some(C::Suspect)),
            (K::StashCorrupt, B::PluginDefect, "stash_corrupt", Some(C::Suspect)),
            // env_setup (13)
            (K::NodeNotFound, B::EnvSetup, "node_not_found", None),
            (K::NodeVersionTooOld, B::EnvSetup, "node_version_too_old", None),
            (K::NodeVersionUnparseable, B::EnvSetup, "node_version_unparseable", None),
            (K::NodeProbeTimeout, B::EnvSetup, "node_probe_timeout", None),
            (K::RuntimeOverrideMissing, B::EnvSetup, "runtime_override_missing", None),
            (K::ServerCwdFailed, B::EnvSetup, "server_cwd_failed", None),
            (K::PwshNotFound, B::EnvSetup, "pwsh_not_found", None),
            (K::PwshSpawnFailed, B::EnvSetup, "pwsh_spawn_failed", None),
            (K::BashNotFound, B::EnvSetup, "bash_not_found", None),
            (K::BashSystemDir, B::EnvSetup, "bash_system_dir", None),
            (K::BashScriptIoError, B::EnvSetup, "bash_script_io_error", None),
            (K::BashSpawnFailed, B::EnvSetup, "bash_spawn_failed", None),
            (K::StashIoError, B::EnvSetup, "stash_io_error", None),
            // caller_misuse (12)
            (K::CwdNotFound, B::CallerMisuse, "cwd_not_found", None),
            (K::JsSyntaxError, B::CallerMisuse, "js_syntax_error", None),
            (K::CmdNotFoundEnoent, B::CallerMisuse, "cmd_not_found_enoent", None),
            (K::CmdNotExecutableEnoexec, B::CallerMisuse, "cmd_not_executable_enoexec", None),
            (K::HelperCwdNotFound, B::CallerMisuse, "helper_cwd_not_found", None),
            (K::CmdNewlineInArgs, B::CallerMisuse, "cmd_newline_in_args", None),
            (K::PwshScriptTooLong, B::CallerMisuse, "pwsh_script_too_long", None),
            (K::HelperInvalidArgs, B::CallerMisuse, "helper_invalid_args", None),
            (K::StashInvalidKey, B::CallerMisuse, "stash_invalid_key", None),
            (K::StashNotSerializable, B::CallerMisuse, "stash_not_serializable", None),
            (K::StashQuotaExceeded, B::CallerMisuse, "stash_quota_exceeded", None),
            (K::ProgramUnfinished, B::CallerMisuse, "program_unfinished", None),
            // caller_code_error (1)
            (K::UserRuntimeError, B::CallerCodeError, "user_runtime_error", None),
            // workload_limit (2)
            (K::Timeout, B::WorkloadLimit, "timeout", None),
            (K::QueueTimeout, B::WorkloadLimit, "queue_timeout", None),
        ];
        assert_eq!(all.len(), 57);
        let mut codes = HashSet::new();
        for (kind, exp_blame, exp_code, exp_conf) in all {
            let (blame, code, conf) = map_fault_kind(kind);
            assert_eq!((blame, code, conf), (exp_blame, exp_code, exp_conf), "{kind:?}");
            assert!(codes.insert(code), "duplicate error_code: {code}");
            assert_eq!(blame == B::PluginDefect, conf.is_some(), "{kind:?}");
        }
    }

    #[test]
    fn fault_stage_mapping_covers_all_stages() {
        use output::FaultStage as FS;
        use stats::Stage as S;
        for (fs, s) in [
            (FS::Queue, S::Queue),
            (FS::NodeProbe, S::NodeProbe),
            (FS::RuntimeLocate, S::RuntimeLocate),
            (FS::CwdResolve, S::CwdResolve),
            (FS::Spawn, S::Spawn),
            (FS::Pump, S::Pump),
            (FS::MetaRead, S::MetaRead),
            (FS::ReturnRead, S::ReturnRead),
            (FS::RuntimeCompile, S::RuntimeCompile),
            (FS::RuntimeExec, S::RuntimeExec),
            (FS::RuntimeHelper, S::RuntimeHelper),
            (FS::RuntimeResult, S::RuntimeResult),
            (FS::Render, S::Render),
        ] {
            assert_eq!(map_stage(fs), s);
        }
    }
}
