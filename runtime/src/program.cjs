// 执行用户程序：包成异步函数，用 node:vm 的 Script 编译（带文件名和行偏移），在当前上下文运行。
// vm 只用于编译和定位行号，不用于隔离；隔离靠"每次全新进程 + Job"。
'use strict';
const vm = require('node:vm');

// 尖括号在 Windows 文件名里非法，所以不会与真实文件重名（栈里形如 `<agy-ptc-program>:3:7`）
const PROGRAM_FILENAME = '<agy-ptc-program>';
const COMPILE_LINE_RE = /^<agy-ptc-program>:(\d+)/;
const FRAME_LINE_RE = /^\s+at\s+.*<agy-ptc-program>:(\d+)(?::\d+)?\)?$/;
const DEFAULT_DYNAMIC_LOADER = vm.constants?.USE_MAIN_CONTEXT_DEFAULT_LOADER;
const LOADER_WARNING =
  'vm.USE_MAIN_CONTEXT_DEFAULT_LOADER is an experimental feature and might change at any time';

let programLines = 0;
// 仅记录初始 VM compile 阶段抛出的 SyntaxError 对象身份（用户代码无法访问或伪造）
const compileSyntaxErrors = new WeakSet();

/** 经同一默认加载器预热一次内建模块，消费进程级一次性实验告警后立即还原原生 process.emitWarning。 */
async function warmupDynamicImport() {
  if (DEFAULT_DYNAMIC_LOADER === undefined) return;
  const origEmitWarning = process.emitWarning;
  process.emitWarning = function emitWarning(...args) {
    if (
      args.length <= 4 &&
      args[0] === LOADER_WARNING &&
      args[1] === 'ExperimentalWarning' &&
      args[2] === undefined &&
      args[3] === undefined
    ) {
      return;
    }
    return Reflect.apply(origEmitWarning, this, args);
  };
  try {
    await new vm.Script("import('node:path')", {
      importModuleDynamically: DEFAULT_DYNAMIC_LOADER,
    }).runInThisContext();
  } finally {
    process.emitWarning = origEmitWarning;
  }
}

function compile(code) {
  // 与 V8 一致的行终止符：\r\n、\n、\r、U+2028、U+2029
  programLines = code.split(new RegExp('\r\n|[\n\r' + String.fromCharCode(0x2028, 0x2029) + ']')).length;
  // 包装头占 1 行，lineOffset: -1 把它抵消，用户代码第 1 行报告为第 1 行
  const options = {
    filename: PROGRAM_FILENAME,
    lineOffset: -1,
  };
  if (DEFAULT_DYNAMIC_LOADER !== undefined) {
    options.importModuleDynamically = DEFAULT_DYNAMIC_LOADER;
  }
  return new vm.Script('(async () => {\n' + code + '\n})', options).runInThisContext();
}

/** 返回程序函数的 Promise；语法错误也以拒绝的形式给出。 */
async function runProgram(code) {
  let fn;
  try {
    fn = compile(code);
  } catch (err) {
    // 语法错误落在包装尾行 `})` 上（例如块没闭合）：报的是包装代码的记号，改成用户能看懂的说法
    if (err instanceof SyntaxError) {
      compileSyntaxErrors.add(err);
      if (compileErrorLine(err) > programLines) err.message = 'Unexpected end of input';
    }
    throw err;
  }
  return await fn();
}

function isCompileSyntaxError(err) {
  return !!(err && typeof err === 'object' && compileSyntaxErrors.has(err));
}

function compileErrorLine(err) {
  try {
    const m = String(err.stack ?? '').match(COMPILE_LINE_RE);
    return m ? Number(m[1]) : 0;
  } catch {
    return 0;
  }
}

function stripHeaderCandidate(stack, header) {
  if (stack === header) return '';
  if (stack.startsWith(header + '\n')) return stack.slice(header.length + 1);
  // Node 在 require()/new vm.Script() 语法错时会在错误头前附带源码预览块（以空行 `\n\n` 分隔）
  const marker = `\n\n${header}`;
  const idx = stack.indexOf(marker);
  if (idx !== -1) {
    const after = idx + marker.length;
    if (after === stack.length) return '';
    if (stack[after] === '\n') return stack.slice(after + 1);
  }
  return null;
}

function stripErrorHeader(err, stack) {
  const name = typeof err.name === 'string' && err.name ? err.name : 'Error';
  const message = typeof err.message === 'string' ? err.message : String(err.message ?? '');
  const primary = message ? `${name}: ${message}` : name;
  const strippedPrimary = stripHeaderCandidate(stack, primary);
  if (strippedPrimary !== null) return strippedPrimary;
  // Node 内置错误堆栈头部带 `[ERR_*]` 码（如 `Error [ERR_MODULE_NOT_FOUND]: ...`）
  const code = typeof err.code === 'string' ? err.code : '';
  if (code) {
    const coded = message ? `${name} [${code}]: ${message}` : `${name} [${code}]`;
    const strippedCoded = stripHeaderCandidate(stack, coded);
    if (strippedCoded !== null) return strippedCoded;
  }
  return stack;
}

function runtimeErrorLine(err) {
  const stack = String(err.stack ?? '');
  if (!stack) return 0;
  const frames = stripErrorHeader(err, stack);
  if (!frames) return 0;
  for (const line of frames.split(/\r?\n/)) {
    const m = line.match(FRAME_LINE_RE);
    if (m) return Number(m[1]);
  }
  return 0;
}

/**
 * 错误在用户程序里的行号：初始编译语法错只取堆栈首部位置行，运行期错误剔除完整错误头部后逐行匹配真实 V8 调用帧。
 * 取不到时为 null；语法错误可能落在包装尾行（例如块没闭合），钳到用户程序的最后一行。
 */
function errorLine(err) {
  let line;
  try {
    if (!(err instanceof Error)) return null;
    line = isCompileSyntaxError(err) ? compileErrorLine(err) : runtimeErrorLine(err);
  } catch {
    return null;
  }
  if (!line) return null;
  return Math.max(1, Math.min(line, programLines || line));
}

module.exports = { warmupDynamicImport, runProgram, errorLine, isCompileSyntaxError };
