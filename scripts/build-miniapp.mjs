// 构建 MiniApp 原生净版载荷：前端 Vite 产物 + 清单 + 自检 + 净化门禁。
// 用法：node scripts/build-miniapp.mjs [--skip-client-scan]
//   --skip-client-scan 仅用于本机宿主验证：跳过前端产物的私有字面量扫描
//   （Phase 1 前端来自 master，尚未经 Phase 2 去 Tauri 化/去商业化剥离）。
//   默认全量扫描；命中私有字面量立即中断构建。
import { spawnSync } from 'node:child_process';
import { cpSync, mkdirSync, rmSync, readdirSync, lstatSync, readFileSync, writeFileSync, existsSync, statSync } from 'node:fs';
import { join, resolve, relative, isAbsolute } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
function dirname(p) { return p.replace(/[\\/][^\\/]+$/, '') || '.'; }

const REPO = resolve(HERE, '..');
const WEB = join(REPO, 'web');
const SRC = join(REPO, 'miniapp-plugin');
const DIST = join(REPO, 'dist-miniapp');
const CLIENT_OUT = join(DIST, 'miniapp', 'client');
const NODE_OUT = join(DIST, 'miniapp', 'node');
const SKIP_CLIENT_SCAN = process.argv.includes('--skip-client-scan');

function log(...a) { console.log('[build-miniapp]', ...a); }
function fail(msg) { console.error('[build-miniapp] FAIL:', msg); process.exit(2); }

// 私有字面量特征：用拼接构造，避免脚本自身含完整私有域名/路径。
const PRIV_HOST = 'ft' + 'studio.icu';
const FORBIDDEN = [
  PRIV_HOST,
  'oba-log-upl0ad',
  '/v1/' + 'membership',
  '/v1/support/' + 'logs',
  'latest-signed.json',
  'membership-base',
  'membership_gate',
  'MembershipGate',
  'ForceUpdateGate',
  '卡密',
  '机器码',
];

function run(cmd, args, opts) {
  const r = spawnSync(cmd, args, { stdio: 'inherit', ...opts });
  if (r.error) throw r.error;
  if (r.status !== 0) throw new Error(cmd + ' exited ' + r.status);
}

