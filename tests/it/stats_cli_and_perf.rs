//! Ticket 06 黑盒验收测试：`agy-ptc stats` 全参数契约、四段人类可读报表、冻结 `schema_version: 1` JSON 契约，
//! 以及独立开启/关闭统计的同机性能对照与锁竞争取消杀树时限不回归验证。
use crate::common;

use std::fs::{self, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_sys::Win32::Storage::FileSystem::{
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use common::proc::Tracked;
use common::{
    Client, Handshake, Spawn, StatsCmd, assert_frozen_top_level, path_js, pid_in, temp_root, text_of, wait_until,
};

fn assert_frozen_json_shape(v: &Value) {
    assert_frozen_top_level(v);

    for k in ["days", "all", "build", "limit", "since_utc", "until_utc", "show_context"] {
        assert!(v["query"].get(k).is_some(), "missing query.{k}: {v}");
    }
    for k in ["files_read", "records_matched", "skipped_bad_lines"] {
        assert!(v["meta"].get(k).is_some(), "missing meta.{k}: {v}");
    }
    for k in [
        "total_calls",
        "run_code_calls",
        "run_calls",
        "run_exited_calls",
        "unknown_calls",
        "ok_rate",
        "helpers",
        "render_bytes",
        "helper_filter",
        "output_flags",
        "latency_ms",
    ] {
        assert!(v["summary"].get(k).is_some(), "missing summary.{k}: {v}");
    }
    for k in ["multi_concurrency_samples", "serial_multi_calls", "serial_multi_ratio"] {
        assert!(v["summary"]["helpers"].get(k).is_some(), "missing summary.helpers.{k}: {v}");
    }
    for k in [
        "ok",
        "plugin_defect",
        "plugin_defect_confirmed",
        "plugin_defect_suspect",
        "env_setup",
        "caller_misuse",
        "caller_code_error",
        "workload_limit",
        "aux_flags",
    ] {
        assert!(v["blame_breakdown"].get(k).is_some(), "missing blame_breakdown.{k}: {v}");
    }
    assert!(v["top_errors"].is_array());
    assert!(v["top_executables"].is_array());
    assert!(v["by_version"].is_array());
    assert!(v["defects"].is_array());
}

fn read_all_jsonl(stats_dir: &Path) -> Vec<Value> {
    let mut files: Vec<PathBuf> = fs::read_dir(stats_dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", stats_dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("calls-") && n.ends_with(".jsonl"))
        })
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let content = fs::read_to_string(&f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()));
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            out.push(serde_json::from_str(line).unwrap_or_else(|e| panic!("bad jsonl line {line:?}: {e}")));
        }
    }
    out
}

fn percentile_f64(sorted: &[f64], p: f64) -> f64 {
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[rank - 1]
}

