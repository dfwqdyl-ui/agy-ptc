# 0001：Rust 模块的依赖方向

状态：已采纳（架构治理第 03 项落地）

## 背景

spec 实现决策 1 把监管进程分成 `mcp`、`supervisor`、`output`、`doctor`、`config` 五个模块，但没有规定它们之间谁能引用谁。治理前 `output` 与 `supervisor` 互相引用：`supervisor` 用 `output` 的有界采集器 `Collector` 和 `ReturnValue`，`output::render` 又要认识 `supervisor` 定义的 `Execution`/`Outcome`。

## 决策

依赖只能从上往下。入口 `main` 在最上面，六个模块分四层：`mcp`、`doctor` → `supervisor` → `output` → `config`，以及与 `output` 同层仅依赖 `config` 的 `stats`（供 `mcp` 和 `main` 使用，不接入 `doctor`）。上层可以直接引用任何更低的层（例如 `mcp` 直接用 `output` 渲染结果、用 `stats` 记录调用统计），同层之间、下层对上层都不允许引用：

| 模块 | 允许引用 |
|---|---|
| `config` | 无（只读环境变量，是所有模块的叶子） |
| `output` | `config` |
| `stats` | `config` |
| `supervisor` | `config`、`output` |
| `mcp` | `config`、`output`、`supervisor`、`stats` |
| `doctor` | `config`、`output`、`supervisor` |

一次执行的结果类型 `Execution`、`Outcome` 归 `output`：它们描述"`output` 能渲染什么"，`supervisor` 负责填充。`supervisor → output` 这条边本来就存在（采集时边读边落盘，落盘归 `output`），反方向的边只为了让渲染器认识结果类型，类型放对位置后就消失了。

## 约束

`tests/it/architecture.rs` 扫描每个模块的源码（`src/<模块>.rs` 和 `src/<模块>/**/*.rs`），去掉注释和字符串后收集 `crate::<模块>` 引用（`use` 语句、跨行的 `use crate::{...}`、行内路径和退到 crate 根的 `super::…::<模块>` 都算，引用自身模块的不算；`crate::*`、`crate::{self as x}` 这类看不出目标的写法一律算违规），不在上表允许范围内就失败。内联的 `mod x { … }` 里退到根要多一个 `super`。它是词法扫描，不覆盖宏展开后的路径、`#[path]`、原始标识符 `r#x`、C 字符串 `cr"…"`、直接嵌套的 `crate::{{a}}`、分组里的 `super::{super::x}` 和别名 `use crate as x`、`use super as x`；这些写法本仓库没有用到。新增模块或新增一条依赖边时，先改本 ADR 的表，再改守卫测试里的同一张表。

## 不采纳的方案

- 新建一个下沉模块放结果类型：`Execution` 里的 `Collector` 仍属于 `output`，新模块还得依赖 `output`，没有更干净。
- `render()` 改为接收拆开的参数：把"结束方式 → 标记行"的映射推给 `mcp` 和 `doctor` 两个调用方，复杂度扩散。
- 保留循环、只登记：能编译，但"改 `Outcome` 要同时读懂两个模块"的成本还在。
