//! 文档与常量一致性守卫共用的小工具，只在测试里编译；放在 `config` 是因为依赖表里只有它能被所有模块引用。

use std::path::Path;

/// 读仓库里的文件（相对仓库根）。
pub fn read(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("读不到 {}：{e}", path.display()))
}

/// 带千分位的写法：8800 写成 `8,800`。
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 从以 ASCII 数字开头的切片前缀切分出一个数字 token（连续的数字与千分位逗号，去掉末尾逗号），
/// 返回 `(token, token 紧后的后缀, 整个数字/逗号连续段之后的剩余切片)`。
fn split_number_token(rest: &str) -> (&str, &str, &str) {
    let run_end = rest.find(|c: char| !(c.is_ascii_digit() || c == ',')).unwrap_or(rest.len());
    let token = rest[..run_end].trim_end_matches(',');
    (token, &rest[token.len()..], &rest[run_end..])
}

/// 校验切分出的数字 token 是否等于 `num`，且其后跳过空格、反引号、星号后紧跟 `unit`（`unit` 为空不检查）。
fn matches_number_with_unit(token: &str, after_token: &str, num: &str, unit: &str) -> bool {
    token == num && after_token.trim_start_matches([' ', '`', '*']).starts_with(unit)
}

/// 文档里是否有一个独立的数字 `num`（`8,800`、`120`），其后跳过空格、反引号、星号后紧跟 `unit`；`unit` 为空不检查。
/// 数字按连续的数字和逗号切分，所以 `1200` 不算 `120`，`512–10,000` 里有 `512` 和 `10,000`。
pub fn has_number(doc: &str, num: &str, unit: &str) -> bool {
    let mut rest = doc;
    while let Some(pos) = rest.find(|c: char| c.is_ascii_digit()) {
        let (token, after_token, next) = split_number_token(&rest[pos..]);
        if matches_number_with_unit(token, after_token, num, unit) {
            return true;
        }
        rest = next;
    }
    false
}

/// 断言 `doc_file`（相对仓库根）里有数字 `num`（其后紧跟 `unit`），失败消息指出是哪个常量、哪个文档。
pub fn assert_number(doc_file: &str, constant: &str, num: &str, unit: &str) {
    assert!(
        has_number(&read(doc_file), num, unit),
        "{doc_file} 里找不到「{}」，它应与常量 {constant} 一致：改了常量就同步改文档",
        format!("{num} {unit}").trim_end()
    );
}

/// 断言 `doc_file` 里出现 `text`（用于 `Node.js 24` 这类带前缀的写法）。
pub fn assert_contains(doc_file: &str, constant: &str, text: &str) {
    assert!(
        read(doc_file).contains(text),
        "{doc_file} 里找不到「{text}」，它应与常量 {constant} 一致：改了常量就同步改文档"
    );
}

/// 语义配对检查：文档中存在 `label`，且其后同一短语内紧邻的第一个数字 token 为 `num`（跳过空格/反引号/星号后紧跟 `unit`）。
/// 用于防止同一句里的“默认 120 秒、上限 170 秒”写反后仍通过纯数字检查。
pub fn has_labeled_number(doc: &str, label: &str, num: &str, unit: &str) -> bool {
    const MAX_GAP_CHARS: usize = 12;
    doc.match_indices(label).any(|(idx, _)| {
        let after = &doc[idx + label.len()..];
        let mut gap_chars = 0usize;
        let mut num_start = None;
        for (i, c) in after.char_indices() {
            if c.is_ascii_digit() {
                num_start = Some(i);
                break;
            }
            if matches!(
                c,
                '\n' | '\r' | '、' | '，' | '；' | '。' | '（' | '）' | '(' | ')' | '[' | ']' | ',' | ';' | '|'
            ) {
                return false;
            }
            gap_chars += 1;
            if gap_chars > MAX_GAP_CHARS {
                return false;
            }
        }
        let Some(start) = num_start else {
            return false;
        };
        let (token, after_token, _) = split_number_token(&after[start..]);
        matches_number_with_unit(token, after_token, num, unit)
    })
}

/// 断言 `doc_file`（相对仓库根）里有与 `label` 语义紧邻配对的数字 `num`（其后紧跟 `unit`）。
pub fn assert_labeled_number(doc_file: &str, constant: &str, label: &str, num: &str, unit: &str) {
    assert!(
        has_labeled_number(&read(doc_file), label, num, unit),
        "{doc_file} 里找不到与「{label}」紧邻配对的「{}」，它应与常量 {constant} 一致：改了常量就同步改文档，且勿把默认值与上限写反",
        format!("{num} {unit}").trim_end()
    );
}

