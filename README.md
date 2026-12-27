# agy-ptc

[English](README.md) | [简体中文](README.zh-CN.md)

**Platform:** Windows 10/11 | **Runtime:** Node.js 24+ | **MCP Server:** `agy-ptc_ptc` | **License:** [MIT](LICENSE)

`agy-ptc` is a Programmatic Tool Calling (PTC) plugin for Antigravity (Desktop & CLI). It exposes the `agy-ptc_ptc` MCP server with two eager-loaded tools—`run` and `run_code`—so coding agents can launch executables directly without shell overhead, batch independent commands in parallel, and filter large output before it enters model context. **Windows 10/11 only.**

## Core Features

- **Two focused tools**
  - `run`: launches a single executable directly via an `argv` array (no shell wrapper; `.cmd`/`.bat` resolved via `PATHEXT`) and merges stdout/stderr in arrival order.
  - `run_code`: executes an async JavaScript function body in a fresh Node.js process with built-in `run(file, args?, opts?)`, `pwsh(script, opts?)`, `bash(script, opts?)`, and the Node.js standard library, enabling `Promise.all` batching and in-process filtering/aggregation.
- **Subprocess concurrency queue**
  - `run()`, `pwsh()`, and `bash()` inside one `run_code` call share a FIFO queue: `8` commands run at once by default and the rest wait. Pass lightweight commands straight to `Promise.all` without writing your own pool; change the limit with `AGY_PTC_HELPER_CONCURRENCY`.
  - A command's `timeoutMs` starts when it launches, not while it is queued. Queue time counts only toward the call's overall `timeout_ms`.
  - The queue limits how many commands run at once, not how much data a script keeps. Holding many large outputs in variables grows Node.js memory with the number of commands (up to about `32 MiB` captured per command), so extract what you need from each result as it arrives.
- **Cross-call stash: `store(key, value)` / `load(key)`**
  - Two synchronous functions available only inside `run_code`. They save large intermediate results as JSON for later `run_code` calls, so only a summary needs to be printed to the model. `store(key, undefined)` deletes a key; `load` returns `undefined` for a missing one. Keys are 1–64 ASCII letters, digits, `.`, `_`, or `-`, must not start with `.`, and are case-sensitive.
  - Data is visible only within the same MCP session and the same real `cwd` (different spellings of one directory, such as a junction, share it). It is deleted when the session ends; anything left behind by a crash or a locked file is removed by a later startup cleanup once no process owns it and it is older than `24` hours.
  - Quotas apply to each `cwd` in each session: per-key cap `32 MiB` (UTF-8 bytes of JSON), combined cap `128 MiB`, at most `64` keys. Going over a quota throws an error; nothing is truncated and the old value is kept.
- **Output budget & automatic spill**
  - Returned text has a default budget of `8,800` UTF-8 bytes (configurable range `512–10,000`). Larger output automatically keeps its head and tail inline and spills the complete raw output to `%TEMP%\agy-ptc\spill\` (single-file hard cap `32 MiB`; stale temp files older than `24` hours are cleaned up on startup).
- **Windows process-tree & timeout supervision**
  - Timeout: default `120` seconds (hard cap `170` seconds, including queue wait).
  - A Windows Job Object wraps the entire process tree and terminates descendant processes on error, per-command timeout (`unclean`), whole-call timeout, or host cancellation. On clean completion the Job is released (`release_clean`), and bounded orphan-pipe draining prevents leaked pipes from hanging tool calls.
- **Built-in routing rules & self-check**
  - Ships with [plugin/rules/AGENTS.md](plugin/rules/AGENTS.md) to guide agents across native file tools, native `run_command`, `run`, and `run_code`.
  - Provides `agy-ptc doctor` to verify runtime dependencies, latency comparisons, Job Object cleanup, and orphan-pipe protection.

## Architecture

```mermaid
flowchart LR
    Agent["Antigravity Host (Agent)"] -->|"MCP stdio (agy-ptc.exe mcp)"| Sup["Rust Supervisor (Slot / Job / Pipe / Budget & Spill / Stats)"]
    Sup --> Node["Node.js 24+ Runtime (agy-ptc-runtime.cjs: run, pwsh, bash, stdlib)"]
    Node --> Tree["Child Process Tree"]
    Sup -.->|"Unrecoverable fault: fallback hint"| Fallback["Native run_command / File Tools"]
    Fallback -.-> Agent
