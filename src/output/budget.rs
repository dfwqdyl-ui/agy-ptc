//! 预算（spec 1.5、2）：返回文本按 UTF-8 字节计，裁剪说明和全部标记行都计入 `max_output_bytes`。
//! 超出时在字符边界上保留头尾，中间独占一行写截断标记；错误消息按剩余预算截断。

use super::collect::View;

/// 追加在输出后面的一个标记行。`truncatable` 只用于 `[error] ...`：消息本身可能很长，按剩余预算截断。
#[derive(Debug, Clone)]
pub struct Marker {
    pub text: String,
    pub truncatable: bool,
}

impl Marker {
    pub fn fixed(text: impl Into<String>) -> Self {
        Marker { text: text.into(), truncatable: false }
    }
    pub fn error(msg: &str) -> Self {
        Marker { text: format!("[error] {msg}"), truncatable: true }
    }
}

pub const NO_OUTPUT: &str = "(no output)";

/// 截断标记。`note` 是追加在行数后面的附注（`：落盘路径`、`；spill truncated ...` 等），可为空。
pub fn truncated_marker(omitted: u64, total: u64, lines: u64, note: &str) -> String {
    format!("[truncated: 省略 {omitted} 字节；完整输出 {total} 字节 / {lines} 行{note}]")
}

/// 截断标记的附注：落盘路径和其余附注（如落盘截断说明）。
#[derive(Debug, Default)]
pub struct Note {
    pub path: Option<String>,
    pub extras: Vec<String>,
}

impl Note {
    /// 带不带路径、带前几条其余附注，拼成 `：路径；附注...`。
    fn render(&self, with_path: bool, extras: usize) -> String {
        let mut s = String::new();
        if let Some(p) = self.path.as_ref().filter(|_| with_path) {
            s.push('：');
            s.push_str(p);
        }
        for e in &self.extras[..extras] {
            s.push('；');
            s.push_str(e);
        }
        s
    }
}

/// 组装结果。`truncated`：做了头尾裁剪（附注被取用过）；`path_shown`：截断标记里写进了落盘路径；
/// `error_truncated`：错误消息自身被按剩余预算截断。
pub struct Composed {
    pub text: String,
    pub truncated: bool,
    pub path_shown: bool,
    pub error_truncated: bool,
}