/// 取出首行含 `anchor` 的顶层列表项（`- ` 开头的一行，加上其后缩进的各行）；没有或不止一个时返回错误。
/// 用于只在某一小节里核对数字，免得命中文档别处的同一个数字。
pub fn list_section<'a>(doc: &'a str, anchor: &str) -> Result<&'a str, String> {
    let mut found = Vec::new();
    let mut current: Option<(usize, bool)> = None;
    let mut pos = 0;
    // 末尾补一个空行，让最后一项也能收尾
    for line in doc.split_inclusive('\n').chain([""]) {
        if !line.starts_with(' ') {
            if let Some((start, true)) = current {
                found.push(&doc[start..pos]);
            }
            current = line.starts_with("- ").then(|| (pos, line.contains(anchor)));
        }
        pos += line.len();
    }
    match found[..] {
        [section] => Ok(section),
        _ => Err(format!("首行含「{anchor}」的列表项应恰好有一个，实际 {} 个", found.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::{has_labeled_number, list_section};

    #[test]
    fn list_section_takes_one_item_with_its_nested_lines() {
        let doc = "- a\n  - x 32\n- b store(\n  - y 64\n\ntext store(\n- c\n";
        assert_eq!(list_section(doc, "store("), Ok("- b store(\n  - y 64\n"));
        assert_eq!(list_section(doc, "c"), Ok("- c\n"));
        // 缩进行里的锚点不算；没有或有多个时报错，不能悄悄通过
        assert!(list_section(doc, "y").is_err());
        assert!(list_section("- b store(\n- c store(", "store(").is_err());
    }

    #[test]
    fn labeled_number_matches_readme_and_agents_phrasing() {
        let readme = "- 单次调用默认超时 `120` 秒（硬上限 `170` 秒）。";
        assert!(has_labeled_number(readme, "默认", "120", "秒"));
        assert!(has_labeled_number(readme, "上限", "170", "秒"));

        let agents = "- `run` 与 `run_code` 默认超时 120 秒、硬上限 170 秒（含排队时间）。";
        assert!(has_labeled_number(agents, "默认", "120", "秒"));
        assert!(has_labeled_number(agents, "上限", "170", "秒"));

        let with_colon = "默认超时：`120 秒`；硬上限：`170 秒`";
        assert!(has_labeled_number(with_colon, "默认", "120", "秒"));
        assert!(has_labeled_number(with_colon, "上限", "170", "秒"));
    }

    #[test]
    fn labeled_number_rejects_swapped_default_and_cap() {
        let swapped_readme = "- 单次调用默认超时 `170` 秒（硬上限 `120` 秒）。";
        assert!(!has_labeled_number(swapped_readme, "默认", "120", "秒"));
        assert!(!has_labeled_number(swapped_readme, "上限", "170", "秒"));

        let swapped_agents = "- `run` 与 `run_code` 默认超时 170 秒、硬上限 120 秒（含排队时间）。";
        assert!(!has_labeled_number(swapped_agents, "默认", "120", "秒"));
        assert!(!has_labeled_number(swapped_agents, "上限", "170", "秒"));

        let swapped_order = "上限 120 秒，默认 170 秒";
        assert!(!has_labeled_number(swapped_order, "默认", "120", "秒"));
        assert!(!has_labeled_number(swapped_order, "上限", "170", "秒"));
    }

    #[test]
    fn labeled_number_rejects_cross_clause_wrong_unit_or_partial_digits() {
        assert!(!has_labeled_number("默认（略）120 秒", "默认", "120", "秒"));
        assert!(!has_labeled_number("默认超时\n120 秒", "默认", "120", "秒"));
        assert!(!has_labeled_number("默认超时，另见 120 秒", "默认", "120", "秒"));
        assert!(!has_labeled_number("默认超时 1200 秒", "默认", "120", "秒"));
        assert!(!has_labeled_number("默认超时 120 ms", "默认", "120", "秒"));
        // 前面有不相关的“默认”，不阻止匹配后续真正紧邻的“默认超时 120 秒”
        assert!(has_labeled_number("默认模式不落盘；默认超时 120 秒", "默认", "120", "秒"));
    }
}