```

The Rust supervisor follows a strict four-layer unidirectional module architecture documented in [docs/adr/0001-module-dependency-direction.md](docs/adr/0001-module-dependency-direction.md) and enforced by [tests/it/architecture.rs](tests/it/architecture.rs):

- `mcp` / `doctor` → `supervisor` → `output` → `config`
- `stats` → `config` (same layer as `output`, used by `mcp` and `main`, not `doctor`)

## Performance Benchmark

PTC's advantage is **speed and fewer round trips**, not smaller output: a shell command that filters the same way returns about the same number of bytes.

- **5 calls become 1** (S2): 9.4x faster than issuing the five commands as separate calls. A hand-written parallel `pwsh` script also needs only one call; PTC is **1.9x** faster than that.
- **Filtering a 400 KB log** (S3): **3.9x** faster than `pwsh` with the same filter.

Measured on Release build (`agy-ptc 0.2.0`, Node `v24.21.0`, PowerShell `7.6.11`, `git version 2.56.1.windows.1`, Windows 11 x64 `10.0.26300`, AMD Ryzen 9 3950X, 10 measured samples + 2 warmups; times are P50, and P95 is in [docs/benchmark.md](docs/benchmark.md)):

| Scenario | Calls (native → PTC) | Native `pwsh` | Single `pwsh`, same work | PTC | vs native | vs single `pwsh` | Bytes reaching the model (native / single `pwsh` / PTC) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| S1 Single command (`git status --short`) | 1 → 1 | `416 ms` | – | `149 ms` | 2.8x | – | `0` / – / `11` |
| S2 Multi-command batch (5 independent checks) | 5 → 1 | `2,135 ms` | `431 ms` | `227 ms` | 9.4x | **1.9x** | `557` / `602` / `597` |
| S3 Large output filtering (400 KB log → summary & `ERROR` lines) | 1 → 1 | `420 ms` | `311 ms` | `79 ms` | 5.3x | **3.9x** | `10,240`[^cap] / `555` / `549` |
| S4 Budget guard & spill (100 KB text) | 1 → 1 | `414 ms` | – | `148 ms` | 2.8x | – | `10,240`[^cap] / – / `8,798` |

[^cap]: Antigravity truncates native command output to about 10,240 bytes before the model sees it (measured from session transcripts in 2026-12; the host may change this). Raw output is 409,691 bytes in S3 and 102,411 bytes in S4.

- "Single `pwsh`, same work" uses the fastest form we found: S2 starts the `git` processes in parallel through .NET, and S3 filters with `ReadAllLines` and `-match`. S1 and S4 are already single commands.
- In `agy-ptc doctor` (this machine, median of 3): direct `argv git --version` took `79 ms` vs cold `pwsh` `455 ms` (5.8x faster).
- Reproduce locally (full report in [docs/benchmark.md](docs/benchmark.md); CI/perf regression suite in [tests/accept_perf.rs](tests/accept_perf.rs)):

```powershell
node scripts/benchmark.mjs --exe plugin/bin/agy-ptc.exe --samples 10
```

## Quick Install & Clean Uninstall

### Requirements

- **OS**: Windows 10 / 11
- **Required runtime**: Node.js 24 or later (on `PATH`, or pointed to by `AGY_PTC_NODE`)
- **Optional runtimes**:
  - PowerShell 7 (for `pwsh()`, discovered on `PATH` / default install dir, or via `AGY_PTC_PWSH`)
  - Git for Windows (for `bash()`, or via `AGY_PTC_BASH`; explicitly rejects `System32\bash.exe` / WSL)
- **Building from source**: Rust toolchain (Edition 2024 with `clippy` and `rustfmt`), npm, and PowerShell 7

> **Name clash warning:** the public project `Aliothmoon/agy-ptc` shares the same plugin name (its MCP server key is `vm` and its tool is `exec`). Run `agy plugin list` and uninstall or disable it before installing this plugin.

### One-Click Install

[install.ps1](install.ps1) writes **only** to `<plugins-root>\agy-ptc\`. It **never modifies native Antigravity global configuration** (such as `%USERPROFILE%\.gemini\antigravity\mcp_config.json`) or sibling plugins:

```powershell
# User-level install (default): %USERPROFILE%\.gemini\config\plugins\agy-ptc
pwsh -File install.ps1

