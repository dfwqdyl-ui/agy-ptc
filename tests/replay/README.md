# 历史命令回放回归库

把一次真实命令差分回放的结果固化成两层回归测试：

- **封闭层**（本目录与 `tests/it/replay_hermetic.rs`）：任何装了 Node 24 的 Windows 机器都能跑，`cargo test` 默认运行核心子集。
- **本地层**（`tools/replay/`）：只在本机选择性开启，从本机会话记录重新提取命令，在副本里回放。用法、配置与隔离护栏见该目录自己的说明，本文只讲封闭层。

## 怎么跑

| 命令 | 跑什么 |
|---|---|
| `cargo test --test it replay_hermetic::` | 核心子集（`core: true`，每种故障机制至少一条）、用例文件自检、三项独立断言、故障注入变红证明、落盘硬上限 |
| `AGY_PTC_TEST_HEAVY=1 cargo test --test it replay_hermetic::` | 另外跑全量用例 |
| `AGY_PTC_TEST_PERF=1 cargo test --test it replay_hermetic::` | 另外把耗时与 `perf/baseline.json` 的 `replay` 节比较并断言 |
| `AGY_PTC_TEST_PERF=record cargo test --test it replay_hermetic::replay_core` | 重新录制 `replay` 节（只改写这一节）；录制和判定都建议带 `replay_core` 过滤，让核心套件单独运行，不与同文件的其他测试并行 |
| `AGY_PTC_TEST_REQUIRE_ALL=1 ...` | 缺 pwsh、git、rg、node 时直接失败，而不是跳过 |

每次运行都会：

- 打印实际加载的 exe 和运行时单文件的路径与 SHA-256，以及 git、rg、node、pwsh 的版本；
- 把每条用例的基准耗时、agy-ptc 耗时、原生输出字节数、返回体字节数写到 `target/replay-hermetic/metrics-<套件>.json`，并打印两条执行腿各自的 P50/P95、额外耗时与字节比；
- 缺少外部工具的用例打印 `SKIPPED:` 并计入跳过数。

默认运行的耗时（debug 构建，4 个 worker，本机 32 核；测量时机器上另有一个长时间运行的回放任务占用 CPU，数字偏高）：`cargo test --test it replay_hermetic::` 连跑 3 次，测试二进制分别用时 14.4 s、13.2 s、16.2 s，其中核心子集墙钟 12.3 s、11.4 s、13.8 s。`cargo test` 逐个运行测试二进制，所以默认全量测试大约因此多出 15 s。全量用例（HEAVY）墙钟约 43–48 s。`perf/baseline.json` 的 `replay` 节也是在同样的负载下录制的。

失败信息的格式是 `[用例 id 执行腿 握手路径] 第一个不一致的字段：说明`，同一次运行里所有失败的用例一起列出。

## 测试是怎么比较的

每条用例在现场生成的夹具上跑两遍：A 侧是基准，B 侧经 agy-ptc。基准在运行时现算，不存黄金输出。

### A/B 等价条件

两侧只应在“经不经过 agy-ptc”这一环上不同，出现差异时就能直接指向 agy-ptc 的启动、采集、解码、清洗和预算。

- **pwsh 腿**
  - 两侧用同一个 `pwsh.exe`：测试进程自己找到 PowerShell 7，再通过 `AGY_PTC_PWSH` 交给 B 侧，避免两套查找逻辑找到不同的程序。
  - 同一组启动参数（`-NoLogo -NoProfile -NonInteractive -OutputFormat Text -EncodedCommand`）和 spec 规定的同一段编码前导。测试里单独写了一份，没有从运行时读取，所以前导或参数被改坏时 A/B 仍然一致。这几项另有独立断言，见下文。
  - stdin 都接空设备；A 侧以 `CREATE_NO_WINDOW` 启动。
  - 环境：A 侧补上 helper 的四个默认变量（`NO_COLOR`、`PAGER`、`GIT_PAGER`、`GIT_TERMINAL_PROMPT`），两侧再设同一组用例环境（git 只读夹具外的一份全局配置，作者和日期固定，`LC_ALL=C`，清掉 `RIPGREP_CONFIG_PATH`、`GIT_DIR`、`GIT_WORK_TREE`）。B 侧环境里还多出 `AGY_PTC_*`，所以用例不打印整个环境。
  - A 侧由测试进程分别采集 stdout、stderr 的原始字节，按同一规则解码（合法 UTF-8 用 UTF-8，否则 GB18030）。
  - B 侧程序调用 `pwsh()`，把返回的 `code/stdout/stderr/timedOut/truncated` 写进夹具外的结果文件，测试逐字段与 A 侧比较。这一层验证采集是否保真。
  - 程序随后把 stdout 写到 `process.stdout`、stderr 写到 `process.stderr`。测试另外检查 `run_code` 的返回体：不超过有效预算；放得下时等于按参考清洗后的整条流；截断时标记里的总字节数、行数与整条流一致，落盘文件逐字节一致，头尾分别是原文的前缀、后缀。这一层验证渲染是否保真，也覆盖了“程序写的 stderr 在成功时不能丢”（E3）。
