//! Ticket 04 黑盒集成测试：监管层与输出层逐路径故障归因、耗时拆解、辅助标志与渲染字节指标。
use crate::common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake, Spawn, temp_root};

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

/// 输出层渲染指标：raw_bytes/returned_bytes/truncated/spilled/spill_truncated/spill_failed/
/// return_truncated/error_truncated，以及 clamped 与半途解析失败不保留半途 clamped。
#[test]
fn output_metrics_and_clamped_semantics() {
    for &h in Handshake::matrix() {
        let root = temp_root("stats-out-metrics");
        let stats_dir = root.join("stats");
        let temp_ok = root.join("temp-ok");
        fs::create_dir_all(&temp_ok).unwrap();

        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_TEMP_DIR", temp_ok.to_string_lossy())
                .env("AGY_PTC_TEST_SPILL_CAP_BYTES", "50000"),
        );

        // 1. 正常小输出：raw_bytes 含补加的分隔换行与返回值字节，不截断不落盘
        let (t1, e1) = c.run_code(r#"process.stdout.write("abc"); return "xy";"#);
        assert_eq!((t1.as_str(), e1), ("abc\nxy", false), "{h:?}");

        // 2. 清洗后可内联（原始 ~30 KB 触发流式落盘，清洗后仅数字节）：truncated=false, spilled=false
        let clean_code = r#"
            for (let i = 0; i <= 1500; i++) process.stdout.write(`\x1b[32m${(i / 15).toFixed(1)}%\x1b[0m\r`);
            console.log("done");
            return "ok";
        "#;
        let (t2, e2) = c.run_code(clean_code);
        assert_eq!((t2.as_str(), e2), ("done\nok", false), "{h:?}");

        let cwd = common::repo_root().to_string_lossy().into_owned();
        // 3. 大输出触发头尾裁剪并落盘（未超 50000 字节硬上限）：truncated=true, spilled=true, spill_truncated=false
        let big_code = r#"for (let i = 0; i < 600; i++) console.log(`line-${i}-0123456789`);"#;
        let (t3, e3) = c.call_text("run_code", json!({ "code": big_code, "cwd": cwd, "max_output_bytes": 1000 }));
        assert!(!e3 && t3.len() <= 1000, "{h:?}: {t3}");
        let tr3 = common::expect_truncated(&t3);

        // 4. 超出 50000 字节落盘硬上限：spilled=true, spill_truncated=true
        let huge_code = r#"for (let i = 0; i < 4000; i++) console.log(`row-${i}-01234567890123456789`);"#;
        let (t4, e4) = c.call_text("run_code", json!({ "code": huge_code, "cwd": cwd, "max_output_bytes": 1000 }));
        assert!(!e4 && t4.len() <= 1000, "{h:?}: {t4}");
        let tr4 = common::expect_truncated(&t4);

        // 5. 返回值触达上限：return_truncated=true
        let (t5, e5) = c.call_text(
            "run_code",
            json!({ "code": "return 'abcdef';", "cwd": cwd, "env": { "AGY_PTC_TEST_RETURN_CAP_BYTES": "3" } }),
        );
        assert_eq!((t5.as_str(), e5), ("abc\n[return value truncated at 32 MiB]", false), "{h:?}");

        // 6. 长错误消息触达预算截断：error_truncated=true（不裁剪输出流，truncated=false）
        let long_err_code = r#"throw new Error("E".repeat(3000));"#;
        let (t6, e6) = c.call_text("run_code", json!({ "code": long_err_code, "cwd": cwd, "max_output_bytes": 512 }));
        assert!(e6 && t6.len() <= 512, "{h:?}: {t6}");

        // 7. 参数解析中途失败：timeout_ms 越界会触发钳位，但后续 max_output_bytes="bad" 导致解析失败，绝不能保留半途 clamped
        let (t7, e7) = c.call_text(
            "run_code",
            json!({ "code": "return 1", "cwd": cwd, "timeout_ms": 1, "max_output_bytes": "bad" }),
        );
        assert!(e7 && t7.contains("max_output_bytes must be a number"), "{h:?}: {t7}");

        // 8. 正常解析且钳位：clamped 保留
        let (t8, e8) = c
            .call_text("run_code", json!({ "code": "return 1", "cwd": cwd, "timeout_ms": 1, "max_output_bytes": 100 }));
        assert!(!e8 && t8.contains("[clamped: timeout_ms=1000]"), "{h:?}: {t8}");

        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural, "{h:?}");

        // 9. spill_failed：把 spill 目录预占为普通文件，触发需要落盘但建文件失败
        let temp_bad_spill = root.join("temp-bad-spill");
        fs::create_dir_all(&temp_bad_spill).unwrap();
        fs::write(temp_bad_spill.join("spill"), b"block-dir").unwrap();
        let mut c2 = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_TEMP_DIR", temp_bad_spill.to_string_lossy()),
        );
        let (t9, e9) = c2.call_text("run_code", json!({ "code": big_code, "cwd": cwd, "max_output_bytes": 1000 }));
        assert!(!e9 && t9.len() <= 1000 && t9.contains("[truncated:"), "{h:?}: {t9}");
        let (_, natural2) = c2.shutdown_graceful(Duration::from_secs(5));
        assert!(natural2, "{h:?}");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 9, "{h:?}: {recs:#?}");

        // 1. 小输出
        assert_eq!(recs[0]["raw_bytes"], 6, "{:?}", recs[0]);
        assert_eq!(recs[0]["returned_bytes"], t1.len() as u64, "{:?}", recs[0]);
        assert!(recs[0].get("truncated").is_none(), "{:?}", recs[0]);
        assert!(recs[0].get("spilled").is_none(), "{:?}", recs[0]);
        assert!(recs[0].get("return_truncated").is_none(), "{:?}", recs[0]);

        // 2. 清洗后可内联
        assert!(recs[1]["raw_bytes"].as_u64().is_some_and(|n| n > 10_000), "{:?}", recs[1]);
        assert_eq!(recs[1]["returned_bytes"], t2.len() as u64, "{:?}", recs[1]);
        assert!(recs[1].get("truncated").is_none(), "{:?}", recs[1]);
        assert!(recs[1].get("spilled").is_none(), "{:?}", recs[1]);
        assert!(recs[1].get("spill_failed").is_none(), "{:?}", recs[1]);

        // 3. 大输出裁剪落盘
        assert_eq!(recs[2]["raw_bytes"], tr3.total, "{:?}", recs[2]);
        assert_eq!(recs[2]["returned_bytes"], t3.len() as u64, "{:?}", recs[2]);
        assert_eq!(recs[2]["truncated"], true, "{:?}", recs[2]);
        assert_eq!(recs[2]["spilled"], true, "{:?}", recs[2]);
        assert!(recs[2].get("spill_truncated").is_none(), "{:?}", recs[2]);
        assert!(recs[2].get("spill_failed").is_none(), "{:?}", recs[2]);

        // 4. 落盘触达硬上限
        assert_eq!(recs[3]["raw_bytes"], tr4.total, "{:?}", recs[3]);
        assert_eq!(recs[3]["truncated"], true, "{:?}", recs[3]);
        assert_eq!(recs[3]["spilled"], true, "{:?}", recs[3]);
        assert_eq!(recs[3]["spill_truncated"], true, "{:?}", recs[3]);
        assert!(recs[3].get("spill_failed").is_none(), "{:?}", recs[3]);

        // 5. 返回值截断
        assert_eq!(recs[4]["raw_bytes"], 3, "{:?}", recs[4]);
        assert_eq!(recs[4]["return_truncated"], true, "{:?}", recs[4]);
        assert!(recs[4].get("truncated").is_none(), "{:?}", recs[4]);

        // 6. 长错误截断
        assert_eq!(recs[5]["error_truncated"], true, "{:?}", recs[5]);
        assert!(recs[5].get("truncated").is_none(), "{:?}", recs[5]);

        // 7. 半途解析失败不留 clamped，raw_bytes 省略
        assert_eq!(recs[6]["outcome"], "invalid_params", "{:?}", recs[6]);
        assert!(recs[6].get("clamped").is_none(), "解析中途失败不得保留半途 clamped: {:?}", recs[6]);
        assert!(recs[6].get("raw_bytes").is_none(), "参数错误路径 raw_bytes 必须省略: {:?}", recs[6]);

        // 8. 正常解析钳位
        assert_eq!(recs[7]["clamped"], json!(["timeout_ms=1000", "max_output_bytes=512"]), "{:?}", recs[7]);

        // 9. spill_failed
        assert_eq!(recs[8]["blame"], "ok", "{:?}", recs[8]);
        assert_eq!(recs[8]["truncated"], true, "{:?}", recs[8]);
        assert!(recs[8].get("spilled").is_none(), "落盘失败时磁盘无文件，spilled 应省略: {:?}", recs[8]);
        assert_eq!(recs[8]["spill_failed"], true, "{:?}", recs[8]);
    }
}

