//! `agy-ptc stats` 核心指标单趟聚合、分层比率与分位计算。
//!
//! 供同级 `cli` 子模块复用（全局汇总与 `--by-version` 版本分组共用同一套口径）；
//! 本模块仅依赖同模块 `record` 与 `serde_json`。

use serde_json::{Value, json};

use super::record::{Blame, CallRecord, Confidence, HelperStats, Outcome, StashStats, Tool};

/// 十进制大输出阈值（50,000 B），用于大输出计数与分层缩减率口径。
const LARGE_BYTES_THRESHOLD: u64 = 50_000;
/// 长任务耗时阈值（60,000 ms），以 `total_ms >= SLOW_MS_THRESHOLD` 判定。
const SLOW_MS_THRESHOLD: u64 = 60_000;
/// “单命令疑似透传”允许的最大脚本行数（超出视为正常编排脚本；缺失 `code_lines` 的旧记录保持兼容）。
const SINGLE_RUN_PASSTHROUGH_MAX_LINES: u64 = 8;

/// 单类耗时的样本数与分位汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LatencySummary {
    pub(super) samples: u64,
    pub(super) p50: Option<u64>,
    pub(super) p95: Option<u64>,
    pub(super) max: Option<u64>,
}

impl LatencySummary {
    fn from_samples(mut values: Vec<u64>) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        values.sort_unstable();
        Self {
            samples: values.len() as u64,
            p50: nearest_rank_percentile(&values, 50),
            p95: nearest_rank_percentile(&values, 95),
            max: values.last().copied(),
        }
    }

    pub(super) fn to_json(self) -> Value {
        json!({
            "samples": self.samples,
            "p50": self.p50,
            "p95": self.p95,
            "max": self.max,
        })
    }

    pub(super) fn format_text(self) -> String {
        let fmt_ms = |v: Option<u64>| v.map_or_else(|| "-".to_string(), |n| format!("{n}ms"));
        format!("P50={}, P95={}, Max={}（样本={}）", fmt_ms(self.p50), fmt_ms(self.p95), fmt_ms(self.max), self.samples)
    }
}

/// `run_code` 子命令批处理与路由结构统计（`summary.helpers`）。
#[derive(Debug, Clone, Default)]
pub(super) struct HelpersMetrics {
    pub(super) samples: u64,
    pub(super) totals: HelperStats,
    pub(super) calls_total: u64,
    pub(super) avg_per_run_code: Option<f64>,
    pub(super) ok_samples: u64,
    pub(super) zero_helper: u64,
    pub(super) single_helper: u64,
    pub(super) multi_helper: u64,
    pub(super) p50_per_run_code: Option<u64>,
    pub(super) active_samples: u64,
    pub(super) active_p50_per_run_code: Option<u64>,
    pub(super) single_run_passthrough: u64,
    pub(super) single_run_passthrough_ratio: Option<f64>,
    pub(super) concurrency: ConcurrencyMetrics,
}

/// 子命令排队与峰值并发；只统计 `queued` 与 `peak_concurrency` 都上报过的调用（`Some(0)` 也算）。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ConcurrencyMetrics {
    pub(super) samples: u64,
    pub(super) queued_calls: u64,
    pub(super) queued_helpers_total: u64,
    pub(super) peak_max: Option<u64>,
    pub(super) multi_samples: u64,
    pub(super) serial_multi_calls: u64,
}

impl ConcurrencyMetrics {
    /// 合格多命令样本中槽位峰值为 1 的比例；零样本返回 `None`。
    pub(super) fn serial_multi_ratio(&self) -> Option<f64> {
        round_ratio4_u128(u128::from(self.serial_multi_calls), u128::from(self.multi_samples))
    }
}

/// 会话暂存 `store()`/`load()` 成功次数汇总（`summary.stash`）。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct StashMetrics {
    pub(super) samples: u64,
    pub(super) totals: StashStats,
}

impl StashMetrics {
    fn record(&mut self, s: StashStats) {
        self.samples += 1;
        self.totals.writes = self.totals.writes.saturating_add(s.writes);
        self.totals.reads = self.totals.reads.saturating_add(s.reads);
        self.totals.hits = self.totals.hits.saturating_add(s.hits);
        self.totals.deletes = self.totals.deletes.saturating_add(s.deletes);
    }

