// 任务负载：监管进程经 stdin 写入一段 JSON 后关闭 stdin。
// 字段（新增字段在这里一行加一个说明）：
//   kind        'code' | 'argv'（run 工具）
//   code        kind 为 'code' 时：程序正文（JavaScript 异步函数体）
//   argv        kind 为 'argv' 时：可执行文件加参数（非空，首元素非空），由 argv.cjs 直启
//   metaPath    元数据文件路径
//   returnPath  返回值文件路径
//   nodeOptions 宿主环境里 NODE_OPTIONS 的原值（监管进程已从 Node 环境里移除它）；没有时为 null。
//               helper 把它还给自己启动的命令
//   scriptDir   （仅 'code'）bash() 临时脚本目录：<agy-ptc 临时根>\bash-scripts（启动清理删除其中所有过期的直接文件）
//   helperConcurrency （仅 'code'）run()/pwsh()/bash() 的并发上限；缺失或不是正整数时按 8
//   stashDir    （仅 'code'）store()/load() 的暂存目录（不一定已存在）；null 表示本次不可用
//   stashKeyCap、stashDirCap、stashMaxKeys （仅 'code'）暂存的单键字节、合计字节和键数上限
'use strict';
const fs = require('node:fs');

function readAllStdin() {
  const chunks = [];
  const buf = Buffer.alloc(64 * 1024);
  for (;;) {
    let n;
    try {
      n = fs.readSync(0, buf, 0, buf.length, null);
    } catch (e) {
      if (e.code === 'EOF') break; // Windows 管道写端关闭
      if (e.code === 'EAGAIN') continue;
      throw e;
    }
    if (n === 0) break;
    chunks.push(Buffer.from(buf.subarray(0, n)));
  }
  return Buffer.concat(chunks).toString('utf8');
}

function readPayload() {
  return JSON.parse(readAllStdin());
}

module.exports = { readPayload };
