//! `agy-ptc stats` CLI 入口：参数解析、容错读取按月 JSONL、四段人类可读报表与冻结的 `schema_version: 1` JSON 输出。

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::build_meta::{MAX_BUILD_ID_BYTES, is_valid_build_id};
use super::metrics::{CoreMetrics, CoreMetricsAccumulator};
use super::path::{DirReadState, open_file_safe_read, validate_stats_dir_for_read};
use super::record::{Blame, CallRecord, Confidence, ErrorSubcode, MAX_READ_LINE_BYTES, Tool, normalize_exe};
use super::time::{UtcTimestamp, parse_month_file_name, parse_rfc3339_utc, window_since_epoch};
use crate::config::{self, ResolvedStatsDir};

const DEFAULT_DAYS: u32 = 7;
const MIN_DAYS: u32 = 1;
const MAX_DAYS: u32 = 3_650;
const DEFAULT_LIMIT: usize = 50;
const MIN_LIMIT: usize = 1;
const MAX_LIMIT: usize = 10_000;
const USAGE: &str = "usage: agy-ptc stats [--days <1..=3650> | --all] [--build <prefix>] [--defects] [--limit <1..=10000>] [--by-version] [--show-context] [--json]";

/// 解析后的 `agy-ptc stats` 查询参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryOpts {
    pub days: Option<u32>,
    pub all: bool,
    pub build: Option<String>,
    pub defects: bool,
    pub limit: usize,
    pub by_version: bool,
    pub show_context: bool,
    pub json: bool,
}

impl QueryOpts {
    /// 解析 CLI 参数；非法、越界、重复带值参数或 `--days` 与 `--all` 冲突时返回错误原因。
    pub fn parse<I>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
    {
        let mut iter = args.into_iter();
        let mut days: Option<u32> = None;
        let mut all = false;
        let mut build: Option<String> = None;
        let mut defects = false;
        let mut limit: Option<usize> = None;
        let mut by_version = false;
        let mut show_context = false;
        let mut json = false;

        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--days" => {
                    if days.is_some() {
                        return Err("参数 --days 不能重复传入".into());
                    }
                    let val = iter.next().ok_or_else(|| "参数 --days 缺少数值".to_string())?;
                    let n: u32 =
                        val.parse().map_err(|_| format!("--days 需要 {MIN_DAYS}..={MAX_DAYS} 的正整数：{val}"))?;
                    if !(MIN_DAYS..=MAX_DAYS).contains(&n) {
                        return Err(format!("--days 超出范围（{MIN_DAYS}..={MAX_DAYS}）：{n}"));
                    }
                    days = Some(n);
                }
                "--all" => all = true,
                "--build" => {
                    if build.is_some() {
                        return Err("参数 --build 不能重复传入".into());
                    }
                    let val = iter.next().ok_or_else(|| "参数 --build 缺少前缀".to_string())?;
                    if val.starts_with('-') || !is_valid_build_id(&val) {
                        return Err(format!(
                            "--build 前缀不合法（须为 1..={MAX_BUILD_ID_BYTES} 字节且不以 '-' 开头的 ASCII 构建标识字符）：{val}"
                        ));
                    }
                    build = Some(val);
                }
                "--defects" => defects = true,
                "--limit" => {
                    if limit.is_some() {
                        return Err("参数 --limit 不能重复传入".into());
                    }
                    let val = iter.next().ok_or_else(|| "参数 --limit 缺少数值".to_string())?;
                    let n: usize =
                        val.parse().map_err(|_| format!("--limit 需要 {MIN_LIMIT}..={MAX_LIMIT} 的正整数：{val}"))?;
                    if !(MIN_LIMIT..=MAX_LIMIT).contains(&n) {
                        return Err(format!("--limit 超出范围（{MIN_LIMIT}..={MAX_LIMIT}）：{n}"));
                    }
                    limit = Some(n);
                }
                "--by-version" => by_version = true,
                "--show-context" => show_context = true,
                "--json" => json = true,
                other => return Err(format!("未知参数：{other}")),
            }
        }

        if all && days.is_some() {
            return Err("参数 --all 与 --days 不能同时使用".into());
        }

        Ok(QueryOpts {
            days: if all { None } else { Some(days.unwrap_or(DEFAULT_DAYS)) },
            all,
            build,
            defects,
            limit: limit.unwrap_or(DEFAULT_LIMIT),
            by_version,
            show_context,
            json,
        })
    }
}

/// 单条记录及其在文件中的顺序（用于 `ts` 倒序、同秒按出现顺序倒序）。
pub struct IndexedRecord {
    pub epoch_secs: i64,
    pub seq: usize,
    pub record: CallRecord,
}

/// 容错加载结果。
#[derive(Default)]
pub struct LoadedStats {
    pub files_read: usize,
    pub records: Vec<IndexedRecord>,
    pub skipped_bad_lines: usize,
}

