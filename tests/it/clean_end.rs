//! ticket 09：干净结束与不干净结束、单条命令超时（主接缝黑盒）。
//!
//! 守护进程夹具一律 `detached: true`（否则随启动它的 Node 退出被杀，测不出干净结束的放行），
//! pid 写进用例目录，由 `Reaper` 兜底强杀；要断言"已死"的进程在响应返回前就用 `Tracked` 打开句柄，避免 PID 复用误判。
//!
//! 另含不干净标记不依赖结果目录文件、taskkill 三条回退路径都杀掉命令的用例。
use crate::common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use common::proc::Tracked;
use common::{Client, Handshake, connect_in, path_js, pid_in, text_of, wait_until};

/// 用例目录下的夹具脚本。
struct Fixture {
    dir: PathBuf,
    /// `node launcher.cjs <自身 pid 文件> <守护 pid 文件> [stay]`：以 `detached` 启动 sleeper 作守护进程，
    /// 等它写好 pid 后退出（带 `stay` 时自己也留下睡 60 秒）。
    launcher: PathBuf,
    /// `node broken.cjs <自身 pid 文件> <孙进程 pid 文件>`：经 `cmd /c start /b` 启动 sleeper（cmd 随即退出，父子链断开），
    /// 自己留下睡 60 秒。
    broken: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let dir = common::test_temp_dir(tag);
        let sleeper = dir.join("sleeper.cjs");
        std::fs::write(
            &sleeper,
            "require('fs').writeFileSync(process.argv[2], String(process.pid)); setTimeout(() => {}, 60000);\n",
        )
        .unwrap();
        let launcher = dir.join("launcher.cjs");
        std::fs::write(
            &launcher,
            format!(
                r#"const fs = require('fs');
fs.writeFileSync(process.argv[2], String(process.pid));
require('child_process').spawn(process.execPath, [{s}, process.argv[3]], {{ stdio: 'ignore', windowsHide: true, detached: true }}).unref();
const wait = () => fs.existsSync(process.argv[3]) ? (process.argv[4] === 'stay' && setTimeout(() => {{}}, 60000)) : setTimeout(wait, 20);
wait();
"#,
                s = path_js(&sleeper)
            ),
        )
        .unwrap();
        let broken = dir.join("broken.cjs");
        std::fs::write(
            &broken,
            format!(
                r#"const fs = require('fs');
fs.writeFileSync(process.argv[2], String(process.pid));
const cmd = `"start "" /b "${{process.execPath}}" "${{{s}}}" "${{process.argv[3]}}""`;
require('child_process').spawn('cmd.exe', ['/d', '/s', '/c', cmd], {{ stdio: 'ignore', windowsHide: true, windowsVerbatimArguments: true }});
setTimeout(() => {{}}, 60000);
"#,
                s = path_js(&sleeper)
            ),
        )
        .unwrap();
        Fixture { dir, launcher, broken }
    }

    fn pid_file(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.pid"))
    }

    /// 程序片段：定义 `waitGo()`，轮询等测试创建闸门文件。测试拿到所有进程句柄后才放行，
    /// 避免 Job 在测试打开句柄之前就被终止（PID 文件里的进程已不在）。
    fn gate_js(&self) -> String {
        format!(
            "const waitGo = async () => {{ while (!require('fs').existsSync({})) await new Promise((r) => setTimeout(r, 10)); }};\n",
            path_js(&self.dir.join("go"))
        )
    }

    /// 放行程序（见 `gate_js`）。
    fn open_gate(&self) {
        std::fs::write(self.dir.join("go"), "").unwrap();
    }

    /// 等 pid 文件出现并打开进程句柄。
    fn track(&self, h: Handshake, name: &str) -> Tracked {
        let f = self.pid_file(name);
        assert!(wait_until(Duration::from_secs(20), || pid_in(&f).is_some()), "{h:?}: no pid file {name}");
        let pid = pid_in(&f).unwrap();
        Tracked::open(pid).unwrap_or_else(|| panic!("{h:?}: {name} (pid {pid}) not running"))
    }
}

fn call(c: &mut Client, id: i64) -> (String, bool) {
    text_of(&c.wait(id, Duration::from_secs(60)).expect("tools/call response"))
}

