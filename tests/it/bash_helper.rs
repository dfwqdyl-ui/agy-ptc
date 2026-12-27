//! ticket 07：bash(script, opts) 路由到本机 Git Bash，以非登录模式执行（主接缝黑盒）。
//!
//! 定位相关的用例都用 run_code 的 `env` 把 PATH、`ProgramFiles*`、`LOCALAPPDATA` 和注册表开关钉死，
//! 不依赖启动 cargo 的 shell 环境；PATH 里始终保留 System32（那里的 bash.exe 是 WSL 入口）。
//!
//! 另含 bash() 不 source `BASH_ENV` 的用例。
use crate::common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake, Spawn, git_root};

fn system32() -> PathBuf {
    PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into())).join("System32")
}

/// 只留给定 PATH 的定位环境：常见安装路径指向空目录，按需关掉注册表步骤。
fn locate_env(fake: &Path, path: &[&Path], registry: bool) -> Value {
    let path = std::env::join_paths(path).unwrap().to_string_lossy().into_owned();
    let mut env = json!({
        "PATH": path,
        "ProgramFiles": fake.to_string_lossy(),
        "ProgramFiles(x86)": fake.to_string_lossy(),
        "ProgramW6432": fake.to_string_lossy(),
        "LOCALAPPDATA": fake.to_string_lossy(),
    });
    if !registry {
        env["AGY_PTC_TEST_NO_GIT_REGISTRY"] = json!("1");
    }
    env
}

/// 识别脚本：确认是 Git Bash（MSYS 运行时，不是 WSL）、安装根、非登录。
const PROBE: &str = r#"
    const r = await bash("uname -s\ncygpath -w /\nshopt -q login_shell && echo login || echo nologin");
    const [uname, root, login] = r.stdout.split("\n");
    return { code: r.code, uname, root, login, stderr: r.stderr };
"#;

fn assert_git_bash(v: &Value, root: &Path, ctx: &str) {
    assert_eq!((&v["code"], &v["stderr"]), (&json!(0), &json!("")), "{ctx}: {v}");
    let uname = v["uname"].as_str().unwrap();
    assert!(uname.starts_with("MINGW") || uname.starts_with("MSYS"), "{ctx}: not Git Bash: {v}");
    let got = v["root"].as_str().unwrap().trim_end_matches('\\').to_lowercase();
    assert_eq!(got, root.to_string_lossy().trim_end_matches('\\').to_lowercase(), "{ctx}: {v}");
    assert_eq!(v["login"], "nologin", "{ctx}: {v}");
}

/// PATH 上的 git.exe 在安装根下一级（cmd）或两级（ucrt64\bin、mingw64\bin）：都逐级向上找到安装根。
#[test]
fn locates_git_bash_from_git_on_path_at_any_depth() {
    let Some(root) = git_root() else { return };
    let fake = common::test_temp_dir("bash-fake");
    let dirs: Vec<PathBuf> = ["cmd", r"ucrt64\bin", r"mingw64\bin"]
        .iter()
        .map(|d| root.join(d))
        .filter(|d| d.join("git.exe").is_file())
        .collect();
    assert!(dirs.len() >= 2, "expected git.exe at two depths under {}", root.display());
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        for d in &dirs {
            // System32 排在 git 目录前面：那里的 bash.exe 不能被选中
            let env = locate_env(&fake, &[&system32(), d], false);
            let v = common::run_json(&mut c, (PROBE, env));
            assert_git_bash(&v, &root, &format!("{h:?} {}", d.display()));
        }
    }
    let _ = std::fs::remove_dir_all(&fake);
}