/// 从统计目录容错加载并按时间窗口与可选构建前缀过滤记录。
pub fn load_stats(
    dir: Option<&ResolvedStatsDir>,
    since_epoch: Option<i64>,
    until_epoch: i64,
    build_prefix: Option<&str>,
) -> Result<LoadedStats, String> {
    let Some(dir) = dir else {
        return Ok(LoadedStats::default());
    };
    let safe_dir = match validate_stats_dir_for_read(dir) {
        DirReadState::Missing => return Ok(LoadedStats::default()),
        DirReadState::UnsafeOrUnreadable(msg) => return Err(msg),
        DirReadState::Ready(p) => p,
    };

    let entries = fs::read_dir(&safe_dir).map_err(|e| format!("无法读取统计目录 {}：{e}", safe_dir.display()))?;
    let mut month_files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("遍历统计目录 {} 失败：{e}", safe_dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if parse_month_file_name(&name).is_some() {
            month_files.push((name, entry.path()));
        }
    }
    month_files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = LoadedStats::default();
    let mut seq = 0usize;
    for (_, path) in month_files {
        let file = open_file_safe_read(&path).map_err(|e| format!("无法读取日志文件 {}：{e}", path.display()))?;
        out.files_read += 1;
        read_month_file(file, since_epoch, until_epoch, build_prefix, &mut seq, &mut out)
            .map_err(|e| format!("读取日志文件 {} 失败：{e}", path.display()))?;
    }
    Ok(out)
}

/// 按原始字节流逐行读取单个月文件，严格限制单行 64 KiB 防止损坏行 OOM。
fn read_month_file(
    file: fs::File,
    since_epoch: Option<i64>,
    until_epoch: i64,
    build_prefix: Option<&str>,
    seq: &mut usize,
    out: &mut LoadedStats,
) -> io::Result<()> {
    let mut reader = BufReader::new(file);
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        let mut oversized = false;
        let mut read_any = false;
        loop {
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            read_any = true;
            if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
                let take = &chunk[..nl];
                if !oversized {
                    if line_buf.len() + take.len() > MAX_READ_LINE_BYTES {
                        oversized = true;
                    } else {
                        line_buf.extend_from_slice(take);
                    }
                }
                reader.consume(nl + 1);
                break;
            } else {
                let n = chunk.len();
                if !oversized {
                    if line_buf.len() + n > MAX_READ_LINE_BYTES {
                        oversized = true;
                    } else {
                        line_buf.extend_from_slice(chunk);
                    }
                }
                reader.consume(n);
            }
        }
        if !read_any {
            break;
        }
        if oversized {
            out.skipped_bad_lines += 1;
            continue;
        }
        if line_buf.last() == Some(&b'\r') {
            line_buf.pop();
        }
        if line_buf.is_empty() {
            continue;
        }
        let Some(rec) = CallRecord::from_json_bytes(&line_buf) else {
            out.skipped_bad_lines += 1;
            continue;
        };
        let Some(epoch) = parse_rfc3339_utc(&rec.ts) else {
            out.skipped_bad_lines += 1;
            continue;
        };
        let in_window = match since_epoch {
            Some(since) => epoch >= since && epoch <= until_epoch,
            None => true,
        };
        let build_matched = build_prefix.is_none_or(|prefix| rec.build.starts_with(prefix));
        if in_window && build_matched {
            out.records.push(IndexedRecord { epoch_secs: epoch, seq: *seq, record: rec });
            *seq += 1;
        }
    }
    Ok(())
}

/// `agy-ptc stats` 子命令入口，返回退出码（0 / 1 / 2）。
pub fn run<I>(args: I) -> i32
where
    I: IntoIterator<Item = String>,
{
    let opts = match QueryOpts::parse(args) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("agy-ptc stats: {msg}\n{USAGE}");
            return 2;
        }
    };

    let now = UtcTimestamp::now();
    let since_epoch = opts.days.map(|d| window_since_epoch(now, d));
    let resolved = config::stats_read_dir();
    let mut loaded = match load_stats(resolved.as_ref(), since_epoch, now.epoch_secs, opts.build.as_deref()) {
        Ok(l) => l,
        Err(msg) => {
            eprintln!("agy-ptc stats: {msg}");
            return 1;
        }
    };

    let allow_context = opts.show_context || config::stats_capture_context();
    // 历史调试记录读取保护（spec §7）：未开启开关且未传 --show-context 时，所有输出模式一律剥离这三个调试字段。
    if !allow_context {
        for item in &mut loaded.records {
            item.record.strip_context();
        }
    }
    if opts.json {
        let v = build_json_report(&opts, &loaded, since_epoch, now, allow_context);
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".into()));
    } else {
        print!("{}", render_text_summary(&opts, &loaded, since_epoch, now, allow_context));
    }
    0
}

struct ErrorHotspot {
    blame: Blame,
    error_code: String,
    error_subcode: Option<&'static str>,
    count: u64,
}

struct ExeHotspot {
    exe: &'static str,
    count: u64,
}

struct AggregatedReport<'a> {
    core: CoreMetrics,
    top_errors: Vec<ErrorHotspot>,
    top_executables: Vec<ExeHotspot>,
    all_defects: Vec<&'a IndexedRecord>,
}

fn format_ratio_pct(ratio: Option<f64>, decimals: usize) -> String {
    match ratio {
        Some(r) => format!("{:.decimals$}%", r * 100.0),
        None => "-".to_string(),
    }
}

fn format_opt_u64(v: Option<u64>) -> String {
    v.map_or_else(|| "-".to_string(), |n| n.to_string())
}

fn format_opt_bytes(v: Option<u64>) -> String {
    v.map_or_else(|| "-".to_string(), |n| format!("{n} B"))
}

fn format_share_pct(count: u64, total: u64) -> String {
    if total == 0 { "0.0%".to_string() } else { format!("{:.1}%", (count as f64 / total as f64) * 100.0) }
}

