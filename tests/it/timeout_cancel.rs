//! ticket 08：整段超时、取消与崩溃兜底（主接缝黑盒）。
//!
//! 另含首次调用的 Node 版本探测受截止时间与取消约束的用例。
use crate::common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use common::proc::Tracked;
use common::{Client, Handshake, Spawn, pid_in, text_of, wait_until};

/// 整段超时：返回已采集的输出和 `[timeout after Ns]`，isError 为真，且在截止时间后 2 秒内返回。
#[test]
fn timeout_returns_collected_output_and_marker() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"console.log("before"); await new Promise((r) => setTimeout(r, 60000)); console.log("after");"#;
        let t0 = Instant::now();
        let r = c.call(
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 2500 }),
            Duration::from_secs(20),
        );
        let elapsed = t0.elapsed();
        assert_eq!(common::text_of(&r), ("before\n[timeout after 2.5s]".to_string(), true), "{h:?}");
        assert!(elapsed >= Duration::from_millis(2500) && elapsed < Duration::from_millis(5000), "{h:?}: {elapsed:?}");
        // 同一连接上后续调用照常
        assert_eq!(c.run_code(r#"return "next""#), ("next".to_string(), false), "{h:?}");
    }
}

/// 程序派生的进程树：Node 自身、默认方式启动的子进程、子进程再启动的孙进程、
/// 经 `cmd /c start /b` 启动的孙进程（cmd 随即退出，父子链断开）、`detached` 进程。
/// 每个进程把自己的 PID 写进 `dir` 下的一个文件。
struct Tree {
    code: String,
    pid_files: Vec<PathBuf>,
}

impl Tree {
    fn new(dir: &Path) -> Tree {
        let sleeper = dir.join("sleeper.cjs");
        std::fs::write(
            &sleeper,
            "require('fs').writeFileSync(process.argv[2], String(process.pid)); setTimeout(() => {}, 60000);\n",
        )
        .unwrap();
        let names = ["node", "child", "grandchild", "cmd-grandchild", "detached"];
        let pid_files: Vec<PathBuf> = names.iter().map(|n| dir.join(format!("{n}.pid"))).collect();
        let f = |i: usize| common::path_js(&pid_files[i]);
        let code = format!(
            r#"
            const cp = process.getBuiltinModule("node:child_process");
            const fs = process.getBuiltinModule("node:fs");
            const node = process.execPath, sleeper = {sleeper};
            const opts = {{ stdio: "ignore", windowsHide: true }};
            fs.writeFileSync({f0}, String(process.pid));
            cp.spawn(node, ["-e", `require("fs").writeFileSync(${{JSON.stringify({f1})}}, String(process.pid));
                require("child_process").spawn(process.execPath, [${{JSON.stringify(sleeper)}}, ${{JSON.stringify({f2})}}], {{ stdio: "ignore", windowsHide: true }});
                setTimeout(() => {{}}, 60000)`], opts);
            cp.spawn("cmd.exe", ["/d", "/s", "/c", `"start "" /b "${{node}}" "${{sleeper}}" "${{{f3}}}""`], {{ ...opts, windowsVerbatimArguments: true }});
            cp.spawn(node, [sleeper, {f4}], {{ ...opts, detached: true }}).unref();
            await new Promise((r) => setTimeout(r, 60000));
            "#,
            sleeper = common::path_js(&sleeper),
            f0 = f(0),
            f1 = f(1),
            f2 = f(2),
            f3 = f(3),
            f4 = f(4),
        );
        Tree { code, pid_files }
    }

    /// 等所有进程报告 PID，打开句柄并确认都还活着。
    fn wait_running(&self, h: Handshake) -> Vec<Tracked> {
        assert!(
            wait_until(Duration::from_secs(20), || self.pid_files.iter().all(|f| pid_in(f).is_some())),
            "{h:?}: missing pid files: {:?}",
            self.pid_files.iter().filter(|f| pid_in(f).is_none()).collect::<Vec<_>>()
        );
        let procs: Vec<Tracked> = self
            .pid_files
            .iter()
            .map(|f| {
                let pid = pid_in(f).unwrap();
                Tracked::open(pid).unwrap_or_else(|| panic!("{h:?}: {} (pid {pid}) not running", f.display()))
            })
            .collect();
        assert!(procs.iter().all(|p| p.alive()), "{h:?}: a process exited early");
        procs
    }
}

fn assert_all_gone(h: Handshake, procs: &[Tracked], within: Duration, what: &str) {
    assert!(
        wait_until(within, || procs.iter().all(|p| !p.alive())),
        "{h:?}: survivors after {what}: {:?}",
        procs.iter().filter(|p| p.alive()).map(|p| p.pid).collect::<Vec<_>>()
    );
}

