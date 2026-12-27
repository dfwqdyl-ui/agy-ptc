use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;

use super::build_meta::{MAX_BUILD_ID_BYTES, format_git_build_id, is_valid_build_id};
use super::cli::{IndexedRecord, LoadedStats, QueryOpts, build_json_report, render_text_summary};
use super::metrics::nearest_rank_percentile;
use super::path::{
    DirReadState, ensure_safe_stats_dir, lock_file_exclusive_try, looks_like_unc, open_lock_file_safe,
    validate_stats_dir_for_read,
};
use super::record::{
    Blame, CallRecord, Confidence, ERROR_HEAD_MAX_BYTES, ErrorSubcode, HelperStats, INPUT_PREVIEW_MAX_BYTES,
    MAX_LINE_BYTES, Outcome, Stage, StashStats, Tool, format_cwd_name, format_error_head, format_input_preview,
    normalize_exe, truncate_utf8,
};
use super::time::{
    RETENTION_DAYS, UtcTimestamp, days_in_month, is_month_expired, parse_month_file_name, parse_rfc3339_utc,
};
use super::writer::{StatsDrain, StatsWriter, cleanup_expired_in, start_writer_in, start_writer_with_clock};
use crate::config::{ResolvedStatsDir, StatsDirOrigin};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("agy-ptc-stats-ut-{}-{}-{n}", std::process::id(), tag));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn create_junction(link: &Path, target: &Path) {
    let out = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(target).output().expect("run mklink /J");
    assert!(out.status.success(), "mklink /J failed: {}", String::from_utf8_lossy(&out.stderr));
}

fn remove_junction(link: &Path) {
    let _ = Command::new("cmd").args(["/C", "rmdir"]).arg(link).output();
}

#[test]
fn utc_time_roundtrip_and_month_helpers() {
    let t = UtcTimestamp::from_epoch_secs(0);
    assert_eq!(t.format_rfc3339(), "1970-01-01T00:00:00Z");
    assert_eq!(t.file_name(), "calls-1970-01.jsonl");
    assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z"), Some(0));

    // 闰年 2024-02-29 合法，非闰年 2025-02-29 非法
    let leap = parse_rfc3339_utc("2024-02-29T23:59:59Z").expect("leap day");
    assert_eq!(UtcTimestamp::from_epoch_secs(leap).format_rfc3339(), "2024-02-29T23:59:59Z");
    assert_eq!(parse_rfc3339_utc("2025-02-29T00:00:00Z"), None);
    assert_eq!(
        parse_rfc3339_utc("0000-01-01T00:00:00Z").map(|s| UtcTimestamp::from_epoch_secs(s).format_rfc3339()).as_deref(),
        Some("0000-01-01T00:00:00Z")
    );
    assert_eq!(
        parse_rfc3339_utc("9999-12-31T23:59:59Z").map(|s| UtcTimestamp::from_epoch_secs(s).format_rfc3339()).as_deref(),
        Some("9999-12-31T23:59:59Z")
    );
    // 兼容可归一化历史月份/日期（如 2026-+2-01），经 epoch 重新格式化后为规范 RFC3339 UTC
    let non_canonical = parse_rfc3339_utc("2026-+2-01T00:00:00Z").expect("legacy signed month must remain readable");
    assert_eq!(UtcTimestamp::from_epoch_secs(non_canonical).format_rfc3339(), "2026-02-01T00:00:00Z");
    assert_eq!(days_in_month(2024, 2), 29);
    assert_eq!(days_in_month(2025, 2), 28);
    assert_eq!(days_in_month(2000, 2), 29);
    assert_eq!(days_in_month(1900, 2), 28);

    assert_eq!(parse_month_file_name("calls-2026-12.jsonl"), Some((2026, 12)));
    assert_eq!(parse_month_file_name("calls-2026-00.jsonl"), None);
    assert_eq!(parse_month_file_name("calls-2026-13.jsonl"), None);
    assert_eq!(parse_month_file_name("other-2026-12.jsonl"), None);
}

