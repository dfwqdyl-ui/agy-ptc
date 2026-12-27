//! ticket 02：错误、返回值与退出语义（主接缝黑盒）。
//!
//! 另含 Node stderr 附在错误结果、返回前的未处理拒绝、返回值文件缺失按错误处理的用例。
use crate::common;

use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;

use common::proc::Tracked;
use common::{Client, Handshake, Spawn, pid_in, text_of, wait_until};

/// 语法错误、运行时异常、未处理拒绝：`[error] 名称: 消息（第 L 行）`，行号对应用户程序，不含堆栈。
#[test]
fn program_errors_carry_user_line_numbers() {
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let cases: &[(&str, &str)] = &[
            ("const a = 1;\nconst b = ;\n", "[error] SyntaxError: Unexpected token ';'（第 2 行）"),
            ("const a = 1;\n\nthrow new Error(\"boom\");", "[error] Error: boom（第 3 行）"),
            (
                "console.log(\"before\");\nconst o = null;\no.x;",
                "before\n[error] TypeError: Cannot read properties of null (reading 'x')（第 3 行）",
            ),
            // 未处理拒绝：程序没有 await 它，自己还在等待时被拒绝
            (
                "Promise.reject(new Error(\"rej\"));\nawait new Promise((r) => setTimeout(r, 2000));",
                "[error] Error: rej（第 1 行）",
            ),
            // 定时器回调里抛出的未捕获异常
            (
                "setTimeout(() => {\n  null.x;\n}, 10);\nawait new Promise((r) => setTimeout(r, 2000));",
                "[error] TypeError: Cannot read properties of null (reading 'x')（第 2 行）",
            ),
            // 经运行时内部（helper）抛出、在用户代码里 await 的错误：行号取用户代码那一帧
            ("\nawait run(\"\");", "[error] Error"),
            // 未闭合的块：语法错误的位置落在包装尾行上，钳到用户程序最后一行
            ("if (true) {\n  const x = 1;", "[error] SyntaxError: Unexpected end of input（第 2 行）"),
            // 单独的 \r 也是行终止符
            ("const a = 1;\rconst b = 2;\rthrow new Error(\"cr\");", "[error] Error: cr（第 3 行）"),
            // 抛出非 Error 值：没有行号可取
            ("throw \"plain\";", "[error] plain"),
        ];
        for (code, want) in cases {
            let (text, is_error) = c.run_code(code);
            assert!(is_error, "{h:?}: {code:?} → {text}");
            if *want == "[error] Error" {
                assert!(text.starts_with("[error] ") && text.ends_with("（第 2 行）"), "{h:?}: {code:?} → {text}");
            } else {
                assert_eq!(text, *want, "{h:?}: {code:?}");
            }
            assert!(!text.contains("    at "), "{h:?}: stack leaked: {text}");
        }
    }
}

/// 错误消息超出预算时按剩余预算截断，行号后缀保留；元数据只写一次，先写的错误不被后来的显式退出覆盖。
#[test]
fn long_error_keeps_line_and_first_status_wins() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) = c.run_code("console.log(\"out\");\nthrow new Error(\"x\".repeat(20000));");
        assert!(is_error, "{h:?}: {text}");
        assert!(text.starts_with("out\n[error] Error: xxx") && text.ends_with("（第 2 行）"), "{h:?}: {text}");
        assert!(text.len() <= 8800, "{h:?}: {}", text.len());

        let code = "process.on(\"unhandledRejection\", () => process.exit(5));\n\
                    Promise.reject(new Error(\"first\"));\n\
                    await new Promise((r) => setTimeout(r, 1000));";
        assert_eq!(c.run_code(code), ("[error] Error: first（第 2 行）".to_string(), true), "{h:?}");
    }
}

