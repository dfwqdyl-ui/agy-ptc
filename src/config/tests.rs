//! 文档与常量一致性守卫：README 里的硬上限、清理阈值、并发数字，正式变量表，以及代码读取的变量都已登记。

use super::doc_facts::{assert_labeled_number, assert_number, has_labeled_number, has_number, list_section, read};
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const CONFIG_RS: &str = "src/config.rs";

#[test]
fn readme_numbers_match_constants() {
    for (doc, hour_unit) in [("README.md", "hours"), ("README.zh-CN.md", "小时")] {
        assert_number(doc, "config::HARD_CAP (src/config.rs)", &(HARD_CAP >> 20).to_string(), "MiB");
        assert_number(
            doc,
            "config::CLEANUP_AGE_SECS (src/config.rs)",
            &(CLEANUP_AGE_SECS / 3600).to_string(),
            hour_unit,
        );
    }
}

/// 断言双语 README 环境变量表里 `var` 那一行：说明单元格含上限、默认值单元格含默认值。
/// 按单元格分开找，免得默认值碰巧等于上限旁的数字。
fn assert_env_row(var: &str, (cap_name, cap): (&str, usize), (default_name, default): (&str, usize)) {
    for doc in ["README.md", "README.zh-CN.md"] {
        let readme = read(doc);
        let row = readme
            .lines()
            .find(|l| l.starts_with(&format!("| `{var}`")))
            .unwrap_or_else(|| panic!("{doc} 里没有 {var} 的表格行"));
        let cells: Vec<&str> = row.split('|').map(str::trim).collect();
        for (cell, name, value) in [(cells[2], cap_name, cap), (cells[3], default_name, default)] {
            assert!(
                has_number(cell, &value.to_string(), ""),
                "{doc} 的 {var} 表格行里找不到 {value}（常量 {name}，在 src/config.rs）：{row}"
            );
        }
    }
}

#[test]
fn readme_concurrency_row_matches_constants() {
    assert_env_row(
        MAX_CONCURRENCY,
        ("config::CONCURRENCY_CAP", CONCURRENCY_CAP),
        ("config::DEFAULT_CONCURRENCY", DEFAULT_CONCURRENCY),
    );
}

#[test]
fn readme_helper_concurrency_row_matches_constants() {
    assert_eq!((HELPER_CONCURRENCY_CAP, DEFAULT_HELPER_CONCURRENCY), (32, 8));
    assert_env_row(
        HELPER_CONCURRENCY,
        ("config::HELPER_CONCURRENCY_CAP", HELPER_CONCURRENCY_CAP),
        ("config::DEFAULT_HELPER_CONCURRENCY", DEFAULT_HELPER_CONCURRENCY),
    );
}

/// 路由规则整份进模型上下文，不超过 30 行；里面的默认命令并发数与常量一致。
#[test]
fn routing_rules_fit_30_lines_and_match_helper_concurrency() {
    const RULES: &str = "plugin/rules/AGENTS.md";
    let lines = read(RULES).lines().count();
    assert!(lines <= 30, "{RULES} 有 {lines} 行，超过 30 行");
    assert_labeled_number(
        RULES,
        "config::DEFAULT_HELPER_CONCURRENCY (src/config.rs)",
        "默认同时运行",
        &DEFAULT_HELPER_CONCURRENCY.to_string(),
        "条",
    );
}

/// 暂存小节标题的写法；隐私说明等处也提到 `store()`，不能只用 `store(` 定位。
const STASH_ANCHOR: &str = "`store(key, value)`";

/// 双语 README 里 store/load 暂存小节的（文件, [单键, 合计, 键数] 三处写法的（标签, 单位））。
const STASH_DOCS: [(&str, [(&str, &str); 3]); 2] = [
    ("README.md", [("per-key cap", "MiB"), ("combined cap", "MiB"), ("at most", "keys")]),
    ("README.zh-CN.md", [("单键上限", "MiB"), ("合计上限", "MiB"), ("最多", "个键")]),
];

