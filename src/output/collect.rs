//! 输出流的有界采集（spec 1.5）：只保留原始头窗、原始滚动尾窗、增量 UTF-8 判定和总量统计，内存与输出长度无关。
//!
//! 输出流 = console 字节 + 返回值（console 末尾没有换行时先补一个）。分界之前的 console 部分按整条流判定的编码解码
//! 并清洗；分界之后（补的换行和返回值）固定按 UTF-8 解码、不清洗。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use super::clean::clean;
use super::decode::{self, Decoded, Encoding, Unit, Utf8Check};
use super::spill::Spill;

/// 头窗和尾窗各自的原始字节容量。要明显宽于最大预算（10000），因为清洗会让字节数缩水、GB18030 解码最多缩成一半。
pub const WINDOW: usize = 32 * 1024;

/// 原始字节超过它就开始流式落盘。取最大预算（`max_output_bytes` 上限 10000）：单次预算更小、原始字节在两者之间时，
/// 整条流还完整留在头窗里，结束时需要落盘再补写，结果相同。必须不大于 `WINDOW`，开始落盘时之前的字节都还在头窗里。
pub const SPILL_AFTER: u64 = super::BUDGET_MAX as u64;
const _: () = assert!(SPILL_AFTER <= WINDOW as u64);

#[derive(Debug, Clone, Default)]
pub struct Collector {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
    newlines: u64,
    last: Option<u8>,
    utf8: Utf8Check,
    /// 返回值部分（含补的换行）在原始流里的起点；还没追加返回值时为 None。
    boundary: Option<u64>,
    /// 是否在原始字节超过 `SPILL_AFTER` 时流式落盘。`Default` 不落盘（排队超时、失败等路径用它）。
    spill_enabled: bool,
    /// 已开始的落盘文件；clone 之间共享同一个文件。
    spill: Option<Arc<Mutex<Spill>>>,
    /// 建落盘文件失败过，不再重试。
    spill_failed: bool,
    /// console 流被主动截断（整段超时时 Node 被强杀），末尾可能切在字符中间；否则是正常读到 EOF 的完整流。
    cut: bool,
}

/// 解码、清洗后的输出流。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    /// 整条流都在窗口里。
    Full(Decoded),
    /// 头窗与尾窗之间有缺口。
    Split { head: Decoded, tail: Decoded },
}

/// 关闭落盘文件后的汇总：供预算附注与统计指标共享。
#[derive(Debug, Default)]
pub struct SpillOutcome {
    pub path: Option<String>,
    pub extra: Option<String>,
    pub cap_hit: bool,
    pub failed: bool,
}

impl Collector {
    /// 会流式落盘的采集器（监管进程读 Node stdout 用）。
    pub fn spilling() -> Self {
        Collector { spill_enabled: true, ..Default::default() }
    }

    /// 标记 console 流被主动截断（见 `cut`）。
    pub fn mark_cut(&mut self) {
        self.cut = true;
    }

    /// 追加 console 字节。
    pub fn push(&mut self, bytes: &[u8]) {
        debug_assert!(self.boundary.is_none(), "console bytes after return value");
        self.utf8.push(bytes);
        self.append(bytes);
    }

    /// 追加返回值：清洗后的 console 非空且末尾不是换行时先补一个换行（按清洗后的文本判断：
    /// 以"换行 + ANSI 复位"结尾的 console 不再补）。
    pub fn push_return(&mut self, ret: &[u8]) {
        let last = match self.view() {
            View::Full(d) => d.units.last().map(|u| u.ch),
            View::Split { head, tail } => tail.units.last().or(head.units.last()).map(|u| u.ch),
        };
        self.boundary = Some(self.total);
        if last.is_some_and(|c| c != '\n') {
            self.append(b"\n");
        }
        self.append(ret);
    }

    fn append(&mut self, bytes: &[u8]) {
        let Some(&last) = bytes.last() else { return };
        let prev = self.total;
        self.total += bytes.len() as u64;
        self.newlines += bytes.iter().filter(|&&b| b == b'\n').count() as u64;
        self.last = Some(last);
        let room = WINDOW - self.head.len();
        self.head.extend_from_slice(&bytes[..room.min(bytes.len())]);
        let keep = &bytes[bytes.len().saturating_sub(WINDOW)..];
        let overflow = (self.tail.len() + keep.len()).saturating_sub(WINDOW);
        self.tail.drain(..overflow);
        self.tail.extend(keep);
        self.spill_bytes(prev, bytes);
    }

