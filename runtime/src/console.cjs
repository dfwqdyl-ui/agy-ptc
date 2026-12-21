// 所有 console 方法和程序对 process.stderr 的写入，都按调用顺序写到 stdout 这一路。
// Node 自身的 stderr（fd 2）只剩致命诊断和 stdio: 'inherit' 的子进程输出，由监管进程附在结果里。
'use strict';
const { Console } = require('node:console');

function installConsole() {
  globalThis.console = new Console({ stdout: process.stdout, stderr: process.stdout, colorMode: false });
  process.stderr.write = process.stdout.write.bind(process.stdout);
}

module.exports = { installConsole };
