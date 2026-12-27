//! 验收 P0：命令执行正确性——参数不丢、不被错误转义，失败不被静默吞掉（主接缝黑盒）。
//!
//! argv 往返：一组刁钻参数分别经 `run()` 直启 node.exe、`run()` 经 `.cmd` 的 `%*` 转发、`run` 工具的 argv、
//! `pwsh()`/`bash()` 脚本里的字面量，逐元素与原值比较。子 Node 用 `-e <脚本> --`，`--` 之后的参数不被 Node 当作选项。
//! `.cmd` 路径上 spec 已声明的局限（8,191 字符上限、`%VAR%` 二次展开）按"报错或已知局限表现"判定。
use crate::common;

use std::path::PathBuf;

use serde_json::{Value, json};

use common::{Client, Handshake, js_str, path_js, run_json};
use common::{git_bash, node_exe, pwsh7};

/// 刁钻参数集合（不含 CR/LF：`.cmd` 目标按 spec 拒绝它们，另有用例覆盖）。
fn tricky() -> Vec<String> {
    [
        "",
        " ",
        "a b",
        "  two  spaces  ",
        "\t tab",
        "q\"x",
        "\"",
        "\"\"",
        "\"quoted\"",
        "back\\slash",
        "tail\\",
        "tail\\\\",
        "\\\"",
        "a\\\"b",
        "a\\\\\"b",
        "\\\\server\\share\\",
        "%PATH%",
        "%",
        "%%",
        "%~dp0",
        "%1",
        "^",
        "^^",
        "&",
        "|",
        "<",
        ">",
        "(",
        ")",
        "!",
        "^ & | < > ( ) !",
        "a^b&c|d<e>f(g)h!i",
        "!PATH!",
        "\"&calc&\"",
        "中文",
        "中 文 [x]",
        "😀",
        "👨‍👩‍👧",
        "𠀀",
        "-x",
        "--flag=a b",
        "-",
        "--",
        "/c",
        "/?",
        "/d /s",
        "'single'",
        "$HOME",
        "`tick`",
        "*",
        "?",
        "a=b",
        ";",
        ",",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// 子 Node 打印收到的参数（JSON）；超过 200 个 UTF-16 单元的参数打印成 `#长度:FNV-1a`，免得返回体超预算。
/// 脚本里不含双引号和 `%`，可以原样写进 `.cmd` 的一对双引号里。
const DUMP_JS: &str = "const f=(a)=>{let h=0x811c9dc5;for(let i=0;i<a.length;i++){h^=a.charCodeAt(i);h=Math.imul(h,16777619)>>>0}return h};\
console.log(JSON.stringify(process.argv.slice(1).map((a)=>a.length>200?'#'+a.length+':'+f(a):a)))";

/// 与 `DUMP_JS` 相同的摘要（按 UTF-16 单元计算 FNV-1a）。
fn digest(s: &str) -> String {
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() <= 200 {
        return s.to_string();
    }
    let mut h: u32 = 0x811c9dc5;
    for u in &units {
        h ^= u32::from(*u);
        h = h.wrapping_mul(16777619);
    }
    format!("#{}:{h}", units.len())
}

/// 逐元素比较，报出第一个不一致的下标。
fn assert_same(got: &Value, want: &[String], ctx: &str) {
    let got: Vec<String> = serde_json::from_value(got.clone()).unwrap_or_else(|e| panic!("{ctx}: {e}: {got}"));
    let want: Vec<String> = want.iter().map(|s| digest(s)).collect();
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g, w, "{ctx}: argv[{i}] differs");
    }
    assert_eq!(got.len(), want.len(), "{ctx}: argc differs: {got:?}");
}

/// 把子 Node 打印的 JSON 解析出来。
fn dumped(stdout: &str, ctx: &str) -> Value {
    serde_json::from_str(stdout.trim_end()).unwrap_or_else(|e| panic!("{ctx}: not JSON ({e}): {stdout:?}"))
}

