// 回归配对：两次运行（旧构建 vs 新构建）按 (仓库, 会话, 链内序号, 执行腿) 配对，不按 uid（同一 uid 会出现在多个链位置）。
// 执行腿：B = run_code + pwsh()，run = run 工具 argv 直启。
// 配对前先核对两份计划在同一 (仓库, 会话, 序号) 上的 step 和 cmd_hash；不一致的单列，不进变化分类。
// 单列：只在一侧出现、任一侧被跳过、任一侧位于分叉之后、结果文件内键重复、计划不一致。
import fs from 'node:fs';

const readJsonl = (f) => fs.readFileSync(f, 'utf8').split('\n').filter((l) => l.trim()).map((l) => JSON.parse(l));
const keyOf = (r) => `${r.repo}\u0000${r.conv}\u0000${r.idx}`;
const showKey = (k) => { const [repo, conv, idx] = k.split('\u0000'); return { repo, conv, idx: +idx }; };

function loadResults(file, repos) {
  const map = new Map(), dups = [];
  for (const r of readJsonl(file)) {
    if (r.type !== 'cmd' || (repos && !repos.has(r.repo))) continue;
    const k = keyOf(r);
    if (map.has(k)) dups.push(showKey(k)); else map.set(k, r);
  }
  return { map, dups };
}
function planIndex(file) {
  if (!file) return null;
  const p = JSON.parse(fs.readFileSync(file, 'utf8'));
  const m = new Map();
  for (const ch of p.chains) ch.cmds.forEach((c, i) => m.set(`${ch.repo}\u0000${ch.conv}\u0000${i + 1}`, { step: c.step, cmd_hash: c.cmd_hash, uid: c.uid }));
  return m;
}

const DRIFTY = /order_only|volatile_only/;
// 检测规则版本 2 新增的类型：只有两侧记录都带 checks>=2 时才参与比较，否则旧记录天然没有它们，会被误判为回归
const V2_KINDS = /whitespace_only|run_output_window_mismatch/;
const errOf = (r) => r.issues.find((i) => i.kind === 'error')?.detail?.slice(0, 120) ?? null;
function rel(r, leg, v2) {
  const ks = new Set();
  for (const { kind: k } of r.issues) {
    if (DRIFTY.test(k) || (!v2 && V2_KINDS.test(k))) continue;
    if (leg === 'run' && k.startsWith('run_')) ks.add(k);
    if (leg === 'B' && !k.startsWith('run_') && k !== 'state_diverged') ks.add(k);
  }
  return ks;
}
function legView(r, leg) {
  if (leg === 'B') {
    const b = r.B || {};
    return { code: b.code ?? null, timedOut: !!b.timedOut, isError: b.isError ?? null, out: b.outBytes ?? null, err: b.errBytes ?? null, text: b.textBytes ?? null, trunc: !!b.truncated, error: errOf(r) };
  }
  const x = r.run || {};
  return { exit: x.exit ?? null, text: x.textBytes ?? null, error: x.error ?? null };
}
const aView = (r) => { const a = r.A || {}; return { code: a.code ?? null, timedOut: !!a.timedOut, out: a.outBytes ?? null, err: a.errBytes ?? null }; };
const diff = (a, b) => [...a].filter((x) => !b.has(x));

