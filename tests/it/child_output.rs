//! ticket 04：子进程输出健壮性（主接缝黑盒）。
//!
//! - 字节解码：整段合法 UTF-8 按 UTF-8，否则按 GB18030。
//! - 采集上限：`run()` 单条命令 stdout+stderr 合计保留前 N 字节，用测试专用变量 `AGY_PTC_TEST_CAPTURE_CAP_BYTES` 调小。
//! - 孤儿管道：子进程退出后输出静默 150 ms 即断开读端，最多再等 1 秒；监管侧对 Node 自己的 stdout 同样处理。
//! - 另含：事件循环被卡住时孤儿管道计时器不丢尾部；同一程序里并发命令共享采集总额度。
//!
//! 占住管道的孙进程一律 `detached: true`（否则随父进程退出被杀，测不出孤儿管道），pid 写进用例目录，由 `Reaper` 兜底强杀。
use crate::common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use common::proc::Tracked;
use common::{Client, Handshake, Spawn};

const CAP: &str = "AGY_PTC_TEST_CAPTURE_CAP_BYTES";

/// `node -e <script>` 的 run() 调用表达式。
fn run_node(script: &str) -> String {
    format!("run(process.execPath, [\"-e\", {}])", common::js_str(script))
}

/// 占管道的孙进程脚本：把 pid 写进 argv[2]，argv[3] 为 "noisy" 时每 50 ms 往 stdout 写一点，活 20 秒。
fn holder_script(dir: &Path) -> PathBuf {
    let p = dir.join("holder.cjs");
    std::fs::write(
        &p,
        // 管道断开后忽略 EPIPE，避免 noisy 子进程抢在父测试检查存活前退出
        "process.stdout.on('error', () => {});\n\
         require('fs').writeFileSync(process.argv[2], String(process.pid));\n\
         if (process.argv[3] === 'noisy') setInterval(() => process.stdout.write('.'), 50);\n\
         setTimeout(() => {}, 20000);\n",
    )
    .unwrap();
    p
}

/// JS 语句：以 `stdio` 继承当前进程的 stdout/stderr 启动 detached 的占管道孙进程，等它写好 pid 文件。
fn spawn_holder_js(holder: &Path, pid_file: &Path, mode: &str) -> String {
    format!(
        r#"require("child_process").spawn(process.execPath, [{h}, {p}, {m}], {{ stdio: ["ignore", "inherit", "inherit"], windowsHide: true, detached: true }}).unref();
        while (!require("fs").existsSync({p})) {{}}"#,
        h = common::path_js(holder),
        p = common::path_js(pid_file),
        m = common::js_str(mode),
    )
}

fn pid_of(pid_file: &Path) -> Tracked {
    let pid = std::fs::read_to_string(pid_file).unwrap().trim().parse().unwrap();
    Tracked::open(pid).expect("holder process")
}

/// 子进程打印后派生孙进程占住 stdout/stderr 睡 20 秒：run() 在 1.5 秒内返回，输出不丢，孙进程还活着（管道确实被占着）。
#[test]
fn run_returns_soon_when_a_grandchild_holds_the_pipes() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("orphan-quiet");
        let _reaper = common::Reaper(dir.clone());
        let pid_file = dir.join("holder.pid");
        let child = format!(
            "console.log('hi'); {} console.log('bye');",
            spawn_holder_js(&holder_script(&dir), &pid_file, "quiet")
        );
        let mut c = Client::connect(h);
        let code = format!(
            "const t = Date.now(); const r = await {}; return {{ ms: Date.now() - t, out: r.stdout, code: r.code }}",
            run_node(&child)
        );
        let v = common::run_json(&mut c, &code);
        assert_eq!((&v["out"], &v["code"]), (&json!("hi\nbye\n"), &json!(0)), "{h:?}: {v}");
        assert!(v["ms"].as_u64().unwrap() < 1500, "{h:?}: {v}");
        assert!(pid_of(&pid_file).alive(), "{h:?}: the holder should still be alive");
    }
}

/// 占管道的孙进程一直在写：静默计时不断重置，子进程退出后最多再等 1 秒就断开读端。
#[test]
fn run_stops_waiting_one_second_after_exit_even_if_output_continues() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("orphan-noisy");
        let _reaper = common::Reaper(dir.clone());
        let pid_file = dir.join("holder.pid");
        let child = format!("{} process.stdout.write('X')", spawn_holder_js(&holder_script(&dir), &pid_file, "noisy"));
        let mut c = Client::connect(h);
        let code = format!(
            "const t = Date.now(); const r = await {}; return {{ ms: Date.now() - t, out: r.stdout }}",
            run_node(&child)
        );
        let v = common::run_json(&mut c, &code);
        let ms = v["ms"].as_u64().unwrap();
        assert!((1000..2000).contains(&ms), "{h:?}: {v}");
        let out = v["out"].as_str().unwrap();
        assert!(out.contains('X') && out.contains("....."), "{h:?}: {v}");
        assert!(pid_of(&pid_file).alive(), "{h:?}");
    }
}

