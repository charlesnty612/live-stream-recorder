'use strict';

// 引擎按需下载的行为测试：全部用注入 fetchImpl / freeBytes 模拟，
// 不访问真实网络，也不依赖真实引擎二进制。
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { createHash } = require('node:crypto');
const { pathToFileURL } = require('node:url');
const { test } = require('node:test');

const ROOT = path.resolve(__dirname, '..', '..');
const ENGINE_URL = pathToFileURL(path.join(ROOT, 'miniapp-plugin', 'engine.mjs')).href;
let enginePromise;
function loadEngine() {
  if (!enginePromise) enginePromise = import(ENGINE_URL);
  return enginePromise;
}

function tempDataDir() {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'lsr-engine-'));
}

function sha256(buf) {
  return createHash('sha256').update(buf).digest('hex');
}

function webStream(buf) {
  return new ReadableStream({
    start(controller) {
      controller.enqueue(Uint8Array.from(buf));
      controller.close();
    },
  });
}

function responseFor(buf, status = 200) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: {
      get(name) {
        return name.toLowerCase() === 'content-length' ? String(buf.length) : null;
      },
    },
    body: webStream(buf),
  };
}

function waitFor(predicate, timeoutMs = 3000) {
  const deadline = Date.now() + timeoutMs;
  return new Promise((resolve, reject) => {
    const tick = () => {
      if (predicate()) return resolve();
      if (Date.now() > deadline) return reject(new Error('waitFor timeout'));
      setTimeout(tick, 5);
    };
    tick();
  });
}

function descriptor(body, sha = sha256(body)) {
  return {
    url: 'https://example.invalid/engine.exe',
    sha256: sha,
    sizeBytes: body.length,
    version: 'v-test',
  };
}

test('未配置下载源时不发起任何网络请求', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  let calls = 0;
  const downloader = createEngineDownloader({
    dataDir: dir,
    configured: false,
    fetchImpl: () => { calls += 1; throw new Error('unexpected network'); },
  });

  const result = downloader.start();
  assert.equal(result.ok, false);
  assert.match(result.error, /尚未配置/);
  assert.equal(calls, 0);
  assert.equal(downloader.getStatus().error, '引擎下载尚未配置');
});

test('非 win32-x64 平台返回 unsupported 且不下载', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  let calls = 0;
  const downloader = createEngineDownloader({
    dataDir: dir,
    platform: 'linux',
    arch: 'x64',
    configured: true,
    fetchImpl: () => { calls += 1; throw new Error('unexpected network'); },
  });

  assert.equal(downloader.getStatus().state, 'unsupported');
  assert.equal(downloader.start().ok, false);
  assert.equal(calls, 0);
});

test('剩余空间不足时拒绝下载', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  let calls = 0;
  const downloader = createEngineDownloader({
    dataDir: dir,
    configured: true,
    freeBytes: () => 0,
    fetchImpl: () => { calls += 1; throw new Error('unexpected network'); },
  });

  const result = downloader.start();
  assert.equal(result.ok, false);
  assert.equal(result.state, 'failed');
  assert.match(result.error, /磁盘空间不足/);
  assert.equal(calls, 0);
});

test('下载成功后校验通过、原子改名并重启引擎', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  const body = Buffer.from('engine-binary-content');
  const requests = [];
  let restarts = 0;
  const downloader = createEngineDownloader({
    dataDir: dir,
    configured: true,
    download: descriptor(body),
    fetchImpl: async (url, opts = {}) => {
      requests.push({ url, method: opts.method, headers: opts.headers || {} });
      return responseFor(body);
    },
    restartEngine: async () => { restarts += 1; },
  });

  assert.equal(downloader.start().ok, true);
  await waitFor(() => downloader.getStatus().state === 'ready');

  assert.equal(fs.readFileSync(downloader.finalPath).toString(), body.toString());
  assert.equal(fs.existsSync(downloader.partPath), false);
  assert.equal(restarts, 1);
  assert.equal(requests[0].method, 'HEAD');
  assert.equal(requests[1].headers.Range, undefined);
  assert.equal(downloader.getStatus().version, 'v-test');
});

test('哈希不匹配时删除 .part 并明确提示未安装', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  const body = Buffer.from('tampered-content');
  const downloader = createEngineDownloader({
    dataDir: dir,
    configured: true,
    download: descriptor(body, '0'.repeat(64)),
    fetchImpl: async () => responseFor(body),
  });

  downloader.start();
  await waitFor(() => downloader.getStatus().state === 'failed');

  assert.match(downloader.getStatus().error, /校验未通过，未安装/);
  assert.equal(fs.existsSync(downloader.partPath), false);
  assert.equal(fs.existsSync(downloader.finalPath), false);
});

