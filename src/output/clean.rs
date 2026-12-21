//! 无损清洗（spec 1.5）：去掉 ANSI CSI 和 OSC 序列，折叠 `\r` 覆盖行，保留 `\r\n`。只用于 console 部分。

use super::decode::Unit;

/// 清洗解码后的字符序列，保留每个字符的原始偏移。末尾没结束的转义序列丢弃。
pub fn clean(units: &[Unit]) -> Vec<Unit> {
    let mut out: Vec<Unit> = Vec::with_capacity(units.len());
    // 当前行在 out 里的起点；遇到单独的 \r 后，下一个内容字符到来时把当前行清掉
    let mut line_start = 0;
    let mut pending_cr = false;
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        match u.ch {
            '\x1b' => match units.get(i + 1).map(|n| n.ch) {
                Some('[') => {
                    // CSI：参数字节 0x30–0x3F、中间字节 0x20–0x2F，以 0x40–0x7E 结束；遇到其他字符就放弃这个序列
                    i += 2;
                    while let Some(n) = units.get(i) {
                        i += 1;
                        match n.ch {
                            '\x20'..='\x3f' => {}
                            '\x40'..='\x7e' => break,
                            _ => {
                                i -= 1;
                                break;
                            }
                        }
                    }
                    continue;
                }
                Some(']') => {
                    // OSC：以 BEL 或 ESC \ 结束
                    i += 2;
                    while let Some(n) = units.get(i) {
                        i += 1;
                        if n.ch == '\x07' {
                            break;
                        }
                        if n.ch == '\x1b' && units.get(i).is_some_and(|m| m.ch == '\\') {
                            i += 1;
                            break;
                        }
                    }
                    continue;
                }
                None => break, // 末尾孤立的 ESC：可能是被截断的序列，丢弃
                Some(_) => {}
            },
            '\r' if units.get(i + 1).is_some_and(|n| n.ch == '\n') => {
                out.push(u);
                out.push(units[i + 1]);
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
                out.push(u);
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
        out.push(u);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(s: &str) -> String {
        let units: Vec<Unit> = s.chars().enumerate().map(|(i, ch)| Unit { ch, at: i as u64 }).collect();
        clean(&units).iter().map(|u| u.ch).collect()
    }

    #[test]
    fn strips_csi_sequences() {
        assert_eq!(run("\x1b[31mred\x1b[0m \x1b[1;32mgreen\x1b[K\x1b[?25l!"), "red green!");
    }

    #[test]
    fn strips_osc_sequences_ended_by_bel_or_st() {
        assert_eq!(run("\x1b]0;title\x07a"), "a");
        assert_eq!(run("\x1b]8;;http://x/\x1b\\link\x1b]8;;\x1b\\."), "link.");
    }

    #[test]
    fn keeps_other_escapes_and_drops_unterminated_sequence_at_end() {
        assert_eq!(run("a\x1bcb"), "a\x1bcb");
        assert_eq!(run("ok\x1b[3"), "ok");
        assert_eq!(run("ok\x1b]0;tit"), "ok");
    }

    #[test]
    fn folds_carriage_return_overwrites() {
        assert_eq!(run("10%\r50%\r100%\ndone"), "100%\ndone");
        assert_eq!(run("first\nloading\rok\n"), "first\nok\n");
        // 末尾的 \r 后面没有新内容：保留最后一次覆盖的内容
        assert_eq!(run("50%\r100%\r"), "100%");
    }

    #[test]
    fn keeps_crlf_untouched() {
        assert_eq!(run("a\r\nb\r\n"), "a\r\nb\r\n");
        assert_eq!(run("abc\r\r\nx"), "abc\r\nx");
    }

    #[test]
    fn keeps_raw_offsets() {
        let units: Vec<Unit> = "\x1b[1mab\rc".chars().enumerate().map(|(i, ch)| Unit { ch, at: i as u64 }).collect();
        let at: Vec<u64> = clean(&units).iter().map(|u| u.at).collect();
        assert_eq!(at, vec![7]);
    }
}
