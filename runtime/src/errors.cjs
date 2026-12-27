// 错误归因标记：运行时自己抛出的错误在这里登记受控 errorCode，引导脚本据此归因。
// 只在运行时内部使用：按 Error 对象身份登记在模块私有的 WeakMap 里，用户代码读不到也伪造不了。
// 用户程序自己抛出的错误（user_runtime_error）另由 classifyUserError 归入封闭的子码白名单，不带任何原文。
'use strict';
const { isNativeError } = require('node:util/types');

const errorCodes = new WeakMap();

function tagError(err, code) {
  if (err && typeof err === 'object') errorCodes.set(err, code);
  return err;
}

function getErrorCode(err) {
  return err && typeof err === 'object' ? (errorCodes.get(err) ?? null) : null;
}

const FS_CODES = new Set([
  'ENOENT', 'EACCES', 'EPERM', 'EISDIR', 'ENOTDIR', 'EEXIST', 'EBUSY', 'EMFILE', 'ENFILE', 'ENOSPC', 'EINVAL',
  'ENOTEMPTY', 'EXDEV', 'ENAMETOOLONG', 'EROFS', 'ELOOP', 'EBADF',
]);
const FS_PATH_SYSCALLS = new Set([
  'open', 'stat', 'lstat', 'scandir', 'mkdir', 'mkdtemp', 'rmdir', 'unlink', 'rename', 'copyfile', 'access', 'chmod',
  'chown', 'realpath', 'readlink', 'symlink', 'link', 'truncate', 'utime', 'watch',
]);
// 基于 fd 或目录句柄的调用，Node 不附带 path（例如 readFileSync(目录) 抛 EISDIR、syscall 为 read，opendir 抛 ENOENT）
const FS_FD_SYSCALLS = new Set([
  'read', 'write', 'fstat', 'opendir', 'ftruncate', 'close', 'fsync', 'fdatasync', 'futime', 'fchmod', 'fchown',
]);
const CP_SYSCALL_RE = /^(?:spawn|spawnSync|execFile|execFileSync)(?: |$)/;
const NATIVE_CTOR_RE = /^function (SyntaxError|TypeError|ReferenceError|RangeError|Error)\(\) \{ \[native code\] \}$/;
const SUBCODE_BY_CTOR = {
  SyntaxError: 'syntax_error',
  TypeError: 'type_error',
  ReferenceError: 'reference_error',
  RangeError: 'range_error',
};

function isFsError(err, code, syscall) {
  if (code.startsWith('ERR_FS_')) return true;
  if (!FS_CODES.has(code)) return false;
  return FS_FD_SYSCALLS.has(syscall) || (FS_PATH_SYSCALLS.has(syscall) && typeof err.path === 'string');
}

/** 直接原型的构造器是上述五个原生类之一（主 realm 或其他 realm）时返回类名；自定义子类返回 undefined。 */
function nativeCtorName(proto) {
  if (proto === null || !Object.hasOwn(proto, 'constructor') || typeof proto.constructor !== 'function') return undefined;
  return NATIVE_CTOR_RE.exec(Function.prototype.toString.call(proto.constructor))?.[1];
}

/** user_runtime_error 的细分子码，10 选 1、按顺序互斥；非原生 Error、无错误码自定义子类和读属性抛错的一律归 other。 */
function classifyUserError(err) {
  try {
    if (!isNativeError(err)) return 'other';
    // code 与 syscall 只解构一次，避免恶意 getter 被重复触发
    const { code, syscall } = err;
    if (typeof code === 'string') {
      if (code === 'MODULE_NOT_FOUND' || code === 'ERR_MODULE_NOT_FOUND') return 'module_not_found';
      if (isFsError(err, code, syscall)) return 'fs_error';
      if (code === 'ERR_ASSERTION') return 'assertion_error';
      if (code.startsWith('ERR_CHILD_PROCESS_') || (typeof syscall === 'string' && CP_SYSCALL_RE.test(syscall))) {
        return 'child_process_error';
      }
    }
    const proto = Object.getPrototypeOf(err);
    const ctorName = nativeCtorName(proto);
    if (ctorName === undefined || err.name !== ctorName) return 'other';
    if (ctorName !== 'Error') return SUBCODE_BY_CTOR[ctorName];
    // 原型链恰好两步（Error.prototype → Object.prototype）：排除改了原型链的 Node 内置错误
    const base = Object.getPrototypeOf(proto);
    if (base === null || Object.getPrototypeOf(base) !== null) return 'other';
    if (code === undefined) {
      // 同步 execSync / execFileSync 非零退出或被信号终止（按形状归因）
      const { pid, output, status, signal } = err;
      if (
        Number.isInteger(pid) &&
        Array.isArray(output) &&
        ((Number.isInteger(status) && status !== 0) || typeof signal === 'string')
      ) {
        return 'child_process_error';
      }
      return 'thrown_error';
    }
    // 异步 exec / execFile 非零退出（非零整型 code）或被超时/信号杀死（code === null 且带 signal）（按形状归因）
    const { cmd, killed, signal } = err;
    if (
      typeof cmd === 'string' &&
      typeof killed === 'boolean' &&
      ((Number.isInteger(code) && code !== 0) || (code === null && typeof signal === 'string'))
    ) {
      return 'child_process_error';
    }
    return 'other';
  } catch {
    return 'other';
  }
}

module.exports = { tagError, getErrorCode, classifyUserError };
