//! ticket 03：run() 直启命令与执行环境（主接缝黑盒）。
//!
//! 另含同名 .exe 与 .com 并存时启动解析到的文件的用例。
use crate::common;

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake};

#[test]
fn run_exe_returns_exit_code_and_output_without_throwing() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            const ok = await run(process.execPath, ["-e", "console.log('out'); console.error('err')"]);
            const bad = await run(process.execPath, ["-e", "process.exit(3)"]);
            return { ok, bad };
        "#;
        let v = common::run_json(&mut c, json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert_eq!(
            v["ok"],
            json!({ "code": 0, "stdout": "out\n", "stderr": "err\n", "timedOut": false, "truncated": false }),
            "{h:?}"
        );
        assert_eq!(v["bad"]["code"], 3, "{h:?}: {v}");
    }
}

/// 在临时目录里写一个转发参数的 `.cmd`（CRLF）：把收到的 argv 以 JSON 打印。
///
/// 脚本内容只用 ASCII：cmd.exe 按活动代码页（实测为 936）读批处理文件，以 UTF-8 写进脚本的中文路径会乱码
/// （本仓库路径就含中文，实测 `测试专用` 变成 `娴嬭瘯涓撶敤`）。`%~dp0` 展开的中文路径不受影响（已实测）。
fn argv_dump_cmd(tag: &str) -> std::path::PathBuf {
    let cmd = common::test_temp_dir(tag).join("dump args.cmd");
    let script = format!(
        "@\"{}\" -e \"console.log(JSON.stringify(process.argv.slice(1)))\" %*\r\n",
        common::node_exe().display()
    );
    std::fs::write(&cmd, script).unwrap();
    cmd
}

#[test]
fn run_cmd_script_passes_special_args_verbatim_and_rejects_line_breaks() {
    let cmd = argv_dump_cmd("cmd");
    let tricky = json!(["a b", "q\"x", "100%", "^caret", "&|<>", "!bang!", "", "tail\\", "中文 [x]"]);
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"
            const r = await run({cmd}, {tricky});
            let rejected = null;
            try {{ await run({cmd}, ["ok", "two\nlines"]); }} catch (e) {{ rejected = e.message; }}
            let rejectedCr = null;
            try {{ await run({cmd}, ["a\rb"]); }} catch (e) {{ rejectedCr = e.message; }}
            // 直启 .exe 时换行参数照常传递
            const exe = await run(process.execPath, ["-e", "console.log(JSON.stringify(process.argv[1]))", "x\ny"]);
            return {{ r, rejected, rejectedCr, exe: JSON.parse(exe.stdout) }};
            "#,
            cmd = common::path_js(&cmd),
        );
        let v = common::run_json(&mut c, json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert_eq!(v["r"]["code"], 0, "{h:?}: {v}");
        let argv: Value =
            serde_json::from_str(v["r"]["stdout"].as_str().unwrap()).unwrap_or_else(|e| panic!("{h:?} {e}: {v}"));
        assert_eq!(argv, tricky, "{h:?}");
        for k in ["rejected", "rejectedCr"] {
            let msg = v[k].as_str().unwrap_or_else(|| panic!("{h:?}: {k} not rejected: {v}"));
            assert!(msg.contains(".cmd/.bat"), "{h:?}: {msg}");
        }
        assert_eq!(v["exe"], "x\ny", "{h:?}");
    }
}

#[test]
fn run_rejects_empty_executable() {
    let cwd = common::repo_root();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"try { await run("", []); return "no error"; } catch (e) { return e.message; }"#;
        let (text, is_error) = c.call_text("run_code", json!({ "code": code, "cwd": cwd.to_string_lossy() }));
        assert!(!is_error, "{h:?}: {text}");
        assert!(text.contains("non-empty"), "{h:?}: {text}");
        // 未捕获时整个程序报错
        let (text, is_error) =
            c.call_text("run_code", json!({ "code": r#"await run("")"#, "cwd": cwd.to_string_lossy() }));
        assert!(is_error && text.starts_with("[error] ") && text.contains("non-empty"), "{h:?}: {text}");
    }
}

#[test]
fn missing_executable_rejects() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"try { await run("agy-ptc-no-such-program-xyz", ["a"]); return "no error"; } catch (e) { return e.message; }"#;
        let (text, is_error) =
            c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(!is_error, "{h:?}: {text}");
        assert!(text.contains("ENOENT"), "{h:?}: {text}");
    }
}

