// originals-check：对每个只读仓库取指纹，前后比较。只用 git --no-optional-locks 查询和读文件，不写原仓库。
// 指纹 = status --porcelain=v2 --ignored=matching 的哈希（matching 不递归进被忽略目录，大 target 目录也很快） + HEAD + packed-refs + refs 目录（逐个 ref）+ config + index；
// 可选 deep：再加 git ls-files -co --exclude-standard 列出的每个文件的内容哈希（大仓库很慢）。
// 这只是事后证据：能发现改动，不能阻止改动。
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { sha256, cleanGitEnv } from './proc.mjs';

function git(repo, args, encoding = 'utf8') {
  const r = spawnSync('git', ['--no-optional-locks', '-c', 'core.fsmonitor=false', '-c', 'core.quotepath=off', '-C', repo, ...args],
    { env: cleanGitEnv(), encoding, maxBuffer: 1 << 30, windowsHide: true });
  if (r.status !== 0) throw new Error(`git ${args.join(' ')} 失败（${repo}）：${r.stderr}`);
  return r.stdout;
}

const fileHash = (p) => { try { return sha256(fs.readFileSync(p)).slice(0, 16); } catch (e) { return e.code === 'ENOENT' ? 'absent' : 'error:' + e.code; } };

function walkRefs(dir, base = dir, out = {}) {
  let ents;
  try { ents = fs.readdirSync(dir, { withFileTypes: true }); } catch { return out; }
  for (const e of ents) {
    const p = path.join(dir, e.name);
    if (e.isSymbolicLink()) out[path.relative(base, p)] = 'reparse';
    else if (e.isDirectory()) walkRefs(p, base, out);
    else out[path.relative(base, p).replace(/\\/g, '/')] = fileHash(p);
  }
  return out;
}

export function fingerprint(repo, { deep = false } = {}) {
  const fp = { repo };
  try {
    fp.head = git(repo, ['rev-parse', 'HEAD']).trim();
    fp.status = sha256(git(repo, ['status', '--porcelain=v2', '--ignored=matching', '-z'], 'buffer')).slice(0, 16);
    // 用 rev-parse --git-path 逐项解析：链接 worktree 的 index/HEAD 和公共的 refs/config 不在同一目录
    const names = ['index', 'HEAD', 'packed-refs', 'refs', 'config'];
    const paths = git(repo, ['rev-parse', ...names.flatMap((n) => ['--git-path', n])]).split(/\r?\n/).filter(Boolean)
      .map((p) => (path.isAbsolute(p) ? p : path.join(repo, p)));
    if (paths.length !== names.length) throw new Error('rev-parse --git-path 输出行数不对');
    const [idx, head, packed, refs, config] = paths;
    fp.files = { index: fileHash(idx), HEAD: fileHash(head), 'packed-refs': fileHash(packed), config: fileHash(config) };
    fp.refs = walkRefs(refs);
    if (deep) {
      const list = git(repo, ['ls-files', '-z', '-co', '--exclude-standard']).split('\0').filter(Boolean).sort();
      const h = [];
      for (const f of list) {
        const p = path.join(repo, f);
        let st; try { st = fs.lstatSync(p); } catch { h.push(f + ':absent'); continue; }
        h.push(f + ':' + (st.isFile() ? fileHash(p) : st.isSymbolicLink() ? 'link' : 'other'));
      }
      fp.content = sha256(h.join('\n')).slice(0, 16);
      fp.contentFiles = list.length;
    }
  } catch (e) {
    fp.error = String(e.message || e).slice(0, 300);
  }
  return fp;
}

export function snapshot(repos, opts) {
  return { at: new Date().toISOString(), deep: !!opts?.deep, repos: repos.map((r) => fingerprint(r, opts)) };
}

// 返回每个仓库变化的分量；refs 细到具体 ref 名
export function diffSnapshots(before, after) {
  const changes = [];
  const byRepo = new Map(after.repos.map((r) => [r.repo, r]));
  for (const b of before.repos) {
    const a = byRepo.get(b.repo);
    const d = [];
    if (!a) d.push('AFTER 缺少该仓库');
    else {
      // 任一侧取不到指纹都算不一致：否则路径写错或 git 失败时会“前后一致”地静默通过
      if (b.error || a.error) d.push(`error: ${b.error || '-'} -> ${a.error || '-'}`);
      for (const k of ['head', 'status', 'content']) if (b[k] !== a[k]) d.push(`${k}: ${b[k]} -> ${a[k]}`);
      for (const k of Object.keys({ ...b.files, ...a.files })) if (b.files?.[k] !== a.files?.[k]) d.push(`${k}: ${b.files?.[k]} -> ${a.files?.[k]}`);
      for (const k of Object.keys({ ...b.refs, ...a.refs })) if (b.refs?.[k] !== a.refs?.[k]) d.push(`ref ${k}: ${b.refs?.[k] ?? 'absent'} -> ${a.refs?.[k] ?? 'absent'}`);
    }
    if (d.length) changes.push({ repo: b.repo, changes: d });
  }
  return changes;
}

export function formatSnapshot(s) {
  return s.repos.map((r) => r.error ? `${r.repo} | ERROR ${r.error}`
    : `${r.repo} | HEAD=${r.head.slice(0, 12)} status=${r.status} index=${r.files.index} packed-refs=${r.files['packed-refs']} config=${r.files.config} refs=${Object.keys(r.refs).length}个/${sha256(JSON.stringify(r.refs)).slice(0, 12)}${r.content ? ` content=${r.content}(${r.contentFiles})` : ''}`).join('\n');
}
