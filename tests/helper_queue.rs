//! run_code 内 run()/pwsh()/bash() 共享的并发队列（主接缝黑盒）。
//!
//! - 并发上限用正式变量 `AGY_PTC_HELPER_CONCURRENCY` 设在服务端环境里（由监管进程读取、经负载下发）。
//! - 可控放行：`gate.cjs` 启动时写 `<名字>.started`，等到 `<名字>.go` 出现才退出（最多 30 秒）。
//! - 运行时写出的 `meta.json` 随结果目录一起删除，用例程序在 `exit` 事件里把它复制出来再断言 `stats`。
mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake, Spawn, TempRoot, js_str, path_js, wait_until};

const LIMIT: &str = "AGY_PTC_HELPER_CONCURRENCY";
const LIMIT_CAP: &str = "AGY_PTC_TEST_HELPER_CONCURRENCY_CAP";

/// 一个用例的工作目录、服务端临时根和以指定上限启动的服务端。
struct Case {
    client: Client,
    /// 程序的 cwd，也放闸门文件。
    dir: PathBuf,
    temp: PathBuf,
    _root: TempRoot,
}

impl Case {
    /// `limit` 为 None 时不设变量（默认 8）。
    fn new(h: Handshake, tag: &str, limit: Option<&str>) -> Case {
        let root = common::temp_root(tag);
        let (dir, temp) = (root.join("work"), root.join("temp"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("gate.cjs"),
            "const fs = require('fs'); const f = __dirname + '/' + process.argv[2];\n\
             fs.writeFileSync(f + '.started', ''); setTimeout(() => process.exit(9), 30000);\n\
             setInterval(() => fs.existsSync(f + '.go') && process.exit(0), 10);\n",
        )
        .unwrap();
        let mut s = Spawn::default()
            .env("AGY_PTC_TEST_TEMP_DIR", temp.to_string_lossy())
            .env("AGY_PTC_TEST_STATS_DIR", root.join("stats").to_string_lossy());
        s = match limit {
            Some(n) => s.env(LIMIT, n),
            None => s.env_remove(LIMIT),
        };
        Case { client: Client::connect_with(h, s.env_remove(LIMIT_CAP)), dir, temp, _root: root }
    }

    /// 程序前导：`gate(name)` 启动闸门命令，`go(name)` 放行；退出时把 meta.json 复制到工作目录。
    fn program(&self, body: &str) -> String {
        format!(
            r#"const fs = require("node:fs"), path = require("node:path"), DIR = {dir}, TEMP = {temp};
            process.on("exit", () => {{
              const runs = path.join(TEMP, "runs");
              for (const d of fs.readdirSync(runs)) fs.copyFileSync(path.join(runs, d, "meta.json"), path.join(DIR, "meta.json"));
            }});
            const gate = (name) => run(process.execPath, [path.join(DIR, "gate.cjs"), name]);
            const go = (name) => fs.writeFileSync(path.join(DIR, name + ".go"), "");
            const js = (code, opts) => run(process.execPath, ["-e", code], opts);
            {body}"#,
            dir = path_js(&self.dir),
            temp = path_js(&self.temp),
        )
    }

    fn args(&self, body: &str) -> Value {
        json!({ "code": self.program(body), "cwd": self.dir.to_string_lossy() })
    }

    fn start(&mut self, body: &str) -> i64 {
        let (id, args) = (self.client.alloc_id(), self.args(body));
        self.client.send_call(id, "run_code", args);
        id
    }

    fn json(&mut self, body: &str) -> Value {
        let args = self.args(body);
        common::run_json(&mut self.client, args)
    }

    fn finish(&mut self, id: i64) -> (String, bool) {
        common::text_of(&self.client.wait(id, Duration::from_secs(60)).expect("run_code response"))
    }

    fn go(&self, name: &str) {
        std::fs::write(self.dir.join(format!("{name}.go")), "").unwrap();
    }

    fn started(&self) -> BTreeSet<String> {
        std::fs::read_dir(&self.dir)
            .unwrap()
            .filter_map(|e| e.unwrap().file_name().to_string_lossy().strip_suffix(".started").map(String::from))
            .collect()
    }

    /// 等到已启动的闸门恰好是 `want`，再静候片刻确认没有多启动的。
    fn expect_started(&self, want: &[&str], what: &str) {
        let want: BTreeSet<String> = want.iter().map(|s| s.to_string()).collect();
        wait_until(Duration::from_secs(20), || self.started().len() >= want.len());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(self.started(), want, "{what}");
    }

    /// 上一次调用写出的 meta.json 里的 `stats`。
    fn stats(&self) -> Value {
        let text = std::fs::read_to_string(self.dir.join("meta.json")).expect("meta.json copied on exit");
        serde_json::from_str::<Value>(&text).unwrap()["stats"].clone()
    }
}

fn read_error_codes(root: &Path) -> Vec<String> {
    let mut out = vec![];
    // 统计由服务端异步写盘，目录可能还没建
    for e in std::fs::read_dir(root.join("stats")).into_iter().flatten() {
        for line in std::fs::read_to_string(e.unwrap().path()).unwrap().lines() {
            let v: Value = serde_json::from_str(line).unwrap();
            out.push(v["error_code"].as_str().unwrap_or("").to_string());
        }
    }
    out
}

/// 正式变量经监管进程钳位后下发：缺省/空/非法取 8，钳到 1–32；测试变量只能把硬上限调小，默认值也受它约束；argv 任务不下发。
#[test]
fn helper_concurrency_is_clamped_and_sent_only_to_code_tasks() {
    let root = common::temp_root("hq-config");
    let fake = root.join("echo-runtime.cjs");
    let script = format!(
        "const fs = require('fs'); const p = JSON.parse(fs.readFileSync(0, 'utf8'));\n\
         fs.writeFileSync(p.returnPath, String(p.helperConcurrency));\n\
         fs.writeFileSync(p.metaPath, JSON.stringify({{ status: 'completed', runtimeVersion: {}, hasReturn: true }}));\n",
        js_str(env!("CARGO_PKG_VERSION"))
    );
    std::fs::write(&fake, script).unwrap();
    let cases: [(Option<&str>, Option<&str>, &str); 10] = [
        (None, None, "8"),
        (Some(""), None, "8"),
        (Some("abc"), None, "8"),
        (Some("-1"), None, "8"),
        (Some("0"), None, "1"),
        (Some(" 3 "), None, "3"),
        (Some("33"), None, "32"),
        (Some("99"), Some("64"), "32"),
        (Some("99"), Some("5"), "5"),
        (Some("abc"), Some("2"), "2"),
    ];
    for (limit, cap, want) in cases {
        let mut s = Spawn::default().env("AGY_PTC_RUNTIME", fake.to_string_lossy());
        for (k, v) in [(LIMIT, limit), (LIMIT_CAP, cap)] {
            s = match v {
                Some(v) => s.env(k, v),
                None => s.env_remove(k),
            };
        }
        let mut c = Client::connect_with(Handshake::Discover, s);
        assert_eq!(c.run_code("x"), (want.to_string(), false), "limit={limit:?} cap={cap:?}");
        let argv = c.call_text("run", json!({ "argv": ["x"], "cwd": root.to_string_lossy() }));
        assert_eq!(argv, ("undefined".to_string(), false), "limit={limit:?} cap={cap:?}");
    }
}

/// 上限 2：run/pwsh/bash 共享一个队列，按提交顺序逐个放行；在前一条命令的完成回调里新提交的排到队尾，不能插队；
/// 程序改 process.env 不影响上限。
#[test]
fn helpers_share_one_fifo_queue() {
    if common::pwsh7().is_none() || common::git_bash().is_none() {
        return;
    }
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-fifo", Some("2"));
        let id = c.start(
            r#"process.env.AGY_PTC_HELPER_CONCURRENCY = "32";
            const unix = (p) => p.replaceAll("\\", "/");
            const viaPwsh = (n) => pwsh(`& '${process.execPath}' '${DIR}\\gate.cjs' ${n}`);
            const viaBash = (n) => bash(`'${unix(process.execPath)}' '${unix(DIR)}/gate.cjs' ${n}`);
            const rs = await Promise.all([
              gate("a"), viaPwsh("b").then(() => gate("late")), viaBash("c"), gate("d"), viaPwsh("e"), viaBash("f"),
            ]);
            return rs.map((r) => r.code);"#,
        );
        c.expect_started(&["a", "b"], "only two slots");
        c.go("b");
        c.expect_started(&["a", "b", "c"], "c is first in line");
        c.go("a");
        c.expect_started(&["a", "b", "c", "d"], "then d");
        c.go("d");
        c.expect_started(&["a", "b", "c", "d", "e"], "then e");
        c.go("c");
        c.expect_started(&["a", "b", "c", "d", "e", "f"], "then f, not the late one");
        c.go("e");
        c.expect_started(&["a", "b", "c", "d", "e", "f", "late"], "the late one comes last");
        c.go("f");
        c.go("late");
        assert_eq!(c.finish(id), ("[0,0,0,0,0,0]".to_string(), false), "{h:?}");
        let s = c.stats();
        assert_eq!(
            [&s["run"], &s["pwsh"], &s["bash"], &s["queued"], &s["peakConcurrency"]],
            [&json!(3), &json!(2), &json!(2), &json!(5), &json!(2)],
            "{h:?}: {s}"
        );
    }
}

