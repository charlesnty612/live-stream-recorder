'use strict';

// Batch 0 回归测试：BUG-01 / BUG-02 / BUG-03 / BUG-10 / BUG-11。
// 直接对 ESM 模块做行为级断言，不依赖真实 biliup 二进制。
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { EventEmitter } = require('node:events');
const { test } = require('node:test');

const ROOT = path.resolve(__dirname, '../..');
const NODE_DIR = path.join(ROOT, 'miniapp-plugin/miniapp/node');
const imp = (rel) => import(pathToFileURL(path.join(NODE_DIR, rel)).href);
const read = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8');

function tmpDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'lsr-b0-'));
}

// ---------- BUG-03: config.mjs 原型污染 / RCE / SSRF ----------
test('BUG-03: 配置更新拒绝白名单外字段且不污染全局原型', async () => {
  const { createConfigStore } = await imp('config.mjs');
  const dir = tmpDir();
  try {
    const store = createConfigStore(dir);
    // 判别点（基线会红）：基线 merge 会接受白名单外字段 evilField；
    // 修复后 merge 只接受 DEFAULT_CONFIG 声明字段并拒绝 __proto__/constructor/prototype。
    // 说明：基线 out['__proto__']=... 只改配置对象自身原型，且所有出口 clone 后不可外部观测，
    // 故 'Object.prototype 不被污染' 在基线也成立，仅作纵深防御断言，不作判别依据。
    const patch = JSON.parse('{"__proto__":{"polluted":true},"evilField":"injected"}');
    store.update(patch);
    assert.equal({}.polluted, undefined, 'Object.prototype 不应被污染');
    assert.equal(Object.prototype.polluted, undefined);
    assert.equal(store.raw().evilField, undefined, '白名单外字段不应进入配置');
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

test('BUG-03: HTTP 覆盖 binaryPath / cliPath 不生效（RCE 面）', async () => {
  const { createConfigStore } = await imp('config.mjs');
  const dir = tmpDir();
  try {
    const store = createConfigStore(dir);
    store.update({ binaryPath: 'C:\\evil\\calc.exe', cliPath: 'C:\\evil\\calc.exe' });
    assert.equal(store.raw().binaryPath, '', 'binaryPath 不得经 HTTP 改写');
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

test('BUG-03: remote.baseUrl 元数据段被拒、回环合法', async () => {
  const { createConfigStore } = await imp('config.mjs');
  const dir = tmpDir();
  try {
    const store = createConfigStore(dir);
    assert.equal(store.update({ remote: { baseUrl: 'http://169.254.169.254/latest/meta-data' } }), false);
    assert.equal(store.raw().remote.baseUrl, '');
    assert.equal(store.update({ remote: { baseUrl: 'http://127.0.0.1:8080' } }), true);
    assert.equal(store.raw().remote.baseUrl, 'http://127.0.0.1:8080');
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

// ---------- BUG-02: proxy.mjs 扩展名白名单 / 回环校验 ----------
function mockReq(method, url, headers, body) {
  const req = new EventEmitter();
  req.method = method;
  req.url = url;
  req.headers = headers || {};
  req.rawHeaders = [];
  req.destroy = () => {};
  process.nextTick(() => {
    if (body) req.emit('data', Buffer.from(body));
    req.emit('end');
  });
  return req;
}
function mockRes() {
  const res = new EventEmitter();
  res.statusCode = 200;
  res._headers = {};
  res._body = '';
  res.writableEnded = false;
  res.destroyed = false;
  res.setHeader = (k, v) => { res._headers[k.toLowerCase()] = v; };
  res.getHeader = (k) => res._headers[k.toLowerCase()];
  res.write = (b) => { res._body += String(b); return true; };
  res.end = (b) => { if (b) res._body += String(b); res.writableEnded = true; res.emit('finish'); };
  return res;
}
async function makeProxy() {
  const { createProxy } = await imp('proxy.mjs');
  return createProxy({
    getConnection: () => null,
    configStore: { get: () => ({}), update: () => true },
    eventHub: { snapshot: () => [], subscribe: () => {} },
    log: () => {},
    clientRoot: path.join(ROOT, 'web/dist'),
    isClosing: () => false,
    registerSocket: () => {},
    unregisterSocket: () => {},
    fetchImpl: () => {},
    now: () => Date.now(),
  });
}
async function postOpenedFiles(proxy, files, headers) {
  const body = JSON.stringify({ files });
  const req = mockReq('POST', '/_miniapp/opened-file',
    Object.assign({ host: '127.0.0.1:9999' }, headers || {}), body);
  const res = mockRes();
  const finished = new Promise((resolve) => res.once('finish', resolve));
  await proxy.handle(req, res);
  await finished;
  return { status: res.statusCode, json: JSON.parse(res._body || '{}') };
}

test('BUG-02: opened-file 拒绝无后缀文件凭伪造 extension 登记 token', async () => {
  const proxy = await makeProxy();
  const dir = tmpDir();
  try {
    const secret = path.join(dir, 'id_rsa');
    fs.writeFileSync(secret, 'SECRET');
    const r = await postOpenedFiles(proxy, [{ path: secret, extension: '.mp4' }]);
    assert.equal(r.status, 200);
    assert.deepEqual(r.json.tokens, [], '无后缀文件不得凭伪造 extension 签发 token');
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

test('BUG-02: opened-file 拒绝白名单外扩展名（.ssh/id_rsa）', async () => {
  const proxy = await makeProxy();
  const dir = tmpDir();
  try {
    const secret = path.join(dir, 'id_rsa');
    fs.writeFileSync(secret, 'SECRET');
    const r = await postOpenedFiles(proxy, [{ path: secret }]);
    assert.equal(r.status, 200);
    assert.deepEqual(r.json.tokens, [], '非白名单扩展名不得签发 token');
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

test('BUG-02: opened-file 白名单内扩展名签发 token', async () => {
  const proxy = await makeProxy();
  const dir = tmpDir();
  try {
    const media = path.join(dir, 'clip.mp4');
    fs.writeFileSync(media, 'VIDEO');
    const r = await postOpenedFiles(proxy, [{ path: media }]);
    assert.equal(r.status, 200);
    assert.equal(r.json.tokens.length, 1, '.mp4 应签发 token');
    proxy.clearOpenedFiles();
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

test('BUG-02: opened-file 拒绝符号链接越界', async () => {
  const proxy = await makeProxy();
  const dir = tmpDir();
  try {
    const target = path.join(dir, 'secret.txt');
    fs.writeFileSync(target, 'HIDDEN');
    const link = path.join(dir, 'clip.mp4');
    try { fs.symlinkSync(target, link, 'file'); } catch { return; }
    const r = await postOpenedFiles(proxy, [{ path: link }]);
    assert.deepEqual(r.json.tokens, [], 'realpath 后指向非白名文件必须拒绝');
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

test('BUG-02/03: 控制接口拒绝非回环 Host', async () => {
  const proxy = await makeProxy();
  const req = mockReq('POST', '/_miniapp/engine/restart', { host: 'evil.example.com' }, '');
  const res = mockRes();
  await proxy.handle(req, res);
  assert.equal(res.statusCode, 403, '非回环 Host 写操作应 403');
});

// ---------- BUG-01: sidecar.mjs 静态检查 ----------
test('BUG-01: sidecar 不向 argv 注入 --desktop-token', () => {
  const src = read('miniapp-plugin/miniapp/node/sidecar.mjs');
  assert.ok(!src.includes("push('--desktop-token'"), 'argv 中不得出现 --desktop-token');
  assert.ok(src.includes('env.AMOEBA_DESKTOP_TOKEN = token'), '令牌仍须经环境变量注入');
});

// ---------- BUG-10 / BUG-11: 脚本与 CI 静态检查 ----------
test('BUG-10: db-maintenance.sh restore 前隔离既有库文件', () => {
  const src = read('scripts/db-maintenance.sh');
  assert.ok(src.includes('.pre-restore-'), 'restore 前应把既有库文件移入回滚备份');
});
test('BUG-11: release.yml prepare 自引用已消除', () => {
  const src = read('.github/workflows/release.yml');
  assert.ok(src.includes('ref: $' + '{{ steps.release.outputs.sha }}'), 'prepare checkout 应用 steps.release.outputs.sha');
});
