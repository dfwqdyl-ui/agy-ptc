// 构建固定：把命令行指定的 exe 和运行时 cjs 复制进运行目录，之后只用副本；记录两者的 SHA-256、运行时首行（version/source-hash）和构建 commit。
import fs from 'node:fs';
import path from 'node:path';
import { assertOwned } from './guard.mjs';
import { sha256File } from './proc.mjs';

export function pinBuild(run, { exe, runtime, commit }) {
  if (!exe || !runtime || !commit) throw new Error('必须同时给出 --exe、--runtime、--commit');
  for (const f of [exe, runtime]) if (!fs.statSync(f).isFile()) throw new Error(`不是文件：${f}`);
  const dir = path.join(run.dir, 'build');
  assertOwned(run, dir);
  fs.mkdirSync(dir);
  const pin = (src, name) => {
    const dst = path.join(dir, name);
    fs.copyFileSync(src, dst, fs.constants.COPYFILE_EXCL);
    const a = sha256File(src), b = sha256File(dst);
    if (a !== b) throw new Error(`复制后 SHA-256 不一致：${src}`);
    return { src: path.resolve(src), path: dst, sha256: b };
  };
  const e = pin(exe, 'agy-ptc.exe'), r = pin(runtime, 'agy-ptc-runtime.cjs');
  r.header = fs.readFileSync(r.path, 'utf8').split(/\r?\n/, 1)[0].slice(0, 200);
  if (!/^\/\/ agy-ptc-runtime version=\S+ source-hash=\S+/.test(r.header)) throw new Error(`运行时首行不是 agy-ptc-runtime 头：${r.header}`);
  return { exe: e, runtime: r, commit };
}

// 结束时重算副本哈希，证明整个运行期间用的是同一份构建
export function verifyBuild(b) {
  b.exe.endSha256 = sha256File(b.exe.path);
  b.runtime.endSha256 = sha256File(b.runtime.path);
  return b.exe.endSha256 === b.exe.sha256 && b.runtime.endSha256 === b.runtime.sha256;
}
