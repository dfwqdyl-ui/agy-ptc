//! Ticket 05 黑盒集成测试：默认零原文隐私、显式调试开关与历史上下文隔离、90 天清理及跨进程/损坏容错。
use crate::common;

use std::fs::{self, OpenOptions};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows_sys::Win32::Storage::FileSystem::{
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use common::{Client, Handshake, Spawn, StatsCmd, current_utc_month, path_js, temp_root, wait_until};

fn read_all_jsonl_raw(stats_dir: &Path) -> (String, Vec<Value>) {
    let mut files: Vec<PathBuf> = fs::read_dir(stats_dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", stats_dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("calls-") && n.ends_with(".jsonl"))
        })
        .collect();
    files.sort();
    let mut raw = String::new();
    let mut recs = Vec::new();
    for f in files {
        let content = fs::read_to_string(&f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()));
        raw.push_str(&content);
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSONL line {line:?}: {e}"));
            recs.push(v);
        }
    }
    (raw, recs)
}

/// 默认零原文隐私反例：
/// - `throw new Error(process.env.TEST_SECRET)`
/// - 失效 `AGY_PTC_PWSH` 覆写路径
/// - 短 `argv` 携带敏感 token
/// - `C:secret_token.exe` 位于 `argv[0]`（断言落盘 `exe: "other"` 且全文零敏感原文）
/// - 未知工具带敏感名、空/非空 `env` 的 `env_keys` 契约
#[test]
fn default_mode_writes_zero_caller_plaintext_across_adversarial_cases() {
    let root = temp_root("stats-privacy-default");
    let stats_dir = root.join("stats");
    let secret_cwd = root.join("CWD_SECRET_PROJECT_991");
    fs::create_dir_all(&secret_cwd).unwrap();

    let secret_env_val = "SECRET_ENV_VALUE_7f8a9b";
    let secret_env_key = "TEST_SECRET_KEY_7f8a9b";
    let secret_pwsh_path = root.join("MISSING_PWSH_SECRET_442").join("pwsh.exe");
    let secret_argv_token = "SECRET_ARGV_TOKEN_883";
    let secret_exe_token = "secret_token_exe_554";
    let secret_tool_name = "secret_unknown_tool_665";

    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_PWSH", secret_pwsh_path.to_string_lossy()),
    );

    // 1. throw new Error(process.env.TEST_SECRET_KEY_7f8a9b)（带非空 env）
    let (err1, is_err1) = c.call_text(
        "run_code",
        json!({
            "code": format!("throw new Error(process.env.{secret_env_key});"),
            "cwd": secret_cwd.to_string_lossy(),
            "env": { secret_env_key: secret_env_val }
        }),
    );
    assert!(is_err1 && err1.contains(secret_env_val), "expected error with secret in response: {err1}");

    // 2. 失效 AGY_PTC_PWSH 覆写路径
    let (err2, is_err2) = c.call_text(
        "run_code",
        json!({
            "code": "await pwsh('echo hi');",
            "cwd": secret_cwd.to_string_lossy(),
            "env": {}
        }),
    );
    assert!(is_err2 && err2.contains("MISSING_PWSH_SECRET_442"), "expected pwsh error: {err2}");

    // 3. 短 argv 携带敏感 token（使用白名单 node）
    let node = common::node_exe();
    let (ok3, is_err3) = c.call_text(
        "run",
        json!({
            "argv": [node.to_string_lossy(), "-e", "process.stdout.write('ok')", "--", format!("--token={secret_argv_token}")],
            "cwd": secret_cwd.to_string_lossy()
        }),
    );
    assert!(!is_err3 && ok3 == "ok", "run node failed: {ok3}");

    // 4. C:secret_token.exe 位于 argv[0]
    let (_, is_err4) = c.call_text(
        "run",
        json!({
            "argv": [format!("C:{secret_exe_token}.exe"), format!("--arg={secret_argv_token}")],
            "cwd": secret_cwd.to_string_lossy()
        }),
    );
    assert!(is_err4, "non-existent C:secret_token.exe should fail");

    // 5. 未知工具带敏感名称
    let unknown_resp =
        c.call(secret_tool_name, json!({ "cwd": secret_cwd.to_string_lossy() }), Duration::from_secs(10));
    assert!(unknown_resp.get("error").is_some());

    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural, "server must flush stats and exit naturally");

    let (raw, recs) = read_all_jsonl_raw(&stats_dir);
    assert_eq!(recs.len(), 5, "expected 5 records, got: {recs:#?}");

    // 断言 JSONL 全文绝对不含任何敏感原文
    for needle in [
        secret_env_val,
        secret_env_key,
        "MISSING_PWSH_SECRET_442",
        secret_argv_token,
        secret_exe_token,
        secret_tool_name,
        "CWD_SECRET_PROJECT_991",
    ] {
        assert!(!raw.contains(needle), "default JSONL leaked sensitive text {needle:?}:\n{raw}");
    }

    // 所有记录绝不落盘调试上下文字段
    for r in &recs {
        assert!(r.get("cwd_name").is_none(), "default mode must omit cwd_name: {r}");
        assert!(r.get("error_head").is_none(), "default mode must omit error_head: {r}");
        assert!(r.get("input_preview").is_none(), "default mode must omit input_preview: {r}");
    }

    // 第 1 条：非空 env -> env_keys == 1
    assert_eq!(recs[0]["env_keys"], 1, "non-empty env must record env_keys=1: {}", recs[0]);
    // 第 2 条：空 env 对象 -> 省略 env_keys
    assert!(recs[1].get("env_keys").is_none(), "empty env must omit env_keys: {}", recs[1]);
    // 第 3 条：node 命中白名单 -> exe == "node"
    assert_eq!(recs[2]["tool"], "run");
    assert_eq!(recs[2]["exe"], "node", "node must normalize to 'node': {}", recs[2]);
    // 第 4 条：C:secret_token.exe -> exe == "other"
    assert_eq!(recs[3]["tool"], "run");
    assert_eq!(recs[3]["exe"], "other", "C:secret_token.exe must normalize to 'other': {}", recs[3]);
    // 第 5 条：未知工具 -> tool == "unknown"
    assert_eq!(recs[4]["tool"], "unknown");
}

