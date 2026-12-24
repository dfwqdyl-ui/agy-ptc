// 结果文件与结束顺序：写返回值文件 → 写元数据（标为正常完成）→ 等 stdout 全部刷出 → 主动退出。
// 元数据字段（新增字段在这里一行加一个说明）：
//   status          'completed' | 'error' | 'unfinished'（程序未执行完：事件循环耗尽时程序函数还没返回）
//   runtimeVersion  运行时版本，监管进程据此校验与 exe 是否配套
//   hasReturn       是否写了返回值文件
//   message         status 为 'error' 时的错误消息（`名称: 消息`，不含堆栈）
//   line            status 为 'error' 时错误在用户程序里的行号；取不到（与用户代码无关）时为 null
//   exitCode        程序显式调用 process.exit() 时的退出码，或 run 工具里命令的退出码（status 都为 'completed'）；
//                   其余情况不写
//   returnTruncated 返回值序列化后超过 32 MiB、在 UTF-8 字符边界上截断过时为 true；其余情况不写
//   unclean         写元数据之前发生过单条命令超时（helper 调 markUnclean 在内存里置位）时为 true；其余情况不写
//   errorCode       status 为 'error' 时的受控错误归因码；其余情况不写
//   errorSubcode    errorCode 为 'user_runtime_error' 时的细分子码（封闭白名单，见 errors.cjs）；其余情况不写
//   stats           仅 run_code 模式写出的子命令统计对象；argv 模式不写
//   stash           store()/load() 成功次数 { writes, reads, hits, deletes }；全为 0 时不写
'use strict';
const fs = require('node:fs');
const { errorLine } = require('./program.cjs');
const { classifyUserError } = require('./errors.cjs');

/* global __AGY_PTC_VERSION__ */
const RUNTIME_VERSION = typeof __AGY_PTC_VERSION__ === 'string' ? __AGY_PTC_VERSION__ : 'dev';

/** 返回值上限（字节）。测试专用变量 AGY_PTC_TEST_RETURN_CAP_BYTES 只能把它调小；监管进程读取时用同一个上限。 */
const RETURN_CAP = (() => {
  const max = 32 * 1024 * 1024;
  const n = Number.parseInt(process.env.AGY_PTC_TEST_RETURN_CAP_BYTES, 10);
  return n >= 0 && n < max ? n : max;
})();

let paths = null;
let metaWritten = false;
let unclean = false;
let statsProvider = null;
let stashProvider = null;
let commitHook = null;

function init(payload) {
  paths = { meta: payload.metaPath, ret: payload.returnPath };
}

/** 仅 run_code 模式注入子命令统计提供者，写 meta.json 时附带 stats。 */
function setStatsProvider(fn) {
  statsProvider = fn;
}

/** 仅 run_code 模式注入暂存计数提供者，写 meta.json 时附带 stash（返回 undefined 时不写）。 */
function setStashProvider(fn) {
  stashProvider = fn;
}

/** 仅 run_code 模式：结果提交（元数据只写一次的那一刻）时调用，让 helper 停止启动新命令。 */
function setCommitHook(fn) {
  commitHook = fn;
}

/** 单条命令超时：本次执行不干净（元数据写出后才到点的超时不再记录：程序已结束，spec 1.3）。 */
function markUnclean() {
  unclean = true;
}

function writeMeta(meta) {
  if (metaWritten) return false; // 元数据只写一次：先写的状态不会被后面的回调覆盖
  metaWritten = true;
  if (commitHook) commitHook();
  const stats = statsProvider ? statsProvider() : undefined;
  const stash = stashProvider ? stashProvider() : undefined;
  const all = {
    runtimeVersion: RUNTIME_VERSION,
    ...meta,
    ...(unclean && { unclean: true }),
    ...(stats !== undefined && { stats }),
    ...(stash !== undefined && { stash }),
  };
  fs.writeFileSync(paths.meta, JSON.stringify(all));
  return true;
}

/** 返回值格式（spec 1.3）：字符串原样；undefined 不输出；Error 取消息；其他值紧凑 JSON，无法序列化时降级为检查表示。 */
function formatReturn(value) {
  if (value === undefined) return undefined;
  if (typeof value === 'string') return value;
  if (value instanceof Error) return String(value.message);
  try {
    const s = JSON.stringify(value);
    if (s !== undefined) return s;
  } catch {
    // BigInt、循环引用等：降级
  }
  return inspect(value);
}

function inspect(value) {
  try {
    return require('node:util').inspect(value, { breakLength: Infinity, depth: 8 });
  } catch {
    return String(value);
  }
}

// 运行时自己退出用原始的 process.exit，不经引导脚本的包装（包装只用来识别程序的显式退出）
const realExit = process.exit.bind(process);

function exitAfterFlush(code) {
  process.stdout.write('', () => realExit(code));
}

/** 程序显式调用了 process.exit()：在 exit 事件里同步写元数据，标为正常完成并记录退出码。 */
function exited(code) {
  writeMeta({ status: 'completed', hasReturn: false, exitCode: code });
}

function complete(value) {
  if (metaWritten) return;
  const text = formatReturn(value);
  let truncated = false;
  if (text !== undefined) {
    // 先按 UTF-16 码元截短再编码（每个码元至少 1 字节），超大字符串不必整个再编码一遍
    let buf = Buffer.from(text.length > RETURN_CAP ? text.slice(0, RETURN_CAP + 1) : text, 'utf8');
    if (buf.length > RETURN_CAP) {
      // 截在字符边界上：退过 UTF-8 延续字节
      let end = RETURN_CAP;
      while (end > 0 && (buf[end] & 0xc0) === 0x80) end--;
      buf = buf.subarray(0, end);
      truncated = true;
    }
    try {
      fs.writeFileSync(paths.ret, buf);
    } catch (err) {
      fail(err, 'return_write_failed');
      return;
    }
  }
  writeMeta({ status: 'completed', hasReturn: text !== undefined, ...(truncated && { returnTruncated: true }) });
  exitAfterFlush(0);
}

/** 读错误对象的文本属性；getter 或字符串转换抛错时当作没有。 */
function readText(err, key) {
  try {
    const value = err[key];
    return value ? String(value) : '';
  } catch {
    return '';
  }
}

/** 错误消息：Error 取 `名称: 消息`（不含堆栈），其他值取可读表示。绝不抛错，否则结果文件写不出来。 */
function describeError(err) {
  try {
    if (err instanceof Error) {
      const name = readText(err, 'name') || 'Error';
      const message = readText(err, 'message');
      return message ? `${name}: ${message}` : name;
    }
    if (typeof err === 'string') return err;
    return inspect(err);
  } catch {
    return 'unknown error (its properties could not be read)';
  }
}

function fail(err, errorCode) {
  const meta = {
    status: 'error',
    message: describeError(err),
    line: errorLine(err),
    ...(errorCode ? { errorCode } : {}),
    ...(errorCode === 'user_runtime_error' && { errorSubcode: classifyUserError(err) }),
  };
  if (!writeMeta(meta)) return;
  exitAfterFlush(1);
}

/** 程序函数尚未返回、事件循环却已耗尽：按错误返回（与用户代码的具体行无关，不带行号），监管进程终止整个 Job。 */
function unfinished() {
  const message =
    'program did not finish: the event loop became empty while the program was still awaiting ' +
    '(e.g. a Promise that never settles)';
  if (!writeMeta({ status: 'unfinished', message, line: null })) return;
  exitAfterFlush(1);
}

module.exports = { init, setStatsProvider, setStashProvider, setCommitHook, complete, fail, exited, unfinished, markUnclean };
