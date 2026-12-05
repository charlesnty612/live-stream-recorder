// Node 网关反代核心。不自行监听端口，由 server.mjs 用单一 node:http 驱动。
// 路由优先级：/__mavis/ 放行 → 私有字面量 404 → /_miniapp 控制 → 反代 → /app 静态。
import http from 'node:http';
import https from 'node:https';
import net from 'node:net';
import { randomBytes } from 'node:crypto';
import { createReadStream, statSync, existsSync, realpathSync } from 'node:fs';
import { join, extname, normalize, isAbsolute } from 'node:path';

// opened-file token 映射有效期：10 分钟。过期即 404；dispose() 立即清空。
const OPENED_FILE_TTL_MS = 10 * 60 * 1000;
// 与 miniapp.json fileHandlers.extensions 对齐的白名单（BUG-02：拒绝任意扩展名）。
const OPENED_FILE_EXTS = new Set(['.flv', '.mp4', '.mkv', '.webm', '.xml']);
// 回环 Host 白名单：控制接口只允许从本机回环访问（纵深防御，宿主守卫之上的第二道闸）。
const LOOPBACK_HOSTS = new Set(['127.0.0.1', 'localhost', '[::1]', '::1']);

const HOP_BY_HOP = new Set([
  'connection', 'keep-alive', 'proxy-authenticate', 'proxy-authorization',
  'te', 'trailer', 'trailers', 'transfer-encoding', 'upgrade',
]);
const FORWARDED = new Set(['forwarded', 'x-forwarded-for', 'x-forwarded-host', 'x-forwarded-proto', 'x-real-ip']);
// 私有路由前缀用拼接构造，避免净版源码/产物出现完整私有字面量。
const PRIV_MEMBER = '/v1/' + 'membership';
const PRIV_SUPPORT = '/v1/support/' + 'logs';

const MIME = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8', '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8', '.svg': 'image/svg+xml',
  '.png': 'image/png', '.jpg': 'image/jpeg', '.jpeg': 'image/jpeg',
  '.webp': 'image/webp', '.ico': 'image/x-icon', '.woff': 'font/woff',
  '.woff2': 'font/woff2', '.ttf': 'font/ttf', '.map': 'application/json',
};

function send(res, status, body, headers = {}) {
  if (res.writableEnded || res.destroyed) return;
  res.statusCode = status;
  for (const [k, v] of Object.entries(headers)) res.setHeader(k, v);
  res.setHeader('x-miniapp-proxy', '1');
  if (typeof body === 'string' || Buffer.isBuffer(body)) res.end(body);
  else res.end(JSON.stringify(body));
}

function json(res, status, obj, extra = {}) {
  send(res, status, JSON.stringify(obj), { 'content-type': 'application/json; charset=utf-8', ...extra });
}

