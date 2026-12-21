// 进程相关：最小环境、lowil 构建与 Low IL 启动、驱动自己的 git、MCP stdio 客户端、进程快照。
// 结束进程只按本模块自己启动的 PID 树（taskkill /T /PID），不按映像名。
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { createHash } from 'node:crypto';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SYS32 = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32');

export const sha256 = (buf) => createHash('sha256').update(buf).digest('hex');
export const sha256File = (p) => sha256(fs.readFileSync(p));

export function whichExe(name) {
  for (const d of (process.env.Path || process.env.PATH || '').split(';').filter(Boolean)) {
    const p = path.join(d, name.endsWith('.exe') ? name : name + '.exe');
    try { if (fs.statSync(p).isFile()) return p; } catch {}
  }
  throw new Error(`PATH 上找不到 ${name}`);
}

// 驱动自己调用 git 时用的环境：去掉所有 GIT_* 和代理变量，避免 GIT_DIR/GIT_WORK_TREE 把命令引到别处
export function cleanGitEnv() {
  const env = {};
  for (const [k, v] of Object.entries(process.env)) if (!/^(GIT_|NODE_OPTIONS$|https?_proxy$|all_proxy$|no_proxy$)/i.test(k)) env[k] = v;
  env.GIT_TERMINAL_PROMPT = '0';
  env.GCM_INTERACTIVE = 'never';
  return env;
}

// ---------- 被回放命令的最小环境（A、B 两侧同一份） ----------
const KEEP = ['SystemRoot', 'SystemDrive', 'windir', 'ComSpec', 'PATHEXT', 'Path', 'PROCESSOR_ARCHITECTURE', 'PROCESSOR_IDENTIFIER',
  'PROCESSOR_LEVEL', 'PROCESSOR_REVISION', 'NUMBER_OF_PROCESSORS', 'OS', 'USERNAME', 'USERDOMAIN', 'COMPUTERNAME', 'USERPROFILE', 'HOMEDRIVE',
  'HOMEPATH', 'APPDATA', 'LOCALAPPDATA', 'ProgramData', 'ALLUSERSPROFILE', 'PUBLIC', 'ProgramFiles', 'ProgramFiles(x86)', 'ProgramW6432',
  'CommonProgramFiles', 'CommonProgramFiles(x86)', 'CommonProgramW6432'];
export const ISOLATION = {
  // agy-ptc 运行时给子命令加的默认值，基准也加上，保证对等
  NO_COLOR: '1', PAGER: 'cat', GIT_PAGER: 'cat', GIT_TERMINAL_PROMPT: '0', GIT_OPTIONAL_LOCKS: '0', GCM_INTERACTIVE: 'never',
  // git：禁用凭据助手和所有传输协议
  GIT_CONFIG_COUNT: '2', GIT_CONFIG_KEY_0: 'credential.helper', GIT_CONFIG_VALUE_0: '', GIT_CONFIG_KEY_1: 'protocol.allow', GIT_CONFIG_VALUE_1: 'never',
  // 网络：代理指向黑洞端口
  HTTP_PROXY: 'http://127.0.0.1:9', HTTPS_PROXY: 'http://127.0.0.1:9', ALL_PROXY: 'http://127.0.0.1:9', NO_PROXY: '',
};
export function minimalEnv(passthrough, lowTemp, extra = {}) {
  const env = {};
  for (const k of [...KEEP, ...passthrough]) if (process.env[k] !== undefined) env[k] = process.env[k];
  env.TEMP = lowTemp; env.TMP = lowTemp;
  return Object.assign(env, ISOLATION, extra);
}

// ---------- lowil.exe：从 lowil/lowil.cs 编译到工作根，不写进仓库 ----------
export function buildLowil(workRoot) {
  const src = path.join(HERE, '..', 'lowil', 'lowil.cs');
  const out = path.join(workRoot, 'bin', `lowil-${sha256File(src).slice(0, 12)}.exe`);
  if (fs.existsSync(out)) return out;
  fs.mkdirSync(path.dirname(out), { recursive: true });
  const csc = path.join(process.env.SystemRoot || 'C:\\Windows', 'Microsoft.NET', 'Framework64', 'v4.0.30319', 'csc.exe');
  const r = spawnSync(csc, ['/nologo', '/optimize', `/out:${out}`, src], { encoding: 'utf8', windowsHide: true });
  if (r.status !== 0) throw new Error(`编译 lowil 失败：${r.stdout}${r.stderr}`);
  return out;
}

