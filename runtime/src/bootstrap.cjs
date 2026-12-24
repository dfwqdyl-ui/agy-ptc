// 引导脚本（运行时入口）：读负载 → 接管 console → 执行 → 写结果文件 → 退出。spec 实现决策 1.3。
'use strict';
const { readPayload } = require('./payload.cjs');
const { installConsole } = require('./console.cjs');
const { warmupDynamicImport, runProgram, isCompileSyntaxError } = require('./program.cjs');
const result = require('./result.cjs');
const { getErrorCode } = require('./errors.cjs');
const helper = require('./helper.cjs');
const stash = require('./stash.cjs');
const { installGlobals } = require('./globals.cjs');
const { runArgv } = require('./argv.cjs');

const payload = readPayload();
result.init(payload);

function bootstrap() {
  // 进入用户代码/子命令前的运行时受控初始化：异常一律归为 runtime_internal_error
  try {
    installConsole();
    const limit = payload.helperConcurrency;
    // AGY_PTC_PWSH、AGY_PTC_BASH、AGY_PTC_TEST_NO_GIT_REGISTRY 在程序运行前读一次（登记在 src/config.rs）：
    // 程序改 process.env 不影响定位
    helper.configure({
      nodeOptions: payload.nodeOptions ?? null,
      pwshOverride: process.env.AGY_PTC_PWSH || null,
      bashOverride: process.env.AGY_PTC_BASH || null,
      gitRegistry: !process.env.AGY_PTC_TEST_NO_GIT_REGISTRY,
      scriptDir: payload.scriptDir ?? null,
      // taskkill.exe 所在的系统目录同样在程序运行前取一次
      systemRoot: process.env.SystemRoot || 'C:\\Windows',
      ...(Number.isInteger(limit) && limit > 0 && { concurrency: limit }),
    });

    // 未捕获异常和未处理拒绝都转成带行号的错误结果（元数据只写一次，先到先得）
    process.on('uncaughtException', (err) => result.fail(err, getErrorCode(err) ?? 'unattributed_uncaught'));
    process.on('unhandledRejection', (reason) =>
      result.fail(reason, getErrorCode(reason) ?? 'unattributed_uncaught'),
    );
  } catch (err) {
    result.fail(err, 'runtime_internal_error');
    return;
  }

  if (payload.kind === 'code') {
    runCode(payload.code);
  } else if (payload.kind === 'argv') {
    runArgv(payload.argv, helper, result);
  } else {
    result.fail(new Error(`unsupported payload kind: ${payload.kind}`), 'unsupported_payload_kind');
  }
}

function runCode(code) {
  try {
    result.setStatsProvider(helper.getStats);
    result.setCommitHook(helper.closeQueue);
    stash.configure({
      dir: payload.stashDir ?? null,
      keyCap: payload.stashKeyCap,
      dirCap: payload.stashDirCap,
      maxKeys: payload.stashMaxKeys,
    });
    result.setStashProvider(stash.getStats);
    installGlobals(helper, stash);

    // 包装 process.exit：先置"显式退出"标志再真正退出；exit 事件里按标志写元数据（正常完成 + 退出码）。
    // 运行时自己的退出走 result.cjs 里保存的原始 process.exit，不置标志。
    let explicitExit = false;
    const originalExit = process.exit;
    process.exit = function exit(...args) {
      explicitExit = true;
      try {
        // 原样转发参数：显式传 undefined 会把 process.exitCode 清掉
        return originalExit.apply(process, args);
      } catch (e) {
        explicitExit = false; // 参数非法时 Node 同步抛错、并不退出
        throw e;
      }
    };
    process.on('exit', (code) => {
      if (explicitExit) result.exited(code);
    });

    // 提升默认栈帧下限以保住经 ESM 加载器深层调用栈传播后的用户调用帧；非数字或冻结属性则跳过
    try {
      if (typeof Error.stackTraceLimit === 'number' && Error.stackTraceLimit < 32) {
        Error.stackTraceLimit = 32;
      }
    } catch {
      // 允许行号降级
    }

    // 程序函数还没返回、事件循环却已耗尽（例如 await 了永远不会完成的 Promise）：显式退出不触发 beforeExit，
    // 正常完成和出错时元数据已写好、退出在等 stdout 刷出（循环未空），所以这里只剩"程序未执行完"一种情况
    process.on('beforeExit', () => result.unfinished());
  } catch (err) {
    result.fail(err, 'runtime_internal_error');
    return;
  }

  // 先预热默认动态导入加载器以消费进程级一次性实验告警，再编译并执行用户代码。
  // 正常完成要等一个宏任务再提交：本轮留下的未处理拒绝在微任务清空后才报出（unhandledRejection），
  // 先让它写成错误结果（元数据只写一次，先到先得）
  warmupDynamicImport().then(
    () =>
      runProgram(code).then(
        (value) => setImmediate(() => result.complete(value)),
        (err) =>
          result.fail(
            err,
            isCompileSyntaxError(err) ? 'js_syntax_error' : (getErrorCode(err) ?? 'user_runtime_error'),
          ),
      ),
    (err) => result.fail(err, 'runtime_internal_error'),
  );
}

bootstrap();
