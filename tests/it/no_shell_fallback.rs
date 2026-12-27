//! 命令直启、不回退到 cmd.exe：PATH 上解析不到可执行文件时直接按启动失败报错（主接缝黑盒）。
use crate::common;

use std::time::Duration;

use serde_json::json;

use common::{Client, Handshake, text_of};

/// `run` 工具启动不存在的命令：只有一行 `[error]`（没有 cmd 的 "is not recognized" 提示），`isError` 为真。
#[test]
fn run_tool_missing_command_is_a_single_error_line() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let r = c.call(
            "run",
            json!({ "argv": ["agy-ptc-no-such-command-nsf", "x"], "cwd": common::repo_root().to_string_lossy() }),
            Duration::from_secs(60),
        );
        let (text, is_error) = text_of(&r);
        assert!(is_error, "{h:?}: {text}");
        assert_eq!(text.lines().count(), 1, "{h:?}: {text}");
        assert!(text.starts_with("[error] ") && text.contains("agy-ptc-no-such-command-nsf"), "{h:?}: {text}");
        assert!(text.contains("pwsh()") && text.contains("bash()"), "{h:?}: {text}");
    }
}

/// 程序里 `run('vol')`：cmd 内建命令不是可执行文件，抛出带 pwsh()/bash() 提示的启动错误，而不是经 cmd.exe 执行。
/// 不用 `dir`：Git for Windows 的 usr\bin 里有同名的 GNU dir.exe，PATH 含它时会真的启动成功。
#[test]
fn run_shell_builtin_rejects_with_hint() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code =
            r#"try { const r = await run("vol"); return "no error: " + r.code; } catch (e) { return e.message; }"#;
        let (text, is_error) = c.run_code(code);
        assert!(!is_error, "{h:?}: {text}");
        assert!(text.starts_with("run: cannot start vol: "), "{h:?}: {text}");
        assert!(text.contains("pwsh()") && text.contains("bash()"), "{h:?}: {text}");
    }
}
