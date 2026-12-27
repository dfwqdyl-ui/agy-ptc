//! ticket 06：pwsh(script, opts) 以 PowerShell 7 整段执行脚本（主接缝黑盒）。
use crate::common;

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use common::{Client, Handshake, pwsh7};

/// 多行、含空行、函数定义和嵌套代码块、here-string 的脚本作为一个整体执行。
#[test]
fn multiline_script_runs_as_a_whole() {
    if pwsh7().is_none() {
        return;
    }
    let script = r#"
function Add-Two($x) {

    if ($x -gt 0) {
        foreach ($i in 1..2) {

            $x += 1
        }
    }
    return $x
}

$text = @"
line one

line three
"@
"sum=$(Add-Two 3)"
($text -split "`n").Count
$PSVersionTable.PSVersion.Major
"#;
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!("return await pwsh({});", common::js_str(script));
        let v = common::run_json(&mut c, &code);
        assert_eq!(v["code"], 0, "{h:?}: {v}");
        assert_eq!(v["stdout"], "sum=5\r\n3\r\n7\r\n", "{h:?}: {v}");
        assert_eq!(
            (&v["stderr"], &v["timedOut"], &v["truncated"]),
            (&json!(""), &json!(false), &json!(false)),
            "{h:?}"
        );
    }
}

/// 退出码沿用 pwsh -Command 语义：末句 cmdlet 报错、throw、末句外部程序失败为非零，exit N 原样返回。
#[test]
fn failures_are_not_swallowed_into_zero() {
    if pwsh7().is_none() {
        return;
    }
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            const cases = {
                cmdlet: "Get-Item C:\\agy-ptc-no-such-path-xyz",
                thrown: "'start'\n\n  throw 'boom'",
                external: "cmd /c exit 5",
                exitN: "exit 7",
                ok: "cmd /c exit 0",
            };
            const out = {};
            for (const [k, s] of Object.entries(cases)) {
                const r = await pwsh(s);
                out[k] = { code: r.code, stderr: r.stderr };
            }
            return out;
        "#;
        let v = common::run_json(&mut c, code);
        for k in ["cmdlet", "thrown", "external"] {
            assert_ne!(v[k]["code"], 0, "{h:?}: {k}: {v}");
        }
        assert_eq!(v["exitN"]["code"], 7, "{h:?}: {v}");
        assert_eq!(v["ok"]["code"], 0, "{h:?}: {v}");
        // stderr 是纯文本（不是 CLIXML），报错行号与用户脚本一致
        let thrown = v["thrown"]["stderr"].as_str().unwrap();
        assert!(!thrown.contains("CLIXML") && thrown.contains("boom"), "{h:?}: {thrown}");
        assert!(thrown.contains("   3 |"), "{h:?}: line number: {thrown}");
        assert!(v["cmdlet"]["stderr"].as_str().unwrap().contains("Get-Item"), "{h:?}: {v}");
    }
}

/// 中文在 pwsh 与原生程序之间往返不乱码：管道送给原生程序、原生程序输出回到 pwsh、参数、stderr。
fn chinese_round_trip_code() -> &'static str {
    r#"
        const node = process.execPath.replace(/'/g, "''");
        const script = [
            "$echo = 'let d=\"\";process.stdin.setEncoding(\"utf8\").on(\"data\",c=>d+=c).on(\"end\",()=>console.log(\"[\"+d.trim()+\"]\"+process.argv[1]))'",
            `$back = '中文管道' | & '${node}' -e $echo '参数中文'`,
            "\"回到pwsh:$back\"",
            "[Console]::Error.WriteLine('错误中文')",
        ].join("\n");
        const r = await pwsh(script);
        return { code: r.code, stdout: r.stdout, stderr: r.stderr };
    "#
}

#[test]
fn chinese_round_trips_between_pwsh_and_native_programs() {
    if pwsh7().is_none() {
        return;
    }
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let v = common::run_json(&mut c, chinese_round_trip_code());
        assert_eq!(
            v,
            json!({ "code": 0, "stdout": "回到pwsh:[中文管道]参数中文\r\n", "stderr": "错误中文\r\n" }),
            "{h:?}"
        );
    }
}

