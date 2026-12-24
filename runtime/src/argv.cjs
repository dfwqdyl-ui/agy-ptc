// argv 类型的负载（run 工具）：用与 run() 相同的 prepareCommand、launchPrepared 启动命令，不经并发队列，spec 实现决策 1.3。
// - 命令的 stdout 和 stderr 都直接接到 Node 自己的 fd 1 上：按到达顺序合并，不经 Node 缓存，
//   整段超时被强杀时已输出的内容都已在监管进程手里。
// - 命令退出：元数据记为正常完成并记录退出码（result.exited）；非零码由监管进程渲染成 [exit N]。
// - 启动失败（找不到可执行文件、无权限、参数被拒）：元数据记为错误（result.fail，不带行号），
//   而不是退出码，以免被监管进程误判为 Node 崩溃。
'use strict';
const { getErrorCode } = require('./errors.cjs');

function runArgv(argv, helper, result) {
  const [file, ...args] = argv;
  let prepared;
  let child;
  try {
    prepared = helper.prepareCommand(file, args, {}, 'run');
    child = helper.launchPrepared(prepared, ['ignore', 1, 1]);
  } catch (e) {
    result.fail(e, getErrorCode(e) ?? 'cmd_spawn_failed');
    return;
  }
  // 启动失败时可能先后收到 error 和 close：先到的事件决定结果
  let settled = false;
  child.on('error', (e) => {
    if (settled) return;
    settled = true;
    result.fail(new Error(`run: cannot start ${file}: ${e.message}`), helper.classifySpawnError(prepared));
  });
  child.on('exit', (code) => {
    if (settled) return;
    settled = true;
    // 子进程退出后 Node 不再持有任何句柄，事件循环清空后以 0 退出。
    // code 为 null（被信号杀死）在 Windows 上实际走不到：整段超时走的是 Job 终止，Node 自己也一起被杀
    result.exited(code ?? 1);
  });
}

module.exports = { runArgv };
