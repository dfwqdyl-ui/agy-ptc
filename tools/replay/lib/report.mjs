// 单次运行的报告：构建、副本、计数、问题类型、各链第一个分叉点、originals-check。不含命令原文。
import fs from 'node:fs';
import path from 'node:path';
import { classifyRun } from './classify.mjs';

const SEVERE = ['hang', 'run_hang', 'residue', 'port_not_released', 'oversize', 'timeout_mismatch', 'error', 'run_error', 'no_side', 'exit_mismatch',
  'run_exit_mismatch', 'fffd_new', 'state_diverged', 'trunc_marker_malformed', 'trunc_total_mismatch', 'trunc_lines_mismatch', 'spill_size_mismatch',
  'spill_missing', 'spill_outside', 'trunc_missing', 'stdout_mismatch', 'run_output_mismatch', 'stderr_mismatch'];

export function writeReport(runDir) {
  const j = (f) => (fs.existsSync(path.join(runDir, f)) ? JSON.parse(fs.readFileSync(path.join(runDir, f), 'utf8')) : null);
  const m = j('run.json') || {};
  const resFile = path.join(runDir, 'results.jsonl');
  const rows = fs.existsSync(resFile) ? fs.readFileSync(resFile, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l)) : [];
  const cmds = rows.filter((r) => r.type === 'cmd'), chains = rows.filter((r) => r.type === 'chain_done');
  const ran = cmds.filter((r) => !r.skipped);
  const count = (arr, f) => arr.reduce((o, x) => { const k = f(x); if (k != null) o[k] = (o[k] || 0) + 1; return o; }, {});
  const skipped = count(cmds.filter((r) => r.skipped), (r) => r.skipped);
  const kinds = {};
  for (const r of ran) for (const i of new Set(r.issues.map((x) => x.kind))) { kinds[i] = kinds[i] || { all: 0, before: 0 }; kinds[i].all++; if (!r.afterDivergence) kinds[i].before++; }
  const L = [`# 回放报告 ${m.runId || path.basename(runDir)}`, ''];
  L.push('## 构建', '');
  if (m.build) {
    L.push(`- exe：\`${m.build.exe.src}\` SHA-256 ${m.build.exe.sha256}${m.build.exe.endSha256 ? `（结束时 ${m.build.exe.endSha256 === m.build.exe.sha256 ? '一致' : '不一致 ' + m.build.exe.endSha256}）` : ''}`);
    L.push(`- 运行时：\`${m.build.runtime.src}\` SHA-256 ${m.build.runtime.sha256}，首行 \`${m.build.runtime.header}\`${m.build.runtime.endSha256 ? `（结束时 ${m.build.runtime.endSha256 === m.build.runtime.sha256 ? '一致' : '不一致 ' + m.build.runtime.endSha256}）` : ''}`);
    L.push(`- 构建对应的 commit：${m.build.commit}`);
  }
  if (m.copies) {
    L.push('', '## 副本', '');
    for (const [k, v] of Object.entries(m.copies)) L.push(`- ${k}：HEAD ${v.head.slice(0, 12)}（原仓库 ${v.origHead.slice(0, 12)}）`);
  }
  if (m.extract) L.push('', '## 提取', '', '```', JSON.stringify(m.extract, null, 1), '```');
  L.push('', '## 计数', '', `- 命令记录 ${cmds.length}，执行 ${ran.length}，跳过 ${cmds.length - ran.length}；完成的链 ${chains.length}`);
  L.push(`- 跳过原因：${Object.entries(skipped).map(([k, v]) => `${k} ${v}`).join('，') || '无'}`);
  L.push(`- 有 run 腿的命令 ${ran.filter((r) => r.run).length}`);
  L.push('', '## 问题类型（每条命令计一次；括号内为分叉前）', '', '| 类型 | 条数 | 分叉前 |', '|---|---|---|');
  for (const [k, v] of Object.entries(kinds).sort((a, b) => (SEVERE.indexOf(a[0]) + 1 || 99) - (SEVERE.indexOf(b[0]) + 1 || 99))) L.push(`| ${k} | ${v.all} | ${v.before} |`);
  if (cmds.length && fs.existsSync(path.join(runDir, 'plan.json'))) {
    const c = classifyRun(runDir);
    L.push('', '## 问题归类（规则见 lib/classify.mjs）', '', '| 归类 | 理由 | 条数 |', '|---|---|---|');
    for (const [k, v] of Object.entries(c.reasons).sort((a, b) => b[1] - a[1])) { const [b, w] = k.split('｜'); L.push(`| ${b} | ${w} | ${v} |`); }
    const focus = c.items.filter((x) => x.bucket === '疑似 bug' || x.bucket === '待人工');
    if (focus.length) {
      L.push('', '需要看的条目（疑似 bug / 待人工）：', '', '| 仓库 | 会话 | 序号 | uid | 类型 | 归类 | 理由 |', '|---|---|---|---|---|---|---|');
      for (const x of focus.slice(0, 200)) L.push(`| ${x.repo} | ${x.conv.slice(0, 8)} | ${x.idx} | ${x.uid} | ${x.kind} | ${x.bucket} | ${x.why} |`);
    }
  }
  L.push('', '## 各链第一个分叉点', '', '| 仓库 | 会话 | 条数 | 第一个分叉 | 类型 |', '|---|---|---|---|---|');
  for (const c of chains) L.push(`| ${c.repo} | ${c.conv.slice(0, 8)} | ${c.n} | ${c.firstDivergence ? `#${c.firstDivergence.idx}（step ${c.firstDivergence.step}）` : '无'} | ${c.firstDivergence ? c.firstDivergence.kinds.join(',') : ''} |`);
  L.push('', '## originals-check', '');
  if (m.originals) {
    L.push(`- BEFORE ${m.originals.before}，AFTER ${m.originals.after || '未执行'}`);
    L.push(m.originals.changes?.length ? `- **有变化**：\n${m.originals.changes.map((c) => `  - ${c.repo}：${c.changes.join('；')}`).join('\n')}` : '- 前后指纹一致');
  }
  L.push('', '说明：originals-check 只是事后证据；Low IL 不限制读取和网络连接（网络由代理黑洞和 git 协议禁用兜底）。');
  fs.writeFileSync(path.join(runDir, 'report.md'), L.join('\n') + '\n');
  return path.join(runDir, 'report.md');
}
