> 本文为 Batch 0 施工留痕，供后续批次接续；证据与命令均可复现。

# Batch 0 施工交接：MiniApp 阻断止血 / 控制面安全 / 运维与 CI P0

- 施工日期：2026-12-05
- 基准提交：`f7c2d91`（master，工作区起始干净）
- 修复方案：`live-stream-recorder-fix-plan-20261204.md` 的 Batch 0（BUG-01/02/03/10/11）
- 审查报告：`live-stream-recorder-bug-report-20261204.md`

## 一、开工门（做什么 / 不做什么 / DoD / 停止规则）

- **做什么**：修复报告 Batch 0 的 5 项 P0，配套可判别回归测试，跑通全门禁，留痕提交。
- **不做什么**：不 push（延续历史偏好）；不改 Rust 后端（属 Batch 1）；不做真机直播验收（本环境无真实直播流）。
- **完成定义 DoD**：`gates.mjs --full` 全绿；新增测试 10/10 绿且反向突变能变红；`npm --prefix web run typecheck` 通过；CHANGELOG 有条目。
- **停止规则**：门禁无法恢复为绿、或遇到需用户裁定的跨端契约分叉时停手报告。

## 二、错误前提检查（动手前核实）

1. **BUG-01 前提成立**：`crates/biliup-cli/src/entry.rs:254` 只读 `AMOEBA_DESKTOP_TOKEN` 环境变量，全仓无 `--desktop-token` CLI 定义（仅测试字符串出现），确认 Sidecar 模式必失败。
2. **BUG-10/11 前提成立**：`db-maintenance.sh` restore 直接 `cp` 不删残留 WAL；`release.yml` prepare job checkout 自引用 `needs.prepare.outputs.sha`。
3. **bridge token 按文档声称未实施（关键裁决，非实测）**：报告 BUG-02/03 建议「引入宿主一次性桥接令牌」。依据官方文档 `code.minimax.cn/docs/miniapp/host/security`（**声称，本会话未探针实测**）：宿主在所有 `node:http` 服务前装请求守卫——每次运行生成 32 字节凭据、Host 必须精确等于 `127.0.0.1:端口`（防 DNS rebinding）、凭据常量时间比对、页面不持有凭据且页面自设同名头会被覆盖。据此**不引入 bridge token**（与宿主安全模型冲突且冗余），这是对修复方案的偏离。若宿主行为与文档不符，`/_miniapp/*` 写接口只剩 Node 侧一道闸（且 `isLoopbackControl` 在 Origin 缺失时放行）。Node 侧已落地「回环 Host + 严格同源 Origin（含端口）」纵深校验 + 文件白名单/realpath。守卫实测方法见第五节限制 5。

## 三、修改清单（6 文件 + 1 新测试）

| 文件 | 缺陷 | 改动 |
| :--- | :--- | :--- |
| `miniapp-plugin/miniapp/node/sidecar.mjs` | BUG-01 | 删除 `args.push('--desktop-token', token)`；启动日志只记 pid/port/mode，不记 argv。 |
| `miniapp-plugin/miniapp/node/config.mjs` | BUG-03 | `merge()` 改字段白名单 + 拒原型污染键；`update()` 拒 `binaryPath`/`cliPath` 覆盖、拒 `remote.baseUrl` 指向 169.254 元数据段。 |
| `miniapp-plugin/miniapp/node/proxy.mjs` | BUG-02/03 | opened-file 扩展名白名单在 `realpath` 后判定 + 读取时复核；控制接口加回环 Host + 严格同源 Origin（含端口）。 |
| `scripts/db-maintenance.sh` | BUG-10 | restore 覆写前把目标目录既有 `*.sqlite3*` 移入 `.pre-restore-<时间戳>` 回滚目录。 |
| `.github/workflows/release.yml` | BUG-11 | prepare checkout `ref` 改 `steps.release.outputs.sha`（dist/publish 的 `needs.prepare.outputs.sha` 是正确的，未动）。 |
| `web/src/App.vue` | BUG-02 配套 | opened-file 裸 fetch 在宿主注入 `window.__DESKTOP_TOKEN__` 时补 `X-Desktop-Token` 头，与 `client.ts` 同链路。 |
| `npm/tests/miniapp-batch0.test.cjs` | 新增 | 10 项回归测试（ESM 动态 import + mock req/res）。 |

