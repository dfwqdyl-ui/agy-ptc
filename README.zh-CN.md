# agy-ptc

[English](README.md) | [简体中文](README.zh-CN.md)

**平台：** Windows 10/11 | **运行时：** Node.js 24+ | **MCP 服务：** `agy-ptc_ptc` | **许可证：** [MIT](LICENSE)

`agy-ptc` 是 Antigravity（桌面端与 CLI）的程序化工具调用（Programmatic Tool Calling, PTC）插件，提供 MCP 服务 `agy-ptc_ptc` 及两个预加载（eager）工具 `run` 与 `run_code`。它支持无 shell 直启可执行文件、并发批处理多条独立命令，并在进入模型上下文前完成大输出过滤与聚合。**仅支持 Windows 10/11。**

## 核心特性

- **两个聚焦工具**
  - `run`：以 `argv` 数组直启单条命令（无 shell 包装，支持通过 `PATHEXT` 解析 `.cmd`/`.bat`），减少冷启 shell 开销，stdout/stderr 按到达顺序合并返回。
  - `run_code`：在全新 Node.js 进程中执行异步 JavaScript 代码体，内置 `run(file, args?, opts?)`、`pwsh(script, opts?)`、`bash(script, opts?)` 及 Node 标准库；支持 `Promise.all` 并发执行多条命令并在程序内过滤、聚合结果。
- **子进程并发队列**
  - 同一次 `run_code` 里的 `run()`、`pwsh()`、`bash()` 共用一个先进先出队列，默认同时运行 `8` 条，其余排队。轻量命令可以直接 `Promise.all`，不必手写并发池；上限用环境变量 `AGY_PTC_HELPER_CONCURRENCY` 调整。
  - 单条命令的 `timeoutMs` 从命令启动后起算，不含排队；排队时间只计入整次调用的 `timeout_ms`。
  - 队列只管同时运行几条，不管脚本留下多少数据：把大量大输出都存在变量里，Node 内存会随条数增长（每条最多采集约 `32 MiB`）。命令很多时应逐条提取所需内容。
- **跨调用暂存：`store(key, value)` / `load(key)`**
  - 两个同步函数，只在 `run_code` 内可用：把较大的中间结果存成 JSON，供后面的 `run_code` 读取，只向模型打印摘要。`store(key, undefined)` 删除该键；键不存在时 `load` 返回 `undefined`。键名为 1–64 个 ASCII 字母、数字、`.`、`_`、`-`，不能以 `.` 开头，区分大小写。
  - 只在同一 MCP 会话、同一真实 `cwd` 内有效（经 junction 等不同写法指向同一目录时算同一个）。会话结束时删除这份数据；进程崩溃或文件被占用而没删掉的，由之后的启动清理处理（无进程持有且超过 `24 小时`）。
  - 每个会话的每个 `cwd` 各有一份配额：单键上限 `32 MiB`（按 JSON 的 UTF-8 字节计），合计上限 `128 MiB`，最多 `64` 个键。超出时报错，不截断，旧值不变。
- **输出预算与自动落盘**
  - 返回体默认预算 `8,800` UTF-8 字节（可调范围 `512–10,000`），超出时保留开头与结尾，并将完整原始输出落盘至 `%TEMP%\agy-ptc\spill\`（单文件硬上限 `32 MiB`，启动时自动清理超过 `24 小时` 的过期临时文件）。
- **Windows 进程树与取消监管**
  - 单次调用默认超时 `120` 秒（硬上限 `170` 秒，含排队时间）。
  - 通过 Windows Job Object 托管整棵进程树：在报错、单步超时（`unclean`）、整段超时或宿主取消时终止整个 Job 内的进程树；正常干净完成时放行 Job（`release_clean`），并由孤儿管道防护限时断开读端防止挂起。
- **内置路由规则与环境自检**
  - 随插件附带 [plugin/rules/AGENTS.md](plugin/rules/AGENTS.md)，引导 Agent 在原生文件工具、原生 `run_command` 与 `agy-ptc` 之间合理分工。
  - 提供 `agy-ptc doctor` 一键自检运行时依赖、延迟对比、Job Object 及孤儿管道防护。

## 架构原理

```mermaid
flowchart LR
    Agent["Antigravity Host (Agent)"] -->|"MCP stdio (agy-ptc.exe mcp)"| Sup["Rust Supervisor (并发槽位 / Job Object / 管道泵 / 预算与落盘 / 本地隐私安全统计)"]
    Sup --> Node["Node.js 24+ Runtime (agy-ptc-runtime.cjs: run / pwsh / bash / stdlib)"]
    Node --> Tree["子进程树"]
    Sup -.->|"不可恢复故障：附加回退提示"| Fallback["原生 run_command / 文件工具"]
    Fallback -.-> Agent
