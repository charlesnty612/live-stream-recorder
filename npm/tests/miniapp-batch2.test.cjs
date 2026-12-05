'use strict';

// Batch 2 回归测试：BUG-12/13/14/15/16/38/39。
// 行为级断言优先：能起轻量 mock 的走行为，WS/tls 等需真实网络的走源码结构断言。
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
function tmpDir() { return fs.mkdtempSync(path.join(os.tmpdir(), 'lsr-b2-')); }

function mockReq(method, url, headers, body) {
  const req = new EventEmitter();
  req.method = method; req.url = url; req.headers = headers || {};
  req.rawHeaders = [];
  for (const [k, v] of Object.entries(headers || {})) { req.rawHeaders.push(k, v); }
  req.destroy = () => {};
  process.nextTick(() => { if (body) req.emit('data', Buffer.from(body)); req.emit('end'); });
  return req;
}
function mockRes() {
  const res = new EventEmitter();
  res.statusCode = 200; res._headers = {}; res._body = '';
  res.writableEnded = false; res.destroyed = false; res.headersSent = false;
  res.setHeader = (k, v) => { res._headers[k.toLowerCase()] = v; res.headersSent = true; };
  res.getHeader = (k) => res._headers[k.toLowerCase()];
  res.write = (b) => { res._body += String(b); return true; };
  res.end = (b) => { if (b) res._body += String(b); res.writableEnded = true; res.emit('finish'); };
  res.destroy = () => { res.destroyed = true; res.emit('close'); };
  return res;
}
async function makeProxy(overrides) {
  const { createProxy } = await imp('proxy.mjs');
  return createProxy(Object.assign({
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
  }, overrides || {}));
}

// ---------- BUG-38: 日志脱敏 Bearer/Basic 前缀 ----------
test('BUG-38: Bearer / Basic 令牌整段脱敏', async () => {
  const { redact } = await imp('events.mjs');
  const out = redact('authorization: Bearer sk_live_abc123def456');
  assert.ok(!out.includes('sk_live_abc123def456'), '真令牌必须被脱敏');
  assert.ok(!out.includes('Bearer sk_live'), 'scheme + token 整体应脱敏');
  const out2 = redact('Authorization: Basic dXNlcjpwYXNz');
  assert.ok(!out2.includes('dXNlcjpwYXNz'), 'Basic 凭据必须被脱敏');
  // 裸 scheme + base64（含 '=' 结尾）/ 含 ':' 的 token：分隔符不得误判成字段名分隔符。
  const out3 = redact('Basic dXNlcjpwYXNz=');
  assert.ok(!out3.includes('dXNlcjpwYXNz'), '裸 Basic base64 不得泄露');
  const out4 = redact('Bearer abc:def');
  assert.ok(!out4.includes('abc:def'), '裸 Bearer 凭据含冒号时不得泄露');
  assert.equal(redact('hello world'), 'hello world', '普通文本不应被误脱敏');
});

// ---------- BUG-38: 有界 seenIds 去重 ----------
test('BUG-38: 历史事件 id 重复出现不重复广播', async () => {
  const { createEventHub } = await imp('events.mjs');
  let calls = 0;
  const seq = [[{ id: 7, text: 'a' }], [{ id: 8, text: 'b' }], [{ id: 7, text: 'a' }], []];
  const hub = createEventHub(
    async () => ({ status: 200, json: async () => seq[Math.min(calls++ - 1, 3)] }),
    () => {}
  );
  let broadcasts = 0;
  const res = new EventEmitter();
  res.statusCode = 200;
  res.setHeader = () => {}; res.flushHeaders = () => {};
  res.write = (b) => { if (String(b).startsWith('data:')) broadcasts++; return true; };
  hub.subscribe(mockReq('GET', '/_miniapp/events', {}, ''), res);
  hub.startPolling(() => ({ base: 'http://127.0.0.1:1', headers: {} }), 15);
  await new Promise((r) => setTimeout(r, 120));
  hub.stop();
  assert.equal(broadcasts, 2, 'id=7 二次出现不应再广播（有界 seenIds 去重）');
});