/// 组装返回文本，UTF-8 字节数不超过 `budget`。`total`、`lines` 是原始输出流的统计。
/// `note` 只在需要截断时调用一次（调用方借此补写或保留落盘文件），返回截断标记的附注；没被调用说明原样放得下。
/// 放不放得下的判定与附注无关。
pub fn compose(
    view: &View,
    total: u64,
    lines: u64,
    markers: &[Marker],
    budget: usize,
    note: impl FnOnce() -> Note,
) -> Composed {
    let whole = |text, error_truncated| Composed { text, truncated: false, path_shown: false, error_truncated };
    let texts = |err: Option<&str>| -> Vec<String> {
        markers
            .iter()
            .map(|m| if m.truncatable { err.unwrap_or(&m.text).to_string() } else { m.text.clone() })
            .collect()
    };
    let full_body = match view {
        View::Full(d) => Some(d.text()),
        View::Split { .. } => None,
    };
    if let Some(body) = &full_body {
        let s = assemble(body.clone(), None, &texts(None));
        if s.len() <= budget {
            return whole(s, false);
        }
    }
    // 每个标记最多多占一个换行
    let fixed: usize = markers.iter().filter(|m| !m.truncatable).map(|m| m.text.len() + 1).sum();
    let rest = budget.saturating_sub(fixed);
    let body_len = full_body.as_ref().map_or(usize::MAX, |b| b.len());
    // 有输出时错误消息至少能用剩余预算的一半，输出放得下时把剩下的都给它
    let err_msg = markers.iter().find(|m| m.truncatable).map(|m| m.text.as_str());
    let err_cap = if body_len == 0 { rest } else { (rest / 2).max(rest.saturating_sub(body_len.saturating_add(1))) };
    let err = err_msg.map(|m| cut_error(m, err_cap.saturating_sub(1)));
    let err_cut = |e: &Option<String>| err_msg.is_some_and(|m| e.as_ref().is_some_and(|c| c.len() < m.len()));
    let avail = rest.saturating_sub(err.as_ref().map_or(0, |e| e.len() + 1));
    if let Some(body) = full_body.filter(|b| b.is_empty() || b.len() < avail) {
        return whole(guard(assemble(body, None, &texts(err.as_deref())), budget), err_cut(&err));
    }

    // 头尾裁剪：截断标记前后各一个换行，省略字节数的位数按总字节数预留。标记优先于错误消息和预览，
    // 落盘路径又优先于其余附注：放不下时先从后往前丢其余附注，路径必须完整；路径单独也放不下（极端的临时目录）
    // 时不带路径，由调用方删掉落盘文件。
    let full = note();
    let reserve = |note: &str| truncated_marker(total, total, lines, note).len() + 3;
    let n = full.extras.len();
    let with_path = (0..=n).rev().map(|k| full.render(true, k)).find(|s| reserve(s) <= rest);
    let path_shown = with_path.is_some() && full.path.is_some();
    let note = with_path
        .or_else(|| (0..=n).rev().map(|k| full.render(false, k)).find(|s| reserve(s) <= rest))
        .unwrap_or_default();
    let marker_room = reserve(&note);
    let err = err_msg.map(|m| cut_error(m, err_cap.min(rest.saturating_sub(marker_room)).saturating_sub(1)));
    let avail = rest.saturating_sub(err.as_ref().map_or(0, |e| e.len() + 1)).saturating_sub(marker_room);
    let head_cap = avail / 2;
    let (head_units, tail_units, head_end) = match view {
        View::Full(d) => (&d.units[..], &d.units[..], d.end),
        View::Split { head, tail } => (&head.units[..], &tail.units[..], head.end),
    };
    let (mut h, hb) = take_front(head_units, head_cap);
    let tail_units = match view {
        View::Full(_) => &tail_units[h..],
        View::Split { .. } => tail_units,
    };
    let (t, tb) = take_back(tail_units, avail - hb);
    if matches!(view, View::Split { .. }) && tb < avail - head_cap {
        // 尾部内容不够：把剩下的预算还给头部
        h = take_front(head_units, avail - tb).0;
    }
    let head_cov = head_units.get(h).map_or(head_end, |u| u.at);
    let tail_cov = if t > 0 { total - tail_units[tail_units.len() - t].at } else { 0 };
    let omitted = total.saturating_sub(head_cov + tail_cov);
    let head: String = head_units[..h].iter().map(|u| u.ch).collect();
    let tail: String = tail_units[tail_units.len() - t..].iter().map(|u| u.ch).collect();
    let marker = truncated_marker(omitted, total, lines, &note);
    let text = guard(assemble(head, Some((marker, tail)), &texts(err.as_deref())), budget);
    Composed { text, truncated: true, path_shown, error_truncated: err_cut(&err) }
}

/// 从前面取字符，UTF-8 字节数不超过 `cap`，返回（字符数，字节数）。
fn take_front(units: &[super::decode::Unit], cap: usize) -> (usize, usize) {
    let mut bytes = 0;
    let n = units
        .iter()
        .take_while(|u| {
            bytes + u.ch.len_utf8() <= cap && {
                bytes += u.ch.len_utf8();
                true
            }
        })
        .count();
    (n, bytes)
}

fn take_back(units: &[super::decode::Unit], cap: usize) -> (usize, usize) {
    let mut bytes = 0;
    let n = units
        .iter()
        .rev()
        .take_while(|u| {
            bytes + u.ch.len_utf8() <= cap && {
                bytes += u.ch.len_utf8();
                true
            }
        })
        .count();
    (n, bytes)
}