    /// 命中率 `hits / reads`；没有读取时为 `None`。
    pub(super) fn hit_rate(&self) -> Option<f64> {
        round_ratio4_u128(u128::from(self.totals.hits), u128::from(self.totals.reads))
    }
}

/// 渲染前后字节对比与全插件返回字节分布（`summary.render_bytes`）。
#[derive(Debug, Clone, Default)]
pub(super) struct RenderBytesMetrics {
    pub(super) samples: u64,
    pub(super) raw_bytes: u64,
    pub(super) returned_bytes: u64,
    pub(super) ratio: Option<f64>,
    pub(super) returned_samples: u64,
    pub(super) returned_avg: Option<u64>,
    pub(super) returned_p50: Option<u64>,
    pub(super) returned_p95: Option<u64>,
    pub(super) returned_max: Option<u64>,
}

/// `run_code` 程序内过滤参考量与 `filter_eligible` 分层缩减指标（`summary.helper_filter`）。
#[derive(Debug, Clone, Default)]
pub(super) struct HelperFilterMetrics {
    pub(super) samples: u64,
    pub(super) helper_bytes: u64,
    pub(super) returned_bytes: u64,
    pub(super) ratio: Option<f64>,
    pub(super) eligible_samples: u64,
    pub(super) eligible_helper_bytes: u64,
    pub(super) eligible_raw_bytes: u64,
    pub(super) eligible_returned_bytes: u64,
    pub(super) raw_to_helper_ratio: Option<f64>,
    pub(super) returned_to_helper_ratio: Option<f64>,
    pub(super) per_call_raw_ratio_p50: Option<f64>,
    pub(super) large_helper_50kb_samples: u64,
    pub(super) large_helper_50kb_compressed: u64,
    pub(super) large_helper_50kb_compress_ratio: Option<f64>,
}

/// 输出控制标志、落盘率与大输出计数（`summary.output_flags`）。
#[derive(Debug, Clone, Default)]
pub(super) struct OutputFlagsMetrics {
    pub(super) truncated: u64,
    pub(super) error_truncated: u64,
    pub(super) spilled: u64,
    pub(super) spill_truncated: u64,
    pub(super) spill_failed: u64,
    pub(super) return_truncated: u64,
    pub(super) spill_rate: Option<f64>,
    pub(super) large_raw_50kb: u64,
    pub(super) run_code_large_raw_50kb: u64,
    pub(super) spill_sources: SpillSources,
}

/// 落盘来源五桶（`summary.output_flags.spill_sources`），之和恒等于 `spilled`。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SpillSources {
    pub(super) run: u64,
    pub(super) zero_helper: u64,
    pub(super) single_pass: u64,
    pub(super) multi_pass: u64,
    pub(super) other: u64,
}

impl SpillSources {
    /// 按工具、子命令数和 `raw / helper` 比例归入唯一一桶；只对已落盘的记录调用。
    fn record(&mut self, r: &CallRecord) {
        let raw = r.raw_bytes.unwrap_or(0);
        let bucket = match (r.tool, r.helpers.map(|h| (h.total_commands(), h.helper_bytes))) {
            (Tool::Run, _) => &mut self.run,
            (Tool::RunCode, Some((0, _))) => &mut self.zero_helper,
            (Tool::RunCode, Some((1, helper))) if is_passthrough_ratio(raw, helper) => &mut self.single_pass,
            (Tool::RunCode, Some((2.., helper))) if is_at_least_85pct(raw, helper) => &mut self.multi_pass,
            _ => &mut self.other,
        };
        *bucket += 1;
    }
}

/// 耗时分位与长任务/非排队整段超时统计（`summary.latency_ms`）。
#[derive(Debug, Clone, Default)]
pub(super) struct LatencyMetrics {
    pub(super) total: LatencySummary,
    pub(super) exec: LatencySummary,
    pub(super) queue: LatencySummary,
    pub(super) slow_60s_calls: u64,
    pub(super) slow_60s_rate: Option<f64>,
    pub(super) timeout_calls: u64,
    pub(super) timeout_rate: Option<f64>,
}