/// CLI 参数边界校验与退出码契约（0 / 1 / 2），含单个匹配月文件不可读（目录冒充与独占占用）。
#[test]
fn stats_cli_parameter_validation_and_exit_codes() {
    // 1. 非法、越界、重复带值、冲突、未知参数均返回 2 且 stderr 打印用法
    let too_long_build = "a".repeat(65);
    let bad_cases: Vec<Vec<&str>> = vec![
        vec!["--days", "0"],
        vec!["--days", "3651"],
        vec!["--days", "-1"],
        vec!["--days", "not-a-num"],
        vec!["--days"],
        vec!["--days", "7", "--days", "14"],
        vec!["--days", "7", "--all"],
        vec!["--all", "--days", "1"],
        vec!["--limit", "0"],
        vec!["--limit", "10001"],
        vec!["--limit", "-3"],
        vec!["--limit", "abc"],
        vec!["--limit"],
        vec!["--limit", "5", "--limit", "10"],
        vec!["--build"],
        vec!["--build", ""],
        vec!["--build", "-h"],
        vec!["--build", "-V"],
        vec!["--build", "-"],
        vec!["--build", "-custom"],
        vec!["--build", "--json"],
        vec!["--build", "0.2.0", "--build", "0.3.0"],
        vec!["--build", "0.2.0 bad"],
        vec!["--build", "0.2.0/abc"],
        vec!["--build", "0.2.0+中文"],
        vec!["--build", too_long_build.as_str()],
        vec!["--unknown"],
        vec!["extra-positional"],
    ];
    for args in &bad_cases {
        let out = StatsCmd::new().args(args.iter().copied()).run();
        assert_eq!(out.code, 2, "args={args:?}, stdout={}, stderr={}", out.stdout, out.stderr);
        assert!(out.stderr.contains("usage: agy-ptc stats"), "missing usage for args={args:?}: {}", out.stderr);
        assert!(out.stderr.contains("[--build <prefix>]"), "usage missing --build for args={args:?}: {}", out.stderr);
    }

    // 2. 合法边界参数在空目录与全损坏文件下均返回 0 且 --json 输出冻结结构
    let root = temp_root("stats-cli-exit-codes");
    let empty_dir = root.join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let max_build_64 = "b".repeat(64);
    for args in [
        vec!["--days", "1", "--limit", "1"],
        vec!["--days", "3650", "--limit", "10000", "--json"],
        vec!["--all", "--build", max_build_64.as_str(), "--json"],
        vec!["--all", "--defects", "--by-version", "--show-context", "--json"],
    ] {
        let out = StatsCmd::new().stats_dir(&empty_dir).args(args.iter().copied()).run();
        assert_eq!(out.code, 0, "args={args:?}, stderr={}", out.stderr);
        if args.contains(&"--json") {
            let v: Value = serde_json::from_str(&out.stdout).expect("valid json");
            assert_frozen_json_shape(&v);
            assert_eq!(v["meta"]["records_matched"], 0);
            if args.contains(&"--build") {
                assert_eq!(v["query"]["build"], max_build_64);
            } else {
                assert!(v["query"]["build"].is_null());
            }
        }
    }

    // 2b. --build 前缀过滤黑盒：64B 精确边界、-dirty 多匹配、大小写敏感、--days + --build + --by-version 交集、过滤前坏行与零匹配
    let build_dir = root.join("build-filter");
    fs::create_dir_all(&build_dir).unwrap();
    let now_file = root.join("now-build.txt");
    fs::write(&now_file, "2026-12-13T18:00:00Z").unwrap();
    let b_lines = [
        // 窗口外（--days 2 起点 12-12T00:00:00Z 之前），但匹配前缀
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-10T10:00:00Z","build":"0.2.0+2ed1b12","tool":"run","outcome":"completed","blame":"ok","total_ms":10,"exe":"git"})).unwrap(),
        // 窗口内 + 匹配 0.2.0+2ed1b12
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-12T10:00:00Z","build":"0.2.0+2ed1b12","tool":"run","outcome":"completed","blame":"ok","total_ms":20,"exe":"git"})).unwrap(),
        // 窗口内 + 匹配 0.2.0+2ed1b12-dirty（同前缀多构建命中）
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-13T10:00:00Z","build":"0.2.0+2ed1b12-dirty","tool":"run","outcome":"completed","blame":"ok","total_ms":30,"exe":"rg"})).unwrap(),
        // 窗口内但大小写不同，不得命中 0.2.0+2ed1b12
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-13T11:00:00Z","build":"0.2.0+2ED1B12","tool":"run","outcome":"completed","blame":"ok","total_ms":40,"exe":"git"})).unwrap(),
        // 窗口内但 64 字节构建号
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-13T12:00:00Z","build":max_build_64,"tool":"run","outcome":"completed","blame":"ok","total_ms":50,"exe":"git"})).unwrap(),
        // 过滤前坏行（损坏 JSON + 负年份），无论 --build 是否命中都须计入 skipped_bad_lines == 2
        "broken-json-before-build-filter".to_string(),
        serde_json::to_string(&json!({"v":1,"ts":"-002-01-01T00:00:00Z","build":"0.2.0+2ed1b12","tool":"run","outcome":"completed","blame":"ok","total_ms":60})).unwrap(),
    ];
    fs::write(build_dir.join("calls-2026-12.jsonl"), b_lines.join("\n") + "\n").unwrap();

    // --days 2 + --build 0.2.0+2ed1b12 + --by-version：仅命中窗口内 2 个构建（dirty 更新排首位），坏行保持 2
    let combo_json_out = StatsCmd::new()
        .stats_dir(&build_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--days", "2", "--build", "0.2.0+2ed1b12", "--by-version", "--json"])
        .run();
    assert_eq!(combo_json_out.code, 0, "stderr={}", combo_json_out.stderr);
    let combo_v: Value = serde_json::from_str(&combo_json_out.stdout).expect("valid combo json");
    assert_frozen_json_shape(&combo_v);
    assert_eq!(combo_v["query"]["build"], "0.2.0+2ed1b12");
    assert_eq!(combo_v["meta"]["records_matched"], 2);
    assert_eq!(combo_v["meta"]["skipped_bad_lines"], 2);
    let by_ver: Vec<&str> =
        combo_v["by_version"].as_array().unwrap().iter().map(|r| r["build"].as_str().unwrap()).collect();
    assert_eq!(by_ver, vec!["0.2.0+2ed1b12-dirty", "0.2.0+2ed1b12"]);

    // 文本模式：传入 --build 时首行附 | 构建前缀=...，未传时不附
    let combo_txt = StatsCmd::new()
        .stats_dir(&build_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--days", "2", "--build", "0.2.0+2ed1b12"])
        .run();
    assert_eq!(combo_txt.code, 0, "stderr={}", combo_txt.stderr);
    let first_line = combo_txt.stdout.lines().next().unwrap_or("");
    assert!(first_line.ends_with(" | 构建前缀=0.2.0+2ed1b12"), "unexpected header: {first_line}");
    assert!(combo_txt.stdout.contains("总调用：2（run_code=0, run=2, unknown=0）"), "{}", combo_txt.stdout);
    assert!(combo_txt.stdout.contains("已跳过损坏行 2 条"), "{}", combo_txt.stdout);

    let no_build_txt = StatsCmd::new()
        .stats_dir(&build_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .arg("--all")
        .run();
    assert_eq!(no_build_txt.code, 0, "stderr={}", no_build_txt.stderr);
    assert!(!no_build_txt.stdout.lines().next().unwrap_or("").contains("构建前缀="));

    // 64 字节边界精确命中
    let hit64 = StatsCmd::new()
        .stats_dir(&build_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--all", "--build", max_build_64.as_str(), "--json"])
        .run();
    assert_eq!(hit64.code, 0, "stderr={}", hit64.stderr);
    let hit64_v: Value = serde_json::from_str(&hit64.stdout).expect("valid 64B json");
    assert_eq!(hit64_v["meta"]["records_matched"], 1);
    assert_eq!(hit64_v["meta"]["skipped_bad_lines"], 2);

    // 零匹配返回退出码 0，仍展示构建前缀与过滤前坏行数
    let zero_txt = StatsCmd::new()
        .stats_dir(&build_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--all", "--build", "9.9.9+nope"])
        .run();
    assert_eq!(zero_txt.code, 0, "stderr={}", zero_txt.stderr);
    assert!(zero_txt.stdout.lines().next().unwrap_or("").ends_with(" | 构建前缀=9.9.9+nope"), "{}", zero_txt.stdout);
    assert!(zero_txt.stdout.contains("暂无匹配的调用统计记录。"), "{}", zero_txt.stdout);
    assert!(zero_txt.stdout.contains("已跳过损坏行 2 条"), "{}", zero_txt.stdout);

    // 全部为坏行的月文件也返回 0
    let corrupt_dir = root.join("all-corrupt");
    fs::create_dir_all(&corrupt_dir).unwrap();
    fs::write(corrupt_dir.join("calls-2026-12.jsonl"), b"bad-json\n{\"v\":99}\n").unwrap();
    let corrupt_out = StatsCmd::new().stats_dir(&corrupt_dir).args(["--all", "--json"]).run();
    assert_eq!(corrupt_out.code, 0, "stderr={}", corrupt_out.stderr);
    let cv: Value = serde_json::from_str(&corrupt_out.stdout).expect("valid json");
    assert_frozen_json_shape(&cv);
    assert_eq!(cv["meta"]["files_read"], 1);
    assert_eq!(cv["meta"]["records_matched"], 0);
    assert_eq!(cv["meta"]["skipped_bad_lines"], 2);

    // 3. 单个匹配月文件不可读返回退出码 1（情形 A：匹配名实为子目录；情形 B：独占打开拒绝共享读）
    let dir_as_file = root.join("dir-as-month");
    fs::create_dir_all(dir_as_file.join("calls-2026-12.jsonl")).unwrap();
    let out_dir_month = StatsCmd::new().stats_dir(&dir_as_file).arg("--all").run();
    assert_eq!(out_dir_month.code, 1, "directory named calls-YYYY-MM.jsonl must exit 1: {}", out_dir_month.stderr);
    assert!(!out_dir_month.stderr.trim().is_empty());

    let locked_dir = root.join("locked-month");
    fs::create_dir_all(&locked_dir).unwrap();
    let locked_month = locked_dir.join("calls-2026-12.jsonl");
    fs::write(&locked_month, b"").unwrap();
    // 以 share_mode(0) 独占打开月文件，使子进程只读打开触发 Windows 共享冲突
    let _exclusive_hold = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&locked_month)
        .expect("open month file with exclusive share_mode(0)");
    let out_locked = StatsCmd::new().stats_dir(&locked_dir).args(["--all", "--json"]).run();
    assert_eq!(out_locked.code, 1, "unreadable locked month file must exit 1: {}", out_locked.stderr);
    assert!(!out_locked.stderr.trim().is_empty());
}

/// `--days` UTC 日历日起点 `[today_utc - (N - 1)d 00:00:00Z, now]` 与 `--all` 窗口边界精确验证。
#[test]
fn stats_cli_utc_days_window_and_all_boundaries() {
    let root = temp_root("stats-cli-window");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let now_file = root.join("now.txt");
    fs::write(&now_file, "2026-12-13T15:30:00Z").unwrap();

    // 跨月文件：2026-11 有 1 条；2026-12 有 5 条覆盖 7 天边界、1 天边界、now 与未来 1 秒
    let nov = json!({"v":1,"ts":"2026-11-20T12:00:00Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":10});
    fs::write(stats_dir.join("calls-2026-11.jsonl"), format!("{nov}\n")).unwrap();

    let dec_lines = [
        json!({"v":1,"ts":"2026-12-06T23:59:59Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":11}),
        json!({"v":1,"ts":"2026-12-07T00:00:00Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":12}),
        json!({"v":1,"ts":"2026-12-13T00:00:00Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":13}),
        json!({"v":1,"ts":"2026-12-13T15:30:00Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":14}),
        json!({"v":1,"ts":"2026-12-13T15:30:01Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":15}),
    ];
    let dec_body = dec_lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(stats_dir.join("calls-2026-12.jsonl"), dec_body).unwrap();

    let run_q = |args: &[&str]| -> Value {
        let out = StatsCmd::new()
            .stats_dir(&stats_dir)
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
            .args(args.iter().copied())
            .arg("--json")
            .run();
        assert_eq!(out.code, 0, "args={args:?}, stderr={}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).expect("valid json");
        assert_frozen_json_shape(&v);
        v
    };

    // --days 1: [2026-12-13T00:00:00Z, 2026-12-13T15:30:00Z] -> 2 条
    let d1 = run_q(&["--days", "1"]);
    assert_eq!(d1["query"]["days"], 1);
    assert_eq!(d1["query"]["all"], false);
    assert_eq!(d1["query"]["since_utc"], "2026-12-13T00:00:00Z");
    assert_eq!(d1["query"]["until_utc"], "2026-12-13T15:30:00Z");
    assert_eq!(d1["meta"]["records_matched"], 2);

    // 默认（--days 7）: [2026-12-07T00:00:00Z, 2026-12-13T15:30:00Z] -> 3 条（排除 12-06T23:59:59Z 与 12-13T15:30:01Z）
    let d7 = run_q(&[]);
    assert_eq!(d7["query"]["days"], 7);
    assert_eq!(d7["query"]["since_utc"], "2026-12-07T00:00:00Z");
    assert_eq!(d7["meta"]["records_matched"], 3);

    // --days 30: [2026-11-14T00:00:00Z, 2026-12-13T15:30:00Z] -> 5 条（含 11-20 与 12-06，不含未来 1 秒）
    let d30 = run_q(&["--days", "30"]);
    assert_eq!(d30["query"]["since_utc"], "2026-11-14T00:00:00Z");
    assert_eq!(d30["meta"]["records_matched"], 5);

    // --all: 全部 6 条
    let all = run_q(&["--all"]);
    assert!(all["query"]["days"].is_null());
    assert_eq!(all["query"]["all"], true);
    assert!(all["query"]["since_utc"].is_null());
    assert_eq!(all["meta"]["files_read"], 2);
    assert_eq!(all["meta"]["records_matched"], 6);
}

/// 四段人类可读报表、--defects、--by-version、--show-context 与冻结 JSON 契约（含同秒倒序、编码扩张与零分母）。
#[test]
fn stats_cli_full_four_section_report_and_frozen_json_contract() {
    let root = temp_root("stats-cli-full-report");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let now_file = root.join("now.txt");
    fs::write(&now_file, "2026-12-13T18:00:00Z").unwrap();

    // 构造 16 条记录（含 12 条进入 defects：其中 3 条同秒 12:00:00Z 测同秒文件倒序，测默认摘录截断 10 条 vs --defects 完整展示）
    let mut lines: Vec<String> = Vec::new();
    let mut push = |v: Value| lines.push(serde_json::to_string(&v).unwrap());

    // 0: run_code ok，编码扩张 raw=100 -> returned=150（150%），helpers 3 条，helper_bytes=1000
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:00Z","build":"0.1.0+v2","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":100,"exec_ms":90,"queue_ms":10,"raw_bytes":100,"returned_bytes":150,
        "truncated":true,"spilled":true,"spill_truncated":true,"return_truncated":true,"clamped":["timeout_ms=170000"],
        "helpers":{"run":2,"pwsh":1,"bash":0,"non_zero":1,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
    }));
    // 1: run ok，exe=git
    push(json!({
        "v":1,"ts":"2026-12-13T10:01:00Z","build":"0.1.0+v2","tool":"run","outcome":"completed","blame":"ok",
        "total_ms":20,"exec_ms":18,"queue_ms":2,"raw_bytes":100,"returned_bytes":150,"exe":"git"
    }));
    // 2: unknown caller_misuse（无 exec_ms/queue_ms/raw_bytes）
    push(json!({
        "v":1,"ts":"2026-12-13T10:02:00Z","build":"0.1.0+v1","tool":"unknown","outcome":"unknown_tool",
        "blame":"caller_misuse","error_code":"unknown_tool","stage":"mcp_parse","total_ms":3
    }));
    // 3: run_code caller_code_error
    push(json!({
        "v":1,"ts":"2026-12-13T10:03:00Z","build":"0.1.0+v1","tool":"run_code","outcome":"failed",
        "blame":"caller_code_error","error_code":"user_runtime_error","stage":"runtime_exec","total_ms":40,
        "exec_ms":35,"queue_ms":5,"returned_bytes":50,
        "helpers":{"run":0,"pwsh":0,"bash":1,"non_zero":0,"spawn_error":1,"timed_out":1,"truncated":1,"helper_bytes":0}
    }));
    // 4..=12: 9 条早期 env_setup / workload_limit + aux 缺陷（使总缺陷达到 12 条，验证默认摘录上限 10 条）
    for i in 0..9u64 {
        push(json!({
            "v":1,"ts":format!("2026-12-13T11:00:{i:02}Z"),"build":"0.1.0+v1","tool":"run","outcome":"failed",
            "blame":"env_setup","error_code":"pwsh_not_found","stage":"spawn","total_ms":50 + i,"exe":"git"
        }));
    }
    // 13..=15: 3 条完全同秒（12:00:00Z）缺陷，验证按文件出现顺序倒序：seq15 -> seq14 -> seq13
    push(json!({
        "v":1,"ts":"2026-12-13T12:00:00Z","build":"0.1.0+v2","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":80,"unclean":true,"cwd_name":"SECRET_HIST_CWD","error_head":"SECRET_HIST_ERR","input_preview":"SECRET_HIST_IN"
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T12:00:00Z","build":"0.1.0+v2","tool":"run","outcome":"failed","blame":"plugin_defect",
        "error_code":"meta_corrupt","stage":"meta_read","confidence":"confirmed","total_ms":300,"exe":"rg",
        "error_truncated":true,"spill_failed":true,"job_release_failed":true,"pump_io_error":true
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T12:00:00Z","build":"0.1.0+v2","tool":"run","outcome":"timeout","blame":"workload_limit",
        "error_code":"timeout","stage":"pump","total_ms":500,"exe":"other","unclean":true
    }));
    // 追加 2 条坏行验证跳过坏行提示
    lines.push("corrupt-line-1".into());
    lines.push("{\"v\":99,\"ts\":\"2026-12-13T12:00:00Z\"}".into());
    fs::write(stats_dir.join("calls-2026-12.jsonl"), lines.join("\n") + "\n").unwrap();

    // 1. 默认四段人类可读文本报表（不含 --show-context，绝不回显历史上下文）
    let def_txt =
        StatsCmd::new().stats_dir(&stats_dir).env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy()).run();
    assert_eq!(def_txt.code, 0, "stderr={}", def_txt.stderr);
    for needle in [
        "【1. 效果总览】",
        "【2. 错误归因漏斗】",
        "【3. 高频错误热点与热点命令】",
        "【4. 近期疑似插件/环境问题摘录】",
        "总调用：16（run_code=3, run=12, unknown=1）",
        "平均合并子命令=2.00（样本=2）",
        "run=2, pwsh=1, bash=1, non_zero=1, spawn_error=1, timed_out=1, truncated=1",
        "returned=300 B / raw=200 B（比例=150.0%，样本=2）",
        "helper_bytes=1000 B -> returned_bytes=200 B（比例=20.0%，样本=2）",
        "truncated=1, error_truncated=1, spilled=1, spill_truncated=1, spill_failed=1, return_truncated=1",
        "confirmed=1, suspect=0",
        "unclean=2, spill_failed=1, job_release_failed=1, pump_io_error=1, clamped=1",
        "env_setup / pwsh_not_found: 9",
        "caller_code_error / user_runtime_error (legacy): 1",
        "git: 10",
        "共 11 条，展示最近 10 条（使用 --defects 查看完整列表）",
        "另含 1 条仅带 unclean 标志的 ok 记录（使用 --defects 查看完整明细）",
        "已跳过损坏行 2 条",
    ] {
        assert!(def_txt.stdout.contains(needle), "missing {needle:?} in default text:\n{}", def_txt.stdout);
    }
    for secret in ["SECRET_HIST_CWD", "SECRET_HIST_ERR", "SECRET_HIST_IN"] {
        assert!(!def_txt.stdout.contains(secret), "default report leaked history context {secret}");
    }

    // 2. --defects 文本模式展示全部 12 条，且仅 --show-context 时回显历史上下文
    let defects_txt = StatsCmd::new()
        .stats_dir(&stats_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--defects", "--by-version", "--show-context"])
        .run();
    assert_eq!(defects_txt.code, 0, "stderr={}", defects_txt.stderr);
    assert!(defects_txt.stdout.contains("按构建版本对比（--by-version）"), "{}", defects_txt.stdout);
    assert!(defects_txt.stdout.contains("缺陷明细（--defects，共 12 条，展示前 12 条）"), "{}", defects_txt.stdout);
    assert!(defects_txt.stdout.contains("SECRET_HIST_CWD"));
    assert!(defects_txt.stdout.contains("SECRET_HIST_ERR"));
    assert!(defects_txt.stdout.contains("SECRET_HIST_IN"));

    // 3. 冻结 JSON 契约：多参数组合均输出同形状顶层 9 键，验证同秒倒序与 defects 截断上限
    let j_default: Value = serde_json::from_str(
        &StatsCmd::new()
            .stats_dir(&stats_dir)
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
            .arg("--json")
            .run()
            .stdout,
    )
    .expect("valid default json");
    assert_frozen_json_shape(&j_default);
    assert_eq!(j_default["by_version"], json!([]));
    assert_eq!(j_default["defects"].as_array().unwrap().len(), 10, "default json caps defects at min(limit, 10)");
    // 前 3 条均为 12:00:00Z，顺序必须为 seq15(timeout) -> seq14(meta_corrupt) -> seq13(ok+unclean)
    assert_eq!(j_default["defects"][0]["error_code"], "timeout");
    assert_eq!(j_default["defects"][1]["error_code"], "meta_corrupt");
    assert_eq!(j_default["defects"][1]["spill_failed"], true);
    assert_eq!(j_default["defects"][2]["blame"], "ok");
    assert_eq!(j_default["defects"][2]["unclean"], true);
    assert!(j_default["defects"][2].get("cwd_name").is_none(), "history context must be stripped without flag");

    let j_all_combo: Value = serde_json::from_str(
        &StatsCmd::new()
            .stats_dir(&stats_dir)
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
            .args(["--all", "--defects", "--by-version", "--show-context", "--limit", "20", "--json"])
            .run()
            .stdout,
    )
    .expect("valid combo json");
    assert_frozen_json_shape(&j_all_combo);
    assert_eq!(j_all_combo["query"]["show_context"], true);
    assert_eq!(j_all_combo["by_version"].as_array().unwrap().len(), 2);
    assert_eq!(j_all_combo["defects"].as_array().unwrap().len(), 12);
    assert_eq!(j_all_combo["defects"][2]["cwd_name"], "SECRET_HIST_CWD");
    assert_eq!(j_all_combo["summary"]["render_bytes"]["ratio"], 1.5);
    assert_eq!(j_all_combo["summary"]["helper_filter"]["ratio"], 0.2);

    // 4. 零分母 raw_bytes == 0：文本显示 '-'，JSON ratio 为 null
    let zero_dir = root.join("zero-raw");
    fs::create_dir_all(&zero_dir).unwrap();
    let zero_rec = json!({
        "v":1,"ts":"2026-12-13T17:00:00Z","build":"0.1.0","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":15,"raw_bytes":0,"returned_bytes":11
    });
    fs::write(zero_dir.join("calls-2026-12.jsonl"), format!("{zero_rec}\n")).unwrap();
    let z_txt =
        StatsCmd::new().stats_dir(&zero_dir).env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy()).run();
    assert_eq!(z_txt.code, 0, "stderr={}", z_txt.stderr);
    assert!(z_txt.stdout.contains("returned=11 B / raw=0 B（比例=-，样本=1）"), "{}", z_txt.stdout);
    assert!(!z_txt.stdout.contains("run 非零退出"), "run_calls == 0 must omit run_exited suffix:\n{}", z_txt.stdout);
    let z_json: Value = serde_json::from_str(
        &StatsCmd::new()
            .stats_dir(&zero_dir)
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
            .arg("--json")
            .run()
            .stdout,
    )
    .expect("valid zero json");
    assert_frozen_json_shape(&z_json);
    assert!(z_json["summary"]["render_bytes"]["ratio"].is_null());
    assert_eq!(z_json["summary"]["run_exited_calls"], 0);

    // 5. run 非零退出（tool=run && outcome=exited）：仅计 run，百分比分母为 run_calls
    let run_exit_dir = root.join("run-exited");
    fs::create_dir_all(&run_exit_dir).unwrap();
    let run_exit_lines = [
        json!({"v":1,"ts":"2026-12-13T17:10:00Z","build":"0.2.0","tool":"run","outcome":"exited","blame":"ok","total_ms":12,"exe":"rg"}),
        json!({"v":1,"ts":"2026-12-13T17:10:01Z","build":"0.2.0","tool":"run","outcome":"completed","blame":"ok","total_ms":10,"exe":"git"}),
        json!({"v":1,"ts":"2026-12-13T17:10:02Z","build":"0.2.0","tool":"run_code","outcome":"exited","blame":"ok","total_ms":15}),
    ];
    let run_exit_body =
        run_exit_lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(run_exit_dir.join("calls-2026-12.jsonl"), run_exit_body).unwrap();
    let re_txt =
        StatsCmd::new().stats_dir(&run_exit_dir).env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy()).run();
    assert_eq!(re_txt.code, 0, "stderr={}", re_txt.stderr);
    assert!(
        re_txt
            .stdout
            .contains("  总调用：3（run_code=1, run=2, unknown=0） | 正常率：100.0% | run 非零退出：1（50.0%）\n"),
        "{}",
        re_txt.stdout
    );
    let re_json: Value = serde_json::from_str(
        &StatsCmd::new()
            .stats_dir(&run_exit_dir)
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
            .arg("--json")
            .run()
            .stdout,
    )
    .expect("valid run-exited json");
    assert_frozen_json_shape(&re_json);
    assert_eq!(re_json["summary"]["run_calls"], 2);
    assert_eq!(re_json["summary"]["run_exited_calls"], 1);

    // 6. top_errors (legacy)、缺陷 error_subcode 透出/省略、caller_only_unclean 先过滤再截断、双噪音独立两行与两种 JSON 视图
    let noise_dir = root.join("caller-unclean-and-subcode");
    fs::create_dir_all(&noise_dir).unwrap();
    let mut n_lines: Vec<String> = Vec::new();
    // 11 条较早真实 env_setup 缺陷
    for i in 0..11u64 {
        n_lines.push(
            serde_json::to_string(&json!({
                "v":1,"ts":format!("2026-12-13T16:00:{i:02}Z"),"build":"0.2.0","tool":"run","outcome":"failed",
                "blame":"env_setup","error_code":"pwsh_not_found","stage":"spawn","total_ms":20,"exe":"git"
            }))
            .unwrap(),
        );
    }
    // 1 条带 spill_failed 的 caller_code_error（非纯 unclean，须保留在默认第 4 节；无 error_subcode -> top_errors 标 (legacy)）
    n_lines.push(
        serde_json::to_string(&json!({
            "v":1,"ts":"2026-12-13T16:01:00Z","build":"0.2.0","tool":"run_code","outcome":"failed",
            "blame":"caller_code_error","error_code":"user_runtime_error","stage":"runtime_exec",
            "total_ms":30,"unclean":true,"spill_failed":true
        }))
        .unwrap(),
    );
    // 2 条较新 ok + only unclean
    for i in 0..2u64 {
        n_lines.push(
            serde_json::to_string(&json!({
                "v":1,"ts":format!("2026-12-13T16:02:{i:02}Z"),"build":"0.2.0","tool":"run_code","outcome":"completed",
                "blame":"ok","total_ms":40,"unclean":true
            }))
            .unwrap(),
        );
    }
    // 10 条最新 caller_code_error + only unclean（带 error_subcode=thrown_error）+ 1 条 caller_misuse + only unclean（无子码）
    for i in 0..10u64 {
        n_lines.push(
            serde_json::to_string(&json!({
                "v":1,"ts":format!("2026-12-13T16:03:{i:02}Z"),"build":"0.2.0","tool":"run_code","outcome":"failed",
                "blame":"caller_code_error","error_code":"user_runtime_error","error_subcode":"thrown_error",
                "stage":"runtime_exec","total_ms":50,"unclean":true
            }))
            .unwrap(),
        );
    }
    n_lines.push(
        serde_json::to_string(&json!({
            "v":1,"ts":"2026-12-13T16:03:59Z","build":"0.2.0","tool":"run_code","outcome":"invalid_params",
            "blame":"caller_misuse","error_code":"invalid_params","stage":"mcp_parse","total_ms":5,"unclean":true
        }))
        .unwrap(),
    );
    fs::write(noise_dir.join("calls-2026-12.jsonl"), n_lines.join("\n") + "\n").unwrap();

    // 默认文本：先滤 2 条 ok 与 11 条 caller 噪音再按 min(limit, 10) 截断（12 条真实缺陷展示 10 条），节末独立两行
    let n_def_txt = StatsCmd::new()
        .stats_dir(&noise_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--all", "--limit", "20"])
        .run();
    assert_eq!(n_def_txt.code, 0, "stderr={}", n_def_txt.stderr);
    for needle in [
        "    - caller_code_error / user_runtime_error (thrown_error): 10\n",
        "    - caller_code_error / user_runtime_error (legacy): 1\n",
        "  共 12 条，展示最近 10 条（使用 --defects 查看完整列表）：\n",
        "| caller_code_error | user_runtime_error | stage=runtime_exec | aux=unclean,spill_failed\n",
        "  另含 2 条仅带 unclean 标志的 ok 记录（使用 --defects 查看完整明细）\n  另含 11 条仅带 unclean 标志的调用方错误记录（使用 --defects 查看完整明细）\n",
    ] {
        assert!(n_def_txt.stdout.contains(needle), "missing {needle:?} in:\n{}", n_def_txt.stdout);
    }
    assert!(!n_def_txt.stdout.contains("[ok_unclean]") && !n_def_txt.stdout.contains("[caller_unclean]"));

    // --defects 文本：展示全部 25 条，标注 [caller_unclean] 与 [ok_unclean]，并渲染 error_subcode
    let n_all_txt = StatsCmd::new()
        .stats_dir(&noise_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--all", "--defects", "--limit", "30"])
        .run();
    assert_eq!(n_all_txt.code, 0, "stderr={}", n_all_txt.stderr);
    assert!(n_all_txt.stdout.contains("缺陷明细（--defects，共 25 条，展示前 25 条）"), "{}", n_all_txt.stdout);
    assert!(n_all_txt.stdout.contains(
        "| caller_code_error [caller_unclean] | user_runtime_error (thrown_error) | stage=runtime_exec | aux=unclean\n"
    ));
    assert!(
        n_all_txt
            .stdout
            .contains("| caller_misuse [caller_unclean] | invalid_params | stage=mcp_parse | aux=unclean\n")
    );
    assert!(n_all_txt.stdout.contains("| ok [ok_unclean] | - | aux=unclean\n"));
    assert!(!n_all_txt.stdout.contains("另含"));

    // 默认 --json（上限 min(limit, 10)）与 --json --defects（上限 limit）：不过滤、不带文本标注、按需输出/省略 error_subcode
    let n_json_def: Value = serde_json::from_str(
        &StatsCmd::new()
            .stats_dir(&noise_dir)
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
            .args(["--all", "--limit", "20", "--json"])
            .run()
            .stdout,
    )
    .expect("valid default noise json");
    assert_frozen_json_shape(&n_json_def);
    let defs10 = n_json_def["defects"].as_array().unwrap();
    assert_eq!(defs10.len(), 10);
    assert_eq!(defs10[0]["blame"], "caller_misuse");
    assert!(defs10[0].get("error_subcode").is_none());
    assert_eq!(defs10[1]["blame"], "caller_code_error");
    assert_eq!(defs10[1]["error_subcode"], "thrown_error");
    // top_errors 中旧版 user_runtime_error 省略 error_subcode 键
    let top_errs = n_json_def["top_errors"].as_array().unwrap();
    let legacy_err = top_errs.iter().find(|e| e["error_code"] == "user_runtime_error" && e["count"] == 1).unwrap();
    assert!(legacy_err.get("error_subcode").is_none(), "legacy top_errors entry must omit error_subcode: {legacy_err}");
    assert!(!n_json_def.to_string().contains("caller_unclean") && !n_json_def.to_string().contains("ok_unclean"));

    let n_json_all: Value = serde_json::from_str(
        &StatsCmd::new()
            .stats_dir(&noise_dir)
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
            .args(["--all", "--defects", "--limit", "20", "--json"])
            .run()
            .stdout,
    )
    .expect("valid defects noise json");
    assert_frozen_json_shape(&n_json_all);
    assert_eq!(n_json_all["defects"].as_array().unwrap().len(), 20);
    assert!(!n_json_all.to_string().contains("caller_unclean") && !n_json_all.to_string().contains("ok_unclean"));
}

/// 独立同机性能对照验收（不改 `tests/accept_perf.rs` 与 `perf/baseline.json`）：
/// 交替采样对比“关闭统计（AGY_PTC_STATS=0）”与“开启统计（真实落盘并校验全部样本）”的端到端 P95 延迟，
/// 验收：开启组 P95 增量 ≤ max(5 ms, 关闭组 P95 的 10%)。
/// 与 `tests/accept_perf.rs` 一样由 `AGY_PTC_TEST_PERF` 门控：设为 `1` 或 `record` 时才跑，否则打印 `SKIPPED:` 后返回。
#[test]
fn stats_enabled_vs_disabled_p95_overhead_within_budget() {
    let mode = std::env::var("AGY_PTC_TEST_PERF").unwrap_or_default();
    if mode != "1" && mode != "record" {
        eprintln!("SKIPPED: 统计开关 A/B 的 P95 对照（设 AGY_PTC_TEST_PERF=1 运行）");
        return;
    }
    const WARMUP: usize = 3;
    const SAMPLES: usize = 20;

    let root = temp_root("stats-perf-ab");
    let off_dir = root.join("stats-off");
    let on_dir = root.join("stats-on");

    let mut off_client = Client::connect_with(
        Handshake::Discover,
        Spawn::default().env("AGY_PTC_STATS", "0").env("AGY_PTC_TEST_STATS_DIR", off_dir.to_string_lossy()),
    );
    let mut on_client = Client::connect_with(
        Handshake::Discover,
        Spawn::default().env("AGY_PTC_TEST_STATS_DIR", on_dir.to_string_lossy()),
    );

    let cwd = common::repo_root().to_string_lossy().into_owned();
    let invoke = |c: &mut Client| -> f64 {
        let t0 = Instant::now();
        let (text, is_err) =
            text_of(&c.call("run_code", json!({ "code": r#"return "ok""#, "cwd": cwd }), Duration::from_secs(30)));
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(!is_err && text == "ok", "unexpected run_code result: is_err={is_err} text={text:?}");
        elapsed
    };

    for _ in 0..WARMUP {
        invoke(&mut off_client);
        invoke(&mut on_client);
    }

    let mut off_ms = Vec::with_capacity(SAMPLES);
    let mut on_ms = Vec::with_capacity(SAMPLES);
    // 交替采样抵消同机先后时序漂移
    for i in 0..SAMPLES {
        if i % 2 == 0 {
            off_ms.push(invoke(&mut off_client));
            on_ms.push(invoke(&mut on_client));
        } else {
            on_ms.push(invoke(&mut on_client));
            off_ms.push(invoke(&mut off_client));
        }
    }

    let (_, off_natural) = off_client.shutdown_graceful(Duration::from_secs(5));
    let (_, on_natural) = on_client.shutdown_graceful(Duration::from_secs(5));
    assert!(off_natural && on_natural, "both MCP servers must exit cleanly");

    // 验证关闭组零落盘，开启组全部样本（WARMUP + SAMPLES）均已落盘
    assert!(!off_dir.exists(), "disabled stats group must not create stats directory");
    let flushed = read_all_jsonl(&on_dir);
    assert_eq!(flushed.len(), WARMUP + SAMPLES, "enabled stats group must flush every sample to disk");

    off_ms.sort_by(f64::total_cmp);
    on_ms.sort_by(f64::total_cmp);
    let off_p50 = percentile_f64(&off_ms, 50.0);
    let off_p95 = percentile_f64(&off_ms, 95.0);
    let on_p50 = percentile_f64(&on_ms, 50.0);
    let on_p95 = percentile_f64(&on_ms, 95.0);
    let delta_p95 = on_p95 - off_p95;
    let budget = (off_p95 * 0.10).max(5.0);

    eprintln!(
        "stats A/B perf ({} samples, profile={}): off(p50={off_p50:.1}ms, p95={off_p95:.1}ms) vs on(p50={on_p50:.1}ms, p95={on_p95:.1}ms), delta_p95={delta_p95:+.1}ms, budget={budget:.1}ms",
        SAMPLES,
        if cfg!(debug_assertions) { "debug" } else { "release" }
    );
    assert!(
        delta_p95 <= budget,
        "开启统计 P95 增量超标：on_p95={on_p95:.1}ms - off_p95={off_p95:.1}ms = {delta_p95:.1}ms > 预算 {budget:.1}ms"
    );
}

/// 锁竞争下取消杀树时限不回归验收：
/// 预先独占持有 `.write.lock` 且并发上限为 1，取消多级进程树时必须在 3 秒内杀净整棵树并立即释放槽位，
/// 后续调用畅通；释放锁后下一条统计正常落盘。
#[test]
fn lock_contention_does_not_regress_cancel_kill_tree_deadline() {
    let root = temp_root("stats-lock-cancel-tree");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();

    // 预持 .write.lock 排他锁，迫使后台写入线程遭遇写锁竞争
    let lock_path = stats_dir.join(".write.lock");
    let lock_file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path).unwrap();
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    let locked = unsafe {
        LockFileEx(
            lock_file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut ov,
        )
    };
    assert_ne!(locked, 0, "failed to acquire .write.lock");

    // 构造 4 节点进程树（node + child + grandchild + detached）
    let tree_dir = root.join("tree");
    fs::create_dir_all(&tree_dir).unwrap();
    let sleeper = tree_dir.join("sleeper.cjs");
    fs::write(
        &sleeper,
        "require('fs').writeFileSync(process.argv[2], String(process.pid)); setTimeout(() => {}, 60000);\n",
    )
    .unwrap();
    let pid_files: Vec<PathBuf> =
        ["node", "child", "grandchild", "detached"].iter().map(|n| tree_dir.join(format!("{n}.pid"))).collect();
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
        cp.spawn(node, [sleeper, {f3}], {{ ...opts, detached: true }}).unref();
        await new Promise((r) => setTimeout(r, 60000));
        "#,
        sleeper = path_js(&sleeper),
        f0 = path_js(&pid_files[0]),
        f1 = path_js(&pid_files[1]),
        f2 = path_js(&pid_files[2]),
        f3 = path_js(&pid_files[3]),
    );

    let mut c = Client::connect_with(
        Handshake::Discover,
        Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()).env("AGY_PTC_MAX_CONCURRENCY", "1"),
    );

    let cancel_id = c.alloc_id();
    c.send_call(cancel_id, "run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
    assert!(
        wait_until(Duration::from_secs(20), || pid_files.iter().all(|f| pid_in(f).is_some())),
        "process tree did not finish spawning"
    );
    let procs: Vec<Tracked> = pid_files
        .iter()
        .map(|f| {
            let pid = pid_in(f).unwrap();
            Tracked::open(pid).unwrap_or_else(|| panic!("pid {pid} ({}) not running", f.display()))
        })
        .collect();
    assert!(procs.iter().all(|p| p.alive()), "some tree process exited before cancel");

    // 在锁竞争下取消：整棵树必须在 3 秒内杀净
    let t_cancel = Instant::now();
    c.cancel(cancel_id);
    assert!(
        wait_until(Duration::from_secs(3), || procs.iter().all(|p| !p.alive())),
        "lock contention regressed cancel kill-tree deadline (elapsed {:?}); survivors: {:?}",
        t_cancel.elapsed(),
        procs.iter().filter(|p| p.alive()).map(|p| p.pid).collect::<Vec<_>>()
    );
    let kill_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
    eprintln!("cancel kill-tree under lock contention: {kill_ms:.1}ms (limit 3000ms)");

    // 并发上限为 1，紧接着发起的新调用在持锁状态下必须立刻拿到槽位并返回
    let (txt, is_err) = c.run_code("return 'slot-free'");
    assert!(!is_err && txt == "slot-free", "follow-up call failed under lock contention: {txt}");

    // 释放锁后再发起一条调用，验证统计正常恢复落盘
    let mut ov_unlock: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        UnlockFileEx(lock_file.as_raw_handle() as _, 0, u32::MAX, u32::MAX, &mut ov_unlock);
    }
    drop(lock_file);

    let (txt2, is_err2) = c.run_code("return 'post-unlock'");
    assert!(!is_err2 && txt2 == "post-unlock");
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural, "server must flush and exit naturally");

    let recs = read_all_jsonl(&stats_dir);
    assert!(
        !recs.is_empty() && recs.last().is_some_and(|r| r["tool"] == "run_code" && r["blame"] == "ok"),
        "post-unlock record must land cleanly: {recs:#?}"
    );
}

/// 切片 1：验证 `summary.helpers` 新增 9 键（显式 `ok_samples`/`active_samples` 恒等式、820 离群点稳健 P50、
/// 单命令疑似透传 85%/115% 的 `u128` 整数边界、单 `pwsh()` / fs 扩展 / `failed` / `timeout` 排除）。
#[test]
fn stats_cli_structured_helpers_and_passthrough_boundaries() {
    let root = temp_root("stats-helpers-structure");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();

    let mut lines: Vec<String> = Vec::new();
    let mut push = |v: Value| lines.push(serde_json::to_string(&v).unwrap());

    // 4 条 0-helper 成功 run_code（计入 zero_helper，不计入 active_samples）
    for i in 0..4u64 {
        push(json!({
            "v":1,"ts":format!("2026-12-13T10:00:{i:02}Z"),"build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":100,"returned_bytes":100,
            "helpers":{"run":0,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":0}
        }));
    }

    // 4 条大整数（10^18，乘 100 超出 u64::MAX）精确验证 85% / 115% 的 u128 边界：
    // 精确 85%（透传 #1）、略低于 85%（否）、exited 且精确 115%（透传 #2）、略高于 115%（否）
    let big_helper: u64 = 1_000_000_000_000_000_000;
    for (idx, (outcome, raw)) in [
        ("completed", 850_000_000_000_000_000u64),
        ("completed", 849_999_999_999_999_999u64),
        ("exited", 1_150_000_000_000_000_000u64),
        ("completed", 1_150_000_000_000_000_001u64),
    ]
    .into_iter()
    .enumerate()
    {
        push(json!({
            "v":1,"ts":format!("2026-12-13T10:01:{idx:02}Z"),"build":"0.1.0+t02","tool":"run_code","outcome":outcome,"blame":"ok",
            "total_ms":20,"raw_bytes":raw,"returned_bytes":200,
            "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":big_helper}
        }));
    }

    // 4 条非透传单 helper 边界：单 pwsh()、fs 扩展（200%）、helper_bytes == 0、缺失 raw_bytes
    push(json!({
        "v":1,"ts":"2026-12-13T10:02:00Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":20,"raw_bytes":1000,"returned_bytes":1000,
        "helpers":{"run":0,"pwsh":1,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T10:02:01Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":20,"raw_bytes":2000,"returned_bytes":2000,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T10:02:02Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":20,"raw_bytes":0,"returned_bytes":0,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":0}
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T10:02:03Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":20,"returned_bytes":1000,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
    }));

    // 9 条 multi-helper：7 条 run=2、1 条 run=3+pwsh=1(共 4)、1 条 820 子命令极端离群点
    for i in 0..7u64 {
        push(json!({
            "v":1,"ts":format!("2026-12-13T10:03:{i:02}Z"),"build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":30,"raw_bytes":500,"returned_bytes":500,
            "helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":2000}
        }));
    }
    push(json!({
        "v":1,"ts":"2026-12-13T10:03:10Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":40,"raw_bytes":800,"returned_bytes":800,
        "helpers":{"run":3,"pwsh":1,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":4000}
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T10:03:11Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":500,"raw_bytes":199,"returned_bytes":199,
        "helpers":{"run":820,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":5939173}
    }));

    // 干扰记录：failed 带 helpers（计入既有全量 samples，但不计入 ok_samples 或透传）、timeout、run
    push(json!({
        "v":1,"ts":"2026-12-13T10:04:00Z","build":"0.1.0+t02","tool":"run_code","outcome":"failed","blame":"caller_code_error",
        "error_code":"user_runtime_error","total_ms":30,"raw_bytes":1000,"returned_bytes":1000,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T10:04:01Z","build":"0.1.0+t02","tool":"run_code","outcome":"timeout","blame":"workload_limit",
        "error_code":"timeout","stage":"pump","total_ms":120000
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T10:04:02Z","build":"0.1.0+t02","tool":"run","outcome":"completed","blame":"ok",
        "total_ms":15,"raw_bytes":50,"returned_bytes":50,"exe":"git"
    }));

    fs::write(stats_dir.join("calls-2026-12.jsonl"), lines.join("\n") + "\n").unwrap();

    let out = StatsCmd::new().stats_dir(&stats_dir).args(["--all", "--json"]).run();
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_frozen_json_shape(&v);

    let h = &v["summary"]["helpers"];
    // 既有全量口径：22 条带 helpers（含 failed），总子命令 847，均值被 820 离群点拉至 38.5
    assert_eq!(h["samples"], 22);
    assert_eq!(h["total"], 847);
    assert_eq!(h["avg_per_run_code"], 38.5);

    // 新增显式分母与恒等式：ok_samples = 21 = 4 + 8 + 9；active_samples = 17 = 8 + 9
    assert_eq!(h["ok_samples"], 21);
    assert_eq!(h["zero_helper"], 4);
    assert_eq!(h["single_helper"], 8);
    assert_eq!(h["multi_helper"], 9);
    assert_eq!(
        h["zero_helper"].as_u64().unwrap() + h["single_helper"].as_u64().unwrap() + h["multi_helper"].as_u64().unwrap(),
        h["ok_samples"].as_u64().unwrap()
    );
    assert_eq!(h["active_samples"], 17);
    assert_eq!(
        h["single_helper"].as_u64().unwrap() + h["multi_helper"].as_u64().unwrap(),
        h["active_samples"].as_u64().unwrap()
    );

    // 稳健 P50 不受 820 离群点放大：全量 ok_samples P50 = 1，有效 active_samples P50 = 2
    assert_eq!(h["p50_per_run_code"], 1);
    assert_eq!(h["active_p50_per_run_code"], 2);

    // 单命令疑似透传：仅精确 85% 与 exited 115% 共 2 条（缺失 code_lines 保持向后兼容），占比 2/21 = 0.0952
    assert_eq!(h["single_run_passthrough"], 2);
    assert_eq!(h["single_run_passthrough_ratio"], 0.0952);

    // 单命令疑似透传口径校准：code_lines <= 8 且无 stash 埋点才计入；带 stash 落盘记录仍独立归入 spill_sources.single_pass
    let cal_dir = root.join("passthrough-calibration");
    fs::create_dir_all(&cal_dir).unwrap();
    let cal_lines = [
        // 1. code_lines = 8（边界内，计入）
        json!({
            "v":1,"ts":"2026-12-13T10:10:00Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":1000,"returned_bytes":1000,"code_lines":8,
            "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
        }),
        // 2. code_lines = 9（超出 8 行阈值，排除）
        json!({
            "v":1,"ts":"2026-12-13T10:10:01Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":1000,"returned_bytes":1000,"code_lines":9,
            "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
        }),
        // 3. code_lines = 2 但带 stash 埋点且落盘：排除出 single_run_passthrough，仍计入 spill_sources.single_pass
        json!({
            "v":1,"ts":"2026-12-13T10:10:02Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":10000,"returned_bytes":2000,"spilled":true,"code_lines":2,
            "stash":{"writes":1,"reads":0,"hits":0,"deletes":0},
            "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":10000}
        }),
        // 4. 缺失 code_lines（旧记录/夹具兼容，计入）
        json!({
            "v":1,"ts":"2026-12-13T10:10:03Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":1000,"returned_bytes":1000,
            "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
        }),
    ];
    let cal_body = cal_lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(cal_dir.join("calls-2026-12.jsonl"), cal_body).unwrap();

    let cal_out = StatsCmd::new().stats_dir(&cal_dir).args(["--all", "--json"]).run();
    assert_eq!(cal_out.code, 0, "stderr={}", cal_out.stderr);
    let cv: Value = serde_json::from_str(&cal_out.stdout).expect("valid calibration json");
    assert_frozen_json_shape(&cv);
    assert_eq!(cv["summary"]["helpers"]["ok_samples"], 4);
    assert_eq!(cv["summary"]["helpers"]["single_run_passthrough"], 2);
    assert_eq!(cv["summary"]["helpers"]["single_run_passthrough_ratio"], 0.5);
    assert_eq!(cv["summary"]["output_flags"]["spilled"], 1);
    assert_eq!(cv["summary"]["output_flags"]["spill_sources"]["single_pass"], 1);

    // 多命令单槽峰值比例黑盒边界：含 peak == 0、spawn_error 扣除、槽内启动失败峰值=2 反例、不变量与零样本为 null
    let conc_dir = root.join("multi-concurrency-serial");
    fs::create_dir_all(&conc_dir).unwrap();
    let conc_lines = [
        // 1. 合格多命令串行（completed，run=2, peak=1）
        json!({
            "v":1,"ts":"2026-12-13T10:20:00Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":50,"helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":200,"queued":0,"peak_concurrency":1}
        }),
        // 2. 合格多命令串行（exited，run=2+pwsh=1, spawn_error=1 => 有效 2，peak=1）
        json!({
            "v":1,"ts":"2026-12-13T10:20:01Z","build":"0.2.0","tool":"run_code","outcome":"exited","blame":"ok",
            "total_ms":60,"helpers":{"run":2,"pwsh":1,"bash":0,"non_zero":1,"spawn_error":1,"timed_out":0,"truncated":0,"helper_bytes":200,"queued":0,"peak_concurrency":1}
        }),
        // 3. 槽内启动失败反例（run=3, spawn_error=1 => 有效 2，peak=2 => 合格并发，不算串行）
        json!({
            "v":1,"ts":"2026-12-13T10:20:02Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":40,"helpers":{"run":3,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":1,"timed_out":0,"truncated":0,"helper_bytes":300,"queued":1,"peak_concurrency":2}
        }),
        // 4. peak == 0 排除出 multi_concurrency_samples（仍计入 concurrency_samples 与 multi_helper）
        json!({
            "v":1,"ts":"2026-12-13T10:20:03Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":100,"queued":0,"peak_concurrency":0}
        }),
        // 5. spawn_error 扣除后仅剩 1 条子命令（2 - 1 < 2），排除
        json!({
            "v":1,"ts":"2026-12-13T10:20:04Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":15,"helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":1,"timed_out":0,"truncated":0,"helper_bytes":100,"queued":0,"peak_concurrency":1}
        }),
        // 6. 非 ok outcome（failed）排除
        json!({
            "v":1,"ts":"2026-12-13T10:20:05Z","build":"0.2.0","tool":"run_code","outcome":"failed","blame":"caller_code_error",
            "error_code":"user_runtime_error","total_ms":20,"helpers":{"run":3,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":100,"queued":0,"peak_concurrency":1}
        }),
        // 7. 缺 queued 字段，排除出 concurrency_samples 与 multi_concurrency_samples
        json!({
            "v":1,"ts":"2026-12-13T10:20:06Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":20,"helpers":{"run":3,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":100,"peak_concurrency":1}
        }),
    ];
    let conc_body = conc_lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(conc_dir.join("calls-2026-12.jsonl"), conc_body).unwrap();

    let conc_json_out = StatsCmd::new().stats_dir(&conc_dir).args(["--all", "--json"]).run();
    assert_eq!(conc_json_out.code, 0, "stderr={}", conc_json_out.stderr);
    let cj: Value = serde_json::from_str(&conc_json_out.stdout).expect("valid conc json");
    assert_frozen_json_shape(&cj);
    let ch = &cj["summary"]["helpers"];
    assert_eq!(ch["concurrency_samples"], 6);
    assert_eq!(ch["multi_helper"], 6);
    assert_eq!(ch["multi_concurrency_samples"], 3);
    assert_eq!(ch["serial_multi_calls"], 2);
    assert_eq!(ch["serial_multi_ratio"], 0.6667);
    let s_calls = ch["serial_multi_calls"].as_u64().unwrap();
    let m_samples = ch["multi_concurrency_samples"].as_u64().unwrap();
    let m_helper = ch["multi_helper"].as_u64().unwrap();
    let c_samples = ch["concurrency_samples"].as_u64().unwrap();
    assert!(s_calls <= m_samples && m_samples <= m_helper.min(c_samples), "invariant violated: {ch}");

    let conc_txt_out = StatsCmd::new().stats_dir(&conc_dir).arg("--all").run();
    assert_eq!(conc_txt_out.code, 0, "stderr={}", conc_txt_out.stderr);
    assert!(
        conc_txt_out
            .stdout
            .contains("子命令并发（样本=6）：有排队的调用=1，排队子命令=1，峰值并发=2 | 多命令串行=2/3（66.7%）\n"),
        "{}",
        conc_txt_out.stdout
    );

    // 零合格多命令并发样本：JSON serial_multi_ratio 为 null，文本保持原格式零变化
    let zero_multi_dir = root.join("zero-multi-concurrency");
    fs::create_dir_all(&zero_multi_dir).unwrap();
    let zm_line = json!({
        "v":1,"ts":"2026-12-13T10:30:00Z","build":"0.2.0","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":100,"queued":0,"peak_concurrency":1}
    });
    fs::write(zero_multi_dir.join("calls-2026-12.jsonl"), format!("{zm_line}\n")).unwrap();
    let zm_json: Value =
        serde_json::from_str(&StatsCmd::new().stats_dir(&zero_multi_dir).args(["--all", "--json"]).run().stdout)
            .expect("valid zm json");
    assert_frozen_json_shape(&zm_json);
    assert_eq!(zm_json["summary"]["helpers"]["multi_concurrency_samples"], 0);
    assert_eq!(zm_json["summary"]["helpers"]["serial_multi_calls"], 0);
    assert!(zm_json["summary"]["helpers"]["serial_multi_ratio"].is_null());
    let zm_txt = StatsCmd::new().stats_dir(&zero_multi_dir).arg("--all").run();
    assert!(
        zm_txt.stdout.contains("子命令并发（样本=1）：有排队的调用=0，排队子命令=0，峰值并发=1\n"),
        "{}",
        zm_txt.stdout
    );
    assert!(!zm_txt.stdout.contains("多命令串行="), "{}", zm_txt.stdout);
}

/// 切片 2：验证 `summary.helper_filter` 新增 10 键（严格 `filter_eligible` 三段流水、缺失 `returned_bytes`
/// 配对样本口径、逐次 `raw/helper` P50、十进制 `50_000` B 与 `< 80%` 的 `u128` 边界、以及既有 4 键零回归）。
#[test]
fn stats_cli_helper_filter_eligible_pipeline_and_50kb_boundaries() {
    let root = temp_root("stats-helper-filter-eligible");
    let stats_a = root.join("case-a");
    fs::create_dir_all(&stats_a).unwrap();

    let mut lines: Vec<String> = Vec::new();
    let mut push = |v: Value| lines.push(serde_json::to_string(&v).unwrap());

    // e1: helper=49_999（严格低于 50_000 不计入 large_helper_50kb），raw/helper ≈ 0.2000
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:00Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"raw_bytes":10000,"returned_bytes":5000,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":49999}
    }));
    // e2: helper=50_000（命中 >= 50_000），raw=39_999（严格 < 80% 命中 compressed）
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:01Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"raw_bytes":39999,"returned_bytes":8000,
        "helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":50000}
    }));
    // e3: exited + helper=50_000 + raw=40_000（精确 80% 不计入 < 80%），且缺失 returned_bytes（不计入配对分子/分母）
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:02Z","build":"0.1.0+t02","tool":"run_code","outcome":"exited","blame":"ok",
        "total_ms":10,"raw_bytes":40000,
        "helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":1,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":50000}
    }));
    // e4: helper=100_000, raw=100_460（逐次 ratio = 1.0046，排第 4/7 恰好是 P50）
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:03Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"raw_bytes":100460,"returned_bytes":8800,
        "helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":100000}
    }));
    // e5: helper=200_000, raw=300_000 (1.5)
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:04Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"raw_bytes":300000,"returned_bytes":9000,
        "helpers":{"run":3,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":200000}
    }));
    // e6 & e7: helper=10_000, raw=12_000 (1.2) 与 raw=15_000 (1.5)
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:05Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"raw_bytes":12000,"returned_bytes":1000,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":10000}
    }));
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:06Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"raw_bytes":15000,"returned_bytes":1000,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":10000}
    }));
    // 3 条干扰项（均进入既有 helper_filter 全量，但均不得进入 filter_eligible）：
    // n1: failed 且 raw=0, helper=60_000
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:07Z","build":"0.1.0+t02","tool":"run_code","outcome":"failed","blame":"caller_code_error",
        "error_code":"user_runtime_error","total_ms":10,"raw_bytes":0,"returned_bytes":100,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":60000}
    }));
    // n2: completed 但 helper_bytes == 0
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:08Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"raw_bytes":500,"returned_bytes":500,
        "helpers":{"run":0,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":0}
    }));
    // n3: completed 但缺失 raw_bytes
    push(json!({
        "v":1,"ts":"2026-12-13T10:00:09Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
        "total_ms":10,"returned_bytes":1000,
        "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":80000}
    }));

    fs::write(stats_a.join("calls-2026-12.jsonl"), lines.join("\n") + "\n").unwrap();

    let out_a = StatsCmd::new().stats_dir(&stats_a).args(["--all", "--json"]).run();
    assert_eq!(out_a.code, 0, "stderr={}", out_a.stderr);
    let va: Value = serde_json::from_str(&out_a.stdout).expect("valid json");
    assert_frozen_json_shape(&va);

    let hf = &va["summary"]["helper_filter"];
    // 既有 4 键保持全量口径零回归（9 条带 helpers 且有 returned_bytes）
    assert_eq!(hf["samples"], 9);
    assert_eq!(hf["helper_bytes"], 559_999);
    assert_eq!(hf["returned_bytes"], 34_400);
    assert_eq!(hf["ratio"], 0.0614);

    // 新增 10 键严格遵循 filter_eligible 与配对样本口径
    assert_eq!(hf["eligible_samples"], 7);
    assert_eq!(hf["eligible_helper_bytes"], 469_999);
    assert_eq!(hf["eligible_raw_bytes"], 517_459);
    assert_eq!(hf["eligible_returned_bytes"], 32_800);
    assert_eq!(hf["raw_to_helper_ratio"], 1.101);
    // 配对分母为 419_999（排除缺失 returned_bytes 的 e3 50_000 B），32_800 / 419_999 = 0.0781
    assert_eq!(hf["returned_to_helper_ratio"], 0.0781);
    assert_eq!(hf["per_call_raw_ratio_p50"], 1.0046);
    assert_eq!(hf["large_helper_50kb_samples"], 4);
    assert_eq!(hf["large_helper_50kb_compressed"], 1);
    assert_eq!(hf["large_helper_50kb_compress_ratio"], 0.25);

    // 夹具 B：u128 大整数 < 80% 边界 + 全部 eligible 均缺失 returned_bytes -> returned_to_helper_ratio 为 null
    let stats_b = root.join("case-b");
    fs::create_dir_all(&stats_b).unwrap();
    let big_helper: u64 = 1_000_000_000_000_000_000;
    let b_lines = [
        json!({
            "v":1,"ts":"2026-12-13T11:00:00Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":799_999_999_999_999_999u64,
            "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":big_helper}
        }),
        json!({
            "v":1,"ts":"2026-12-13T11:00:01Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":800_000_000_000_000_000u64,
            "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":big_helper}
        }),
    ];
    let b_body = b_lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(stats_b.join("calls-2026-12.jsonl"), b_body).unwrap();

    let out_b = StatsCmd::new().stats_dir(&stats_b).args(["--all", "--json"]).run();
    assert_eq!(out_b.code, 0, "stderr={}", out_b.stderr);
    let vb: Value = serde_json::from_str(&out_b.stdout).expect("valid json");
    let hfb = &vb["summary"]["helper_filter"];
    assert_eq!(hfb["eligible_samples"], 2);
    assert_eq!(hfb["eligible_returned_bytes"], 0);
    assert!(hfb["returned_to_helper_ratio"].is_null(), "0 paired returned_bytes must yield null: {hfb}");
    assert_eq!(hfb["large_helper_50kb_samples"], 2);
    assert_eq!(hfb["large_helper_50kb_compressed"], 1);
    assert_eq!(hfb["large_helper_50kb_compress_ratio"], 0.5);
    assert_eq!(hfb["per_call_raw_ratio_p50"], 0.8);
}

