//! ticket 12：并发、排队与调用隔离（主接缝黑盒）。
//!
//! 并发上限用正式变量 `AGY_PTC_MAX_CONCURRENCY` 和测试专用变量 `AGY_PTC_TEST_MAX_CONCURRENCY_CAP` 调小。
//! 需要"同时在跑"的程序用文件做闸门：程序启动后写 `<名字>.start`，再轮询 `go` 文件，出现后才结束。
use crate::common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::proc::Tracked;
use common::{Client, Handshake, Spawn, text_of, wait_until};

const MAX: &str = "AGY_PTC_MAX_CONCURRENCY";
const CAP: &str = "AGY_PTC_TEST_MAX_CONCURRENCY_CAP";

/// 文件闸门。
struct Gate {
    dir: PathBuf,
}

impl Gate {
    fn new(tag: &str) -> Gate {
        Gate { dir: common::test_temp_dir(tag) }
    }

    fn start_file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.start"))
    }

    /// 启动后写开始标记，等到 `go` 出现，再执行 `then`（JS 语句）。
    fn program(&self, name: &str, then: &str) -> String {
        format!(
            r#"const fs = require("fs");
            fs.writeFileSync({start}, String(process.pid));
            while (!fs.existsSync({go})) await new Promise((r) => setTimeout(r, 50));
            {then}"#,
            start = common::path_js(&self.start_file(name)),
            go = common::path_js(&self.dir.join("go")),
        )
    }

    fn started(&self, names: &[String]) -> usize {
        names.iter().filter(|n| self.start_file(n).exists()).count()
    }

    fn open(&self) {
        std::fs::write(self.dir.join("go"), "").unwrap();
    }
}

fn names(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}{i}")).collect()
}

/// 一次发出 `n` 个闸门调用，确认恰好 `limit` 个开始运行且保持不变；打开闸门后全部正常完成。
fn assert_limit(h: Handshake, spawn: Spawn, n: usize, limit: usize) {
    let gate = Gate::new("limit");
    let mut c = Client::connect_with(h, spawn);
    let names = names("p", n);
    let ids: Vec<i64> = names
        .iter()
        .map(|name| {
            let id = c.alloc_id();
            let code = gate.program(name, &format!("return {}", common::js_str(name)));
            c.send_call(
                id,
                "run_code",
                json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 60000 }),
            );
            id
        })
        .collect();
    assert!(
        wait_until(Duration::from_secs(20), || gate.started(&names) >= limit),
        "{h:?}: only {} of {limit} started",
        gate.started(&names)
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(gate.started(&names), limit, "{h:?}: running programs exceed the limit");
    gate.open();
    for (id, name) in ids.iter().zip(&names) {
        let r = c.wait(*id, Duration::from_secs(30)).expect("response");
        assert_eq!(text_of(&r), (name.clone(), false), "{h:?}");
    }
    assert_eq!(gate.started(&names), n, "{h:?}");
}

/// 默认同时运行 4 个程序，第 5 个排队，前面的结束后照常执行。
#[test]
fn default_limit_is_four_and_the_rest_queue() {
    for &h in Handshake::matrix() {
        assert_limit(h, Spawn::default(), 5, 4);
    }
}

/// 正式环境变量可以调整并发上限。
#[test]
fn limit_is_configurable_by_env() {
    for &h in Handshake::matrix() {
        assert_limit(h, Spawn::default().env(MAX, "2"), 3, 2);
    }
}

/// 正式变量超出硬上限时按硬上限（这里用测试专用变量把硬上限 16 调小到 2）。
#[test]
fn limit_is_capped() {
    for &h in Handshake::matrix() {
        assert_limit(h, Spawn::default().env(MAX, "99").env(CAP, "2"), 3, 2);
    }
}

/// 排队期间到了截止时间：返回 `[queue timeout after Ns]`，程序没有运行，不额外收尾。
#[test]
fn queue_timeout_returns_its_own_marker() {
    for &h in Handshake::matrix() {
        let gate = Gate::new("queue-timeout");
        let mut c = Client::connect_with(h, Spawn::default().env(MAX, "1"));
        let holder = c.alloc_id();
        c.send_call(
            holder,
            "run_code",
            json!({
                "code": gate.program("holder", "return 1"),
                "cwd": common::repo_root().to_string_lossy(),
                "timeout_ms": 60000
            }),
        );
        assert!(wait_until(Duration::from_secs(20), || gate.start_file("holder").exists()), "{h:?}");
        let t0 = Instant::now();
        let r = c.call(
            "run_code",
            json!({
                "code": gate.program("queued", "return 2"),
                "cwd": common::repo_root().to_string_lossy(),
                "timeout_ms": 1500
            }),
            Duration::from_secs(20),
        );
        let elapsed = t0.elapsed();
        assert_eq!(text_of(&r), ("[queue timeout after 1.5s]".to_string(), true), "{h:?}");
        assert!(elapsed >= Duration::from_millis(1500) && elapsed < Duration::from_millis(2500), "{h:?}: {elapsed:?}");
        gate.open();
        assert_eq!(text_of(&c.wait(holder, Duration::from_secs(20)).unwrap()), ("1".to_string(), false), "{h:?}");
        std::thread::sleep(Duration::from_millis(500));
        assert!(!gate.start_file("queued").exists(), "{h:?}: timed-out queued program ran");
    }
}