/// 转发 `%*` 给子 Node 的 `.cmd`（内容只用 ASCII，路径含中文和空格）。
fn dump_cmd() -> PathBuf {
    let cmd = common::test_temp_dir("accept-argv").join("dump args.cmd");
    std::fs::write(&cmd, format!("@\"{}\" -e \"{DUMP_JS}\" -- %*\r\n", node_exe().display())).unwrap();
    cmd
}

/// 接近 CreateProcess 命令行上限（32,767 个 UTF-16 单元）的长参数：含空格、中文和代理对，不含需要转义的引号和反斜杠。
fn long_arg(units: usize) -> String {
    let pattern = "ab cd 中文 😀 ";
    let mut s = String::new();
    while s.encode_utf16().count() + pattern.encode_utf16().count() <= units {
        s.push_str(pattern);
    }
    while s.encode_utf16().count() < units {
        s.push('x');
    }
    s
}

/// a. `run()` 直启 node.exe：刁钻参数和接近上限的长参数原样到达。
#[test]
fn run_exe_argv_round_trips() {
    let args = tricky();
    let long = long_arg(32_000);
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"const dump = (args) => run(process.execPath, ["-e", {js}, "--", ...args]);
            const a = await dump({args});
            const b = await dump(["before", {long}, "after"]);
            return {{ a, b }};"#,
            js = js_str(DUMP_JS),
            args = json!(args),
            long = js_str(&long),
        );
        let v = run_json(&mut c, &code);
        for k in ["a", "b"] {
            assert_eq!((v[k]["code"].clone(), v[k]["stderr"].clone()), (json!(0), json!("")), "{h:?} {k}: {v}");
        }
        assert_same(&dumped(v["a"]["stdout"].as_str().unwrap(), "a"), &args, &format!("{h:?} run() exe"));
        let want = ["before".to_string(), long.clone(), "after".to_string()];
        assert_same(&dumped(v["b"]["stdout"].as_str().unwrap(), "b"), &want, &format!("{h:?} run() exe long"));
    }
}

/// b. `run()` 经 `.cmd` 的 `%*` 转发：刁钻参数（含 `%PATH%`、`^ & | < > ( ) !`）原样到达；
/// 命令行超过 8,191 字符时按 spec 的已知局限表现：非零退出并在 stderr 说明，或直接抛错——绝不能带着错的参数"成功"。
#[test]
fn run_cmd_argv_round_trips_or_fails_loudly() {
    let cmd = dump_cmd();
    let args = tricky();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"const cmd = {cmd};
            const a = await run(cmd, {args});
            const tries = [];
            for (const n of [6000, 9000, 20000]) {{
                const arg = "y ".repeat(n / 2);
                try {{ const r = await run(cmd, ["s", arg]); tries.push({{ n, code: r.code, stdout: r.stdout, stderr: r.stderr }}); }}
                catch (e) {{ tries.push({{ n, threw: e.message }}); }}
            }}
            return {{ a, tries }};"#,
            cmd = path_js(&cmd),
            args = json!(args),
        );
        let v = run_json(&mut c, &code);
        assert_eq!(v["a"]["code"], 0, "{h:?}: {v}");
        assert_same(&dumped(v["a"]["stdout"].as_str().unwrap(), "a"), &args, &format!("{h:?} run() .cmd"));
        for t in v["tries"].as_array().unwrap() {
            let n = t["n"].as_u64().unwrap() as usize;
            let want = ["s".to_string(), "y ".repeat(n / 2)];
            let ctx = format!("{h:?} .cmd long {n}");
            if t["code"] == 0 {
                assert_same(&dumped(t["stdout"].as_str().unwrap(), &ctx), &want, &ctx);
            } else if let Some(msg) = t["threw"].as_str() {
                assert!(!msg.is_empty(), "{ctx}: {t}");
            } else {
                // 已知局限：cmd.exe 报"命令行太长"并以非零退出，stdout 为空
                assert!(t["code"].as_i64().is_some_and(|c| c != 0), "{ctx}: {t}");
                assert!(!t["stderr"].as_str().unwrap().is_empty(), "{ctx}: 非零退出却没有任何说明: {t}");
                assert_eq!(t["stdout"], "", "{ctx}: {t}");
            }
        }
        // 低于上限的长参数必须成功（局限只在超过 8,191 时出现）
        assert_eq!(v["tries"][0]["code"], 0, "{h:?}: {v}");
    }
}

