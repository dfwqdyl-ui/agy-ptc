//! 验收 P1：输出完整性——中文、特殊字符、头尾裁剪、落盘（主接缝黑盒）。
//!
//! 刁钻字节流由测试生成写进文件，程序（或 `run` 工具直启的子 Node）原样写到 stdout，所以原始字节完全已知。
//! 每条流都大于 64 KiB（头窗加尾窗），保证一定走截断、一定有落盘文件。断言：
//! - 落盘文件与原始字节逐字节一致；标记里的总字节数、总行数与落盘文件一致；
//! - 返回体不超过预算；
//! - 对不含 ANSI 和 CR 的合法文本（UTF-8、GBK），头部是原文前缀、尾部是原文后缀，没有替换字符（不切坏字符）。
//!
//! 随机流用固定种子（xorshift64），失败消息里带种子。
use crate::common;

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use common::{Handshake, connect_in, count_lines, path_js};
use common::{git_bash, pwsh7};

/// 拆出截断标记前后的头部和尾部（标记独占一行，放在两者之间）。
fn head_tail(s: &str) -> (&str, &str) {
    let i = s.find("[truncated: 省略 ").unwrap_or_else(|| panic!("no truncated marker: {s}"));
    let j = i + s[i..].find('\n').map_or(s.len() - i, |k| k + 1);
    let head = s[..i].strip_suffix('\n').unwrap_or(&s[..i]);
    (head, &s[j.min(s.len())..])
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// 一条刁钻流：名字、原始字节，以及（合法文本时）应解码出的原文。
struct Case {
    name: String,
    raw: Vec<u8>,
    /// 不含 ANSI 和 CR 的合法文本：清洗不改变内容，可以做前缀/后缀强断言。
    text: Option<String>,
}

fn repeat_to(unit: &[u8], min: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(min + unit.len());
    while v.len() < min {
        v.extend_from_slice(unit);
    }
    v
}

/// 每条流都超过 64 KiB。
fn cases() -> Vec<Case> {
    const N: usize = 80 * 1024;
    let utf8 = |name: &str, s: String| Case { name: name.into(), raw: s.clone().into_bytes(), text: Some(s) };
    let mut v = vec![];
    // UTF-8 中文，多行
    v.push(utf8("utf8-chinese", (0..4000).map(|i| format!("第 {i} 行：中文内容，标点。\n")).collect()));
    // emoji、ZWJ 序列、扩展区汉字（UTF-8 四字节，即 UTF-16 代理对）
    v.push(utf8("emoji", "😀👨‍👩‍👧𠀀 a😀\n".repeat(3000)));
    // 超长单行：没有换行，中文和 emoji 交错
    v.push(utf8("long-line", "x中😀".repeat(N / 8 + 1000)));
    // NUL 夹在文本里
    v.push(utf8("nul", "a\0b\0中\0\n".repeat(N / 9 + 100)));
    // GBK 中文（合法 GB18030、非法 UTF-8）
    let gbk_text: String = (0..4000).map(|i| format!("第 {i} 行：旧版程序的中文输出。\n")).collect();
    let (gbk, _, bad) = encoding_rs::GBK.encode(&gbk_text);
    assert!(!bad);
    v.push(Case { name: "gbk".into(), raw: gbk.into_owned(), text: Some(gbk_text) });
    // 单独的 CR（进度条覆盖行）与 CRLF 混排
    v.push(Case {
        name: "lone-cr".into(),
        raw: repeat_to(b"progress 10%\rprogress 20%\rdone\r\nnext\r", N),
        text: None,
    });
    // ANSI CSI、OSC（BEL 与 ST 结尾）、光标移动
    v.push(Case {
        name: "ansi".into(),
        raw: repeat_to(
            "\x1b[31m红\x1b[0m \x1b]0;title\x07\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ \x1b[2K\x1b[1A\x1b[?25lok\n"
                .as_bytes(),
            N,
        ),
        text: None,
    });
    // 非法 UTF-8：孤立延续字节、过长编码、截断序列、0xFF/0xFE，夹在 ASCII 行里
    v.push(Case {
        name: "invalid-utf8".into(),
        raw: repeat_to(b"ok \x80\x81 \xc0\xaf \xe4\xb8 \xff\xfe \xed\xa0\x80 end\n", N),
        text: None,
    });
    // 混合：以上各类拼在一起
    let mut mixed = vec![];
    for c in &v {
        mixed.extend_from_slice(&c.raw[..8192]);
    }
    v.push(Case { name: "mixed".into(), raw: mixed, text: None });
    // 随机字节（固定种子）
    for seed in [0x9E37_79B9_7F4A_7C15u64, 42, 0xDEAD_BEEF] {
        let mut r = Rng(seed);
        let len = N + (r.next() % 50_000) as usize;
        v.push(Case { name: format!("random seed={seed:#x}"), raw: r.bytes(len), text: None });
    }
    v
}

const BUDGETS: [usize; 5] = [512, 1000, 4096, 8800, 10000];

/// 检查一次截断返回：预算、落盘逐字节一致、统计一致、头尾不切坏字符。`expected` 是整条原始输出流。
fn check(ctx: &str, text: &str, budget: usize, expected: &[u8], content: Option<&str>) {
    assert!(text.len() <= budget, "{ctx}: 返回体 {} 字节超过预算 {budget}", text.len());
    let t = common::truncated_marker(text).unwrap_or_else(|| panic!("{ctx}: 超过 64 KiB 的输出应走截断: {text:?}"));
    assert!(t.notes.is_empty(), "{ctx}: {:?}", t.notes);
    let raw = std::fs::read(t.path()).unwrap_or_else(|e| panic!("{ctx}: 落盘文件 {}: {e}", t.path().display()));
    if raw != expected {
        let at = raw.iter().zip(expected).position(|(a, b)| a != b).unwrap_or(raw.len().min(expected.len()));
        panic!("{ctx}: 落盘文件与原始字节不一致：长度 {} vs {}，首个差异在 {at}", raw.len(), expected.len());
    }
    assert_eq!((t.total, t.lines), (raw.len() as u64, count_lines(&raw)), "{ctx}: 标记里的统计与落盘文件不一致");
    if let Some(s) = content {
        let (head, tail) = head_tail(text);
        assert!(!head.contains('\u{FFFD}') && !tail.contains('\u{FFFD}'), "{ctx}: 出现替换字符: {text:?}");
        assert!(!head.is_empty() && s.starts_with(head), "{ctx}: 头部不是原文前缀: {head:?}");
        assert!(!tail.is_empty() && s.ends_with(tail), "{ctx}: 尾部不是原文后缀: {tail:?}");
    }
}

/// 把每条流写进文件，返回路径。
fn write_cases(dir: &Path, cases: &[Case]) -> Vec<PathBuf> {
    cases
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let p = dir.join(format!("case-{i}.bin"));
            std::fs::write(&p, &c.raw).unwrap();
            p
        })
        .collect()
}

