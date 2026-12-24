// 跨调用暂存：注入给程序的同步全局 store(key, value) 与 load(key)。
// - 目录由监管进程按"MCP 会话 + 真实 cwd"定好，经负载下发；程序不调用这两个函数时不访问它，首次 store 才创建。
// - 每个键一个 JSON 文件 k-<键的十六进制>.json：区分大小写，也避开 NUL、CON 这类 Windows 保留名。
// - 同一目录可能被并行的 run_code 同时使用：所有文件读写都在 .dir.lock 目录锁里做，序列化和解析放在锁外
//   （toJSON 可以很慢，也可以再调 store）。
// - 底层文件错误一律换成固定文案的 stash_io_error，不带路径和内容。
// fs 一律以 fs.xxxSync 形式调用：测试靠包装它们把某一步停住。
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const { tagError, getErrorCode } = require('./errors.cjs');

const KEY_RE = /^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$/;
const LOCK_WAIT_MS = 5000;
/** 建好锁目录到建好 owner 之间的宽限：超过它还没有 owner，说明建锁的进程已死。 */
const LOCK_SETUP_MS = 500;
const LEFTOVER_AGE_MS = 300_000;
const RENAME_RETRIES = 5;
/** 取锁途中遇到这些错误说明别人抢先了一步，算这一轮没取到。 */
const LOCK_LOST = new Set(['ENOENT', 'EEXIST', 'EPERM', 'EACCES', 'EBUSY']);
/** 杀毒软件之类短暂占用目标文件。 */
const TRANSIENT = new Set(['EACCES', 'EPERM', 'EBUSY']);

let config = { dir: null, keyCap: 0, dirCap: 0, maxKeys: 0 };
let seq = 0;
// 只计成功的操作；不记键名和内容
const stats = { writes: 0, reads: 0, hits: 0, deletes: 0 };

/** 由引导脚本按负载配置一次。 */
function configure(c) {
  config = c;
}

/** 写进 meta.json 的计数；没用过暂存时为 undefined。 */
function getStats() {
  return Object.values(stats).some((n) => n > 0) ? { ...stats } : undefined;
}

