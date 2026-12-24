//! 结束判定：按元数据判定结束方式，决定干净放行还是终止 Job，并透传故障与辅助标志。

use super::job::JobGuard;
use super::payload::{self, MetaError, ReturnReadError, RunDir};
use super::pump::Pumped;
use crate::output::{self, Execution, Fault, FaultKind, FaultStage, Outcome};

/// 正常完成时放行 Job；发生过单条命令超时（元数据 `unclean`）时有意终止整个 Job。
/// 返回 `true` 仅表示尝试清除 `KILL_ON_JOB_CLOSE` 放行失败、回退为终止 Job。
fn release_unless_unclean(job: JobGuard, unclean: bool) -> bool {
    if unclean {
        drop(job);
        false
    } else {
        !job.release_clean()
    }
}

/// 将运行时上报的受控 `errorCode` 映射为精确 `(FaultKind, FaultStage)`；缺失或未知码宽容回退。
fn classify_runtime_error_code(code: Option<&str>) -> (FaultKind, FaultStage) {
    match code {
        Some("unsupported_payload_kind") => (FaultKind::UnsupportedPayloadKind, FaultStage::RuntimeExec),
        Some("runtime_internal_error") => (FaultKind::RuntimeInternalError, FaultStage::RuntimeExec),
        Some("return_write_failed") => (FaultKind::ReturnWriteFailed, FaultStage::RuntimeResult),
        Some("cmd_spawn_failed") => (FaultKind::CmdSpawnFailed, FaultStage::RuntimeHelper),
        Some("unattributed_uncaught") => (FaultKind::UnattributedUncaught, FaultStage::RuntimeExec),
        Some("pwsh_not_found") => (FaultKind::PwshNotFound, FaultStage::RuntimeHelper),
        Some("pwsh_spawn_failed") => (FaultKind::PwshSpawnFailed, FaultStage::RuntimeHelper),
        Some("bash_not_found") => (FaultKind::BashNotFound, FaultStage::RuntimeHelper),
        Some("bash_system_dir") => (FaultKind::BashSystemDir, FaultStage::RuntimeHelper),
        Some("bash_script_io_error") => (FaultKind::BashScriptIoError, FaultStage::RuntimeHelper),
        Some("bash_spawn_failed") => (FaultKind::BashSpawnFailed, FaultStage::RuntimeHelper),
        Some("js_syntax_error") => (FaultKind::JsSyntaxError, FaultStage::RuntimeCompile),
        Some("cmd_not_found_enoent") => (FaultKind::CmdNotFoundEnoent, FaultStage::RuntimeHelper),
        Some("cmd_not_executable_enoexec") => (FaultKind::CmdNotExecutableEnoexec, FaultStage::RuntimeHelper),
        Some("helper_cwd_not_found") => (FaultKind::HelperCwdNotFound, FaultStage::RuntimeHelper),
        Some("cmd_newline_in_args") => (FaultKind::CmdNewlineInArgs, FaultStage::RuntimeHelper),
        Some("pwsh_script_too_long") => (FaultKind::PwshScriptTooLong, FaultStage::RuntimeHelper),
        Some("helper_invalid_args") => (FaultKind::HelperInvalidArgs, FaultStage::RuntimeHelper),
        Some("stash_invalid_key") => (FaultKind::StashInvalidKey, FaultStage::RuntimeHelper),
        Some("stash_not_serializable") => (FaultKind::StashNotSerializable, FaultStage::RuntimeHelper),
        Some("stash_quota_exceeded") => (FaultKind::StashQuotaExceeded, FaultStage::RuntimeHelper),
        Some("stash_io_error") => (FaultKind::StashIoError, FaultStage::RuntimeHelper),
        Some("stash_corrupt") => (FaultKind::StashCorrupt, FaultStage::RuntimeHelper),
        Some("user_runtime_error") => (FaultKind::UserRuntimeError, FaultStage::RuntimeExec),
        _ => (FaultKind::RuntimeErrorUnclassified, FaultStage::RuntimeExec),
    }
}

