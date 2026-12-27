//! Ticket 03 双握手黑盒集成测试：Node 运行时确定性归因、WeakMap 防伪造、子命令统计上报与旧元数据降级。
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake, Spawn, path_js, temp_root};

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

/// 切片 1：确定性边界打标——初始编译语法错、用户运行时错（含无栈/eval语法错/手动SyntaxError）、
/// 全局未捕获异常（suspect + line）、事件循环耗尽 unfinished、写返回文件失败、非法 payload kind。
#[test]
fn runtime_boundary_attribution_syntax_user_uncaught_unfinished_and_result() {
    for h in Handshake::ALL {
        let root = temp_root("stats-rt-bounds");
        let stats_dir = root.join("stats");
        let temp_dir = root.join("ptc-temp");
        fs::create_dir_all(&temp_dir).unwrap();

        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_TEMP_DIR", temp_dir.to_string_lossy()),
        );

        // 1. 初始 VM 编译 SyntaxError → caller_misuse / js_syntax_error / runtime_compile
        let (t1, e1) = c.run_code("const x = 1;\nif (");
        assert!(e1 && t1.contains("SyntaxError:"), "{h:?}: {t1}");

        // 2. 用户同步 Error → caller_code_error / user_runtime_error / runtime_exec
        let (t2, e2) = c.run_code("const a = 1;\nthrow new Error('user boom');");
        assert!(e2 && t2.contains("Error: user boom"), "{h:?}: {t2}");

        // 3. 无栈原始字符串 throw "plain" → caller_code_error / user_runtime_error / runtime_exec
        let (t3, e3) = c.run_code(r#"throw "plain";"#);
        assert!(e3 && t3.contains("plain"), "{h:?}: {t3}");

        // 4. 运行期 eval 语法错 → 仍是 user_runtime_error（绝不误判为 js_syntax_error）
        let (t4, e4) = c.run_code(r#"eval("if (");"#);
        assert!(e4 && t4.contains("SyntaxError:"), "{h:?}: {t4}");

        // 5. 用户主动 throw new SyntaxError → 仍是 user_runtime_error
        let (t5, e5) = c.run_code(r#"throw new SyntaxError("manual");"#);
        assert!(e5 && t5.contains("SyntaxError: manual"), "{h:?}: {t5}");

        // 6. 全局未捕获异常（setTimeout 回调抛错，未命中 WeakMap）→ plugin_defect / unattributed_uncaught / suspect + line
        let (t6, e6) = c.run_code(
            "setTimeout(() => {\n  throw new Error('uncaught-boom');\n}, 10);\nawait new Promise((r) => setTimeout(r, 200));",
        );
        assert!(e6 && t6.contains("Error: uncaught-boom"), "{h:?}: {t6}");

        // 7. 全局未处理拒绝（未命中 WeakMap）→ plugin_defect / unattributed_uncaught / suspect
        let (t7, e7) =
            c.run_code("Promise.reject(new Error('unhandled-rej'));\nawait new Promise((r) => setTimeout(r, 100));");
        assert!(e7 && t7.contains("Error: unhandled-rej"), "{h:?}: {t7}");

        // 8. 事件循环耗尽程序未返回 → caller_misuse / program_unfinished / runtime_exec
        let (t8, e8) = c.run_code("await new Promise(() => {});");
        assert!(e8 && t8.contains("program did not finish"), "{h:?}: {t8}");

        // 9. result.complete 写返回文件失败（把当前 run 目录下的 return.txt 占位为目录）→ plugin_defect / return_write_failed / runtime_result / suspect
        let runs_dir = temp_dir.join("runs");
        let ret_fail_code = format!(
            r#"const fs = require('fs');
const path = require('path');
const runsDir = {runs};
for (const entry of fs.readdirSync(runsDir)) {{
  const p = path.join(runsDir, entry, 'return.txt');
  if (!fs.existsSync(p)) fs.mkdirSync(p);
}}
return "cannot-write-me";"#,
            runs = path_js(&runs_dir),
        );
        let (t9, e9) = c.run_code(&ret_fail_code);
        assert!(e9 && t9.starts_with("[error] "), "{h:?}: {t9}");

        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural, "{h:?}: server should exit naturally");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 9, "{h:?}: expected 9 records, got {recs:#?}");

        // 1. js_syntax_error
        assert_eq!(recs[0]["blame"], "caller_misuse", "rec[0]: {}", recs[0]);
        assert_eq!(recs[0]["error_code"], "js_syntax_error", "rec[0]: {}", recs[0]);
        assert_eq!(recs[0]["stage"], "runtime_compile", "rec[0]: {}", recs[0]);
        assert_eq!(recs[0]["error_line"], 2, "rec[0]: {}", recs[0]);
        assert!(recs[0].get("confidence").is_none(), "rec[0]: {}", recs[0]);

        // 2. user_runtime_error (Error with line)
        assert_eq!(recs[1]["blame"], "caller_code_error", "rec[1]: {}", recs[1]);
        assert_eq!(recs[1]["error_code"], "user_runtime_error", "rec[1]: {}", recs[1]);
        assert_eq!(recs[1]["stage"], "runtime_exec", "rec[1]: {}", recs[1]);
        assert_eq!(recs[1]["error_line"], 2, "rec[1]: {}", recs[1]);

        // 3. user_runtime_error (throw "plain", no stack)
        assert_eq!(recs[2]["blame"], "caller_code_error", "rec[2]: {}", recs[2]);
        assert_eq!(recs[2]["error_code"], "user_runtime_error", "rec[2]: {}", recs[2]);
        assert_eq!(recs[2]["stage"], "runtime_exec", "rec[2]: {}", recs[2]);
        assert!(recs[2].get("error_line").is_none(), "rec[2]: {}", recs[2]);

        // 4. eval SyntaxError → user_runtime_error
        assert_eq!(recs[3]["blame"], "caller_code_error", "rec[3]: {}", recs[3]);
        assert_eq!(recs[3]["error_code"], "user_runtime_error", "rec[3]: {}", recs[3]);
        assert_eq!(recs[3]["stage"], "runtime_exec", "rec[3]: {}", recs[3]);

        // 5. manual SyntaxError → user_runtime_error
        assert_eq!(recs[4]["blame"], "caller_code_error", "rec[4]: {}", recs[4]);
        assert_eq!(recs[4]["error_code"], "user_runtime_error", "rec[4]: {}", recs[4]);
        assert_eq!(recs[4]["stage"], "runtime_exec", "rec[4]: {}", recs[4]);

        // 6. uncaughtException → unattributed_uncaught / suspect + error_line=2
        assert_eq!(recs[5]["blame"], "plugin_defect", "rec[5]: {}", recs[5]);
        assert_eq!(recs[5]["error_code"], "unattributed_uncaught", "rec[5]: {}", recs[5]);
        assert_eq!(recs[5]["stage"], "runtime_exec", "rec[5]: {}", recs[5]);
        assert_eq!(recs[5]["confidence"], "suspect", "rec[5]: {}", recs[5]);
        assert_eq!(recs[5]["error_line"], 2, "rec[5]: {}", recs[5]);

        // 7. unhandledRejection → unattributed_uncaught / suspect
        assert_eq!(recs[6]["blame"], "plugin_defect", "rec[6]: {}", recs[6]);
        assert_eq!(recs[6]["error_code"], "unattributed_uncaught", "rec[6]: {}", recs[6]);
        assert_eq!(recs[6]["stage"], "runtime_exec", "rec[6]: {}", recs[6]);
        assert_eq!(recs[6]["confidence"], "suspect", "rec[6]: {}", recs[6]);

        // 8. unfinished → program_unfinished
        assert_eq!(recs[7]["blame"], "caller_misuse", "rec[7]: {}", recs[7]);
        assert_eq!(recs[7]["error_code"], "program_unfinished", "rec[7]: {}", recs[7]);
        assert_eq!(recs[7]["stage"], "runtime_exec", "rec[7]: {}", recs[7]);

        // 9. return_write_failed → plugin_defect / runtime_result / suspect
        assert_eq!(recs[8]["blame"], "plugin_defect", "rec[8]: {}", recs[8]);
        assert_eq!(recs[8]["error_code"], "return_write_failed", "rec[8]: {}", recs[8]);
        assert_eq!(recs[8]["stage"], "runtime_result", "rec[8]: {}", recs[8]);
        assert_eq!(recs[8]["confidence"], "suspect", "rec[8]: {}", recs[8]);
    }

    // 10. 验证真实运行时产物收到非法 payload.kind 时写出 errorCode: "unsupported_payload_kind"
    let root = temp_root("stats-rt-bad-kind");
    let meta_path = root.join("meta.json");
    let ret_path = root.join("return.txt");
    let payload = json!({
        "kind": "bogus",
        "metaPath": meta_path.to_string_lossy(),
        "returnPath": ret_path.to_string_lossy(),
        "nodeOptions": null
    });
    let mut child = Command::new(common::node_exe())
        .arg(common::runtime_path())
        .env_remove("NODE_OPTIONS")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn runtime");
    {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let meta: Value = serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
    assert_eq!(meta["status"], "error", "{meta}");
    assert_eq!(meta["errorCode"], "unsupported_payload_kind", "{meta}");
    assert!(meta.get("stats").is_none(), "non-code payload must not emit stats: {meta}");
}

/// 切片 2a：私有 WeakMap 对象身份映射——原样重抛与未处理拒绝保留 helper 码，
/// 包装成新 Error 归用户错误，且用户代码无法通过 Object.getOwnPropertySymbols/属性拷贝伪造。
#[test]
fn weakmap_prevents_forgery_and_distinguishes_rethrow_vs_wrap() {
    for h in Handshake::ALL {
        let root = temp_root("stats-rt-weakmap");
        let stats_dir = root.join("stats");
        let mut c =
            Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()));

        // 1. 直接 await 未捕获 helper 错 → cmd_not_found_enoent
        let (t1, e1) = c.run_code(r#"await run("agy-ptc-no-such-cmd-wm");"#);
        assert!(e1 && t1.contains("ENOENT"), "{h:?}: {t1}");

        // 2. catch 后原样重抛 → 仍保留 cmd_not_found_enoent
        let (t2, e2) = c.run_code(r#"try { await run("agy-ptc-no-such-cmd-wm"); } catch (e) { throw e; }"#);
        assert!(e2 && t2.contains("ENOENT"), "{h:?}: {t2}");

        // 3. catch 后包装成新 Error 抛出 → caller_code_error / user_runtime_error
        let (t3, e3) = c.run_code(
            r#"try { await run("agy-ptc-no-such-cmd-wm"); } catch (e) { throw new Error("wrapped: " + e.message); }"#,
        );
        assert!(e3 && t3.contains("wrapped:"), "{h:?}: {t3}");

        // 4. 尝试通过反射窥探 Symbol 与克隆所有 own keys 伪造 helper 错误 → 仍归 user_runtime_error
        let (t4, e4) = c.run_code(
            r#"let caught;
try { await run("agy-ptc-no-such-cmd-wm"); } catch (e) { caught = e; }
if (Object.getOwnPropertySymbols(caught).length !== 0) {
  return "LEAKED_SYMBOLS:" + Object.getOwnPropertySymbols(caught).length;
}
const forged = new Error(caught.message);
for (const key of Reflect.ownKeys(caught)) {
  if (key === 'stack') continue;
  Object.defineProperty(forged, key, Object.getOwnPropertyDescriptor(caught, key));
}
throw forged;"#,
        );
        assert!(e4 && !t4.contains("LEAKED_SYMBOLS"), "{h:?}: {t4}");

        // 5. 未 await 的 helper 失败触发 unhandledRejection → 命中 WeakMap 保留 cmd_not_found_enoent
        let (t5, e5) = c.run_code(
            r#"run("agy-ptc-no-such-cmd-wm"); await new Promise((r) => setTimeout(r, 150)); return "never";"#,
        );
        assert!(e5 && t5.contains("ENOENT") && !t5.contains("never"), "{h:?}: {t5}");

        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural, "{h:?}: server should exit naturally");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 5, "{h:?}: {recs:#?}");

        // 1. 直接抛
        assert_eq!(recs[0]["blame"], "caller_misuse", "{}", recs[0]);
        assert_eq!(recs[0]["error_code"], "cmd_not_found_enoent", "{}", recs[0]);
        assert_eq!(recs[0]["stage"], "runtime_helper", "{}", recs[0]);

        // 2. 原样重抛
        assert_eq!(recs[1]["blame"], "caller_misuse", "{}", recs[1]);
        assert_eq!(recs[1]["error_code"], "cmd_not_found_enoent", "{}", recs[1]);
        assert_eq!(recs[1]["stage"], "runtime_helper", "{}", recs[1]);

        // 3. 包装新 Error
        assert_eq!(recs[2]["blame"], "caller_code_error", "{}", recs[2]);
        assert_eq!(recs[2]["error_code"], "user_runtime_error", "{}", recs[2]);
        assert_eq!(recs[2]["stage"], "runtime_exec", "{}", recs[2]);

        // 4. 反射克隆伪造失败 → 仍为 user_runtime_error
        assert_eq!(recs[3]["blame"], "caller_code_error", "{}", recs[3]);
        assert_eq!(recs[3]["error_code"], "user_runtime_error", "{}", recs[3]);
        assert_eq!(recs[3]["stage"], "runtime_exec", "{}", recs[3]);

        // 5. 未 await 的 helper 拒绝 → 仍命中 WeakMap
        assert_eq!(recs[4]["blame"], "caller_misuse", "{}", recs[4]);
        assert_eq!(recs[4]["error_code"], "cmd_not_found_enoent", "{}", recs[4]);
        assert_eq!(recs[4]["stage"], "runtime_helper", "{}", recs[4]);
    }
}

