// 命令启动 helper：注入给程序的 run(file, args?, opts?)。spec 实现决策 1.4。
// - PATHEXT 解析与 .cmd/.bat 启动交给 cross-spawn 7.1.2，不自写 cmd 转义。
// - stdin 接空设备，隐藏窗口；不用 shell、不用 detached。
// - 环境：以调用时的 process.env 为基（监管进程已注入默认值和 run_code 的 env），
//   还原监管进程从 Node 环境里移除的 NODE_OPTIONS，再按不区分大小写的方式应用 opts.env（null 表示删除）。
// - 返回 { code, stdout, stderr, timedOut, truncated }；非零退出不抛错，启动失败才抛错。
// - 单条命令超时（ticket 09）：opts.timeoutMs 显式设置时才计时；到时先确认子进程未退出，再标记不干净并杀它的进程树，
//   结果为 timedOut: true、code: null。
// - 输出（ticket 04）：stdout+stderr 合计采集上限 32 MiB，超出照样读走丢弃并置 truncated；
//   每路整段合法 UTF-8 按 UTF-8，否则按 GB18030；子进程退出后按孤儿管道规则（静默 150 ms，最多 1 s）断开读端。
// - 并发：run()/pwsh()/bash() 共享一个先进先出的队列（withSlot）。校验、命令解析、cwd 和环境在调用时就定下来
//   （prepareCommand），拿到槽位后才启动（launchPrepared）；结果提交后不再启动任何命令（closeQueue）。
'use strict';
const crossSpawn = require('cross-spawn');

// 模块闭包私有 WeakMap：仅按 Error 对象身份登记精确 errorCode，用户代码无法通过反射读取或伪造
const errorCodes = new WeakMap();

// 仅在 run_code 模式下通过 getStats() 暴露给 result.cjs 写入 meta.json
const stats = {
  run: 0,
  pwsh: 0,
  bash: 0,
  nonZero: 0,
  spawnError: 0,
  timedOut: 0,
  truncated: 0,
  helperBytes: 0,
  queued: 0, // 进过等待队列的命令数
  peakConcurrency: 0, // 同时占用槽位数的最大值
};

function getStats() {
  return { ...stats };
}

function tagError(err, code) {
  if (err && typeof err === 'object') errorCodes.set(err, code);
  return err;
}

function getErrorCode(err) {
  return err && typeof err === 'object' ? (errorCodes.get(err) ?? null) : null;
}

function isExistingDir(dir) {
  try {
    return require('node:fs').statSync(dir).isDirectory();
  } catch {
    return false;
  }
}

/** 按目标细分启动失败码；cwd 不存在只在调用方显式给了 opts.cwd 时判定，用准备时冻结的绝对路径。 */
function classifySpawnError({ name, cwd, explicitCwd }) {
  if (explicitCwd && !isExistingDir(cwd)) return 'helper_cwd_not_found';
  if (name === 'pwsh') return 'pwsh_spawn_failed';
  if (name === 'bash') return 'bash_spawn_failed';
  // 其余未知异步/同步启动失败（含 EACCES、缺失 DLL 的 ENOENT、损坏可执行文件的 UNKNOWN 等）保守归 cmd_spawn_failed
  return 'cmd_spawn_failed';
}

let config = {
  nodeOptions: null,
  pwshOverride: null,
  bashOverride: null,
  gitRegistry: true,
  scriptDir: null,
  systemRoot: 'C:\\Windows',
  concurrency: 8, // 负载没给有效值时的回退
};

/** 由引导脚本按负载配置一次。 */
function configure(c) {
  config = { ...config, ...c };
}

function findKey(env, key) {
  const k = key.toUpperCase();
  return Object.keys(env).find((x) => x.toUpperCase() === k);
}

