// 问题归类：把每条记录的每个 issue 归入 漂移 / 预期差异 / 分叉后连带 / 疑似 bug / 待人工 / 其他。
// 由旧的 sandbox_analyze.py 移植，并按审核清单（audit.md 第五节 1–11 条）收紧：
// - 判漂移要看两侧全文（raw.jsonl 的 norm 字段），所有差异行都能被同一类易变模式解释才算；没有全文时只看摘录，并在理由里注明；
// - 测试/构建、进程视图、rg 顺序三类规则不再只按整条命令文本匹配；MSYS/LINK 规则要求两侧都出现失败信息；
// - 超长脚本规则只覆盖 error 和 no_side；ParserError 归预期差异（spec 已记录局限）；run_exit_mismatch 要求 run 输出无差异。
import fs from 'node:fs';
import path from 'node:path';
import { vol } from './runner.mjs';

const STATEFUL = new Set(['state_diverged', 'exit_mismatch', 'timeout_mismatch', 'error', 'hang', 'no_side']);
const SUSPECT = new Set(['hang', 'run_hang', 'residue', 'port_not_released', 'oversize', 'error', 'run_error', 'trunc_marker_malformed', 'no_side', 'fffd_new',
  'timeout_mismatch', 'exit_mismatch', 'stdout_mismatch', 'stderr_mismatch', 'state_diverged', 'run_exit_mismatch', 'run_output_mismatch',
  'run_output_window_mismatch', 'trunc_total_mismatch', 'trunc_lines_mismatch', 'spill_size_mismatch', 'spill_missing', 'spill_outside', 'trunc_missing']);
const BUGGY = new Set(['hang', 'run_hang', 'residue', 'port_not_released', 'oversize', 'trunc_marker_malformed', 'fffd_new', 'error', 'run_error', 'no_side', 'spill_outside']);
const MISMATCH = new Set(['stdout_mismatch', 'stderr_mismatch', 'exit_mismatch', 'state_diverged', 'run_output_mismatch', 'run_exit_mismatch', 'fffd_new']);

// 进程视图命令：不再用宽泛的 \bps\b，只认语句开头的 ps
const PROC_VIEW = /(get-process|get-ciminstance|win32_process|tasklist|get-nettcpconnection|netstat|get-wmiobject|(^|[;|(]\s*)ps\b)/i;
const PROC_LINE = /\b(pwsh|node|agy-ptc|lowil)(\.exe)?\b|ProcessName|NPM\(K\)|OwningProcess/i;
const TESTY = /(vitest|tsx\s+--test|\bjest\b|cargo\s+(test|build|check|clippy)|pytest|\b(npm|pnpm|yarn)\s+(run\s+)?(test|build|tauri|check|lint|typecheck)|node\s+--test|playwright|tsc\b)/i;
// rg 多线程输出顺序只有在“截取前/后 N 行”时才会让行集合不同
const RG = /\b(rg|ripgrep)\b/i;
const CUT = /select-object\s+-(first|last)\b|\|\s*head\b|\s-m\s?\d|--max-count/i;
const MSYS_FAIL = /NtCreateDirectoryObject|\[main\] \S+ \(\d+\)|fatal error - /;
const LINK_FAIL = /LINK : fatal|MSVC/;

// 抹平易变内容：耗时、时间戳、PID、线程号、日期、随机临时名、长十六进制串
const scrub = (s) => vol(s)
  .replace(/thread '([^']*)' \(\d+\)/g, "thread '$1' (<TID>)").replace(/\(node:\d+\)/g, '(node:<PID>)').replace(/\[main\] (\S+) \(\d+\)/g, '[main] $1 (<PID>)')
  .replace(/\b(bash|sh) \(\d+\)/g, '$1 (<PID>)').replace(/\b(ppid=\s*|_pid=)\d+/g, '$1<PID>')
  .replace(/\d{4}\/\d{1,2}\/\d{1,2}\s+\d{1,2}:\d{2}(:\d{2})?/g, '<DATE>').replace(/[A-Za-z]:\\tmp\\[\w.-]+/gi, '<TMP>')
  .replace(/\b[\w-]*(tmp|temp|probe)[\w-]*[0-9a-f]{6,}[\w-]*/gi, '<TMPNAME>').replace(/\b[0-9a-f]{12,}\b/gi, '<HEX>');