/// run_code：程序把原始字节写到 stdout（console 部分），没有返回值。
#[test]
fn program_output_of_tricky_bytes_is_spilled_exactly() {
    let cases = cases();
    for &h in Handshake::matrix() {
        let temp = common::test_temp_dir("accept-out");
        let _rm = common::TempRoot(temp.clone());
        let files = write_cases(&temp, &cases);
        let mut c = connect_in(h, &temp, &[]);
        for (i, (case, file)) in cases.iter().zip(&files).enumerate() {
            let budget = BUDGETS[i % BUDGETS.len()];
            let code = format!(r#"process.stdout.write(require("fs").readFileSync({}))"#, path_js(file));
            let (text, is_error) = c.call_text(
                "run_code",
                json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "max_output_bytes": budget }),
            );
            let ctx = format!("{h:?} run_code {} budget={budget}", case.name);
            assert!(!is_error, "{ctx}: {text}");
            check(&ctx, &text, budget, &case.raw, case.text.as_deref());
        }
    }
}

/// `run` 工具直通：子 Node 把原始字节写到 stdout，监管进程原样落盘（ticket 10 留下的"尚未验证"项）。
#[test]
fn run_tool_passthrough_of_tricky_bytes_is_spilled_exactly() {
    let cases = cases();
    for &h in Handshake::matrix() {
        let temp = common::test_temp_dir("accept-out-run");
        let _rm = common::TempRoot(temp.clone());
        let files = write_cases(&temp, &cases);
        let mut c = connect_in(h, &temp, &[]);
        for (i, (case, file)) in cases.iter().zip(&files).enumerate() {
            let budget = BUDGETS[(i + 2) % BUDGETS.len()];
            let argv =
                json!(["node", "-e", "process.stdout.write(require('fs').readFileSync(process.argv[1]))", "--", file]);
            let (text, is_error) = c.call_text(
                "run",
                json!({ "argv": argv, "cwd": common::repo_root().to_string_lossy(), "max_output_bytes": budget }),
            );
            let ctx = format!("{h:?} run tool {} budget={budget}", case.name);
            assert!(!is_error, "{ctx}: {text}");
            check(&ctx, &text, budget, &case.raw, case.text.as_deref());
        }
    }
}