/// 默认上限 8：第 9 条起排队。
#[test]
fn default_limit_is_eight() {
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-default", None);
        let id = c.start(
            r#"return (await Promise.all(Array.from({ length: 12 }, (_, i) => gate(String(i))))).every((r) => r.code === 0);"#,
        );
        c.expect_started(&["0", "1", "2", "3", "4", "5", "6", "7"], "eight slots");
        for i in 0..12 {
            c.go(&i.to_string());
        }
        assert_eq!(c.finish(id), ("true".to_string(), false), "{h:?}");
        let s = c.stats();
        assert_eq!((&s["run"], &s["queued"], &s["peakConcurrency"]), (&json!(12), &json!(4), &json!(8)), "{h:?}: {s}");
    }
}

/// 负载缺少 `helperConcurrency` 或值不是正整数时，运行时回退 8（直接启动运行时单文件，监管进程不会下发这样的值）。
#[test]
fn runtime_falls_back_to_eight_without_a_valid_limit() {
    use std::io::Write;
    let root = common::temp_root("hq-fallback");
    for (i, limit) in [None, Some(json!(0)), Some(json!(2.5)), Some(json!("3")), Some(json!(2))].into_iter().enumerate()
    {
        let meta = root.join(format!("meta-{i}.json"));
        let mut payload = json!({
            "kind": "code",
            "code": "await Promise.all(Array.from({ length: 10 }, () => run(process.execPath, ['-e', ''])));",
            "metaPath": meta.to_string_lossy(),
            "returnPath": root.join("return.txt").to_string_lossy(),
            "nodeOptions": null,
        });
        let want = if limit == Some(json!(2)) { 2 } else { 8 };
        if let Some(v) = &limit {
            payload["helperConcurrency"] = v.clone();
        }
        let mut child = std::process::Command::new(common::node_exe())
            .arg(common::runtime_path())
            .current_dir(&*root)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        assert!(child.wait().unwrap().success(), "{limit:?}");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&meta).unwrap()).unwrap();
        assert_eq!(v["stats"]["peakConcurrency"], want, "{limit:?}: {v}");
        assert_eq!(v["stats"]["queued"], 10 - want, "{limit:?}: {v}");
    }
}

