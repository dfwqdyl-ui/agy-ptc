//! 历史命令回放的封闭层：把真实命令改写成确定性用例（`tests/replay/cases.jsonl`），在现场生成的夹具上做 A/B 差分。
//!
//! - A 侧（基准）：测试进程自己启动同一个程序，原始字节自己采集。
//!   - pwsh 腿：同一个 `pwsh.exe`、同一组启动参数、spec 规定的同一段编码前导，stdin 接空设备、同一组环境变量。
//!   - run 腿：直接以 argv 启动，stdout 与 stderr 接同一条管道（与 `run` 工具的合流方式一致）。
//! - B 侧：经主接缝（`agy-ptc mcp`）执行。
//!   - pwsh 腿：程序调用 `pwsh()`，把返回的 `code/stdout/stderr/timedOut/truncated` 写进夹具外的结果文件，
//!     再把 stdout 写到 `process.stdout`、stderr 写到 `process.stderr`。结果文件与 A 侧逐字段比较（采集保真）；
//!     返回体另按预算、截断标记和落盘文件校验（渲染保真，也覆盖 E3：程序写的 stderr 不能丢）。
//!   - run 腿：`run` 工具的返回体与 A 侧合流输出经同样的解码、清洗后比较，非零退出码对应 `[exit N]`。
//! - 基准侧必须满足用例的 `expect`；不满足说明夹具或用例坏了，判失败（"两侧一起失败"不算一致）。
//! - 默认只跑核心子集（`core: true`），全量在 `AGY_PTC_TEST_HEAVY` 下跑；性能判定只在 `AGY_PTC_TEST_PERF` 下做。
//! - 换被测构建：`AGY_PTC_TEST_REPLAY_EXE`、`AGY_PTC_TEST_REPLAY_RUNTIME`（变红证明用，见 tests/replay/README.md）。
//!
//! 设计与新增用例的方法见 tests/replay/README.md。
use crate::common;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::{Client, Handshake, Spawn};

const CASES: &str = include_str!("../replay/cases.jsonl");

/// spec 1.4 规定的 pwsh() 启动参数与编码前导（与 runtime/src/helper.cjs 各写一份：前导被改坏时 A/B 仍一致，
/// 所以另有 `pwsh_preamble_is_in_effect` 独立断言）。
const PWSH_FLAGS: [&str; 6] = ["-NoLogo", "-NoProfile", "-NonInteractive", "-OutputFormat", "Text", "-EncodedCommand"];
const PWSH_PREAMBLE: &str = "try { [Console]::InputEncoding = [Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch {}; ";
/// spec 1.4：helper 给命令的默认环境变量。
const DEFAULT_ENV: [(&str, &str); 4] =
    [("NO_COLOR", "1"), ("PAGER", "cat"), ("GIT_PAGER", "cat"), ("GIT_TERMINAL_PROMPT", "0")];
const DEFAULT_BUDGET: usize = 8800;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 每条用例的看门狗：A 侧进程与 B 侧调用各自的上限。
const CASE_WATCHDOG: Duration = Duration::from_secs(90);
const PROGRAM_TIMEOUT_MS: u64 = 60_000;
const PERF_WORKERS: usize = 4;

fn worker_count() -> usize {
    let perf = std::env::var("AGY_PTC_TEST_PERF").unwrap_or_default();
    if perf == "1" || perf == "record" {
        PERF_WORKERS
    } else {
        std::thread::available_parallelism().map_or(PERF_WORKERS, |n| n.get().clamp(PERF_WORKERS, 8))
    }
}
/// 夹具里所有文件和目录的修改时间（2024-01-02 03:04:05 UTC）。
const FIXED_MTIME_SECS: u64 = 1_704_164_645;

// ---------------------------------------------------------------- 用例

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leg {
    Pwsh,
    Run,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compare {
    Exact,
    UnorderedLines,
    ExitAndLines,
}

#[derive(Clone, Debug)]
struct Case {
    id: String,
    tags: Vec<String>,
    legs: Vec<Leg>,
    script: Option<String>,
    argv: Option<Vec<String>>,
    compare: Compare,
    expect: Value,
    preserved: Vec<String>,
    core: bool,
    /// 语料里找不到形状对应的命令、为覆盖某种机制而写的用例（id 以 s 开头，由内容哈希得出）。
    synthetic: bool,
    mutates: bool,
    needs: Vec<String>,
    budget: usize,
    env: BTreeMap<String, Option<String>>,
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map_or(vec![], |a| a.iter().map(|s| s.as_str().expect("string").to_string()).collect())
}

fn parse_cases() -> Vec<Case> {
    CASES
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(n, l)| {
            let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("cases.jsonl:{}: {e}", n + 1));
            let id = v["id"].as_str().unwrap_or_else(|| panic!("cases.jsonl:{}: id", n + 1)).to_string();
            let legs = match v["leg"].as_str() {
                Some("pwsh") => vec![Leg::Pwsh],
                Some("run") => vec![Leg::Run],
                Some("both") => vec![Leg::Pwsh, Leg::Run],
                other => panic!("{id}: leg {other:?}"),
            };
            let compare = match v["compare"].as_str() {
                Some("exact") => Compare::Exact,
                Some("unordered_lines") => Compare::UnorderedLines,
                Some("exit_and_lines") => Compare::ExitAndLines,
                other => panic!("{id}: compare {other:?}"),
            };
            let env = v["env"]
                .as_object()
                .map(|o| o.iter().map(|(k, v)| (k.clone(), v.as_str().map(String::from))).collect())
                .unwrap_or_default();
            Case {
                tags: strs(&v["tags"]),
                legs,
                script: v["script"].as_str().map(String::from),
                argv: v.get("argv").filter(|a| a.is_array()).map(strs),
                compare,
                expect: v["expect"].clone(),
                preserved: strs(&v["preserved"]),
                core: v["core"].as_bool().unwrap_or(false),
                synthetic: v["synthetic"].as_bool().unwrap_or(false),
                mutates: v["mutates"].as_bool().unwrap_or(false),
                needs: strs(&v["needs"]),
                budget: v["budget"].as_u64().map_or(DEFAULT_BUDGET, |b| b as usize),
                env,
                id,
            }
        })
        .collect()
}

// ---------------------------------------------------------------- 夹具

/// 夹具外、两侧共用的只读文件：全局 git 配置。
struct Shared {
    gitconfig: PathBuf,
    pwsh: Option<PathBuf>,
    tools: BTreeMap<&'static str, Option<String>>,
}

fn fixed_time() -> std::time::SystemTime {
    std::time::UNIX_EPOCH + Duration::from_secs(FIXED_MTIME_SECS)
}

/// 两侧共同的环境（DEFAULT_ENV 之外）：git 只读夹具外的那份配置，作者和日期固定。
fn base_env(shared: &Shared) -> Vec<(String, Option<String>)> {
    let mut v: Vec<(String, Option<String>)> = vec![
        ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
        ("GIT_CONFIG_GLOBAL".into(), Some(shared.gitconfig.to_string_lossy().into_owned())),
        ("GIT_AUTHOR_DATE".into(), Some("2024-03-04T05:06:07+00:00".into())),
        ("GIT_COMMITTER_DATE".into(), Some("2024-03-04T05:06:07+00:00".into())),
        ("LC_ALL".into(), Some("C".into())),
        ("RIPGREP_CONFIG_PATH".into(), None),
        ("GIT_DIR".into(), None),
        ("GIT_WORK_TREE".into(), None),
    ];
    if let Some(p) = &shared.pwsh {
        v.push(("AGY_PTC_PWSH".into(), Some(p.to_string_lossy().into_owned())));
    }
    v
}

