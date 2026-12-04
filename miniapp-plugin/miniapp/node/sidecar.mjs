// 双模式引擎管理器：sidecar 子进程拉起 + remote 外部实例桥接。
// 拉起采用能力探测：Phase 0 新版二进制用 --no-fleet/--shutdown-on-stdin-eof；
// master 旧版二进制降级用 --relay-listen 127.0.0.1:0（避免占用 19160 / 弹防火墙）。
import { spawn, spawnSync } from 'node:child_process';
import net from 'node:net';
import { existsSync, mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { randomBytes } from 'node:crypto';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function findBinary(dataDir, configured, log) {
  const exe = process.platform === 'win32' ? 'biliup.exe' : 'biliup';
  const candidates = [];
  if (configured) candidates.push(configured);
  candidates.push(join(dataDir, 'bin', exe));
  candidates.push(join(dataDir, 'bin', 'biliup'));
  for (const c of candidates) {
    if (c && existsSync(c)) return c;
  }
  // PATH 探测
  try {
    const cmd = process.platform === 'win32' ? 'where' : 'which';
    const r = spawnSync(cmd, ['biliup'], { encoding: 'utf8', windowsHide: true });
    if (r.status === 0) {
      const first = r.stdout.split(/\r?\n/).map((s) => s.trim()).find(Boolean);
      if (first && existsSync(first)) return first;
    }
  } catch { /* ignore */ }
  log('warn', 'biliup binary not found (candidates: ' + candidates.join(', ') + ')');
  return '';
}

function detectCapabilities(binary, log) {
  let help = '';
  try {
    const r = spawnSync(binary, ['server', '--help'], { encoding: 'utf8', windowsHide: true, timeout: 8000 });
    help = (r.stdout || '') + (r.stderr || '');
  } catch { /* ignore */ }
  const cap = {
    noFleet: help.includes('--no-fleet') || help.includes('AMOEBA_NO_FLEET'),
    stdinEof: help.includes('--shutdown-on-stdin-eof') || help.includes('AMOEBA_SHUTDOWN_ON_STDIN_EOF'),
    healthz: true, // /v1/healthz 只能运行时探测，先假设有，探活时降级
  };
  log('info', 'binary capabilities: ' + JSON.stringify(cap));
  return cap;
}

function freePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const port = srv.address().port;
      srv.close(() => resolve(port));
    });
  });
}

