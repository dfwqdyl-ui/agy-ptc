//! 纯 std UTC 时间与月桶日期工具（零外部依赖）。

use std::time::{SystemTime, UNIX_EPOCH};

use crate::config;

/// 月度统计日志留存天数（月末距当前 UTC 日期超过此天数时清理）。
pub const RETENTION_DAYS: i64 = 90;

/// UTC 时间戳（精确到秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcTimestamp {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub epoch_secs: i64,
}

impl UtcTimestamp {
    /// 获取当前 UTC 时间（测试注入时钟文件时优先读取，系统时钟早于 1970 年时归零）。
    pub fn now() -> Self {
        if let Some(secs) = read_test_now_secs() {
            return Self::from_epoch_secs(secs);
        }
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        Self::from_epoch_secs(secs)
    }

    /// 由 Unix 秒构造 UTC 时间戳。
    pub fn from_epoch_secs(epoch_secs: i64) -> Self {
        let days = epoch_secs.div_euclid(86_400);
        let sod = epoch_secs.rem_euclid(86_400) as u32;
        let (year, month, day) = civil_from_days(days);
        let hour = (sod / 3_600) as u8;
        let minute = ((sod % 3_600) / 60) as u8;
        let second = (sod % 60) as u8;
        UtcTimestamp { year, month, day, hour, minute, second, epoch_secs }
    }

    /// 格式化为 UTC RFC3339 秒级字符串（`YYYY-MM-DDTHH:MM:SSZ`）。
    pub fn format_rfc3339(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// 对应月度 JSONL 文件名（`calls-YYYY-MM.jsonl`）。
    pub fn file_name(&self) -> String {
        format!("calls-{:04}-{:02}.jsonl", self.year, self.month)
    }

    /// 当前时间戳所属 UTC 日历日序号（自 1970-01-01 起）。
    pub fn utc_day_index(&self) -> i64 {
        self.epoch_secs.div_euclid(86_400)
    }
}

/// Howard Hinnant 算法：自 1970-01-01 起的日序号转公历 `(年, 月, 日)`。
pub fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m as u8, d as u8)
}

/// Howard Hinnant 算法：公历 `(年, 月, 日)` 转自 1970-01-01 起的日序号。
pub fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// 某年某月的公历天数（含公历闰年规则）。
pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

/// 严格解析 `YYYY-MM-DDTHH:MM:SSZ` 为 Unix 秒。
pub fn parse_rfc3339_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || b[19] != b'Z'
    {
        return None;
    }
    if !b[0..4].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u8 = s[5..7].parse().ok()?;
    let day: u8 = s[8..10].parse().ok()?;
    let hour: u8 = s[11..13].parse().ok()?;
    let minute: u8 = s[14..16].parse().ok()?;
    let second: u8 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))
}

/// 严格匹配月度日志文件名 `calls-YYYY-MM.jsonl`，返回 `(年, 月)`。
pub fn parse_month_file_name(name: &str) -> Option<(i32, u8)> {
    let mid = name.strip_prefix("calls-")?.strip_suffix(".jsonl")?;
    let b = mid.as_bytes();
    if b.len() != 7 || b[4] != b'-' {
        return None;
    }
    if !b[0..4].iter().all(u8::is_ascii_digit) || !b[5..7].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let year: i32 = mid[0..4].parse().ok()?;
    let month: u8 = mid[5..7].parse().ok()?;
    (1..=12).contains(&month).then_some((year, month))
}

/// 由合法的 RFC3339 时间戳推导出月文件名 `calls-YYYY-MM.jsonl`。
pub fn month_file_name_from_ts(ts: &str) -> Option<String> {
    let epoch = parse_rfc3339_utc(ts)?;
    Some(UtcTimestamp::from_epoch_secs(epoch).file_name())
}

/// 计算 `--days N` 窗口起点（UTC 日历日 `today_utc - (N - 1)d 00:00:00Z` 对应的 Unix 秒）。
pub fn window_since_epoch(now: UtcTimestamp, days: u32) -> i64 {
    let start_day = now.utc_day_index() - i64::from(days.saturating_sub(1));
    start_day * 86_400
}

/// 判断 `calls-YYYY-MM.jsonl` 月份的最后一天距离当前 UTC 日期是否已超过 90 天。
/// 非法月份或未来月份一律返回 `false`。
pub fn is_month_expired(year: i32, month: u8, today_utc_day: i64) -> bool {
    let last_day = days_in_month(year, month);
    if last_day == 0 {
        return false;
    }
    let month_end_day = days_from_civil(year, month, last_day);
    today_utc_day - month_end_day > RETENTION_DAYS
}

fn read_test_now_secs() -> Option<i64> {
    let path = config::test_stats_now_file()?;
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if let Some(secs) = parse_rfc3339_utc(trimmed) {
        return Some(secs);
    }
    trimmed.parse::<i64>().ok()
}