/// 命令在提交时就定型：候队期间改参数数组、opts、process.env 或 process.chdir() 都不影响它。
#[test]
fn queued_commands_keep_their_submitted_args_env_and_cwd() {
    if common::pwsh7().is_none() || common::git_bash().is_none() {
        return;
    }
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-frozen", Some("1"));
        for d in ["sub", "other", "other/sub"] {
            std::fs::create_dir_all(c.dir.join(d)).unwrap();
        }
        let v = c.json(
            r#"const blocker = gate("a");
            process.env.T_GLOBAL = "g1";
            const show = "console.log([process.argv[1], process.env.T_OPT, process.env.T_GLOBAL, process.cwd()].join('|'))";
            const args = ["-e", show, "arg1"];
            const opts = { env: { T_OPT: "o1" }, cwd: "sub" };
            const plain = { env: opts.env };
            const jobs = [
              run(process.execPath, args, opts),
              run(process.execPath, args, plain),
              pwsh('"arg1|$env:T_OPT|$env:T_GLOBAL|$PWD"', opts),
              bash('echo "arg1|$T_OPT|$T_GLOBAL|$(pwd -W)"', opts),
            ];
            args[2] = "changed";
            args.push("more");
            opts.env.T_OPT = "changed";
            opts.cwd = "other";
            plain.cwd = "other";
            process.env.T_GLOBAL = "changed";
            process.chdir("other");
            go("a");
            await blocker;
            return (await Promise.all(jobs)).map((r) => r.stdout.trim().replaceAll("/", "\\").replace(DIR, "DIR"));"#,
        );
        assert_eq!(
            v,
            json!(["arg1|o1|g1|DIR\\sub", "arg1|o1|g1|DIR", "arg1|o1|g1|DIR\\sub", "arg1|o1|g1|DIR\\sub"]),
            "{h:?}"
        );
    }
}