/// 显式调试开关 AGY_PTC_STATS_CAPTURE_CONTEXT：
/// - 开启时仅非 ok（或带辅助异常标志）写入 cwd_name / error_head / input_preview，ok 调用绝不写入；
/// - 关闭开关且未传 --show-context 时，默认报表 / --defects / --defects --json 均不回显历史原文；
/// - 传 --show-context 时回显历史原文。
#[test]
fn debug_capture_context_records_on_errors_and_hides_history_unless_opted_in() {
    let root = temp_root("stats-debug-ctx");
    let stats_dir = root.join("stats");
    let debug_cwd = root.join("DBG_WORKSPACE_LEAF_314");
    fs::create_dir_all(&debug_cwd).unwrap();
    let bad_pwsh = root.join("DBG_MISSING_PWSH_314").join("pwsh.exe");

    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_STATS_CAPTURE_CONTEXT", "TrUe")
            .env("AGY_PTC_PWSH", bad_pwsh.to_string_lossy()),
    );

    // 1. 正常 ok 调用：即使开启调试开关，也不写调试上下文
    let (ok_txt, ok_err) = c.call_text(
        "run_code",
        json!({
            "code": "return 'OK_ONLY_CODE_MARKER_111';",
            "cwd": debug_cwd.to_string_lossy()
        }),
    );
    assert!(!ok_err && ok_txt == "OK_ONLY_CODE_MARKER_111");

    // 2. 失效 AGY_PTC_PWSH（无论归类为 plugin_defect 还是 env_setup，均属于 defects 列表）
    let (_, pwsh_err) = c.call_text(
        "run_code",
        json!({
            "code": "const tag = 'DBG_INPUT_MARKER_314';\nawait pwsh('echo ' + tag);",
            "cwd": debug_cwd.to_string_lossy()
        }),
    );
    assert!(pwsh_err);

    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);

    let (_, recs) = read_all_jsonl_raw(&stats_dir);
    assert_eq!(recs.len(), 2, "expected 2 records: {recs:#?}");

    // ok 记录不写调试上下文
    assert_eq!(recs[0]["blame"], "ok");
    assert!(recs[0].get("cwd_name").is_none(), "ok record must omit cwd_name: {}", recs[0]);
    assert!(recs[0].get("error_head").is_none(), "ok record must omit error_head: {}", recs[0]);
    assert!(recs[0].get("input_preview").is_none(), "ok record must omit input_preview: {}", recs[0]);

    // 异常记录写入截断/折叠后的三项调试上下文
    let err_rec = &recs[1];
    assert_eq!(err_rec["cwd_name"], "DBG_WORKSPACE_LEAF_314", "cwd_name should be leaf dir only: {err_rec}");
    let err_head = err_rec["error_head"].as_str().expect("error_head must be recorded");
    assert!(err_head.contains("DBG_MISSING_PWSH_314"), "error_head={err_head:?}");
    assert!(err_head.len() <= 300 && !err_head.contains('\n'));
    let preview = err_rec["input_preview"].as_str().expect("input_preview must be recorded");
    assert!(preview.contains("DBG_INPUT_MARKER_314"), "input_preview={preview:?}");
    assert!(preview.len() <= 500 && !preview.contains('\n') && !preview.contains('\r'));

    // 关闭开关后，默认报表、--defects、--defects --json 均不得回显任何历史上下文原文
    for args in [&[][..], &["--defects"][..], &["--defects", "--json"][..]] {
        let out = StatsCmd::new().stats_dir(&stats_dir).args(args.iter().copied()).run();
        assert_eq!(out.code, 0, "args={args:?}, stderr={}", out.stderr);
        for leaked in ["DBG_WORKSPACE_LEAF_314", "DBG_MISSING_PWSH_314", "DBG_INPUT_MARKER_314"] {
            assert!(
                !out.stdout.contains(leaked),
                "CLI without --show-context leaked {leaked} for args={args:?}:\n{}",
                out.stdout
            );
        }
        if args.contains(&"--json") {
            let v: Value = serde_json::from_str(&out.stdout).expect("valid json");
            assert_eq!(v["query"]["show_context"], false);
            let defects = v["defects"].as_array().expect("defects array");
            assert_eq!(defects.len(), 1, "expected 1 defect: {v}");
            assert!(defects[0].get("cwd_name").is_none());
            assert!(defects[0].get("error_head").is_none());
            assert!(defects[0].get("input_preview").is_none());
        }
    }

    // 显式传入 --show-context 后回显历史上下文（JSON 与文本 --defects 均验证）
    let out_json_show = StatsCmd::new().stats_dir(&stats_dir).args(["--defects", "--json", "--show-context"]).run();
    assert_eq!(out_json_show.code, 0, "stderr={}", out_json_show.stderr);
    let v: Value = serde_json::from_str(&out_json_show.stdout).expect("valid json");
    assert_eq!(v["query"]["show_context"], true);
    let d0 = &v["defects"][0];
    assert_eq!(d0["cwd_name"], "DBG_WORKSPACE_LEAF_314");
    assert!(d0["error_head"].as_str().is_some_and(|s| s.contains("DBG_MISSING_PWSH_314")));
    assert!(d0["input_preview"].as_str().is_some_and(|s| s.contains("DBG_INPUT_MARKER_314")));

    let out_txt_show = StatsCmd::new().stats_dir(&stats_dir).args(["--defects", "--show-context"]).run();
    assert_eq!(out_txt_show.code, 0, "stderr={}", out_txt_show.stderr);
    assert!(out_txt_show.stdout.contains("DBG_WORKSPACE_LEAF_314"), "stdout={}", out_txt_show.stdout);
    assert!(out_txt_show.stdout.contains("DBG_MISSING_PWSH_314"), "stdout={}", out_txt_show.stdout);
    assert!(out_txt_show.stdout.contains("DBG_INPUT_MARKER_314"), "stdout={}", out_txt_show.stdout);
}

