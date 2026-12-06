#!/usr/bin/env node
// 引擎产物禁止项扫描：UTF-8 与 UTF-16LE 双计，计数必须为 0 才允许上传。
// 用法: node scripts/scan-engine-forbidden.mjs <binary>
// 只输出类别计数与首个命中偏移，不打印疑似令牌/标识原文；公开常量白名单单独列出供复核。
//
// 环境特有的禁止字面量（真实用户名、内部标识）不写入本脚本，改由环境变量注入：
//   ENGINE_FORBIDDEN_USER  逗号分隔的真实用户名；缺省为空。
//   ENGINE_FORBIDDEN_TASK  逗号分隔的内部标识（工作树名/事项 ID/会话 ID）；缺省为空。
// 示例：ENGINE_FORBIDDEN_USER='alice,bob' ENGINE_FORBIDDEN_TASK='abc123' node scripts/scan-engine-forbidden.mjs <binary>
// 通用规则（本机绝对路径、mvs_ 任务前缀、令牌、私有域名等）不依赖这两个变量。
// 用户名以路径形式出现时由 local-abs-path 的 [A-Za-z]:[\\/]Users[\\/] 规则检出；
// 非路径形式的单独用户名无法通用识别（姓名空间无限，通用模式必然误报），
// 故该类只由 ENGINE_FORBIDDEN_USER 按实际构建环境注入，缺省为空时不误报。
import fs from 'node:fs';

const file = process.argv[2];
if (!file) {
  console.error('usage: node scripts/scan-engine-forbidden.mjs <binary>');
  process.exit(2);
}
const buf = fs.readFileSync(file);

// 环境注入的字面量 -> 正则；缺省为空时该类不匹配任何内容。
const extraLits = (v) => (v || '').split(',').map((s) => s.trim()).filter(Boolean);
const escapeRe = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
const userLits = extraLits(process.env.ENGINE_FORBIDDEN_USER);
const taskLits = extraLits(process.env.ENGINE_FORBIDDEN_TASK);
const userIdentityRe = userLits.length
  ? new RegExp(userLits.map(escapeRe).join('|'), 'gi')
  : /(?!)/g;
const internalTaskRe = new RegExp(
  ['mvs_[0-9a-f]{16,}', ...taskLits.map(escapeRe)].join('|'), 'gi');

// UTF-16LE 字符串在 PE 中可能奇地址起始，0/1 两个对齐都扫，避免漏计。
const views = [
  { name: 'utf8', text: buf.toString('utf8') },
  { name: 'utf16le@0', text: buf.toString('utf16le') },
  { name: 'utf16le@1', text: buf.subarray(1).toString('utf16le') },
];

// 公开协议/COM 常量：不是设备标识，白名单排除但输出列入报告供复核。
const PUBLIC_CONSTANTS = new Set([
  '258eafa5-e914-47da-95ca-c5ab0dc85b11', // RFC 6455 WebSocket magic GUID
  '770aae78-f26f-4dba-a829-253c83d1b387', // DXGI IID_IDXGIFactory
]);