/// 找不到 PowerShell 7（用覆写指向不存在的文件模拟）：pwsh() 报明确错误，run() 照常；覆写的路径确实生效。
#[test]
fn pwsh_path_override_and_missing_pwsh() {
    let missing = common::test_temp_dir("nopwsh").join("no such dir").join("pwsh.exe");
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let ps51 = PathBuf::from(windir).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    assert!(ps51.is_file(), "{}", ps51.display());
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, common::Spawn::default().env("AGY_PTC_PWSH", missing.to_string_lossy()));
        let code = r#"
            let err = null;
            try { await pwsh("'hi'"); } catch (e) { err = e.message; }
            const r = await run(process.execPath, ["-e", "console.log('still works')"]);
            return { err, run: r.stdout };
        "#;
        let v = common::run_json(&mut c, code);
        let err = v["err"].as_str().unwrap_or_else(|| panic!("{h:?}: no error: {v}"));
        assert!(err.contains("PowerShell 7") && err.contains("AGY_PTC_PWSH"), "{h:?}: {err}");
        assert!(err.contains(&*missing.to_string_lossy()), "{h:?}: {err}");
        assert_eq!(v["run"], "still works\n", "{h:?}");

        // 覆写指向 Windows PowerShell 5.1：执行的确实是它
        let mut c = Client::connect_with(h, common::Spawn::default().env("AGY_PTC_PWSH", ps51.to_string_lossy()));
        let v = common::run_json(&mut c, r#"const r = await pwsh("$PSVersionTable.PSVersion.Major"); return r;"#);
        assert_eq!((&v["code"], &v["stdout"]), (&json!(0), &json!("5\r\n")), "{h:?}: {v}");
    }
}

/// `locatePwsh` 过滤 `PATH` 里的相对路径项：即使 `PATH` 首项为 `.` 且 `cwd\pwsh.exe` 存在，也不会误命中。
#[test]
fn locate_pwsh_ignores_relative_path_entries() {
    let dir = common::test_temp_dir("pwsh-rel-path");
    let fake_pf = dir.join("empty-pf");
    std::fs::create_dir_all(&fake_pf).unwrap();
    let cwd = dir.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    // 放置一个非有效的伪造 pwsh.exe：若误命中会触发 spawn 失败而非 pwsh_not_found
    std::fs::write(cwd.join("pwsh.exe"), b"not-a-valid-executable").unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r#"
            try { await pwsh("Write-Output 'WRONG'"); return "NO_ERROR"; }
            catch (e) { return e.message; }
        "#;
        let (text, is_error) = c.call_text(
            "run_code",
            json!({
                "code": code,
                "cwd": cwd.to_string_lossy(),
                "env": {
                    "PATH": ".",
                    "ProgramFiles": fake_pf.to_string_lossy(),
                    "ProgramW6432": fake_pf.to_string_lossy(),
                    "AGY_PTC_PWSH": null
                }
            }),
        );
        assert!(!is_error, "{h:?}: {text}");
        assert!(text.contains("PowerShell 7 (pwsh.exe) not found on PATH"), "{h:?}: unexpected result: {text}");
        assert!(!text.contains("cwd"), "{h:?}: should not reference cwd fake pwsh.exe: {text}");
    }
}

/// 编码后整条命令行不超过 32,766 个 UTF-16 字符：上限处的脚本真的能执行，多一个字符就报明确错误并建议改用 JavaScript。
#[test]
fn overlong_script_is_rejected_with_a_clear_error() {
    if pwsh7().is_none() {
        return;
    }
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = r##"
            const script = (n) => "#" + "中".repeat(n - 1);
            const accepted = async (n) => {
                try { await pwsh(script(n)); return true; }
                catch (e) { if (/too long/.test(e.message)) return false; throw e; }
            };
            let lo = 1, hi = 20000;
            while (lo < hi) { const mid = Math.ceil((lo + hi) / 2); if (await accepted(mid)) lo = mid; else hi = mid - 1; }
            const atLimit = await pwsh(script(lo));
            const ran = await pwsh("'ran' #" + "a".repeat(lo - 7));
            let err = null;
            try { await pwsh(script(lo + 1)); } catch (e) { err = e.message; }
            return { max: lo, atLimit: atLimit.code, ran: ran.stdout, err };
        "##;
        let v = common::run_json(&mut c, code);
        let max = v["max"].as_u64().unwrap();
        assert!((11_000..=12_500).contains(&max), "{h:?}: max script length {max}");
        assert_eq!(v["atLimit"], 0, "{h:?}: {v}");
        assert_eq!(v["ran"], "ran\r\n", "{h:?}: {v}");
        let err = v["err"].as_str().unwrap_or_else(|| panic!("{h:?}: not rejected: {v}"));
        assert!(err.contains("32766") && err.contains("JavaScript"), "{h:?}: {err}");
    }
}