/// 6 类归因漏斗与独立辅助标志。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct BlameMetrics {
    pub(super) ok: u64,
    pub(super) plugin_defect: u64,
    pub(super) plugin_defect_confirmed: u64,
    pub(super) plugin_defect_suspect: u64,
    pub(super) env_setup: u64,
    pub(super) caller_misuse: u64,
    pub(super) caller_code_error: u64,
    pub(super) workload_limit: u64,
    pub(super) unclean: u64,
    pub(super) job_release_failed: u64,
    pub(super) pump_io_error: u64,
    pub(super) clamped: u64,
}

impl BlameMetrics {
    fn record(&mut self, r: &CallRecord) {
        if r.unclean {
            self.unclean += 1;
        }
        if r.job_release_failed {
            self.job_release_failed += 1;
        }
        if r.pump_io_error {
            self.pump_io_error += 1;
        }
        if !r.clamped.is_empty() {
            self.clamped += 1;
        }
        match r.blame {
            Blame::Ok => self.ok += 1,
            Blame::PluginDefect => {
                self.plugin_defect += 1;
                match r.confidence {
                    Some(Confidence::Confirmed) => self.plugin_defect_confirmed += 1,
                    Some(Confidence::Suspect) | None => self.plugin_defect_suspect += 1,
                }
            }
            Blame::EnvSetup => self.env_setup += 1,
            Blame::CallerMisuse => self.caller_misuse += 1,
            Blame::CallerCodeError => self.caller_code_error += 1,
            Blame::WorkloadLimit => self.workload_limit += 1,
        }
    }
}

/// 全局汇总与 `--by-version` 复用的核心指标聚合结果（不含全局错误热点与缺陷排序）。
#[derive(Debug, Clone, Default)]
pub(super) struct CoreMetrics {
    pub(super) total_calls: u64,
    pub(super) run_code_calls: u64,
    pub(super) run_calls: u64,
    pub(super) run_exited_calls: u64,
    pub(super) unknown_calls: u64,
    pub(super) ok_rate: f64,
    pub(super) helpers: HelpersMetrics,
    pub(super) render_bytes: RenderBytesMetrics,
    pub(super) helper_filter: HelperFilterMetrics,
    pub(super) output_flags: OutputFlagsMetrics,
    pub(super) latency: LatencyMetrics,
    pub(super) blame: BlameMetrics,
    pub(super) stash: StashMetrics,
}

impl CoreMetrics {
    /// 从一组调用记录聚合核心指标，供全局汇总与版本分组复用。
    pub(super) fn from_records<'a, I>(records: I) -> Self
    where
        I: IntoIterator<Item = &'a CallRecord>,
    {
        let iter = records.into_iter();
        let (lower, _) = iter.size_hint();
        let mut acc = CoreMetricsAccumulator::with_capacity(lower);
        for rec in iter {
            acc.push(rec);
        }
        acc.finish()
    }
}

/// 单次 `filter_eligible` 调用的原始输出字节与子命令总字节样本，用于精确比率排序。
#[derive(Debug, Clone, Copy)]
struct RatioSample {
    raw_bytes: u64,
    helper_bytes: u64,
}

#[derive(Default)]
struct HelpersAccumulator {
    samples: u64,
    totals: HelperStats,
    ok_samples: u64,
    zero_helper: u64,
    single_helper: u64,
    multi_helper: u64,
    ok_counts: Vec<u64>,
    active_counts: Vec<u64>,
    single_run_passthrough: u64,
    concurrency: ConcurrencyMetrics,
}

