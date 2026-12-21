//! `agy-ptc doctor`：本机环境自检（spec 实现决策 1.6、用户故事 50）。
//!
//! 每项一行 `<项目>: <状态> ...`，状态为 `ok` / `MISSING` / `FAIL` / `SKIPPED`（延迟一行缺 pwsh 时为 `partial`）。
//! - Node 和运行时单文件由 Rust 侧定位（`supervisor::node`）。
//! - PowerShell 7、Git Bash 的定位逻辑在运行时 helper 里：经监管模块的公开入口 `Supervisor::execute`
//!   执行一段探测程序，调用 `pwsh()`、`bash()` 本身来探测，不在 Rust 里另写一套定位。
//! - 延迟对比、Job Object 与孤儿管道防护的自测同样走真实执行路径。
//!
//! 退出码：Node、运行时、Job Object、孤儿管道防护都正常时为 0，否则为 1。PowerShell 7 和 Git Bash 是可选运行时
//! （缺少时只有对应 helper 报错，spec 3），缺少不影响退出码。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::output::{Execution, Outcome};
use crate::supervisor::{Request, Supervisor, Task, node};
use crate::{config, output};

/// 探测程序在 console 上输出结果行的前缀，后面跟一个 JSON 对象。
const TAG: &str = "@@agy-ptc-doctor ";
/// 自测程序故意以错误结束（不干净结束 → 终止整个 Job），用这条消息和真正的失败区分开。
const UNCLEAN_END: &str = "agy-ptc doctor: unclean end on purpose";
/// 延迟对比每侧的次数，取中位数。
const LATENCY_RUNS: usize = 3;
/// 孤儿管道防护的判定上限：静默 150 ms 即断开、最多再等 1 s（spec 1.2、1.4），留出余量。
const ORPHAN_LIMIT_MS: u64 = 1500;
/// Job 终止后等占管道进程消失的上限。
const JOB_KILL_WAIT: Duration = Duration::from_secs(2);

pub fn run() -> i32 {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("agy-ptc doctor: cannot start the async runtime: {e}");
            return 1;
        }
    };
    let lines = rt.block_on(check());
    println!("agy-ptc doctor {}", env!("CARGO_PKG_VERSION"));
    let mut ok = true;
    for l in &lines {
        println!("{}: {} {}", l.label, l.status, l.detail);
        ok &= !l.required || l.status == "ok";
    }
    if ok { 0 } else { 1 }
}

struct Line {
    label: &'static str,
    status: &'static str,
    detail: String,
    /// 不正常时退出码为 1。
    required: bool,
}

fn line(label: &'static str, status: &'static str, detail: impl Into<String>, required: bool) -> Line {
    Line { label, status, detail: detail.into(), required }
}

const DEPENDENT: [(&str, bool); 5] =
    [("PowerShell 7", false), ("Git Bash", false), ("Latency", false), ("Job Object", true), ("Orphan pipes", true)];

async fn check() -> Vec<Line> {
    let mut lines = Vec::new();
    let node = node::locate_node().await;
    let runtime = node::locate_runtime();
    let skip_reason = match (&node, &runtime) {
        (Err(e), _) => {
            lines.push(line("Node.js", "MISSING", e.message.clone(), true));
            Some("needs Node.js")
        }
        (Ok(_), Err(_)) => Some("needs the runtime file"),
        _ => None,
    };
    match &runtime {
        Ok(p) => lines.push(line("Runtime", "ok", p.display().to_string(), true)),
        Err(e) => lines.push(line("Runtime", "MISSING", e.message.clone(), true)),
    }
    if let Some(why) = skip_reason {
        if let Ok(p) = &node {
            lines.insert(0, line("Node.js", "ok", format!("{}{}", p.display(), source(config::NODE)), true));
        }
        lines.extend(DEPENDENT.iter().map(|&(label, required)| line(label, "SKIPPED", format!("({why})"), required)));
        return lines;
    }
    let node = node.unwrap_or_default();
    let sup = Supervisor::new();

    let probe = execute(&sup, &probe_program(), 30_000).await;
    match probe.as_ref().map(|(_, v)| v) {
        Ok(v) => {
            lines.insert(
                0,
                line(
                    "Node.js",
                    "ok",
                    format!("{} {}{}", str_of(&v["node"]["version"]), node.display(), source(config::NODE)),
                    true,
                ),
            );
            lines.push(runtime_line("PowerShell 7", &v["pwsh"], config::PWSH));
            lines.push(runtime_line("Git Bash", &v["bash"], config::BASH));
            lines.push(latency_line(&v["latency"]));
        }
        Err(msg) => {
            lines.insert(
                0,
                line("Node.js", "FAIL", format!("{}: the probe program failed: {msg}", node.display()), true),
            );
            for label in ["PowerShell 7", "Git Bash", "Latency"] {
                lines.push(line(label, "SKIPPED", "(the probe program failed)", false));
            }
        }
    }
    lines.extend(self_test(&sup).await);
    lines
}