fn git(dir: &Path, shared: &Shared, args: &[&str], date: &str) {
    // 本机没有 git 时只生成文件部分；需要 git 的用例按 needs 跳过
    if shared.tools.get("git").is_none_or(|v| v.is_none()) {
        return;
    }
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(dir).stdin(Stdio::null());
    for (k, v) in base_env(shared) {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    cmd.env("GIT_AUTHOR_DATE", date).env("GIT_COMMITTER_DATE", date);
    let o = cmd.output().expect("git");
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

fn write(root: &Path, rel: &str, bytes: impl AsRef<[u8]>) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

const WIDGET_JS: &str = r#"// Widget module for the sample fixture.
const WIDGET_LIMIT = 8;

function makeWidget(name, size) {
  // TODO: validate size against WIDGET_LIMIT
  return { name, size, kind: "widget" };
}

function renderWidget(w) {
  return `<div class="widget" data-size="${w.size}">${w.name}</div>`;
}

module.exports = { makeWidget, renderWidget, WIDGET_LIMIT };
"#;

const STRINGS_JS: &str = r#"export function padLeft(s, n) {
  return String(s).padStart(n, " ");
}

export function joinPath(a, b) {
  return a.replace(/\\+$/, "") + "\\" + b;
}

// FIXME: handle "quoted" and 'single' values
export const SEPARATOR = ";";
"#;

const GUIDE_MD: &str = "# 使用指南\n\n状态：草稿\n\n## 安装\n\n运行 `node tools/args.js` 查看参数。\n\n## 常见问题\n\n- 中文路径：支持\n- 特殊字符：\"引号\" 与 'single'\n\n## 修订记录\n\n1. 作为维护者，我希望记录变更，以便追溯\n2. 作为用户，我希望看到示例\n";

const PROGRESS_JS: &str = r#"// 进度输出：\r 覆盖行与 ANSI 颜色（模拟构建工具）
for (let i = 0; i <= 4; i++) process.stdout.write(`\x1b[36mprogress ${i * 25}%\x1b[0m\r`);
process.stdout.write("\n\x1b[32mdone\x1b[0m 构建完成\n");
process.stderr.write("\x1b[33mwarn\x1b[0m: 1 warning\n");
"#;

const ARGS_JS: &str = "process.stdout.write(JSON.stringify(process.argv.slice(2)) + \"\\n\");\n";

const EMIT_JS: &str = r#"// 用法：node tools/emit.js <退出码> <行数>：stdout 与 stderr 交替各写一行（同步写，顺序确定）
const fs = require("fs");
const code = Number(process.argv[2] || 0), n = Number(process.argv[3] || 3);
for (let i = 1; i <= n; i++) {
  fs.writeSync(1, `out ${i}\n`);
  fs.writeSync(2, `err ${i}\n`);
}
process.exitCode = code;
"#;

/// 生成夹具模板（只生成一次，各侧复制）。git 仓库的作者、日期、配置全部固定。
fn build_template(dir: &Path, shared: &Shared) {
    write(dir, ".gitignore", "*.tmp\nbig/\nout/\n");
    write(dir, "README.md", "# Sample Project\n\nA tiny fixture repository.\n\n## Usage\n\nSee docs.\n");
    write(dir, "src/widget.js", WIDGET_JS);
    write(dir, "src/util/strings.js", STRINGS_JS);
    git(dir, shared, &["init", "-q", "-b", "main"], "2024-01-01T00:00:00+00:00");
    git(dir, shared, &["add", "-A"], "2024-01-01T00:00:00+00:00");
    git(dir, shared, &["commit", "-q", "-m", "initial import"], "2024-01-01T10:00:00+00:00");
    write(dir, "docs/指南.md", GUIDE_MD);
    write(dir, "docs/notes.txt", "alpha\nbeta\ngamma\nalpha beta\n");
    write(dir, "data/table.csv", "name,size,kind\nsmall,1,widget\nlarge,9,gadget\n中号,5,widget\n");
    let (gbk, _, bad) = encoding_rs::GBK.encode("旧版编码的中文文件\n第二行：数据\n");
    assert!(!bad);
    write(dir, "data/gbk.txt", gbk);
    write(dir, "data/crlf-mixed.txt", "first line\r\nsecond line\nthird line\r\n");
    write(dir, "data/bom.txt", "\u{FEFF}带 BOM 的文件\nsecond\n");
    write(dir, "dir with space/[draft] plan.txt", "plan: ship the widget\nowner: fixture\n");
    write(dir, "中文目录/说明 文件.txt", "这是中文目录里的文件\nline two\n");
    write(dir, "tools/progress.js", PROGRESS_JS);
    write(dir, "tools/args.js", ARGS_JS);
    write(dir, "tools/emit.js", EMIT_JS);
    write(dir, "tools/echo.cmd", "@echo off\r\necho cmd-args %*\r\n");
    write(dir, "tools/fail.cmd", "@echo off\r\necho failing step 1>&2\r\nexit /b 3\r\n");
    git(dir, shared, &["add", "-A"], "2024-01-02T00:00:00+00:00");
    git(dir, shared, &["commit", "-q", "-m", "add docs, data and tools"], "2024-01-02T11:00:00+00:00");
    git(dir, shared, &["tag", "v0.1.0"], "2024-01-02T11:00:00+00:00");
    git(dir, shared, &["checkout", "-q", "-b", "feature/alpha"], "2024-01-03T00:00:00+00:00");
    write(dir, "src/widget.js", WIDGET_JS.replace("WIDGET_LIMIT = 8", "WIDGET_LIMIT = 16"));
    git(dir, shared, &["commit", "-q", "-am", "feature: raise widget limit"], "2024-01-03T12:00:00+00:00");
    git(dir, shared, &["checkout", "-q", "main"], "2024-01-04T00:00:00+00:00");
    write(dir, "README.md", "# Sample Project\n\nA tiny fixture repository.\n\n## Usage\n\nSee docs/指南.md.\n");
    git(dir, shared, &["commit", "-q", "-am", "docs: point README at the guide"], "2024-01-04T13:00:00+00:00");
    // 未提交的改动：git status / git diff 有内容
    write(dir, "src/widget.js", WIDGET_JS.replace("// TODO: validate", "// TODO(fixture): validate"));
    write(dir, "notes.tmp", "ignored scratch\n");
    // 大输出：> 64 KiB 与 > 1 MiB（被 .gitignore 忽略，不进仓库）
    let mut large = String::new();
    for i in 1..=1500 {
        large.push_str(&format!("entry {i:05} level={} msg=处理 item-{i} ok\n", ["INFO", "WARN", "INFO"][i % 3]));
    }
    write(dir, "big/large.log", &large);
    let mut huge = String::with_capacity(1_300_000);
    for i in 1..=32_000 {
        huge.push_str(&format!("row {i:06} value={:08x} 数据\n", (i as u64).wrapping_mul(2_654_435_761) as u32));
    }
    write(dir, "big/huge.log", &huge);
}

/// 递归复制（.git 也复制），然后把所有文件和目录的修改时间固定。
fn copy_fixture(from: &Path, to: &Path) {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let (s, d) = (e.path(), to.join(e.file_name()));
            if e.file_type().unwrap().is_dir() { copy(&s, &d) } else { std::fs::copy(&s, &d).map(drop).unwrap() }
        }
    }
    copy(from, to);
    fix_times(to);
}

fn fix_times(dir: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    fn walk(d: &Path) {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                walk(&p);
            }
            set_time(&p);
        }
    }
    fn set_time(p: &Path) {
        let f = std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(p)
            .unwrap_or_else(|e| panic!("open {}: {e}", p.display()));
        f.set_modified(fixed_time()).unwrap();
    }
    walk(dir);
    set_time(dir);
}

/// 一侧的夹具：`<base>/<tag>-a/fx` 或 `<base>/<tag>-b/fx`，两侧根路径等长（归一化后列对齐不变）。
fn side_root(base: &Path, tag: &str, side: char) -> PathBuf {
    base.join(format!("{tag}-{side}")).join("fx")
}

// ---------------------------------------------------------------- 比较工具

fn decode(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::GB18030.decode_without_bom_handling(raw).0.into_owned(),
    }
}