/// Ticket 04：mcp_parse 失败分支（invalid_params 与 unknown_tool）下，cwd_name 仅在原始入参提供非空且满足
/// Path::is_absolute() 的字符串时提取末级目录名（不访问文件系统），否则置 None（绝不回退服务端进程 cwd）。
#[test]
fn parse_failure_cwd_name_only_records_valid_absolute_paths() {
    let invalid_cwds: &[(Option<Value>, &str)] = &[
        (None, "missing"),
        (Some(Value::Null), "null"),
        (Some(json!(123)), "number"),
        (Some(json!("")), "empty"),
        (Some(json!("REL_LEAF_999")), "rel-leaf"),
        (Some(json!("src/REL_SUB_999")), "rel-sub"),
        (Some(json!("E:REL_DRV_999")), "drive-rel"),
        (Some(json!(r"\REL_ROOT_999")), "backslash-root-rel"),
        (Some(json!("/REL_SLASH_999")), "slash-root-rel"),
        (Some(json!("file:///E:/REL_URI_999")), "file-uri"),
    ];
    let valid_abs = r"E:\nonexistent\parent\VALID_ABS_LEAF_777";

    for h in Handshake::ALL {
        let root = temp_root("stats-parse-cwd-name");
        let stats_dir = root.join("stats");
        let srv_dir = root.join("SRV_PROC_DIR_SENTINEL");
        fs::create_dir_all(&srv_dir).unwrap();

        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .current_dir(&srv_dir)
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_STATS_CAPTURE_CONTEXT", "1"),
        );

        let mut expected_none_labels: Vec<String> = Vec::new();
        let with_cwd = |mut obj: serde_json::Map<String, Value>, cwd: Option<&Value>| {
            if let Some(v) = cwd {
                obj.insert("cwd".into(), v.clone());
            }
            Value::Object(obj)
        };

        // invalid_params: run_code 与 run
        for (cwd, label) in invalid_cwds {
            let mut rc = serde_json::Map::new();
            rc.insert("code".into(), json!("return 1"));
            let (_, e1) = c.call_text("run_code", with_cwd(rc, cwd.as_ref()));
            assert!(e1, "{h:?} run_code {label}");
            expected_none_labels.push(format!("run_code/{label}"));

            let mut rn = serde_json::Map::new();
            rn.insert("argv".into(), json!(["node", "-e", "1"]));
            let (_, e2) = c.call_text("run", with_cwd(rn, cwd.as_ref()));
            assert!(e2, "{h:?} run {label}");
            expected_none_labels.push(format!("run/{label}"));

            let resp =
                c.call("unknown_tool_probe", with_cwd(serde_json::Map::new(), cwd.as_ref()), Duration::from_secs(10));
            assert!(resp.get("error").is_some(), "{h:?} unknown {label}");
            expected_none_labels.push(format!("unknown/{label}"));
        }

        // 合法但不存在的绝对路径 + 其他参错 / unknown_tool：提取末级目录名且不触碰文件系统
        let (t1, e1) = c.call_text("run_code", json!({ "cwd": valid_abs }));
        assert!(e1 && t1.contains("missing required parameter: code"), "{h:?}: {t1}");
        let (t2, e2) = c.call_text("run", json!({ "cwd": valid_abs }));
        assert!(e2 && t2.contains("missing required parameter: argv"), "{h:?}: {t2}");
        let r3 = c.call("unknown_tool_probe", json!({ "cwd": valid_abs }), Duration::from_secs(10));
        assert!(r3.get("error").is_some(), "{h:?}: {r3}");

        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        let (_, recs) = read_all_jsonl_raw(&stats_dir);
        assert_eq!(recs.len(), expected_none_labels.len() + 3, "{h:?}: {recs:#?}");
        for (i, label) in expected_none_labels.iter().enumerate() {
            assert!(recs[i].get("cwd_name").is_none(), "{h:?} {label}: expected cwd_name omitted, got {}", recs[i]);
        }
        for (i, rec) in recs.iter().enumerate().skip(expected_none_labels.len()) {
            assert_eq!(rec["cwd_name"], "VALID_ABS_LEAF_777", "{h:?} idx={i}: {rec}");
        }

        // 默认隐私模式：即使提供合法绝对路径，mcp_parse 失败分支仍零上下文落盘
        let priv_stats_dir = root.join("stats-priv");
        let mut c_priv = Client::connect_with(
            h,
            Spawn::default().current_dir(&srv_dir).env("AGY_PTC_TEST_STATS_DIR", priv_stats_dir.to_string_lossy()),
        );
        let (_, e_rc) = c_priv.call_text("run_code", json!({ "cwd": valid_abs }));
        assert!(e_rc);
        let r_unk = c_priv.call("unknown_tool_probe", json!({ "cwd": valid_abs }), Duration::from_secs(10));
        assert!(r_unk.get("error").is_some());
        assert!(c_priv.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        let (priv_raw, priv_recs) = read_all_jsonl_raw(&priv_stats_dir);
        assert_eq!(priv_recs.len(), 2, "{h:?}");
        assert!(!priv_raw.contains("VALID_ABS_LEAF_777"), "{h:?}: {priv_raw}");
        assert!(!priv_raw.contains("SRV_PROC_DIR_SENTINEL"), "{h:?}: {priv_raw}");
        for r in priv_recs {
            assert!(r.get("cwd_name").is_none(), "{h:?}: {r}");
        }
    }
}