fn aggregate_report<'a>(records: &'a [IndexedRecord], limit: usize) -> AggregatedReport<'a> {
    let mut core_acc = CoreMetricsAccumulator::with_capacity(records.len());
    let mut error_counts: BTreeMap<(&'static str, String, Option<&'static str>), (Blame, u64)> = BTreeMap::new();
    let mut exe_counts: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut all_defects: Vec<&'a IndexedRecord> = Vec::new();

    for item in records {
        let r = &item.record;
        core_acc.push(r);

        if r.tool == Tool::Run
            && let Some(exe) = &r.exe
        {
            let norm = normalize_exe(exe);
            *exe_counts.entry(norm).or_insert(0) += 1;
        }

        if r.blame != Blame::Ok {
            let code = r.error_code.as_deref().unwrap_or("unknown").to_string();
            let entry = error_counts
                .entry((r.blame.as_str(), code, r.error_subcode.map(ErrorSubcode::as_str)))
                .or_insert((r.blame, 0));
            entry.1 += 1;
        }

        if matches!(r.blame, Blame::PluginDefect | Blame::EnvSetup) || r.has_aux_anomaly() {
            all_defects.push(item);
        }
    }

    let mut top_errors: Vec<ErrorHotspot> = error_counts
        .into_iter()
        .map(|((_, error_code, error_subcode), (blame, count))| ErrorHotspot {
            blame,
            error_code,
            error_subcode,
            count,
        })
        .collect();
    top_errors.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.blame.as_str().cmp(b.blame.as_str()))
            .then_with(|| a.error_code.cmp(&b.error_code))
            .then_with(|| a.error_subcode.cmp(&b.error_subcode))
    });
    top_errors.truncate(limit);

    let mut top_executables: Vec<ExeHotspot> =
        exe_counts.into_iter().map(|(exe, count)| ExeHotspot { exe, count }).collect();
    top_executables.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.exe.cmp(b.exe)));
    top_executables.truncate(limit);

    all_defects.sort_by(|a, b| b.epoch_secs.cmp(&a.epoch_secs).then_with(|| b.seq.cmp(&a.seq)));

    AggregatedReport { core: core_acc.finish(), top_errors, top_executables, all_defects }
}

fn format_defect_line(r: &CallRecord, allow_context: bool) -> String {
    let blame_tag = if r.blame == Blame::PluginDefect {
        match r.confidence {
            Some(Confidence::Confirmed) => " [confirmed]",
            Some(Confidence::Suspect) | None => " [suspect]",
        }
    } else if r.is_ok_only_unclean() {
        " [ok_unclean]"
    } else if r.is_caller_only_unclean() {
        " [caller_unclean]"
    } else {
        ""
    };
    let code = match (r.error_code.as_deref(), r.error_subcode) {
        (Some(c), Some(sub)) => format!("{c} ({})", sub.as_str()),
        (Some(c), None) => c.to_string(),
        (None, _) => "-".to_string(),
    };
    let mut line = format!(
        "  - {} | {} | {} | {} | {}{} | {}",
        r.ts,
        r.build,
        r.tool.as_str(),
        r.outcome.as_str(),
        r.blame.as_str(),
        blame_tag,
        code
    );
    if let Some(stage) = r.stage {
        line.push_str(&format!(" | stage={}", stage.as_str()));
    }
    if let Some(os) = r.os_error {
        line.push_str(&format!(" | os_error={os}"));
    }
    if let Some(ln) = r.error_line {
        line.push_str(&format!(" | line={ln}"));
    }
    let mut aux = Vec::new();
    if r.unclean {
        aux.push("unclean");
    }
    if r.spill_failed {
        aux.push("spill_failed");
    }
    if r.job_release_failed {
        aux.push("job_release_failed");
    }
    if r.pump_io_error {
        aux.push("pump_io_error");
    }
    if !aux.is_empty() {
        line.push_str(&format!(" | aux={}", aux.join(",")));
    }
    line.push('\n');
    if allow_context {
        if let Some(cwd) = &r.cwd_name {
            line.push_str(&format!("    cwd_name: {cwd}\n"));
        }
        if let Some(head) = &r.error_head {
            line.push_str(&format!("    error_head: {head}\n"));
        }
        if let Some(prev) = &r.input_preview {
            line.push_str(&format!("    input_preview: {prev}\n"));
        }
    }
    line
}