/// 主进程退出的瞬间吐出数 MB 输出：run() 拿到完整的输出，结尾不丢。
#[test]
fn run_keeps_the_tail_of_output_written_right_before_exit() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let child = "process.stdout.write('x'.repeat(4 * 1024 * 1024) + 'END'); process.exit(0)";
        let v = common::run_json(
            &mut c,
            &format!("const r = await {}; return {{ len: r.stdout.length, end: r.stdout.slice(-3) }}", run_node(child)),
        );
        assert_eq!(v, json!({ "len": 4 * 1024 * 1024 + 3, "end": "END" }), "{h:?}");
    }
}

/// 程序派生的进程占住 Node 自己的 stdout/stderr：监管侧在 Node 退出后排空，整个调用约 1.5 秒内干净返回。
#[test]
fn call_returns_soon_when_a_program_child_holds_node_stdout() {
    for &h in Handshake::matrix() {
        let dir = common::test_temp_dir("node-orphan");
        let _reaper = common::Reaper(dir.clone());
        let mut c = Client::connect(h);
        for mode in ["quiet", "noisy"] {
            let pid_file = dir.join(format!("{mode}.pid"));
            let code = format!(
                "console.log('before'); {} return 'done'",
                spawn_holder_js(&holder_script(&dir), &pid_file, mode)
            );
            let t0 = Instant::now();
            let r = c.call(
                "run_code",
                json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 30000 }),
                Duration::from_secs(60),
            );
            let elapsed = t0.elapsed();
            let (text, is_error) = common::text_of(&r);
            assert!(!is_error && text.starts_with("before\n") && text.ends_with("done"), "{h:?} {mode}: {text}");
            let limit = if mode == "quiet" { 1500 } else { 2500 };
            assert!(elapsed < Duration::from_millis(limit), "{h:?} {mode}: {elapsed:?}");
            assert!(pid_of(&pid_file).alive(), "{h:?} {mode}: the holder should survive a clean finish");
        }
    }
}

/// 程序退出的瞬间往 Node 的 stdout 吐出数 MB：监管侧读到结尾，统计的总字节数完整。
#[test]
fn node_output_written_right_before_exit_is_not_lost() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = "process.stdout.write('x'.repeat(4 * 1024 * 1024) + '\\nEND-MARK\\n'); process.exit(0)";
        // 显式 process.exit 的结果判定归 ticket 02，这里只看输出流是否完整，不断言 isError
        let (text, _) = c.run_code(code);
        assert!(text.contains("完整输出 4194314 字节") && text.contains("\nEND-MARK\n"), "{h:?}: {text}");
    }
}

/// 不设测试变量时采集上限是 32 MiB；测试变量想调大（超过 32 MiB）时无效。只走一条握手路径：数据量大，路径无关。
#[test]
fn default_capture_cap_is_32_mib_and_cannot_be_raised() {
    for spawn in [Spawn::default(), Spawn::default().env(CAP, "999999999")] {
        let mut c = Client::connect_with(Handshake::Discover, spawn);
        let big =
            run_node("const b = Buffer.alloc(1024 * 1024, 0x61); for (let i = 0; i < 33; i++) process.stdout.write(b)");
        let v = common::run_json(
            &mut c,
            &format!("const r = await {big}; return {{ t: r.truncated, len: r.stdout.length }}"),
        );
        assert_eq!(v, json!({ "t": true, "len": 32 * 1024 * 1024 }));
    }
}

#[test]
fn gbk_output_is_decoded_and_utf8_is_returned_as_is() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        // "中文 ok" 的 GBK 字节；stderr 是 UTF-8 中文，两路各自判定
        let gbk = run_node(
            "process.stdout.write(Buffer.from([0xd6,0xd0,0xce,0xc4,0x20,0x6f,0x6b])); process.stderr.write('错误')",
        );
        let utf8 = run_node("process.stdout.write('中文 \\u{1F600} ok\\n')");
        let v = common::run_json(&mut c, &format!("const g = await {gbk}; const u = await {utf8}; return {{ g, u }}"));
        assert_eq!(v["g"]["stdout"], "中文 ok", "{h:?}: {v}");
        assert_eq!(v["g"]["stderr"], "错误", "{h:?}: {v}");
        assert_eq!(v["u"]["stdout"], "中文 \u{1F600} ok\n", "{h:?}: {v}");
        assert_eq!(v["u"]["truncated"], false, "{h:?}: {v}");
    }
}