# Workspace-level install: <workspace>\.agents\plugins\agy-ptc
pwsh -File install.ps1 -Scope Workspace -Workspace "<path>"

# Force build from source via package.ps1 and then install
pwsh -File install.ps1 -FromSource

# Build & package only into plugin\bin\
pwsh -File package.ps1
```

Verify the installation (exit code `0` with all checks `ok` means ready):

```powershell
# Repo checkout
.\plugin\bin\agy-ptc.exe doctor

# Installed copy (user-level default)
& "$env:USERPROFILE\.gemini\config\plugins\agy-ptc\bin\agy-ptc.exe" doctor
```

### Clean Uninstall

[uninstall.ps1](uninstall.ps1) validates that `plugin.json` has `name` strictly equal to `agy-ptc` before deleting, **never touches native client configuration or sibling plugins**, and preserves local stats by default:

```powershell
# Uninstall user-level plugin (keeps local stats and temp files)
pwsh -File uninstall.ps1

# Uninstall workspace-level plugin
pwsh -File uninstall.ps1 -Scope Workspace -Workspace "<path>"

# Also remove temp spill directory (%TEMP%\agy-ptc)
pwsh -File uninstall.ps1 -CleanTemp

# Also remove temp spill directory and stats data (%LOCALAPPDATA%\agy-ptc)
pwsh -File uninstall.ps1 -PurgeData
```

See [plugin/INSTALL.md](plugin/INSTALL.md) for manual installation details and known limitations (fresh swarm workers spawned without `fork: "coordinator"` do not receive plugin MCP tools or routing rules due to host loading behavior).

## Usage Examples & Tool Routing

| Scenario | Recommended Tool | Notes |
| --- | --- | --- |
| Read or edit a single file | Native file tools | No subprocess needed |
| Single executable command (no JS filtering/branching, any output size) | `agy-ptc_ptc.run` | Pass `argv` array and required absolute `cwd`; optional `env`, `timeout_ms`, `max_output_bytes` |
| Multiple commands, JS filtering/aggregation, exit-code branching, separate stderr, or `pwsh()`/`bash()` | `agy-ptc_ptc.run_code` | Pass required absolute `cwd` and async JS body; batch lightweight independent commands with `Promise.all` |
| Tasks over 170 seconds, daemons/watchers, or interactive commands | Native `run_command` | Avoids the 170-second hard cap and process-tree termination |

`run()`, `pwsh()`, and `bash()` resolve to `{ code, stdout, stderr, timedOut, truncated }` (non-zero exit codes do not throw; stdout and stderr are separated).

### Example 1: Single command with `run`

```json
{
  "argv": ["rg", "-l", "TODO", "src"],
  "cwd": "E:\\Downloads\\AGY-PTC"
}
```

### Example 2: Parallel batch and aggregation with `run_code`

```json
{
  "code": "const [s, t] = await Promise.all([run('git', ['status', '--short']), run('rg', ['-c', 'TODO', 'src'])]);\nif (s.code !== 0 || s.truncated) { console.error(s.stderr || 'status failed/truncated'); return; }\nconsole.log(s.stdout.trim() || 'clean');\nif (t.stdout) console.log(t.stdout.trim());",
  "cwd": "E:\\Downloads\\AGY-PTC"
}
```

### Example 3: Large-output filtering, `pwsh()`, and `bash()`

```json
{
  "code": "const r = await pwsh('Get-ChildItem src -Recurse -File | ForEach-Object { $_.FullName }');\nconst rs = r.stdout.split(/\\r?\\n/).filter((l) => l.endsWith('.rs'));\nconsole.log(`rs files: ${rs.length}`);",
  "cwd": "E:\\Downloads\\AGY-PTC"
}
```

### Example 4: Over-budget head/tail retention & spill path

When output exceeds `max_output_bytes` (default `8,800` bytes), the response preserves the beginning and end inline and appends the full raw spill path under `%TEMP%\agy-ptc\spill\`:

```json
{
  "argv": ["git", "log", "--stat", "-n", "100"],
  "cwd": "E:\\Downloads\\AGY-PTC",
  "max_output_bytes": 4096
}
```

## Graceful Fallback & Degradation

`agy-ptc` applies three layers of protection so failures never block an agent session:

1. **Full host isolation**: plugin binaries, config, and stats stay isolated from native client tooling. Uninstalling or failing to launch `agy-ptc` leaves native `run_command` and file tools unaffected.
2. **Selective server-side fallback hints**: for unrecoverable PTC/environment/infrastructure faults defined in `FaultKind::suggests_native_fallback()` ([src/output/mod.rs](src/output/mod.rs))—such as missing Node.js, runtime, Job/pipe failures, runtime version mismatch, or missing `pwsh`/Git Bash—the server appends `; fallback: use native run_command`. User script syntax errors and missing user commands (`ENOENT`) do **not** emit misleading fallback hints. Neither do `store`/`load` errors, because `run_command` cannot restore stashed data.
3. **Agent routing contract**: [plugin/rules/AGENTS.md](plugin/rules/AGENTS.md) instructs agents to immediately fall back to native `run_command` (or native file tools) when PTC is unavailable, reports environment/runtime errors, hits the 170-second or queue timeout, or runs into batch/interactive limits instead of retrying in a loop. `store`/`load` errors are the exception: agents regenerate the intermediate result or adjust how they use the stash first.

Verified by [tests/it/fallback_degradation.rs](tests/it/fallback_degradation.rs).

## Security Model & Boundaries

- **Trusted local supervisor, not a sandbox**: `agy-ptc` executes with the caller's full OS user permissions; `node:vm` is used only to preserve stack-trace line numbers, not for isolation.
- **No-shell direct launching**: `run` and `run()` invoke executables directly without a shell wrapper. Note Windows `.cmd`/`.bat` wrappers (`npm`, `pnpm`, `npx`) go through `cmd.exe` (8,191-char command-line limit, no newlines in args, possible `%VAR%` re-expansion).
- **Privacy-safe local stats by default**: call stats record metadata only (no command args, code bodies, raw errors, paths, or stash keys and values). Data passed to `store()` is itself kept as plain JSON under `%TEMP%\agy-ptc\stash\`. Stats storage stays on a local volume and rejects UNC paths and reparse points (symlinks/junctions).
- **Handle isolation & Job Object semantics**: each call runs in a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK`. Processes still inside the Job are terminated on error, per-command timeout (`unclean`), whole-call timeout, or host cancellation; on clean completion the Job is released (`release_clean`) while intentionally detached breakaway processes can outlive the call, and pipe draining remains bounded.