impl HelpersAccumulator {
    fn record(
        &mut self,
        h: HelperStats,
        is_ok_outcome: bool,
        raw_bytes: Option<u64>,
        code_lines: Option<u64>,
        has_stash: bool,
    ) {
        self.samples += 1;
        self.totals.run = self.totals.run.saturating_add(h.run);
        self.totals.pwsh = self.totals.pwsh.saturating_add(h.pwsh);
        self.totals.bash = self.totals.bash.saturating_add(h.bash);
        self.totals.non_zero = self.totals.non_zero.saturating_add(h.non_zero);
        self.totals.spawn_error = self.totals.spawn_error.saturating_add(h.spawn_error);
        self.totals.timed_out = self.totals.timed_out.saturating_add(h.timed_out);
        self.totals.truncated = self.totals.truncated.saturating_add(h.truncated);
        self.totals.helper_bytes = self.totals.helper_bytes.saturating_add(h.helper_bytes);
        if let (Some(queued), Some(peak)) = (h.queued, h.peak_concurrency) {
            let c = &mut self.concurrency;
            c.samples += 1;
            c.queued_calls += u64::from(queued > 0);
            c.queued_helpers_total = c.queued_helpers_total.saturating_add(queued);
            c.peak_max = c.peak_max.max(Some(peak));
            if is_ok_outcome && h.total_commands().saturating_sub(h.spawn_error) >= 2 && peak >= 1 {
                c.multi_samples += 1;
                if peak == 1 {
                    c.serial_multi_calls += 1;
                }
            }
        }
        if is_ok_outcome {
            let count = h.total_commands();
            self.ok_samples += 1;
            self.ok_counts.push(count);
            match count {
                0 => self.zero_helper += 1,
                1 => {
                    self.single_helper += 1;
                    self.active_counts.push(1);
                }
                _ => {
                    self.multi_helper += 1;
                    self.active_counts.push(count);
                }
            }
            if h.helper_bytes > 0
                && let Some(raw) = raw_bytes
                && h.run == 1
                && h.pwsh == 0
                && h.bash == 0
                && is_passthrough_ratio(raw, h.helper_bytes)
                && !has_stash
                && code_lines.is_none_or(|n| n <= SINGLE_RUN_PASSTHROUGH_MAX_LINES)
            {
                self.single_run_passthrough += 1;
            }
        }
    }

    fn finish(mut self) -> HelpersMetrics {
        let calls_total = self.totals.total_commands();
        let avg_per_run_code = if self.samples > 0 {
            Some(((calls_total as f64 / self.samples as f64) * 100.0).round() / 100.0)
        } else {
            None
        };
        self.ok_counts.sort_unstable();
        self.active_counts.sort_unstable();
        let active_samples = self.single_helper + self.multi_helper;
        HelpersMetrics {
            samples: self.samples,
            totals: self.totals,
            calls_total,
            avg_per_run_code,
            ok_samples: self.ok_samples,
            zero_helper: self.zero_helper,
            single_helper: self.single_helper,
            multi_helper: self.multi_helper,
            p50_per_run_code: nearest_rank_percentile(&self.ok_counts, 50),
            active_samples,
            active_p50_per_run_code: nearest_rank_percentile(&self.active_counts, 50),
            single_run_passthrough: self.single_run_passthrough,
            single_run_passthrough_ratio: round_ratio4_u128(
                u128::from(self.single_run_passthrough),
                u128::from(self.ok_samples),
            ),
            concurrency: self.concurrency,
        }
    }
}

#[derive(Default)]
struct RenderAccumulator {
    samples: u64,
    raw_bytes: u128,
    returned_bytes: u128,
    returned_vals: Vec<u64>,
    returned_sum: u128,
}

impl RenderAccumulator {
    fn record(&mut self, raw_bytes: Option<u64>, returned_bytes: Option<u64>) {
        if let Some(ret) = returned_bytes {
            self.returned_vals.push(ret);
            self.returned_sum += u128::from(ret);
        }
        if let (Some(raw), Some(ret)) = (raw_bytes, returned_bytes) {
            self.samples += 1;
            self.raw_bytes += u128::from(raw);
            self.returned_bytes += u128::from(ret);
        }
    }