/// 耗时拆解与排队/执行/探测超时归因：queue_ms 在排队超时时记实际等待时长且 exec_ms 省略；
/// 探测期被总 deadline 抢占记 timeout + stage=node_probe；执行期超时记 timeout + stage=pump。
#[test]
fn queue_and_exec_timing_and_timeouts() {
    for &h in Handshake::matrix() {
        let root = temp_root("stats-timing");
        let stats_dir = root.join("stats");
        let gate = root.join("hold.flag");

        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_MAX_CONCURRENCY", "1"),
        );

        // 1. 正常完成：queue_ms 与 exec_ms 均存在
        assert_eq!(c.run_code("return 1"), ("1".to_string(), false), "{h:?}");

        // 2. 并发槽位占满 → 第二个请求排队超时（queue_ms >= 800, exec_ms 省略）
        let id_hold = c.alloc_id();
        let hold_code = format!(
            "require('fs').writeFileSync({}, '1'); await new Promise((r) => setTimeout(r, 2500)); return 'held';",
            common::path_js(&gate)
        );
        let cwd = common::repo_root().to_string_lossy().into_owned();
        c.send_call(id_hold, "run_code", json!({ "code": hold_code, "cwd": cwd, "timeout_ms": 10000 }));
        assert!(common::wait_until(Duration::from_secs(15), || gate.is_file()), "{h:?}: holder did not start");

        let id_queued = c.alloc_id();
        c.send_call(id_queued, "run_code", json!({ "code": "return 'late'", "cwd": cwd, "timeout_ms": 1000 }));
        let resp_q = c.wait(id_queued, Duration::from_secs(10)).expect("queue timeout response");
        let (tq, eq) = common::text_of(&resp_q);
        assert!(eq && tq.contains("[queue timeout after 1s]"), "{h:?}: {tq}");

        let resp_h = c.wait(id_hold, Duration::from_secs(15)).expect("holder response");
        let (th, eh) = common::text_of(&resp_h);
        assert!(!eh && th == "held", "{h:?}: {th}");

        // 3. 执行期整段超时：stage=pump，queue_ms 与 exec_ms 均有值
        let (tt, et) = c.call_text(
            "run_code",
            json!({ "code": "await new Promise((r) => setTimeout(r, 10000));", "cwd": cwd, "timeout_ms": 1000 }),
        );
        assert!(et && tt.contains("[timeout after 1s]"), "{h:?}: {tt}");

        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural, "{h:?}");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 4, "{h:?}: {recs:#?}");

        let ok_rec = &recs[0];
        assert_eq!(ok_rec["blame"], "ok");
        assert!(ok_rec["queue_ms"].as_u64().is_some(), "{ok_rec}");
        assert!(ok_rec["exec_ms"].as_u64().is_some(), "{ok_rec}");

        let q_rec = recs.iter().find(|r| r["outcome"] == "queue_timeout").expect("missing queue_timeout");
        assert_eq!(q_rec["blame"], "workload_limit", "{q_rec}");
        assert_eq!(q_rec["error_code"], "queue_timeout", "{q_rec}");
        assert_eq!(q_rec["stage"], "queue", "{q_rec}");
        assert!(q_rec["queue_ms"].as_u64().is_some_and(|ms| ms >= 800), "queue_ms 应记录实际等待时长: {q_rec}");
        assert!(q_rec.get("exec_ms").is_none(), "排队超时时 exec_ms 必须省略: {q_rec}");

        let t_rec = recs.iter().find(|r| r["outcome"] == "timeout").expect("missing timeout");
        assert_eq!(t_rec["blame"], "workload_limit", "{t_rec}");
        assert_eq!(t_rec["error_code"], "timeout", "{t_rec}");
        assert_eq!(t_rec["stage"], "pump", "{t_rec}");
        assert!(t_rec["queue_ms"].as_u64().is_some(), "{t_rec}");
        assert!(t_rec["exec_ms"].as_u64().is_some_and(|ms| ms >= 800), "{t_rec}");
    }
}

