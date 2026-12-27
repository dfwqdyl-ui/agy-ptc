//! ticket 10：输出预算、清洗与解码（主接缝黑盒）。
//!
//! 另含参数错误按预算截断、返回值前不多出空行、不完整 UTF-8 结尾回退 GB18030 的用例。
use crate::common;

use serde_json::json;

use common::{Client, Handshake};

/// 拆出截断标记前后的头部和尾部。
fn head_tail(s: &str) -> (&str, &str) {
    let i = s.find("\n[truncated: 省略 ").unwrap_or_else(|| panic!("no truncated marker: {s}"));
    let j = i + 1 + s[i + 1..].find('\n').unwrap();
    (&s[..i], &s[j + 1..])
}

#[test]
fn over_budget_keeps_head_and_tail_within_budget() {
    let cwd = common::repo_root();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"for (let i = 0; i < 2000; i++) console.log(`line ${String(i).padStart(5, "0")}`); console.log("FATAL: boom");"#;
        let (text, is_error) =
            c.call_text("run_code", json!({ "code": code, "cwd": cwd.to_string_lossy(), "max_output_bytes": 1000 }));
        assert!(!is_error, "{h:?}");
        assert!(text.len() <= 1000, "{h:?}: {}", text.len());
        let (head, tail) = head_tail(&text);
        assert!(head.starts_with("line 00000\nline 00001\n"), "{h:?}: {text}");
        assert!(tail.ends_with("line 01999\nFATAL: boom\n"), "{h:?}: {text}");
        assert!(text.contains("；完整输出 22012 字节 / 2001 行："), "{h:?}: {text}");
        // 默认预算 8800
        let (text, _) = c.call_text("run_code", json!({ "code": code, "cwd": cwd.to_string_lossy() }));
        assert!(text.len() <= 8800 && text.len() > 8000, "{h:?}: {}", text.len());
    }
}

#[test]
fn max_output_bytes_is_clamped_and_noted() {
    let cwd = common::repo_root();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) = c.call_text(
            "run_code",
            json!({ "code": "return 1", "cwd": cwd.to_string_lossy(), "max_output_bytes": 100 }),
        );
        assert_eq!((text.as_str(), is_error), ("1\n[clamped: max_output_bytes=512]", false), "{h:?}");
        let (text, _) = c.call_text(
            "run_code",
            json!({ "code": "return 1", "cwd": cwd.to_string_lossy(), "max_output_bytes": 1e9, "timeout_ms": 5 }),
        );
        assert_eq!(text, "1\n[clamped: timeout_ms=1000]\n[clamped: max_output_bytes=10000]", "{h:?}");
        let (text, _) = c.call_text(
            "run_code",
            json!({ "code": "return 1", "cwd": cwd.to_string_lossy(), "max_output_bytes": 600.7 }),
        );
        assert_eq!(text, "1", "{h:?}");
        let (text, is_error) = c.call_text(
            "run_code",
            json!({ "code": "return 1", "cwd": cwd.to_string_lossy(), "max_output_bytes": "big" }),
        );
        assert_eq!((text.as_str(), is_error), ("[error] max_output_bytes must be a number", true), "{h:?}");
    }
}

#[test]
fn ansi_and_progress_console_is_cleaned_but_return_value_is_not() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        // 原始约 20 KB，超过默认预算，清洗后放得下：原样内联返回，不加截断标记
        let code = r#"
            for (let i = 0; i <= 1000; i++) process.stdout.write(`\x1b[32m${(i / 10).toFixed(1)}%\x1b]0;t\x07\x1b[0m\r`);
            console.log("\x1b[1mdone\x1b[0m");
            console.log("a\r\nb");
            return "\x1b[1mraw\r";
        "#;
        let (text, is_error) =
            c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert_eq!((text.as_str(), is_error), ("done\na\r\nb\n\x1b[1mraw\r", false), "{h:?}");
    }
}

#[test]
fn utf8_chinese_over_budget_tail_is_not_garbled() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code =
            r#"for (let i = 0; i < 20000; i++) console.log("中文输出第" + i + "行"); process.stdout.write("结尾");"#;
        let (text, _) = c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(text.len() <= 8800, "{h:?}");
        assert!(!text.contains('\u{FFFD}'), "{h:?}: {text}");
        let (head, tail) = head_tail(&text);
        assert!(head.starts_with("中文输出第0行\n"), "{h:?}");
        assert!(tail.ends_with("中文输出第19999行\n结尾"), "{h:?}: {tail}");
    }
}