    fn spill_bytes(&mut self, prev: u64, bytes: &[u8]) {
        if let Some(s) = &self.spill {
            s.lock().unwrap_or_else(|e| e.into_inner()).write(bytes);
            return;
        }
        if !self.spill_enabled || self.spill_failed || self.total <= SPILL_AFTER {
            return;
        }
        // prev <= SPILL_AFTER <= WINDOW：之前的字节都还在头窗里
        match Spill::create() {
            Ok(mut s) => {
                s.write(&self.head[..prev as usize]);
                s.write(bytes);
                self.spill = Some(Arc::new(Mutex::new(s)));
            }
            Err(_) => self.spill_failed = true,
        }
    }

    /// 截断时调用：关闭落盘文件，返回路径、落盘截断附注及落盘状态。还没开始落盘、但整条流都在内存里时
    /// （例如原始字节没超、解码后超了），先把整条流补写进一个新文件。
    pub fn close_spill(&mut self) -> SpillOutcome {
        if self.spill.is_none() {
            let Some(raw) = self.raw() else {
                return SpillOutcome { path: None, extra: None, cap_hit: false, failed: self.spill_failed };
            };
            match Spill::create() {
                Ok(mut s) => {
                    s.write(&raw);
                    self.spill = Some(Arc::new(Mutex::new(s)));
                }
                Err(_) => {
                    self.spill_failed = true;
                    return SpillOutcome { path: None, extra: None, cap_hit: false, failed: true };
                }
            }
        }
        match self.spill.as_ref() {
            Some(s) => {
                let c = s.lock().unwrap_or_else(|e| e.into_inner()).close();
                SpillOutcome { path: Some(c.path), extra: c.extra, cap_hit: c.cap_hit, failed: c.write_failed }
            }
            None => SpillOutcome { path: None, extra: None, cap_hit: false, failed: self.spill_failed },
        }
    }

    /// 清洗后放得下：删掉落盘文件。
    pub fn discard_spill(&mut self) {
        if let Some(s) = self.spill.take() {
            s.lock().unwrap_or_else(|e| e.into_inner()).discard();
        }
    }

    /// 整条原始流都在窗口里时返回它（头窗接上尾窗里头窗之后的部分）。
    fn raw(&self) -> Option<Vec<u8>> {
        let tail_base = self.total - self.tail.len() as u64;
        if tail_base > self.head.len() as u64 {
            return None;
        }
        let mut all = self.head.clone();
        all.extend(self.tail.iter().skip(self.head.len() - tail_base as usize));
        Some(all)
    }

    /// 原始输出流的总字节数。
    pub fn total(&self) -> u64 {
        self.total
    }

    /// 原始输出流的总行数：换行数，最后一行没有换行结尾时再加一。
    pub fn lines(&self) -> u64 {
        self.newlines + u64::from(self.last.is_some_and(|b| b != b'\n'))
    }

    /// 解码并清洗：整条流在窗口里时整体处理一次；否则头窗、尾窗分别处理，尾窗起点先重新对齐。
    pub fn view(&self) -> View {
        match self.raw() {
            Some(all) => View::Full(self.process(&all, 0, false)),
            None => {
                let tail: Vec<u8> = self.tail.iter().copied().collect();
                let tail_base = self.total - tail.len() as u64;
                View::Split { head: self.process(&self.head, 0, false), tail: self.process(&tail, tail_base, true) }
            }
        }
    }

