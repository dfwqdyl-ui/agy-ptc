//! agy-ptc：Antigravity 的程序化工具调用（PTC）插件。
//!
//! 模块划分（spec 实现决策 1）：
//! - `mcp`：MCP 协议（stdio JSON-RPC、工具定义与参数解析）
//! - `supervisor`：执行监管（Job、CreateProcessW、负载与结果文件）
//! - `output`：输出处理（把执行结果渲染成返回文本）
//! - `stats`：本地调用统计持久化与 `agy-ptc stats` CLI 复盘
//! - `doctor`：`agy-ptc doctor` 自检（运行时探测、延迟对比、Job Object 与孤儿管道防护自测）
//! - `config`：正式与测试专用的环境变量
//!
//! 依赖方向只能从上往下：`main` → `mcp`、`doctor` → `supervisor` → `output` → `config`，`stats` → `config`（`mcp` 可依赖 `stats`，`doctor` 不依赖 `stats`），同层与下层对上层不允许引用。
//! 决策见 `docs/adr/0001-module-dependency-direction.md`，由 `tests/architecture.rs` 守卫。
//!
//! Node 程序运行时的源码在仓库的 `runtime/` 下，打包产物是 `plugin/bin/agy-ptc-runtime.cjs`。

mod config;
mod doctor;
mod mcp;
mod output;
mod stats;
mod supervisor;

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("mcp") => mcp::run(),
        Some("doctor") => std::process::exit(doctor::run()),
        Some("stats") => std::process::exit(stats::cli::run(args)),
        Some("--version") | Some("-V") => println!("agy-ptc {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("usage: agy-ptc mcp | agy-ptc doctor | agy-ptc stats");
            std::process::exit(2);
        }
    }
}