/// 程序片段：轮询直到 pid 文件里的进程都已退出（最多 3 秒），返回是否全部退出。
const ALL_DEAD_JS: &str = r#"
const pidOf = (f) => Number(require("fs").readFileSync(f, "utf8"));
const alive = (pid) => { try { process.kill(pid, 0); return true; } catch { return false; } };
const allDead = async (files) => {
  const pids = files.map(pidOf);
  for (const end = Date.now() + 3000; Date.now() < end; await new Promise((r) => setTimeout(r, 50))) {
    if (!pids.some(alive)) return true;
  }
  return false;
};
"#;

/// 单条命令超时：只杀这条命令的进程树（程序返回前已死），同时跑着的另一条命令照常完成，
/// 程序捕获 `timedOut` 后继续执行；结束时整个 Job 被终止（干净结束本该保留的守护进程也被杀）。
/// 程序以 return 和 `process.exit(5)` 两种方式结束都一样。
#[test]
fn command_timeout_kills_only_its_tree_then_whole_job_at_end() {
    let other_js = "const fs = require('fs'); fs.writeFileSync(process.argv[1], String(process.pid)); const end = Date.now() + 15000; const wait = () => { if (fs.existsSync(process.argv[2])) { console.log('other done'); return; } if (Date.now() >= end) process.exit(1); setTimeout(wait, 15); }; wait();";
    for &h in Handshake::matrix() {
        for (ending, want_tail) in [("return out", ""), ("console.log(out); process.exit(5)", "\n[exit 5]")] {
            let fx = Fixture::new("cmd-timeout");
            let _reaper = common::Reaper(fx.dir.clone());
            // 显式保证 2 个 helper 槽位并清除继承的上限覆写，避免外部环境压成 1 时 other 占槽等待放行与 r 排队互等死锁。
            let mut c = Client::connect_with(
                h,
                common::Spawn::default()
                    .env("AGY_PTC_HELPER_CONCURRENCY", "2")
                    .env_remove("AGY_PTC_TEST_HELPER_CONCURRENCY_CAP"),
            );
            let code = format!(
                r#"{ALL_DEAD_JS}{gate}
                const fs = require("fs");
                const node = process.execPath;
                // 守护见证：干净结束时会被保留
                await run(node, [{launcher}, {w_l}, {w_d}]);
                await waitGo();
                const otherReady = {other_ready};
                const otherRelease = {other_release};
                const other = run(node, ["-e", {other_js}, otherReady, otherRelease]);
                let otherPid = 0;
                for (const end = Date.now() + 10000; Date.now() < end; await new Promise((r) => setTimeout(r, 15))) {{
                  if (fs.existsSync(otherReady)) {{
                    const p = Number(fs.readFileSync(otherReady, "utf8").trim());
                    if (Number.isInteger(p) && p > 0) {{ otherPid = p; break; }}
                  }}
                }}
                if (!otherPid) throw new Error("other command did not become ready within 10s");
                if (!alive(otherPid)) throw new Error("other command died before timeout command started");
                const t0 = Date.now();
                const r = await run(node, [{launcher}, {t_l}, {t_d}, "stay"], {{ timeoutMs: 1500 }});
                const elapsed = Date.now() - t0;
                const treeDead = await allDead([{t_l}, {t_d}]);
                if (!alive(otherPid)) throw new Error("other command died during command timeout");
                fs.writeFileSync(otherRelease, "");
                const o = await other;
                const out = JSON.stringify({{ timedOut: r.timedOut, code: r.code, treeDead, quick: elapsed >= 1400 && elapsed < 7000, other: [o.code, o.stdout.trim(), o.timedOut] }});
                {ending}"#,
                gate = fx.gate_js(),
                launcher = path_js(&fx.launcher),
                w_l = path_js(&fx.pid_file("w-launcher")),
                w_d = path_js(&fx.pid_file("w-daemon")),
                other_ready = path_js(&fx.dir.join("other-ready")),
                other_release = path_js(&fx.dir.join("other-release")),
                other_js = common::js_str(other_js),
                t_l = path_js(&fx.pid_file("t-launcher")),
                t_d = path_js(&fx.pid_file("t-daemon")),
            );
            let id = c.alloc_id();
            c.send_call(
                id,
                "run_code",
                json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 60000 }),
            );
            let witness = fx.track(h, "w-daemon");
            fx.open_gate();
            let (text, is_error) = call(&mut c, id);
            let want = format!(
                r#"{{"timedOut":true,"code":null,"treeDead":true,"quick":true,"other":[0,"other done",false]}}{want_tail}"#
            );
            assert_eq!((text.as_str(), is_error), (want.as_str(), false), "{h:?} {ending}");
            assert!(
                wait_until(Duration::from_secs(3), || !witness.alive()),
                "{h:?} {ending}: daemon survived an execution with a command timeout"
            );
        }
    }
}