/// Git for Windows 在注册表里登记的安装根；没有登记时返回 None。
fn registry_root() -> Option<PathBuf> {
    let out = std::process::Command::new(system32().join("reg.exe"))
        .args(["query", r"HKLM\SOFTWARE\GitForWindows", "/v", "InstallPath"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let line = text.lines().find(|l| l.trim_start().starts_with("InstallPath"))?;
    Some(PathBuf::from(line.split("REG_SZ").nth(1)?.trim()))
}

/// PATH 上没有 git.exe 时：先找注册表登记的安装路径，再找常见安装路径（从 ProgramFiles 等推导）。
#[test]
fn falls_back_to_registry_then_common_install_paths() {
    let Some(root) = git_root() else { return };
    let fake = common::test_temp_dir("bash-fake");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        match registry_root() {
            Some(reg) => {
                let v = common::run_json(&mut c, (PROBE, locate_env(&fake, &[&system32()], true)));
                assert_git_bash(&v, &reg, &format!("{h:?} registry"));
            }
            None => skip_step(r"registry step (no HKLM\SOFTWARE\GitForWindows)"),
        }
        // 常见路径：%ProgramFiles%\Git
        if root.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Git")) {
            let mut env = locate_env(&fake, &[&system32()], false);
            // 64 位进程启动时 Windows 会用 ProgramW6432 改写 ProgramFiles（实测），两个一起设
            for k in ["ProgramFiles", "ProgramW6432"] {
                env[k] = json!(root.parent().unwrap().to_string_lossy());
            }
            let v = common::run_json(&mut c, (PROBE, env));
            assert_git_bash(&v, &root, &format!("{h:?} common path"));
        } else {
            skip_step("common install path step (Git root is not named Git)");
        }
    }
    let _ = std::fs::remove_dir_all(&fake);
}

/// 本机布局不满足某个定位步骤的前提时跳过这一步（设了 `AGY_PTC_TEST_REQUIRE_ALL` 时直接失败）。
fn skip_step(what: &str) {
    assert!(std::env::var_os("AGY_PTC_TEST_REQUIRE_ALL").is_none(), "required but unavailable: {what}");
    eprintln!("SKIPPED: {what}");
}

/// 找不到 Git Bash（PATH 只有 System32、注册表关掉、常见路径指向空目录）：bash() 报明确错误，
/// 不会退而调用 System32 下的 bash.exe（WSL 入口），run() 照常；AGY_PTC_BASH 覆写生效，指向 System32 时被拒绝。
#[test]
fn missing_git_bash_never_falls_back_to_wsl_and_override_wins() {
    let Some(root) = git_root() else { return };
    let fake = common::test_temp_dir("bash-fake");
    let wsl = system32().join("bash.exe");
    let missing = fake.join("no such dir").join("bash.exe");
    let code = r#"
        let err = null, out = null;
        try { out = (await bash("echo $OSTYPE")).stdout; } catch (e) { err = e.message; }
        const r = await run(process.execPath, ["-e", "console.log('still works')"]);
        return { err, out, run: r.stdout };
    "#;
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let none = locate_env(&fake, &[&system32()], false);
        let v = common::run_json(&mut c, (code, none.clone()));
        let err = v["err"].as_str().unwrap_or_else(|| panic!("{h:?}: no error (WSL or another bash ran?): {v}"));
        assert!(err.contains("Git for Windows") && err.contains("AGY_PTC_BASH"), "{h:?}: {err}");
        assert_eq!(v["run"], "still works\n", "{h:?}");

        let with = |p: &Path| {
            let mut env = none.clone();
            env["AGY_PTC_BASH"] = json!(p.to_string_lossy());
            env
        };
        // 覆写指向 System32\bash.exe：拒绝，不执行
        let v = common::run_json(&mut c, (code, with(&wsl)));
        let err = v["err"].as_str().unwrap_or_else(|| panic!("{h:?}: WSL entry accepted: {v}"));
        assert!(err.contains("AGY_PTC_BASH") && err.contains("system directory"), "{h:?}: {err}");
        // 覆写指向不存在的文件：报错并带上路径，不回退
        let v = common::run_json(&mut c, (code, with(&missing)));
        let err = v["err"].as_str().unwrap_or_else(|| panic!("{h:?}: no error: {v}"));
        assert!(err.contains(&*missing.to_string_lossy()), "{h:?}: {err}");
        // 覆写指向 Git 的另一个 bash.exe（usr\bin）：其余定位步骤都找不到时照样能用
        let v = common::run_json(&mut c, (code, with(&root.join(r"usr\bin\bash.exe"))));
        // MSYS 运行时报 cygwin 或 msys（随 Git 版本），WSL 会是 linux-gnu
        assert_eq!(v["err"], Value::Null, "{h:?}: {v}");
        assert!(["cygwin\n", "msys\n"].contains(&v["out"].as_str().unwrap_or("")), "{h:?}: {v}");
    }
    let _ = std::fs::remove_dir_all(&fake);
}