/// 监管层启动前与探测全路径归因：Node 探测、运行时定位（默认缺失 confirmed vs 覆写缺失 env_setup）、
/// 工作目录、启动链路（run_dir_create_failed）与探测期超时。
#[test]
fn supervisor_node_runtime_cwd_and_spawn_attribution() {
    let fake_node = common::fake_node();
    let sys32 = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32");

    for &h in Handshake::matrix() {
        let root = temp_root("stats-sup-paths");
        let stats_dir = root.join("stats");

        // 1. node_not_found（AGY_PTC_NODE 指向缺失文件）
        let missing_node = root.join("no-such-node.exe");
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_NODE", missing_node.to_string_lossy()),
        );
        let (_, is_err) = c.run_code("return 1");
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 2. node_not_found（未设覆写且 PATH 上无 node.exe）
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_NODE", "")
                .env("PATH", sys32.to_string_lossy()),
        );
        let (_, is_err) = c.run_code("return 1");
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 3. node_version_too_old
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_NODE", fake_node.to_string_lossy())
                .env("FAKE_NODE_VERSION", "v22.11.0"),
        );
        let (_, is_err) = c.run_code("return 1");
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 4. node_version_unparseable
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_NODE", fake_node.to_string_lossy())
                .env("FAKE_NODE_VERSION", "mystery-output"),
        );
        let (_, is_err) = c.run_code("return 1");
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 5. 探测期间被调用总 deadline 抢占（timeout + stage=node_probe）
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_NODE", fake_node.to_string_lossy())
                .env("FAKE_SLEEP_MS", "4000")
                .env("FAKE_NODE_VERSION", "v24.0.0"),
        );
        let (t, is_err) = c.call_text(
            "run_code",
            json!({ "code": "return 1", "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 1000 }),
        );
        assert!(is_err && t.contains("[timeout after 1s]"), "{h:?}: {t}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 6. node_probe_spawn_failed（不可执行的坏 exe 文件，携带 os_error）
        let bad_exe = root.join("not-a-pe.exe");
        fs::write(&bad_exe, b"not a valid windows executable").unwrap();
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_NODE", bad_exe.to_string_lossy()),
        );
        let (_, is_err) = c.run_code("return 1");
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 7. runtime_override_missing（显式 AGY_PTC_RUNTIME 缺失 → env_setup）
        let missing_rt = root.join("missing-runtime.cjs");
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_RUNTIME", missing_rt.to_string_lossy()),
        );
        let (_, is_err) = c.run_code("return 1");
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 8. runtime_missing_default（未设覆写、exe 同目录缺默认运行时 → plugin_defect + confirmed）
        let solo_dir = root.join("solo-bin");
        fs::create_dir_all(&solo_dir).unwrap();
        let solo_exe = solo_dir.join("agy-ptc.exe");
        fs::copy(common::exe_path(), &solo_exe).unwrap();
        let mut s = Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy());
        s.exe = solo_exe;
        s.default_runtime = false;
        let mut c = Client::connect_with(h, s);
        let (_, is_err) = c.run_code("return 1");
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 9. cwd_not_found（显式传入不存在 cwd → caller_misuse + cwd_resolve）
        let missing_cwd = root.join("no-such-dir");
        let mut c =
            Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()));
        let (_, is_err) = c.call_text("run_code", json!({ "code": "return 1", "cwd": missing_cwd.to_string_lossy() }));
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 10. run_dir_create_failed（预占 <temp>/runs 为普通文件 → plugin_defect + suspect + spawn + os_error）
        let bad_runs_temp = root.join("bad-runs-temp");
        fs::create_dir_all(&bad_runs_temp).unwrap();
        fs::write(bad_runs_temp.join("runs"), b"block-runs-dir").unwrap();
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_TEMP_DIR", bad_runs_temp.to_string_lossy()),
        );
        let (_, is_err) = c.run_code("return 1");
        assert!(is_err, "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 10, "{h:?}: {recs:#?}");

        // 1 & 2. node_not_found
        for r in [&recs[0], &recs[1]] {
            assert_eq!(r["blame"], "env_setup", "{r}");
            assert_eq!(r["error_code"], "node_not_found", "{r}");
            assert_eq!(r["stage"], "node_probe", "{r}");
            assert!(r.get("confidence").is_none(), "{r}");
        }
        // 3. node_version_too_old
        assert_eq!(recs[2]["blame"], "env_setup", "{}", recs[2]);
        assert_eq!(recs[2]["error_code"], "node_version_too_old", "{}", recs[2]);
        assert_eq!(recs[2]["stage"], "node_probe", "{}", recs[2]);
        // 4. node_version_unparseable
        assert_eq!(recs[3]["blame"], "env_setup", "{}", recs[3]);
        assert_eq!(recs[3]["error_code"], "node_version_unparseable", "{}", recs[3]);
        assert_eq!(recs[3]["stage"], "node_probe", "{}", recs[3]);
        // 5. 探测期被总 deadline 抢占
        assert_eq!(recs[4]["outcome"], "timeout", "{}", recs[4]);
        assert_eq!(recs[4]["blame"], "workload_limit", "{}", recs[4]);
        assert_eq!(recs[4]["error_code"], "timeout", "{}", recs[4]);
        assert_eq!(recs[4]["stage"], "node_probe", "{}", recs[4]);
        // 6. node_probe_spawn_failed
        assert_eq!(recs[5]["blame"], "plugin_defect", "{}", recs[5]);
        assert_eq!(recs[5]["confidence"], "suspect", "{}", recs[5]);
        assert_eq!(recs[5]["error_code"], "node_probe_spawn_failed", "{}", recs[5]);
        assert_eq!(recs[5]["stage"], "node_probe", "{}", recs[5]);
        assert!(recs[5]["os_error"].as_u64().is_some_and(|n| n > 0), "{}", recs[5]);
        // 7. runtime_override_missing
        assert_eq!(recs[6]["blame"], "env_setup", "{}", recs[6]);
        assert_eq!(recs[6]["error_code"], "runtime_override_missing", "{}", recs[6]);
        assert_eq!(recs[6]["stage"], "runtime_locate", "{}", recs[6]);
        assert!(recs[6].get("confidence").is_none(), "{}", recs[6]);
        // 8. runtime_missing_default
        assert_eq!(recs[7]["blame"], "plugin_defect", "{}", recs[7]);
        assert_eq!(recs[7]["confidence"], "confirmed", "{}", recs[7]);
        assert_eq!(recs[7]["error_code"], "runtime_missing_default", "{}", recs[7]);
        assert_eq!(recs[7]["stage"], "runtime_locate", "{}", recs[7]);
        // 9. cwd_not_found
        assert_eq!(recs[8]["blame"], "caller_misuse", "{}", recs[8]);
        assert_eq!(recs[8]["error_code"], "cwd_not_found", "{}", recs[8]);
        assert_eq!(recs[8]["stage"], "cwd_resolve", "{}", recs[8]);
        // 10. run_dir_create_failed
        assert_eq!(recs[9]["blame"], "plugin_defect", "{}", recs[9]);
        assert_eq!(recs[9]["confidence"], "suspect", "{}", recs[9]);
        assert_eq!(recs[9]["error_code"], "run_dir_create_failed", "{}", recs[9]);
        assert_eq!(recs[9]["stage"], "spawn", "{}", recs[9]);
        assert!(recs[9]["os_error"].as_u64().is_some_and(|n| n > 0), "{}", recs[9]);
    }
}

