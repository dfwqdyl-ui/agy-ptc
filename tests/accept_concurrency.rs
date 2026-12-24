//! 验收 P0：并发资源上限——多个 Promise.all 同时产生大输出（主接缝黑盒，重量级，`AGY_PTC_TEST_HEAVY=1`）。
//!
//! 生成器子进程按参数写出 33 MiB（超过单条命令 32 MiB 的采集上限）的 ASCII、UTF-8 中文或 GBK 中文。
//! 生成器脚本放在本用例的临时目录里，所以命令行含这个目录的进程都是本用例派生的，用来检查残留。
//!
//! 实测（2026-12-10，64 GB 内存、Node 24.21、debug 构建）：单个 run_code 里 Promise.all N 个 33 MiB 输出的 run()，
//! Node 峰值工作集约为 200 MB + N × 37 MB（N=16 约 0.76 GB，N=64 约 2.8 GB，N=128 约 4.8 GB），N=128 时仍未崩溃；
//! 解码后的大字符串是 V8 外部字符串，不占 JS 堆（heapUsed 始终约 5 MB），所以 4 GB 的堆上限不是崩溃点，
//! 崩溃点是物理内存耗尽。以上是 E2 之前的数字；E2 起同一程序里并发命令共享 128 MiB 采集总额度（N=64 实测峰值约 0.6 GB）。
mod common;

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::proc::Tracked;
use common::{Client, Handshake, Spawn, path_js, text_of, wait_until};
use common::{MB, heavy, pid_in, wait_marker_gone};

/// 同一个测试二进制里的重量级用例串行执行，内存和耗时的数字才有意义。
static HEAVY: Mutex<()> = Mutex::new(());

/// 写出 `argv[2]` MiB 的生成器；`argv[3]` 为 ascii、cn（UTF-8 中文）或 gbk。遵守背压。
const GEN: &str = r#"const [mib, kind] = process.argv.slice(2);
const b = kind === "cn" ? Buffer.from("中".repeat(349525) + "x")
  : kind === "gbk" ? Buffer.alloc(1 << 20, Buffer.from([0xd6, 0xd0]))
  : Buffer.alloc(1 << 20, 97);
let n = 0;
const w = () => { while (n < Number(mib)) { n++; if (!process.stdout.write(b)) return process.stdout.once("drain", w); } };
w();
"#;

struct Fixture {
    dir: PathBuf,
    generator: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let dir = common::test_temp_dir(tag);
        let generator = dir.join("generator.cjs");
        std::fs::write(&generator, GEN).unwrap();
        Fixture { dir, generator }
    }

    fn marker(&self) -> String {
        self.dir.to_string_lossy().into_owned()
    }

    /// 程序：写 pid 文件，Promise.all 启动 `n` 个大输出命令（三种内容轮换），返回每条结果的摘要；
    /// `echo` 为真时再把第一条命令的 32 MiB stdout 打到 console（让监管进程也吃到大输出）。
    /// 全部结果留到最后才取摘要。
    fn program(&self, name: &str, n: usize, echo: bool) -> String {
        let tail = format!("const sum = rs.map(brief);\nif ({echo}) process.stdout.write(rs[0].stdout);");
        self.program_with(name, n, "", &tail)
    }

    /// 同上，但每条命令一结束就只留摘要，不留存输出内容。
    fn program_summary_only(&self, name: &str, n: usize) -> String {
        self.program_with(name, n, ".then((r) => brief(r, i))", "const sum = rs;")
    }

    /// `each` 接在每条 run() 之后；`tail` 由全部结果 `rs` 得出摘要 `sum`。
    fn program_with(&self, name: &str, n: usize, each: &str, tail: &str) -> String {
        format!(
            r#"require("fs").writeFileSync({pid}, String(process.pid));
            const kinds = ["ascii", "cn", "gbk"];
            const t0 = Date.now();
            const brief = (r, i) => [kinds[i % 3], r.code, r.timedOut, r.truncated, r.stdout.length, r.stderr.length, r.stdout.includes("�")];
            const rs = await Promise.all(Array.from({{ length: {n} }}, (_, i) => run(process.execPath, [{generator}, "33", kinds[i % 3]]){each}));
            {tail}
            return {{ ms: Date.now() - t0, sum, rssMB: Math.round(process.resourceUsage().maxRSS / 1024), heapMB: Math.round(process.memoryUsage().heapUsed / 1048576) }};"#,
            pid = path_js(&self.dir.join(format!("{name}.pid"))),
            generator = path_js(&self.generator),
        )
    }

    /// 程序启动后打开它的句柄（退出后仍能读峰值工作集）。
    fn track(&self, name: &str) -> Tracked {
        let f = self.dir.join(format!("{name}.pid"));
        let mut t = None;
        assert!(
            wait_until(Duration::from_secs(60), || {
                t = pid_in(&f).and_then(Tracked::open);
                t.is_some()
            }),
            "{name}: 程序没有启动"
        );
        t.unwrap()
    }
}

