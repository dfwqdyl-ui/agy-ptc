#!/usr/bin/env node
// 历史命令回放（本地层）入口。用法见 README.md。
//   node tools/replay/replay.mjs all --exe <agy-ptc.exe> --runtime <agy-ptc-runtime.cjs> --commit <sha> --repos <key,...> [选项]
//   node tools/replay/replay.mjs selftest --exe ... --runtime ... --commit ...
//   node tools/replay/replay.mjs originals-check [--out f.json] [--against before.json] [--deep]
//   node tools/replay/replay.mjs compare --old <results.jsonl> --new <results.jsonl> --out-dir <目录> [--old-plan f] [--new-plan f] [--repos k,..] [--fixmap f]
//   node tools/replay/replay.mjs report --run <运行目录>
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { loadConfig } from './lib/config.mjs';
import { createRunDir, openRunDir, assertOwned, within } from './lib/guard.mjs';
import { buildLowil, minimalEnv, whichExe, LowGit, ProcSnap } from './lib/proc.mjs';
import { snapshot, diffSnapshots, formatSnapshot } from './lib/originals.mjs';
import { stage } from './lib/stage.mjs';
import { setupCopies, markLow } from './lib/copies.mjs';
import { runPlan } from './lib/runner.mjs';
import { pinBuild, verifyBuild } from './lib/build.mjs';
import { selftest } from './lib/selftest.mjs';
import { writeReport } from './lib/report.mjs';
import { compareRuns, compareMarkdown } from './lib/compare.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const argv = process.argv.slice(2);
const cmd = argv[0];
const opt = (k, d) => { const i = argv.indexOf(k); return i >= 0 ? argv[i + 1] : d; };
const flag = (k) => argv.includes(k);
const list = (k) => (opt(k) ? opt(k).split(',').filter(Boolean) : null);
const log = (...a) => console.log(...a);
const loud = (msg) => console.error(`\n${'!'.repeat(72)}\n!! ${msg}\n${'!'.repeat(72)}\n`);

const cfgFile = () => opt('--config', path.join(HERE, 'local.config.json'));
const originalsOf = (cfg) => [...new Set([...Object.values(cfg.sources).map((s) => s.path), ...cfg.protected])];

// 输出路径不得落进只读路径
function assertWritableOut(cfg, p) {
  for (const r of [...originalsOf(cfg), ...cfg.agyRoots.map((a) => a.root)]) if (within(p, r)) throw new Error(`输出路径位于只读路径内：${p}`);
}

function python(cfg, script, args) {
  const r = spawnSync(cfg.python, ['-I', '-B', '-X', 'utf8', path.join(HERE, 'py', script), ...args], { encoding: 'utf8', windowsHide: true, maxBuffer: 64 << 20 });
  if (r.status !== 0) throw new Error(`${script} 失败（${r.status}）：${(r.stderr || '').slice(-2000)}`);
  return r.stdout;
}

// 运行目录骨架：low\（Low 标签：agy-ptc 临时根、side 文件、TEMP）；其余保持 Medium
function prepare(run, cfg) {
  const low = path.join(run.dir, 'low');
  fs.mkdirSync(low);
  markLow(run, low);
  const dirs = { low, agyTmp: path.join(low, 'agy-tmp'), side: path.join(low, 'side'), tmp: path.join(low, 'tmp'), hooks: path.join(run.dir, 'empty-hooks') };
  for (const d of [dirs.agyTmp, dirs.side, dirs.tmp, dirs.hooks]) { assertOwned(run, d); fs.mkdirSync(d); }
  dirs.spill = path.join(dirs.agyTmp, 'spill');
  return dirs;
}

async function doSelftest(run, cfg, build, dirs, lowil) {
  const baseEnv = minimalEnv(cfg.envPassthrough, dirs.tmp, { AGY_PTC_RUNTIME: build.runtime.path, AGY_PTC_TEST_TEMP_DIR: dirs.agyTmp });
  return selftest({ run, cfg, lowil, exe: build.exe.path, baseEnv, lowDir: dirs.low, spillDir: dirs.spill, log });
}

