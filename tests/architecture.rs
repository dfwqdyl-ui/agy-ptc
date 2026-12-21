//! 守卫测试：Rust 模块之间只能按 ADR 规定的方向引用。
//!
//! 允许表与 `docs/adr/0001-module-dependency-direction.md` 的表一致；新增模块或依赖边时先改 ADR，再改这里。
//! 扫描方式：模块的源码是 `src/<模块>.rs` 和 `src/<模块>/**/*.rs`；先去掉注释和字符串字面量，
//! 再收集 `crate::<模块>`（含跨行的 `use crate::{a, b}` 和行内路径）以及退到 crate 根的 `super::…::<模块>`
//! （内联的 `mod x { … }` 里要多退一层），引用自身模块的不算。`crate::*`、`crate::{self as x}` 这类无法判断目标的写法一律算违规。
//! 已知不覆盖：宏展开后的路径、`#[path]`、原始标识符 `r#x`、C 字符串 `cr"…"`、直接嵌套的 `crate::{{a}}`、
//! 分组里的 `super::{super::x}`、别名 `use crate as x` / `use super as x`。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// 每个模块允许引用的模块（ADR 0001 的表）。
const ALLOWED: &[(&str, &[&str])] = &[
    ("config", &[]),
    ("output", &["config"]),
    ("stats", &["config"]),
    ("supervisor", &["config", "output"]),
    ("mcp", &["config", "output", "supervisor", "stats"]),
    ("doctor", &["config", "output", "supervisor"]),
];