/// 排队时间计入截止时间：排了 2 秒的调用，仍在收到调用后 4 秒超时。
#[test]
fn queued_time_counts_toward_the_deadline() {
    for &h in Handshake::matrix() {
        let gate = Gate::new("queue-deadline");
        let mut c = Client::connect_with(h, Spawn::default().env(MAX, "1"));
        let holder = c.alloc_id();
        c.send_call(
            holder,
            "run_code",
            json!({
                "code": gate.program("holder", "return 1"),
                "cwd": common::repo_root().to_string_lossy(),
                "timeout_ms": 60000
            }),
        );
        assert!(wait_until(Duration::from_secs(20), || gate.start_file("holder").exists()), "{h:?}");
        let id = c.alloc_id();
        let t0 = Instant::now();
        let started = gate.start_file("late");
        let code = format!(
            r#"require("fs").writeFileSync({}, ""); await new Promise((r) => setTimeout(r, 60000));"#,
            common::path_js(&started)
        );
        c.send_call(
            id,
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 4000 }),
        );
        std::thread::sleep(Duration::from_millis(2000));
        assert!(!started.exists(), "{h:?}: queued program started early");
        gate.open();
        assert!(wait_until(Duration::from_secs(5), || started.exists()), "{h:?}: queued program never started");
        let r = c.wait(id, Duration::from_secs(20)).expect("response");
        let elapsed = t0.elapsed();
        let (text, is_error) = text_of(&r);
        assert!(is_error && text == "[timeout after 4s]", "{h:?}: {text}");
        assert!(elapsed >= Duration::from_millis(4000) && elapsed < Duration::from_millis(5500), "{h:?}: {elapsed:?}");
        let _ = c.wait(holder, Duration::from_secs(20)).expect("holder response");
    }
}

/// 排队中取消：立即出队、不返回响应；槽位空出后它的程序始终没有运行，后发的请求照常执行。
#[test]
fn cancel_while_queued_dequeues_immediately() {
    for h in Handshake::ALL {
        let gate = Gate::new("queue-cancel");
        let mut c = Client::connect_with(h, Spawn::default().env(MAX, "1"));
        let holder = c.alloc_id();
        c.send_call(
            holder,
            "run_code",
            json!({
                "code": gate.program("holder", "return 1"),
                "cwd": common::repo_root().to_string_lossy(),
                "timeout_ms": 60000
            }),
        );
        assert!(wait_until(Duration::from_secs(20), || gate.start_file("holder").exists()), "{h:?}");
        let cancelled = c.alloc_id();
        c.send_call(
            cancelled,
            "run_code",
            json!({
                "code": gate.program("cancelled", "return 2"),
                "cwd": common::repo_root().to_string_lossy(),
                "timeout_ms": 60000
            }),
        );
        std::thread::sleep(Duration::from_millis(300));
        c.cancel(cancelled);
        std::thread::sleep(Duration::from_millis(300));
        let next = c.alloc_id();
        c.send_call(
            next,
            "run_code",
            json!({
                "code": gate.program("next", "return 3"),
                "cwd": common::repo_root().to_string_lossy(),
                "timeout_ms": 60000
            }),
        );
        std::thread::sleep(Duration::from_millis(300));
        gate.open();
        assert_eq!(text_of(&c.wait(holder, Duration::from_secs(20)).unwrap()), ("1".to_string(), false), "{h:?}");
        assert_eq!(text_of(&c.wait(next, Duration::from_secs(20)).unwrap()), ("3".to_string(), false), "{h:?}");
        assert!(!gate.start_file("cancelled").exists(), "{h:?}: cancelled queued program ran");
        assert!(c.wait(cancelled, Duration::from_millis(500)).is_none(), "{h:?}: cancelled request was answered");
    }
}