/// 候队期间显式给出的 cwd 被删掉：启动失败归因 helper_cwd_not_found，按冻结的绝对路径判定，不受 process.chdir() 影响；
/// 没给 cwd 的启动失败归因不变。
#[test]
fn launch_failure_after_queueing_is_attributed_with_the_frozen_cwd() {
    let mut c = Case::new(Handshake::Discover, "hq-cwd-gone", Some("1"));
    for d in ["gone", "other/gone"] {
        std::fs::create_dir_all(c.dir.join(d)).unwrap();
    }
    std::fs::write(c.dir.join("broken.exe"), "not an executable").unwrap();
    for (call, want) in [
        (r#"js("", { cwd: "gone" })"#, "helper_cwd_not_found"),
        (r#"run(path.join(DIR, "broken.exe"), [])"#, "cmd_spawn_failed"),
    ] {
        let body = format!(
            r#"fs.rmSync("a.go", {{ force: true }});
            const blocker = gate("a");
            const job = {call};
            fs.rmSync("gone", {{ recursive: true, force: true }});
            process.chdir("other");
            go("a");
            await job;"#
        );
        let args = c.args(&body);
        let (text, is_error) = c.client.call_text("run_code", args);
        assert!(is_error, "{call}: {text}");
        let s = c.stats();
        assert_eq!((&s["run"], &s["spawnError"], &s["queued"]), (&json!(2), &json!(1), &json!(1)), "{call}: {s}");
        assert!(
            wait_until(Duration::from_secs(5), || read_error_codes(&c._root).last().is_some_and(|x| x == want)),
            "{call}: {:?}",
            read_error_codes(&c._root)
        );
    }
}

/// 槽位占满时，参数错、定位失败和解析失败仍立即拒绝、不排队；纯参数错不计启动数，解析失败计启动数与 spawnError。
#[test]
fn invalid_calls_reject_immediately_while_all_slots_are_busy() {
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-reject", Some("1"));
        std::fs::write(c.dir.join("x.cmd"), "@exit 0\r\n").unwrap();
        let v = c.json(
            r#"const blocker = gate("a");
            let released = false;
            const msg = (p) => p.then(() => "resolved", (e) => (released ? "late: " : "") + e.message);
            const out = [];
            for (const p of [
              run(process.execPath, [], { timeoutMs: -1 }), run(""), run("x", "y"), pwsh(1), bash(1),
              run("agy-ptc-no-such-program"), run(path.join(DIR, "x.cmd"), ["a\nb"]), run(path.join(DIR, "x.cmd"), ["a".repeat(9000)]),
            ]) out.push(await msg(p));
            released = true;
            go("a");
            await blocker;
            return out;"#,
        );
        let want = [
            "timeoutMs must be",
            "non-empty string",
            "args must be an array",
            "pwsh: script must be a string",
            "bash: script must be a string",
            "ENOENT",
            "CR or LF",
            "over the 8191 limit",
        ];
        for (got, want) in v.as_array().unwrap().iter().zip(want) {
            let got = got.as_str().unwrap();
            assert!(got.contains(want) && !got.starts_with("late"), "{h:?}: {want}: {got}");
        }
        let s = c.stats();
        assert_eq!(
            [&s["run"], &s["pwsh"], &s["bash"], &s["spawnError"], &s["queued"], &s["peakConcurrency"]],
            [&json!(4), &json!(0), &json!(0), &json!(3), &json!(0), &json!(1)],
            "{h:?}: {s}"
        );
    }
}

/// timeoutMs 从命令真正启动起算：排队时间超过它也不算超时。
#[test]
fn time_spent_in_the_queue_does_not_count_towards_timeout_ms() {
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-timeout", Some("1"));
        let v = c.json(
            r#"const t = Date.now();
            const first = js("setTimeout(() => {}, 2500)");
            const r = await js("console.log('ran')", { timeoutMs: 2000 });
            return { waited: Date.now() - t >= 2500, timedOut: r.timedOut, code: r.code, out: r.stdout };"#,
        );
        assert_eq!(v, json!({ "waited": true, "timedOut": false, "code": 0, "out": "ran\n" }), "{h:?}");
    }
}