/// 只在标题含 `STASH_ANCHOR` 的那一节里核对三个暂存配额；全文查会命中前面落盘文件的 `32 MiB`。
fn check_stash_quotas(doc: &str, labels: &[(&str, &str); 3]) -> Result<(), String> {
    let section = list_section(doc, STASH_ANCHOR)?;
    let quotas = [
        ("STASH_KEY_CAP", STASH_KEY_CAP >> 20),
        ("STASH_DIR_CAP", STASH_DIR_CAP >> 20),
        ("STASH_MAX_KEYS", STASH_MAX_KEYS),
    ];
    for ((name, value), (label, unit)) in quotas.into_iter().zip(labels) {
        if !has_labeled_number(section, label, &value.to_string(), unit) {
            return Err(format!("暂存小节里找不到「{label} {value} {unit}」（常量 config::{name}）"));
        }
    }
    Ok(())
}

#[test]
fn readme_stash_quotas_match_constants() {
    for (doc, labels) in &STASH_DOCS {
        check_stash_quotas(&read(doc), labels).unwrap_or_else(|e| panic!("{doc}：{e}"));
    }
}

/// 反向证明：在真实 README 上只改错暂存小节的数字、写反两个上限或删掉小节，守卫都要报错，
/// 哪怕全文别处（落盘文件上限）仍有正确的 `32 MiB`。
#[test]
fn stash_quota_guard_rejects_wrong_numbers() {
    for (doc, labels) in &STASH_DOCS {
        let text = read(doc);
        let section = list_section(&text, STASH_ANCHOR).unwrap();
        for (from, to) in [("32", "16"), ("128", "256"), ("64", "63")] {
            assert!(section.contains(from), "{doc} 的暂存小节里没有 {from}，反向用例失效了");
            let broken = text.replace(section, &section.replace(from, to));
            assert!(check_stash_quotas(&broken, labels).is_err(), "{doc}：{from} 改成 {to} 后守卫没有报错");
            if from == "32" {
                assert!(has_number(&broken, "32", "MiB"), "{doc} 里应还有落盘文件的 32 MiB，否则证明不了没被它骗过");
            }
        }
        let swapped = section.replace("128", "@").replace("32", "128").replace('@', "32");
        assert!(check_stash_quotas(&text.replace(section, &swapped), labels).is_err(), "{doc}：两个上限写反没有报错");
        assert!(check_stash_quotas(&text.replace(section, ""), labels).is_err(), "{doc}：删掉小节没有报错");
    }
}

/// `src/config.rs` 里登记的变量：(常量名, 变量名)。直接解析源码里的 `pub const X: &str = "AGY_PTC_…";`，不另抄清单。
fn registered() -> Vec<(String, String)> {
    let text = read(CONFIG_RS);
    let out: Vec<_> = text
        .lines()
        .filter_map(|l| {
            let rest = l.strip_prefix("pub const ")?;
            let (name, value) = rest.split_once(": &str = \"")?;
            let value = value.strip_suffix("\";")?;
            value.starts_with(PREFIX).then(|| (name.to_string(), value.to_string()))
        })
        .collect();
    assert!(out.len() >= 5, "没从 {CONFIG_RS} 解析出登记的变量，解析规则失效了：{out:?}");
    out
}

/// README「环境变量」里正式变量表的变量集合 = `config.rs` 里不是 `TEST_` 开头的常量的值集合。
#[test]
fn readme_env_table_matches_registered_official_vars() {
    let official: BTreeSet<String> =
        registered().into_iter().filter(|(c, _)| !c.starts_with("TEST_")).map(|(_, v)| v).collect();
    for doc in ["README.md", "README.zh-CN.md"] {
        let readme = read(doc);
        let table: BTreeSet<String> = readme
            .lines()
            .filter(|l| l.starts_with(&format!("| `{PREFIX}")))
            .map(|l| l.split('|').nth(1).unwrap().trim().trim_matches('`').to_string())
            .collect();
        assert_eq!(
            table, official,
            "{doc} 的正式环境变量表（左）与 {CONFIG_RS} 里非 TEST_ 的常量（右）不一致：新增或删除变量时两边都要改"
        );
    }
}