/// `.cmd` 命令行 8191 字符精确边界：8191 字符放行成功，8192 字符被前置拦截并抛出含 `8191` 的错误。
#[test]
fn run_cmd_enforces_exact_8191_char_boundary() {
    let dir = common::test_temp_dir("cmd-8191");
    let cmd = dir.join("ok.cmd");
    std::fs::write(&cmd, "@echo ok\r\n").unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"
            const cmd = {cmd};
            let lo = 1, hi = 8200;
            while (lo < hi) {{
                const mid = Math.ceil((lo + hi) / 2);
                try {{ await run(cmd, ["x".repeat(mid)]); lo = mid; }}
                catch (e) {{ if (/8191/.test(e.message)) hi = mid - 1; else throw e; }}
            }}
            const atLimit = await run(cmd, ["x".repeat(lo)]);
            let overErr = null;
            try {{ await run(cmd, ["x".repeat(lo + 1)]); }} catch (e) {{ overErr = e.message; }}
            return {{ atLimitCode: atLimit.code, atLimitOut: atLimit.stdout.trim(), overErr }};
            "#,
            cmd = path_js(&cmd),
        );
        let v = run_json(&mut c, &code);
        assert_eq!((&v["atLimitCode"], &v["atLimitOut"]), (&json!(0), &json!("ok")), "{h:?}: {v}");
        let err = v["overErr"].as_str().unwrap_or_else(|| panic!("{h:?}: 8192 chars not rejected: {v}"));
        assert!(err.contains("8192 chars, over the 8191 limit"), "{h:?}: unexpected error: {err}");
    }
}

/// c. `run` 工具的 argv：刁钻参数和接近上限的长参数原样到达；超过上限时报启动错误。
#[test]
fn run_tool_argv_round_trips() {
    let args = tricky();
    let long = long_arg(32_000);
    let cmd = dump_cmd();
    let cwd = common::repo_root().to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let base = || vec!["node".to_string(), "-e".to_string(), DUMP_JS.to_string(), "--".to_string()];
        let argv: Vec<String> = base().into_iter().chain(args.iter().cloned()).collect();
        let (text, is_error) = c.call_text("run", json!({ "argv": argv, "cwd": cwd }));
        assert!(!is_error, "{h:?}: {text}");
        assert_same(&dumped(&text, "run tool"), &args, &format!("{h:?} run tool exe"));

        let argv: Vec<String> = base().into_iter().chain([long.clone()]).collect();
        let (text, is_error) = c.call_text("run", json!({ "argv": argv, "cwd": cwd }));
        assert!(!is_error, "{h:?}: {text}");
        assert_same(&dumped(&text, "run tool long"), std::slice::from_ref(&long), &format!("{h:?} run tool long"));

        // 经 .cmd
        let argv: Vec<String> = [cmd.to_string_lossy().into_owned()].into_iter().chain(args.iter().cloned()).collect();
        let (text, is_error) = c.call_text("run", json!({ "argv": argv, "cwd": cwd }));
        assert!(!is_error, "{h:?}: {text}");
        assert_same(&dumped(&text, "run tool .cmd"), &args, &format!("{h:?} run tool .cmd"));

        // 超过命令行上限：明确的启动错误
        let argv: Vec<String> = base().into_iter().chain(["z".repeat(40_000)]).collect();
        let (text, is_error) = c.call_text("run", json!({ "argv": argv, "cwd": cwd }));
        assert!(is_error && text.starts_with("[error] ") && text.contains("ENAMETOOLONG"), "{h:?}: {text}");
    }
}

