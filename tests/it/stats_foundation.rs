//! Ticket 01 黑盒集成测试：架构接缝、测试防污染隔离、MCP 四分支统计落盘与最小 CLI 契约。
use crate::common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake, Spawn, StatsCmd, path_js, temp_root, wait_until};

fn read_jsonl_records(stats_dir: &Path) -> Vec<Value> {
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
            let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSONL line {line:?}: {e}"));
            out.push(v);
        }
    }
    out
}

/// MCP 四个工具分支（未知工具、已知工具参数错、观察到的取消、执行完成）均写出 v:1 记录，
/// 并在 stdin EOF 后有界排空、自然退出；同时对外响应正文与 isError 语义保持不变。
#[test]
fn mcp_records_all_four_call_branches_and_flushes_on_graceful_exit() {
    for h in Handshake::ALL {
        let root = temp_root("stats-4branches");
        let stats_dir = root.join("stats");
        let marker = root.join("running.flag");
        let mut c =
            Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()));

        // 1. 未知工具：仍返回 JSON-RPC invalid_params
        let unknown_resp = c.call("no_such_tool", json!({}), Duration::from_secs(10));
        assert!(unknown_resp.get("error").is_some(), "{h:?}: expected error for unknown tool: {unknown_resp}");
        assert_eq!(unknown_resp["error"]["code"], -32602, "{h:?}: {unknown_resp}");

        // 2. 已知工具参数错：isError=true，返回文本保持不变
        let cwd = common::repo_root().to_string_lossy().into_owned();
        let (err_text, is_err) = c.call_text("run_code", json!({ "cwd": cwd }));
        assert!(is_err && err_text.contains("missing required parameter: code"), "{h:?}: {err_text}");

        // 3. 观察到的取消：启动后立即取消，释放槽位，不产生响应
        let cancel_id = c.alloc_id();
        let cancel_code = format!(
            "require('fs').writeFileSync({}, '1'); await new Promise((r) => setTimeout(r, 60000));",
            path_js(&marker)
        );
        c.send_call(cancel_id, "run_code", json!({ "code": cancel_code, "cwd": cwd }));
        assert!(wait_until(Duration::from_secs(15), || marker.is_file()), "{h:?}: cancel script never started");
        c.cancel(cancel_id);
        let _ = fs::remove_file(&marker);

        // 4. 执行完成：run_code 正常返回、run 正常返回、run_code 非零退出
        assert_eq!(c.run_code(r#"return "hello""#), ("hello".to_string(), false), "{h:?}");
        let node = common::node_exe();
        let (run_text, run_err) = c.call_text(
            "run",
            json!({ "argv": [node.to_string_lossy(), "-e", "process.stdout.write('ok')"], "cwd": cwd }),
        );
        assert!(!run_err && run_text == "ok", "{h:?}: {run_text}");
        let (exit_text, exit_err) = c.run_code("process.exit(3)");
        assert!(!exit_err && exit_text == "[exit 3]", "{h:?}: {exit_text}");

        // 优雅退出：等待进程自然退出以确认有界排空完成
        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural, "{h:?}: server should exit naturally after draining stats queue");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 6, "{h:?}: expected 6 records, got: {recs:#?}");
        for r in &recs {
            assert_eq!(r["v"], 1, "{r}");
            assert!(r["ts"].as_str().is_some_and(|s| s.ends_with('Z')), "{r}");
            assert!(r["build"].as_str().is_some_and(|s| !s.is_empty()), "{r}");
            assert!(r["total_ms"].as_u64().is_some(), "{r}");
        }

        // 1. 未知工具
        let r0 = &recs[0];
        assert_eq!(r0["tool"], "unknown");
        assert_eq!(r0["outcome"], "unknown_tool");
        assert_eq!(r0["blame"], "caller_misuse");
        assert_eq!(r0["error_code"], "unknown_tool");
        assert_eq!(r0["stage"], "mcp_parse");
        assert!(r0.get("returned_bytes").is_none(), "{r0}");

        // 2. 参数错
        let r1 = &recs[1];
        assert_eq!(r1["tool"], "run_code");
        assert_eq!(r1["outcome"], "invalid_params");
        assert_eq!(r1["blame"], "caller_misuse");
        assert_eq!(r1["error_code"], "invalid_params");
        assert_eq!(r1["stage"], "mcp_parse");
        assert!(r1["returned_bytes"].as_u64().is_some_and(|n| n > 0), "{r1}");

        // 3. 取消（队列里可能与后续异步竞争，但按调用顺序先取消再下一次请求）
        let cancelled = recs.iter().find(|r| r["outcome"] == "cancelled").expect("missing cancelled record");
        assert_eq!(cancelled["tool"], "run_code");
        assert_eq!(cancelled["blame"], "workload_limit");
        assert_eq!(cancelled["error_code"], "cancelled");
        assert!(cancelled.get("returned_bytes").is_none(), "{cancelled}");

        // 4a. run_code 完成
        let rc_ok = recs
            .iter()
            .find(|r| r["tool"] == "run_code" && r["outcome"] == "completed")
            .expect("missing run_code completed");
        assert_eq!(rc_ok["blame"], "ok");
        assert_eq!(rc_ok["returned_bytes"], 5);
        assert!(rc_ok["code_bytes"].as_u64().is_some_and(|n| n > 0));
        assert!(rc_ok["code_lines"].as_u64().is_some_and(|n| n >= 1));

        // 4b. run 完成
        let run_ok =
            recs.iter().find(|r| r["tool"] == "run" && r["outcome"] == "completed").expect("missing run completed");
        assert_eq!(run_ok["blame"], "ok");
        assert_eq!(run_ok["returned_bytes"], 2);

        // 4c. Exited(3)
        let exited = recs.iter().find(|r| r["outcome"] == "exited").expect("missing exited record");
        assert_eq!(exited["blame"], "ok");
        assert_eq!(exited["exit_code"], 3);
    }
}