/// 返回值格式：字符串原样；undefined 不输出；其他值紧凑 JSON；BigInt、循环引用降级为可读表示；Error 取消息。
#[test]
fn return_value_formats() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let cases: &[(&str, &str)] = &[
            (r#"return "a\n  b""#, "a\n  b"),
            ("return undefined", "(no output)"),
            ("return", "(no output)"),
            ("return null", "null"),
            ("return 42", "42"),
            ("return true", "true"),
            (r#"return { a: 1, b: [1, "x"], c: { d: null } }"#, r#"{"a":1,"b":[1,"x"],"c":{"d":null}}"#),
            ("return 10n", "10n"),
            ("return { n: 10n, s: 'x' }", "{ n: 10n, s: 'x' }"),
            ("const o = { a: 1 }; o.self = o; return o", "<ref *1> { a: 1, self: [Circular *1] }"),
            (r#"return new Error("bad thing")"#, "bad thing"),
            (r#"return new TypeError("typed")"#, "typed"),
            (r#"console.log("x"); return [1, 2]"#, "x\n[1,2]"),
        ];
        for (code, want) in cases {
            assert_eq!(c.run_code(code), (want.to_string(), false), "{h:?}: {code}");
        }
    }
}

/// 显式 `process.exit()`：已打印的输出仍在；非零码追加 `[exit N]`，`isError` 为假；无输出时只有 `[exit N]`。
#[test]
fn explicit_process_exit() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let cases: &[(&str, &str)] = &[
            (r#"console.log("before"); process.exit(3); console.log("after")"#, "before\n[exit 3]"),
            (r#"process.stdout.write("no newline"); process.exit(4)"#, "no newline\n[exit 4]"),
            ("process.exit(5)", "[exit 5]"),
            (r#"console.log("x"); process.exit(0)"#, "x\n"),
            ("process.exit()", "(no output)"),
            // 在回调里、程序函数还在等待时显式退出
            (
                r#"console.log("cb"); setTimeout(() => process.exit(7), 10); await new Promise(() => {})"#,
                "cb\n[exit 7]",
            ),
            // process.exitCode 加无参 process.exit()
            ("process.exitCode = 9; process.exit()", "[exit 9]"),
        ];
        for (code, want) in cases {
            assert_eq!(c.run_code(code), (want.to_string(), false), "{h:?}: {code}");
        }
    }
}

/// 先打印数 MB 再立即 `process.exit()`：尾部不丢，统计与实际输出一致。
#[test]
fn large_output_then_immediate_exit_keeps_tail() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            const line = "x".repeat(1023) + "\n";
            for (let i = 0; i < 4096; i++) process.stdout.write(line);
            console.log("END-OF-OUTPUT");
            process.exit(2);
        "#;
        let (text, is_error) = c.run_code(code);
        assert!(!is_error, "{h:?}: {text}");
        assert!(text.ends_with("END-OF-OUTPUT\n[exit 2]"), "{h:?}: {text}");
        // 4096 × 1024 + "END-OF-OUTPUT\n"
        assert!(text.contains("完整输出 4194318 字节 / 4097 行"), "{h:?}: {text}");
    }
}

/// 程序 `await` 一个永远不会完成的 Promise、事件循环耗尽：不带行号的"程序未执行完"错误，并终止整个 Job
/// （对照：显式 `process.exit(0)` 是干净结束，守护进程保留）。
#[test]
fn unfinished_program_is_an_error_and_kills_the_job() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("unfinished");
        let _reaper = common::Reaper(dir.clone());
        let mut c = Client::connect(h);
        let daemon = |name: &str, tail: &str| {
            format!(
                r#"const cp = require("child_process");
                const d = cp.spawn(process.execPath, ["-e", "setTimeout(() => {{}}, 60000)"],
                    {{ detached: true, stdio: "ignore", windowsHide: true }});
                d.unref();
                require("fs").writeFileSync({pid}, String(d.pid));
                console.log("spawned");
                {tail}"#,
                pid = common::path_js(&dir.join(format!("{name}.pid")))
            )
        };
        let read_pid = |name: &str| -> Tracked {
            let pid = std::fs::read_to_string(dir.join(format!("{name}.pid"))).unwrap().trim().parse().unwrap();
            Tracked::open(pid).unwrap_or_else(|| panic!("{h:?}: {name} daemon not running"))
        };

        let (text, is_error) = c.run_code(&daemon("clean", "process.exit(0);"));
        assert_eq!((text.as_str(), is_error), ("spawned\n", false), "{h:?}");
        let clean = read_pid("clean");
        std::thread::sleep(Duration::from_millis(300));
        assert!(clean.alive(), "{h:?}: daemon was killed after a clean explicit exit");

        let (text, is_error) = c.run_code(&daemon("unfinished", "await new Promise(() => {});\nreturn 1;"));
        assert!(is_error, "{h:?}: {text}");
        assert!(text.starts_with("spawned\n[error] program did not finish"), "{h:?}: {text}");
        assert!(!text.contains("行）"), "{h:?}: unexpected line number: {text}");
        let unfinished = read_pid("unfinished");
        assert!(wait_until(Duration::from_secs(5), || !unfinished.alive()), "{h:?}: job was not terminated");
    }
}

