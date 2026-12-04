const fs = require('fs');
const path = require('path');
const os = require('os');
const esbuild = require(require.resolve('esbuild', { paths: [path.resolve('web'), __dirname] }));
const sfc = require(require.resolve('@vue/compiler-sfc', { paths: [path.resolve('web')] }));

const WEB = path.resolve('web');
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), 'pollguard-'));

const VUE_STUB = [
  'exports.ref = (v) => ({ value: v });',
  'exports.reactive = (o) => o;',
  'exports.computed = (f) => ({ get value() { return f(); } });',
  'exports.onMounted = (cb) => { (globalThis.__mounted ||= []).push(cb); };',
  'exports.onBeforeUnmount = (cb) => { (globalThis.__unmounted ||= []).push(cb); };',
  'exports.watch = () => {};',
  'exports.defineProps = () => (globalThis.__props || {});',
  'exports.defineEmits = () => (() => {});',
  'exports.nextTick = (f) => Promise.resolve().then(f);'
].join('\n');
const uiComponents = ['NButton','NCheckbox','NForm','NFormItem','NIcon','NInput','NInputNumber','NModal','NProgress','NSelect','NSpin','NSwitch','NTag','NTooltip','NDropdown'];
const icons = ['AddOutline','CloseOutline','DocumentTextOutline','GitCompareOutline','PlayForwardOutline','RefreshOutline','TrashOutline','CloudDownloadOutline','CopyOutline','DownloadOutline','MusicalNotesOutline','SearchOutline','VideocamOutline','CloudUploadOutline','PulseOutline','EllipsisHorizontal','OpenOutline','PauseOutline','PlayOutline','ListOutline','FilmOutline','SettingsOutline','LogOutOutline','PersonOutline','KeyOutline','LogInOutline','TicketOutline','AlertCircleOutline','CheckmarkCircleOutline'];
const NAIVE_UI_STUB = [...uiComponents.map(n => 'export const ' + n + ' = {};'),
  'export function useDialog(){ return { warning(){}, info(){}, success(){}, error(){} }; }',
  'export function useMessage(){ const s = globalThis.__messageSink; return { success(m){ s && s.push([\"success\", m]); }, error(m){ s && s.push([\"error\", m]); }, info(m){ s && s.push([\"info\", m]); }, warning(m){ s && s.push([\"warning\", m]); } }; }'].join('\n');
const VICON_STUB = icons.map(n => 'export const ' + n + ' = {};').join('\n');
const VUE_ROUTER_STUB = 'export function useRouter(){ return { push(){}, replace(){} }; }\nexport function useRoute(){ return { query:{}, params:{} }; }';
const API_STUB = [
  'const names = globalThis.__apiNames || [];',
  'module.exports = new Proxy({}, {',
  '  get: (t, p) => {',
  '    if (p === "__esModule") return false;',
  '    return (...args) => {',
  '      const h = globalThis.__api && globalThis.__api[p];',
  '      return h ? h(...args) : Promise.resolve([]);',
  '    };',
  '  },',
  '  ownKeys: () => names.concat(["default"]),',
  '  getOwnPropertyDescriptor: () => ({ enumerable: true, configurable: true })',
  '});'
].join('\n');
const PROXY_STUB = 'module.exports = new Proxy({}, { get: (t, p) => { if (p === "__esModule") return false; return new Proxy(function(){}, { get: () => undefined, apply: () => undefined }); } });';
const LIB_NAMES = ['useNow','formatBytes','formatDateTime','formatDuration','formatRate','platformName','platformTone','formatSize','formatNumber'];
const LIB_STUB = [
  'const names = ' + JSON.stringify(LIB_NAMES) + ';',
  'module.exports = new Proxy({}, {',
  '  get: (t, p) => {',
  '    if (p === "__esModule") return false;',
  '    return () => ({ value: 0, toString: () => "" });',
  '  },',
  '  ownKeys: () => names.concat(["default"]),',
  '  getOwnPropertyDescriptor: () => ({ enumerable: true, configurable: true })',
  '});'
].join('\n');