/// 断链孙进程：命令经 `cmd /c start /b` 派生的孙进程（cmd 已退出，父子链断开）在单条命令超时时被 taskkill 漏掉，
/// 程序结束时随整个 Job 被清理。
/// 单条超时给 8 秒：孙进程必须在超时前起来，否则会和父进程一起被杀；原先给 3 秒，在 CI 上误报过。
#[test]
fn broken_chain_grandchild_survives_taskkill_but_not_the_end() {
    for &h in Handshake::matrix() {
        let fx = Fixture::new("broken-chain");
        let _reaper = common::Reaper(fx.dir.clone());
        let mut c = Client::connect(h);
        let code = format!(
            r#"{ALL_DEAD_JS}{gate}
            const p = run(process.execPath, [{broken}, {mid}, {gc}], {{ timeoutMs: 8000 }});
            const r = await p;
            const midDead = await allDead([{mid}]);
            await waitGo();
            return JSON.stringify({{ timedOut: r.timedOut, midDead, grandchildAlive: alive(pidOf({gc})) }});"#,
            gate = fx.gate_js(),
            broken = path_js(&fx.broken),
            mid = path_js(&fx.pid_file("mid")),
            gc = path_js(&fx.pid_file("grandchild")),
        );
        let id = c.alloc_id();
        c.send_call(
            id,
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 60000 }),
        );
        let gc = fx.track(h, "grandchild");
        fx.open_gate();
        let (text, is_error) = call(&mut c, id);
        assert_eq!(
            (text.as_str(), is_error),
            (r#"{"timedOut":true,"midDead":true,"grandchildAlive":true}"#, false),
            "{h:?}"
        );
        assert!(wait_until(Duration::from_secs(3), || !gc.alive()), "{h:?}: broken-chain grandchild survived the end");
    }
}

/// 没设 `timeoutMs` 时不另起计时器；设了才有一个（对照）。`timeoutMs` 非法时报错。
#[test]
fn no_timer_without_timeout_ms() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            const timers = () => process.getActiveResourcesInfo().filter((x) => x === "Timeout").length;
            const cmd = [process.execPath, ["-e", "setTimeout(() => {}, 500)"]];
            const base = timers();
            const p = run(...cmd);
            const without = timers() - base;
            await p;
            const q = run(...cmd, { timeoutMs: 30000 });
            const withT = timers() - base;
            const r = await q;
            let bad;
            try { await run(...cmd, { timeoutMs: "5" }); bad = "no error"; } catch (e) { bad = e.message; }
            return [without, withT, r.timedOut, r.code, bad].join("|");"#;
        let (text, is_error) = c.run_code(code);
        assert_eq!(
            (text.as_str(), is_error),
            ("0|1|false|0|run: timeoutMs must be a positive number of milliseconds", false),
            "{h:?}"
        );
    }
}

/// 干净结束：被 await 的命令派生的守护进程照常保留（同一夹具在超时用例里被清理，互为对照）。
#[test]
fn clean_end_keeps_daemon_spawned_by_command() {
    for &h in Handshake::matrix() {
        let fx = Fixture::new("clean-daemon");
        let _reaper = common::Reaper(fx.dir.clone());
        let mut c = Client::connect(h);
        let code = format!(
            "const r = await run(process.execPath, [{}, {}, {}]); return r.code",
            path_js(&fx.launcher),
            path_js(&fx.pid_file("launcher")),
            path_js(&fx.pid_file("daemon")),
        );
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        let daemon = fx.track(h, "daemon");
        assert_eq!(call(&mut c, id), ("0".to_string(), false), "{h:?}");
        std::thread::sleep(Duration::from_millis(1500));
        assert!(daemon.alive(), "{h:?}: daemon was killed after a clean end");
    }
}

