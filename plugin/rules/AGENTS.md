# agy-ptc 工具路由

MCP 服务 `agy-ptc_ptc` 提供两个工具：`run`（以 `argv` 直启单条命令）和 `run_code`（在 Node 里跑异步 JavaScript 程序）。
两者已预加载为原生工具（名称形如 `mcp_..._run`、`mcp_..._run_code`），直接调用，不必先读 schema；每次调用必传目标工作区/worktree 的现有绝对路径 `cwd`。
仅当工具列表里确实没有它们时，才退回 `call_mcp_tool`（`ServerName=agy-ptc_ptc`，`ToolName=run` 或 `run_code`）。
子智能体同样适用本规则。按下面的顺序选工具：

1. 读、改单个文件：用原生文件工具（`read_file`、`write_file`、`edit_file`）。批量处理多个文件、或在程序里解析与汇总文件内容时，用 `run_code` 里的 Node 标准库（`require('fs')`、`require('path')`）。
2. 交互命令、常驻进程（dev server、watcher）或预计超过 170 秒的任务：用原生 `run_command`。
   - `run` 与 `run_code` 默认超时 120 秒、硬上限 170 秒（含排队时间），超时会杀整棵进程树；直接启动的进程结束后不保留。
   - 接近默认时限时显式设 `timeout_ms`；耗时或资源密集的构建与测试按文件、包或任务分批，避免并发争抢。
   - 易挂起子命令设单步 `timeoutMs` 并检查 `timedOut`；多步慢任务及时 `console.log` 阶段结果，便于超时后恢复。
3. 单条可执行命令且无需在 JS 中过滤、统计或分支（无论输出大小）：优先用 `run`（超预算自动头尾预览并落盘，不必为防超预算多包一层透传 `run_code`）。
   - 示例：`{ "argv": ["rg", "-l", "TODO", "src"], "cwd": "<abs path>" }`、`{ "argv": ["git", "log", "--oneline", "-5"], "cwd": "<abs path>" }`。
   - 切目录改传 `cwd`（程序内 `run(file, args, { cwd })` 可覆写），不要写 `cd X; cmd` 或 `Set-Location X; cmd`。
   - `npm`、`pnpm`、`npx` 这类 `.cmd` 包装可直接用 `run` 启动；shell 内建命令（`dir`、`echo` 等）不是可执行文件，改用 `run_code` 里的 `pwsh()` 或 `bash()`。
4. 多命令编排，或单条命令需要在 JS 中过滤/提取大输出、分别处理 stdout/stderr、按退出码分支、或需 `pwsh()`/`bash()`：用 `run_code`。
   - 写 JavaScript，不写 TypeScript；可直接 `await`，用 `console.log` 或 `return` 返回结果。
   - 命令输出优先用 `console.log` 打印（会去掉 ANSI、折叠 `\r` 进度行，`return` 不会），其次拼成字符串 `return`。不要把 stdout、stderr 放进 `return { ... }` 对象：对象按单行 JSON 返回，换行变字面 `\n`，落盘的完整输出也只有一行，没法按行读取。
   - 程序里用 `run(file, args)` 直启程序；需 PowerShell 语法用 `pwsh(script)`，需 Unix 管道用 `bash(script)`。
   - 独立且轻量的命令直接用 `Promise.all`：默认同时运行 8 条，其余自动排队，不必手写并发池；重型构建与测试仍要分批。
   - 多命令或大输出优先输出匹配行、统计、失败项与必要上下文（确需原文时保留）；命令很多时逐条提取所需内容，不要攒着全部原始输出（占内存）。示例：
     `const [s, t] = await Promise.all([run('git', ['status', '--short']), run('rg', ['-c', 'TODO', 'src'])]); if (s.code !== 0 || s.truncated) throw new Error(s.stderr || 'status failed/truncated'); console.log(s.stdout.trim() || 'clean'); if (t.stdout) console.log(t.stdout.trim());`
   - 后面的调用还要用的大中间结果（扫描清单、多命令汇总）用 `store('key', val)` 存成 JSON，只打印精简摘要；下次 `run_code` 用 `load('key')` 取回。两者都是同步函数，`store('key', undefined)` 删键；只在同一 MCP 会话、同一 `cwd`（工具调用传的那个）内有效；`load` 返回 `undefined` 表示没有，重新生成即可。

输出、错误控制与异常降级：
- 先在命令源头用原生早停/摘要参数限定范围与输出（如 `rg -l/-c/-m`、`git diff --stat`、`git log -n`）；仅为防超预算时省掉 `| Select-Object -First N`、`| head`、`| tail` 等 shell 截尾管道。
- 超出返回预算会自动保留开头和结尾并给出落盘路径；细看用原生文件工具按行读取，不要重跑命令。
- 不必为了输出干净而用 `2>$null` 或 `-ErrorAction SilentlyContinue`：`run()`、`pwsh()`、`bash()` 都把 stderr 单独返回。
- 异常降级：当 PTC 工具不可用、返回环境/插件故障（含 `fallback: use native run_command` 提示），或触发 170 秒/队列超时及交互/批处理限制失败时，立即回退到原生 `run_command`（单文件操作回退原生文件工具），不在同一失败路径上反复重试。例外：`store`/`load` 报错（数据损坏、超出配额、目录不可访问）时不要改用 `run_command`，先重新生成中间结果，或少存、删键、不经暂存完成。