/// Ticket 04 黑盒契约：`cwd` 必填绝对路径全套拒绝矩阵、多错优先级、解析层短路证据（不探 Node、不排队、无 queue_ms/exec_ms）、
/// 以及已存在普通文件绝对路径仍走监管层 `cwd_not_found / cwd_resolve`。
#[test]
fn cwd_contract_validation_short_circuits_before_supervisor_and_file_cwd_hits_resolver() {
    const ERR_MISSING: &str =
        "[error] missing required parameter: cwd (pass an existing absolute workspace or worktree directory)";
    const ERR_EMPTY: &str = "[error] cwd must be a non-empty string";
    const ERR_REL: &str = "[error] cwd must be an absolute path";

    let fake_node = common::fake_node();
    let invalid_cwds: &[(Option<Value>, &str)] = &[
        (None, ERR_MISSING),
        (Some(Value::Null), ERR_MISSING),
        (Some(json!("")), ERR_EMPTY),
        (Some(json!(123)), ERR_EMPTY),
        (Some(json!(".")), ERR_REL),
        (Some(json!("..")), ERR_REL),
        (Some(json!("src")), ERR_REL),
        (Some(json!("E:rel")), ERR_REL),
        (Some(json!(r"\rootrel")), ERR_REL),
        (Some(json!("/rootrel")), ERR_REL),
        (Some(json!("file:///E:/work")), ERR_REL),
    ];

    let make_args = |tool: &str, cwd: Option<&Value>, extra: &[(&str, Value)]| {
        let mut obj = serde_json::Map::new();
        if tool == "run_code" {
            obj.insert("code".into(), json!("return 1"));
        } else {
            obj.insert("argv".into(), json!(["node", "-e", "process.stdout.write('ok')"]));
        }
        if let Some(c) = cwd {
            obj.insert("cwd".into(), c.clone());
        }
        for (k, v) in extra {
            obj.insert((*k).into(), v.clone());
        }
        Value::Object(obj)
    };

    for &h in Handshake::matrix() {
        // 1. 双工具全套非法 cwd + 多错优先级 + fake_node 挂起夹具（证明不触发 Node 版本探测）
        let root = temp_root("cwd-contract-matrix");
        let stats_dir = root.join("stats");
        let hang_gate = root.join("node-hang.flag");
        let hang_pid = root.join("node-hang.flag.pid");
        fs::write(&hang_gate, b"1").unwrap();

        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_NODE", fake_node.to_string_lossy())
                .env("FAKE_NODE_HANG", hang_gate.to_string_lossy()),
        );

        let mut expected_invalid_count = 0usize;
        for tool in ["run_code", "run"] {
            for (cwd, want_err) in invalid_cwds {
                let t0 = std::time::Instant::now();
                let (text, is_err) = c.call_text(tool, make_args(tool, cwd.as_ref(), &[]));
                assert_eq!((text.as_str(), is_err), (*want_err, true), "{h:?} {tool} cwd={cwd:?}");
                assert!(t0.elapsed() < Duration::from_secs(2), "{h:?} {tool} blocked on cwd={cwd:?}");
                expected_invalid_count += 1;
            }
            // 多错并发：主参数优先于 cwd
            let (t_missing_main, e1) = c.call_text(tool, json!({}));
            let want_main = if tool == "run_code" {
                "[error] missing required parameter: code"
            } else {
                "[error] missing required parameter: argv"
            };
            assert_eq!((t_missing_main.as_str(), e1), (want_main, true), "{h:?} {tool}");
            expected_invalid_count += 1;

            let bad_main =
                if tool == "run_code" { json!({ "code": 123, "cwd": "." }) } else { json!({ "argv": [], "cwd": "." }) };
            let want_bad_main =
                if tool == "run_code" { "[error] code must be a string" } else { "[error] argv must not be empty" };
            let (t_bad_main, e2) = c.call_text(tool, bad_main);
            assert_eq!((t_bad_main.as_str(), e2), (want_bad_main, true), "{h:?} {tool}");
            expected_invalid_count += 1;

            // 多错并发：cwd 优先于 timeout_ms / env / max_output_bytes，且不残留半途 clamped
            let (t_cwd_pri, e3) = c.call_text(
                tool,
                make_args(
                    tool,
                    Some(&json!("src")),
                    &[("timeout_ms", json!(1)), ("env", json!(123)), ("max_output_bytes", json!("bad"))],
                ),
            );
            assert_eq!((t_cwd_pri.as_str(), e3), (ERR_REL, true), "{h:?} {tool}");
            expected_invalid_count += 1;
        }
        assert!(!hang_pid.exists(), "{h:?}: invalid cwd must not trigger Node version probe");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), expected_invalid_count, "{h:?}: {recs:#?}");
        for r in &recs {
            assert_eq!(r["outcome"], "invalid_params", "{h:?}: {r}");
            assert_eq!(r["blame"], "caller_misuse", "{h:?}: {r}");
            assert_eq!(r["error_code"], "invalid_params", "{h:?}: {r}");
            assert_eq!(r["stage"], "mcp_parse", "{h:?}: {r}");
            assert!(r.get("queue_ms").is_none(), "{h:?}: invalid_params must omit queue_ms: {r}");
            assert!(r.get("exec_ms").is_none(), "{h:?}: invalid_params must omit exec_ms: {r}");
            assert!(r.get("clamped").is_none(), "{h:?}: invalid_params must omit clamped: {r}");
        }

        // 2. 单并发槽位占满时，非法 cwd 立即返回不排队；同时覆盖已存在普通文件绝对路径 -> cwd_not_found / cwd_resolve
        let root2 = temp_root("cwd-contract-slot");
        let stats_dir2 = root2.join("stats");
        let started_flag = root2.join("started.flag");
        let release_flag = root2.join("release.flag");
        let regular_file = root2.join("regular.txt");
        fs::write(&regular_file, b"not a directory").unwrap();
        let valid_cwd = common::repo_root().to_string_lossy().into_owned();

        let mut c2 = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir2.to_string_lossy())
                .env("AGY_PTC_MAX_CONCURRENCY", "1"),
        );

        let id_hold = c2.alloc_id();
        let hold_code = format!(
            "const fs = require('node:fs'); fs.writeFileSync({}, '1'); \
             while (!fs.existsSync({})) await new Promise((r) => setTimeout(r, 20)); \
             return 'held';",
            common::path_js(&started_flag),
            common::path_js(&release_flag)
        );
        c2.send_call(id_hold, "run_code", json!({ "code": hold_code, "cwd": valid_cwd, "timeout_ms": 15000 }));
        assert!(common::wait_until(Duration::from_secs(15), || started_flag.is_file()), "{h:?}: holder did not start");

        for tool in ["run_code", "run"] {
            let t0 = std::time::Instant::now();
            let (text, is_err) = c2.call_text(tool, make_args(tool, None, &[("timeout_ms", json!(5000))]));
            assert_eq!((text.as_str(), is_err), (ERR_MISSING, true), "{h:?} {tool} while slot full");
            assert!(t0.elapsed() < Duration::from_secs(2), "{h:?} {tool} waited on slot: {:?}", t0.elapsed());

            let t1 = std::time::Instant::now();
            let (text2, is_err2) =
                c2.call_text(tool, make_args(tool, Some(&json!("src")), &[("timeout_ms", json!(5000))]));
            assert_eq!((text2.as_str(), is_err2), (ERR_REL, true), "{h:?} {tool} while slot full");
            assert!(t1.elapsed() < Duration::from_secs(2), "{h:?} {tool} waited on slot: {:?}", t1.elapsed());
        }

        fs::write(&release_flag, b"go").unwrap();
        let resp_h = c2.wait(id_hold, Duration::from_secs(15)).expect("holder response");
        assert_eq!(common::text_of(&resp_h), ("held".to_string(), false), "{h:?}");

        for tool in ["run_code", "run"] {
            let (t_file, e_file) =
                c2.call_text(tool, make_args(tool, Some(&json!(regular_file.to_string_lossy())), &[]));
            assert!(
                e_file && t_file.starts_with("[error] ") && t_file.contains("cwd does not exist or is not a directory"),
                "{h:?} {tool}: {t_file}"
            );
        }
        assert!(c2.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        let recs2 = read_jsonl_records(&stats_dir2);
        assert_eq!(recs2.len(), 7, "{h:?}: {recs2:#?}");
        let invalid_recs: Vec<&Value> = recs2.iter().filter(|r| r["outcome"] == "invalid_params").collect();
        assert_eq!(invalid_recs.len(), 4, "{h:?}: {recs2:#?}");
        for r in invalid_recs {
            assert!(r.get("queue_ms").is_none(), "{h:?}: {r}");
            assert!(r.get("exec_ms").is_none(), "{h:?}: {r}");
        }
        let file_cwd_recs: Vec<&Value> = recs2.iter().filter(|r| r["error_code"] == "cwd_not_found").collect();
        assert_eq!(file_cwd_recs.len(), 2, "{h:?}: {recs2:#?}");
        for r in file_cwd_recs {
            assert_eq!(r["blame"], "caller_misuse", "{h:?}: {r}");
            assert_eq!(r["stage"], "cwd_resolve", "{h:?}: {r}");
            assert!(r["queue_ms"].as_u64().is_some(), "{h:?}: {r}");
        }
    }
}

