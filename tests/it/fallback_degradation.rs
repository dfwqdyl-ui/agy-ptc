//! P0 异常降级集成测试：环境/基础设施故障附加原生回退指引，用户错误不附加，超时后会话保持健康。
use crate::common;

use std::path::PathBuf;

use serde_json::json;

use common::{Client, Handshake, Spawn};

const FALLBACK_HINT: &str = "fallback: use native run_command";

#[test]
fn missing_node_suggests_native_fallback_and_keeps_server_alive() {
    let missing = common::test_temp_dir("fb-nonode").join("node.exe");
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_NODE", missing.to_string_lossy()));
        let (text, is_error) = c.run_code("return 1");
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(text.contains(FALLBACK_HINT), "{h:?}: missing fallback hint in {text}");
        let list = c.list();
        assert!(
            list["result"]["tools"].as_array().is_some_and(|t| !t.is_empty()),
            "{h:?}: server unresponsive: {list}"
        );
    }
}

#[test]
fn missing_runtime_suggests_native_fallback() {
    let missing = common::test_temp_dir("fb-nort").join("agy-ptc-runtime.cjs");
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_RUNTIME", missing.to_string_lossy()));
        let (text, is_error) = c.run_code("return 1");
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(text.contains(FALLBACK_HINT), "{h:?}: missing fallback hint in {text}");
    }
}

#[test]
fn missing_pwsh_and_system_dir_bash_suggest_native_fallback() {
    let missing_pwsh = common::test_temp_dir("fb-nopwsh").join("pwsh.exe");
    let sys_bash = std::env::var("SystemRoot")
        .map_or_else(|_| PathBuf::from(r"C:\Windows"), PathBuf::from)
        .join("System32")
        .join("bash.exe");
    for &h in Handshake::matrix() {
        let mut c_pwsh = Client::connect_with(h, Spawn::default().env("AGY_PTC_PWSH", missing_pwsh.to_string_lossy()));
        let (text, is_error) = c_pwsh.run_code(r#"await pwsh("Write-Output 1")"#);
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(text.contains(FALLBACK_HINT), "{h:?}: missing fallback hint for pwsh in {text}");

        let mut c_bash = Client::connect_with(h, Spawn::default().env("AGY_PTC_BASH", sys_bash.to_string_lossy()));
        let (text, is_error) = c_bash.run_code(r#"await bash("echo 1")"#);
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(text.contains(FALLBACK_HINT), "{h:?}: missing fallback hint for bash in {text}");
    }
}

#[test]
fn user_syntax_error_and_missing_command_do_not_suggest_native_fallback() {
    let cwd = common::repo_root().to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);

        let (text, is_error) = c.run_code("const x = ;");
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(!text.contains(FALLBACK_HINT), "{h:?}: unexpected fallback hint for SyntaxError: {text}");

        let (text, is_error) =
            c.call_text("run", json!({ "argv": ["__agy_ptc_definitely_missing_cmd__"], "cwd": cwd }));
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(!text.contains(FALLBACK_HINT), "{h:?}: unexpected fallback hint for missing run argv: {text}");

        let (text, is_error) = c.run_code(r#"await run("__agy_ptc_definitely_missing_cmd__")"#);
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(!text.contains(FALLBACK_HINT), "{h:?}: unexpected fallback hint for missing run(): {text}");
    }
}

#[test]
fn timeout_is_isolated_and_session_remains_healthy() {
    let cwd = common::repo_root().to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) = c.call_text(
            "run_code",
            json!({
                "code": "await new Promise((r) => setTimeout(r, 10000));",
                "cwd": cwd,
                "timeout_ms": 1000
            }),
        );
        assert!(is_error && text.contains("[timeout after "), "{h:?}: {text}");
        assert_eq!(c.run_code(r#"return "recovered""#), ("recovered".to_string(), false), "{h:?}");
    }
}

#[test]
fn pwsh_not_found_keeps_fallback_hint_before_line_number_under_tiny_budget() {
    let cwd = common::repo_root().to_string_lossy().into_owned();
    let long_missing = format!(r"C:\{}\pwsh.exe", "missing_dir_".repeat(50));
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_PWSH", &long_missing));
        let (text, is_error) = c.call_text(
            "run_code",
            json!({
                "code": "\nawait pwsh(\"1\")",
                "cwd": cwd,
                "max_output_bytes": 512,
            }),
        );
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(text.len() <= 512, "{h:?}: exceeded budget: {}", text.len());
        let expected_tail = format!("; {FALLBACK_HINT}（第 2 行）");
        assert!(text.ends_with(&expected_tail), "{h:?}: expected tail {expected_tail:?} in {text:?}");
    }
}

#[test]
fn crashed_runtime_with_long_multiline_stderr_keeps_fallback_hint_under_tiny_budget() {
    let dir = common::test_temp_dir("fb-crash-rt");
    let fake_rt = dir.join("crash-runtime.cjs");
    std::fs::write(&fake_rt, "process.stderr.write(('crash-detail-line\\n').repeat(60));\nprocess.exit(1);\n").unwrap();
    let cwd = common::repo_root().to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_RUNTIME", fake_rt.to_string_lossy()));
        let (text, is_error) = c.call_text(
            "run_code",
            json!({
                "code": "return 1",
                "cwd": cwd,
                "max_output_bytes": 512,
            }),
        );
        assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
        assert!(text.len() <= 512, "{h:?}: exceeded budget: {}", text.len());
        let first_line = text.lines().next().unwrap_or("");
        assert!(first_line.contains(FALLBACK_HINT), "{h:?}: first line missing fallback hint: {first_line:?}");
    }
}
