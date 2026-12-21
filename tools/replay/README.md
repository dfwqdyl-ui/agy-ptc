# 历史命令回放：本地层

把 agy 会话里真实执行过的命令，放到真实仓库的**副本**里重放：A 侧用原生 `pwsh -Command`，B 侧用 agy-ptc 的 `run_code` + `pwsh()`，两侧都降到 Low IL 执行。逐条比较输出、退出码和工作区状态，找出 agy-ptc 引入的差异。两次运行的结果（旧构建和新构建）可以配对比较，用来发现回归。

本层只在本机按需运行，依赖本机的 agy 会话数据和源仓库，不进 CI。可移植的回归用例在封闭层（`tests/`）里。

## 依赖

- Windows 10/11，PowerShell 7（`pwsh.exe`），Git for Windows。
- Node.js ≥ 24：用到内置的 `node:sqlite`，读会话摘要库的副本。
- Python ≥ 3.10，只用标准库（含 `sqlite3`）：`py/` 下的提取、去重分类和计划脚本。以 `python -I -B -X utf8` 方式调用。
- .NET Framework 4 自带的 `csc.exe`：首次运行时把 `lowil/lowil.cs` 编译到 `<workRoot>\bin\lowil-<源码哈希>.exe`，不写进仓库。
- 被测构建：`agy-ptc.exe` 和对应的 `agy-ptc-runtime.cjs`，由命令行参数显式指定。

## 配置

把 `local.config.example.json` 复制成 `local.config.json`。这个文件已被 git 忽略；也可以放在仓库外，用 `--config` 指定路径。

| 项 | 含义 |
|---|---|
| `workRoot` | 工作根目录。每次运行都在下面新建一个独占的 `run-…` 目录，放语料、副本和结果。不能和任何只读路径重叠，不能包含用户目录，也不能落在 `forbidDrives` 列出的盘上（默认是系统盘）。 |
| `sources` | 源仓库，形如 `键 → { path, deps }`。键会写进结果，回归配对时两次运行要用同一套键。`deps` 是建副本时用 robocopy 额外拷入的被忽略目录，例如 `node_modules`。 |
| `protected` | 不回放、但要做 originals-check 的其他仓库。 |
| `agyRoots` | agy 数据根目录，形如 `[{ name, root }]`，`name` 一般取 `desktop` 或 `cli`。 |
| `pwsh`、`python` | 可执行文件路径。 |
| `envPassthrough` | 允许透传给被回放命令的额外环境变量，例如 `CARGO_HOME`。 |
| `maxCopyBytes` | 单份副本的大小上限，默认 5 GiB。 |
| `planSkipPathPrefixes` | 命令里引用这些前缀下的绝对路径时，跳过该命令。 |
| `planAllowPathPrefixes` | `planSkipPathPrefixes` 的例外。 |

语料（transcript 和会话库的副本、`corpus.jsonl`、`unique.jsonl`、`plan.json`、`raw.jsonl`）只写在 `workRoot` 下，不进仓库。仓库内的 `tools/replay/work/` 也已被 git 忽略，但 `workRoot` 不能设在任何源仓库里面（包括本仓库），否则会被重叠检查拒绝。

## 运行

建议从 PowerShell 启动。被回放命令的 `Path` 继承自启动 shell；从 Git Bash 启动时，`usr\bin` 会排在 System32 前面，`whoami` 这类命令会解析到 MSYS 版本。

```powershell
# 0. 构建被测版本（target 目录放在系统盘以外）
cargo build --release --target-dir E:\some\target

# 1. 完整流程：selftest → originals-check（BEFORE）→ 提取 → 建副本 → A/B 回放 → 报告 → originals-check（AFTER，放在 finally 里）
node tools/replay/replay.mjs all --exe E:\some\target\release\agy-ptc.exe `
  --runtime plugin\bin\agy-ptc-runtime.cjs --commit <构建对应的提交> --repos my-app