/// 两个并发调用的全局变量、cwd、env 互不影响，下一次调用也看不到它们。
#[test]
fn concurrent_calls_are_isolated() {
    for &h in Handshake::matrix() {
        let gate = Gate::new("isolation");
        let mut c = Client::connect(h);
        let ids: Vec<(i64, String, PathBuf)> = ["a", "b"]
            .iter()
            .map(|name| {
                let dir = gate.dir.join(format!("cwd-{name}"));
                std::fs::create_dir_all(&dir).unwrap();
                let setup = format!(
                    r#"globalThis.shared = {n}; process.chdir({d}); process.env.AGY_PTC_ISO = {n};"#,
                    n = common::js_str(name),
                    d = common::path_js(&dir),
                );
                let report = r#"return [globalThis.shared, require("path").basename(process.cwd()), process.env.AGY_PTC_ISO].join(",")"#;
                // 两边都设置完、互相看到对方已开始后再读，保证读取发生在并发期间
                let code = format!("{setup}\n{}", gate.program(name, report));
                let id = c.alloc_id();
                c.send_call(
                    id,
                    "run_code",
                    json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 60000 }),
                );
                (id, name.to_string(), dir)
            })
            .collect();
        let all: Vec<String> = ids.iter().map(|(_, n, _)| n.clone()).collect();
        assert!(wait_until(Duration::from_secs(20), || gate.started(&all) == 2), "{h:?}");
        gate.open();
        for (id, name, _) in &ids {
            let r = c.wait(*id, Duration::from_secs(20)).expect("response");
            assert_eq!(text_of(&r), (format!("{name},cwd-{name},{name}"), false), "{h:?}");
        }
        let (text, _) =
            c.run_code(r#"return [typeof globalThis.shared, process.env.AGY_PTC_ISO ?? "unset"].join(",")"#);
        assert_eq!(text, "undefined,unset", "{h:?}");
    }
}

/// 句柄隔离：多个调用同时启动，其中一半派生常驻的守护进程后干净结束（守护进程被保留）。
/// 每个 Node 只继承自己的三根管道，所以守护进程不会占着别的调用的管道，所有调用都按时收到 EOF 返回。
#[test]
fn daemon_left_by_one_call_does_not_block_another() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("handles");
        let sleeper = dir.join("sleeper.cjs");
        std::fs::write(
            &sleeper,
            "require('fs').writeFileSync(process.argv[2], String(process.pid)); setTimeout(() => {}, 60000);\n",
        )
        .unwrap();
        let _reaper = common::Reaper(dir.clone());
        let mut c = Client::connect_with(h, Spawn::default().env(MAX, "16"));
        let mut daemons: Vec<Tracked> = Vec::new();
        for round in 0..3 {
            let mut calls: Vec<(i64, PathBuf)> = Vec::new();
            for i in 0..8 {
                let pid_file = dir.join(format!("daemon-{round}-{i}.pid"));
                let code = if i % 2 == 0 {
                    format!(
                        r#"const cp = require("child_process");
                        cp.spawn(process.execPath, [{s}, {p}], {{ stdio: "ignore", windowsHide: true, detached: true }}).unref();
                        while (!require("fs").existsSync({p})) await new Promise((r) => setTimeout(r, 20));
                        return "leaker""#,
                        s = common::path_js(&sleeper),
                        p = common::path_js(&pid_file),
                    )
                } else {
                    r#"await new Promise((r) => setTimeout(r, 300)); return "quick""#.to_string()
                };
                let id = c.alloc_id();
                c.send_call(
                    id,
                    "run_code",
                    json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 10000 }),
                );
                calls.push((id, pid_file));
            }
            let t0 = Instant::now();
            for (i, (id, pid_file)) in calls.iter().enumerate() {
                let r = c.wait(*id, Duration::from_secs(20)).expect("response");
                daemons.extend(Tracked::open_pid_file(pid_file));
                let want = if i % 2 == 0 { "leaker" } else { "quick" };
                assert_eq!(text_of(&r), (want.to_string(), false), "{h:?} round {round} call {i}");
            }
            assert!(t0.elapsed() < Duration::from_secs(6), "{h:?} round {round}: {:?}", t0.elapsed());
        }
        assert!(daemons.iter().any(|d| d.alive()), "{h:?}: daemons should survive a clean finish");
        drop(daemons); // Tracked 析构时强杀
    }
}