/// 没 await 的命令在程序结束时被 Node 连带杀掉；它派生的守护进程按干净结束规则保留。设了 `timeoutMs` 也一样（计时随程序结束失效）。
#[test]
fn unawaited_command_is_killed_but_its_daemon_kept() {
    for (h, opts) in Handshake::matrix().iter().copied().flat_map(|h| [(h, ""), (h, ", { timeoutMs: 30000 }")]) {
        let fx = Fixture::new("unawaited");
        let _reaper = common::Reaper(fx.dir.clone());
        let mut c = Client::connect(h);
        let code = format!(
            r#"{gate}run(process.execPath, [{l}, {lp}, {dp}, "stay"]{opts});
            await waitGo();
            return "started""#,
            gate = fx.gate_js(),
            l = path_js(&fx.launcher),
            lp = path_js(&fx.pid_file("launcher")),
            dp = path_js(&fx.pid_file("daemon")),
        );
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        let cmd = fx.track(h, "launcher");
        let daemon = fx.track(h, "daemon");
        fx.open_gate();
        assert_eq!(call(&mut c, id), ("started".to_string(), false), "{h:?}");
        assert!(wait_until(Duration::from_secs(3), || !cmd.alive()), "{h:?}: unawaited command survived");
        std::thread::sleep(Duration::from_millis(1000));
        assert!(daemon.alive(), "{h:?}: daemon of the unawaited command was killed after a clean end");
    }
}

/// Node 被强杀、元数据缺失：按不干净结束终止整个 Job（干净结束本该保留的守护进程也被杀）。
#[test]
fn node_killed_without_meta_kills_whole_job() {
    for &h in Handshake::matrix() {
        let fx = Fixture::new("node-killed");
        let _reaper = common::Reaper(fx.dir.clone());
        let mut c = Client::connect(h);
        let code = format!(
            "{}await run(process.execPath, [{}, {}, {}]); await waitGo(); process.kill(process.pid)",
            fx.gate_js(),
            path_js(&fx.launcher),
            path_js(&fx.pid_file("launcher")),
            path_js(&fx.pid_file("daemon")),
        );
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        let daemon = fx.track(h, "daemon");
        fx.open_gate();
        let (text, is_error) = call(&mut c, id);
        assert!(is_error && text.contains("node exited without completing"), "{h:?}: {text}");
        assert!(wait_until(Duration::from_secs(3), || !daemon.alive()), "{h:?}: daemon survived a Node crash");
    }
}

/// `pwsh()` 与 `bash()` 同样支持 `timeoutMs`。
#[test]
fn pwsh_and_bash_honor_timeout_ms() {
    let require_all = std::env::var_os("AGY_PTC_TEST_REQUIRE_ALL").is_some();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        for (name, script) in [("pwsh", "Start-Sleep 30"), ("bash", "sleep 30")] {
            let code = format!(
                r#"const t0 = Date.now();
                try {{ const r = await {name}({s}, {{ timeoutMs: 1500 }});
                  return JSON.stringify({{ timedOut: r.timedOut, code: r.code, quick: Date.now() - t0 < 8000 }}); }}
                catch (e) {{ return "MISSING " + e.message; }}"#,
                s = common::js_str(script)
            );
            let (text, is_error) = c.run_code(&code);
            if text.starts_with("MISSING ") && text.contains("not found") && !require_all {
                eprintln!("SKIPPED: {name}: {text}");
                continue;
            }
            assert_eq!(
                (text.as_str(), is_error),
                (r#"{"timedOut":true,"code":null,"quick":true}"#, false),
                "{h:?} {name}"
            );
        }
    }
}