pub(crate) fn render_text_summary(
    opts: &QueryOpts,
    loaded: &LoadedStats,
    since_epoch: Option<i64>,
    now: UtcTimestamp,
    allow_context: bool,
) -> String {
    let range = match (opts.days, since_epoch) {
        (Some(d), Some(s)) => {
            format!("最近 {d} 天（{} ~ {}）", UtcTimestamp::from_epoch_secs(s).format_rfc3339(), now.format_rfc3339())
        }
        _ => format!("全部留存记录（截至 {}）", now.format_rfc3339()),
    };
    let mut out = String::new();
    let build_suffix = opts.build.as_deref().map_or_else(String::new, |p| format!(" | 构建前缀={p}"));
    out.push_str(&format!("agy-ptc 调用统计汇总 | {range}{build_suffix}\n"));
    if loaded.records.is_empty() {
        out.push_str("暂无匹配的调用统计记录。\n");
        if loaded.skipped_bad_lines > 0 {
            out.push_str(&format!("附注：已跳过损坏行 {} 条。\n", loaded.skipped_bad_lines));
        }
        return out;
    }

    let rep = aggregate_report(&loaded.records, opts.limit);
    let c = &rep.core;
    let avg_helpers = c.helpers.avg_per_run_code.map_or_else(|| "-".to_string(), |v| format!("{v:.2}"));

    // 1. 效果总览
    out.push_str("\n【1. 效果总览】\n");
    let run_exited_suffix = if c.run_calls > 0 {
        format!(" | run 非零退出：{}（{}）", c.run_exited_calls, format_share_pct(c.run_exited_calls, c.run_calls))
    } else {
        String::new()
    };
    out.push_str(&format!(
        "  总调用：{}（run_code={}, run={}, unknown={}） | 正常率：{}{}\n",
        c.total_calls,
        c.run_code_calls,
        c.run_calls,
        c.unknown_calls,
        format_share_pct(c.blame.ok, c.total_calls),
        run_exited_suffix,
    ));
    out.push_str(&format!(
        "  批处理（run_code）：平均合并子命令={}（样本={}） | 子命令合计={}（run={}, pwsh={}, bash={}, non_zero={}, spawn_error={}, timed_out={}, truncated={}）\n",
        avg_helpers,
        c.helpers.samples,
        c.helpers.calls_total,
        c.helpers.totals.run,
        c.helpers.totals.pwsh,
        c.helpers.totals.bash,
        c.helpers.totals.non_zero,
        c.helpers.totals.spawn_error,
        c.helpers.totals.timed_out,
        c.helpers.totals.truncated,
    ));
    out.push_str(&format!(
        "    批处理结构（ok_samples={}）：P50={}（有效 P50={}，active={}） | 0/1/多={}/{}/{} | 单命令疑似透传={}（{}）\n",
        c.helpers.ok_samples,
        format_opt_u64(c.helpers.p50_per_run_code),
        format_opt_u64(c.helpers.active_p50_per_run_code),
        c.helpers.active_samples,
        c.helpers.zero_helper,
        c.helpers.single_helper,
        c.helpers.multi_helper,
        c.helpers.single_run_passthrough,
        format_ratio_pct(c.helpers.single_run_passthrough_ratio, 1),
    ));
    let conc = &c.helpers.concurrency;
    if conc.samples > 0 {
        let serial_suffix = if conc.multi_samples > 0 {
            format!(
                " | 多命令串行={}/{}（{}）",
                conc.serial_multi_calls,
                conc.multi_samples,
                format_ratio_pct(conc.serial_multi_ratio(), 1),
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "    子命令并发（样本={}）：有排队的调用={}，排队子命令={}，峰值并发={}{}\n",
            conc.samples,
            conc.queued_calls,
            conc.queued_helpers_total,
            format_opt_u64(conc.peak_max),
            serial_suffix,
        ));
    }
    let stash = &c.stash.totals;
    if c.stash.samples > 0 {
        out.push_str(&format!(
            "  会话暂存 stash（样本={}）：writes={}, reads={}, hits={}, deletes={}（命中率={}）\n",
            c.stash.samples,
            stash.writes,
            stash.reads,
            stash.hits,
            stash.deletes,
            format_ratio_pct(c.stash.hit_rate(), 1),
        ));
    }
    out.push_str(&format!(
        "  渲染前后字节：returned={} B / raw={} B（比例={}，样本={}）\n",
        c.render_bytes.returned_bytes,
        c.render_bytes.raw_bytes,
        format_ratio_pct(c.render_bytes.ratio, 1),
        c.render_bytes.samples,
    ));
    out.push_str(&format!(
        "    全插件返回分布（样本={}）：均值={}, P50={}, P95={}, Max={}\n",
        c.render_bytes.returned_samples,
        format_opt_bytes(c.render_bytes.returned_avg),
        format_opt_bytes(c.render_bytes.returned_p50),
        format_opt_bytes(c.render_bytes.returned_p95),
        format_opt_bytes(c.render_bytes.returned_max),
    ));
    out.push_str(&format!(
        "  程序内过滤参考（run_code）：helper_bytes={} B -> returned_bytes={} B（比例={}，样本={}）\n",
        c.helper_filter.helper_bytes,
        c.helper_filter.returned_bytes,
        format_ratio_pct(c.helper_filter.ratio, 1),
        c.helper_filter.samples,
    ));
    out.push_str(&format!(
        "    程序内过滤分层（有效样本={}）：{} B -> {} B（{}）-> {} B（{}） | 逐次 raw/helper P50={} | >=50,000 B 输出缩减率={}（{}/{}）\n",
        c.helper_filter.eligible_samples,
        c.helper_filter.eligible_helper_bytes,
        c.helper_filter.eligible_raw_bytes,
        format_ratio_pct(c.helper_filter.raw_to_helper_ratio, 1),
        c.helper_filter.eligible_returned_bytes,
        format_ratio_pct(c.helper_filter.returned_to_helper_ratio, 1),
        format_ratio_pct(c.helper_filter.per_call_raw_ratio_p50, 2),
        format_ratio_pct(c.helper_filter.large_helper_50kb_compress_ratio, 1),
        c.helper_filter.large_helper_50kb_compressed,
        c.helper_filter.large_helper_50kb_samples,
    ));
    out.push_str(&format!(
        "  输出控制计数：truncated={}, error_truncated={}, spilled={}, spill_truncated={}, spill_failed={}, return_truncated={}\n",
        c.output_flags.truncated,
        c.output_flags.error_truncated,
        c.output_flags.spilled,
        c.output_flags.spill_truncated,
        c.output_flags.spill_failed,
        c.output_flags.return_truncated,
    ));
    out.push_str(&format!(
        "    全插件大输出与落盘：>=50,000 B={}（run_code={}） | spill 率={}（{}/{}）\n",
        c.output_flags.large_raw_50kb,
        c.output_flags.run_code_large_raw_50kb,
        format_ratio_pct(c.output_flags.spill_rate, 1),
        c.output_flags.spilled,
        c.total_calls,
    ));
    let src = &c.output_flags.spill_sources;
    if c.output_flags.spilled > 0 {
        out.push_str(&format!(
            "    落盘来源：run={}, zero_helper={}, single_pass={}, multi_pass={}, other={}\n",
            src.run, src.zero_helper, src.single_pass, src.multi_pass, src.other,
        ));
    }
    out.push_str(&format!("  总耗时（total_ms）：{}\n", c.latency.total.format_text()));
    out.push_str(&format!("  执行耗时（exec_ms）：{}\n", c.latency.exec.format_text()));
    out.push_str(&format!("  排队耗时（queue_ms）：{}\n", c.latency.queue.format_text()));
    out.push_str(&format!(
        "  长任务与超时：>=60s={}（{}） | timeout={}（{}）\n",
        c.latency.slow_60s_calls,
        format_ratio_pct(c.latency.slow_60s_rate, 2),
        c.latency.timeout_calls,
        format_ratio_pct(c.latency.timeout_rate, 2),
    ));

    // 2. 错误归因漏斗
    out.push_str("\n【2. 错误归因漏斗】\n");
    out.push_str(&format!("  - ok: {} ({})\n", c.blame.ok, format_share_pct(c.blame.ok, c.total_calls)));
    out.push_str(&format!(
        "  - plugin_defect: {} ({})（confirmed={}, suspect={}）\n",
        c.blame.plugin_defect,
        format_share_pct(c.blame.plugin_defect, c.total_calls),
        c.blame.plugin_defect_confirmed,
        c.blame.plugin_defect_suspect,
    ));
    out.push_str(&format!(
        "  - env_setup: {} ({})\n",
        c.blame.env_setup,
        format_share_pct(c.blame.env_setup, c.total_calls)
    ));
    out.push_str(&format!(
        "  - caller_misuse: {} ({})\n",
        c.blame.caller_misuse,
        format_share_pct(c.blame.caller_misuse, c.total_calls)
    ));
    out.push_str(&format!(
        "  - caller_code_error: {} ({})\n",
        c.blame.caller_code_error,
        format_share_pct(c.blame.caller_code_error, c.total_calls)
    ));
    out.push_str(&format!(
        "  - workload_limit: {} ({})\n",
        c.blame.workload_limit,
        format_share_pct(c.blame.workload_limit, c.total_calls)
    ));
    out.push_str(&format!(
        "  辅助异常/钳位标志：unclean={}, spill_failed={}, job_release_failed={}, pump_io_error={}, clamped={}\n",
        c.blame.unclean,
        c.output_flags.spill_failed,
        c.blame.job_release_failed,
        c.blame.pump_io_error,
        c.blame.clamped,
    ));

    // 3. 高频错误热点与热点命令
    out.push_str("\n【3. 高频错误热点与热点命令】\n");
    if rep.top_errors.is_empty() {
        out.push_str("  Top 错误热点：无\n");
    } else {
        out.push_str(&format!("  Top 错误热点（最多 {} 项）：\n", opts.limit));
        for e in &rep.top_errors {
            let sub = match e.error_subcode {
                Some(s) => format!(" ({s})"),
                None if e.error_code == "user_runtime_error" => " (legacy)".to_string(),
                None => String::new(),
            };
            out.push_str(&format!("    - {} / {}{}: {}\n", e.blame.as_str(), e.error_code, sub, e.count));
        }
    }
    if rep.top_executables.is_empty() {
        out.push_str("  Top 白名单命令（run）：无\n");
    } else {
        out.push_str(&format!("  Top 白名单命令（run，最多 {} 项）：\n", opts.limit));
        for x in &rep.top_executables {
            out.push_str(&format!("    - {}: {}\n", x.exe, x.count));
        }
    }

    if opts.by_version {
        let groups = aggregate_by_version(&loaded.records);
        out.push_str("\n按构建版本对比（--by-version）：\n");
        for g in &groups {
            let gc = &g.core;
            let first_date = &g.first_ts[..10];
            let last_date = &g.last_ts[..10];
            let date_range =
                if first_date == last_date { first_date.to_string() } else { format!("{first_date}..{last_date}") };
            let avg_text = match gc.helpers.avg_per_run_code {
                Some(v) => format!("{v:.2}"),
                None => "-".to_string(),
            };
            let p50_text = gc.latency.total.p50.map_or_else(|| "-".to_string(), |v| format!("{v}ms"));
            let p95_text = gc.latency.total.p95.map_or_else(|| "-".to_string(), |v| format!("{v}ms"));
            out.push_str(&format!(
                "- {} | {} | 调用={}（run_code={}, run={}, unknown={}） | 正常率={:.1}% | 批处理均次={}（样本={}） | 总耗时 P50={} P95={}\n",
                g.build,
                date_range,
                gc.total_calls,
                gc.run_code_calls,
                gc.run_calls,
                gc.unknown_calls,
                gc.ok_rate * 100.0,
                avg_text,
                gc.helpers.samples,
                p50_text,
                p95_text,
            ));
            out.push_str(&format!(
                "  错误分布：ok={}, plugin_defect={}(confirmed={}, suspect={}), env_setup={}, caller_misuse={}, caller_code_error={}, workload_limit={}\n",
                gc.blame.ok,
                gc.blame.plugin_defect,
                gc.blame.plugin_defect_confirmed,
                gc.blame.plugin_defect_suspect,
                gc.blame.env_setup,
                gc.blame.caller_misuse,
                gc.blame.caller_code_error,
                gc.blame.workload_limit,
            ));
            out.push_str(&format!(
                "  对照摘要：单命令疑似透传率={} | 有效 helper P50={} | 逐次过滤 P50={} | >=50,000 B={} | spill 率={} | 返回 P50={}\n",
                format_ratio_pct(gc.helpers.single_run_passthrough_ratio, 1),
                format_opt_u64(gc.helpers.active_p50_per_run_code),
                format_ratio_pct(gc.helper_filter.per_call_raw_ratio_p50, 2),
                gc.output_flags.large_raw_50kb,
                format_ratio_pct(gc.output_flags.spill_rate, 1),
                format_opt_bytes(gc.render_bytes.returned_p50),
            ));
        }
    }

    // 4. 近期疑似插件/环境问题摘录或 --defects 完整明细
    if opts.defects {
        let shown = rep.all_defects.len().min(opts.limit);
        out.push_str(&format!(
            "\n【4. 缺陷明细（--defects，共 {} 条，展示前 {} 条）】\n",
            rep.all_defects.len(),
            shown
        ));
        if rep.all_defects.is_empty() {
            out.push_str("  无缺陷或辅助异常记录。\n");
        } else {
            for item in rep.all_defects.into_iter().take(opts.limit) {
                out.push_str(&format_defect_line(&item.record, allow_context));
            }
        }
    } else {
        let cap = opts.limit.min(10);
        let mut ok_noise = 0usize;
        let mut caller_noise = 0usize;
        let mut defects = Vec::new();
        for item in rep.all_defects {
            if item.record.is_ok_only_unclean() {
                ok_noise += 1;
            } else if item.record.is_caller_only_unclean() {
                caller_noise += 1;
            } else {
                defects.push(item);
            }
        }
        let shown = defects.len().min(cap);
        out.push_str("\n【4. 近期疑似插件/环境问题摘录】\n");
        if defects.is_empty() {
            out.push_str("  无近期疑似插件/环境问题记录（可用 --defects 查看完整缺陷视图）。\n");
        } else {
            out.push_str(&format!(
                "  共 {} 条，展示最近 {} 条（使用 --defects 查看完整列表）：\n",
                defects.len(),
                shown
            ));
            for item in defects.into_iter().take(cap) {
                out.push_str(&format_defect_line(&item.record, allow_context));
            }
        }
        if ok_noise > 0 {
            out.push_str(&format!("  另含 {ok_noise} 条仅带 unclean 标志的 ok 记录（使用 --defects 查看完整明细）\n"));
        }
        if caller_noise > 0 {
            out.push_str(&format!(
                "  另含 {caller_noise} 条仅带 unclean 标志的调用方错误记录（使用 --defects 查看完整明细）\n"
            ));
        }
    }

    if loaded.skipped_bad_lines > 0 {
        out.push_str(&format!("\n附注：已跳过损坏行 {} 条。\n", loaded.skipped_bad_lines));
    }
    out
}