/// 整段超时时整个进程树被清除（包括断链的 cmd 孙进程和 detached 进程）。
#[test]
fn timeout_kills_whole_process_tree() {
    for &h in Handshake::matrix() {
        let tree = Tree::new(&common::test_temp_dir("timeout-tree"));
        let mut c = Client::connect(h);
        let id = c.alloc_id();
        c.send_call(
            id,
            "run_code",
            json!({ "code": tree.code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 8000 }),
        );
        let procs = tree.wait_running(h);
        let r = c.wait(id, Duration::from_secs(20)).expect("timeout response");
        let (text, is_error) = common::text_of(&r);
        assert!(is_error && text.ends_with("[timeout after 8s]"), "{h:?}: {text}");
        assert_all_gone(h, &procs, Duration::from_secs(3), "timeout");
    }
}

/// `timeout_ms` 越界时钳位到 1000–170000，并在结果里注明；不越界时不附加任何标记。
#[test]
fn timeout_ms_is_clamped_and_noted() {
    let cwd = common::repo_root().to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let call = |c: &mut Client, args| common::text_of(&c.call("run_code", args, Duration::from_secs(30)));
        assert_eq!(
            call(&mut c, json!({ "code": r#"return "ok""#, "cwd": cwd, "timeout_ms": 999999 })),
            ("ok\n[clamped: timeout_ms=170000]".to_string(), false),
            "{h:?}"
        );
        // 下界钳位确实生效：1 秒后超时
        assert_eq!(
            call(
                &mut c,
                json!({ "code": "await new Promise((r) => setTimeout(r, 60000))", "cwd": cwd, "timeout_ms": -1 })
            ),
            ("[timeout after 1s]\n[clamped: timeout_ms=1000]".to_string(), true),
            "{h:?}"
        );
        assert_eq!(
            call(&mut c, json!({ "code": r#"return "ok""#, "cwd": cwd, "timeout_ms": 2000 })),
            ("ok".to_string(), false)
        );
        let (text, is_error) = call(&mut c, json!({ "code": "", "cwd": cwd, "timeout_ms": "5" }));
        assert!(is_error && text.contains("timeout_ms must be a number"), "{h:?}: {text}");
    }
}

/// 执行中取消：进程树被清干净，该请求没有任何响应，同一连接上的后续请求照常。
#[test]
fn cancel_kills_tree_and_sends_no_response() {
    for h in Handshake::ALL {
        let tree = Tree::new(&common::test_temp_dir("cancel-tree"));
        let mut c = Client::connect(h);
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": tree.code, "cwd": common::repo_root().to_string_lossy() }));
        let procs = tree.wait_running(h);
        c.cancel(id);
        assert_all_gone(h, &procs, Duration::from_secs(3), "cancel");
        assert_eq!(c.run_code(r#"return "after""#), ("after".to_string(), false), "{h:?}");
        let rest = c.shutdown(Duration::from_secs(10));
        assert!(rest.iter().all(|m| m["id"] != id), "{h:?}: cancelled request was answered: {rest:?}");
    }
}

/// 强杀 agy-ptc.exe 后，执行中的进程树（包括断链的 cmd 孙进程和 detached 进程）全部被操作系统经 Job 清理；
/// 测试专用命名 Job 下，它们都属于本次执行的 Job（不会经 libuv 内部 Job 的静默脱离逃出）。
#[test]
fn killing_agy_ptc_cleans_up_tree_in_execution_job() {
    for &h in Handshake::matrix() {
        let tree = Tree::new(&common::test_temp_dir("kill-tree"));
        let prefix = format!("agy-ptc-test08-{}-{:?}", std::process::id(), h);
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_JOB_NAME_PREFIX", prefix.clone()));
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": tree.code, "cwd": common::repo_root().to_string_lossy() }));
        let procs = tree.wait_running(h);
        let job = format!("Local\\{prefix}-1");
        for (p, f) in procs.iter().zip(&tree.pid_files) {
            assert!(p.in_named_job(&job), "{h:?}: {} (pid {}) is not in the execution job", f.display(), p.pid);
        }
        c.kill();
        assert_all_gone(h, &procs, Duration::from_secs(5), "agy-ptc was killed");
    }
}

/// 服务端用假 node：版本探测在闸门文件存在时卡住，其余调用转交真 node；并发 1，看得出槽位有没有被占住。
fn hanging_probe_spawn(gate: &Path) -> Spawn {
    Spawn::default()
        .env("AGY_PTC_NODE", common::fake_node().to_string_lossy())
        .env("FAKE_NODE_HANG", gate.to_string_lossy())
        .env("FAKE_NODE_VERSION", "v24.21.0")
        .env("FAKE_NODE_REAL", common::node_exe().to_string_lossy())
        .env("AGY_PTC_MAX_CONCURRENCY", "1")
}

fn hanging_probe_server(h: Handshake, gate: &Path) -> Client {
    Client::connect_with(h, hanging_probe_spawn(gate))
}

/// 等卡住的版本探测进程出现并打开它的句柄。
fn track_probe(h: Handshake, gate: &Path) -> Tracked {
    let f = PathBuf::from(format!("{}.pid", gate.display()));
    assert!(wait_until(Duration::from_secs(20), || pid_in(&f).is_some()), "{h:?}: probe did not start");
    Tracked::open(pid_in(&f).unwrap()).unwrap_or_else(|| panic!("{h:?}: probe not running"))
}

/// A1：首次调用的 Node 版本探测卡住时，取消立即生效：探测进程被终止、请求不发响应，后续调用照常（槽位已释放）。
#[test]
fn cancel_during_node_version_probe_kills_probe_and_frees_slot() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("probe-cancel");
        let _reaper = common::Reaper(dir.clone());
        let gate = dir.join("hang");
        std::fs::write(&gate, "").unwrap();
        let mut c = hanging_probe_server(h, &gate);
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": "return 1", "cwd": common::repo_root().to_string_lossy() }));
        let probe = track_probe(h, &gate);
        std::fs::remove_file(&gate).unwrap();
        c.cancel(id);
        assert!(wait_until(Duration::from_secs(1), || !probe.alive()), "{h:?}: probe survived the cancel");
        let t = Instant::now();
        assert_eq!(c.run_code("return 1"), ("1".to_string(), false), "{h:?}");
        assert!(t.elapsed() < Duration::from_secs(3), "{h:?}: next call waited {:?}", t.elapsed());
        assert!(c.wait(id, Duration::from_millis(200)).is_none(), "{h:?}: cancelled request got a response");
    }
}

/// D4：版本探测同样受本次请求的截止时间约束：到点返回超时标记（不超出 2 秒收尾余量），探测进程被终止。
/// 截止时间取 3 秒：假 node 每次运行测试都会新编译，首次启动加上并行用例争抢，1 秒内可能还没写出 pid 就被终止。
#[test]
fn node_version_probe_obeys_the_call_deadline() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("probe-deadline");
        let _reaper = common::Reaper(dir.clone());
        let gate = dir.join("hang");
        std::fs::write(&gate, "").unwrap();
        let mut c = hanging_probe_server(h, &gate);
        let t = Instant::now();
        let id = c.alloc_id();
        c.send_call(
            id,
            "run_code",
            json!({ "code": "return 1", "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 3000 }),
        );
        let probe = track_probe(h, &gate);
        let (text, is_error) = text_of(&c.wait(id, Duration::from_secs(20)).expect("response"));
        assert_eq!((text.as_str(), is_error), ("[timeout after 3s]", true), "{h:?}");
        assert!(t.elapsed() < Duration::from_secs(5), "{h:?}: returned after {:?}", t.elapsed());
        assert!(wait_until(Duration::from_secs(1), || !probe.alive()), "{h:?}: probe survived the deadline");
    }
}

/// D4 补充：探测进程比截止时间还慢（还没写出 pid）时，同样到点返回超时标记，探测进程被终止。
/// 假 node 先睡 1.5 秒再写 pid 并卡住；它若活过了 1 秒的截止时间，pid 文件会在之后出现。
#[test]
fn node_version_probe_slower_than_the_deadline_is_killed() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("probe-slow");
        let _reaper = common::Reaper(dir.clone());
        let gate = dir.join("hang");
        std::fs::write(&gate, "").unwrap();
        let mut c = Client::connect_with(h, hanging_probe_spawn(&gate).env("FAKE_SLEEP_MS", "1500"));
        let t = Instant::now();
        let id = c.alloc_id();
        c.send_call(
            id,
            "run_code",
            json!({ "code": "return 1", "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 1000 }),
        );
        let (text, is_error) = text_of(&c.wait(id, Duration::from_secs(20)).expect("response"));
        assert_eq!((text.as_str(), is_error), ("[timeout after 1s]", true), "{h:?}");
        assert!(t.elapsed() < Duration::from_secs(3), "{h:?}: returned after {:?}", t.elapsed());
        let pid_file = PathBuf::from(format!("{}.pid", gate.display()));
        assert!(!wait_until(Duration::from_secs(3), || pid_file.exists()), "{h:?}: probe survived the deadline");
    }
}
