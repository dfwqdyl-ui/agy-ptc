//! 验收 P0：进程生命周期——超时、取消、崩溃与进程残留（主接缝黑盒）。
//!
//! - 浸泡（重量级，`AGY_PTC_TEST_HEAVY=1`）：同一个服务进程上连续执行 63 次混合调用（正常结束、整段超时、取消、
//!   `process.exit(非零)`、强杀 Node、单条命令超时后的不干净结束、干净结束留下守护进程），结束后断言：
//!   本用例派生的进程没有残留（按本用例临时目录过滤命令行）、监管进程的句柄数和内存增长有界。
//! - 在多个调用执行中途强杀 agy-ptc.exe：所有进程树（含断链孙进程和 detached 进程）都被清理。
//!
//! 会触发 Job 终止的轮次都按闸门约定写：程序写好 pid 文件后等 `go`，测试先打开句柄再放行，避免 PID 复用误判。
use crate::common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use common::proc::Tracked;
use common::{Client, Handshake, Spawn, path_js, text_of, wait_until};
use common::{MB, MarkedReaper, heavy, pid_in, pids_with_marker, stats, wait_marker_gone};

/// 每个用例的工作目录：守护进程脚本放在这里，所以命令行含这个目录的进程都是本用例派生的。
struct Fixture {
    base: PathBuf,
    sleeper: PathBuf,
    cmd_kid: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let base = common::test_temp_dir(tag);
        let sleeper = base.join("sleeper.cjs");
        std::fs::write(
            &sleeper,
            "require('fs').writeFileSync(process.argv[2], String(process.pid)); setTimeout(() => {}, 600000);\n",
        )
        .unwrap();
        // 被 run() 启动的命令：经 `cmd /c start /b` 拉起一个断链的孙进程，然后一直等
        let cmd_kid = base.join("cmd-kid.cjs");
        std::fs::write(
            &cmd_kid,
            r#"const [sleeper, pid] = process.argv.slice(2);
require("child_process").spawn("cmd.exe", ["/d", "/s", "/c", `"start "" /b "${process.execPath}" "${sleeper}" "${pid}""`],
  { stdio: "ignore", windowsHide: true, windowsVerbatimArguments: true });
setTimeout(() => {}, 600000);
"#,
        )
        .unwrap();
        Fixture { base, sleeper, cmd_kid }
    }

    fn marker(&self) -> String {
        self.base.to_string_lossy().into_owned()
    }

    /// 一轮的目录与程序前导（定义 pid 文件、闸门、派生守护进程和断链孙进程的辅助函数）。
    fn round(&self, name: &str) -> (PathBuf, String) {
        let dir = self.base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let prelude = format!(
            r#"const cp = require("child_process"), fs = require("fs"), path = require("path");
            const node = process.execPath, sleeper = {sleeper}, cmdKid = {cmd_kid}, dir = {dir};
            const pid = (n) => path.join(dir, n + ".pid");
            const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
            const opts = {{ stdio: "ignore", windowsHide: true }};
            const daemon = () => cp.spawn(node, [sleeper, pid("daemon")], {{ ...opts, detached: true }}).unref();
            const broken = () => cp.spawn("cmd.exe", ["/d", "/s", "/c", `"start "" /b "${{node}}" "${{sleeper}}" "${{pid("grand")}}""`], {{ ...opts, windowsVerbatimArguments: true }});
            const child = () => cp.spawn(node, [sleeper, pid("child")], opts);
            const waitPids = async (...ns) => {{ while (!ns.every((n) => fs.existsSync(pid(n)) && fs.readFileSync(pid(n), "utf8"))) await sleep(20); }};
            const gate = async () => {{ fs.writeFileSync(path.join(dir, "ready"), ""); while (!fs.existsSync(path.join(dir, "go"))) await sleep(20); }};
            fs.writeFileSync(pid("node"), String(process.pid));
            "#,
            sleeper = path_js(&self.sleeper),
            cmd_kid = path_js(&self.cmd_kid),
            dir = path_js(&dir),
        );
        (dir, prelude)
    }
}