```

Rust 监管进程采用四层单向模块依赖架构（详见 [docs/adr/0001-module-dependency-direction.md](docs/adr/0001-module-dependency-direction.md)，由 [tests/it/architecture.rs](tests/it/architecture.rs) 守卫）：

- `mcp` / `doctor` → `supervisor` → `output` → `config`
- `stats` → `config`（与 `output` 同层，供 `mcp` 和 `main` 使用，不接入 `doctor`）

## 性能基准对照

PTC 的优势是**速度快、往返少**，不是输出更小：同样过滤的 shell 命令，返回的字节数基本一样。

- **5 次调用变 1 次**（S2）：比把 5 条命令分开调用快 9.4x。手写并行的 `pwsh` 脚本同样只要 1 次调用，PTC 比它快 **1.9x**。
- **过滤 400 KB 日志**（S3）：比同样过滤的 `pwsh` 快 **3.9x**。

以下为 Release 构建实测数据（`agy-ptc 0.2.0`、Node `v24.21.0`、PowerShell `7.6.11`、`git version 2.56.1.windows.1`、Windows 11 x64 `10.0.26300`、AMD Ryzen 9 3950X、`10` 次采样 + `2` 次预热；表中耗时为 P50，P95 见 [docs/benchmark.md](docs/benchmark.md)）：

| 场景 | 调用次数（原生 → PTC） | 原生 `pwsh` | 单次 `pwsh` 做同样的事 | PTC | 对比原生 | 对比单次 `pwsh` | 模型收到的字节（原生 / 单次 `pwsh` / PTC） |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| S1 单条命令直启 (`git status --short`) | 1 → 1 | `416 ms` | – | `149 ms` | 2.8x | – | `0` / – / `11` |
| S2 多命令批处理（5 条独立检查） | 5 → 1 | `2,135 ms` | `431 ms` | `227 ms` | 9.4x | **1.9x** | `557` / `602` / `597` |
| S3 大输出过滤聚合（400 KB 日志提取摘要与 `ERROR`） | 1 → 1 | `420 ms` | `311 ms` | `79 ms` | 5.3x | **3.9x** | `10,240`[^cap] / `555` / `549` |
| S4 大输出预算保护与落盘（100 KB 文本） | 1 → 1 | `414 ms` | – | `148 ms` | 2.8x | – | `10,240`[^cap] / – / `8,798` |

[^cap]: Antigravity 会把原生命令的输出截到约 10,240 字节再交给模型（2026-12 从会话记录实测，宿主可能会改）。原始输出：S3 为 409,691 字节，S4 为 102,411 字节。

- “单次 `pwsh` 做同样的事”用的是我们找到的最快写法：S2 用 .NET 并行启动 `git`，S3 用 `ReadAllLines` 加 `-match` 过滤。S1、S4 本来就是单条命令，不设这一组。
- `agy-ptc doctor` 延迟对照（本机 3 次中位数）：直启 `argv git --version` 为 `79 ms`，冷启 `pwsh` 为 `455 ms`（5.8x）。
- 一条命令本地复现（回归测试套件见 [tests/accept_perf.rs](tests/accept_perf.rs)）：

```powershell
node scripts/benchmark.mjs --exe plugin/bin/agy-ptc.exe --samples 10
```

## 快速安装与干净卸载

### 环境要求

- **操作系统**：Windows 10 / 11
- **运行时必需**：Node.js 24 或更高版本（位于 `PATH`，或通过 `AGY_PTC_NODE` 指定）
- **运行时可选**：
  - PowerShell 7（`pwsh()` 使用，位于 `PATH` / 默认安装目录，或通过 `AGY_PTC_PWSH` 指定）
  - Git for Windows（`bash()` 使用，或通过 `AGY_PTC_BASH` 指定；明确不使用 `System32\bash.exe` / WSL）
- **从源码构建**：Rust 工具链（Edition 2024，含 rustup 的 `clippy` 与 `rustfmt` 组件）、npm、PowerShell 7

> **注意同名冲突**：公开项目 `Aliothmoon/agy-ptc` 与本插件同名（其服务键为 `vm`，工具为 `exec`），请先运行 `agy plugin list` 确认已卸载或停用，不要同时启用。

### 一键安装

[install.ps1](install.ps1) 仅写入目标插件根目录下的 `agy-ptc\` 子目录，**绝不修改任何 Antigravity 原生客户端全局配置**（如 `%USERPROFILE%\.gemini\antigravity\mcp_config.json`），也不触碰同级其他插件：

```powershell
# 用户级安装（默认）：%USERPROFILE%\.gemini\config\plugins\agy-ptc
pwsh -File install.ps1

