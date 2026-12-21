//! 解码：整条 console 流增量判定编码，窗口按判定结果解码成带原始偏移的字符（spec 1.5）。

/// 输出流的编码：整条 console 流是合法 UTF-8 就按 UTF-8，否则按 GB18030。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Gb18030,
}

/// 增量校验 UTF-8，只占常量内存。末尾残缺的多字节字符是否算非法，由 `encoding` 按流是否完整决定。
#[derive(Debug, Clone, Default)]
pub struct Utf8Check {
    invalid: bool,
    /// 当前字符还差几个延续字节。
    need: u8,
    /// 下一个延续字节的合法范围（第二个字节的范围因首字节而异，之后恢复为 0x80–0xBF）。
    lo: u8,
    hi: u8,
}

impl Utf8Check {
    pub fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.invalid {
                return;
            }
            if self.need > 0 {
                if b < self.lo || b > self.hi {
                    self.invalid = true;
                }
                self.need -= 1;
                (self.lo, self.hi) = (0x80, 0xBF);
                continue;
            }
            (self.need, self.lo, self.hi) = match b {
                0x00..=0x7F => (0, 0x80, 0xBF),
                0xC2..=0xDF => (1, 0x80, 0xBF),
                0xE0 => (2, 0xA0, 0xBF),
                0xED => (2, 0x80, 0x9F),
                0xE1..=0xEF => (2, 0x80, 0xBF),
                0xF0 => (3, 0x90, 0xBF),
                0xF4 => (3, 0x80, 0x8F),
                0xF1..=0xF3 => (3, 0x80, 0xBF),
                _ => {
                    self.invalid = true;
                    return;
                }
            };
        }
    }

    /// `complete`：流是正常读到 EOF 的（不是超时等被主动截断）。完整的流末尾还差延续字节，说明它不是 UTF-8。
    pub fn encoding(&self, complete: bool) -> Encoding {
        if self.invalid || (complete && self.need > 0) { Encoding::Gb18030 } else { Encoding::Utf8 }
    }
}

/// 解码后的一个字符，`at` 是它在原始输出流里的起始字节偏移。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unit {
    pub ch: char,
    pub at: u64,
}

/// 一段原始字节的解码结果。`end` 是解码内容在原始流里的结束偏移（末尾残缺的字节不算在内）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decoded {
    pub units: Vec<Unit>,
    pub end: u64,
}

impl Decoded {
    pub fn text(&self) -> String {
        self.units.iter().map(|u| u.ch).collect()
    }
}

/// 把 `bytes`（在原始流里从 `base` 开始）按 `enc` 解码；非法字节换成 U+FFFD，末尾残缺的多字节字符丢弃。
/// 逐字节喂给增量解码器且从不 flush：哪个字节让解码器吐出字符，字符就结束在哪里，由此得到原始偏移。
pub fn decode(bytes: &[u8], base: u64, enc: Encoding) -> Decoded {
    let codec = match enc {
        Encoding::Utf8 => encoding_rs::UTF_8,
        Encoding::Gb18030 => encoding_rs::GB18030,
    };
    let mut dec = codec.new_decoder_without_bom_handling();
    let mut units = Vec::with_capacity(bytes.len());
    let mut buf = String::with_capacity(16);
    let mut start = base;
    for (i, b) in bytes.iter().enumerate() {
        buf.clear();
        let _ = dec.decode_to_string(std::slice::from_ref(b), &mut buf, false);
        if buf.is_empty() {
            continue;
        }
        for ch in buf.chars() {
            units.push(Unit { ch, at: start });
        }
        start = base + i as u64 + 1;
    }
    Decoded { units, end: start }
}