pub(crate) fn build_json_report(
    opts: &QueryOpts,
    loaded: &LoadedStats,
    since_epoch: Option<i64>,
    now: UtcTimestamp,
    allow_context: bool,
) -> Value {
    let rep = aggregate_report(&loaded.records, opts.limit);
    let defect_cap = if opts.defects { opts.limit } else { opts.limit.min(10) };
    let defects: Vec<Value> =
        rep.all_defects.into_iter().take(defect_cap).map(|i| defect_to_json(&i.record, allow_context)).collect();
    let top_errors: Vec<Value> = rep
        .top_errors
        .into_iter()
        .map(|e| {
            let mut v = json!({
                "blame": e.blame.as_str(),
                "error_code": e.error_code,
                "count": e.count,
            });
            if let Some(sub) = e.error_subcode {
                v["error_subcode"] = Value::from(sub);
            }
            v
        })
        .collect();
    let top_executables: Vec<Value> = rep
        .top_executables
        .into_iter()
        .map(|x| {
            json!({
                "exe": x.exe,
                "count": x.count,
            })
        })
        .collect();

    let by_version: Vec<Value> = if opts.by_version {
        aggregate_by_version(&loaded.records).into_iter().map(VersionGroupSummary::into_json).collect()
    } else {
        Vec::new()
    };

    let c = &rep.core;
    let stash = &c.stash.totals;
    let src = &c.output_flags.spill_sources;
    json!({
        "schema_version": 1,
        "query": {
            "days": opts.days,
            "all": opts.all,
            "build": opts.build.as_deref(),
            "limit": opts.limit,
            "since_utc": since_epoch.map(|s| UtcTimestamp::from_epoch_secs(s).format_rfc3339()),
            "until_utc": now.format_rfc3339(),
            "show_context": allow_context,
        },
        "meta": {
            "files_read": loaded.files_read,
            "records_matched": loaded.records.len(),
            "skipped_bad_lines": loaded.skipped_bad_lines,
        },
        "summary": {
            "total_calls": c.total_calls,
            "run_code_calls": c.run_code_calls,
            "run_calls": c.run_calls,
            "run_exited_calls": c.run_exited_calls,
            "unknown_calls": c.unknown_calls,
            "ok_rate": c.ok_rate,
            "helpers": {
                "samples": c.helpers.samples,
                "total": c.helpers.calls_total,
                "avg_per_run_code": c.helpers.avg_per_run_code,
                "run": c.helpers.totals.run,
                "pwsh": c.helpers.totals.pwsh,
                "bash": c.helpers.totals.bash,
                "non_zero": c.helpers.totals.non_zero,
                "spawn_error": c.helpers.totals.spawn_error,
                "timed_out": c.helpers.totals.timed_out,
                "truncated": c.helpers.totals.truncated,
                "helper_bytes": c.helpers.totals.helper_bytes,
                "ok_samples": c.helpers.ok_samples,
                "zero_helper": c.helpers.zero_helper,
                "single_helper": c.helpers.single_helper,
                "multi_helper": c.helpers.multi_helper,
                "p50_per_run_code": c.helpers.p50_per_run_code,
                "active_samples": c.helpers.active_samples,
                "active_p50_per_run_code": c.helpers.active_p50_per_run_code,
                "single_run_passthrough": c.helpers.single_run_passthrough,
                "single_run_passthrough_ratio": c.helpers.single_run_passthrough_ratio,
                "concurrency_samples": c.helpers.concurrency.samples,
                "queued_calls": c.helpers.concurrency.queued_calls,
                "queued_helpers_total": c.helpers.concurrency.queued_helpers_total,
                "peak_concurrency_max": c.helpers.concurrency.peak_max,
                "multi_concurrency_samples": c.helpers.concurrency.multi_samples,
                "serial_multi_calls": c.helpers.concurrency.serial_multi_calls,
                "serial_multi_ratio": c.helpers.concurrency.serial_multi_ratio(),
            },
            "stash": {
                "samples": c.stash.samples,
                "writes": stash.writes,
                "reads": stash.reads,
                "hits": stash.hits,
                "deletes": stash.deletes,
                "hit_rate": c.stash.hit_rate(),
            },
            "render_bytes": {
                "samples": c.render_bytes.samples,
                "raw_bytes": c.render_bytes.raw_bytes,
                "returned_bytes": c.render_bytes.returned_bytes,
                "ratio": c.render_bytes.ratio,
                "returned_samples": c.render_bytes.returned_samples,
                "returned_avg": c.render_bytes.returned_avg,
                "returned_p50": c.render_bytes.returned_p50,
                "returned_p95": c.render_bytes.returned_p95,
                "returned_max": c.render_bytes.returned_max,
            },
            "helper_filter": {
                "samples": c.helper_filter.samples,
                "helper_bytes": c.helper_filter.helper_bytes,
                "returned_bytes": c.helper_filter.returned_bytes,
                "ratio": c.helper_filter.ratio,
                "eligible_samples": c.helper_filter.eligible_samples,
                "eligible_helper_bytes": c.helper_filter.eligible_helper_bytes,
                "eligible_raw_bytes": c.helper_filter.eligible_raw_bytes,
                "eligible_returned_bytes": c.helper_filter.eligible_returned_bytes,
                "raw_to_helper_ratio": c.helper_filter.raw_to_helper_ratio,
                "returned_to_helper_ratio": c.helper_filter.returned_to_helper_ratio,
                "per_call_raw_ratio_p50": c.helper_filter.per_call_raw_ratio_p50,
                "large_helper_50kb_samples": c.helper_filter.large_helper_50kb_samples,
                "large_helper_50kb_compressed": c.helper_filter.large_helper_50kb_compressed,
                "large_helper_50kb_compress_ratio": c.helper_filter.large_helper_50kb_compress_ratio,
            },
            "output_flags": {
                "truncated": c.output_flags.truncated,
                "error_truncated": c.output_flags.error_truncated,
                "spilled": c.output_flags.spilled,
                "spill_truncated": c.output_flags.spill_truncated,
                "spill_failed": c.output_flags.spill_failed,
                "return_truncated": c.output_flags.return_truncated,
                "spill_rate": c.output_flags.spill_rate,
                "large_raw_50kb": c.output_flags.large_raw_50kb,
                "run_code_large_raw_50kb": c.output_flags.run_code_large_raw_50kb,
                "spill_sources": {
                    "run": src.run,
                    "zero_helper": src.zero_helper,
                    "single_pass": src.single_pass,
                    "multi_pass": src.multi_pass,
                    "other": src.other,
                },
            },
            "latency_ms": {
                "total": c.latency.total.to_json(),
                "exec": c.latency.exec.to_json(),
                "queue": c.latency.queue.to_json(),
                "slow_60s_calls": c.latency.slow_60s_calls,
                "slow_60s_rate": c.latency.slow_60s_rate,
                "timeout_calls": c.latency.timeout_calls,
                "timeout_rate": c.latency.timeout_rate,
            },
        },
        "blame_breakdown": {
            "ok": c.blame.ok,
            "plugin_defect": c.blame.plugin_defect,
            "plugin_defect_confirmed": c.blame.plugin_defect_confirmed,
            "plugin_defect_suspect": c.blame.plugin_defect_suspect,
            "env_setup": c.blame.env_setup,
            "caller_misuse": c.blame.caller_misuse,
            "caller_code_error": c.blame.caller_code_error,
            "workload_limit": c.blame.workload_limit,
            "aux_flags": {
                "unclean": c.blame.unclean,
                "spill_failed": c.output_flags.spill_failed,
                "job_release_failed": c.blame.job_release_failed,
                "pump_io_error": c.blame.pump_io_error,
                "clamped": c.blame.clamped,
            },
        },
        "top_errors": top_errors,
        "top_executables": top_executables,
        "by_version": by_version,
        "defects": defects,
    })
}