#[test]
fn stdin_is_eof_immediately() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            const t = Date.now();
            const r = await run(process.execPath, ["-e", "console.log(require('fs').readFileSync(0, 'utf8').length)"]);
            return { out: r.stdout.trim(), ms: Date.now() - t };
        "#;
        let v = common::run_json(&mut c, json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert_eq!(v["out"], "0", "{h:?}: {v}");
        assert!(v["ms"].as_u64().unwrap() < 5000, "{h:?}: {v}");
    }
}

#[test]
fn concurrent_runs_with_promise_all() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            const cmd = (tag, ms) => run(process.execPath, ["-e", `setTimeout(() => console.log("${tag}"), ${ms})`]);
            const t = Date.now();
            const [a, b] = await Promise.all([cmd("first", 800), cmd("second", 800)]);
            return { a: a.stdout, b: b.stdout, ms: Date.now() - t };
        "#;
        let v = common::run_json(&mut c, json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert_eq!((v["a"].as_str(), v["b"].as_str()), (Some("first\n"), Some("second\n")), "{h:?}: {v}");
        assert!(v["ms"].as_u64().unwrap() < 1500, "{h:?}: not concurrent: {v}");
    }
}

mod windows {
    //! 全局可见顶层窗口的快照（Windows Terminal 下新控制台窗口不属于被测进程树，所以对全局求差集）。
    use std::collections::HashSet;

    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible};
    use windows_sys::core::BOOL;

    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let v = unsafe { &mut *(lp as *mut Vec<(isize, u32)>) };
        if unsafe { IsWindowVisible(hwnd) } != 0 {
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            v.push((hwnd as isize, pid));
        }
        1
    }

    pub fn visible() -> HashSet<(isize, u32)> {
        let mut v: Vec<(isize, u32)> = vec![];
        unsafe { EnumWindows(Some(cb), &mut v as *mut _ as LPARAM) };
        v.into_iter().collect()
    }

    /// 进程映像文件名（小写）；拿不到时为空串。
    pub fn image_name(pid: u32) -> String {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return String::new();
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
            CloseHandle(h);
            if ok == 0 {
                return String::new();
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]).to_lowercase();
            full.rsplit('\\').next().unwrap_or("").to_string()
        }
    }
}