/// Node 版本探测自身 5 秒超时（区别于调用总 deadline）→ env_setup + node_probe_timeout。
#[test]
fn node_probe_5s_timeout_maps_to_env_setup() {
    let fake_node = common::fake_node();
    for &h in Handshake::matrix() {
        let root = temp_root("stats-probe-timeout");
        let stats_dir = root.join("stats");
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_NODE", fake_node.to_string_lossy())
                .env("FAKE_SLEEP_MS", "6500")
                .env("FAKE_NODE_VERSION", "v24.0.0"),
        );
        let (t, is_err) = c.call_text(
            "run_code",
            json!({ "code": "return 1", "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 15000 }),
        );
        assert!(is_err && t.contains("did not finish within 5s"), "{h:?}: {t}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 1, "{h:?}: {recs:#?}");
        assert_eq!(recs[0]["outcome"], "failed", "{}", recs[0]);
        assert_eq!(recs[0]["blame"], "env_setup", "{}", recs[0]);
        assert_eq!(recs[0]["error_code"], "node_probe_timeout", "{}", recs[0]);
        assert_eq!(recs[0]["stage"], "node_probe", "{}", recs[0]);
        assert!(recs[0].get("confidence").is_none(), "{}", recs[0]);
    }
}

/// 结果协议读取全路径归因：runtime_version_mismatch、meta_missing、meta_read_failed、meta_corrupt、
/// meta_unknown_status、return_file_missing、return_read_failed、meta.json errorCode/line/stats 透传与宽容降级。
#[test]
fn meta_and_return_protocol_attribution() {
    let ver = env!("CARGO_PKG_VERSION");
    let fake_rt_dir = temp_root("stats-fake-rt");
    let fake_rt = fake_rt_dir.join("fake-runtime.cjs");
    let js = format!(
        r#"
'use strict';
const fs = require('node:fs');
let d = '';
process.stdin.on('data', (c) => (d += c)).on('end', () => {{
  const p = JSON.parse(d);
  const ver = {ver};
  const writeMeta = (obj) => fs.writeFileSync(p.metaPath, JSON.stringify(obj));
  switch (p.code) {{
    case 'version_mismatch':
      writeMeta({{ status: 'completed', runtimeVersion: '0.0.0-mismatch', hasReturn: false }});
      break;
    case 'meta_missing':
      break;
    case 'meta_read_failed':
      fs.mkdirSync(p.metaPath);
      break;
    case 'meta_corrupt_json':
      fs.writeFileSync(p.metaPath, '{{not valid json');
      break;
    case 'meta_corrupt_no_status':
      writeMeta({{ runtimeVersion: ver, hasReturn: false }});
      break;
    case 'meta_unknown_status':
      writeMeta({{ status: 'mystery_status', runtimeVersion: ver, message: 'odd state' }});
      break;
    case 'return_file_missing':
      writeMeta({{ status: 'completed', runtimeVersion: ver, hasReturn: true }});
      break;
    case 'return_read_failed':
      fs.mkdirSync(p.returnPath);
      writeMeta({{ status: 'completed', runtimeVersion: ver, hasReturn: true }});
      break;
    case 'err_user_runtime':
      writeMeta({{ status: 'error', runtimeVersion: ver, errorCode: 'user_runtime_error', message: 'Error: boom', line: 7 }});
      break;
    case 'err_js_syntax':
      writeMeta({{ status: 'error', runtimeVersion: ver, errorCode: 'js_syntax_error', message: 'SyntaxError: bad', line: 2 }});
      break;
    case 'err_pwsh_not_found':
      writeMeta({{ status: 'error', runtimeVersion: ver, errorCode: 'pwsh_not_found', message: 'pwsh missing' }});
      break;
    case 'err_unattributed':
      writeMeta({{ status: 'error', runtimeVersion: ver, errorCode: 'unattributed_uncaught', message: 'Error: async', line: 9 }});
      break;
    case 'err_internal':
      writeMeta({{ status: 'error', runtimeVersion: ver, errorCode: 'runtime_internal_error', message: 'internal bug' }});
      break;
    case 'err_return_write':
      writeMeta({{ status: 'error', runtimeVersion: ver, errorCode: 'return_write_failed', message: 'disk full' }});
      break;
    case 'err_missing_code':
      writeMeta({{ status: 'error', runtimeVersion: ver, message: 'legacy runtime error' }});
      break;
    case 'err_unknown_code':
      writeMeta({{ status: 'error', runtimeVersion: ver, errorCode: 'future_unknown_code', message: 'unknown' }});
      break;
    case 'ok_with_stats':
      fs.writeFileSync(p.returnPath, 'ok-stats');
      writeMeta({{
        status: 'completed',
        runtimeVersion: ver,
        hasReturn: true,
        stats: {{ run: 3, pwsh: 1, bash: 2, nonZero: 1, spawnError: 1, timedOut: 0, truncated: 1, helperBytes: 4096 }}
      }});
      break;
    case 'ok_with_corrupt_stats':
      fs.writeFileSync(p.returnPath, 'ok-bad-stats');
      writeMeta({{
        status: 'completed',
        runtimeVersion: ver,
        hasReturn: true,
        stats: {{ run: 'not-a-number' }}
      }});
      break;
  }}
}});
"#,
        ver = common::js_str(ver)
    );
    fs::write(&fake_rt, js).unwrap();

    for &h in Handshake::matrix() {
        let root = temp_root("stats-meta-proto");
        let stats_dir = root.join("stats");
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_RUNTIME", fake_rt.to_string_lossy()),
        );

        let cases = [
            "version_mismatch",
            "meta_missing",
            "meta_read_failed",
            "meta_corrupt_json",
            "meta_corrupt_no_status",
            "meta_unknown_status",
            "return_file_missing",
            "return_read_failed",
            "err_user_runtime",
            "err_js_syntax",
            "err_pwsh_not_found",
            "err_unattributed",
            "err_internal",
            "err_return_write",
            "err_missing_code",
            "err_unknown_code",
            "ok_with_stats",
            "ok_with_corrupt_stats",
        ];
        for name in cases {
            let (text, is_err) = c.run_code(name);
            let expect_ok = name.starts_with("ok_");
            assert_eq!(is_err, !expect_ok, "{h:?} case {name}: {text}");
        }
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), cases.len(), "{h:?}: {recs:#?}");

        let check = |i: usize, blame: &str, code: &str, stage: &str, conf: Option<&str>| {
            let r = &recs[i];
            assert_eq!(r["blame"], blame, "case {}: {r}", cases[i]);
            assert_eq!(r["error_code"], code, "case {}: {r}", cases[i]);
            assert_eq!(r["stage"], stage, "case {}: {r}", cases[i]);
            match conf {
                Some(c) => assert_eq!(r["confidence"], c, "case {}: {r}", cases[i]),
                None => assert!(r.get("confidence").is_none(), "case {}: {r}", cases[i]),
            }
        };

        check(0, "plugin_defect", "runtime_version_mismatch", "meta_read", Some("confirmed"));
        check(1, "plugin_defect", "meta_missing", "meta_read", Some("suspect"));
        assert!(recs[1]["os_error"].as_u64().is_some_and(|n| n > 0), "{}", recs[1]);
        check(2, "plugin_defect", "meta_read_failed", "meta_read", Some("suspect"));
        assert!(recs[2]["os_error"].as_u64().is_some_and(|n| n > 0), "{}", recs[2]);
        check(3, "plugin_defect", "meta_corrupt", "meta_read", Some("confirmed"));
        check(4, "plugin_defect", "meta_corrupt", "meta_read", Some("confirmed"));
        check(5, "plugin_defect", "meta_unknown_status", "meta_read", Some("confirmed"));
        check(6, "plugin_defect", "return_file_missing", "return_read", Some("confirmed"));
        assert!(recs[6]["os_error"].as_u64().is_some_and(|n| n > 0), "{}", recs[6]);
        check(7, "plugin_defect", "return_read_failed", "return_read", Some("suspect"));
        assert!(recs[7]["os_error"].as_u64().is_some_and(|n| n > 0), "{}", recs[7]);

        check(8, "caller_code_error", "user_runtime_error", "runtime_exec", None);
        assert_eq!(recs[8]["error_line"], 7, "{}", recs[8]);
        check(9, "caller_misuse", "js_syntax_error", "runtime_compile", None);
        assert_eq!(recs[9]["error_line"], 2, "{}", recs[9]);
        check(10, "env_setup", "pwsh_not_found", "runtime_helper", None);
        check(11, "plugin_defect", "unattributed_uncaught", "runtime_exec", Some("suspect"));
        assert_eq!(recs[11]["error_line"], 9, "{}", recs[11]);
        check(12, "plugin_defect", "runtime_internal_error", "runtime_exec", Some("confirmed"));
        check(13, "plugin_defect", "return_write_failed", "runtime_result", Some("suspect"));
        check(14, "plugin_defect", "runtime_error_unclassified", "runtime_exec", Some("suspect"));
        check(15, "plugin_defect", "runtime_error_unclassified", "runtime_exec", Some("suspect"));

        // 合法 stats → snake_case helpers
        assert_eq!(recs[16]["blame"], "ok", "{}", recs[16]);
        assert_eq!(
            recs[16]["helpers"],
            json!({
                "run": 3, "pwsh": 1, "bash": 2, "non_zero": 1,
                "spawn_error": 1, "timed_out": 0, "truncated": 1, "helper_bytes": 4096
            }),
            "{}",
            recs[16]
        );
        // 损坏 stats 宽容降级：静默忽略，不影响 ok
        assert_eq!(recs[17]["blame"], "ok", "{}", recs[17]);
        assert!(recs[17].get("helpers").is_none(), "{}", recs[17]);
    }
}

