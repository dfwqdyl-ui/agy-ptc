//! 调用统计与报错归因复盘模块（仅依赖 `config`）。
//!
//! 子模块划分：
//! - `build_meta`：构建版本标识格式校验与组装
//! - `time`：UTC 时间戳、日历日与月文件名解析
//! - `record`：JSONL `v: 1` 记录模型、归因枚举与 4096 字节硬上限序列化
//! - `path`：本机卷校验、逐级重解析点拦截、安全打开句柄与跨进程排他锁
//! - `writer`：有界后台写入队列、写入线程、残尾补换行与有界排空
//! - `metrics`：核心指标单趟聚合、分层比率与分位计算
//! - `cli`：`agy-ptc stats` CLI 参数解析、容错读取与汇总输出

#[allow(dead_code)]
pub mod build_meta;
pub mod cli;
mod metrics;
pub mod path;
pub mod record;
pub mod time;
pub mod writer;

#[allow(unused_imports)]
pub use record::{Blame, CallRecord, Confidence, ErrorSubcode, HelperStats, Outcome, Stage, StashStats, Tool};
#[allow(unused_imports)]
pub use writer::{SHUTDOWN_DRAIN_TIMEOUT, StatsDrain, StatsWriter, cleanup_expired_on_startup, start_writer};

/// 编译期构建版本标识（由 `build.rs` 通过 `PTC_BUILD_ID` 注入，受控 ASCII 字符集且 ≤ 64 字节）。
pub fn build_id() -> &'static str {
    env!("PTC_BUILD_ID")
}

#[cfg(test)]
mod tests;