/// 守护进程继承并占着自己调用的 stdout（`stdio: "inherit"`）：同时启动的另一个调用照常收到 EOF、按时返回。
/// 留守护进程的调用本身在 Node 退出后按孤儿管道规则排空（静默 150 ms 即断开读端），干净结束、不等整段超时。
#[test]
fn daemon_holding_inherited_pipe_does_not_block_another_call() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("inherit");
        let _reaper = common::Reaper(dir.clone());
        let sleeper = dir.join("sleeper.cjs");
        std::fs::write(
            &sleeper,
            "require('fs').writeFileSync(process.argv[2], String(process.pid)); setTimeout(() => {}, 60000);
",
        )
        .unwrap();
        let pid_file = dir.join("daemon.pid");
        let mut c = Client::connect(h);
        let holder = c.alloc_id();
        let code = format!(
            r#"require("child_process").spawn(process.execPath, [{s}, {p}], {{ stdio: "inherit", windowsHide: true, detached: true }}).unref();
            while (!require("fs").existsSync({p})) await new Promise((r) => setTimeout(r, 20));
            return "holder""#,
            s = common::path_js(&sleeper),
            p = common::path_js(&pid_file),
        );
        let t0 = Instant::now();
        c.send_call(
            holder,
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 10000 }),
        );
        let quick = c.alloc_id();
        c.send_call(
            quick,
            "run_code",
            json!({
                "code": "await new Promise((r) => setTimeout(r, 300)); return 'quick'",
                "cwd": common::repo_root().to_string_lossy()
            }),
        );
        let r = c.wait(quick, Duration::from_secs(20)).expect("quick response");
        assert_eq!(text_of(&r), ("quick".to_string(), false), "{h:?}");
        assert!(t0.elapsed() < Duration::from_millis(2500), "{h:?}: {:?}", t0.elapsed());
        let r = c.wait(holder, Duration::from_secs(20)).expect("holder response");
        assert_eq!(text_of(&r), ("holder".to_string(), false), "{h:?}");
        assert!(t0.elapsed() < Duration::from_millis(3000), "{h:?}: {:?}", t0.elapsed());
    }
}

/// 多个高噪声子进程并发执行期间，服务端 stdout 上每一行都是合法 JSON-RPC（由 Client 的读线程逐行校验）。
#[test]
fn noisy_concurrent_children_keep_stdout_clean() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let noise = r#"for (let i = 0; i < 2000; i++) { process.stdout.write("noise " + i + " \x1b[31m{\"x\":\n"); process.stderr.write("err " + i + "\n"); }"#;
        let code = format!(
            r#"const cp = require("child_process");
            const kid = () => new Promise((r) => cp.spawn(process.execPath, ["-e", {n}], {{ stdio: "inherit", windowsHide: true }}).on("exit", r));
            const viaRun = run(process.execPath, ["-e", {n}]);
            await Promise.all([kid(), kid(), viaRun]);
            console.log("{{not json");
            console.error("stderr noise");
            return "done""#,
            n = common::js_str(noise),
        );
        let ids: Vec<i64> = (0..6)
            .map(|_| {
                let id = c.alloc_id();
                c.send_call(
                    id,
                    "run_code",
                    json!({
                        "code": code,
                        "cwd": common::repo_root().to_string_lossy(),
                        "timeout_ms": 60000,
                        "max_output_bytes": 512
                    }),
                );
                id
            })
            .collect();
        for id in ids {
            let r: Value = c.wait(id, Duration::from_secs(60)).expect("response");
            let (text, is_error) = text_of(&r);
            assert!(!is_error && text.ends_with("done"), "{h:?}: {text}");
        }
        let rest = c.shutdown(Duration::from_secs(10));
        assert!(rest.iter().all(|m| m["jsonrpc"] == "2.0"), "{h:?}");
    }
}

/// Reaper 清理 `.pid` 文件时校验进程创建时间：跳过晚于 `.pid` 写入时间的复用 PID，但仍强杀真正的残留进程。
#[test]
fn reaper_skips_recycled_pid_and_kills_live_owner() {
    use std::process::{Command, Stdio};
    use std::time::SystemTime;

    let dir = common::test_temp_dir("reaper-pid-reuse");
    let _rm = common::TempRoot(dir.clone());
    let mut child = Command::new(common::node_exe())
        .args(["-e", "setTimeout(() => {}, 30000)"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleeper");
    let tracked = Tracked::open(child.id()).expect("track sleeper");

    // 模拟已退出进程的陈旧 .pid（写入时间早于新进程创建时间）：Reaper 不应误杀
    let stale_dir = dir.join("stale");
    std::fs::create_dir_all(&stale_dir).unwrap();
    let stale_pid = stale_dir.join("old.pid");
    std::fs::write(&stale_pid, child.id().to_string()).unwrap();
    let earlier = SystemTime::now() - Duration::from_secs(10);
    std::fs::OpenOptions::new().write(true).open(&stale_pid).unwrap().set_modified(earlier).unwrap();
    drop(common::Reaper(stale_dir));
    assert!(tracked.alive(), "Reaper 误杀了创建时间晚于 .pid 文件的复用 PID 进程");

    // 模拟真实残留进程的 .pid（写入时间晚于进程创建时间）：Reaper 必须强杀
    let live_dir = dir.join("live");
    std::fs::create_dir_all(&live_dir).unwrap();
    std::fs::write(live_dir.join("cur.pid"), child.id().to_string()).unwrap();
    drop(common::Reaper(live_dir));
    assert!(common::wait_until(Duration::from_secs(2), || !tracked.alive()), "Reaper 未强杀真实残留进程");
    let _ = child.wait();
}