See [SECURITY.md](SECURITY.md) for the full security policy and vulnerability reporting process.

## CLI Subcommands

```text
agy-ptc mcp          # Start MCP stdio server (invoked by plugin/mcp_config.json)
agy-ptc doctor       # Check Node / runtime / PowerShell 7 / Git Bash / latency / Job / orphan pipes
agy-ptc stats        # Inspect local call statistics and error attribution
agy-ptc --version    # Print package version (or -V)
```

### `agy-ptc stats` & Retention

```text
agy-ptc stats [--days <1..=3650> | --all] [--build <prefix>] [--defects] [--limit <1..=10000>] [--by-version] [--show-context] [--json]
```

- **Window & filtering**: defaults to the last `7` UTC days (`[today_utc - (N - 1)d 00:00:00Z, now]`); `--all` reads all retained records (mutually exclusive with `--days`); `--build <prefix>` filters records by case-sensitive ASCII build prefix (one prefix may match multiple builds, e.g. `0.2.0+2ed1b12` matches `0.2.0+2ed1b12-dirty`; prefixes starting with `-`, duplicates, or invalid/over-64-byte values exit with code `2`); `--limit` (default `50`) caps hotspots, defect entries, and `--json` `defects`.
- **Views & output**: prints a four-section summary by default (overview, 6-category attribution funnel, hotspots & allowlisted `run` commands, recent defect excerpts); `--defects` expands suspect plugin/environment defects and auxiliary anomaly flags (newest `ts` first, reverse file order on ties, displaying `error_subcode` when present); the default excerpt omits both `ok` records and caller-error records (`caller_code_error` / `caller_misuse`) whose only anomaly is the `unclean` flag and prints their counts separately at the end, while `--defects` lists them tagged `[ok_unclean]` and `[caller_unclean]`; `--by-version` compares metrics across builds sorted by most recently active time in the query window (newest first, with normalized UTC date ranges in text and `first_ts` / `last_ts` in JSON); `--json` emits `schema_version: 1` JSON, whose `defects` array does not filter these records and includes `error_subcode` only when present.
- **Script error breakdown**: error hotspots split `user_runtime_error` by `error_subcode`: `module_not_found`, `fs_error`, `assertion_error`, `child_process_error`, `syntax_error`, `type_error`, `reference_error`, `range_error`, `thrown_error`, or `other`. Only the category is recorded, never the error text; older records without the field are counted separately and labeled `(legacy)` in text hotspots.
- **Overview, queueing, stash, and spill sources** (fields under `summary` in `--json`; the text report shows them only when there is data):
  - `run_exited_calls`: count of `run` calls that exited with a non-zero exit code (the text overview also shows its share of `run` calls).
  - `helpers`: `queued_calls` (calls in which a command had to queue), `queued_helpers_total` (commands that queued), `peak_concurrency_max` (peak command concurrency), and `concurrency_samples` (calls that reported these values); `multi_concurrency_samples`, `serial_multi_calls`, and `serial_multi_ratio` track the share of eligible multi-command calls whose peak helper concurrency was `1` (note: lowering `AGY_PTC_HELPER_CONCURRENCY`, e.g. to `1`, caps peak concurrency and raises this ratio; an in-slot launch failure (`spawn_error`) is counted in peak slot occupancy before being deducted from eligible commands, which can also affect this ratio). `single_run_passthrough` excludes scripts over 8 lines and calls with `stash` metrics.
  - `stash`: successful `store`/`load` `writes`, `reads`, `hits`, and `deletes`, plus `hit_rate`.
  - `output_flags.spill_sources`: spilled calls split into five sources that add up to `spilled`. `run` is the `run` tool; `zero_helper` is `run_code` that launched no command; `single_pass` is one command whose output was returned almost unchanged; `multi_pass` is several commands whose output was concatenated almost in full; everything else is `other`.