#[test]
fn module_dependencies_follow_adr() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let allowed: BTreeMap<&str, &[&str]> = ALLOWED.iter().copied().collect();
    let files = module_files(&src);

    let found: BTreeSet<&str> = files.iter().map(|(m, _)| m.as_str()).collect();
    let listed: BTreeSet<&str> = allowed.keys().copied().collect();
    assert_eq!(found, listed, "src/ 下的模块与允许表不一致：先改 ADR 0001 的表，再改本测试的 ALLOWED");

    let mut violations = Vec::new();
    for (module, path) in &files {
        let text = fs::read_to_string(path).unwrap();
        for target in crate_refs(&strip(&text), root_depth(&src, path)) {
            if target != *module && !allowed[module.as_str()].contains(&target.as_str()) {
                let rel = path.strip_prefix(&src).unwrap().display().to_string().replace('\\', "/");
                violations.push(format!("src/{rel}: {module} -> {target}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "违反依赖方向（见 docs/adr/0001-module-dependency-direction.md）：\n{}",
        violations.join("\n")
    );
}

#[test]
fn scanner_handles_comments_strings_and_grouped_use() {
    let text = r####"
        // use crate::mcp;
        /* crate::doctor /* 嵌套 */ crate::doctor */
        let s = "crate::mcp"; let c = '"'; let r = r#"crate::mcp " still"#; fn f<'a>(x: &'a str) {}
        use crate::{
            config,
            output::{Collector, spill},
        };
        let v = crate::supervisor::run(); let b = br##"crate::mcp"##;
    "####;
    let refs: BTreeSet<String> = crate_refs(&strip(text), 1).into_iter().collect();
    let want: BTreeSet<String> = ["config", "output", "supervisor"].map(String::from).into();
    assert_eq!(refs, want);

    // 转义引号、字节字符、`pub(crate)` 不干扰扫描；`crate :: x` 中间有空白也算
    let text = r#"let a = "x\"crate::mcp"; let b = "\\"; let q = b'"'; pub(crate) fn f() {} use crate :: doctor;"#;
    assert_eq!(crate_refs(&strip(text), 1), ["doctor"]);
    // 无法判断目标的写法算违规；子路径里的 self 不算
    assert_eq!(
        crate_refs(&strip("use crate::*; use crate::{self as c}; use crate::{*, config};"), 1),
        ["*", "self", "*", "config"]
    );
    assert_eq!(crate_refs("use crate::output::{self, Foo};", 1), ["output"]);
    // 冒号后不带空格的类型标注也算
    assert_eq!(crate_refs("fn f(x:crate::supervisor::Request, y:super::mcp::T) {}", 1), ["supervisor", "mcp"]);
}

#[test]
fn scanner_handles_super_reaching_crate_root() {
    // `src/<模块>.rs`、`src/<模块>/mod.rs`：一个 super 就到根
    assert_eq!(crate_refs("use super::mcp::list;", 1), ["mcp"]);
    // `src/<模块>/<子模块>.rs`：两个 super 才到根，一个 super 还在本模块内
    assert_eq!(
        crate_refs("use super::super::mcp; use super::budget; use super :: super :: doctor;", 2),
        ["mcp", "doctor"]
    );
    // 内联 mod 里要多退一层：`mod tests { use super::*; }` 指的还是本文件
    let text = "#[cfg(test)] mod tests { use super::*; use super::super::mcp; } use super::doctor;";
    assert_eq!(crate_refs(&strip(text), 1), ["mcp", "doctor"]);
    let src = Path::new("src");
    assert_eq!(root_depth(src, &src.join("config.rs")), 1);
    assert_eq!(root_depth(src, &src.join("output").join("mod.rs")), 1);
    assert_eq!(root_depth(src, &src.join("output").join("spill.rs")), 2);
    assert_eq!(root_depth(src, &src.join("a").join("b").join("mod.rs")), 2);
    assert_eq!(root_depth(src, &src.join("a").join("b").join("c.rs")), 3);
}

/// 列出 (模块名, 源文件)；`main.rs` 是根，不属于任何模块。
fn module_files(src: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(src).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            let mut stack = vec![path];
            while let Some(dir) = stack.pop() {
                for e in fs::read_dir(dir).unwrap() {
                    let p = e.unwrap().path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().is_some_and(|x| x == "rs") {
                        out.push((name.clone(), p));
                    }
                }
            }
        } else if path.extension().is_some_and(|x| x == "rs") && name != "main" {
            out.push((name, path));
        }
    }
    out
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// 去掉注释、字符串（含原始字符串、字节串）和字符字面量，其余原样保留。
fn strip(text: &str) -> String {
    let s: Vec<char> = text.chars().collect();
    let (mut out, mut i) = (String::new(), 0);
    let at = |i: usize| s.get(i).copied().unwrap_or('\0');
    while i < s.len() {
        let prev_ident = i > 0 && is_ident(s[i - 1]);
        if at(i) == '/' && at(i + 1) == '/' {
            while i < s.len() && s[i] != '\n' {
                i += 1;
            }
        } else if at(i) == '/' && at(i + 1) == '*' {
            let (mut depth, mut j) = (0, i);
            loop {
                if j >= s.len() {
                    break;
                } else if at(j) == '/' && at(j + 1) == '*' {
                    depth += 1;
                    j += 2;
                } else if at(j) == '*' && at(j + 1) == '/' {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
            }
            i = j;
            out.push(' ');
        } else if !prev_ident && (at(i) == 'r' || (at(i) == 'b' && at(i + 1) == 'r')) && raw_start(&s, i).is_some() {
            let (hashes, body) = raw_start(&s, i).unwrap();
            let mut j = body;
            while j < s.len() && !(s[j] == '"' && (1..=hashes).all(|k| at(j + k) == '#')) {
                j += 1;
            }
            i = j + 1 + hashes;
            out.push_str("\"\"");
        } else if at(i) == '"' {
            i += 1;
            while i < s.len() && s[i] != '"' {
                i += if s[i] == '\\' { 2 } else { 1 };
            }
            i += 1;
            out.push_str("\"\"");
        } else if at(i) == '\'' && (at(i + 1) == '\\' || at(i + 2) == '\'') {
            // 字符字面量；`'a` 这类生命周期不匹配，原样保留
            i += 1;
            while i < s.len() && s[i] != '\'' {
                i += if s[i] == '\\' { 2 } else { 1 };
            }
            i += 1;
            out.push_str("' '");
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

/// `r#*"` 或 `br#*"` 开头时返回 (井号个数, 内容起点)。
fn raw_start(s: &[char], i: usize) -> Option<(usize, usize)> {
    let mut j = if s[i] == 'b' { i + 2 } else { i + 1 };
    let start = j;
    while s.get(j) == Some(&'#') {
        j += 1;
    }
    (s.get(j) == Some(&'"')).then_some((j - start, j + 1))
}

/// 文件里要几个 `super` 才退到 crate 根：`src/a.rs`、`src/a/mod.rs` 为 1，`src/a/b.rs` 为 2，以此类推。
fn root_depth(src: &Path, path: &Path) -> usize {
    let n = path.strip_prefix(src).unwrap().components().count();
    if n > 1 && path.file_name().is_some_and(|f| f == "mod.rs") { n - 1 } else { n }
}

fn skip_ws(s: &[char], mut j: usize) -> usize {
    while j < s.len() && s[j].is_whitespace() {
        j += 1;
    }
    j
}

/// `s[i..]` 是关键字 `kw` 加 `::`（两侧可有空白）时，返回其后的位置。
fn path_head(s: &[char], i: usize, kw: &str) -> Option<usize> {
    let kw: Vec<char> = kw.chars().collect();
    if !s[i..].starts_with(&kw) || s.get(i + kw.len()).is_some_and(|&c| is_ident(c)) {
        return None;
    }
    let j = skip_ws(s, i + kw.len());
    s[j..].starts_with(&[':', ':']).then(|| skip_ws(s, j + 2))
}

/// `s[k]` 是 `{` 且前面是 `mod <名字>`（内联模块的开头）。
fn opens_inline_mod(s: &[char], k: usize) -> bool {
    let back_ws = |mut j: usize| {
        while j > 0 && s[j - 1].is_whitespace() {
            j -= 1;
        }
        j
    };
    let mut j = back_ws(k);
    let end = j;
    while j > 0 && is_ident(s[j - 1]) {
        j -= 1;
    }
    if j == end {
        return false;
    }
    let j = back_ws(j);
    j >= 3 && s[j - 3..j] == ['m', 'o', 'd'] && (j == 3 || !is_ident(s[j - 4]))
}

/// 收集指向 crate 顶层模块的名字：`crate::` 之后，或连续 `root` 个 `super::` 之后（见 `root_depth`；
/// 每进一层内联 `mod x { … }` 多要一个）。`crate::{a, b::{..}}` 取每个顶层项的第一个标识符；`*` 记为 `"*"`。
fn crate_refs(code: &str, root: usize) -> Vec<String> {
    let s: Vec<char> = code.chars().collect();
    let ident_at = |j: usize| {
        let start = skip_ws(&s, j);
        let mut j = start;
        while j < s.len() && is_ident(s[j]) {
            j += 1;
        }
        (s[start..j].iter().collect::<String>(), j)
    };
    let mut refs = Vec::new();
    // 花括号层数；各内联 mod 的模块体从哪一层开始
    let (mut braces, mut mods) = (0usize, Vec::new());
    for i in 0..s.len() {
        match s[i] {
            '{' => {
                braces += 1;
                if opens_inline_mod(&s, i) {
                    mods.push(braces);
                }
            }
            '}' => {
                if mods.last() == Some(&braces) {
                    mods.pop();
                }
                braces = braces.saturating_sub(1);
            }
            _ => {}
        }
        // 标识符中间、路径中段（前面是 `::`）不算起点
        let before: String = s[..i].iter().rev().skip_while(|c| c.is_whitespace()).take(2).collect();
        if (i > 0 && is_ident(s[i - 1])) || before == "::" {
            continue;
        }
        let supers = (0..root + mods.len()).try_fold(i, |j, _| path_head(&s, j, "super"));
        let Some(mut j) = path_head(&s, i, "crate").or(supers) else {
            continue;
        };
        if s.get(j) == Some(&'*') {
            refs.push("*".into());
            continue;
        }
        if s.get(j) != Some(&'{') {
            refs.push(ident_at(j).0);
            continue;
        }
        // 分组：第一层的每一项取首个标识符
        let mut level = 0;
        let mut expect_item = true;
        while j < s.len() {
            match s[j] {
                '{' => {
                    level += 1;
                    if level == 1 {
                        expect_item = true;
                    }
                }
                '}' => {
                    level -= 1;
                    if level == 0 {
                        break;
                    }
                }
                ',' if level == 1 => expect_item = true,
                '*' if level == 1 && expect_item => {
                    refs.push("*".into());
                    expect_item = false;
                }
                c if level == 1 && expect_item && is_ident(c) => {
                    let (name, end) = ident_at(j);
                    refs.push(name);
                    expect_item = false;
                    j = end;
                    continue;
                }
                _ => {}
            }
            j += 1;
        }
    }
    refs.retain(|r| !r.is_empty());
    refs
}
