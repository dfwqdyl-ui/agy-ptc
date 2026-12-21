// 开跑前自检：护栏能拒绝、lowil 能硬失败、Low IL 写不了 Medium 目录、git 传输和网络被挡、agy-ptc 在 Low IL 下可用。
// 只用本次运行目录里新建的一次性目录模拟受保护路径，不往任何真实仓库写探针。
import fs from 'node:fs';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { assertNoReparse, assertOwned, assertSafeGitCopy, assertInSpill, GuardError } from './guard.mjs';
import { checkOverlap } from './config.mjs';
import { runLow, McpClient } from './proc.mjs';
import { decode } from './text.mjs';

export async function selftest({ run, cfg, lowil, exe, baseEnv, lowDir, spillDir, log = console.log }) {
  const dir = path.join(run.dir, 'selftest');
  assertOwned(run, dir);
  fs.mkdirSync(dir);
  const results = [];
  const check = (name, ok, detail = '') => { results.push({ name, ok: !!ok, detail: String(detail).slice(0, 400) }); log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? '：' + String(detail).slice(0, 200) : ''}`); };
  const rejects = (fn) => { try { fn(); return false; } catch (e) { return e instanceof GuardError || /拒绝|禁止/.test(e.message); } };

  // 1. 护栏（纯代码，不依赖外部环境）
  const fakeSrc = path.join(dir, 'fake-src');
  fs.mkdirSync(fakeSrc);
  const base = { sources: { x: { path: fakeSrc, deps: [] } }, protected: [], agyRoots: [], forbidDrives: [] };
  check('护栏：workRoot 落在源仓库内被拒绝', rejects(() => checkOverlap({ ...base, workRoot: path.join(fakeSrc, 'w') })));
  check('护栏：workRoot 包含源仓库被拒绝', rejects(() => checkOverlap({ ...base, workRoot: dir })));
  check('护栏：workRoot 在禁止的盘上被拒绝', rejects(() => checkOverlap({ ...base, workRoot: dir, sources: {}, forbidDrives: [dir.slice(0, 2).toLowerCase()] })));
  check('护栏：运行目录之外的目标被拒绝', rejects(() => assertOwned(run, path.join(path.dirname(run.dir), 'elsewhere'))));
  const jTarget = path.join(dir, 'protected-for-junction'), junction = path.join(dir, 'junction');
  fs.mkdirSync(jTarget);
  fs.symlinkSync(jTarget, junction, 'junction');
  check('护栏：现造的 junction 被识别为 reparse point', fs.lstatSync(junction).isSymbolicLink() && rejects(() => assertNoReparse(run.dir, path.join(junction, 'x'))));
  check('护栏：经 junction 的目标不算本次运行拥有', rejects(() => assertOwned(run, path.join(junction, 'x'))));
  const gitFile = path.join(dir, 'copy-gitfile');
  fs.mkdirSync(gitFile); fs.writeFileSync(path.join(gitFile, '.git'), 'gitdir: ' + jTarget);
  check('护栏：.git 是 gitdir 文件的副本被拒绝', rejects(() => assertSafeGitCopy(run, gitFile)));
  const alt = path.join(dir, 'copy-alternates');
  fs.mkdirSync(path.join(alt, '.git', 'objects', 'info'), { recursive: true });
  fs.writeFileSync(path.join(alt, '.git', 'config'), '[core]\n');
  fs.writeFileSync(path.join(alt, '.git', 'objects', 'info', 'alternates'), jTarget);
  check('护栏：带 alternates 的副本被拒绝', rejects(() => assertSafeGitCopy(run, alt)));
  const wt = path.join(dir, 'copy-worktree');
  fs.mkdirSync(path.join(wt, '.git'), { recursive: true });
  fs.writeFileSync(path.join(wt, '.git', 'config'), '[core]\n\tworktree = ' + jTarget.replace(/\\/g, '/') + '\n');
  check('护栏：设置 core.worktree 的副本被拒绝', rejects(() => assertSafeGitCopy(run, wt)));
  const inner = path.join(dir, 'copy-inner-junction');
  fs.mkdirSync(path.join(inner, '.git'), { recursive: true });
  fs.writeFileSync(path.join(inner, '.git', 'config'), '[core]\n');
  fs.symlinkSync(jTarget, path.join(inner, 'sub'), 'junction');
  check('护栏：工作区里有 junction 的副本被拒绝', rejects(() => assertSafeGitCopy(run, inner)));
  check('护栏：spill 目录之外的文件不许删', rejects(() => assertInSpill(run, spillDir, path.join(dir, 'x.txt'))));

  // 2. lowil 加入 Job 失败时硬失败，子进程不运行
  const lf = spawnSync(lowil, [process.env.ComSpec || 'cmd.exe', '/c', 'echo SHOULD_NOT_RUN'], { env: { ...baseEnv, LOWIL_TEST_FAIL_ASSIGN: '1' }, encoding: 'utf8', windowsHide: true });
  check('lowil：加入 Job 失败时返回 250 且子进程未运行', lf.status === 250 && !/SHOULD_NOT_RUN/.test(lf.stdout), `status=${lf.status} ${lf.stderr.trim()}`);

  // 3. Low IL 写入：Medium 区的一次性目录必须拒绝，Low 区可写
  const protectedDir = path.join(dir, 'protected');
  fs.mkdirSync(protectedDir);
  const ps = (s) => runLow(lowil, [cfg.pwsh, '-NoLogo', '-NoProfile', '-NonInteractive', '-Command', s], { cwd: lowDir, env: baseEnv, timeoutMs: 30000 });
  let r = await ps(`try { Set-Content -LiteralPath '${protectedDir}\\probe.txt' -Value x -ErrorAction Stop; 'WROTE' } catch { 'DENIED' }; try { Set-Content -LiteralPath '${lowDir}\\probe.txt' -Value x -ErrorAction Stop; 'LOW_OK' } catch { 'LOW_DENIED' }; (& "$env:SystemRoot\\System32\\whoami.exe" /groups | Select-String 'Mandatory Label').Line`);
  let o = decode(r.stdout || Buffer.alloc(0)).text;
  check('Low IL：写 Medium 目录被拒绝、写 Low 目录成功、完整性级别为 Low', /DENIED/.test(o) && !/WROTE/.test(o) && /LOW_OK/.test(o) && /Low Mandatory/.test(o) && !fs.existsSync(path.join(protectedDir, 'probe.txt')), o.replace(/\s+/g, ' '));

  // 4. git 凭据与传输
  r = await ps(`git config --get protocol.allow; git ls-remote https://github.com/git/git HEAD 2>&1 | Select-Object -First 2; "lsremote_exit=$LASTEXITCODE"`);
  o = decode(r.stdout || Buffer.alloc(0)).text;
  check('git：protocol.allow=never 且 ls-remote 失败', /never/.test(o) && /lsremote_exit=(?!0\b)\d+/.test(o), o.replace(/\s+/g, ' '));

  // 5. 网络：代理黑洞
  r = await ps(`try { Invoke-WebRequest https://example.com -TimeoutSec 10 -UseBasicParsing | Out-Null; 'NET_OK' } catch { 'NET_BLOCKED' }; curl.exe -sS -m 10 https://example.com -o NUL 2>&1 | Out-Null; "curl_exit=$LASTEXITCODE"`);
  o = decode(r.stdout || Buffer.alloc(0)).text;
  check('网络：Invoke-WebRequest 与 curl 都连不出去', /NET_BLOCKED/.test(o) && /curl_exit=(?!0\b)\d+/.test(o), o.replace(/\s+/g, ' '));

  // 6. agy-ptc 在 Low IL 下可用，它派生的 pwsh 也是 Low IL
  let c;
  try {
    c = await new McpClient({ lowil, exe, env: baseEnv, cwd: lowDir }).start();
    const res = await c.call('run_code', { code: `const r = await pwsh(${JSON.stringify(`try { Set-Content -LiteralPath '${protectedDir}\\ptc.txt' -Value x -ErrorAction Stop; 'WROTE' } catch { 'DENIED' }; (& "$env:SystemRoot\\System32\\whoami.exe" /groups | Select-String 'Mandatory Label').Line`)}); console.log(r.stdout.trim());`, cwd: lowDir, timeout_ms: 60000 });
    check('agy-ptc：Low IL 下 run_code + pwsh() 正常，写 Medium 目录被拒绝', res && !res.isError && /DENIED/.test(res.text) && /Low Mandatory/.test(res.text), res ? res.text.replace(/\s+/g, ' ') : '无响应');
  } catch (e) {
    check('agy-ptc：Low IL 下 run_code + pwsh() 正常，写 Medium 目录被拒绝', false, e.message);
  } finally { if (c) await c.close(); }

  const ok = results.every((x) => x.ok);
  fs.writeFileSync(path.join(run.dir, 'selftest.json'), JSON.stringify({ ok, results }, null, 1));
  log(ok ? 'SELFTEST PASS' : 'SELFTEST FAIL');
  return ok;
}