- **Exit codes**: `0` success (including missing dir or 0 valid records); `1` unreadable dir/file or local path security check failure; `2` invalid, out-of-range, duplicate, or conflicting arguments.
- **Storage, `90 days` retention & privacy**: records are appended to UTC monthly JSONL files at `%LOCALAPPDATA%\agy-ptc\stats\calls-YYYY-MM.jsonl`. Months whose last day is more than `90 days` before the current UTC date are automatically deleted on MCP startup and on the first write after a UTC day rollover. Default mode stores **zero raw caller content**. Enabling `AGY_PTC_STATS_CAPTURE_CONTEXT` captures truncated debug context on non-`ok` or auxiliary-anomaly calls (which may contain sensitive arguments, paths, or error output); even historical debug context is hidden unless `--show-context` is explicitly passed.

## Environment Variables

Official runtime configuration variables (all optional):

| Variable | Description | Default |
| --- | --- | --- |
| `AGY_PTC_NODE` | Override path to `node.exe` | Search `PATH` for `node.exe` |
| `AGY_PTC_PWSH` | Override path to `pwsh.exe` | Search `PATH` and `%ProgramFiles%\PowerShell\7\pwsh.exe` |
| `AGY_PTC_BASH` | Override path to Git Bash `bash.exe` | Resolve via `git.exe`, registry, and common paths (rejects System32/WSL) |
| `AGY_PTC_RUNTIME` | Override path to runtime bundle | `agy-ptc-runtime.cjs` beside `agy-ptc.exe` |
| `AGY_PTC_MAX_CONCURRENCY` | Max concurrent executions (clamped to `1–16`) | `4` |
| `AGY_PTC_HELPER_CONCURRENCY` | Max concurrent `run()`/`pwsh()`/`bash()` commands inside one `run_code` call; extra calls queue in FIFO order (clamped to `1–32`) | `8` |
| `AGY_PTC_STATS` | Stats write/cleanup switch (`0`/`false`/`off` disables; CLI reads unaffected) | Enabled |
| `AGY_PTC_STATS_DIR` | Override stats log directory (local volume only; rejects reparse points/UNC) | `%LOCALAPPDATA%\agy-ptc\stats` |
| `AGY_PTC_STATS_CAPTURE_CONTEXT` | Debug switch to capture truncated failure context (`1`/`true`/`on`; disables zero-sensitive guarantee) | Disabled |