/// ` (AGY_PTC_X)`：路径来自覆写变量时注明。
fn source(var: &str) -> String {
    if config::is_set(var) { format!(" (from {var})") } else { String::new() }
}

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or("?")
}

fn runtime_line(label: &'static str, v: &Value, var: &str) -> Line {
    if let Some(m) = v["missing"].as_str() {
        line(label, "MISSING", m, false)
    } else if let Some(e) = v["error"].as_str() {
        line(label, "FAIL", e, false)
    } else {
        line(label, "ok", format!("{} {}{}", str_of(&v["version"]), str_of(&v["path"]), source(var)), false)
    }
}

fn latency_line(v: &Value) -> Line {
    let ms = |x: &Value| x.as_f64().map(|m| m.round() as u64);
    let target = str_of(&v["target"]);
    let Some(argv) = ms(&v["argv"]) else {
        return line("Latency", "FAIL", format!("argv `{target}`: {}", str_of(&v["error"])), false);
    };
    let head = format!("argv `{target}` {argv} ms");
    match ms(&v["pwsh"]) {
        Some(p) => {
            let ratio = p as f64 / argv.max(1) as f64;
            line(
                "Latency",
                "ok",
                format!("{head}; via cold pwsh {p} ms ({ratio:.1}x, median of {LATENCY_RUNS})"),
                false,
            )
        }
        None => line(
            "Latency",
            "partial",
            format!("{head} (median of {LATENCY_RUNS}); via cold pwsh: unavailable ({})", str_of(&v["pwshError"])),
            false,
        ),
    }
}