export function killTree(pid) {
  spawnSync(path.join(SYS32, 'taskkill.exe'), ['/T', '/F', '/PID', String(pid)], { stdio: 'ignore', windowsHide: true });
}

// 在 Low IL 下运行一条命令行并采集
export function runLow(lowil, argv, { cwd, env, timeoutMs = 60000 } = {}) {
  return new Promise((resolve) => {
    const t0 = process.hrtime.bigint();
    let child;
    try {
      child = spawn(lowil, argv, { cwd, env, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
    } catch (e) {
      resolve({ error: String(e), ms: 0 }); return;
    }
    const out = [], err = [];
    child.stdout.on('data', (d) => out.push(d));
    child.stderr.on('data', (d) => err.push(d));
    let timedOut = false;
    const timer = setTimeout(() => { timedOut = true; killTree(child.pid); }, timeoutMs);
    child.on('error', (e) => { clearTimeout(timer); resolve({ error: String(e), ms: 0 }); });
    child.on('close', (code) => {
      clearTimeout(timer);
      resolve({ code: timedOut ? null : code, stdout: Buffer.concat(out), stderr: Buffer.concat(err), timedOut, ms: Number(process.hrtime.bigint() - t0) / 1e6 });
    });
  });
}

// 驱动在副本里做的 git 操作（reset/clean/status）也经 lowil 降到 Low IL，并关掉 hooks 和 fsmonitor：
// 回放过的命令可能在 Low 可写的副本里留下 hook、filter 或 core.fsmonitor，这样它们即使被触发也写不出副本。
export class LowGit {
  constructor(lowil, git, env, emptyHooksDir) { Object.assign(this, { lowil, git, env, emptyHooksDir }); }
  run(dir, args, { buffer = false } = {}) {
    const r = spawnSync(this.lowil, [this.git, '-c', `core.hooksPath=${this.emptyHooksDir}`, '-c', 'core.fsmonitor=false', '-c', 'core.quotepath=off', '-C', dir, ...args],
      { env: this.env, encoding: buffer ? 'buffer' : 'utf8', maxBuffer: 256 << 20, windowsHide: true, timeout: 300000 });
    if (r.error) throw r.error;
    return r;
  }
  ok(dir, args) {
    const r = this.run(dir, args);
    if (r.status !== 0) throw new Error(`git ${args.join(' ')} 失败（${dir}）：${r.stderr}`);
    return r.stdout;
  }
}

// ---------- MCP stdio 客户端（宿主握手：server/discover，之后每个请求带 _meta） ----------
const PV = '2026-07-28';
const meta = () => ({ 'io.modelcontextprotocol/protocolVersion': PV, 'io.modelcontextprotocol/clientCapabilities': {} });

export class McpClient {
  constructor({ lowil, exe, env, cwd }) {
    Object.assign(this, { lowil, exe, env, cwd });
    this.nextId = 1; this.pending = new Map(); this.buf = ''; this.stderr = '';
  }
  async start() {
    // lowil.exe -> agy-ptc.exe mcp，两者之间只隔一层
    this.proc = spawn(this.lowil, [this.exe, 'mcp'], { env: this.env, cwd: this.cwd, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
    this.proc.stdout.setEncoding('utf8');
    this.proc.stdout.on('data', (d) => {
      this.buf += d; let i;
      while ((i = this.buf.indexOf('\n')) >= 0) {
        const line = this.buf.slice(0, i); this.buf = this.buf.slice(i + 1);
        if (!line.trim()) continue;
        let msg; try { msg = JSON.parse(line); } catch { this.badLines = (this.badLines || 0) + 1; continue; }
        const p = this.pending.get(msg.id); if (p) { this.pending.delete(msg.id); p(msg); }
      }
    });
    this.proc.stderr.on('data', (d) => { this.stderr = (this.stderr + d).slice(-8192); });
    this.proc.stdin.on('error', () => {});
    const m = meta(); m['io.modelcontextprotocol/clientInfo'] = { name: 'replay', version: '0' };
    const r = await this.request('server/discover', { _meta: m }, 15000);
    if (!r || !r.result) throw new Error('discover failed: ' + JSON.stringify(r) + ' stderr=' + this.stderr);
    await this.request('tools/list', { _meta: meta() }, 15000);
    return this;
  }
  request(method, params, timeoutMs) {
    const id = this.nextId++;
    return new Promise((resolve) => {
      const timer = setTimeout(() => { this.pending.delete(id); resolve(null); }, timeoutMs);
      this.pending.set(id, (m) => { clearTimeout(timer); resolve(m); });
      this.proc.stdin.write(JSON.stringify({ jsonrpc: '2.0', id, method, params }) + '\n');
    });
  }
  // 返回 { text, isError, ms }；客户端看门狗超时返回 null
  async call(tool, args, watchdogMs = 75000) {
    const t0 = process.hrtime.bigint();
    const m = await this.request('tools/call', { name: tool, arguments: args, _meta: meta() }, watchdogMs);
    const ms = Number(process.hrtime.bigint() - t0) / 1e6;
    if (!m) return null;
    if (m.error) return { text: '', isError: true, rpcError: m.error, ms };
    return { text: m.result?.content?.[0]?.text ?? '', isError: !!m.result?.isError, ms };
  }
  async close() {
    try { this.proc.stdin.end(); } catch {}
    await new Promise((r) => setTimeout(r, 1000));
    this.kill();
  }
  kill() { if (this.proc && this.proc.exitCode === null) killTree(this.proc.pid); }
}

// ---------- 进程快照（常驻 pwsh，只读查询；不回放任何历史命令） ----------
export class ProcSnap {
  constructor(pwsh) { this.pwsh = pwsh; }
  start() {
    const script = `$ErrorActionPreference='SilentlyContinue'
while ($true) { $l = [Console]::In.ReadLine(); if ($null -eq $l) { break }
  if ($l -eq 'L') { Get-NetTCPConnection -State Listen | ForEach-Object { 'L|{0}|{1}|{2}' -f $_.LocalPort, $_.OwningProcess, $_.LocalAddress } }
  else { Get-CimInstance Win32_Process | ForEach-Object { '{0}|{1}|{2}|{3}' -f $_.ProcessId, $_.ParentProcessId, $_.Name, $_.CreationDate.ToUniversalTime().ToString('o') } }
  '##END' }`;
    const enc = Buffer.from(script, 'utf16le').toString('base64');
    this.p = spawn(this.pwsh, ['-NoLogo', '-NoProfile', '-NonInteractive', '-EncodedCommand', enc], { stdio: ['pipe', 'pipe', 'ignore'], windowsHide: true });
    this.p.stdout.setEncoding('utf8'); this.buf = ''; this.q = [];
    this.p.stdout.on('data', (d) => {
      this.buf += d; let i;
      while ((i = this.buf.indexOf('##END')) >= 0) {
        const chunk = this.buf.slice(0, i); this.buf = this.buf.slice(i + 5);
        const lines = chunk.split(/\r?\n/).map((l) => l.trim()).filter((l) => l.includes('|'));
        const rows = lines[0] && lines[0].startsWith('L|')
          ? lines.map((l) => { const [, port, pid, addr] = l.split('|'); return { port: +port, pid: +pid, addr }; })
          : lines.map((l) => { const [pid, ppid, name, ct] = l.split('|'); return { pid: +pid, ppid: +ppid, name, created: Date.parse(ct) }; });
        const r = this.q.shift(); if (r) r(rows);
      }
    });
    return this;
  }
  snapshot() { return new Promise((r) => { this.q.push(r); this.p.stdin.write('x\n'); }); }
  listeners() { return new Promise((r) => { this.q.push(r); this.p.stdin.write('L\n'); }); }
  async descendants(rootPid) {
    const rows = await this.snapshot();
    const kids = new Map(); for (const r of rows) { if (!kids.has(r.ppid)) kids.set(r.ppid, []); kids.get(r.ppid).push(r); }
    const out = []; const st = [rootPid]; const seen = new Set();
    while (st.length) { const p = st.pop(); for (const c of kids.get(p) || []) { if (seen.has(c.pid) || c.pid === p) continue; seen.add(c.pid); out.push(c); st.push(c.pid); } }
    return out;
  }
  stop() { try { this.p.stdin.end(); } catch {} }
}