/// spec 1.5 的清洗（参考实现）：去掉 CSI、OSC，折叠单独的 `\r`，保留 `\r\n`。
fn clean(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out: Vec<char> = Vec::with_capacity(c.len());
    let (mut line_start, mut pending_cr, mut i) = (0, false, 0);
    while i < c.len() {
        match c[i] {
            '\x1b' if c.get(i + 1) == Some(&'[') => {
                i += 2;
                while i < c.len() {
                    let ch = c[i];
                    if ('\x20'..='\x3f').contains(&ch) {
                        i += 1;
                    } else {
                        if ('\x40'..='\x7e').contains(&ch) {
                            i += 1;
                        }
                        break;
                    }
                }
                continue;
            }
            '\x1b' if c.get(i + 1) == Some(&']') => {
                i += 2;
                while i < c.len() {
                    if c[i] == '\x07' {
                        i += 1;
                        break;
                    }
                    if c[i] == '\x1b' && c.get(i + 1) == Some(&'\\') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            '\x1b' if i + 1 == c.len() => break,
            '\r' if c.get(i + 1) == Some(&'\n') => {
                out.extend(['\r', '\n']);
                line_start = out.len();
                pending_cr = false;
                i += 2;
                continue;
            }
            '\r' => {
                pending_cr = true;
                i += 1;
                continue;
            }
            '\n' => {
                out.push('\n');
                line_start = out.len();
                pending_cr = false;
                i += 1;
                continue;
            }
            _ => {}
        }
        if pending_cr {
            out.truncate(line_start);
            pending_cr = false;
        }
        out.push(c[i]);
        i += 1;
    }
    out.into_iter().collect()
}

fn normalize(s: &str, root: &Path) -> String {
    // 只替换夹具根本身的写法：原样、正斜杠、反斜杠加倍（兼容 Windows 盘符大小写差异，如 e:\ 与 E:\）
    let raw = root.to_string_lossy();
    let mut roots = vec![raw.into_owned()];
    if let Some(first) = roots[0].as_bytes().first().copied()
        && roots[0].as_bytes().get(1) == Some(&b':')
        && first.is_ascii_alphabetic()
    {
        let toggled = if first.is_ascii_lowercase() { first.to_ascii_uppercase() } else { first.to_ascii_lowercase() };
        roots.push(format!("{}{}", toggled as char, &roots[0][1..]));
    }
    let mut out = s.to_string();
    for r in &roots {
        out = out
            .replace(&r.replace('\\', "\\\\"), "<ROOT>")
            .replace(r.as_str(), "<ROOT>")
            .replace(&r.replace('\\', "/"), "<ROOT>");
    }
    out
}

/// 按比较档位比较两段文本；一致返回 None，否则返回第一处差异的说明。
fn compare(mode: Compare, a: &str, b: &str) -> Option<String> {
    let lines = |s: &str| s.split_inclusive('\n').map(String::from).collect::<Vec<_>>();
    match mode {
        Compare::Exact => (a != b).then(|| first_diff(a, b)),
        Compare::UnorderedLines => {
            let (mut x, mut y) = (lines(a), lines(b));
            // 每行连同行尾一起比较（重复行保留，末行缺换行也算不同）
            x.sort();
            y.sort();
            (x != y).then(|| {
                format!("行集合不同：A {} 行 / B {} 行；{}", x.len(), y.len(), first_diff(&x.concat(), &y.concat()))
            })
        }
        Compare::ExitAndLines => {
            let (x, y) = (common::count_lines(a.as_bytes()), common::count_lines(b.as_bytes()));
            (x != y).then(|| format!("行数不同：A {x} / B {y}"))
        }
    }
}

fn first_diff(a: &str, b: &str) -> String {
    let (al, bl): (Vec<_>, Vec<_>) = (a.split('\n').collect(), b.split('\n').collect());
    let n = al.iter().zip(&bl).position(|(x, y)| x != y).unwrap_or(al.len().min(bl.len()));
    let clip = |s: Option<&&str>| s.map(|s| s.chars().take(160).collect::<String>());
    // 第一个不同字节前后各取一小段，方便看出是丢了一个字符还是多了一段
    let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
    let around = |s: &str| {
        let lo = (0..=at.saturating_sub(24)).rev().find(|&k| s.is_char_boundary(k)).unwrap_or(0);
        let hi = (at.saturating_add(24).min(s.len())..=s.len()).find(|&k| s.is_char_boundary(k)).unwrap_or(s.len());
        s.get(lo.min(s.len())..hi).unwrap_or("").to_string()
    };
    format!(
        "第 {} 行起不同（A {} 行 / B {} 行；A {} 字节 / B {} 字节；首个不同字节在 {at}，附近 A={:?} B={:?}）：A={:?} B={:?}",
        n + 1,
        al.len(),
        bl.len(),
        a.len(),
        b.len(),
        around(a),
        around(b),
        clip(al.get(n)),
        clip(bl.get(n))
    )
}

fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for k in 0..4 {
            s.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

// ---------------------------------------------------------------- A 侧

struct Native {
    /// None：启动失败（附错误）。
    code: Option<i32>,
    spawn_error: Option<String>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
    ms: f64,
}

fn apply_env(cmd: &mut Command, env: &[(String, Option<String>)]) {
    for (k, v) in env {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
}

fn case_env(shared: &Shared, case: &Case) -> Vec<(String, Option<String>)> {
    let mut env: Vec<(String, Option<String>)> =
        DEFAULT_ENV.iter().map(|(k, v)| (k.to_string(), Some(v.to_string()))).collect();
    env.extend(base_env(shared));
    env.extend(case.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env
}

/// 启动并采集；`merged` 时 stdout 与 stderr 接同一条管道（全部记进 stdout）。超过看门狗就强杀。
fn native(mut cmd: Command, merged: bool) -> Native {
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, CREATE_NO_WINDOW);
    cmd.stdin(Stdio::null());
    let t0 = Instant::now();
    let (tx, rx) = channel::<(usize, Vec<u8>)>();
    let mut readers: Vec<Box<dyn Read + Send>> = vec![];
    if merged {
        let (r, w) = std::io::pipe().unwrap();
        cmd.stdout(w.try_clone().unwrap()).stderr(w);
        readers.push(Box::new(r));
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let spawned = cmd.spawn();
    drop(cmd); // 关掉父进程手里的管道写端
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            return Native {
                code: None,
                spawn_error: Some(e.to_string()),
                stdout: vec![],
                stderr: vec![],
                timed_out: false,
                ms: 0.0,
            };
        }
    };
    if !merged {
        readers.push(Box::new(child.stdout.take().unwrap()));
        readers.push(Box::new(child.stderr.take().unwrap()));
    }
    let n = readers.len();
    for (i, mut r) in readers.into_iter().enumerate() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut b = vec![];
            let _ = r.read_to_end(&mut b);
            let _ = tx.send((i, b));
        });
    }
    let end = t0 + CASE_WATCHDOG;
    let mut timed_out = false;
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if Instant::now() >= end {
            timed_out = true;
            let _ = child.kill();
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut outs = vec![vec![]; n];
    for _ in 0..n {
        match rx.recv_timeout(if timed_out { Duration::from_secs(2) } else { CASE_WATCHDOG }) {
            Ok((i, b)) => outs[i] = b,
            Err(_) => {
                timed_out = true;
                break;
            }
        }
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let stderr = if merged { vec![] } else { std::mem::take(&mut outs[1]) };
    Native {
        code: status.and_then(|s| s.code()),
        spawn_error: None,
        stdout: std::mem::take(&mut outs[0]),
        stderr,
        timed_out,
        ms,
    }
}

fn native_pwsh(shared: &Shared, case: &Case, root: &Path) -> Native {
    let script = case.script.as_deref().unwrap();
    let utf16: Vec<u8> = format!("{PWSH_PREAMBLE}{script}").encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut cmd = Command::new(shared.pwsh.as_ref().unwrap());
    cmd.args(PWSH_FLAGS).arg(base64(&utf16)).current_dir(root);
    apply_env(&mut cmd, &case_env(shared, case));
    native(cmd, false)
}

fn native_run(shared: &Shared, case: &Case, root: &Path) -> Native {
    let argv = case.argv.as_ref().unwrap();
    // 带路径分隔符的相对程序路径按 cwd 解析（与 run 工具一致；std 在 Windows 上按父进程 cwd 解析）
    let prog = if argv[0].contains(['/', '\\']) { root.join(&argv[0]) } else { PathBuf::from(&argv[0]) };
    let mut cmd = Command::new(prog);
    cmd.args(&argv[1..]).current_dir(root);
    apply_env(&mut cmd, &case_env(shared, case));
    native(cmd, true)
}

// ---------------------------------------------------------------- 基准侧的 expect

/// 基准侧必须满足用例声明的条件；返回违反项。
fn check_expect(case: &Case, leg: Leg, code: Option<i32>, out: &str, err: &str, root: &Path) -> Vec<String> {
    let e = &case.expect;
    let mut bad = vec![];
    let key = |k: &str| match leg {
        Leg::Pwsh => e.get(format!("pwsh_{k}")).or_else(|| e.get(k)),
        Leg::Run => e.get(format!("run_{k}")).or_else(|| e.get(k)),
    };
    // run 腿是合流输出：stdout_contains / stderr_contains 都在合流文本里找
    let (out_s, err_s) = match leg {
        Leg::Pwsh => (out.to_string(), err.to_string()),
        Leg::Run => (out.to_string(), out.to_string()),
    };
    if let Some(x) = key("exit").and_then(Value::as_i64)
        && code.map(i64::from) != Some(x)
    {
        bad.push(format!("基准退出码 {code:?}，期望 {x}"));
    }
    for (k, hay) in [("stdout_contains", &out_s), ("stderr_contains", &err_s)] {
        for s in strs(key(k).unwrap_or(&Value::Null)) {
            if !hay.contains(&s) {
                bad.push(format!("基准 {k} 缺 {s:?}"));
            }
        }
    }
    for (k, hay) in [("stdout_not_contains", &out_s), ("stderr_not_contains", &err_s)] {
        for s in strs(key(k).unwrap_or(&Value::Null)) {
            if hay.contains(&s) {
                bad.push(format!("基准 {k}：不该含 {s:?}"));
            }
        }
    }
    if let Some(n) = key("stdout_lines").and_then(Value::as_u64) {
        let got = common::count_lines(out_s.as_bytes());
        if got != n {
            bad.push(format!("基准 stdout 行数 {got}，期望 {n}"));
        }
    }
    if let Some(n) = key("stdout_min_bytes").and_then(Value::as_u64)
        && (out_s.len() as u64) < n
    {
        bad.push(format!("基准 stdout {} 字节，期望至少 {n}", out_s.len()));
    }
    if key("stderr_empty").and_then(Value::as_bool) == Some(true) && !err_s.is_empty() && leg == Leg::Pwsh {
        bad.push(format!("基准 stderr 应为空：{err_s:?}"));
    }
    bad.extend(check_files(e, root));
    bad
}

/// 夹具状态断言：`files: { 相对路径: { exists, contains: [...], equals, bytes_hex } }`。
fn check_files(e: &Value, root: &Path) -> Vec<String> {
    let mut bad = vec![];
    for (rel, want) in e["files"].as_object().into_iter().flatten() {
        let p = root.join(rel);
        let got = std::fs::read(&p).ok();
        if want["exists"] == json!(false) {
            if got.is_some() {
                bad.push(format!("文件 {rel} 不该存在"));
            }
            continue;
        }
        let Some(got) = got else {
            bad.push(format!("文件 {rel} 不存在"));
            continue;
        };
        if let Some(h) = want["bytes_hex"].as_str() {
            let hex: String = got.iter().map(|b| format!("{b:02x}")).collect();
            if hex != h {
                bad.push(format!("文件 {rel} 字节不符：{hex}"));
            }
        }
        let text = decode(&got);
        if let Some(s) = want["equals"].as_str()
            && text != s
        {
            bad.push(format!("文件 {rel} 内容不符：{text:?}"));
        }
        for s in strs(&want["contains"]) {
            if !text.contains(&s) {
                bad.push(format!("文件 {rel} 缺 {s:?}"));
            }
        }
    }
    bad
}

/// 写文件类用例：两侧夹具（.git 之外）的文件集合与内容必须一致；有 .git 时 HEAD 也要一致。
fn tree_digest(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, d: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
            if rel == ".git" {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                walk(base, &p, out);
            } else {
                out.insert(rel, std::fs::read(&p).unwrap_or_default());
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(root, root, &mut m);
    if let Ok(h) = std::fs::read_to_string(root.join(".git/HEAD")) {
        m.insert(".git/HEAD".into(), h.into_bytes());
        let o = Command::new("git").args(["rev-parse", "HEAD"]).current_dir(root).output().unwrap();
        m.insert(".git/rev-parse HEAD".into(), o.stdout);
    }
    m
}

fn tree_diff(a: &Path, b: &Path) -> Option<String> {
    let (x, y) = (tree_digest(a), tree_digest(b));
    let ka: Vec<_> = x.keys().collect();
    let kb: Vec<_> = y.keys().collect();
    if ka != kb {
        return Some(format!("夹具文件集合不同：A {ka:?} / B {kb:?}"));
    }
    let root_a = a.to_string_lossy().into_owned().into_bytes();
    let root_b = b.to_string_lossy().into_owned().into_bytes();
    for (k, va) in &x {
        // 文件内容里如果写进了夹具根路径，按等长的另一侧路径替换后比较
        let vb = replace_bytes(&y[k], &root_b, &root_a);
        if *va != vb {
            return Some(format!("夹具文件 {k} 内容不同：A {} 字节 / B {} 字节", va.len(), vb.len()));
        }
    }
    None
}

fn replace_bytes(hay: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(hay.len());
    let mut i = 0;
    while i < hay.len() {
        if hay[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}

// ---------------------------------------------------------------- B 侧与逐用例流程

/// 被测构建：exe、运行时单文件，以及给服务端额外设的环境变量。
#[derive(Clone, Debug)]
struct Build {
    exe: PathBuf,
    rt: PathBuf,
    env: Vec<(String, String)>,
}

/// 默认是本次编译的 exe 和仓库里提交的运行时；变红证明时用环境变量换成别的构建。
fn build_under_test() -> Build {
    let exe = std::env::var_os("AGY_PTC_TEST_REPLAY_EXE").map_or_else(common::exe_path, PathBuf::from);
    let rt = std::env::var_os("AGY_PTC_TEST_REPLAY_RUNTIME").map_or_else(common::runtime_path, PathBuf::from);
    Build { exe, rt, env: vec![] }
}

fn sha256(p: &Path) -> String {
    let o = Command::new("certutil").arg("-hashfile").arg(p).arg("SHA256").output();
    o.ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().nth(1).map(|l| l.trim().replace(' ', "")))
        .unwrap_or_else(|| "?".into())
}

fn connect(h: Handshake, b: &Build) -> Client {
    let mut s = Spawn { exe: b.exe.clone(), default_runtime: false, ..Spawn::default() }
        .env("AGY_PTC_RUNTIME", b.rt.to_string_lossy());
    for (k, v) in &b.env {
        s = s.env(k, v.as_str());
    }
    Client::connect_with(h, s)
}

struct Worker {
    h: Handshake,
    build: Build,
    client: Client,
    shared: std::sync::Arc<Shared>,
    template: PathBuf,
    base: PathBuf,
    tag: String,
    /// 只读用例共用的两侧夹具（写文件类用例每条现复制一份）。
    ro: (PathBuf, PathBuf),
    seq: usize,
}

#[derive(Default)]
struct Outcome {
    failures: Vec<String>,
    metrics: Vec<Value>,
    passed: usize,
}

impl Worker {
    fn new(i: usize, build: Build, shared: std::sync::Arc<Shared>, template: PathBuf, base: PathBuf) -> Worker {
        let h = Handshake::ALL[i % 2];
        let tag = format!("w{i}");
        let ro = (side_root(&base, &format!("{tag}ro"), 'a'), side_root(&base, &format!("{tag}ro"), 'b'));
        copy_fixture(&template, &ro.0);
        copy_fixture(&template, &ro.1);
        Worker { h, client: connect(h, &build), build, shared, template, base, tag, ro, seq: 0 }
    }

    /// 发一次调用；超过看门狗时记下并换一个新连接（旧连接上还挂着没完成的调用）。
    fn call(&mut self, tool: &str, args: Value) -> Result<(String, bool, f64), String> {
        let id = self.client.alloc_id();
        let t0 = Instant::now();
        self.client.send_call(id, tool, args);
        match self.client.wait(id, CASE_WATCHDOG) {
            Some(r) => {
                let (t, e) = common::text_of(&r);
                Ok((t, e, t0.elapsed().as_secs_f64() * 1000.0))
            }
            None => {
                self.client = connect(self.h, &self.build);
                Err(format!("看门狗：{CASE_WATCHDOG:?} 内没有响应"))
            }
        }
    }

    fn roots(&mut self, case: &Case) -> (PathBuf, PathBuf) {
        if !case.mutates {
            return self.ro.clone();
        }
        self.seq += 1;
        let tag = format!("{}m{}", self.tag, self.seq);
        let (a, b) = (side_root(&self.base, &tag, 'a'), side_root(&self.base, &tag, 'b'));
        copy_fixture(&self.template, &a);
        copy_fixture(&self.template, &b);
        (a, b)
    }

    fn run_case(&mut self, case: &Case, leg: Leg, out: &mut Outcome) {
        let ctx = format!("[{} {:?} {:?}]", case.id, leg, self.h);
        let (ra, rb) = self.roots(case);
        let r = match leg {
            Leg::Pwsh => self.pwsh_leg(case, &ra, &rb),
            Leg::Run => self.run_leg(case, &ra, &rb),
        };
        match r {
            Ok(m) => {
                out.passed += 1;
                out.metrics.push(m);
            }
            Err(e) => out.failures.push(format!("{ctx} {e}")),
        }
        if case.mutates {
            for d in [&ra, &rb] {
                let _ = std::fs::remove_dir_all(d.parent().unwrap());
            }
        }
    }

    fn env_json(&self, case: &Case) -> Value {
        let m: serde_json::Map<String, Value> = base_env(&self.shared)
            .into_iter()
            .chain(case.env.iter().map(|(k, v)| (k.clone(), v.clone())))
            .map(|(k, v)| (k, v.map_or(Value::Null, Value::String)))
            .collect();
        Value::Object(m)
    }

    fn pwsh_leg(&mut self, case: &Case, ra: &Path, rb: &Path) -> Result<Value, String> {
        let a = native_pwsh(&self.shared, case, ra);
        if a.timed_out {
            return Err("基准侧超过看门狗".into());
        }
        let (a_out, a_err) = (decode(&a.stdout), decode(&a.stderr));
        let bad = check_expect(case, Leg::Pwsh, a.code, &normalize(&a_out, ra), &normalize(&a_err, ra), ra);
        if !bad.is_empty() {
            return Err(format!("基准侧不满足 expect（夹具或用例坏了）：{bad:?}\nstdout={a_out:?}\nstderr={a_err:?}"));
        }
        // B：程序把 pwsh() 的结果写进夹具外的结果文件，再把 stdout、stderr 分别写到 process.stdout、process.stderr
        let res = rb.parent().unwrap().join(format!("result-{}.json", self.seq_next()));
        let code = format!(
            "const r = await pwsh({});\nrequire(\"fs\").writeFileSync({}, JSON.stringify(r));\nprocess.stdout.write(r.stdout);\nprocess.stderr.write(r.stderr);",
            common::js_str(case.script.as_deref().unwrap()),
            common::path_js(&res),
        );
        let args = json!({ "code": code, "cwd": rb, "env": self.env_json(case),
                           "timeout_ms": PROGRAM_TIMEOUT_MS, "max_output_bytes": case.budget });
        let (body, is_error, b_ms) = self.call("run_code", args)?;
        if is_error {
            return Err(format!("run_code 返回错误：{body}"));
        }
        let r: Value = std::fs::read_to_string(&res)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .ok_or_else(|| format!("结果文件 {} 缺失或损坏；返回体：{body}", res.display()))?;
        let _ = std::fs::remove_file(&res);
        // 1. 采集保真：结果文件与 A 侧逐字段比较
        let b_out = r["stdout"].as_str().unwrap_or_default().to_string();
        let b_err = r["stderr"].as_str().unwrap_or_default().to_string();
        let b_code = r["code"].as_i64();
        if b_code != a.code.map(i64::from) {
            return Err(format!("字段 code 不同：A {:?} / B {b_code:?}", a.code));
        }
        for f in ["timedOut", "truncated"] {
            if r[f] != json!(false) {
                return Err(format!("字段 {f} 不同：A false / B {}", r[f]));
            }
        }
        let (na, nb) = (normalize(&a_out, ra), normalize(&b_out, rb));
        if let Some(d) = compare(case.compare, &na, &nb) {
            return Err(format!("字段 stdout 不同（{:?}）：{d}", case.compare));
        }
        let (ea, eb) = (normalize(&a_err, ra), normalize(&b_err, rb));
        if let Some(d) = compare(case.compare, &ea, &eb) {
            return Err(format!("字段 stderr 不同（{:?}）：{d}", case.compare));
        }
        // 2. 渲染保真：返回体按预算、截断标记、落盘文件校验；程序写的 stdout+stderr 都要在里面
        let stream = format!("{b_out}{b_err}");
        check_body(&body, stream.as_bytes(), case.budget, "").map_err(|e| format!("返回体：{e}"))?;
        if case.mutates
            && let Some(d) = tree_diff(ra, rb)
        {
            return Err(d);
        }
        Ok(json!({ "id": case.id, "leg": "pwsh", "a_ms": a.ms, "b_ms": b_ms,
                   "native_bytes": a.stdout.len() + a.stderr.len(), "body_bytes": body.len() }))
    }

    fn run_leg(&mut self, case: &Case, ra: &Path, rb: &Path) -> Result<Value, String> {
        let argv = case.argv.clone().unwrap();
        let a = native_run(&self.shared, case, ra);
        if a.timed_out {
            return Err("基准侧超过看门狗".into());
        }
        let args = json!({ "argv": argv, "cwd": rb, "env": self.env_json(case),
                           "timeout_ms": PROGRAM_TIMEOUT_MS, "max_output_bytes": case.budget });
        if let Some(e) = &a.spawn_error {
            if case.expect["launch_error"] != json!(true) {
                return Err(format!("基准侧启动失败：{e}"));
            }
            let (body, is_error, _) = self.call("run", args)?;
            if !is_error || !body.starts_with("[error]") {
                return Err(format!("基准启动失败（{e}），B 应返回 [error] 且 isError：{body:?} isError={is_error}"));
            }
            return Ok(json!({ "id": case.id, "leg": "run", "launch_error": true }));
        }
        let a_text = decode(&a.stdout);
        let bad = check_expect(case, Leg::Run, a.code, &normalize(&a_text, ra), "", ra);
        if !bad.is_empty() {
            return Err(format!("基准侧不满足 expect（夹具或用例坏了）：{bad:?}\n合流输出={a_text:?}"));
        }
        let (body, is_error, b_ms) = self.call("run", args)?;
        if is_error {
            return Err(format!("run 返回错误：{body}"));
        }
        let code = a.code.unwrap_or(-1);
        let marker = (code != 0).then(|| format!("[exit {code}]"));
        let body_n = normalize(&body, rb);
        // .cmd/.bat：std 与 cross-spawn 给 cmd.exe 拼命令行的方式不同（后者给每个参数加引号），
        // 不做 A/B 差分，返回体按用例里的字面期望断言（修订第 2 条）
        if let Some(lit) = case.expect["run_body"].as_str() {
            return if body_n == lit {
                Ok(json!({ "id": case.id, "leg": "run", "a_ms": a.ms, "b_ms": b_ms,
                           "native_bytes": a.stdout.len(), "body_bytes": body.len() }))
            } else {
                Err(format!("返回体与字面期望不同：{}", first_diff(lit, &body_n)))
            };
        }
        match common::truncated_marker(&body) {
            None => {
                // 放得下：返回体 = 清洗后的合流输出 + 退出码标记
                let mut want = normalize(&clean(&a_text), ra);
                if let Some(m) = &marker {
                    if !want.is_empty() && !want.ends_with('\n') {
                        want.push('\n');
                    }
                    want.push_str(m);
                }
                if want.is_empty() {
                    want = "(no output)".into();
                }
                if a.stdout.len() > 64 * 1024 || want.len() > case.budget {
                    return Err(format!("基准输出 {} 字节，应截断，返回体却没有截断标记", a.stdout.len()));
                }
                if let Some(d) = compare(case.compare, &want, &body_n) {
                    return Err(format!("返回体不同（{:?}）：{d}", case.compare));
                }
            }
            Some(_) => {
                // 截断：落盘文件与 A 侧原始字节一致（夹具根按等长路径换回 A 侧），统计、预算一致
                let raw_a = a.stdout.clone();
                let ra_b = ra.to_string_lossy().into_owned().into_bytes();
                let rb_b = rb.to_string_lossy().into_owned().into_bytes();
                let expected = replace_bytes(&raw_a, &ra_b, &rb_b);
                check_body(&body, &expected, case.budget, marker.as_deref().unwrap_or(""))
                    .map_err(|e| format!("返回体：{e}"))?;
            }
        }
        if case.mutates
            && let Some(d) = tree_diff(ra, rb)
        {
            return Err(d);
        }
        Ok(json!({ "id": case.id, "leg": "run", "a_ms": a.ms, "b_ms": b_ms,
                   "native_bytes": a.stdout.len(), "body_bytes": body.len() }))
    }

    fn seq_next(&mut self) -> usize {
        self.seq += 1;
        self.seq
    }
}

/// 返回体校验（修订第 1 条）：不超过有效预算；放得下时等于清洗后的整条流（加结束标记）；
/// 截断时标记里的总字节数、行数与整条流一致，落盘文件逐字节一致，头尾分别是清洗后文本的前缀、后缀。
fn check_body(body: &str, stream: &[u8], budget: usize, end_marker: &str) -> Result<(), String> {
    if body.len() > budget {
        return Err(format!("{} 字节，超过有效预算 {budget}", body.len()));
    }
    let text = decode(stream);
    let cleaned = clean(&text);
    let Some(t) = common::truncated_marker(body) else {
        let mut want = cleaned.clone();
        if !end_marker.is_empty() {
            if !want.is_empty() && !want.ends_with('\n') {
                want.push('\n');
            }
            want.push_str(end_marker);
        }
        if want.is_empty() {
            want = "(no output)".into();
        }
        return if body == want {
            Ok(())
        } else {
            Err(format!("与程序写出的整条流不同：{}", first_diff(&want, body)))
        };
    };
    if t.total != stream.len() as u64 || t.lines != common::count_lines(stream) {
        return Err(format!(
            "截断标记统计 {} 字节 / {} 行，实际 {} 字节 / {} 行",
            t.total,
            t.lines,
            stream.len(),
            common::count_lines(stream)
        ));
    }
    let path = t.path.as_ref().ok_or_else(|| format!("截断标记没有落盘路径：{body:?}"))?;
    let spilled = std::fs::read(path).map_err(|e| format!("落盘文件 {}: {e}", path.display()))?;
    if spilled != stream {
        let at = spilled.iter().zip(stream).position(|(a, b)| a != b).unwrap_or(spilled.len().min(stream.len()));
        return Err(format!("落盘文件与整条流不同：{} vs {} 字节，首个差异在 {at}", spilled.len(), stream.len()));
    }
    let i = body.find("[truncated: 省略 ").unwrap();
    let head = body[..i].strip_suffix('\n').unwrap_or(&body[..i]);
    let j = i + body[i..].find('\n').map_or(body.len() - i, |k| k + 1);
    let mut tail = &body[j.min(body.len())..];
    if !end_marker.is_empty() {
        tail = tail.strip_suffix(end_marker).map_or(tail, |t| t.strip_suffix('\n').unwrap_or(t));
    }
    if !text.contains(['\x1b', '\r']) && (!cleaned.starts_with(head) || !cleaned.ends_with(tail)) {
        return Err(format!("头部或尾部不是原文的前缀/后缀：head={head:?} tail={tail:?}"));
    }
    Ok(())
}

// ---------------------------------------------------------------- 套件

fn tool_version(exe: &str, arg: &str) -> Option<String> {
    let o = Command::new(exe).arg(arg).stdin(Stdio::null()).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").trim().to_string())
}

fn shared(base: &Path) -> Shared {
    let gitconfig = base.join("gitconfig");
    std::fs::write(
        &gitconfig,
        "[user]\n\tname = Fixture Bot\n\temail = bot@example.invalid\n[core]\n\tautocrlf = false\n[init]\n\tdefaultBranch = main\n[advice]\n\tdetachedHead = false\n",
    )
    .unwrap();
    let pwsh = common::find_pwsh7();
    let mut tools = BTreeMap::new();
    tools.insert("git", tool_version("git", "--version"));
    tools.insert("rg", tool_version("rg", "--version"));
    tools.insert("node", tool_version("node", "--version"));
    tools.insert("pwsh", pwsh.as_ref().and_then(|p| tool_version(&p.to_string_lossy(), "-v")));
    Shared { gitconfig, pwsh, tools }
}

fn percentile(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((p * v.len() as f64).ceil() as usize).clamp(1, v.len()) - 1]
}

/// 跑一组用例，返回结果（不断言）。`metrics` 为 false 时不写指标、不做性能判定（变红证明等辅助运行）。
fn suite(name: &str, build: &Build, pick: impl Fn(&Case) -> bool, metrics: bool) -> (Outcome, Vec<String>) {
    let cases: Vec<Case> = parse_cases().into_iter().filter(|c| pick(c)).collect();
    let temp = common::temp_root(&format!("replay-{name}"));
    let shared = std::sync::Arc::new(shared(&temp));
    eprintln!("replay {name}: exe {} sha256={}", build.exe.display(), sha256(&build.exe));
    eprintln!("replay {name}: runtime {} sha256={}", build.rt.display(), sha256(&build.rt));
    eprintln!("replay {name}: tools {:?}", shared.tools);
    // 缺少外部工具的用例跳过并计数（AGY_PTC_TEST_REQUIRE_ALL 时直接失败）
    let mut skipped = vec![];
    let mut work: Vec<(Case, Leg)> = vec![];
    for c in &cases {
        for &leg in &c.legs {
            let mut needs = c.needs.clone();
            if leg == Leg::Pwsh {
                needs.push("pwsh".into());
            }
            match needs.iter().find(|n| shared.tools.get(n.as_str()).is_none_or(|v| v.is_none())) {
                Some(n) => {
                    assert!(std::env::var_os("AGY_PTC_TEST_REQUIRE_ALL").is_none(), "{}: 缺少 {n}", c.id);
                    skipped.push(format!("{} {leg:?}（缺 {n}）", c.id));
                }
                None => work.push((c.clone(), leg)),
            }
        }
    }
    let template = temp.join("template");
    build_template(&template, &shared);
    let t0 = Instant::now();
    let workers = worker_count();
    let queue = Mutex::new(work.into_iter());
    let outcome = Mutex::new(Outcome::default());
    std::thread::scope(|s| {
        for i in 0..workers {
            let (shared, template, base, queue, outcome) =
                (shared.clone(), template.clone(), temp.to_path_buf(), &queue, &outcome);
            s.spawn(move || {
                let mut w = Worker::new(i, build.clone(), shared, template, base);
                let mut local = Outcome::default();
                loop {
                    let next = queue.lock().unwrap().next();
                    let Some((case, leg)) = next else { break };
                    w.run_case(&case, leg, &mut local);
                }
                let mut o = outcome.lock().unwrap();
                o.passed += local.passed;
                o.failures.extend(local.failures);
                o.metrics.extend(local.metrics);
            });
        }
    });
    let wall = t0.elapsed();
    let mut o = outcome.into_inner().unwrap();
    // 只读用例共用的夹具跑完后必须与模板一致：漏标 mutates 的用例会让结果取决于调度顺序
    let want = tree_digest(&template);
    for i in 0..workers {
        for side in ['a', 'b'] {
            let d = side_root(&temp, &format!("w{i}ro"), side);
            if d.exists() && tree_digest(&d) != want {
                o.failures.push(format!("[只读夹具 w{i}{side}] 跑完后与模板不一致：有用例写了夹具却没标 mutates"));
            }
        }
    }
    if metrics {
        report_metrics(name, &o.metrics, &shared, wall, workers);
    }
    eprintln!(
        "replay {name}: 通过 {}，失败 {}，跳过 {}，墙钟 {:.1}s（{workers} 个 worker）",
        o.passed,
        o.failures.len(),
        skipped.len(),
        wall.as_secs_f64()
    );
    for s in &skipped {
        eprintln!("SKIPPED: {s}");
    }
    (o, skipped)
}

fn run_suite(name: &str, pick: impl Fn(&Case) -> bool) {
    let (o, _) = suite(name, &build_under_test(), pick, true);
    assert!(o.failures.is_empty(), "{} 条用例失败：\n{}", o.failures.len(), o.failures.join("\n\n"));
}

/// 指标写到 target/replay-hermetic/metrics-<套件>.json，打印 P50/P95 与字节比；
/// `AGY_PTC_TEST_PERF=1` 时与 perf/baseline.json 的 `replay` 节比较，`=record` 时只改写该节。
fn report_metrics(name: &str, metrics: &[Value], shared: &Shared, wall: Duration, workers: usize) {
    let mut summary = serde_json::Map::new();
    for leg in ["pwsh", "run"] {
        let m: Vec<&Value> = metrics.iter().filter(|m| m["leg"] == leg && m.get("a_ms").is_some()).collect();
        if m.is_empty() {
            continue;
        }
        let f = |k: &str| m.iter().map(|v| v[k].as_f64().unwrap()).collect::<Vec<_>>();
        let (mut a, mut b) = (f("a_ms"), f("b_ms"));
        let mut over: Vec<f64> = m.iter().map(|v| v["b_ms"].as_f64().unwrap() - v["a_ms"].as_f64().unwrap()).collect();
        let (nb, bb) = (f("native_bytes").iter().sum::<f64>(), f("body_bytes").iter().sum::<f64>());
        let s = json!({
            "samples": m.len(),
            "native_p50_ms": percentile(&mut a, 0.5), "native_p95_ms": percentile(&mut a, 0.95),
            "agy_p50_ms": percentile(&mut b, 0.5), "agy_p95_ms": percentile(&mut b, 0.95),
            "overhead_p50_ms": percentile(&mut over, 0.5), "overhead_p95_ms": percentile(&mut over, 0.95),
            "native_bytes": nb, "body_bytes": bb, "byte_ratio": if nb > 0.0 { bb / nb } else { 0.0 },
        });
        eprintln!("replay {name} {leg}: {s}");
        summary.insert(leg.into(), s);
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).parent().unwrap().join("replay-hermetic");
    std::fs::create_dir_all(&dir).unwrap();
    let doc = json!({ "suite": name, "profile": profile(), "wall_s": wall.as_secs_f64(), "workers": workers,
                      "tools": shared.tools, "summary": summary, "cases": metrics });
    std::fs::write(dir.join(format!("metrics-{name}.json")), serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    perf_check(name, &summary);
}

fn profile() -> &'static str {
    if cfg!(debug_assertions) { "debug" } else { "release" }
}

/// 性能判定：只在 AGY_PTC_TEST_PERF 下；同一构建档位、同一执行腿、同一套件，按 agy-ptc 相对原生的额外耗时（P95）比较。
fn perf_check(name: &str, summary: &serde_json::Map<String, Value>) {
    const FACTOR: f64 = 1.5;
    const SLACK_MS: f64 = 50.0;
    let mode = std::env::var("AGY_PTC_TEST_PERF").unwrap_or_default();
    if mode != "1" && mode != "record" {
        return;
    }
    // core 与 all 两个套件可能并行读改写同一个文件
    static BASELINE: Mutex<()> = Mutex::new(());
    let _guard = BASELINE.lock().unwrap_or_else(|e| e.into_inner());
    let path = common::repo_root().join("perf").join("baseline.json");
    let mut base: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let key = format!("{}/{name}", profile());
    if mode == "record" {
        let legs: serde_json::Map<String, Value> = summary
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    json!({ "overhead_p50_ms": v["overhead_p50_ms"], "overhead_p95_ms": v["overhead_p95_ms"],
                                    "byte_ratio": v["byte_ratio"], "samples": v["samples"] }),
                )
            })
            .collect();
        base["replay"][&key] = Value::Object(legs);
        base["replay"]["note"] = json!(
            "由 AGY_PTC_TEST_PERF=record cargo test --test it replay_hermetic:: 写入（只改写本节）；键为 <构建档位>/<套件>，值为 agy-ptc 相对原生基准的额外耗时"
        );
        std::fs::write(&path, serde_json::to_string_pretty(&base).unwrap() + "\n").unwrap();
        eprintln!("wrote replay/{key} into {}", path.display());
        return;
    }
    let mut slow = vec![];
    for (leg, v) in summary {
        let Some(b) = base["replay"][&key][leg]["overhead_p95_ms"].as_f64() else {
            eprintln!("perf: 基线里没有 replay/{key}/{leg}，跳过");
            continue;
        };
        let now = v["overhead_p95_ms"].as_f64().unwrap();
        if now > b * FACTOR + SLACK_MS {
            slow.push(format!("{leg}: 额外耗时 p95 {now:.1}ms > 基线 {b:.1}ms × {FACTOR} + {SLACK_MS}ms"));
        }
    }
    assert!(slow.is_empty(), "性能回归：\n{}", slow.join("\n"));
}

