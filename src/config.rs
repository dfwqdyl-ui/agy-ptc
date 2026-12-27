//! 环境变量命名约定：正式配置用 `AGY_PTC_*`，测试专用（只允许把上限调小、或把目录改到测试目录）用 `AGY_PTC_TEST_*`。
//! 新增变量时在这里一行加一个常量，并写清默认值。

use std::path::PathBuf;

/// 正式：运行时单文件路径覆写。默认是 exe 同目录下的 `agy-ptc-runtime.cjs`。
pub const RUNTIME: &str = "AGY_PTC_RUNTIME";
/// 正式：Node 可执行文件路径覆写。默认从 PATH 找 `node.exe`。
pub const NODE: &str = "AGY_PTC_NODE";
/// 正式：pwsh() 使用的 `pwsh.exe` 路径覆写。默认从 PATH 找，再找 `%ProgramFiles%\PowerShell\7\pwsh.exe`。
/// 由 Node 运行时在程序开始前从继承的环境读取（runtime/src/bootstrap.cjs）；Rust 侧只在 doctor 里查它是否设置，
/// 用来注明路径来源。
pub const PWSH: &str = "AGY_PTC_PWSH";

/// 测试专用：agy-ptc 自己的临时文件根目录（结果文件等）。默认是系统临时目录下的 `agy-ptc`。
pub const TEST_TEMP_DIR: &str = "AGY_PTC_TEST_TEMP_DIR";
/// 测试专用：设了它时，每次执行的 Job 以 `Local\<前缀>-<序号>` 命名（序号从 1 起），供测试检查 Job 归属。
pub const TEST_JOB_NAME_PREFIX: &str = "AGY_PTC_TEST_JOB_NAME_PREFIX";
/// 测试专用：设了它时，缺少 PowerShell 7 等外部运行时的用例直接失败，而不是打印 SKIPPED 后返回。只由测试代码读取。
#[allow(dead_code)]
pub const TEST_REQUIRE_ALL: &str = "AGY_PTC_TEST_REQUIRE_ALL";
/// 正式：bash() 使用的 Git Bash（`bash.exe`）路径覆写；指向的文件不存在或位于 System32 等系统目录时报错，不回退。
/// 默认从 PATH 上 git.exe 所在目录逐级向上找 Git 安装根，再查注册表 GitForWindows，再查常见安装路径。
/// 由 Node 运行时在程序开始前从继承的环境读取（runtime/src/bootstrap.cjs）；Rust 侧只在 doctor 里查它是否设置，
/// 用来注明路径来源。
pub const BASH: &str = "AGY_PTC_BASH";
/// 测试专用：设了它时，bash() 定位 Git Bash 跳过注册表步骤，供测试模拟"找不到 Git Bash"。只由 Node 运行时读取。
#[allow(dead_code)]
pub const TEST_NO_GIT_REGISTRY: &str = "AGY_PTC_TEST_NO_GIT_REGISTRY";
/// 测试专用：把 run()/pwsh()/bash() 单条命令的采集上限（stdout+stderr 合计，默认 32 MiB）调小，只能调小。
/// 只由 Node 运行时在加载 helper 时读取（runtime/src/helper.cjs）。
#[allow(dead_code)]
pub const TEST_CAPTURE_CAP_BYTES: &str = "AGY_PTC_TEST_CAPTURE_CAP_BYTES";
/// 测试专用：把同一程序内所有正在执行的 run()/pwsh()/bash() 共享的采集总额度（默认 128 MiB）调小，只能调小。
/// 只由 Node 运行时在加载 helper 时读取（runtime/src/helper.cjs）。
#[allow(dead_code)]
pub const TEST_CAPTURE_TOTAL_BYTES: &str = "AGY_PTC_TEST_CAPTURE_TOTAL_BYTES";