/// 执行期间不弹出控制台窗口：对全局可见顶层窗口求差集，只认控制台宿主和被启动的程序所属的窗口。
#[test]
fn commands_do_not_pop_up_windows() {
    const CONSOLE_OWNERS: [&str; 6] =
        ["conhost.exe", "openconsole.exe", "windowsterminal.exe", "cmd.exe", "node.exe", "ping.exe"];
    let cmd = common::test_temp_dir("win").join("ping.cmd");
    std::fs::write(&cmd, "@ping -n 3 127.0.0.1 >nul\r\n").unwrap();
    for &h in Handshake::matrix() {
        // 服务端不带控制台启动（DETACHED_PROCESS），模拟 GUI 宿主；否则子进程会共用测试进程的控制台，看不出差别
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let mut c =
            Client::connect_with(h, common::Spawn { creation_flags: DETACHED_PROCESS, ..common::Spawn::default() });
        let before = windows::visible();
        let code = format!(
            r#"
            const a = run({cmd}, []);
            const b = run("ping", ["-n", "3", "127.0.0.1"]);
            const d = run(process.execPath, ["-e", "setTimeout(() => {{}}, 2000)"]);
            // 子进程自己报告控制台窗口：句柄与可见性
            const ps = "Add-Type -Name W -Namespace N -MemberDefinition '[DllImport(\"kernel32.dll\")] public static extern System.IntPtr GetConsoleWindow(); [DllImport(\"user32.dll\")] public static extern bool IsWindowVisible(System.IntPtr h);'; $h = [N.W]::GetConsoleWindow(); \"$h $([N.W]::IsWindowVisible($h))\"";
            const e = run("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", ps]);
            const r = await Promise.all([a, b, d, e]);
            return [...r.map((x) => x.code), r[3].stdout.trim(), r[3].stderr];
            "#,
            cmd = common::path_js(&cmd)
        );
        let id = c.alloc_id();
        c.send_call(id, "run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        let mut popped = vec![];
        let resp = loop {
            for (hwnd, pid) in windows::visible().difference(&before) {
                let name = windows::image_name(*pid);
                if CONSOLE_OWNERS.contains(&name.as_str()) {
                    popped.push((*hwnd, *pid, name));
                }
            }
            if let Some(r) = c.wait(id, Duration::from_millis(50)) {
                break r;
            }
        };
        let (text, is_error) = common::text_of(&resp);
        assert_eq!((text.as_str(), is_error), (r#"[0,0,0,0,"0 False",""]"#, false), "{h:?}");
        assert!(popped.is_empty(), "{h:?}: windows popped up: {popped:?}");
    }
}

#[test]
fn cwd_is_literal_and_relative_paths_follow_it() {
    let dir = common::test_temp_dir("cwd").join("中文 [a] {b} 空格 dir");
    std::fs::create_dir_all(&dir).unwrap();
    let want = dir.to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let _ = std::fs::remove_file(dir.join("rel.txt"));
        let mut c = Client::connect(h);
        let code = r#"
            const fs = require("node:fs");
            fs.writeFileSync("rel.txt", "hello");
            const child = await run(process.execPath, ["-e", "console.log(process.cwd() + '|' + require('fs').readFileSync('rel.txt', 'utf8'))"]);
            return { cwd: process.cwd(), child: child.stdout.trim() };
        "#;
        let v = common::run_json(&mut c, json!({ "code": code, "cwd": want }));
        assert_eq!(v["cwd"], want.as_str(), "{h:?}");
        assert_eq!(v["child"], format!("{want}|hello"), "{h:?}");
        assert_eq!(std::fs::read_to_string(dir.join("rel.txt")).unwrap(), "hello", "{h:?}");
    }
}

#[test]
fn run_cwd_option_overrides_program_cwd() {
    let base = common::test_temp_dir("runcwd");
    let sub = base.join("子 目录 [1]");
    std::fs::create_dir_all(&sub).unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"const r = await run(process.execPath, ["-e", "console.log(process.cwd())"], {{ cwd: {sub} }});
            return r.stdout.trim();"#,
            sub = common::path_js(&sub)
        );
        let (text, is_error) = c.call_text("run_code", json!({ "code": code, "cwd": base.to_string_lossy() }));
        assert_eq!((text.as_str(), is_error), (sub.to_string_lossy().as_ref(), false), "{h:?}");
    }
}

#[test]
fn missing_cwd_is_an_error() {
    let missing = common::test_temp_dir("nocwd").join("does not exist [x]");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) = c.call_text("run_code", json!({ "code": "return 1", "cwd": missing.to_string_lossy() }));
        assert!(is_error, "{h:?}: {text}");
        assert!(
            text.starts_with("[error] ") && text.contains("cwd does not exist or is not a directory"),
            "{h:?}: {text}"
        );
        let (text, is_error) = c.call_text("run_code", json!({ "code": "return 1", "cwd": 5 }));
        assert_eq!((text.as_str(), is_error), ("[error] cwd must be a non-empty string", true), "{h:?}");
    }
}

#[test]
fn require_loads_builtins_and_modules_installed_under_cwd() {
    let dir = common::test_temp_dir("req").join("proj [中文]");
    let m = dir.join("node_modules").join("localmod");
    std::fs::create_dir_all(&m).unwrap();
    std::fs::write(m.join("index.js"), "module.exports = { hello: () => 'from localmod' };\n").unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"return [require("node:path").sep, require("os").EOL.length, require("localmod").hello()]"#;
        let v = common::run_json(&mut c, json!({ "code": code, "cwd": dir.to_string_lossy() }));
        assert_eq!(v, json!(["\\", 2, "from localmod"]), "{h:?}");
    }
}