```

`all` 的可选参数：

| 参数 | 作用 |
|---|---|
| `--config <文件>` | 配置文件路径，默认 `tools/replay/local.config.json`。 |
| `--max-chains-per-repo N` | 每个仓库最多回放 N 条链。 |
| `--max-minutes M` | 时间预算，超出后剩余命令记为跳过。 |
| `--convs id1,id2` | 只暂存指定的会话。 |
| `--max-convs N` | 每个 agy 数据根最多选 N 个会话。 |
| `--plan <plan.json> --unique <unique.jsonl>` | 复用一份固定计划，不重新提取。回归比较时用同一份计划，链内序号才能对齐。 |
| `--pin key=<sha>` | 把副本检出到指定提交，例如和旧一轮保持同一起点。 |
| `--deep` | originals-check 额外对每个文件的内容取哈希，大仓库很慢。 |
| `--keep-stage` | 保留会话副本。默认提取完就删除。 |

退出码：

| 退出码 | 含义 |
|---|---|
| 0 | 正常结束。 |
| 1 | 运行出错（详见 `run.json` 的 `error`）。 |
| 2 | selftest 未通过，没有开跑。 |
| 3 | 原仓库指纹在运行前后不一致，或运行前就取不到某个仓库的指纹（此时不开跑）。 |
| 4 | 构建副本的哈希在运行期间变了。 |

运行目录里的产物：

| 文件 | 内容 |
|---|---|
| `run.json` | 构建信息：exe 和 cjs 的路径、开始与结束时的 SHA-256、运行时首行、commit；另有副本 HEAD、提取统计、originals-check 摘要。 |
| `selftest.json` | 自检结果。 |
| `originals-before.json`、`originals-after.json` | 前后两次指纹。 |
| `corpus.jsonl`、`unique.jsonl`、`plan.json` | 提取得到的语料、去重分类结果和回放计划。 |
| `results.jsonl` | 每条命令一条记录，格式兼容旧一轮的 `sandbox-results.jsonl`。 |
| `raw.jsonl` | 两侧的全文，供分类使用。 |
| `classified.json` | 问题归类。 |
| `report.md` | 报告，不含命令原文。 |

其他子命令：

```powershell
node tools/replay/replay.mjs selftest --exe … --runtime … --commit …     # 只跑自检（在新运行目录里）
node tools/replay/replay.mjs originals-check [--out f.json] [--against before.json] [--deep]
node tools/replay/replay.mjs report --run <运行目录>
# 回归配对：旧构建 vs 新构建
node tools/replay/replay.mjs compare --old <旧 results.jsonl> --new <新 results.jsonl> `
  --old-plan <旧 plan.json> --new-plan <新 plan.json> [--repos k1,k2] [--fixmap fixmap.example.json] --out-dir <目录>
```

## 回归配对

- **配对键**是 (仓库, 会话, 链内序号, 执行腿)，执行腿分 B（`run_code` + `pwsh()`）和 run（`run` 工具 argv 直启）。不按 uid 配对，因为同一条命令会出现在多个链位置。
- **先核对计划**：同一 (仓库, 会话, 序号) 在两份计划里的 step 和 cmd_hash 必须一致，不一致的记入 `plan_mismatch`，不参与分类。没给计划时，退回比较记录里的 step 和 uid。
- **单列**：只在一侧出现、跳过原因不同、位于分叉之后、结果文件内键重复、计划不一致。
- **变化分类**：无变化、修复带来的预期变化（命中 `--fixmap`）、检测规则变化（两侧 `checks` 不同，旧记录同一路流是 order_only/volatile_only，新规则判为 mismatch）、回归、漂移（A 侧也变了，或输出量同向变化）、未知。
- **检测规则版本**：记录里的 `checks` 字段标明检测规则版本。版本 2 新增 `*_whitespace_only`、`run_output_window_mismatch` 和忽略目录指纹，这些类型只有两侧记录都是版本 2 时才参与比较。

## 护栏清单（写在代码里）