/// ≥2 个真实 MCP 进程并发写同一个月文件：记录总数零丢失、逐行完整无交错。
#[test]
fn multi_process_concurrent_writes_lose_zero_records_without_interleaving() {
    let root = temp_root("stats-multi-proc");
    let stats_dir = root.join("stats");
    let now_file = root.join("now.txt");
    fs::write(&now_file, "2026-06-15T12:00:00Z").unwrap();

    let workers = 3usize;
    let calls_per_worker = 8usize;
    let handshakes = [Handshake::Discover, Handshake::Initialize, Handshake::Discover];

    let handles: Vec<_> = (0..workers)
        .map(|idx| {
            let dir = stats_dir.clone();
            let nf = now_file.clone();
            let h = handshakes[idx];
            thread::spawn(move || {
                let mut c = Client::connect_with(
                    h,
                    Spawn::default()
                        .env("AGY_PTC_TEST_STATS_DIR", dir.to_string_lossy())
                        .env("AGY_PTC_TEST_STATS_NOW_FILE", nf.to_string_lossy()),
                );
                for n in 0..calls_per_worker {
                    let (txt, is_err) = c.run_code(&format!("return 'w{idx}-{n}'"));
                    assert!(!is_err && txt == format!("w{idx}-{n}"), "worker {idx} call {n} failed: {txt}");
                }
                let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
                assert!(natural, "worker {idx} should drain and exit naturally");
            })
        })
        .collect();

    for h in handles {
        h.join().expect("worker thread panicked");
    }

    let expected = workers * calls_per_worker;
    let month_file = stats_dir.join("calls-2026-06.jsonl");
    assert!(month_file.is_file(), "expected monthly file {}", month_file.display());
    let (_, recs) = read_all_jsonl_raw(&stats_dir);
    assert_eq!(recs.len(), expected, "concurrent multi-process writes must lose zero records");
    for r in &recs {
        assert_eq!(r["v"], 1);
        assert_eq!(r["tool"], "run_code");
        assert_eq!(r["blame"], "ok");
    }

    let cli = StatsCmd::new()
        .stats_dir(&stats_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--all", "--json"])
        .run();
    assert_eq!(cli.code, 0, "stderr={}", cli.stderr);
    let v: Value = serde_json::from_str(&cli.stdout).expect("valid json");
    assert_eq!(v["meta"]["records_matched"], expected);
    assert_eq!(v["meta"]["skipped_bad_lines"], 0);
}

/// 预持 `.write.lock` 排他锁触发锁竞争超时：
/// - 不阻塞 MCP 正常响应与取消杀树；
/// - 持锁期间静默放弃本次写盘；
/// - 释放锁后下一条调用记录完整落盘。
#[test]
fn write_lock_contention_does_not_block_response_or_cancel_and_recovers_after_release() {
    let root = temp_root("stats-lock-contention");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let now_file = root.join("now.txt");
    fs::write(&now_file, "2026-06-15T12:00:00Z").unwrap();

    let lock_path = stats_dir.join(".write.lock");
    let lock_file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path).unwrap();
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            lock_file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut ov,
        )
    };
    assert_ne!(ok, 0, "test failed to acquire .write.lock");

    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy()),
    );

    // 1. 持锁期间正常调用不被阻塞
    let t0 = Instant::now();
    let (txt, is_err) = c.run_code("return 'while-locked'");
    assert!(!is_err && txt == "while-locked");
    assert!(t0.elapsed() < Duration::from_secs(10), "response blocked unexpectedly: {:?}", t0.elapsed());

    // 2. 持锁期间取消调用能迅速杀树释放槽位，不阻塞后续调用
    let marker = root.join("cancel-under-lock.flag");
    let cancel_id = c.alloc_id();
    let cancel_code = format!(
        "require('fs').writeFileSync({}, '1'); await new Promise((r) => setTimeout(r, 60000));",
        path_js(&marker)
    );
    c.send_call(cancel_id, "run_code", json!({ "code": cancel_code, "cwd": common::repo_root().to_string_lossy() }));
    assert!(wait_until(Duration::from_secs(15), || marker.is_file()), "cancel script never started");
    c.cancel(cancel_id);

    // 紧接着发起一次调用验证槽位与响应畅通，并给后台写线程足够时间消化掉持锁期间的两条记录
    let (txt2, is_err2) = c.run_code("return 'after-cancel'");
    assert!(!is_err2 && txt2 == "after-cancel");
    thread::sleep(Duration::from_millis(150));

    let month_file = stats_dir.join("calls-2026-06.jsonl");
    assert!(!month_file.exists(), "contended writes must be silently dropped while .write.lock is held");

    // 3. 释放排他锁后再发一条调用并优雅退出，应完整落盘
    let mut ov_unlock: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        UnlockFileEx(lock_file.as_raw_handle() as _, 0, u32::MAX, u32::MAX, &mut ov_unlock);
    }
    drop(lock_file);

    let (txt3, is_err3) = c.run_code("return 'after-unlock'");
    assert!(!is_err3 && txt3 == "after-unlock");
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);

    let (_, recs) = read_all_jsonl_raw(&stats_dir);
    assert_eq!(recs.len(), 1, "post-unlock record must be written cleanly, got: {recs:#?}");
    assert_eq!(recs[0]["tool"], "run_code");
    assert_eq!(recs[0]["blame"], "ok");
}