function linesDiff(a, b) {
  const cnt = new Map();
  for (const l of a.split('\n')) cnt.set(l, (cnt.get(l) || 0) + 1);
  const onlyB = [];
  for (const l of b.split('\n')) { const n = cnt.get(l) || 0; if (n) cnt.set(l, n - 1); else onlyB.push(l); }
  const onlyA = [...cnt].flatMap(([l, n]) => Array(n).fill(l));
  return { onlyA, onlyB, all: [...onlyA, ...onlyB] };
}
const multisetEq = (a, b) => a.slice().sort().join('\n') === b.slice().sort().join('\n');
const within2pct = (na, nb) => Math.abs(na - nb) <= Math.max(64, 0.02 * Math.max(na, nb));

// 取某个 issue 对应的两侧全文；没有 raw 时退回 hint 摘录
function texts(k, raw, detail) {
  const n = raw?.norm;
  if (n) {
    if (k.startsWith('stdout')) return { A: n.A_out, B: n.B_out, full: true };
    if (k.startsWith('stderr')) return { A: n.A_err, B: n.B_err, full: true };
    if (k.startsWith('run_output')) return { A: n.A_out + '\n' + n.A_err, B: n.run_text || '', full: true };
    return { A: n.A_out + '\n' + n.A_err, B: n.B_out + '\n' + n.B_err, full: true };
  }
  try { const h = JSON.parse(detail); return { A: h.A || '', B: h.B || '', full: false }; } catch { return { A: '', B: '', full: false }; }
}

export function classifyIssue(r, i, cmd, raw) {
  const k = i.kind, d = i.detail || '';
  const A = r.A || {}, B = r.B || {};
  const t = texts(k, raw, d);
  const note = t.full ? '' : '（仅首个差异摘录）';
  const D = linesDiff(t.A, t.B);
  if (/order_only|volatile_only/.test(k)) return ['漂移', '行序或耗时/时间戳不同'];
  if (/whitespace_only/.test(k)) return ['待人工', '规范化后相等，只有换行风格或首尾空白不同'];
  if (k === 'run_skipped') return ['其他', 'run 腿未执行（改写后仍引用只读路径）'];
  if (k === 'run_not_exe') return ['预期差异', 'run 工具拒绝非 .exe（.cmd/.ps1 包装或别名）'];
  if ((k === 'error' || k === 'no_side') && r.issues.some((x) => /script too long/.test(x.detail || ''))) return ['预期差异', 'pwsh() 脚本超过命令行长度上限（规格限制）'];
  const re = /^A 1 run (-?\d+)$/.exec(d);
  if (k === 'run_exit_mismatch' && re && re[1] !== '0' && !r.issues.some((x) => /^run_output_(mismatch|window_mismatch)$/.test(x.kind))) return ['预期差异', 'pwsh -Command 把原生非零退出码折成 1，run 返回原始码（run 输出无差异）'];
  if (k === 'run_output_mismatch' && /Usage of [\w.-]+\.exe/.test(d)) return ['预期差异', 'run 按给定的 argv[0] 启动（不补 .exe），程序打印的自身名字不同'];
  if (k === 'stderr_mismatch' && d.includes('catch {}') && d.includes('ParserError')) return ['预期差异', 'pwsh() 编码前导出现在 ParserError 源码摘录中（spec 已记录局限）'];
  if (d.includes('UTF8EncodingSealed')) return ['预期差异', 'pwsh() 编码前导改写了 $OutputEncoding（对象类型不同）'];
  if (MISMATCH.has(k) && k !== 'exit_mismatch' && k !== 'state_diverged' && D.all.length) {
    // 两侧都有同一类失败信息才算漂移；只有一侧出现，正是环境差异信号
    const msysA = MSYS_FAIL.test(t.A), msysB = MSYS_FAIL.test(t.B);
    if (msysA && msysB && multisetEq(D.onlyA.map(scrub), D.onlyB.map(scrub))) return ['漂移', 'Low IL 下 MSYS(bash/sh) 两侧都初始化失败，只有 PID 不同' + note];
    if (msysA !== msysB) return ['待人工', `只有 ${msysA ? 'A' : 'B'} 侧出现 MSYS 初始化失败` + note];
    const linkA = LINK_FAIL.test(t.A), linkB = LINK_FAIL.test(t.B);
    if (linkA && linkB && A.code === B.code && within2pct((A.outBytes || 0) + (A.errBytes || 0), (B.outBytes || 0) + (B.errBytes || 0))) return ['漂移', '两侧链接器都失败，信息里含随机临时路径（字节数相差不超过 2%）' + note];
    if (multisetEq(D.onlyA.map(scrub), D.onlyB.map(scrub))) {
      if (/\.(rlib|rmeta|pdb|d)\b/.test(D.all.join('\n'))) return ['漂移', '列出 cargo target 目录：抹平日期后行集合一致' + note];
      if (!TESTY.test(cmd)) return ['漂移', '全部差异行抹平耗时/PID/线程号/日期/随机临时名后一致' + note];
    }
  }
  if (k === 'state_diverged' && Math.min(A.ms || 0, B.ms || 0) > 0.85 * (r.timeout_ms || 1e12)) return ['漂移', '两侧耗时都贴近超时边界，停在不同位置'];
  if (k === 'state_diverged' && A.timedOut && B.timedOut) return ['漂移', '两侧都超时被杀，停在不同位置'];
  if (k === 'state_diverged' && TESTY.test(cmd) && A.code === B.code) return ['漂移', '测试/构建在工作区留下含随机名或时间的产物（两侧退出码一致）'];
  if ((k === 'stdout_mismatch' || k === 'stderr_mismatch') && TESTY.test(cmd) && A.code === B.code) {
    const na = (A.outBytes || 0) + (A.errBytes || 0), nb = (B.outBytes || 0) + (B.errBytes || 0);
    if (!within2pct(na, nb)) return ['待人工', `测试/构建输出字节数相差超过 2%（A ${na} / B ${nb}）`];
    if (multisetEq(D.onlyA.map(scrub), D.onlyB.map(scrub))) return ['漂移', '测试/构建输出：差异行全部可由耗时、PID、线程号、随机名、编译行序解释' + note];
    return ['待人工', '测试/构建输出有不能用易变模式解释的差异行' + note];
  }
  if (r._realAfter && MISMATCH.has(k)) return ['分叉后连带', '同链更早的命令已分叉'];
  if (k === 'timeout_mismatch' && Math.min(A.ms || 0, B.ms || 0) > 0.85 * (r.timeout_ms || 1)) return ['漂移', '两侧耗时都贴近超时边界'];
  if ((k === 'stdout_mismatch' || k === 'stderr_mismatch' || k === 'run_output_mismatch') && PROC_VIEW.test(cmd) && D.all.some((l) => PROC_LINE.test(l))) {
    return ['预期差异', '进程/端口视图：差异行是 agy-ptc 自己的 Node/pwsh 或 -Command 自身'];
  }
  if ((k === 'stdout_mismatch' || k === 'run_output_mismatch') && RG.test(cmd) && CUT.test(cmd)) {
    const la = t.A.split('\n').length, lb = t.B.split('\n').length;
    if (la === lb) return ['漂移', 'rg 多线程输出顺序 + 截取前/后 N 行（两侧行数一致）' + note];
    return ['待人工', `rg 截取输出行数不同（A ${la} / B ${lb}）` + note];
  }
  if (BUGGY.has(k)) return ['疑似 bug', k];
  if (SUSPECT.has(k)) return ['待人工', k + note];
  return ['其他', k];
}