/** 不区分大小写地合并：覆写里的键名大小写生效；值为 null/undefined 表示删除。 */
function mergeEnv(base, overrides) {
  const out = { ...base };
  for (const [k, v] of Object.entries(overrides || {})) {
    for (;;) {
      const old = findKey(out, k);
      if (old === undefined) break;
      delete out[old];
    }
    if (v !== null && v !== undefined) out[k] = String(v);
  }
  return out;
}

function childEnv(overrides) {
  const base = { ...process.env };
  if (config.nodeOptions != null && findKey(base, 'NODE_OPTIONS') === undefined) {
    base.NODE_OPTIONS = config.nodeOptions;
  }
  return mergeEnv(base, overrides);
}

const CMD_MAX_COMMAND_LINE = 8191;

/**
 * 校验并解析命令，冻结参数、环境和绝对 cwd，之后调用方改什么都不影响它；不启动。参数有问题时同步抛出带清楚消息的 Error。
 * 返回值交给 launchPrepared，也可交给 classifySpawnError。
 */
function prepareCommand(file, args, opts, name = 'run') {
  if (typeof file !== 'string' || file === '') {
    throw tagError(new TypeError('run: the executable must be a non-empty string'), 'helper_invalid_args');
  }
  if (args === undefined || args === null) args = [];
  if (!Array.isArray(args)) throw tagError(new TypeError('run: args must be an array of strings'), 'helper_invalid_args');
  args = args.map(String);
  opts = opts || {};
  const explicitCwd = opts.cwd !== undefined && opts.cwd !== null;
  const cwd = explicitCwd ? require('node:path').resolve(process.cwd(), String(opts.cwd)) : process.cwd();
  const options = { windowsHide: true, env: childEnv(opts.env), cwd };
  const target = { file, name, cwd, explicitCwd };
  let parsed;
  try {
    // 依赖 cross-spawn 7.1.2 的内部 API：_parse（lib/parse.js）按子进程的 PATH/PATHEXT/cwd 解析命令，
    // 解析到时 parsed.file 为可执行文件的绝对路径，.cmd/.bat 等已改写成经 cmd.exe 执行；升级 cross-spawn 时要复核
    parsed = crossSpawn._parse(file, args, options);
  } catch (e) {
    if (e instanceof TypeError && /line breaks/.test(e.message)) {
      throw tagError(
        new TypeError(
          `run: arguments cannot contain CR or LF when the target is a .cmd/.bat script (cmd.exe cannot escape them): ${file}`,
        ),
        'cmd_newline_in_args',
      );
    }
    throw tagError(e, classifySpawnError(target));
  }
  // 命令直启、不起 shell：解析不到可执行文件时直接按启动失败报错，不像 cross-spawn 那样交给 cmd.exe 再判 ENOENT
  // （否则 cmd 的 "is not recognized" 提示会先输出，dir 这类内建命令以 1 退出也会被误报成启动失败）
  if (!parsed.file) {
    const err = new Error(
      `run: cannot start ${file}: ENOENT: not found as an executable on PATH ` +
        `(shell built-ins such as dir or echo are not programs: use pwsh() or bash())`,
    );
    err.code = 'ENOENT';
    const code =
      explicitCwd && !isExistingDir(cwd)
        ? 'helper_cwd_not_found'
        : name === 'pwsh'
          ? 'pwsh_spawn_failed'
          : name === 'bash'
            ? 'bash_spawn_failed'
            : 'cmd_not_found_enoent';
    throw tagError(err, code);
  }
  // 只允许两类：直启 .exe/.com（含 shebang 解析出的解释器），或经 cmd.exe 执行 .cmd/.bat。
  // 其余（.txt、.msi、.vbs、.lnk 等）cross-spawn 会包成 `cmd /c <文件>` 按文件关联打开：弹窗、逃出 Job、调用挂起
  const viaShell = !!parsed.options.windowsVerbatimArguments;
  if (viaShell && !/\.(?:cmd|bat)$/i.test(parsed.file.replace(/[.\s]+$/, ''))) {
    const err = new Error(
      `run: cannot start ${file}: not an executable program (${parsed.file}); ` +
        `only .exe/.com, or .cmd/.bat via cmd.exe, can be started`,
    );
    err.code = 'ENOEXEC';
    const code =
      name === 'pwsh' ? 'pwsh_spawn_failed' : name === 'bash' ? 'bash_spawn_failed' : 'cmd_not_executable_enoexec';
    throw tagError(err, code);
  }
  // 原生程序用解析到的绝对路径启动：交回命令名会让 libuv 按自己的顺序重新搜索（.com 先于 .exe），
  // 可能启动另一个文件。经 cmd.exe 的（批处理）分支照旧用 cross-spawn 生成的命令和参数
  if (viaShell) {
    const cmdPart = /[\s"]/.test(parsed.command) ? `"${parsed.command}"` : parsed.command;
    const cmdLineLen = cmdPart.length + 1 + parsed.args.join(' ').length;
    if (cmdLineLen > CMD_MAX_COMMAND_LINE) {
      throw tagError(
        new RangeError(
          `run: cmd.exe command line for ${file} is ${cmdLineLen} chars, over the ${CMD_MAX_COMMAND_LINE} limit; ` +
            `shorten arguments, pass inputs via a file/stdin, or fall back to native run_command`,
        ),
        'helper_invalid_args',
      );
    }
  }
  const command = viaShell ? parsed.command : parsed.file;
  return { ...target, command, args: parsed.args, options: parsed.options };
}

/** 启动准备好的命令；返回 ChildProcess。 */
function launchPrepared(prepared, stdio) {
  try {
    return require('node:child_process').spawn(prepared.command, prepared.args, { ...prepared.options, stdio });
  } catch (e) {
    throw tagError(e, classifySpawnError(prepared));
  }
}

let active = 0;
const waiting = [];
let closed = false;

/**
 * 占一个并发槽位执行 fn，fn 结束（含失败）后归还；没有空槽时按先后排队。启动数在这里计。
 * 有空槽时同步执行 fn。结果提交后返回的 Promise 永远不结束，也不拒绝：
 * 拒绝会在等 stdout 刷出期间变成 unhandledRejection。
 */
async function withSlot(name, fn) {
  if (active < config.concurrency) {
    active++;
  } else {
    stats.queued++;
    // 前一条命令结束时直接把槽位转交过来，active 不变，后提交的命令插不了队
    await new Promise((resolve) => waiting.push(resolve));
  }
  // 槽位转交到这里隔着微任务，期间可能已提交结果
  if (closed) return new Promise(() => {});
  stats.peakConcurrency = Math.max(stats.peakConcurrency, active);
  stats[name]++;
  try {
    return await fn();
  } finally {
    const next = waiting.shift();
    if (next) next();
    else active--;
  }
}

/** 结果已提交：清空等待队列，不再启动任何命令。 */
function closeQueue() {
  closed = true;
  waiting.length = 0;
}

/** 排队之前就失败（定位、超长、解析）：计入启动数和 spawnError 后拒绝。 */
function rejectUnstarted(name, err) {
  stats[name]++;
  stats.spawnError++;
  return Promise.reject(err);
}

const CAPTURE_CAP = 32 * 1024 * 1024;
const ORPHAN_QUIET_MS = 150;
const ORPHAN_MAX_MS = 1000;

/** 单条命令的采集上限（字节）。测试专用变量 AGY_PTC_TEST_CAPTURE_CAP_BYTES 只能把它调小；模块加载时读一次，程序改 env 不影响。 */
const captureCap = lowered('AGY_PTC_TEST_CAPTURE_CAP_BYTES', CAPTURE_CAP);

/**
 * 同一程序里所有正在执行的 run()/pwsh()/bash() 共享的采集总额度（字节），防止并发大输出耗尽内存。
 * 用完后新到的输出读走丢弃、涉及的调用置 truncated；调用结束时归还它占的额度。
 * 测试专用变量 AGY_PTC_TEST_CAPTURE_TOTAL_BYTES 只能把它调小。
 */
const captureTotal = lowered('AGY_PTC_TEST_CAPTURE_TOTAL_BYTES', 128 * 1024 * 1024);
let totalKept = 0;

/** 读一个只能调小的测试变量（模块加载时读一次）。 */
function lowered(name, max) {
  const n = Number.parseInt(process.env[name], 10);
  return n >= 0 && n < max ? n : max;
}

/** 末尾残缺的 UTF-8 多字节序列的长度（0 表示末尾完整）。 */
function incompleteUtf8Tail(b) {
  for (let i = 1; i <= Math.min(3, b.length); i++) {
    const x = b[b.length - i];
    if ((x & 0xc0) === 0x80) continue; // 延续字节，继续往前找首字节
    const need = x >= 0xf0 ? 4 : x >= 0xe0 ? 3 : x >= 0xc0 ? 2 : 1;
    return need > i ? i : 0;
  }
  return 0;
}

/** 整段合法 UTF-8 按 UTF-8 解码，否则按 GB18030。被截断的流先丢掉末尾残缺的多字节字符再判定。 */
function decode(buf, truncated) {
  const { isUtf8 } = require('node:buffer');
  const utf8 = truncated ? buf.subarray(0, buf.length - incompleteUtf8Tail(buf)) : buf;
  if (isUtf8(utf8)) return utf8.toString('utf8');
  // stream: true 时末尾残缺的 GB18030 序列留在解码器里、不输出替换字符
  return new TextDecoder('gb18030').decode(buf, { stream: truncated });
}

// setTimeout 的上限：超过它 Node 会改成 1 ms 立即触发
const MAX_TIMEOUT_MS = 2 ** 31 - 1;
const TASKKILL_WAIT_MS = 5000;

/** opts.timeoutMs：undefined/null 表示不设；其余必须是正数，超过 setTimeout 上限时按上限计。 */
function commandTimeout(opts, name) {
  const t = opts ? opts.timeoutMs : undefined;
  if (t === undefined || t === null) return null;
  if (typeof t !== 'number' || !(t > 0)) {
    throw tagError(new TypeError(`${name}: timeoutMs must be a positive number of milliseconds`), 'helper_invalid_args');
  }
  return Math.min(t, MAX_TIMEOUT_MS);
}

/**
 * 单条命令超时：先标记本次执行不干净，再用系统目录下的 taskkill.exe /T /F 杀这条命令的进程树，
 * 最多等 5 秒；taskkill 启动失败、非零退出或超时都退回直接杀主进程。
 * taskkill /T 沿父子 PID 链杀树，断链的孙进程会漏掉，由不干净结束时的整 Job 终止兜底。
 */
function killTree(child) {
  // 不干净标记只在内存里置位，result.cjs 写元数据时带上 unclean: true（监管进程据此终止整个 Job）
  require('./result.cjs').markUnclean();
  const path = require('node:path');
  const { spawn } = require('node:child_process');
  let fallback = () => {
    fallback = () => {};
    clearTimeout(guard);
    child.kill();
  };
  const exe = path.join(config.systemRoot, 'System32', 'taskkill.exe');
  let tk;
  try {
    tk = spawn(exe, ['/T', '/F', '/PID', String(child.pid)], { stdio: 'ignore', windowsHide: true });
  } catch {
    // 有的启动错误（例如不是有效的可执行文件）同步抛出，不走 error 事件
    child.kill();
    return;
  }
  const guard = setTimeout(() => {
    tk.kill();
    fallback();
  }, TASKKILL_WAIT_MS);
  tk.on('error', () => fallback());
  tk.on('exit', (code) => {
    clearTimeout(guard);
    if (code !== 0) fallback();
  });
}

function run(file, args, opts) {
  let timeoutMs;
  try {
    timeoutMs = commandTimeout(opts, 'run');
    if (typeof file !== 'string' || file === '') {
      throw tagError(new TypeError('run: the executable must be a non-empty string'), 'helper_invalid_args');
    }
    if (args !== undefined && args !== null && !Array.isArray(args)) {
      throw tagError(new TypeError('run: args must be an array of strings'), 'helper_invalid_args');
    }
  } catch (e) {
    return Promise.reject(e);
  }
  let prepared;
  try {
    prepared = prepareCommand(file, args, opts, 'run');
  } catch (e) {
    return rejectUnstarted('run', e);
  }
  return withSlot('run', () => collect(prepared, timeoutMs));
}

/** 启动并采集输出；run()、pwsh()、bash() 共用，在槽位内调用。timeoutMs 从启动成功后起算。 */
function collect(prepared, timeoutMs) {
  return new Promise((resolve, reject) => {
    let child;
    try {
      child = launchPrepared(prepared, ['ignore', 'pipe', 'pipe']);
    } catch (e) {
      stats.spawnError++;
      reject(e);
      return;
    }
    // stdout 与 stderr 合计只保留前 captureCap 字节，超出部分继续读走并丢弃
    const streams = [
      { chunks: [], cut: false },
      { chunks: [], cut: false },
    ];
    let kept = 0;
    let settled = false;
    let countedTruncated = false;
    // 孤儿管道：子进程退出后，输出静默 ORPHAN_QUIET_MS 即断开读端（收到数据重新计时），退出后最多再等 ORPHAN_MAX_MS
    let exitedAt = null;
    let exitCode = null;
    let lastData = 0;
    let timer = null;
    // 单条命令超时：只在显式设置 timeoutMs 时计时（不设时不另起计时器，由监管进程的整段超时兜底）
    let timedOut = false;
    const deadline =
      timeoutMs === null
        ? null
        : setTimeout(() => {
            if (child.exitCode !== null || child.signalCode !== null) return;
            timedOut = true;
            stats.timedOut++;
            killTree(child);
          }, timeoutMs);
    const dueAt = () => Math.min(lastData + ORPHAN_QUIET_MS, exitedAt + ORPHAN_MAX_MS);
    const arm = () => {
      clearTimeout(timer);
      // 到点后先让过一次 poll 阶段（setImmediate）再判定：事件循环被同步代码卡住时，定时器可能先于
      // 已到达数据的读回调执行，直接 destroy 会丢掉尾部（防御性，未复现）
      timer = setTimeout(
        () =>
          setImmediate(() => {
            if (Date.now() < dueAt()) return arm();
            child.stdout.destroy();
            child.stderr.destroy();
            done(exitCode);
          }),
        Math.max(0, dueAt() - Date.now()), // 负数会触发 TimeoutNegativeWarning（E3 起它会出现在输出里）
      );
    };
    const sink = (s) => (b) => {
      lastData = Date.now();
      if (exitedAt !== null) arm();
      if (settled) return;
      // 累加截断前实际读到的原始字节
      stats.helperBytes += b.length;
      const room = Math.min(captureCap - kept, captureTotal - totalKept);
      if (b.length > 0 && b.length > room) {
        s.cut = true;
        if (!countedTruncated) {
          countedTruncated = true;
          stats.truncated++;
        }
        b = b.subarray(0, Math.max(room, 0));
      }
      if (b.length) s.chunks.push(b);
      kept += b.length;
      totalKept += b.length;
    };
    // 调用结束（完成或启动失败）时归还占用的总额度
    const release = () => {
      settled = true;
      totalKept -= kept;
    };
    child.stdout.on('data', sink(streams[0]));
    child.stderr.on('data', sink(streams[1]));
    const text = (s) => decode(Buffer.concat(s.chunks), s.cut);
    const done = (code) => {
      clearTimeout(timer);
      if (settled) return;
      release();
      if (!timedOut && code !== null && code !== 0) stats.nonZero++;
      resolve({
        code: timedOut ? null : code,
        stdout: text(streams[0]),
        stderr: text(streams[1]),
        timedOut,
        truncated: streams[0].cut || streams[1].cut,
      });
    };
    child.on('error', (e) => {
      clearTimeout(timer);
      clearTimeout(deadline);
      if (settled) return;
      release();
      stats.spawnError++;
      const { name, file } = prepared;
      reject(tagError(new Error(`${name}: cannot start ${file}: ${e.message}`), classifySpawnError(prepared)));
    });
    child.on('exit', (code) => {
      clearTimeout(deadline);
      exitCode = code;
      exitedAt = Date.now();
      lastData = Math.max(lastData, exitedAt);
      arm();
    });
    child.on('close', done);
  });
}

// pwsh(script, opts?)：直接定位 pwsh.exe，以 -EncodedCommand 整段执行，不经 .cmd 包装。
// - 编码前导与脚本同在第一行，报错行号与用户脚本一致；前导自身包在 try/catch 里。
// - -OutputFormat Text：重定向时 -EncodedCommand 默认把 stderr 写成 CLIXML（已实测）。
// - 退出码原样沿用 pwsh -Command 的语义，不做归约。
const PWSH_PREAMBLE =
  'try { [Console]::InputEncoding = [Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch {}; ';
const PWSH_MAX_COMMAND_LINE = 32766;
const PWSH_FLAGS = ['-NoLogo', '-NoProfile', '-NonInteractive', '-OutputFormat', 'Text', '-EncodedCommand'];

/** 当前 PATH（键名不区分大小写）拆成的目录，去掉引号和首尾空白。 */
function pathDirs() {
  const env = process.env;
  return (env[findKey(env, 'PATH')] || '').split(';').map((d) => d.replace(/"/g, '').trim());
}

function locatePwsh() {
  const fs = require('node:fs');
  const path = require('node:path');
  if (config.pwshOverride) {
    if (fs.existsSync(config.pwshOverride)) return config.pwshOverride;
    throw tagError(
      new Error(
        `pwsh: PowerShell 7 not found: AGY_PTC_PWSH points to a missing file: ${config.pwshOverride} (install PowerShell 7 or fix AGY_PTC_PWSH)`,
      ),
      'pwsh_not_found',
    );
  }
  const dirs = pathDirs();
  if (process.env.ProgramFiles) dirs.push(path.join(process.env.ProgramFiles, 'PowerShell', '7'));
  for (const d of dirs) {
    if (!d || !path.isAbsolute(d)) continue;
    const p = path.join(d, 'pwsh.exe');
    if (fs.existsSync(p)) return p;
  }
  throw tagError(
    new Error('pwsh: PowerShell 7 (pwsh.exe) not found on PATH (install PowerShell 7 or set AGY_PTC_PWSH)'),
    'pwsh_not_found',
  );
}

function pwsh(script, opts) {
  if (typeof script !== 'string') {
    return Promise.reject(tagError(new TypeError('pwsh: script must be a string'), 'helper_invalid_args'));
  }
  // 多个错误并存时的报错优先级与 main 一致：定位 pwsh → 命令行长度 → timeoutMs；
  // timeoutMs 非法作为同步参数校验不计入启动数
  let exe;
  try {
    exe = locatePwsh();
  } catch (e) {
    return rejectUnstarted('pwsh', e);
  }
  const encoded = Buffer.from(PWSH_PREAMBLE + script, 'utf16le').toString('base64');
  const argv = [exe, ...PWSH_FLAGS, encoded];
  // 与 libuv 拼命令行的方式一致：含空白的参数加一对引号（Windows 路径里不会有引号）
  const length = argv.reduce((n, a) => n + a.length + (/[\s"]/.test(a) ? 2 : 0), argv.length - 1);
  if (length > PWSH_MAX_COMMAND_LINE) {
    return rejectUnstarted(
      'pwsh',
      tagError(
        new RangeError(
          `pwsh: script too long: the encoded command line is ${length} UTF-16 chars, over the ${PWSH_MAX_COMMAND_LINE} limit ` +
            `(about 11,500 script chars); write this logic in JavaScript instead, calling run() for individual commands`,
        ),
        'pwsh_script_too_long',
      ),
    );
  }
  let timeoutMs;
  try {
    timeoutMs = commandTimeout(opts, 'pwsh');
  } catch (e) {
    return Promise.reject(e);
  }
  let prepared;
  try {
    prepared = prepareCommand(exe, argv.slice(1), opts, 'pwsh');
  } catch (e) {
    return rejectUnstarted('pwsh', e);
  }
  return withSlot('pwsh', () => collect(prepared, timeoutMs));
}

// bash(script, opts?)：路由到 Git for Windows 的 bin\bash.exe，以 --noprofile --norc 执行临时脚本文件。
// - 定位顺序：AGY_PTC_BASH → PATH 上每个 git.exe 所在目录逐级向上，找同时含 bin\bash.exe 与 git-bash.exe 的安装根
//   （cmd\git.exe 在下一级、ucrt64\bin\git.exe 在下两级）→ 注册表 GitForWindows 的 InstallPath（HKLM、HKCU）
//   → 常见安装路径（只从环境变量推导）。不按名字在 PATH 上找 bash：本机 PATH 上第一个 bash 是 System32 的 WSL 入口；
//   任何落在 System32/SysWOW64/Sysnative 下的候选（包括覆写值）都拒绝。
// - 脚本换行统一为 LF，UTF-8 无 BOM 写进 scriptDir（<agy-ptc 临时根>\bash-scripts\<pid>-<序号>-<随机>.sh），
//   结束后删除（含非零退出和启动失败）；进程被强杀漏删的由启动清理兜底。
const BASH_FLAGS = ['--noprofile', '--norc'];
const BASH_NOT_FOUND =
  'bash: Git Bash not found: searched git.exe on PATH, the GitForWindows registry key and common install paths ' +
  '(install Git for Windows or set AGY_PTC_BASH); System32\\bash.exe (WSL) is never used';
let bashSeq = 0;

function isSystemDir(p) {
  const path = require('node:path');
  return /\\(system32|syswow64|sysnative|sysarm32)\\/i.test(path.resolve(p));
}

function gitRootBash(root) {
  const fs = require('node:fs');
  const path = require('node:path');
  const exe = path.join(root, 'bin', 'bash.exe');
  if (fs.existsSync(exe) && fs.existsSync(path.join(root, 'git-bash.exe')) && !isSystemDir(exe)) return exe;
  return null;
}

let registryRoots = null;

/** 注册表里登记的 Git 安装根；查询要派生 reg.exe，结果只查一次。 */
function registryGitRoots() {
  if (registryRoots) return registryRoots;
  const path = require('node:path');
  const { spawnSync } = require('node:child_process');
  const reg = path.join(config.systemRoot, 'System32', 'reg.exe');
  const roots = [];
  for (const key of ['HKLM\\SOFTWARE\\GitForWindows', 'HKCU\\SOFTWARE\\GitForWindows']) {
    const r = spawnSync(reg, ['query', key, '/v', 'InstallPath'], { encoding: 'utf8', windowsHide: true });
    const m = r.status === 0 && /^\s*InstallPath\s+REG_(?:EXPAND_)?SZ\s+(.+?)\s*$/im.exec(r.stdout || '');
    if (m) roots.push(m[1]);
  }
  registryRoots = roots;
  return roots;
}

function locateBash() {
  const fs = require('node:fs');
  const path = require('node:path');
  if (config.bashOverride) {
    if (isSystemDir(config.bashOverride)) {
      throw tagError(
        new Error(
          `bash: AGY_PTC_BASH points into the Windows system directory (the WSL entry, not Git Bash): ${config.bashOverride}`,
        ),
        'bash_system_dir',
      );
    }
    if (fs.existsSync(config.bashOverride)) return config.bashOverride;
    throw tagError(
      new Error(
        `bash: Git Bash not found: AGY_PTC_BASH points to a missing file: ${config.bashOverride} (install Git for Windows or fix AGY_PTC_BASH)`,
      ),
      'bash_not_found',
    );
  }
  const env = process.env;
  for (const d of pathDirs()) {
    if (!d || !path.isAbsolute(d) || !fs.existsSync(path.join(d, 'git.exe'))) continue;
    for (let cur = path.resolve(d); ; ) {
      const exe = gitRootBash(cur);
      if (exe) return exe;
      const up = path.dirname(cur);
      if (up === cur) break;
      cur = up;
    }
  }
  const roots = config.gitRegistry ? [...registryGitRoots()] : [];
  for (const k of ['ProgramFiles', 'ProgramW6432', 'ProgramFiles(x86)']) {
    if (env[k]) roots.push(path.join(env[k], 'Git'));
  }
  if (env.LOCALAPPDATA) roots.push(path.join(env.LOCALAPPDATA, 'Programs', 'Git'));
  for (const r of roots) {
    const exe = gitRootBash(r);
    if (exe) return exe;
  }
  throw tagError(new Error(BASH_NOT_FOUND), 'bash_not_found');
}

function bash(script, opts) {
  if (typeof script !== 'string') {
    return Promise.reject(tagError(new TypeError('bash: script must be a string'), 'helper_invalid_args'));
  }
  // 多个错误并存时的报错优先级：定位 bash → timeoutMs → 拿到槽位后写临时脚本；
  // timeoutMs 非法作为同步参数校验不计入启动数
  const fs = require('node:fs');
  const path = require('node:path');
  const crypto = require('node:crypto');
  let exe;
  try {
    exe = locateBash();
  } catch (e) {
    return rejectUnstarted('bash', e);
  }
  let timeoutMs;
  try {
    timeoutMs = commandTimeout(opts, 'bash');
  } catch (e) {
    return Promise.reject(e);
  }
  let file;
  let prepared;
  try {
    // 这里只定路径，拿到槽位才建目录、写文件
    file = path.join(config.scriptDir, `${process.pid}-${++bashSeq}-${crypto.randomBytes(16).toString('hex')}.sh`);
    // 非交互 bash 只 source BASH_ENV（--norc 管不到它）：从子进程环境里移除，覆写里给了也一样；
    // ENV 仅在 sh 兼容模式（POSIX）下生效，保留用户传入的值。
    const bashOpts = { ...opts, env: { ...(opts && opts.env), BASH_ENV: null } };
    prepared = prepareCommand(exe, [...BASH_FLAGS, file], bashOpts, 'bash');
  } catch (e) {
    return rejectUnstarted('bash', e);
  }
  return withSlot('bash', async () => {
    try {
      fs.mkdirSync(config.scriptDir, { recursive: true });
      fs.writeFileSync(file, script.replace(/\r\n?/g, '\n'), { flag: 'wx' });
    } catch (e) {
      stats.spawnError++;
      throw tagError(e, 'bash_script_io_error');
    }
    try {
      return await collect(prepared, timeoutMs);
    } finally {
      // 先删脚本，再由 withSlot 归还槽位
      try {
        fs.unlinkSync(file);
      } catch {}
    }
  });
}

module.exports = {
  configure,
  run,
  pwsh,
  bash,
  prepareCommand,
  launchPrepared,
  closeQueue,
  getErrorCode,
  classifySpawnError,
  getStats,
};