mod windows {
    //! 全局可见顶层窗口快照（同 run_helper_env.rs：Windows Terminal 下新控制台窗口不属于被测进程树）。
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

/// 服务端没有控制台（DETACHED_PROCESS，模拟 GUI 宿主）时：pwsh() 不弹窗、脚本真的执行（不是假成功），中文照样不乱码。
#[test]
fn pwsh_without_console_host_runs_hidden_and_keeps_utf8() {
    if pwsh7().is_none() {
        return;
    }
    const CONSOLE_OWNERS: [&str; 6] =
        ["conhost.exe", "openconsole.exe", "windowsterminal.exe", "pwsh.exe", "node.exe", "ping.exe"];
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let marker = common::test_temp_dir("pwsh-win").join("ran.txt");
    for &h in Handshake::matrix() {
        let _ = std::fs::remove_file(&marker);
        let mut c =
            Client::connect_with(h, common::Spawn { creation_flags: DETACHED_PROCESS, ..common::Spawn::default() });
        let before = windows::visible();
        let code = format!(
            r#"
            const win = await pwsh([
                "Add-Type -Name W -Namespace N -MemberDefinition '[DllImport(\"kernel32.dll\")] public static extern System.IntPtr GetConsoleWindow(); [DllImport(\"user32.dll\")] public static extern bool IsWindowVisible(System.IntPtr h);'",
                "ping -n 2 127.0.0.1 | Out-Null",
                "Set-Content -LiteralPath {marker} -Value ran",
                "\"visible=$([N.W]::IsWindowVisible([N.W]::GetConsoleWindow()))\"",
            ].join("\n"));
            const zh = await (async () => {{ {zh} }})();
            return {{ win: [win.code, win.stdout, win.stderr], zh }};
            "#,
            marker = common::js_str(&format!("'{}'", marker.to_string_lossy().replace('\'', "''"))).trim_matches('"'),
            zh = chinese_round_trip_code(),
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
        assert!(!is_error, "{h:?}: {text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["win"], json!([0, "visible=False\r\n", ""]), "{h:?}");
        assert!(marker.is_file(), "{h:?}: script did not run");
        assert_eq!(
            v["zh"],
            json!({ "code": 0, "stdout": "回到pwsh:[中文管道]参数中文\r\n", "stderr": "错误中文\r\n" }),
            "{h:?}"
        );
        assert!(popped.is_empty(), "{h:?}: windows popped up: {popped:?}");
    }
}

/// opts 与 run() 共用：env 合并、cwd 生效；stdin 立即 EOF。
#[test]
fn pwsh_opts_env_cwd_and_stdin_eof() {
    if pwsh7().is_none() {
        return;
    }
    let dir = common::test_temp_dir("pwsh-opts").join("目录 [a] 空格");
    std::fs::create_dir_all(&dir).unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"const r = await pwsh("$env:AGY_T06_X; (Get-Location).ProviderPath; [Console]::In.ReadToEnd().Length; $env:NO_COLOR",
                {{ cwd: {dir}, env: {{ agy_t06_x: "值", no_color: null }} }});
            return r;"#,
            dir = common::path_js(&dir)
        );
        let v = common::run_json(&mut c, &code);
        let want = format!("值\r\n{}\r\n0\r\n", dir.to_string_lossy());
        assert_eq!((&v["code"], v["stdout"].as_str().unwrap()), (&json!(0), want.as_str()), "{h:?}: {v}");
    }
}

/// 编码前导在非 UTF-8 默认值的 PowerShell 上也起作用：Windows PowerShell 5.1 的 $OutputEncoding 默认是 ASCII，
/// 不受系统代码页影响（本机 ACP 是 65001，PowerShell 7 的默认值已是 UTF-8，测不出前导）。
#[test]
fn utf8_preamble_fixes_pipe_encoding_on_windows_powershell() {
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let ps51 = PathBuf::from(windir).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    for &h in Handshake::matrix() {
        let mut c = Client::connect_with(h, common::Spawn::default().env("AGY_PTC_PWSH", ps51.to_string_lossy()));
        let code = r#"
            const node = process.execPath.replace(/'/g, "''");
            const r = await pwsh(`'中文管道' | & '${node}' -e 'process.stdin.pipe(process.stdout)'`);
            return { code: r.code, stdout: r.stdout };
        "#;
        // 不断言 stderr：5.1 首次加载模块时即使有 -OutputFormat Text 也会把进度记录写成 CLIXML（实测）
        let v = common::run_json(&mut c, code);
        assert_eq!(v, json!({ "code": 0, "stdout": "中文管道\r\n" }), "{h:?}");
    }
}