/// PowerShell 单引号字面量。
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// d1. `pwsh()` 脚本里的特殊字符（脚本整段 UTF-16 编码传入）原样保留。
#[test]
fn pwsh_script_special_chars_round_trip() {
    if pwsh7().is_none() {
        return;
    }
    let mut args = tricky();
    args.extend(["@(1)", "$(whoami)", "#comment", "{ }", "a`nb"].map(String::from));
    let list = args.iter().map(|a| ps_quote(a)).collect::<Vec<_>>().join(", ");
    let script =
        format!("$a = @({list})\n\n# 空行与注释\n[Console]::Out.Write((ConvertTo-Json -InputObject $a -Compress))\n");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!("return await pwsh({})", js_str(&script));
        let v = run_json(&mut c, &code);
        assert_eq!((v["code"].clone(), v["stderr"].clone()), (json!(0), json!("")), "{h:?}: {v}");
        assert_same(&dumped(v["stdout"].as_str().unwrap(), "pwsh"), &args, &format!("{h:?} pwsh"));
    }
}

/// bash 单引号字面量。
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// d2. `bash()` 脚本里的特殊字符原样保留（每个参数以 NUL 分隔打印）。
#[test]
fn bash_script_special_chars_round_trip() {
    if git_bash().is_none() {
        return;
    }
    let mut args = tricky();
    args.extend(["$(whoami)", "${HOME}", "a\\nb", "!!", "~"].map(String::from));
    let list = args.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ");
    let script = format!("set -e\nprintf '%s\\0' {list}\n");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!("return await bash({})", js_str(&script));
        let v = run_json(&mut c, &code);
        assert_eq!((v["code"].clone(), v["stderr"].clone()), (json!(0), json!("")), "{h:?}: {v}");
        let out = v["stdout"].as_str().unwrap();
        let got: Vec<&str> = out.strip_suffix('\0').unwrap_or_else(|| panic!("{h:?}: {out:?}")).split('\0').collect();
        assert_same(&json!(got), &args, &format!("{h:?} bash"));
    }
}

/// `.cmd` 夹具：以第一个参数作退出码，先往 stderr 写一行。
fn exit_cmd() -> PathBuf {
    let cmd = common::test_temp_dir("accept-exit").join("exit code.cmd");
    std::fs::write(&cmd, "@echo cmd-err>&2\r\n@exit /b %~1\r\n").unwrap();
    cmd
}

/// 静默失败：非零退出码在每条路径上都如实传回（含 0xC0000005 这类超出 i32 的 Windows 退出码）。
#[test]
fn nonzero_exit_codes_are_propagated() {
    let cmd = exit_cmd();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"const node = (s) => run(process.execPath, ["-e", s]);
            const codes = async (rs) => (await Promise.all(rs)).map((r) => r.code);
            return {{
                exe: await codes([node("process.exit(3)"), node("process.exit(255)"), node("process.exitCode = 9"), node("throw new Error('x')")]),
                cmd: await codes([run({cmd}, ["7"]), run({cmd}, ["-1073741819"]), run({cmd}, ["0"])]),
            }};"#,
            cmd = path_js(&cmd)
        );
        let v = run_json(&mut c, &code);
        assert_eq!(v["exe"], json!([3, 255, 9, 1]), "{h:?}: {v}");
        assert_eq!(v["cmd"], json!([7, 3221225477u32, 0]), "{h:?}: {v}");

        // run 工具：[exit N]，isError 为假；stderr 不丢
        let cwd = common::repo_root().to_string_lossy().into_owned();
        let cmd_s = cmd.to_string_lossy().into_owned();
        assert_eq!(
            c.call_text("run", json!({ "argv": [cmd_s, "7"], "cwd": cwd })),
            ("cmd-err\r\n[exit 7]".into(), false),
            "{h:?}"
        );
        let (text, is_error) = c.call_text("run", json!({ "argv": [cmd_s, "-1073741819"], "cwd": cwd }));
        assert!(!is_error && text == "cmd-err\r\n[exit 3221225477]", "{h:?}: {text}");
        let (text, is_error) = c.call_text("run", json!({ "argv": ["node", "-e", "process.exit(-1)"], "cwd": cwd }));
        assert!(!is_error && text == "[exit 4294967295]", "{h:?}: {text}");
        // run_code 的 process.exit(非零)
        assert_eq!(
            c.call_text("run_code", json!({ "code": "process.exit(3)", "cwd": cwd })),
            ("[exit 3]".into(), false)
        );
    }
}