/// 非登录模式、不读 profile/rc；CRLF 换行的脚本照常运行。
#[test]
fn runs_without_profile_and_accepts_crlf() {
    if git_root().is_none() {
        return;
    }
    let home = common::test_temp_dir("bash-home");
    for f in [".bash_profile", ".bash_login", ".profile", ".bashrc"] {
        std::fs::write(home.join(f), format!("echo READ{f}\n")).unwrap();
    }
    // Git Bash 读脚本文件时本身会忽略 CRLF 里的 CR（实测，igncr 为 off），所以再混入单独的 CR（旧 Mac 换行），
    // 它只有在换行被统一成 LF 后才会断成两行
    let crlf =
        "x=1\r\nif [ \"$x\" = 1 ]; then\r\n  echo \"ok:$x\"\r\nfi\r\nprintf '%s|' a\\\r\nb\r\necho one\recho two\r\n";
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"
            const home = await bash("shopt -q login_shell && echo login || echo nologin", {{ env: {{ HOME: {home} }} }});
            const crlf = await bash({crlf});
            return {{ home: [home.code, home.stdout, home.stderr], crlf: [crlf.code, crlf.stdout, crlf.stderr] }};
            "#,
            home = common::path_js(&home),
            crlf = common::js_str(crlf),
        );
        let v = common::run_json(&mut c, (&code, json!({})));
        assert_eq!(v["home"], json!([0, "nologin\n", ""]), "{h:?}");
        assert_eq!(v["crlf"], json!([0, "ok:1\nab|one\ntwo\n", ""]), "{h:?}");
    }
    let _ = std::fs::remove_dir_all(&home);
}

/// 临时脚本写在 <临时根>\bash-scripts 下，运行时存在，结束后删除（含非零退出）；
/// opts 与 run() 共用：env 合并、cwd 生效；stdin 立即 EOF。
#[test]
fn temp_script_is_removed_and_opts_pass_through() {
    if git_root().is_none() {
        return;
    }
    // 临时根带空格和中文（真实的 %TEMP% 可能带空格）
    let temp_base = common::test_temp_dir("bash-temp");
    let temp = temp_base.join("临时 根");
    let cwd_base = common::test_temp_dir("bash-cwd");
    let cwd = cwd_base.join("目录 [a] 空格");
    std::fs::create_dir_all(&cwd).unwrap();
    let scripts = temp.join("bash-scripts");
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, Spawn::default().env("AGY_PTC_TEST_TEMP_DIR", temp.to_string_lossy()));
        let code = format!(
            r#"
            const fs = require("node:fs");
            const ok = await bash('test -f "$0" && echo "$0"\necho "$AGY_T07_X"\npwd -W\ncat | wc -c\necho "${{NO_COLOR-unset}}"\necho 脚本中文',
                {{ cwd: {cwd}, env: {{ AGY_T07_X: "值", no_color: null }} }});
            const failed = await bash('echo "$0"\nexit 3');
            const [okPath, ...rest] = ok.stdout.split("\n");
            const failedPath = failed.stdout.trim();
            return {{ ok: [ok.code, rest.join("\n"), ok.stderr], failed: failed.code, okPath, failedPath,
                      left: [fs.existsSync(okPath), fs.existsSync(failedPath)] }};
            "#,
            cwd = common::path_js(&cwd)
        );
        let v = common::run_json(&mut c, (&code, json!({})));
        let want = format!("值\n{}\n0\nunset\n脚本中文\n", cwd.to_string_lossy().replace('\\', "/"));
        assert_eq!(v["ok"], json!([0, want, ""]), "{h:?}");
        assert_eq!(v["failed"], 3, "{h:?}: {v}");
        for k in ["okPath", "failedPath"] {
            let p = PathBuf::from(v[k].as_str().unwrap());
            assert_eq!(p.parent(), Some(scripts.as_path()), "{h:?}: {k}: {v}");
            assert!(p.extension().is_some_and(|e| e == "sh"), "{h:?}: {k}: {v}");
        }
        assert_eq!(v["left"], json!([false, false]), "{h:?}: script files left behind");
        let left: Vec<_> = std::fs::read_dir(&scripts).unwrap().collect();
        assert!(left.is_empty(), "{h:?}: {left:?}");
    }
    let _ = std::fs::remove_dir_all(&temp_base);
    let _ = std::fs::remove_dir_all(&cwd_base);
}