/// 返回值不清洗：含 ANSI、单独 CR、NUL、emoji 的大返回值，落盘是 console + 补的换行 + 返回值的 UTF-8，
/// 预览尾部是返回值的原样后缀。
#[test]
fn large_return_value_is_not_cleaned_and_tail_is_exact() {
    let unit = "\x1b[31m红\x1b[0m\r😀𠀀\0 x\n";
    let ret = unit.repeat(80 * 1024 / unit.len() + 10) + "终点😀";
    for &h in Handshake::matrix() {
        let temp = common::test_temp_dir("accept-out-ret");
        let _rm = common::TempRoot(temp.clone());
        let mut c = connect_in(h, &temp, &[]);
        let code = format!(r#"process.stdout.write("console 中文"); return {};"#, common::js_str(&ret));
        for budget in [512, 8800] {
            let (text, is_error) = c.call_text(
                "run_code",
                json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "max_output_bytes": budget }),
            );
            let ctx = format!("{h:?} return budget={budget}");
            assert!(!is_error, "{ctx}: {text}");
            let expected = format!("console 中文\n{ret}");
            check(&ctx, &text, budget, expected.as_bytes(), None);
            let (head, tail) = head_tail(&text);
            assert!(head.starts_with("console 中文\n"), "{ctx}: {head:?}");
            assert!(!tail.is_empty() && ret.ends_with(tail), "{ctx}: 返回值尾部被改动: {tail:?}");
        }
    }
}

/// 小于预算的刁钻 UTF-8 文本原样内联返回，不落盘、不切字符。
#[test]
fn small_tricky_text_is_inline_and_exact() {
    let cases = ["中文 😀👨‍👩‍👧𠀀\n第二行", "a\0b\0c", "只有一行没有换行", "\u{FEFF}BOM 开头\n", "tab\there\n"];
    for &h in Handshake::matrix() {
        let temp = common::test_temp_dir("accept-out-small");
        let _rm = common::TempRoot(temp.clone());
        let mut c = connect_in(h, &temp, &[]);
        for s in cases {
            let code = format!("process.stdout.write({})", common::js_str(s));
            assert_eq!(
                c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() })),
                (s.to_string(), false),
                "{h:?}: {s:?}"
            );
            let argv = json!(["node", "-e", "process.stdout.write(process.argv[1])", "--", s]);
            if !s.contains('\0') {
                assert_eq!(
                    c.call_text("run", json!({ "argv": argv, "cwd": common::repo_root().to_string_lossy() })),
                    (s.to_string(), false),
                    "{h:?}: {s:?}"
                );
            }
        }
        assert!(std::fs::read_dir(temp.join("spill")).map_or(true, |mut d| d.next().is_none()), "{h:?}");
    }
}

/// 名字里同时有中文、空格和 shell 元字符的目录。
const CN_DIR: &str = "中文 目录 a&b (x) 😀";