// ---------------------------------------------------------------- 测试

/// 默认运行：核心子集（每种故障机制至少一条）。
#[test]
fn replay_core_cases_match_native() {
    run_suite("core", |c| c.core);
}

/// 全量：只在 AGY_PTC_TEST_HEAVY 下运行。
#[test]
fn replay_all_cases_match_native() {
    if !common::heavy("历史命令回放全量用例") {
        return;
    }
    run_suite("all", |_| true);
}

// ---------------------------------------------------------------- 用例文件自检

/// 核心子集必须覆盖的故障机制（每种至少一条核心用例带这个标签）。
const CORE_MECHANISMS: &[&str] = &[
    "pipe",
    "multiline",
    "here_string",
    "interpolation",
    "nested_quotes",
    "non_ascii",
    "env_var",
    "default_env",
    "backtick",
    "dotnet",
    "redirect",
    "redirect_file",
    "2>&1",
    "first",
    "early_close",
    "rg",
    "git",
    "git_write",
    "bad_ref",
    "select_string",
    "get_content",
    "get_childitem",
    "metadata",
    "bracket_path",
    "run_exe",
    "run_cmd",
    "launch_error",
    "exit_code",
    "stderr",
    "e3",
    "merged_order",
    "argv_quoting",
    "large_output",
    "huge_output",
    "progress_ansi",
    "gbk",
    "bom",
    "crlf",
    "write_file",
    "unordered",
];