- **run 腿**
  - 基准是测试进程直接以 argv 启动同一程序，stdout 和 stderr 接到同一条管道，与 `run` 工具的合流方式一致。不拿 pwsh 当 `run` 的基准：pwsh `-Command` 会把原生非零退出码折成 1。
  - 返回体应等于合流输出经同样解码、参考清洗后的文本；非零退出码对应 `[exit N]`；截断时落盘文件与 A 侧原始字节逐字节一致。
  - `.cmd`/`.bat` 单独建用例：标准库与 cross-spawn 给 cmd.exe 拼命令行的方式不同（后者给每个参数加引号），所以这类用例不做 A/B 差分，返回体按用例里的字面期望 `run_body` 断言，退出码和 `isError` 照样检查。
  - 带路径分隔符的相对程序路径，A 侧按夹具根解析，与 `run` 工具一致。
- **夹具**：每次运行在 `target/tmp` 下由测试现场生成一份模板，两侧各复制一份，根路径等长（`…-a\fx` 与 `…-b\fx`），所以归一化之后列宽和折行也一致。所有文件和目录的修改时间固定为 2024-01-02 03:04:05 UTC，git 的作者、提交日期、配置都固定，提交哈希在任何机器上都一样。写文件的用例（`mutates: true`）每条用一份新复制的夹具，跑完比较两侧夹具里 `.git` 之外的全部文件和 `HEAD`。
- **归一化**：只把夹具根路径本身替换成 `<ROOT>`，包括原样、正斜杠、反斜杠加倍三种写法，不做其他替换。

### A/B 差分覆盖不到的三项（独立断言）

两侧用同一段前导、同一种参数传递，这三项坏了差分也看不出来，所以单独写了字面期望：

- `pwsh_preamble_is_in_effect`：控制台输入输出编码和 `$OutputEncoding` 都是 UTF-8，中文经管道交给原生程序时是 UTF-8 字节。
- `argv_reaches_child_verbatim`：空参数、尾随反斜杠、内嵌引号、`%PATH%`、`^&|<>`、制表符、换行、中文，经 `run` 工具和程序内 `run()` 逐字到达子进程。
- `overlong_pwsh_script_is_rejected`：超长脚本返回 `RangeError`，并建议改用 JS；略短于上限的脚本照常执行。

### “两侧一起失败”不算一致

基准侧必须先满足用例的 `expect`。不满足说明夹具或用例坏了，判失败，错误信息里带上基准侧的输出。

## 用例文件 `cases.jsonl`

每行一条，字段：

| 字段 | 必填 | 含义 |
|---|---|---|
| `id` | 是 | 原语料的稳定 id（`c` 开头），用于追溯；合成用例以 `s` 开头，由内容哈希得出 |
| `synthetic` | 否 | 语料里找不到形状对应的命令、为覆盖某种机制（启动失败、GBK 直通、进度输出、超过 1 MiB 等）而写的用例 |
| `tags` | 是 | 特征标签；`tests/it/replay_hermetic.rs` 的 `CORE_MECHANISMS` 列出核心子集必须覆盖的标签 |
| `leg` | 是 | `pwsh`、`run` 或 `both` |
| `script` / `argv` | 按 `leg` | pwsh 脚本，或 run 的 argv（`both` 两个都要） |
| `compare` | 是 | 比较档位，见下 |
| `expect` | 是 | 基准侧应满足的条件，至少有一个能观察到内容的字面断言 |
| `preserved` | 是 | 改写后保留、而且有断言能观察到的特征 |
| `core` | 否 | 属于核心子集（默认运行） |
| `mutates` | 否 | 会写夹具：每条用新夹具，并比较两侧夹具状态 |
| `needs` | 否 | 需要的外部工具（`git`、`rg`、`node`；pwsh 腿自动需要 `pwsh`） |
| `budget` | 否 | `max_output_bytes`，默认 8800，取 512–10000 |
| `env` | 否 | 用例专属环境变量，值为 `null` 表示删除 |