/// 启动失败、单条超时、孤儿管道都会归还槽位；孤儿管道断开之后才轮到下一条。
#[test]
fn failed_timed_out_and_orphaned_commands_give_their_slot_back() {
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-release", Some("1"));
        let _reaper = common::Reaper(c.dir.clone());
        std::fs::write(c.dir.join("broken.exe"), "not an executable").unwrap();
        let v = c.json(
            r#"let orphanDone = 0;
            // 命令退出后，孙进程继续占着它的 stdout 20 秒
            const orphan = `const c = require("child_process").spawn(process.execPath, ["-e", "setTimeout(() => {}, 20000)"],
              { stdio: ["ignore", "inherit", "inherit"], detached: true, windowsHide: true });
              require("fs").writeFileSync("orphan.pid", String(c.pid)); c.unref(); console.log("parent");`;
            const rs = await Promise.all([
              run(path.join(DIR, "broken.exe"), []).catch(() => "failed"),
              js("setTimeout(() => {}, 60000)", { timeoutMs: 300 }).then((r) => r.timedOut),
              js(orphan).then((r) => { orphanDone = Date.now(); return r.stdout; }),
              js("console.log(Date.now())").then((r) => Number(r.stdout) >= orphanDone && orphanDone > 0),
            ]);
            return rs;"#,
        );
        assert_eq!(v, json!(["failed", true, "parent\n", true]), "{h:?}");
        let s = c.stats();
        assert_eq!(
            [&s["run"], &s["spawnError"], &s["timedOut"], &s["queued"], &s["peakConcurrency"]],
            [&json!(4), &json!(1), &json!(1), &json!(3), &json!(1)],
            "{h:?}: {s}"
        );
    }
}

