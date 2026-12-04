// 自维护脱敏日志环 + /_miniapp/events SSE 广播 + /v1/activity-events 增量轮询。
// 不依赖 context.logger（宿主桥会截断消息并丢弃 fields 值）。
import { randomUUID } from 'node:crypto';

const RING_SIZE = 200;
const SECRET_RE = /(?:authorization|x-desktop-token|x-biliup-auth|cookie|set-cookie|token|appPassword|secret)[:=]?\s*[^\s,;]+/gi;

export function redact(text) {
  if (typeof text !== 'string') return String(text);
  return text.replace(SECRET_RE, (m) => {
    const sep = m.match(/[:=]/) ? m.match(/[:=]/)[0] : ':';
    return m.split(sep)[0] + sep + '***';
  });
}

export function createEventHub(fetchImpl, logFn) {
  const ring = [];
  const clients = new Set();
  let lastEventId = null;
  let pollTimer = null;
  let targetResolver = null;
  let stopped = false;

  function log(level, message, fields) {
    const entry = {
      ts: new Date().toISOString(),
      level,
      message: redact(message),
      fields: fields ? redact(JSON.stringify(fields)) : '',
    };
    ring.push(entry);
    if (ring.length > RING_SIZE) ring.shift();
    if (logFn) logFn(level, entry.message);
    return entry;
  }

  function snapshot() {
    return ring.slice();
  }

  function broadcast(event) {
    const payload = 'data: ' + JSON.stringify({ ...event, id: event.id || randomUUID() }) + '\n\n';
    for (const res of clients) {
      try { res.write(payload); } catch { clients.delete(res); }
    }
  }

  function subscribe(req, res) {
    res.statusCode = 200;
    res.setHeader('content-type', 'text/event-stream; charset=utf-8');
    res.setHeader('cache-control', 'no-cache, no-transform');
    res.setHeader('connection', 'keep-alive');
    res.setHeader('x-miniapp-proxy', '1');
    res.flushHeaders?.();
    res.write(': connected\n\n');
    clients.add(res);
    const cleanup = () => clients.delete(res);
    req.on('close', cleanup);
    req.on('error', cleanup);
  }

  async function pollOnce() {
    if (stopped || !targetResolver) return;
    try {
      const { base, headers } = targetResolver();
      if (!base) return;
      const url = new URL('/v1/activity-events', base);
      if (lastEventId != null) url.searchParams.set('after', String(lastEventId));
      const ctl = new AbortController();
      const timer = setTimeout(() => ctl.abort(), 5000);
      let data;
      try {
        const r = await fetchImpl(url, { headers, signal: ctl.signal });
        if (r.status === 200) data = await r.json();
      } finally {
        clearTimeout(timer);
      }
      const items = Array.isArray(data) ? data : (data?.events || data?.items || []);
      for (const ev of items) {
        const id = ev?.id ?? ev?.ts ?? Date.now();
        if (lastEventId == null || String(id) !== String(lastEventId)) {
          broadcast({ type: 'activity', ...ev, id });
          lastEventId = id;
        }
      }
    } catch (e) {
      log('warn', 'activity-events poll failed: ' + (e?.message || e));
    }
  }

  function startPolling(resolver, intervalMs = 3000) {
    targetResolver = resolver;
    if (pollTimer) return;
    pollTimer = setInterval(pollOnce, intervalMs);
    pollOnce();
  }

  function stop() {
    stopped = true;
    if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
    for (const res of clients) { try { res.end(); } catch { /* ignore */ } }
    clients.clear();
  }

  return { log, snapshot, broadcast, subscribe, startPolling, stop, get clients() { return clients.size; } };
}