/// 经监管模块执行一段程序，取 console 上第一行 `TAG` 后的 JSON。返回执行结果和这个 JSON。
/// `supervisor::Request` 的构造只在这里（并行的 ticket 改它的字段时只需改这一处）。
async fn execute(sup: &Supervisor, code: &str, timeout_ms: u64) -> Result<(Execution, Value), String> {
    let req = Request { task: Task::Code(code.to_string()), timeout_ms, cwd: None, env: vec![] };
    let exec = sup.execute(req).await;
    let text = output::render(&exec, &[], output::BUDGET_MAX).text;
    let found = text.lines().find_map(|l| l.strip_prefix(TAG)).and_then(|j| serde_json::from_str(j).ok());
    match (found, &exec.outcome) {
        (Some(v), _) => Ok((exec, v)),
        (None, Outcome::Failed(m)) => Err(first_line(m)),
        (None, _) => Err(format!("no result line in the output: {}", first_line(&text))),
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").to_string()
}

fn js(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// 探测 Node、PowerShell 7、Git Bash，并做延迟对比。正常结束。
fn probe_program() -> String {
    // bash()：Git for Windows 的 bin\bash.exe 是启动器，会设 EXEPATH 为自己所在目录，再启动 usr\bin\bash.exe；
    // 继承来的 EXEPATH 先删掉，没有启动器（覆写直接指向 usr\bin\bash.exe）时报告 bash 自己的路径；此时 PATH 上没有 /usr/bin，命令写绝对路径
    let bash_probe = r#"if [ -n "$EXEPATH" ]; then printf '%s\\bash.exe\n' "$EXEPATH"; else /usr/bin/cygpath -w "$(/usr/bin/readlink -f /proc/$$/exe)"; fi; echo "$BASH_VERSION""#;
    format!(
        r#"
const out = {{ node: {{ version: process.version, path: process.execPath }} }};
const lines = (s) => s.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
const why = (e) => String(e && e.message || e);
const kind = (e) => (/not found/.test(why(e)) ? {{ missing: why(e) }} : {{ error: why(e) }});
const bad = (r) => `exit ${{r.code}}: ${{lines(r.stderr + '\n' + r.stdout)[0] || '(no output)'}}`;
try {{
  const r = await pwsh('[Environment]::ProcessPath; $PSVersionTable.PSVersion.ToString()');
  const [path, version] = lines(r.stdout);
  out.pwsh = r.code === 0 && version ? {{ path, version }} : {{ error: bad(r) }};
}} catch (e) {{ out.pwsh = kind(e); }}
try {{
  const r = await bash({bash}, {{ env: {{ EXEPATH: null }} }});
  const [path, version] = lines(r.stdout);
  out.bash = r.code === 0 && version ? {{ path, version }} : {{ error: bad(r) }};
}} catch (e) {{ out.bash = kind(e); }}
// 延迟对比（spec 补充说明"本机实测数据"的口径）：在 Node 程序里 argv 直启 git，与经 pwsh 调用 git；
// 第一次 argv 调用兼作预热和可用性检查，git 不在 PATH 上时改测 node --version
const median = (xs) => xs.sort((a, b) => a - b)[xs.length >> 1];
const time = async (f) => {{
  const t = performance.now();
  const r = await f();
  if (r.code !== 0) throw new Error(bad(r));
  return performance.now() - t;
}};
let file = 'git', target = 'git --version', viaPwsh = 'git --version';
try {{ await run('git', ['--version']); }} catch {{
  file = process.execPath; target = 'node --version'; viaPwsh = `& '${{process.execPath.replace(/'/g, "''")}}' --version`;
}}
const lat = (out.latency = {{ target }});
try {{
  const xs = [];
  for (let i = 0; i < {n}; i++) xs.push(await time(() => run(file, ['--version'])));
  lat.argv = median(xs);
}} catch (e) {{ lat.error = why(e); }}
if (out.pwsh.path) {{
  try {{
    const xs = [];
    for (let i = 0; i < {n}; i++) xs.push(await time(() => pwsh(viaPwsh)));
    lat.pwsh = median(xs);
  }} catch (e) {{ lat.pwshError = why(e); }}
}} else lat.pwshError = 'PowerShell 7 not available';
console.log({tag} + JSON.stringify(out));
"#,
        bash = js(bash_probe),
        n = LATENCY_RUNS,
        tag = js(TAG),
    )
}

/// Job Object 与孤儿管道防护的自测。
///
/// 程序里派生两个 detached 的占管道进程（活 10 秒）：一个由 `run()` 启动的子进程派生、占着 `run()` 的管道，
/// 一个由程序直接派生、占着 Node 自己的 stdout。`run()` 和整个调用都应在 1.5 秒内返回（孤儿管道防护）；
/// 程序随后故意以错误结束，监管模块按不干净结束终止整个 Job，两个占管道进程都应随之消失（Job Object）。
async fn self_test(sup: &Supervisor) -> Vec<Line> {
    let dir = config::temp_root().join(format!("doctor-{}", std::process::id()));
    let holder = dir.join("holder.cjs");
    let prepared = std::fs::create_dir_all(&dir).and_then(|_| {
        std::fs::write(
            &holder,
            "require('fs').writeFileSync(process.argv[2], String(process.pid));\nsetTimeout(() => {}, 10000);\n",
        )
    });
    if let Err(e) = prepared {
        let msg = format!("cannot prepare {}: {e}", dir.display());
        return vec![line("Job Object", "FAIL", msg.clone(), true), line("Orphan pipes", "FAIL", msg, true)];
    }
    let code = format!(
        r#"
const fs = require('node:fs');
const holder = {holder}, runPid = {run_pid}, nodePid = {node_pid};
const alive = (pid) => {{ try {{ process.kill(pid, 0); return true; }} catch {{ return false; }} }};
const pidOf = (f) => {{ try {{ return Number(fs.readFileSync(f, 'utf8')) || null; }} catch {{ return null; }} }};
const hold = (pidFile) => `require("child_process").spawn(process.execPath, [${{JSON.stringify(holder)}}, ${{JSON.stringify(pidFile)}}], ` +
  `{{ stdio: ["ignore", "inherit", "inherit"], windowsHide: true, detached: true }}).unref(); ` +
  `for (const t = Date.now(); !require("fs").existsSync(${{JSON.stringify(pidFile)}}) && Date.now() - t < 5000; ) {{}}`;
const t = Date.now();
const r = await run(process.execPath, ['-e', hold(runPid)]);
const runMs = Date.now() - t;
(0, eval)(hold(nodePid));
const a = pidOf(runPid), b = pidOf(nodePid);
console.log({tag} + JSON.stringify({{ runMs, runCode: r.code, pids: [a, b], alive: [!!a && alive(a), !!b && alive(b)], end: Date.now() }}));
throw new Error({unclean});
"#,
        holder = js(&holder.to_string_lossy()),
        run_pid = js(&dir.join("run.pid").to_string_lossy()),
        node_pid = js(&dir.join("node.pid").to_string_lossy()),
        tag = js(TAG),
        unclean = js(UNCLEAN_END),
    );
    let res = execute(sup, &code, 10_000).await;
    let returned = now_ms();
    let lines = match res {
        Err(msg) => {
            let msg = format!("the self-test program failed: {msg}");
            vec![line("Job Object", "FAIL", msg.clone(), true), line("Orphan pipes", "FAIL", msg, true)]
        }
        Ok((exec, v)) => judge(&exec, &v, returned),
    };
    if lines.iter().all(|l| l.status == "ok") {
        let _ = std::fs::remove_dir_all(&dir);
    }
    lines
}

fn judge(exec: &Execution, v: &Value, returned: u64) -> Vec<Line> {
    let pids: Vec<u32> =
        v["pids"].as_array().into_iter().flatten().filter_map(|p| p.as_u64()).map(|p| p as u32).collect();
    let alive: Vec<bool> = v["alive"].as_array().into_iter().flatten().map(|a| a.as_bool() == Some(true)).collect();
    let held = pids.len() == 2 && alive == [true, true];
    let ended_unclean = matches!(&exec.outcome, Outcome::Failed(m) if m.contains(UNCLEAN_END));

    let job = if !held {
        line("Job Object", "FAIL", format!("the pipe-holding test processes did not start: {v}"), true)
    } else if !ended_unclean {
        line("Job Object", "FAIL", "the self-test program did not end the way it was written to", true)
    } else {
        let survivors: Vec<u32> = pids.iter().copied().filter(|&p| !exits_within(p, JOB_KILL_WAIT)).collect();
        if survivors.is_empty() {
            line("Job Object", "ok", "detached grandchildren were killed when the Job was terminated", true)
        } else {
            line(
                "Job Object",
                "FAIL",
                format!("processes {survivors:?} survived the Job termination (they exit by themselves within 10 s)"),
                true,
            )
        }
    };

    let run_ms = v["runMs"].as_u64().unwrap_or(u64::MAX);
    let drain_ms = returned.saturating_sub(v["end"].as_u64().unwrap_or(0));
    let orphan = if matches!(exec.outcome, Outcome::TimedOut(_)) {
        line("Orphan pipes", "FAIL", "the call did not return until the timeout: Node's stdout was never drained", true)
    } else if !held {
        line("Orphan pipes", "FAIL", "inconclusive: the pipe-holding test processes did not start", true)
    } else {
        let status = if run_ms < ORPHAN_LIMIT_MS && drain_ms < ORPHAN_LIMIT_MS { "ok" } else { "FAIL" };
        line(
            "Orphan pipes",
            status,
            format!(
                "with a grandchild holding the pipes, run() returned in {run_ms} ms and the call returned {drain_ms} ms \
                 after the program ended (limit {ORPHAN_LIMIT_MS} ms)"
            ),
            true,
        )
    };
    vec![job, orphan]
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// 进程是否在 `wait` 内退出（打不开视为已退出）。只观察，不终止。
fn exits_within(pid: u32, wait: Duration) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if h.is_null() {
        return true;
    }
    let r = unsafe { WaitForSingleObject(h, wait.as_millis() as u32) };
    unsafe { CloseHandle(h) };
    r == WAIT_OBJECT_0
}