#[test]
fn stats_config_priority_matches_spec() {
    use std::path::PathBuf;

    let local = Some("C:\\Users\\demo\\AppData\\Local");
    let custom = Some("D:\\custom-stats");
    let test_dir = Some("E:\\test-stats");
    let temp_dir = Some("E:\\test-temp");

    // 1. AGY_PTC_STATS=0/false/off（忽略大小写和前后空白）压过一切目录覆写，但 CLI 读取不受拦截
    for off in ["0", "false", "FALSE", "off", " Off "] {
        assert_eq!(resolve_stats_write_dir(Some(off), temp_dir, test_dir, custom, local), None);
        assert_eq!(
            resolve_stats_read_dir(test_dir, custom, local),
            Some(ResolvedStatsDir { path: PathBuf::from("E:\\test-stats"), origin: StatsDirOrigin::Custom })
        );
    }

    // 2. 存在 AGY_PTC_TEST_TEMP_DIR 且未设统计目录覆写时自动关闭写盘与清理
    assert_eq!(resolve_stats_write_dir(None, temp_dir, None, None, local), None);
    // 但显式设了 AGY_PTC_STATS_DIR 或 AGY_PTC_TEST_STATS_DIR 时生效
    assert_eq!(
        resolve_stats_write_dir(None, temp_dir, None, custom, local),
        Some(ResolvedStatsDir { path: PathBuf::from("D:\\custom-stats"), origin: StatsDirOrigin::Custom })
    );
    assert_eq!(
        resolve_stats_write_dir(None, temp_dir, test_dir, custom, local),
        Some(ResolvedStatsDir { path: PathBuf::from("E:\\test-stats"), origin: StatsDirOrigin::Custom })
    );

    // 3. 目录优先级：AGY_PTC_TEST_STATS_DIR > AGY_PTC_STATS_DIR > %LOCALAPPDATA%\agy-ptc\stats
    assert_eq!(
        resolve_stats_write_dir(Some("1"), None, test_dir, custom, local),
        Some(ResolvedStatsDir { path: PathBuf::from("E:\\test-stats"), origin: StatsDirOrigin::Custom })
    );
    assert_eq!(
        resolve_stats_write_dir(None, None, None, custom, local),
        Some(ResolvedStatsDir { path: PathBuf::from("D:\\custom-stats"), origin: StatsDirOrigin::Custom })
    );
    assert_eq!(
        resolve_stats_write_dir(None, None, None, None, local),
        Some(ResolvedStatsDir {
            path: PathBuf::from("C:\\Users\\demo\\AppData\\Local").join("agy-ptc").join("stats"),
            origin: StatsDirOrigin::Default { trusted_prefix: PathBuf::from("C:\\Users\\demo\\AppData\\Local") },
        })
    );
    // 4. 三者皆不可用时返回 None
    assert_eq!(resolve_stats_write_dir(None, None, None, None, None), None);
    assert_eq!(resolve_stats_read_dir(None, None, None), None);

    // 5. AGY_PTC_STATS_CAPTURE_CONTEXT 开关解析
    for on in ["1", "true", "TRUE", "on", " On "] {
        assert!(parse_capture_context(Some(on)));
    }
    for off in [None, Some(""), Some("0"), Some("false"), Some("off"), Some("yes")] {
        assert!(!parse_capture_context(off));
    }
}

/// 代码（Rust 与 Node 运行时）里真正读取的变量都必须在 `config.rs` 登记；注释里的占位写法不算。
#[test]
fn every_variable_read_by_code_is_registered() {
    let registered: BTreeSet<String> = registered().into_iter().map(|(_, v)| v).collect();
    let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut files = 0;
    for (dir, ext, rust) in [("src", "rs", true), ("runtime/src", "cjs", false)] {
        let mut paths = Vec::new();
        collect_files(&Path::new(env!("CARGO_MANIFEST_DIR")).join(dir), ext, &mut paths);
        assert!(!paths.is_empty(), "{dir}/ 下没扫到 .{ext} 文件，扫描范围失效了");
        files += paths.len();
        for path in paths {
            let text = std::fs::read_to_string(&path).unwrap();
            let rel = path.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap().display().to_string().replace('\\', "/");
            for name in names_read(&strip_comments(&text, rust)) {
                seen.entry(name).or_default().insert(rel.clone());
            }
        }
    }
    // 防止扫描器失灵后空集通过：bootstrap.cjs 确实读 PWSH
    assert!(seen.contains_key(PWSH), "{files} 个文件里没扫到 {PWSH}（runtime/src/bootstrap.cjs 读它），扫描器失效了");
    let unregistered: Vec<String> = seen
        .iter()
        .filter(|(name, _)| !registered.contains(*name))
        .map(|(name, files)| format!("{name}（出现在 {}）", files.iter().cloned().collect::<Vec<_>>().join("、")))
        .collect();
    assert!(
        unregistered.is_empty(),
        "代码读取了没在 {CONFIG_RS} 登记的环境变量，请在那里加一个 pub const 并写清默认值：{}",
        unregistered.join("；")
    );
}