#[test]
fn gbk_bytes_written_to_stdout_are_decoded() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        // GBK“中文”= D6 D0 CE C4
        let code = r#"process.stdout.write(Buffer.from([0xD6, 0xD0, 0xCE, 0xC4, 0x0A]));"#;
        assert_eq!(
            c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() })),
            ("中文\n".to_string(), false),
            "{h:?}"
        );
        // 超预算的 GBK：尾部不乱码
        let code = r#"
            const line = Buffer.from([0xD6, 0xD0, 0xCE, 0xC4, 0x20, 0x31, 0x0A]);
            for (let i = 0; i < 20000; i++) process.stdout.write(line);
            process.stdout.write(Buffer.from([0xBD, 0xE1, 0xCE, 0xB2]));
        "#;
        let (text, _) = c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(text.len() <= 8800 && !text.contains('\u{FFFD}'), "{h:?}: {text}");
        let (head, tail) = head_tail(&text);
        assert!(head.starts_with("中文 1\n中文 1\n"), "{h:?}");
        assert!(tail.ends_with("中文 1\n结尾"), "{h:?}: {tail}");
    }
}

#[test]
fn endless_carriage_returns_keep_supervisor_memory_bounded() {
    // 约 200 MB 的 \r 覆盖行，从不换行；遵守背压，压力真正到达监管进程
    let code = r#"
        const chunk = Buffer.from("progress 1234567890\r".repeat(5000));
        for (let i = 0; i < 2000; i++) {
            if (!process.stdout.write(chunk)) await new Promise((r) => process.stdout.once("drain", r));
        }
        process.stdout.write("done");
    "#;
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) = c.call_text(
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 120000 }),
        );
        let short: String = text.chars().rev().take(200).collect::<Vec<_>>().into_iter().rev().collect();
        assert!(!is_error && text.len() <= 8800 && text.ends_with("\ndone"), "{h:?}: {} {short}", text.len());
        assert!(text.contains("完整输出 200000004 字节 / 1 行："), "{h:?}: {short}");
        let peak = common::mem::peak_working_set(c.pid());
        assert!(peak < 80 * 1024 * 1024, "{h:?}: peak working set {} MB", peak / 1024 / 1024);
    }
}

/// A3/D6：参数错误也按预算截断（落在字符边界上）：预算参数有效时用它，无效或缺省时用默认 8800。
#[test]
fn parameter_errors_obey_the_budget() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let key = format!("{}=", "键".repeat(6000));
        let cwd = common::repo_root().to_string_lossy().into_owned();
        for (tool, base) in
            [("run_code", json!({ "code": "return 1", "cwd": cwd })), ("run", json!({ "argv": ["x"], "cwd": cwd }))]
        {
            for (budget, limit) in [(json!(null), 8800), (json!(512), 512), (json!("bad"), 8800)] {
                let mut args = base.clone();
                args["env"] = json!({ key.clone(): "v" });
                args["max_output_bytes"] = budget.clone();
                let (text, is_error) = c.call_text(tool, args);
                assert!(is_error, "{h:?} {tool} {budget}");
                assert!(text.starts_with("[error] env: invalid variable name"), "{h:?} {tool} {budget}: {text:.80}");
                assert!(text.len() <= limit, "{h:?} {tool} {budget}: {} bytes", text.len());
            }
        }
    }
}

/// A7：console 以"换行 + ANSI 复位"结尾时，返回值前不多出空行（按清洗后的文本判断要不要补换行）。
#[test]
fn return_value_after_trailing_ansi_reset_gets_no_extra_blank_line() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let cases = [("abc\\n\\x1b[0m", "abc\nR"), ("abc\\x1b[0m", "abc\nR"), ("\\x1b[0m", "R")];
        for (out, want) in cases {
            let code = format!("process.stdout.write('{out}'); return 'R';");
            assert_eq!(c.run_code(&code), (want.to_string(), false), "{h:?} {out}");
        }
    }
}

/// D2：run 工具下命令正常结束、输出末尾是不完整的 UTF-8 序列（实为 GB18030）时，按 GB18030 解码而不是丢掉。
#[test]
fn incomplete_utf8_at_normal_eof_falls_back_to_gb18030() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let script = "process.stdout.write(Buffer.from([0xe4, 0xbd]))";
        let argv = json!([common::node_exe().to_string_lossy(), "-e", script]);
        let (text, is_error) =
            c.call_text("run", json!({ "argv": argv, "cwd": common::repo_root().to_string_lossy() }));
        assert_eq!((text.as_str(), is_error), ("浣", false), "{h:?}");
    }
}
