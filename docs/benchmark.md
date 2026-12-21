# agy-ptc Benchmark Report (Native `pwsh` vs PTC MCP)

- **Date**: 2026-12-21T14:11:53.749Z
- **OS / CPU**: win32 10.0.26300 x64 (AMD Ryzen 9 3950X 16-Core Processor, 32 cores)
- **Versions**: agy-ptc 0.1.0 | Node v24.21.0 | PowerShell 7.6.11 | git version 2.56.1.windows.1
- **Samples**: 10 measured (+2 warmups)
- **Reproduce**: `node scripts/benchmark.mjs --exe plugin/bin/agy-ptc.exe --samples 10`

| Scenario | Native Calls | PTC Calls | Native P50/P95 (ms) | PTC P50/P95 (ms) | P50 Speedup | Native Bytes | PTC Bytes | Context Reduction |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| S1 单条命令直启 (`git status --short`) | 1 | 1 | 389.48 / 408.32 | 135.81 / 141.25 | 2.87x | 0 | 11 | 0.0% |
| S2 多命令批处理（5 条独立检查） | 5 | 1 | 1993.07 / 2153.79 | 199.03 / 210.87 | 10.01x | 557 | 597 | -7.2% |
| S3 大输出过滤聚合（400 KB 日志提取摘要与 ERROR） | 1 | 1 | 380.71 / 393.69 | 70.23 / 72.61 | 5.42x | 409,691 | 549 | 99.9% |
| S4 大输出预算保护与落盘（100 KB 文本） | 1 | 1 | 384.5 / 407.07 | 131.11 / 136.8 | 2.93x | 102,411 | 8,798 | 91.4% |
