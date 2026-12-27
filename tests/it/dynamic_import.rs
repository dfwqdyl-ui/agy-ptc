//! Ticket 01 双握手黑盒集成测试：`run_code` 动态 `import()`、警告隔离、解析隔离、行号与异步归因边界。
//!
//! 全部 MCP 调用均显式传入绝对 `cwd`，不依赖服务端默认工作区。
use crate::common;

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
            if !line.trim().is_empty() {
                out.push(serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid JSONL line {line:?}: {e}")));
            }
        }
    }
    out
}

fn call_code(c: &mut Client, cwd: &Path, code: &str) -> (String, bool) {
    c.call_text("run_code", json!({ "code": code, "cwd": cwd.to_string_lossy() }))
}

fn call_json(c: &mut Client, cwd: &Path, code: &str) -> Value {
    let (text, is_error) = call_code(c, cwd, code);
    assert!(!is_error, "expected success, got error: {text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

fn run_runtime_direct(root: &Path, tag: &str, args: &[&str], code: &str) -> (std::process::Output, PathBuf) {
    let meta_path = root.join(format!("meta-{tag}.json"));
    let ret_path = root.join(format!("ret-{tag}.txt"));
    let payload = json!({
        "kind": "code",
        "code": code,
        "metaPath": meta_path.to_string_lossy(),
        "returnPath": ret_path.to_string_lossy(),
        "nodeOptions": null,
    });
    let mut child = Command::new(common::node_exe())
        .args(args)
        .current_dir(root)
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
    let out = child.wait_with_output().unwrap();
    (out, ret_path)
}

/// 在含中文、空格、方括号、花括号、`#`、`%20` 的独立临时目录中验证各类标准动态 `import()`。
#[test]
fn dynamic_import_supports_special_cwd_and_standard_specifiers() {
    let root = temp_root("dyn-import-spec");
    let work = root.join("动态 导入 [a] {b} #1 %20");
    fs::create_dir_all(work.join("sub")).unwrap();
    fs::write(work.join("sub").join("leaf.mjs"), "export const leaf = 'leaf-ok';\n").unwrap();
    fs::write(work.join("rel.mjs"), "import { leaf } from './sub/leaf.mjs';\nexport const value = `rel:${leaf}`;\n")
        .unwrap();
    fs::write(work.join("data.json"), r#"{"k":"json-ok"}"#).unwrap();

    let pkg_dir = work.join("node_modules").join("only-esm-pkg");
    fs::create_dir_all(&pkg_dir).unwrap();
    fs::write(
        pkg_dir.join("package.json"),
        r#"{"name":"only-esm-pkg","type":"module","exports":{".":{"import":"./index.mjs"}}}"#,
    )
    .unwrap();
    fs::write(pkg_dir.join("index.mjs"), "export const pkg = 'esm-pkg-ok';\n").unwrap();

    let abs_file = work.join("rel.mjs");
    let code = format!(
        r#"const path = await import('node:path');
const {{ pathToFileURL }} = await import('node:url');
const rel = await import('./rel.mjs');
const pkg = await import('only-esm-pkg');
const viaUrl = await import(pathToFileURL({abs}).href);
const viaData = await import('data:text/javascript,export const x = 42;');
const jsonMod = await import('./data.json', {{ with: {{ type: 'json' }} }});
const recovered = await import('./does-not-exist.mjs').then(() => 'unexpected', (e) => e.code);
const [a, b] = await Promise.all([import('./rel.mjs'), import('only-esm-pkg')]);
return {{
  sep: path.sep,
  rel: rel.value,
  pkg: pkg.pkg,
  viaUrl: viaUrl.value,
  viaData: viaData.x,
  json: jsonMod.default.k,
  recovered,
  concurrent: [a.value, b.pkg],
}};"#,
        abs = path_js(&abs_file),
    );

    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let v = call_json(&mut c, &work, &code);
        assert_eq!(v["rel"], "rel:leaf-ok", "{h:?}: {v}");
        assert_eq!(v["pkg"], "esm-pkg-ok", "{h:?}: {v}");
        assert_eq!(v["viaUrl"], "rel:leaf-ok", "{h:?}: {v}");
        assert_eq!(v["viaData"], 42, "{h:?}: {v}");
        assert_eq!(v["json"], "json-ok", "{h:?}: {v}");
        assert_eq!(v["recovered"], "ERR_MODULE_NOT_FOUND", "{h:?}: {v}");
        assert_eq!(v["concurrent"], json!(["rel:leaf-ok", "esm-pkg-ok"]), "{h:?}: {v}");
        assert!(v["sep"].is_string(), "{h:?}: {v}");

        let (ret_text, ret_err) = call_code(&mut c, &work, "return import('./rel.mjs');");
        assert!(!ret_err, "{h:?}: return import failed: {ret_text}");
        let ret_json: Value = serde_json::from_str(&ret_text).unwrap_or_else(|e| panic!("{e}: {ret_text}"));
        assert_eq!(ret_json["value"], "rel:leaf-ok", "{h:?}: {ret_json}");
    }
}

/// 将运行时单文件复制到隔离目录并在旁放置干扰项，验证解析严格以请求 `cwd` 为准且跟随 `process.chdir()`。
#[test]
fn module_resolution_isolation_and_chdir() {
    let root = temp_root("dyn-import-iso");
    let rt_dir = root.join("isolated-runtime");
    fs::create_dir_all(rt_dir.join("node_modules").join("iso-esm-pkg")).unwrap();
    let copied_rt = rt_dir.join("agy-ptc-runtime.cjs");
    fs::copy(common::runtime_path(), &copied_rt).unwrap();
    fs::write(rt_dir.join("target.mjs"), "export const src = 'RUNTIME_DIR_DECOY';\n").unwrap();
    fs::write(
        rt_dir.join("node_modules").join("iso-esm-pkg").join("package.json"),
        r#"{"name":"iso-esm-pkg","type":"module","exports":{".":{"import":"./index.mjs"}}}"#,
    )
    .unwrap();
    fs::write(
        rt_dir.join("node_modules").join("iso-esm-pkg").join("index.mjs"),
        "export const pkg = 'RUNTIME_DIR_DECOY';\n",
    )
    .unwrap();

    let work = root.join("work");
    fs::create_dir_all(work.join("node_modules").join("iso-esm-pkg")).unwrap();
    fs::write(work.join("target.mjs"), "export const src = 'CWD_OK';\n").unwrap();
    fs::write(
        work.join("node_modules").join("iso-esm-pkg").join("package.json"),
        r#"{"name":"iso-esm-pkg","type":"module","exports":{".":{"import":"./index.mjs"}}}"#,
    )
    .unwrap();
    fs::write(work.join("node_modules").join("iso-esm-pkg").join("index.mjs"), "export const pkg = 'CWD_PKG_OK';\n")
        .unwrap();

    let empty = root.join("empty");
    fs::create_dir_all(&empty).unwrap();

    let other = root.join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("target.mjs"), "export const src = 'CHDIR_OK';\n").unwrap();

    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_RUNTIME", copied_rt.to_string_lossy()));

        // 目标存在时命中 cwd 而非运行时旁干扰项
        let v = call_json(
            &mut c,
            &work,
            "const m = await import('./target.mjs'); const p = await import('iso-esm-pkg'); return { src: m.src, pkg: p.pkg };",
        );
        assert_eq!(v, json!({ "src": "CWD_OK", "pkg": "CWD_PKG_OK" }), "{h:?}");

        // 目标缺失时报错而非回落运行时目录
        let (t_rel, e_rel) = call_code(&mut c, &empty, "await import('./target.mjs');");
        assert!(
            e_rel && t_rel.contains("Cannot find module") && !t_rel.contains("RUNTIME_DIR_DECOY"),
            "{h:?}: {t_rel}"
        );
        let (t_pkg, e_pkg) = call_code(&mut c, &empty, "await import('iso-esm-pkg');");
        assert!(
            e_pkg && t_pkg.contains("Cannot find package") && !t_pkg.contains("RUNTIME_DIR_DECOY"),
            "{h:?}: {t_pkg}"
        );

        // 用户主动 process.chdir() 后动态 import() 跟随新目录
        let chdir_code =
            format!("process.chdir({}); const m = await import('./target.mjs'); return m.src;", path_js(&other));
        let (t_chdir, e_chdir) = call_code(&mut c, &work, &chdir_code);
        assert!(!e_chdir && t_chdir == "CHDIR_OK", "{h:?}: ({e_chdir}) {t_chdir}");
    }
}

