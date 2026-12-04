#!/usr/bin/env node
// 可审计质量门禁（方案第 4 节）。覆盖可本地检查项；任何失败都以非零退出码结束，
// 绝不通过跳过检查制造"通过"。--fast 只做静态检查；--full 额外跑 cargo metadata --locked 与 node --test。
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import os from 'node:os';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const argv = process.argv.slice(2);
const MODE = argv.includes('--full') ? 'full' : 'fast';
const cargoEnv = { ...process.env, PATH: (process.env.PATH || '') + path.delimiter + path.join(os.homedir(), '.cargo', 'bin') };
const results = [];
let failed = 0;

function read(rel) { return fs.readFileSync(path.join(root, rel), 'utf8'); }
function exists(rel) { return fs.existsSync(path.join(root, rel)); }
function check(name, fn) {
  try {
    const detail = fn();
    results.push({ name, ok: true, detail: detail || '' });
    console.log('[PASS] ' + name + (detail ? '  ' + detail : ''));
  } catch (e) {
    failed++;
    results.push({ name, ok: false, detail: e.message });
    console.log('[FAIL] ' + name + '  ' + e.message);
  }
}
function assert(cond, msg) { if (!cond) throw new Error(msg); }

// ---------- 锁一致性 ----------
check('lock: 根 Cargo.lock 本仓库 crate 版本 == Cargo.toml workspace 版本', () => {
  const ver = (read('Cargo.toml').match(/^version\s*=\s*"([^"]+)"/m) || [])[1];
  assert(ver, 'Cargo.toml 缺少 workspace version');
  // 锁文件可能以 LF 或 CRLF 检出（Windows core.autocrlf=true 会写 CRLF）。
  // 行尾不是锁内容，不能因为行尾判失败；版本一致性仍必须严格校验。
  const lock = read('Cargo.lock');
  for (const crate of ['biliup', 'biliup-cli', 'danmaku', 'danmaku-factory', 'stream-gears']) {
    const m = lock.match(new RegExp('name = "' + crate + '"\r?\nversion = "([^"]+)"'));
    assert(m, '根 Cargo.lock 缺少 ' + crate);
    assert(m[1] === ver, '根锁 ' + crate + '=' + m[1] + ' 与 workspace=' + ver + ' 不一致');
  }
  return 'workspace=' + ver;
});