/// 测试专用：设置后才跑验收测试里的重量级用例（大输出并发、浸泡），否则打印 SKIPPED 后返回。只由测试代码读取。
#[allow(dead_code)]
pub const TEST_HEAVY: &str = "AGY_PTC_TEST_HEAVY";
/// 测试专用：`1` 时跑性能回归判定，`record` 时重新测量并写入 perf/baseline.json（tests/accept_perf.rs）；
/// 同时控制统计开关 A/B 的 P95 对照（tests/it/stats_cli_and_perf.rs，设为 `1` 或 `record` 时运行）。只由测试代码读取。
#[allow(dead_code)]
pub const TEST_PERF: &str = "AGY_PTC_TEST_PERF";
/// 测试专用：换掉历史命令回放封闭层（tests/it/replay_hermetic.rs）的被测 `agy-ptc.exe`，默认是本次构建的产物。
/// 与 `TEST_REPLAY_RUNTIME` 配合，用旧构建证明回放用例能变红（见 tests/replay/README.md）。只由测试代码读取。
#[allow(dead_code)]
pub const TEST_REPLAY_EXE: &str = "AGY_PTC_TEST_REPLAY_EXE";
/// 测试专用：换掉历史命令回放封闭层的被测运行时单文件，默认是本次构建配套的 `agy-ptc-runtime.cjs`。只由测试代码读取。
#[allow(dead_code)]
pub const TEST_REPLAY_RUNTIME: &str = "AGY_PTC_TEST_REPLAY_RUNTIME";
/// 测试专用：设为 `"1"` 时，全部黑盒集成测试均覆盖 `server/discover` 与 `initialize` 双握手矩阵；
/// 未设置或非 `"1"` 时仅协议契约专项跑双握手，其余业务用例跑宿主实际使用的 `server/discover`。只由测试代码读取。
#[allow(dead_code)]
pub const TEST_ALL_HANDSHAKES: &str = "AGY_PTC_TEST_ALL_HANDSHAKES";

/// 运行时单文件的文件名。
pub const RUNTIME_FILE_NAME: &str = "agy-ptc-runtime.cjs";

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// 变量是否设了非空值。
pub fn is_set(name: &str) -> bool {
    var(name).is_some()
}

pub fn runtime_override() -> Option<PathBuf> {
    var(RUNTIME).map(PathBuf::from)
}

pub fn node_override() -> Option<PathBuf> {
    var(NODE).map(PathBuf::from)
}

/// agy-ptc 的临时根目录。下面几个子目录（`spill`、`bash-scripts`、`runs`、`stash`）都在这里定义，启动清理按同一阈值清它们。
pub fn temp_root() -> PathBuf {
    var(TEST_TEMP_DIR).map(PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("agy-ptc"))
}

/// 落盘目录：`<临时根>\spill`（`output` 写入超出预算的完整输出，启动清理也清它）。
pub fn spill_dir() -> PathBuf {
    temp_root().join("spill")
}

/// bash() 的临时脚本目录：`<临时根>\bash-scripts`（经负载交给运行时，启动清理也清它）。
pub fn script_dir() -> PathBuf {
    temp_root().join("bash-scripts")
}

/// 每次执行的结果目录的父目录：`<临时根>\runs`（启动清理也清它下面过期的子目录）。
pub fn runs_dir() -> PathBuf {
    temp_root().join("runs")
}

/// `store()`/`load()` 的暂存根目录：`<临时根>\stash`，下面每个 MCP 会话一个子目录。
/// 先变成绝对路径并统一成 `\`、消掉 `.`/`..`：路径还要接上会话、cwd 哈希和文件名，超过 260 字符时 `std::fs` 只认这种写法。
pub fn stash_dir() -> PathBuf {
    let root = temp_root();
    std::path::absolute(&root).unwrap_or(root).join("stash")
}

pub fn test_job_name_prefix() -> Option<String> {
    var(TEST_JOB_NAME_PREFIX)
}

/// 正式：同时运行的程序数上限。默认 4，钳到 1–16（spec 1.2"计时"）。
pub const MAX_CONCURRENCY: &str = "AGY_PTC_MAX_CONCURRENCY";
/// 测试专用：把并发硬上限 16 调小（只能调小），用来不起 17 个 Node 也能验证"最多 16"。
pub const TEST_MAX_CONCURRENCY_CAP: &str = "AGY_PTC_TEST_MAX_CONCURRENCY_CAP";

