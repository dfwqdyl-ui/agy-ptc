#!/usr/bin/env node
// 可复现的「原生模式（pwsh -Command）vs 对照组（单次 pwsh 做同样的事）vs PTC 模式（agy-ptc MCP run / run_code）」对照基准。
// 纯 Node.js ESM，零外部依赖。
//
// 用法示例：
//   node scripts/benchmark.mjs
//   node scripts/benchmark.mjs --exe target/debug/agy-ptc.exe --samples 5
//   node scripts/benchmark.mjs --samples 10 --json bench.json --md bench.md

import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import readline from 'node:readline';
import { fileURLToPath } from 'node:url';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, '..');
const WARMUP_RUNS = 2;
const DEFAULT_SAMPLES = 10;
const BUDGET_BYTES = 8800;
// 宿主把原生 run_command 的输出截到约 10,240 字节再交给模型（2026-12 在 Antigravity 会话记录里实测，宿主可能会改）
const HOST_NATIVE_CAP_BYTES = 10240;

function parseArgs(argv) {
  const opts = {
    exe: null,
    runtime: path.join(REPO_ROOT, 'plugin', 'bin', 'agy-ptc-runtime.cjs'),
    samples: DEFAULT_SAMPLES,
    json: null,
    md: null,
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) throw new Error(`Missing value for ${arg}`);
      return argv[++i];
    };
    if (arg === '--exe') opts.exe = path.resolve(next());
    else if (arg === '--runtime') opts.runtime = path.resolve(next());
    else if (arg === '--samples') {
      const n = Number(next());
      if (!Number.isInteger(n) || n <= 0) throw new Error('--samples must be a positive integer');
      opts.samples = n;
    } else if (arg === '--json') opts.json = path.resolve(next());
    else if (arg === '--md') opts.md = path.resolve(next());
    else if (arg === '--help' || arg === '-h') {
      console.log(
        [
          'Usage: node scripts/benchmark.mjs [options]',
          '  --exe <path>      Path to agy-ptc.exe (auto-detected if omitted)',
          '  --runtime <path>  Path to agy-ptc-runtime.cjs (default: plugin/bin/agy-ptc-runtime.cjs)',
          `  --samples <N>     Measured samples per scenario after ${WARMUP_RUNS} warmups (default: ${DEFAULT_SAMPLES})`,
          '  --json <path>     Write full benchmark result JSON',
          '  --md <path>       Write Markdown report',
        ].join('\n'),
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown argument: ${arg}`);
    }
  }
  if (!opts.exe) {
    const candidates = [
      path.join(REPO_ROOT, 'plugin', 'bin', 'agy-ptc.exe'),
      path.join(REPO_ROOT, 'target', 'release', 'agy-ptc.exe'),
      path.join(REPO_ROOT, 'target', 'debug', 'agy-ptc.exe'),
    ];
    opts.exe = candidates.find((p) => fs.existsSync(p)) ?? null;
    if (!opts.exe) {
      throw new Error(`Could not find agy-ptc.exe in:\n  ${candidates.join('\n  ')}\nPass --exe <path>.`);
    }
  }
  if (!fs.existsSync(opts.exe)) throw new Error(`exe not found: ${opts.exe}`);
  if (!fs.existsSync(opts.runtime)) throw new Error(`runtime not found: ${opts.runtime}`);
  return opts;
}

function getToolVersion(exe, args = ['--version']) {
  const res = spawnSync(exe, args, { encoding: 'utf8', windowsHide: true });
  return res.status === 0 ? (res.stdout || res.stderr).trim() : 'unknown';
}

function createFixtureWorkspace() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'agy-ptc-bench-'));
  const srcDir = path.join(root, 'src');
  const logsDir = path.join(root, 'logs');
  const fixturesDir = path.join(root, 'fixtures');
  fs.mkdirSync(srcDir, { recursive: true });
  fs.mkdirSync(logsDir, { recursive: true });
  fs.mkdirSync(fixturesDir, { recursive: true });

  // 50 个确定性源码文件（每 5 个文件含 1 个 TODO）
  for (let i = 1; i <= 50; i++) {
    const num = String(i).padStart(2, '0');
    const todo = i % 5 === 0 ? `// TODO: optimize batch step ${num}\n` : '';
    fs.writeFileSync(
      path.join(srcDir, `module_${num}.js`),
      `${todo}export function fn${num}(x) {\n  return x + ${i};\n}\n`,
      'utf8',
    );
  }

  // 约 400 KB 日志文件（固定种子风格确定性内容，仅约 1% ERROR）
  const logLines = [];
  let logBytes = 0;
  let seq = 0;
  while (logBytes < 400 * 1024) {
    seq++;
    const level = seq % 100 === 0 ? 'ERROR' : seq % 20 === 0 ? 'WARN' : 'INFO';
    const msg =
      level === 'ERROR'
        ? `worker=${seq % 4} code=E_TIMEOUT path=/api/v1/items/${seq} failed after 1500ms`
        : level === 'WARN'
          ? `worker=${seq % 4} retry=1 path=/api/v1/items/${seq} slow response 420ms`
          : `worker=${seq % 4} status=200 path=/api/v1/items/${seq} handled cleanly in 12ms`;
    const line = `2026-01-01T00:${String(Math.floor(seq / 60) % 60).padStart(2, '0')}:${String(seq % 60).padStart(2, '0')}Z [${level}] seq=${seq} ${msg}\n`;
    logLines.push(line);
    logBytes += Buffer.byteLength(line, 'utf8');
  }
  const appLogPath = path.join(logsDir, 'app.log');
  fs.writeFileSync(appLogPath, logLines.join(''), 'utf8');

  // 约 100 KB 文本文件用于预算截断与落盘测试
  const largeLines = [];
  let largeBytes = 0;
  let row = 0;
  while (largeBytes < 100 * 1024) {
    row++;
    const line = `row=${String(row).padStart(4, '0')} metric=latency_ms value=${(row * 17) % 1000} host=node-${row % 8} tag=steady-load-payload\n`;
    largeLines.push(line);
    largeBytes += Buffer.byteLength(line, 'utf8');
  }
  const largeFilePath = path.join(fixturesDir, 'large.txt');
  fs.writeFileSync(largeFilePath, largeLines.join(''), 'utf8');

  fs.writeFileSync(path.join(root, '.gitignore'), 'logs/\nfixtures/\n', 'utf8');

  const git = (args) => {
    const res = spawnSync('git', args, { cwd: root, encoding: 'utf8', windowsHide: true });
    if (res.status !== 0) throw new Error(`git ${args.join(' ')} failed: ${res.stderr}`);
  };
  git(['init', '-b', 'main']);
  git(['config', 'user.name', 'Benchmark User']);
  git(['config', 'user.email', 'bench@example.invalid']);
  git(['config', 'core.autocrlf', 'false']);
  git(['add', '.gitignore', 'src']);
  git(['commit', '-q', '-m', 'chore: init benchmark fixture']);

  return { root, appLogPath, largeFilePath, logBytes, largeBytes };
}