    fn finish(mut self) -> RenderBytesMetrics {
        self.returned_vals.sort_unstable();
        let returned_samples = self.returned_vals.len() as u64;
        RenderBytesMetrics {
            samples: self.samples,
            raw_bytes: saturating_u64(self.raw_bytes),
            returned_bytes: saturating_u64(self.returned_bytes),
            ratio: round_ratio4_u128(self.returned_bytes, self.raw_bytes),
            returned_samples,
            returned_avg: round_mean_u64(self.returned_sum, returned_samples),
            returned_p50: nearest_rank_percentile(&self.returned_vals, 50),
            returned_p95: nearest_rank_percentile(&self.returned_vals, 95),
            returned_max: self.returned_vals.last().copied(),
        }
    }
}

#[derive(Default)]
struct FilterAccumulator {
    samples: u64,
    helper_bytes: u128,
    returned_bytes: u128,
    eligible_samples: u64,
    eligible_helper_bytes: u128,
    eligible_raw_bytes: u128,
    eligible_returned_bytes: u128,
    eligible_paired_helper_bytes: u128,
    eligible_raw_helper_samples: Vec<RatioSample>,
    large_helper_50kb_samples: u64,
    large_helper_50kb_compressed: u64,
}

impl FilterAccumulator {
    fn record(&mut self, helper_bytes: u64, is_ok_outcome: bool, raw_bytes: Option<u64>, returned_bytes: Option<u64>) {
        if let Some(ret) = returned_bytes {
            self.samples += 1;
            self.helper_bytes += u128::from(helper_bytes);
            self.returned_bytes += u128::from(ret);
        }
        if is_ok_outcome
            && helper_bytes > 0
            && let Some(raw) = raw_bytes
        {
            self.eligible_samples += 1;
            self.eligible_helper_bytes += u128::from(helper_bytes);
            self.eligible_raw_bytes += u128::from(raw);
            self.eligible_raw_helper_samples.push(RatioSample { raw_bytes: raw, helper_bytes });
            if let Some(ret) = returned_bytes {
                self.eligible_returned_bytes += u128::from(ret);
                self.eligible_paired_helper_bytes += u128::from(helper_bytes);
            }
            if helper_bytes >= LARGE_BYTES_THRESHOLD {
                self.large_helper_50kb_samples += 1;
                if is_compressed_under_80pct(raw, helper_bytes) {
                    self.large_helper_50kb_compressed += 1;
                }
            }
        }
    }

    fn finish(mut self) -> HelperFilterMetrics {
        HelperFilterMetrics {
            samples: self.samples,
            helper_bytes: saturating_u64(self.helper_bytes),
            returned_bytes: saturating_u64(self.returned_bytes),
            ratio: round_ratio4_u128(self.returned_bytes, self.helper_bytes),
            eligible_samples: self.eligible_samples,
            eligible_helper_bytes: saturating_u64(self.eligible_helper_bytes),
            eligible_raw_bytes: saturating_u64(self.eligible_raw_bytes),
            eligible_returned_bytes: saturating_u64(self.eligible_returned_bytes),
            raw_to_helper_ratio: round_ratio4_u128(self.eligible_raw_bytes, self.eligible_helper_bytes),
            returned_to_helper_ratio: round_ratio4_u128(
                self.eligible_returned_bytes,
                self.eligible_paired_helper_bytes,
            ),
            per_call_raw_ratio_p50: nearest_rank_ratio_p50(&mut self.eligible_raw_helper_samples),
            large_helper_50kb_samples: self.large_helper_50kb_samples,
            large_helper_50kb_compressed: self.large_helper_50kb_compressed,
            large_helper_50kb_compress_ratio: round_ratio4_u128(
                u128::from(self.large_helper_50kb_compressed),
                u128::from(self.large_helper_50kb_samples),
            ),
        }
    }
}

#[derive(Default)]
struct OutputFlagsAccumulator {
    truncated: u64,
    error_truncated: u64,
    spilled: u64,
    spill_truncated: u64,
    spill_failed: u64,
    return_truncated: u64,
    large_raw_50kb: u64,
    run_code_large_raw_50kb: u64,
    spill_sources: SpillSources,
}