const DEFAULT_CONCURRENCY: usize = 4;
const CONCURRENCY_CAP: usize = 16;

/// 同时运行的程序数上限：正式值（缺省或非法时取 4）钳到 1 和硬上限之间。
pub fn max_concurrency() -> usize {
    clamped_count(MAX_CONCURRENCY, DEFAULT_CONCURRENCY, TEST_MAX_CONCURRENCY_CAP, CONCURRENCY_CAP)
}

/// 正式：单次 run_code 内同时运行的 run()/pwsh()/bash() 命令数上限，超出的按先后排队。默认 8，钳到 1–32。
pub const HELPER_CONCURRENCY: &str = "AGY_PTC_HELPER_CONCURRENCY";
/// 测试专用：把命令并发硬上限 32 调小（只能调小）。
pub const TEST_HELPER_CONCURRENCY_CAP: &str = "AGY_PTC_TEST_HELPER_CONCURRENCY_CAP";

pub const DEFAULT_HELPER_CONCURRENCY: usize = 8;
const HELPER_CONCURRENCY_CAP: usize = 32;

/// 单次 run_code 内命令的并发上限，经负载交给运行时。
pub fn helper_concurrency() -> usize {
    clamped_count(HELPER_CONCURRENCY, DEFAULT_HELPER_CONCURRENCY, TEST_HELPER_CONCURRENCY_CAP, HELPER_CONCURRENCY_CAP)
}

/// 读一个数量上限：缺省或非法时取 `default`，再钳到 1 和硬上限之间；硬上限 `cap` 只能被测试变量调小。
fn clamped_count(name: &str, default: usize, cap_name: &str, cap: usize) -> usize {
    let parse = |n: &str| var(n).and_then(|v| v.trim().parse::<usize>().ok());
    let cap = parse(cap_name).map_or(cap, |c| c.min(cap));
    parse(name).unwrap_or(default).min(cap).max(1)
}

/// 落盘文件、返回值的硬上限（spec 1.2、1.3、1.5）。截断标记里的 `N MiB` 也取自它（报名义上限，不是测试调小后的生效上限）。
pub const HARD_CAP: u64 = 32 * 1024 * 1024;
// 标记按整 MiB 写硬上限
const _: () = assert!(HARD_CAP.is_multiple_of(1 << 20));
/// 测试专用：把单个落盘文件的硬上限 32 MiB 调小（只能调小）。
pub const TEST_SPILL_CAP_BYTES: &str = "AGY_PTC_TEST_SPILL_CAP_BYTES";
/// 测试专用：把返回值上限 32 MiB 调小（只能调小）。Node 运行时（runtime/src/result.cjs）按它截断返回值，
/// 监管进程读取返回值文件时也按它设上限。
pub const TEST_RETURN_CAP_BYTES: &str = "AGY_PTC_TEST_RETURN_CAP_BYTES";
/// 启动清理的年龄阈值：24 小时（秒）。
pub const CLEANUP_AGE_SECS: u64 = 24 * 60 * 60;
// 文档按整小时写这个阈值
const _: () = assert!(CLEANUP_AGE_SECS.is_multiple_of(3600));
/// 测试专用：把启动清理的年龄阈值 24 小时调小（只能调小），单位秒。
pub const TEST_CLEANUP_AGE_SECS: &str = "AGY_PTC_TEST_CLEANUP_AGE_SECS";

/// 读一个"只能调小"的测试变量。
fn lowered(name: &str, default: u64) -> u64 {
    var(name).and_then(|v| v.trim().parse().ok()).map_or(default, |n: u64| n.min(default))
}

pub fn spill_cap() -> u64 {
    lowered(TEST_SPILL_CAP_BYTES, HARD_CAP)
}

pub fn return_cap() -> u64 {
    lowered(TEST_RETURN_CAP_BYTES, HARD_CAP)
}

