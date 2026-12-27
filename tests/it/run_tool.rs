//! ticket 05：`run` 工具（单命令直通，主接缝黑盒）。
use crate::common;

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake, Spawn};

/// 在子 Node 里执行一段脚本（命令本身由 `run` 工具以 argv 直启）。
fn node(script: &str) -> Value {
    json!(["node", "-e", script])
}

/// `tools/list` 列出 `run`，`argv` 为必填的字符串数组。
#[test]
fn tools_list_has_run_with_required_argv() {
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let r = c.list();
        let tools = r["result"]["tools"].as_array().unwrap_or_else(|| panic!("{h:?}: {r}"));
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"run_code") && names.contains(&"run"), "{h:?}: {names:?}");
        let run = tools.iter().find(|t| t["name"] == "run").unwrap();
        let schema = &run["inputSchema"];
        assert_eq!(schema["required"], json!(["argv", "cwd"]), "{h:?}: {schema}");
        assert_eq!(schema["properties"]["argv"]["type"], "array", "{h:?}: {schema}");
        assert_eq!(schema["properties"]["argv"]["items"]["type"], "string", "{h:?}: {schema}");
        for p in ["cwd", "env", "timeout_ms", "max_output_bytes"] {
            assert!(schema["properties"][p].is_object(), "{h:?}: missing {p} in {schema}");
        }
        let cwd_desc = schema["properties"]["cwd"]["description"].as_str().unwrap_or("");
        assert!(cwd_desc.contains("required") && cwd_desc.contains("absolute"), "{h:?}: {cwd_desc}");
    }
}

/// stdout 与 stderr 按到达顺序合并、不加标签；成功时不附加任何元信息。
#[test]
fn stdout_and_stderr_merge_in_arrival_order() {
    let cwd = common::repo_root();
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let script = "const fs = require('fs'); fs.writeSync(1, 'o1\\n'); fs.writeSync(2, 'e1\\n'); \
                      fs.writeSync(1, 'o2\\n'); fs.writeSync(2, 'e2')";
        assert_eq!(
            c.call_text("run", json!({ "argv": node(script), "cwd": cwd.to_string_lossy() })),
            ("o1\ne1\no2\ne2".to_string(), false),
            "{h:?}"
        );
        // 没有输出、退出码 0
        assert_eq!(
            c.call_text("run", json!({ "argv": node(""), "cwd": cwd.to_string_lossy() })),
            ("(no output)".to_string(), false),
            "{h:?}"
        );
    }
}

/// 非零退出追加 `[exit N]`，`isError` 为假；没有输出时只返回 `[exit N]`。
#[test]
fn nonzero_exit_appends_marker_and_is_not_an_error() {
    let cwd = common::repo_root();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let cases: &[(&str, &str)] = &[
            ("process.stdout.write('partial'); process.exit(3)", "partial\n[exit 3]"),
            ("console.log('line'); process.exitCode = 4", "line\n[exit 4]"),
            ("process.exit(2)", "[exit 2]"),
        ];
        for (script, want) in cases {
            assert_eq!(
                c.call_text("run", json!({ "argv": node(script), "cwd": cwd.to_string_lossy() })),
                (want.to_string(), false),
                "{h:?}: {script}"
            );
        }
    }
}

/// 启动失败：不带行号的 `[error]`，`isError` 为真，不被当作 Node 崩溃。
#[test]
fn launch_failure_is_an_error_without_line_number() {
    let dir = common::test_temp_dir("run-tool-cmd");
    let script = dir.join("echo1.cmd");
    std::fs::write(&script, "@echo %~1\r\n").unwrap();
    let cwd = common::repo_root();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        // 找不到的命令直接按启动失败报错，不交给 cmd.exe：只有一行 [error]
        let (text, is_error) =
            c.call_text("run", json!({ "argv": ["agy-ptc-no-such-command-05", "x"], "cwd": cwd.to_string_lossy() }));
        assert!(is_error, "{h:?}: {text}");
        assert_eq!(text.lines().count(), 1, "{h:?}: {text}");
        assert!(text.starts_with("[error] ") && text.contains("agy-ptc-no-such-command-05"), "{h:?}: {text}");
        assert!(!text.contains("（第") && !text.contains("node exited without"), "{h:?}: {text}");

        // 目标是 .cmd 时参数含换行被拒（与程序内 run() 同一条规则）
        let (text, is_error) =
            c.call_text("run", json!({ "argv": [script.to_string_lossy(), "a\nb"], "cwd": cwd.to_string_lossy() }));
        assert!(is_error, "{h:?}: {text}");
        assert!(text.starts_with("[error] ") && text.contains("CR or LF"), "{h:?}: {text}");
        assert!(!text.contains("（第") && !text.contains("node exited without"), "{h:?}: {text}");

        // 对照：同一个 .cmd 正常参数可以运行（.cmd 启动逻辑同 run()）
        assert_eq!(
            c.call_text("run", json!({ "argv": [script.to_string_lossy(), "a b"], "cwd": cwd.to_string_lossy() })),
            ("a b\r\n".to_string(), false),
            "{h:?}"
        );
    }
}

