// 暂存：把 agy 的会话数据按白名单复制到运行目录，之后的提取只读副本，不打开原件。
// 白名单：brain/<cid>/.system_generated/logs/transcript_full.jsonl、brain/<cid>/.system_generated/steps/<n>/output.txt、
//         conversations/<cid>.db 及 -wal、conversation_summaries.db 及 -wal。其余文件（包括 mcp_config.json 等配置）一律不碰。
import fs from 'node:fs';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { assertOwned } from './guard.mjs';

const TRANSCRIPT = ['.system_generated', 'logs', 'transcript_full.jsonl'];
const CID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

function copyIf(src, dst) {
  if (!fs.existsSync(src)) return 0;
  fs.mkdirSync(path.dirname(dst), { recursive: true });
  fs.copyFileSync(src, dst, fs.constants.COPYFILE_EXCL);
  return fs.statSync(dst).size;
}
const copyDb = (src, dst) => copyIf(src, dst) + copyIf(src + '-wal', dst + '-wal');

// 判断会话是否涉及目标仓库：transcript 副本里出现仓库路径（任意斜杠方向、JSON 转义），或摘要库副本里的 workspace_uris 指向它
const pathKey = (p) => path.resolve(p).toLowerCase().replace(/\//g, '\\').replace(/\\+$/, '');
const textKey = (s) => s.toLowerCase().replace(/\\\\/g, '\\').replace(/\//g, '\\');

function workspaceMap(sumDb) {
  const m = new Map();
  if (!fs.existsSync(sumDb)) return m;
  const db = new DatabaseSync(sumDb);
  try {
    for (const r of db.prepare('select conversation_id, workspace_uris from conversation_summaries').all()) {
      let uris = [];
      try { uris = JSON.parse(r.workspace_uris || '[]'); } catch {}
      m.set(r.conversation_id, uris.map((u) => pathKey(decodeURIComponent(String(u).replace(/^file:\/\/\//, '')))));
    }
  } finally { db.close(); }
  return m;
}

export function stage(run, cfg, { repos, convs, maxConvs = Infinity, log = console.log }) {
  const stageDir = path.join(run.dir, 'stage'), scanDir = path.join(run.dir, 'stage-scan');
  assertOwned(run, stageDir); assertOwned(run, scanDir);
  const targets = repos.map((k) => pathKey(cfg.sources[k].path));
  const only = convs ? new Set(convs) : null;
  const summary = { sources: {}, selected: [] };
  for (const src of cfg.agyRoots) {
    const out = path.join(stageDir, src.name), scan = path.join(scanDir, src.name);
    fs.mkdirSync(out, { recursive: true }); fs.mkdirSync(scan, { recursive: true });
    const st = { transcriptsScanned: 0, scanBytes: 0, selected: 0, dbBytes: 0, stepFiles: 0, noDb: 0 };
    copyDb(path.join(src.root, 'conversation_summaries.db'), path.join(out, 'conversation_summaries.db'));
    const ws = workspaceMap(path.join(out, 'conversation_summaries.db'));
    const brain = path.join(src.root, 'brain');
    const cids = fs.existsSync(brain) ? fs.readdirSync(brain).filter((c) => CID.test(c) && (!only || only.has(c))).sort() : [];
    for (const cid of cids) {
      if (st.selected >= maxConvs) break;
      const scanFile = path.join(scan, cid + '.jsonl');
      const n = copyIf(path.join(brain, cid, ...TRANSCRIPT), scanFile);
      if (!n) continue;
      st.transcriptsScanned++; st.scanBytes += n;
      const text = textKey(fs.readFileSync(scanFile, 'utf8'));
      const hit = targets.some((t) => text.includes(t)) || (ws.get(cid) || []).some((w) => targets.some((t) => w === t || w.startsWith(t + '\\')));
      fs.rmSync(scanFile);
      if (!hit) continue;
      // 选中：复制 transcript、steps/<n>/output.txt、会话库
      const gen = path.join(brain, cid, '.system_generated');
      copyIf(path.join(gen, 'logs', 'transcript_full.jsonl'), path.join(out, 'brain', cid, ...TRANSCRIPT));
      const stepsDir = path.join(gen, 'steps');
      if (fs.existsSync(stepsDir)) {
        for (const s of fs.readdirSync(stepsDir)) {
          if (!/^\d+$/.test(s)) continue;
          if (copyIf(path.join(stepsDir, s, 'output.txt'), path.join(out, 'brain', cid, '.system_generated', 'steps', s, 'output.txt'))) st.stepFiles++;
        }
      }
      const b = copyDb(path.join(src.root, 'conversations', cid + '.db'), path.join(out, 'conversations', cid + '.db'));
      if (!b) st.noDb++;
      st.dbBytes += b; st.selected++;
      summary.selected.push(`${src.name}/${cid}`);
    }
    summary.sources[src.name] = st;
    log(`暂存 ${src.name}：扫描 transcript ${st.transcriptsScanned} 个（${(st.scanBytes / 2 ** 20).toFixed(1)} MiB），选中 ${st.selected}，会话库 ${(st.dbBytes / 2 ** 20).toFixed(1)} MiB，output.txt ${st.stepFiles} 个，缺会话库 ${st.noDb}`);
  }
  assertOwned(run, scanDir);
  fs.rmSync(scanDir, { recursive: true });
  return summary;
}