/// 每条命令：退出码 0、未超时、截断、stdout 不超过 32 MiB 按各自编码解码后的长度、没有替换字符、stderr 为空。
/// 并发的命令共享 128 MiB 采集总额度（E2，调用结束时归还），所以单条拿到多少取决于完成先后，只断言上界；
/// 内存是否有界由各用例的峰值工作集断言检查。
fn check_summary(v: &Value, n: usize, ctx: &str) {
    let sum = v["sum"].as_array().unwrap_or_else(|| panic!("{ctx}: {v}"));
    assert_eq!(sum.len(), n, "{ctx}");
    for s in sum {
        let s = s.as_array().unwrap();
        let max_len = match s[0].as_str().unwrap() {
            "ascii" => 32 * MB,
            // 每 MiB 是 349525 个“中”加一个 x；32 MiB 处截断丢掉末尾残缺的字符
            "cn" => 32 * (349525 + 1),
            _ => 16 * MB,
        };
        let want = [json!(0), json!(false), json!(true)];
        assert_eq!(&s[1..4], &want, "{ctx}: {s:?}");
        assert!(s[4].as_u64().unwrap() as usize <= max_len && s[5] == 0, "{ctx}: {s:?}");
        assert_eq!(s[6], false, "{ctx}: 解码出替换字符: {s:?}");
    }
}

fn node_peak(t: &Tracked) -> usize {
    common::mem::peak_working_set(t.pid)
}

/// 一个 run_code 里 Promise.all 16 个超过采集上限的大输出：按时返回、每条都正确截断、Node 内存与 N 成正比且有界、
/// 监管进程内存不受影响、生成器子进程不残留。
#[test]
fn promise_all_big_outputs_in_one_call() {
    if !heavy("Promise.all 大输出") {
        return;
    }
    let _g = HEAVY.lock().unwrap_or_else(|e| e.into_inner());
    const N: usize = 16;
    for h in Handshake::ALL {
        let fx = Fixture::new("accept-conc-one");
        let _rm = common::TempRoot(fx.dir.clone());
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_TEMP_DIR", fx.dir.to_string_lossy()));
        let id = c.alloc_id();
        let t0 = Instant::now();
        c.send_call(
            id,
            "run_code",
            json!({
                "code": fx.program("one", N, false),
                "cwd": common::repo_root().to_string_lossy(),
                "timeout_ms": 120000
            }),
        );
        let node = fx.track("one");
        let r = c.wait(id, Duration::from_secs(150)).expect("response");
        let elapsed = t0.elapsed();
        let (text, is_error) = text_of(&r);
        assert!(!is_error, "{h:?}: {text}");
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{h:?} {e}: {text}"));
        check_summary(&v, N, &format!("{h:?}"));
        let peak = node_peak(&node);
        let sup = common::mem::peak_working_set(c.pid());
        eprintln!("{h:?}: N={N} elapsed={elapsed:?} node_peak={}MB supervisor_peak={}MB {v:?}", peak / MB, sup / MB);
        // 每条命令最多保留 32 MiB 原始字节加解码结果，按 80 MB/条加 300 MB 基数留余量
        assert!(peak < 300 * MB + N * 80 * MB, "{h:?}: Node 峰值工作集 {} MB", peak / MB);
        assert!(sup < 80 * MB, "{h:?}: 监管进程峰值工作集 {} MB", sup / MB);
        assert!(elapsed < Duration::from_secs(60), "{h:?}: {elapsed:?}");
        let left = wait_marker_gone(&fx.marker(), Duration::from_secs(5));
        assert!(left.is_empty(), "{h:?}: 生成器残留: {left:?}");
    }
}