# 工作区级安装：<path>\.agents\plugins\agy-ptc
pwsh -File install.ps1 -Scope Workspace -Workspace "<path>"

# 强制通过 package.ps1 从源码构建并安装
pwsh -File install.ps1 -FromSource

# 仅构建打包到 plugin\bin\
pwsh -File package.ps1
```

安装完成后运行自检，全部项为 `ok` 且退出码为 `0` 即表示就绪：

```powershell
# 仓库内自检
.\plugin\bin\agy-ptc.exe doctor

# 安装目录下自检（以用户级默认路径为例）
& "$env:USERPROFILE\.gemini\config\plugins\agy-ptc\bin\agy-ptc.exe" doctor
```

### 一键干净卸载

[uninstall.ps1](uninstall.ps1) 卸载前严格校验目标目录 `plugin.json` 的 `name` 为 `agy-ptc` 以防误删，**不会修改原生客户端全局配置或其他插件**，且默认保留本地统计数据：

```powershell
# 卸载用户级插件（默认保留统计数据与临时文件）
pwsh -File uninstall.ps1

# 卸载工作区级插件
pwsh -File uninstall.ps1 -Scope Workspace -Workspace "<path>"

# 同时清理临时落盘目录（%TEMP%\agy-ptc）
pwsh -File uninstall.ps1 -CleanTemp

