'use strict';

// 纯 Node 24 单元测试：直接校验 runtime/src/errors.cjs 的 classifyUserError 全部 169 条分类规则。
// 零第三方依赖，且位于 runtime/test/ 下，不参与 plugin/bin/agy-ptc-runtime.cjs 的源码哈希计算。
const assert = require('node:assert/strict');
const cp = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const util = require('node:util');
const vm = require('node:vm');

const { classifyUserError } = require('../src/errors.cjs');

const execFile = util.promisify(cp.execFile);
const exec = util.promisify(cp.exec);
const node = process.execPath;

const FS_CODES = [
  'ENOENT',
  'EACCES',
  'EPERM',
  'EISDIR',
  'ENOTDIR',
  'EEXIST',
  'EBUSY',
  'EMFILE',
  'ENFILE',
  'ENOSPC',
  'EINVAL',
  'ENOTEMPTY',
  'EXDEV',
  'ENAMETOOLONG',
  'EROFS',
  'ELOOP',
  'EBADF',
];

const FS_SYSCALLS = [
  'open',
  'stat',
  'lstat',
  'fstat',
  'scandir',
  'read',
  'write',
  'mkdir',
  'mkdtemp',
  'rmdir',
  'unlink',
  'rename',
  'copyfile',
  'access',
  'chmod',
  'chown',
  'realpath',
  'readlink',
  'symlink',
  'link',
  'truncate',
  'utime',
  'watch',
  'opendir',
  'ftruncate',
  'close',
  'fsync',
  'fdatasync',
  'futime',
  'fchmod',
  'fchown',
];

const FS_FD_SYSCALLS = new Set([
  'read',
  'write',
  'fstat',
  'opendir',
  'ftruncate',
  'close',
  'fsync',
  'fdatasync',
  'futime',
  'fchmod',
  'fchown',
]);

function sysErr(props) {
  return Object.assign(new Error('x'), props);
}

function captureSync(fn) {
  try {
    fn();
  } catch (err) {
    return err;
  }
  assert.fail('expected synchronous function to throw');
}

async function captureAsync(fn) {
  try {
    await fn();
  } catch (err) {
    return err;
  }
  assert.fail('expected async function to reject');
}

async function withTempDirAsync(fn) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'agy-ptc-sub-'));
  try {
    return await fn(dir);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
}

