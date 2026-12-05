> 本文为 Batch 2 施工留痕，供后续批次接续；证据与命令均可复现。声称与实测分离：凡标注「声称」或「未实测」处均未在本会话做运行时/真实环境验证。

# Batch 2 施工交接：MiniApp 代理/Sidecar 稳定性、补丁工具与发布加固

- 施工日期：2026-12-05
- 基准提交：`f474f1f`（Batch 0/1 之后：`8844fc9` / `a7bb70b` / `f474f1f`）
- 修复方案：`live-stream-recorder-fix-plan-20261204.md` 的 Batch 2（BUG-12~18/38/39，共 9 项）
- 审查报告：`live-stream-recorder-bug-report-20261204.md`

## 一、开工门（做什么 / 不做什么 / DoD / 停止规则）

- **做什么**：修 BUG-12/13/14/15/16/17/38/39（8 项）；BUG-18 按「错误前提检查」结论保持原样并记录理由；配套回归测试 + 反向突变验证 + 门禁全绿，留痕提交。
- **不做什么**：不 push；不改 BUG-18 的 CI vendored OpenSSL 兜底（见二.2）；不做真机桌面 E2E（无 biliup 二进制 + 无真实直播流）；不做 Docker 镜像构建验证（本机无 Docker）。
- **完成定义 DoD**：`gates.mjs --full` 全绿；Batch 2 测试 11/11 绿且核心项反向突变变红；`npm --prefix web run typecheck`、`build-miniapp` 通过；CHANGELOG/HANDOFF 有条目。
- **停止规则**：门禁无法恢复为绿、突变验证无法判别、或遇到需用户裁定的跨端契约分叉时停手报告。

## 二、错误前提检查（动手前核实）

1. **BUG-12/13 前提成立（实测源码）**：`restart()` 不停止旧 child、`cfg = configStore.raw()` 仅初始化快照一次、exit 回调无条件置空 child、`startSidecar` 无 closing 复查。
2. **BUG-18 前提不成立 → 保持原样（关键裁决）**：方案称 workspace reqwest 已用 rustls、Cargo.lock 无 openssl，似可删除 release.yml 里 `sed` + `cargo update` 的 vendored OpenSSL 补丁。但实测 reqwest 0.13.4 的 `default-tls = ["rustls"]`，`rustls = ["__rustls-aws-lc-rs","dep:rustls-platform-verifier","__rustls"]`；`sed` 同时设 `default-features=false`。**推测（未实测）**：该开关可能是为去掉 aws-lc-rs 与 rustls-platform-verifier——从 features 定义看二者由默认 rustls 引入，而 aws-lc-rs 可能难以交叉编译到 `aarch64-linux-android`；本机无 NDK，未做交叉编译，无法证实这是补丁的真实动机。`git log -S'native-tls-vendored'` 显示补丁在初始提交 `ef2978c` 即在，无「曾无补丁且成功」的历史可参照。本机无 Android NDK、openssl crate 未缓存，无法交叉编译实测。**结论：不删除该兜底**，改为声明式方案 `[target.'cfg(target_os="android")'.dependencies] reqwest = { default-features=false, ... }` 也不行——Cargo 同一包特性合并，子 target 声明关不掉基础声明的默认特性，必须改基础声明，风险外溢全平台。**故 BUG-18 记为「未实施 + 残留风险」，不声称修复。**
3. **BUG-39 前提成立（实测源码）**：Dockerfile 第 97 行 `rm -rf /usr/local/bin/ffprobe` 确实误删 Workbench/AutoClip/Editor 依赖的 ffprobe；final stage 默认 root。
4. **BUG-14/15/16/38/17 前提均经源码核实**，不再赘述。

## 三、修改清单（6 文件 + 1 新测试）