/// program_unfinished、unclean 辅助标志、孤儿管道预期 CancelIoEx 不误报 pump_io_error，
/// 以及真实 stdin 写失败在"合法完成优先（ok + pump_io_error）"与"无元数据（pump_stdin_write_failed）"两种语义下的区分。
#[test]
fn pump_priority_unclean_and_program_unfinished() {
    let ver = env!("CARGO_PKG_VERSION");
    let rt_dir = temp_root("stats-pump-rt");
    let complete_no_stdin = rt_dir.join("complete-no-stdin.cjs");
    fs::write(
        &complete_no_stdin,
        format!(
            r#"
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const runs = path.join(process.env.AGY_PTC_TEST_TEMP_DIR, 'runs');
const entries = fs.readdirSync(runs);
const dir = path.join(runs, entries[entries.length - 1]);
fs.writeFileSync(path.join(dir, 'return.txt'), 'fast-ok');
fs.writeFileSync(path.join(dir, 'meta.json'), JSON.stringify({{
  status: 'completed', runtimeVersion: {ver}, hasReturn: true
}}));
process.exit(0);
"#,
            ver = common::js_str(ver)
        ),
    )
    .unwrap();

    let crash_no_stdin = rt_dir.join("crash-no-stdin.cjs");
    fs::write(&crash_no_stdin, "process.exit(1);\n").unwrap();

    for &h in Handshake::matrix() {
        let root = temp_root("stats-pump-flags");
        let stats_dir = root.join("stats");
        let node_js = common::path_js(&common::node_exe());

        // 1-3: 真实运行时测试 program_unfinished、unclean 与孤儿管道预期 CancelIoEx
        let mut c =
            Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()));

        // 1. program_unfinished（按 status 直接映射 caller_misuse，不依赖 errorCode）
        let (t1, e1) = c.run_code("await new Promise(() => {});");
        assert!(e1 && t1.contains("program did not finish"), "{h:?}: {t1}");

        // 2. unclean：单条子命令超时但程序正常完成 → blame=ok, unclean=true
        let unclean_code = format!(
            "const r = await run({node_js}, ['-e', 'setTimeout(() => {{}}, 10000)'], {{ timeoutMs: 200 }}); return r.timedOut;"
        );
        let (t2, e2) = c.run_code(&unclean_code);
        assert_eq!((t2.as_str(), e2), ("true", false), "{h:?}");

        // 3. 孤儿管道排空触发预期 CancelIoEx：不应误报 pump_io_error
        let orphan_code = format!(
            "const {{ spawn }} = require('node:child_process');\n\
             const child = spawn({node_js}, ['-e', 'setTimeout(() => {{}}, 800)'], {{ stdio: 'inherit', detached: true, windowsHide: true }});\n\
             child.unref();\n\
             return 'orphan-ok';"
        );
        let (t3, e3) = c.run_code(&orphan_code);
        assert_eq!((t3.as_str(), e3), ("orphan-ok", false), "{h:?}");
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 4. 合法完成元数据优先 + stdin 写管道异常 → blame=ok, pump_io_error=true
        let big_code = " ".repeat(512 * 1024);
        let temp4 = root.join("temp4");
        fs::create_dir_all(&temp4).unwrap();
        let mut c4 = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_TEMP_DIR", temp4.to_string_lossy())
                .env("AGY_PTC_RUNTIME", complete_no_stdin.to_string_lossy()),
        );
        let (t4, e4) = c4.run_code(&big_code);
        assert_eq!((t4.as_str(), e4), ("fast-ok", false), "{h:?}");
        assert!(c4.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        // 5. 无元数据 + stdin 写管道异常 → plugin_defect(suspect), pump_stdin_write_failed, stage=pump, os_error
        let temp5 = root.join("temp5");
        fs::create_dir_all(&temp5).unwrap();
        let mut c5 = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_TEMP_DIR", temp5.to_string_lossy())
                .env("AGY_PTC_RUNTIME", crash_no_stdin.to_string_lossy()),
        );
        let (_, e5) = c5.run_code(&big_code);
        assert!(e5, "{h:?}");
        assert!(c5.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 5, "{h:?}: {recs:#?}");

        // 1. program_unfinished
        assert_eq!(recs[0]["blame"], "caller_misuse", "{}", recs[0]);
        assert_eq!(recs[0]["error_code"], "program_unfinished", "{}", recs[0]);
        assert_eq!(recs[0]["stage"], "runtime_exec", "{}", recs[0]);

        // 2. unclean
        assert_eq!(recs[1]["blame"], "ok", "{}", recs[1]);
        assert_eq!(recs[1]["unclean"], true, "{}", recs[1]);
        assert!(recs[1].get("pump_io_error").is_none(), "{}", recs[1]);

        // 3. 孤儿管道预期 CancelIoEx 不误报 pump_io_error
        assert_eq!(recs[2]["blame"], "ok", "{}", recs[2]);
        assert!(recs[2].get("pump_io_error").is_none(), "预期 CancelIoEx 不得误报 pump_io_error: {}", recs[2]);

        // 4. 合法完成元数据优先 + pump_io_error
        assert_eq!(recs[3]["outcome"], "completed", "{}", recs[3]);
        assert_eq!(recs[3]["blame"], "ok", "{}", recs[3]);
        assert_eq!(recs[3]["pump_io_error"], true, "{}", recs[3]);

        // 5. pump_stdin_write_failed
        assert_eq!(recs[4]["outcome"], "failed", "{}", recs[4]);
        assert_eq!(recs[4]["blame"], "plugin_defect", "{}", recs[4]);
        assert_eq!(recs[4]["confidence"], "suspect", "{}", recs[4]);
        assert_eq!(recs[4]["error_code"], "pump_stdin_write_failed", "{}", recs[4]);
        assert_eq!(recs[4]["stage"], "pump", "{}", recs[4]);
        assert!(recs[4]["os_error"].as_u64().is_some_and(|n| n > 0), "{}", recs[4]);
    }
}