/// 找不到 Node、或 Node 版本低于 24：`run_code` 返回安装或配置指引，`isError` 为真。
/// 用 `AGY_PTC_NODE` 指向缺失的文件或假的 node（测试时用 rustc 现编一个只会回答 `--version` 的 exe），不碰本机安装。
#[test]
fn missing_or_old_node_gives_guidance() {
    let fake = common::fake_node();
    let sys32 = std::env::var("SystemRoot").map_or(PathBuf::from(r"C:\Windows"), PathBuf::from).join("System32");
    for &h in Handshake::matrix() {
        let missing = common::test_temp_dir("nonode").join("node.exe");
        let cases: Vec<(Spawn, &[&str])> = vec![
            // PATH 上没有 node.exe，也没设覆写
            (
                Spawn::default().env("AGY_PTC_NODE", "").env("PATH", sys32.to_string_lossy()),
                &["Node.js 24", "AGY_PTC_NODE", "https://nodejs.org"],
            ),
            // 覆写指向不存在的文件
            (
                Spawn::default().env("AGY_PTC_NODE", missing.to_string_lossy()),
                &["AGY_PTC_NODE", "node.exe", "Node.js 24"],
            ),
            // 版本过低
            (
                Spawn::default().env("AGY_PTC_NODE", fake.to_string_lossy()).env("FAKE_NODE_VERSION", "v22.11.0"),
                &["v22.11.0", "Node.js 24", "AGY_PTC_NODE"],
            ),
            // 认不出版本（不是 node）
            (
                Spawn::default().env("AGY_PTC_NODE", fake.to_string_lossy()).env("FAKE_NODE_VERSION", "hello"),
                &["hello", "Node.js 24", "AGY_PTC_NODE"],
            ),
        ];
        for (spawn, wants) in cases {
            let mut c = Client::connect_with(h, spawn);
            let (text, is_error) = c.run_code("return 1");
            assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
            for w in wants {
                assert!(text.contains(w), "{h:?}: missing {w:?} in {text}");
            }
        }
    }
    // 对照：覆写指向真实的 node 时正常执行
    let real = common::node_exe();
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_NODE", real.to_string_lossy()));
        assert_eq!(
            c.run_code("return process.versions.node.split('.')[0] >= 24"),
            ("true".to_string(), false),
            "{h:?}"
        );
    }
}

/// 程序片段：经 `stdio: 'inherit'` 的子进程往 Node 自身的 stderr（fd 2）写 `text`（程序里的 process.stderr
/// 已并入 stdout 一路，写不到 fd 2）。
fn node_stderr_js(text: &str) -> String {
    let child = format!("process.stderr.write({})", common::js_str(text));
    format!(
        "require('child_process').spawnSync(process.execPath, ['-e', {}], {{ stdio: 'inherit' }});",
        common::js_str(&child)
    )
}