`expect` 的键：`exit`、`stdout_contains`、`stderr_contains`、`stdout_not_contains`、`stderr_not_contains`、`stdout_lines`、`stdout_min_bytes`、`stderr_empty`、`files`（夹具状态：`exists`、`contains`、`equals`、`bytes_hex`）、`launch_error`、`run_body`。前面加 `pwsh_` 或 `run_` 只对那条腿生效（例如 `pwsh_exit: 1`、`run_exit: 128`）。run 腿是合流输出，`stdout_*` 与 `stderr_*` 都在合流文本里找。`expect` 里可以写 `<ROOT>` 表示夹具根。

### 比较档位

- `exact`：逐字节一致，保留空白和末尾换行。
- `unordered_lines`：按行（连同行尾）排序后比较，保留重复行。用于多线程生产者（多路径的 rg）或 `2>&1` 合流这类行序不定的输出。
- `exit_and_lines`：只比退出码和行数。只用于行数本身就是验证目标的用例，例如合流顺序不定、又被 `Select-Object -First N` 截断的输出；用例的 `expect` 必须写 `stdout_lines`。

### 怎么新增用例

1. 在语料里找候选（含密钥标签的一律不选），记下它的 `id`。语料里没有对应形状的机制用例标 `synthetic: true`，id 用 `s` 加内容哈希的前 12 位。
2. 改写：
   - 保留命令的形状：引号层次、转义、here-string 结构、非 ASCII 字符、管道、重定向。
   - 路径改成夹具里的相对路径；夹具里有带空格、中文、方括号的路径，不要都改成 `a.txt`。
   - 项目标识符换成夹具里的合成标识符（`makeWidget`、`WIDGET_LIMIT` 等）。
   - here-string 的载荷换成同等结构的合成内容，管道给 `node -`，不要依赖 Python。
   - 多线程生产者加 `Select-Object -First N` 时，让生产者顺序固定（例如 `rg --sort path`），保留提前关闭管道的行为。
3. 写 `preserved`，并让 `expect` 里至少有一个字面量：这个特征一旦在改写或执行中丢失，字面量就不会出现。坏 ref 一类的失败用例要证明失败发生在预期的那一步（例如断言 `bad revision`，同时断言不含 `not a git repository`）。
4. 写文件、重定向的用例标 `mutates: true`，并在 `expect.files` 里写夹具状态断言。
5. 不要依赖本机语言：pwsh 和 cmd 的错误消息会本地化，断言里用 cmdlet 名、路径等不随语言变化的部分。
6. 跑 `AGY_PTC_TEST_HEAVY=1 cargo test --test it replay_hermetic::`。基准侧不满足 `expect` 时，失败信息里有基准的实际输出，据此修正用例。
7. 如果新用例暴露了 agy-ptc 的真实差异，不要为了变绿去改用例：先报告，再决定修 agy-ptc 还是把它记成预期差异。

### 脱敏与密钥扫描

提交进仓库的用例只能含改写后的内容：不能有真实路径、用户名、项目名，不能有原项目里的标识符，也不能有原 here-string 的载荷。

- 仓库内的自检（`cases_file_is_well_formed_and_covers_every_mechanism`）用通用模式扫描 `cases.jsonl` 和本文件：盘符绝对路径、用户目录片段、常见密钥前缀、口令和令牌赋值一类片段。模式清单见 `tests/it/replay_hermetic.rs` 的 `hygiene_violations`（本文件不重复列出，否则会被自己扫到）。
- 提交前另做一次本地扫描：从语料的 `cwd`、`cwds`、`workspaces` 字段提取真实路径的每一级目录名和用户名，生成拒绝清单，再对所有新提交的文件（用例、本文件、测试源码）和提交说明做不区分大小写的查找。拒绝清单本身含真实名字，只放在本机临时目录，不进仓库。

## 变红证明

要证明这一层对已知的坏版本会报错。两次红灯的失效点不同。

1. **故障注入（常驻用例 `replay_layer_detects_injected_capture_fault`）**：把仓库里的运行时复制到临时目录，在 helper 的采集路径上把锚点 `stdout: text(streams[0]),` 替换成 `stdout: text(streams[0]).slice(0, -1),`（丢掉 stdout 的最后一个字符；锚点必须恰好命中一次），MCP 照常工作。三条用例都必须在“字段 stdout 不同”上失败。
   - 手动对核心子集复现：把同样修改过的运行时交给 `AGY_PTC_TEST_REPLAY_RUNTIME`，再跑 `cargo test --test it replay_hermetic::replay_core`。stdout 非空的 pwsh 腿用例全部在“字段 stdout 不同”上失败；run 腿不经过这段代码，照常通过。
