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
  'ENOTEMPTY', 'EXDEV', 'ENAMETOOLONG', 'EROFS', 'ELOOP',
]);
const FS_PATH_SYSCALLS = new Set([
  'open', 'stat', 'lstat', 'scandir', 'mkdir', 'rmdir', 'unlink', 'rename', 'copyfile', 'access', 'chmod', 'chown',
  'realpath', 'readlink', 'symlink', 'link', 'truncate', 'utime', 'watch',
]);
// 基于 fd 的调用，Node 不附带 path（例如 readFileSync(目录) 抛 EISDIR、syscall 为 read）
const FS_FD_SYSCALLS = new Set(['read', 'write', 'fstat']);
const NATIVE_CTOR_RE = /^function (SyntaxError|TypeError|ReferenceError|RangeError|Error)\(\) \{ \[native code\] \}$/;
const SUBCODE_BY_CTOR = {
  SyntaxError: 'syntax_error',
  TypeError: 'type_error',
  ReferenceError: 'reference_error',
  RangeError: 'range_error',
};

function isFsError(err, code) {
  if (code.startsWith('ERR_FS_')) return true;
  if (!FS_CODES.has(code)) return false;
  const { syscall } = err;
  return FS_FD_SYSCALLS.has(syscall) || (FS_PATH_SYSCALLS.has(syscall) && typeof err.path === 'string');
}

/** 直接原型的构造器是上述五个原生类之一（主 realm 或其他 realm）时返回类名；自定义子类返回 undefined。 */
function nativeCtorName(proto) {
  if (proto === null || !Object.hasOwn(proto, 'constructor') || typeof proto.constructor !== 'function') return undefined;
  return NATIVE_CTOR_RE.exec(Function.prototype.toString.call(proto.constructor))?.[1];
}

/** user_runtime_error 的细分子码，8 选 1、按顺序互斥；非原生 Error、自定义子类和读属性抛错的一律归 other。 */
function classifyUserError(err) {
  try {
    if (!isNativeError(err)) return 'other';
    const { code } = err;
    if (typeof code === 'string') {
      if (code === 'MODULE_NOT_FOUND' || code === 'ERR_MODULE_NOT_FOUND') return 'module_not_found';
      if (isFsError(err, code)) return 'fs_error';
    }
    const proto = Object.getPrototypeOf(err);
    const ctorName = nativeCtorName(proto);
    if (ctorName === undefined || err.name !== ctorName) return 'other';
    if (ctorName !== 'Error') return SUBCODE_BY_CTOR[ctorName];
    // 原型链恰好两步（Error.prototype → Object.prototype）：排除改了原型链的 Node 内置错误
    const base = Object.getPrototypeOf(proto);
    return !code && base !== null && Object.getPrototypeOf(base) === null ? 'thrown_error' : 'other';
  } catch {
    return 'other';
  }
}

module.exports = { tagError, getErrorCode, classifyUserError };
