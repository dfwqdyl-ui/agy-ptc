//! Ticket 02 黑盒验收测试：构建版本标识（显式注入、非法/超长降级、干净→dirty→恢复、worktree/detached/packed-refs、无 git 降级）
//! 以及 `agy-ptc stats --by-version` 对比输出。

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake, Spawn, StatsCmd, assert_frozen_top_level, temp_root};

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

struct SysTempDir(PathBuf);

impl SysTempDir {
    fn new(tag: &str) -> Self {
        let n = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("agy-ptc-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        SysTempDir(p)
    }
}

impl Drop for SysTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

fn copy_crate_sources(dst: &Path) {
    let repo = common::repo_root();
    fs::create_dir_all(dst).unwrap();
    fs::copy(repo.join("Cargo.toml"), dst.join("Cargo.toml")).unwrap();
    fs::copy(repo.join("Cargo.lock"), dst.join("Cargo.lock")).unwrap();
    if repo.join("build.rs").is_file() {
        fs::copy(repo.join("build.rs"), dst.join("build.rs")).unwrap();
    }
    copy_dir_recursive(&repo.join("src"), &dst.join("src"));
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(dir).output().expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: stdout={}, stderr={}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn cargo_build_bin(crate_dir: &Path, target_dir: &Path, probe_dir: &Path, build_id_env: Option<&str>) -> PathBuf {
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--bin", "agy-ptc", "--locked", "--offline"])
        .current_dir(crate_dir)
        .env("CARGO_TARGET_DIR", target_dir)
        .env_remove("AGY_PTC_BUILD_ID");
    if let Some(val) = build_id_env {
        cmd.env("AGY_PTC_BUILD_ID", val);
    }
    let out = cmd.output().expect("run cargo build");
    assert!(
        out.status.success(),
        "cargo build failed in {}: stdout={}, stderr={}",
        crate_dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let built = target_dir.join("debug").join("agy-ptc.exe");
    assert!(built.is_file(), "built binary not found at {}", built.display());

    // 复制到独立路径后再执行，避免 Windows 杀软/文件句柄占用 target\debug\agy-ptc.exe 导致下一次增量编译 os error 32
    fs::create_dir_all(probe_dir).unwrap();
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let copy_exe = probe_dir.join(format!("agy-ptc-{seq}.exe"));
    fs::copy(&built, &copy_exe).expect("copy built exe for isolated execution");
    copy_exe
}

fn observe_recorded_build_id(exe: &Path, stats_dir: &Path) -> String {
    fs::create_dir_all(stats_dir).unwrap();
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn { exe: exe.to_path_buf(), ..Spawn::default() }.env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()),
    );
    let resp = c.call("no_such_tool_for_build_id_probe", json!({}), Duration::from_secs(5));
    assert!(resp.get("error").is_some(), "expected unknown tool error, got {resp}");
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural, "mcp server should exit naturally after stdin EOF");

    let mut builds = Vec::new();
    for entry in fs::read_dir(stats_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.file_name().and_then(|s| s.to_str()).is_some_and(|n| n.starts_with("calls-") && n.ends_with(".jsonl")) {
            for line in fs::read_to_string(&p).unwrap().lines() {
                if line.trim().is_empty() {
                    continue;
                }
                let v: Value = serde_json::from_str(line).expect("valid jsonl line");
                builds.push(v["build"].as_str().expect("build string").to_string());
            }
        }
    }
    assert_eq!(builds.len(), 1, "expected exactly 1 recorded call in {}, got {builds:?}", stats_dir.display());
    builds.pop().unwrap()
}

