# Security Policy

## Reporting a Vulnerability

Please report suspected security vulnerabilities privately through GitHub Private Vulnerability
Reporting:

- https://github.com/dfwqdyl-ui/agy-ptc/security/advisories/new

Do **not** open public issues or pull requests for undisclosed security vulnerabilities. Include
reproduction steps, affected version (`agy-ptc --version`), and environment details (Windows, Node.js,
and PowerShell versions).

## Security Model and Design Boundaries

`agy-ptc` is a **local execution supervisor for trusted coding agents**, not a multi-tenant security
sandbox. Contributors and users should understand the following boundaries verified against the
implementation:

1. **No VM-level or OS-user sandboxing (`node:vm` is not an isolation boundary)**:
   `runtime/src/program.cjs` uses `node:vm` solely to compile the program wrapper and preserve line
   numbers in stack traces. Code executed through `run_code` or `run` runs with the caller's full OS
   user permissions. Process lifecycle containment relies on spawning a fresh Node.js process per call
   inside a Windows Job Object.
2. **Environment variable overrides and `NODE_OPTIONS`**:
   Callers may pass arbitrary `env` overrides (merged case-insensitively; `null` deletes a variable).
   `src/supervisor/process.rs` strips `NODE_OPTIONS` only from the bootstrap Node.js process
   environment to prevent preload code from interfering with runtime initialization. The original
   value is forwarded in the payload and restored by `runtime/src/helper.cjs` for child commands
   unless overridden by `opts.env`.
3. **Windows `.cmd` / `.bat` batch file hazards**:
   When launching batch wrappers (such as `npm`, `pnpm`, or `npx`) through `cross-spawn`, Windows
   `cmd.exe` enforces an 8191-character command-line limit, forbids line breaks inside arguments,
   and may perform secondary `%VAR%` expansion inside the script. Prefer direct executables over batch
   wrappers when handling untrusted strings.
4. **Job Object `JOB_OBJECT_LIMIT_BREAKAWAY_OK` semantics**:
   `src/supervisor/job.rs` sets `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK`
   to allow intentionally detached daemons. On timeout or cancellation, only processes still inside
   the Job Object are terminated; processes that explicitly broke away can outlive the call, while
   stdout/stderr pipe draining is bounded so the supervisor does not hang waiting on inherited pipes.
5. **Path and temporary directory assumptions**:
   - `cwd` accepts any existing absolute path (including UNC paths or symlinks).
   - Temporary spill files default to `%TEMP%\agy-ptc` (overrideable via `AGY_PTC_TEST_TEMP_DIR` in
     tests), assuming `%TEMP%` is a per-user private directory.
   - `store()` data lives under the same assumption in `%TEMP%\agy-ptc\stash\`, in one directory per MCP
     process instance and, below it, one per hash of the real `cwd`. This only keeps sessions and
     working directories from mixing; it is not access control, and any process running as the same
     user can read the files.
     On exit the server first shuts down its runtime (waiting at most 3 seconds for in-flight calls),
     then deletes its own session directory on a best-effort basis. While running it holds
     `.owner.lock` open exclusively, so the startup cleanup of another instance never deletes a live
     session; it removes only sessions that nobody owns and that are older than 24 hours.
   - Local stats storage (`%LOCALAPPDATA%\agy-ptc\stats`, or custom `AGY_PTC_STATS_DIR`) is enforced
     by `src/stats/path.rs` to stay on a local non-remote drive and strictly rejects UNC paths and
     reparse points (symlinks/junctions) along the checked directory chain.
6. **Privacy boundary for local stats**:
   By default, call statistics record metadata only and never persist caller command arguments,
   source code, paths, raw output, or `store()`/`load()` key names and values (only operation counts).
   The stash itself stores values as plain JSON in the per-user `%TEMP%` by design, with key names
   hex-encoded (not encrypted) in file names. Enabling `AGY_PTC_STATS_CAPTURE_CONTEXT` is an explicit
   opt-in debug mode that captures `cwd_name`, `error_head`, and `input_preview` for non-`ok` or
   auxiliary-anomaly calls (capped within the 4096-byte JSONL line limit), which may contain
   sensitive data from command arguments, script text (including stash keys and values written in it),
   file paths, or error snippets.

---

## 简要中文说明

如发现未修复的安全漏洞，请勿提交公开 Issue，请通过 [GitHub Private Vulnerability Reporting](https://github.com/dfwqdyl-ui/agy-ptc/security/advisories/new) 私密报告。
`agy-ptc` 定位为面向受信任本地代理的执行监管进程，而非多租户隔离沙箱（`node:vm` 仅用于行号映射；`cwd` 放行绝对路径、`%TEMP%` 假定为每用户私有目录、默认统计字段零原文落盘，也不含暂存的键名与值；`store()` 的正文按设计以 JSON 明文保存在每用户私有的 `%TEMP%\agy-ptc\stash\`，会话退出时尽力清理；显式开启 `AGY_PTC_STATS_CAPTURE_CONTEXT` 调试模式后仍可能采样脚本文本）。