/// 等这一轮的程序写好 `ready` 和指定的 pid 文件，打开句柄（进程已不在时返回 None：它没有残留）。
fn open_round(dir: &Path, names: &[&str], ctx: &str) -> Vec<(String, Option<Tracked>)> {
    assert!(
        wait_until(Duration::from_secs(30), || dir.join("ready").exists()
            && names.iter().all(|n| pid_in(&dir.join(format!("{n}.pid"))).is_some())),
        "{ctx}: 程序没有就绪: {:?}",
        std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
    );
    names
        .iter()
        .map(|n| {
            let pid = pid_in(&dir.join(format!("{n}.pid"))).unwrap();
            (n.to_string(), Tracked::open(pid))
        })
        .collect()
}

fn open_gate(dir: &Path) {
    std::fs::write(dir.join("go"), "").unwrap();
}

fn assert_dead(procs: &[(String, Option<Tracked>)], within: Duration, ctx: &str) {
    let alive = || procs.iter().filter(|(_, t)| t.as_ref().is_some_and(|t| t.alive())).map(|(n, _)| n.clone());
    assert!(wait_until(within, || alive().next().is_none()), "{ctx}: 残留进程: {:?}", alive().collect::<Vec<_>>());
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Normal,
    Timeout,
    Cancel,
    Exit,
    KillNode,
    CommandTimeout,
    CleanDaemon,
}

const KINDS: [Kind; 7] =
    [Kind::Normal, Kind::Timeout, Kind::Cancel, Kind::Exit, Kind::KillNode, Kind::CommandTimeout, Kind::CleanDaemon];

