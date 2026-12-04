// context.dataDir 配置持久化（Sidecar / 外部模式切换、令牌脱敏）。
import { readFileSync, writeFileSync, mkdirSync, chmodSync, existsSync } from 'node:fs';
import { join, dirname } from 'node:path';

const DEFAULT_CONFIG = Object.freeze({
  mode: 'sidecar',
  binaryPath: '',
  ffmpegPath: '',
  renderToolsDir: '',
  desktopToken: '',
  remote: {
    baseUrl: '',
    authMode: 'none', // none | auth | token
    username: '',
    appPassword: '',
    token: '',
  },
});

// 写盘时存在的敏感字段（磁盘上明文，权限 0600；对外 GET 只暴露 has*）。
const SECRET_FIELDS = ['desktopToken', 'remote.appPassword', 'remote.token'];

function clone(obj) {
  return JSON.parse(JSON.stringify(obj));
}

function merge(base, patch) {
  const out = clone(base);
  for (const [k, v] of Object.entries(patch || {})) {
    if (v && typeof v === 'object' && !Array.isArray(v) && out[k] && typeof out[k] === 'object') {
      out[k] = merge(out[k], v);
    } else if (v !== undefined) {
      out[k] = v;
    }
  }
  return out;
}

export function createConfigStore(dataDir) {
  const file = join(dataDir, 'miniapp-config.json');
  let cache = clone(DEFAULT_CONFIG);
  try {
    mkdirSync(dataDir, { recursive: true });
    if (existsSync(file)) {
      const parsed = JSON.parse(readFileSync(file, 'utf8'));
      cache = merge(DEFAULT_CONFIG, parsed);
    }
  } catch {
    // 配置损坏时回退默认值，不抛出（start 门禁不受影响）。
    cache = clone(DEFAULT_CONFIG);
  }
  cache = merge(DEFAULT_CONFIG, cache);

  function persist() {
    try {
      mkdirSync(dirname(file), { recursive: true });
      writeFileSync(file, JSON.stringify(cache, null, 2), 'utf8');
      // Unix 0600；Windows 忽略 chmod（ACL 由宿主 dataDir 负责）。
      try { chmodSync(file, 0o600); } catch { /* no-op on Windows */ }
    } catch {
      // 持久化失败不致命，返回 false 供上层提示。
      return false;
    }
    return true;
  }
  // 首次启动落盘一次，确保文件存在且权限收紧。
  if (!existsSync(file)) persist();

  return {
    file,
    get() {
      const view = clone(cache);
      for (const field of SECRET_FIELDS) {
        const parts = field.split('.');
        const last = parts.pop();
        const parent = parts.reduce((o, k) => (o ? o[k] : undefined), view);
        if (parent && parent[last]) {
          parent['has' + last[0].toUpperCase() + last.slice(1)] = true;
          parent[last] = '';
        }
      }
      return view;
    },
    // 仅供 Node 内部使用（注入请求头/拉起子进程），不对外暴露。
    secrets() {
      return clone(cache);
    },
    update(patch) {
      cache = merge(cache, patch);
      return persist();
    },
    raw() {
      return clone(cache);
    },
  };
}