async function main() {
  // 0) 清理旧产物
  rmSync(DIST, { recursive: true, force: true });
  mkdirSync(CLIENT_OUT, { recursive: true });
  mkdirSync(NODE_OUT, { recursive: true });

  // 1) 前端构建：VITE_BASE=/app/（vite.config.ts 的 base = env || './'）
  log('building client (VITE_BASE=/app/) ...');
  const env = { ...process.env, VITE_BASE: '/app/' };
  run(process.execPath, [
    join(WEB, 'node_modules', 'vite', 'bin', 'vite.js'),
    'build', '--base', '/app/', '--outDir', CLIENT_OUT,
  ], { cwd: WEB, env });
  log('client built ->', relative(REPO, CLIENT_OUT));

  // 2) 拷贝清单与 Node 模块（源码 *.mjs）
  const copies = [
    [join(SRC, '.minimax-plugin', 'plugin.json'), join(DIST, '.minimax-plugin', 'plugin.json')],
    [join(SRC, 'package.json'), join(DIST, 'package.json')],
    [join(SRC, 'icon.png'), join(DIST, 'icon.png')],
    [join(SRC, 'miniapp', 'miniapp.json'), join(DIST, 'miniapp', 'miniapp.json')],
    // 第三方许可与项目声明：随包分发，满足 MIT / Apache-2.0 的声明保留义务。
    [join(REPO, 'LICENSE'), join(DIST, 'LICENSE')],
    [join(REPO, 'NOTICE'), join(DIST, 'NOTICE')],
  ];
  // 下载模块源码放在插件根，构建后进入 miniapp/node/，与 server.mjs 的相对导入一致。
  copies.push([join(SRC, 'engine.mjs'), join(NODE_OUT, 'engine.mjs')]);
  for (const f of ['server.mjs', 'proxy.mjs', 'sidecar.mjs', 'config.mjs', 'events.mjs']) {
    copies.push([join(SRC, 'miniapp', 'node', f), join(NODE_OUT, f)]);
  }
  for (const [from, to] of copies) {
    if (!existsSync(from)) fail('source missing: ' + relative(REPO, from));
    mkdirSync(dirname(to), { recursive: true });
    cpSync(from, to);
  }
  // licenses/ 整体递归复制（rust-srec / uncut / frontend 许可文本与审计清单）
  const licensesSrc = join(REPO, 'licenses');
  if (!existsSync(licensesSrc)) fail('source missing: licenses/');
  cpSync(licensesSrc, join(DIST, 'licenses'), { recursive: true });
  // Phase 1 包不携带 skills（配套运维 Skill 属 Phase 3 交付；源文件保留在仓库）
  log('manifest + node modules + licenses copied');

  // 4) 结构自检：无 node_modules / 无符号链接 / 无 .. / 无反斜杠路径 / 声明文件都存在
  const problems = [];
  function walk(dir) {
    for (const name of readdirSync(dir)) {
      const full = join(dir, name);
      const rel = relative(DIST, full).replace(/\\/g, '/');
      const st = lstatSync(full);
      if (st.isSymbolicLink()) { problems.push('symbolic link: ' + rel); continue; }
      if (name === 'node_modules') { problems.push('node_modules: ' + rel); continue; }
      if (rel.split('/').some((seg) => seg === '..')) problems.push('dotdot: ' + rel);
      if (rel.includes('\\')) problems.push('backslash in path: ' + rel);
      if (isAbsolute(name)) problems.push('absolute: ' + rel);
      if (st.isDirectory()) walk(full);
    }
  }
  walk(DIST);
  // Phase 1 包不得含 skills/ （防回归：源文件保留但不得随包发布）
  if (existsSync(join(DIST, 'skills'))) problems.push('unexpected skills/ in Phase 1 package');
  // 声明文件存在性
  const manifest = JSON.parse(readFileSync(join(DIST, 'miniapp', 'miniapp.json'), 'utf8'));
  const plugin = JSON.parse(readFileSync(join(DIST, '.minimax-plugin', 'plugin.json'), 'utf8'));
  const declared = [
    manifest.runtime?.entry,
    ...(manifest.artifacts?.client || []).map((p) => p.replace(/^\.\//, '')),
    ...(manifest.artifacts?.node || []).map((p) => p.replace(/^\.\//, '')),
    plugin.icon,
  ].filter(Boolean);
  for (const rel of declared) {
    if (!existsSync(join(DIST, rel))) problems.push('declared file missing: ' + rel);
  }
  if (problems.length) fail('structure self-check:\n  ' + problems.join('\n  '));
  log('structure self-check OK (no node_modules/symlink/../backslash; declared files present)');

  // 5) 开源净化门禁：扫描产出文本，命中私有字面量立即中断
  function scan(dir) {
    const hits = [];
    for (const name of readdirSync(dir)) {
      const full = join(dir, name);
      const rel = relative(DIST, full).replace(/\\/g, '/');
      const st = lstatSync(full);
      if (st.isSymbolicLink()) continue;
      if (st.isDirectory()) {
        if (SKIP_CLIENT_SCAN && rel === 'miniapp/client') { log('SKIP client scan (--skip-client-scan)'); continue; }
        hits.push(...scan(full));
      } else {
        // 只扫描文本类文件（跳过 png 等二进制）
        if (/\.(png|jpg|jpeg|webp|ico|woff2?|ttf|otf)$/i.test(name)) continue;
        let text;
        try { text = readFileSync(full, 'utf8'); } catch { continue; }
        for (const needle of FORBIDDEN) {
          if (text.includes(needle)) hits.push(rel + ' contains ' + JSON.stringify(needle));
        }
      }
    }
    return hits;
  }
  const hits = scan(DIST);
  if (hits.length) fail('clean-source gate hit private literals:\n  ' + hits.slice(0, 20).join('\n  '));
  log('clean-source gate OK (no private literals in scanned payload)');

  log('BUILD OK ->', relative(REPO, DIST));
}

main().catch((e) => fail(e?.stack || String(e)));