/// bash() 拿到槽位才写临时脚本，删掉脚本之后才把槽位交给下一条。
#[test]
fn bash_script_exists_only_while_holding_a_slot() {
    if common::git_bash().is_none() {
        return;
    }
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-bash", Some("1"));
        let v = c.json(
            r#"const scripts = path.join(TEMP, "bash-scripts");
            const blocker = gate("a");
            const jobs = [1, 2].map(() => bash('ls "$(dirname "$0")" | wc -l'));
            await new Promise((r) => setTimeout(r, 200));
            const whileQueued = fs.existsSync(scripts);
            go("a");
            const seen = (await Promise.all(jobs)).map((r) => Number(r.stdout));
            return { whileQueued, seen, left: fs.readdirSync(scripts).length };"#,
        );
        assert_eq!(v, json!({ "whileQueued": false, "seen": [1, 1], "left": 0 }), "{h:?}");
    }
}

/// 临时脚本写到一半失败（如磁盘写满）：残留的脚本先删掉、再把槽位交给下一条，错误码仍是 bash_script_io_error。
#[test]
fn half_written_bash_script_is_removed_before_the_slot_is_released() {
    if common::git_bash().is_none() {
        return;
    }
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-bash-io", Some("1"));
        let args = c.args(
            r#"const write = fs.writeFileSync;
            fs.writeFileSync = (f, data, opts) => {
              if (!String(f).endsWith(".sh")) return write(f, data, opts);
              fs.writeFileSync = write;
              write(f, data.slice(0, 3), opts);
              throw new Error("disk full");
            };
            const failed = bash("echo x").then(() => null, (e) => e);
            const next = bash('ls "$(dirname "$0")" | wc -l');
            const err = await failed;
            write(path.join(DIR, "seen"), (await next).stdout.trim());
            throw err;"#,
        );
        let (text, is_error) = c.client.call_text("run_code", args);
        assert!(is_error && text.contains("disk full"), "{h:?}: {text}");
        assert_eq!(std::fs::read_to_string(c.dir.join("seen")).unwrap(), "1", "{h:?}: 下一条命令看到了残留脚本");
        assert_eq!(common::names_in(&c.temp.join("bash-scripts")), Vec::<String>::new(), "{h:?}");
        let s = c.stats();
        assert_eq!((&s["bash"], &s["spawnError"], &s["queued"]), (&json!(2), &json!(1), &json!(1)), "{h:?}: {s}");
        assert!(
            wait_until(Duration::from_secs(5), || read_error_codes(&c._root) == ["bash_script_io_error"]),
            "{h:?}: {:?}",
            read_error_codes(&c._root)
        );
    }
}

/// 注册表里的 Git 安装根只查一次：多次 bash() 不重复派生 reg.exe。
#[test]
fn bash_queries_the_registry_only_once() {
    let mut c = Case::new(Handshake::Discover, "hq-reg", None);
    let v = c.json(
        r#"const cp = require("node:child_process");
        const spawnSync = cp.spawnSync;
        let queries = 0;
        cp.spawnSync = (...a) => { queries += /reg\.exe$/i.test(a[0]); return spawnSync(...a); };
        process.env.PATH = "";
        await Promise.allSettled([bash("true"), bash("true"), bash("true")]);
        return queries;"#,
    );
    assert_eq!(v, 2, "HKLM and HKCU once each");
}