const stubPlugin = {
  name: 'stubs',
  setup(build) {
    build.onResolve({ filter: /^vue$/ }, () => ({ path: 'vue', namespace: 'stub' }));
    build.onResolve({ filter: /^naive-ui$|^@vicons\/ionicons5$|^vue-router$/ }, (a) => ({ path: a.path, namespace: 'stub' }));
    build.onResolve({ filter: /^@\// }, (a) => {
      const rel = a.path.slice(2);
      if (rel.startsWith('components/') || rel.endsWith('.vue')) return { path: a.path, namespace: 'stub' };
      for (const name of ['external-url', 'runtime-bridge', 'appearance']) {
        if (rel === 'lib/' + name) return { path: path.join(WEB, 'src/lib', name + '.ts'), namespace: 'file' };
      }
      if (rel.startsWith('lib/')) return { path: a.path, namespace: 'lib' };
      if (rel === 'api/update') return { path: path.join(WEB, 'src/api/update.ts'), namespace: 'file' };
      if (rel.startsWith('api/')) return { path: a.path, namespace: 'api' };
      // 别名可以省略扩展名（如 @/composables/useAuth）。逐个补后缀试探，
      // 找不到就交回原路径让 esbuild 报错，避免静默解析成别的东西。
      const base = path.join(WEB, 'src', rel);
      for (const ext of ['', '.ts', '.js', '.vue']) {
        if (fs.existsSync(base + ext) && fs.statSync(base + ext).isFile()) {
          return { path: base + ext, namespace: 'file' };
        }
      }
      return { path: base, namespace: 'file' };
    });
    build.onLoad({ filter: /.*/, namespace: 'stub' }, (a) => {
      if (a.path === 'vue') return { contents: VUE_STUB, loader: 'js' };
      if (a.path === 'naive-ui') return { contents: NAIVE_UI_STUB, loader: 'js' };
      if (a.path === '@vicons/ionicons5') return { contents: VICON_STUB, loader: 'js' };
      if (a.path === 'vue-router') return { contents: VUE_ROUTER_STUB, loader: 'js' };
      return { contents: PROXY_STUB, loader: 'js' };
    });
    build.onLoad({ filter: /.*/, namespace: 'lib' }, () => ({ contents: LIB_STUB, loader: 'js' }));
    build.onLoad({ filter: /.*/, namespace: 'api' }, () => ({ contents: API_STUB, loader: 'js' }));
  }
};

function extractScriptSetup(vueFile, extraExport) {
  const src = fs.readFileSync(vueFile, 'utf8');
  const { descriptor } = sfc.parse(src, { filename: vueFile });
  return "import { defineProps, defineEmits } from 'vue'\n" + descriptor.scriptSetup.content + (extraExport || '');
}

async function buildBundle(vueFile, extraExport) {
  const entry = path.join(TMP, path.basename(vueFile) + '.ts');
  fs.writeFileSync(entry, extractScriptSetup(vueFile, extraExport), 'utf8');
  const out = path.join(TMP, path.basename(vueFile) + '.cjs');
  await esbuild.build({ entryPoints: [entry], bundle: true, format: 'cjs', platform: 'node', outfile: out, plugins: [stubPlugin], loader: { '.png': 'dataurl' }, logLevel: 'silent' });
  return out;
}

function installDom() {
  const timers = [];
  globalThis.window = {
    setInterval: (fn, ms) => { const h = { fn, ms, cleared: false }; timers.push(h); return h; },
    clearInterval: (h) => { if (h) h.cleared = true; },
    addEventListener: () => {}, removeEventListener: () => {}, setTimeout: () => 0, clearTimeout: () => {},
    open: (...args) => { (globalThis.__opened ||= []).push(args[0]); return {}; },
  };
  globalThis.document = { visibilityState: 'visible', addEventListener: () => {}, removeEventListener: () => {} };
  globalThis.navigator = { clipboard: { writeText: async () => {} } };
  globalThis.sessionStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
  globalThis.__APP_VERSION__ = '1.1.1';
  return timers;
}

const tick = (ms) => new Promise((r) => setTimeout(r, ms));