/// 执行一轮；返回干净结束后按 spec 应当保留的守护进程。
fn soak_round(c: &mut Client, fx: &Fixture, i: usize, kind: Kind, cancelled: &mut Vec<i64>) -> Vec<Tracked> {
    let ctx = format!("round {i} {kind:?}");
    let (dir, prelude) = fx.round(&format!("r{i}"));
    let hold = "await gate(); await sleep(600000);";
    let tree = "daemon(); broken(); child(); await waitPids(\"daemon\", \"grand\", \"child\");";
    let id = c.alloc_id();
    match kind {
        Kind::Normal => {
            let code = format!(
                "{prelude} const r = await run(node, [\"-e\", \"console.log('kid')\"]); console.log(r.stdout.trim()); return \"ok {i}\""
            );
            c.send_call(id, "run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
            let r = text_of(&c.wait(id, Duration::from_secs(60)).expect("response"));
            assert_eq!(r, (format!("kid\nok {i}"), false), "{ctx}");
            let node = open_round_node(&dir);
            assert_dead(&node, Duration::from_secs(5), &ctx);
            vec![]
        }
        Kind::Exit => {
            c.send_call(
                id,
                "run_code",
                json!({
                    "code": format!("{prelude} console.log(\"x\"); process.exit(3)"),
                    "cwd": common::repo_root().to_string_lossy()
                }),
            );
            let r = text_of(&c.wait(id, Duration::from_secs(60)).expect("response"));
            assert_eq!(r, ("x\n[exit 3]".to_string(), false), "{ctx}");
            vec![]
        }
        Kind::Timeout | Kind::Cancel | Kind::KillNode => {
            let timeout = if matches!(kind, Kind::Timeout) { 5000 } else { 60000 };
            c.send_call(
                id,
                "run_code",
                json!({
                    "code": format!("{prelude} {tree} {hold}"),
                    "cwd": common::repo_root().to_string_lossy(),
                    "timeout_ms": timeout
                }),
            );
            let mut procs = open_round(&dir, &["node", "daemon", "grand", "child"], &ctx);
            open_gate(&dir);
            match kind {
                Kind::Timeout => {
                    let r = text_of(&c.wait(id, Duration::from_secs(60)).expect("response"));
                    assert_eq!(r, ("[timeout after 5s]".to_string(), true), "{ctx}");
                }
                Kind::Cancel => {
                    c.cancel(id);
                    cancelled.push(id);
                }
                _ => {
                    drop(procs.remove(0)); // Tracked 析构时强杀 Node
                    let (text, is_error) = text_of(&c.wait(id, Duration::from_secs(60)).expect("response"));
                    assert!(is_error && text.contains("node exited without completing"), "{ctx}: {text}");
                }
            }
            assert_dead(&procs, Duration::from_secs(5), &ctx);
            vec![]
        }
        Kind::CommandTimeout => {
            let code = format!(
                "{prelude} const r = await run(node, [cmdKid, sleeper, pid(\"grand\")], {{ timeoutMs: 1500 }});
                await waitPids(\"grand\"); await gate(); return [r.timedOut, r.code];"
            );
            c.send_call(id, "run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
            let procs = open_round(&dir, &["node", "grand"], &ctx);
            open_gate(&dir);
            let r = text_of(&c.wait(id, Duration::from_secs(60)).expect("response"));
            assert_eq!(r, ("[true,null]".to_string(), false), "{ctx}");
            // 发生过单条命令超时：不干净结束，整个 Job 被终止，taskkill 漏掉的断链孙进程也不留
            assert_dead(&procs, Duration::from_secs(5), &ctx);
            vec![]
        }
        Kind::CleanDaemon => {
            c.send_call(
                id,
                "run_code",
                json!({
                    "code": format!("{prelude} daemon(); broken(); await waitPids(\"daemon\", \"grand\"); return \"kept\""),
                    "cwd": common::repo_root().to_string_lossy()
                }),
            );
            let r = text_of(&c.wait(id, Duration::from_secs(60)).expect("response"));
            assert_eq!(r, ("kept".to_string(), false), "{ctx}");
            ["daemon", "grand"]
                .iter()
                .map(|n| {
                    let pid = pid_in(&dir.join(format!("{n}.pid"))).unwrap();
                    let t = Tracked::open(pid).unwrap_or_else(|| panic!("{ctx}: 干净结束后 {n} 应保留"));
                    assert!(t.alive(), "{ctx}: 干净结束后 {n} 应保留");
                    t
                })
                .collect()
        }
    }
}

/// Node 进程本身的句柄（它在响应前就已经退出时返回 None）。
fn open_round_node(dir: &Path) -> Vec<(String, Option<Tracked>)> {
    vec![("node".into(), pid_in(&dir.join("node.pid")).and_then(Tracked::open))]
}

/// 采样前等计数稳定（tokio 阻塞线程等资源要过一阵才回收）。
fn settled_sample(pid: u32) -> stats::Sample {
    let mut last = stats::sample(pid);
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(500));
        let s = stats::sample(pid);
        if s.handles == last.handles {
            return s;
        }
        last = s;
    }
    last
}

#[test]
fn soak_mixed_calls_leave_no_residue_and_bounded_growth() {
    if !heavy("浸泡测试") {
        return;
    }
    for &h in Handshake::matrix() {
        let fx = Fixture::new("accept-soak");
        let _reaper = MarkedReaper(fx.base.clone());
        let mut c = Client::connect(h);
        let mut kept: Vec<Tracked> = vec![];
        let mut cancelled = vec![];
        let t0 = Instant::now();
        let mut samples = vec![];
        let rounds = KINDS.len() * 9;
        for i in 0..rounds {
            kept.extend(soak_round(&mut c, &fx, i, KINDS[i % KINDS.len()], &mut cancelled));
            if i + 1 == KINDS.len() * 2 || i + 1 == KINDS.len() * 5 || i + 1 == rounds {
                samples.push((i + 1, settled_sample(c.pid())));
            }
        }
        let elapsed = t0.elapsed();
        for (n, s) in &samples {
            eprintln!(
                "{h:?} after {n} rounds: handles={} ws={}MB peak_ws={}MB private={}MB",
                s.handles,
                s.working_set / MB,
                s.peak_working_set / MB,
                s.private / MB
            );
        }
        eprintln!("{h:?}: {rounds} rounds in {elapsed:?}");
        // 被取消的请求始终没有响应
        for id in &cancelled {
            assert!(c.wait(*id, Duration::from_millis(100)).is_none(), "{h:?}: cancelled request {id} was answered");
        }
        // 干净结束留下的守护进程仍在，其余本用例派生的进程全部不在
        assert!(kept.iter().all(|t| t.alive()), "{h:?}: 干净结束保留的守护进程被误杀");
        let mut left = pids_with_marker(&fx.marker());
        left.sort();
        let mut want: Vec<u32> = kept.iter().map(|t| t.pid).collect();
        want.sort();
        assert_eq!(left, want, "{h:?}: 除干净结束保留的守护进程外有残留进程");
        drop(kept);
        assert!(wait_marker_gone(&fx.marker(), Duration::from_secs(5)).is_empty(), "{h:?}");
        // 增长有界：比较预热后（第 14 轮）与结束时
        let (first, last) = (samples[0].1, samples[samples.len() - 1].1);
        let dh = i64::from(last.handles) - i64::from(first.handles);
        let dws = last.working_set as i64 - first.working_set as i64;
        let dpriv = last.private as i64 - first.private as i64;
        eprintln!("{h:?}: growth handles={dh} ws={}MB private={}MB", dws / MB as i64, dpriv / MB as i64);
        assert!(dh <= 60, "{h:?}: 句柄数增长 {dh}（{} -> {}）", first.handles, last.handles);
        assert!(dws <= 30 * MB as i64, "{h:?}: 工作集增长 {} MB", dws / MB as i64);
        assert!(dpriv <= 30 * MB as i64, "{h:?}: 私有内存增长 {} MB", dpriv / MB as i64);
        assert!(last.peak_working_set < 100 * MB, "{h:?}: 峰值工作集 {} MB", last.peak_working_set / MB);
        let rest = c.shutdown(Duration::from_secs(10));
        assert!(rest.iter().all(|m| !cancelled.contains(&m["id"].as_i64().unwrap_or(-1))), "{h:?}");
    }
}

/// 多个调用执行中途（另有两个在排队）强杀 agy-ptc.exe：每个调用的整棵进程树——Node、普通子进程、
/// 断链孙进程、detached 进程——都被操作系统经 Job 清理；排队中的程序始终没有运行。
#[test]
fn killing_agy_ptc_mid_calls_cleans_every_tree() {
    for &h in Handshake::matrix() {
        let fx = Fixture::new("accept-kill");
        let _reaper = MarkedReaper(fx.base.clone());
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_MAX_CONCURRENCY", "4"));
        let tree = "daemon(); broken(); child(); await waitPids(\"daemon\", \"grand\", \"child\");";
        let mut running = vec![];
        for i in 0..4 {
            let (dir, prelude) = fx.round(&format!("run{i}"));
            let id = c.alloc_id();
            c.send_call(
                id,
                "run_code",
                json!({
                    "code": format!("{prelude} {tree} await gate(); await sleep(600000);"),
                    "cwd": common::repo_root().to_string_lossy()
                }),
            );
            running.push(dir);
        }
        // 先发 4 个 running 并等它们全部占满 4 个并发槽位，再发 2 个 queued，
        // 避免 6 个请求并发到达 tokio 时 queued 抢先拿到槽位把某个 running 挤进队列导致假失败。
        let procs: Vec<(String, Option<Tracked>)> = running
            .iter()
            .enumerate()
            .flat_map(|(i, d)| {
                open_round(d, &["node", "daemon", "grand", "child"], &format!("{h:?} run{i}"))
                    .into_iter()
                    .map(move |(n, t)| (format!("run{i}/{n}"), t))
            })
            .collect();
        assert!(procs.iter().all(|(_, t)| t.as_ref().is_some_and(|t| t.alive())), "{h:?}: 进程树没有全部就绪");
        let queued: Vec<PathBuf> = (0..2)
            .map(|i| {
                let (dir, prelude) = fx.round(&format!("queued{i}"));
                let id = c.alloc_id();
                c.send_call(
                    id,
                    "run_code",
                    json!({
                        "code": format!("{prelude} daemon(); await sleep(600000);"),
                        "cwd": common::repo_root().to_string_lossy()
                    }),
                );
                dir
            })
            .collect();
        std::thread::sleep(Duration::from_millis(200));
        c.kill();
        assert_dead(&procs, Duration::from_secs(5), &format!("{h:?} after killing agy-ptc"));
        let left = wait_marker_gone(&fx.marker(), Duration::from_secs(5));
        assert!(left.is_empty(), "{h:?}: 按标记仍有残留进程: {left:?}");
        for d in &queued {
            assert!(!d.join("node.pid").exists(), "{h:?}: 排队中的程序不应运行: {}", d.display());
        }
    }
}