impl OutputFlagsAccumulator {
    fn record(&mut self, r: &CallRecord) {
        if let Some(raw) = r.raw_bytes
            && raw >= LARGE_BYTES_THRESHOLD
        {
            self.large_raw_50kb += 1;
            if r.tool == Tool::RunCode {
                self.run_code_large_raw_50kb += 1;
            }
        }
        if r.truncated {
            self.truncated += 1;
        }
        if r.error_truncated {
            self.error_truncated += 1;
        }
        if r.spilled {
            self.spilled += 1;
            self.spill_sources.record(r);
        }
        if r.spill_truncated {
            self.spill_truncated += 1;
        }
        if r.spill_failed {
            self.spill_failed += 1;
        }
        if r.return_truncated {
            self.return_truncated += 1;
        }
    }

    fn finish(self, total_calls: u64) -> OutputFlagsMetrics {
        OutputFlagsMetrics {
            truncated: self.truncated,
            error_truncated: self.error_truncated,
            spilled: self.spilled,
            spill_truncated: self.spill_truncated,
            spill_failed: self.spill_failed,
            return_truncated: self.return_truncated,
            spill_rate: round_ratio4_u128(u128::from(self.spilled), u128::from(total_calls)),
            large_raw_50kb: self.large_raw_50kb,
            run_code_large_raw_50kb: self.run_code_large_raw_50kb,
            spill_sources: self.spill_sources,
        }
    }
}

#[derive(Default)]
struct LatencyAccumulator {
    total_ms: Vec<u64>,
    exec_ms: Vec<u64>,
    queue_ms: Vec<u64>,
    slow_60s_calls: u64,
    timeout_calls: u64,
}

impl LatencyAccumulator {
    fn with_capacity(cap: usize) -> Self {
        Self { total_ms: Vec::with_capacity(cap), ..Self::default() }
    }

    fn record(&mut self, r: &CallRecord) {
        self.total_ms.push(r.total_ms);
        if let Some(e) = r.exec_ms {
            self.exec_ms.push(e);
        }
        if let Some(q) = r.queue_ms {
            self.queue_ms.push(q);
        }
        if r.total_ms >= SLOW_MS_THRESHOLD {
            self.slow_60s_calls += 1;
        }
        if r.outcome == Outcome::Timeout {
            self.timeout_calls += 1;
        }
    }

    fn finish(self, total_calls: u64) -> LatencyMetrics {
        LatencyMetrics {
            total: LatencySummary::from_samples(self.total_ms),
            exec: LatencySummary::from_samples(self.exec_ms),
            queue: LatencySummary::from_samples(self.queue_ms),
            slow_60s_calls: self.slow_60s_calls,
            slow_60s_rate: round_ratio4_u128(u128::from(self.slow_60s_calls), u128::from(total_calls)),
            timeout_calls: self.timeout_calls,
            timeout_rate: round_ratio4_u128(u128::from(self.timeout_calls), u128::from(total_calls)),
        }
    }
}

/// 单趟流式核心指标累加器：允许全局报表在同一次遍历中叠加错误热点与缺陷采集。
#[derive(Default)]
pub(super) struct CoreMetricsAccumulator {
    total_calls: u64,
    run_code_calls: u64,
    run_calls: u64,
    run_exited_calls: u64,
    unknown_calls: u64,
    helpers: HelpersAccumulator,
    render: RenderAccumulator,
    filter: FilterAccumulator,
    flags: OutputFlagsAccumulator,
    latency: LatencyAccumulator,
    blame: BlameMetrics,
    stash: StashMetrics,
}

impl CoreMetricsAccumulator {
    pub(super) fn with_capacity(cap: usize) -> Self {
        Self { latency: LatencyAccumulator::with_capacity(cap), ..Self::default() }
    }

    pub(super) fn push(&mut self, r: &CallRecord) {
        self.total_calls += 1;
        self.latency.record(r);
        self.render.record(r.raw_bytes, r.returned_bytes);
        self.flags.record(r);
        self.blame.record(r);

        let is_ok_outcome = matches!(r.outcome, Outcome::Completed | Outcome::Exited);
        match r.tool {
            Tool::RunCode => {
                self.run_code_calls += 1;
                if let Some(h) = r.helpers {
                    self.helpers.record(h, is_ok_outcome, r.raw_bytes, r.code_lines, r.stash.is_some());
                    self.filter.record(h.helper_bytes, is_ok_outcome, r.raw_bytes, r.returned_bytes);
                }
                if let Some(s) = r.stash {
                    self.stash.record(s);
                }
            }
            Tool::Run => {
                self.run_calls += 1;
                if r.outcome == Outcome::Exited {
                    self.run_exited_calls += 1;
                }
            }
            Tool::Unknown => self.unknown_calls += 1,
        }
    }