class McpClient {
  constructor(exe, runtimePath, tempDir) {
    this.nextId = 1;
    this.waiters = new Map();
    this.closed = false;
    this.child = spawn(exe, ['mcp'], {
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
      env: {
        ...process.env,
        AGY_PTC_RUNTIME: runtimePath,
        AGY_PTC_TEST_TEMP_DIR: tempDir,
      },
    });
    this.stderrChunks = [];
    this.child.stderr.on('data', (chunk) => this.stderrChunks.push(chunk));
    this.rl = readline.createInterface({ input: this.child.stdout, crlfDelay: Infinity });
    this.rl.on('line', (line) => {
      if (!line.trim()) return;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch (err) {
        this.failAll(new Error(`Invalid JSON-RPC line from server: ${line} (${err.message})`));
        return;
      }
      if (msg.id !== undefined && this.waiters.has(msg.id)) {
        const { resolve, reject } = this.waiters.get(msg.id);
        this.waiters.delete(msg.id);
        if (msg.error) reject(new Error(`MCP error: ${JSON.stringify(msg.error)}`));
        else resolve(msg);
      }
    });
    this.child.on('exit', (code, signal) => {
      this.closed = true;
      if (this.waiters.size > 0) {
        const stderr = Buffer.concat(this.stderrChunks).toString('utf8');
        this.failAll(new Error(`MCP server exited unexpectedly (code=${code}, signal=${signal}): ${stderr}`));
      }
    });
  }

