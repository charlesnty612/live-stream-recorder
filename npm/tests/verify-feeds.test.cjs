'use strict';

const assert = require('node:assert/strict');
const path = require('node:path');
const { test } = require('node:test');
const { canonical, semanticallyEqual, verifyFeeds } = require(path.resolve(__dirname, '../../scripts/lib/verify-feeds.cjs'));

const VERSION = '1.1.3';
const FULL_URL = 'full/biliup-desktop-1.1.3.exe';
const FULL_SHA = 'e9b4c57c3807410036102079fbf9999565837336f5a5559894f535b4649450ec';
const FULL_SIZE = 111600128;
const DELTA = {
  from: '1.1.2',
  url: 'deltas/1.1.2-1.1.3.patch.zst',
  sha256: 'f49102b8b7537082faf6c03e432982a38f639c4e4d80071edc967e8025003fd8',
  size: 23641039,
};
const deltaArg = (d = DELTA) => d.from + ':' + d.url + ':' + d.sha256 + ':' + d.size;

function manifest(fullKeyOrder = ['url', 'sha256', 'size'], deltaKeyOrder = ['from', 'url', 'sha256', 'size'], over = {}) {
  const f = { url: FULL_URL, sha256: FULL_SHA, size: FULL_SIZE };
  const d = { from: DELTA.from, url: DELTA.url, sha256: DELTA.sha256, size: DELTA.size };
  const pick = (obj, keys) => keys.reduce((r, k) => (r[k] = obj[k], r), {});
  return Object.assign({ version: VERSION, platform: 'win', full: pick(f, fullKeyOrder), deltas: [pick(d, deltaKeyOrder)] }, over);
}

function run(a, b, args = [deltaArg()]) {
  return verifyFeeds(VERSION, FULL_URL, FULL_SHA, FULL_SIZE, a, b, args);
}

test('canonical 递归排序对象键、数组保序', () => {
  assert.equal(JSON.stringify(canonical({ b: 1, a: 2 })), '{"a":2,"b":1}');
  assert.equal(JSON.stringify(canonical([{ b: 1, a: 2 }])), '[{"a":2,"b":1}]');
  assert.equal(JSON.stringify(canonical([2, 1])), '[2,1]');
});

test('键顺序不同但语义相同：full 与 deltas 均必须通过', () => {
  const a = manifest(['url', 'sha256', 'size'], ['from', 'url', 'sha256', 'size']);
  const b = manifest(['size', 'url', 'sha256'], ['size', 'sha256', 'from', 'url']);
  assert.equal(semanticallyEqual(a.full, b.full), true);
  assert.equal(semanticallyEqual(a.deltas, b.deltas), true);
  assert.equal(run(a, b), null);
});

test('full 真实字段值不同必须失败（不放宽一致性检查）', () => {
  const a = manifest();
  const badSha = manifest(['url', 'sha256', 'size'], ['from', 'url', 'sha256', 'size'], { full: Object.assign(manifest().full, { sha256: 'deadbeef' }) });
  assert.match(run(a, badSha) || '', /full.sha256/);
  const badSize = manifest(); badSize.full.size = 1;
  assert.match(run(a, badSize) || '', /full.size/);
  const badUrl = manifest(); badUrl.full.url = 'full/other.exe';
  assert.match(run(a, badUrl) || '', /full.url/);
});

test('delta 真实字段值不同必须失败', () => {
  const a = manifest();
  const badDelta = manifest();
  badDelta.deltas[0].sha256 = 'deadbeef';
  assert.match(run(a, badDelta) || '', /deltas 不一致/);
  const badSize = manifest();
  badSize.deltas[0].size = 1;
  assert.match(run(a, badSize) || '', /deltas 不一致/);
  const badFrom = manifest();
  badFrom.deltas[0].from = '1.1.1';
  assert.match(run(a, badFrom) || '', /deltas 不一致/);
  // deltaArgs 与清单的 from 不一致（清单相同）也必须失败
  assert.match(run(a, a, ['1.1.1:' + DELTA.url + ':' + DELTA.sha256 + ':' + DELTA.size]) || '', /delta from=1.1.1/);
});

test('单份清单真实字段错也必须失败（version/platform/full 缺失）', () => {
  const a = manifest();
  const badVer = manifest(); badVer.version = '9.9.9';
  assert.match(run(a, badVer) || '', /version/);
  const badPlat = manifest(); badPlat.platform = 'linux';
  assert.match(run(a, badPlat) || '', /platform/);
  const noFull = manifest(); delete noFull.full;
  assert.match(run(a, noFull) || '', /缺 full/);
});

test('deltas 数量不同必须失败', () => {
  const a = manifest();
  // 两份清单 delta 数量不同 -> 两份不一致
  const b = manifest(); b.deltas = [];
  assert.match(run(a, b) || '', /deltas 不一致/);
  // 清单相同但 deltaArgs 多一个 -> 数量不一致
  assert.match(run(a, a, [deltaArg(), '9.9.9:' + DELTA.url + ':' + DELTA.sha256 + ':' + DELTA.size]) || '', /deltas 数量不一致/);
});

test('真实 1.1.3 公网样例（键序不同）必须通过', () => {
  const a = { version: '1.1.3', platform: 'win', full: { url: FULL_URL, sha256: FULL_SHA, size: FULL_SIZE }, deltas: [{ url: DELTA.url, from: DELTA.from, size: DELTA.size, sha256: DELTA.sha256 }] };
  const b = { version: '1.1.3', full: { sha256: FULL_SHA, size: FULL_SIZE, url: FULL_URL }, deltas: [{ from: DELTA.from, sha256: DELTA.sha256, size: DELTA.size, url: DELTA.url }] };
  assert.equal(run(a, b), null);
});