/// A5：不干净标记在运行时内存里置位、随元数据写出，不依赖结果目录里的文件：
/// 程序在单条命令超时后把结果目录里的文件都清掉，结束时整个 Job 仍被终止（守护进程不被放生）。
#[test]
fn unclean_flag_does_not_depend_on_files_in_the_result_dir() {
    for &h in Handshake::matrix() {
        let temp = common::temp_root("unclean");
        let _reaper = common::Reaper(temp.to_path_buf());
        let mut c = connect_in(h, &temp, &[]);
        let pid_file = temp.join("daemon.pid");
        let code = format!(
            r#"const fs = require("fs"), path = require("path"), cp = require("child_process");
            const d = cp.spawn(process.execPath, ["-e", "setTimeout(() => {{}}, 60000)"], {{ detached: true, stdio: "ignore", windowsHide: true }});
            d.unref();
            fs.writeFileSync({pid}, String(d.pid));
            const r = await run(process.execPath, ["-e", "setTimeout(() => {{}}, 60000)"], {{ timeoutMs: 300 }});
            const runs = path.join({temp}, "runs");
            for (const dir of fs.readdirSync(runs)) {{
              for (const f of fs.readdirSync(path.join(runs, dir))) if (!/^(meta\.json|return\.txt)$/.test(f)) fs.rmSync(path.join(runs, dir, f), {{ recursive: true, force: true }});
            }}
            return r.timedOut;"#,
            pid = common::path_js(&pid_file),
            temp = common::path_js(&temp),
        );
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(wait_until(Duration::from_secs(20), || pid_in(&pid_file).is_some()), "{h:?}: no daemon");
        let daemon = Tracked::open(pid_in(&pid_file).unwrap()).expect("daemon running");
        let (text, is_error) = text_of(&c.wait(id, Duration::from_secs(60)).expect("response"));
        assert_eq!((text.as_str(), is_error), ("true", false), "{h:?}");
        assert!(wait_until(Duration::from_secs(3), || !daemon.alive()), "{h:?}: daemon survived an unclean run");
    }
}

/// 假的系统根目录：`System32` 下放 `taskkill.exe`（`exe` 为 None 时放一个不是可执行文件的同名文件，启动必然失败）。
/// Node 启动时的 CSPRNG 要从 `%SystemRoot%\System32` 加载 rsaenh.dll，所以从真系统目录复制一份进去。
fn fake_system_root(tag: &str, exe: Option<&Path>) -> PathBuf {
    let root = common::test_temp_dir(tag);
    let sys = root.join("System32");
    std::fs::create_dir_all(&sys).unwrap();
    let real = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32");
    std::fs::copy(real.join("rsaenh.dll"), sys.join("rsaenh.dll")).unwrap();
    match exe {
        Some(e) => std::fs::copy(e, sys.join("taskkill.exe")).map(drop).unwrap(),
        None => std::fs::write(sys.join("taskkill.exe"), "not an executable").unwrap(),
    }
    root
}

/// A10：单条命令超时时 taskkill 的三条回退路径都退回直接杀主进程（命令被杀，run() 才会在时限内返回）：
/// taskkill 启动失败、非零退出、5 秒内没结束。经 run_code 的 env 把 SystemRoot 指向假的系统根目录。
#[test]
fn taskkill_fallbacks_kill_the_command() {
    let fake = common::fake_node();
    let root = |p: PathBuf| p.to_string_lossy().into_owned();
    let cases = [
        ("spawn fails", json!({ "SystemRoot": root(fake_system_root("sysroot-bad", None)) }), 0..2500),
        (
            "non-zero exit",
            json!({ "SystemRoot": root(fake_system_root("sysroot-exit", Some(&fake))), "FAKE_EXIT": "1" }),
            0..2500,
        ),
        (
            "hangs",
            json!({ "SystemRoot": root(fake_system_root("sysroot-hang", Some(&fake))), "FAKE_SLEEP_MS": "8000" }),
            5000..7500,
        ),
    ];
    let code = r#"
        const t0 = Date.now();
        const r = await run(process.execPath, ["-e", "setTimeout(() => {}, 60000)"], { timeoutMs: 300 });
        const ms = Date.now() - t0;
        return { timedOut: r.timedOut, code: r.code, ms };"#;
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        for (what, env, range) in &cases {
            let v = common::run_json(
                &mut c,
                json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "env": env }),
            );
            assert_eq!((&v["timedOut"], &v["code"]), (&json!(true), &json!(null)), "{h:?} {what}: {v}");
            let ms = v["ms"].as_u64().unwrap();
            assert!(range.contains(&ms), "{h:?} {what}: took {ms} ms");
        }
    }
}