struct VersionGroupSummary {
    build: String,
    first_ts: String,
    last_ts: String,
    last_epoch_secs: i64,
    last_seq: usize,
    core: CoreMetrics,
}

impl VersionGroupSummary {
    fn into_json(self) -> Value {
        let c = self.core;
        json!({
            "build": self.build,
            "first_ts": self.first_ts,
            "last_ts": self.last_ts,
            "total_calls": c.total_calls,
            "run_code_calls": c.run_code_calls,
            "run_calls": c.run_calls,
            "unknown_calls": c.unknown_calls,
            "ok_rate": c.ok_rate,
            "blame_breakdown": {
                "ok": c.blame.ok,
                "plugin_defect": c.blame.plugin_defect,
                "plugin_defect_confirmed": c.blame.plugin_defect_confirmed,
                "plugin_defect_suspect": c.blame.plugin_defect_suspect,
                "env_setup": c.blame.env_setup,
                "caller_misuse": c.blame.caller_misuse,
                "caller_code_error": c.blame.caller_code_error,
                "workload_limit": c.blame.workload_limit,
            },
            "helper_calls_total": c.helpers.calls_total,
            "run_code_helper_samples": c.helpers.samples,
            "avg_helpers_per_run_code": c.helpers.avg_per_run_code,
            "total_ms_p50": c.latency.total.p50,
            "total_ms_p95": c.latency.total.p95,
            "ok_helper_samples": c.helpers.ok_samples,
            "p50_helpers_per_run_code": c.helpers.p50_per_run_code,
            "active_p50_helpers_per_run_code": c.helpers.active_p50_per_run_code,
            "single_run_passthrough": c.helpers.single_run_passthrough,
            "single_run_passthrough_ratio": c.helpers.single_run_passthrough_ratio,
            "per_call_raw_ratio_p50": c.helper_filter.per_call_raw_ratio_p50,
            "large_helper_50kb_compress_ratio": c.helper_filter.large_helper_50kb_compress_ratio,
            "large_raw_50kb": c.output_flags.large_raw_50kb,
            "spill_rate": c.output_flags.spill_rate,
            "returned_bytes_p50": c.render_bytes.returned_p50,
            "slow_60s_rate": c.latency.slow_60s_rate,
            "timeout_rate": c.latency.timeout_rate,
        })
    }
}