test('存在 .part 时带 Range 续传并校验最终文件', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  const body = Buffer.from('prefix-and-suffix-content');
  const prefix = Buffer.from('prefix-');
  const suffix = body.subarray(prefix.length);
  fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
  let range = '';
  const downloader = createEngineDownloader({
    dataDir: dir,
    configured: true,
    download: descriptor(body),
    fetchImpl: async (_url, opts = {}) => {
      if (opts.method === 'HEAD') return responseFor(body);
      range = opts.headers?.Range || '';
      const res = responseFor(suffix, 206);
      return res;
    },
  });
  fs.writeFileSync(downloader.partPath, prefix);

  assert.equal(downloader.start().ok, true);
  await waitFor(() => downloader.getStatus().state === 'ready');

  assert.equal(range, 'bytes=' + prefix.length + '-');
  assert.equal(fs.readFileSync(downloader.finalPath).toString(), body.toString());
});

test('下载中途取消保留 .part，状态回到未安装', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  const body = Buffer.from('x'.repeat(100));
  let capturedSignal;
  const downloader = createEngineDownloader({
    dataDir: dir,
    configured: true,
    download: descriptor(body),
    fetchImpl: async (_url, opts = {}) => {
      if (opts.method === 'HEAD') return responseFor(body);
      capturedSignal = opts.signal;
      const stream = new ReadableStream({
        start(controller) { controller.enqueue(Uint8Array.from(Buffer.from('PARTIAL'))); },
      });
      return { ok: true, status: 200, headers: { get: () => null }, body: stream };
    },
  });

  assert.equal(downloader.start().ok, true);
  await waitFor(() => {
    const s = downloader.getStatus();
    return s.state === 'downloading' && s.bytesDownloaded > 0;
  });

  assert.equal(downloader.cancel().ok, true);
  await waitFor(() => downloader.getStatus().state === 'missing');

  assert.ok(fs.existsSync(downloader.partPath));
  assert.match(fs.readFileSync(downloader.partPath, 'utf8'), /^PARTIAL/);
  assert.equal(capturedSignal?.aborted, true);
  assert.equal(fs.existsSync(downloader.finalPath), false);
});

test('ready 状态 force 重新下载：校验通过后原子替换旧引擎并重启', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  const oldBody = Buffer.from('old-engine-binary');
  const newBody = Buffer.from('new-engine-binary-content');
  let restarts = 0;
  const downloader = createEngineDownloader({
    dataDir: dir,
    platform: 'win32',
    arch: 'x64',
    configured: true,
    download: descriptor(newBody),
    fetchImpl: async () => responseFor(newBody),
    restartEngine: async () => { restarts += 1; },
  });
  fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
  fs.writeFileSync(downloader.finalPath, oldBody);
  assert.equal(downloader.getStatus().state, 'ready');
  assert.equal(downloader.start().ok, false);

  assert.equal(downloader.start({ force: true }).ok, true);
  assert.equal(downloader.getStatus().state, 'downloading');
  await waitFor(() => restarts === 1 && downloader.getStatus().state === 'ready');

  assert.equal(fs.readFileSync(downloader.finalPath).toString(), newBody.toString());
  assert.equal(fs.existsSync(downloader.finalPath + '.old'), false);
  assert.equal(fs.existsSync(downloader.partPath), false);
  assert.equal(restarts, 1);
});

test('force 重新下载校验不符：保留旧引擎、删除 .part、不重启', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  const oldBody = Buffer.from('old-engine-binary');
  const newBody = Buffer.from('new-engine-binary-content');
  let restarts = 0;
  const downloader = createEngineDownloader({
    dataDir: dir,
    platform: 'win32',
    arch: 'x64',
    configured: true,
    download: descriptor(newBody, '0'.repeat(64)),
    fetchImpl: async () => responseFor(newBody),
    restartEngine: async () => { restarts += 1; },
  });
  fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
  fs.writeFileSync(downloader.finalPath, oldBody);

  assert.equal(downloader.start({ force: true }).ok, true);
  assert.equal(downloader.getStatus().state, 'downloading');
  await waitFor(() => downloader.getStatus().state === 'ready');

  const status = downloader.getStatus();
  assert.equal(status.state, 'ready');
  assert.match(status.error, /校验未通过，未安装/);
  assert.equal(fs.readFileSync(downloader.finalPath).toString(), oldBody.toString());
  assert.equal(fs.existsSync(downloader.partPath), false);
  assert.equal(fs.existsSync(downloader.finalPath + '.old'), false);
  assert.equal(restarts, 0);
});