function extract(run, cfg, repos, manifest) {
  const stageDir = path.join(run.dir, 'stage');
  const st = stage(run, cfg, { repos, convs: list('--convs'), maxConvs: +opt('--max-convs', Infinity), log });
  const names = cfg.agyRoots.map((a) => a.name).join(',');
  const corpus = path.join(run.dir, 'corpus.jsonl'), unique = path.join(run.dir, 'unique.jsonl'), planFile = path.join(run.dir, 'plan.json');
  log(python(cfg, 'extract.py', [stageDir, corpus, path.join(run.dir, 'extract-stats.json'), names]).trim().split('\n').slice(-12).join('\n'));
  // 断言：每个选中的会话都有会话库副本，且确实有记录从副本里拿到了 cwd 和退出码（不是回退到工作区猜测或 transcript 文本）
  const stats = JSON.parse(fs.readFileSync(path.join(run.dir, 'extract-stats.json'), 'utf8'));
  const noDb = Object.entries(stats).filter(([k]) => /\|no_db$/.test(k)).reduce((a, [, v]) => a + v, 0);
  const recs = fs.readFileSync(corpus, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l));
  const fromDb = recs.filter((r) => r.pair === 'db_match' && r.cwd_source === 'db' && r.exit_code !== null && r.exit_code !== undefined).length;
  manifest.extract = { selected: st.selected.length, stage: st.sources, records: recs.length, dbMatchWithCwdAndExit: fromDb, noDb };
  log(`提取：记录 ${recs.length}，从会话库副本拿到 cwd+退出码 ${fromDb}，缺会话库 ${noDb}`);
  if (noDb > 0) throw new Error(`有 ${noDb} 个会话没有会话库副本，提取结果会回退到猜测，停止`);
  if (fromDb === 0) throw new Error('没有任何记录从会话库副本拿到 cwd 和退出码，停止');
  log(python(cfg, 'classify.py', [corpus, unique]).trim());
  const params = path.join(run.dir, 'plan-params.json');
  fs.writeFileSync(params, JSON.stringify({ repos: Object.fromEntries(Object.entries(cfg.sources).map(([k, s]) => [k, s.path])),
    skipPathPrefixes: cfg.planSkipPathPrefixes || [], allowPathPrefixes: cfg.planAllowPathPrefixes || [], home: os.homedir() }));
  log(python(cfg, 'plan.py', [corpus, unique, params, planFile]).trim());
  // 暂存的会话副本含原始对话，用完即删（只删本次运行自己的目录）
  if (!flag('--keep-stage')) { assertOwned(run, stageDir); fs.rmSync(stageDir, { recursive: true }); }
}

async function all() {
  const cfg = loadConfig(cfgFile());
  const repos = list('--repos');
  if (!repos) throw new Error('必须用 --repos 指定要回放的源仓库键');
  for (const k of repos) if (!cfg.sources[k]) throw new Error(`配置里没有源仓库 ${k}`);
  const pins = Object.fromEntries((list('--pin') || []).map((x) => x.split('=')));
  const run = createRunDir(cfg.workRoot, 'run');
  log(`运行目录：${run.dir}`);
  const manifest = { runId: run.id, startedAt: new Date().toISOString(), argv, repos };
  const save = () => fs.writeFileSync(path.join(run.dir, 'run.json'), JSON.stringify(manifest, null, 1));
  const dirs = prepare(run, cfg);
  manifest.build = pinBuild(run, { exe: opt('--exe'), runtime: opt('--runtime'), commit: opt('--commit') });
  const lowil = buildLowil(cfg.workRoot);
  save();
  // 1. selftest：不通过就不开跑
  log('== 1. selftest');
  if (!(await doSelftest(run, cfg, manifest.build, dirs, lowil))) { manifest.result = 'selftest 失败，未开跑'; save(); loud('SELFTEST 未通过，停止'); return 2; }
  // 2. originals-check BEFORE
  log('== 2. originals-check BEFORE');
  const deep = flag('--deep');
  const before = snapshot(originalsOf(cfg), { deep });
  fs.writeFileSync(path.join(run.dir, 'originals-before.json'), JSON.stringify(before, null, 1));
  log(formatSnapshot(before));
  manifest.originals = { before: before.at };
  const unreadable = before.repos.filter((r) => r.error);
  if (unreadable.length) {
    manifest.result = 'originals-check BEFORE 取不到指纹，未开跑'; save();
    loud(`以下仓库取不到指纹，拒绝开跑：\n${unreadable.map((r) => `!! ${r.repo}：${r.error}`).join('\n')}`);
    return 3;
  }
  let code = 0;
  let snap;
  try {
    // 3. 提取（或复用固定计划）
    if (opt('--plan')) {
      log('== 3. 复用固定计划');
      fs.copyFileSync(opt('--plan'), path.join(run.dir, 'plan.json'));
      fs.copyFileSync(opt('--unique'), path.join(run.dir, 'unique.jsonl'));
    } else {
      log('== 3. 从会话库副本提取');
      extract(run, cfg, repos, manifest);
    }
    save();
    const plan = JSON.parse(fs.readFileSync(path.join(run.dir, 'plan.json'), 'utf8'));
    const argvByUid = new Map();
    for (const l of fs.readFileSync(path.join(run.dir, 'unique.jsonl'), 'utf8').split('\n')) { if (!l) continue; const u = JSON.parse(l); if (u.argv) argvByUid.set(u.id, u.argv); }
    for (const k of repos) log(`计划 ${k}：链 ${plan.chains.filter((c) => c.repo === k).length}，命令 ${plan.chains.filter((c) => c.repo === k).reduce((a, c) => a + c.cmds.length, 0)}，可回放 ${plan.chains.filter((c) => c.repo === k).reduce((a, c) => a + c.cmds.filter((x) => !x.skip).length, 0)}`);
    // 4. 建副本
    log('== 4. 建副本');
    manifest.copies = setupCopies(run, cfg, repos, { pins, log });
    save();
    // 5. A/B 回放
    log('== 5. A/B 回放');
    const baseEnv = minimalEnv(cfg.envPassthrough, dirs.tmp, { AGY_PTC_RUNTIME: manifest.build.runtime.path, AGY_PTC_TEST_TEMP_DIR: dirs.agyTmp });
    const lowGit = new LowGit(lowil, whichExe('git'), baseEnv, dirs.hooks);
    snap = new ProcSnap(cfg.pwsh).start();
    await runPlan({ run, cfg, plan, copies: manifest.copies, argvByUid, lowil, exe: manifest.build.exe.path, baseEnv, lowGit, snap,
      outFile: path.join(run.dir, 'results.jsonl'), rawFile: path.join(run.dir, 'raw.jsonl'), sideDir: dirs.side, spillDir: dirs.spill,
      maxMinutes: opt('--max-minutes') ? +opt('--max-minutes') : undefined, maxChainsPerRepo: opt('--max-chains-per-repo') ? +opt('--max-chains-per-repo') : undefined, log });
    // 6. 报告
    log('== 6. 报告');
    save();
    log(writeReport(run.dir));
  } catch (e) {
    code = 1;
    manifest.error = String(e.stack || e);
    loud(`运行出错：${e.message}`);
  } finally {
    if (snap) snap.stop();
    // 7. originals-check AFTER（失败路径也执行）
    log('== 7. originals-check AFTER');
    const after = snapshot(originalsOf(cfg), { deep });
    fs.writeFileSync(path.join(run.dir, 'originals-after.json'), JSON.stringify(after, null, 1));
    log(formatSnapshot(after));
    const changes = diffSnapshots(before, after);
    manifest.originals.after = after.at;
    manifest.originals.changes = changes;
    if (changes.length) {
      code = 3;
      loud(`原仓库指纹在运行前后不一致！\n${changes.map((c) => `!! ${c.repo}\n${c.changes.map((x) => '!!   ' + x).join('\n')}`).join('\n')}`);
    } else log('originals-check：前后指纹一致');
    if (!verifyBuild(manifest.build)) { code = code || 4; loud('运行结束时构建副本的 SHA-256 变了'); }
    manifest.finishedAt = new Date().toISOString();
    manifest.exitCode = code;
    save();
    writeReport(run.dir);
  }
  return code;
}

