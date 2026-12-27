# agy-ptc 工具路由

`agy-ptc_ptc` 的 `run` 和 `run_code` 已预加载为原生工具（名称形如 `mcp_..._run`、`mcp_..._run_code`），直接调用，不必先读 schema。每次必传目标工作区/worktree 的现有绝对路径 `cwd`；切目录也用它，不要拼 `cd` 或 `Set-Location`。
仅当目标工具不在工具列表里时，才退回 `call_mcp_tool`（`ServerName=agy-ptc_ptc`，`ToolName=run` 或 `run_code`），并先读它的 schema 和描述。
子智能体同样适用。按顺序选工具：

1. 读、改单个文件：用原生 `read_file`、`write_file`、`edit_file`。批量处理多个文件、或在程序里解析汇总文件内容：用 `run_code` 里的 Node 标准库（`require('fs')`）。
2. 交互命令、常驻进程（dev server、watcher）或预计超过 170 秒的任务：用原生 `run_command`。
   - `run` 与 `run_code` 默认超时 120 秒，接近时用 `timeout_ms` 上调，硬上限 170 秒（均含排队时间）；超时会杀整棵进程树。
3. 单条可执行命令，无需 JS 处理、区分 stdout/stderr 或 shell 语法：无论输出大小都优先用 `run`，不必套一层 `run_code` 透传。
4. 多命令编排、JS 过滤或统计、分别处理 stdout/stderr、按退出码分支，或需 `pwsh()`/`bash()`：用 `run_code`。
   - stdout、stderr 用 `console.log` 原样打印，不要放进返回对象或 `JSON.stringify`（换行会变成字面 `\n`）。
   - 独立命令用 `Promise.all` 并发（勿串行循环 `await`）；优先只打印匹配行、统计与失败项，批量读文件或跨步大结果用 `store`/`load` 暂存并仅打印摘要，勿攒全部原始输出。

- 优先用命令自身的早停或摘要参数（如 `git diff --stat`、`rg -l/-c`）限定输出，不为防超预算另套截尾管道。
- 超预算会自动预览头尾；给了落盘路径就用原生文件工具按行读它，不要重跑命令。
- 异常降级：当 PTC 工具不可用、返回环境/插件故障（含 `fallback: use native run_command` 提示），或触发 170 秒/队列超时及交互/批处理限制失败时，立即回退到原生 `run_command`（单文件操作回退原生文件工具），不在同一失败路径上反复重试。例外：`store`/`load` 报错（数据损坏、超出配额、目录不可访问）时不要改用 `run_command`，先重新生成中间结果，或少存、删键、不经暂存完成。
