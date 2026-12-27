//! ticket 01：run_code 最小闭环（主接缝黑盒）。
use crate::common;

use std::time::Duration;

use common::proc::Tracked;
use common::{Client, Handshake, Spawn, wait_until};

#[test]
fn tools_list_has_run_code_with_required_code() {
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let r = c.list();
        let tools = r["result"]["tools"].as_array().unwrap_or_else(|| panic!("{h:?}: {r}"));
        // spec 1.1：只暴露 run_code 和 run（ticket 05）
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, ["run_code", "run"], "{h:?}: {r}");
        let schema = &tools[0]["inputSchema"];
        assert_eq!(schema["required"], serde_json::json!(["code", "cwd"]), "{h:?}: {schema}");
        assert_eq!(schema["properties"]["code"]["type"], "string");
        assert_eq!(schema["properties"]["cwd"]["type"], "string");
        let cwd_desc = schema["properties"]["cwd"]["description"].as_str().unwrap_or("");
        assert!(cwd_desc.contains("required") && cwd_desc.contains("absolute"), "{h:?}: {cwd_desc}");
    }
}

#[test]
fn returned_string_comes_back() {
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        assert_eq!(c.run_code(r#"return "ok""#), ("ok".to_string(), false), "{h:?}");
    }
}

#[test]
fn console_output_in_call_order_then_return_value() {
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let code = r#"
            console.log("one");
            console.error("two");
            await new Promise((r) => setTimeout(r, 20));
            console.log("three");
            console.warn("four");
            return "ret";
        "#;
        assert_eq!(c.run_code(code), ("one\ntwo\nthree\nfour\nret".to_string(), false), "{h:?}");
        // console 末尾没有换行时补一个；末尾已有换行时不重复
        let code = r#"process.stdout.write("no-newline"); return "ret""#;
        assert_eq!(c.run_code(code), ("no-newline\nret".to_string(), false), "{h:?}");
        assert_eq!(c.run_code(r#"console.log("x"); return "y""#), ("x\ny".to_string(), false), "{h:?}");
        // 只有 console 输出、没有返回值时，原样返回（包括末尾换行）
        assert_eq!(c.run_code(r#"console.log("only")"#), ("only\n".to_string(), false), "{h:?}");
    }
}

#[test]
fn no_output_and_no_return_value() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        assert_eq!(c.run_code("const a = 1;"), ("(no output)".to_string(), false), "{h:?}");
        assert_eq!(c.run_code("return undefined"), ("(no output)".to_string(), false), "{h:?}");
    }
}

/// Node 进程、它默认方式启动的子进程、子进程再启动的孙进程，都属于本次执行新建的 Job：
/// 1) 测试专用命名 Job 下直接检查归属；2) 行为断言：强杀 agy-ptc 后，三者都被操作系统经 Job 清理。
#[test]
fn node_and_descendants_belong_to_the_execution_job() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("job");
        let pids_file = dir.join("pids.json");
        let prefix = format!("agy-ptc-test-{}-{:?}", std::process::id(), h);
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_JOB_NAME_PREFIX", prefix.clone()));
        let code = format!(
            r#"
            const cp = process.getBuiltinModule("node:child_process");
            const fs = process.getBuiltinModule("node:fs");
            const gfile = {gfile};
            const grand = "require('child_process').spawn(process.execPath, ['-e', 'setTimeout(() => {{}}, 60000)'], {{ stdio: 'ignore', windowsHide: true }})";
            const child = cp.spawn(process.execPath, ["-e",
                `const g = ${{grand}}; require('fs').writeFileSync(${{JSON.stringify(gfile)}}, String(g.pid)); setTimeout(() => {{}}, 60000)`],
                {{ stdio: "ignore", windowsHide: true }});
            while (!fs.existsSync(gfile)) await new Promise((r) => setTimeout(r, 20));
            await new Promise((r) => setTimeout(r, 50));
            fs.writeFileSync({pids}, JSON.stringify([process.pid, child.pid, Number(fs.readFileSync(gfile, "utf8"))]));
            await new Promise((r) => setTimeout(r, 60000));
            "#,
            gfile = common::path_js(&dir.join("grandchild.pid")),
            pids = common::path_js(&pids_file),
        );
        let id = c.alloc_id();
        c.send_call(id, "run_code", serde_json::json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(wait_until(Duration::from_secs(20), || pids_file.exists()), "{h:?}: program did not report pids");
        let pids: Vec<u32> = serde_json::from_str(&std::fs::read_to_string(&pids_file).unwrap()).unwrap();
        let procs: Vec<Tracked> =
            pids.iter().map(|&p| Tracked::open(p).unwrap_or_else(|| panic!("{h:?}: pid {p} not running"))).collect();
        let job_name = format!("Local\\{prefix}-1");
        for p in &procs {
            assert!(p.in_named_job(&job_name), "{h:?}: pid {} is not in the execution job", p.pid);
        }
        c.kill();
        assert!(
            wait_until(Duration::from_secs(5), || procs.iter().all(|p| !p.alive())),
            "{h:?}: survivors after agy-ptc was killed: {:?}",
            procs.iter().filter(|p| p.alive()).map(|p| p.pid).collect::<Vec<_>>()
        );
    }
}

/// 宿主在执行中关闭连接（关 stdin）时，agy-ptc 退出，执行中的进程树经 Job 守卫被清理。
#[test]
fn closing_stdin_mid_run_exits_and_cleans_up() {
    for h in Handshake::ALL {
        let dir = common::test_temp_dir("close");
        let pid_file = dir.join("pid");
        let mut c = Client::connect(h);
        let code = format!(
            r#"process.getBuiltinModule("node:fs").writeFileSync({f}, String(process.pid));
            await new Promise((r) => setTimeout(r, 60000));"#,
            f = common::path_js(&pid_file)
        );
        let id = c.alloc_id();
        c.send_call(id, "run_code", serde_json::json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(wait_until(Duration::from_secs(20), || pid_file.exists()), "{h:?}");
        let node = Tracked::open(std::fs::read_to_string(&pid_file).unwrap().parse().unwrap()).unwrap();
        let (_, natural) = c.shutdown_graceful(Duration::from_secs(10));
        assert!(natural, "{h:?}: mcp server should exit naturally after stdin EOF");
        assert!(
            wait_until(Duration::from_secs(5), || !node.alive()),
            "{h:?}: node survived after the host closed stdin"
        );
    }
}

/// 程序和它的子进程往 stdout/stderr 大量写噪声时，agy-ptc 的 stdout 上每一行仍是合法 JSON-RPC
/// （Client 的读线程逐行校验，直到服务端关闭 stdout）。
#[test]
fn stdout_carries_only_json_rpc_lines() {
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let code = r#"
            const cp = process.getBuiltinModule("node:child_process");
            const noisy = "for (let i = 0; i < 200; i++) { process.stdout.write('noise ' + i + ' {not json\\n'); process.stderr.write('err ' + i + '\\n'); }";
            await new Promise((resolve) => cp.spawn(process.execPath, ["-e", noisy], { stdio: "inherit", windowsHide: true }).on("exit", resolve));
            process.stderr.write("direct stderr\n");
            for (let i = 0; i < 100; i++) console.log("line", i, "\x1b[31mred\x1b[0m");
            return "end";
        "#;
        let (text, is_error) = c.run_code(code);
        assert!(!is_error, "{h:?}: {text}");
        assert!(
            // console 部分的 ANSI 序列被清洗掉（ticket 10）；inherit 子进程写到 Node stderr 的内容附在 console 末尾（E3）
            text.contains("noise 199 {not json\n")
                && text.contains("direct stderr\nline 0 red\n")
                && text.contains("line 99 red\n")
                && text.ends_with("err 199\nend"),
            "{h:?}: {text}"
        );
        let rest = c.shutdown(Duration::from_secs(10));
        assert!(rest.is_empty(), "{h:?}: unexpected frames {rest:?}");
    }
}

#[test]
fn globals_do_not_leak_between_calls() {
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        assert_eq!(c.run_code("globalThis.leak = 42; return typeof leak"), ("number".to_string(), false));
        assert_eq!(c.run_code("return typeof leak"), ("undefined".to_string(), false), "{h:?}");
    }
}