/// 静默失败：pwsh() 与 bash() 的非零退出码如实传回，不被吞成 0。
#[test]
fn pwsh_and_bash_nonzero_exit_codes_are_propagated() {
    let (pwsh, bash) = (pwsh7().is_some(), git_bash().is_some());
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        if pwsh {
            let v = run_json(
                &mut c,
                r#"return (await Promise.all([pwsh("exit 7"), pwsh("throw 'boom'"), pwsh("cmd /c exit 5; exit $LASTEXITCODE")])).map((r) => r.code)"#,
            );
            assert_eq!(v, json!([7, 1, 5]), "{h:?}");
        }
        if bash {
            let v = run_json(
                &mut c,
                r#"return (await Promise.all([bash("exit 9"), bash("false"), bash("set -e\nfalse\necho unreachable")])).map((r) => [r.code, r.stdout])"#,
            );
            assert_eq!(v, json!([[9, ""], [1, ""], [1, ""]]), "{h:?}");
        }
    }
}

/// 静默失败：只写 stderr 的输出不丢（run() 的 stderr 字段、run 工具的合并输出、pwsh()/bash() 的 stderr、
/// Node 崩溃时附在错误结果里的诊断）。
#[test]
fn stderr_only_output_is_kept() {
    let cmd = exit_cmd();
    let (pwsh, bash) = (pwsh7().is_some(), git_bash().is_some());
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"const strip = (r) => [r.code, r.stdout, r.stderr];
            return {{
                exe: strip(await run(process.execPath, ["-e", "process.stderr.write('只有 stderr 😀')"])),
                cmd: strip(await run({cmd}, ["0"])),
                pwsh: {pwsh} ? strip(await pwsh("[Console]::Error.Write('pe 中文')")) : null,
                bash: {bash} ? strip(await bash("echo 'be 中文' >&2")) : null,
            }};"#,
            cmd = path_js(&cmd),
        );
        let v = run_json(&mut c, &code);
        assert_eq!(v["exe"], json!([0, "", "只有 stderr 😀"]), "{h:?}: {v}");
        assert_eq!(v["cmd"], json!([0, "", "cmd-err\r\n"]), "{h:?}: {v}");
        if pwsh {
            assert_eq!(v["pwsh"], json!([0, "", "pe 中文"]), "{h:?}: {v}");
        }
        if bash {
            assert_eq!(v["bash"], json!([0, "", "be 中文\n"]), "{h:?}: {v}");
        }
        // run 工具：stderr 直通返回
        let cwd = common::repo_root().to_string_lossy().into_owned();
        let (text, is_error) =
            c.call_text("run", json!({ "argv": ["node", "-e", "process.stderr.write('E 中文')"], "cwd": cwd }));
        assert_eq!((text.as_str(), is_error), ("E 中文", false), "{h:?}");
        let (text, is_error) = c.call_text(
            "run",
            json!({ "argv": ["node", "-e", "process.stderr.write('E2'); process.exit(2)"], "cwd": cwd }),
        );
        assert_eq!((text.as_str(), is_error), ("E2\n[exit 2]", false), "{h:?}");
        // Node 崩溃（没写元数据）：程序写的 stderr 不丢（E3 起并入输出流，排在错误标记之前）
        let (text, is_error) = c.call_text(
            "run_code",
            json!({
                "code": r#"process.stderr.write("diag 中文"); process.kill(process.pid, "SIGKILL")"#,
                "cwd": cwd
            }),
        );
        assert!(is_error && text.starts_with("diag 中文\n[error] "), "{h:?}: {text}");
    }
}