#[test]
fn scanner_ignores_comments_and_placeholders() {
    // 夹具里不能出现完整的变量名字面量，否则扫描器会扫到本文件
    let p = PREFIX;
    let rust = format!(
        "// process.env.{p}A\n/* \"{p}B\" */ let a = \"{p}C\"; let q = '\"'; let r = r#\"x // process.env.{p}D \"#; // \"{p}E\""
    );
    let want: BTreeSet<String> = ["C", "D"].map(|x| format!("{p}{x}")).into();
    assert_eq!(names_read(&strip_comments(&rust, true)), want);

    let js = format!(
        "const a = process.env.{p}X; // {p}Y\nconst b = '{p}Z'; const u = 'http://h'; /* process.env.{p}W */ const t = \"{p}V\"; typeof __{p}VERSION__; const s = `{p}U`;"
    );
    let want: BTreeSet<String> = ["X", "Z", "V"].map(|x| format!("{p}{x}")).into();
    assert_eq!(names_read(&strip_comments(&js, false)), want);
}

const PREFIX: &str = "AGY_PTC_";

fn collect_files(dir: &Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, ext, out);
        } else if path.extension().is_some_and(|e| e == ext) {
            out.push(path);
        }
    }
}

/// 去掉行注释和块注释，保留字符串。Rust 的字符字面量（`'"'`）和原始字符串（`r#"…"#`）单独处理，免得引号配对错位；
/// JS 的 `'`、`"` 字符串遇到换行就结束，免得正则字面量里的引号一路吞到文件尾。块注释不处理嵌套。
fn strip_comments(src: &str, rust: bool) -> String {
    let s: Vec<char> = src.chars().collect();
    let (mut out, mut i) = (String::new(), 0);
    while i < s.len() {
        let (c, next) = (s[i], s.get(i + 1).copied());
        if c == '/' && next == Some('/') {
            while i < s.len() && s[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < s.len() && !(s[i] == '*' && s.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if rust
            && c == 'r'
            && !(i > 0 && (s[i - 1].is_alphanumeric() || s[i - 1] == '_'))
            && raw_string_len(&s[i..]) > 0
        {
            let n = raw_string_len(&s[i..]);
            out.extend(&s[i..i + n]);
            i += n;
        } else if rust
            && c == '\''
            && (s.get(i + 2) == Some(&'\'') || (next == Some('\\') && s.get(i + 3) == Some(&'\'')))
        {
            let n = if next == Some('\\') { 4 } else { 3 };
            out.extend(&s[i..i + n]);
            i += n;
        } else if c == '"' || (!rust && (c == '\'' || c == '`')) {
            out.push(c);
            i += 1;
            while i < s.len() {
                let d = s[i];
                out.push(d);
                i += 1;
                if d == '\\' {
                    out.extend(s.get(i));
                    i += 1;
                } else if d == c || (d == '\n' && !rust && c != '`') {
                    break;
                }
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// `s` 以 `r#"…"#`（`#` 个数任意）开头时返回它的长度，否则 0。
fn raw_string_len(s: &[char]) -> usize {
    let hashes = s[1..].iter().take_while(|&&c| c == '#').count();
    if s.get(1 + hashes) != Some(&'"') {
        return 0;
    }
    let close: Vec<char> = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
    (2 + hashes..s.len()).find(|&j| s[j..].starts_with(&close)).map_or(s.len(), |j| j + close.len())
}

/// 读取形式的变量名：`process.env.AGY_PTC_X`，或整个字符串字面量 `"AGY_PTC_X"` / `'AGY_PTC_X'`。
/// 构建期注入的 `__AGY_PTC_VERSION__` 两种都不是，自然被排除。
fn names_read(text: &str) -> BTreeSet<String> {
    text.match_indices(PREFIX)
        .filter_map(|(i, _)| {
            let tail = &text[i + PREFIX.len()..];
            let len =
                tail.find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')).unwrap_or(tail.len());
            if len == 0 {
                return None;
            }
            let (before, after) = (&text[..i], &tail[len..]);
            let by_env = before.ends_with("process.env.");
            let quoted = ['"', '\''].iter().any(|&q| before.ends_with(q) && after.starts_with(q));
            (by_env || quoted).then(|| text[i..i + PREFIX.len() + len].to_string())
        })
        .collect()
}