async function main() {
  if (cmd === 'all') return all();
  if (cmd === 'selftest') {
    const cfg = loadConfig(cfgFile());
    const run = createRunDir(cfg.workRoot, 'selftest');
    log(`运行目录：${run.dir}`);
    const dirs = prepare(run, cfg);
    const build = pinBuild(run, { exe: opt('--exe'), runtime: opt('--runtime'), commit: opt('--commit') });
    return (await doSelftest(run, cfg, build, dirs, buildLowil(cfg.workRoot))) ? 0 : 2;
  }
  if (cmd === 'originals-check') {
    const cfg = loadConfig(cfgFile());
    const s = snapshot(originalsOf(cfg), { deep: flag('--deep') });
    log(formatSnapshot(s));
    if (opt('--out')) { assertWritableOut(cfg, opt('--out')); fs.writeFileSync(opt('--out'), JSON.stringify(s, null, 1)); }
    if (opt('--against')) {
      const changes = diffSnapshots(JSON.parse(fs.readFileSync(opt('--against'), 'utf8')), s);
      if (changes.length) { loud(`原仓库指纹不一致：${JSON.stringify(changes)}`); return 3; }
      log('与基准一致');
    }
    return 0;
  }
  if (cmd === 'compare') {
    const out = opt('--out-dir');
    if (!out || !opt('--old') || !opt('--new')) throw new Error('compare 需要 --old、--new、--out-dir');
    if (fs.existsSync(cfgFile())) assertWritableOut(loadConfig(cfgFile()), out);
    fs.mkdirSync(out, { recursive: true });
    const fixMap = opt('--fixmap') ? JSON.parse(fs.readFileSync(opt('--fixmap'), 'utf8')) : [];
    const r = compareRuns({ oldResults: opt('--old'), newResults: opt('--new'), oldPlan: opt('--old-plan'), newPlan: opt('--new-plan'), repos: list('--repos'), fixMap });
    fs.writeFileSync(path.join(out, 'compare.json'), JSON.stringify(r, null, 1));
    fs.writeFileSync(path.join(out, 'compare.md'), compareMarkdown(r));
    log(JSON.stringify({ nOld: r.nOld, nNew: r.nNew, paired: r.paired, counts: r.counts, special: r.specialCounts }, null, 1));
    return 0;
  }
  if (cmd === 'report') { log(writeReport(openRunDir(opt('--run')).dir)); return 0; }
  console.error('子命令：all | selftest | originals-check | compare | report（见 README.md）');
  return 64;
}

main().then((c) => { process.exitCode = c; }, (e) => { console.error(e.stack || e); process.exitCode = 1; });