/// 4 个 run_code 并发（默认并发上限 4，另有第 5 个排队），每个内部 Promise.all 8 个大输出，并把其中 32 MiB
/// 打到 console：全部按时返回、返回体不超预算、落盘停在 32 MiB 上限、监管进程峰值工作集有界、没有残留进程。
#[test]
fn concurrent_calls_each_with_promise_all_big_outputs() {
    if !heavy("并发 run_code 大输出") {
        return;
    }
    let _g = HEAVY.lock().unwrap_or_else(|e| e.into_inner());
    const N: usize = 8;
    const CALLS: usize = 5;
    for h in Handshake::ALL {
        let fx = Fixture::new("accept-conc-many");
        let _rm = common::TempRoot(fx.dir.clone());
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_TEMP_DIR", fx.dir.to_string_lossy()));
        let t0 = Instant::now();
        let ids: Vec<(i64, String)> = (0..CALLS)
            .map(|i| {
                let name = format!("call{i}");
                let id = c.alloc_id();
                c.send_call(
                    id,
                    "run_code",
                    json!({
                        "code": fx.program(&name, N, true),
                        "cwd": common::repo_root().to_string_lossy(),
                        "timeout_ms": 170000
                    }),
                );
                (id, name)
            })
            .collect();
        // 边等响应边打开各个 Node 的句柄（只用于报告峰值；没来得及打开的记为 None）
        let mut nodes: Vec<Option<Tracked>> = (0..CALLS).map(|_| None).collect();
        let mut results: Vec<Option<(String, bool)>> = vec![None; CALLS];
        let end = Instant::now() + Duration::from_secs(200);
        while results.iter().any(Option::is_none) && Instant::now() < end {
            for (i, (id, name)) in ids.iter().enumerate() {
                if nodes[i].is_none() {
                    nodes[i] = pid_in(&fx.dir.join(format!("{name}.pid"))).and_then(Tracked::open);
                }
                if results[i].is_none() {
                    results[i] = c.wait(*id, Duration::from_millis(20)).map(|r| text_of(&r));
                }
            }
        }
        let elapsed = t0.elapsed();
        for ((_, name), r) in ids.iter().zip(&results) {
            let (text, is_error) = r.as_ref().unwrap_or_else(|| panic!("{h:?} {name}: 200 秒内没有返回"));
            let ctx = format!("{h:?} {name}");
            assert!(
                !is_error && text.len() <= 8800,
                "{ctx}: {} 字节: {}",
                text.len(),
                &text[text.len().saturating_sub(300)..]
            );
            assert!(
                // 第一条命令采集到多少取决于共享总额度（E2）的分配，不一定到 32 MiB 落盘上限
                text.contains("[truncated: 省略 ") && text.contains("\\spill\\"),
                "{ctx}: {}",
                &text[text.len() - 300..]
            );
            // 返回值在 32 MiB console 之后，落在预览尾部
            let ret = text.rsplit('\n').next().unwrap();
            let v: Value = serde_json::from_str(ret).unwrap_or_else(|e| panic!("{ctx} {e}: {ret}"));
            check_summary(&v, N, &ctx);
        }
        let peaks: Vec<Option<usize>> = nodes.iter().map(|t| t.as_ref().map(|t| node_peak(t) / MB)).collect();
        let sup = common::mem::peak_working_set(c.pid());
        eprintln!(
            "{h:?}: {CALLS} calls x N={N}: elapsed={elapsed:?} node_peaks={peaks:?}MB supervisor_peak={}MB",
            sup / MB
        );
        assert!(sup < 100 * MB, "{h:?}: 监管进程峰值工作集 {} MB", sup / MB);
        assert!(elapsed < Duration::from_secs(150), "{h:?}: {elapsed:?}");
        let left = wait_marker_gone(&fx.marker(), Duration::from_secs(5));
        assert!(left.is_empty(), "{h:?}: 生成器残留: {left:?}");
    }
}

/// 执行中的采集缓冲有界：Promise.all 64 个 33 MiB 输出、每条结束就只留摘要时，Node 峰值工作集低于 1 GiB。
///
/// 守的是运行时自己占的内存：并发上限（默认 8 条）加在途命令共享的 128 MiB 采集总额度，命令结束即归还。
/// 不守脚本自己留存的结果：把大输出都留在变量里时，内存随条数增长，每条最多约 32 MiB（64 条实测约 2 GB）。
#[test]
fn aggregate_capture_memory_is_bounded() {
    let _g = HEAVY.lock().unwrap_or_else(|e| e.into_inner());
    const N: usize = 64;
    let fx = Fixture::new("accept-conc-agg");
    let _rm = common::TempRoot(fx.dir.clone());
    let stats_dir = fx.dir.join("stats");
    let mut c = Client::connect_with(
        Handshake::Discover,
        Spawn::default()
            .env("AGY_PTC_TEST_TEMP_DIR", fx.dir.to_string_lossy())
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()),
    );
    let id = c.alloc_id();
    c.send_call(
        id,
        "run_code",
        json!({
            "code": fx.program_summary_only("agg", N),
            "cwd": common::repo_root().to_string_lossy(),
            "timeout_ms": 170000
        }),
    );
    let node = fx.track("agg");
    let r = c.wait(id, Duration::from_secs(200)).expect("response");
    let (text, is_error) = text_of(&r);
    let peak = node_peak(&node);
    eprintln!("N={N}: isError={is_error} node_peak={}MB {}", peak / MB, &text[..text.len().min(300)]);
    // 先确认命令真的都跑了，否则内存断言会空转
    assert!(!is_error, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    check_summary(&v, N, "agg");
    // 单条保留多少取决于抢到的额度，只能断言非空；运行时读到的原始字节总数则是确定的
    assert!(v["sum"].as_array().unwrap().iter().all(|s| s[4].as_u64().unwrap() > 0), "{v}");
    assert!(c.shutdown_graceful(Duration::from_secs(10)).1);
    let records: Vec<Value> = std::fs::read_dir(&stats_dir)
        .unwrap()
        .flat_map(|e| {
            let text = std::fs::read_to_string(e.unwrap().path()).unwrap();
            text.lines().map(|l| serde_json::from_str(l).unwrap()).collect::<Vec<Value>>()
        })
        .collect();
    assert_eq!(records.len(), 1, "{records:?}");
    let helpers = &records[0]["helpers"];
    assert_eq!((&helpers["run"], &helpers["helper_bytes"]), (&json!(N), &json!(N * 33 * MB)), "{helpers}");
    assert!(peak < 1024 * MB, "Node 峰值工作集 {} MB", peak / MB);
    let _ = wait_marker_gone(&fx.marker(), Duration::from_secs(5));
}