/// 警告隔离正反例：默认加载器实验警告在成功/并发/失败路径与原生 stderr 中均不出现，
/// 且用户态 process.emitWarning 全部边界行为与原生 Node 完全一致。
#[test]
fn warning_isolation_matches_native_node() {
    let root = temp_root("dyn-import-warn");
    fs::write(root.join("a.mjs"), "export const a = 1;\n").unwrap();
    fs::write(root.join("b.mjs"), "export const b = 2;\n").unwrap();

    const LOADER_WARN: &str = "vm.USE_MAIN_CONTEXT_DEFAULT_LOADER";
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);

        // 单次成功路径
        let (t1, e1) = call_code(&mut c, &root, "const m = await import('./a.mjs'); return String(m.a);");
        assert!(!e1 && t1 == "1" && !t1.contains(LOADER_WARN), "{h:?}: {t1}");

        // 并发成功路径
        let (t2, e2) = call_code(
            &mut c,
            &root,
            "const [x, y] = await Promise.all([import('./a.mjs'), import('./b.mjs')]); return `${x.a},${y.b}`;",
        );
        assert!(!e2 && t2 == "1,2" && !t2.contains(LOADER_WARN), "{h:?}: {t2}");

        // 先 import() 后抛用户错失败路径
        let (t3, e3) = call_code(&mut c, &root, "await import('./a.mjs');\nthrow new Error('after-import');");
        assert!(e3 && t3.contains("after-import") && !t3.contains(LOADER_WARN), "{h:?}: {t3}");
    }

    // 直接启动运行时单文件检查原始 stderr 字节流不含实验警告
    let rt = common::runtime_path().to_string_lossy().into_owned();
    let check_raw_stderr = |tag: &str, code: &str, expect_ok: bool| {
        let (out, _) = run_runtime_direct(&root, tag, &[&rt], code);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), expect_ok, "stdout={stdout}\nstderr={stderr}");
        assert!(!stdout.contains(LOADER_WARN), "stdout leaked loader warning: {stdout}");
        assert!(!stderr.contains(LOADER_WARN), "stderr leaked loader warning: {stderr}");
    };
    check_raw_stderr("ok", "const m = await import('./a.mjs'); return m.a;", true);
    check_raw_stderr("err", "await import('./a.mjs'); throw new Error('boom');", false);

    // 与原生 Node 对比用户态 process.emitWarning 全套正反例
    let probe_body = r#"
