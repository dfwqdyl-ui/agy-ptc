// 读取并校验 local.config.json。校验失败直接抛错，不开跑。
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { overlaps, within } from './guard.mjs';

export function loadConfig(file) {
  if (!fs.existsSync(file)) throw new Error(`找不到配置文件 ${file}；先按 local.config.example.json 复制一份`);
  const c = JSON.parse(fs.readFileSync(file, 'utf8'));
  const errs = [];
  const need = (k) => { if (c[k] === undefined) errs.push(`缺少配置项 ${k}`); };
  ['workRoot', 'sources', 'agyRoots', 'pwsh'].forEach(need);
  if (errs.length) throw new Error(errs.join('；'));
  c.protected = c.protected || [];
  c.envPassthrough = c.envPassthrough || [];
  c.python = c.python || 'python';
  c.maxCopyBytes = c.maxCopyBytes ?? 5 * 2 ** 30;
  c.forbidDrives = (c.forbidDrives ?? [process.env.SystemDrive || 'C:']).map((d) => d.toLowerCase().replace(/[\\/]+$/, ''));
  for (const [k, s] of Object.entries(c.sources)) {
    if (!/^[\w-]+$/.test(k)) errs.push(`源仓库键名只能含字母、数字、-、_：${k}`);
    if (!s.path || !path.isAbsolute(s.path)) errs.push(`源仓库 ${k} 的 path 必须是绝对路径`);
    s.deps = s.deps || [];
  }
  if (errs.length) throw new Error(errs.join('；'));
  checkOverlap(c);
  return c;
}

// 所有只读路径：源仓库、额外保护的仓库、agy 数据根
export const readOnlyRoots = (c) => [...Object.values(c.sources).map((s) => s.path), ...c.protected, ...c.agyRoots.map((a) => a.root)];

// 工作根（沙箱、副本、语料都在它下面）与任何只读路径重叠时拒绝运行；也不允许落在禁止的盘上
export function checkOverlap(c) {
  const wr = path.resolve(c.workRoot);
  if (!path.isAbsolute(c.workRoot)) throw new Error('workRoot 必须是绝对路径');
  const drive = wr.slice(0, 2).toLowerCase();
  if (c.forbidDrives.includes(drive)) throw new Error(`workRoot 位于禁止写入的盘 ${drive}：${wr}`);
  for (const r of readOnlyRoots(c)) if (overlaps(wr, r)) throw new Error(`workRoot 与只读路径重叠，拒绝运行：${wr} <-> ${r}`);
  if (within(os.homedir(), wr)) throw new Error(`workRoot 包含用户目录，拒绝运行：${wr}`);
}
