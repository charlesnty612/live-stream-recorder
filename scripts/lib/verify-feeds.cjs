'use strict';

function canonical(x) {
  if (Array.isArray(x)) return x.map(canonical);
  if (x && typeof x === 'object') {
    const out = {};
    for (const k of Object.keys(x).sort()) out[k] = canonical(x[k]);
    return out;
  }
  return x;
}

function semanticallyEqual(a, b) {
  return JSON.stringify(canonical(a)) === JSON.stringify(canonical(b));
}

function verifyFeeds(version, fullUrl, fullSha, fullSize, a, b, deltaArgs) {
  for (const [name, m] of [['latest.json', a], ['latest-signed.json', b]]) {
    if (!m || typeof m !== 'object' || Array.isArray(m)) return name + ' 顶层非对象';
    if (m.version !== version) return name + ' version ' + m.version + ' != ' + version;
    if (!m.full || typeof m.full !== 'object' || Array.isArray(m.full)) return name + ' 缺 full';
    if (m.full.url !== fullUrl) return name + ' full.url ' + m.full.url + ' != ' + fullUrl;
    if (m.full.sha256 !== fullSha) return name + ' full.sha256 不一致';
    if (Number(m.full.size) !== Number(fullSize)) return name + ' full.size 不一致';
    const platform = m.platform === undefined ? 'win' : m.platform;
    if (platform !== 'win') return name + ' platform 不匹配: ' + platform;
  }
  if (!semanticallyEqual(a.full, b.full)) return '两份 feed 的 full 不一致';
  if (!semanticallyEqual(a.deltas || [], b.deltas || [])) return '两份 feed 的 deltas 不一致';
  const want = new Map();
  for (const arg of deltaArgs) {
    const s = arg.split(':');
    if (s.length !== 4) return 'delta 参数非法';
    want.set(s[0], s[1] + ':' + s[2] + ':' + s[3]);
  }
  const got = new Map();
  for (const d of (b.deltas || [])) {
    if (!d || typeof d !== 'object' || Array.isArray(d)) return 'deltas 元素非法';
    got.set(d.from, d.url + ':' + d.sha256 + ':' + d.size);
  }
  if (want.size !== got.size) return 'deltas 数量不一致';
  for (const [from, val] of want) {
    if (got.get(from) !== val) return 'delta from=' + from + ' 不一致';
  }
  return null;
}

module.exports = { canonical, semanticallyEqual, verifyFeeds };