const FULL = 'vm.USE_MAIN_CONTEXT_DEFAULT_LOADER is an experimental feature and might change at any time';
const events = [];
const logs = [];
process.on('warning', (w) => {
  events.push({ name: w.name, message: w.message, code: w.code ?? null, detail: w.detail ?? null });
});
const capture = (label, fn) => {
  try {
    fn();
    logs.push({ label, threw: null });
  } catch (e) {
    logs.push({ label, threw: { name: e?.name ?? null, code: e?.code ?? null } });
  }
};
capture('prefix', () => process.emitWarning(FULL + ' (custom)', 'ExperimentalWarning'));
capture('full-exact', () => process.emitWarning(FULL, 'ExperimentalWarning'));
capture('full-5th-arg', () => process.emitWarning(FULL, 'ExperimentalWarning', undefined, undefined, 'extra'));
capture('obj-code', () => process.emitWarning(FULL, { type: 'ExperimentalWarning', code: 'MY_CODE' }));

const getterAccess = [];
const getterObj = {};
for (const k of ['type', 'code', 'ctor', 'detail']) {
  Object.defineProperty(getterObj, k, {
    enumerable: true,
    get() {
      getterAccess.push(k);
      if (k === 'type') return 'ExperimentalWarning';
      if (k === 'code') return 'GETTER_CODE';
      return undefined;
    },
  });
}
capture('getter-obj', () => process.emitWarning(FULL, getterObj));

const proxyAccess = [];
const proxyTarget = { type: 'ExperimentalWarning', code: 'PROXY_CODE' };
const proxyObj = new Proxy(proxyTarget, {
  get(t, p, r) {
    proxyAccess.push(`get:${String(p)}`);
    return Reflect.get(t, p, r);
  },
  has(t, p) {
    proxyAccess.push(`has:${String(p)}`);
    return Reflect.has(t, p);
  },
});
capture('proxy-obj', () => process.emitWarning(FULL, proxyObj));

const getterThrowAccess = [];
const getterThrowObj = {
  get type() { getterThrowAccess.push('type'); return 'ExperimentalWarning'; },
  get code() { getterThrowAccess.push('code'); throw Object.assign(new Error('getter-boom'), { code: 'G_BOOM' }); },
};
capture('getter-throw', () => process.emitWarning(FULL, getterThrowObj));