// 对一个运行目录归类，结果写 classified.json；返回汇总
export function classifyRun(runDir) {
  const rd = (f) => fs.readFileSync(path.join(runDir, f), 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l));
  const cmds = rd('results.jsonl').filter((r) => r.type === 'cmd');
  const plan = JSON.parse(fs.readFileSync(path.join(runDir, 'plan.json'), 'utf8'));
  const cmdText = new Map(plan.chains.flatMap((c) => c.cmds.map((x, n) => [`${c.repo}|${c.conv}|${n + 1}`, x.command || ''])));
  const raws = new Map(fs.existsSync(path.join(runDir, 'raw.jsonl')) ? rd('raw.jsonl').map((x) => [`${x.repo}|${x.conv}|${x.idx}`, x]) : []);
  const bad = new Map();
  for (const r of cmds.slice().sort((a, b) => (a.repo + a.conv).localeCompare(b.repo + b.conv) || a.idx - b.idx)) {
    const key = r.repo + '|' + r.conv;
    r._realAfter = bad.get(key) || false;
    if (r.issues.some((i) => STATEFUL.has(i.kind))) bad.set(key, true);
  }
  const reasons = {}, items = [];
  for (const r of cmds) {
    if (r.skipped) continue;
    const k = `${r.repo}|${r.conv}|${r.idx}`;
    for (const i of r.issues) {
      const [bucket, why] = classifyIssue(r, i, cmdText.get(k) || '', raws.get(k));
      const rk = `${bucket}｜${why}`;
      reasons[rk] = (reasons[rk] || 0) + 1;
      items.push({ repo: r.repo, conv: r.conv, idx: r.idx, uid: r.uid, kind: i.kind, bucket, why });
    }
  }
  const out = { reasons, items };
  fs.writeFileSync(path.join(runDir, 'classified.json'), JSON.stringify(out, null, 1));
  return out;
}