Test-only variables are prefixed with `AGY_PTC_TEST_*` and documented in [src/config.rs](src/config.rs).

### Build-Time Variable

- `AGY_PTC_BUILD_ID`: read only at compile time by [build.rs](build.rs) to override the `build` field in stats records (ASCII alphanumeric, `.`, `+`, `-`, `_`, ≤ 64 bytes; invalid/oversized values fall back). When unset, `build.rs` probes `<CargoVersion>+<short-hash>` (appending `-dirty` when tracked files differ) and falls back silently to `<CargoVersion>`. [package.ps1](package.ps1) computes and passes this automatically for release builds. `agy-ptc --version` / `-V` and runtime version checks always use `<CargoVersion>` only.

## Repository Structure

```text
.
├── src/                    # Rust supervisor (mcp / supervisor / output / stats / doctor / config)
├── runtime/                # Node.js runtime source and esbuild bundle scripts
├── plugin/                 # Distributable plugin directory (plugin.json / mcp_config.json / rules / assets / bin)
├── tests/                  # Integration, acceptance, architecture, fallback, and replay tests
├── docs/                   # ADRs, agent docs, and benchmark report
├── scripts/                # benchmark.mjs and check-host-transcript.ps1
├── perf/                   # Performance baseline data (baseline.json)
├── tools/                  # Replay and helper utilities
├── install.ps1             # One-click idempotent installer
├── uninstall.ps1           # Safe clean uninstaller
├── package.ps1             # Build, verify runtime, package release, and optional install script
├── CONTRIBUTING.md         # Contribution guide
├── SECURITY.md             # Security policy & boundaries
├── THIRD_PARTY_NOTICES.md  # Third-party license notices
├── LICENSE                 # MIT License
├── README.md               # English README (default)
└── README.zh-CN.md         # Simplified Chinese README
```

## Development & Testing

```powershell
# 1. After editing runtime/src, rebuild and verify bundle consistency
Push-Location runtime
npm ci
npm run build
npm run check
Pop-Location

# 2. Format and lint gates (enforced by package.ps1)
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings

# 3. Run unit and integration tests
cargo test

# 4. Optional stricter test switches
# $env:AGY_PTC_TEST_REQUIRE_ALL = '1'   # Fail instead of skip when pwsh/bash are missing
# $env:AGY_PTC_TEST_HEAVY = '1'         # Run heavy concurrency and soak tests
# $env:AGY_PTC_TEST_PERF = '1'          # Run perf regression checks (set 'record' to update baseline)

# 5. Inspect agy-ptc tool calls in the latest host transcript
pwsh -NoProfile -File scripts\check-host-transcript.ps1 -Latest
```

See [CONTRIBUTING.md](CONTRIBUTING.md), [SECURITY.md](SECURITY.md), and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## License

Released under the [MIT License](LICENSE). Copyright (c) 2026 dfwqdyl.