/// cwd、env、文件名（含可执行文件路径、临时根）里含中文与空格时行为正确。
#[test]
fn chinese_and_spaces_in_cwd_env_and_file_names() {
    let pwsh = pwsh7().is_some();
    let bash = git_bash().is_some();
    for &h in Handshake::matrix() {
        // 临时根本身也含中文和空格：落盘路径、bash 临时脚本路径都在它下面
        let temp = common::test_temp_dir("accept-cn").join("临时 根");
        std::fs::create_dir_all(&temp).unwrap();
        let _rm = common::TempRoot(temp.parent().unwrap().to_path_buf());
        let dir = temp.join(CN_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let cmd = dir.join("带 空格 脚本.cmd");
        // 通过子 node 以 UTF-8 写出参数，避免英文 Windows（OEM CP437）下 cmd.exe 内建 echo 把中文变成 '?'
        std::fs::write(&cmd, "@node -e \"process.stdout.write('cmd-ok ' + process.argv[1] + '\\r\\n')\" -- %*\r\n")
            .unwrap();
        let key = "AGY_PTC_中文 键";
        let val = "值 with 空格 😀 %PATH% ^& \"q\"";
        let mut c = connect_in(h, &temp, &[]);
        let code = format!(
            r#"const fs = require("fs"), path = require("path");
            fs.writeFileSync("相对 文件 😀.txt", "内容");
            const kid = await run(process.execPath, ["-e", "const fs = require('fs'); process.stdout.write(JSON.stringify([process.cwd(), process.env[process.argv[1]], fs.readFileSync('相对 文件 😀.txt', 'utf8')]))", "--", {key}]);
            const viaCmd = await run({cmd}, ["参数 一"]);
            const ps = {pwsh} ? await pwsh("[Console]::Out.Write((Get-Location).Path + '|' + [Environment]::GetEnvironmentVariable($env:AGY_PTC_KEYNAME))", {{ env: {{ AGY_PTC_KEYNAME: {key} }} }}) : null;
            const sh = {bash} ? await bash('printf "%s|%s" "$(basename "$PWD")" "$AGY_PTC_CN"', {{ env: {{ AGY_PTC_CN: {val} }} }}) : null;
            return {{ cwd: process.cwd(), env: process.env[{key}], files: fs.readdirSync("."), kid: JSON.parse(kid.stdout), cmd: [viaCmd.code, viaCmd.stdout], ps: ps && [ps.code, ps.stdout, ps.stderr], sh: sh && [sh.code, sh.stdout, sh.stderr] }};"#,
            key = common::js_str(key),
            val = common::js_str(val),
            cmd = path_js(&cmd),
        );
        let env = json!({ key: val });
        let (text, is_error) = c.call_text("run_code", json!({ "code": code, "cwd": dir, "env": env }));
        assert!(!is_error, "{h:?}: {text}");
        let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{h:?} {e}: {text}"));
        let d = dir.to_string_lossy();
        assert_eq!(v["cwd"], d.as_ref(), "{h:?}: {v}");
        assert_eq!(v["env"], val, "{h:?}: {v}");
        assert!(v["files"].as_array().unwrap().contains(&json!("相对 文件 😀.txt")), "{h:?}: {v}");
        assert_eq!(v["kid"], json!([d, val, "内容"]), "{h:?}: {v}");
        assert_eq!(v["cmd"], json!([0, "cmd-ok 参数 一\r\n"]), "{h:?}: {v}");
        if pwsh {
            assert_eq!(v["ps"], json!([0, format!("{d}|{val}"), ""]), "{h:?}: {v}");
        }
        if bash {
            assert_eq!(v["sh"], json!([0, format!("{CN_DIR}|{val}"), ""]), "{h:?}: {v}");
        }
        // run 工具：可执行文件路径和 cwd 都含中文与空格
        let (text, is_error) = c.call_text("run", json!({ "argv": [cmd, "参数 二"], "cwd": dir }));
        assert_eq!((text.as_str(), is_error), ("cmd-ok 参数 二\r\n", false), "{h:?}");
        // 超预算时的落盘路径在含中文和空格的临时根下，能按标记里的路径读回
        let code = r#"for (let i = 0; i < 3000; i++) console.log(`中文 行 ${i}`)"#;
        let (text, _) = c.call_text("run_code", json!({ "code": code, "cwd": dir, "max_output_bytes": 1000 }));
        let t = common::truncated_marker(&text).unwrap_or_else(|| panic!("{h:?}: {text}"));
        assert!(t.path().starts_with(&temp), "{h:?}: {}", t.path().display());
        let expected: String = (0..3000).map(|i| format!("中文 行 {i}\n")).collect();
        assert!(std::fs::read(t.path()).unwrap() == expected.as_bytes(), "{h:?}");
    }
}