const errInst = Object.assign(new Error('my warn'), { name: 'CustomWarning' });
capture('error-instance', () => process.emitWarning(errInst));
capture('bad-3rd-arg', () => process.emitWarning('msg', 'Type', 123));
capture('bad-obj-code', () => process.emitWarning('msg', { code: 123 }));

await new Promise((r) => process.nextTick(r));
const result = { events, logs, getterAccess, proxyAccess, getterThrowAccess };
"#;

    let native_script = format!("(async () => {{\n{probe_body}\nconsole.log(JSON.stringify(result));\n}})();");
    let native_out = Command::new(common::node_exe())
        .args(["-e", &native_script])
        .env_remove("NODE_OPTIONS")
        .output()
        .expect("run native node");
    assert!(native_out.status.success(), "native stderr: {}", String::from_utf8_lossy(&native_out.stderr));
    let native_json: Value = serde_json::from_str(String::from_utf8_lossy(&native_out.stdout).trim()).unwrap();

    // 确认原生探针本身确实收到了全文警告与预期的 ERR_INVALID_ARG_TYPE
    let native_msgs: Vec<&str> =
        native_json["events"].as_array().unwrap().iter().map(|e| e["message"].as_str().unwrap()).collect();
    assert!(
        native_msgs
            .iter()
            .filter(
                |m| **m == "vm.USE_MAIN_CONTEXT_DEFAULT_LOADER is an experimental feature and might change at any time"
            )
            .count()
            >= 5,
        "native events unexpected: {native_json}"
    );
    let log_code = |v: &Value, label: &str| {
        v["logs"].as_array().unwrap().iter().find(|x| x["label"] == label).unwrap()["threw"]["code"].clone()
    };
    assert_eq!(log_code(&native_json, "bad-3rd-arg"), "ERR_INVALID_ARG_TYPE");
    assert_eq!(log_code(&native_json, "bad-obj-code"), "ERR_INVALID_ARG_TYPE");

    let run_probe = format!("await import('./a.mjs');\n{probe_body}\nreturn JSON.stringify(result);");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) = call_code(&mut c, &root, &run_probe);
        assert!(!is_error, "{h:?}: {text}");
        // 默认 warning listener 会把警告写到被合并进 stdout 的 stderr 上；JSON 返回值在最后一行
        let last_line = text.lines().last().unwrap_or("");
        let actual_json: Value =
            serde_json::from_str(last_line).unwrap_or_else(|e| panic!("{h:?}: not JSON ({e}): {text}"));
        assert_eq!(actual_json, native_json, "{h:?}: emitWarning diverged from native Node");
        // 用户自己发出的同全文警告没有被误吞，也确实到达了默认警告输出
        assert!(text.contains(LOADER_WARN), "{h:?}: user full-text warning was wrongly swallowed: {text}");
    }
}