fn aggregate_by_version(records: &[IndexedRecord]) -> Vec<VersionGroupSummary> {
    let mut grouped: BTreeMap<&str, Vec<&IndexedRecord>> = BTreeMap::new();
    for item in records {
        grouped.entry(item.record.build.as_str()).or_default().push(item);
    }

    let mut out = Vec::with_capacity(grouped.len());
    for (build, items) in grouped {
        let mut min_epoch_secs = items[0].epoch_secs;
        let mut last_key = (items[0].epoch_secs, items[0].seq);
        for item in &items[1..] {
            if item.epoch_secs < min_epoch_secs {
                min_epoch_secs = item.epoch_secs;
            }
            let key = (item.epoch_secs, item.seq);
            if key > last_key {
                last_key = key;
            }
        }
        let (last_epoch_secs, last_seq) = last_key;
        let first_ts = UtcTimestamp::from_epoch_secs(min_epoch_secs).format_rfc3339();
        let last_ts = UtcTimestamp::from_epoch_secs(last_epoch_secs).format_rfc3339();
        let core = CoreMetrics::from_records(items.into_iter().map(|i| &i.record));
        out.push(VersionGroupSummary { build: build.to_string(), first_ts, last_ts, last_epoch_secs, last_seq, core });
    }

    out.sort_by(|a, b| {
        b.last_epoch_secs
            .cmp(&a.last_epoch_secs)
            .then_with(|| b.last_seq.cmp(&a.last_seq))
            .then_with(|| b.core.total_calls.cmp(&a.core.total_calls))
            .then_with(|| a.build.cmp(&b.build))
    });
    out
}