/// AGY_PTC_STATS=0 压过目录覆写（不写盘，但 CLI 仍可读历史）；
/// 默认测试启动器（仅设 AGY_PTC_TEST_TEMP_DIR）不写统计目录。
#[test]
fn stats_toggle_and_default_test_isolation_prevent_writes() {
    let root = temp_root("stats-toggle");
    let stats_dir = root.join("disabled-stats");

    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()).env("AGY_PTC_STATS", "0"),
    );
    assert_eq!(c.run_code(r#"return 1"#), ("1".to_string(), false));
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);
    assert!(!stats_dir.exists(), "AGY_PTC_STATS=0 must not create or write stats dir");

    // 仅设 AGY_PTC_TEST_TEMP_DIR 且未设统计目录覆写时，也不向 LOCALAPPDATA 写入
    let fake_local = root.join("localappdata");
    fs::create_dir_all(&fake_local).unwrap();
    let mut c2 =
        Client::connect_with(Handshake::Initialize, Spawn::default().env("LOCALAPPDATA", fake_local.to_string_lossy()));
    assert_eq!(c2.run_code(r#"return 2"#), ("2".to_string(), false));
    let (_, natural2) = c2.shutdown_graceful(Duration::from_secs(5));
    assert!(natural2);
    assert!(!fake_local.join("agy-ptc").exists(), "test temp dir without stats override must not write LOCALAPPDATA");
}

/// `agy-ptc stats`：不存在目录、空目录、缺少 LOCALAPPDATA 均返回退出码 0，文本与 --json 均正常。
#[test]
fn stats_cli_empty_and_missing_dir_exit_zero() {
    let root = temp_root("stats-cli-empty");
    let missing = root.join("not-created-yet");

    let out = StatsCmd::new().stats_dir(&missing).run();
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    assert!(!out.stdout.trim().is_empty(), "empty stats should print a friendly summary");

    let out_json = StatsCmd::new().stats_dir(&missing).arg("--json").run();
    assert_eq!(out_json.code, 0, "stderr={}", out_json.stderr);
    let v: Value = serde_json::from_str(&out_json.stdout).expect("valid json");
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["meta"]["files_read"], 0);
    assert_eq!(v["meta"]["records_matched"], 0);
    assert_eq!(v["meta"]["skipped_bad_lines"], 0);

    // 存在的空目录
    let empty_dir = root.join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let out_empty = StatsCmd::new().stats_dir(&empty_dir).run();
    assert_eq!(out_empty.code, 0, "stderr={}", out_empty.stderr);

    // 缺少 LOCALAPPDATA 且无覆写目录
    let out_no_local = StatsCmd::new().env_remove("LOCALAPPDATA").run();
    assert_eq!(out_no_local.code, 0, "stderr={}", out_no_local.stderr);
}

/// `agy-ptc stats`：端到端读取 MCP 写入的记录、跳过坏行并附注计数；AGY_PTC_STATS=0 仍允许 CLI 读取。
#[test]
fn stats_cli_reads_mcp_records_and_skips_corrupt_lines() {
    let root = temp_root("stats-cli-read");
    let stats_dir = root.join("stats");
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()),
    );
    assert_eq!(c.run_code(r#"return "a""#), ("a".to_string(), false));
    let (_, is_err) = c.call_text("run_code", json!({ "cwd": common::repo_root().to_string_lossy() }));
    assert!(is_err);
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);

    // 往月文件追加 3 条损坏行：坏 JSON、非法 UTF-8、未知版本 v=99
    let month_file = fs::read_dir(&stats_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("calls-")))
        .expect("month file created");
    let mut bytes = fs::read(&month_file).unwrap();
    bytes.extend_from_slice(b"not-json\n");
    bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
    bytes.extend_from_slice(
        br#"{"v":99,"ts":"2026-12-13T04:00:00Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":1}"#,
    );
    bytes.push(b'\n');
    fs::write(&month_file, bytes).unwrap();

    // 即使 AGY_PTC_STATS=0，CLI 只读历史不受拦截
    let out = StatsCmd::new().stats_dir(&stats_dir).env("AGY_PTC_STATS", "0").run();
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    assert!(out.stdout.contains("2"), "summary should show 2 matched records:\n{}", out.stdout);
    assert!(out.stdout.contains("3"), "summary should mention 3 skipped bad lines:\n{}", out.stdout);

    let out_json = StatsCmd::new().stats_dir(&stats_dir).env("AGY_PTC_STATS", "0").arg("--json").run();
    assert_eq!(out_json.code, 0, "stderr={}", out_json.stderr);
    let v: Value = serde_json::from_str(&out_json.stdout).expect("valid json");
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["meta"]["files_read"], 1);
    assert_eq!(v["meta"]["records_matched"], 2);
    assert_eq!(v["meta"]["skipped_bad_lines"], 3);
    assert_eq!(v["summary"]["total_calls"], 2);
}