/// 按元数据判定结束方式：只有读到"正常完成"且没发生过单条命令超时才干净结束（放行 Job），其余一律终止整个 Job。
/// 遵循"合法完成元数据且所声明返回文件可读时优先"原则：同时发生管道异常记入辅助标志 `pump_io_error`。
pub(super) fn finish(job: JobGuard, run: &RunDir, runtime: &std::path::Path, p: Pumped) -> Execution {
    let Pumped { mut console, stderr, exit_code, pump_error } = p;
    let has_pump_error = pump_error.is_some();
    // 成功结束时 Node 自身 stderr 上的内容（例如 stdio: 'inherit' 的子进程写的）附在 console 末尾、返回值之前，
    // 计入预算和落盘；失败时附在错误消息里（with_stderr）
    let completed = |console: &mut crate::output::Collector| {
        if !stderr.is_empty() {
            console.push(&stderr);
        }
    };
    let expected = env!("CARGO_PKG_VERSION");
    match payload::read_meta(run) {
        Ok(m) if m.runtime_version != expected => {
            drop(job);
            let found = if m.runtime_version.is_empty() { "unknown" } else { &m.runtime_version };
            let mut exec = Execution::new(
                console,
                None,
                Outcome::Failed(format!(
                    "runtime version mismatch: agy-ptc {expected} but {} is {found} (reinstall the plugin)",
                    runtime.display()
                )),
            );
            exec.pump_io_error = has_pump_error;
            exec.fault = Some(Fault::new(FaultKind::RuntimeVersionMismatch, FaultStage::MetaRead));
            exec
        }
        Ok(m) if m.status == "completed" && m.exit_code.is_some_and(|c| c != 0) => {
            let job_release_failed = release_unless_unclean(job, m.unclean);
            completed(&mut console);
            let mut exec = Execution::new(console, None, Outcome::Exited(m.exit_code.unwrap_or_default()));
            exec.unclean = m.unclean;
            exec.job_release_failed = job_release_failed;
            exec.pump_io_error = has_pump_error;
            exec.helpers = m.stats;
            exec.stash = m.stash;
            exec
        }
        Ok(m) if m.status == "completed" => {
            // 先读返回值再放行：声明了返回值却读不到，按结果缺失或读失败处理（不干净结束）
            let return_value = if m.has_return {
                match payload::read_return(run, m.return_truncated) {
                    Ok(rv) => Some(rv),
                    Err(err) => {
                        drop(job);
                        let msg = "the program's return value file is missing or unreadable (result incomplete)";
                        let (kind, os_error) = match err {
                            ReturnReadError::Missing { os_error } => (FaultKind::ReturnFileMissing, os_error),
                            ReturnReadError::ReadFailed { os_error } => (FaultKind::ReturnReadFailed, os_error),
                        };
                        let mut exec = Execution::new(console, None, Outcome::Failed(with_stderr(msg.into(), &stderr)));
                        exec.unclean = m.unclean;
                        exec.pump_io_error = has_pump_error;
                        exec.helpers = m.stats;
                        exec.stash = m.stash;
                        exec.fault = Some(Fault::new(kind, FaultStage::ReturnRead).with_os_error(os_error));
                        return exec;
                    }
                }
            } else {
                None
            };
            let job_release_failed = release_unless_unclean(job, m.unclean);
            completed(&mut console);
            let mut exec = Execution::new(console, return_value, Outcome::Completed);
            exec.unclean = m.unclean;
            exec.job_release_failed = job_release_failed;
            exec.pump_io_error = has_pump_error;
            exec.helpers = m.stats;
            exec.stash = m.stash;
            exec
        }
        Ok(m) => {
            drop(job);
            let error_line = m.line.and_then(|n| u32::try_from(n).ok());
            let fault = match m.status.as_str() {
                "unfinished" => {
                    Fault::new(FaultKind::ProgramUnfinished, FaultStage::RuntimeExec).with_error_line(error_line)
                }
                "error" => {
                    let (kind, stage) = classify_runtime_error_code(m.error_code.as_deref());
                    let mut fault = Fault::new(kind, stage).with_error_line(error_line);
                    // 子码只跟 `user_runtime_error` 走，其他主码夹带的一律忽略
                    if kind == FaultKind::UserRuntimeError {
                        fault.error_subcode = m.error_subcode;
                    }
                    fault
                }
                _ => Fault::new(FaultKind::MetaUnknownStatus, FaultStage::MetaRead),
            };
            let mut msg = m.message.unwrap_or(m.status);
            if let Some(line) = m.line {
                output::push_line(&mut msg, line);
            }
            let mut exec = Execution::new(console, None, Outcome::Failed(with_stderr(msg, &stderr)));
            exec.unclean = m.unclean;
            exec.pump_io_error = has_pump_error;
            exec.helpers = m.stats;
            exec.stash = m.stash;
            exec.fault = Some(fault);
            exec
        }
        Err(meta_err) => {
            drop(job);
            let msg = format!(
                "node exited without completing the program (exit code {})",
                exit_code.map_or("unknown".into(), |c| c.to_string())
            );
            let mut exec = Execution::new(console, None, Outcome::Failed(with_stderr(msg, &stderr)));
            match meta_err {
                MetaError::Corrupt => {
                    exec.pump_io_error = has_pump_error;
                    exec.fault = Some(Fault::new(FaultKind::MetaCorrupt, FaultStage::MetaRead));
                }
                MetaError::ReadFailed { os_error } => {
                    exec.pump_io_error = has_pump_error;
                    exec.fault =
                        Some(Fault::new(FaultKind::MetaReadFailed, FaultStage::MetaRead).with_os_error(os_error));
                }
                MetaError::Missing { os_error } => {
                    if let Some(pe) = pump_error {
                        exec.fault = Some(Fault::new(pe.kind, FaultStage::Pump).with_os_error(pe.os_error));
                    } else {
                        exec.fault =
                            Some(Fault::new(FaultKind::MetaMissing, FaultStage::MetaRead).with_os_error(os_error));
                    }
                }
            }
            exec
        }
    }
}