/// 输出 +（截断标记 + 尾部）+ 标记行，每个标记独占一行。
fn assemble(head: String, truncated: Option<(String, String)>, markers: &[String]) -> String {
    let mut s = head;
    if let Some((marker, tail)) = truncated {
        push_marker(&mut s, &marker);
        s.push('\n');
        s.push_str(&tail);
    }
    for m in markers {
        push_marker(&mut s, m);
    }
    if s.is_empty() { NO_OUTPUT.to_string() } else { s }
}

/// 兜底：按预算估算有余量，正常不会触发。
fn guard(s: String, budget: usize) -> String {
    debug_assert!(s.len() <= budget, "{} > {budget}", s.len());
    if s.len() <= budget { s } else { cut(&s, budget).to_string() }
}

/// 在字符边界上截到不超过 `max` 字节。
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

/// 错误消息末尾的行号后缀 `（第 L 行）` 的两段：拼接（`push_line`）和解析（`line_suffix`）共用。
const LINE_OPEN: &str = "（第 ";
const LINE_CLOSE: &str = " 行）";

/// 不可恢复故障附加的原生回退提示后缀：`output::render` 拼接与 `cut_error` 保尾共用。
pub(super) const FALLBACK_SUFFIX: &str = "; fallback: use native run_command";

/// 在错误消息末尾接上行号后缀 `（第 L 行）`；截断时 `cut_error` 会保住它。
pub fn push_line(msg: &mut String, line: u64) {
    msg.push_str(&format!("{LINE_OPEN}{line}{LINE_CLOSE}"));
}

/// 截断错误消息：末尾的行号后缀 `（第 L 行）`（以及紧贴其前或行尾的回退提示）放得下时保留，
/// 预算放不下二者时退化为优先保行号，且保留 `[error] ` 标记头不被截残；
/// 多行消息若首行已超预算则按单行规则裁剪首行，若首行未超预算则从尾部裁剪后续诊断行。
fn cut_error(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    if let Some((first_line, _)) = s.split_once('\n') {
        return if first_line.len() <= max { cut(s, max).to_string() } else { cut_error(first_line, max) };
    }
    let min_head = if s.starts_with("[error] ") { "[error] ".len() } else { 0 };
    let line_suf = line_suffix(s).unwrap_or("");
    let before_line = &s[..s.len() - line_suf.len()];
    let with_fallback = before_line.ends_with(FALLBACK_SUFFIX).then(|| &s[before_line.len() - FALLBACK_SUFFIX.len()..]);
    let keep = with_fallback
        .filter(|t| min_head + t.len() <= max)
        .or_else(|| (min_head + line_suf.len() <= max).then_some(line_suf))
        .unwrap_or("");
    format!("{}{keep}", cut(&s[..s.len() - keep.len()], max - keep.len()))
}

pub(super) fn line_suffix(s: &str) -> Option<&str> {
    let t = &s[s.rfind(LINE_OPEN)?..];
    let n = t.strip_prefix(LINE_OPEN)?.strip_suffix(LINE_CLOSE)?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(t)
}

