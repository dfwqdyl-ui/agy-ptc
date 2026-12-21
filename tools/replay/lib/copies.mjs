// 建副本：每个仓库 A（原生基准）、B（agy-ptc）两份，放在本次运行目录的 copies\ 下（Low 标签只打在这里）。
// 对原仓库只做 git clone --no-hardlinks、robocopy 复制依赖目录和 --no-optional-locks 查询。
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { assertOwned, assertSafeGitCopy } from './guard.mjs';
import { cleanGitEnv } from './proc.mjs';

const SYS32 = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32');

function sh(exe, args, opts = {}) {
  const r = spawnSync(exe, args, { encoding: 'utf8', windowsHide: true, maxBuffer: 64 << 20, env: cleanGitEnv(), ...opts });
  if (r.error) throw r.error;
  return r;
}
function gitOk(args, what) {
  const r = sh('git', args);
  if (r.status !== 0) throw new Error(`${what} 失败：${r.stderr.trim()}`);
  return r.stdout.trim();
}

// icacls 只作用于本次运行自己创建的目录
export function markLow(run, dir) {
  assertOwned(run, dir);
  const r = sh(path.join(SYS32, 'icacls.exe'), [dir, '/setintegritylevel', '(OI)(CI)low']);
  if (r.status !== 0) throw new Error(`icacls 失败：${dir}：${r.stdout}${r.stderr}`);
}

function dirSize(dir) {
  let n = 0;
  const walk = (d) => { for (const e of fs.readdirSync(d, { withFileTypes: true })) { const p = path.join(d, e.name); if (e.isDirectory()) walk(p); else if (e.isFile()) n += fs.statSync(p).size; } };
  walk(dir);
  return n;
}

export function setupCopies(run, cfg, keys, { pins = {}, log = console.log } = {}) {
  const root = path.join(run.dir, 'copies');
  const info = {};
  fs.mkdirSync(root, { recursive: true });
  markLow(run, root);
  for (const k of keys) {
    const src = cfg.sources[k];
    const head = gitOk(['--no-optional-locks', '-C', src.path, 'rev-parse', 'HEAD'], `读取 ${k} 的 HEAD`);
    const target = pins[k] || head;
    info[k] = { origHead: head, sides: {} };
    for (const side of ['A', 'B']) {
      const dst = path.join(root, k, side);
      assertOwned(run, dst);
      fs.mkdirSync(path.dirname(dst), { recursive: true });
      fs.mkdirSync(dst); // 新目录；已存在就抛错，不复用旧副本
      const t0 = Date.now();
      // --template= 不带入模板 hooks；clone 只读源仓库
      gitOk(['clone', '--no-hardlinks', '--quiet', '--template=', src.path, dst], `clone ${k}/${side}`);
      assertSafeGitCopy(run, dst);
      const full = gitOk(['-C', dst, 'rev-parse', '--verify', `${target}^{commit}`], `解析 ${k} 的目标提交 ${target}`);
      gitOk(['-C', dst, 'checkout','--quiet', '--force', '--detach', full], `检出 ${k}/${side}`);
      for (const r of gitOk(['-C', dst, 'remote'], 'git remote').split(/\r?\n/).filter(Boolean)) gitOk(['-C', dst, 'remote', 'remove', r], 'git remote remove');
      for (const d of src.deps) {
        const from = path.join(src.path, d), to = path.join(dst, d);
        if (!fs.existsSync(from)) continue;
        assertOwned(run, to);
        const r = sh(path.join(SYS32, 'robocopy.exe'), [from, to, '/E', '/R:0', '/W:0', '/MT:16', '/NFL', '/NDL', '/NJH', '/NP']);
        if (r.status >= 8) throw new Error(`robocopy ${k}/${side}/${d} 失败（${r.status}）`);
      }
      markLow(run, dst);
      const size = dirSize(dst);
      if (size > cfg.maxCopyBytes) throw new Error(`${k}/${side} 副本 ${(size / 2 ** 30).toFixed(2)} GB，超过上限 maxCopyBytes`);
      assertSafeGitCopy(run, dst, { scanSkip: src.deps });
      info[k].sides[side] = { dir: dst, head: full, bytes: size, ms: Date.now() - t0 };
      log(`副本 ${k}/${side}：HEAD=${full.slice(0, 12)}（原仓库 ${head.slice(0, 12)}）${(size / 2 ** 20).toFixed(1)} MiB ${Date.now() - t0} ms`);
    }
    info[k].head = info[k].sides.A.head;
  }
  return info;
}
