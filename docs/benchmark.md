# agy-ptc Benchmark Report (Native `pwsh` vs PTC MCP)

- **Date**: 2026-12-24T14:37:22.412Z
- **OS / CPU**: win32 10.0.26300 x64 (AMD Ryzen 9 3950X 16-Core Processor, 32 cores)
- **Versions**: agy-ptc 0.2.0 | Node v24.21.0 | PowerShell 7.6.11 | git version 2.56.1.windows.1
- **Samples**: 10 measured (+2 warmups)
- **Reproduce**: `node scripts/benchmark.mjs --exe plugin/bin/agy-ptc.exe --samples 10`

- **Native**: `pwsh -Command`, one call per command.
- **Control**: a single `pwsh` call doing the same work as PTC, using the fastest form we found (S2 `ForEach-Object -Parallel`, S3 .NET filtering). S1 and S4 are already single commands.
- **Model Bytes**: what reaches the model. Times are P50 / P95 in ms.

| Scenario | Calls (Native / Control / PTC) | Native (ms) | Control (ms) | PTC (ms) | vs Native | vs Control | Model Bytes (Native / Control / PTC) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| S1 单条命令直启 (`git status --short`) | 1 / - / 1 | 429.05 / 442.29 | - | 148.38 / 163.86 | 2.89x | - | 0 / - / 11 |
| S2 多命令批处理（5 条独立检查） | 5 / 1 / 1 | 2210.03 / 2333.91 | 630.87 / 644.59 | 241.3 / 254.62 | 9.16x | 2.61x | 557 / 602 / 597 |
| S3 大输出过滤聚合（400 KB 日志提取摘要与 ERROR） | 1 / 1 / 1 | 423.44 / 437.39 | 341.43 / 350 | 79.96 / 84.07 | 5.30x | 4.27x | 10,240 [^cap] / 555 / 549 |
| S4 大输出预算保护与落盘（100 KB 文本） | 1 / - / 1 | 417.38 / 428.32 | - | 154.13 / 173.84 | 2.71x | - | 10,240 [^cap] / - / 8,798 |

[^cap]: Antigravity truncates native command output to about 10,240 bytes before the model sees it (measured from session transcripts in 2026-12; the host may change this). Raw output: S3 409,691 bytes, S4 102,411 bytes.