/// 标记行独占一行：前面没有换行就补一个。
pub fn push_marker(text: &mut String, marker: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(marker);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::collect::Collector;

    fn collect(console: &[u8]) -> Collector {
        let mut c = Collector::default();
        c.push(console);
        c
    }

    fn render(c: &Collector, markers: &[Marker], budget: usize) -> String {
        compose(&c.view(), c.total(), c.lines(), markers, budget, Note::default).text
    }

    /// 拆出“头部、标记、尾部”。头部末尾为了让标记独占一行补的换行不算在头部里（`orig` 用来判断是不是补的）。
    fn parts<'a>(s: &'a str, orig: &str) -> (&'a str, &'a str, &'a str) {
        let i = s.find("[truncated: ").expect("no truncated marker");
        let j = i + s[i..].find('\n').unwrap();
        let head = &s[..i];
        let head = if orig.starts_with(head) { head } else { &head[..head.len() - 1] };
        (head, &s[i..j], &s[j + 1..])
    }

    fn numbered(n: usize) -> String {
        (0..n).map(|i| format!("line {i:05}\n")).collect()
    }

    #[test]
    fn output_within_budget_is_returned_as_is() {
        let c = collect(b"hello\n");
        assert_eq!(render(&c, &[], 8800), "hello\n");
        assert_eq!(
            render(&c, &[Marker::fixed("[clamped: max_output_bytes=512]")], 512),
            "hello\n[clamped: max_output_bytes=512]"
        );
        assert_eq!(render(&collect(b""), &[], 512), NO_OUTPUT);
        assert_eq!(render(&collect(b""), &[Marker::fixed("[exit 2]")], 512), "[exit 2]");
    }

    #[test]
    fn over_budget_keeps_head_and_tail_and_counts_omitted_raw_bytes() {
        let s = numbered(2000); // 22000 字节
        let c = collect(s.as_bytes());
        let out = render(&c, &[], 1000);
        assert!(out.len() <= 1000, "{}", out.len());
        let (head, marker, tail) = parts(&out, &s);
        assert!(head.starts_with("line 00000\n") && tail.ends_with("line 01999\n"));
        assert!(s.starts_with(head) && s.ends_with(tail));
        assert!(head.len() > 300 && tail.len() > 300, "头尾都要分到预算: {} {}", head.len(), tail.len());
        let omitted = 22000 - head.len() - tail.len();
        assert_eq!(marker, format!("[truncated: 省略 {omitted} 字节；完整输出 22000 字节 / 2000 行]"));
    }

    #[test]
    fn markers_follow_the_output_and_count_toward_budget() {
        let c = collect(numbered(2000).as_bytes());
        let ms = [Marker::fixed("[timeout after 2.5s]"), Marker::fixed("[clamped: timeout_ms=1000]")];
        let out = render(&c, &ms, 512);
        assert!(out.len() <= 512, "{}", out.len());
        assert!(out.ends_with("line 01999\n[timeout after 2.5s]\n[clamped: timeout_ms=1000]"), "{out}");
    }

    #[test]
    fn gbk_output_that_grows_when_decoded_is_trimmed_on_char_boundaries() {
        // 5000 字节 GBK（2500 个“中”）解码后是 7500 字节 UTF-8
        let raw: Vec<u8> = [0xD6, 0xD0].repeat(2500);
        let c = collect(&raw);
        let out = render(&c, &[], 4000);
        assert!(out.len() <= 4000);
        let (head, _, tail) = parts(&out, &"中".repeat(2500));
        assert!(head.chars().all(|ch| ch == '中') && tail.chars().all(|ch| ch == '中'));
        assert!(out.contains("完整输出 5000 字节 / 1 行"));
    }

    #[test]
    fn error_message_is_cut_to_remaining_budget() {
        let msg = "失败原因".repeat(3000);
        let out = render(&collect(b""), &[Marker::error(&msg)], 600);
        assert!(out.len() <= 600 && out.starts_with("[error] 失败原因"), "{}", out.len());
        // 有输出时错误消息至少保留一半预算，输出也保留头尾
        let c = collect(numbered(2000).as_bytes());
        let out = render(&c, &[Marker::error(&msg), Marker::fixed("[clamped: timeout_ms=1000]")], 1000);
        assert!(out.len() <= 1000, "{}", out.len());
        assert!(out.starts_with("line 00000\n") && out.contains("line 01999\n[error] 失败原因"), "{out}");
        assert!(out.ends_with("\n[clamped: timeout_ms=1000]"));
    }

    #[test]
    fn total_length_never_exceeds_budget() {
        let ascii = numbered(3000);
        let zh = "中文输出，带标点。\n".repeat(3000);
        let gbk: Vec<u8> = [&[0xD6, 0xD0, 0xCE, 0xC4][..], b" 1\n"].concat().repeat(20000);
        let inputs: [(&[u8], bool); 4] =
            [(ascii.as_bytes(), true), (zh.as_bytes(), true), (&gbk, true), (&[0xFF; 30000], false)];
        let err = "e".repeat(50_000);
        let marker_sets: Vec<Vec<Marker>> = vec![
            vec![],
            vec![
                Marker::fixed("[timeout after 170s]"),
                Marker::fixed("[clamped: timeout_ms=170000]"),
                Marker::fixed("[clamped: max_output_bytes=512]"),
            ],
            vec![
                Marker::error(&err),
                Marker::fixed("[clamped: timeout_ms=170000]"),
                Marker::fixed("[clamped: max_output_bytes=512]"),
            ],
        ];
        // 附注：无；落盘路径（长临时目录）加两个截断说明
        let long_path = format!(r"E:\{}\spill\0123456789abcdef0123456789abcdef.txt", "很长的临时目录".repeat(8));
        let extras = ["spill truncated at 32 MiB，落盘文件 33554432 字节".to_string(), "另一条附注".to_string()];
        let notes = [Note::default(), Note { path: Some(long_path.clone()), extras: extras.to_vec() }];
        for budget in [512, 513, 700, 1000, 4096, 8800, 9999, 10000] {
            for (input, clean_input) in &inputs {
                let c = collect(input);
                for (ms, note) in marker_sets.iter().flat_map(|ms| notes.iter().map(move |n| (ms, n))) {
                    let take = || Note { path: note.path.clone(), extras: note.extras.clone() };
                    let r = compose(&c.view(), c.total(), c.lines(), ms, budget, take);
                    let out = r.text;
                    assert!(out.len() <= budget, "budget {budget}: {}", out.len());
                    let full = note.render(true, note.extras.len());
                    assert!(out.contains(&format!("行{full}]")), "budget {budget}: 截断标记要带上完整附注");
                    assert_eq!(r.path_shown, note.path.is_some(), "budget {budget}");
                    if *clean_input {
                        assert!(!out.contains('\u{FFFD}'), "budget {budget}");
                    }
                    for m in ms.iter().filter(|m| !m.truncatable) {
                        assert!(out.contains(&m.text), "budget {budget}: missing {}", m.text);
                    }
                }
            }
        }
    }

    #[test]
    fn spill_path_has_priority_over_other_notes_and_is_dropped_only_when_it_cannot_fit() {
        let c = collect(numbered(2000).as_bytes());
        let extra = "spill truncated at 32 MiB，落盘文件 33554432 字节".to_string();
        let run = |path_len: usize| {
            let path = "p".repeat(path_len);
            let note = || Note { path: Some(path.clone()), extras: vec![extra.clone()] };
            (path.clone(), compose(&c.view(), c.total(), c.lines(), &[], 512, note))
        };
        // 路径加附注放不下、路径单独放得下：丢附注，保留完整路径
        let (path, r) = run(400);
        assert!(r.text.len() <= 512 && r.path_shown, "{}", r.text);
        assert!(r.text.contains(&format!("：{path}]")), "{}", r.text);
        // 路径单独也放不下：不带路径，告诉调用方
        let (path, r) = run(500);
        assert!(r.text.len() <= 512 && !r.path_shown && !r.text.contains(&path), "{}", r.text);
    }

    /// 拼出来的行号后缀一定能被解析回去；截断时保住它，截掉的是前面的消息。
    #[test]
    fn line_suffix_round_trip() {
        let mut msg = "boom ".repeat(10);
        push_line(&mut msg, 42);
        assert_eq!(line_suffix(&msg), Some("（第 42 行）"));
        let cut = cut_error(&msg, 30);
        assert!(cut.ends_with("（第 42 行）") && cut.len() <= 30, "{cut:?}");
        assert_eq!(line_suffix("boom"), None);
    }

    #[test]
    fn cut_error_preserves_fallback_suffix_and_line_number() {
        // 长单行带回退提示与行号：预算足够时两者都保留
        let mut single = "x".repeat(600);
        single.push_str(FALLBACK_SUFFIX);
        push_line(&mut single, 12);
        let cut_both = cut_error(&single, 512);
        assert!(cut_both.len() <= 512, "{}", cut_both.len());
        assert!(cut_both.ends_with(&format!("{FALLBACK_SUFFIX}（第 12 行）")), "{cut_both:?}");

        // 预算极小放不下二者但放得下行号：退化为优先保行号，不 panic
        let line_only_cap = "（第 12 行）".len() + 5;
        let cut_line = cut_error(&single, line_only_cap);
        assert!(cut_line.len() <= line_only_cap && cut_line.ends_with("（第 12 行）"), "{cut_line:?}");

        // 长单行仅带回退提示（无行号）：放得下时保留回退提示
        let no_line = format!("{}{FALLBACK_SUFFIX}", "y".repeat(600));
        let cut_fb = cut_error(&no_line, 512);
        assert!(cut_fb.len() <= 512 && cut_fb.ends_with(FALLBACK_SUFFIX), "{cut_fb:?}");

        // 长多行带 \n<stderr>：首行未超预算时首行回退提示得以保留
        let multi = format!("runtime exited{FALLBACK_SUFFIX}\n{}", "stderr detail\n".repeat(100));
        let cut_multi = cut_error(&multi, 512);
        assert!(cut_multi.len() <= 512, "{}", cut_multi.len());
        let first = cut_multi.lines().next().unwrap_or("");
        assert_eq!(first, format!("runtime exited{FALLBACK_SUFFIX}"), "{cut_multi:?}");

        // 长多行且首行本身超预算：裁剪首行时仍保留首行的回退提示与行号
        let mut long_first = format!("[error] {}", "z".repeat(600));
        long_first.push_str(FALLBACK_SUFFIX);
        push_line(&mut long_first, 7);
        let multi_long_first = format!("{long_first}\nstderr line 1\nstderr line 2");
        let cut_mlf = cut_error(&multi_long_first, 512);
        assert!(cut_mlf.len() <= 512, "{}", cut_mlf.len());
        assert!(cut_mlf.starts_with("[error] "), "{cut_mlf:?}");
        assert!(cut_mlf.ends_with(&format!("{FALLBACK_SUFFIX}（第 7 行）")), "{cut_mlf:?}");

        // 极窄预算：[error] 前缀永远不被截残（预算落在 [keep.len(), keep.len() + 7] 时退化保行号或仅保头）
        let full_suffix = format!("{FALLBACK_SUFFIX}（第 7 行）");
        let tight_fb = full_suffix.len() + 4; // 放不下 "[error] " + full_suffix，但放得下 "[error] " + "（第 7 行）"
        let cut_tight_fb = cut_error(&long_first, tight_fb);
        assert!(cut_tight_fb.len() <= tight_fb, "{cut_tight_fb:?}");
        assert!(cut_tight_fb.starts_with("[error] "), "must not corrupt [error] prefix: {cut_tight_fb:?}");
        assert!(cut_tight_fb.ends_with("（第 7 行）"), "{cut_tight_fb:?}");

        let tight_line = "（第 7 行）".len() + 4; // 连 "[error] " + 行号都放不下
        let cut_tight_line = cut_error(&long_first, tight_line);
        assert!(cut_tight_line.len() <= tight_line, "{cut_tight_line:?}");
        assert!(cut_tight_line.starts_with("[error] "), "must not corrupt [error] prefix: {cut_tight_line:?}");
    }
}