  failAll(err) {
    for (const { reject } of this.waiters.values()) reject(err);
    this.waiters.clear();
  }

  send(obj) {
    this.child.stdin.write(JSON.stringify(obj) + '\n');
  }

  request(method, params) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.waiters.set(id, { resolve, reject });
      this.send({ jsonrpc: '2.0', id, method, params });
    });
  }

  async initialize() {
    await this.request('initialize', {
      protocolVersion: '2025-11-25',
      capabilities: {},
      clientInfo: { name: 'agy-ptc-benchmark', version: '1.0.0' },
    });
    this.send({ jsonrpc: '2.0', method: 'notifications/initialized' });
  }

  async callTool(name, args) {
    const res = await this.request('tools/call', { name, arguments: args });
    const content = res.result?.content ?? [];
    const text = content
      .filter((c) => c.type === 'text')
      .map((c) => c.text)
      .join('\n');
    return {
      text,
      bytes: Buffer.byteLength(text, 'utf8'),
      isError: Boolean(res.result?.isError),
    };
  }

  async close() {
    if (this.closed) return;
    this.rl.close();
    this.child.stdin.end();
    await new Promise((resolve) => {
      const timer = setTimeout(() => {
        if (!this.closed) this.child.kill();
        resolve();
      }, 3000);
      this.child.once('exit', () => {
        clearTimeout(timer);
        resolve();
      });
    });
  }
}

function runPwsh(command, cwd) {
  return new Promise((resolve, reject) => {
    const start = performance.now();
    const child = spawn('pwsh', ['-NoProfile', '-NonInteractive', '-Command', command], {
      cwd,
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true,
    });
    const out = [];
    const err = [];
    child.stdout.on('data', (c) => out.push(c));
    child.stderr.on('data', (c) => err.push(c));
    child.on('error', reject);
    child.on('close', (code) => {
      const ms = performance.now() - start;
      const stdout = Buffer.concat(out);
      const stderr = Buffer.concat(err);
      resolve({
        code,
        ms,
        stdout,
        stderr,
        bytes: stdout.length + stderr.length,
      });
    });
  });
}

function percentile(values, p) {
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[idx];
}

function median(values) {
  return percentile(values, 50);
}

async function measure(fn, samples) {
  for (let i = 0; i < WARMUP_RUNS; i++) {
    await fn();
  }
  const times = [];
  const bytesList = [];
  let calls = 0;
  for (let i = 0; i < samples; i++) {
    const start = performance.now();
    const res = await fn();
    const elapsed = performance.now() - start;
    times.push(elapsed);
    bytesList.push(res.bytes);
    calls = res.calls;
  }
  return {
    calls,
    p50Ms: Number(percentile(times, 50).toFixed(2)),
    p95Ms: Number(percentile(times, 95).toFixed(2)),
    bytes: Math.round(median(bytesList)),
    rawMs: times.map((t) => Number(t.toFixed(2))),
  };
}