/// 提交进仓库的用例与说明里不能出现的东西（通用模式，不列任何具体用户名或项目名）。
fn hygiene_violations(name: &str, text: &str) -> Vec<String> {
    let mut bad = vec![];
    let b = text.as_bytes();
    for i in 0..b.len().saturating_sub(2) {
        let drive = b[i].is_ascii_alphabetic() && (i == 0 || !b[i - 1].is_ascii_alphanumeric());
        if drive && b[i + 1] == b':' && (b[i + 2] == b'\\' || b[i + 2] == b'/') {
            bad.push(format!("{name}: 盘符绝对路径 {:?}", &text[i..(i + 24).min(text.len())]));
        }
    }
    let lower = text.to_lowercase();
    for p in [
        "\\users\\",
        "/users/",
        "appdata",
        "\\\\users\\\\",
        "sk-ant-",
        "sk-proj-",
        "ghp_",
        "github_pat_",
        "gho_",
        "xoxb-",
        "xoxp-",
        "akia",
        "-----begin",
        "aiza",
        "password=",
        "passwd",
        "api_key",
        "apikey",
        "secret=",
        "token=",
        "bearer ",
    ] {
        if lower.contains(p) {
            bad.push(format!("{name}: 含疑似敏感片段 {p:?}"));
        }
    }
    bad
}