    pub(super) fn finish(self) -> CoreMetrics {
        let total_calls = self.total_calls;
        CoreMetrics {
            total_calls,
            run_code_calls: self.run_code_calls,
            run_calls: self.run_calls,
            run_exited_calls: self.run_exited_calls,
            unknown_calls: self.unknown_calls,
            ok_rate: round_ratio4_u128(u128::from(self.blame.ok), u128::from(total_calls)).unwrap_or(0.0),
            helpers: self.helpers.finish(),
            render_bytes: self.render.finish(),
            helper_filter: self.filter.finish(),
            output_flags: self.flags.finish(total_calls),
            latency: self.latency.finish(total_calls),
            blame: self.blame,
            stash: self.stash,
        }
    }
}

fn saturating_u64(v: u128) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}

fn round_ratio4_u128(num: u128, den: u128) -> Option<f64> {
    if den == 0 { None } else { Some(((num as f64 / den as f64) * 10_000.0).round() / 10_000.0) }
}

/// 算术均值四舍五入至整数字节（half-up），避免大整数转 `f64` 精度损失。
fn round_mean_u64(sum: u128, count: u64) -> Option<u64> {
    if count == 0 {
        return None;
    }
    let n = u128::from(count);
    let q = sum / n;
    let rem = sum % n;
    let rounded = if rem * 2 >= n { q + 1 } else { q };
    Some(saturating_u64(rounded))
}

/// 疑似透传比例判断（`raw / helper ∈ [85%, 115%]`），使用 `u128` 整数乘法防止 `u64` 溢出。
fn is_passthrough_ratio(raw_bytes: u64, helper_bytes: u64) -> bool {
    is_at_least_85pct(raw_bytes, helper_bytes) && u128::from(raw_bytes) * 100 <= u128::from(helper_bytes) * 115
}

/// 近似全量输出判断（`raw / helper >= 85%`，分母为 0 时不成立），使用 `u128` 整数乘法防止 `u64` 溢出。
fn is_at_least_85pct(raw_bytes: u64, helper_bytes: u64) -> bool {
    helper_bytes > 0 && u128::from(raw_bytes) * 100 >= u128::from(helper_bytes) * 85
}

/// 输出缩减比例判断（`raw / helper < 80%`），使用 `u128` 整数乘法防止 `u64` 溢出。
fn is_compressed_under_80pct(raw_bytes: u64, helper_bytes: u64) -> bool {
    helper_bytes > 0 && u128::from(raw_bytes) * 100 < u128::from(helper_bytes) * 80
}

/// 逐次 `RatioSample` 升序最近秩 P50（`u128` 交叉相乘精确排序，四舍五入至 4 位小数）。
fn nearest_rank_ratio_p50(samples: &mut [RatioSample]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable_by(|a, b| {
        (u128::from(a.raw_bytes) * u128::from(b.helper_bytes))
            .cmp(&(u128::from(b.raw_bytes) * u128::from(a.helper_bytes)))
    });
    let rank = (samples.len() * 50).div_ceil(100);
    let sample = samples.get(rank.saturating_sub(1))?;
    round_ratio4_u128(u128::from(sample.raw_bytes), u128::from(sample.helper_bytes))
}

/// 最近秩（nearest-rank）百分位计算：输入需已按升序排列，`pct` 取 `1..=100`。
pub(super) fn nearest_rank_percentile(sorted: &[u64], pct: usize) -> Option<u64> {
    if sorted.is_empty() || pct == 0 {
        return None;
    }
    let p = pct.min(100);
    let rank = (sorted.len() * p).div_ceil(100);
    sorted.get(rank.saturating_sub(1)).copied()
}
