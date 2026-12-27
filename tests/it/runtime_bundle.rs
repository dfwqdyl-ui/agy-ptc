//! 运行时单文件的分发：产物与源码一致、默认从 exe 同目录加载、版本回显校验。
use crate::common;

use std::process::Command;

use common::{Client, Handshake, Spawn};

/// 提交入库的产物与 runtime/src 一致。哈希算法只在 runtime/build.cjs 里实现一份，这里直接调用它的 `--check`
/// （该分支在加载 esbuild 之前就退出，不需要 `npm ci`）。
#[test]
fn committed_bundle_matches_runtime_sources() {
    assert!(common::runtime_path().is_file(), "plugin/bin/agy-ptc-runtime.cjs is missing");
    let script = common::repo_root().join("runtime").join("build.cjs");
    let out = Command::new(common::node_exe())
        .arg(&script)
        .arg("--check")
        .env_remove("NODE_OPTIONS")
        .output()
        .expect("run build.cjs --check");
    assert!(
        out.status.success(),
        "runtime/build.cjs --check failed (stale bundle? run `npm run build` in runtime/)\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn runtime_next_to_exe_is_used_by_default() {
    let dir = common::test_temp_dir("dist");
    let exe = dir.join("agy-ptc.exe");
    std::fs::copy(common::exe_path(), &exe).unwrap();
    std::fs::copy(common::runtime_path(), dir.join("agy-ptc-runtime.cjs")).unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn { exe: exe.clone(), default_runtime: false, ..Spawn::default() });
        assert_eq!(c.run_code(r#"return "ok""#), ("ok".to_string(), false), "{h:?}");
    }
}

#[test]
fn missing_runtime_is_an_error() {
    let dir = common::test_temp_dir("noruntime");
    let exe = dir.join("agy-ptc.exe");
    std::fs::copy(common::exe_path(), &exe).unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn { exe: exe.clone(), default_runtime: false, ..Spawn::default() });
        let (text, is_error) = c.run_code(r#"return "ok""#);
        assert!(is_error, "{h:?}: {text}");
        assert!(text.starts_with("[error] runtime file missing: "), "{h:?}: {text}");
    }
}

#[test]
fn runtime_version_mismatch_is_an_error() {
    let dir = common::test_temp_dir("oldruntime");
    let fake = dir.join("old-runtime.cjs");
    // 一个"旧版本"运行时：按约定读负载、写元数据，但回显的版本不同
    std::fs::write(
        &fake,
        r#"const fs = require('fs');
const p = JSON.parse(fs.readFileSync(0, 'utf8'));
fs.writeFileSync(p.metaPath, JSON.stringify({ status: 'completed', runtimeVersion: '0.0.0-old', hasReturn: false }));
"#,
    )
    .unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_RUNTIME", fake.to_string_lossy()));
        let (text, is_error) = c.run_code(r#"return "ok""#);
        assert!(is_error, "{h:?}: {text}");
        assert!(text.contains("runtime version mismatch") && text.contains("0.0.0-old"), "{h:?}: {text}");
    }
}

#[test]
fn relative_runtime_override_resolves_against_server_cwd() {
    let server_dir = common::test_temp_dir("relrt-srv");
    let user_cwd = common::test_temp_dir("relrt-cwd");
    let rel = "rt/custom-runtime.cjs";
    let server_rt = server_dir.join(rel);
    let decoy_rt = user_cwd.join(rel);
    std::fs::create_dir_all(server_rt.parent().unwrap()).unwrap();
    std::fs::create_dir_all(decoy_rt.parent().unwrap()).unwrap();
    std::fs::copy(common::runtime_path(), &server_rt).unwrap();
    // 在用户请求 cwd 下放置同名干扰运行时：若监管层未按服务端当前目录固定为绝对路径，Node 会误加载它并报版本不匹配
    std::fs::write(
        &decoy_rt,
        r#"const fs = require('fs');
const p = JSON.parse(fs.readFileSync(0, 'utf8'));
fs.writeFileSync(p.metaPath, JSON.stringify({ status: 'completed', runtimeVersion: '0.0.0-decoy', hasReturn: false }));
"#,
    )
    .unwrap();
    let expected_cwd = std::fs::canonicalize(&user_cwd).unwrap();
    for &h in Handshake::matrix() {
        let spawn =
            Spawn { default_runtime: false, ..Spawn::default() }.current_dir(&server_dir).env("AGY_PTC_RUNTIME", rel);
        let mut c = Client::connect_with(h, spawn);
        let (text, is_error) = c.call_text(
            "run_code",
            serde_json::json!({
                "code": "return process.cwd();",
                "cwd": user_cwd.to_string_lossy(),
            }),
        );
        assert!(!is_error, "{h:?}: {text}");
        let actual_cwd = std::fs::canonicalize(text.trim()).unwrap_or_else(|e| panic!("{h:?}: {text:?} ({e})"));
        assert_eq!(actual_cwd, expected_cwd, "{h:?}: user code must still run in requested cwd");
    }
}