#[test]
fn record_serialization_respects_4096_byte_hard_cap_and_utf8_truncation() {
    assert_eq!(truncate_utf8("你好世界", 6), "你好");
    assert_eq!(truncate_utf8("你好世界", 7), "你好");

    let mut rec = CallRecord::new_minimal(
        "2026-12-13T04:00:00Z".into(),
        "0.1.0".into(),
        Tool::RunCode,
        Outcome::Failed,
        Blame::PluginDefect,
        42,
    );
    rec.error_code = Some("runtime_error_unclassified".into());
    rec.stage = Some(Stage::RuntimeExec);
    rec.confidence = Some(Confidence::Suspect);
    rec.cwd_name = Some("a".repeat(2000));
    rec.error_head = Some("b".repeat(2000));
    rec.input_preview = Some("c".repeat(2000));
    rec.clamped = (0..300).map(|i| format!("timeout_ms={i}")).collect();

    let line = rec.serialize_line();
    assert!(line.len() < MAX_LINE_BYTES, "line len {} + 1 exceeds cap", line.len());
    let parsed = CallRecord::from_json_bytes(line.as_bytes()).expect("degraded line must stay valid v1 json");
    assert_eq!(parsed.v, 1);
    assert_eq!(parsed.tool, Tool::RunCode);
    assert_eq!(parsed.outcome, Outcome::Failed);
    assert_eq!(parsed.blame, Blame::PluginDefect);
    assert_eq!(parsed.total_ms, 42);

    // 未知版本与非法 UTF-8 均返回 None
    assert!(CallRecord::from_json_bytes(br#"{"v":2,"ts":"2026-12-13T04:00:00Z","build":"0.1.0","tool":"run","outcome":"completed","blame":"ok","total_ms":1}"#).is_none());
    assert!(CallRecord::from_json_bytes(&[0xff, 0xfe, b'{']).is_none());
}

/// 取一条全可选字段齐备的 `user_runtime_error` 记录，`pad` 控制不可省略部分之外的行长。
fn padded_record(pad: usize) -> CallRecord {
    let mut rec = CallRecord::new_minimal(
        "2026-12-13T04:00:00Z".into(),
        "0.1.0".into(),
        Tool::RunCode,
        Outcome::Failed,
        Blame::CallerCodeError,
        42,
    );
    rec.error_code = Some("user_runtime_error".into());
    rec.error_subcode = Some(ErrorSubcode::ChildProcessError);
    rec.helpers = Some(HelperStats {
        run: 9,
        helper_bytes: 100,
        queued: Some(1),
        peak_concurrency: Some(8),
        ..Default::default()
    });
    rec.stash = Some(StashStats { writes: 3, reads: 2, hits: 1, deletes: 0 });
    rec.error_head = Some("ctx".into());
    rec.clamped = vec!["x".repeat(pad)];
    rec
}

/// 整行 4096 字节硬上限的四级降级：完整 → 去调试上下文 → 去排队/峰值/stash 埋点 → 只留核心字段；错误子码始终保留。
/// 逐字节加长 `clamped`，四级必须依次出现，且每一级都只在上一级确实超限时才启用。
#[test]
fn serialize_line_degrades_in_four_levels_and_always_keeps_subcode() {
    let mut levels: Vec<usize> = Vec::new();
    for pad in 3_000..4_200 {
        let line = padded_record(pad).serialize_line();
        assert!(line.len() < MAX_LINE_BYTES, "pad={pad}: {} + 换行超限", line.len());
        let back = CallRecord::from_json_bytes(line.as_bytes()).expect("降级后仍是合法 v1 记录");
        assert_eq!(back.error_subcode, Some(ErrorSubcode::ChildProcessError), "pad={pad}");
        assert_eq!(back.error_code.as_deref(), Some("user_runtime_error"), "pad={pad}");
        let level = match (back.error_head.is_some(), back.stash.is_some(), back.helpers) {
            (true, true, Some(h)) if h.queued == Some(1) && h.peak_concurrency == Some(8) => 1,
            (false, true, Some(h)) if h.queued == Some(1) && h.peak_concurrency == Some(8) => 2,
            (false, false, Some(h)) if h.queued.is_none() && h.peak_concurrency.is_none() && h.run == 9 => 3,
            (false, false, None) => 4,
            other => panic!("pad={pad}：不属于任何一级：{other:?}"),
        };
        assert_eq!(!back.clamped.is_empty(), level < 4, "pad={pad}");
        // 刚跨进下一级的那一行，用上一级的写法恰好多 1 字节：下面用行长回弹证明没有提前降级
        if levels.last() != Some(&level) {
            levels.push(level);
            if level > 1 {
                assert_eq!(padded_record(pad - 1).serialize_line().len(), MAX_LINE_BYTES - 1, "第 {level} 级启用过早");
            }
        }
    }
    assert_eq!(levels, [1, 2, 3, 4]);
}

/// JSONL 往返与非法字段隔离：0 如实写出、缺失为 None；坏子码、坏 stash 只丢该字段；坏 queued/peak 丢整个 helpers。
#[test]
fn record_new_fields_roundtrip_and_isolate_corruption() {
    let parse = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut v: serde_json::Value = serde_json::from_str(&padded_record(1).serialize_line()).unwrap();
        edit(&mut v);
        CallRecord::from_json_bytes(v.to_string().as_bytes()).expect("新增字段损坏不得丢整条记录")
    };
    assert_eq!(parse(&|_| ()), padded_record(1));

    // 0 与历史缺失可区分
    let mut zero = padded_record(1);
    zero.helpers = Some(HelperStats { queued: Some(0), peak_concurrency: Some(0), ..Default::default() });
    let v: serde_json::Value = serde_json::from_str(&zero.serialize_line()).unwrap();
    assert_eq!((&v["helpers"]["queued"], &v["helpers"]["peak_concurrency"]), (&json!(0), &json!(0)));
    zero.helpers = Some(HelperStats::default());
    let v: serde_json::Value = serde_json::from_str(&zero.serialize_line()).unwrap();
    assert!(v["helpers"].get("queued").is_none() && v["helpers"].get("peak_concurrency").is_none(), "{v}");
    assert_eq!(CallRecord::from_json_bytes(v.to_string().as_bytes()).unwrap().helpers, Some(HelperStats::default()));

    // 十个子码全部往返；白名单外、非字符串、或跟在其他主码后面的一律丢弃
    for code in [
        "module_not_found",
        "fs_error",
        "assertion_error",
        "child_process_error",
        "syntax_error",
        "type_error",
        "reference_error",
        "range_error",
        "thrown_error",
        "other",
    ] {
        let rec = parse(&|v| v["error_subcode"] = json!(code));
        assert_eq!(rec.error_subcode.map(ErrorSubcode::as_str), Some(code));
        let line: serde_json::Value = serde_json::from_str(&rec.serialize_line()).unwrap();
        assert_eq!(line["error_subcode"], code);
        let other_main = parse(&|v| {
            v["error_subcode"] = json!(code);
            v["error_code"] = json!("unattributed_uncaught");
        });
        assert_eq!(other_main.error_subcode, None, "{code}");
    }
    for bad in [json!("C:\\secret\\path"), json!("Fs_Error"), json!(""), json!(1), json!(null)] {
        let rec = parse(&|v| v["error_subcode"] = bad.clone());
        assert_eq!(rec, CallRecord { error_subcode: None, ..padded_record(1) }, "{bad}");
    }

    // stash：非对象、缺字段、非法值、hits > reads、全零都归一为 None，其余字段不受影响
    for bad in [
        json!("x"),
        json!({"writes": 1, "reads": 1, "hits": 1}),
        json!({"writes": -1, "reads": 1, "hits": 1, "deletes": 0}),
        json!({"writes": 1.5, "reads": 1, "hits": 1, "deletes": 0}),
        json!({"writes": 1, "reads": 1, "hits": 2, "deletes": 0}),
        json!({"writes": 0, "reads": 0, "hits": 0, "deletes": 0}),
    ] {
        let rec = parse(&|v| v["stash"] = bad.clone());
        assert_eq!(rec, CallRecord { stash: None, ..padded_record(1) }, "{bad}");
    }

    // queued/peak_concurrency 存在但不是非负整数：整个 helpers 视为损坏，记录其余部分保留
    for key in ["queued", "peak_concurrency"] {
        for bad in [json!(-1), json!("1"), json!(1.5), json!(null)] {
            let rec = parse(&|v| v["helpers"][key] = bad.clone());
            assert_eq!(rec, CallRecord { helpers: None, ..padded_record(1) }, "{key}={bad}");
        }
        let rec = parse(&|v| drop(v["helpers"].as_object_mut().unwrap().remove(key)));
        let h = rec.helpers.expect("缺单个键按旧日志处理");
        assert_eq!((h.queued.is_none(), h.peak_concurrency.is_none()), (key == "queued", key != "queued"));
    }
}

#[test]
fn path_security_rejects_unc_and_junctions() {
    for unc in [
        r"\\127.0.0.1\share\stats",
        r"\\?\UNC\127.0.0.1\share\stats",
        r"\\.\UNC\127.0.0.1\share\stats",
        "//127.0.0.1/share/stats",
    ] {
        assert!(looks_like_unc(Path::new(unc)), "looks_like_unc must reject {unc}");
        let dir = ResolvedStatsDir { path: PathBuf::from(unc), origin: StatsDirOrigin::Custom };
        assert!(ensure_safe_stats_dir(&dir).is_err(), "write must reject UNC {unc}");
        assert!(
            matches!(validate_stats_dir_for_read(&dir), DirReadState::UnsafeOrUnreadable(_)),
            "read must reject UNC {unc}"
        );
    }

    let root = temp_dir("junction");
    let real_target = root.join("real");
    fs::create_dir_all(&real_target).unwrap();
    let junc = root.join("junc");
    create_junction(&junc, &real_target);

    // 1. 自定义目录中间祖先为 junction
    let nested = ResolvedStatsDir { path: junc.join("nested").join("stats"), origin: StatsDirOrigin::Custom };
    assert!(ensure_safe_stats_dir(&nested).is_err());
    assert!(matches!(validate_stats_dir_for_read(&nested), DirReadState::UnsafeOrUnreadable(_)));

    // 2. 自定义目录目标自身为 junction
    let direct = ResolvedStatsDir { path: junc.clone(), origin: StatsDirOrigin::Custom };
    assert!(ensure_safe_stats_dir(&direct).is_err());
    assert!(matches!(validate_stats_dir_for_read(&direct), DirReadState::UnsafeOrUnreadable(_)));

    // 3. 默认目录 %LOCALAPPDATA%\agy-ptc\stats 中 agy-ptc 为 junction
    let fake_local = root.join("local");
    fs::create_dir_all(&fake_local).unwrap();
    let fake_agy = fake_local.join("agy-ptc");
    create_junction(&fake_agy, &real_target);
    let default_dir = ResolvedStatsDir {
        path: fake_agy.join("stats"),
        origin: StatsDirOrigin::Default { trusted_prefix: fake_local.clone() },
    };
    assert!(ensure_safe_stats_dir(&default_dir).is_err());
    assert!(matches!(validate_stats_dir_for_read(&default_dir), DirReadState::UnsafeOrUnreadable(_)));

    // 4. 目标路径为普通文件
    let plain_file = root.join("not-a-dir");
    fs::write(&plain_file, b"hi").unwrap();
    let file_dir = ResolvedStatsDir { path: plain_file, origin: StatsDirOrigin::Custom };
    assert!(ensure_safe_stats_dir(&file_dir).is_err());
    assert!(matches!(validate_stats_dir_for_read(&file_dir), DirReadState::UnsafeOrUnreadable(_)));

    remove_junction(&fake_agy);
    remove_junction(&junc);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn path_security_allows_local_verbatim_disk_path_while_rejecting_unc() {
    assert!(!looks_like_unc(Path::new(r"\\?\C:\temp\stats")));
    assert!(!looks_like_unc(Path::new(r"\\?\c:\temp\stats")));
    assert!(looks_like_unc(Path::new(r"\\server\share\stats")));
    assert!(looks_like_unc(Path::new(r"\\?\UNC\server\share\stats")));
    assert!(looks_like_unc(Path::new(r"\\.\UNC\server\share\stats")));
    assert!(looks_like_unc(Path::new(r"\??\UNC\server\share\stats")));

    let root = temp_dir("verbatim");
    let stats_dir = root.join("stats");
    let abs = std::path::absolute(&stats_dir).unwrap();
    let abs_str = abs.to_string_lossy();
    let verbatim_path =
        if abs_str.starts_with(r"\\?\") { abs.clone() } else { PathBuf::from(format!(r"\\?\{abs_str}")) };
    assert!(!looks_like_unc(&verbatim_path));

    let resolved = ResolvedStatsDir { path: verbatim_path.clone(), origin: StatsDirOrigin::Custom };
    assert!(matches!(validate_stats_dir_for_read(&resolved), DirReadState::Missing));
    assert_eq!(ensure_safe_stats_dir(&resolved).unwrap(), verbatim_path);
    assert!(matches!(validate_stats_dir_for_read(&resolved), DirReadState::Ready(p) if p == verbatim_path));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn writer_repairs_missing_trailing_newline_and_skips_on_lock_contention() {
    let root = temp_dir("writer");
    let stats_dir = root.join("stats");
    let resolved = ResolvedStatsDir { path: stats_dir.clone(), origin: StatsDirOrigin::Custom };
    fs::create_dir_all(&stats_dir).unwrap();

    // 预置缺换行残尾
    let month_file = stats_dir.join("calls-2026-12.jsonl");
    fs::write(&month_file, b"{\"broken\":123").unwrap();

    let (writer, drain): (StatsWriter, StatsDrain) = start_writer_in(Some(resolved.clone()));
    writer.try_send(CallRecord::new_minimal(
        "2026-12-13T04:00:00Z".into(),
        "0.1.0".into(),
        Tool::Run,
        Outcome::Completed,
        Blame::Ok,
        10,
    ));
    assert!(drain.drain(Duration::from_millis(500)));

    let content = fs::read_to_string(&month_file).unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 2, "expected broken tail + 1 valid record, got: {content:?}");
    assert_eq!(lines[0], "{\"broken\":123");
    let rec = CallRecord::from_json_bytes(lines[1].as_bytes()).expect("second line must parse");
    assert_eq!(rec.total_ms, 10);

    // 预先持住 .write.lock 排他锁，写入应短超时后静默放弃且不挂起
    let lock_file = open_lock_file_safe(&stats_dir.join(".write.lock")).unwrap();
    assert!(lock_file_exclusive_try(&lock_file));

    let (writer2, drain2) = start_writer_in(Some(resolved.clone()));
    writer2.try_send(CallRecord::new_minimal(
        "2026-12-13T04:01:00Z".into(),
        "0.1.0".into(),
        Tool::Run,
        Outcome::Completed,
        Blame::Ok,
        20,
    ));
    assert!(drain2.drain(Duration::from_millis(500)));
    let after_locked = fs::read_to_string(&month_file).unwrap();
    assert_eq!(after_locked.lines().count(), 2, "contended write should be silently skipped");

    // 释放锁后再写，正常落盘
    drop(lock_file);
    let (writer3, drain3) = start_writer_in(Some(resolved));
    writer3.try_send(CallRecord::new_minimal(
        "2026-12-13T04:02:00Z".into(),
        "0.1.0".into(),
        Tool::Run,
        Outcome::Completed,
        Blame::Ok,
        30,
    ));
    assert!(drain3.drain(Duration::from_millis(500)));
    let after_unlock = fs::read_to_string(&month_file).unwrap();
    assert_eq!(after_unlock.lines().count(), 3);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn build_id_validation_and_git_formatting() {
    assert_eq!(MAX_BUILD_ID_BYTES, 64);

    // 合法构建标识：ASCII 字母、数字、. + - _，且 1..=64 字节
    for ok in ["0.1.0", "0.1.0+6f13546", "0.1.0+6f13546-dirty", "A_z.0+9-1", &"a".repeat(64)] {
        assert!(is_valid_build_id(ok), "should accept valid build id: {ok:?}");
    }

    // 非法或超长构建标识：空串、超 64B、空白、控制字符、路径分隔符、非 ASCII
    let too_long = "a".repeat(65);
    for bad in [
        "",
        too_long.as_str(),
        "0.1.0+abc ",
        " 0.1.0",
        "0.1.0\n",
        "0.1.0/abc",
        "0.1.0\\abc",
        "0.1.0:abc",
        "0.1.0+中文",
        "0.1.0+\"quote\"",
    ] {
        assert!(!is_valid_build_id(bad), "should reject invalid build id: {bad:?}");
    }

    // git 短 hash 组装与超长降级
    assert_eq!(format_git_build_id("0.1.0", "6f13546", false).as_deref(), Some("0.1.0+6f13546"));
    assert_eq!(format_git_build_id("0.1.0", "6f13546", true).as_deref(), Some("0.1.0+6f13546-dirty"));
    assert_eq!(format_git_build_id("0.1.0", "", false), None);
    assert_eq!(format_git_build_id("0.1.0", "bad hash", false), None);
    assert_eq!(format_git_build_id(&"1".repeat(55), "1234567", true), None);
    // 恰好 64 字节允许（56 + 1 + 7 = 64）
    assert_eq!(
        format_git_build_id(&"1".repeat(56), "1234567", false).as_deref(),
        Some(format!("{}+1234567", "1".repeat(56)).as_str())
    );
}

#[test]
fn nearest_rank_percentile_boundaries() {
    assert_eq!(nearest_rank_percentile(&[], 50), None);
    assert_eq!(nearest_rank_percentile(&[], 95), None);

    assert_eq!(nearest_rank_percentile(&[42], 50), Some(42));
    assert_eq!(nearest_rank_percentile(&[42], 95), Some(42));
    assert_eq!(nearest_rank_percentile(&[42], 100), Some(42));

    assert_eq!(nearest_rank_percentile(&[10, 20], 50), Some(10));
    assert_eq!(nearest_rank_percentile(&[10, 20], 95), Some(20));

    assert_eq!(nearest_rank_percentile(&[10, 20, 30, 40], 50), Some(20));
    assert_eq!(nearest_rank_percentile(&[10, 20, 30, 40], 95), Some(40));

    let twenty: Vec<u64> = (1..=20).collect();
    assert_eq!(nearest_rank_percentile(&twenty, 50), Some(10));
    assert_eq!(nearest_rank_percentile(&twenty, 95), Some(19));
    assert_eq!(nearest_rank_percentile(&twenty, 100), Some(20));

    let hundred: Vec<u64> = (1..=100).collect();
    assert_eq!(nearest_rank_percentile(&hundred, 50), Some(50));
    assert_eq!(nearest_rank_percentile(&hundred, 95), Some(95));
}

#[test]
fn normalize_exe_strips_drive_paths_suffixes_and_enforces_whitelist() {
    // 驱动器盘符、混合路径分隔符、大小写与可执行后缀
    assert_eq!(normalize_exe("C:secret_token.exe"), "other");
    assert_eq!(normalize_exe("c:git.exe"), "git");
    assert_eq!(normalize_exe("C:NODE.CMD"), "node");
    assert_eq!(normalize_exe(r"C:\Program Files\Git\cmd\GIT.EXE"), "git");
    assert_eq!(normalize_exe("/usr/local/bin/rg"), "rg");
    assert_eq!(normalize_exe(r"E:\tools\pnpm.CMD"), "pnpm");
    assert_eq!(normalize_exe(r"D:/scripts/yarn.bat"), "yarn");
    assert_eq!(normalize_exe("7z.exe"), "7z");
    assert_eq!(normalize_exe("clippy"), "clippy");

    // 全部 spec §7 白名单项都应命中自身
    let whitelist = [
        "git",
        "rg",
        "fd",
        "cargo",
        "rustc",
        "rustup",
        "node",
        "npm",
        "npx",
        "pnpm",
        "yarn",
        "bun",
        "python",
        "py",
        "pip",
        "uv",
        "pytest",
        "go",
        "java",
        "mvn",
        "gradle",
        "dotnet",
        "cmake",
        "make",
        "pwsh",
        "powershell",
        "bash",
        "sh",
        "cmd",
        "curl",
        "tar",
        "7z",
        "gh",
        "docker",
        "kubectl",
        "tsc",
        "eslint",
        "prettier",
        "vitest",
        "jest",
        "biome",
        "ruff",
        "mypy",
        "clippy",
        "agy",
        "codex",
        "claude",
        "wrangler",
        "cf",
        "deno",
        "esbuild",
        "vite",
        "tsx",
        "playwright",
        "jq",
        "sqlite3",
        "ffmpeg",
        "ssh",
        "scp",
        "wsl",
        "adb",
        "where",
        "tasklist",
        "robocopy",
        "winget",
        "scoop",
        "clang",
        "gcc",
        "ninja",
        "zig",
    ];
    for name in whitelist {
        assert_eq!(normalize_exe(name), name, "whitelist entry {name} must match");
        assert_eq!(normalize_exe(&format!(r"C:\bin\{}.EXE", name.to_ascii_uppercase())), name);
    }

    // 非白名单、空串、目录尾斜杠、双重后缀与敏感名均归 other
    for other in ["", "C:", r"C:\", r"C:\bin\", "my-secret-tool", "git.exe.bat", "powershell.ps1", "pwsh7", "secret"] {
        assert_eq!(normalize_exe(other), "other", "expected other for {other:?}");
    }
}

#[test]
fn debug_context_formatters_enforce_utf8_bounds_and_folding() {
    // cwd_name 只保留末级目录名，不泄露祖先路径
    assert_eq!(format_cwd_name(Path::new(r"E:\secret\workspace\my-app")), Some("my-app".into()));
    assert_eq!(format_cwd_name(Path::new(r"E:\secret\workspace\中文目录\")), Some("中文目录".into()));
    assert_eq!(format_cwd_name(Path::new(r"C:\")), None);
    assert_eq!(format_cwd_name(Path::new("")), None);

    // error_head 取首行并按 300B UTF-8 安全截断
    assert_eq!(format_error_head("Error: first line\r\nsecond line\nthird"), Some("Error: first line".into()));
    assert_eq!(format_error_head("\n\r\n  leading blank\nsecond"), Some("leading blank".into()));
    assert_eq!(format_error_head("   \r\n\t "), None);
    let cn_err = "错".repeat(150); // 450 bytes
    let head = format_error_head(&cn_err).expect("non-empty error head");
    assert!(head.len() <= ERROR_HEAD_MAX_BYTES);
    assert_eq!(head.len(), 300); // 100 个 3 字节汉字

    let cn_err_offset = format!("a{}", "错".repeat(150)); // 1 + 450 bytes
    let head2 = format_error_head(&cn_err_offset).expect("non-empty");
    assert!(head2.len() <= ERROR_HEAD_MAX_BYTES);
    assert_eq!(head2.len(), 298); // 1 + 99*3 = 298，绝不在字符中间切断

    // input_preview 折叠换行并按 500B UTF-8 安全截断
    assert_eq!(
        format_input_preview("const a = 1;\r\n\nconst b = 2;\rconst c = 3;"),
        Some("const a = 1; const b = 2; const c = 3;".into())
    );
    assert_eq!(format_input_preview(" \n\r\n "), None);
    let cn_code = format!("const x = '{}';\nconsole.log(x);", "汉".repeat(300));
    let preview = format_input_preview(&cn_code).expect("non-empty preview");
    assert!(preview.len() <= INPUT_PREVIEW_MAX_BYTES);
    assert!(!preview.contains('\n') && !preview.contains('\r'));

    // should_capture_context：仅非 ok 或带辅助异常标志为 true；strip_context 清空三字段
    let mut ok_rec = CallRecord::new_minimal(
        "2026-05-01T00:00:00Z".into(),
        "0.1.0".into(),
        Tool::RunCode,
        Outcome::Completed,
        Blame::Ok,
        10,
    );
    assert!(!ok_rec.should_capture_context());
    for flag in 0..4 {
        let mut r = ok_rec.clone();
        match flag {
            0 => r.unclean = true,
            1 => r.spill_failed = true,
            2 => r.job_release_failed = true,
            _ => r.pump_io_error = true,
        }
        assert!(r.should_capture_context(), "aux anomaly #{flag} must trigger context capture");
    }
    ok_rec.blame = Blame::EnvSetup;
    assert!(ok_rec.should_capture_context());
    ok_rec.cwd_name = Some("leaf".into());
    ok_rec.error_head = Some("err".into());
    ok_rec.input_preview = Some("code".into());
    ok_rec.strip_context();
    assert!(ok_rec.cwd_name.is_none() && ok_rec.error_head.is_none() && ok_rec.input_preview.is_none());
}

#[test]
fn utc_retention_and_calendar_edge_cases() {
    let day = |ts: &str| UtcTimestamp::from_epoch_secs(parse_rfc3339_utc(ts).unwrap()).utc_day_index();

    // 跨年：2025-11 月末为 2025-11-30；12月(31)+1月(31)+2月(28)=90天
    assert!(!is_month_expired(2025, 11, day("2026-02-28T23:59:59Z")));
    assert!(is_month_expired(2025, 11, day("2026-03-01T00:00:00Z")));

    // 闰年 2 月：2024-01 月末 2024-01-31；2024-02 有 29 天 => 29+31+30=90 天落在 2024-04-30
    assert!(!is_month_expired(2024, 1, day("2024-04-30T23:59:59Z")));
    assert!(is_month_expired(2024, 1, day("2024-05-01T00:00:00Z")));

    // 闰年 2 月自身月末 2024-02-29：3月(31)+4月(30)+29=90 天落在 2024-05-29
    assert!(!is_month_expired(2024, 2, day("2024-05-29T23:59:59Z")));
    assert!(is_month_expired(2024, 2, day("2024-05-30T00:00:00Z")));

    // 平年 2 月：2026-01 月末 2026-01-31；2026-02 有 28 天 => 28+31+30+1=90 天落在 2026-05-01
    // 同时验证 UTC 午夜边界 23:59:59Z vs 00:00:00Z
    assert!(!is_month_expired(2026, 1, day("2026-05-01T23:59:59Z")));
    assert!(is_month_expired(2026, 1, day("2026-05-02T00:00:00Z")));

    // 未来月份与非法月份永不误判过期
    assert!(!is_month_expired(2026, 12, day("2026-05-02T00:00:00Z")));
    assert!(!is_month_expired(2020, 0, day("2026-05-02T00:00:00Z")));
    assert!(!is_month_expired(2020, 13, day("2026-05-02T00:00:00Z")));

    // 非法日期与文件名（含负/带号年份）
    for bad_ts in [
        "-002-01-01T00:00:00Z",
        "-001-12-31T23:59:59Z",
        "+002-01-01T00:00:00Z",
        "2025-02-29T00:00:00Z",
        "2026-04-31T00:00:00Z",
        "2026-05-01T24:00:00Z",
        "2026-05-01T00:60:00Z",
        "2026-05-01T00:00:60Z",
        "2026-05-01T00:00:00+00:00",
        "2026-05-01 00:00:00Z",
    ] {
        assert_eq!(parse_rfc3339_utc(bad_ts), None, "expected invalid ts: {bad_ts}");
    }
    for bad_name in [
        "calls-2026-00.jsonl",
        "calls-2026-13.jsonl",
        "calls-26-01.jsonl",
        "calls-2026-1.jsonl",
        "calls-2026-01.jsonl.bak",
        "calls-abcd-01.jsonl",
        ".write.lock",
    ] {
        assert_eq!(parse_month_file_name(bad_name), None, "expected invalid filename: {bad_name}");
    }
}

#[test]
fn retention_cleanup_on_startup_and_utc_day_rollover_under_lock() {
    let root = temp_dir("retention");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let resolved = ResolvedStatsDir { path: stats_dir.clone(), origin: StatsDirOrigin::Custom };

    let old_dec = stats_dir.join("calls-2025-12.jsonl");
    let edge_jan = stats_dir.join("calls-2026-01.jsonl");
    let fresh_apr = stats_dir.join("calls-2026-04.jsonl");
    let non_month = stats_dir.join("keep.txt");
    for p in [&old_dec, &edge_jan, &fresh_apr, &non_month] {
        fs::write(p, b"").unwrap();
    }

    let day_90 = UtcTimestamp::from_epoch_secs(parse_rfc3339_utc("2026-05-01T23:59:50Z").unwrap());
    let day_91 = UtcTimestamp::from_epoch_secs(parse_rfc3339_utc("2026-05-02T00:00:05Z").unwrap());

    // 1. 锁竞争时启动清理静默跳过，不删文件
    let lock_file = open_lock_file_safe(&stats_dir.join(".write.lock")).unwrap();
    assert!(lock_file_exclusive_try(&lock_file));
    let removed_locked = cleanup_expired_in(&resolved, day_90).unwrap();
    assert_eq!(removed_locked, 0);
    assert!(old_dec.exists());
    drop(lock_file);

    // 2. 释放锁后启动清理：删 2025-12，保留 90 天边界 2026-01、2026-04 与无关文件
    let removed = cleanup_expired_in(&resolved, day_90).unwrap();
    assert_eq!(removed, 1);
    assert!(!old_dec.exists());
    assert!(edge_jan.exists());
    assert!(fresh_apr.exists());
    assert!(non_month.exists());

    // 3. 后台写线程同日写入不删边界文件；时钟跨 UTC 午夜到第 91 天后首次写入顺手清理
    let clock = Arc::new(AtomicI64::new(day_90.epoch_secs));
    let clock_for_writer = Arc::clone(&clock);
    let (writer, drain) = start_writer_with_clock(
        Some(resolved.clone()),
        Arc::new(move || UtcTimestamp::from_epoch_secs(clock_for_writer.load(Ordering::SeqCst))),
    );
    writer.try_send(CallRecord::new_minimal(
        "2026-05-01T23:59:55Z".into(),
        "0.1.0".into(),
        Tool::Run,
        Outcome::Completed,
        Blame::Ok,
        5,
    ));
    // 等待第一条落盘
    let may_file = stats_dir.join("calls-2026-05.jsonl");
    for _ in 0..100 {
        if may_file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(may_file.exists());
    assert!(edge_jan.exists(), "same UTC day write must keep 90-day boundary file");

    // 切换到次日 UTC 00:00:05Z 并写入一条记录 -> 应在写锁内触发清理删除 edge_jan
    clock.store(day_91.epoch_secs, Ordering::SeqCst);
    writer.try_send(CallRecord::new_minimal(
        "2026-05-02T00:00:05Z".into(),
        "0.1.0".into(),
        Tool::Run,
        Outcome::Completed,
        Blame::Ok,
        6,
    ));
    assert!(drain.drain(Duration::from_millis(500)));
    assert!(!edge_jan.exists(), "UTC day rollover write must delete 91-day expired file");
    assert!(fresh_apr.exists());
    assert!(may_file.exists());
    assert!(non_month.exists());

    // 4. junction 目录下的旧文件不会被清理穿透删除
    let real_j = root.join("real-j");
    fs::create_dir_all(&real_j).unwrap();
    let junc_old = real_j.join("calls-2020-01.jsonl");
    fs::write(&junc_old, b"").unwrap();
    let junc = root.join("junc-ret");
    create_junction(&junc, &real_j);
    let junc_dir = ResolvedStatsDir { path: junc.clone(), origin: StatsDirOrigin::Custom };
    assert!(cleanup_expired_in(&junc_dir, day_91).is_err());
    assert!(junc_old.exists(), "cleanup must never delete through junction");
    remove_junction(&junc);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn report_aggregation_empty_single_and_zero_denominator_boundaries() {
    let now = UtcTimestamp::from_epoch_secs(parse_rfc3339_utc("2026-12-13T12:00:00Z").unwrap());
    let since = Some(parse_rfc3339_utc("2026-12-07T00:00:00Z").unwrap());
    let opts = QueryOpts::parse(Vec::<String>::new()).unwrap();

    // 1. 空集合：固定 9 个顶层键、全部数值归零、所有分位与比值为 null
    let empty = LoadedStats::default();
    let v_empty = build_json_report(&opts, &empty, since, now, false);
    let keys: Vec<&str> = v_empty.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "blame_breakdown",
            "by_version",
            "defects",
            "meta",
            "query",
            "schema_version",
            "summary",
            "top_errors",
            "top_executables"
        ]
    );
    assert_eq!(v_empty["schema_version"], 1);
    assert_eq!(v_empty["summary"]["total_calls"], 0);
    assert_eq!(v_empty["summary"]["ok_rate"], 0.0);
    assert!(v_empty["summary"]["helpers"]["avg_per_run_code"].is_null());
    assert!(v_empty["summary"]["render_bytes"]["ratio"].is_null());
    assert!(v_empty["summary"]["helper_filter"]["ratio"].is_null());
    assert_eq!(v_empty["summary"]["latency_ms"]["total"]["samples"], 0);
    assert!(v_empty["summary"]["latency_ms"]["total"]["p50"].is_null());
    assert!(v_empty["summary"]["latency_ms"]["total"]["p95"].is_null());
    assert!(v_empty["summary"]["latency_ms"]["total"]["max"].is_null());
    assert_eq!(v_empty["summary"]["latency_ms"]["exec"]["samples"], 0);
    assert_eq!(v_empty["summary"]["latency_ms"]["queue"]["samples"], 0);
    assert_eq!(v_empty["blame_breakdown"]["aux_flags"]["unclean"], 0);
    assert_eq!(v_empty["blame_breakdown"]["aux_flags"]["clamped"], 0);
    assert_eq!(v_empty["top_errors"], serde_json::json!([]));
    assert_eq!(v_empty["top_executables"], serde_json::json!([]));
    assert_eq!(v_empty["by_version"], serde_json::json!([]));
    assert_eq!(v_empty["defects"], serde_json::json!([]));

    // 2. 单条记录：缺失 exec_ms/queue_ms，raw_bytes == 0（零分母），returned_bytes == 11
    let mut rec = CallRecord::new_minimal(
        "2026-12-13T11:00:00Z".into(),
        "0.1.0".into(),
        Tool::RunCode,
        Outcome::Completed,
        Blame::Ok,
        37,
    );
    rec.raw_bytes = Some(0);
    rec.returned_bytes = Some(11);
    rec.helpers = Some(HelperStats::default());
    let single = LoadedStats {
        files_read: 1,
        records: vec![IndexedRecord { epoch_secs: parse_rfc3339_utc(&rec.ts).unwrap(), seq: 0, record: rec }],
        skipped_bad_lines: 0,
    };
    let v_single = build_json_report(&opts, &single, since, now, false);
    assert_eq!(v_single["summary"]["total_calls"], 1);
    assert_eq!(v_single["summary"]["ok_rate"], 1.0);
    assert_eq!(v_single["summary"]["render_bytes"]["samples"], 1);
    assert_eq!(v_single["summary"]["render_bytes"]["raw_bytes"], 0);
    assert_eq!(v_single["summary"]["render_bytes"]["returned_bytes"], 11);
    assert!(v_single["summary"]["render_bytes"]["ratio"].is_null(), "raw == 0 must yield null ratio");
    assert!(v_single["summary"]["helper_filter"]["ratio"].is_null(), "helper_bytes == 0 must yield null ratio");
    assert_eq!(v_single["summary"]["latency_ms"]["total"]["samples"], 1);
    assert_eq!(v_single["summary"]["latency_ms"]["total"]["p50"], 37);
    assert_eq!(v_single["summary"]["latency_ms"]["total"]["p95"], 37);
    assert_eq!(v_single["summary"]["latency_ms"]["total"]["max"], 37);
    assert_eq!(v_single["summary"]["latency_ms"]["exec"]["samples"], 0);
    assert!(v_single["summary"]["latency_ms"]["exec"]["p50"].is_null());
    assert_eq!(v_single["summary"]["latency_ms"]["queue"]["samples"], 0);
    assert!(v_single["summary"]["latency_ms"]["queue"]["max"].is_null());

    let text_single = render_text_summary(&opts, &single, since, now, false);
    assert!(text_single.contains("比例=-"), "zero-denominator must display '-' in text:\n{text_single}");
    assert!(text_single.contains("P50=37ms, P95=37ms, Max=37ms（样本=1）"), "{text_single}");
    assert!(text_single.contains("执行耗时（exec_ms）：P50=-, P95=-, Max=-（样本=0）"), "{text_single}");
}

#[test]
fn report_aggregation_encoding_expansion_hotspots_aux_flags_and_same_second_sort() {
    let now = UtcTimestamp::from_epoch_secs(parse_rfc3339_utc("2026-12-13T12:00:00Z").unwrap());
    let since = Some(parse_rfc3339_utc("2026-12-07T00:00:00Z").unwrap());

    // 构造 6 条记录验证所有聚合规则：
    // r0 (seq=0, 10:00:00Z): run_code ok, encoding expansion raw=100 ret=150 (150%), helpers(run=2,pwsh=1,non_zero=1,bytes=1000), unclean + clamped
    // r1 (seq=1, 10:00:00Z): run_code plugin_defect(confirmed) meta_corrupt, raw=100 ret=150, helpers(bash=1,spawn_error=1,timed_out=1,truncated=1,bytes=0), truncated+spilled+spill_truncated+return_truncated
    // r2 (seq=2, 10:00:00Z): run env_setup pwsh_not_found, exe="git", error_truncated + spill_failed + job_release_failed + pump_io_error
    // r3 (seq=3, 09:00:00Z): run caller_misuse invalid_params (无 raw_bytes, 有 returned_bytes=80 不计入 render_bytes 对比), exe="git"
    // r4 (seq=4, 10:00:05Z): run ok, exe="rg", exec_ms=20, queue_ms=5
    // r5 (seq=5, 10:00:00Z): run plugin_defect(suspect) cmd_spawn_failed, exe="other"
    let mut r0 = CallRecord::new_minimal(
        "2026-12-13T10:00:00Z".into(),
        "0.1.0+aaa".into(),
        Tool::RunCode,
        Outcome::Completed,
        Blame::Ok,
        100,
    );
    r0.exec_ms = Some(90);
    r0.queue_ms = Some(10);
    r0.raw_bytes = Some(100);
    r0.returned_bytes = Some(150);
    r0.unclean = true;
    r0.clamped = vec!["timeout_ms=170000".into()];
    r0.helpers = Some(HelperStats {
        run: 2,
        pwsh: 1,
        bash: 0,
        non_zero: 1,
        spawn_error: 0,
        timed_out: 0,
        truncated: 0,
        helper_bytes: 1000,
        ..Default::default()
    });

    let mut r1 = CallRecord::new_minimal(
        "2026-12-13T10:00:00Z".into(),
        "0.1.0+aaa".into(),
        Tool::RunCode,
        Outcome::Failed,
        Blame::PluginDefect,
        400,
    );
    r1.error_code = Some("meta_corrupt".into());
    r1.stage = Some(Stage::MetaRead);
    r1.confidence = Some(Confidence::Confirmed);
    r1.exec_ms = Some(380);
    r1.queue_ms = Some(20);
    r1.raw_bytes = Some(100);
    r1.returned_bytes = Some(150);
    r1.truncated = true;
    r1.spilled = true;
    r1.spill_truncated = true;
    r1.return_truncated = true;
    r1.helpers = Some(HelperStats {
        run: 0,
        pwsh: 0,
        bash: 1,
        non_zero: 0,
        spawn_error: 1,
        timed_out: 1,
        truncated: 1,
        helper_bytes: 0,
        ..Default::default()
    });

    let mut r2 = CallRecord::new_minimal(
        "2026-12-13T10:00:00Z".into(),
        "0.1.0+aaa".into(),
        Tool::Run,
        Outcome::Failed,
        Blame::EnvSetup,
        200,
    );
    r2.error_code = Some("pwsh_not_found".into());
    r2.stage = Some(Stage::Spawn);
    r2.exe = Some("git".into());
    r2.error_truncated = true;
    r2.spill_failed = true;
    r2.job_release_failed = true;
    r2.pump_io_error = true;

    let mut r3 = CallRecord::new_minimal(
        "2026-12-13T09:00:00Z".into(),
        "0.1.0+aaa".into(),
        Tool::Run,
        Outcome::InvalidParams,
        Blame::CallerMisuse,
        5,
    );
    r3.error_code = Some("invalid_params".into());
    r3.stage = Some(Stage::McpParse);
    r3.returned_bytes = Some(80);
    r3.exe = Some("git".into());

    let mut r4 = CallRecord::new_minimal(
        "2026-12-13T10:00:05Z".into(),
        "0.1.0+aaa".into(),
        Tool::Run,
        Outcome::Completed,
        Blame::Ok,
        25,
    );
    r4.exec_ms = Some(20);
    r4.queue_ms = Some(5);
    r4.exe = Some("rg".into());

    let mut r5 = CallRecord::new_minimal(
        "2026-12-13T10:00:00Z".into(),
        "0.1.0+aaa".into(),
        Tool::Run,
        Outcome::Failed,
        Blame::PluginDefect,
        50,
    );
    r5.error_code = Some("meta_corrupt".into());
    r5.stage = Some(Stage::MetaRead);
    r5.confidence = Some(Confidence::Suspect);
    r5.exe = Some("other".into());

    let records = [r0, r1, r2, r3, r4, r5]
        .into_iter()
        .enumerate()
        .map(|(seq, record)| IndexedRecord { epoch_secs: parse_rfc3339_utc(&record.ts).unwrap(), seq, record })
        .collect();
    let loaded = LoadedStats { files_read: 1, records, skipped_bad_lines: 2 };

    let opts = QueryOpts::parse(vec!["--defects".into(), "--limit".into(), "2".into()]).unwrap();
    let v = build_json_report(&opts, &loaded, since, now, false);

    // 编码扩张比例：raw=200, ret=300 -> 1.5（如实展示 >100%）
    assert_eq!(v["summary"]["render_bytes"]["samples"], 2);
    assert_eq!(v["summary"]["render_bytes"]["raw_bytes"], 200);
    assert_eq!(v["summary"]["render_bytes"]["returned_bytes"], 300);
    assert_eq!(v["summary"]["render_bytes"]["ratio"], 1.5);

    // run_code helpers 与过滤参考量：helper_bytes=1000, returned_bytes=300 -> ratio=0.3
    assert_eq!(v["summary"]["helpers"]["samples"], 2);
    assert_eq!(v["summary"]["helpers"]["total"], 4);
    assert_eq!(v["summary"]["helpers"]["avg_per_run_code"], 2.0);
    assert_eq!(v["summary"]["helpers"]["run"], 2);
    assert_eq!(v["summary"]["helpers"]["pwsh"], 1);
    assert_eq!(v["summary"]["helpers"]["bash"], 1);
    assert_eq!(v["summary"]["helpers"]["non_zero"], 1);
    assert_eq!(v["summary"]["helpers"]["spawn_error"], 1);
    assert_eq!(v["summary"]["helpers"]["timed_out"], 1);
    assert_eq!(v["summary"]["helpers"]["truncated"], 1);
    assert_eq!(v["summary"]["helpers"]["helper_bytes"], 1000);
    assert_eq!(v["summary"]["helper_filter"]["samples"], 2);
    assert_eq!(v["summary"]["helper_filter"]["helper_bytes"], 1000);
    assert_eq!(v["summary"]["helper_filter"]["returned_bytes"], 300);
    assert_eq!(v["summary"]["helper_filter"]["ratio"], 0.3);

    // 输出控制计数
    assert_eq!(v["summary"]["output_flags"]["truncated"], 1);
    assert_eq!(v["summary"]["output_flags"]["error_truncated"], 1);
    assert_eq!(v["summary"]["output_flags"]["spilled"], 1);
    assert_eq!(v["summary"]["output_flags"]["spill_truncated"], 1);
    assert_eq!(v["summary"]["output_flags"]["spill_failed"], 1);
    assert_eq!(v["summary"]["output_flags"]["return_truncated"], 1);

    // 耗时分位（total=[5,25,50,100,200,400] -> p50=50, p95=400, max=400；exec=[20,90,380] -> p50=90, p95=380, max=380）
    assert_eq!(
        v["summary"]["latency_ms"]["total"],
        serde_json::json!({"samples": 6, "p50": 50, "p95": 400, "max": 400})
    );
    assert_eq!(
        v["summary"]["latency_ms"]["exec"],
        serde_json::json!({"samples": 3, "p50": 90, "p95": 380, "max": 380})
    );
    assert_eq!(v["summary"]["latency_ms"]["queue"], serde_json::json!({"samples": 3, "p50": 10, "p95": 20, "max": 20}));

    // 辅助标志独立计数
    assert_eq!(
        v["blame_breakdown"]["aux_flags"],
        serde_json::json!({"unclean": 1, "spill_failed": 1, "job_release_failed": 1, "pump_io_error": 1, "clamped": 1})
    );

    // Top 错误热点受 --limit 2 限制：(plugin_defect, meta_corrupt)=2 排第一
    let top_errors = v["top_errors"].as_array().unwrap();
    assert_eq!(top_errors.len(), 2);
    assert_eq!(top_errors[0], serde_json::json!({"blame": "plugin_defect", "error_code": "meta_corrupt", "count": 2}));
    assert_eq!(
        top_errors[1],
        serde_json::json!({"blame": "caller_misuse", "error_code": "invalid_params", "count": 1})
    );

    // Top 白名单命令受 --limit 2 限制：git=2, other=1（按 count 降序、exe 升序）
    let top_exes = v["top_executables"].as_array().unwrap();
    assert_eq!(top_exes.len(), 2);
    assert_eq!(top_exes[0], serde_json::json!({"exe": "git", "count": 2}));
    assert_eq!(top_exes[1], serde_json::json!({"exe": "other", "count": 1}));

    // 同秒缺陷倒序：10:00:00Z 有 seq=5(suspect), seq=2(env_setup), seq=1(confirmed), seq=0(ok+unclean)
    // --limit 2 应先返回 seq=5 再返回 seq=2
    let defects = v["defects"].as_array().unwrap();
    assert_eq!(defects.len(), 2);
    assert_eq!(defects[0]["blame"], "plugin_defect");
    assert_eq!(defects[0]["confidence"], "suspect");
    assert_eq!(defects[1]["blame"], "env_setup");
    assert_eq!(defects[1]["spill_failed"], true);

    // 文本默认四段报表验证编码扩张（150.0%）、四个板块标题及 plugin_defect 证据强度标签
    let default_opts = QueryOpts::parse(Vec::<String>::new()).unwrap();
    let text = render_text_summary(&default_opts, &loaded, since, now, false);
    for needle in [
        "【1. 效果总览】",
        "【2. 错误归因漏斗】",
        "【3. 高频错误热点与热点命令】",
        "【4. 近期疑似插件/环境问题摘录】",
        "150.0%",
        "30.0%",
        "confirmed=1",
        "suspect=1",
        "plugin_defect [confirmed] | meta_corrupt",
        "plugin_defect [suspect] | meta_corrupt",
        "plugin_defect / meta_corrupt: 2",
        "git: 2",
        "--defects",
        "已跳过损坏行 2 条",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in text:\n{text}");
    }

    // 缺失 confidence 的 plugin_defect 文本行也按聚合口径归为 [suspect]
    let mut r_no_conf = CallRecord::new_minimal(
        "2026-12-13T10:00:01Z".into(),
        "0.1.0+v1".into(),
        Tool::Run,
        Outcome::Failed,
        Blame::PluginDefect,
        12,
    );
    r_no_conf.error_code = Some("runtime_internal_error".into());
    let loaded_no_conf = LoadedStats {
        files_read: 1,
        records: vec![IndexedRecord {
            epoch_secs: parse_rfc3339_utc(&r_no_conf.ts).unwrap(),
            seq: 0,
            record: r_no_conf,
        }],
        skipped_bad_lines: 0,
    };
    let defects_opts = QueryOpts::parse(vec!["--defects".into()]).unwrap();
    let defects_text = render_text_summary(&defects_opts, &loaded_no_conf, since, now, false);
    assert!(
        defects_text.contains("plugin_defect [suspect] | runtime_internal_error"),
        "missing fallback [suspect] tag:\n{defects_text}"
    );
}

#[test]
fn readme_stats_retention_matches_constant() {
    for (doc, day_unit) in [("README.md", "days"), ("README.zh-CN.md", "天")] {
        crate::config::doc_facts::assert_number(
            doc,
            "stats::time::RETENTION_DAYS (src/stats/time.rs)",
            &RETENTION_DAYS.to_string(),
            day_unit,
        );
        crate::config::doc_facts::assert_contains(doc, "stats CLI subcommand", "agy-ptc stats");
    }
}

/// 把 JSONL 片段（只写与用例有关的字段）补齐核心字段后按真实读取路径解析，组成一份报表输入。
fn loaded_from(records: &[serde_json::Value]) -> LoadedStats {
    let records = records
        .iter()
        .enumerate()
        .map(|(seq, extra)| {
            let mut v = json!({"v":1,"ts":"2026-12-13T10:00:00Z","build":"0.1.0","tool":"run_code",
                               "outcome":"completed","blame":"ok","total_ms":10});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let record = CallRecord::from_json_bytes(v.to_string().as_bytes()).expect("fixture must parse");
            IndexedRecord { epoch_secs: parse_rfc3339_utc(&record.ts).unwrap(), seq, record }
        })
        .collect();
    LoadedStats { files_read: 1, records, skipped_bad_lines: 0 }
}

fn report_opts(args: &[&str]) -> QueryOpts {
    QueryOpts::parse(args.iter().map(|s| s.to_string())).unwrap()
}

fn json_of(records: &[serde_json::Value], args: &[&str]) -> serde_json::Value {
    build_json_report(&report_opts(args), &loaded_from(records), None, UtcTimestamp::from_epoch_secs(0), false)
}

fn text_of(records: &[serde_json::Value], args: &[&str]) -> String {
    render_text_summary(&report_opts(args), &loaded_from(records), None, UtcTimestamp::from_epoch_secs(0), false)
}

/// `run + pwsh + bash` 合计为 `n` 的 helpers 对象（分散到三种命令上，验证按合计判定）。
fn helpers_json(n: u64, helper_bytes: u64) -> serde_json::Value {
    let (run, pwsh, bash) = match n {
        0 => (0, 0, 0),
        1 => (0, 1, 0),
        n => (n - 2, 1, 1),
    };
    json!({"run": run, "pwsh": pwsh, "bash": bash, "non_zero": 0, "spawn_error": 0, "timed_out": 0,
           "truncated": 0, "helper_bytes": helper_bytes})
}

/// `spill_sources` 逐桶与边界：每条落盘记录恰好进一个桶，五桶之和恒等于 `spilled`。
#[test]
fn spill_sources_classify_every_spill_into_exactly_one_bucket() {
    let spill = |raw: u64, helpers: serde_json::Value| json!({"spilled": true, "raw_bytes": raw, "helpers": helpers});
    let cases = [
        ("run", json!({"spilled": true, "tool": "run", "raw_bytes": 9000})),
        // run 优先于 helpers 形态
        ("run", json!({"spilled": true, "tool": "run", "raw_bytes": 100, "helpers": helpers_json(1, 100)})),
        // 缺 helpers（整段超时、旧日志）
        ("other", json!({"spilled": true, "raw_bytes": 9000, "outcome": "timeout", "blame": "workload_limit"})),
        ("other", json!({"spilled": true, "tool": "unknown", "raw_bytes": 100, "helpers": helpers_json(1, 100)})),
        ("zero_helper", spill(9000, helpers_json(0, 0))),
        // 单命令：闭区间 [0.85, 1.15]
        ("other", spill(8499, helpers_json(1, 10_000))),
        ("single_pass", spill(8500, helpers_json(1, 10_000))),
        ("single_pass", spill(11_500, helpers_json(1, 10_000))),
        ("other", spill(11_501, helpers_json(1, 10_000))),
        // 多命令：只有下界
        ("other", spill(8499, helpers_json(2, 10_000))),
        ("multi_pass", spill(8500, helpers_json(2, 10_000))),
        ("multi_pass", spill(1_000_000, helpers_json(5, 10_000))),
        // 零分母与缺 raw_bytes
        ("other", spill(9000, helpers_json(1, 0))),
        ("other", spill(9000, helpers_json(3, 0))),
        ("other", json!({"spilled": true, "helpers": helpers_json(1, 100)})),
        ("other", json!({"spilled": true, "helpers": helpers_json(2, 100)})),
        // 大整数不溢出
        ("single_pass", spill(u64::MAX, helpers_json(1, u64::MAX))),
        ("multi_pass", spill(u64::MAX, helpers_json(2, u64::MAX))),
        // 命令数合计溢出时饱和，不回绕成 0
        (
            "multi_pass",
            spill(
                100,
                json!({"run": u64::MAX, "pwsh": 1, "bash": 0, "non_zero": 0, "spawn_error": 0,
                              "timed_out": 0, "truncated": 0, "helper_bytes": 100}),
            ),
        ),
    ];
    let mut want = json!({"run": 0, "zero_helper": 0, "single_pass": 0, "multi_pass": 0, "other": 0});
    for (bucket, rec) in &cases {
        let mut one = json!({"run": 0, "zero_helper": 0, "single_pass": 0, "multi_pass": 0, "other": 0});
        one[bucket] = json!(1);
        want[bucket] = json!(want[bucket].as_u64().unwrap() + 1);
        assert_eq!(
            json_of(std::slice::from_ref(rec), &["--json"])["summary"]["output_flags"]["spill_sources"],
            one,
            "{rec}"
        );
    }

    // 合并后逐桶累加；没落盘的（含仅 spill_failed）不进桶，spill_rate 口径不变
    let mut all: Vec<_> = cases.iter().map(|(_, r)| r.clone()).collect();
    all.push(json!({"spill_failed": true, "raw_bytes": 9000, "helpers": helpers_json(0, 0)}));
    let flags = json_of(&all, &["--json"])["summary"]["output_flags"].clone();
    assert_eq!(flags["spill_sources"], want);
    assert_eq!(flags["spilled"], cases.len());
    assert_eq!(want.as_object().unwrap().values().map(|n| n.as_u64().unwrap()).sum::<u64>(), cases.len() as u64);
    assert_eq!(flags["spill_rate"], 0.95, "19 / 20");
}

/// 排队/峰值与 stash 汇总：没有样本时为 0 / null，上报 0 算样本，只有一项的不算样本；文本只在有样本时展示。
#[test]
fn summary_reports_concurrency_and_stash_only_from_real_samples() {
    let gauge = |queued: serde_json::Value, peak: serde_json::Value| {
        let mut h = helpers_json(1, 100);
        for (k, v) in [("queued", queued), ("peak_concurrency", peak)] {
            if !v.is_null() {
                h[k] = v;
            }
        }
        json!({ "helpers": h })
    };
    let concurrency = |v: &serde_json::Value| {
        let h = &v["summary"]["helpers"];
        json!([
            h["concurrency_samples"],
            h["queued_calls"],
            h["queued_helpers_total"],
            h["peak_concurrency_max"],
            h["multi_concurrency_samples"],
            h["serial_multi_calls"],
            h["serial_multi_ratio"],
        ])
    };
    const LINES: [&str; 3] = ["子命令并发（样本=", "会话暂存 stash（样本=", "落盘来源："];

    // 空样本：旧日志、只有其中一项的记录
    let old = [gauge(json!(null), json!(null)), gauge(json!(5), json!(null)), gauge(json!(null), json!(7))];
    let v = json_of(&old, &["--json"]);
    assert_eq!(v["summary"]["helpers"]["samples"], 3);
    assert_eq!(concurrency(&v), json!([0, 0, 0, null, 0, 0, null]));
    assert_eq!(
        v["summary"]["stash"],
        json!({"samples": 0, "writes": 0, "reads": 0, "hits": 0, "deletes": 0, "hit_rate": null})
    );
    let text = text_of(&old, &[]);
    assert!(LINES.iter().all(|l| !text.contains(l)), "{text}");

    // 上报 0 是真实样本，峰值 0 不是 null；单命令不入多命令串行样本
    let zero = json_of(&[gauge(json!(0), json!(0))], &["--json"]);
    assert_eq!(concurrency(&zero), json!([1, 0, 0, 0, 0, 0, null]));

    // 只写不读：命中率没有分母
    let write_only = json_of(&[json!({"stash": {"writes": 2, "reads": 0, "hits": 0, "deletes": 1}})], &["--json"]);
    assert_eq!(
        write_only["summary"]["stash"],
        json!({"samples": 1, "writes": 2, "reads": 0, "hits": 0, "deletes": 1, "hit_rate": null})
    );

    let mixed = [
        gauge(json!(0), json!(2)),
        gauge(json!(3), json!(8)),
        gauge(json!(4), json!(4)),
        json!({"stash": {"writes": 1, "reads": 2, "hits": 1, "deletes": 0}}),
        json!({"stash": {"writes": 0, "reads": 1, "hits": 1, "deletes": 3}}),
        json!({"spilled": true, "helpers": helpers_json(0, 0)}),
    ];
    let v = json_of(&mixed, &["--json"]);
    assert_eq!(concurrency(&v), json!([3, 2, 7, 8, 0, 0, null]));
    assert_eq!(
        v["summary"]["stash"],
        json!({"samples": 2, "writes": 1, "reads": 3, "hits": 2, "deletes": 3, "hit_rate": 0.6667})
    );
    let text = text_of(&mixed, &[]);
    for line in [
        "子命令并发（样本=3）：有排队的调用=2，排队子命令=7，峰值并发=8\n",
        "会话暂存 stash（样本=2）：writes=1, reads=3, hits=2, deletes=3（命中率=66.7%）",
        "落盘来源：run=0, zero_helper=1, single_pass=0, multi_pass=0, other=0",
    ] {
        assert!(text.contains(line), "missing {line:?}:\n{text}");
    }
    assert!(!text.contains("多命令串行="), "multi_samples == 0 时子命令并发文本格式应零变化:\n{text}");

    // 多命令单槽峰值样本边界：扣除 spawn_error、peak == 0 排除、槽内启动失败峰值=2 反例、非 ok 排除与不变量
    let multi_gauge = |n: u64, spawn_error: u64, queued: u64, peak: u64, outcome: &str| {
        let mut h = helpers_json(n, 100);
        h["spawn_error"] = json!(spawn_error);
        h["queued"] = json!(queued);
        h["peak_concurrency"] = json!(peak);
        let blame = if outcome == "failed" { "caller_code_error" } else { "ok" };
        json!({ "outcome": outcome, "blame": blame, "helpers": h })
    };
    let multi_cases = [
        // 合格串行（completed，2 - 0 >= 2，peak = 1）
        multi_gauge(2, 0, 0, 1, "completed"),
        // 合格串行（exited，3 - 1 >= 2，peak = 1）
        multi_gauge(3, 1, 0, 1, "exited"),
        // 合格并发（槽内启动失败反例：3 - 1 >= 2，peak = 2 不算串行）
        multi_gauge(3, 1, 1, 2, "completed"),
        // 排除：peak == 0
        multi_gauge(2, 0, 0, 0, "completed"),
        // 排除：扣除 spawn_error 后 2 - 1 = 1 < 2
        multi_gauge(2, 1, 0, 1, "completed"),
        // 排除：非 ok outcome（failed）
        multi_gauge(4, 0, 0, 1, "failed"),
    ];
    let mv = json_of(&multi_cases, &["--json"]);
    assert_eq!(concurrency(&mv), json!([6, 1, 1, 2, 3, 2, 0.6667]));
    let mh = &mv["summary"]["helpers"];
    let serial = mh["serial_multi_calls"].as_u64().unwrap();
    let multi_s = mh["multi_concurrency_samples"].as_u64().unwrap();
    let multi_h = mh["multi_helper"].as_u64().unwrap();
    let conc_s = mh["concurrency_samples"].as_u64().unwrap();
    assert!(serial <= multi_s && multi_s <= multi_h.min(conc_s), "invariant violated: {mh}");
    let mtext = text_of(&multi_cases, &[]);
    assert!(
        mtext.contains("子命令并发（样本=6）：有排队的调用=1，排队子命令=1，峰值并发=2 | 多命令串行=2/3（66.7%）\n"),
        "{mtext}"
    );
    assert_eq!(mv["summary"]["run_exited_calls"], 0);
    assert!(!mtext.contains("run 非零退出"), "run_calls == 0 时不得输出 run 非零退出后缀:\n{mtext}");

    // run 非零退出汇总：仅统计 tool=run && outcome=exited（排除 run_code exited），百分比分母为 run_calls
    let run_exit_cases = [
        json!({"tool": "run", "outcome": "exited", "blame": "ok", "exe": "rg"}),
        json!({"tool": "run", "outcome": "completed", "blame": "ok", "exe": "git"}),
        json!({"tool": "run", "outcome": "failed", "blame": "env_setup", "error_code": "cmd_not_found", "exe": "other"}),
        json!({"tool": "run_code", "outcome": "exited", "blame": "ok"}),
    ];
    let rv = json_of(&run_exit_cases, &["--json"]);
    assert_eq!(rv["summary"]["run_calls"], 3);
    assert_eq!(rv["summary"]["run_exited_calls"], 1);
    let rtext = text_of(&run_exit_cases, &[]);
    assert!(
        rtext.contains("  总调用：4（run_code=1, run=3, unknown=0） | 正常率：75.0% | run 非零退出：1（33.3%）\n"),
        "{rtext}"
    );
}

/// `top_errors` 按 `(blame, error_code, error_subcode)` 拆桶后再截断；旧的无子码记录独立成桶且不带子码键。
#[test]
fn top_errors_split_user_runtime_error_by_subcode_before_limit() {
    let user = |sub: Option<&str>| {
        let mut v = json!({"outcome": "failed", "blame": "caller_code_error", "error_code": "user_runtime_error"});
        if let Some(sub) = sub {
            v["error_subcode"] = json!(sub);
        }
        v
    };
    let other = json!({"outcome": "failed", "blame": "caller_misuse", "error_code": "js_syntax_error",
                       "error_subcode": "syntax_error"});
    let mut records = vec![other.clone(), other];
    for (sub, n) in [(Some("type_error"), 3), (Some("fs_error"), 2), (None, 2), (Some("other"), 1)] {
        records.extend(vec![user(sub); n]);
    }

    let entry = |sub: Option<&str>, count: u64| {
        let mut v = json!({"blame": "caller_code_error", "error_code": "user_runtime_error", "count": count});
        if let Some(sub) = sub {
            v["error_subcode"] = json!(sub);
        }
        v
    };
    // 同为 2 次：先按 blame、error_code，再按子码（无子码在前）；其他主码夹带的子码被忽略
    let want = [
        entry(Some("type_error"), 3),
        entry(None, 2),
        entry(Some("fs_error"), 2),
        json!({"blame": "caller_misuse", "error_code": "js_syntax_error", "count": 2}),
        entry(Some("other"), 1),
    ];
    assert_eq!(json_of(&records, &["--json"])["top_errors"], json!(want));
    assert_eq!(json_of(&records, &["--json", "--limit", "3"])["top_errors"], json!(want[..3]));

    let text = text_of(&records, &[]);
    for line in [
        "    - caller_code_error / user_runtime_error (type_error): 3\n",
        "    - caller_code_error / user_runtime_error (legacy): 2\n",
        "    - caller_code_error / user_runtime_error (fs_error): 2\n",
        "    - caller_misuse / js_syntax_error: 2\n",
    ] {
        assert!(text.contains(line), "missing {line:?}:\n{text}");
    }
}

/// 第 4 节降噪：默认文本先滤掉纯 `ok + unclean` 再截断并给一行提示；`--defects` 与两种 JSON 视图保留全部。
#[test]
fn default_excerpt_hides_ok_only_unclean_and_other_views_keep_them() {
    let section = |records: &[serde_json::Value], args: &[&str]| {
        let text = text_of(records, args);
        text[text.find("【4.").expect("section 4")..].to_string()
    };
    let hint = |n: usize| format!("  另含 {n} 条仅带 unclean 标志的 ok 记录（使用 --defects 查看完整明细）\n");
    let caller_hint =
        |n: usize| format!("  另含 {n} 条仅带 unclean 标志的调用方错误记录（使用 --defects 查看完整明细）\n");
    let noise = json!({"unclean": true});
    let caller_code_noise = json!({
        "unclean": true, "outcome": "failed", "blame": "caller_code_error",
        "error_code": "user_runtime_error", "error_subcode": "thrown_error"
    });
    let caller_misuse_noise = json!({
        "unclean": true, "outcome": "invalid_params", "blame": "caller_misuse", "error_code": "invalid_params"
    });
    let defect = json!({"outcome": "failed", "blame": "env_setup", "error_code": "pwsh_not_found"});

    // 0 条真实缺陷 + N 条噪音：仍说明"无"，并给提示
    let s = section(&vec![noise.clone(); 3], &[]);
    assert!(s.contains("无近期疑似插件/环境问题记录") && s.ends_with(&hint(3)), "{s}");
    assert!(!s.contains("aux=unclean"), "{s}");

    // 仅调用方错误噪音：只输出调用方错误提示行，不输出 ok 提示行
    let s = section(&[caller_code_noise.clone(), caller_misuse_noise.clone()], &[]);
    assert!(s.contains("无近期疑似插件/环境问题记录") && s.ends_with(&caller_hint(2)), "{s}");
    assert!(!s.contains("标志的 ok 记录"), "{s}");

    // 没有噪音就没有提示
    let s = section(std::slice::from_ref(&defect), &[]);
    assert!(s.contains("共 1 条，展示最近 1 条") && !s.contains("另含"), "{s}");

    // 只隐藏纯 ok + unclean 与纯 caller + unclean：带其他辅助标志的 ok/caller、非 ok/caller 的 unclean 都保留
    let kept = [
        json!({"unclean": true, "spill_failed": true}),
        json!({"unclean": true, "job_release_failed": true}),
        json!({"unclean": true, "pump_io_error": true}),
        json!({"spill_failed": true}),
        json!({"unclean": true, "outcome": "timeout", "blame": "workload_limit", "error_code": "timeout"}),
        json!({
            "unclean": true, "spill_failed": true, "outcome": "failed", "blame": "caller_code_error",
            "error_code": "user_runtime_error", "error_subcode": "fs_error"
        }),
        defect.clone(),
    ];
    let mut records = kept.to_vec();
    records.push(noise.clone());
    records.push(caller_code_noise.clone());
    records.push(caller_misuse_noise.clone());
    let s = section(&records, &[]);
    assert!(s.contains("共 7 条，展示最近 7 条") && s.ends_with(&format!("{}{}", hint(1), caller_hint(2))), "{s}");
    assert_eq!(s.matches("\n  - ").count(), 7, "{s}");
    assert!(s.contains("caller_code_error | user_runtime_error (fs_error) | aux=unclean,spill_failed\n"), "{s}");
    assert!(!s.contains("[ok_unclean]") && !s.contains("[caller_unclean]"), "{s}");
    let s = section(&records, &["--defects"]);
    assert!(s.contains("共 10 条，展示前 10 条") && !s.contains("另含"), "{s}");
    assert_eq!(s.matches("[ok_unclean]").count(), 1, "{s}");
    assert_eq!(s.matches("[caller_unclean]").count(), 2, "{s}");
    assert!(s.contains("| ok [ok_unclean] | - | aux=unclean\n"), "{s}");
    assert!(
        s.contains("| caller_code_error [caller_unclean] | user_runtime_error (thrown_error) | aux=unclean\n"),
        "{s}"
    );
    assert!(s.contains("| caller_misuse [caller_unclean] | invalid_params | aux=unclean\n"), "{s}");

    // 先过滤再截断：较新的 ok 与 caller 噪音合起来超过 10 条，不得挤掉 11 条较早的真实缺陷
    let mut records = vec![defect; 11];
    records.extend(vec![noise; 6]);
    records.extend(vec![caller_code_noise; 6]);
    for (args, shown) in [(&[][..], 10), (&["--limit", "4"][..], 4)] {
        let s = section(&records, args);
        assert!(
            s.contains(&format!("共 11 条，展示最近 {shown} 条"))
                && s.ends_with(&format!("{}{}", hint(6), caller_hint(6))),
            "{s}"
        );
        assert_eq!(s.matches("pwsh_not_found").count(), shown, "{s}");
    }
    let def_s = section(&records, &["--defects", "--limit", "15"]);
    assert_eq!(def_s.matches("[caller_unclean]").count(), 6);
    assert_eq!(def_s.matches("[ok_unclean]").count(), 6);
    // JSON 不过滤：同秒按 seq 倒序，先看到 6 条 caller_code_error(带 error_subcode) 再 6 条 ok；上限分别为 min(limit, 10) 与 limit
    for (args, total) in [(&["--json"][..], 10), (&["--json", "--defects", "--limit", "20"][..], 20)] {
        let v = json_of(&records, args);
        let defs = v["defects"].as_array().unwrap();
        assert_eq!(defs.len(), total, "{args:?}");
        assert!(defs[..6].iter().all(|d| d["blame"] == "caller_code_error" && d["error_subcode"] == "thrown_error"));
        assert!(defs[6..total.min(12)].iter().all(|d| d["blame"] == "ok" && d.get("error_subcode").is_none()));
        if total > 12 {
            assert!(defs[12..].iter().all(|d| d["blame"] == "env_setup" && d.get("error_subcode").is_none()));
        }
        let s = v.to_string();
        assert!(!s.contains("ok_unclean") && !s.contains("caller_unclean"), "JSON 契约不带文本标注");
    }
}

/// `--build <prefix>` 参数校验与前缀过滤单测：覆盖重复、缺值、空串、前导 `-`、65B 超长、非法字符与 64B 边界、大小写敏感多匹配。
#[test]
fn build_prefix_option_validation_and_case_sensitive_filtering() {
    let parse = |args: &[&str]| QueryOpts::parse(args.iter().map(|s| s.to_string()));

    let too_long = "a".repeat(65);
    for bad in [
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
        vec!["--build", too_long.as_str()],
    ] {
        assert!(parse(&bad).is_err(), "expected error for {bad:?}");
    }

    let max_valid = "a".repeat(64);
    for ok in ["0.2.0", "0.2.0+2ed1b12", "0.2.0+2ed1b12-dirty", "A_z.0+9-1", max_valid.as_str()] {
        let opts = parse(&["--build", ok]).unwrap_or_else(|e| panic!("should accept {ok:?}: {e}"));
        assert_eq!(opts.build.as_deref(), Some(ok));
    }
    assert_eq!(parse(&[]).unwrap().build, None);

    // 真实目录读取：大小写敏感前缀匹配（含 -dirty 多匹配）、过滤前统计坏行与零匹配
    let root = temp_dir("build-prefix-filter");
    let stats_dir = root.join("stats");
    fs::create_dir_all(&stats_dir).unwrap();
    let lines = [
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-13T10:00:00Z","build":"0.2.0+2ed1b12","tool":"run","outcome":"completed","blame":"ok","total_ms":10})).unwrap(),
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-13T10:01:00Z","build":"0.2.0+2ed1b12-dirty","tool":"run","outcome":"completed","blame":"ok","total_ms":20})).unwrap(),
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-13T10:02:00Z","build":"0.2.0+2ED1B12","tool":"run","outcome":"completed","blame":"ok","total_ms":30})).unwrap(),
        serde_json::to_string(&json!({"v":1,"ts":"2026-12-13T10:03:00Z","build":"0.1.0+2ed1b12","tool":"run","outcome":"completed","blame":"ok","total_ms":40})).unwrap(),
        "corrupt-line".to_string(),
        serde_json::to_string(&json!({"v":1,"ts":"-001-01-01T00:00:00Z","build":"0.2.0+2ed1b12","tool":"run","outcome":"completed","blame":"ok","total_ms":50})).unwrap(),
    ];
    fs::write(stats_dir.join("calls-2026-12.jsonl"), lines.join("\n") + "\n").unwrap();

    let resolved = ResolvedStatsDir { path: stats_dir, origin: StatsDirOrigin::Custom };
    let now = UtcTimestamp::from_epoch_secs(parse_rfc3339_utc("2026-12-13T12:00:00Z").unwrap());

    let matched = super::cli::load_stats(Some(&resolved), None, now.epoch_secs, Some("0.2.0+2ed1b12")).unwrap();
    assert_eq!(matched.skipped_bad_lines, 2);
    let builds: Vec<&str> = matched.records.iter().map(|r| r.record.build.as_str()).collect();
    assert_eq!(builds, vec!["0.2.0+2ed1b12", "0.2.0+2ed1b12-dirty"]);

    let zero = super::cli::load_stats(Some(&resolved), None, now.epoch_secs, Some("0.9.9")).unwrap();
    assert_eq!(zero.skipped_bad_lines, 2);
    assert!(zero.records.is_empty());

    let _ = fs::remove_dir_all(&root);
}
