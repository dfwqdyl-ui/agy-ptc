// 把 runtime/src 打包成单文件 plugin/bin/agy-ptc-runtime.cjs。
//
// 产物第一行是标识行：`// agy-ptc-runtime version=<版本> source-hash=<哈希>`。
// - 版本只有一个来源：仓库根目录 Cargo.toml 的 [package] version，构建时注入运行时，运行时在元数据里回显。
// - 源码哈希覆盖 src/ 下全部文件、本脚本和 package.json（换行统一成 LF 后计算 FNV-1a 64）。
//   哈希只在这里实现：`npm run check`、package.ps1 和 Rust 测试 tests/runtime_bundle.rs 都调用 `--check`。
//
// 用法：node build.cjs        构建
//       node build.cjs --check 只校验产物是否与源码一致
'use strict';
const fs = require('node:fs');
const path = require('node:path');

const ROOT = __dirname;
const REPO = path.resolve(ROOT, '..');
const OUT = path.join(REPO, 'plugin', 'bin', 'agy-ptc-runtime.cjs');

function cargoVersion() {
  const toml = fs.readFileSync(path.join(REPO, 'Cargo.toml'), 'utf8');
  const m = toml.match(/^\[package\][\s\S]*?^version\s*=\s*"([^"]+)"/m);
  if (!m) throw new Error('cannot find [package] version in Cargo.toml');
  return m[1];
}

function listFiles(dir, rel = '') {
  const out = [];
  for (const e of fs.readdirSync(path.join(dir, rel), { withFileTypes: true })) {
    const r = rel ? rel + '/' + e.name : e.name;
    if (e.isDirectory()) out.push(...listFiles(dir, r));
    else out.push(r);
  }
  return out;
}

// FNV-1a 64，输入是 "相对路径\n内容\n" 依次拼接（路径用 /，按字节序排序；内容 CRLF → LF）
function sourceHash() {
  const files = listFiles(path.join(ROOT, 'src')).map((f) => 'src/' + f);
  files.push('build.cjs', 'package.json');
  files.sort((a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b)));
  let h = 0xcbf29ce484222325n;
  const feed = (buf) => {
    for (const b of buf) {
      h ^= BigInt(b);
      h = (h * 0x100000001b3n) & 0xffffffffffffffffn;
    }
  };
  for (const f of files) {
    const text = fs.readFileSync(path.join(ROOT, f), 'utf8').replace(/\r\n/g, '\n');
    feed(Buffer.from(f + '\n' + text + '\n', 'utf8'));
  }
  return h.toString(16).padStart(16, '0');
}

function header() {
  return `// agy-ptc-runtime version=${cargoVersion()} source-hash=${sourceHash()}`;
}

if (process.argv.includes('--check')) {
  const first = fs.existsSync(OUT) ? fs.readFileSync(OUT, 'utf8').split('\n', 1)[0] : '(missing)';
  if (first !== header()) {
    console.error(`stale bundle: ${OUT}\n  have: ${first}\n  want: ${header()}\nrun: npm run build`);
    process.exit(1);
  }
  console.log('bundle up to date');
  process.exit(0);
}

require('esbuild').buildSync({
  entryPoints: [path.join(ROOT, 'src', 'bootstrap.cjs')],
  bundle: true,
  platform: 'node',
  format: 'cjs',
  target: 'node24',
  outfile: OUT,
  legalComments: 'none',
  charset: 'utf8',
  banner: { js: header() },
  define: { __AGY_PTC_VERSION__: JSON.stringify(cargoVersion()) },
});
// esbuild 产物用 LF；.gitattributes 也固定 LF 入库
console.log(`built ${OUT}`);