## 四、验证证据

- 基线（动手前）：`gates.mjs --fast` 11/11 PASS。
- 完工门禁：`node scripts/gates.mjs --full` **14/14 PASS**（含 cargo metadata --locked、node --test npm/tests/*.test.cjs、前端行为验证）。
- 回归测试：`node --test npm/tests/miniapp-batch0.test.cjs` **10/10 PASS**。
- 反向突变验证：`git stash` 回退到基线后 **1 通过 / 9 失败**；`git stash pop` 恢复后 **10 通过 / 0 失败**。9 项测试在缺陷版变红；唯一在基线通过的是「opened-file 白名单内扩展名签发 token」——它是正向测试（基线本就支持 .mp4），无需在缺陷版变红。
  - 中途修正记录：原型污染测试最初断言 `({}).polluted === undefined`，但基线 `out['__proto__']=...` 只改配置对象自身原型、所有出口 `clone` 后不可外部观测，该断言在基线也通过（假判别）；改为断言 `store.raw().evilField === undefined`（基线 `merge` 会接受白名单外字段，实测 `evilField` 进 raw），确认在基线变红。此过程暴露了「编辑返回成功但同 run_code 内 read 读到缓存快照」的工具行为，后续验证一律改用独立 run_code 调用读回。
- 前端类型：`npm --prefix web run typecheck`（vue-tsc --noEmit）退出码 0。
- MiniApp 构建：`node scripts/build-miniapp.mjs` BUILD OK（Vite 构建 + 结构自检 + 私有字面量扫描全过；`dist-miniapp/` 被 `.gitignore` 忽略，不入库）。
- BUG-10 动态验证：构造快照目录（1 个 `.sqlite3` + `SHA256SUMS`）与目标目录（陈旧 `.sqlite3`/`-wal`/`-shm` 共 3 文件），执行 `bash scripts/db-maintenance.sh restore <snap> <target> -apply` → 3 个旧文件全部移入 `target.pre-restore-<时间戳>`，目标目录只剩恢复后的主库、无残留 WAL/SHM，主库内容与快照一致。

## 五、已知限制 / 偏离说明

1. **BUG-03 原型污染危害降级**：报告称「原型污染」，实测基线 `out['__proto__']=...` 只设置配置对象自身原型，且 `get()`/`secrets()`/`raw()` 全部 `clone` 后返回，污染不可外部观测、无全局影响。本次仍按零容忍修复（字段白名单 + 拒原型键），但不宣称「修复了全局原型污染漏洞」。
2. **bridge token 不实施（按文档声称，偏离方案）**：依据官方文档声称（见二.3，未实测），宿主守卫应覆盖 DNS rebinding 与凭据校验；风险与验证方法见限制 5。宿主运行时注入 `window.__DESKTOP_TOKEN__` 的机制未在源码内（由宿主 MCode runtime 注入），本仓库不做假设性实现。Node 侧纵深防御（回环 Host + 严格同源 Origin）已落地。
3. **binaryPath 禁止 HTTP 改写**：用户若确需通过控制接口设置引擎路径，当前被拒（RCE 面取舍）。如后续有此需求，改为受控白名单路径再放开。
4. **未做真机验收**：Sidecar 启动 → 录制/暂停 → 文件登记读取的真实链路需真实 biliup 二进制与直播流，本轮只做静态 + 单测级验证。
5. **宿主端口守卫未在本会话探针实测**：bridge token 的不实施依据是官方文档声称（见二.3），未做运行时验证。可测方式：在宿主内启动 MiniApp 后，无凭据 `GET /__mavis/` 应返回 401、带宿主凭据应返回 204；若不符，需补回 bridge token 或强化 Node 侧鉴权（当前 Origin 缺失时 `isLoopbackControl` 放行，仅靠回环 Host 一道闸）。

## 六、下一步

Batch 1（BUG-04~09，Rust 后端 P0 安全与录制死锁/子进程失控）可与本批并行推进；本批未 push，待用户决定合入方式。