/// 启动清理删除早于这个时长的文件。
pub fn cleanup_age() -> std::time::Duration {
    std::time::Duration::from_secs(lowered(TEST_CLEANUP_AGE_SECS, CLEANUP_AGE_SECS))
}

/// `store()` 单个键的上限（JSON 的 UTF-8 字节数）。
pub const STASH_KEY_CAP: u64 = HARD_CAP;
/// 同一会话、同一 cwd 下全部键的合计上限（字节）。
pub const STASH_DIR_CAP: u64 = 128 * 1024 * 1024;
/// 同一会话、同一 cwd 下的键数上限。
pub const STASH_MAX_KEYS: u64 = 64;
/// 测试专用：把 `store()` 单键上限 32 MiB 调小（只能调小）。
pub const TEST_STASH_KEY_CAP_BYTES: &str = "AGY_PTC_TEST_STASH_KEY_CAP_BYTES";
/// 测试专用：把 `store()` 合计上限 128 MiB 调小（只能调小）。
pub const TEST_STASH_DIR_CAP_BYTES: &str = "AGY_PTC_TEST_STASH_DIR_CAP_BYTES";
/// 测试专用：把 `store()` 键数上限 64 调小（只能调小）。
pub const TEST_STASH_MAX_KEYS: &str = "AGY_PTC_TEST_STASH_MAX_KEYS";

pub fn stash_key_cap() -> u64 {
    lowered(TEST_STASH_KEY_CAP_BYTES, STASH_KEY_CAP)
}

pub fn stash_dir_cap() -> u64 {
    lowered(TEST_STASH_DIR_CAP_BYTES, STASH_DIR_CAP)
}

pub fn stash_max_keys() -> u64 {
    lowered(TEST_STASH_MAX_KEYS, STASH_MAX_KEYS)
}

/// 正式：是否启用调用统计写盘与清理。设为 `0`/`false`/`off`（不区分大小写）时关闭；默认开启。
pub const STATS: &str = "AGY_PTC_STATS";
/// 正式：覆写统计日志目录路径；留空使用 `%LOCALAPPDATA%\agy-ptc\stats`。
pub const STATS_DIR: &str = "AGY_PTC_STATS_DIR";
/// 正式：是否开启异常上下文摘要捕获。设为 `1`/`true`/`on`（不区分大小写）时开启；默认关闭。
pub const STATS_CAPTURE_CONTEXT: &str = "AGY_PTC_STATS_CAPTURE_CONTEXT";
/// 测试专用：测试重定向统计日志目录（优先级高于 `AGY_PTC_STATS_DIR` 与默认 `%LOCALAPPDATA%`）。
pub const TEST_STATS_DIR: &str = "AGY_PTC_TEST_STATS_DIR";
/// 测试专用：指向一个包含 UTC RFC3339 时间戳或 Unix 秒的文本文件，用于测试覆盖统计时钟（含跨 UTC 日期清理）。
/// 只有同时设了非空的 `AGY_PTC_TEST_STATS_DIR` 时才生效，否则一律使用系统时钟，避免误删真实统计目录里的月文件。
pub const TEST_STATS_NOW_FILE: &str = "AGY_PTC_TEST_STATS_NOW_FILE";

/// 统计目录来源：决定本机重解析点校验的受信任前缀边界。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatsDirOrigin {
    /// 默认目录 `%LOCALAPPDATA%\agy-ptc\stats`；`trusted_prefix` 为 `%LOCALAPPDATA%`。
    Default { trusted_prefix: PathBuf },
    /// 经 `AGY_PTC_TEST_STATS_DIR` 或 `AGY_PTC_STATS_DIR` 指定的自定义目录。
    Custom,
}

/// 解析后的统计目录路径及来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStatsDir {
    pub path: PathBuf,
    pub origin: StatsDirOrigin,
}

fn non_empty(v: Option<&str>) -> Option<&str> {
    v.filter(|s| !s.is_empty())
}

fn is_stats_disabled(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        v.eq_ignore_ascii_case("0") || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off")
    })
}