async function main() {
  const exitListenersBefore = process.listenerCount('exit');
  let passed = 0;

  function expectSubcode(label, err, want) {
    const got = classifyUserError(err);
    assert.equal(got, want, `${label}: expected ${want}, got ${got}`);
    passed += 1;
  }

  // 1. module_not_found (2)
  expectSubcode(
    'module_not_found cjs require',
    captureSync(() => require('agy-ptc-no-such-module')),
    'module_not_found',
  );
  expectSubcode(
    'module_not_found esm import',
    await captureAsync(() => import('agy-ptc-no-such-module')),
    'module_not_found',
  );

  // 2. fs_error: 真实 Node fs 抛错 (15)，均使用 try ... finally 即时清理临时目录
  const fsRealCases = [
    ['readFileSync missing', (dir) => fs.readFileSync(path.join(dir, 'missing'))],
    ['fs.promises.readFile missing', (dir) => fs.promises.readFile(path.join(dir, 'missing'))],
    ['mkdirSync existing dir', (dir) => fs.mkdirSync(dir)],
    [
      'rmdirSync non-empty dir',
      (dir) => {
        fs.writeFileSync(path.join(dir, 'f'), '');
        fs.rmdirSync(dir);
      },
    ],
    // 基于 fd 的读不附带 path
    ['readFileSync dir (EISDIR)', (dir) => fs.readFileSync(dir)],
    // ERR_FS_*：直接原型的构造器不是原生函数，只看 code
    ['rmSync dir (ERR_FS_EISDIR)', (dir) => fs.rmSync(dir)],
    // Node 24 下新增覆盖：opendir 无 path、mkdtemp 带 path、无效 fd 触发 EBADF
    ['opendirSync missing', (dir) => fs.opendirSync(path.join(dir, 'missing'))],
    ['mkdtempSync missing parent', (dir) => fs.mkdtempSync(path.join(dir, 'missing', 'p-'))],
    ['readFileSync invalid fd', () => fs.readFileSync(999999)],
    ['ftruncateSync invalid fd', () => fs.ftruncateSync(999999)],
    ['closeSync invalid fd', () => fs.closeSync(999999)],
    ['fsyncSync invalid fd', () => fs.fsyncSync(999999)],
    ['fdatasyncSync invalid fd', () => fs.fdatasyncSync(999999)],
    ['futimesSync invalid fd', () => fs.futimesSync(999999, 0, 0)],
    ['fchmodSync invalid fd', () => fs.fchmodSync(999999, 0o644)],
  ];
  for (const [label, fn] of fsRealCases) {
    const err = await withTempDirAsync((dir) => captureAsync(async () => await fn(dir)));
    expectSubcode(`fs_error real: ${label}`, err, 'fs_error');
  }

  // Windows 下 fs.fchownSync(999999, 0, 0) 不抛错，用错误形状夹具覆盖 (1)
  expectSubcode('fs_error fchown shape', sysErr({ code: 'EBADF', syscall: 'fchown' }), 'fs_error');

  // 17 个 FS_CODES (17)
  for (const code of FS_CODES) {
    expectSubcode(`fs_error code ${code}`, sysErr({ code, syscall: 'open', path: 'p' }), 'fs_error');
  }

  // 31 个 syscall × 带/不带 path 正负矩阵 (62)
  for (const syscall of FS_SYSCALLS) {
    expectSubcode(`fs_error syscall ${syscall} with path`, sysErr({ code: 'EPERM', syscall, path: 'p' }), 'fs_error');
    const want = FS_FD_SYSCALLS.has(syscall) ? 'fs_error' : 'other';
    expectSubcode(`${want} syscall ${syscall} without path`, sysErr({ code: 'EPERM', syscall }), want);
  }

  // 3. assertion_error (2)
  expectSubcode(
    'assertion_error assert(false)',
    captureSync(() => require('assert')(false)),
    'assertion_error',
  );
  expectSubcode(
    'assertion_error strictEqual',
    captureSync(() => require('node:assert').strictEqual(1, 2)),
    'assertion_error',
  );

  // 4. child_process_error (12)：同步/异步报错先断言真实形状，避免误分类假绿
  expectSubcode(
    'cp execFileSync missing',
    captureSync(() => cp.execFileSync('agy-ptc-no-such-exe')),
    'child_process_error',
  );
  expectSubcode(
    'cp spawnSync syscall shape',
    sysErr({ code: 'ENOENT', syscall: 'spawnSync git', path: 'git' }),
    'child_process_error',
  );
  expectSubcode(
    'cp spawn syscall shape',
    sysErr({ code: 'ENOENT', syscall: 'spawn git', path: 'git' }),
    'child_process_error',
  );
  expectSubcode(
    'cp sync signal shape',
    sysErr({ pid: 123, output: [], status: null, signal: 'SIGTERM' }),
    'child_process_error',
  );
  {
    const err = captureSync(() => cp.execFileSync(node, ['-e', 'process.exit(3)']));
    assert.ok(err.code === undefined && err.status === 3 && Number.isInteger(err.pid) && Array.isArray(err.output));
    expectSubcode('cp execFileSync non-zero', err, 'child_process_error');
  }
  {
    const err = captureSync(() => cp.execSync(`"${node}" -e "process.exit(4)"`));
    assert.ok(err.code === undefined && err.status === 4 && Number.isInteger(err.pid) && Array.isArray(err.output));
    expectSubcode('cp execSync non-zero', err, 'child_process_error');
  }
  {
    const err = captureSync(() =>
      cp.execFileSync(node, ['-e', 'setTimeout(() => {}, 5000)'], { timeout: 100 }),
    );
    assert.ok(err.code === 'ETIMEDOUT' && typeof err.signal === 'string');
    expectSubcode('cp execFileSync timeout', err, 'child_process_error');
  }
  {
    const r = cp.spawnSync('agy-ptc-no-such-exe');
    assert.ok(r.error && r.error.code === 'ENOENT' && typeof r.error.syscall === 'string');
    expectSubcode('cp spawnSync missing r.error', r.error, 'child_process_error');
  }
  {
    const err = await captureAsync(() => execFile(node, ['-e', 'process.exit(5)']));
    assert.ok(err.code === 5 && typeof err.cmd === 'string' && typeof err.killed === 'boolean');
    expectSubcode('cp async execFile non-zero', err, 'child_process_error');
  }
  {
    const err = await captureAsync(() => exec(`"${node}" -e "process.exit(6)"`));
    assert.ok(err.code === 6 && typeof err.cmd === 'string' && typeof err.killed === 'boolean');
    expectSubcode('cp async exec non-zero', err, 'child_process_error');
  }
  {
    const err = await captureAsync(() =>
      execFile(node, ['-e', 'setTimeout(() => {}, 5000)'], { timeout: 100 }),
    );
    assert.ok(
      err.code === null &&
        typeof err.signal === 'string' &&
        typeof err.cmd === 'string' &&
        typeof err.killed === 'boolean',
    );
    expectSubcode('cp async execFile timeout', err, 'child_process_error');
  }
  {
    const err = await captureAsync(() =>
      exec(`"${node}" -e "process.stdout.write('x'.repeat(2048))"`, { maxBuffer: 64 }),
    );
    assert.equal(err.code, 'ERR_CHILD_PROCESS_STDIO_MAXBUFFER');
    expectSubcode('cp async exec maxBuffer', err, 'child_process_error');
  }

  // 5. syntax_error (3)
  expectSubcode(
    'syntax_error JSON.parse',
    captureSync(() => JSON.parse('{')),
    'syntax_error',
  );
  expectSubcode(
    'syntax_error eval',
    captureSync(() => eval('if (')),
    'syntax_error',
  );
  expectSubcode('syntax_error manual', new SyntaxError('x'), 'syntax_error');

  // 6. type_error (5)
  expectSubcode(
    'type_error null.x',
    captureSync(() => null.x),
    'type_error',
  );
  expectSubcode(
    'type_error path.join(1)',
    captureSync(() => path.join(1)),
    'type_error',
  );
  expectSubcode(
    'type_error vm null.x',
    captureSync(() => vm.runInNewContext('null.x')),
    'type_error',
  );
  expectSubcode('type_error vm new TypeError', vm.runInNewContext('new TypeError("x")'), 'type_error');
  expectSubcode(
    'type_error with cp fields',
    Object.assign(new TypeError('x'), { pid: 1, output: [], status: 1 }),
    'type_error',
  );

  // 7. reference_error (2)
  expectSubcode(
    'reference_error main realm',
    captureSync(() => {
      // eslint-disable-next-line no-undef
      return agyPtcUndefinedName;
    }),
    'reference_error',
  );
  expectSubcode(
    'reference_error vm realm',
    captureSync(() => vm.runInNewContext('agyPtcUndefinedName')),
    'reference_error',
  );

  // 8. range_error (3)
  expectSubcode(
    'range_error Buffer.alloc(-1)',
    captureSync(() => Buffer.alloc(-1)),
    'range_error',
  );
  expectSubcode(
    'range_error new Array(-1)',
    captureSync(() => new Array(-1)),
    'range_error',
  );
  expectSubcode(
    'range_error stack overflow',
    captureSync(() => {
      (function f() {
        f();
      })();
    }),
    'range_error',
  );

  // 9. thrown_error (6)
  expectSubcode('thrown_error new Error', new Error('x'), 'thrown_error');
  expectSubcode('thrown_error vm Error', vm.runInNewContext('new Error("x")'), 'thrown_error');
  expectSubcode(
    'thrown_error hostile message getter',
    Object.defineProperty(new Error('x'), 'message', {
      get() {
        throw new Error('y');
      },
    }),
    'thrown_error',
  );
  expectSubcode(
    'thrown_error sync cp NaN pid',
    Object.assign(new Error('x'), { pid: NaN, output: [], status: 1 }),
    'thrown_error',
  );
  expectSubcode(
    'thrown_error sync cp Infinity pid',
    Object.assign(new Error('x'), { pid: Infinity, output: [], status: 1 }),
    'thrown_error',
  );
  expectSubcode(
    'thrown_error sync cp status 0',
    Object.assign(new Error('x'), { pid: 1, output: [], status: 0 }),
    'thrown_error',
  );

  // 10. other 负例 (31 + 5 = 36)
  class E extends Error {}
  class Sub extends Error {
    pid = 1;
    output = [];
    status = 1;
  }
  class Fake extends Error {
    name = 'TypeError';
  }
  class SubTE extends TypeError {}
  class SubSE extends SyntaxError {
    name = 'SyntaxError';
  }

  const otherCases = [
    ['plain string', 'plain'],
    ['null', null],
    ['undefined', undefined],
    ['fake ENOENT object', { code: 'ENOENT', syscall: 'open', path: 'p' }],
    ['fake MODULE_NOT_FOUND object', { code: 'MODULE_NOT_FOUND', name: 'TypeError' }],
    ['fake ERR_ASSERTION object', { code: 'ERR_ASSERTION' }],
    ['Object.create(TypeError.prototype)', Object.create(TypeError.prototype)],
    ['Proxy wrapping TypeError', new Proxy(new TypeError('x'), {})],
    ['subclass E extends Error', new E('x')],
    ['subclass Sub with cp fields', new Sub('x')],
    ['subclass Fake with name=TypeError', new Fake('x')],
    ['subclass SubTE extends TypeError', new SubTE('x')],
    ['subclass SubSE extends SyntaxError', new SubSE('x')],
    ['Error with name=TypeError', Object.assign(new Error('x'), { name: 'TypeError' })],
    ['TypeError with name=Custom', Object.assign(new TypeError('x'), { name: 'Custom' })],
    ['Error with null prototype', Object.setPrototypeOf(new Error('x'), null)],
    [
      'Error with 3-step proto chain',
      Object.setPrototypeOf(new Error('x'), Object.assign(Object.create(Error.prototype), { constructor: Error })),
    ],
    [
      'Error with 1-step null-base proto',
      Object.setPrototypeOf(new Error('x'), Object.assign(Object.create(null), { constructor: Error, name: 'Error' })),
    ],
    ['URIError decodeURIComponent', captureSync(() => decodeURIComponent('%'))],
    [
      'hostile name getter',
      Object.defineProperty(new TypeError('x'), 'name', {
        get() {
          throw new Error('y');
        },
      }),
    ],
    [
      'hostile code getter',
      Object.defineProperty(new Error('x'), 'code', {
        get() {
          throw new Error('y');
        },
      }),
    ],
    [
      'hostile syscall getter',
      Object.defineProperty(Object.assign(new Error('x'), { code: 'ENOENT' }), 'syscall', {
        get() {
          throw new Error('y');
        },
      }),
    ],
    [
      'hostile pid getter',
      Object.defineProperty(new Error('x'), 'pid', {
        get() {
          throw new Error('y');
        },
      }),
    ],
    [
      'hostile cmd getter',
      Object.defineProperty(Object.assign(new Error('x'), { code: 1 }), 'cmd', {
        get() {
          throw new Error('y');
        },
      }),
    ],
    [
      'hostile getPrototypeOf proxy',
      Object.setPrototypeOf(
        new Error('x'),
        new Proxy(
          {},
          {
            getPrototypeOf() {
              throw 1;
            },
          },
        ),
      ),
    ],
    ['non-string code 42', Object.assign(new Error('x'), { code: 42 })],
    ['non-string code null', Object.assign(new Error('x'), { code: null })],
    ['async cp code 0', Object.assign(new Error('x'), { cmd: 'x', killed: false, code: 0 })],
    ['async cp code NaN', Object.assign(new Error('x'), { cmd: 'x', killed: false, code: NaN })],
    ['async cp code Infinity', Object.assign(new Error('x'), { cmd: 'x', killed: false, code: Infinity })],
    ['spoofed startsWith code', Object.assign(new Error('x'), { code: { startsWith: () => true } })],
  ];
  for (const [label, err] of otherCases) {
    expectSubcode(`other: ${label}`, err, 'other');
  }

  const otherSysProps = [
    { code: 'E', syscall: 'spawn-task' },
    { code: 'EPERM', syscall: 'open', path: 1 },
    { code: 'EPERM', path: 'p' },
    { code: 'ETIMEDOUT', syscall: 'read' },
    { code: 'X_ERR_FS_', syscall: 'open', path: 'p' },
  ];
  for (const props of otherSysProps) {
    expectSubcode(`other sys: ${JSON.stringify(props)}`, sysErr(props), 'other');
  }

  // 11. 错误码类先于构造器类 (3)
  expectSubcode(
    'precedence: TypeError + ENOENT => fs_error',
    Object.assign(new TypeError('x'), { code: 'ENOENT', syscall: 'open', path: 'p' }),
    'fs_error',
  );
  expectSubcode(
    'precedence: RangeError + ERR_FS_FILE_TOO_LARGE => fs_error',
    Object.assign(new RangeError('x'), { code: 'ERR_FS_FILE_TOO_LARGE' }),
    'fs_error',
  );
  expectSubcode(
    'precedence: SyntaxError + MODULE_NOT_FOUND => module_not_found',
    Object.assign(new SyntaxError('x'), { code: 'MODULE_NOT_FOUND' }),
    'module_not_found',
  );

  assert.equal(passed, 169, `expected 169 classifyUserError rules, ran ${passed}`);
  assert.equal(
    process.listenerCount('exit'),
    exitListenersBefore,
    'must not accumulate process exit listeners',
  );
  console.log(`errors.test.cjs: ${passed}/169 passed`);
}

main().catch((err) => {
  console.error(err);
  process.exitCode = 1;
});