/// 切片 2b：argv 与 helper 全部启动/参数/定位/I/O 错误码细分。
#[test]
fn helper_and_argv_error_codes_attributed_accurately() {
    for h in Handshake::ALL {
        let root = temp_root("stats-rt-helpers");
        let stats_dir = root.join("stats");
        let txt = root.join("plain.txt");
        fs::write(&txt, "hello").unwrap();
        let cmd_script = root.join("echo.cmd");
        fs::write(&cmd_script, "@echo off\r\necho %1\r\n").unwrap();
        let bad_exe = root.join("broken.exe");
        fs::write(&bad_exe, "not a valid pe executable").unwrap();
        let missing_dir = root.join("no-such-dir");
        let node = common::node_exe();

        // A. 通用 run()/pwsh()/bash() 参数错误与 run/argv 启动错误
        let mut c =
            Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()));

        // helper_invalid_args (7 cases)
        for code in [
            r#"await run("");"#,
            r#"await run("node", "not-an-array");"#,
            r#"await run("node", [], { timeoutMs: 0 });"#,
            r#"await pwsh(123);"#,
            r#"await pwsh("echo 1", { timeoutMs: -5 });"#,
            r#"await bash(123);"#,
            r#"await bash("echo 1", { timeoutMs: "5" });"#,
        ] {
            let (t, e) = c.run_code(code);
            assert!(e, "{h:?} {code}: {t}");
        }

        let cwd = common::repo_root().to_string_lossy().into_owned();
        // cmd_not_found_enoent (run_code + run argv)
        assert!(c.run_code(r#"await run("agy-ptc-definitely-missing-exe");"#).1);
        assert!(c.call_text("run", json!({ "argv": ["agy-ptc-definitely-missing-exe"], "cwd": cwd })).1);

        // cmd_not_executable_enoexec (run_code + run argv)
        assert!(c.run_code(&format!("await run({});", path_js(&txt))).1);
        assert!(c.call_text("run", json!({ "argv": [txt.to_string_lossy()], "cwd": cwd })).1);

        // cmd_newline_in_args (run_code + run argv)
        assert!(c.run_code(&format!(r#"await run({}, ["a\nb"]);"#, path_js(&cmd_script))).1);
        assert!(c.call_text("run", json!({ "argv": [cmd_script.to_string_lossy(), "a\nb"], "cwd": cwd })).1);

        // helper_cwd_not_found (missing dir + file as cwd)
        assert!(
            c.run_code(&format!(
                r#"await run({}, ["-e", "1"], {{ cwd: {} }});"#,
                path_js(&node),
                path_js(&missing_dir)
            ))
            .1
        );
        assert!(c.run_code(&format!(r#"await run({}, ["-e", "1"], {{ cwd: {} }});"#, path_js(&node), path_js(&txt))).1);

        // cmd_spawn_failed (corrupt .exe in run_code + run argv)
        assert!(c.run_code(&format!("await run({});", path_js(&bad_exe))).1);
        assert!(c.call_text("run", json!({ "argv": [bad_exe.to_string_lossy()], "cwd": cwd })).1);

        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural);

        // B. pwsh_not_found / bash_not_found / bash_system_dir
        let missing_pwsh = root.join("missing-pwsh.exe");
        let missing_bash = root.join("missing-bash.exe");
        let mut c2 = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_PWSH", missing_pwsh.to_string_lossy())
                .env("AGY_PTC_BASH", missing_bash.to_string_lossy()),
        );
        assert!(c2.run_code(r#"await pwsh("Write-Output 1");"#).1);
        assert!(c2.run_code(r#"await bash("echo 1");"#).1);
        assert!(c2.shutdown_graceful(Duration::from_secs(5)).1);

        // C. pwsh_script_too_long / pwsh_spawn_failed / bash_system_dir
        let mut c3 = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_PWSH", bad_exe.to_string_lossy())
                .env("AGY_PTC_BASH", r"C:\Windows\System32\bash.exe"),
        );
        assert!(c3.run_code(r#"await pwsh("a".repeat(15000));"#).1);
        assert!(c3.run_code(r#"await pwsh("Write-Output 1");"#).1);
        assert!(c3.run_code(r#"await bash("echo 1");"#).1);
        assert!(c3.shutdown_graceful(Duration::from_secs(5)).1);

        // D. bash_spawn_failed (corrupt bash exe) & bash_script_io_error (bash-scripts blocked by regular file)
        let mut c4 = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_BASH", bad_exe.to_string_lossy()),
        );
        assert!(c4.run_code(r#"await bash("echo 1");"#).1);
        assert!(c4.shutdown_graceful(Duration::from_secs(5)).1);

        let blocked_temp = root.join("blocked-bash-temp");
        fs::create_dir_all(&blocked_temp).unwrap();
        // 把 bash-scripts 占成普通文件，使 mkdirSync(config.scriptDir, { recursive: true }) 抛 EEXIST
        fs::write(blocked_temp.join("bash-scripts"), "blocker").unwrap();
        let mut c5 = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_TEMP_DIR", blocked_temp.to_string_lossy())
                .env("AGY_PTC_BASH", bad_exe.to_string_lossy()),
        );
        assert!(c5.run_code(r#"await bash("echo 1");"#).1);
        assert!(c5.shutdown_graceful(Duration::from_secs(5)).1);

        let recs = read_jsonl_records(&stats_dir);
        let expected: &[(&str, &str, &str, Option<&str>)] = &[
            // 7 helper_invalid_args
            ("caller_misuse", "helper_invalid_args", "runtime_helper", None),
            ("caller_misuse", "helper_invalid_args", "runtime_helper", None),
            ("caller_misuse", "helper_invalid_args", "runtime_helper", None),
            ("caller_misuse", "helper_invalid_args", "runtime_helper", None),
            ("caller_misuse", "helper_invalid_args", "runtime_helper", None),
            ("caller_misuse", "helper_invalid_args", "runtime_helper", None),
            ("caller_misuse", "helper_invalid_args", "runtime_helper", None),
            // 2 cmd_not_found_enoent
            ("caller_misuse", "cmd_not_found_enoent", "runtime_helper", None),
            ("caller_misuse", "cmd_not_found_enoent", "runtime_helper", None),
            // 2 cmd_not_executable_enoexec
            ("caller_misuse", "cmd_not_executable_enoexec", "runtime_helper", None),
            ("caller_misuse", "cmd_not_executable_enoexec", "runtime_helper", None),
            // 2 cmd_newline_in_args
            ("caller_misuse", "cmd_newline_in_args", "runtime_helper", None),
            ("caller_misuse", "cmd_newline_in_args", "runtime_helper", None),
            // 2 helper_cwd_not_found
            ("caller_misuse", "helper_cwd_not_found", "runtime_helper", None),
            ("caller_misuse", "helper_cwd_not_found", "runtime_helper", None),
            // 2 cmd_spawn_failed
            ("plugin_defect", "cmd_spawn_failed", "runtime_helper", Some("suspect")),
            ("plugin_defect", "cmd_spawn_failed", "runtime_helper", Some("suspect")),
            // B: pwsh_not_found, bash_not_found
            ("env_setup", "pwsh_not_found", "runtime_helper", None),
            ("env_setup", "bash_not_found", "runtime_helper", None),
            // C: pwsh_script_too_long, pwsh_spawn_failed, bash_system_dir
            ("caller_misuse", "pwsh_script_too_long", "runtime_helper", None),
            ("env_setup", "pwsh_spawn_failed", "runtime_helper", None),
            ("env_setup", "bash_system_dir", "runtime_helper", None),
            // D: bash_spawn_failed, bash_script_io_error
            ("env_setup", "bash_spawn_failed", "runtime_helper", None),
            ("env_setup", "bash_script_io_error", "runtime_helper", None),
        ];
        assert_eq!(recs.len(), expected.len(), "{h:?}: got {} recs: {recs:#?}", recs.len());
        for (i, ((blame, code, stage, conf), rec)) in expected.iter().zip(recs.iter()).enumerate() {
            assert_eq!(rec["blame"], *blame, "{h:?} case {i}: {rec}");
            assert_eq!(rec["error_code"], *code, "{h:?} case {i}: {rec}");
            assert_eq!(rec["stage"], *stage, "{h:?} case {i}: {rec}");
            assert_eq!(rec.get("confidence").and_then(Value::as_str), *conf, "{h:?} case {i}: {rec}");
        }
    }
}

/// 切片 3：仅 run_code 模式写出 8 项子命令统计；同步参数错不计入启动数与 spawn_error；
/// helper_bytes 累加截断前原始 stdout+stderr 字节；truncated 仅在实际丢弃 ≥1 字节时递增；
/// run 工具（argv 模式）不写出 helpers。
#[test]
fn run_code_reports_helper_stats_and_raw_helper_bytes() {
    for h in Handshake::ALL {
        let root = temp_root("stats-rt-counts");
        let stats_dir = root.join("stats");
        let missing_dir = root.join("no-such-dir");
        let missing_pwsh = root.join("missing-pwsh.exe");
        let node = common::node_exe();

        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_CAPTURE_CAP_BYTES", "16")
                .env("AGY_PTC_PWSH", missing_pwsh.to_string_lossy())
                .env("AGY_PTC_BASH", r"C:\Windows\System32\bash.exe"),
        );

        // 1. 混合批处理调用：精确验证 8 项指标与原始 helper_bytes
        let batch_code = format!(
            r#"const sw = async (p) => {{ try {{ return await p; }} catch {{ return null; }} }};
// 4 次同步参数校验失败：不计入 run/pwsh/bash，也不计入 spawn_error
await sw(run(""));
await sw(run("node", [], {{ timeoutMs: 0 }}));
await sw(pwsh(123));
await sw(bash(123));

// 2 次并发正常 run：第 1 次恰好 16B（== cap，不截断）；第 2 次 100B+50B=150B（截断，丢弃 134B）
const [exact, trunc] = await Promise.all([
  run({node}, ["-e", "process.stdout.write('0123456789'); process.stderr.write('abcdef');"]),
  run({node}, ["-e", "process.stdout.write('a'.repeat(100)); process.stderr.write('b'.repeat(50));"]),
]);
if (exact.truncated !== false || trunc.truncated !== true) throw new Error("unexpected truncated flags");

// 1 次非零退出（输出 3 字节）
const nz = await run({node}, ["-e", "process.stdout.write('err'); process.exit(7);"]);
if (nz.code !== 7) throw new Error("unexpected exit code");

// 2 次 run 启动失败（1 次同步 ENOENT + 1 次异步 cwd 缺失）
await sw(run("agy-ptc-missing-cmd-batch"));
await sw(run({node}, ["-e", "1"], {{ cwd: {missing} }}));

// 1 次 pwsh 定位失败 + 1 次 bash System32 拒绝
await sw(pwsh("Write-Output 1"));
await sw(bash("echo 1"));

return "batch-ok";"#,
            node = path_js(&node),
            missing = path_js(&missing_dir),
        );
        let (t1, e1) = c.run_code(&batch_code);
        assert!(!e1 && t1 == "batch-ok", "{h:?}: {t1}");

        // 2. 单条命令超时：timed_out=1、unclean=true、non_zero=0
        let timeout_code = format!(
            r#"const r = await run({node}, ["-e", "setTimeout(() => {{}}, 60000)"], {{ timeoutMs: 250 }});
return r.timedOut ? "timed-out" : "unexpected";"#,
            node = path_js(&node),
        );
        let (t2, e2) = c.run_code(&timeout_code);
        assert!(!e2 && t2 == "timed-out", "{h:?}: {t2}");

        // 3. run 工具（argv 模式）：不写 helpers
        let (t3, e3) = c.call_text(
            "run",
            json!({
                "argv": [node.to_string_lossy(), "-e", "process.stdout.write('argv-ok')"],
                "cwd": common::repo_root().to_string_lossy()
            }),
        );
        assert!(!e3 && t3 == "argv-ok", "{h:?}: {t3}");

        // 4. 无 helper 调用的 run_code：helpers 存在且全 0
        let (t4, e4) = c.run_code(r#"return "plain-ok";"#);
        assert!(!e4 && t4 == "plain-ok", "{h:?}: {t4}");

        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural);

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 4, "{h:?}: {recs:#?}");

        // 1. 混合批处理
        let h1 = &recs[0]["helpers"];
        assert_eq!(
            *h1,
            json!({
                "run": 5,
                "pwsh": 1,
                "bash": 1,
                "non_zero": 1,
                "spawn_error": 4,
                "timed_out": 0,
                "truncated": 1,
                "helper_bytes": 169,
                "queued": 0,
                "peak_concurrency": 2
            }),
            "{h:?} batch helpers: {}",
            recs[0]
        );
        assert!(recs[0].get("unclean").is_none(), "{}", recs[0]);

        // 2. 单条超时
        let h2 = &recs[1]["helpers"];
        assert_eq!(h2["run"], 1, "{}", recs[1]);
        assert_eq!(h2["non_zero"], 0, "{}", recs[1]);
        assert_eq!(h2["spawn_error"], 0, "{}", recs[1]);
        assert_eq!(h2["timed_out"], 1, "{}", recs[1]);
        assert_eq!(h2["truncated"], 0, "{}", recs[1]);
        assert_eq!(recs[1]["unclean"], true, "{}", recs[1]);

        // 3. run 工具无 helpers
        assert_eq!(recs[2]["tool"], "run");
        assert!(recs[2].get("helpers").is_none(), "argv mode must not emit helpers: {}", recs[2]);

        // 4. 无 helper 的 run_code 全 0
        assert_eq!(
            recs[3]["helpers"],
            json!({
                "run": 0,
                "pwsh": 0,
                "bash": 0,
                "non_zero": 0,
                "spawn_error": 0,
                "timed_out": 0,
                "truncated": 0,
                "helper_bytes": 0,
                "queued": 0,
                "peak_concurrency": 0
            }),
            "{}",
            recs[3]
        );
    }
}

/// 切片 4：同 Cargo 版本旧运行时缺失/未知 errorCode、损坏 stats、unfinished、未知状态及版本不匹配时宽容降级，
/// 不破坏原有结束判定与返回文案。
#[test]
fn legacy_and_corrupt_meta_fields_degrade_gracefully() {
    let ver = env!("CARGO_PKG_VERSION");
    for h in Handshake::ALL {
        let root = temp_root("stats-rt-legacy");
        let stats_dir = root.join("stats");
        let fake_runtime = root.join("legacy-runtime.cjs");
        let script = format!(
            r#"'use strict';
const fs = require('node:fs');
const p = JSON.parse(fs.readFileSync(0, 'utf8'));
const VER = {ver};
const cases = {{
  missing_error_code: {{ runtimeVersion: VER, status: 'error', message: 'legacy error', line: 3 }},
  unknown_error_code: {{ runtimeVersion: VER, status: 'error', errorCode: 'future_unknown_code', message: 'future err', line: null }},
  corrupt_stats_string: {{ runtimeVersion: VER, status: 'completed', hasReturn: false, stats: 'corrupt' }},
  corrupt_stats_negative: {{
    runtimeVersion: VER, status: 'completed', hasReturn: false,
    stats: {{ run: -1, pwsh: 0, bash: 0, nonZero: 0, spawnError: 0, timedOut: 0, truncated: 0, helperBytes: 0 }}
  }},
  legacy_unfinished: {{ runtimeVersion: VER, status: 'unfinished', message: 'program did not finish', line: null }},
  unknown_status: {{ runtimeVersion: VER, status: 'weird_status', message: 'odd', line: null }},
  unsupported_payload_kind: {{ runtimeVersion: VER, status: 'error', errorCode: 'unsupported_payload_kind', message: 'unsupported payload kind: bogus', line: null }},
  version_mismatch: {{
    runtimeVersion: '0.0.0-old', status: 'completed', hasReturn: false,
    stats: {{ run: 99, pwsh: 0, bash: 0, nonZero: 0, spawnError: 0, timedOut: 0, truncated: 0, helperBytes: 0 }}
  }},
}};
const meta = cases[p.code];
fs.writeFileSync(p.metaPath, JSON.stringify(meta));
process.exit(meta.status === 'completed' ? 0 : 1);
"#,
            ver = serde_json::to_string(ver).unwrap(),
        );
        fs::write(&fake_runtime, script).unwrap();

        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_RUNTIME", fake_runtime.to_string_lossy()),
        );

        let (t0, e0) = c.run_code("missing_error_code");
        assert!(e0 && t0 == "[error] legacy error（第 3 行）", "{h:?}: {t0}");
        let (t1, e1) = c.run_code("unknown_error_code");
        assert!(e1 && t1 == "[error] future err", "{h:?}: {t1}");
        let (t2, e2) = c.run_code("corrupt_stats_string");
        assert!(!e2 && t2 == "(no output)", "{h:?}: {t2}");
        let (t3, e3) = c.run_code("corrupt_stats_negative");
        assert!(!e3 && t3 == "(no output)", "{h:?}: {t3}");
        let (t4, e4) = c.run_code("legacy_unfinished");
        assert!(e4 && t4.contains("program did not finish"), "{h:?}: {t4}");
        let (t5, e5) = c.run_code("unknown_status");
        assert!(e5 && t5 == "[error] odd; fallback: use native run_command", "{h:?}: {t5}");
        let (t6, e6) = c.run_code("unsupported_payload_kind");
        assert!(e6 && t6.contains("unsupported payload kind"), "{h:?}: {t6}");
        let (t7, e7) = c.run_code("version_mismatch");
        assert!(e7 && t7.contains("runtime version mismatch"), "{h:?}: {t7}");

        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural);

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 8, "{h:?}: {recs:#?}");

        // 0. missing_error_code → runtime_error_unclassified / suspect + error_line=3
        assert_eq!(recs[0]["blame"], "plugin_defect");
        assert_eq!(recs[0]["error_code"], "runtime_error_unclassified");
        assert_eq!(recs[0]["stage"], "runtime_exec");
        assert_eq!(recs[0]["confidence"], "suspect");
        assert_eq!(recs[0]["error_line"], 3);

        // 1. unknown_error_code → runtime_error_unclassified / suspect
        assert_eq!(recs[1]["blame"], "plugin_defect");
        assert_eq!(recs[1]["error_code"], "runtime_error_unclassified");
        assert_eq!(recs[1]["stage"], "runtime_exec");
        assert_eq!(recs[1]["confidence"], "suspect");

        // 2 & 3. corrupt stats → 正常 completed / ok，且 helpers 静默忽略
        for r in [&recs[2], &recs[3]] {
            assert_eq!(r["outcome"], "completed", "{r}");
            assert_eq!(r["blame"], "ok", "{r}");
            assert!(r.get("helpers").is_none(), "corrupt stats must be silently ignored: {r}");
        }

        // 4. legacy_unfinished → program_unfinished
        assert_eq!(recs[4]["blame"], "caller_misuse");
        assert_eq!(recs[4]["error_code"], "program_unfinished");
        assert_eq!(recs[4]["stage"], "runtime_exec");

        // 5. unknown_status → meta_unknown_status / meta_read / confirmed
        assert_eq!(recs[5]["blame"], "plugin_defect");
        assert_eq!(recs[5]["error_code"], "meta_unknown_status");
        assert_eq!(recs[5]["stage"], "meta_read");
        assert_eq!(recs[5]["confidence"], "confirmed");

        // 6. unsupported_payload_kind → confirmed
        assert_eq!(recs[6]["blame"], "plugin_defect");
        assert_eq!(recs[6]["error_code"], "unsupported_payload_kind");
        assert_eq!(recs[6]["stage"], "runtime_exec");
        assert_eq!(recs[6]["confidence"], "confirmed");

        // 7. version_mismatch → confirmed, helpers ignored
        assert_eq!(recs[7]["blame"], "plugin_defect");
        assert_eq!(recs[7]["error_code"], "runtime_version_mismatch");
        assert_eq!(recs[7]["stage"], "meta_read");
        assert_eq!(recs[7]["confidence"], "confirmed");
        assert!(recs[7].get("helpers").is_none(), "{}", recs[7]);
    }
}

/// 取出唯一一条记录里的 `helpers` 计数子集：`(pwsh 启动数, bash 启动数, spawn_error)`。
fn pwsh_bash_counts(rec: &Value) -> (u64, u64, u64) {
    let h = &rec["helpers"];
    (h["pwsh"].as_u64().unwrap(), h["bash"].as_u64().unwrap(), h["spawn_error"].as_u64().unwrap())
}

/// `pwsh()`/`bash()` 多个错误并存时的报错优先级与 main 一致（定位失败先于 `timeoutMs` 校验）；
/// 只有 `timeoutMs` 单一错误时仍是同步参数错：不计启动数、不计 `spawn_error`，bash 不写临时脚本。
#[test]
fn pwsh_bash_locate_failure_outranks_invalid_timeout_and_single_timeout_error_stays_uncounted() {
    let root = temp_root("stats-rt-helper-priority");
    let stats_dir = root.join("stats");
    let missing_pwsh = root.join("missing-pwsh.exe");
    let missing_bash = root.join("missing-bash.exe");

    // 1. pwsh：定位失败 + timeoutMs 非法 → 报定位失败（pwsh_not_found），计入启动数与 spawn_error
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_PWSH", missing_pwsh.to_string_lossy()),
    );
    let (t, e) = c.run_code("await pwsh('1', { timeoutMs: -1 });");
    assert!(e, "{t}");
    assert!(t.contains("AGY_PTC_PWSH points to a missing file"), "locate error must win over timeoutMs: {t}");
    assert!(!t.contains("timeoutMs must be"), "{t}");
    assert!(c.shutdown_graceful(Duration::from_secs(5)).1);

    // 2. bash：同上（bash_not_found）
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_BASH", missing_bash.to_string_lossy()),
    );
    let (t, e) = c.run_code("await bash('1', { timeoutMs: -1 });");
    assert!(e, "{t}");
    assert!(t.contains("AGY_PTC_BASH points to a missing file"), "locate error must win over timeoutMs: {t}");
    assert!(!t.contains("timeoutMs must be"), "{t}");
    assert!(c.shutdown_graceful(Duration::from_secs(5)).1);

    // 3. 单一 timeoutMs 错误：用一个确实存在的文件冒充可执行文件（校验失败先于启动，不会真的运行）
    let fake_exe = common::node_exe();
    let scripts_root = root.join("ptc-temp");
    fs::create_dir_all(&scripts_root).unwrap();
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_TEST_TEMP_DIR", scripts_root.to_string_lossy())
            .env("AGY_PTC_PWSH", fake_exe.to_string_lossy())
            .env("AGY_PTC_BASH", fake_exe.to_string_lossy()),
    );
    let (t, e) = c.run_code("await pwsh('1', { timeoutMs: -1 });");
    assert!(e && t.contains("pwsh: timeoutMs must be a positive number of milliseconds"), "{t}");
    let (t, e) = c.run_code("await bash('1', { timeoutMs: -1 });");
    assert!(e && t.contains("bash: timeoutMs must be a positive number of milliseconds"), "{t}");
    assert!(c.shutdown_graceful(Duration::from_secs(5)).1);
    // timeoutMs 校验先于写临时脚本：脚本目录根本不会建；runs 目录存在说明服务端确实用了这个临时根，检查没有空转
    assert!(scripts_root.join("runs").is_dir(), "server must use AGY_PTC_TEST_TEMP_DIR");
    assert!(!scripts_root.join("bash-scripts").exists(), "invalid timeoutMs must not write a temp script");

    let recs = read_jsonl_records(&stats_dir);
    assert_eq!(recs.len(), 4, "{recs:#?}");
    let expect: [(&str, (u64, u64, u64)); 4] = [
        ("pwsh_not_found", (1, 0, 1)),
        ("bash_not_found", (0, 1, 1)),
        ("helper_invalid_args", (0, 0, 0)),
        ("helper_invalid_args", (0, 0, 0)),
    ];
    for (i, ((code, counts), rec)) in expect.iter().zip(recs.iter()).enumerate() {
        assert_eq!(rec["error_code"], *code, "case {i}: {rec}");
        assert_eq!(pwsh_bash_counts(rec), *counts, "case {i} (pwsh, bash, spawn_error): {rec}");
    }
}

/// 超长 pwsh 脚本同时带非法 `timeoutMs` 时仍报 `pwsh_script_too_long`（main 的优先级），并计入启动数与 `spawn_error`。
/// 长度校验先于启动，用 node.exe 冒充 pwsh 覆写路径即可，不依赖本机装有 PowerShell 7。
#[test]
fn pwsh_script_too_long_outranks_invalid_timeout() {
    let fake_pwsh = common::node_exe();
    let root = temp_root("stats-rt-pwsh-too-long");
    let stats_dir = root.join("stats");
    let mut c = Client::connect_with(
        Handshake::Initialize,
        Spawn::default()
            .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
            .env("AGY_PTC_PWSH", fake_pwsh.to_string_lossy()),
    );
    let (t, e) = c.run_code("await pwsh('a'.repeat(15000), { timeoutMs: -1 });");
    assert!(e && t.contains("pwsh: script too long"), "too-long error must win over timeoutMs: {t}");
    assert!(!t.contains("timeoutMs must be"), "{t}");
    assert!(c.shutdown_graceful(Duration::from_secs(5)).1);

    let recs = read_jsonl_records(&stats_dir);
    assert_eq!(recs.len(), 1, "{recs:#?}");
    assert_eq!(recs[0]["error_code"], "pwsh_script_too_long", "{}", recs[0]);
    assert_eq!(pwsh_bash_counts(&recs[0]), (1, 0, 1), "{}", recs[0]);
}

/// 逐个执行用例程序（第一项是代码），返回按顺序对应的 `(返回文本, 统计记录)`。
fn run_and_collect(tag: &str, h: Handshake, envs: &[(&str, &str)], codes: &[&str]) -> Vec<(String, Value)> {
    let root = temp_root(tag);
    let stats_dir = root.join("stats");
    let mut spawn = Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy());
    for (k, v) in envs {
        spawn = spawn.env(k, *v);
    }
    let mut c = Client::connect_with(h, spawn);
    let texts: Vec<String> = codes.iter().map(|code| c.run_code(code).0).collect();
    assert!(c.shutdown_graceful(Duration::from_secs(5)).1, "{h:?}");
    let recs = read_jsonl_records(&stats_dir);
    assert_eq!(recs.len(), codes.len(), "{h:?}: {recs:#?}");
    texts.into_iter().zip(recs).collect()
}

/// 结果协议里的新增字段：子码只在 `user_runtime_error` 且值在白名单内时落盘；`stash` 损坏只丢 `stash`；
/// 排队/峰值存在但非法时整个 `helpers` 作废，缺失（旧运行时）则只是没有这两项。
#[test]
fn meta_subcode_stash_and_concurrency_fields_are_validated_in_isolation() {
    let root = temp_root("stats-rt-new-meta");
    let fake_runtime = root.join("fake-runtime.cjs");
    fs::write(
        &fake_runtime,
        r#"const fs = require('node:fs');
const p = JSON.parse(fs.readFileSync(0, 'utf8'));
fs.writeFileSync(p.metaPath, p.code);"#,
    )
    .unwrap();
    let ok_stats = json!({"run": 1, "pwsh": 0, "bash": 0, "nonZero": 0, "spawnError": 0, "timedOut": 0,
                          "truncated": 0, "helperBytes": 5, "queued": 0, "peakConcurrency": 1});
    let ok_stash = json!({"writes": 1, "reads": 2, "hits": 1, "deletes": 0});
    let meta = |code: &str, extra: Value| {
        let mut v = json!({"runtimeVersion": env!("CARGO_PKG_VERSION"), "status": "error", "errorCode": code,
                           "message": "m", "line": null, "stats": ok_stats, "stash": ok_stash});
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    let user = "user_runtime_error";
    let without = |key: &str| {
        let mut s = ok_stats.clone();
        s.as_object_mut().unwrap().remove(key);
        json!({ "stats": s })
    };
    let with = |key: &str, val: Value| {
        let mut s = ok_stats.clone();
        s[key] = val;
        json!({ "stats": s })
    };
    // (元数据, 子码, stash 是否保留, helpers 是否保留)
    let cases = [
        (meta(user, json!({"errorSubcode": "fs_error"})), Some("fs_error"), true, true),
        (meta(user, json!({"errorSubcode": "assertion_error"})), Some("assertion_error"), true, true),
        (meta(user, json!({"errorSubcode": "child_process_error"})), Some("child_process_error"), true, true),
        (meta(user, json!({})), None, true, true),
        (meta(user, json!({"errorSubcode": "C:\\secret\\file"})), None, true, true),
        (meta(user, json!({"errorSubcode": 7})), None, true, true),
        (meta("unattributed_uncaught", json!({"errorSubcode": "type_error"})), None, true, true),
        (meta("js_syntax_error", json!({"errorSubcode": "syntax_error"})), None, true, true),
        (meta("js_syntax_error", json!({"errorSubcode": "assertion_error"})), None, true, true),
        (meta("future_unknown_code", json!({"errorSubcode": "other"})), None, true, true),
        (meta("future_unknown_code", json!({"errorSubcode": "child_process_error"})), None, true, true),
        (meta(user, json!({"stash": "secret-key"})), None, false, true),
        (meta(user, json!({"stash": {"writes": 1, "reads": 1, "hits": 1}})), None, false, true),
        (meta(user, json!({"stash": {"writes": -1, "reads": 1, "hits": 1, "deletes": 0}})), None, false, true),
        (meta(user, json!({"stash": {"writes": 0, "reads": 1, "hits": 2, "deletes": 0}})), None, false, true),
        (meta(user, json!({"stash": {"writes": 0, "reads": 0, "hits": 0, "deletes": 0}})), None, false, true),
        (meta(user, with("queued", json!(-1))), None, true, false),
        (meta(user, with("peakConcurrency", json!("8"))), None, true, false),
        // 正常完成、非零退出、返回值文件缺失三条路径同样带出 stash 与 helpers
        (meta(user, json!({"status": "completed", "hasReturn": false})), None, true, true),
        (meta(user, json!({"status": "completed", "hasReturn": false, "exitCode": 3})), None, true, true),
        (meta(user, json!({"status": "completed", "hasReturn": true})), None, true, true),
    ];
    let codes: Vec<String> = cases.iter().map(|(m, ..)| m.to_string()).collect();
    let mut codes: Vec<&str> = codes.iter().map(String::as_str).collect();
    let legacy = [meta(user, without("queued")).to_string(), meta(user, without("peakConcurrency")).to_string()];
    codes.extend(legacy.iter().map(String::as_str));

    for h in Handshake::ALL {
        let envs = [("AGY_PTC_RUNTIME", &*fake_runtime.to_string_lossy())];
        let out = run_and_collect("stats-rt-new-meta-out", h, &envs, &codes);
        for ((meta, sub, stash, helpers), (_, rec)) in cases.iter().zip(&out) {
            assert_eq!(rec.get("error_subcode").and_then(Value::as_str), *sub, "{h:?} {meta}\n{rec}");
            assert_eq!(rec.get("stash"), stash.then_some(&ok_stash), "{h:?} {meta}\n{rec}");
            assert_eq!(rec.get("helpers").is_some(), *helpers, "{h:?} {meta}\n{rec}");
            assert!(!rec.to_string().contains("secret"), "{rec}");
        }
        for (key, (_, rec)) in ["queued", "peak_concurrency"].iter().zip(&out[cases.len()..]) {
            assert!(rec["helpers"].get(key).is_none(), "{h:?}: {rec}");
            assert_eq!(rec["helpers"]["helper_bytes"], 5, "{h:?}: {rec}");
        }
    }
}

/// 排队、峰值与暂存计数从真实运行时一路进到 JSONL 和 `stats --json`；JSONL 里没有键名和内容。
#[test]
fn concurrency_and_stash_gauges_flow_from_runtime_to_summary() {
    let node = path_js(&common::node_exe());
    let queued = format!(
        "await Promise.all([1, 2, 3, 4, 5].map(() => run({node}, ['-e', 'setTimeout(() => {{}}, 200)']))); return 'ok';"
    );
    for h in Handshake::ALL {
        let root = temp_root("stats-rt-gauges");
        let (stats_dir, temp) = (root.join("stats"), root.join("temp"));
        fs::create_dir_all(&temp).unwrap();
        let mut c = Client::connect_with(
            h,
            Spawn::default()
                .env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy())
                .env("AGY_PTC_TEST_TEMP_DIR", temp.to_string_lossy())
                .env("AGY_PTC_HELPER_CONCURRENCY", "2"),
        );
        assert_eq!(c.run_code(&queued), ("ok".into(), false), "{h:?}");
        let (t, e) =
            c.run_code("store('SECRETKEY', 'SECRETVALUE'); load('SECRETKEY'); load('MISSINGKEY'); return 'ok';");
        assert!(!e, "{h:?}: {t}");
        // 出错的调用同样带出已发生的暂存计数
        assert!(c.run_code("load('SECRETKEY'); store('SECRETKEY', undefined); throw new Error('boom');").1, "{h:?}");
        assert_eq!(c.run_code("return 'plain';"), ("plain".into(), false));
        assert!(c.shutdown_graceful(Duration::from_secs(5)).1);

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs[0]["helpers"]["queued"], 3, "{h:?}: {}", recs[0]);
        assert_eq!(recs[0]["helpers"]["peak_concurrency"], 2, "{h:?}: {}", recs[0]);
        assert!(recs[0].get("stash").is_none(), "没用过暂存时省略: {}", recs[0]);
        assert_eq!(recs[1]["stash"], json!({"writes": 1, "reads": 2, "hits": 1, "deletes": 0}), "{h:?}");
        assert_eq!(recs[2]["stash"], json!({"writes": 0, "reads": 1, "hits": 1, "deletes": 1}), "{h:?}");
        assert_eq!(recs[2]["error_subcode"], "thrown_error", "{h:?}: {}", recs[2]);
        assert_eq!(recs[3]["helpers"]["queued"], 0, "上报的 0 必须落盘: {}", recs[3]);
        let raw = json!(recs).to_string();
        for secret in ["SECRETKEY", "SECRETVALUE", "MISSINGKEY", "boom"] {
            assert!(!raw.contains(secret), "{secret} 泄漏进统计: {raw}");
        }

        let out = common::StatsCmd::new().stats_dir(&stats_dir).args(["--all", "--json"]).run();
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        let helpers = &v["summary"]["helpers"];
        assert_eq!(helpers["concurrency_samples"], 4, "{helpers}");
        assert_eq!((&helpers["queued_calls"], &helpers["queued_helpers_total"]), (&json!(1), &json!(3)));
        assert_eq!(helpers["peak_concurrency_max"], 2);
        assert_eq!(v["summary"]["stash"]["hit_rate"], 0.6667, "{}", v["summary"]["stash"]);
        assert_eq!(v["top_errors"][0]["error_subcode"], "thrown_error", "{}", v["top_errors"]);
    }
}

/// `user_runtime_error` 的 10 类受控子码：双握手下每个程序抛一个错，核对主码不变、子码精确；其他主码不带子码。
#[test]
fn user_runtime_error_subcodes_are_classified_by_error_identity() {
    let node = path_js(&common::node_exe());
    // 手工拼的系统错误：原生 Error 加上给定属性
    let sys = |props: &str| format!("throw Object.assign(new Error('x'), {{ {props} }});");
    let mut cases: Vec<(String, Option<&str>)> = Vec::new();
    let mut add = |sub: &'static str, code: &str| cases.push((code.to_string(), Some(sub)));

    for code in ["require('agy-ptc-no-such-module');", "await import('agy-ptc-no-such-module');"] {
        add("module_not_found", code);
    }

    let fs_prelude = "const fs = require('fs'), path = require('path');\
        const dir = fs.mkdtempSync(path.join(require('os').tmpdir(), 'agy-ptc-sub-'));\
        process.on('exit', () => fs.rmSync(dir, { recursive: true, force: true }));";
    for code in [
        "fs.readFileSync(path.join(dir, 'missing'));",
        "await fs.promises.readFile(path.join(dir, 'missing'));",
        "fs.mkdirSync(dir);",
        "fs.writeFileSync(path.join(dir, 'f'), ''); fs.rmdirSync(dir);",
        // 基于 fd 的读不附带 path
        "fs.readFileSync(dir);",
        // ERR_FS_*：直接原型的构造器不是原生函数，只看 code
        "fs.rmSync(dir);",
        // Node 24 下新增覆盖：opendir 无 path、mkdtemp 带 path、无效 fd 触发 EBADF
        "fs.opendirSync(path.join(dir, 'missing'));",
        "fs.mkdtempSync(path.join(dir, 'missing', 'p-'));",
        "fs.readFileSync(999999);",
        "fs.ftruncateSync(999999);",
        "fs.closeSync(999999);",
        "fs.fsyncSync(999999);",
        "fs.fdatasyncSync(999999);",
        "fs.futimesSync(999999, 0, 0);",
        "fs.fchmodSync(999999, 0o644);",
    ] {
        add("fs_error", &format!("{fs_prelude}{code}"));
    }
    // Windows 下 fs.fchownSync(999999, 0, 0) 不抛错，用错误形状夹具覆盖
    add("fs_error", &sys("code: 'EBADF', syscall: 'fchown'"));
    for code in [
        "ENOENT",
        "EACCES",
        "EPERM",
        "EISDIR",
        "ENOTDIR",
        "EEXIST",
        "EBUSY",
        "EMFILE",
        "ENFILE",
        "ENOSPC",
        "EINVAL",
        "ENOTEMPTY",
        "EXDEV",
        "ENAMETOOLONG",
        "EROFS",
        "ELOOP",
        "EBADF",
    ] {
        add("fs_error", &sys(&format!("code: '{code}', syscall: 'open', path: 'p'")));
    }
    for syscall in [
        "open",
        "stat",
        "lstat",
        "fstat",
        "scandir",
        "read",
        "write",
        "mkdir",
        "mkdtemp",
        "rmdir",
        "unlink",
        "rename",
        "copyfile",
        "access",
        "chmod",
        "chown",
        "realpath",
        "readlink",
        "symlink",
        "link",
        "truncate",
        "utime",
        "watch",
        "opendir",
        "ftruncate",
        "close",
        "fsync",
        "fdatasync",
        "futime",
        "fchmod",
        "fchown",
    ] {
        add("fs_error", &sys(&format!("code: 'EPERM', syscall: '{syscall}', path: 'p'")));
        let by_fd = [
            "read",
            "write",
            "fstat",
            "opendir",
            "ftruncate",
            "close",
            "fsync",
            "fdatasync",
            "futime",
            "fchmod",
            "fchown",
        ]
        .contains(&syscall);
        add(if by_fd { "fs_error" } else { "other" }, &sys(&format!("code: 'EPERM', syscall: '{syscall}'")));
    }

    // assertion_error
    for code in ["require('assert')(false);", "require('node:assert').strictEqual(1, 2);"] {
        add("assertion_error", code);
    }

    // child_process_error：同步/异步报错先在脚本内断言真实属性再重抛，避免启动失败导致同子码假绿
    let cp_cases = [
        "require('child_process').execFileSync('agy-ptc-no-such-exe');".to_string(),
        sys("code: 'ENOENT', syscall: 'spawnSync git', path: 'git'"),
        sys("code: 'ENOENT', syscall: 'spawn git', path: 'git'"),
        sys("pid: 123, output: [], status: null, signal: 'SIGTERM'"),
        format!(
            "try {{ require('child_process').execFileSync({node}, ['-e', 'process.exit(3)']); }}\
             catch (e) {{ if (e.code !== undefined || e.status !== 3 || !Number.isInteger(e.pid) || !Array.isArray(e.output)) throw new TypeError('bad shape'); throw e; }}"
        ),
        format!(
            "try {{ const n = {node}; require('child_process').execSync(`\"${{n}}\" -e \"process.exit(4)\"`); }}\
             catch (e) {{ if (e.code !== undefined || e.status !== 4 || !Number.isInteger(e.pid) || !Array.isArray(e.output)) throw new TypeError('bad shape'); throw e; }}"
        ),
        format!(
            "try {{ require('child_process').execFileSync({node}, ['-e', 'setTimeout(() => {{}}, 5000)'], {{ timeout: 100 }}); }}\
             catch (e) {{ if (e.code !== 'ETIMEDOUT' || typeof e.signal !== 'string') throw new TypeError('bad shape'); throw e; }}"
        ),
        "const r = require('child_process').spawnSync('agy-ptc-no-such-exe');\
         if (!r.error || r.error.code !== 'ENOENT' || typeof r.error.syscall !== 'string') throw new TypeError('bad shape');\
         throw r.error;"
            .to_string(),
        format!(
            "const execFile = require('util').promisify(require('child_process').execFile);\
             try {{ await execFile({node}, ['-e', 'process.exit(5)']); }}\
             catch (e) {{ if (e.code !== 5 || typeof e.cmd !== 'string' || typeof e.killed !== 'boolean') throw new TypeError('bad shape'); throw e; }}"
        ),
        format!(
            "const exec = require('util').promisify(require('child_process').exec);\
             try {{ const n = {node}; await exec(`\"${{n}}\" -e \"process.exit(6)\"`); }}\
             catch (e) {{ if (e.code !== 6 || typeof e.cmd !== 'string' || typeof e.killed !== 'boolean') throw new TypeError('bad shape'); throw e; }}"
        ),
        format!(
            "const execFile = require('util').promisify(require('child_process').execFile);\
             try {{ await execFile({node}, ['-e', 'setTimeout(() => {{}}, 5000)'], {{ timeout: 100 }}); }}\
             catch (e) {{ if (e.code !== null || typeof e.signal !== 'string' || typeof e.cmd !== 'string' || typeof e.killed !== 'boolean') throw new TypeError('bad shape'); throw e; }}"
        ),
        format!(
            "const exec = require('util').promisify(require('child_process').exec);\
             try {{ const n = {node}; await exec(`\"${{n}}\" -e \"process.stdout.write('x'.repeat(2048))\"`, {{ maxBuffer: 64 }}); }}\
             catch (e) {{ if (e.code !== 'ERR_CHILD_PROCESS_STDIO_MAXBUFFER') throw new TypeError('bad shape'); throw e; }}"
        ),
    ];
    for code in &cp_cases {
        add("child_process_error", code);
    }

    for code in ["JSON.parse('{');", "eval('if (');", "throw new SyntaxError('x');"] {
        add("syntax_error", code);
    }
    for code in [
        "null.x;",
        "require('path').join(1);",
        "require('vm').runInNewContext('null.x');",
        "throw require('vm').runInNewContext('new TypeError(\"x\")');",
        "throw Object.assign(new TypeError('x'), { pid: 1, output: [], status: 1 });",
    ] {
        add("type_error", code);
    }
    for code in ["agyPtcUndefinedName;", "require('vm').runInNewContext('agyPtcUndefinedName');"] {
        add("reference_error", code);
    }
    for code in ["Buffer.alloc(-1);", "new Array(-1);", "(function f() { f(); })();"] {
        add("range_error", code);
    }
    for code in [
        "throw new Error('x');",
        "throw require('vm').runInNewContext('new Error(\"x\")');",
        // 只有 message 读不出来：分类不依赖 message
        "throw Object.defineProperty(new Error('x'), 'message', { get() { throw new Error('y'); } });",
        // 无 code 普通 Error 附带非合格同步子进程字段时回退 thrown_error
        "throw Object.assign(new Error('x'), { pid: NaN, output: [], status: 1 });",
        "throw Object.assign(new Error('x'), { pid: Infinity, output: [], status: 1 });",
        "throw Object.assign(new Error('x'), { pid: 1, output: [], status: 0 });",
    ] {
        add("thrown_error", code);
    }
    for code in [
        "throw 'plain';",
        "throw null;",
        "throw undefined;",
        "throw { code: 'ENOENT', syscall: 'open', path: 'p' };",
        "throw { code: 'MODULE_NOT_FOUND', name: 'TypeError' };",
        "throw { code: 'ERR_ASSERTION' };",
        "throw Object.create(TypeError.prototype);",
        "throw new Proxy(new TypeError('x'), {});",
        "class E extends Error {} throw new E('x');",
        "class Sub extends Error { pid = 1; output = []; status = 1; } throw new Sub('x');",
        "class Fake extends Error { name = 'TypeError'; } throw new Fake('x');",
        "class SubTE extends TypeError {} throw new SubTE('x');",
        "class SubSE extends SyntaxError { name = 'SyntaxError'; } throw new SubSE('x');",
        "throw Object.assign(new Error('x'), { name: 'TypeError' });",
        "throw Object.assign(new TypeError('x'), { name: 'Custom' });",
        "throw Object.setPrototypeOf(new Error('x'), null);",
        // 直接原型自带原生构造器，但原型链不是恰好两步
        "throw Object.setPrototypeOf(new Error('x'), Object.assign(Object.create(Error.prototype), { constructor: Error }));",
        "throw Object.setPrototypeOf(new Error('x'), Object.assign(Object.create(null), { constructor: Error, name: 'Error' }));",
        "decodeURIComponent('%');",
        "throw Object.defineProperty(new TypeError('x'), 'name', { get() { throw new Error('y'); } });",
        "throw Object.defineProperty(new Error('x'), 'code', { get() { throw new Error('y'); } });",
        "throw Object.defineProperty(Object.assign(new Error('x'), { code: 'ENOENT' }), 'syscall', { get() { throw new Error('y'); } });",
        "throw Object.defineProperty(new Error('x'), 'pid', { get() { throw new Error('y'); } });",
        "throw Object.defineProperty(Object.assign(new Error('x'), { code: 1 }), 'cmd', { get() { throw new Error('y'); } });",
        "throw Object.setPrototypeOf(new Error('x'), new Proxy({}, { getPrototypeOf() { throw 1; } }));",
        // code 不是字符串：不参与匹配，但也不算"没有 code"；异步子进程负例亦归 other
        "throw Object.assign(new Error('x'), { code: 42 });",
        "throw Object.assign(new Error('x'), { code: null });",
        "throw Object.assign(new Error('x'), { cmd: 'x', killed: false, code: 0 });",
        "throw Object.assign(new Error('x'), { cmd: 'x', killed: false, code: NaN });",
        "throw Object.assign(new Error('x'), { cmd: 'x', killed: false, code: Infinity });",
        "throw Object.assign(new Error('x'), { code: { startsWith: () => true } });",
    ] {
        add("other", code);
    }
    for props in [
        "code: 'E', syscall: 'spawn-task'",
        "code: 'EPERM', syscall: 'open', path: 1",
        "code: 'EPERM', path: 'p'",
        "code: 'ETIMEDOUT', syscall: 'read'",
        "code: 'X_ERR_FS_', syscall: 'open', path: 'p'",
    ] {
        add("other", &sys(props));
    }
    // 错误码类先于构造器类
    add("fs_error", "throw Object.assign(new TypeError('x'), { code: 'ENOENT', syscall: 'open', path: 'p' });");
    add("fs_error", "throw Object.assign(new RangeError('x'), { code: 'ERR_FS_FILE_TOO_LARGE' });");
    add("module_not_found", "throw Object.assign(new SyntaxError('x'), { code: 'MODULE_NOT_FOUND' });");
    // 主码优先：不是 user_runtime_error 的一律没有子码
    for code in [
        "if (".to_string(),
        "setTimeout(() => null.x, 1); await new Promise((r) => setTimeout(r, 5000));".to_string(),
        "Promise.reject(new TypeError('x')); await new Promise((r) => setTimeout(r, 5000));".to_string(),
        "await run('agy-ptc-no-such-exe');".to_string(),
        format!("await run({node}, 'not-an-array');"),
        "store('bad key', 1);".to_string(),
    ] {
        cases.push((code, None));
    }

    let codes: Vec<&str> = cases.iter().map(|(c, _)| c.as_str()).collect();
    for h in Handshake::ALL {
        let out = run_and_collect("stats-rt-subcode", h, &[], &codes);
        for ((code, want), (text, rec)) in cases.iter().zip(&out) {
            assert_eq!(rec["error_code"] == "user_runtime_error", want.is_some(), "{h:?} {code}\n{text}\n{rec}");
            assert_eq!(rec.get("error_subcode").and_then(Value::as_str), *want, "{h:?} {code}\n{text}\n{rec}");
        }
    }
}

/// 运行时只在主码为 `user_runtime_error` 时才计算并写出 `errorSubcode`（监管侧会忽略夹带的子码，所以直接看结果文件）。
#[test]
fn runtime_meta_carries_subcode_only_for_user_runtime_error() {
    use std::io::Write;
    let root = temp_root("stats-rt-meta-subcode");
    for (i, (code, error_code, sub)) in [
        ("throw new TypeError('x');", "user_runtime_error", Some("type_error")),
        ("if (", "js_syntax_error", None),
        ("setTimeout(() => null.x, 1); await new Promise((r) => setTimeout(r, 5000));", "unattributed_uncaught", None),
    ]
    .into_iter()
    .enumerate()
    {
        let meta_path = root.join(format!("meta-{i}.json"));
        let payload = json!({"kind": "code", "code": code, "metaPath": meta_path.to_string_lossy(),
                             "returnPath": root.join("return.txt").to_string_lossy(), "nodeOptions": null});
        let mut child = Command::new(common::node_exe())
            .arg(common::runtime_path())
            .env_remove("NODE_OPTIONS")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn runtime");
        child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        child.wait().unwrap();
        let meta: Value = serde_json::from_str(&fs::read_to_string(&meta_path).unwrap()).unwrap();
        assert_eq!(meta["errorCode"], error_code, "{meta}");
        assert_eq!(meta.get("errorSubcode").and_then(Value::as_str), sub, "{meta}");
    }
}

/// 错误对象的属性读取会抛错时，三个错误出口仍写出结果文件：返回可读的降级文案，归因不变。
#[test]
fn hostile_error_getters_degrade_without_losing_the_result() {
    let bad = |props: &[&str]| {
        let defs: String =
            props.iter().map(|p| format!("Object.defineProperty(e, '{p}', {{ get() {{ throw 1; }} }});")).collect();
        format!("const e = new TypeError('msg'); {defs}")
    };
    let wait = "await new Promise((r) => setTimeout(r, 5000));";
    let cases = [
        (format!("{} throw e;", bad(&["name"])), "[error] Error: msg", "user_runtime_error"),
        (format!("{} throw e;", bad(&["message"])), "[error] TypeError", "user_runtime_error"),
        (format!("{} throw e;", bad(&["name", "message", "stack", "code"])), "[error] Error", "user_runtime_error"),
        // 非 Error 值：检查表示和字符串转换都抛错
        (
            "throw { [require('util').inspect.custom]() { throw 1; }, toString() { throw 1; } };".into(),
            "[error] unknown error",
            "user_runtime_error",
        ),
        (
            "const p = Proxy.revocable({}, {}); p.revoke(); throw p.proxy;".into(),
            "[error] unknown error",
            "user_runtime_error",
        ),
        (
            format!("{} setTimeout(() => {{ throw e; }}, 1); {wait}", bad(&["name"])),
            "[error] Error: msg",
            "unattributed_uncaught",
        ),
        (format!("{} Promise.reject(e); {wait}", bad(&["name"])), "[error] Error: msg", "unattributed_uncaught"),
    ];
    let codes: Vec<&str> = cases.iter().map(|(c, ..)| c.as_str()).collect();
    for h in Handshake::ALL {
        let out = run_and_collect("stats-rt-getters", h, &[], &codes);
        for ((code, text_prefix, error_code), (text, rec)) in cases.iter().zip(&out) {
            assert!(text.starts_with(text_prefix), "{h:?} {code}\n{text}");
            assert_eq!(rec["error_code"], *error_code, "{h:?} {code}\n{rec}");
        }
    }
}