/// `argv` 缺失、不是字符串数组、为空，或第一个元素是空字符串时报参数错误。
#[test]
fn invalid_argv_is_rejected() {
    let cwd = common::repo_root().to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let cases: &[(Value, &str)] = &[
            (json!({ "cwd": cwd }), "[error] missing required parameter: argv"),
            (json!({ "argv": "node", "cwd": cwd }), "[error] argv must be an array of strings"),
            (json!({ "argv": ["node", 1], "cwd": cwd }), "[error] argv must be an array of strings"),
            (json!({ "argv": [], "cwd": cwd }), "[error] argv must not be empty"),
            (json!({ "argv": ["", "x"], "cwd": cwd }), "[error] argv[0] (the executable) must not be an empty string"),
            (json!({ "argv": ["node"], "cwd": cwd, "timeout_ms": "5" }), "[error] timeout_ms must be a number"),
        ];
        for (args, want) in cases {
            assert_eq!(c.call_text("run", args.clone()), (want.to_string(), true), "{h:?}: {args}");
        }
    }
}

/// `cwd`、`env` 同 `run_code`；命令的 stdin 立即 EOF；越界参数钳位并注明。
#[test]
fn cwd_env_stdin_and_clamping() {
    let dir = common::test_temp_dir("run-tool-cwd");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let script = "let n = 0; process.stdin.on('data', (b) => n += b.length).on('end', () => \
                      console.log(process.cwd(), process.env.AGY_T05, n))";
        let (text, is_error) = c.call_text(
            "run",
            json!({ "argv": node(script), "cwd": dir.to_string_lossy(), "env": { "AGY_T05": "v5" } }),
        );
        assert_eq!((text, is_error), (format!("{} v5 0\n", dir.display()), false), "{h:?}");

        let (text, is_error) = c.call_text(
            "run",
            json!({
                "argv": node("console.log('ok')"),
                "cwd": dir.to_string_lossy(),
                "timeout_ms": 1e9,
                "max_output_bytes": 1
            }),
        );
        assert_eq!(
            (text, is_error),
            ("ok\n[clamped: timeout_ms=170000]\n[clamped: max_output_bytes=512]".to_string(), false),
            "{h:?}"
        );
    }
}

/// 整段超时被强杀时，已输出的内容仍然返回。
#[test]
fn timeout_keeps_output_already_written() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let script = "require('fs').writeSync(1, 'started\\n'); setInterval(() => {}, 1000)";
        let t = std::time::Instant::now();
        let (text, is_error) = c.call_text(
            "run",
            json!({ "argv": node(script), "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 3000 }),
        );
        assert_eq!((text.as_str(), is_error), ("started\n[timeout after 3s]", true), "{h:?}");
        assert!(t.elapsed() < Duration::from_secs(10), "{h:?}: {:?}", t.elapsed());
    }
}

/// 找不到 Node、或 Node 版本低于 24：`run` 同样返回安装或配置指引，`isError` 为真。
#[test]
fn missing_or_old_node_gives_guidance() {
    let fake = common::fake_node();
    let sys32 = std::env::var("SystemRoot").map_or(PathBuf::from(r"C:\Windows"), PathBuf::from).join("System32");
    for &h in Handshake::matrix() {
        let missing = common::test_temp_dir("run-tool-nonode").join("node.exe");
        let cases: Vec<(Spawn, &[&str])> = vec![
            (
                Spawn::default().env("AGY_PTC_NODE", "").env("PATH", sys32.to_string_lossy()),
                &["Node.js 24", "AGY_PTC_NODE", "https://nodejs.org"],
            ),
            (Spawn::default().env("AGY_PTC_NODE", missing.to_string_lossy()), &["AGY_PTC_NODE", "Node.js 24"]),
            (
                Spawn::default().env("AGY_PTC_NODE", fake.to_string_lossy()).env("FAKE_NODE_VERSION", "v22.11.0"),
                &["v22.11.0", "Node.js 24", "AGY_PTC_NODE"],
            ),
        ];
        for (spawn, wants) in cases {
            let mut c = Client::connect_with(h, spawn);
            let (text, is_error) = c.call_text(
                "run",
                json!({ "argv": ["cmd", "/c", "echo", "x"], "cwd": common::repo_root().to_string_lossy() }),
            );
            assert!(is_error && text.starts_with("[error] "), "{h:?}: {text}");
            for w in wants {
                assert!(text.contains(w), "{h:?}: missing {w:?} in {text}");
            }
        }
    }
}

/// 直通输出的解码：GBK 输出按 GB18030 解码；超预算的 UTF-8 中文输出头尾都不乱码。
#[test]
fn passthrough_decoding() {
    let cwd = common::repo_root();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        // "中文" 的 GBK 编码
        let script = "process.stdout.write(Buffer.from([0xd6, 0xd0, 0xce, 0xc4, 0x0a]))";
        assert_eq!(
            c.call_text("run", json!({ "argv": node(script), "cwd": cwd.to_string_lossy() })),
            ("中文\n".to_string(), false),
            "{h:?}"
        );

        let script = "process.stdout.write('头' + '汉字'.repeat(20000) + '尾')";
        let (text, is_error) = c.call_text("run", json!({ "argv": node(script), "cwd": cwd.to_string_lossy() }));
        assert!(!is_error, "{h:?}");
        assert!(text.starts_with("头汉字") && text.ends_with("汉字尾"), "{h:?}: {text}");
        assert!(text.contains("[truncated: ") && !text.contains('\u{fffd}'), "{h:?}: {text}");
    }
}