/// 行号与异步归因边界：区分运行期归因保证与行号可恢复性边界，拦截单行伪路径与多行伪造调用帧。
#[test]
fn line_numbers_and_async_attribution_boundaries() {
    let root = temp_root("dyn-import-lines");
    fs::write(root.join("bad-syntax.mjs"), "export const broken = ;\n").unwrap();
    fs::write(root.join("bad.cjs"), "    at fake (<agy-ptc-program>:1:1)\n").unwrap();
    fs::write(root.join("sync-throw.mjs"), "throw new Error('sync-boom\\n    at fake (<agy-ptc-program>:1:7)');\n")
        .unwrap();
    fs::write(root.join("sync-throw-cache.mjs"), "throw new Error('cached-boom');\n").unwrap();
    fs::write(root.join("sync-throw-return.mjs"), "throw new Error('ret-boom');\n").unwrap();
    fs::write(root.join("tla-reject.mjs"), "await Promise.resolve();\nthrow new Error('after-tla');\n").unwrap();
    fs::write(root.join("tla-hang.mjs"), "await new Promise(() => {});\n").unwrap();
    for i in 0..35 {
        let p = root.join(format!("deep-{i}.mjs"));
        if i == 34 {
            fs::write(p, "throw new Error('deep-boom');\n").unwrap();
        } else {
            fs::write(p, format!("import './deep-{}.mjs';\n", i + 1)).unwrap();
        }
    }

    for &h in Handshake::matrix() {
        let stats_dir = root.join(format!("stats-{h:?}"));
        let mut c =
            Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_STATS_DIR", stats_dir.to_string_lossy()));

        let check_err = |c: &mut Client, code: &str, want_sub: &str, want_line: Option<u64>, allows_fake_at: bool| {
            let (text, is_error) = call_code(c, &root, code);
            assert!(is_error, "{h:?}: expected error for {code:?}, got {text}");
            assert!(text.contains(want_sub), "{h:?}: {code:?} → {text} (missing {want_sub:?})");
            assert!(
                !text.contains("node:internal/")
                    && !text.contains("    at <agy-ptc-program>:")
                    && !text.contains("    at async <agy-ptc-program>:"),
                "{h:?}: stack leaked: {text}"
            );
            if !allows_fake_at {
                assert!(!text.contains("    at "), "{h:?}: stack leaked: {text}");
            }
            if let Some(l) = want_line {
                assert!(text.contains(&format!("（第 {l} 行）")), "{h:?}: {code:?} → {text}");
            }
            text
        };

        // 0. 首次直接 await import 缺失模块（第 3 行）
        check_err(
            &mut c,
            "const a = 1;\nconst b = 2;\nawait import('./missing.mjs');",
            "Cannot find module",
            Some(3),
            false,
        );
        // 1. 直接 await import 语法错模块（第 3 行；归因 user_runtime_error，非 js_syntax_error）
        check_err(
            &mut c,
            "const a = 1;\nconst b = 2;\nawait import('./bad-syntax.mjs');",
            "SyntaxError:",
            Some(3),
            false,
        );
        // 2. 经 await 传播的顶层同步抛错模块（且消息含多行伪造帧）
        check_err(&mut c, "const a = 1;\nconst b = 2;\nawait import('./sync-throw.mjs');", "sync-boom", Some(3), true);
        // 3. 经 return await 传播的顶层同步抛错模块
        check_err(
            &mut c,
            "const a = 1;\nconst b = 2;\nreturn await import('./sync-throw.mjs');",
            "sync-boom",
            Some(3),
            true,
        );
        // 4. 单行缺失路径包含伪造 `<agy-ptc-program>:1`
        check_err(
            &mut c,
            "const a = 1;\nconst b = 2;\nawait import('./missing-<agy-ptc-program>:1.mjs');",
            "Cannot find module",
            Some(3),
            false,
        );
        // 5. 多行消息中伪造调用帧
        check_err(
            &mut c,
            "const a = 1;\nconst b = 2;\nthrow new Error('bad\\n    at fake (<agy-ptc-program>:1:7)');",
            "bad",
            Some(3),
            true,
        );
        // 6. 未闭合代码块编译期语法错行号修正不退化
        let unclosed =
            check_err(&mut c, "if (true) {\n  const x = 1;", "SyntaxError: Unexpected end of input", Some(2), false);
        assert_eq!(unclosed, "[error] SyntaxError: Unexpected end of input（第 2 行）", "{h:?}");
        // 7. return import() 顶层同步抛错（归因 user_runtime_error，允许省略行号）
        let ret_imp = check_err(
            &mut c,
            "const a = 1;\nconst b = 2;\nreturn import('./sync-throw-return.mjs');",
            "ret-boom",
            None,
            false,
        );
        assert!(!ret_imp.contains("（第 1 行）"), "{h:?}: fake line 1 in {ret_imp}");
        // 8. 捕获失败后重复导入同一错误模块（复用 ESM 缓存错误对象）
        let cache_code = "let e1, e2;\ntry { await import('./sync-throw-cache.mjs'); } catch (e) { e1 = e; }\ntry { await import('./sync-throw-cache.mjs'); } catch (e) { e2 = e; }\nif (e1 !== e2) throw new Error('CACHE_MISMATCH');\nthrow e2;";
        let cache_text = check_err(&mut c, cache_code, "cached-boom", None, false);
        assert!(!cache_text.contains("CACHE_MISMATCH") && !cache_text.contains("（第 1 行）"), "{h:?}: {cache_text}");
        // 9. 深层静态模块依赖（35 层）
        let deep_text =
            check_err(&mut c, "const a = 1;\nconst b = 2;\nawait import('./deep-0.mjs');", "deep-boom", None, false);
        assert!(!deep_text.contains("（第 1 行）") && !deep_text.contains("（第 2 行）"), "{h:?}: {deep_text}");
        // 10. 模块顶层 await 后拒绝
        let tla_text = check_err(
            &mut c,
            "const a = 1;\nconst b = 2;\nawait import('./tla-reject.mjs');",
            "after-tla",
            None,
            false,
        );
        assert!(!tla_text.contains("（第 1 行）") && !tla_text.contains("（第 2 行）"), "{h:?}: {tla_text}");
        // 11. 模块顶层永不完成 await（无活动句柄）→ program_unfinished
        check_err(&mut c, "await import('./tla-hang.mjs');", "program did not finish", None, false);
        // 12. 未等待动态导入拒绝 → unattributed_uncaught
        check_err(
            &mut c,
            "import('./missing-fire-and-forget.mjs');\nawait new Promise((r) => setTimeout(r, 100));",
            "Cannot find module",
            None,
            false,
        );
        // 13. require() 语法错含源码预览前缀与伪造 `<agy-ptc-program>:1:1` 帧，须正确剥离预览块并报真实调用行号
        let req_bad =
            check_err(&mut c, "const a = 1;\nconst b = 2;\nrequire('./bad.cjs');", "SyntaxError:", Some(3), false);
        assert!(!req_bad.contains("（第 1 行）"), "{h:?}: fake preview line 1 in {req_bad}");

        let (_, natural) = c.shutdown_graceful(Duration::from_secs(5));
        assert!(natural, "{h:?}: server should exit naturally");

        let recs = read_jsonl_records(&stats_dir);
        assert_eq!(recs.len(), 14, "{h:?}: expected 14 records, got {recs:#?}");

        for idx in [0, 1, 2, 3, 4, 5] {
            assert_eq!(recs[idx]["error_code"], "user_runtime_error", "{h:?} rec[{idx}]: {}", recs[idx]);
            assert_eq!(recs[idx]["error_line"], 3, "{h:?} rec[{idx}]: {}", recs[idx]);
        }
        assert_eq!(recs[6]["error_code"], "js_syntax_error", "{h:?} rec[6]: {}", recs[6]);
        assert_eq!(recs[6]["error_line"], 2, "{h:?} rec[6]: {}", recs[6]);
        for idx in [7, 8, 9, 10] {
            assert_eq!(recs[idx]["error_code"], "user_runtime_error", "{h:?} rec[{idx}]: {}", recs[idx]);
        }
        assert_eq!(recs[11]["error_code"], "program_unfinished", "{h:?} rec[11]: {}", recs[11]);
        assert_eq!(recs[12]["error_code"], "unattributed_uncaught", "{h:?} rec[12]: {}", recs[12]);
        assert_eq!(recs[12]["confidence"], "suspect", "{h:?} rec[12]: {}", recs[12]);
        assert_eq!(recs[13]["error_code"], "user_runtime_error", "{h:?} rec[13]: {}", recs[13]);
        assert_eq!(recs[13]["error_line"], 3, "{h:?} rec[13]: {}", recs[13]);
    }
}