/// 有争议：程序直接写 `process.stderr`、或 `stdio: "inherit"` 的子进程写 stderr，在成功结果里被静默丢弃。
/// spec 1.3 规定"stderr 只留给 Node 自身的致命诊断，非空时附在错误结果里"，所以这是 spec 与验收重点
/// （"只写 stderr 的输出不能丢"）的冲突，由主线程裁决。
#[test]
fn program_stderr_is_not_dropped_on_success() {
    let cwd = common::repo_root().to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, _) = c.call_text(
            "run_code",
            json!({ "code": r#"process.stderr.write("direct-stderr\n"); return "r""#, "cwd": cwd }),
        );
        assert!(text.contains("direct-stderr"), "{h:?}: {text}");
        let code = r#"await new Promise((r) => require("child_process")
                .spawn(process.execPath, ["-e", "console.error('kid-stderr')"], { stdio: "inherit", windowsHide: true })
                .on("exit", r));
            return "r""#;
        let (text, _) = c.call_text("run_code", json!({ "code": code, "cwd": cwd }));
        assert!(text.contains("kid-stderr"), "{h:?}: {text}");
    }
}

/// 静默失败：各种启动失败都报错，不"成功"返回空结果。
#[test]
fn launch_failures_are_reported() {
    let dir = common::test_temp_dir("accept-launch");
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"const tryRun = async (...a) => {{ try {{ const r = await run(...a); return "ran:" + r.code; }} catch (e) {{ return "threw:" + e.message; }} }};
            return [
                await tryRun(process.execPath, ["-e", "1", "x".repeat(40000)]),
                await tryRun(process.execPath, ["-e", "1"], {{ cwd: {missing} }}),
                await tryRun({dir}),
                await tryRun("agy-ptc-accept-no-such-command"),
            ];"#,
            missing = path_js(&dir.join("no such dir")),
            dir = path_js(&dir),
        );
        let v = run_json(&mut c, &code);
        for (i, r) in v.as_array().unwrap().iter().enumerate() {
            let r = r.as_str().unwrap();
            assert!(r.starts_with("threw:") && r.len() > "threw:".len(), "{h:?} case {i}: {r}");
        }
        // 没 await 的 run() 启动失败：未处理的拒绝转成错误结果
        let cwd = common::repo_root().to_string_lossy().into_owned();
        let (text, is_error) = c.call_text(
            "run_code",
            json!({
                "code": r#"run("agy-ptc-accept-no-such-command"); await new Promise((r) => setTimeout(r, 200)); return "unreachable""#,
                "cwd": cwd
            }),
        );
        assert!(
            is_error
                && text.starts_with("[error] ")
                && text.contains("cannot start agy-ptc-accept-no-such-command")
                && text.contains("ENOENT")
                && !text.contains("unreachable"),
            "{h:?}: {text}"
        );
        // run 工具：找不到命令、cwd 不存在、目标是目录都按错误返回
        let missing_cwd = dir.join("no such dir").to_string_lossy().into_owned();
        let dir_s = dir.to_string_lossy().into_owned();
        for (args, wants) in [
            (
                json!({ "argv": ["agy-ptc-accept-no-such-command"], "cwd": cwd }),
                vec!["cannot start agy-ptc-accept-no-such-command", "ENOENT"],
            ),
            (
                json!({ "argv": ["node", "-e", "1"], "cwd": missing_cwd }),
                vec!["cwd does not exist or is not a directory"],
            ),
            (json!({ "argv": [dir_s], "cwd": cwd }), vec!["cannot start", dir_s.as_str()]),
        ] {
            let (text, is_error) = c.call_text("run", args.clone());
            assert!(is_error && text.starts_with("[error] "), "{h:?} {args}: {text}");
            for w in wants {
                assert!(text.contains(w), "{h:?} {args}: missing {w:?} in {text}");
            }
        }
    }
}