test('proxy: ready 状态 /download 返回 409，/redownload 触发 force 下载', async (t) => {
  const { createProxy } = await import(pathToFileURL(path.join(ROOT, 'miniapp-plugin', 'miniapp', 'node', 'proxy.mjs')).href);
  let forceArg = 'unset';
  const fakeDownloader = {
    getStatus: () => ({ state: 'ready', version: 'v1' }),
    start: (opts) => { forceArg = opts; return { ok: true, state: 'downloading' }; },
    cancel: () => ({ ok: true, state: 'missing' }),
  };
  const proxy = createProxy({
    getConnection: () => null,
    configStore: { get: () => ({}), update: () => true },
    eventHub: { snapshot: () => [], subscribe: () => {} },
    log: () => {},
    clientRoot: ROOT,
    isClosing: () => false,
    registerSocket: () => {},
    unregisterSocket: () => {},
    fetchImpl: async () => {},
    now: () => Date.now(),
    engineDownloader: fakeDownloader,
  });
  function call(method, pathname) {
    return new Promise((resolve, reject) => {
      const req = { method, url: 'http://localhost' + pathname, headers: { host: '127.0.0.1:41111' }, on: () => {}, pipe: () => {} };
      const res = { statusCode: 0, writableEnded: false, destroyed: false, setHeader() {}, end(body) { resolve({ status: this.statusCode, body: JSON.parse(String(body || '{}')) }); } };
      proxy.handle(req, res).catch(reject);
    });
  }
  const a = await call('POST', '/miniapp/engine/download');
  assert.equal(a.status, 409);
  assert.equal(a.body.ok, false);
  assert.equal(forceArg, 'unset');

  const b = await call('POST', '/miniapp/engine/redownload');
  assert.equal(b.status, 200);
  assert.deepEqual(forceArg, { force: true });
});

test('force 重新下载：删备份被拒(EPERM)时仍替换成功、状态 ready、重启一次并给出可见提示', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  const oldBody = Buffer.from('old-engine-binary');
  const newBody = Buffer.from('new-engine-binary-content');
  const eperm = Object.assign(new Error('operation not permitted'), { code: 'EPERM' });
  const seenBackups = [];
  let restarts = 0;
  const downloader = createEngineDownloader({
    dataDir: dir,
    platform: 'win32',
    arch: 'x64',
    configured: true,
    download: descriptor(newBody),
    fetchImpl: async () => responseFor(newBody),
    restartEngine: async () => { restarts += 1; },
    unlink: (p) => {
      if (String(p).includes('.old')) {
        seenBackups.push(String(p));
        throw eperm;
      }
      return fs.unlinkSync(p);
    },
  });
  fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
  fs.writeFileSync(downloader.finalPath, oldBody);
  assert.equal(downloader.getStatus().state, 'ready');

  assert.equal(downloader.start({ force: true }).ok, true);
  await waitFor(() => restarts === 1);

  const status = downloader.getStatus();
  assert.equal(status.state, 'ready');
  assert.equal(fs.readFileSync(downloader.finalPath).toString(), newBody.toString());
  assert.equal(fs.existsSync(downloader.partPath), false);
  assert.equal(restarts, 1);
  assert.ok(seenBackups.length >= 1, '清理必须尝试过备份');
  assert.ok(typeof status.notice === 'string' && status.notice.length > 0, 'notice 必须有值');
  assert.ok(status.notice.includes(seenBackups[0]), 'notice 必须包含备份文件路径');
});

test('force 重新下载：已存在删不掉的旧备份时再次下载仍成功（不依赖删除权限）', async (t) => {
  const dir = tempDataDir();
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const { createEngineDownloader } = await loadEngine();
  const oldBody = Buffer.from('old-engine-binary');
  const newBody = Buffer.from('new-engine-binary-content');
  const staleBackup = Buffer.from('stale-backup-not-deletable');
  const eperm = Object.assign(new Error('operation not permitted'), { code: 'EPERM' });
  let restarts = 0;
  const downloader = createEngineDownloader({
    dataDir: dir,
    platform: 'win32',
    arch: 'x64',
    configured: true,
    download: descriptor(newBody),
    fetchImpl: async () => responseFor(newBody),
    restartEngine: async () => { restarts += 1; },
    unlink: (p) => {
      // 模拟数据目录删除被拒：任何 .old 备份都删不掉。
      if (String(p).includes('.old')) throw eperm;
      return fs.unlinkSync(p);
    },
  });
  fs.mkdirSync(path.join(dir, 'bin'), { recursive: true });
  fs.writeFileSync(downloader.finalPath, oldBody);
  fs.writeFileSync(downloader.finalPath + '.old', staleBackup);

  assert.equal(downloader.start({ force: true }).ok, true);
  await waitFor(() => restarts === 1);

  const status = downloader.getStatus();
  assert.equal(status.state, 'ready');
  assert.equal(fs.readFileSync(downloader.finalPath).toString(), newBody.toString());
  assert.equal(fs.readFileSync(downloader.finalPath + '.old').toString(), staleBackup.toString());
  assert.equal(restarts, 1);
  assert.ok(status.notice && status.notice.length > 0, '清理失败必须给出可见提示');
});