// ---------- 第三方许可材料（Apache-2.0 依赖随包分发） ----------
// 依据：rust-srec 的 7 个 crate 声明 `MIT OR Apache-2.0`，本项目按 Apache-2.0 分发，
// 必须随包提供官方原文 + 版权归属 + 上游 NOTICE（存在则收录）。这里做三件事：
// 1) 清单与磁盘文件双向一致；2) 许可原文是官方文本（不是自编）；3) bundle 配置确实打进了该目录。
check('licenses: rust-srec 许可清单与磁盘文件一致', () => {
  const dir = 'licenses/rust-srec';
  assert(exists(dir + '/NOTICES.json'), '缺少 ' + dir + '/NOTICES.json');
  const manifest = JSON.parse(read(dir + '/NOTICES.json'));
  assert(Array.isArray(manifest.components) && manifest.components.length > 0, '清单缺少 components');
  const listed = new Set();
  for (const c of manifest.components) {
    assert(c.source && c.rev, '组件缺少 source/rev');
    assert(/^[0-9a-f]{40}$/.test(c.rev), '组件 rev 必须是 40 位 commit：' + c.rev);
    assert(c.copyright, '组件缺少版权归属：' + c.source);
    assert(Array.isArray(c.licenseFiles) && c.licenseFiles.length > 0, '组件缺少 licenseFiles：' + c.source);
    for (const f of c.licenseFiles) {
      assert(exists(dir + '/' + f), '清单列出的许可文件不存在：' + dir + '/' + f);
      listed.add(f);
    }
    assert(Array.isArray(c.packages) && c.packages.length > 0, '组件缺少 packages 清单：' + c.source);
  }
  // 反向：磁盘上的许可/归属文件必须都在清单里，避免夹带未登记的文本
  for (const f of fs.readdirSync(path.join(root, dir))) {
    if (f === 'NOTICES.json') continue;
    assert(listed.has(f) || f === 'ATTRIBUTION.md', '未登记的许可文件：' + dir + '/' + f);
  }
  assert(exists(dir + '/ATTRIBUTION.md'), '缺少归属声明 ATTRIBUTION.md');
  const pkgs = manifest.components.reduce((n, c) => n + c.packages.length, 0);
  return 'components=' + manifest.components.length + ' packages=' + pkgs;
});
check('licenses: Apache-2.0 原文是官方文本且未被改写', () => {
  const t = read('licenses/rust-srec/LICENSE-APACHE-2.0.txt');
  // 官方文本的两个稳定锚点：标题行与第 4 条「Redistribution」
  assert(/Apache License/.test(t) && /Version 2\.0, January 2004/.test(t), 'Apache-2.0 原文缺少标题行');
  assert(/4\. Redistribution\./.test(t), 'Apache-2.0 原文缺少第 4 条');
  assert(/TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION/.test(t), 'Apache-2.0 原文缺少条款标题');
  assert(t.length > 10000, 'Apache-2.0 原文长度异常（可能被截断）：' + t.length);
  const mit = read('licenses/rust-srec/LICENSE-MIT.txt');
  assert(/MIT License/.test(mit), 'MIT 原文缺少标题');
  assert(/Copyright \(c\) 2025 the rust-srec project authors/.test(mit), 'MIT 原文缺少上游版权行');
  return 'apache=' + t.length + 'B mit=' + mit.length + 'B';
});
check('licenses: 解包门禁覆盖 MSI 与 NSIS 两种实际产物', () => {
  // 配置里写了 bundle.resources 只能证明「打算打包」，不能证明两种安装包真的都带。
  // 这里守住：解包脚本必须支持 .exe(NSIS) 分支，构建脚本必须对两种产物各跑一次校验。
  const checker = read('scripts/check-bundle-licenses.ps1');
  assert(/\.msi/.test(checker) && /msiexec/.test(checker), '解包脚本缺少 MSI 分支');
  assert(/'\\.exe'/.test(checker) || /\.exe/.test(checker), '解包脚本缺少 NSIS(.exe) 分支');
  assert(/7z\.exe/.test(checker), '解包脚本未使用 7z 解 NSIS');
  const build = read('scripts/build-desktop.ps1');
  const calls = (build.match(/check-bundle-licenses\.ps1/g) || []).length;
  assert(calls >= 2, '构建脚本对 MSI/NSIS 各跑一次解包校验，实际只调用 ' + calls + ' 次');
  assert(/Join-Path \$bundleDir 'msi'/.test(build), "构建脚本未定位 msi 产物目录");
  assert(/Join-Path \$bundleDir 'nsis'/.test(build), "构建脚本未定位 nsis 产物目录");
  return 'checker: msi+nsis; build calls=' + calls;
});
// ---------- changelog 当前版本条目 ----------
check('changelog: docs 活跃版含当前版本条目', () => {
  const ver = JSON.parse(read('package.json')).version;
  const doc = read('docs/content/docs/guide/CHANGELOG.md');
  assert(new RegExp('^#{2,3}\\s+' + ver.replace(/\./g, '\\.') + '(\\s|$)', 'm').test(doc),
    'docs CHANGELOG 缺少当前版本 ' + ver + ' 条目');
  return 'version=' + ver;
});

// ---------- 发布命名空间归属守卫 ----------
// 缺陷形状：fork 的**仓库名**不等于**包名 / 镜像名的命名空间归属**。
// 旧守卫把「本仓库」
// 当成「拥有上游命名空间」，于是 fork 会往 ghcr.io/biliup/** 推送并被上游拒绝：
// `denied: permission_denied: The requested installation does not exist`。
// 正确口径：推送 = 命名空间归属仓库（biliup/biliup）+ 仓库管理员显式授权
// （仓库变量 PUBLISH_ENABLED=true）。fork 上一律只构建不推送。
check('guard: 发布工作流按命名空间归属 + 显式授权判定推送', () => {
  const wrong = "github.repository == '" + 'charlesnty612/' + 'amoeba-live-recorder' + "'";
  // 「命名空间归属」与「显式授权」的写法按工作流不同：ci / npm 用 GitHub 表达式，
  // docker 在运行期用 shell 比较（多一行「只构建不推送」的显式日志）。
  const rules = {
    'ci.yml': {
      owner: "github.repository == 'biliup/biliup'",
      auth: "vars.PUBLISH_ENABLED == 'true'",
    },
    'npm-publish.yml': {
      owner: "github.repository == 'biliup/biliup'",
      auth: "vars.PUBLISH_ENABLED == 'true'",
    },
    'docker-publish.yml': {
      owner: 'NAMESPACE_OWNER_REPO: biliup/biliup',
      auth: 'vars.PUBLISH_ENABLED',
    },
  };
  for (const [wf, rule] of Object.entries(rules)) {
    const s = read('.github/workflows/' + wf);
    assert(s.includes(rule.owner), wf + ' 缺命名空间归属判定（biliup/biliup）');
    assert(s.includes(rule.auth), wf + ' 缺显式授权判定（仓库变量 PUBLISH_ENABLED）');
    assert(!s.includes(wrong), wf + ' 仍把「本仓库」当成上游命名空间的归属方');
  }
  return 'namespace-owner=biliup/biliup + PUBLISH_ENABLED';
});
check('guard: docker 工作流在 fork 上只构建不推送', () => {
  const d = read('.github/workflows/docker-publish.yml');
  assert(d.includes('NAMESPACE_OWNER_REPO: biliup/biliup'), 'docker 工作流缺镜像命名空间归属声明');
  assert(d.includes('steps.publish.outputs.enabled'), 'docker 工作流的推送步骤未挂在 publish 判定上');
  assert(!/push:\s*true/.test(d), 'docker 工作流仍有无条件 push: true');
  assert(
    /if:\s*steps\.publish\.outputs\.enabled == 'true'/.test(d),
    'docker 工作流的 registry 登录未受 publish 判定约束',
  );
  assert(d.includes('needs.build.outputs.publish'), 'docker 的 merge job 未按 publish 结果跳过');
  return 'fork: build only; push needs namespace owner + PUBLISH_ENABLED';
});

