// 错误归因标记：运行时自己抛出的错误在这里登记受控 errorCode，引导脚本据此归因。
// 只在运行时内部使用：按 Error 对象身份登记在模块私有的 WeakMap 里，用户代码读不到也伪造不了。
'use strict';

const errorCodes = new WeakMap();

function tagError(err, code) {
  if (err && typeof err === 'object') errorCodes.set(err, code);
  return err;
}

function getErrorCode(err) {
  return err && typeof err === 'object' ? (errorCodes.get(err) ?? null) : null;
}

module.exports = { tagError, getErrorCode };