| 文件 | 缺陷 | 改动 |
| :--- | :--- | :--- |
| `miniapp-plugin/miniapp/node/sidecar.mjs` | BUG-12/13/38 | `transitionLock` 串行化 start/restart/dispose；`restart()` 先停旧进程等退出再重读 config（mode/remote.token 立即生效）；exit 回调仅在 `child === proc` 时置空；`startSidecar` 入口与 `await freePort` 后均查 closing；拉起前 `await yieldMacrotask()` 让出事件循环（避免 `detectCapabilities` 的 spawnSync 阻塞就绪探测）；探活轮询改 setTimeout 尾递归。 |
| `miniapp-plugin/miniapp/node/proxy.mjs` | BUG-14/15/16 | `handleUpgrade`：https 上游改 `tls.connect`、remote 模式注入完整 remoteHeaders、8s 连接超时、双端 close/error 销毁；`proxyHttp`：请求/响应侧完整剔除逐跳头（含 Connection 提名）、RFC 合并多值头、`res.on('close')` 销毁上游；静态/opened-file 封装 `streamFile`（挂 stream error / res close）+ `parseRange` 修正 `bytes=-500` 后缀解析；路由判定前安全 `decodeURIComponent`。 |
| `miniapp-plugin/miniapp/node/events.mjs` | BUG-38 | `SECRET_RE` 显式匹配 Bearer/Basic；redact 回调先判裸 scheme 前缀再判分隔符（防 base64 内 '=' 误判导致凭据泄露）；setTimeout 尾递归轮询；有界 `seenIds`（上限 500）去重；`startPolling` 同步 `polling` 标志堵重入。 |
| `miniapp-plugin/miniapp/node/server.mjs` | BUG-38 | engine/proxy 日志统一走 `eventHub.log`，先脱敏再入环。 |
| `tools/exe-patch/src/main.rs` | BUG-17 | `effective_apply_limit`：无 `--expect-size` 时补丁帧声明大小也不得超 1 GiB；`self_check` 失败立即删除坏补丁。 |
| `Dockerfile` | BUG-39 | 保留 `/usr/local/bin/ffprobe`（仅删 ffplay）；`VOLUME /opt` **之前**建非 root 用户并 `chown -R biliup:biliup /opt`，末尾 `USER biliup`。 |
| `npm/tests/miniapp-batch2.test.cjs` | 新增 | 11 项回归（行为级 + 源码结构断言），见第四节。 |

## 四、验证证据

- 完工门禁：`node scripts/gates.mjs --full` **14/14 PASS**；`npm --prefix web run typecheck` 退出码 0；`node scripts/build-miniapp.mjs` BUILD OK。
- Batch 2 测试：`node --test npm/tests/miniapp-batch2.test.cjs` **11/11 PASS**（8.8s，无挂死）；全量 `node --test npm/tests/*.test.cjs` **32 tests / 30 pass / 0 fail**（另 2 项为既有 skip/todo）。
- 反向突变验证（临时改回缺陷版 → 变红 → 恢复 → 变绿）：
  - BUG-38 redact：旧正则 → 「Bearer/Basic 令牌整段脱敏」变红。
  - BUG-13：refreshConfig 退化为一次性快照 → 「restart 重读 config」变红。
  - BUG-15：去掉 decodeURIComponent → 「%2f 编码路径」变红（实测 404≠200）。
  - BUG-16：parseRange 后缀退回旧解析 → 「bytes=-500」变红（返回 'AAA...'≠'BBB...'）。
  - BUG-12 行为测试：去掉两处 `yieldMacrotask` → 「start()/restart() 让出 macrotask」变红（实测 2130ms > 600ms），恢复后绿。
  - BUG-17：`effective_apply_limit` 去掉 min + `self_check` 不删补丁 → 两项 bug17_* 变红，恢复后绿。
- BUG-12 行为测试实现：用 `process.execPath`(node.exe) 作二进制 + 临时目录里 `--help` 忙等 1.2s 的 `server` 脚本，断言 `start()`/`restart()` 后 `setImmediate` 在 600ms 内触发；`finally` 内 `dispose()` + 恢复 cwd + 删临时目录，断言失败也不留孤儿进程。
- redact 自查发现并修复：初版对裸 `Basic dXNlcjpwYXNz=` 会把 base64 内 '=' 误当分隔符（实测输出 `Basic dXNlcjpwYXNz=***`），已改为先判 scheme 前缀，补两条断言。

## 五、已知限制 / 残留风险（不得声称已修复）

1. **BUG-18 未实施（见二.2）**：release.yml 仍保留 `sed` + `cargo update` 的 vendored OpenSSL 兜底。未做 Android 交叉编译实测（本机无 NDK）；是否真能用声明式方案替换，需在有 NDK 的环境验证后再定。
2. **BUG-14 https WS / BUG-15 逐跳头 / BUG-16 流式错误路径未做真实网络实测**：tls.connect 分支、Connection 提名头剥离、`streamFile` 的错误/关闭回调均为源码级与 mock 单测验证，未跑真实 https WS 握手与断流场景。
3. **Dockerfile 非 root 用户未做镜像构建验证**：本机无 Docker；`USER biliup` 与 `/opt` 属主设置在 VOLUME 前的正确性依据 Docker 文档（声称），未实际 build/run。若宿主机挂载卷 UID≠1000 需自行对齐。
4. **BUG-39 非 root 可能暴露新权限问题**：render-tools / ffmpeg 等路径均为 world-executable，未逐项核对；真机若报权限错误需回退或补 chown。
5. **未做桌面 E2E**：Sidecar 启动 → 切模式重启 → 录制/暂停 → 事件通知的真实链路需真实 biliup 二进制与直播流，本轮只做静态 + 单测级验证。

## 六、下一步

Batch 3（后端鉴权收口与转播/短视频/配置/上传稳定性，BUG-24~33/47~50）接续。本批未 push，待用户决定合入方式。残留风险 1（BUG-18）建议在具备 Android NDK 的环境专项处理并实测；风险 2/3 建议在真机冒烟阶段补验。