// ---------- BUG-13: restart 重读配置 ----------
test('BUG-13: restart 重读 config 使 remote token / baseUrl 更新生效', async () => {
  const { createEngineManager } = await imp('sidecar.mjs');
  const dir = tmpDir();
  try {
    const cfg = { mode: 'remote', remote: { baseUrl: 'http://127.0.0.1:18081', authMode: 'token', token: 'old-tok' } };
    const configStore = { raw: () => cfg, get: () => cfg, update: () => true };
    const engine = createEngineManager({ context: { dataDir: dir }, configStore, log: () => {}, fetchImpl: async () => ({ status: 200 }) });
    await engine.start();
    assert.equal(engine.getConnection().remoteHeaders.authorization, 'Bearer old-tok');
    cfg.remote.baseUrl = 'http://127.0.0.1:18082';
    cfg.remote.token = 'new-tok';
    await engine.restart();
    const c = engine.getConnection();
    assert.equal(c.baseUrl, 'http://127.0.0.1:18082', 'restart 应重读 baseUrl');
    assert.equal(c.remoteHeaders.authorization, 'Bearer new-tok', 'restart 应重读 remote.token');
    await engine.dispose();
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

// ---------- BUG-15: 编码路径防绕过路由 ----------
test('BUG-15: %2f 编码路径解码后命中控制接口，不被当作普通路由漏过', async () => {
  const proxy = await makeProxy({ configStore: { get: () => ({ mode: 'sidecar' }), update: () => true } });
  const req = mockReq('GET', '/_miniapp%2fconnection-config', { host: '127.0.0.1:9999' }, '');
  const res = mockRes();
  const finished = new Promise((r) => res.once('finish', r));
  await proxy.handle(req, res);
  await finished;
  assert.equal(res.statusCode, 200, '编码后的控制接口路径应解码并命中控制接口');
});

// ---------- BUG-16: 后缀 Range ----------
test('BUG-16: bytes=-500 后缀 Range 返回末 500 字节', async () => {
  const dir = tmpDir();
  try {
    const clientRoot = path.join(dir, 'client');
    fs.mkdirSync(clientRoot);
    fs.writeFileSync(path.join(clientRoot, 'clip.bin'), Buffer.from('A'.repeat(1000) + 'B'.repeat(500)));
    const proxy = await makeProxy({ clientRoot });
    const req = mockReq('GET', '/app/clip.bin', { host: '127.0.0.1:9999', range: 'bytes=-500' }, '');
    const res = mockRes();
    const finished = new Promise((r) => res.once('finish', r));
    await proxy.handle(req, res);
    await finished;
    assert.equal(res.statusCode, 206);
    assert.equal(res._body, 'B'.repeat(500), '后缀 Range 应返回文件末 500 字节');
  } finally { fs.rmSync(dir, { recursive: true, force: true }); }
});

// ---------- 源码结构断言（WS/tls、串行锁、Dockerfile）----------
test('BUG-12: sidecar 串行锁 + exit 守卫 + macrotask 让出 + closing 复查', () => {
  const src = read('miniapp-plugin/miniapp/node/sidecar.mjs');
  assert.ok(src.includes('transitionLock'), 'start/restart/dispose 须串行化');
  assert.ok(src.includes('if (child !== proc) return'), '旧进程 exit 不得误伤新进程');
  assert.ok(src.includes('yieldMacrotask'), '拉起前须让出 macrotask，避免 spawnSync 抢在就绪探测前');
  assert.ok(src.includes('await freePort 后复查 closing'), 'freePort 后须复查 closing');
});

test('BUG-12: start()/restart() 让出 macrotask，spawnSync 不同步阻塞事件循环', async () => {
  const { createEngineManager } = await imp('sidecar.mjs');
  const dir = tmpDir();
  const origCwd = process.cwd();
  let engine = null;
  try {
    fs.writeFileSync(path.join(dir, 'server'),
      "if (process.argv[2] === '--help') { var t=Date.now(); while(Date.now()-t<1200){} } else { setInterval(function(){},1000) }");
    process.chdir(dir);
    const cfg = { mode: 'sidecar', binaryPath: process.execPath };
    const configStore = { raw: () => cfg, get: () => cfg, update: () => true };
    engine = createEngineManager({ context: { dataDir: path.join(dir, 'data') }, configStore, log: () => {}, fetchImpl: async () => ({ status: 404 }) });
    const t0 = Date.now();
    engine.start();
    let cbMs = -1;
    setImmediate(() => { cbMs = Date.now() - t0; });
    await new Promise((r) => setTimeout(r, 2000));
    assert.ok(cbMs >= 0 && cbMs < 600, 'start 的 setImmediate 应在 600ms 内触发（实际 ' + cbMs + 'ms）');
    const t1 = Date.now();
    engine.restart();
    let cb2Ms = -1;
    setImmediate(() => { cb2Ms = Date.now() - t1; });
    await new Promise((r) => setTimeout(r, 2500));
    assert.ok(cb2Ms >= 0 && cb2Ms < 600, 'restart 的 setImmediate 应在 600ms 内触发（实际 ' + cb2Ms + 'ms）');
  } finally {
    // 断言失败也要回收常驻子进程，否则 node --test 会因孤儿进程挂死。
    if (engine) {
      try { await Promise.race([engine.dispose(), new Promise((r) => setTimeout(r, 3000))]); } catch { /* ignore */ }
    }
    process.chdir(origCwd);
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
test('BUG-14: WS 上游 https 用 tls.connect 且 remote 注入 remoteHeaders', () => {
  const src = read('miniapp-plugin/miniapp/node/proxy.mjs');
  assert.ok(src.includes("import tls from 'node:tls'"));
  assert.ok(src.includes('tls.connect('), 'https 上游须走 tls.connect');
  assert.ok(src.includes('Object.entries(conn.remoteHeaders'), 'remote 模式须注入完整 remoteHeaders');
  assert.ok(src.includes('connectTimer'), '须有连接超时兜底');
});
test('BUG-15: 响应侧剔除 Connection 提名头 + res.close 销毁上游', () => {
  const src = read('miniapp-plugin/miniapp/node/proxy.mjs');
  assert.ok(src.includes('hopByHopNames'), '须解析并剔除 Connection 提名头');
  assert.ok(src.includes("res.on('close', () => { if (!res.writableEnded)"), '客户端断开须销毁上游');
});
test('BUG-38: 两处轮询均为 setTimeout 尾递归', () => {
  const ev = read('miniapp-plugin/miniapp/node/events.mjs');
  const sd = read('miniapp-plugin/miniapp/node/sidecar.mjs');
  assert.ok(ev.includes('setTimeout(pollLoop'), 'events 轮询须尾递归');
  assert.ok(ev.includes('SEEN_IDS_LIMIT'), 'events 去重须有界');
  assert.ok(sd.includes('setTimeout(tick, 400)'), 'sidecar 探活须尾递归');
});
test('BUG-39: Dockerfile 保留 ffprobe 且非 root 用户在 VOLUME 前完成 chown', () => {
  const src = read('Dockerfile');
  assert.ok(!src.includes('/usr/local/bin/ffprobe'), '不得删除 ffprobe');
  assert.ok(src.includes('USER biliup'), '须切换到非 root 用户');
  assert.ok(src.indexOf('chown -R biliup') < src.indexOf('VOLUME /opt'), 'chown 须在 VOLUME 声明前');
});