pub fn parse_capture_context(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on"))
}

/// 解析 CLI 只读统计目录（不受 `AGY_PTC_STATS=0` 或 `AGY_PTC_TEST_TEMP_DIR` 拦截）。
/// 优先级：`AGY_PTC_TEST_STATS_DIR` > `AGY_PTC_STATS_DIR` > `%LOCALAPPDATA%\agy-ptc\stats`。
pub fn resolve_stats_read_dir(
    test_stats_dir: Option<&str>,
    stats_dir: Option<&str>,
    local_app_data: Option<&str>,
) -> Option<ResolvedStatsDir> {
    if let Some(p) = non_empty(test_stats_dir).or_else(|| non_empty(stats_dir)) {
        return Some(ResolvedStatsDir { path: PathBuf::from(p), origin: StatsDirOrigin::Custom });
    }
    non_empty(local_app_data).map(|base| {
        let prefix = PathBuf::from(base);
        ResolvedStatsDir {
            path: prefix.join("agy-ptc").join("stats"),
            origin: StatsDirOrigin::Default { trusted_prefix: prefix },
        }
    })
}

/// 解析写入与清理共用的统计目录（唯一配置优先级）：
/// 1. `AGY_PTC_STATS` 关闭压过一切目录覆写；
/// 2. 存在 `AGY_PTC_TEST_TEMP_DIR` 且未设任何统计目录覆写时自动禁用写盘与清理；
/// 3. 否则按 `AGY_PTC_TEST_STATS_DIR` > `AGY_PTC_STATS_DIR` > `%LOCALAPPDATA%\agy-ptc\stats`。
pub fn resolve_stats_write_dir(
    stats_toggle: Option<&str>,
    test_temp_dir: Option<&str>,
    test_stats_dir: Option<&str>,
    stats_dir: Option<&str>,
    local_app_data: Option<&str>,
) -> Option<ResolvedStatsDir> {
    if is_stats_disabled(stats_toggle) {
        return None;
    }
    let has_override = non_empty(test_stats_dir).is_some() || non_empty(stats_dir).is_some();
    if non_empty(test_temp_dir).is_some() && !has_override {
        return None;
    }
    resolve_stats_read_dir(test_stats_dir, stats_dir, local_app_data)
}

/// 写入与清理使用的统计目录。
pub fn stats_write_dir() -> Option<ResolvedStatsDir> {
    let toggle = var(STATS);
    let temp = var(TEST_TEMP_DIR);
    let test_dir = var(TEST_STATS_DIR);
    let custom = var(STATS_DIR);
    let local = var("LOCALAPPDATA");
    resolve_stats_write_dir(
        toggle.as_deref(),
        temp.as_deref(),
        test_dir.as_deref(),
        custom.as_deref(),
        local.as_deref(),
    )
}

/// CLI 只读查询使用的统计目录（不受 `AGY_PTC_STATS=0` 拦截）。
pub fn stats_read_dir() -> Option<ResolvedStatsDir> {
    let test_dir = var(TEST_STATS_DIR);
    let custom = var(STATS_DIR);
    let local = var("LOCALAPPDATA");
    resolve_stats_read_dir(test_dir.as_deref(), custom.as_deref(), local.as_deref())
}

/// 是否开启异常上下文摘要捕获。
pub fn stats_capture_context() -> bool {
    let raw = var(STATS_CAPTURE_CONTEXT);
    parse_capture_context(raw.as_deref())
}

/// 测试专用统计时钟文件路径；未同时设置非空的 `AGY_PTC_TEST_STATS_DIR` 时视为未设。
pub fn test_stats_now_file() -> Option<PathBuf> {
    var(TEST_STATS_DIR)?;
    var(TEST_STATS_NOW_FILE).map(PathBuf::from)
}

/// 文档与常量一致性守卫共用的小工具（只在测试里编译）；放在 `config` 是因为依赖表里只有它能被所有模块引用。
#[cfg(test)]
pub(crate) mod doc_facts;
#[cfg(test)]
mod tests;