/// 坏尾无 `\n`、非法 UTF-8、超长行（>64 KiB）、未知 `v` 容错读取与恢复。
#[test]
fn corrupt_tail_invalid_utf8_oversized_line_and_unknown_version_recover_cleanly() {
    let root = temp_root("stats-corrupt-recovery");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let now_file = root.join("now.txt");
    fs::write(&now_file, "2026-06-15T12:00:00Z").unwrap();

    // 预置 4 条损坏行，且最后一条坏 JSON 残尾无末尾 \n
    let month_file = stats_dir.join("calls-2026-06.jsonl");
    let mut pre = Vec::new();
    // 1. 非法 UTF-8 行
    pre.extend_from_slice(&[0xff, 0xfe, 0x80, b'\n']);
    // 2. 超长行（> 64 KiB）
    pre.extend(std::iter::repeat_n(b'x', 70 * 1024));
    pre.push(b'\n');
    // 3. 未知 schema 版本 v=2
    pre.extend_from_slice(
        br#"{"v":2,"ts":"2026-06-15T11:00:00Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":1}"#,
    );
    pre.push(b'\n');
    // 4. 末尾缺 \n 的崩溃残尾
    pre.extend_from_slice(br#"{"v":1,"ts":"2026-06-15T11:01:00Z","broken":"#);
    fs::write(&month_file, &pre).unwrap();

    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy()),
    );
    assert_eq!(c.run_code("return 'r1'"), ("r1".to_string(), false));
    assert_eq!(c.run_code("return 'r2'"), ("r2".to_string(), false));
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);

    // 验证 CLI 容错读回 2 条有效记录并准确报告跳过 4 条损坏行，退出码 0
    let cli = StatsCmd::new()
        .stats_dir(&stats_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .args(["--all", "--json"])
        .run();
    assert_eq!(cli.code, 0, "stderr={}", cli.stderr);
    let v: Value = serde_json::from_str(&cli.stdout).expect("valid json");
    assert_eq!(v["meta"]["files_read"], 1);
    assert_eq!(v["meta"]["records_matched"], 2);
    assert_eq!(v["meta"]["skipped_bad_lines"], 4);
    assert_eq!(v["summary"]["total_calls"], 2);

    let cli_txt = StatsCmd::new()
        .stats_dir(&stats_dir)
        .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
        .arg("--all")
        .run();
    assert_eq!(cli_txt.code, 0, "stderr={}", cli_txt.stderr);
    assert!(cli_txt.stdout.contains("4"), "text summary must report 4 skipped bad lines:\n{}", cli_txt.stdout);
}