# 额外清理临时目录与统计数据目录（%LOCALAPPDATA%\agy-ptc）
pwsh -File uninstall.ps1 -PurgeData
```

详细手动安装步骤与已知限制见 [plugin/INSTALL.md](plugin/INSTALL.md)（两个工具均配置为 eager 加载；默认 fresh swarm worker 因宿主加载行为看不到插件 MCP 工具与路由规则，使用 `fork: "coordinator"` 派生的 worker 可继承并调用）。

## 使用示例与工具分工

| 场景 | 推荐工具 | 说明 |
| --- | --- | --- |
| 读写单个文件 | 原生文件工具 | 无需起子进程 |
| 单条可执行命令（无需 JS 过滤/分支，不限输出大小） | `agy-ptc_ptc.run` | 传 `argv` 数组、必填绝对路径 `cwd` 与可选 `env` / `timeout_ms` / `max_output_bytes`，超预算自动头尾预览并落盘 |
| 多条命令、JS 过滤/汇总、按退出码分支、独立读 stderr 或 `pwsh()`/`bash()` | `agy-ptc_ptc.run_code` | 传必填绝对路径 `cwd` 与异步 JS 函数体，轻量独立命令可 `Promise.all` 并发 |
| 超过 170 秒的重任务、常驻服务、交互命令 | 原生 `run_command` | 避免触发 170 秒硬超时与进程树回收 |

`run()`、`pwsh()`、`bash()` 的返回值统一为 `{ code, stdout, stderr, timedOut, truncated }`（非零退出码不抛异常，stdout 与 stderr 独立返回）。

### 示例 1：`run` 单命令直启

```json
{
  "argv": ["rg", "-l", "TODO", "src"],
  "cwd": "E:\\Downloads\\AGY-PTC"
}
```

### 示例 2：`run_code` 并发执行与聚合

```json
{
  "code": "const [s, t] = await Promise.all([run('git', ['status', '--short']), run('rg', ['-c', 'TODO', 'src'])]);\nif (s.code !== 0 || s.truncated) { console.error(s.stderr || 'status failed/truncated'); return; }\nconsole.log(s.stdout.trim() || 'clean');\nif (t.stdout) console.log(t.stdout.trim());",
  "cwd": "E:\\Downloads\\AGY-PTC"
}
```

### 示例 3：`run_code` 过滤大输出与 `pwsh()` / `bash()`

```json
{
  "code": "const r = await pwsh('Get-ChildItem src -Recurse -File | ForEach-Object { $_.FullName }');\nconst rs = r.stdout.split(/\\r?\\n/).filter((l) => l.endsWith('.rs'));\nconsole.log(`rs files: ${rs.length}`);",
  "cwd": "E:\\Downloads\\AGY-PTC"
}
```

### 示例 4：超预算头尾保留与落盘路径

当输出超过 `max_output_bytes`（默认 `8,800` 字节）时，返回体自动保留开头与结尾，并附加 `%TEMP%\agy-ptc\spill\` 下的完整原始输出路径：

```json
{
  "argv": ["git", "log", "--stat", "-n", "100"],
  "cwd": "E:\\Downloads\\AGY-PTC",
  "max_output_bytes": 4096
}
```

## 异常降级机制

`agy-ptc` 通过三层保障确保异常不会阻断会话：

1. **与原生工具链完全隔离**：插件二进制、配置与统计独立存放；卸载或启动失败不影响原生 `run_command` 与文件工具。
2. **服务端精准回退指引**：对于 [src/output/mod.rs](src/output/mod.rs) 中 `FaultKind::suggests_native_fallback()` 标记的不可恢复 PTC/环境/运行时基础设施故障（如缺失 Node/Runtime/Job/Pipe/`pwsh`/Git Bash、运行时版本不匹配等），返回结果自动附加 `; fallback: use native run_command`；用户脚本语法错误或命令不存在（`ENOENT`）不会误报降级；`store`/`load` 出错也不附加该提示，因为 `run_command` 恢复不了暂存数据。
3. **Agent 路由规则兜底**：随插件分发的 [plugin/rules/AGENTS.md](plugin/rules/AGENTS.md) 明确指示 Agent 在 PTC 不可用、环境报错、触发 170 秒/队列超时或批处理/交互受限时立即回退原生工具，避免死循环重试。`store`/`load` 出错是例外：先重新生成中间结果或调整用法。

以上行为由集成测试 [tests/it/fallback_degradation.rs](tests/it/fallback_degradation.rs) 覆盖验证。

## 安全模型与边界

- **本地受信任代理执行器，非多租户沙箱**：代码以调用方 OS 用户权限运行；`node:vm` 仅用于保留报错行号，不构成安全隔离。
- **无 shell 直启防注入**：`run` 与 `run()` 直接启动可执行文件。Windows 下 `.cmd`/`.bat` 包装（如 `npm`/`pnpm`/`npx`）仍经 `cmd.exe` 解析（8,191 字符限制、参数不可含换行、可能发生 `%VAR%` 二次展开）。
- **默认零原文隐私模式**：统计默认仅记录元数据，不落盘命令参数、代码正文、报错原文、路径，也不记录暂存的键名和内容；`store()` 的数据本身以 JSON 明文存放在 `%TEMP%\agy-ptc\stash\`；统计目录严格限制本机卷并拒绝 UNC 与重解析点（符号链接/junction）。
- **句柄隔离与 Job Object**：每个调用运行在 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK` 约束下；在报错、单步超时（`unclean`）、整段超时或宿主取消时终止留在 Job 内的进程树；正常干净完成时放行 Job（`release_clean`），显式 breakaway 脱离的守护进程可存活但管道排空限时有界不会挂起调用方。

完整安全策略与漏洞报告渠道见 [SECURITY.md](SECURITY.md)。

## CLI 子命令

```text
agy-ptc mcp          # 启动 MCP stdio 服务端（由 plugin/mcp_config.json 调用）
agy-ptc doctor       # 自检 Node / 运行时 / PowerShell 7 / Git Bash / 延迟 / Job / 孤儿管道
agy-ptc stats        # 查看本地调用统计与报错归因汇总
agy-ptc --version    # 输出当前版本号（或 -V）
```

### `agy-ptc stats` 用法与数据留存

```text
agy-ptc stats [--days <1..=3650> | --all] [--build <prefix>] [--defects] [--limit <1..=10000>] [--by-version] [--show-context] [--json]
```

