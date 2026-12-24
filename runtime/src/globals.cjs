// 注入给程序的全局：run、pwsh、bash、store、load，以及基于 cwd 创建的 require。spec 实现决策 1.3。
// Node 进程本身就以请求的 cwd 启动，所以 process.cwd() 就是程序的工作目录。
'use strict';
const path = require('node:path');
const { createRequire } = require('node:module');

function installGlobals(helper, stash) {
  globalThis.run = helper.run;
  globalThis.pwsh = helper.pwsh;
  globalThis.bash = helper.bash;
  globalThis.store = stash.store;
  globalThis.load = stash.load;
  // 文件不必存在：只用它的目录作为模块解析起点（cwd 及其上级的 node_modules）
  globalThis.require = createRequire(path.join(process.cwd(), '__agy_ptc_program__.js'));
}

module.exports = { installGlobals };