/// A2：元数据写着 error 或 unfinished 时，非空的 Node stderr 附在错误结果里（行号仍在消息后面），并受预算约束。
#[test]
fn node_stderr_is_attached_to_error_results() {
    let diag = node_stderr_js("NODE-DIAG\n");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) = c.run_code(&format!("{diag}\nthrow new Error('boom');"));
        assert_eq!((text.as_str(), is_error), ("[error] Error: boom（第 2 行）\nNODE-DIAG", true), "{h:?}");
        let (text, is_error) = c.run_code(&format!("{diag}\nawait new Promise(() => {{}});"));
        assert!(is_error && text.starts_with("[error] program did not finish"), "{h:?}: {text}");
        assert!(text.ends_with("\nNODE-DIAG"), "{h:?}: {text}");
        let code = format!("{}\nthrow new Error('boom');", node_stderr_js(&"d".repeat(5000)));
        let (text, is_error) = c.call_text(
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "max_output_bytes": 512 }),
        );
        assert!(is_error && text.len() <= 512, "{h:?}: {} bytes", text.len());
        assert!(text.starts_with("[error] Error: boom（第 2 行）\nddd"), "{h:?}: {text}");
    }
}

/// D1：程序返回前留下的未处理拒绝按错误报告，不被当成正常完成。
#[test]
fn unhandled_rejection_before_return_is_an_error() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) = c.run_code("Promise.reject(new Error('failed'));\nreturn 'ok';");
        assert_eq!((text.as_str(), is_error), ("[error] Error: failed（第 1 行）", true), "{h:?}");
        // 对照：处理过的拒绝不受影响
        let (text, is_error) = c.run_code("await Promise.reject(new Error('x')).catch(() => {});\nreturn 'ok';");
        assert_eq!((text.as_str(), is_error), ("ok", false), "{h:?}");
    }
}

/// D5：元数据声明有返回值、返回值文件却缺失时，按结果缺失处理：报错并终止整个 Job（守护进程不被放生）。
#[test]
fn missing_return_file_is_an_error_and_kills_the_job() {
    let dir = common::test_temp_dir("noreturn");
    let _reaper = common::Reaper(dir.clone());
    let pid_file = dir.join("daemon.pid");
    let fake = dir.join("fake-runtime.cjs");
    let js = format!(
        "let d = ''; process.stdin.on('data', (c) => (d += c)).on('end', () => {{ const p = JSON.parse(d); const fs = require('node:fs');\n\
         const k = require('node:child_process').spawn(process.execPath, ['-e', 'setTimeout(() => {{}}, 60000)'], {{ detached: true, stdio: 'ignore', windowsHide: true }});\n\
         k.unref(); fs.writeFileSync({pid}, String(k.pid));\n\
         fs.writeFileSync(p.metaPath, JSON.stringify({{ status: 'completed', runtimeVersion: {ver}, hasReturn: true }})); }});",
        pid = common::path_js(&pid_file),
        ver = common::js_str(env!("CARGO_PKG_VERSION"))
    );
    std::fs::write(&fake, js).unwrap();
    for &h in Handshake::matrix() {
        let _ = std::fs::remove_file(&pid_file);
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_RUNTIME", fake.to_string_lossy()));
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": "1", "cwd": common::repo_root().to_string_lossy() }));
        assert!(wait_until(Duration::from_secs(20), || pid_in(&pid_file).is_some()), "{h:?}: no daemon");
        let daemon = Tracked::open(pid_in(&pid_file).unwrap());
        let (text, is_error) = text_of(&c.wait(id, Duration::from_secs(60)).expect("response"));
        assert!(
            is_error && text.starts_with("[error] ") && text.contains("return value file is missing"),
            "{h:?}: {text}"
        );
        let dead = daemon.is_none_or(|d| wait_until(Duration::from_secs(3), || !d.alive()));
        assert!(dead, "{h:?}: daemon survived a run whose return value is missing");
    }
}