- **窗口与筛选**：默认统计最近 `7` 天（按 UTC 日历日起点 `[today_utc - (N - 1)d 00:00:00Z, now]`）；`--all` 读取全部留存记录（与 `--days` 互斥）；`--build <prefix>` 按区分大小写的 ASCII 构建前缀筛选记录（同一前缀可能匹配多个构建，如 `0.2.0+2ed1b12` 会同时匹配 `0.2.0+2ed1b12-dirty`；禁止以 `-` 开头，重复或非法/超 64 字节参数返回退出码 `2`）；`--limit`（默认 `50`）限制热点、缺陷明细与 `--json` 中 `defects` 数量。
- **视图与输出**：默认输出四段汇总报表（效果总览、6 类归因漏斗、高频错误热点与 `run` 白名单命令、近期缺陷摘录）；`--defects` 展开疑似插件/环境问题与辅助异常明细（按 `ts` 倒序，同秒按文件出现顺序倒序，有 `error_subcode` 时一并显示）；默认摘录会省略仅带 `unclean` 标志的 `ok` 记录与调用方错误记录（`caller_code_error` / `caller_misuse`），并在节末分别独立报告条数，`--defects` 会列出全量并分别标注 `[ok_unclean]` 与 `[caller_unclean]`；`--by-version` 按各构建在查询窗口内的最后活跃时间倒序对比指标（文本首行展示规范化 UTC 日期区间，JSON 输出 `first_ts` / `last_ts`）；`--json` 输出固定顶层结构的 `schema_version: 1` JSON，其中 `defects` 不过滤这类记录且仅在有值时附带 `error_subcode`。
- **脚本错误细分**：错误热点把 `user_runtime_error` 再按 `error_subcode` 分开计数，取值为 `module_not_found`、`fs_error`、`assertion_error`、`child_process_error`、`syntax_error`、`type_error`、`reference_error`、`range_error`、`thrown_error`、`other`。只记录类别，不记录报错原文；旧记录没有这个字段，单独成一项并在文本热点中标注 `(legacy)`。
- **总览、排队、暂存与落盘来源**（以下为 `--json` 中 `summary` 下的字段；文本报表仅在有对应数据时显示）：
  - `run_exited_calls`：`run` 工具的非零退出调用次数（文本总览同时展示占 `run` 调用的比例）。
  - `helpers`：`queued_calls`（有命令排队的调用数）、`queued_helpers_total`（排过队的命令总数）、`peak_concurrency_max`（命令并发峰值）及 `concurrency_samples`（上报了这些数据的调用数）；`multi_concurrency_samples`、`serial_multi_calls`、`serial_multi_ratio` 统计合格多命令样本中并发槽位峰值为 `1` 的比例（注意：调低 `AGY_PTC_HELPER_CONCURRENCY` 如设为 `1` 会钳制槽位峰值，从而抬高该比例；槽内启动失败（`spawn_error`）也会先计入槽位峰值再从合格命令数中扣除，从而影响该比例）。`single_run_passthrough` 排除超过 8 行的编排脚本与带 `stash` 埋点的调用。
  - `stash`：成功的 `store`/`load` 写入、读取、命中、删除次数（`writes`、`reads`、`hits`、`deletes`）与命中率 `hit_rate`。
  - `output_flags.spill_sources`：触发落盘的调用按来源分为五类，合计等于 `spilled`。`run` 是 `run` 工具；`zero_helper` 是没启动任何命令的 `run_code`；`single_pass` 是只有一条命令且输出基本原样返回；`multi_pass` 是多条命令且输出基本全量拼接；其余归 `other`。
- **退出码**：`0` 正常输出（含目录不存在或 0 有效记录）；`1` 统计目录或匹配月文件不可读/触发本机路径安全拦截；`2` 参数非法、越界、重复或冲突。
- **本地存储、90 天清理与隐私**：调用记录按 UTC 月度文件写入 `%LOCALAPPDATA%\agy-ptc\stats\calls-YYYY-MM.jsonl`。当某月最后一天距离当前 UTC 日期超过 `90 天` 时，MCP 服务端在启动及跨 UTC 日期首次写入时自动清理过期月文件。默认模式**零调用方原文落盘**；显式开启 `AGY_PTC_STATS_CAPTURE_CONTEXT` 后，非 `ok` 或带辅助异常标志的调用会记录截断后的异常上下文摘要（此时可能包含命令参数、路径或报错中打印的敏感信息，不再承诺零敏感内容），且默认不回显历史调试上下文，仅在显式传入 `--show-context` 时展示。

## 环境变量

正式配置变量（默认均可留空）：