async function runCase({ name, view, primary, secondary, payload }) {
  const bundle = await buildBundle(path.join(WEB, 'src/views', view));
  const timers = installDom();
  globalThis.__mounted = [];
  globalThis.__unmounted = [];
  let inflight = 0, maxInflight = 0, calls = 0;
  const pending = [];
  globalThis.__api = {};
  globalThis.__apiNames = [primary].concat(secondary || []);
  globalThis.__api[primary] = () => {
    calls++; inflight++; maxInflight = Math.max(maxInflight, inflight);
    let resolve;
    const promise = new Promise((res) => { resolve = res; });
    pending.push(() => { inflight--; resolve(payload); });
    return promise;
  };
  for (const apiName of secondary || []) {
    globalThis.__api[apiName] = () => Promise.resolve([]);
  }
  delete require.cache[require.resolve(bundle)];
  require(bundle);
  const mounted = globalThis.__mounted;
  if (!mounted.length) throw new Error(name + ': 未捕获 onMounted');
  const m = mounted[0]();
  await tick(10);
  // 让首次挂载加载完成，定时器才会注册
  pending.forEach((f) => f());
  await m;
  await tick(10);
  const timer = timers[timers.length - 1];
  if (!timer) throw new Error(name + ': 未注册轮询定时器');
  const baseline = calls;
  // 慢请求未完成时连续触发两次轮询
  timer.fn(); timer.fn();
  await tick(20);
  const concurrent = calls - baseline;
  const concurrentOk = maxInflight === 1 && concurrent === 1;
  // 在途请求失败（reject）后，下一轮应恢复
  pending.forEach((f) => f());
  await tick(30);
  const afterSettle = calls;
  timer.fn();
  await tick(20);
  const recovered = calls > afterSettle;
  // 卸载后不应再触发请求
  const beforeUnmount = calls;
  globalThis.__unmounted.forEach((cb) => cb());
  timer.fn();
  await tick(20);
  const noReqAfterUnmount = calls === beforeUnmount;
  const ok = concurrentOk && recovered && noReqAfterUnmount;
  console.log(name + ' maxInflight=' + maxInflight + ' concurrentCalls=' + concurrent +
    ' concurrentOk=' + concurrentOk + ' recovered=' + recovered +
    ' noReqAfterUnmount=' + noReqAfterUnmount + ' => ' + (ok ? 'PASS' : 'FAIL'));
  return ok;
}

// ForceUpdateGate / api/update 已在 Phase 2 物理删除；其轮询间隔用例失去检查对象，不再保留。

/**
 * AppShell 会员激活后的健康状态重探。
 *
 * 真实缺陷：应用以「会员未开通」启动时，loadMe/getOverview 都被 403 挡下，online=false；
 * 用户激活成功后门禁收起，但 AppShell 只在 onMounted 探测过一次，侧栏与顶栏会一直显示
 * 「录制服务未连接 / 服务离线」，直到手动重载——把已连上的服务报成掉线。
 *
 * 三条断言分别守住三件事，缺一条这个修复就会以另一种方式坏掉：
 *   1. 门禁期挂载后 online=false（保留真实的离线提示）
 *   2. 激活后重探 → online=true、version 到位（这才是修复本身）
 *   3. 重探时服务真不可达 → online 仍为 false（不许把 online 无条件置 true）
 * 外加一条静态接线断言：probeHealth 必须在挂载时接线，且源码不再引用已删除的会员门禁组件。
 */
async function runShellCase() {
  const shellPath = path.join(WEB, 'src/layouts/AppShell.vue');
  const src = fs.readFileSync(shellPath, 'utf8');
  const bundle = await buildBundle(shellPath, '\nexport { probeHealth, online, version };');
  installDom();
  globalThis.__mounted = [];
  globalThis.__unmounted = [];
  globalThis.__apiNames = ['getMe', 'getOverview', 'logout'];
  // denied = 会员未开通，任意 /v1/* 都被门禁 403 挡下；ok = 激活后服务可达。
  let mode = 'denied';
  globalThis.__api = {
    getMe: () =>
      mode === 'denied'
        ? Promise.reject(new Error('403 membership_required'))
        : Promise.resolve({ auth_enabled: false, username: null }),
    getOverview: () =>
      mode === 'denied'
        ? Promise.reject(new Error('403 membership_required'))
        : Promise.resolve({ version: '1.1.1' }),
    logout: () => Promise.resolve()
  };
  delete require.cache[require.resolve(bundle)];
  const mod = require(bundle);
  const mounted = globalThis.__mounted;
  if (!mounted.length) throw new Error('AppShell: 未捕获 onMounted');
  await mounted[0]();
  await tick(10);
  const gatedOffline = mod.online.value === false;

  // 激活成功：MembershipGate emit('activated') 走的正是这个函数。
  mode = 'ok';
  await mod.probeHealth();
  await tick(10);
  const recovered = mod.online.value === true;
  const versionOk = mod.version.value === '1.1.1';

  // 服务真的不可达时不许谎报在线。
  mode = 'denied';
  await mod.probeHealth();
  await tick(10);
  const staysOffline = mod.online.value === false;

  const wired = /onMounted\(probeHealth\)/.test(src) && !/MembershipGate/.test(src);

  const ok = gatedOffline && recovered && versionOk && staysOffline && wired;
  console.log('AppShell.probeHealth gatedOffline=' + gatedOffline + ' recovered=' + recovered +
    ' versionOk=' + versionOk + ' staysOffline=' + staysOffline + ' wired=' + wired +
    ' => ' + (ok ? 'PASS' : 'FAIL'));
  return ok;
}