function sleep(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

function uniqueName(prefix) {
  const rand = require('node:crypto').randomBytes(4).toString('hex');
  return path.join(config.dir, `${prefix}-${process.pid}-${++seq}-${rand}`);
}

/** 键合法且本次有暂存目录可用，否则抛错。 */
function checkCall(key, name) {
  if (typeof key !== 'string' || !KEY_RE.test(key)) {
    throw tagError(
      new TypeError(`${name}: key must be 1-64 characters from A-Z a-z 0-9 . _ - and must not start with "."`),
      'stash_invalid_key',
    );
  }
  if (config.dir === null) throw ioError(name);
}

function targetOf(key) {
  return path.join(config.dir, `k-${Buffer.from(key, 'utf8').toString('hex')}.json`);
}

function quotaError(name, what) {
  return tagError(
    new RangeError(`${name}: stash quota exceeded: ${what}; store less, or delete keys with store(key, undefined)`),
    'stash_quota_exceeded',
  );
}

function ioError(name) {
  return tagError(
    new Error(`${name}: the stash directory is not accessible; regenerate the intermediate result without it`),
    'stash_io_error',
  );
}

/** 执行 fn，把没有归因码的（底层文件）错误换成固定文案。 */
function guardIo(name, fn) {
  try {
    return fn();
  } catch (e) {
    throw getErrorCode(e) ? e : ioError(name);
  }
}

/** 暂存目录是否存在；只有 ENOENT 算不存在。 */
function dirExists() {
  try {
    fs.statSync(config.dir);
    return true;
  } catch (e) {
    if (e.code === 'ENOENT') return false;
    throw e;
  }
}

/**
 * 持有目录锁执行 fn。持锁就是开着 .dir.lock\owner 的句柄：目录里有打开的句柄时 NTFS 拒绝给目录改名，
 * 所以改得动名字的一定是没人持有的锁（持有者已放锁或已死），等待者靠改名接管，不需要判断持有者死活。
 * 放锁只关句柄，不碰锁目录的路径：关掉的那一刻别人可能已经接管并在同一路径建了新锁。
 */
function withLock(fn) {
  const fd = acquireLock();
  try {
    fs.writeSync(fd, String(process.pid));
    return fn();
  } finally {
    try {
      fs.closeSync(fd);
    } catch {}
  }
}

function acquireLock() {
  const lockDir = path.join(config.dir, '.dir.lock');
  const owner = path.join(lockDir, 'owner');
  const deadline = performance.now() + LOCK_WAIT_MS;
  for (;;) {
    const fd = tryLock(lockDir, owner);
    if (fd !== null) return fd;
    const reclaimed = tryReclaim(lockDir, owner);
    if (performance.now() >= deadline) throw new Error('stash lock timeout');
    // 放锁不删锁目录，所以常见情形是接管一把没人持有的锁：接管后立即重试，不休眠
    if (!reclaimed) sleep(2 + Math.random() * 18);
  }
}

/** 建锁目录并打开 owner；返回句柄，被别人占着时返回 null。 */
function tryLock(lockDir, owner) {
  try {
    fs.mkdirSync(lockDir);
  } catch (e) {
    if (e.code === 'EEXIST') return null;
    throw e;
  }
  try {
    return fs.openSync(owner, 'wx');
  } catch (e) {
    if (LOCK_LOST.has(e.code)) return null;
    throw e;
  }
}

/** 把没人持有的锁目录改名移走再删掉；改名成功的最多一个。有人持有时改名失败，返回 false。 */
function tryReclaim(lockDir, owner) {
  const stale = uniqueName('.stale');
  try {
    // 没有 owner 的锁目录可能是别人刚建、还没来得及打开 owner
    if (!fs.existsSync(owner) && Date.now() - fs.statSync(lockDir).mtimeMs <= LOCK_SETUP_MS) return false;
    fs.renameSync(lockDir, stale);
  } catch (e) {
    if (LOCK_LOST.has(e.code)) return false;
    throw e;
  }
  removeQuietly(stale);
  return true;
}

function removeQuietly(p) {
  try {
    fs.rmSync(p, { recursive: true, force: true });
  } catch {}
}

/** 清掉被强杀的进程留下的临时文件和锁目录（持锁时调用：此刻没有别人在写临时文件）。 */
function sweepLeftovers(names) {
  const cutoff = Date.now() - LEFTOVER_AGE_MS;
  for (const n of names) {
    if (!n.startsWith('.t-') && !n.startsWith('.stale-')) continue;
    const p = path.join(config.dir, n);
    try {
      if (fs.statSync(p).mtimeMs < cutoff) removeQuietly(p);
    } catch {}
  }
}

function serialize(value) {
  let json;
  try {
    json = JSON.stringify(value);
  } catch {}
  if (json === undefined) {
    throw tagError(
      new TypeError(
        'store: value is not JSON-serializable (function, symbol, BigInt, circular reference or a throwing toJSON)',
      ),
      'stash_not_serializable',
    );
  }
  // 每个 UTF-16 码元至少编码成 1 字节：明显超限的不必再编码一遍
  const buf = json.length > config.keyCap ? null : Buffer.from(json, 'utf8');
  if (!buf || buf.length > config.keyCap) {
    throw quotaError('store', `the value is over the per-key limit of ${config.keyCap} bytes of JSON`);
  }
  return buf;
}

/** 提交后的合计字节和键数不能超限；覆盖时减去旧值、键数不变。 */
function checkQuota(names, target, size) {
  let total = size;
  let keys = 1;
  for (const n of names) {
    if (!/^k-[0-9a-f]+\.json$/.test(n)) continue;
    const p = path.join(config.dir, n);
    if (p === target) continue;
    keys++;
    total += fs.statSync(p).size;
  }
  if (total > config.dirCap) throw quotaError('store', `all keys together would be over ${config.dirCap} bytes`);
  // 覆盖已有的键不增加键数，总是允许
  if (keys > config.maxKeys && !names.includes(path.basename(target))) {
    throw quotaError('store', `there would be more than ${config.maxKeys} keys`);
  }
}

/** 先写临时文件再改名替换：任何一步失败旧值都完好。 */
function replaceFile(target, buf) {
  const tmp = uniqueName('.t');
  try {
    fs.writeFileSync(tmp, buf, { flag: 'wx' });
    for (let i = 1; ; i++) {
      try {
        fs.renameSync(tmp, target);
        return;
      } catch (e) {
        if (i > RENAME_RETRIES || !TRANSIENT.has(e.code)) throw e;
        sleep(10 * i);
      }
    }
  } catch (e) {
    removeQuietly(tmp);
    throw e;
  }
}

/** store(key, value)：保存一份 JSON，供同一会话、同一 cwd 的后续 run_code 读取；value 为 undefined 时删除。 */
function store(key, value) {
  checkCall(key, 'store');
  if (value === undefined) {
    guardIo('store', () => {
      if (dirExists()) withLock(() => removeKey(targetOf(key)));
    });
    stats.deletes++;
    return;
  }
  const buf = serialize(value);
  guardIo('store', () => {
    fs.mkdirSync(config.dir, { recursive: true });
    withLock(() => {
      const names = fs.readdirSync(config.dir);
      sweepLeftovers(names);
      const target = targetOf(key);
      checkQuota(names, target, buf.length);
      replaceFile(target, buf);
    });
  });
  stats.writes++;
}

function removeKey(target) {
  try {
    fs.unlinkSync(target);
  } catch (e) {
    if (e.code !== 'ENOENT') throw e;
  }
  sweepLeftovers(fs.readdirSync(config.dir));
}

/** load(key)：读回 store 保存的值；没有这个键时返回 undefined。 */
function load(key) {
  checkCall(key, 'load');
  const buf = guardIo('load', () => (dirExists() ? withLock(() => readKey(targetOf(key))) : null));
  let value;
  if (buf !== null) {
    try {
      value = JSON.parse(buf.toString('utf8'));
    } catch {
      throw tagError(
        new Error('load: the stored value is corrupt; regenerate the intermediate result and store() it again'),
        'stash_corrupt',
      );
    }
    stats.hits++;
  }
  stats.reads++;
  return value;
}

/** 键文件的全部字节；不存在时为 null。 */
function readKey(target) {
  let fd;
  try {
    fd = fs.openSync(target, 'r');
  } catch (e) {
    if (e.code === 'ENOENT') return null;
    throw e;
  }
  try {
    const st = fs.fstatSync(fd);
    if (!st.isFile()) throw new Error('stash entry is not a file');
    if (st.size > config.keyCap) {
      throw quotaError('load', `the stored value is over the per-key limit of ${config.keyCap} bytes`);
    }
    const buf = Buffer.alloc(st.size);
    let n = 0;
    while (n < buf.length) {
      const got = fs.readSync(fd, buf, n, buf.length - n, null);
      if (got === 0) break;
      n += got;
    }
    return buf.subarray(0, n);
  } finally {
    fs.closeSync(fd);
  }
}

module.exports = { configure, store, load, getStats };