// 路径样序列判定：命中起点后连续可打印 ASCII >= 12 字符，且含 >= 2 个路径分隔符。
// 机器码字节偶然拼出的 D:\ 后跟不可打印字节，连续段 < 12，被排除；真实本机路径被保留。
const PATH_RUN_MIN = 12;
function isPathLike(text, index) {
  let j = index;
  const max = Math.min(text.length, index + 512);
  while (j < max) {
    const c = text.charCodeAt(j);
    if (c < 0x20 || c > 0x7e) break;
    j++;
  }
  const snippet = text.slice(index, j);
  if (snippet.length < PATH_RUN_MIN) return false;
  const head = snippet.slice(0, 80);
  const seps = (head.match(/[\\/]/g) || []).length;
  if (seps < 2) return false;
  // 代码/正则元字符不是路径段：d:\s* / d:/^(b|a)/i 等误报在此排除
  if (/[\^$*?()|[\]{}<>=+]/.test(head)) return false;
  // API 路由与模板占位不是本机文件系统路径
  if (/\/[vV]\d+\//.test(head) || /\{id\}/.test(head)) return false;
  // /Users/you/ /home/user/ 是演示占位名，不是真实用户主目录
  const u = head.match(/^[\\/](?:Users|users|home)[\\/]([^\\/]+)/);
  if (u && /^(you|user|username|\{.*\})$/i.test(u[1])) return false;
  return true;
}

// device-id 过滤：UUID 保留；MAC 只认 6 组统一分隔符的写法，
// 排除时间范围 HH:MM:SS-HH:MM:SS（20:00:00-23:59:59 曾误命中）。
function isDeviceId(v) {
  if (/^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/.test(v)) return true;
  return /^[0-9a-fA-F]{2}([:-])[0-9a-fA-F]{2}\1[0-9a-fA-F]{2}\1[0-9a-fA-F]{2}\1[0-9a-fA-F]{2}\1[0-9a-fA-F]{2}$/.test(v);
}

const PATTERNS = [
  { name: 'user-identity', re: userIdentityRe },
  { name: 'token', re: /(gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|sk-[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16}|-----BEGIN[ A-Z]*PRIVATE KEY-----)/g },
  { name: 'device-id', re: /([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}|([0-9a-fA-F]{2}[:-]){5}[0-9a-fA-F]{2})/g,
    allow: (m) => PUBLIC_CONSTANTS.has(m[0].toLowerCase()),
    filter: (m) => isDeviceId(m[0]) },
  { name: 'local-abs-path', re: /(D:[\\/])|([A-Za-z]:[\\/]Users[\\/])|([\\/](Users|home)[\\/])/gi,
    filter: (m, text) => {
      if (!isPathLike(text, m.index)) return false;
      // API 路由 /v1/users/... 不是本机路径：匹配点前紧邻 /v<digit>
      const before = text.slice(Math.max(0, m.index - 8), m.index);
      if (/\/[vV]\d+$/.test(before)) return false;
      return true;
    } },
  { name: 'internal-task', re: internalTaskRe },
  // 私有域名：主域名需以字母开头（排除数字串误命中），顶级域后加词边界（排除 JS 属性名），
  // 并排除单字母 JS 属性与英文句子；私有 IP 分支要求 4 段完整（排除版本号）。
  { name: 'private-domain', re: /([A-Za-z][A-Za-z0-9-]*\.(internal|lan|local|corp|home\.arpa)\b|\b(10\.\d+\.\d+\.\d+|192\.168\.\d+\.\d+|172\.(1[6-9]|2\d|3[01])\.\d+\.\d+)\b)/gi,
    filter: (m, text) => {
      const v = m[0];
      if (/^[A-Za-z]\.(internal|lan|local|corp)$/i.test(v)) return false; // 单字母 JS 属性
      const after = text.slice(m.index + v.length, m.index + v.length + 24);
      if (/^\s+(error|warning|exception|failure|code|state)\b/i.test(after)) return false; // 英文句子
      return true;
    } },
];

let total = 0;
for (const view of views) {
  for (const p of PATTERNS) {
    const all = [...view.text.matchAll(p.re)];
    const allowed = p.allow ? all.filter(p.allow) : [];
    const kept = all.filter((m) => {
      if (p.allow && p.allow(m)) return false;
      if (p.filter && !p.filter(m, view.text)) return false;
      return true;
    });
    if (allowed.length) {
      console.log('[WHITELIST] ' + view.name + ' ' + p.name + ': ' + allowed.length + ' values=' + JSON.stringify([...new Set(allowed.map((m) => m[0]))]));
    }
    if (kept.length > 0) {
      total += kept.length;
      console.error('[FORBIDDEN] ' + view.name + ' ' + p.name + ': ' + kept.length + ' (first offset ' + kept[0].index + ')');
    } else {
      console.log('[OK] ' + view.name + ' ' + p.name + ': 0');
    }
  }
}
console.log('FORBIDDEN_TOTAL=' + total);
process.exit(total === 0 ? 0 : 1);