#[test]
fn cases_file_is_well_formed_and_covers_every_mechanism() {
    let cases = parse_cases();
    let mut bad = vec![];
    let mut seen = std::collections::BTreeSet::new();
    for c in &cases {
        let id = &c.id;
        let prefix = if c.synthetic { 's' } else { 'c' };
        if !(id.len() == 13 && id.starts_with(prefix) && id[1..].chars().all(|x| x.is_ascii_hexdigit())) {
            bad.push(format!("{id}: id 格式不对（原语料用例以 c 开头，合成用例以 s 开头并标 synthetic）"));
        }
        if !seen.insert(id.clone()) {
            bad.push(format!("{id}: id 重复"));
        }
        if c.tags.is_empty() || c.preserved.is_empty() {
            bad.push(format!("{id}: tags、preserved 不能为空"));
        }
        let pwsh = c.legs.contains(&Leg::Pwsh);
        let run = c.legs.contains(&Leg::Run);
        if pwsh != c.script.is_some() || run != c.argv.as_ref().is_some_and(|a| !a.is_empty()) {
            bad.push(format!("{id}: leg 与 script/argv 不对应"));
        }
        let literal = ["stdout_contains", "stderr_contains", "stdout_lines", "stdout_min_bytes", "files", "run_body"]
            .iter()
            .any(|k| c.expect.get(k).is_some())
            || c.expect["launch_error"] == json!(true);
        if !literal {
            bad.push(format!("{id}: expect 至少要有一个能观察到内容的字面断言"));
        }
        if c.compare == Compare::ExitAndLines && c.expect.get("stdout_lines").is_none() {
            bad.push(format!("{id}: exit_and_lines 只用于行数本身是验证目标的用例，expect 要写 stdout_lines"));
        }
        if c.tags.iter().any(|t| t == "write_file" || t == "git_write" || t == "redirect_file") && !c.mutates {
            bad.push(format!("{id}: 写文件类用例要标 mutates（每条用新夹具，并比较两侧夹具状态）"));
        }
        if !(512..=10_000).contains(&c.budget) {
            bad.push(format!("{id}: budget 要在 512–10000 之内"));
        }
    }
    let core: Vec<&Case> = cases.iter().filter(|c| c.core).collect();
    if !(20..=40).contains(&core.len()) {
        bad.push(format!("核心子集 {} 条，应在 20–40 条之间", core.len()));
    }
    for m in CORE_MECHANISMS {
        if !core.iter().any(|c| c.tags.iter().any(|t| t == m)) {
            bad.push(format!("没有核心用例覆盖机制 {m}"));
        }
    }
    if !(100..=200).contains(&cases.len()) {
        bad.push(format!("全量 {} 条，应在 100–200 条之间", cases.len()));
    }
    bad.extend(hygiene_violations("cases.jsonl", CASES));
    bad.extend(hygiene_violations("README.md", include_str!("../replay/README.md")));
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// ---------------------------------------------------------------- A/B 差分覆盖不到的三项，单独断言（修订第 2 条）

fn run_code_json(c: &mut Client, code: &str, cwd: &Path) -> Value {
    let pwsh = common::find_pwsh7().map(|p| p.to_string_lossy().into_owned());
    let args = json!({ "code": code, "cwd": cwd, "env": { "AGY_PTC_PWSH": pwsh } });
    let (text, is_error) = common::text_of(&c.call("run_code", args, CASE_WATCHDOG));
    assert!(!is_error, "{text}");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
}

/// 编码前导确实生效：控制台输入输出编码与 $OutputEncoding 都是 UTF-8，中文经管道交给原生程序的字节是 UTF-8。
/// A/B 两侧用的是同一段前导，前导被改坏时差分照样一致，所以单独断言。
#[test]
fn pwsh_preamble_is_in_effect() {
    let Some(_) = common::pwsh7() else { return };
    let temp = common::temp_root("replay-preamble");
    for &h in Handshake::matrix() {
        let mut c = connect(h, &build_under_test());
        let code = r#"const r = await pwsh("[Console]::OutputEncoding.WebName; $OutputEncoding.WebName; [Console]::InputEncoding.WebName; '中文' | node -e \"process.stdin.on('data', d => process.stdout.write(d.toString('hex')))\"");
            return { code: r.code, lines: r.stdout.split(/\r?\n/), stderr: r.stderr };"#;
        let v = run_code_json(&mut c, code, &temp);
        assert_eq!(v["code"], 0, "{h:?}: {v}");
        assert_eq!(v["lines"].as_array().unwrap()[0..3], ["utf-8", "utf-8", "utf-8"], "{h:?}: {v}");
        // '中文' 的 UTF-8 是 e4b8ad e69687，pwsh 给原生 stdin 补 CRLF
        assert_eq!(v["lines"][3], "e4b8ade696870d0a", "{h:?}: {v}");
        assert_eq!(v["stderr"], "", "{h:?}: {v}");
    }
}

/// 参数逐字到达子进程：run 工具与程序内 run() 各一遍，期望值是字面量（不依赖 A/B 差分）。
#[test]
fn argv_reaches_child_verbatim() {
    let temp = common::temp_root("replay-argv");
    let script = temp.join("args.js");
    std::fs::write(&script, ARGS_JS).unwrap();
    let tricky = [
        "",
        "a b",
        "a\"b",
        "trailing\\",
        "x y\\\\",
        "中文 参数",
        "%PATH%",
        "^&|<>",
        "'single'",
        "tab\there",
        "line\nbreak",
    ];
    let want = serde_json::to_string(&tricky).unwrap() + "\n";
    for &h in Handshake::matrix() {
        let mut c = connect(h, &build_under_test());
        let mut argv = vec!["node".to_string(), script.to_string_lossy().into_owned()];
        argv.extend(tricky.iter().map(|s| s.to_string()));
        let (text, is_error) = common::text_of(&c.call("run", json!({ "argv": argv, "cwd": &*temp }), CASE_WATCHDOG));
        assert_eq!((text.as_str(), is_error), (want.as_str(), false), "{h:?} run 工具");
        let code = format!(
            "const r = await run(process.execPath, [{}, ...{}]); return r.stdout;",
            common::path_js(&script),
            serde_json::to_string(&tricky).unwrap()
        );
        let (text, is_error) =
            common::text_of(&c.call("run_code", json!({ "code": code, "cwd": &*temp }), CASE_WATCHDOG));
        assert_eq!((text.as_str(), is_error), (want.as_str(), false), "{h:?} run()");
    }
}

/// 超长脚本明确拒绝（RangeError，建议改用 JS），略短于上限的脚本正常执行。
#[test]
fn overlong_pwsh_script_is_rejected() {
    let Some(_) = common::pwsh7() else { return };
    let temp = common::temp_root("replay-overlong");
    for &h in Handshake::matrix() {
        let mut c = connect(h, &build_under_test());
        let code = r#"const body = (n) => "'" + "x".repeat(n) + "'.Length";
            const ok = await pwsh(body(10000));
            let err = null;
            try { await pwsh(body(12500)); } catch (e) { err = e.name + ": " + e.message; }
            return { ok: [ok.code, ok.stdout.trim()], err };"#;
        let v = run_code_json(&mut c, code, &temp);
        assert_eq!(v["ok"], json!([0, "10000"]), "{h:?}: {v}");
        let err = v["err"].as_str().unwrap_or_else(|| panic!("{h:?}: 超长脚本没有被拒绝: {v}"));
        assert!(err.starts_with("RangeError: pwsh: script too long") && err.contains("JavaScript"), "{h:?}: {err}");
    }
}

// ---------------------------------------------------------------- 变红证明（故障注入，常驻）

/// 在真实 helper 的采集路径上注入缺陷（pwsh()/run() 返回的 stdout 丢掉最后一个字符），MCP 照常工作：
/// 回放层必须在“字段 stdout”上报错，并指出是哪条用例。锚点必须恰好命中一次。
#[test]
fn replay_layer_detects_injected_capture_fault() {
    let temp = common::temp_root("replay-inject");
    let src = std::fs::read_to_string(common::runtime_path()).unwrap();
    const ANCHOR: &str = "stdout: text(streams[0]),";
    assert_eq!(src.matches(ANCHOR).count(), 1, "注入锚点在运行时里应恰好出现一次");
    let rt = temp.join("agy-ptc-runtime.cjs");
    std::fs::write(&rt, src.replace(ANCHOR, "stdout: text(streams[0]).slice(0, -1),")).unwrap();
    let build = Build { exe: common::exe_path(), rt, env: vec![] };
    let ids = ["c0d0bff4376e0", "c02d845780268", "c3986bf68d019"];
    let (o, skipped) = suite("inject", &build, |c| ids.contains(&c.id.as_str()), false);
    if !skipped.is_empty() {
        return;
    }
    assert_eq!(o.passed, 0, "注入缺陷后仍有用例通过：{:?}", o.failures);
    for id in ids {
        let f = o.failures.iter().find(|f| f.starts_with(&format!("[{id} ")));
        let f = f.unwrap_or_else(|| panic!("{id} 没有报错：{:?}", o.failures));
        assert!(f.contains("字段 stdout 不同"), "{id} 应在字段 stdout 上失败：{f}");
    }
}

// ---------------------------------------------------------------- 落盘硬上限

/// 原始输出超过落盘硬上限（测试变量调小到 200000）时：落盘文件是原始流的前缀，标记带落盘截断附注，
/// 总字节数、行数仍按整条流统计（修订第 1 条）。
#[test]
fn spill_over_hard_cap_keeps_raw_prefix_and_note() {
    const CAP: usize = 200_000;
    let temp = common::temp_root("replay-cap");
    let shared = shared(&temp);
    let template = temp.join("template");
    build_template(&template, &shared);
    let (ra, rb) = (side_root(&temp, "cap", 'a'), side_root(&temp, "cap", 'b'));
    copy_fixture(&template, &ra);
    copy_fixture(&template, &rb);
    let argv = ["node", "-e", "process.stdout.write(require('fs').readFileSync('big/huge.log'))"];
    let case = Case {
        id: "cap".into(),
        tags: vec![],
        legs: vec![Leg::Run],
        script: None,
        argv: Some(argv.iter().map(|s| s.to_string()).collect()),
        compare: Compare::Exact,
        expect: json!({}),
        preserved: vec![],
        core: false,
        synthetic: false,
        mutates: false,
        needs: vec![],
        budget: DEFAULT_BUDGET,
        env: BTreeMap::new(),
    };
    let a = native_run(&shared, &case, &ra);
    assert!(a.stdout.len() > CAP * 4, "{}", a.stdout.len());
    let mut build = build_under_test();
    build.env.push(("AGY_PTC_TEST_SPILL_CAP_BYTES".into(), CAP.to_string()));
    for &h in Handshake::matrix() {
        let mut c = connect(h, &build);
        let (body, is_error) = common::text_of(&c.call("run", json!({ "argv": argv, "cwd": rb }), CASE_WATCHDOG));
        assert!(!is_error && body.len() <= DEFAULT_BUDGET, "{h:?}: {body}");
        let t = common::truncated_marker(&body).unwrap_or_else(|| panic!("{h:?}: {body}"));
        assert_eq!((t.total, t.lines), (a.stdout.len() as u64, common::count_lines(&a.stdout)), "{h:?}: {body}");
        assert!(t.notes.iter().any(|n| n.contains("spill truncated at")), "{h:?}: {:?}", t.notes);
        let spilled = std::fs::read(t.path.as_ref().unwrap()).unwrap();
        assert_eq!(spilled.len(), CAP, "{h:?}");
        assert!(a.stdout.starts_with(&spilled), "{h:?}: 落盘文件不是原始流的前缀");
        assert!(t.notes.iter().any(|n| n.contains(&format!("落盘文件 {CAP} 字节"))), "{h:?}: {:?}", t.notes);
        // 预览尾部是真正的结尾
        assert!(body.trim_end().ends_with(decode(&a.stdout).trim_end().rsplit('\n').next().unwrap()), "{h:?}: {body}");
    }
}
