//! 验收 P1：性能基线。各形态测 30 次（先预热 3 次），取 P50 和 P95（最近秩），与 `perf/baseline.json` 比较。
//!
//! - `AGY_PTC_TEST_PERF=1`：回归判定，任一形态的 P95 超过基线 1.5 倍判失败；基线的构建档位（debug/release）
//!   与当前不同时不比较。不同机器差异很大，所以默认不跑。
//! - `AGY_PTC_TEST_PERF=record`：重新测量并写入 `perf/baseline.json` 里本文件负责的字段（`shapes` 等），
//!   保留文件里的其他节（如 `tests/it/replay_hermetic.rs` 写入的 `replay`）。
//! - 未设置：打印 `SKIPPED:` 并返回。
//!
//! 时延从测试发出 `tools/call` 到收到响应（走宿主实际使用的 discover 握手路径），原生 pwsh 一项是测试直接启动
//! `pwsh -NoProfile -Command ""` 到进程退出，作对照。
mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::{Client, Handshake, text_of};
use common::{git_bash, pwsh7};

const SAMPLES: usize = 30;
const WARMUP: usize = 3;
const FACTOR: f64 = 1.5;

fn baseline_path() -> PathBuf {
    common::repo_root().join("perf").join("baseline.json")
}

fn profile() -> &'static str {
    if cfg!(debug_assertions) { "debug" } else { "release" }
}

/// 最近秩百分位（毫秒）。
fn percentile(sorted: &[f64], p: f64) -> f64 {
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[rank - 1]
}

fn measure(mut once: impl FnMut()) -> (f64, f64) {
    for _ in 0..WARMUP {
        once();
    }
    let mut ms: Vec<f64> = (0..SAMPLES)
        .map(|_| {
            let t0 = Instant::now();
            once();
            t0.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    (percentile(&ms, 50.0), percentile(&ms, 95.0))
}

/// 经监管进程调用一次并确认结果。
fn timed_call(c: &mut Client, tool: &str, args: Value, want: impl Fn(&str) -> bool) {
    let (text, is_error) = text_of(&c.call(tool, args, Duration::from_secs(60)));
    assert!(!is_error && want(&text), "{tool}: {text}");
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn run_all() -> BTreeMap<String, (f64, f64)> {
    let mut out = BTreeMap::new();
    let cwd = common::repo_root().to_string_lossy().into_owned();
    let mut c = Client::connect(Handshake::Discover);
    out.insert(
        "run_code_empty".into(),
        measure(|| timed_call(&mut c, "run_code", json!({ "code": "", "cwd": cwd }), |t| t == "(no output)")),
    );
    out.insert(
        "run_git_version".into(),
        measure(|| {
            timed_call(&mut c, "run", json!({ "argv": ["git", "--version"], "cwd": cwd }), |t| {
                t.starts_with("git version")
            })
        }),
    );
    if let Some(pwsh) = pwsh7() {
        let code = r#"const r = await pwsh(""); return r.code"#;
        out.insert(
            "pwsh_empty".into(),
            measure(|| timed_call(&mut c, "run_code", json!({ "code": code, "cwd": cwd }), |t| t == "0")),
        );
        out.insert(
            "native_pwsh_empty".into(),
            measure(|| {
                let s = Command::new(&pwsh).args(["-NoProfile", "-Command", ""]).output().expect("pwsh");
                assert!(s.status.success());
            }),
        );
    }
    if git_bash().is_some() {
        let code = r#"const r = await bash(""); return r.code"#;
        out.insert(
            "bash_empty".into(),
            measure(|| timed_call(&mut c, "run_code", json!({ "code": code, "cwd": cwd }), |t| t == "0")),
        );
    }
    out
}

fn node_version() -> String {
    let o = Command::new("node").arg("--version").output().expect("node");
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn perf_against_baseline() {
    let mode = std::env::var("AGY_PTC_TEST_PERF").unwrap_or_default();
    if mode != "1" && mode != "record" {
        eprintln!("SKIPPED: 性能基线（设 AGY_PTC_TEST_PERF=1 判定回归，=record 重新录制基线）");
        return;
    }
    let now = run_all();
    for (k, (p50, p95)) in &now {
        eprintln!("{k}: p50={p50:.1}ms p95={p95:.1}ms");
    }
    if mode == "record" {
        let shapes: serde_json::Map<String, Value> = now
            .iter()
            .map(|(k, (p50, p95))| (k.clone(), json!({ "p50_ms": round1(*p50), "p95_ms": round1(*p95) })))
            .collect();
        // 读出现有文件，只改写自己负责的字段，其他节（如 replay）原样保留
        let mut base: Value = std::fs::read_to_string(baseline_path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(json!({}));
        let mine = json!({
            "note": "由 AGY_PTC_TEST_PERF=record cargo test --test accept_perf 生成；判定只在同一机器、同一构建档位下有意义",
            "profile": profile(),
            "samples": SAMPLES,
            "warmup": WARMUP,
            "machine": { "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
                         "cpus": std::thread::available_parallelism().map_or(0, |n| n.get()) },
            "node": node_version(),
            "shapes": shapes,
        });
        for (k, v) in mine.as_object().unwrap() {
            base[k] = v.clone();
        }
        std::fs::create_dir_all(baseline_path().parent().unwrap()).unwrap();
        std::fs::write(baseline_path(), serde_json::to_string_pretty(&base).unwrap() + "\n").unwrap();
        eprintln!("wrote {}", baseline_path().display());
        return;
    }
    let base: Value = serde_json::from_str(&std::fs::read_to_string(baseline_path()).expect("perf/baseline.json"))
        .expect("baseline JSON");
    if base["profile"] != profile() {
        eprintln!("SKIPPED: 基线是 {} 构建，当前是 {}，不比较", base["profile"], profile());
        return;
    }
    let mut slow = vec![];
    for (k, (_, p95)) in &now {
        let Some(b) = base["shapes"][k]["p95_ms"].as_f64() else {
            eprintln!("{k}: 基线里没有这一项，跳过");
            continue;
        };
        if *p95 > b * FACTOR {
            slow.push(format!("{k}: p95 {p95:.1}ms > 基线 {b:.1}ms × {FACTOR}"));
        }
    }
    assert!(slow.is_empty(), "性能回归：\n{}", slow.join("\n"));
}