fn assert_cli_version_unchanged(exe: &Path) {
    let want = format!("agy-ptc {}", env!("CARGO_PKG_VERSION"));
    for flag in ["--version", "-V"] {
        let out = Command::new(exe).arg(flag).output().expect("run --version/-V");
        assert!(out.status.success(), "{flag} failed: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), want, "{flag} output must remain pure cargo version");
    }
}

#[test]
fn build_version_override_fallback_dirty_transitions_and_repo_layouts() {
    let root = temp_root("build-version");
    let target_dir = root.join("target");
    let probe_dir = root.join("probes");
    let pkg_ver = env!("CARGO_PKG_VERSION");

    // 1. 建立受控独立 git 仓库
    let repo_dir = root.join("repo");
    copy_crate_sources(&repo_dir);
    fs::write(repo_dir.join("TRACKED.txt"), "clean-v1\n").unwrap();

    run_git(&repo_dir, &["init"]);
    run_git(&repo_dir, &["config", "user.name", "Test"]);
    run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
    run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
    run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let short_head = run_git(&repo_dir, &["rev-parse", "--short", "HEAD"]);
    let want_clean = format!("{pkg_ver}+{short_head}");
    let want_dirty = format!("{pkg_ver}+{short_head}-dirty");

    // 1a. 干净 HEAD + 未设 AGY_PTC_BUILD_ID -> <ver>+<short_hash>；--version/-V 不变
    let exe = cargo_build_bin(&repo_dir, &target_dir, &probe_dir, None);
    assert_cli_version_unchanged(&exe);
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-clean-1")), want_clean);

    // 1b. 显式合法 AGY_PTC_BUILD_ID -> 精确生效，且 --version/-V 不变
    let exe = cargo_build_bin(&repo_dir, &target_dir, &probe_dir, Some("0.1.0+ci.42_rc-1"));
    assert_cli_version_unchanged(&exe);
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-explicit")), "0.1.0+ci.42_rc-1");

    // 1c. 非法字符与超长（65B）AGY_PTC_BUILD_ID -> 忽略并降级为 git 探测值
    let exe = cargo_build_bin(&repo_dir, &target_dir, &probe_dir, Some("0.1.0+bad space"));
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-bad-char")), want_clean);

    let too_long = "a".repeat(65);
    let exe = cargo_build_bin(&repo_dir, &target_dir, &probe_dir, Some(&too_long));
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-too-long")), want_clean);

    // 2. 同一 HEAD 下连续三段构建：干净（含未跟踪文件仍干净）-> 暂存修改变 -dirty -> 恢复干净
    fs::write(repo_dir.join("UNTRACKED.txt"), "should-not-make-dirty\n").unwrap();
    let exe = cargo_build_bin(&repo_dir, &target_dir, &probe_dir, None);
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-untracked")), want_clean);

    std::thread::sleep(Duration::from_millis(25));
    fs::write(repo_dir.join("TRACKED.txt"), "dirty-v2\n").unwrap();
    run_git(&repo_dir, &["add", "TRACKED.txt"]);
    assert_eq!(run_git(&repo_dir, &["rev-parse", "--short", "HEAD"]), short_head);
    let exe = cargo_build_bin(&repo_dir, &target_dir, &probe_dir, None);
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-dirty")), want_dirty);

    std::thread::sleep(Duration::from_millis(25));
    run_git(&repo_dir, &["checkout", "HEAD", "--", "TRACKED.txt"]);
    assert_eq!(run_git(&repo_dir, &["rev-parse", "--short", "HEAD"]), short_head);
    let exe = cargo_build_bin(&repo_dir, &target_dir, &probe_dir, None);
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-restored")), want_clean);

    // 3. packed-refs + detached HEAD + worktree gitfile
    run_git(&repo_dir, &["pack-refs", "--all"]);
    let wt_dir = root.join("wt");
    run_git(&repo_dir, &["worktree", "add", "--detach", wt_dir.to_str().unwrap(), "HEAD"]);
    assert!(wt_dir.join(".git").is_file(), "worktree .git should be a gitfile");

    let exe = cargo_build_bin(&wt_dir, &target_dir, &probe_dir, None);
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-wt-clean")), want_clean);

    std::thread::sleep(Duration::from_millis(25));
    fs::write(wt_dir.join("TRACKED.txt"), "wt-dirty\n").unwrap();
    run_git(&wt_dir, &["add", "TRACKED.txt"]);
    let exe = cargo_build_bin(&wt_dir, &target_dir, &probe_dir, None);
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-wt-dirty")), want_dirty);

    // 4. 非 git 目录（系统临时目录，远离本仓库 .git）静默降级为纯 <Cargo版本>（且 --locked 正常）
    let nogit_guard = SysTempDir::new("nogit-crate");
    copy_crate_sources(&nogit_guard.0);
    let exe = cargo_build_bin(&nogit_guard.0, &target_dir, &probe_dir, None);
    assert_eq!(observe_recorded_build_id(&exe, &root.join("stats-nogit")), pkg_ver);
}

#[test]
fn stats_cli_by_version_groups_metrics_in_json_and_text() {
    let root = temp_root("stats-by-version");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();

    // 构造 3 个构建版本共 8 条记录，手工真值对照：
    // - 0.1.0+aaaa111: 5 条（run_code=3, run=1, unknown=1），ok=3, plugin_defect=1(confirmed=1), caller_misuse=1
    //   helpers 样本 2 条（3 + 2 = 5 -> 均次 2.5），total_ms=[10,50,100,200,500] -> P50=100, P95=500
    // - 0.1.0+bbbb222-dirty: 2 条（run=2），env_setup=1, workload_limit=1，ok=0
    //   helpers 样本 0 条 -> avg=null，total_ms=[20,40] -> P50=20, P95=40
    // - 0.1.0: 1 条（run_code=1），caller_code_error=1，helpers 样本 1 条（0 -> avg=0.0），total_ms=[77] -> P50=77, P95=77
    let lines = [
        json!({"v":1,"ts":"2026-12-10T01:00:00Z","build":"0.1.0+aaaa111","tool":"run_code","outcome":"completed","blame":"ok","total_ms":50,"helpers":{"run":2,"pwsh":1,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":100}}),
        json!({"v":1,"ts":"2026-12-10T01:01:00Z","build":"0.1.0+aaaa111","tool":"run_code","outcome":"completed","blame":"ok","total_ms":200,"helpers":{"run":0,"pwsh":0,"bash":2,"non_zero":1,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":200}}),
        json!({"v":1,"ts":"2026-12-10T01:02:00Z","build":"0.1.0+aaaa111","tool":"run_code","outcome":"failed","blame":"plugin_defect","error_code":"meta_corrupt","stage":"meta_read","confidence":"confirmed","total_ms":500}),
        json!({"v":1,"ts":"2026-12-10T01:03:00Z","build":"0.1.0+aaaa111","tool":"run","outcome":"completed","blame":"ok","total_ms":10}),
        json!({"v":1,"ts":"2026-12-10T01:04:00Z","build":"0.1.0+aaaa111","tool":"unknown","outcome":"unknown_tool","blame":"caller_misuse","error_code":"unknown_tool","stage":"mcp_parse","total_ms":100}),
        json!({"v":1,"ts":"2026-12-10T02:00:00Z","build":"0.1.0+bbbb222-dirty","tool":"run","outcome":"failed","blame":"env_setup","error_code":"pwsh_not_found","stage":"spawn","total_ms":40}),
        json!({"v":1,"ts":"2026-12-10T02:01:00Z","build":"0.1.0+bbbb222-dirty","tool":"run","outcome":"timeout","blame":"workload_limit","error_code":"timeout","stage":"pump","total_ms":20}),
        json!({"v":1,"ts":"2026-12-10T03:00:00Z","build":"0.1.0","tool":"run_code","outcome":"failed","blame":"caller_code_error","error_code":"user_exception","stage":"runtime_exec","total_ms":77,"helpers":{"run":0,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":0}}),
    ];
    let body = lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(stats_dir.join("calls-2026-12.jsonl"), body).unwrap();

    // 1. 不传 --by-version 时，by_version 必须为空数组
    let without = StatsCmd::new().stats_dir(&stats_dir).args(["--all", "--json"]).run();
    assert_eq!(without.code, 0, "stderr={}", without.stderr);
    let without_json: Value = serde_json::from_str(&without.stdout).expect("valid json");
    assert_eq!(without_json["by_version"], json!([]));

    // 2. 传 --by-version --json 时，按查询窗口内最后活跃时间倒序填充全部对比指标与规范起止时间
    let with_json_out = StatsCmd::new().stats_dir(&stats_dir).args(["--all", "--by-version", "--json"]).run();
    assert_eq!(with_json_out.code, 0, "stderr={}", with_json_out.stderr);
    let v: Value = serde_json::from_str(&with_json_out.stdout).expect("valid json");
    let rows = v["by_version"].as_array().expect("by_version array");
    assert_eq!(rows.len(), 3, "got {v}");

    let c = &rows[0];
    assert_eq!(c["build"], "0.1.0");
    assert_eq!(c["first_ts"], "2026-12-10T03:00:00Z");
    assert_eq!(c["last_ts"], "2026-12-10T03:00:00Z");
    assert_eq!(c["total_calls"], 1);
    assert_eq!(c["blame_breakdown"]["caller_code_error"], 1);
    assert_eq!(c["helper_calls_total"], 0);
    assert_eq!(c["run_code_helper_samples"], 1);
    assert_eq!(c["avg_helpers_per_run_code"], 0.0);
    assert_eq!(c["total_ms_p50"], 77);
    assert_eq!(c["total_ms_p95"], 77);

    let b = &rows[1];
    assert_eq!(b["build"], "0.1.0+bbbb222-dirty");
    assert_eq!(b["first_ts"], "2026-12-10T02:00:00Z");
    assert_eq!(b["last_ts"], "2026-12-10T02:01:00Z");
    assert_eq!(b["total_calls"], 2);
    assert_eq!(b["ok_rate"], 0.0);
    assert_eq!(b["blame_breakdown"]["env_setup"], 1);
    assert_eq!(b["blame_breakdown"]["workload_limit"], 1);
    assert_eq!(b["run_code_helper_samples"], 0);
    assert!(b["avg_helpers_per_run_code"].is_null(), "expected null avg when no helper samples: {b}");
    assert_eq!(b["total_ms_p50"], 20);
    assert_eq!(b["total_ms_p95"], 40);

    let a = &rows[2];
    assert_eq!(a["build"], "0.1.0+aaaa111");
    assert_eq!(a["first_ts"], "2026-12-10T01:00:00Z");
    assert_eq!(a["last_ts"], "2026-12-10T01:04:00Z");
    assert_eq!(a["total_calls"], 5);
    assert_eq!(a["run_code_calls"], 3);
    assert_eq!(a["run_calls"], 1);
    assert_eq!(a["unknown_calls"], 1);
    assert!((a["ok_rate"].as_f64().unwrap() - 0.6).abs() < 1e-6, "ok_rate={}", a["ok_rate"]);
    assert_eq!(a["blame_breakdown"]["ok"], 3);
    assert_eq!(a["blame_breakdown"]["plugin_defect"], 1);
    assert_eq!(a["blame_breakdown"]["plugin_defect_confirmed"], 1);
    assert_eq!(a["blame_breakdown"]["plugin_defect_suspect"], 0);
    assert_eq!(a["blame_breakdown"]["env_setup"], 0);
    assert_eq!(a["blame_breakdown"]["caller_misuse"], 1);
    assert_eq!(a["blame_breakdown"]["caller_code_error"], 0);
    assert_eq!(a["blame_breakdown"]["workload_limit"], 0);
    assert_eq!(a["helper_calls_total"], 5);
    assert_eq!(a["run_code_helper_samples"], 2);
    assert!((a["avg_helpers_per_run_code"].as_f64().unwrap() - 2.5).abs() < 1e-6);
    assert_eq!(a["total_ms_p50"], 100);
    assert_eq!(a["total_ms_p95"], 500);

    // 3. 文本模式 --by-version 展示全部核心对比列与首行日期区间
    let text_out = StatsCmd::new().stats_dir(&stats_dir).args(["--all", "--by-version"]).run();
    assert_eq!(text_out.code, 0, "stderr={}", text_out.stderr);
    for needle in [
        "按构建版本对比",
        "- 0.1.0 | 2026-12-10 | 调用=1",
        "- 0.1.0+bbbb222-dirty | 2026-12-10 | 调用=2",
        "- 0.1.0+aaaa111 | 2026-12-10 | 调用=5",
        "60.0%",
        "2.50",
        "P50=100ms",
        "P95=500ms",
        "P50=20ms",
        "P95=40ms",
        "plugin_defect=1",
        "env_setup=1",
        "workload_limit=1",
        "caller_code_error=1",
    ] {
        assert!(text_out.stdout.contains(needle), "missing {needle:?} in text output:\n{}", text_out.stdout);
    }

    // 4. 空目录 + --by-version --json 仍输出同形状空结构
    let empty_dir = root.join("empty");
    let empty_out = StatsCmd::new().stats_dir(&empty_dir).args(["--all", "--by-version", "--json"]).run();
    assert_eq!(empty_out.code, 0, "stderr={}", empty_out.stderr);
    let empty_v: Value = serde_json::from_str(&empty_out.stdout).expect("valid json");
    assert_eq!(empty_v["by_version"], json!([]));
}

/// 构造多版本对照夹具（含旧版高透传大输出、新版批处理缩减收益、全 cancelled、仅 run 四个版本）。
fn multi_version_comparison_fixtures() -> Vec<(&'static str, Vec<Value>)> {
    vec![
        (
            "0.1.0+old",
            vec![
                // 单命令疑似透传（1000/1000 = 100%），ok_helper(1)
                json!({
                    "v":1,"ts":"2026-12-13T10:00:01Z","build":"0.1.0+old","tool":"run_code","outcome":"completed","blame":"ok",
                    "total_ms":100,"raw_bytes":1000,"returned_bytes":1000,
                    "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
                }),
                // 单命令疑似透传 + >=50,000 B 未缩减 + large_raw_50kb + spilled
                json!({
                    "v":1,"ts":"2026-12-13T10:00:02Z","build":"0.1.0+old","tool":"run_code","outcome":"completed","blame":"ok",
                    "total_ms":200,"raw_bytes":60000,"returned_bytes":8800,"spilled":true,
                    "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":60000}
                }),
                // 多命令 exited + >=50,000 B 未缩减（55000/60000 >= 80%）+ large_raw_50kb + spilled + slow_60s
                json!({
                    "v":1,"ts":"2026-12-13T10:00:03Z","build":"0.1.0+old","tool":"run_code","outcome":"exited","blame":"ok",
                    "total_ms":65000,"raw_bytes":55000,"returned_bytes":8800,"spilled":true,
                    "helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":1,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":60000}
                }),
                // 整段超时（slow_60s + timeout，不计入 ok_helper_samples）
                json!({
                    "v":1,"ts":"2026-12-13T10:00:04Z","build":"0.1.0+old","tool":"run_code","outcome":"timeout","blame":"workload_limit",
                    "error_code":"timeout","stage":"pump","total_ms":120000,"raw_bytes":100,"returned_bytes":100
                }),
                // run 大输出 + spilled
                json!({
                    "v":1,"ts":"2026-12-13T10:00:05Z","build":"0.1.0+old","tool":"run","outcome":"completed","blame":"ok",
                    "total_ms":50,"raw_bytes":52000,"returned_bytes":8800,"spilled":true,"exe":"rg"
                }),
            ],
        ),
        (
            "0.1.0+new",
            vec![
                // 0-helper run_code
                json!({
                    "v":1,"ts":"2026-12-13T11:00:01Z","build":"0.1.0+new","tool":"run_code","outcome":"completed","blame":"ok",
                    "total_ms":80,"raw_bytes":500,"returned_bytes":500,
                    "helpers":{"run":0,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":0}
                }),
                // 3-helper 大输出有效缩减（10000/60000 = 16.67% < 80%）
                json!({
                    "v":1,"ts":"2026-12-13T11:00:02Z","build":"0.1.0+new","tool":"run_code","outcome":"completed","blame":"ok",
                    "total_ms":120,"raw_bytes":10000,"returned_bytes":1200,
                    "helpers":{"run":3,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":60000}
                }),
                // 5-helper 大输出有效缩减（20000/80000 = 25% < 80%）
                json!({
                    "v":1,"ts":"2026-12-13T11:00:03Z","build":"0.1.0+new","tool":"run_code","outcome":"completed","blame":"ok",
                    "total_ms":150,"raw_bytes":20000,"returned_bytes":1500,
                    "helpers":{"run":4,"pwsh":1,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":80000}
                }),
                // 普通 run 短输出
                json!({
                    "v":1,"ts":"2026-12-13T11:00:04Z","build":"0.1.0+new","tool":"run","outcome":"completed","blame":"ok",
                    "total_ms":30,"raw_bytes":400,"returned_bytes":400,"exe":"git"
                }),
            ],
        ),
        (
            // 同为 2 条调用，字典序在 "0.1.0+cancelled-a" 之后，顺带验证同数升序排序规则
            "0.1.0+run-only-b",
            vec![
                json!({
                    "v":1,"ts":"2026-12-13T12:00:01Z","build":"0.1.0+run-only-b","tool":"run","outcome":"completed","blame":"ok",
                    "total_ms":40,"raw_bytes":50000,"returned_bytes":8800,"spilled":true,"exe":"rg"
                }),
                json!({
                    "v":1,"ts":"2026-12-13T12:00:02Z","build":"0.1.0+run-only-b","tool":"run","outcome":"exited","blame":"ok",
                    "total_ms":60000,"raw_bytes":200,"returned_bytes":200,"exe":"git"
                }),
            ],
        ),
        (
            // 全 cancelled 区间（无 returned_bytes / raw_bytes / helpers）
            "0.1.0+cancelled-a",
            vec![
                json!({
                    "v":1,"ts":"2026-12-13T12:10:01Z","build":"0.1.0+cancelled-a","tool":"run_code","outcome":"cancelled","blame":"workload_limit",
                    "error_code":"cancelled","total_ms":15
                }),
                json!({
                    "v":1,"ts":"2026-12-13T12:10:02Z","build":"0.1.0+cancelled-a","tool":"run","outcome":"cancelled","blame":"workload_limit",
                    "error_code":"cancelled","total_ms":25
                }),
            ],
        ),
    ]
}

#[test]
fn stats_cli_by_version_json_12_comparison_keys_and_edge_cases() {
    let root = temp_root("stats-by-version-12-keys");
    let combined_dir = root.join("combined");
    fs::create_dir_all(&combined_dir).unwrap();

    let fixtures = multi_version_comparison_fixtures();
    let all_lines: Vec<String> =
        fixtures.iter().flat_map(|(_, recs)| recs.iter().map(|v| serde_json::to_string(v).unwrap())).collect();
    fs::write(combined_dir.join("calls-2026-12.jsonl"), all_lines.join("\n") + "\n").unwrap();

    let out = StatsCmd::new().stats_dir(&combined_dir).args(["--all", "--by-version", "--json"]).run();
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_frozen_top_level(&v);

    let rows = v["by_version"].as_array().expect("by_version array");
    let order: Vec<&str> = rows.iter().map(|r| r["build"].as_str().unwrap()).collect();
    assert_eq!(order, vec!["0.1.0+cancelled-a", "0.1.0+run-only-b", "0.1.0+new", "0.1.0+old"]);

    // 校验 by_version[] 每个对象精确包含既有 24 键 + 新增 first_ts/last_ts（共 26 键）
    let mut expected_row_keys = vec![
        "build",
        "first_ts",
        "last_ts",
        "total_calls",
        "run_code_calls",
        "run_calls",
        "unknown_calls",
        "ok_rate",
        "blame_breakdown",
        "helper_calls_total",
        "run_code_helper_samples",
        "avg_helpers_per_run_code",
        "total_ms_p50",
        "total_ms_p95",
        "ok_helper_samples",
        "p50_helpers_per_run_code",
        "active_p50_helpers_per_run_code",
        "single_run_passthrough",
        "single_run_passthrough_ratio",
        "per_call_raw_ratio_p50",
        "large_helper_50kb_compress_ratio",
        "large_raw_50kb",
        "spill_rate",
        "returned_bytes_p50",
        "slow_60s_rate",
        "timeout_rate",
    ];
    expected_row_keys.sort_unstable();
    for row in rows {
        let keys: Vec<&str> = row.as_object().expect("row object").keys().map(String::as_str).collect();
        assert_eq!(keys, expected_row_keys, "by_version row keys drifted: {row}");
    }

    // 1. 校验 0.1.0+cancelled-a（最近活跃 + 全 cancelled，零样本分母输出稳定 0 / null）
    let cancelled = &rows[0];
    assert_eq!(cancelled["first_ts"], "2026-12-13T12:10:01Z");
    assert_eq!(cancelled["last_ts"], "2026-12-13T12:10:02Z");
    assert_eq!(cancelled["ok_helper_samples"], 0);
    assert!(cancelled["p50_helpers_per_run_code"].is_null());
    assert!(cancelled["active_p50_helpers_per_run_code"].is_null());
    assert_eq!(cancelled["single_run_passthrough"], 0);
    assert!(cancelled["single_run_passthrough_ratio"].is_null());
    assert!(cancelled["per_call_raw_ratio_p50"].is_null());
    assert!(cancelled["large_helper_50kb_compress_ratio"].is_null());
    assert_eq!(cancelled["large_raw_50kb"], 0);
    assert_eq!(cancelled["spill_rate"], 0.0);
    assert!(cancelled["returned_bytes_p50"].is_null());
    assert_eq!(cancelled["slow_60s_rate"], 0.0);
    assert_eq!(cancelled["timeout_rate"], 0.0);

    // 2. 校验 0.1.0+run-only-b（仅 run 版本：无 run_code helper 样本但含全插件大输出、spill 与 60s 边界）
    let run_only = &rows[1];
    assert_eq!(run_only["first_ts"], "2026-12-13T12:00:01Z");
    assert_eq!(run_only["last_ts"], "2026-12-13T12:00:02Z");
    assert_eq!(run_only["ok_helper_samples"], 0);
    assert!(run_only["p50_helpers_per_run_code"].is_null());
    assert!(run_only["active_p50_helpers_per_run_code"].is_null());
    assert_eq!(run_only["single_run_passthrough"], 0);
    assert!(run_only["single_run_passthrough_ratio"].is_null());
    assert!(run_only["per_call_raw_ratio_p50"].is_null());
    assert!(run_only["large_helper_50kb_compress_ratio"].is_null());
    assert_eq!(run_only["large_raw_50kb"], 1);
    assert_eq!(run_only["spill_rate"], 0.5);
    assert_eq!(run_only["returned_bytes_p50"], 200);
    assert_eq!(run_only["slow_60s_rate"], 0.5);
    assert_eq!(run_only["timeout_rate"], 0.0);

    // 3. 校验 0.1.0+new（零透传、批处理与缩减收益显著提升）全部 12 个新增键手工真值
    let new_v = &rows[2];
    assert_eq!(new_v["first_ts"], "2026-12-13T11:00:01Z");
    assert_eq!(new_v["last_ts"], "2026-12-13T11:00:04Z");
    assert_eq!(new_v["ok_helper_samples"], 3);
    assert_eq!(new_v["p50_helpers_per_run_code"], 3);
    assert_eq!(new_v["active_p50_helpers_per_run_code"], 3);
    assert_eq!(new_v["single_run_passthrough"], 0);
    assert_eq!(new_v["single_run_passthrough_ratio"], 0.0);
    assert_eq!(new_v["per_call_raw_ratio_p50"], 0.1667);
    assert_eq!(new_v["large_helper_50kb_compress_ratio"], 1.0);
    assert_eq!(new_v["large_raw_50kb"], 0);
    assert_eq!(new_v["spill_rate"], 0.0);
    assert_eq!(new_v["returned_bytes_p50"], 500);
    assert_eq!(new_v["slow_60s_rate"], 0.0);
    assert_eq!(new_v["timeout_rate"], 0.0);

    // 4. 校验 0.1.0+old（高透传、大输出未缩减、高 spill、含慢任务与超时）全部 12 个新增键手工真值
    let old = &rows[3];
    assert_eq!(old["first_ts"], "2026-12-13T10:00:01Z");
    assert_eq!(old["last_ts"], "2026-12-13T10:00:05Z");
    assert_eq!(old["ok_helper_samples"], 3);
    assert_eq!(old["p50_helpers_per_run_code"], 1);
    assert_eq!(old["active_p50_helpers_per_run_code"], 1);
    assert_eq!(old["single_run_passthrough"], 2);
    assert_eq!(old["single_run_passthrough_ratio"], 0.6667);
    assert_eq!(old["per_call_raw_ratio_p50"], 1.0);
    assert_eq!(old["large_helper_50kb_compress_ratio"], 0.0);
    assert_eq!(old["large_raw_50kb"], 3);
    assert_eq!(old["spill_rate"], 0.6);
    assert_eq!(old["returned_bytes_p50"], 8800);
    assert_eq!(old["slow_60s_rate"], 0.4);
    assert_eq!(old["timeout_rate"], 0.2);

    // 5. 每个版本独立目录聚合得到的 summary.* 必须与 by_version[] 全部 12 键逐一精确相等
    for (build, recs) in &fixtures {
        let single_dir = root.join(format!("single-{}", build.replace('+', "_")));
        fs::create_dir_all(&single_dir).unwrap();
        let body = recs.iter().map(|r| serde_json::to_string(r).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
        fs::write(single_dir.join("calls-2026-12.jsonl"), body).unwrap();

        let single_out = StatsCmd::new().stats_dir(&single_dir).args(["--all", "--json"]).run();
        assert_eq!(single_out.code, 0, "stderr={}", single_out.stderr);
        let sv: Value = serde_json::from_str(&single_out.stdout).expect("valid single json");
        assert_frozen_top_level(&sv);

        let row = rows.iter().find(|r| r["build"] == *build).expect("row for build");
        let s = &sv["summary"];
        assert_eq!(row["ok_helper_samples"], s["helpers"]["ok_samples"], "build={build}");
        assert_eq!(row["p50_helpers_per_run_code"], s["helpers"]["p50_per_run_code"], "build={build}");
        assert_eq!(row["active_p50_helpers_per_run_code"], s["helpers"]["active_p50_per_run_code"], "build={build}");
        assert_eq!(row["single_run_passthrough"], s["helpers"]["single_run_passthrough"], "build={build}");
        assert_eq!(row["single_run_passthrough_ratio"], s["helpers"]["single_run_passthrough_ratio"], "build={build}");
        assert_eq!(row["per_call_raw_ratio_p50"], s["helper_filter"]["per_call_raw_ratio_p50"], "build={build}");
        assert_eq!(
            row["large_helper_50kb_compress_ratio"], s["helper_filter"]["large_helper_50kb_compress_ratio"],
            "build={build}"
        );
        assert_eq!(row["large_raw_50kb"], s["output_flags"]["large_raw_50kb"], "build={build}");
        assert_eq!(row["spill_rate"], s["output_flags"]["spill_rate"], "build={build}");
        assert_eq!(row["returned_bytes_p50"], s["render_bytes"]["returned_p50"], "build={build}");
        assert_eq!(row["slow_60s_rate"], s["latency_ms"]["slow_60s_rate"], "build={build}");
        assert_eq!(row["timeout_rate"], s["latency_ms"]["timeout_rate"], "build={build}");
    }

    // 6. 0 记录空目录 + --by-version --json 保持冻结 9 键与空数组
    let empty_dir = root.join("empty-0");
    fs::create_dir_all(&empty_dir).unwrap();
    let empty_out = StatsCmd::new().stats_dir(&empty_dir).args(["--all", "--by-version", "--json"]).run();
    assert_eq!(empty_out.code, 0, "stderr={}", empty_out.stderr);
    let ev: Value = serde_json::from_str(&empty_out.stdout).expect("valid empty json");
    assert_frozen_top_level(&ev);
    assert_eq!(ev["by_version"], json!([]));
}

#[test]
fn stats_cli_by_version_text_appends_compact_six_metric_summary() {
    let root = temp_root("stats-by-version-text-6-metrics");
    let combined_dir = root.join("combined");
    fs::create_dir_all(&combined_dir).unwrap();

    let fixtures = multi_version_comparison_fixtures();
    let all_lines: Vec<String> =
        fixtures.iter().flat_map(|(_, recs)| recs.iter().map(|v| serde_json::to_string(v).unwrap())).collect();
    fs::write(combined_dir.join("calls-2026-12.jsonl"), all_lines.join("\n") + "\n").unwrap();

    let txt = StatsCmd::new().stats_dir(&combined_dir).args(["--all", "--by-version"]).run();
    assert_eq!(txt.code, 0, "stderr={}", txt.stderr);

    let marker = "按构建版本对比（--by-version）：\n";
    let start = txt.stdout.find(marker).expect("missing --by-version section") + marker.len();
    let rest = &txt.stdout[start..];
    let end = rest.find("\n【4.").expect("missing section 4 after --by-version");
    let section = &rest[..end];
    let section_lines: Vec<&str> = section.lines().collect();

    // 4 个版本 × 每个版本精确 3 行（保留原有 2 行 + 追加 1 行 6 项精炼对照摘要）
    assert_eq!(section_lines.len(), 12, "expected 3 lines per version, got:\n{section}");

    let expected_blocks: [(&str, [&str; 6]); 4] = [
        (
            "0.1.0+cancelled-a",
            [
                "单命令疑似透传率=-",
                "有效 helper P50=-",
                "逐次过滤 P50=-",
                ">=50,000 B=0",
                "spill 率=0.0%",
                "返回 P50=-",
            ],
        ),
        (
            "0.1.0+run-only-b",
            [
                "单命令疑似透传率=-",
                "有效 helper P50=-",
                "逐次过滤 P50=-",
                ">=50,000 B=1",
                "spill 率=50.0%",
                "返回 P50=200 B",
            ],
        ),
        (
            "0.1.0+new",
            [
                "单命令疑似透传率=0.0%",
                "有效 helper P50=3",
                "逐次过滤 P50=16.67%",
                ">=50,000 B=0",
                "spill 率=0.0%",
                "返回 P50=500 B",
            ],
        ),
        (
            "0.1.0+old",
            [
                "单命令疑似透传率=66.7%",
                "有效 helper P50=1",
                "逐次过滤 P50=100.00%",
                ">=50,000 B=3",
                "spill 率=60.0%",
                "返回 P50=8800 B",
            ],
        ),
    ];

    for (idx, (build, needles)) in expected_blocks.iter().enumerate() {
        let base = idx * 3;
        assert!(
            section_lines[base].starts_with(&format!("- {build} | 2026-12-13 | 调用=")),
            "line 1 mismatch for {build}: {}",
            section_lines[base]
        );
        assert!(
            section_lines[base + 1].trim_start().starts_with("错误分布："),
            "line 2 mismatch for {build}: {}",
            section_lines[base + 1]
        );
        let summary_line = section_lines[base + 2];
        for needle in needles {
            assert!(summary_line.contains(needle), "missing {needle:?} in line 3 for {build}: {summary_line}");
        }
        // 不把其余 6 项硬塞进版本文本对照行
        for forbidden in ["ok_samples", "ok_helper_samples", "输出缩减率", ">=60s", "timeout="] {
            assert!(
                !summary_line.contains(forbidden),
                "unexpected extra metric {forbidden:?} in version summary line: {summary_line}"
            );
        }
    }
}

/// `--by-version` 窗口最后活跃排序与时间戳边界覆盖：
/// 1) 并发乱序落盘（后行 ts 早于前行）不倒挂；
/// 2) 负/带号年份记录被跳过计入 skipped_bad_lines；
/// 3) 非规范历史时间戳 `2026-+2-01T00:00:00Z` 归一化为 `2026-02-01T00:00:00Z` 且日期切分正确；
/// 4) 跨 UTC 日期 `YYYY-MM-DD..YYYY-MM-DD` 渲染；
/// 5) 同秒不同版本按 `last_seq DESC` 决胜（且乱序旧行不得抬高最大时间戳对应的 last_seq）。
#[test]
fn stats_cli_by_version_last_active_order_date_range_and_time_edge_cases() {
    let root = temp_root("stats-by-version-edge-cases");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();

    let lines = [
        // 1. 跨 UTC 日期 + 并发乱序：先写 12-11T00:00:01Z，再写更早的 12-10T23:59:59Z
        json!({"v":1,"ts":"2026-12-11T00:00:01Z","build":"0.2.0+out-of-order","tool":"run","outcome":"completed","blame":"ok","total_ms":10}),
        json!({"v":1,"ts":"2026-12-10T23:59:59Z","build":"0.2.0+out-of-order","tool":"run","outcome":"completed","blame":"ok","total_ms":12}),
        // 2. 负/带号年份记录：必须按坏行跳过并计入 skipped_bad_lines
        json!({"v":1,"ts":"-002-01-01T00:00:00Z","build":"0.2.0+neg-year","tool":"run","outcome":"completed","blame":"ok","total_ms":10}),
        json!({"v":1,"ts":"+002-01-01T00:00:00Z","build":"0.2.0+plus-year","tool":"run","outcome":"completed","blame":"ok","total_ms":10}),
        // 3. 非规范历史时间戳：2026-+2-01T00:00:00Z 须归一化为 2026-02-01T00:00:00Z
        json!({"v":1,"ts":"2026-+2-01T00:00:00Z","build":"0.2.0+legacy-month","tool":"run","outcome":"completed","blame":"ok","total_ms":15}),
        // 4. 同秒决胜：tie-early 在 seq 较早位置命中 12:00:00Z（共 3 条，且末尾夹带一条更早时间的乱序行），
        //    tie-late 仅 1 条但在较后 seq 命中 12:00:00Z -> tie-late 必须排第一
        json!({"v":1,"ts":"2026-12-12T12:00:00Z","build":"0.2.0+tie-early","tool":"run","outcome":"completed","blame":"ok","total_ms":20}),
        json!({"v":1,"ts":"2026-12-12T12:00:00Z","build":"0.2.0+tie-early","tool":"run","outcome":"completed","blame":"ok","total_ms":21}),
        json!({"v":1,"ts":"2026-12-12T12:00:00Z","build":"0.2.0+tie-late","tool":"run","outcome":"completed","blame":"ok","total_ms":22}),
        json!({"v":1,"ts":"2026-12-12T11:00:00Z","build":"0.2.0+tie-early","tool":"run","outcome":"completed","blame":"ok","total_ms":23}),
    ];
    let body = lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(stats_dir.join("calls-2026-12.jsonl"), body).unwrap();

    let json_out = StatsCmd::new().stats_dir(&stats_dir).args(["--all", "--by-version", "--json"]).run();
    assert_eq!(json_out.code, 0, "stderr={}", json_out.stderr);
    let v: Value = serde_json::from_str(&json_out.stdout).expect("valid json");
    assert_frozen_top_level(&v);
    assert_eq!(v["meta"]["records_matched"], 7);
    assert_eq!(v["meta"]["skipped_bad_lines"], 2);

    let rows = v["by_version"].as_array().expect("by_version array");
    let order: Vec<&str> = rows.iter().map(|r| r["build"].as_str().unwrap()).collect();
    assert_eq!(order, vec!["0.2.0+tie-late", "0.2.0+tie-early", "0.2.0+out-of-order", "0.2.0+legacy-month"]);

    assert_eq!(rows[0]["first_ts"], "2026-12-12T12:00:00Z");
    assert_eq!(rows[0]["last_ts"], "2026-12-12T12:00:00Z");
    assert_eq!(rows[0]["total_calls"], 1);

    assert_eq!(rows[1]["first_ts"], "2026-12-12T11:00:00Z");
    assert_eq!(rows[1]["last_ts"], "2026-12-12T12:00:00Z");
    assert_eq!(rows[1]["total_calls"], 3);

    // 乱序落盘不倒挂：first_ts <= last_ts
    assert_eq!(rows[2]["first_ts"], "2026-12-10T23:59:59Z");
    assert_eq!(rows[2]["last_ts"], "2026-12-11T00:00:01Z");
    assert!(rows[2]["first_ts"].as_str().unwrap() <= rows[2]["last_ts"].as_str().unwrap());

    // 非规范历史时间戳归一化
    assert_eq!(rows[3]["first_ts"], "2026-02-01T00:00:00Z");
    assert_eq!(rows[3]["last_ts"], "2026-02-01T00:00:00Z");

    // 文本视图每版本严格 3 行，核对单日与跨 UTC 日期渲染
    let txt_out = StatsCmd::new().stats_dir(&stats_dir).args(["--all", "--by-version"]).run();
    assert_eq!(txt_out.code, 0, "stderr={}", txt_out.stderr);
    let marker = "按构建版本对比（--by-version）：\n";
    let start = txt_out.stdout.find(marker).expect("missing --by-version section") + marker.len();
    let rest = &txt_out.stdout[start..];
    let end = rest.find("\n【4.").expect("missing section 4");
    let section_lines: Vec<&str> = rest[..end].lines().collect();
    assert_eq!(section_lines.len(), 12, "expected 3 lines per version, got:\n{}", &rest[..end]);
    assert!(section_lines[0].starts_with("- 0.2.0+tie-late | 2026-12-12 | 调用=1"), "{}", section_lines[0]);
    assert!(section_lines[3].starts_with("- 0.2.0+tie-early | 2026-12-12 | 调用=3"), "{}", section_lines[3]);
    assert!(
        section_lines[6].starts_with("- 0.2.0+out-of-order | 2026-12-10..2026-12-11 | 调用=2"),
        "{}",
        section_lines[6]
    );
    assert!(section_lines[9].starts_with("- 0.2.0+legacy-month | 2026-02-01 | 调用=1"), "{}", section_lines[9]);
    assert!(txt_out.stdout.contains("已跳过损坏行 2 条"), "{}", txt_out.stdout);
}