export function createEngineManager({ context, configStore, log, fetchImpl }) {
  const dataDir = context.dataDir;
  let child = null;
  let childPid = null;
  let closing = false;
  let mode = 'sidecar';
  let token = '';
  let baseUrl = '';
  let port = 0;
  let status = { mode: 'sidecar', ready: false, pid: null, lastError: '', capabilities: null };
  let pollTimer = null;
  let remoteHeaders = {};
  let cap = null;

  const cfg = configStore.raw();
  mode = cfg.mode === 'remote' ? 'remote' : 'sidecar';

  function setRemoteAuth() {
    remoteHeaders = {};
    const r = cfg.remote || {};
    if (mode !== 'remote') return;
    if (r.authMode === 'token' && r.token) {
      remoteHeaders.authorization = 'Bearer ' + r.token;
    }
    // auth 模式的账号登录由前端在远端页面完成，Node 透传 Cookie；不在此处存明文口令。
  }
  setRemoteAuth();

  function update(patch) {
    status = { ...status, ...patch };
    return status;
  }

  function getStatus() { return { ...status }; }

  function getConnection() {
    if (mode === 'remote') {
      if (!baseUrl) return null;
      return { baseUrl, mode: 'remote', remoteHeaders, status: getStatus() };
    }
    if (!baseUrl || !child) return null;
    return { baseUrl, mode: 'sidecar', token, status: getStatus() };
  }

  async function probeReady() {
    const healthCandidates = cap?.healthz === false ? [] : ['/v1/healthz', '/v1/overview', '/v1/system-stats'];
    for (const p of healthCandidates) {
      try {
        const ctl = new AbortController();
        const t = setTimeout(() => ctl.abort(), 1500);
        const r = await fetchImpl(new URL(p, baseUrl), {
          headers: { 'x-desktop-token': token },
          signal: ctl.signal,
        });
        clearTimeout(t);
        // 200 正常；401/404 也证明 HTTP 层已就绪（不同二进制版本路由/鉴权不同）。
        if ([200, 401, 404].includes(r.status)) return true;
      } catch { /* try next */ }
    }
    // 最终降级：TCP 可连即视为进程监听就绪。
    return new Promise((resolve) => {
      const u = new URL(baseUrl);
      const s = net.connect(Number(u.port) || 80, u.hostname);
      const done = (v) => { try { s.destroy(); } catch { /* ignore */ } resolve(v); };
      s.setTimeout(1200, () => done(false));
      s.once('connect', () => done(true));
      s.once('error', () => done(false));
    });
  }

  function startPolling() {
    if (pollTimer) return;
    pollTimer = setInterval(async () => {
      if (closing || !baseUrl) return;
      if (status.ready) return;
      const ok = await probeReady();
      if (ok) {
        update({ ready: true, lastError: '' });
        log('info', 'engine ready at ' + baseUrl);
        clearInterval(pollTimer); pollTimer = null;
      }
    }, 400);
  }

  async function startSidecar() {
    const binary = findBinary(dataDir, configStore.raw().binaryPath, log);
    if (!binary) { update({ lastError: 'biliup binary not found' }); return; }
    cap = detectCapabilities(binary, log);
    port = await freePort();
    token = randomBytes(32).toString('hex');
    baseUrl = 'http://127.0.0.1:' + port;
    mkdirSync(dataDir, { recursive: true });

    const args = ['server', '-b', '127.0.0.1', '-p', String(port)];
    if (cap.noFleet) args.push('--no-fleet');
    else args.push('--relay-listen', '127.0.0.1:0'); // master 降级路径
    if (cap.stdinEof) args.push('--shutdown-on-stdin-eof');

    const env = { ...process.env };
    env.AMOEBA_DATA_DIR = dataDir;
    env.AMOEBA_DESKTOP_TOKEN = token;
    if (configStore.raw().ffmpegPath) env.AMOEBA_FFMPEG_PATH = configStore.raw().ffmpegPath;
    if (configStore.raw().renderToolsDir) env.AMOEBA_RENDER_TOOLS_DIR = configStore.raw().renderToolsDir;
    // 若 master 二进制支持 --desktop-token 则显式传（Phase 0 之后由环境变量注入）。
    if (cap.stdinEof) args.push('--desktop-token', token);

    const isWin = process.platform === 'win32';
    try {
      child = spawn(binary, args, {
        env,
        windowsHide: true,
        detached: !isWin, // Unix 下成为进程组 leader，便于 kill(-pid)
        stdio: ['pipe', 'pipe', 'pipe'],
      });
    } catch (e) {
      update({ lastError: 'spawn failed: ' + (e?.message || e) });
      return;
    }
    childPid = child.pid;
    update({ pid: childPid, mode: 'sidecar', capabilities: cap });
    let stderr = '';
    child.stderr?.on('data', (buf) => {
      const s = buf.toString('utf8');
      stderr = (stderr + s).slice(-4000);
      log('warn', 'engine stderr: ' + s.trim().slice(0, 300));
    });
    child.stdout?.on('data', () => { /* drain */ });
    child.on('error', (e) => update({ lastError: 'child error: ' + (e?.message || e) }));
    child.on('exit', (code, sig) => {
      if (!closing) update({ ready: false, pid: null, lastError: 'engine exited code=' + code + ' sig=' + (sig || '') });
      child = null; childPid = null;
    });
    log('info', 'spawned engine pid=' + childPid + ' args=' + args.join(' '));
    startPolling();
  }

  function startRemote() {
    const r = configStore.raw().remote || {};
    if (!r.baseUrl) { update({ lastError: 'remote baseUrl not configured' }); return; }
    try {
      const u = new URL(r.baseUrl);
      if (!['http:', 'https:'].includes(u.protocol)) throw new Error('unsupported protocol');
      baseUrl = u.toString().replace(/\/$/, '');
      setRemoteAuth();
      update({ mode: 'remote', ready: true, lastError: '' });
      log('info', 'remote mode configured: ' + baseUrl + ' auth=' + (r.authMode || 'none'));
    } catch (e) {
      update({ lastError: 'invalid remote baseUrl: ' + (e?.message || e) });
    }
  }

  // start 不阻塞 10s 门禁：仅登记状态，实际拉起/探活在异步流程中进行。
  function start() {
    if (mode === 'remote') startRemote();
    else {
      update({ mode: 'sidecar', ready: false });
      // 让 start 先返回，下一拍再拉起子进程（不阻塞监听）。
      setImmediate(() => { startSidecar().catch((e) => update({ lastError: String(e) })); });
    }
  }

  function restart() {
    baseUrl = '';
    update({ ready: false, lastError: '' });
    if (mode === 'remote') startRemote();
    else setImmediate(() => { startSidecar().catch((e) => update({ lastError: String(e) })); });
  }

  // dispose 精准回收：先标记 closing → 关 stdin 优雅退出 1.1–1.2s → 超时进程树强杀。
  async function dispose() {
    closing = true;
    if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
    if (!child || !childPid) return;
    const pid = childPid;
    const proc = child;
    // 第一步：关闭 stdin 触发优雅退出（Phase 0 版会读 EOF 收尾）。
    try { proc.stdin?.end(); } catch { /* ignore */ }
    try { proc.stdin?.destroy(); } catch { /* ignore */ }
    await sleep(1150);
    if (proc.exitCode !== null || proc.signalCode !== null) return;
    // 第二步：进程树强杀兜底，确保 2 秒内清空。
    try {
      if (process.platform === 'win32') {
        const r = spawnSync('taskkill', ['/PID', String(pid), '/T', '/F'], { windowsHide: true, encoding: 'utf8' });
        log('info', 'taskkill result: ' + (r.stdout || r.stderr || '').trim().slice(0, 160));
      } else {
        try { process.kill(-pid, 'SIGKILL'); } catch { try { process.kill(pid, 'SIGKILL'); } catch { /* gone */ } }
      }
    } catch (e) {
      log('warn', 'force kill failed: ' + (e?.message || e));
    }
    await sleep(150);
  }

  return { start, restart, dispose, getStatus, getConnection };
}
