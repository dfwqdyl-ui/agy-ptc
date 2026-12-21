// 输出解码与规范化（与 agy-ptc 的解码、清洗规则对齐）
const utf8Fatal = new TextDecoder('utf-8', { fatal: true });
const gb = new TextDecoder('gb18030');
export function decode(buf) {
  try { return { text: utf8Fatal.decode(buf), enc: 'utf8' }; } catch { return { text: gb.decode(buf), enc: 'gb18030' }; }
}
export const stripAnsi = (s) => s.replace(/\x1b\][^\x07\x1b]*(\x07|\x1b\\)/g, '').replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '');
export function normalize(s) {
  return stripAnsi(s).replace(/\r\n/g, '\n').replace(/\r/g, '\n').split('\n').map((l) => l.replace(/[ \t]+$/, '')).join('\n').trim();
}
// 模拟 agy-ptc 的清洗：去 CSI/OSC，折叠 \r 覆盖行，保留 \r\n
export function cleanLikePtc(s) {
  return stripAnsi(s).split('\n').map((line) => {
    const crlf = line.endsWith('\r');
    const body = crlf ? line.slice(0, -1) : line;
    const parts = body.split('\r');
    return parts[parts.length - 1] + (crlf ? '\r' : '');
  }).join('\n');
}
// 基准不加 -OutputFormat Text 时，重定向的 stderr 是 CLIXML；还原成文本再比较
export function unclixml(s) {
  if (!s.startsWith('#< CLIXML')) return s;
  const out = [];
  for (const m of s.matchAll(/<S S="(?:Error|Warning|Information|Verbose|Debug)">([\s\S]*?)<\/S>/g)) out.push(m[1]);
  return out.join('').replace(/_x([0-9A-F]{4})_/g, (_, h) => String.fromCharCode(parseInt(h, 16)))
    .replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&quot;/g, '"').replace(/&apos;/g, "'").replace(/&amp;/g, '&');
}
export const bytes = (s) => Buffer.byteLength(s, 'utf8');