/// 尾部滚动窗口的起点重新对齐，返回要跳过的字节数。
/// UTF-8 跳过开头的延续字节；GB18030 从第一个换行之后开始，没有换行就从第一个小于 0x30 的字节之后开始，
/// 都没有就从头开始（spec 1.5）。
pub fn tail_start(bytes: &[u8], enc: Encoding) -> usize {
    match enc {
        Encoding::Utf8 => bytes.iter().take_while(|&&b| b & 0xC0 == 0x80).count(),
        Encoding::Gb18030 => {
            bytes.iter().position(|&b| b == b'\n').or_else(|| bytes.iter().position(|&b| b < 0x30)).map_or(0, |i| i + 1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gbk(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }
    const ZHONG: &[u8] = &[0xD6, 0xD0]; // 中
    const WEN: &[u8] = &[0xCE, 0xC4]; // 文

    fn realigned(window: &[u8], enc: Encoding) -> String {
        decode(&window[tail_start(window, enc)..], 0, enc).text()
    }

    #[test]
    fn decode_keeps_raw_offsets_and_drops_incomplete_tail() {
        let d = decode(&gbk(&[b"a", ZHONG, b"b", &[0xCE]]), 10, Encoding::Gb18030);
        let at: Vec<(char, u64)> = d.units.iter().map(|u| (u.ch, u.at)).collect();
        assert_eq!(at, vec![('a', 10), ('中', 11), ('b', 13)]);
        assert_eq!(d.end, 14);
        let d = decode(&[0xE4, 0xB8, 0xAD, b'x', 0xE6, 0x96], 0, Encoding::Utf8);
        assert_eq!((d.text().as_str(), d.end), ("中x", 4));
        // UTF-8 模式下的非法字节按 U+FFFD 处理
        assert_eq!(decode(&[b'a', 0xFF, b'b'], 0, Encoding::Utf8).text(), "a\u{FFFD}b");
    }

    #[test]
    fn utf8_tail_window_from_half_char_is_not_misjudged_and_skips_continuations() {
        let stream = "前缀中文结尾 ok".as_bytes();
        let mut c = Utf8Check::default();
        c.push(stream);
        assert_eq!(c.encoding(true), Encoding::Utf8);
        let window = &stream[4..]; // 从“缀”的第二个字节切入
        assert_eq!(tail_start(window, Encoding::Utf8), 2);
        assert_eq!(realigned(window, Encoding::Utf8), "中文结尾 ok");
    }

    #[test]
    fn gb18030_tail_window_starts_after_first_newline() {
        let stream = gbk(&[ZHONG, WEN, b" x\n", ZHONG, WEN, ZHONG, WEN, ZHONG, WEN]);
        assert_eq!(realigned(&stream[1..], Encoding::Gb18030), "中文中文中文");
    }

    #[test]
    fn gb18030_tail_window_without_newline_starts_after_first_byte_below_0x30() {
        // 0x81 0x30 0x81 0x30 是一个四字节字符（U+0080），其中的数字字节 0x30 不能当作同步点
        let stream = gbk(&[&[0x81, 0x30, 0x81, 0x30], ZHONG, b",", WEN, ZHONG, b"ok"]);
        assert_eq!(realigned(&stream[1..], Encoding::Gb18030), "文中ok");
    }

    #[test]
    fn gb18030_tail_window_without_any_sync_byte_decodes_from_start() {
        let stream = gbk(&[ZHONG, WEN, ZHONG]);
        assert_eq!(tail_start(&stream[2..], Encoding::Gb18030), 0);
        assert_eq!(realigned(&stream[2..], Encoding::Gb18030), "文中");
    }

    fn check(chunks: &[&[u8]]) -> Encoding {
        let mut c = Utf8Check::default();
        for ch in chunks {
            c.push(ch);
        }
        c.encoding(true)
    }

    #[test]
    fn utf8_check_is_incremental_across_chunk_splits() {
        let s = "中文 abc ✓ 😀".as_bytes();
        for i in 0..=s.len() {
            assert_eq!(check(&[&s[..i], &s[i..]]), Encoding::Utf8, "split at {i}");
        }
        // 一个字节一块
        let bytes: Vec<&[u8]> = s.chunks(1).collect();
        assert_eq!(check(&bytes), Encoding::Utf8);
    }

    #[test]
    fn utf8_check_rejects_gbk_overlong_and_surrogates() {
        assert_eq!(check(&[&[0xD6, 0xD0, 0xCE, 0xC4]]), Encoding::Gb18030); // GBK“中文”
        assert_eq!(check(&[b"ok", &[0xC0, 0x80]]), Encoding::Gb18030); // 过长编码
        assert_eq!(check(&[&[0xED, 0xA0], &[0x80]]), Encoding::Gb18030); // 代理项
        assert_eq!(check(&[&[0xF4, 0x90, 0x80, 0x80]]), Encoding::Gb18030); // 超出 U+10FFFF
        assert_eq!(check(&[&[0xE4, 0xB8], b"a"]), Encoding::Gb18030); // 残缺字符后面又来了 ASCII
    }

    #[test]
    fn incomplete_char_at_end_is_ignored_only_when_the_stream_was_cut() {
        let mut c = Utf8Check::default();
        c.push("中".as_bytes());
        c.push(&[0xE6, 0x96]);
        assert_eq!(c.encoding(false), Encoding::Utf8); // 超时等主动截断：可能切在字符中间
        assert_eq!(c.encoding(true), Encoding::Gb18030); // 正常读到 EOF：不是 UTF-8
    }
}