/// 中间 junction 与 UNC 路径均被拒绝：MCP 写盘静默跳过且不穿透写入，CLI 报错返回退出码 1。
#[test]
fn junction_and_unc_paths_are_rejected_for_both_write_and_cli() {
    let root = temp_root("stats-unsafe-paths");
    let real_target = root.join("real-target");
    fs::create_dir_all(&real_target).unwrap();
    let junc = root.join("mid-junction");
    let mk = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&junc).arg(&real_target).output().unwrap();
    assert!(mk.status.success(), "mklink /J failed: {}", String::from_utf8_lossy(&mk.stderr));

    // 1. 中间目录是 junction：MCP 正常运行，但不向 real_target 写入任何目录或文件
    let nested_through_junc = junc.join("nested").join("stats");
    let mut c1 = Client::connect_with(
        Handshake::Initialize,
        Spawn::default().env("AGY_PTC_TEST_STATS_DIR", nested_through_junc.to_string_lossy()),
    );
    assert_eq!(c1.run_code("return 'ok-junc'"), ("ok-junc".to_string(), false));
    let (_, nat1) = c1.shutdown_graceful(Duration::from_secs(5));
    assert!(nat1);
    assert!(
        fs::read_dir(&real_target).unwrap().next().is_none(),
        "MCP writer must never create or write files through a junction"
    );

    let cli_junc = StatsCmd::new().stats_dir(&nested_through_junc).run();
    assert_eq!(cli_junc.code, 1, "CLI must reject junction ancestor with exit 1: stderr={}", cli_junc.stderr);
    assert!(!cli_junc.stderr.trim().is_empty());

    let _ = Command::new("cmd").args(["/C", "rmdir"]).arg(&junc).output();

    // 2. UNC 路径：MCP 正常运行静默跳过写盘，CLI 报错返回退出码 1
    for unc in [r"\\127.0.0.1\share\stats", r"\\?\UNC\127.0.0.1\share\stats"] {
        let mut c2 = Client::connect_with(Handshake::Initialize, Spawn::default().env("AGY_PTC_TEST_STATS_DIR", unc));
        assert_eq!(c2.run_code("return 'ok-unc'"), ("ok-unc".to_string(), false));
        let (_, nat2) = c2.shutdown_graceful(Duration::from_secs(5));
        assert!(nat2);

        let cli_unc = StatsCmd::new().env("AGY_PTC_TEST_STATS_DIR", unc).run();
        assert_eq!(cli_unc.code, 1, "CLI must reject UNC {unc} with exit 1: stderr={}", cli_unc.stderr);
        assert!(!cli_unc.stderr.trim().is_empty());
    }
}