/// 切片 3：验证全插件返回字节分布（`render_bytes.returned_*`）、输出标志（`spill_rate` / `large_raw_50kb` /
/// `run_code_large_raw_50kb`）、长任务与非排队整段超时（`slow_60s_*` / `timeout_*`，含 `node_probe`、`pump`、
/// 60 秒 `queue_timeout`），以及 0 记录空目录与全 `cancelled` 区间稳定返回 `0`/`null`。
#[test]
fn stats_cli_global_benefit_latency_timeout_and_empty_cancelled_boundaries() {
    let root = temp_root("stats-global-benefit-boundaries");
    let main_dir = root.join("main");
    fs::create_dir_all(&main_dir).unwrap();

    let main_lines = [
        // r0: 刚好低于 60_000 ms 与 50_000 B 双边界
        json!({
            "v":1,"ts":"2026-12-13T10:00:00Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":59999,"raw_bytes":49999,"returned_bytes":100
        }),
        // r1: 刚好命中 60_000 ms 与 50_000 B 双边界（run_code），且 spilled
        json!({
            "v":1,"ts":"2026-12-13T10:00:01Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":60000,"raw_bytes":50000,"returned_bytes":200,"spilled":true
        }),
        // r2: run 产生 80_000 B 大输出（计入 large_raw_50kb，不计入 run_code_large_raw_50kb），且 spilled
        json!({
            "v":1,"ts":"2026-12-13T10:00:02Z","build":"0.1.0+t02","tool":"run","outcome":"completed","blame":"ok",
            "total_ms":500,"raw_bytes":80000,"returned_bytes":500,"spilled":true,"exe":"rg"
        }),
        // r3: pump 阶段整段超时（计入 slow_60s 与 timeout）
        json!({
            "v":1,"ts":"2026-12-13T10:00:03Z","build":"0.1.0+t02","tool":"run_code","outcome":"timeout","blame":"workload_limit",
            "error_code":"timeout","stage":"pump","total_ms":120000,"raw_bytes":100,"returned_bytes":101
        }),
        // r4: node_probe 阶段整段超时（同样计入 slow_60s 与 timeout；无 returned_bytes）
        json!({
            "v":1,"ts":"2026-12-13T10:00:04Z","build":"0.1.0+t02","tool":"run_code","outcome":"timeout","blame":"workload_limit",
            "error_code":"timeout","stage":"node_probe","total_ms":120000
        }),
        // r5: 60 秒 queue_timeout（计入 slow_60s，绝不计入 timeout；仅有 returned_bytes 无 raw_bytes）
        json!({
            "v":1,"ts":"2026-12-13T10:00:05Z","build":"0.1.0+t02","tool":"run","outcome":"queue_timeout","blame":"workload_limit",
            "error_code":"queue_timeout","stage":"queue","total_ms":60000,"returned_bytes":1000,"exe":"git"
        }),
        // r6: cancelled（无 returned_bytes，排除出 returned_samples）
        json!({
            "v":1,"ts":"2026-12-13T10:00:06Z","build":"0.1.0+t02","tool":"run_code","outcome":"cancelled","blame":"workload_limit",
            "error_code":"cancelled","total_ms":300
        }),
        // r7: unknown_tool（无 returned_bytes，排除出 returned_samples）
        json!({
            "v":1,"ts":"2026-12-13T10:00:07Z","build":"0.1.0+t02","tool":"unknown","outcome":"unknown_tool","blame":"caller_misuse",
            "error_code":"unknown_tool","stage":"mcp_parse","total_ms":5
        }),
        // r8: 正常短 run，使 returned_bytes 样本为 6 条（总和 2001 -> 均值 333.5 四舍五入至 334）
        json!({
            "v":1,"ts":"2026-12-13T10:00:08Z","build":"0.1.0+t02","tool":"run","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":10,"returned_bytes":100,"exe":"git"
        }),
    ];
    let main_body = main_lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(main_dir.join("calls-2026-12.jsonl"), main_body).unwrap();

    let out = StatsCmd::new().stats_dir(&main_dir).args(["--all", "--json"]).run();
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_frozen_json_shape(&v);

    // summary.render_bytes 新增 5 键（采样 6 条 returned_bytes：[100,100,101,200,500,1000]）
    let rb = &v["summary"]["render_bytes"];
    assert_eq!(rb["samples"], 5);
    assert_eq!(rb["returned_samples"], 6);
    assert_eq!(rb["returned_avg"], 334);
    assert_eq!(rb["returned_p50"], 101);
    assert_eq!(rb["returned_p95"], 1000);
    assert_eq!(rb["returned_max"], 1000);

    // summary.output_flags 新增 3 键
    let of = &v["summary"]["output_flags"];
    assert_eq!(of["spilled"], 2);
    assert_eq!(of["spill_rate"], 0.2222);
    assert_eq!(of["large_raw_50kb"], 2);
    assert_eq!(of["run_code_large_raw_50kb"], 1);

    // summary.latency_ms 新增 4 键（保留 total/exec/queue 原样）
    let lm = &v["summary"]["latency_ms"];
    assert_eq!(lm["slow_60s_calls"], 4);
    assert_eq!(lm["slow_60s_rate"], 0.4444);
    assert_eq!(lm["timeout_calls"], 2);
    assert_eq!(lm["timeout_rate"], 0.2222);

    // 边界 A：0 记录空目录，所有 31 个新增键稳定输出 0 / null
    let empty_dir = root.join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let empty_out = StatsCmd::new().stats_dir(&empty_dir).args(["--all", "--json"]).run();
    assert_eq!(empty_out.code, 0, "stderr={}", empty_out.stderr);
    let ev: Value = serde_json::from_str(&empty_out.stdout).expect("valid empty json");
    assert_frozen_json_shape(&ev);
    assert_eq!(ev["summary"]["helpers"]["ok_samples"], 0);
    assert_eq!(ev["summary"]["helpers"]["zero_helper"], 0);
    assert_eq!(ev["summary"]["helpers"]["single_helper"], 0);
    assert_eq!(ev["summary"]["helpers"]["multi_helper"], 0);
    assert!(ev["summary"]["helpers"]["p50_per_run_code"].is_null());
    assert_eq!(ev["summary"]["helpers"]["active_samples"], 0);
    assert!(ev["summary"]["helpers"]["active_p50_per_run_code"].is_null());
    assert_eq!(ev["summary"]["helpers"]["single_run_passthrough"], 0);
    assert!(ev["summary"]["helpers"]["single_run_passthrough_ratio"].is_null());
    assert_eq!(ev["summary"]["helper_filter"]["eligible_samples"], 0);
    assert_eq!(ev["summary"]["helper_filter"]["eligible_helper_bytes"], 0);
    assert_eq!(ev["summary"]["helper_filter"]["eligible_raw_bytes"], 0);
    assert_eq!(ev["summary"]["helper_filter"]["eligible_returned_bytes"], 0);
    assert!(ev["summary"]["helper_filter"]["raw_to_helper_ratio"].is_null());
    assert!(ev["summary"]["helper_filter"]["returned_to_helper_ratio"].is_null());
    assert!(ev["summary"]["helper_filter"]["per_call_raw_ratio_p50"].is_null());
    assert_eq!(ev["summary"]["helper_filter"]["large_helper_50kb_samples"], 0);
    assert_eq!(ev["summary"]["helper_filter"]["large_helper_50kb_compressed"], 0);
    assert!(ev["summary"]["helper_filter"]["large_helper_50kb_compress_ratio"].is_null());
    assert_eq!(ev["summary"]["render_bytes"]["returned_samples"], 0);
    assert!(ev["summary"]["render_bytes"]["returned_avg"].is_null());
    assert!(ev["summary"]["render_bytes"]["returned_p50"].is_null());
    assert!(ev["summary"]["render_bytes"]["returned_p95"].is_null());
    assert!(ev["summary"]["render_bytes"]["returned_max"].is_null());
    assert!(ev["summary"]["output_flags"]["spill_rate"].is_null());
    assert_eq!(ev["summary"]["output_flags"]["large_raw_50kb"], 0);
    assert_eq!(ev["summary"]["output_flags"]["run_code_large_raw_50kb"], 0);
    assert_eq!(ev["summary"]["latency_ms"]["slow_60s_calls"], 0);
    assert!(ev["summary"]["latency_ms"]["slow_60s_rate"].is_null());
    assert_eq!(ev["summary"]["latency_ms"]["timeout_calls"], 0);
    assert!(ev["summary"]["latency_ms"]["timeout_rate"].is_null());

    // 边界 B：全 cancelled 区间（total_calls=2，但无 ok_samples / eligible_samples / returned_samples）
    let cancelled_dir = root.join("all-cancelled");
    fs::create_dir_all(&cancelled_dir).unwrap();
    let c_lines = [
        json!({"v":1,"ts":"2026-12-13T12:00:00Z","build":"0.1.0+t02","tool":"run_code","outcome":"cancelled","blame":"workload_limit","error_code":"cancelled","total_ms":10}),
        json!({"v":1,"ts":"2026-12-13T12:00:01Z","build":"0.1.0+t02","tool":"run","outcome":"cancelled","blame":"workload_limit","error_code":"cancelled","total_ms":20}),
    ];
    let c_body = c_lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(cancelled_dir.join("calls-2026-12.jsonl"), c_body).unwrap();

    let c_out = StatsCmd::new().stats_dir(&cancelled_dir).args(["--all", "--json"]).run();
    assert_eq!(c_out.code, 0, "stderr={}", c_out.stderr);
    let cv: Value = serde_json::from_str(&c_out.stdout).expect("valid cancelled json");
    assert_frozen_json_shape(&cv);
    assert_eq!(cv["summary"]["total_calls"], 2);
    assert_eq!(cv["summary"]["helpers"]["ok_samples"], 0);
    assert!(cv["summary"]["helpers"]["p50_per_run_code"].is_null());
    assert!(cv["summary"]["helpers"]["active_p50_per_run_code"].is_null());
    assert!(cv["summary"]["helpers"]["single_run_passthrough_ratio"].is_null());
    assert_eq!(cv["summary"]["helper_filter"]["eligible_samples"], 0);
    assert!(cv["summary"]["helper_filter"]["raw_to_helper_ratio"].is_null());
    assert!(cv["summary"]["helper_filter"]["returned_to_helper_ratio"].is_null());
    assert!(cv["summary"]["helper_filter"]["per_call_raw_ratio_p50"].is_null());
    assert!(cv["summary"]["helper_filter"]["large_helper_50kb_compress_ratio"].is_null());
    assert_eq!(cv["summary"]["render_bytes"]["returned_samples"], 0);
    assert!(cv["summary"]["render_bytes"]["returned_avg"].is_null());
    assert!(cv["summary"]["render_bytes"]["returned_p50"].is_null());
    assert!(cv["summary"]["render_bytes"]["returned_p95"].is_null());
    assert!(cv["summary"]["render_bytes"]["returned_max"].is_null());
    assert_eq!(cv["summary"]["output_flags"]["spill_rate"], 0.0);
    assert_eq!(cv["summary"]["output_flags"]["large_raw_50kb"], 0);
    assert_eq!(cv["summary"]["output_flags"]["run_code_large_raw_50kb"], 0);
    assert_eq!(cv["summary"]["latency_ms"]["slow_60s_calls"], 0);
    assert_eq!(cv["summary"]["latency_ms"]["slow_60s_rate"], 0.0);
    assert_eq!(cv["summary"]["latency_ms"]["timeout_calls"], 0);
    assert_eq!(cv["summary"]["latency_ms"]["timeout_rate"], 0.0);
}

