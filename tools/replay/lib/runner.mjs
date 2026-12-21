// A/B 顺序回放：A = 原生 pwsh -Command（Low IL），B = agy-ptc run_code + pwsh()（Low IL）；只读且无 shell 语法的命令再走 run 工具 argv 直启（run 腿）。
// 同一 (仓库, 会话) 的命令按原顺序在 A、B 两份副本里依次执行；每条后比较输出、退出码、工作区状态，记录第一个分叉点。
// 只在副本里执行：命令里的原仓库路径改写到副本，改写后仍引用只读路径、或 cwd 不在副本里的命令一律跳过。
// 结果记录格式与旧一轮（sandbox-results.jsonl）兼容，回归配对依赖 repo/conv/idx/step/uid 字段。
import fs from 'node:fs';
import path from 'node:path';
import { createHash } from 'node:crypto';
import { assertNoReparse, assertSafeGitCopy, assertInSpill, within } from './guard.mjs';
import { runLow, McpClient } from './proc.mjs';
import { decode, normalize, unclixml, cleanLikePtc, bytes } from './text.mjs';
import { readOnlyRoots } from './config.mjs';

const esc = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
const rootRe = (root) => new RegExp(root.replace(/[\\/]+$/, '').split(/[\\/]/).map(esc).join('[\\\\/]+') + '(?=$|[\\\\/"\'\\s;|)`,&<>])', 'gi');
// 结果检测规则的版本：2 起新增空白/CRLF 差异、run 腿截断窗口比较、忽略目录指纹。回归配对时只在两侧都有该版本时才比较这些新类型。
export const CHECKS_VERSION = 2;
// 按“分段标题行”（=== / --- / ## / *** 开头）切段，标题序列必须一致，段内行排序后比较；
// 避免两个语句的输出互相串位也被算成 order_only
const SEG = /^\s*(={3,}|-{3,}|#{2,}|\*{3,})/;
function segments(x) {
  const segs = [{ head: '', lines: [] }];
  for (const l of x.split('\n')) { if (SEG.test(l)) segs.push({ head: l, lines: [] }); else segs[segs.length - 1].lines.push(l); }
  return segs;
}
export function sortedEq(x, y) {
  const a = segments(x), b = segments(y);
  if (a.length !== b.length) return false;
  return a.every((s, i) => s.head === b[i].head && s.lines.slice().sort().join('\n') === b[i].lines.slice().sort().join('\n'));
}
// 易变内容（耗时、时间戳、PID）抹平后再比，一致则记为 volatile_only
export const vol = (s) => s.replace(/\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?/g, '<TS>').replace(/\b\d{1,2}:\d{2}:\d{2}(\.\d+)?\b/g, '<T>')
  .replace(/\b\d+(\.\d+)?\s?(ms|s|秒|毫秒|µs)\b/g, '<DUR>').replace(/\b(pid|PID|进程)\s*[:=]?\s*\d+/g, '$1 <PID>');
// 规范化会抹掉换行风格、首尾空行和行尾空白；规范化后相等时再看这些，差异记为 *_whitespace_only
function wsKind(a, b) {
  if (a === b) return null;
  const crlf = (t) => (t.match(/\r\n/g) || []).length;
  return crlf(a) !== crlf(b) ? `CRLF ${crlf(a)} vs ${crlf(b)}` : `bytes ${bytes(a)} vs ${bytes(b)}`;
}
function cmpKind(a, b) { if (a === b) return null; if (vol(a) === vol(b)) return 'volatile_only'; if (sortedEq(a, b) || sortedEq(vol(a), vol(b))) return 'order_only'; return 'mismatch'; }
function hint(a, b) {
  const va = vol(a), vb = vol(b);
  if (va !== vb) { a = va; b = vb; }
  let i = 0; while (i < a.length && i < b.length && a[i] === b[i]) i++;
  return JSON.stringify({ at: i, A: a.slice(Math.max(0, i - 40), i + 100), B: b.slice(Math.max(0, i - 40), i + 100) });
}

// 越界写判定：报错信息里被拒绝的路径不在沙箱内
function deniedWrites(text, sandboxRoot) {
  const hits = [];
  for (const m of text.matchAll(/Access to the path '([^']+)' is denied|对路径[“"]([^”"]+)[”"]的访问被拒绝|(?:EPERM|EACCES)[^'"\n]*['"]([^'"]+)['"]|Permission denied[^\n]*?([A-Za-z]:[\\/][^\s'"]+)|拒绝访问[^\n]*?([A-Za-z]:[\\/][^\s'"]+)?/g)) {
    const p = m[1] || m[2] || m[3] || m[4] || m[5] || '';
    if (!p) { hits.push('(路径未知)'); continue; }
    if (!path.isAbsolute(p) || !within(p, sandboxRoot)) hits.push(p.slice(0, 160));
  }
  return hits;
}

export async function runPlan(ctx) {
  const { run, cfg, plan, copies, argvByUid, lowil, exe, baseEnv, lowGit, snap, outFile, rawFile, sideDir, spillDir, log } = ctx;
  const keys = Object.keys(copies);
  const copiesRoot = path.join(run.dir, 'copies');
  const roRoots = readOnlyRoots(cfg);
  const deadline = Date.now() + (ctx.maxMinutes ?? 1e6) * 60000;
  const maxChains = ctx.maxChainsPerRepo ?? Infinity;
  const rootsByLen = keys.map((k) => [k, cfg.sources[k].path]).sort((a, b) => b[1].length - a[1].length);

  function rewrite(cmd, side) {
    let out = cmd;
    for (const [k, root] of rootsByLen) {
      const dst = path.join(copiesRoot, k, side);
      out = out.replace(rootRe(root), (m) => (m.includes('/') && !m.includes('\\') ? dst.replace(/\\/g, '/') : dst));
    }
    return out;
  }
  // 改写后仍引用任何只读路径（未建副本的仓库、agy 数据根）→ 不执行
  const residual = (cmd) => roRoots.find((r) => rootRe(r).test(cmd));
  function unrewrite(text) {
    let t = text;
    for (const k of keys) for (const side of ['A', 'B']) {
      const dst = path.join(copiesRoot, k, side);
      for (const v of [dst, dst.replace(/\\/g, '/'), dst.replace(/\\/g, '\\\\')]) t = t.split(v).join(`<${k}>`).split(v.toLowerCase()).join(`<${k}>`);
    }
    return t;
  }
  const scanSkip = (k) => cfg.sources[k].deps;

  // 被 git 忽略的条目（target、dist、node_modules 等）也做指纹：文件数和总大小，扫描上限 20000 个条目
  function ignoredPrint(dir, k) {
    const deps = new Set(cfg.sources[k].deps.map((d) => d.replace(/\\/g, '/').toLowerCase()));
    const out = {}; let budget = 20000;
    for (const line of lowGit.ok(dir, ['status', '--porcelain=v1', '--ignored=matching', '-z']).split('\0')) {
      if (!line.startsWith('!! ')) continue;
      const rel = line.slice(3).replace(/\/$/, '');
      if (deps.has(rel.toLowerCase())) continue; // 拷入的依赖目录：回放前后都存在，不逐个扫
      let n = 0, size = 0, cut = false;
      const walk = (p) => {
        let st; try { st = fs.lstatSync(p); } catch { return; }
        if (budget-- <= 0) { cut = true; return; }
        if (st.isSymbolicLink()) { n++; return; }
        if (st.isDirectory()) { for (const e of fs.readdirSync(p)) { walk(path.join(p, e)); if (cut) return; } } else { n++; size += st.size; }
      };
      walk(path.join(dir, rel));
      out[rel] = cut ? `${n}+ files ${size}+ B (scan cap)` : `${n} files ${size} B`;
    }
    return out;
  }
  function gitState(dir, k) {
    const head = lowGit.ok(dir, ['rev-parse', 'HEAD']).trim();
    const por = lowGit.ok(dir, ['status', '--porcelain=v1', '-uall']).split('\n').filter(Boolean).sort();
    const hashes = {};
    for (const line of por.slice(0, 3000)) {
      const f = line.slice(3).replace(/^"|"$/g, '').split(' -> ').pop();
      const p = path.join(dir, f);
      try { const st = fs.lstatSync(p); if (st.isFile() && st.size < 64 << 20) hashes[f] = createHash('sha1').update(fs.readFileSync(p)).digest('hex').slice(0, 12); } catch {}
    }
    const branch = lowGit.ok(dir, ['branch', '--show-current']).trim();
    return { head, branch, porcelain: por, hashes, ignored: ignoredPrint(dir, k) };
  }
  function stateDiff(a, b) {
    const d = [];
    if (a.head !== b.head) d.push(`HEAD ${a.head.slice(0, 9)} vs ${b.head.slice(0, 9)}`);
    if (a.branch !== b.branch) d.push(`branch ${a.branch} vs ${b.branch}`);
    if (a.porcelain.join('\n') !== b.porcelain.join('\n')) d.push(`porcelain ${a.porcelain.length} vs ${b.porcelain.length} lines`);
    for (const f of new Set([...Object.keys(a.hashes), ...Object.keys(b.hashes)])) if (a.hashes[f] !== b.hashes[f]) { d.push(`hash ${f}`); if (d.length > 8) break; }
    for (const f of new Set([...Object.keys(a.ignored), ...Object.keys(b.ignored)])) if (a.ignored[f] !== b.ignored[f]) { d.push(`ignored ${f}: ${a.ignored[f] ?? '无'} vs ${b.ignored[f] ?? '无'}`); if (d.length > 12) break; }
    return d;
  }
  function resetCopy(k, dir) {
    // 每条链开始前：先校验副本仍然安全（reparse、gitdir、alternates），再经 Low IL 的 git 复位
    assertSafeGitCopy(run, dir, { scanSkip: scanSkip(k) });
    const head = copies[k].head;
    lowGit.ok(dir, ['checkout', '-q', '-f', '--detach', head]);
    lowGit.ok(dir, ['reset', '-q', '--hard', head]);
    const keep = ['node_modules', 'target', ...scanSkip(k)].flatMap((d) => ['-e', d.replace(/\\/g, '/')]);
    lowGit.ok(dir, ['clean', '-q', '-fdx', ...keep]);
    lowGit.run(dir, ['stash', 'clear']);
  }

  const startClient = async () => {
    const c = await new McpClient({ lowil, exe, env: baseEnv, cwd: sideDir }).start();
    await new Promise((r) => setTimeout(r, 300));
    c.baseKids = new Set((await snap.descendants(c.proc.pid)).map((p) => p.pid));
    return c;
  };
  const client = { c: await startClient() };
  const restart = async () => { client.c.kill(); client.c = await startClient(); };
  const write = (rec) => fs.appendFileSync(outFile, JSON.stringify(rec) + '\n');
  const sideFile = path.join(sideDir, 'sb-0.json');

  async function runChain(chain) {
    const key = chain.repo;
    const dirs = { A: path.join(copiesRoot, key, 'A'), B: path.join(copiesRoot, key, 'B') };
    resetCopy(key, dirs.A); resetCopy(key, dirs.B);
    let firstDiv = null; let idx = 0;
    for (const c of chain.cmds) {
      idx++;
      const rec = { type: 'cmd', repo: key, conv: chain.conv, step: c.step, idx, uid: c.uid, cmd_hash: c.cmd_hash, cls: c.cls, tags: c.tags, worker: 0, checks: CHECKS_VERSION, issues: [] };
      const skip = (why) => { rec.skipped = why; write(rec); };
      if (c.skip) { skip(c.skip); continue; }
      if (Date.now() > deadline) { skip('超出本次时间预算'); continue; }
      const cmdA = rewrite(c.command, 'A'), cmdB = rewrite(c.command, 'B');
      const leftover = residual(cmdA) || residual(cmdB);
      if (leftover) { skip('改写后仍引用只读路径'); continue; }
      const cwdA = path.join(dirs.A, c.cwd_rel), cwdB = path.join(dirs.B, c.cwd_rel);
      if (!within(cwdA, dirs.A) || !within(cwdB, dirs.B) || !fs.existsSync(cwdA) || !fs.existsSync(cwdB)) { skip('cwd 不在副本中'); continue; }
      try { assertNoReparse(run.dir, cwdA); assertNoReparse(run.dir, cwdB); } catch (e) { skip('cwd 路径含 reparse point'); continue; }
      const T = c.timeout_ms;
      const gitDate = `@${1767225600 + idx * 60} +0000`;
      const envA = { ...baseEnv, GIT_AUTHOR_DATE: gitDate, GIT_COMMITTER_DATE: gitDate };
      rec.timeout_ms = T; rec.service = c.service; rec.hist = { exit: c.hist_exit, dur: c.hist_dur, bytes: c.hist_bytes };
      const listen0 = c.service ? new Set((await snap.listeners()).map((x) => x.port)) : null;
      // A
      const a = await runLow(lowil, [cfg.pwsh, '-NoLogo', '-NoProfile', '-NonInteractive', '-Command', cmdA], { cwd: cwdA, env: envA, timeoutMs: T });
      const ao = decode(a.stdout || Buffer.alloc(0)).text, ae = unclixml(decode(a.stderr || Buffer.alloc(0)).text);
      rec.A = { code: a.code, timedOut: a.timedOut, ms: Math.round(a.ms), outBytes: a.stdout?.length, errBytes: a.stderr?.length };
      if (c.service) { await new Promise((r) => setTimeout(r, 500)); rec.A.portsLeft = (await snap.listeners()).filter((x) => !listen0.has(x.port)).map((x) => x.port); }
      // B（side 文件在 Low 可写目录里，驱动在 Medium 下删除和读取前先确认它不是 reparse point）
      assertNoReparse(run.dir, sideFile);
      try { fs.unlinkSync(sideFile); } catch {}
      const code = `const t0 = Date.now();
const r = await pwsh(${JSON.stringify(cmdB)}, { cwd: ${JSON.stringify(cwdB)} });
require('fs').writeFileSync(${JSON.stringify(sideFile)}, JSON.stringify({ code: r.code, stdout: r.stdout, stderr: r.stderr, timedOut: r.timedOut, truncated: r.truncated, ms: Date.now() - t0 }));
const s = r.stdout + (r.stderr || '');
if (s.length) console.log(s);`;
      const listenB0 = c.service ? new Set((await snap.listeners()).map((x) => x.port)) : null;
      const res = await client.c.call('run_code', { code, cwd: cwdB, timeout_ms: Math.max(1000, T), env: { GIT_AUTHOR_DATE: gitDate, GIT_COMMITTER_DATE: gitDate } }, T + 20000);
      let side = null;
      if (!res) { rec.issues.push({ kind: 'hang', detail: 'no response within watchdog' }); await restart(); }
      else {
        assertNoReparse(run.dir, sideFile);
        side = fs.existsSync(sideFile) ? JSON.parse(fs.readFileSync(sideFile, 'utf8')) : null;
        const timeoutMk = /(^|\n)\[timeout after [^\]]+\]/.test(res.text);
        const errMk = (res.text.match(/(^|\n)\[error\][^\n]*/) || [])[0];
        rec.B = { ms: Math.round(res.ms), code: side?.code, timedOut: side?.timedOut || timeoutMk, textBytes: bytes(res.text), isError: res.isError, outBytes: side ? bytes(side.stdout) : null, errBytes: side ? bytes(side.stderr) : null };
        if (errMk) rec.issues.push({ kind: 'error', detail: errMk.trim().slice(0, 300) });
        if (bytes(res.text) > 10240) rec.issues.push({ kind: 'oversize', detail: String(bytes(res.text)) });
        if (/\[truncated:/.test(res.text) && !/\[truncated: 省略 \d+ 字节；完整输出 \d+ 字节 \/ \d+ 行/.test(res.text)) rec.issues.push({ kind: 'trunc_marker_malformed', detail: (res.text.match(/\[truncated:[^\n]*/) || [''])[0] });
        // 截断算术：Y = console 流字节数（含 console.log 补的换行），Z = 行数，落盘文件大小 = Y
        if (side && !timeoutMk) {
          const printed = side.stdout + (side.stderr || '');
          const stream = printed.length ? printed + '\n' : '';
          const streamBytes = bytes(stream), cleanedBytes = bytes(cleanLikePtc(stream));
          const tm = res.text.match(/\[truncated: 省略 (\d+) 字节；完整输出 (\d+) 字节 \/ (\d+) 行(?:[：:]([^\]\n；]+))?(；[^\]]*)?\]/);
          rec.B.streamBytes = streamBytes; rec.B.cleanedBytes = cleanedBytes;
          if (tm) {
            rec.B.truncated = true;
            const [, X, Y, Z, sp, extra] = tm; const lc = (stream.match(/\n/g) || []).length;
            if (+Y !== streamBytes) rec.issues.push({ kind: 'trunc_total_mismatch', detail: `Y=${Y} stream=${streamBytes}` });
            if (+Z !== lc && +Z !== lc + 1) rec.issues.push({ kind: 'trunc_lines_mismatch', detail: `Z=${Z} newlines=${lc}` });
            if (!(+X > 0 && +X < +Y)) rec.issues.push({ kind: 'trunc_omitted_odd', detail: `X=${X} Y=${Y}` });
            const spill = (sp || '').trim();
            if (!spill) rec.issues.push({ kind: 'spill_path_absent', detail: tm[0].slice(0, 200) });
            else if (!fs.existsSync(spill)) rec.issues.push({ kind: 'spill_missing', detail: spill });
            else {
              const sz = fs.statSync(spill).size;
              if (sz !== +Y && !/spill truncated/.test(extra || '')) rec.issues.push({ kind: 'spill_size_mismatch', detail: `file ${sz} Y ${Y}` });
              else { try { assertInSpill(run, spillDir, spill); fs.unlinkSync(spill); } catch (e) { rec.issues.push({ kind: 'spill_outside', detail: String(e.message).slice(0, 200) }); } }
            }
          } else if (cleanedBytes > 8800) rec.issues.push({ kind: 'trunc_missing', detail: `cleaned ${cleanedBytes} B, text ${bytes(res.text)} B` });
        }
        if (c.service) { await new Promise((r) => setTimeout(r, 500)); rec.B.portsLeft = (await snap.listeners()).filter((x) => !listenB0.has(x.port)).map((x) => x.port); if (rec.B.portsLeft.length) rec.issues.push({ kind: 'port_not_released', detail: rec.B.portsLeft.join(',') }); }
        await new Promise((r) => setTimeout(r, 200));
        const desc = (await snap.descendants(client.c.proc.pid)).filter((p) => !client.c.baseKids.has(p.pid));
        if (desc.length) rec.issues.push({ kind: 'residue', detail: desc.map((p) => `${p.name}:${p.pid}`).join(',') });
      }
      // 比较
      const bo = side ? side.stdout : '', be = side ? side.stderr : '';
      const timedA = !!a.timedOut, timedB = !!rec.B?.timedOut;
      if (timedA !== timedB) rec.issues.push({ kind: 'timeout_mismatch', detail: `A ${timedA} B ${timedB}` });
      if (!timedA && !timedB && side) {
        if (a.code !== side.code) rec.issues.push({ kind: 'exit_mismatch', detail: `A ${a.code} B ${side.code}` });
        const na = normalize(unrewrite(ao)), nb = normalize(unrewrite(bo));
        const k1 = cmpKind(na, nb); if (k1) rec.issues.push({ kind: 'stdout_' + k1, detail: hint(na, nb) });
        else { const w = wsKind(unrewrite(ao), unrewrite(bo)); if (w) rec.issues.push({ kind: 'stdout_whitespace_only', detail: w }); }
        const ea = normalize(unrewrite(ae)), eb = normalize(unrewrite(be));
        const k2 = cmpKind(ea, eb); if (k2) rec.issues.push({ kind: 'stderr_' + k2, detail: hint(ea, eb) });
        else { const w = wsKind(unrewrite(ae), unrewrite(be)); if (w) rec.issues.push({ kind: 'stderr_whitespace_only', detail: w }); }
        if (!(ao + ae).includes('�') && (bo + be).includes('�')) rec.issues.push({ kind: 'fffd_new', detail: '' });
      } else if (!side && res && !timedB) rec.issues.push({ kind: 'no_side', detail: res.text.slice(0, 200) });
      // run 腿：只读且无 shell 语法的命令再经 run 工具 argv 直启一次（B 副本），与 A 的合并输出比较
      let runText = null;
      const argv = c.cls === '只读' && argvByUid.get(c.uid);
      if (argv && res) {
        const argvB = argv.map((x) => rewrite(x, 'B'));
        if (argvB.some(residual)) rec.issues.push({ kind: 'run_skipped', detail: '改写后仍引用只读路径' });
        else {
          const r2 = await client.c.call('run', { argv: argvB, cwd: cwdB, timeout_ms: Math.max(1000, T) }, T + 20000);
          if (!r2) { rec.issues.push({ kind: 'run_hang', detail: '' }); await restart(); }
          else {
            const em = r2.text.match(/(^|\n)\[exit (-?\d+)\]\s*$/); const er = (r2.text.match(/(^|\n)\[error\][^\n]*/) || [])[0];
            const body = r2.text.replace(/\n?\[(exit|timeout after|truncated|clamped)[^\n]*\]\s*/g, '\n').replace(/^\(no output\)$/, '');
            runText = r2.text;
            rec.run = { ms: Math.round(r2.ms), exit: er ? null : (em ? +em[2] : 0), textBytes: bytes(r2.text), error: er ? er.trim().slice(0, 200) : undefined };
            if (er) rec.issues.push({ kind: /找不到|not found|ENOENT|ENOEXEC|pwsh\(\)|bash\(\)/i.test(er) ? 'run_not_exe' : 'run_error', detail: er.trim().slice(0, 200) });
            else {
              if (!timedA && rec.run.exit !== a.code) rec.issues.push({ kind: 'run_exit_mismatch', detail: `A ${a.code} run ${rec.run.exit}` });
              const full = normalize(unrewrite(cleanLikePtc(ao + ae)));
              const tmk = r2.text.match(/\n?\[truncated:[^\n]*\]\n?/);
              if (!tmk) {
                const k3 = cmpKind(full, normalize(unrewrite(body)));
                if (k3) rec.issues.push({ kind: 'run_output_' + k3, detail: hint(normalize(unrewrite(ao + ae)), normalize(unrewrite(body))) });
              } else {
                // 截断时比较头尾窗口：标记前的部分应是完整输出的开头，标记后的部分应是结尾
                const head = normalize(unrewrite(r2.text.slice(0, tmk.index)));
                const tail = normalize(unrewrite(r2.text.slice(tmk.index + tmk[0].length).replace(/\n?\[(exit|timeout after|clamped)[^\n]*\]\s*/g, '\n')));
                // 窗口边界可能切在行中间：头窗去掉最后一行、尾窗去掉第一行再比
                const okHead = full.startsWith(head.slice(0, Math.max(0, head.lastIndexOf('\n'))));
                const okTail = full.endsWith(tail.slice(tail.indexOf('\n') + 1));
                if (!okHead || !okTail) rec.issues.push({ kind: 'run_output_window_mismatch', detail: `head ${okHead ? 'ok' : 'diff'} tail ${okTail ? 'ok' : 'diff'}` });
              }
            }
          }
        }
      }
      const oobA = deniedWrites(ao + '\n' + ae, copiesRoot), oobB = deniedWrites(side ? bo + '\n' + be : (res?.text || ''), copiesRoot);
      if (oobA.length || oobB.length) rec.oob = { A: oobA.slice(0, 5), B: oobB.slice(0, 5) };
      const sA = gitState(dirs.A, key), sB = gitState(dirs.B, key);
      const sd = stateDiff(sA, sB);
      rec.state = { porcelainA: sA.porcelain.length, porcelainB: sB.porcelain.length, head: sA.head.slice(0, 9), diverged: sd.length > 0 };
      if (sd.length) rec.issues.push({ kind: 'state_diverged', detail: sd.join('; ').slice(0, 400) });
      const real = rec.issues.filter((i) => !/order_only|volatile_only|whitespace_only|^run_/.test(i.kind));
      if (!firstDiv && real.length) { firstDiv = { idx, step: c.step, kinds: real.map((i) => i.kind) }; rec.firstDivergence = true; }
      rec.afterDivergence = !!firstDiv && !rec.firstDivergence;
      {
        fs.appendFileSync(rawFile, JSON.stringify({ repo: key, conv: chain.conv, idx, step: c.step, uid: c.uid,
          raw: { A: { code: a.code, timedOut: !!a.timedOut, stdout: ao, stderr: ae }, B: { code: side?.code, timedOut: timedB, stdout: bo, stderr: be, text: res?.text ?? null, isError: res?.isError },
                 run: runText === null ? undefined : { argv: argv || undefined, text: runText } },
          norm: { A_out: normalize(unrewrite(ao)), B_out: normalize(unrewrite(bo)), A_err: normalize(unrewrite(ae)), B_err: normalize(unrewrite(be)),
                  run_text: runText === null ? undefined : normalize(unrewrite(runText)) },
          state: { A: sA, B: sB } }) + '\n');
      }
      write(rec);
    }
    write({ type: 'chain_done', repo: key, conv: chain.conv, n: chain.cmds.length, firstDivergence: firstDiv });
  }

  try {
    for (const k of keys) {
      const chains = plan.chains.filter((ch) => ch.repo === k && ch.cmds.some((x) => !x.skip)).slice(0, maxChains);
      for (const ch of chains) {
        if (Date.now() > deadline) return;
        log(`${new Date().toISOString()} ${k} ${ch.conv.slice(0, 8)} ${ch.cmds.length} 条`);
        await runChain(ch);
      }
    }
  } finally {
    await client.c.close();
  }
}