/// `agy-ptc stats`：非法或冲突参数返回退出码 2 且 stderr 打印用法。
#[test]
fn stats_cli_invalid_or_conflicting_args_exit_two() {
    let cases: &[&[&str]] = &[
        &["--days", "7", "--all"],
        &["--days", "0"],
        &["--days", "3651"],
        &["--days", "abc"],
        &["--days"],
        &["--days", "7", "--days", "14"],
        &["--limit", "0"],
        &["--limit", "10001"],
        &["--limit", "10", "--limit", "20"],
        &["--unknown-flag"],
    ];
    for args in cases {
        let out = StatsCmd::new().args(*args).run();
        assert_eq!(out.code, 2, "args={args:?}, stdout={}, stderr={}", out.stdout, out.stderr);
        assert!(out.stderr.contains("agy-ptc stats"), "args={args:?} should print stats usage: {}", out.stderr);
    }
}

/// `agy-ptc stats`：目录为 UNC / 普通文件 / junction 或匹配月文件不可读时返回退出码 1。
#[test]
fn stats_cli_unreadable_or_unsafe_dir_or_file_exit_one() {
    // 1. UNC 路径
    let unc = StatsCmd::new().env("AGY_PTC_TEST_STATS_DIR", r"\\127.0.0.1\share\stats").run();
    assert_eq!(unc.code, 1, "UNC must exit 1: stdout={}, stderr={}", unc.stdout, unc.stderr);
    assert!(!unc.stderr.trim().is_empty());

    let root = temp_root("stats-cli-unsafe");

    // 2. 目标路径是普通文件
    let plain = root.join("plain-file");
    fs::write(&plain, b"x").unwrap();
    let out_file = StatsCmd::new().stats_dir(&plain).run();
    assert_eq!(out_file.code, 1, "plain file dir must exit 1: stderr={}", out_file.stderr);

    // 3. 中间目录是 junction
    let real = root.join("real");
    fs::create_dir_all(&real).unwrap();
    let junc = root.join("junc");
    let mk = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&junc).arg(&real).output().unwrap();
    assert!(mk.status.success(), "mklink /J failed");
    let out_junc = StatsCmd::new().stats_dir(&junc.join("sub")).run();
    assert_eq!(out_junc.code, 1, "junction ancestor must exit 1: stderr={}", out_junc.stderr);
    let _ = Command::new("cmd").args(["/C", "rmdir"]).arg(&junc).output();

    // 4. 目录可读，但匹配月文件位置是一个子目录（打开普通文件失败）
    let bad_file_dir = root.join("bad-month");
    fs::create_dir_all(bad_file_dir.join("calls-2026-12.jsonl")).unwrap();
    let out_bad_file = StatsCmd::new().stats_dir(&bad_file_dir).run();
    assert_eq!(out_bad_file.code, 1, "unreadable matched month file must exit 1: stderr={}", out_bad_file.stderr);
}

