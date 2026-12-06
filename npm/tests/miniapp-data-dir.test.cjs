'use strict';

// 回归：AMOEBA_PLUGIN_ROOT 环境变量不得改写独立启动时解析出的数据目录。
// 真实执行 server.mjs 的 start()：在临时目录构造与构建产物一致的运行时布局，
// 使 server.mjs 能解析 ./engine.mjs；不传 context.dataDir（走独立启动分支），
// 用 miniapp-config.json 的实际落盘位置观察 dataDir 的解析结果。
// 只断言源码字符串/常量发现不了 vendor 侧被环境变量改写的行为，故这里跑真实逻辑。
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { test } = require('node:test');

const ROOT = path.resolve(__dirname, '..', '..');
const NODE_SRC = path.join(ROOT, 'miniapp-plugin', 'miniapp', 'node');
const ENGINE_SRC = path.join(ROOT, 'miniapp-plugin', 'engine.mjs');

function makeRuntime() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'lsr-datadir-'));
  const nodeDir = path.join(tmp, 'plugin', 'miniapp', 'node');
  fs.mkdirSync(nodeDir, { recursive: true });
  for (const f of ['server.mjs', 'proxy.mjs', 'sidecar.mjs', 'config.mjs', 'events.mjs']) {
    fs.copyFileSync(path.join(NODE_SRC, f), path.join(nodeDir, f));
  }
  fs.copyFileSync(ENGINE_SRC, path.join(nodeDir, 'engine.mjs'));
  return { tmp, nodeDir, pluginRoot: path.join(tmp, 'plugin') };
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

async function runCase(t, withEnv) {
  const rt = makeRuntime();
  t.after(() => fs.rmSync(rt.tmp, { recursive: true, force: true }));
  const fakeRoot = path.join(rt.tmp, 'fake-root');
  const prev = process.env.AMOEBA_PLUGIN_ROOT;
  if (withEnv) process.env.AMOEBA_PLUGIN_ROOT = fakeRoot;
  else delete process.env.AMOEBA_PLUGIN_ROOT;
  t.after(() => {
    if (prev === undefined) delete process.env.AMOEBA_PLUGIN_ROOT;
    else process.env.AMOEBA_PLUGIN_ROOT = prev;
  });

  // 唯一 query 强制重新求值模块顶层（PLUGIN_ROOT 在 import 时计算一次）。
  const url = pathToFileURL(path.join(rt.nodeDir, 'server.mjs')).href + '?case=' + (withEnv ? 'env' : 'plain');
  const { start } = await import(url);
  const started = start({ listen: 0, logger: () => {} }); // 不传 dataDir => 独立启动分支
  const expected = path.join(rt.pluginRoot, '.data', 'miniapp-config.json');
  const hijacked = path.join(fakeRoot, '.data', 'miniapp-config.json');
  try {
    // 等任一处落盘：修复版落 expected，缺陷版落 hijacked。
    // 不等固定一侧，缺陷版才不会空等超时；断言再判落点是否正确。
    await waitFor(() => fs.existsSync(expected) || fs.existsSync(hijacked));
    assert.equal(fs.existsSync(expected), true, '数据目录应落在插件根 .data');
    assert.equal(fs.existsSync(hijacked), false, 'AMOEBA_PLUGIN_ROOT 不得改写数据目录');
  } finally {
    // 失败路径也必须 dispose：否则 start() 的 http server / 后台任务会让进程挂死。
    const handle = await started;
    await handle.dispose();
  }
  return expected;
}

test('独立启动数据目录不设环境变量时落在插件根 .data', async (t) => {
  await runCase(t, false);
});

test('AMOEBA_PLUGIN_ROOT 指向别处时数据目录仍落在插件根 .data', async (t) => {
  await runCase(t, true);
});