    /// 处理原始流 `[base, base + bytes.len())` 这一段：分界前按判定的编码解码并清洗，分界后按 UTF-8 解码。
    fn process(&self, bytes: &[u8], base: u64, realign: bool) -> Decoded {
        let end = base + bytes.len() as u64;
        let b = self.boundary.unwrap_or(end).clamp(base, end);
        let split = (b - base) as usize;
        let (console, ret) = bytes.split_at(split);
        let enc = self.utf8.encoding(!self.cut);
        let mut units: Vec<Unit> = Vec::new();
        let mut decoded_end = base;
        if !console.is_empty() {
            let skip = if realign { decode::tail_start(console, enc) } else { 0 };
            let d = decode::decode(&console[skip..], base + skip as u64, enc);
            units = clean(&d.units);
            decoded_end = d.end;
        }
        if !ret.is_empty() {
            let skip = if realign && console.is_empty() { decode::tail_start(ret, Encoding::Utf8) } else { 0 };
            let d = decode::decode(&ret[skip..], b + skip as u64, Encoding::Utf8);
            units.extend(d.units);
            decoded_end = d.end;
        }
        Decoded { units, end: decoded_end }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(d: &Decoded) -> String {
        d.text()
    }

    fn full(c: &Collector) -> String {
        match c.view() {
            View::Full(d) => text(&d),
            v => panic!("expected full view, got {v:?}"),
        }
    }

    fn split(c: &Collector) -> (String, String) {
        match c.view() {
            View::Split { head, tail } => (text(&head), text(&tail)),
            v => panic!("expected split view, got {v:?}"),
        }
    }

    #[test]
    fn small_stream_cleans_console_but_not_return_value() {
        let mut c = Collector::default();
        c.push(b"\x1b[32mok\x1b[0m\n10%\r100%");
        c.push_return(b"\"\x1b[1m\\r\"");
        assert_eq!(full(&c), "ok\n100%\n\"\x1b[1m\\r\"");
        assert_eq!(c.total(), 29);
        assert_eq!(c.lines(), 3);
    }

    #[test]
    fn counts_bytes_and_lines_of_raw_stream() {
        let mut c = Collector::default();
        assert_eq!((c.total(), c.lines()), (0, 0));
        c.push(b"a\nb\n");
        assert_eq!((c.total(), c.lines()), (4, 2));
        c.push_return(b"1");
        assert_eq!((c.total(), c.lines()), (5, 3));
        let mut c = Collector::default();
        c.push_return(b"x");
        assert_eq!((c.total(), c.lines(), full(&c)), (1, 1, "x".into()));
    }

    #[test]
    fn stream_within_windows_is_full_even_across_the_seam() {
        let mut c = Collector::default();
        let s: String = (0..6000).map(|i| format!("{i:05}\n")).collect(); // 36000 字节，跨过头窗
        for ch in s.as_bytes().chunks(777) {
            c.push(ch);
        }
        assert_eq!(full(&c), s);
    }

    #[test]
    fn long_stream_keeps_true_head_and_tail() {
        let mut c = Collector::default();
        c.push("开头\n".as_bytes());
        for _ in 0..20000 {
            c.push("中间的中文内容\n".as_bytes());
        }
        c.push("结尾报错".as_bytes());
        let (head, tail) = split(&c);
        assert!(head.starts_with("开头\n中间"), "{:?}", &head[..20]);
        assert!(tail.ends_with("\n结尾报错"));
        assert!(!head.contains('\u{FFFD}') && !tail.contains('\u{FFFD}'), "UTF-8 尾窗不应乱码");
    }

    #[test]
    fn long_gbk_stream_tail_is_realigned() {
        let mut c = Collector::default();
        let line = [&[0xD6, 0xD0, 0xCE, 0xC4][..], b" 1\n"].concat(); // “中文 1”
        for _ in 0..30000 {
            c.push(&line);
        }
        c.push(&[0xBD, 0xE1, 0xCE, 0xB2]); // “结尾”
        let (head, tail) = split(&c);
        assert!(head.starts_with("中文 1\n中文 1\n"));
        assert!(tail.ends_with("中文 1\n结尾"));
        assert!(tail.starts_with("中文 1\n"), "{:?}", &tail[..12]);
        assert!(!head.contains('\u{FFFD}') && !tail.contains('\u{FFFD}'));
    }

    #[test]
    fn endless_carriage_returns_keep_memory_bounded_and_fold() {
        let mut c = Collector::default();
        for i in 0..200_000u32 {
            c.push(format!("progress {i}\r").as_bytes());
        }
        let (_, tail) = split(&c);
        assert_eq!(tail, "progress 199999");
        assert!(c.head.capacity() <= 2 * WINDOW && c.tail.capacity() <= 2 * WINDOW);
    }
}
