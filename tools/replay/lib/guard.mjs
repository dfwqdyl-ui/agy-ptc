// 护栏：路径归属、重叠、reparse point（junction/符号链接）、副本 git 元数据。所有高权限操作（reset、clean、icacls、删除）之前都要过这里。
import fs from 'node:fs';
import path from 'node:path';
import { randomBytes } from 'node:crypto';

const MARKER = '.replay-owned';

export class GuardError extends Error {}
const fail = (msg) => { throw new GuardError(msg); };

// 规范化成小写、反斜杠、无尾部分隔符（盘符根保留 "e:\"）
export function norm(p) {
  let s = path.resolve(p).replace(/\//g, '\\').toLowerCase();
  if (s.length > 3) s = s.replace(/\\+$/, '');
  return s;
}
export function within(p, root) {
  const a = norm(p), b = norm(root);
  return a === b || a.startsWith(b.endsWith('\\') ? b : b + '\\');
}
export const overlaps = (a, b) => within(a, b) || within(b, a);

// 从 base（含）到 target（含）逐级 lstat，任何一级是 reparse point 就拒绝。Node 在 Windows 上把 junction 也报告为符号链接。
export function assertNoReparse(base, target) {
  if (!within(target, base)) fail(`路径不在 ${base} 之内：${target}`);
  const rel = path.relative(path.resolve(base), path.resolve(target));
  let cur = path.resolve(base);
  const check = (p) => {
    let st;
    try { st = fs.lstatSync(p); } catch (e) { if (e.code === 'ENOENT') return false; throw e; }
    if (st.isSymbolicLink()) fail(`发现 reparse point（junction/符号链接）：${p}`);
    return true;
  };
  if (!check(cur)) return;
  for (const part of rel ? rel.split(/[\\/]/) : []) {
    cur = path.join(cur, part);
    if (!check(cur)) return;
  }
}

// 递归扫描目录树里的 reparse point（不跟随）；skip 为相对 root 的目录路径集合（小写、反斜杠），这些目录不进入
export function findReparse(root, skip = new Set(), limit = 5) {
  const hits = [];
  const walk = (dir, rel) => {
    let ents;
    try { ents = fs.readdirSync(dir, { withFileTypes: true }); } catch { return; }
    for (const e of ents) {
      if (hits.length >= limit) return;
      const p = path.join(dir, e.name), r = rel ? `${rel}\\${e.name.toLowerCase()}` : e.name.toLowerCase();
      if (e.isSymbolicLink()) { hits.push(p); continue; }
      if (e.isDirectory() && !skip.has(r)) walk(p, r);
    }
  };
  walk(root, '');
  return hits;
}

// ---------- 运行目录：每次运行一个独占的新目录，带归属标记 ----------
export function createRunDir(workRoot, label = 'run') {
  fs.mkdirSync(workRoot, { recursive: true });
  const id = `${label}-${new Date().toISOString().replace(/[:.]/g, '').replace('T', '-').slice(0, 15)}-${randomBytes(3).toString('hex')}`;
  const dir = path.join(workRoot, id);
  fs.mkdirSync(dir); // 非递归：目录已存在就抛 EEXIST，保证独占
  fs.writeFileSync(path.join(dir, MARKER), id, { flag: 'wx' });
  return { dir: fs.realpathSync.native(dir), id };
}
export function openRunDir(dir) {
  const id = fs.readFileSync(path.join(dir, MARKER), 'utf8').trim();
  return { dir: fs.realpathSync.native(dir), id };
}

// 目标必须位于本次运行目录内、标记匹配、路径上无 reparse point
export function assertOwned(run, target) {
  let id;
  try { id = fs.readFileSync(path.join(run.dir, MARKER), 'utf8').trim(); } catch { fail(`运行目录缺少归属标记：${run.dir}`); }
  if (id !== run.id) fail(`运行目录归属标记不匹配：${run.dir}`);
  if (!within(target, run.dir) || norm(target) === norm(run.dir)) fail(`目标不在本次运行目录内：${target}`);
  assertNoReparse(run.dir, target);
  if (fs.existsSync(target)) {
    const real = fs.realpathSync.native(target);
    if (!within(real, run.dir)) fail(`目标解析后不在本次运行目录内：${target} -> ${real}`);
  }
}

// 副本的 git 元数据必须都在副本自己的 .git 目录里：.git 是真目录、无 commondir、无 alternates、config 无 core.worktree
export function assertSafeGitCopy(run, dir, { scanSkip = [] } = {}) {
  assertOwned(run, dir);
  const g = path.join(dir, '.git');
  let st;
  try { st = fs.lstatSync(g); } catch { fail(`副本缺少 .git：${dir}`); }
  if (st.isSymbolicLink()) fail(`副本的 .git 是 reparse point：${g}`);
  if (!st.isDirectory()) fail(`副本的 .git 不是目录（gitdir 文件可能指向别处）：${g}`);
  for (const f of ['commondir', 'gitdir', path.join('objects', 'info', 'alternates'), path.join('objects', 'info', 'http-alternates')]) {
    if (fs.existsSync(path.join(g, f))) fail(`副本的 git 元数据指向外部（${f}）：${dir}`);
  }
  const cfg = fs.readFileSync(path.join(g, 'config'), 'utf8');
  if (/^\s*worktree\s*=/im.test(cfg)) fail(`副本 config 设置了 core.worktree：${dir}`);
  for (const sub of ['objects', 'refs', 'hooks']) assertNoReparse(run.dir, path.join(g, sub));
  const hits = findReparse(dir, new Set(['.git', ...scanSkip.map((s) => s.toLowerCase().replace(/\//g, '\\'))]));
  if (hits.length) fail(`副本工作区里出现 reparse point：${hits.join(', ')}`);
}

// 落盘文件删除前：必须在 agy-ptc 的 spill 目录内
export function assertInSpill(run, spillDir, file) {
  assertOwned(run, spillDir);
  if (!within(file, spillDir) || norm(path.dirname(file)) !== norm(spillDir)) fail(`不是 spill 目录下的文件：${file}`);
  assertNoReparse(run.dir, file);
}