#[test]
fn default_env_is_injected_and_overrides_win() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, common::Spawn::default().env("PAGER", "host-pager"));
        let code = r#"
            const keys = ["NO_COLOR", "PAGER", "GIT_PAGER", "GIT_TERMINAL_PROMPT"];
            const dump = `console.log(JSON.stringify(${JSON.stringify(keys)}.map((k) => process.env[k] ?? null)))`;
            const child = await run(process.execPath, ["-e", dump]);
            const over = await run(process.execPath, ["-e", dump], { env: { git_pager: "more", no_color: null } });
            return { program: keys.map((k) => process.env[k] ?? null), child: JSON.parse(child.stdout), over: JSON.parse(over.stdout) };
        "#;
        let v = common::run_json(
            &mut c,
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "env": { "pager": "less" } }),
        );
        assert_eq!(v["program"], json!(["1", "less", "cat", "0"]), "{h:?}");
        assert_eq!(v["child"], json!(["1", "less", "cat", "0"]), "{h:?}");
        assert_eq!(v["over"], json!([null, "less", "more", "0"]), "{h:?}");
    }
}

#[test]
fn path_overrides_merge_case_insensitively_into_one_key() {
    let base = common::test_temp_dir("pathmerge");
    let (d1, d2) = (base.join("one"), base.join("two"));
    for (d, name) in [(&d1, "agy-t03-one"), (&d2, "agy-t03-two")] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join(format!("{name}.cmd")), format!("@echo {name}\r\n")).unwrap();
    }
    let host_path = std::env::var("PATH").unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"
            const pathKeys = (env) => Object.keys(env).filter((k) => k.toUpperCase() === "PATH");
            const dump = "console.log(JSON.stringify(Object.keys(process.env).filter((k) => k.toUpperCase() === 'PATH')))";
            const one = await run("agy-t03-one", []);
            const keysChild = await run(process.execPath, ["-e", dump]);
            const env2 = {{ pAtH: {d2} + ";" + process.env.PATH }};
            const two = await run("agy-t03-two", [], {{ env: env2 }});
            const keysChild2 = await run(process.execPath, ["-e", dump], {{ env: env2 }});
            return {{ program: pathKeys(process.env), one: one.stdout.trim(), child: JSON.parse(keysChild.stdout),
                      two: two.stdout.trim(), child2: JSON.parse(keysChild2.stdout) }};
            "#,
            d2 = common::path_js(&d2)
        );
        let path = format!("{};{host_path}", d1.display());
        let v = common::run_json(
            &mut c,
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "env": { "path": path } }),
        );
        assert_eq!(v["program"], json!(["path"]), "{h:?}: {v}");
        assert_eq!(v["one"], "agy-t03-one", "{h:?}: {v}");
        assert_eq!(v["child"].as_array().map(Vec::len), Some(1), "{h:?}: {v}");
        assert_eq!(v["two"], "agy-t03-two", "{h:?}: {v}");
        assert_eq!(v["child2"].as_array().map(Vec::len), Some(1), "{h:?}: {v}");
    }
}

#[test]
fn null_deletes_a_variable() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, common::Spawn::default().env("AGY_T03_DEL", "x").env("AGY_T03_KEEP", "y"));
        let code = r#"
            const dump = "console.log(JSON.stringify([process.env.AGY_T03_DEL ?? null, process.env.AGY_T03_KEEP ?? null]))";
            const child = await run(process.execPath, ["-e", dump]);
            const child2 = await run(process.execPath, ["-e", dump], { env: { Agy_T03_Keep: null } });
            return { program: process.env.AGY_T03_DEL ?? null, child: JSON.parse(child.stdout), child2: JSON.parse(child2.stdout) };
        "#;
        let v = common::run_json(
            &mut c,
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "env": { "agy_t03_del": null } }),
        );
        assert_eq!(v, json!({ "program": null, "child": [null, "y"], "child2": [null, null] }), "{h:?}");
    }
}

#[test]
fn node_options_preload_is_kept_away_from_the_program_but_reaches_commands() {
    let dir = common::test_temp_dir("nodeopts");
    let preload = dir.join("preload.cjs");
    std::fs::write(&preload, "globalThis.__agyPreloaded = 1; process.stdout.write('PRELOAD\\n');\n").unwrap();
    // NODE_OPTIONS 里双引号内的反斜杠是转义符：用正斜杠、不加引号（测试路径不含空格）
    let opts = format!("--require {}", preload.to_string_lossy().replace('\\', "/"));
    assert!(!opts[10..].contains(' '));
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, common::Spawn::default().env("NODE_OPTIONS", opts.clone()));
        let code = r#"
            const child = await run(process.execPath, ["-e", "console.log(process.env.NODE_OPTIONS)"]);
            return { preloaded: typeof __agyPreloaded, env: process.env.NODE_OPTIONS ?? null, child: child.stdout };
        "#;
        let v = common::run_json(&mut c, json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert_eq!(v["preloaded"], "undefined", "{h:?}: {v}");
        assert_eq!(v["env"], Value::Null, "{h:?}: {v}");
        assert_eq!(v["child"], format!("PRELOAD\n{opts}\n"), "{h:?}: {v}");
    }
}