/// 用独立子进程模拟父进程环境中带有 `AGY_PTC_STATS_DIR` 哨兵目录，验证公共测试驱动与 CLI 隔离生效。
#[test]
fn parent_sentinel_stats_dir_is_isolated_in_child_process() {
    let root = temp_root("stats-parent-sentinel");
    let sentinel = root.join("sentinel");
    fs::create_dir_all(&sentinel).unwrap();
    let sentinel_file = sentinel.join("calls-2026-06.jsonl");
    let sentinel_line = "{\"v\":1,\"ts\":\"2026-06-15T12:00:00Z\",\"build\":\"0.1.0\",\"tool\":\"run\",\"outcome\":\"completed\",\"blame\":\"ok\",\"total_ms\":1}\n";
    fs::write(&sentinel_file, sentinel_line).unwrap();

    let done_file = root.join("sentinel-probe.done");
    let test_exe = std::env::current_exe().expect("current test binary");
    let out = Command::new(test_exe)
        .args(["--ignored", "--exact", "stats_privacy_resilience::sentinel_isolation_child_probe", "--nocapture"])
        .env("AGY_PTC_STATS_DIR", &sentinel)
        .env("AGY_PTC_STATS_CAPTURE_CONTEXT", "1")
        .env("AGY_PTC_TEST_SENTINEL_DONE_FILE", &done_file)
        .output()
        .expect("spawn child test process");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "child isolation probe failed:\nstdout={stdout}\nstderr={stderr}");
    // 同时校验单条通过计数与哨兵目录外的完成标记，防止子测试过滤名失效时静默 0 passed 假绿
    assert!(
        stdout.contains("1 passed"),
        "child isolation probe did not run 1 passed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(done_file.is_file(), "child isolation probe did not write completion marker {}", done_file.display());

    // 哨兵目录内容必须原封不动（未被子进程中的 MCP 服务端写入或改动）
    assert_eq!(fs::read_to_string(&sentinel_file).unwrap(), sentinel_line);
    let entries: Vec<_> = fs::read_dir(&sentinel).unwrap().filter_map(Result::ok).collect();
    assert_eq!(entries.len(), 1, "sentinel dir must not gain any files or lock files");
}

#[test]
#[ignore = "由 parent_sentinel_stats_dir_is_isolated_in_child_process 以子进程方式拉起"]
fn sentinel_isolation_child_probe() {
    assert!(std::env::var_os("AGY_PTC_STATS_DIR").is_some(), "parent must inject sentinel AGY_PTC_STATS_DIR");
    let done_file = PathBuf::from(
        std::env::var_os("AGY_PTC_TEST_SENTINEL_DONE_FILE")
            .expect("parent must inject AGY_PTC_TEST_SENTINEL_DONE_FILE"),
    );

    // 1. 公共 MCP Client 必须清除父进程哨兵目录，不写入哨兵目录
    let mut c = Client::connect(Handshake::Initialize);
    assert_eq!(c.run_code("return 'isolated'"), ("isolated".to_string(), false));
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);

    // 2. 公共 StatsCmd 必须清除父进程哨兵目录与调试开关，不读哨兵目录记录
    let out = StatsCmd::new().args(["--all", "--json"]).run();
    assert_eq!(out.code, 0, "stderr={}", out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).expect("valid json");
    assert_eq!(v["meta"]["records_matched"], 0, "StatsCmd must not read parent sentinel dir: {v}");
    assert_eq!(v["query"]["show_context"], false, "StatsCmd must clear parent AGY_PTC_STATS_CAPTURE_CONTEXT");

    fs::write(&done_file, "ok").expect("write sentinel done marker");
}