/// 结果提交后、等 stdout 刷出期间：占着槽位的命令结束，候队的命令也不再启动、不写脚本，且不产生未处理拒绝。
#[test]
fn queued_commands_never_start_after_the_result_is_committed() {
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-commit", Some("1"));
        let id = c.start(
            r#"process.on("unhandledRejection", () => fs.writeFileSync(path.join(DIR, "unhandled"), ""));
            const write = process.stdout.write.bind(process.stdout);
            // 模拟 stdout 很久才刷完：运行时提交结果后要等空写的回调才退出
            process.stdout.write = (s, cb) => (s === "" ? (go("a"), setTimeout(cb, 2000), true) : write(s, cb));
            gate("a").then(() => { fs.writeFileSync(path.join(DIR, "first-done"), ""); gate("after"); });
            gate("b");
            bash("echo x").catch(() => {});
            return "done";"#,
        );
        assert_eq!(c.finish(id), ("done".to_string(), false), "{h:?}");
        assert!(c.dir.join("first-done").exists(), "{h:?}: the slot was not released before exit");
        assert_eq!(c.started(), BTreeSet::from(["a".to_string()]), "{h:?}");
        assert!(!c.temp.join("bash-scripts").exists(), "{h:?}");
        assert!(!c.dir.join("unhandled").exists(), "{h:?}");
        let s = c.stats();
        assert_eq!((&s["run"], &s["bash"], &s["spawnError"]), (&json!(1), &json!(0), &json!(0)), "{h:?}: {s}");
    }
}

/// 结果提交后才调用的 run()/pwsh()/bash()：不校验、不定位（不派生 reg.exe），返回的 Promise 永不结束，也不拒绝。
#[test]
fn calls_made_after_the_result_is_committed_never_settle() {
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-late", None);
        let id = c.start(
            r#"const cp = require("node:child_process");
            const log = { calls: 0, settled: [], spawnSync: 0 };
            process.on("exit", () => fs.writeFileSync(path.join(DIR, "log.json"), JSON.stringify(log)));
            const late = () => {
              const spawnSync = cp.spawnSync;
              cp.spawnSync = (...a) => { log.spawnSync++; return spawnSync(...a); };
              process.env.PATH = "";
              for (const call of [
                () => run(""), () => run("x", "y"), () => run("x", [], { timeoutMs: -1 }), () => run("agy-ptc-no-such-program"),
                () => pwsh(1), () => pwsh("1", { timeoutMs: -1 }), () => pwsh("x".repeat(20000)),
                () => bash(1), () => bash("true"), () => bash("true", { timeoutMs: -1 }),
              ]) {
                log.calls++;
                const note = () => log.settled.push(String(call));
                call().then(note, note);
              }
            };
            const write = process.stdout.write.bind(process.stdout);
            // 运行时提交结果后要等空写的回调才退出：在这段时间里调用
            process.stdout.write = (s, cb) => (s === "" ? (late(), setTimeout(cb, 500), true) : write(s, cb));
            return "done";"#,
        );
        assert_eq!(c.finish(id), ("done".to_string(), false), "{h:?}");
        let log: Value = serde_json::from_str(&std::fs::read_to_string(c.dir.join("log.json")).unwrap()).unwrap();
        assert_eq!(log, json!({ "calls": 10, "settled": [], "spawnSync": 0 }), "{h:?}");
    }
}