fn defect_to_json(rec: &CallRecord, allow_context: bool) -> Value {
    let mut obj = Map::new();
    obj.insert("ts".into(), Value::from(rec.ts.as_str()));
    obj.insert("build".into(), Value::from(rec.build.as_str()));
    obj.insert("tool".into(), Value::from(rec.tool.as_str()));
    obj.insert("outcome".into(), Value::from(rec.outcome.as_str()));
    obj.insert("blame".into(), Value::from(rec.blame.as_str()));
    if let Some(code) = &rec.error_code {
        obj.insert("error_code".into(), Value::from(code.as_str()));
    }
    if let Some(sub) = rec.error_subcode {
        obj.insert("error_subcode".into(), Value::from(sub.as_str()));
    }
    if let Some(stage) = rec.stage {
        obj.insert("stage".into(), Value::from(stage.as_str()));
    }
    if let Some(conf) = rec.confidence {
        obj.insert("confidence".into(), Value::from(conf.as_str()));
    }
    if let Some(os) = rec.os_error {
        obj.insert("os_error".into(), Value::from(os));
    }
    if let Some(line) = rec.error_line {
        obj.insert("error_line".into(), Value::from(line));
    }
    for (k, flag) in [
        ("unclean", rec.unclean),
        ("spill_failed", rec.spill_failed),
        ("job_release_failed", rec.job_release_failed),
        ("pump_io_error", rec.pump_io_error),
    ] {
        if flag {
            obj.insert(k.into(), Value::Bool(true));
        }
    }
    if allow_context {
        if let Some(cwd) = &rec.cwd_name {
            obj.insert("cwd_name".into(), Value::from(cwd.as_str()));
        }
        if let Some(head) = &rec.error_head {
            obj.insert("error_head".into(), Value::from(head.as_str()));
        }
        if let Some(prev) = &rec.input_preview {
            obj.insert("input_preview".into(), Value::from(prev.as_str()));
        }
    }
    Value::Object(obj)
}
