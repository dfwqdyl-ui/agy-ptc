# agy-ptc 安装说明

agy-ptc 是 Antigravity CLI 的插件，提供 MCP 服务 `agy-ptc_ptc` 及其两个工具 `run_code` 和 `run`。只支持 Windows 10/11。

## 先确认没有旧的同名插件

公开项目 Aliothmoon/agy-ptc 与本插件同名（它的服务键是 `vm`，工具是 `exec`），两者是不同的插件。
安装前用 `agy plugin list` 确认 Aliothmoon/agy-ptc 已卸载；两者不要同时启用。
它留下的 MCP 缓存目录 `%USERPROFILE%\.gemini\antigravity-cli\mcp\agy-ptc_vm` 不影响本插件。

## 依赖

- Node.js 24 或更高，在 PATH 上，或用环境变量 `AGY_PTC_NODE` 指定 node.exe。
- 可选：PowerShell 7（`pwsh()` 用，或设 `AGY_PTC_PWSH`），Git for Windows（`bash()` 用，或设 `AGY_PTC_BASH`）。

## 一键安装（推荐）

`install.ps1` 只写入目标插件根目录下的 `agy-ptc\` 子目录，**不会修改任何 Antigravity 原生客户端全局配置**（如 `%USERPROFILE%\.gemini\antigravity\mcp_config.json`），也不会触碰同级其他插件；支持重复运行进行幂等升级覆盖。

### 从 Release 预编译包安装（无需 Rust 工具链）

下载并解压 Release 包后，在解压目录运行：

```powershell
# 用户级安装（默认）：%USERPROFILE%\.gemini\config\plugins\agy-ptc\
pwsh -File install.ps1

# 工作区级安装：<工作区>\.agents\plugins\agy-ptc\
pwsh -File install.ps1 -Scope Workspace -Workspace <工作区根目录>

# 指定自定义插件根目录（优先级高于 -Scope）
pwsh -File install.ps1 -InstallTo <插件根目录>
```

### 从源码构建并安装

在仓库根目录运行：

```powershell
# 源目录缺少 bin\agy-ptc.exe 时会自动调用 package.ps1 构建；传 -FromSource 可强制重新构建
pwsh -File install.ps1 -FromSource

# 跳过安装后的 doctor 自检 / 仅预览不落盘
pwsh -File install.ps1 -SkipDoctor
pwsh -File install.ps1 -WhatIf
```

## 手动安装位置

也可以手动把整个插件目录（即仓库里的 `plugin\`）复制为下面两处之一，目录名用 `agy-ptc`：

- 只对某个工作区生效：`<工作区>\.agents\plugins\agy-ptc\`
- 对所有工作区生效：`%USERPROFILE%\.gemini\config\plugins\agy-ptc\`

`bin\` 里必须同时有 `agy-ptc.exe` 和 `agy-ptc-runtime.cjs`。`mcp_config.json` 里的 `command` 是相对插件根目录的路径，
复制后不需要改任何配置，也不需要改全局 `mcp_config.json`。

仅打包（不安装）：在仓库根目录运行 `pwsh -File package.ps1`，产物放在 `plugin\bin\`；
加 `-InstallTo <工作区>\.agents\plugins` 可以顺带复制到安装位置。

## 干净卸载

`uninstall.ps1` 同样**不会修改任何原生客户端全局配置**或同级其他插件；卸载前会校验 `plugin.json` 的 `name` 严格为 `agy-ptc` 以防误删，目录不存在时也会幂等成功退出。如果卸载时提示文件被占用，请先退出 Antigravity 客户端后重试。

```powershell
# 卸载用户级插件（默认）
pwsh -File uninstall.ps1

# 卸载工作区级插件或指定目录
pwsh -File uninstall.ps1 -Scope Workspace -Workspace <工作区根目录>
pwsh -File uninstall.ps1 -InstallTo <插件根目录>

# 额外清理临时目录（默认 %TEMP%\agy-ptc）
pwsh -File uninstall.ps1 -CleanTemp

# 额外清理临时目录和统计数据目录（默认 %LOCALAPPDATA%\agy-ptc）
pwsh -File uninstall.ps1 -PurgeData

# 仅预览将删除的路径
pwsh -File uninstall.ps1 -WhatIf
```

## 工具加载方式与已知限制

`mcp_config.json` 把 `run_code` 和 `run` 都标为 `"eager": true`，所以它们作为原生工具 `mcp_agy-ptc_ptc_run_code`、`mcp_agy-ptc_ptc_run` 直接出现在工具列表里，不需要先读 schema，也不需要经 `call_mcp_tool`。改完配置要重启 Antigravity 才生效。

已知限制（2026-12-12 实测）：

- 主会话、`self` 子智能体，以及以 `fork: "coordinator"` 派生的 swarm worker 都能看到这两个工具与 `rules/AGENTS.md` 里的路由规则，并可直接调用。
- 默认（fresh，未传 `fork`）swarm worker 看不到任何插件 MCP 工具（包括 `call_mcp_tool` 与 `<mcp_servers>` 清单）和任何插件规则，只会用原生 `run_command`。这是平台加载行为，插件侧无法改变。
- 统计使用率时应排除默认（fresh）swarm worker，否则数字会被拉低。
- `tools.<name>.eager` 字段的写法来自网页检索，本机官方文档里没有出现，是否生效以重启后工具列表为准。

## 检查

在插件目录下运行 `bin\agy-ptc.exe doctor`，几秒内列出 Node、PowerShell 7、Git Bash 的探测结果和 Job、孤儿管道防护的自测结果。
Node、运行时、Job 或孤儿管道有一项不正常时退出码为 1。