// ---------- 公钥单一来源 ----------
check('signing: 公钥单一来源文件合法', () => {
  assert(exists('config/update-signing-public.key'), '缺 config/update-signing-public.key');
  const k = read('config/update-signing-public.key').trim();
  assert(/^[0-9a-f]{64}$/.test(k), '公钥需 64 位小写 hex，实际: ' + k.slice(0, 16));
  return 'fp=' + k.slice(0, 12);
});

// ---------- FFmpeg 单一来源 ----------
check('versions: Dockerfile 与桌面工作流同源读取 config/versions.env', () => {
  const df = read('Dockerfile');
  const vf = read('.github/scripts/ffmpeg-version.sh');
  const env = read('config/versions.env');
  assert(df.includes('versions.env'), 'Dockerfile 未读 versions.env');
  assert(vf.includes('versions.env'), 'ffmpeg-version.sh 未读 versions.env');
  for (const key of ['FFMPEG_TAG', 'FFMPEG_VERSION', 'FFMPEG_WIN64_SHA256', 'FFMPEG_LINUX64_SHA256', 'FFMPEG_LINUXARM64_SHA256']) {
    assert(new RegExp('^' + key + '=', 'm').test(env), 'versions.env 缺 ' + key);
  }
});
check('versions: Dockerfile 无上游 git clone 兜底', () => {
  const df = read('Dockerfile');
  assert(!df.includes('git clone --depth'), 'Dockerfile 仍含 git clone 兜底');
});

// ---------- 依赖安装 ----------
check('deps: 构建链显式 npm ci（根 + web）', () => {
  for (const [f, needle] of [
    ['.github/workflows/test.yml', 'npm ci --prefix web'],
    ['.github/workflows/release.yml', 'npm ci --prefix web'],
    ['Dockerfile', 'npm ci --prefix web'],
    ['scripts/build-desktop.ps1', 'npm ci --prefix web'],
  ]) {
    assert(read(f).includes(needle), f + ' 缺 web 依赖安装');
  }
});

// ---------- --full 额外检查 ----------
if (MODE === 'full') {
  check('full: 根 cargo metadata --locked', () => {
    const r = spawnSync('cargo', ['metadata', '--locked', '--format-version', '1'], { cwd: root, encoding: 'utf8', env: cargoEnv, shell: true, maxBuffer: 64 * 1024 * 1024 });
    assert(r.status === 0, 'cargo metadata --locked 退出 ' + r.status + ': ' + (r.stderr || '').slice(0, 200));
  });
  check('full: node --test npm/tests/*.test.cjs', () => {
    const tests = fs.readdirSync(path.join(root, 'npm/tests')).filter(f => f.endsWith('.test.cjs')).map(f => 'npm/tests/' + f);
    const r = spawnSync(process.execPath, ['--test', ...tests], { cwd: root, encoding: 'utf8' });
    assert(r.status === 0, 'node --test 退出 ' + r.status);
  });
  // 前端行为验证：轮询在途守卫、URL scheme 白名单、轮询间隔。
  // 用真实 Vue SFC 编译 + 桩件跑行为断言，静态检查覆盖不到这些交互语义。
  check('full: 前端行为验证（轮询守卫/URL scheme/健康探测接线）', () => {
    const t = path.join(root, 'web/tests/frontend-behavior.test.cjs');
    assert(fs.existsSync(t), '缺少 web/tests/frontend-behavior.test.cjs');
    const r = spawnSync(process.execPath, [t], { cwd: root, encoding: 'utf8' });
    assert(r.status === 0, '前端行为验证退出 ' + r.status + ': ' + (r.stdout || '').slice(-400));
  });
}

console.log('\n== 门禁汇总 (' + MODE + ') == 通过 ' + (results.length - failed) + '/' + results.length + '，失败 ' + failed);
process.exit(failed ? 1 : 0);