// fixMap：[issue kind 片段, 说明]，命中“消失的差异”时归为“修复带来的预期变化”
export function compareRuns({ oldResults, newResults, oldPlan, newPlan, repos, fixMap = [] }) {
  const repoSet = repos ? new Set(repos) : null;
  const O = loadResults(oldResults, repoSet), N = loadResults(newResults, repoSet);
  const po = planIndex(oldPlan), pn = planIndex(newPlan);
  const cats = {}, items = [];
  const special = { one_side: [], skipped: [], after_div: [], dup_key: [...O.dups.map((k) => ({ ...k, file: 'old' })), ...N.dups.map((k) => ({ ...k, file: 'new' }))], plan_mismatch: [] };
  const bump = (c) => { cats[c] = (cats[c] || 0) + 1; };
  let paired = 0;
  for (const k of [...new Set([...O.map.keys(), ...N.map.keys()])].sort()) {
    const o = O.map.get(k), n = N.map.get(k);
    if (!o || !n) { special.one_side.push({ ...showKey(k), side: o ? 'old' : 'new' }); continue; }
    // 计划一致性：优先用两份计划核对 step + cmd_hash；没有计划时退回比较记录里的 step + uid
    const a = po?.get(k), b = pn?.get(k);
    const mism = (a && b) ? (a.step !== b.step || a.cmd_hash !== b.cmd_hash) : (o.step !== n.step || o.uid !== n.uid);
    if (mism) { special.plan_mismatch.push({ ...showKey(k), old: a || { step: o.step, uid: o.uid }, new: b || { step: n.step, uid: n.uid } }); continue; }
    paired++;
    if (o.skipped || n.skipped) {
      if (o.skipped !== n.skipped) special.skipped.push({ ...showKey(k), old: o.skipped ?? null, new: n.skipped ?? null });
      bump(o.skipped === n.skipped ? '跳过（两侧相同原因）' : '跳过（原因不同）');
      continue;
    }
    const after = !!(o.afterDivergence || n.afterDivergence);
    for (const leg of ['B', 'run']) {
      if (leg === 'run' && !(o.run || n.run)) continue;
      const v2 = (o.checks || 1) >= 2 && (n.checks || 1) >= 2;
      const ov = legView(o, leg), nv = legView(n, leg), orl = rel(o, leg, v2), nrl = rel(n, leg, v2), aov = aView(o), anv = aView(n);
      const aChanged = aov.code !== anv.code || aov.timedOut !== anv.timedOut || (aov.out || 0) + (aov.err || 0) !== (anv.out || 0) + (anv.err || 0);
      const changed = Object.keys(ov).filter((f) => ov[f] !== nv[f]);
      const gone = diff(orl, nrl), came = diff(nrl, orl);
      if (!changed.length && !gone.length && !came.length) { bump('无变化'); continue; }
      let cat, why;
      const fix = fixMap.find(([crit]) => gone.some((g) => g.includes(crit)) || (leg === 'run' && came.some((g) => g.includes(crit))));
      // 检测规则收紧（分段 sortedEq、vol 加 \b）会把旧记录的 order_only/volatile_only 变成 mismatch，这不是构建回归
      const ruleShift = (o.checks || 1) !== (n.checks || 1) && came.length && came.every((x) => /^(stdout|stderr|run_output)_mismatch$/.test(x)
        && o.issues.some((i) => i.kind === x.replace('mismatch', 'order_only') || i.kind === x.replace('mismatch', 'volatile_only')));
      if (fix) [cat, why] = ['修复带来的预期变化', fix[1]];
      else if (ruleShift) [cat, why] = ['检测规则变化', '旧记录同一路流是 order_only/volatile_only，新检测规则判为 mismatch'];
      else if (leg === 'B' && ov.trunc !== nv.trunc) [cat, why] = ['未知', '是否截断发生变化'];
      else if (!came.length && gone.length) [cat, why] = aChanged ? ['漂移', '旧差异消失，A 侧也变了'] : ['未知', '与 A 的差异消失，但对不上修复清单'];
      else if (came.length) [cat, why] = aChanged ? ['漂移', 'A 侧同时变化'] : ['回归', '新构建与 A 出现新差异：' + came.sort().join(',')];
      else {
        const dA = ((anv.out || 0) + (anv.err || 0)) - ((aov.out || 0) + (aov.err || 0));
        const dB = leg === 'B' ? ((nv.out || 0) + (nv.err || 0)) - ((ov.out || 0) + (ov.err || 0)) : (nv.text || 0) - (ov.text || 0);
        const codeOld = leg === 'B' ? ov.code : ov.exit, codeNew = leg === 'B' ? nv.code : nv.exit;
        if (aChanged && !nrl.size && aov.code === codeOld && anv.code === codeNew && changed.every((f) => ['code', 'exit', 'out', 'err', 'text', 'trunc'].includes(f))) [cat, why] = ['漂移', `A 侧同样变化（退出码 ${aov.code}→${anv.code}），新构建与 A 仍一致`];
        else if (aChanged && changed.every((f) => ['out', 'err', 'text', 'trunc'].includes(f))) [cat, why] = ['漂移', `A、B 两侧输出量同向变化（A ${dA >= 0 ? '+' : ''}${dA} / B ${dB >= 0 ? '+' : ''}${dB} 字节）`];
        else if (changed.every((f) => ['out', 'err', 'text'].includes(f)) && !orl.size) [cat, why] = ['漂移', '输出量变化但与 A 仍一致'];
        else [cat, why] = ['未知', '字段变化：' + changed.join(',')];
      }
      bump(cat + (after ? '（分叉后）' : ''));
      items.push({ ...showKey(k), leg, uid: n.uid, after, cat, why, changed, old: ov, new: nv, oldA: aov, newA: anv, relOld: [...orl].sort(), relNew: [...nrl].sort() });
      if (after) special.after_div.push({ ...showKey(k), leg, cat });
    }
  }
  return { key: '(仓库, 会话, 链内序号, 执行腿)', nOld: O.map.size, nNew: N.map.size, paired, counts: cats,
    specialCounts: Object.fromEntries(Object.entries(special).map(([k, v]) => [k, v.length])), special, items };
}

export function compareMarkdown(r, title = '回归配对') {
  const L = [`# ${title}`, '', `配对键：${r.key}。旧记录 ${r.nOld} 条，新记录 ${r.nNew} 条，配对成功 ${r.paired} 条。`, '', '## 变化分类', '', '| 分类 | 数量 |', '|---|---|'];
  for (const [k, v] of Object.entries(r.counts).sort((a, b) => b[1] - a[1])) L.push(`| ${k} | ${v} |`);
  L.push('', '## 单列', '', '| 类别 | 数量 |', '|---|---|');
  const names = { one_side: '只在一侧出现', skipped: '跳过原因不同', after_div: '位于分叉之后', dup_key: '结果文件内键重复', plan_mismatch: '计划不一致（step 或 cmd_hash 不同）' };
  for (const [k, v] of Object.entries(r.specialCounts)) L.push(`| ${names[k] || k} | ${v} |`);
  if (r.items.length) {
    L.push('', '## 变化明细', '', '| 仓库 | 会话 | 序号 | 腿 | 分类 | 理由 | 变化字段 |', '|---|---|---|---|---|---|---|');
    for (const i of r.items) L.push(`| ${i.repo} | ${i.conv.slice(0, 8)} | ${i.idx} | ${i.leg} | ${i.cat}${i.after ? '（分叉后）' : ''} | ${i.why} | ${i.changed.join(',')} |`);
  }
  return L.join('\n') + '\n';
}