| 护栏 | 位置 |
|---|---|
| 对原仓库只做 `git clone --no-hardlinks --template=`、robocopy 复制依赖目录和 `git --no-optional-locks` 查询。会话库和 transcript 先按白名单复制到运行目录再读，不打开原件，也不碰 agy 的其他文件。 | `lib/copies.mjs`、`lib/stage.mjs` |
| `workRoot` 与源仓库、`protected`、agy 数据根中任何一个重叠时拒绝运行；包含用户目录或落在禁止的盘上时也拒绝。 | `lib/config.mjs` |
| 每次运行新建一个独占目录（非递归 mkdir 加归属标记 `.replay-owned`），不复用旧副本。 | `lib/guard.mjs` |
| reset、clean、icacls、删除之前，用 `assertOwned` 校验目标：解析后位于本次运行目录内，路径上每一级都不是 junction 或符号链接。 | `lib/guard.mjs` |
| 每条链开始前，用 `assertSafeGitCopy` 重新校验副本：`.git` 是真目录；没有 `commondir`、`gitdir`、`alternates`；config 里没有 `core.worktree`；工作区里没有 reparse point（依赖目录除外）。 | `lib/guard.mjs` |
| Low 完整性标签只打在 `copies\` 和 `low\` 上。运行目录根、计划、结果、指纹和构建副本都留在 Medium 区。 | `replay.mjs`、`lib/copies.mjs` |
| 驱动在副本里执行的 git（checkout、reset、clean、status）也经 lowil 降到 Low IL，并加 `core.hooksPath=<空目录>` 和 `core.fsmonitor=false`，环境用白名单。 | `lib/proc.mjs` 的 `LowGit` |
| 被回放命令一律映射到副本执行：原仓库路径改写为副本路径。改写后仍引用任何只读路径，或 cwd 不在副本里，就跳过。不保留“在原 cwd 回放”的入口。 | `lib/runner.mjs` |
| 被回放命令只拿到最小环境：按白名单透传，不含 `GIT_DIR`、`GIT_WORK_TREE`、`NODE_OPTIONS` 等；`TEMP`/`TMP` 指向 Low 区。另外注入 git 隔离：`credential.helper=`、`protocol.allow=never`、`GIT_TERMINAL_PROMPT=0`；`HTTP(S)_PROXY` 和 `ALL_PROXY` 指向 `127.0.0.1:9`。 | `lib/proc.mjs` |
| lowil：创建 Job、设置限制、加入 Job 任一步失败都返回 250，挂起的子进程被终止。selftest 用测试开关 `LOWIL_TEST_FAIL_ASSIGN=1` 验证这一点。 | `lowil/lowil.cs` |
| 删除 spill 文件前，校验文件位于本次运行的 agy-ptc spill 目录下。 | `lib/guard.mjs` 的 `assertInSpill` |
| 每次运行先跑 selftest，不通过就不开跑。selftest 的受保护路径用运行目录里新建的一次性目录模拟，不往真实仓库写探针。 | `lib/selftest.mjs` |
| 开跑前和结束后都跑 originals-check，结束检查放在 finally 里。指纹包括：`status --porcelain=v2 --ignored=matching` 的哈希、HEAD、packed-refs、逐个 ref、config、index，各路径由 `rev-parse --git-path` 解析，所以链接 worktree 也正确。结果有变化时大声报错，退出码为 3。 | `lib/originals.mjs` |
| 构建固定：exe 和 cjs 复制进运行目录后只用副本，记录两者的 SHA-256、运行时首行（version、source-hash）和 commit，结束时重算哈希。 | `lib/build.mjs` |
| 结束进程只按自己启动的 PID 树（`taskkill /T /PID`），不按映像名。 | `lib/proc.mjs` |

## 问题归类规则（`lib/classify.mjs`）

由旧的 `sandbox_analyze.py` 移植，按审核清单逐条收紧：

1. **全文**：判漂移看两侧全文（`raw.jsonl` 的 `norm` 字段），按行做多重集合差，抹平耗时、PID、线程号、日期、随机临时名后，两侧差异行必须完全对应。没有全文时只看首个差异摘录，并在理由里注明。
2. **测试/构建**：两侧退出码相同，字节数双向相差不超过 2%（至少 64 B），且差异行都能被易变模式解释，才算漂移；否则判待人工。
3. **进程视图**：不再用宽泛的 `\bps\b`，只认语句开头的 `ps`。差异行里要出现 pwsh、node、agy-ptc 进程行或进程表头才适用；不用于 exit_mismatch。
4. **rg 顺序**：只在 rg 加截取（`Select-Object -First/-Last`、`head`、`-m`）时适用，且两侧行数相同；`select-string`、`git grep` 不再算在内。不截取时，行集合不同判待人工。
5. **MSYS**：A、B 两侧都出现初始化失败才算漂移；只有一侧出现判待人工。
6. **LINK/MSVC**：两侧都失败、退出码相同、字节数相差不超过 2% 才算漂移。
7. **LastWriteTime/随机临时名**：抹平之后两侧必须完全相等（见第 1 条），否则落到待人工。
8. **分叉后连带**：工作区状态比较加上了忽略目录的指纹（文件数和总大小，见 `runner.mjs` 的 `ignoredPrint`），target、dist 等目录里的差异也能触发分叉。
9. **超长脚本**：规则只覆盖 error 和 no_side；state_diverged 交给“分叉后连带”。
10. **ParserError**：重复规则已删除；ParserError 归为预期差异（spec 已记录这一局限）。
11. **run_exit_mismatch**：同一条记录里 run 输出没有差异时，才归为预期差异。

驱动侧（`lib/runner.mjs`）的修改：

12. **normalize**：规范化后相等、原始文本不同时，记为 `*_whitespace_only`，并写明 CRLF 个数或字节数的差异。
13. **sortedEq**：先按分段标题行（以 `===`、`---`、`##`、`***` 开头的行）分段，标题序列必须一致，再在段内排序比较。
14. **run 腿**：不再按 8000 B 跳过比较；带截断标记时比较头尾窗口（`run_output_window_mismatch`）。
15. **vol()**：耗时模式前加 `\b`。