/// 启动清理及跨 UTC 日期首次写入触发 90 天旧月文件清理（含 `AGY_PTC_STATS=0` 禁用清理校验）。
#[test]
fn startup_and_utc_day_rollover_trigger_90_day_retention_cleanup() {
    let root = temp_root("stats-retention-e2e");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let now_file = root.join("now.txt");
    // 2026-05-01：calls-2025-12 已超 90 天（121 天），calls-2026-01 正好 90 天（保留）
    fs::write(&now_file, "2026-05-01T23:59:55Z").unwrap();

    let dec_old = stats_dir.join("calls-2025-12.jsonl");
    let jan_edge = stats_dir.join("calls-2026-01.jsonl");
    let apr_fresh = stats_dir.join("calls-2026-04.jsonl");
    let unrelated = stats_dir.join("notes.txt");
    for p in [&dec_old, &jan_edge, &apr_fresh, &unrelated] {
        fs::write(p, b"").unwrap();
    }

    // 先验证 AGY_PTC_STATS=0 禁用启动清理（旧文件保持不动）
    let mut c_off = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy())
            .env("AGY_PTC_STATS", "0"),
    );
    assert_eq!(c_off.run_code("return 'off'"), ("off".to_string(), false));
    let (_, nat_off) = c_off.shutdown_graceful(Duration::from_secs(5));
    assert!(nat_off);
    assert!(dec_old.exists(), "AGY_PTC_STATS=0 must disable startup retention cleanup");

    // 正常开启统计启动真实 MCP 进程：启动清理应删除 calls-2025-12.jsonl，保留 90 天边界 calls-2026-01.jsonl
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy()),
    );
    assert!(!dec_old.exists(), "startup cleanup must delete >90d expired file calls-2025-12.jsonl");
    assert!(jan_edge.exists(), "startup cleanup must keep exact 90d boundary file calls-2026-01.jsonl");
    assert!(apr_fresh.exists());
    assert!(unrelated.exists());

    // 当日（2026-05-01）首次写入不应删除 90 天边界文件
    assert_eq!(c.run_code("return 'day90'"), ("day90".to_string(), false));
    let may_file = stats_dir.join("calls-2026-05.jsonl");
    assert!(
        wait_until(Duration::from_secs(5), || may_file.is_file()),
        "day90 record should flush to calls-2026-05.jsonl"
    );
    assert!(jan_edge.exists(), "same UTC day write must keep calls-2026-01.jsonl");

    // 跨过 UTC 午夜进入 2026-05-02（calls-2026-01 距今 91 天），同一个常驻 MCP 进程执行次日首次写入触发清理
    fs::write(&now_file, "2026-05-02T00:00:05Z").unwrap();
    assert_eq!(c.run_code("return 'day91'"), ("day91".to_string(), false));
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);

    assert!(!jan_edge.exists(), "UTC day rollover first write must delete 91d expired file calls-2026-01.jsonl");
    assert!(apr_fresh.exists(), "recent month file must remain");
    assert!(may_file.exists(), "current month file must remain");
    assert!(unrelated.exists(), "non-month file must remain");
}

/// 测试时钟变量只在同时设置 `AGY_PTC_TEST_STATS_DIR` 时才生效：
/// 仅有 `AGY_PTC_STATS_DIR` 时把时钟拨到远期，也不得让启动清理删掉真实月文件，新记录仍按系统时钟落当前月。
#[test]
fn test_now_file_is_ignored_without_test_stats_dir() {
    let root = temp_root("stats-now-gate");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let now_file = root.join("now.txt");
    fs::write(&now_file, "2030-06-15T00:00:00Z").unwrap();

    let month = current_utc_month();
    let month_file = stats_dir.join(format!("calls-{month}.jsonl"));
    let pre_line = format!(
        r#"{{"v":1,"ts":"{month}-01T00:00:00Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":1}}"#
    );
    fs::write(&month_file, format!("{pre_line}\n")).unwrap();

    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_TEST_STATS_NOW_FILE", now_file.to_string_lossy()),
    );
    assert_eq!(c.run_code("return 'gated'"), ("gated".to_string(), false));
    let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
    assert!(natural);

    assert!(month_file.exists(), "real current-month file must survive when the test clock is not gated in");
    let (raw, recs) = read_all_jsonl_raw(&stats_dir);
    assert!(raw.contains(&pre_line), "pre-existing record must remain: {raw}");
    let new_rec =
        recs.iter().find(|r| r["tool"] == "run_code").unwrap_or_else(|| panic!("new record missing: {recs:#?}"));
    let ts = new_rec["ts"].as_str().unwrap();
    assert!(ts.starts_with(&month), "new record ts {ts} must belong to the real month {month}");
}