function buildMarkdown(report) {
  const num = (n) => n.toLocaleString('en-US');
  const speedup = (base, ptc) => `${(base.p50Ms / ptc.p50Ms).toFixed(2)}x`;
  const rows = report.scenarios.map(({ id, name, native, control, ptc }) => {
    const seen = num(native.modelBytes) + (native.bytes > native.modelBytes ? ' [^cap]' : '');
    return `| ${id} ${name} | ${native.calls} / ${control?.calls ?? '-'} / ${ptc.calls} | ${native.p50Ms} / ${native.p95Ms} | ${control ? `${control.p50Ms} / ${control.p95Ms}` : '-'} | ${ptc.p50Ms} / ${ptc.p95Ms} | ${speedup(native, ptc)} | ${control ? speedup(control, ptc) : '-'} | ${seen} / ${control ? num(control.modelBytes) : '-'} / ${num(ptc.modelBytes)} |`;
  });
  const capped = report.scenarios.filter((s) => s.native.bytes > s.native.modelBytes);

  return [
    '# agy-ptc Benchmark Report (Native `pwsh` vs PTC MCP)',
    '',
    `- **Date**: ${report.meta.timestamp}`,
    `- **OS / CPU**: ${report.meta.platform} ${report.meta.arch} (${report.meta.cpuModel}, ${report.meta.cpuCount} cores)`,
    `- **Versions**: ${report.meta.agyPtcVersion} | Node ${report.meta.nodeVersion} | ${report.meta.pwshVersion} | ${report.meta.gitVersion}`,
    `- **Samples**: ${report.meta.samples} measured (+${report.meta.warmups} warmups)`,
    `- **Reproduce**: \`${report.meta.command}\``,
    '',
    '- **Native**: `pwsh -Command`, one call per command.',
    '- **Control**: a single `pwsh` call doing the same work as PTC, using the fastest form we found (S2 `ForEach-Object -Parallel`, S3 .NET filtering). S1 and S4 are already single commands.',
    '- **Model Bytes**: what reaches the model. Times are P50 / P95 in ms.',
    '',
    '| Scenario | Calls (Native / Control / PTC) | Native (ms) | Control (ms) | PTC (ms) | vs Native | vs Control | Model Bytes (Native / Control / PTC) |',
    '| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |',
    ...rows,
    '',
    `[^cap]: Antigravity truncates native command output to about ${num(HOST_NATIVE_CAP_BYTES)} bytes before the model sees it (measured from session transcripts in 2026-12; the host may change this). Raw output: ${capped.map((s) => `${s.id} ${num(s.native.bytes)} bytes`).join(', ')}.`,
    '',
  ].join('\n');
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const fixture = createFixtureWorkspace();
  const mcpTempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'agy-ptc-bench-mcp-'));
  const client = new McpClient(opts.exe, opts.runtime, mcpTempDir);

  try {
    await client.initialize();
    const cwd = fixture.root;
    // 对照组：单次 pwsh 完成与 PTC 相同的工作；输出不符合预期就报错，避免拿跑错的脚本比较
    const control = (id, script, check) => async () => {
      const r = await runPwsh(script, cwd);
      const text = r.stdout.toString('utf8');
      if (r.code !== 0 || !check(text)) throw new Error(`${id} control failed: ${text}${r.stderr.toString('utf8')}`);
      return { calls: 1, bytes: r.bytes };
    };
    const count = (text, needle) => text.split(needle).length - 1;

    const scenariosDef = [
      {
        id: 'S1',
        name: '单条命令直启 (`git status --short`)',
        native: async () => {
          const r = await runPwsh('git status --short', cwd);
          if (r.code !== 0) throw new Error(`S1 native failed: ${r.stderr.toString('utf8')}`);
          return { calls: 1, bytes: r.bytes };
        },
        ptc: async () => {
          const r = await client.callTool('run', { argv: ['git', 'status', '--short'], cwd });
          if (r.isError) throw new Error(`S1 ptc failed: ${r.text}`);
          return { calls: 1, bytes: r.bytes };
        },
      },
      {
        id: 'S2',
        name: '多命令批处理（5 条独立检查）',
        native: async () => {
          const cmds = [
            'git status --short',
            'git log --oneline -5',
            'git branch --show-current',
            '(Get-ChildItem -Path src -File).Count',
            'git grep -n TODO src',
          ];
          let bytes = 0;
          for (const cmd of cmds) {
            const r = await runPwsh(cmd, cwd);
            if (r.code !== 0) throw new Error(`S2 native failed (${cmd}): ${r.stderr.toString('utf8')}`);
            bytes += r.bytes;
          }
          return { calls: cmds.length, bytes };
        },
        control: control(
          'S2',
          [
            '$cmds = [ordered]@{',
            "  status = 'git status --short'",
            "  log = 'git log --oneline -5'",
            "  branch = 'git branch --show-current'",
            "  todo = 'git grep -n TODO src'",
            '}',
            '$dir = $PWD.Path',
            '$r = @{}',
            '$cmds.GetEnumerator() | ForEach-Object -ThrottleLimit 8 -Parallel {',
            '  Set-Location $using:dir',
            '  [pscustomobject]@{ Key = $_.Key; Text = (& ([scriptblock]::Create($_.Value))) -join "`n" }',
            '} | ForEach-Object { $r[$_.Key] = $_.Text }',
            '$count = (Get-ChildItem -Path src -File).Count',
            '"status: $(if ($r.status) { $r.status } else { \'clean\' })"',
            '"branch: $($r.branch)"',
            '"files: $count"',
            '"log: $($r.log)"',
            '"todos:`n$($r.todo)"',
          ].join('\n'),
          (t) =>
            ['status: clean', 'branch: main', 'files: 50', 'init benchmark fixture'].every((x) => t.includes(x)) &&
            count(t, 'TODO') === 10,
        ),
        ptc: async () => {
          const code = [
            "const fs = require('node:fs');",
            'const [status, log, branch, todo] = await Promise.all([',
            "  run('git', ['status', '--short']),",
            "  run('git', ['log', '--oneline', '-5']),",
            "  run('git', ['branch', '--show-current']),",
            "  run('git', ['grep', '-n', 'TODO', 'src']),",
            ']);',
            "const count = fs.readdirSync('src').length;",
            'console.log([',
            "  'status: ' + (status.stdout.trim() || 'clean'),",
            "  'branch: ' + branch.stdout.trim(),",
            "  'files: ' + count,",
            "  'log: ' + log.stdout.trim(),",
            "  'todos:\\n' + todo.stdout.trim(),",
            "].join('\\n'));",
          ].join('\n');
          const r = await client.callTool('run_code', { code, cwd });
          if (r.isError) throw new Error(`S2 ptc failed: ${r.text}`);
          return { calls: 1, bytes: r.bytes };
        },
      },
      {
        id: 'S3',
        name: `大输出过滤聚合（${Math.round(fixture.logBytes / 1024)} KB 日志提取摘要与 ERROR）`,
        native: async () => {
          const cmd = `node -e "process.stdout.write(require('node:fs').readFileSync('logs/app.log'))"`;
          const r = await runPwsh(cmd, cwd);
          if (r.code !== 0) throw new Error(`S3 native failed: ${r.stderr.toString('utf8')}`);
          return { calls: 1, bytes: r.bytes };
        },
        control: control(
          'S3',
          [
            '$lines = [IO.File]::ReadAllLines("$PWD/logs/app.log")',
            "$errors = $lines.Where({ $_.Contains('[ERROR]') })",
            "$warns = $lines.Where({ $_.Contains('[WARN]') })",
            '"total=$($lines.Count) warn=$($warns.Count) error=$($errors.Count)"',
            '$errors[0..4]',
          ].join('\n'),
          (t) => /^total=\d+ warn=\d+ error=\d+/.test(t) && count(t, '[ERROR]') === 5,
        ),
        ptc: async () => {
          const code = [
            "const fs = require('node:fs');",
            "const text = fs.readFileSync('logs/app.log', 'utf8');",
            "const lines = text.split(/\\r?\\n/).filter(Boolean);",
            "const errors = lines.filter((l) => l.includes('[ERROR]'));",
            "const warns = lines.filter((l) => l.includes('[WARN]'));",
            'console.log(`total=${lines.length} warn=${warns.length} error=${errors.length}`);',
            'console.log(errors.slice(0, 5).join("\\n"));',
          ].join('\n');
          const r = await client.callTool('run_code', { code, cwd });
          if (r.isError) throw new Error(`S3 ptc failed: ${r.text}`);
          return { calls: 1, bytes: r.bytes };
        },
      },
      {
        id: 'S4',
        name: `大输出预算保护与落盘（${Math.round(fixture.largeBytes / 1024)} KB 文本）`,
        native: async () => {
          const cmd = `node -e "process.stdout.write(require('node:fs').readFileSync('fixtures/large.txt'))"`;
          const r = await runPwsh(cmd, cwd);
          if (r.code !== 0) throw new Error(`S4 native failed: ${r.stderr.toString('utf8')}`);
          return { calls: 1, bytes: r.bytes };
        },
        ptc: async () => {
          const r = await client.callTool('run', {
            argv: ['node', '-e', `process.stdout.write(require('node:fs').readFileSync('fixtures/large.txt'))`],
            cwd,
            max_output_bytes: BUDGET_BYTES,
          });
          if (r.isError) throw new Error(`S4 ptc failed: ${r.text}`);
          if (r.bytes > BUDGET_BYTES) {
            throw new Error(`S4 ptc exceeded budget: ${r.bytes} > ${BUDGET_BYTES}`);
          }
          return { calls: 1, bytes: r.bytes };
        },
      },
    ];

    const scenarios = [];
    for (const s of scenariosDef) {
      const native = await measure(s.native, opts.samples);
      const ctl = s.control ? await measure(s.control, opts.samples) : null;
      const ptc = await measure(s.ptc, opts.samples);
      // PTC 返回体默认不超过 8,800 字节，低于宿主上限，不会再被截断
      for (const m of [native, ctl]) if (m) m.modelBytes = Math.min(m.bytes, HOST_NATIVE_CAP_BYTES);
      ptc.modelBytes = ptc.bytes;
      scenarios.push({ id: s.id, name: s.name, native, control: ctl, ptc });
    }

    const cpus = os.cpus();
    const report = {
      meta: {
        timestamp: new Date().toISOString(),
        platform: `${os.platform()} ${os.release()}`,
        arch: os.arch(),
        cpuModel: cpus[0]?.model?.trim() ?? 'unknown',
        cpuCount: cpus.length,
        agyPtcVersion: getToolVersion(opts.exe, ['--version']),
        nodeVersion: process.version,
        pwshVersion: getToolVersion('pwsh', ['--version']),
        gitVersion: getToolVersion('git', ['--version']),
        exe: opts.exe,
        runtime: opts.runtime,
        samples: opts.samples,
        warmups: WARMUP_RUNS,
        command: `node scripts/benchmark.mjs --exe ${path.relative(REPO_ROOT, opts.exe).replace(/\\/g, '/')} --samples ${opts.samples}`,
      },
      scenarios,
    };

    const md = buildMarkdown(report);
    if (opts.json) {
      fs.mkdirSync(path.dirname(opts.json), { recursive: true });
      fs.writeFileSync(opts.json, JSON.stringify(report, null, 2) + '\n', 'utf8');
    }
    if (opts.md) {
      fs.mkdirSync(path.dirname(opts.md), { recursive: true });
      fs.writeFileSync(opts.md, md, 'utf8');
    }
    console.log(md);
  } finally {
    await client.close();
    fs.rmSync(fixture.root, { recursive: true, force: true });
    fs.rmSync(mcpTempDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