## 已知局限

- **Low IL 只限制写入，不限制读取和网络。** 被回放命令能读到本机任何当前用户可读的文件。网络只靠两道配置挡：代理指向黑洞端口，git 禁用全部传输协议。不走代理的程序（自己建原始套接字）不受这两道约束。这里没有引入 AppContainer 或 Windows Sandbox 这类更外层的隔离。
- **originals-check 只是事后证据。** 它能发现原仓库被改了，不能阻止改动。指纹看的是 git 可见的状态和 `.git` 里的关键文件；不加 `--deep` 时，被忽略文件的内容变化只在条目增减时才会反映出来。多个 worktree 共用 `.git` 时，其他 worktree 的提交会改动公共 refs，报告会精确到具体的 ref 名，需要人工归因。
- 会话库按文件复制时，agy 可能正在写入，副本有小概率不一致。另外，以 `-wal` 文件形式存在、尚未落盘的最新内容也会一并复制。
- 依赖目录（`deps`）里的 reparse point 不扫描。依赖目录由 robocopy 拷入，默认跟随 junction 复制内容。它们的安全靠 Low IL 写保护兜底。
- 忽略目录指纹每次最多扫描 20000 个条目，超出的部分只标“scan cap”。拷入的依赖目录不扫描。
- 没有移植的：
  - `ab_builds.mjs`（新旧构建背靠背复核）：需要时把同一份计划分别用两个构建各跑一次，再用 `compare`。
  - 旧分析脚本里的人工改判表：只适用于那一轮数据。
  - `validate.py`：它原地读取 transcript。
  - 一次性探查脚本。
- 审核清单第 3 条提到的“进程视图导致的 exit_mismatch”没有单独写规则，会落到待人工。
- 提取、分类、计划脚本的规则原样保留，只做了参数化：去掉硬编码路径，用户目录由 `os.homedir()` 推导，路径跳过规则改由配置提供。原因是链内序号要和旧计划对齐。