/// 槽位已移交、命令尚未启动的间隙里提交结果：命令同样不启动、不写脚本。间隙只有微任务级，
/// 用例在占槽命令的 close 事件之后隔 0–5 个微任务提交，覆盖移交前后的各个时点。
#[test]
fn commit_between_slot_handover_and_launch_stops_the_launch() {
    if common::git_bash().is_none() {
        return;
    }
    let mut c = Case::new(Handshake::Discover, "hq-window", Some("1"));
    for waiter in [r#"gate("b")"#, r#"bash("true")"#] {
        for hops in 0..6 {
            let body = format!(
                r#"const cp = require("node:child_process");
                const spawn = cp.spawn, mkdirSync = fs.mkdirSync;
                const log = {{ committed: false, late: [] }};
                process.on("exit", () => fs.writeFileSync(path.join(DIR, "log.json"), JSON.stringify(log)));
                const commit = () => {{ process.emit("uncaughtException", new Error("commit")); log.committed = true; }};
                const hop = (n) => (n === 0 ? commit() : queueMicrotask(() => hop(n - 1)));
                cp.spawn = (...a) => {{
                  if (log.committed) log.late.push("spawn");
                  const child = spawn(...a);
                  // 排在运行时自己的 close 监听之后
                  setImmediate(() => child.once("close", () => log.committed || queueMicrotask(() => hop({hops}))));
                  return child;
                }};
                fs.mkdirSync = (...a) => {{ if (log.committed) log.late.push("mkdir"); return mkdirSync(...a); }};
                js("");
                {waiter};
                await new Promise((r) => setTimeout(r, 10000));"#
            );
            let args = c.args(&body);
            let (text, is_error) = c.client.call_text("run_code", args);
            assert!(is_error && text.contains("commit"), "{waiter} {hops}: {text}");
            let log: Value = serde_json::from_str(&std::fs::read_to_string(c.dir.join("log.json")).unwrap()).unwrap();
            assert_eq!(log, json!({ "committed": true, "late": [] }), "{waiter} after {hops} microtasks");
        }
    }
}

/// 64 条并发大输出：全部成功且内容完整，同时运行的不超过 8 条。
#[test]
fn sixty_four_large_outputs_all_complete_intact() {
    let mut c = Case::new(Handshake::Discover, "hq-64", None);
    let v = c.json(
        r#"const size = 1024 * 1024;
        const rs = await Promise.all(Array.from({ length: 64 }, (_, i) =>
          js(`process.stdout.write(String.fromCharCode(${48 + i}).repeat(${size}))`)));
        return rs.filter((r, i) => r.code === 0 && !r.truncated && r.stdout === String.fromCharCode(48 + i).repeat(size)).length;"#,
    );
    assert_eq!(v, 64);
    let s = c.stats();
    assert_eq!(
        [&s["run"], &s["queued"], &s["peakConcurrency"], &s["truncated"], &s["helperBytes"]],
        [&json!(64), &json!(56), &json!(8), &json!(0), &json!(64 * 1024 * 1024)],
        "{s}"
    );
}

/// 共享采集额度只被在途命令占用：并发受限后总输出超过额度也不截断；截断的命令结束时归还额度。
#[test]
fn queued_commands_do_not_consume_the_shared_capture_budget() {
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-capture", Some("2"));
        let mut args = c.args(
            r#"const out = (n) => js(`process.stdout.write("x".repeat(${n}))`).then((r) => [r.stdout.length, r.truncated]);
            const small = await Promise.all([400, 400, 400, 400, 400, 400].map(out));
            const big = await out(1500);
            return { small, big, after: await out(900) };"#,
        );
        args["env"] = json!({ "AGY_PTC_TEST_CAPTURE_TOTAL_BYTES": "1000" });
        let v = common::run_json(&mut c.client, args);
        let small = vec![json!([400, false]); 6];
        assert_eq!(v, json!({ "small": small, "big": [1000, true], "after": [900, false] }), "{h:?}");
        assert_eq!(c.stats()["queued"], 4, "{h:?}");
    }
}

/// README S2 规模的批处理（5 条真实命令）在默认上限下不排队。
#[test]
fn five_commands_do_not_queue_by_default() {
    for h in Handshake::ALL {
        let mut c = Case::new(h, "hq-five", None);
        let v = c.json(
            r#"const git = (...a) => run("git", a);
            const rs = await Promise.all([git("--version"), git("help", "-a"), git("var", "GIT_EDITOR"), js("console.log(1)"), js("console.log(2)")]);
            return rs.map((r) => r.stdout.length > 0);"#,
        );
        assert_eq!(v, json!([true, true, true, true, true]), "{h:?}");
        let s = c.stats();
        assert_eq!((&s["run"], &s["queued"], &s["peakConcurrency"]), (&json!(5), &json!(0), &json!(5)), "{h:?}: {s}");
    }
}