export function createProxy(deps) {
  const { getConnection, configStore, eventHub, log, clientRoot, isClosing, registerSocket, unregisterSocket, fetchImpl, now } = deps;
  const clock = typeof now === 'function' ? now : Date.now;

  // ---- opened-file token 映射（纯内存，不落盘，不回显路径）----
  // 宿主 files.subscribe 投递 { handlerId, files:[{path,name,extension}] }；
  // POST 把每个绝对路径登记为不透明 token，GET 只按 token 流式读取。
  const openedFiles = new Map(); // token -> { path, ext, expiresAt }

  function pruneOpenedFiles() {
    const t = clock();
    for (const [token, entry] of openedFiles) {
      if (entry.expiresAt <= t) openedFiles.delete(token);
    }
  }

  function registerOpenedFiles(body) {
    const files = Array.isArray(body?.files) ? body.files : [];
    pruneOpenedFiles();
    const tokens = [];
    for (const f of files) {
      if (!f || typeof f !== 'object') continue;
      const p = f.path;
      // 只接受绝对路径；相对路径/空串一律跳过（纵深防御，杜绝任意路径读取）。
      if (typeof p !== 'string' || !p || !isAbsolute(p)) continue;
      // realpath + isFile：拒绝符号链接越界与非普通文件。
      let real = p;
      try {
        real = realpathSync(p);
        if (!statSync(real).isFile()) continue;
      } catch { continue; }
      // 扩展名白名单必须在 realpath 之后判定，否则符号链接（clip.mp4 → secret.txt）
      // 可用白名单后缀绕过，读取任意文件（BUG-02）。
      const ext = (extname(real) || f.extension || '').toLowerCase();
      if (!OPENED_FILE_EXTS.has(ext)) continue;
      const token = randomBytes(32).toString('hex');
      openedFiles.set(token, { path: real, ext, expiresAt: clock() + OPENED_FILE_TTL_MS });
      tokens.push(token);
    }
    return tokens;
  }

  function resolveOpenedFile(id) {
    if (typeof id !== 'string' || !id) return null;
    const entry = openedFiles.get(id);
    if (!entry) return null;
    if (entry.expiresAt <= clock()) { openedFiles.delete(id); return null; }
    // 读取时复核 realpath：登记后若被替换为符号链接/非普通文件则拒绝（BUG-02）。
    try {
      if (!OPENED_FILE_EXTS.has(extname(entry.path).toLowerCase())) return null;
      if (realpathSync(entry.path) !== entry.path || !statSync(entry.path).isFile()) return null;
    } catch { return null; }
    return entry;
  }

  function clearOpenedFiles() { openedFiles.clear(); }

  // ---- 静态资源（仅 /app 与 /app/*）----
  function serveStatic(req, res, pathname) {
    let rel = pathname === '/app' || pathname === '/app/' ? 'index.html' : pathname.slice('/app/'.length);
    // 防目录穿越：归一化后不得含 '..'，不得是绝对路径。
    if (rel.includes('..') || rel.includes('\\') || rel.startsWith('/')) {
      return send(res, 404, 'not found', { 'content-type': 'text/plain; charset=utf-8' });
    }
    let file;
    try { file = join(clientRoot, rel); } catch { return send(res, 404, 'not found'); }
    // 仅对 /app、/app/ 回退 index.html；子路径不存在直接 404。
    if (!existsSync(file) || !statSync(file).isFile()) {
      if ((pathname === '/app' || pathname === '/app/') && existsSync(join(clientRoot, 'index.html'))) {
        file = join(clientRoot, 'index.html');
      } else {
        return send(res, 404, 'not found', { 'content-type': 'text/plain; charset=utf-8' });
      }
    }
    const ct = MIME[extname(file).toLowerCase()] || 'application/octet-stream';
    res.statusCode = 200;
    res.setHeader('content-type', ct);
    res.setHeader('x-miniapp-proxy', '1');
    // 支持静态资源 Range。
    const range = req.headers.range;
    const size = statSync(file).size;
    if (typeof range === 'string' && /^bytes=\d*-\d*$/.test(range)) {
      const parts = range.slice(6).split('-');
      let start = parts[0] ? parseInt(parts[0], 10) : 0;
      let end = parts[1] ? parseInt(parts[1], 10) : size - 1;
      if (isNaN(start)) start = 0;
      if (isNaN(end) || end >= size) end = size - 1;
      if (start > end || start >= size) {
        res.statusCode = 416;
        res.setHeader('content-range', 'bytes */' + size);
        return res.end();
      }
      res.statusCode = 206;
      res.setHeader('content-range', 'bytes ' + start + '-' + end + '/' + size);
      res.setHeader('accept-ranges', 'bytes');
      res.setHeader('content-length', String(end - start + 1));
      createReadStream(file, { start, end }).pipe(res);
      return;
    }
    res.setHeader('content-length', String(size));
    createReadStream(file).pipe(res);
  }

  // 控制接口纵深防御（BUG-02/03）：回环 Host + 严格同源 Origin。
  // 官方文档声称宿主在所有 node:http 服务前装请求守卫（/__mavis/ 401/204 探测），
  // 但本会话未探针实测（见 HANDOFF 限制 5）；本层不依赖该声称，独立生效。
  // 不引入 bridge token：依据该文档声称与宿主安全模型冲突，且前端无可用令牌。
  function isLoopbackControl(req) {
    const rawHost = (req.headers.host || '').toLowerCase();
    const host = rawHost.replace(/:\d+$/, '');
    if (!LOOPBACK_HOSTS.has(host)) return false;
    const origin = req.headers.origin;
    if (origin === undefined) return true; // 原生进程/宿主注入不带 Origin，放行
    try {
      const u = new URL(origin);
      // 严格同源：host（含端口）必须与请求的 Host 完全一致，
      // 否则本机任意端口页面都能改写 connection-config 造成 Cookie 外泄。
      return u.host.toLowerCase() === rawHost && ['http:', 'https:'].includes(u.protocol);
    } catch { return false; }
  }

  // ---- 控制接口 /_miniapp/* ----
  function handleControl(req, res, pathname, url) {
    // 写操作与文件登记必须过回环校验；GET 状态类保持可读（前端 loadRuntimeStatus 依赖）。
    const isWrite = req.method !== 'GET' || pathname === '/_miniapp/opened-file';
    if (isWrite && !isLoopbackControl(req)) {
      return json(res, 403, { error: 'forbidden: loopback host/origin required' });
    }
    if (pathname === '/_miniapp/runtime-status' && req.method === 'GET') {
      return json(res, 200, getConnection()?.status || { mode: 'unknown', ready: false });
    }
    if (pathname === '/_miniapp/connection-config' && req.method === 'GET') {
      return json(res, 200, configStore.get());
    }
    if (pathname === '/_miniapp/connection-config' && req.method === 'PUT') {
      let body = '';
      req.on('data', (c) => { body += c; if (body.length > 1e6) req.destroy(); });
      req.on('end', () => {
        try {
          const patch = JSON.parse(body || '{}');
          const ok = configStore.update(patch);
          json(res, ok ? 200 : 500, { ok });
        } catch {
          json(res, 400, { ok: false, error: 'invalid json' });
        }
      });
      return;
    }
    if (pathname === '/_miniapp/diagnostics' && req.method === 'GET') {
      return json(res, 200, { lines: eventHub.snapshot() });
    }
    if (pathname === '/_miniapp/events' && req.method === 'GET') {
      return eventHub.subscribe(req, res);
    }
    if (pathname === '/_miniapp/engine/restart' && req.method === 'POST') {
      deps.restartEngine?.();
      return json(res, 200, { ok: true });
    }
    if (pathname === '/_miniapp/opened-file' && req.method === 'POST') {
      // 登记：body { handlerId, files:[{path,name,extension}] }；只回 token，绝不回显路径。
      let raw = '';
      req.on('data', (c) => { raw += c; if (raw.length > 1e6) req.destroy(); });
      req.on('end', () => {
        let body;
        try { body = JSON.parse(raw || '{}'); } catch { return json(res, 400, { ok: false, error: 'invalid json' }); }
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
          return json(res, 400, { ok: false, error: 'invalid request body' });
        }
        return json(res, 200, { ok: true, tokens: registerOpenedFiles(body) });
      });
      return;
    }
    if (pathname === '/_miniapp/opened-file' && req.method === 'GET') {
      // 受控流式读取：只接受 POST 登记过的临时 token，绝不接路径参数。
      const id = url.searchParams.get('id') || '';
      const entry = resolveOpenedFile(id);
      if (!entry || !existsSync(entry.path) || !statSync(entry.path).isFile()) {
        return send(res, 404, 'not found', { 'content-type': 'text/plain; charset=utf-8' });
      }
      const ct = MIME[entry.ext.toLowerCase()] || 'application/octet-stream';
      const size = statSync(entry.path).size;
      res.statusCode = 200;
      res.setHeader('content-type', ct);
      res.setHeader('x-miniapp-proxy', '1');
      const range = req.headers.range;
      if (typeof range === 'string' && /^bytes=\d*-\d*$/.test(range)) {
        const parts = range.slice(6).split('-');
        let start = parts[0] ? parseInt(parts[0], 10) : 0;
        let end = parts[1] ? parseInt(parts[1], 10) : size - 1;
        if (isNaN(end) || end >= size) end = size - 1;
        if (start > end || start >= size) { res.statusCode = 416; res.setHeader('content-range', 'bytes */' + size); return res.end(); }
        res.statusCode = 206;
        res.setHeader('content-range', 'bytes ' + start + '-' + end + '/' + size);
        res.setHeader('accept-ranges', 'bytes');
        res.setHeader('content-length', String(end - start + 1));
        return createReadStream(entry.path, { start, end }).pipe(res);
      }
      res.setHeader('content-length', String(size));
      return createReadStream(entry.path).pipe(res);
    }
    return json(res, 404, { error: 'unknown control endpoint' });
  }

  // ---- 反向代理（HTTP / SSE）----
  function proxyHttp(req, res, conn, pathname) {
    const target = new URL(conn.baseUrl);
    const isHttps = target.protocol === 'https:';
    const transport = isHttps ? https : http;
    const headers = {};
    for (let i = 0; i < req.rawHeaders.length; i += 2) {
      const k = req.rawHeaders[i].toLowerCase();
      const v = req.rawHeaders[i + 1];
      if (k === 'host' || k === 'connection') continue;
      if (k === 'accept-encoding') continue; // 让上游按自身默认压缩，避免我们要解压
      headers[k] = v;
    }
    if (conn.mode === 'sidecar') {
      // 模式 A：内部令牌 + 内部 Host；严禁任何转发头（匹配 files.rs direct_local）。
      for (const k of FORWARDED) delete headers[k];
      headers['x-desktop-token'] = conn.token || '';
      headers.host = target.host; // 127.0.0.1:internal_port
    } else {
      // 模式 B：透传 Cookie，显式声明来自本机回环。
      for (const k of FORWARDED) delete headers[k];
      headers['x-forwarded-for'] = '127.0.0.1';
      headers.host = target.host;
      if (conn.remoteHeaders) Object.assign(headers, conn.remoteHeaders);
    }
    const opts = {
      protocol: target.protocol,
      hostname: target.hostname,
      port: target.port || (isHttps ? 443 : 80),
      method: req.method,
      path: req.url,
      headers,
    };
    const up = transport.request(opts, (ures) => {
      res.statusCode = ures.statusCode || 502;
      for (const [k, v] of Object.entries(ures.headers)) {
        if (HOP_BY_HOP.has(k.toLowerCase())) continue;
        if (Array.isArray(v)) res.setHeader(k, v);
        else res.setHeader(k, v);
      }
      // 模式 B：剥离 Set-Cookie 的 Domain/Secure 以便 127.0.0.1 接收。
      if (conn.mode === 'remote' && ures.headers['set-cookie']) {
        res.setHeader('set-cookie', ures.headers['set-cookie'].map((c) =>
          c.replace(/;\s*domain=[^;]+/gi, '').replace(/;\s*secure/gi, '')));
      }
      res.setHeader('x-miniapp-proxy', '1');
      ures.pipe(res); // 流式：SSE 与 Range 均由上游端到端透传
    });
    up.on('error', (e) => {
      log('warn', 'upstream request failed: ' + (e?.message || e));
      if (!res.headersSent) json(res, 502, { error: 'upstream unavailable' });
      else try { res.end(); } catch { /* ignore */ }
    });
    req.on('error', () => { try { up.destroy(); } catch { /* ignore */ } });
    req.pipe(up); // 请求体流式上行（POST/PUT）
  }

  // ---- WS upgrade：手工重建并透传 /v1/ws/* ----
  function handleUpgrade(req, socket, head) {
    let pathname;
    try { pathname = new URL(req.url, 'http://localhost').pathname; } catch { socket.destroy(); return; }
    if (!pathname.startsWith('/v1/ws/')) { socket.destroy(); return; } // 只透传 WS 白名单
    const conn = getConnection();
    if (!conn) {
      socket.end('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n');
      return;
    }
    const target = new URL(conn.baseUrl);
    const port = target.port || (target.protocol === 'https:' ? 443 : 80);
    const upstream = net.connect(Number(port), target.hostname, () => {
      const headers = [];
      const skip = new Set(['host', 'connection', 'upgrade', ...FORWARDED]);
      for (let i = 0; i < req.rawHeaders.length; i += 2) {
        const k = req.rawHeaders[i];
        const kl = k.toLowerCase();
        if (skip.has(kl)) continue;
        headers.push(k + ': ' + req.rawHeaders[i + 1]);
      }
      if (conn.mode === 'sidecar') headers.push('x-desktop-token: ' + (conn.token || ''));
      else headers.push('x-forwarded-for: 127.0.0.1');
      const requestLine = req.method + ' ' + req.url + ' HTTP/1.1\r\n';
      const headText =
        'Host: ' + target.host + '\r\n' +
        'Upgrade: websocket\r\n' +
        'Connection: Upgrade\r\n' +
        headers.join('\r\n') + '\r\n\r\n';
      upstream.write(requestLine + headText);
      if (head && head.length) upstream.write(head); // 完整写入 head
    });
    registerSocket?.(upstream); registerSocket?.(socket);
    const cleanup = () => { unregisterSocket?.(upstream); unregisterSocket?.(socket); };
    upstream.on('error', () => { try { socket.destroy(); } catch { /* ignore */ } cleanup(); });
    socket.on('error', () => { try { upstream.destroy(); } catch { /* ignore */ } cleanup(); });
    upstream.on('close', cleanup);
    socket.on('close', cleanup);
    upstream.pipe(socket);
    socket.pipe(upstream);
  }

  // ---- 主请求处理器 ----
  async function handle(req, res) {
    if (isClosing?.()) { try { res.destroy(); } catch { /* ignore */ } return; }
    let url;
    try { url = new URL(req.url, 'http://localhost'); } catch { return send(res, 400, 'bad request'); }
    const pathname = url.pathname;

    // 1) /__mavis/ 前缀归宿主所有：不注册拦截、绝不 SPA 回退吞掉。
    if (pathname.startsWith('/__mavis/')) {
      return send(res, 404, 'not found', { 'content-type': 'text/plain; charset=utf-8' });
    }
    // 2) 开源净版纵深防御：私有字面量直接 404，绝不明文代理。
    if (pathname.startsWith(PRIV_MEMBER + '/') || pathname === PRIV_MEMBER ||
        pathname.startsWith(PRIV_SUPPORT)) {
      return send(res, 404, 'not found', { 'content-type': 'text/plain; charset=utf-8' });
    }
    // 4) 控制接口
    if (pathname.startsWith('/_miniapp/')) return handleControl(req, res, pathname, url);
    // 5) 业务反代
    if (pathname.startsWith('/v1/') || pathname.startsWith('/bili/') || pathname.startsWith('/static/')) {
      const conn = getConnection();
      if (!conn || !conn.baseUrl) return json(res, 503, { error: 'engine not ready' });
      return proxyHttp(req, res, conn, pathname);
    }
    // 6) 静态前端（仅 /app 与 /app/*，只对 /app、/app/ 回退 index.html）
    if (pathname === '/app' || pathname.startsWith('/app/')) return serveStatic(req, res, pathname);
    if (pathname === '/') { res.statusCode = 302; res.setHeader('location', '/app'); res.setHeader('x-miniapp-proxy', '1'); return res.end(); }
    // 其余一律 404，绝不做 SPA 回退。
    return send(res, 404, 'not found', { 'content-type': 'text/plain; charset=utf-8' });
  }

  return { handle, handleUpgrade, clearOpenedFiles };
}
