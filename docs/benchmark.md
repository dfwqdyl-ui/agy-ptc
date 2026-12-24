# agy-ptc Benchmark Report (Native `pwsh` vs PTC MCP)

- **Date**: 2026-12-24T14:49:32.623Z
- **OS / CPU**: win32 10.0.26300 x64 (AMD Ryzen 9 3950X 16-Core Processor, 32 cores)
- **Versions**: agy-ptc 0.2.0 | Node v24.21.0 | PowerShell 7.6.11 | git version 2.56.1.windows.1
- **Samples**: 10 measured (+2 warmups)
- **Reproduce**: `node scripts/benchmark.mjs --exe plugin/bin/agy-ptc.exe --samples 10`

- **Native**: `pwsh -Command`, one call per command.
- **Control**: a single `pwsh` call doing the same work as PTC, using the fastest form we found (S2 starts the `git` processes in parallel through .NET, S3 filters with `ReadAllLines` and `-match`). S1 and S4 are already single commands.
- **Model Bytes**: what reaches the model. Times are P50 / P95 in ms.

| Scenario | Calls (Native / Control / PTC) | Native (ms) | Control (ms) | PTC (ms) | vs Native | vs Control | Model Bytes (Native / Control / PTC) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| S1 单条命令直启 (`git status --short`) | 1 / - / 1 | 416.42 / 449.77 | - | 148.6 / 164.27 | 2.80x | - | 0 / - / 11 |
| S2 多命令批处理（5 条独立检查） | 5 / 1 / 1 | 2135.25 / 2207.96 | 431.23 / 465.03 | 227.37 / 232.84 | 9.39x | 1.90x | 557 / 602 / 597 |
| S3 大输出过滤聚合（400 KB 日志提取摘要与 ERROR） | 1 / 1 / 1 | 419.94 / 426.44 | 311.3 / 326.37 | 79.22 / 87.1 | 5.30x | 3.93x | 10,240 [^cap] / 555 / 549 |
| S4 大输出预算保护与落盘（100 KB 文本） | 1 / - / 1 | 413.59 / 416.88 | - | 147.73 / 153.85 | 2.80x | - | 10,240 [^cap] / - / 8,798 |

[^cap]: Antigravity truncates native command output to about 10,240 bytes before the model sees it (measured from session transcripts in 2026-12; the host may change this). Raw output: S3 409,691 bytes, S4 102,411 bytes.