mod windows {
    //! 全局可见顶层窗口快照（同 pwsh_helper.rs：Windows Terminal 下新控制台窗口不属于被测进程树）。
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

/// 服务端没有控制台（DETACHED_PROCESS，模拟 GUI 宿主）时：bash() 不弹窗，脚本真的执行（不是假成功）。
#[test]
fn bash_without_console_host_runs_hidden() {
    if git_root().is_none() {
        return;
    }
    const CONSOLE_OWNERS: [&str; 6] =
        ["conhost.exe", "openconsole.exe", "windowsterminal.exe", "bash.exe", "node.exe", "sleep.exe"];
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let dir = common::test_temp_dir("bash-win");
    let marker = dir.join("ran.txt");
    for &h in Handshake::matrix() {
        let _ = std::fs::remove_file(&marker);
        let mut c = Client::connect_with(h, Spawn { creation_flags: DETACHED_PROCESS, ..Spawn::default() });
        let before = windows::visible();
        let script = format!("sleep 1\necho ran > '{}'\necho done", marker.to_string_lossy());
        let code = format!("const r = await bash({}); return [r.code, r.stdout, r.stderr];", common::js_str(&script));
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
        assert!(!is_error, "{h:?}: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v, json!([0, "done\n", ""]), "{h:?}");
        assert!(marker.is_file(), "{h:?}: script did not run");
        assert!(popped.is_empty(), "{h:?}: windows popped up: {popped:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A6：bash() 启动时从子进程环境里移除 BASH_ENV，不 source 它指向的脚本。
#[test]
fn bash_does_not_source_bash_env() {
    if common::on_path("git.exe").is_none() {
        assert!(std::env::var_os("AGY_PTC_TEST_REQUIRE_ALL").is_none(), "Git for Windows is required but missing");
        eprintln!("SKIPPED: Git for Windows (git.exe) not found on PATH");
        return;
    }
    let dir = common::test_temp_dir("bashenv");
    let rc = dir.join("rc.sh");
    std::fs::write(&rc, "echo BASHENV-SOURCED\n").unwrap();
    let rc = rc.to_string_lossy().replace('\\', "/");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = "const r = await bash('echo hi'); return r.stdout + r.stderr;";
        for env in [json!({ "BASH_ENV": rc }), json!({})] {
            let opts = if env.as_object().unwrap().is_empty() {
                format!("{{ env: {{ BASH_ENV: {} }} }}", common::js_str(&rc))
            } else {
                "{}".into()
            };
            let code = code.replace("bash('echo hi')", &format!("bash('echo hi', {opts})"));
            let (text, is_error) = c.call_text(
                "run_code",
                json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "env": env }),
            );
            assert_eq!((text.as_str(), is_error), ("hi\n", false), "{h:?} {env}");
        }
    }
}

/// bash() 保留用户通过 opts.env 传入的 ENV 变量（仅在 POSIX sh 模式生效），同时仍屏蔽 BASH_ENV。
#[test]
fn bash_preserves_env_var_while_stripping_bash_env() {
    if common::on_path("git.exe").is_none() {
        assert!(std::env::var_os("AGY_PTC_TEST_REQUIRE_ALL").is_none(), "Git for Windows is required but missing");
        eprintln!("SKIPPED: Git for Windows (git.exe) not found on PATH");
        return;
    }
    let dir = common::test_temp_dir("bash-keep-env");
    let rc = dir.join("rc.sh");
    std::fs::write(&rc, "echo BASHENV-SOURCED\n").unwrap();
    let rc = rc.to_string_lossy().replace('\\', "/");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"const r = await bash('printf "%s|%s" "${{ENV-unset}}" "${{BASH_ENV-unset}}"', {{ env: {{ ENV: "kept-env", BASH_ENV: {} }} }}); return [r.code, r.stdout, r.stderr];"#,
            common::js_str(&rc)
        );
        let v = common::run_json(&mut c, &code);
        assert_eq!(v, json!([0, "kept-env|unset", ""]), "{h:?}: {v}");
    }
}