/// 目标是不在 PATHEXT 里的普通文件（文档、`.txt`）时，应按启动失败报错，而不是交给 cmd.exe 按文件关联打开。
///
/// 现状：cross-spawn 第二次解析不带 PATHEXT，把任何存在的文件都当成可执行，扩展名不是 .exe/.com 就包成
/// `cmd.exe /c "<文件>"`；cmd 再按文件关联启动 GUI 程序（实测 `.txt` 弹出记事本、窗口留在桌面、不在 Job 里，
/// 调用挂起超过 60 秒）。用例把 `ComSpec` 指向 node.exe，所以即使走了 shell 也只会让 node 报错退出，不会弹窗。
#[test]
fn run_on_a_plain_document_is_a_launch_failure_not_a_shell_open() {
    let dir = common::test_temp_dir("accept-doc");
    let txt = dir.join("not a program.txt");
    std::fs::write(&txt, "x").unwrap();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let code = format!(
            r#"try {{ const r = await run({txt}, [], {{ timeoutMs: 5000 }}); return "ran:" + JSON.stringify(r); }}
            catch (e) {{ return "threw:" + e.message; }}"#,
            txt = path_js(&txt),
        );
        let cwd = common::repo_root().to_string_lossy().into_owned();
        let env = json!({ "ComSpec": node_exe().to_string_lossy() });
        let (text, is_error) =
            c.call_text("run_code", json!({ "code": code, "cwd": cwd, "env": env, "timeout_ms": 20000 }));
        assert!(!is_error && text.starts_with("threw:") && text.contains("not an executable program"), "{h:?}: {text}");
        let (text, is_error) =
            c.call_text("run", json!({ "argv": [txt.to_string_lossy()], "cwd": cwd, "env": env, "timeout_ms": 20000 }));
        assert!(
            is_error && text.starts_with("[error] ") && text.contains("not an executable program"),
            "{h:?}: {text}"
        );
    }
}

/// 静默失败：返回值和 console 输出都不被吞（各种组合与边界值）。
#[test]
fn return_value_and_console_are_not_swallowed() {
    let cases: &[(&str, &str, bool)] = &[
        (r#"console.log("c"); return "r""#, "c\nr", false),
        (r#"console.log("中文 😀"); return "返回 😀""#, "中文 😀\n返回 😀", false),
        ("return 0", "0", false),
        ("return false", "false", false),
        ("return null", "null", false),
        (r#"return "0""#, "0", false),
        (r#"return " ""#, " ", false),
        (r#"return "\n""#, "\n", false),
        ("return [0, '', null]", r#"[0,"",null]"#, false),
        // run() 之后的 console 输出与返回值
        (
            r#"const r = await run(process.execPath, ["-e", "console.log('kid')"]); console.log("after", r.stdout.trim()); return r.code"#,
            "after kid\n0",
            false,
        ),
        // 并发 run() 后按 await 顺序输出
        (
            r#"const [a, b] = await Promise.all([run(process.execPath, ["-e", "setTimeout(() => console.log('slow'), 300)"]), run(process.execPath, ["-e", "console.log('fast')"])]);
            console.log(a.stdout.trim()); console.log(b.stdout.trim()); return "end""#,
            "slow\nfast\nend",
            false,
        ),
        // 抛错前的 console 输出保留
        (r#"console.log("before"); throw new Error("boom")"#, "before\n[error] Error: boom（第 1 行）", true),
        // 稍后才发生的未处理拒绝：之前的输出保留
        (
            "console.log(\"kept\");\nsetTimeout(() => Promise.reject(new Error(\"late\")), 50);\nawait new Promise((r) => setTimeout(r, 300));\nreturn \"x\"",
            "kept\n[error] Error: late（第 2 行）",
            true,
        ),
        // 显式退出前的输出保留
        (r#"console.log("bye"); process.exit(2)"#, "bye\n[exit 2]", false),
        // console 方法都写到同一路、按调用顺序
        (
            r#"console.info("i"); console.debug("d"); console.warn("w"); console.error("e"); console.trace === undefined; return 1"#,
            "i\nd\nw\ne\n1",
            false,
        ),
    ];
    let cwd = common::repo_root().to_string_lossy().into_owned();
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        for (code, want, err) in cases {
            assert_eq!(
                c.call_text("run_code", json!({ "code": code, "cwd": cwd })),
                (want.to_string(), *err),
                "{h:?}: {code}"
            );
        }
    }
}