/// 默认栈帧下限安全提升至 32，保留用户代码运行期覆写与更高外部值，且非数字/冻结属性安全降级不崩溃。
#[test]
fn stack_trace_limit_is_safe_and_user_writable() {
    let root = temp_root("dyn-import-limit");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let v = call_json(
            &mut c,
            &root,
            "const initial = Error.stackTraceLimit; Error.stackTraceLimit = 5; return { initial, after: Error.stackTraceLimit };",
        );
        assert_eq!(v, json!({ "initial": 32, "after": 5 }), "{h:?}");
    }

    // 监管进程会剥离 NODE_OPTIONS；直接向运行时传入 --stack-trace-limit=50 验证不被下调
    let run_runtime_with = |tag: &str, args: &[&str], code: &str| -> String {
        let (out, ret_path) = run_runtime_direct(&root, tag, args, code);
        assert!(out.status.success(), "{tag} stderr: {}", String::from_utf8_lossy(&out.stderr));
        fs::read_to_string(&ret_path).unwrap()
    };

    let rt = common::runtime_path().to_string_lossy().into_owned();
    assert_eq!(
        run_runtime_with("high", &["--stack-trace-limit=50", &rt], "return String(Error.stackTraceLimit);"),
        "50"
    );

    let non_num_shim = format!("Error.stackTraceLimit = '10'; require({});", path_js(&common::runtime_path()));
    assert_eq!(
        run_runtime_with(
            "nonnum",
            &["-e", &non_num_shim],
            "return typeof Error.stackTraceLimit + ':' + Error.stackTraceLimit;",
        ),
        "string:10"
    );

    let frozen_shim = format!(
        "Object.defineProperty(Error, 'stackTraceLimit', {{ value: 7, writable: false, configurable: false }}); require({});",
        path_js(&common::runtime_path())
    );
    assert_eq!(run_runtime_with("frozen", &["-e", &frozen_shim], "return String(Error.stackTraceLimit);"), "7");
}