/// 隔离辅助函数清除父进程预置的 AGY_PTC_STATS* 哨兵变量，并把 LOCALAPPDATA 定向到独立夹具目录；
/// 同时验证 `agy-ptc --version` 与 `-V` 输出保持原样。
#[test]
fn isolate_stats_env_clears_sentinel_vars_and_version_unchanged() {
    let root = temp_root("stats-sentinel");
    let sentinel = root.join("sentinel-stats");
    fs::create_dir_all(&sentinel).unwrap();
    // 哨兵目录里放一条合法记录：若 CLI 未清除 AGY_PTC_STATS_DIR，则会读到 1 条记录
    fs::write(
        sentinel.join("calls-2026-12.jsonl"),
        "{\"v\":1,\"ts\":\"2026-12-13T04:00:00Z\",\"build\":\"0.1.0\",\"tool\":\"run\",\"outcome\":\"completed\",\"blame\":\"ok\",\"total_ms\":1}\n",
    )
    .unwrap();

    // 模拟父进程已设置 AGY_PTC_STATS_DIR=sentinel：先设再经 isolate_stats_env 清除
    let mut cmd = Command::new(common::exe_path());
    cmd.args(["stats", "--all", "--json"])
        .env("AGY_PTC_STATS_DIR", &sentinel)
        .env("AGY_PTC_STATS", "0")
        .env("AGY_PTC_STATS_CAPTURE_CONTEXT", "1")
        .env("AGY_PTC_TEST_STATS_DIR", &sentinel);
    common::isolate_stats_env(&mut cmd, &root.join("fixture-local"));
    let out = cmd.output().expect("run isolated stats");
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(v["meta"]["records_matched"], 0, "sentinel dir must not be read after isolation: {v}");
    assert_eq!(v["query"]["show_context"], false, "capture context toggle must be cleared");

    // --version 与 -V 保持原契约不变
    for flag in ["--version", "-V"] {
        let ver = Command::new(common::exe_path()).arg(flag).output().expect("run version");
        assert!(ver.status.success());
        assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), format!("agy-ptc {}", env!("CARGO_PKG_VERSION")));
    }
}

/// 写盘成功的端到端（以下两条覆盖已有行为，不属于新缺陷的复现）：
/// (a) 仅设 `AGY_PTC_STATS_DIR`（不设 `AGY_PTC_TEST_STATS_DIR`）也会把当月记录写到该目录；
/// (b) 默认目录 `%LOCALAPPDATA%\agy-ptc\stats` 落盘，且 `stats` 子命令从同一默认目录读回。
#[test]
fn stats_dir_override_and_default_dir_write_one_record_end_to_end() {
    let month = common::current_utc_month();
    let file_name = format!("calls-{month}.jsonl");

    // (a) AGY_PTC_STATS_DIR 单独生效
    let root = temp_root("stats-write-override");
    let stats_dir = root.join("stats");
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default().env("AGY_PTC_STATS_DIR", stats_dir.to_string_lossy()),
    );
    assert_eq!(c.run_code("return 'override'"), ("override".to_string(), false));
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);
    assert!(stats_dir.join(&file_name).is_file(), "current-month file missing in {}", stats_dir.display());
    let recs = read_jsonl_records(&stats_dir);
    assert_eq!(recs.len(), 1, "{recs:#?}");
    assert_eq!(recs[0]["tool"], "run_code");
    assert_eq!(recs[0]["outcome"], "completed");
    assert_eq!(recs[0]["blame"], "ok");

    // (b) 默认目录：去掉 AGY_PTC_TEST_TEMP_DIR（否则按配置规则 2 自动禁用写盘），
    // LOCALAPPDATA 与 TEMP/TMP 都指向测试夹具，不碰真实的 %LOCALAPPDATA% 与系统临时目录。
    // Spawn 先套隔离辅助、再应用 envs，最后应用 env_removes，所以这里的覆盖与移除都会生效。
    let root = temp_root("stats-write-default");
    let local = root.join("local");
    let tmp = root.join("tmp");
    fs::create_dir_all(&local).unwrap();
    fs::create_dir_all(&tmp).unwrap();
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("LOCALAPPDATA", local.to_string_lossy())
            .env("TEMP", tmp.to_string_lossy())
            .env("TMP", tmp.to_string_lossy())
            .env_remove("AGY_PTC_TEST_TEMP_DIR"),
    );
    assert_eq!(c.run_code("return 'default'"), ("default".to_string(), false));
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);
    let default_dir = local.join("agy-ptc").join("stats");
    assert!(default_dir.join(&file_name).is_file(), "default-dir file missing in {}", default_dir.display());
    let recs = read_jsonl_records(&default_dir);
    assert_eq!(recs.len(), 1, "{recs:#?}");
    assert_eq!(recs[0]["tool"], "run_code");

    let out = StatsCmd::new().env("LOCALAPPDATA", local.to_string_lossy()).args(["--all", "--json"]).run();
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_eq!(v["meta"]["records_matched"], 1, "stats must read the default-dir record: {v}");
}