async function runOpenCase() {
  const bundle = await buildBundle(path.join(WEB, 'src/components/StreamerCard.vue'), '\nexport { openRoom as __openRoom };');
  const cases = [
    { url: 'https://live.douyin.com/123', expectOpen: true, label: '正常 https' },
    { url: 'http://example.com/live', expectOpen: true, label: '正常 http' },
    { url: 'HTTPS://EXAMPLE.COM/LIVE', expectOpen: true, label: '大写 scheme' },
    { url: 'wxchannel-stream://internal/stream', expectOpen: true, label: '内部协议' },
    { url: 'javascript:alert(1)', expectOpen: false, label: 'javascript' },
    { url: 'data:text/html;base64,AA==', expectOpen: false, label: 'data' },
    { url: 'file:///C:/Windows/System32/cmd.exe', expectOpen: false, label: 'file' },
    { url: 'http%3A%2F%2Fexample.com', expectOpen: false, label: '编码绕过' },
    { url: ' https://example.com', expectOpen: false, label: '前导空格' },
    { url: 'https://example.com ', expectOpen: false, label: '尾随空格' }
  ];
  let fail = 0;
  for (const c of cases) {
    globalThis.__props = { streamer: { id: 1, url: c.url, remark: 'x', status: 'Idle' } };
    globalThis.__opened = [];
    delete require.cache[require.resolve(bundle)];
    const mod = require(bundle);
    mod.__openRoom();
    const opened = globalThis.__opened.length > 0;
    const ok = opened === c.expectOpen;
    if (!ok) fail++;
    console.log('StreamerCard.openRoom[' + c.label + '] opened=' + opened + ' expect=' + c.expectOpen + ' => ' + (ok ? 'PASS' : 'FAIL'));
  }
  console.log('OPEN_LINK_CASES=' + cases.length + ' FAIL=' + fail);
  return fail === 0;
}

async function run409Case() {
  const bundle = await buildBundle(
    path.join(WEB, 'src/components/AddStreamerModal.vue'),
    '\nglobalThis.__testExports = { submit, formData };'
  );
  installDom();
  globalThis.__messageSink = [];
  const reason = '这个直播间已经在列表里了：http://127.0.0.1:18083/sample.flv';
  globalThis.__apiNames = ['addStreamer', 'listCapabilities', 'updateStreamer', 'recordStream', 'getStatus'];
  globalThis.__api = {
    addStreamer: () => { const e = new Error(reason); e.status = 409; return Promise.reject(e); },
    listCapabilities: () => Promise.resolve([]),
  };
  delete require.cache[require.resolve(bundle)];
  require(bundle);
  const { submit, formData } = globalThis.__testExports;
  formData.value.url = 'http://127.0.0.1:18083/sample.flv';
  formData.value.remark = 'test';
  await submit();
  await tick(10);
  const errors = globalThis.__messageSink.filter((m) => m[0] === 'error');
  const shown = errors.length === 1 && errors[0][1] === reason;
  console.log('AddStreamer409 errorShown=' + shown + ' msg=' + JSON.stringify(errors[0] && errors[0][1]) + ' => ' + (shown ? 'PASS' : 'FAIL'));
  return shown;
}

(async () => {
  const results = [];
  results.push(await runCase({ name: 'StreamersView', view: 'StreamersView.vue', primary: 'listStreamers', secondary: ['getOverview'], payload: [] }));
  results.push(await runCase({ name: 'RelayView', view: 'RelayView.vue', primary: 'listRelays', secondary: ['listStreamers'], payload: [] }));
  results.push(await runCase({ name: 'ShortVideoView', view: 'ShortVideoView.vue', primary: 'listShortVideoTasks', secondary: ['getCookieStatus'], payload: [{ id: 1, status: 'running' }] }));
  results.push(await runShellCase());
  results.push(await runOpenCase());
  results.push(await run409Case());
  // 原 ForceUpdateGate 轮询间隔两例随组件删除而移除（Phase 2）。
  const fail = results.filter((r) => !r).length;
  console.log('POLL_GUARD_CASES=' + results.length + ' FAIL=' + fail);
  process.exit(fail ? 1 : 0);
})().catch((e) => { console.error('HARNESS_ERROR', (e && e.stack) || e); process.exit(2); });