/// UTF-8 中文超过采集上限：`truncated` 为真，保留的部分全是完整的汉字（上限 65536 不是 3 的倍数，切点落在汉字中间）；
/// 超出部分照样读走（子进程正常退出）；stdout 与 stderr 合计计入上限。
#[test]
fn utf8_output_over_capture_cap_is_truncated_without_garbling_the_tail() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env(CAP, "65536"));
        let big = run_node("process.stdout.write('中'.repeat(200000)); process.stderr.write('E'.repeat(1000))");
        let both = run_node(
            "process.stderr.write('e'.repeat(60000)); setTimeout(() => process.stdout.write('o'.repeat(60000)), 100)",
        );
        let small = run_node("process.stdout.write('中'.repeat(100))");
        // GBK："A" 加 40000 个"中"（D6 D0），切点落在第 32768 个"中"中间，残缺的半个字符被丢掉
        let gbk = run_node(
            "process.stdout.write(Buffer.concat([Buffer.from('A'), Buffer.alloc(80000).map((_, i) => i % 2 ? 0xd0 : 0xd6)]))",
        );
        let g = common::run_json(
            &mut c,
            &format!("const g = await {gbk}; return {{ t: g.truncated, ok: g.stdout === 'A' + '中'.repeat(32767) }}"),
        );
        assert_eq!(g, json!({ "t": true, "ok": true }), "{h:?}");
        let code = format!(
            r#"const b = await {big}; const s = await {small}; const x = await {both};
            return {{ code: b.code, truncated: b.truncated, len: b.stdout.length, allZh: /^中+$/.test(b.stdout), err: b.stderr,
                      small: s.truncated, xOut: x.stdout.length, xErr: x.stderr.length, xTrunc: x.truncated }}"#
        );
        let v = common::run_json(&mut c, &code);
        assert_eq!(
            v,
            json!({ "code": 0, "truncated": true, "len": 21845, "allZh": true, "err": "",
                    "small": false, "xOut": 5536, "xErr": 60000, "xTrunc": true }),
            "{h:?}"
        );
    }
}

/// A9：孤儿管道断开计时到点时，事件循环若被同步代码卡住，管道里已到达的尾部数据不能先被 destroy 丢掉。
/// 程序用一个反复忙等的定时器卡住事件循环，命令退出前一次性写出一大段输出，检查结尾还在。
#[test]
fn orphan_timer_does_not_drop_pending_tail_when_event_loop_is_blocked() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            const results = [];
            for (let i = 0; i < 3; i++) {
              const iv = setInterval(() => { const t = Date.now(); while (Date.now() - t < 300); }, 0);
              const r = await run(process.execPath, ["-e", CHILD]);
              clearInterval(iv);
              results.push(r.stdout);
            }
            return results;"#;
        // 命令打印后立刻退出，留下一个继承 stdout 的孙进程：100 ms 后写 TAIL，再占着管道静默 2 秒
        let child = "require('child_process').spawn(process.execPath, ['-e', \"setTimeout(() => process.stdout.write('TAIL'), 100); setTimeout(() => {}, 2000)\"], { stdio: ['ignore', 'inherit', 'inherit'], detached: true, windowsHide: true }).unref(); process.stdout.write('HEAD ')";
        let code = format!("const CHILD = {};\n{code}", common::js_str(child));
        let v = common::run_json(
            &mut c,
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 120000 }),
        );
        assert!(v.as_array().unwrap().iter().all(|s| s == "HEAD TAIL"), "{h:?}: {v}");
    }
}

/// E2：同一程序里并发的命令共享采集总额度：总量不超过额度，超出的调用置 truncated；结束的调用归还额度。
#[test]
fn concurrent_commands_share_a_total_capture_budget() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            const one = () => run(process.execPath, ["-e", "process.stdout.write('x'.repeat(800)); setTimeout(() => {}, 500)"]);
            const [a, b] = await Promise.all([one(), one()]);
            const later = await one();
            return { total: a.stdout.length + b.stdout.length, cut: [a.truncated, b.truncated].filter(Boolean).length, later: [later.stdout.length, later.truncated] };"#;
        let env = json!({ "AGY_PTC_TEST_CAPTURE_TOTAL_BYTES": "1000" });
        let v =
            common::run_json(&mut c, json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "env": env }));
        assert_eq!(v, json!({ "total": 1000, "cut": 1, "later": [800, false] }), "{h:?}");
    }
}