/// 切片 4：验证“【1. 效果总览】”分层人类可读报表（批处理结构、程序内过滤分层、全插件输出与返回分布、
/// 长任务与超时比率）与 JSON 数值一致，且全 `cancelled` 零样本分母安全渲染 `-`。
#[test]
fn stats_cli_layered_overview_text_report_and_zero_regression() {
    let root = temp_root("stats-layered-overview-text");
    let stats_dir = root.join("main");
    fs::create_dir_all(&stats_dir).unwrap();

    let lines = [
        json!({
            "v":1,"ts":"2026-12-13T10:00:00Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":10,"raw_bytes":200,"returned_bytes":200,
            "helpers":{"run":0,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":0}
        }),
        json!({
            "v":1,"ts":"2026-12-13T10:00:01Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":20,"raw_bytes":1000,"returned_bytes":1000,
            "helpers":{"run":1,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":1000}
        }),
        json!({
            "v":1,"ts":"2026-12-13T10:00:02Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":65000,"raw_bytes":30000,"returned_bytes":5000,"spilled":true,
            "helpers":{"run":2,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":60000}
        }),
        json!({
            "v":1,"ts":"2026-12-13T10:00:03Z","build":"0.1.0+t02","tool":"run_code","outcome":"completed","blame":"ok",
            "total_ms":500,"raw_bytes":70000,"returned_bytes":8800,"spilled":true,
            "helpers":{"run":3,"pwsh":0,"bash":0,"non_zero":0,"spawn_error":0,"timed_out":0,"truncated":0,"helper_bytes":80000}
        }),
        json!({
            "v":1,"ts":"2026-12-13T10:00:04Z","build":"0.1.0+t02","tool":"run","outcome":"completed","blame":"ok",
            "total_ms":100,"raw_bytes":55000,"returned_bytes":8800,"spilled":true,"exe":"rg"
        }),
        json!({
            "v":1,"ts":"2026-12-13T10:00:05Z","build":"0.1.0+t02","tool":"run_code","outcome":"timeout","blame":"workload_limit",
            "error_code":"timeout","stage":"pump","total_ms":120000
        }),
    ];
    let body = lines.iter().map(|v| serde_json::to_string(v).unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(stats_dir.join("calls-2026-12.jsonl"), body).unwrap();

    let txt = StatsCmd::new().stats_dir(&stats_dir).arg("--all").run();
    assert_eq!(txt.code, 0, "stderr={}", txt.stderr);

    for needle in [
        // 批处理结构分层
        "ok_samples=4",
        "P50=1",
        "有效 P50=2",
        "active=3",
        "0/1/多=1/1/2",
        "单命令疑似透传=1（25.0%）",
        // 全插件返回字节分布
        "全插件返回分布（样本=5）",
        "均值=4760 B",
        "P50=5000 B",
        "P95=8800 B",
        "Max=8800 B",
        // 程序内过滤分层（三段流水、逐次 P50、>=50,000 B 输出缩减率）
        "有效样本=3",
        "141000 B -> 101000 B（71.6%）-> 14800 B（10.5%）",
        "逐次 raw/helper P50=87.50%",
        "输出缩减率=50.0%（1/2）",
        // 全插件大输出与落盘
        ">=50,000 B=2（run_code=1）",
        "spill 率=50.0%（3/6）",
        // 长任务与超时
        ">=60s=2（33.33%）",
        "timeout=1（16.67%）",
    ] {
        assert!(txt.stdout.contains(needle), "missing {needle:?} in layered overview:\n{}", txt.stdout);
    }

    // 全 cancelled 区间文本渲染零样本分母安全展示 '-'
    let cancelled_dir = root.join("cancelled");
    fs::create_dir_all(&cancelled_dir).unwrap();
    let cancelled = json!({
        "v":1,"ts":"2026-12-13T12:00:00Z","build":"0.1.0+t02","tool":"run_code","outcome":"cancelled","blame":"workload_limit",
        "error_code":"cancelled","total_ms":10
    });
    fs::write(cancelled_dir.join("calls-2026-12.jsonl"), format!("{cancelled}\n")).unwrap();
    let c_txt = StatsCmd::new().stats_dir(&cancelled_dir).arg("--all").run();
    assert_eq!(c_txt.code, 0, "stderr={}", c_txt.stderr);
    for needle in [
        "ok_samples=0",
        "全插件返回分布（样本=0）：均值=-, P50=-, P95=-, Max=-",
        "有效样本=0",
        "逐次 raw/helper P50=-",
        "输出缩减率=-（0/0）",
    ] {
        assert!(c_txt.stdout.contains(needle), "missing {needle:?} in cancelled text:\n{}", c_txt.stdout);
    }
}