/// 运行时单文件自带 cross-spawn：exe 与产物拷到一个没有 node_modules 的目录，照样能经 cross-spawn 启动 .cmd。
#[test]
fn bundled_runtime_works_without_installed_npm_packages() {
    let dir = common::test_temp_dir("bundle-only");
    let exe = dir.join("agy-ptc.exe");
    std::fs::copy(common::exe_path(), &exe).unwrap();
    std::fs::copy(common::runtime_path(), dir.join("agy-ptc-runtime.cjs")).unwrap();
    let mut a = dir.clone();
    while let Some(p) = a.parent() {
        assert!(!p.join("node_modules").exists(), "an ancestor has node_modules: {}", p.display());
        a = p.to_path_buf();
    }
    let cmd = argv_dump_cmd("bundle-cmd");
    let code =
        format!(r#"const r = await run({cmd}, ["a b", "q\"x"]); return r.stdout.trim();"#, cmd = common::path_js(&cmd));
    for &h in Handshake::matrix() {
        let spawn = common::Spawn { exe: exe.clone(), default_runtime: false, ..common::Spawn::default() };
        let mut c = Client::connect_with(h, spawn);
        let (text, is_error) = c.call_text("run_code", json!({ "code": code, "cwd": dir.to_string_lossy() }));
        assert_eq!((text.as_str(), is_error), (r#"["a b","q\"x"]"#, false), "{h:?}");
    }
}

/// D3：PATH 同一目录下有同名 .exe 和 .com、PATHEXT 为 .EXE;.COM 时，启动的是解析到的 .exe。
#[test]
fn native_command_starts_the_resolved_file() {
    let dir = common::test_temp_dir("pathext");
    let sys32 = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32");
    std::fs::copy(sys32.join("cmd.exe"), dir.join("x.exe")).unwrap();
    std::fs::copy(common::fake_node(), dir.join("x.com")).unwrap(); // 什么都不输出
    let env = json!({ "PATH": format!("{};{}", dir.display(), sys32.display()), "PATHEXT": ".EXE;.COM" });
    let cwd = common::repo_root();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = "const r = await run('x', ['/d', '/c', 'echo exe']); return r.stdout.trim();";
        assert_eq!(
            c.call_text("run_code", json!({ "code": code, "cwd": cwd.to_string_lossy(), "env": env })),
            ("exe".to_string(), false),
            "{h:?}"
        );
        let (text, is_error) = c.call_text(
            "run",
            json!({ "argv": ["x", "/d", "/c", "echo exe"], "cwd": cwd.to_string_lossy(), "env": env }),
        );
        assert_eq!((text.trim(), is_error), ("exe", false), "{h:?}");
    }
}

#[test]
fn normalize_drive_letter_handles_windows_boundaries() {
    let cases = [
        (r"e:\tmp\foo", r"E:\tmp\foo"),
        ("e:/tmp/foo", "E:/tmp/foo"),
        (r"E:\tmp\foo", r"E:\tmp\foo"),
        (r"c:\工作区\中文 目录 😀\a.txt", r"C:\工作区\中文 目录 😀\a.txt"),
        ("c:/工作区/中文 目录 😀/a.txt", "C:/工作区/中文 目录 😀/a.txt"),
        (r"\\server\share\dir", r"\\server\share\dir"),
        (r"\\?\e:\tmp\foo", r"\\?\e:\tmp\foo"),
        (r"\\?\UNC\server\share", r"\\?\UNC\server\share"),
        ("e:", "e:"),
        ("rel/path", "rel/path"),
        ("", ""),
    ];
    for (input, expected) in cases {
        let got = common::normalize_drive_letter(PathBuf::from(input));
        assert_eq!(got.as_os_str(), expected, "input={input:?}");
    }
}