2. **旧构建（手动）**：用 bf57deb 的 exe 和同版本的运行时单文件配对，专门证明 E3 修复的问题（`run_code` 正常结束时，程序自己写到 `process.stderr` 的内容被丢弃）。
   - 命令：`AGY_PTC_TEST_REPLAY_EXE=<旧构建目录>\agy-ptc.exe AGY_PTC_TEST_REPLAY_RUNTIME=<旧构建目录>\agy-ptc-runtime.cjs cargo test --test it replay_hermetic::replay_core`。
   - 预期：只有 stderr 非空的 pwsh 腿用例失败（`c02d845780268` 等），失败点都是“返回体：与程序写出的整条流不同”，返回体里缺 stderr 部分；其余核心用例照常通过。
   - 注意：历史回放的程序模板会用 `console.log` 重新打印 `r.stderr`，用那种模板旧构建也能通过，证明不了任何东西。本层的程序直接写 `process.stderr`。

## P0 覆盖映射

默认 `cargo test` 全绿不等于 P0 全部验收。下表列出 P0 各项由哪些测试承担。

| P0 项 | 测试 | 默认 / HEAVY |
|---|---|---|
| 命令执行正确性：参数丢失、转义 | 本层核心与全量用例；`argv_reaches_child_verbatim`；`tests/it/accept_argv.rs` | 默认（全量用例在 HEAVY） |
| 命令执行正确性：静默失败、退出码 | 本层带 `exit_code`、`launch_error`、`silent_failure` 标签的用例；`tests/it/accept_argv.rs` 的 `launch_failures_are_reported` | 默认 |
| 生命周期：取消 | `tests/it/timeout_cancel.rs` 的 `cancel_kills_tree_and_sends_no_response`；`tests/it/concurrency.rs` 的 `cancel_while_queued_dequeues_immediately` | 默认 |
| 生命周期：超时 | `tests/it/timeout_cancel.rs`（整段超时）；`tests/it/clean_end.rs`（单条命令超时） | 默认 |
| 生命周期：崩溃清理 | `tests/it/timeout_cancel.rs` 的 `killing_agy_ptc_cleans_up_tree_in_execution_job`；`tests/it/accept_lifecycle.rs` 的 `killing_agy_ptc_mid_calls_cleans_every_tree` | 默认 |
| 生命周期：长时间运行无残留、无增长 | `tests/it/accept_lifecycle.rs` 的 `soak_mixed_calls_leave_no_residue_and_bounded_growth` | HEAVY |
| 并发上限：排队、排队超时 | `tests/it/concurrency.rs` | 默认 |
| 并发上限：共享采集额度 | `tests/it/accept_concurrency.rs` 的 `aggregate_capture_memory_is_bounded` | 默认 |
| 并发上限：多路大输出 | `tests/it/accept_concurrency.rs` 的 `promise_all_big_outputs_in_one_call`、`concurrent_calls_each_with_promise_all_big_outputs` | HEAVY |
| 回放副作用隔离 | 本层：两侧独立夹具、写文件用例比较两侧夹具状态；守护进程去留见 `tests/it/clean_end.rs`、`tests/it/concurrency.rs`；对真实仓库只读等护栏属于本地层 | 默认（本地层另跑） |
| 输出完整性、落盘 | 本层返回体校验与 `spill_over_hard_cap_keeps_raw_prefix_and_note`；`tests/it/accept_output.rs`；`tests/it/spill_limits.rs` | 默认 |
| 性能 | 本层 `AGY_PTC_TEST_PERF`；`tests/accept_perf.rs` | 只在 PERF 下 |

## 已知局限

- A 侧的 pwsh 由测试进程以 `CREATE_NO_WINDOW` 拉起，B 侧的 pwsh 由没有控制台的 Node 拉起，控制台环境并不完全相同。实测两侧 `Format-Table` 与目录头的折行一致，但没有逐项证明控制台宽度相同。
- `exit_and_lines` 档位只比行数，看不出行内内容的丢失，所以只给合流顺序不定的用例用。
- 参考清洗是按 spec 写的独立实现，只用于“放得下时返回体应该是什么”。含 ANSI 或单独 `\r` 的输出被截断时，只检查统计和落盘文件，不检查头尾。
- `AGY_PTC_TEST_PERF=record` 时 `tests/accept_perf.rs` 与本层各自只改写 `perf/baseline.json` 里自己的字段（`shapes` 等 / `replay` 节），互不冲掉，录制顺序不限。
- 本层新增的测试专用变量 `AGY_PTC_TEST_REPLAY_EXE`、`AGY_PTC_TEST_REPLAY_RUNTIME` 只由测试读取，已登记在 `src/config.rs`。