/// 错误结果附上非空的 Node stderr（spec 1.3）。放在消息和行号之后：超出预算时先截掉的是诊断的结尾。
fn with_stderr(mut msg: String, stderr: &[u8]) -> String {
    let diag = String::from_utf8_lossy(stderr);
    if !diag.trim().is_empty() {
        msg.push('\n');
        msg.push_str(diag.trim_end());
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_error_code_classification_covers_all_codes_and_fallback() {
        let cases = [
            ("unsupported_payload_kind", FaultKind::UnsupportedPayloadKind, FaultStage::RuntimeExec),
            ("runtime_internal_error", FaultKind::RuntimeInternalError, FaultStage::RuntimeExec),
            ("return_write_failed", FaultKind::ReturnWriteFailed, FaultStage::RuntimeResult),
            ("cmd_spawn_failed", FaultKind::CmdSpawnFailed, FaultStage::RuntimeHelper),
            ("unattributed_uncaught", FaultKind::UnattributedUncaught, FaultStage::RuntimeExec),
            ("pwsh_not_found", FaultKind::PwshNotFound, FaultStage::RuntimeHelper),
            ("pwsh_spawn_failed", FaultKind::PwshSpawnFailed, FaultStage::RuntimeHelper),
            ("bash_not_found", FaultKind::BashNotFound, FaultStage::RuntimeHelper),
            ("bash_system_dir", FaultKind::BashSystemDir, FaultStage::RuntimeHelper),
            ("bash_script_io_error", FaultKind::BashScriptIoError, FaultStage::RuntimeHelper),
            ("bash_spawn_failed", FaultKind::BashSpawnFailed, FaultStage::RuntimeHelper),
            ("js_syntax_error", FaultKind::JsSyntaxError, FaultStage::RuntimeCompile),
            ("cmd_not_found_enoent", FaultKind::CmdNotFoundEnoent, FaultStage::RuntimeHelper),
            ("cmd_not_executable_enoexec", FaultKind::CmdNotExecutableEnoexec, FaultStage::RuntimeHelper),
            ("helper_cwd_not_found", FaultKind::HelperCwdNotFound, FaultStage::RuntimeHelper),
            ("cmd_newline_in_args", FaultKind::CmdNewlineInArgs, FaultStage::RuntimeHelper),
            ("pwsh_script_too_long", FaultKind::PwshScriptTooLong, FaultStage::RuntimeHelper),
            ("helper_invalid_args", FaultKind::HelperInvalidArgs, FaultStage::RuntimeHelper),
            ("stash_invalid_key", FaultKind::StashInvalidKey, FaultStage::RuntimeHelper),
            ("stash_not_serializable", FaultKind::StashNotSerializable, FaultStage::RuntimeHelper),
            ("stash_quota_exceeded", FaultKind::StashQuotaExceeded, FaultStage::RuntimeHelper),
            ("stash_io_error", FaultKind::StashIoError, FaultStage::RuntimeHelper),
            ("stash_corrupt", FaultKind::StashCorrupt, FaultStage::RuntimeHelper),
            ("user_runtime_error", FaultKind::UserRuntimeError, FaultStage::RuntimeExec),
        ];
        for (code, kind, stage) in cases {
            assert_eq!(classify_runtime_error_code(Some(code)), (kind, stage), "{code}");
        }
        assert_eq!(classify_runtime_error_code(None), (FaultKind::RuntimeErrorUnclassified, FaultStage::RuntimeExec));
        assert_eq!(
            classify_runtime_error_code(Some("unknown_future_code")),
            (FaultKind::RuntimeErrorUnclassified, FaultStage::RuntimeExec)
        );
    }
}