| 变量 | 说明 | 默认行为 |
| --- | --- | --- |
| `AGY_PTC_NODE` | 覆写 `node.exe` 路径 | 从 `PATH` 查找 `node.exe` |
| `AGY_PTC_PWSH` | 覆写 `pwsh.exe` 路径 | 从 `PATH` 及 `%ProgramFiles%\PowerShell\7\pwsh.exe` 查找 |
| `AGY_PTC_BASH` | 覆写 Git Bash `bash.exe` 路径 | 从 `git.exe` 所在目录、注册表及常见路径查找（拒绝 System32/WSL） |
| `AGY_PTC_RUNTIME` | 覆写运行时单文件路径 | 使用 `agy-ptc.exe` 同目录下的 `agy-ptc-runtime.cjs` |
| `AGY_PTC_MAX_CONCURRENCY` | 同时运行的程序数上限（钳制到 `1–16`） | `4` |
| `AGY_PTC_HELPER_CONCURRENCY` | 单次 `run_code` 内同时运行的 `run()`/`pwsh()`/`bash()` 命令数上限，超出的按先后排队（钳制到 `1–32`） | `8` |
| `AGY_PTC_STATS` | 调用统计写盘与清理开关（设为 `0`/`false`/`off` 关闭；不影响 `agy-ptc stats` 读历史） | 开启 |
| `AGY_PTC_STATS_DIR` | 覆写统计日志目录路径（仅限本机卷，拒绝重解析点/UNC） | `%LOCALAPPDATA%\agy-ptc\stats` |
| `AGY_PTC_STATS_CAPTURE_CONTEXT` | 异常上下文摘要捕获调试开关（设为 `1`/`true`/`on` 开启；开启后不再承诺零敏感内容） | 关闭 |

测试专用变量统一以 `AGY_PTC_TEST_*` 命名，定义与说明见 [src/config.rs](src/config.rs)。

### 构建期变量（不参与运行时配置）

- `AGY_PTC_BUILD_ID`：仅在编译期由 [build.rs](build.rs) 读取，用于覆写统计记录中的 `build` 字段（仅允许 ASCII 字母、数字、`.`、`+`、`-`、`_` 且长度 ≤ 64 字节；非法或超长时忽略并降级）。未设置时 `build.rs` 尽力而为自动探测 `<Cargo版本>+<短hash>`（已跟踪文件有改动时附 `-dirty`），无 git 或查询失败时静默降级为 `<Cargo版本>`；[package.ps1](package.ps1) 构建 release 时会自动计算并传入该变量。`agy-ptc --version` / `-V` 及运行时版本校验始终仅使用 `<Cargo版本>`。

## 仓库结构

```text
.
├── src/                    # Rust 监管进程（mcp / supervisor / output / stats / doctor / config）
├── runtime/                # Node.js 运行时源码与 esbuild 打包脚本
├── plugin/                 # 可分发的 Antigravity 插件目录（plugin.json / mcp_config.json / rules / assets / bin）
├── tests/                  # Rust 集成测试、验收测试、架构守卫、降级与回放测试
├── docs/                   # ADR、代理规范与性能基准报告
├── scripts/                # benchmark.mjs 与 check-host-transcript.ps1
├── perf/                   # 性能基线数据（baseline.json）
├── tools/                  # 回放与辅助工具
├── install.ps1             # 一键幂等安装脚本
├── uninstall.ps1           # 安全干净卸载脚本
├── package.ps1             # 校验运行时、release 构建并可选安装插件的一键脚本
├── CONTRIBUTING.md         # 贡献指南
├── SECURITY.md             # 安全策略与边界
├── THIRD_PARTY_NOTICES.md  # 第三方许可声明
├── LICENSE                 # MIT 许可证
├── README.md               # 英文默认首页
└── README.zh-CN.md         # 简体中文完整文档
```

## 开发与测试

```powershell
# 1. 修改 runtime/src 下的代码后，重新打包并校验产物一致
Push-Location runtime
npm ci
npm run build
npm run check
Pop-Location

# 2. 格式与 lint 门槛：交付前这两条必须干净（package.ps1 会执行，失败即中止打包）
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings

# 3. 运行单元与集成测试
cargo test

# 4. 可选：启用更严格的测试开关
# $env:AGY_PTC_TEST_REQUIRE_ALL = '1'   # 缺少 pwsh/bash 时直接失败而非跳过
# $env:AGY_PTC_TEST_HEAVY = '1'         # 运行重量级并发与浸泡用例
# $env:AGY_PTC_TEST_PERF = '1'          # 运行性能回归检查（设 record 更新基线）

# 5. 校验 Antigravity 会话 transcript 中的 agy-ptc 调用记录
pwsh -NoProfile -File scripts\check-host-transcript.ps1 -Latest
```

更多信息见 [CONTRIBUTING.md](CONTRIBUTING.md)、[SECURITY.md](SECURITY.md) 与 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

## 许可证

基于 [MIT License](LICENSE) 开源，Copyright (c) 2026 dfwqdyl。
