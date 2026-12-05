# Batch 4 后端健壮性与 SSRF 修复（BUG-34~37 / BUG-51~59）

日期：2026-12-05
对应方案：`live-stream-recorder-fix-plan-20261204.md` 第四节 Batch 4（13 项）
对应缺陷清单：`live-stream-recorder-bug-report-20261204.md`（P1×4 + P2×9）
开工门：`HANDOFF_2026-12-05_Batch4_开工门.md`

## 一、结论先写

按项区分的口径：**11 项完整落地**（BUG-34/35/37/51/52/53/54/55/56/57/59）；**BUG-36 部分修复**（周期清理不再排队，remove()/sweep_once 路径与其余长读锁点未收）；**BUG-58 部分修复**（BEGIN IMMEDIATE + 事务内复检 ended_at 已做，方案要求的「合集归属移进事务」未做）。

最终树 `cargo check --workspace --locked --tests` = CARGO_EXIT 0、0 error。

实测口径（本机 win32，全部亲自跑，不采信子代理自述）：

| 命令 | 结果 |
| --- | --- |
| `cargo check --workspace --locked --tests` | exit=0，仅 warning |
| `cargo test -p biliup --locked --lib` | **335 passed / 0 failed / 8 ignored**（含 cos/kodo 新增用例） |
| `cargo test -p biliup-cli --locked --lib` | **1438 passed / 2 failed / 11 ignored**——2 个失败均为基线既有 `external_emoji_font_*` |
| `node scripts/gates.mjs --full` | **14/14 通过** |

反向突变（缺陷版必须红、恢复必须绿）共 **7 次**，覆盖 4 个缺陷：BUG-34（元数据拦截 / 环境变量 key 域隔离 / 不跟随重定向各 1 次）、BUG-35（公网 IP 校验）、BUG-36（周期清理不排队）、BUG-58（BEGIN IMMEDIATE / 事务内复检各 1 次）。证据见第四节。

## 二、逐项改法

### P1

**BUG-34 `/v1/auto-clip/test` 外泄环境变量 key + SSRF**
- `auto_clip/settings.rs` 新增 `guard_env_key_destinations`：环境变量 key 会被发往的地址集合必须是被保存配置地址集合的子集，否则 400 拒绝。前提已核对：`chat_key_destinations()` 的口径就是「chat 地址 + 未单独填转写 key 时的转写地址」，与环境变量 key 的实际去向一致。
- `auto_clip/model.rs`：`redirect(Policy::none())` 禁自动重定向；`target_is_metadata` 在发请求前拦 169.254/16、100.100.100.200、fd00:ec2::254 与 metadata.google.internal 等；`read_body_limited` 给响应体 8 MiB 硬上限（边读边计数，不是先读全再判）。
- 端点本身是 `ConfigEdit` 权限，非匿名。
- 口径：DNS 解析与 connect 之间仍有 TOCTOU 窗口，注释里写明「本端点不加 DNS pinning」。自建服务允许内网地址是**有意**保留（与 BUG-35 的公网强制不同）。

**BUG-35 `mosaic_frame` 取帧未校公网 IP / 未固定 DNS / 允许内网重定向**
- 删掉 `media_client()`；新增 `frame_from_secure_stream`：每跳 `resolve_public_addrs` 复用 `workbench::editor::public_http::public` 判定，`resolve_to_addrs` 固定 DNS，`no_proxy()`，`Policy::none()` 后手动逐跳（≤3 跳），禁 https→http 降级，跨源清空插件头。
- `public()` 复核过：IPv4 排除 private/loopback/link-local/unspecified/broadcast/documentation/multicast/0.0.0.0/240+、CGNAT、192.0.0/24、198.18/19；IPv6 只放 2000::/3 并排除 6to4 与 2001::/2001:db8，IPv4-mapped 递归判定。
- 旧的 `frame_from_stream` 保留给测试夹具，标 `#[allow(dead_code)]`（实际被 `mosaic_frame/tests.rs` 两处调用）。

**BUG-36 `MEDIA_LIFECYCLE` 长耗时读锁导致清理写锁饥饿 → 全站假死**
- 方案原处方是「导出/分析提前释放读锁 + 周期清理改 `try_write()`」。**处方只采纳了一半，理由有实测**：
- 采纳：`editor/export/jobs.rs`（prepare 后）、`editor/analysis/mod.rs`（指纹校验后）、`editor/export/frames.rs`（两处，prepare 后）、`editor/export/estimate.rs`（prepare_in_slot 后）立即 `drop(lifecycle)`。安全性前提已核：这两条删除路径的 SQL **都**排除 `editor_sources` 与在跑的 `render_sources`（`retention.rs` sweep 与 enforce_free_space 两处 WHERE 均确认）。
- 不采纳「`sweep_pending` 内部 try_write 跳过」：改成这样后，**11 个 retention 用例全部返回 0**（隔离跑 32 passed/11 failed，1.66s）。跳过=静默不清理，与「到期必删」的既有契约冲突。
- 最终落地：sweep_pending / enforce_free_space 拆成公共入口（write().await，确定性）+ *_holding 本体；新增 sweep_once_when_idle 供**周期任务**用，先 try_write 探测，拿不到就整轮跳过并返回 Ok(false)。周期任务是**本轮唯一改成不排队**的调用点；remove() 与 sweep_once 仍然排队，见下面残余风险。
- 跳过时必须**同时跳过水位暂停判断**（`if swept && let Some(min_free) = ...`）：清理没机会腾空间就暂停直播会误伤正在录的房间。
- **残余风险（未消除，不得当成已修）**：`retention::remove()`（每次录制结束都调用）与 `sweep_once` 仍用 `write().await`。只要还有跨 ffprobe/转码的长读锁存在（`workbench/editor.rs:523/666` 的 `metadata::prepare`、`analysis/mod.rs:276/332/406`、`clips/mod.rs:210/306`、`output_publish.rs:155/185`、`proxies.rs:194` 的逐源指纹探测），这条路仍可能挡住前台读锁。本轮只审计并收缩了 frames/estimate 两处，其余未逐点验证持锁时长。

**BUG-37 无头 Chromium 缺进程组隔离 / Drop 回收 / 并发上限**
- `export/browser.rs`：Unix `process_group(0)` + Drop `killpg`；Windows `OpenProcess(PROCESS_SET_QUOTA|PROCESS_TERMINATE)` → `AssignProcessToJobObject`（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）→ `CloseHandle`，Drop 里 `job != 0` 才 `CloseHandle`。
- `BROWSER_CONCURRENCY = 2` + `OwnedSemaphorePermit` 字段。
- 实现细节教训：`HANDLE`(=`*mut c_void`) 不实现 `Send`，会把 `Browser` 拖成不可跨 `tokio::spawn`，字段改存 `isize`；`tokio::process::Child` 既无 `as_std` 也无 `as_raw_handle`，改用 `child.id()` + `OpenProcess`。
- **未实测**：Windows Job 对象与 Unix killpg 两条分支本机都跑不了（本机 win32，Unix 分支不参与编译），只有编译期保证。

### P2

| 缺陷 | 改法 | 验证程度 |
| --- | --- | --- |
| BUG-51 | `monitor.rs` 新增 `await_actor_exit`：按 `&mut JoinHandle` 等，超时显式 `abort()` | 新测试 `a_hung_rooms_actor_is_aborted_after_the_shutdown_timeout` 通过 |
| BUG-52 | `download.rs` `done_notify: Arc<Notify>` → `done: CancellationToken`（广播 + 幂等） | 新测试覆盖「一次信号唤醒全部等待者 + 之后的新 waiter 立即通过」 |
| BUG-53 | `sync_downloader` 失败清理 streamlink；`streamlink.rs` `kill_on_drop(true)` | 仅机制级，端到端失败分支难注入 |
| BUG-54 | `upload.rs` `paths.first()` 判空 + warn 跳过 | 新测试 `upload_prepared_with_no_paths_does_not_panic` |
| BUG-55 | `live.rs` 透传 proxy；`cover_downloader` 加 scheme 白名单、UA 真发出去（原来 HeaderMap 构造了但从未使用）、10 MiB **流式**上限、写盘与 webp 转码移入 `spawn_blocking` | 新测试覆盖非 http(s) 拒绝、UA 透传、超限拒绝 |
| BUG-56 | `cos.rs`/`kodo.rs` `buffer_unordered(limit.max(1))`；3 处 `unwrap` → `ok_or_else` | cos/kodo 各 2 个新测试；**3 处 unwrap 仅代码审查**，无专门测试 |
| BUG-57 | `general.rs`/`youtube.rs` `kill_on_drop(true)` + 探测超时；`archive.txt` 改数据目录解析 | 编译 + workspace 测试；无专门断言 |
| BUG-58 | `store.rs delete_session` 改 `begin_with("BEGIN IMMEDIATE")`；事务内 `Some(None)` 分支改为 rollback + `NotEnded`（原来是个空分支 `=> {}`，等于把已重新变活跃的场次照删） | 2 个新测试，均已做双向突变 |
| BUG-59 | `fleet/controller.rs` 握手并发 `Semaphore`、首帧 64 KiB、心跳采样 `saturating_sub` + 条数上限 | 编译 + 现有 fleet 测试；未做真实 QUIC 并发压测 |

## 三、全量测试口径（本机实测）

`cargo test -p biliup-cli --locked --lib`（1452 用例）：

- 第 1 轮（含方案原处方的 try_write 版）：**1423 passed / 18 failed**。
- 第 2 轮（撤回 try_write、补 BEGIN IMMEDIATE）：**1438 passed / 4 failed**。
- 第 3 轮（新增锁测试写成两个「持读锁+派生等写锁任务」的用例）：**挂住** —— 两个用例互相占读锁、互相等写锁形成死锁，整轮卡在 1422/1452。已合并为**一个**只做 `try_write` 探测的确定性用例。
- 第 4 轮（最终树）：见文末「最终实测」。

基线既有失败：`external_emoji_font_is_streamed_from_the_preview_font_route`、`external_emoji_font_has_a_valid_sfnt_header`（Batch 3 基线 worktree 2 次跑均红，与本次无关）。
负载敏感 flaky：`fleet::e2e_tests::handback_actions::*`（30s `Elapsed`）、`editor::tests::project_listing_*`（90s 读取超时）。与 Batch 3 定性一致。

## 四、反向突变证据（缺陷版红 → 恢复绿）

| 缺陷 | 突变内容 | 结果 |
| --- | --- | --- |
| BUG-58 | `BEGIN IMMEDIATE` → deferred `BEGIN` | `delete_session_rechecks_*` FAILED：`Database(SqliteError { code: 5, "database is locked" })` |
| BUG-58 | 事务内复检 `Some(None)` → 空分支 `{}` | FAILED：`left: Deleted / right: NotEnded`（删掉了已重新变活跃的场次） |
| BUG-35 | `public()` 判定恒假 | `a_frame_url_resolving_to_private_or_metadata_addresses_is_rejected` FAILED |
| BUG-34 | `Policy::none()` → `limited(10)` | `a_redirect_is_not_followed_with_the_authorization_header` FAILED |
| BUG-34 | 元数据拦截 `if false && ...` | `a_metadata_endpoint_is_rejected_before_connecting` FAILED |
| BUG-34 | `guard_env_key_destinations` 恒 `Ok` | `an_environment_key_cannot_be_sent_to_a_new_base_url` FAILED |
| BUG-36 | 周期清理 `try_write` → `write().await` | 对**最终测试体重跑**：`periodic_cleanup_skips_while_the_lifecycle_read_lock_is_held` FAILED，10.18s `Elapsed`（改写前那一轮为 10.16s） |

每次突变后都用独立 `grep` 读回确认恢复（`Policy::none()`=1、`if false && target_is_metadata`=0、`try_write()`=1、`begin_with("BEGIN IMMEDIATE")`=2、`Some(None)` 分支含 rollback）。

**未做突变的项**：BUG-51/52/53/54/55/56/57/59 与 BUG-37。其中 BUG-52 的广播语义、BUG-55 的 UA/上限属于中等风险，建议下次会话抽验。

## 五、与方案的偏离（逐条理由）

1. BUG-36 只采纳「提前释放读锁」，不采纳「`sweep_pending` 内部 try_write」——实测 11 个 retention 用例变红。改为把跳过放在周期任务入口 `sweep_once_when_idle`。
2. BUG-58 方案要求「事务内复检合集归属与 ended_at」——合集归属检查原本就在事务外（`session_group_members` 那条），本轮只补 `ended_at` 的事务内复检 + `BEGIN IMMEDIATE`；合集归属未移进事务，属**未做**，非已修。
3. BUG-55 方案提到「限体积」——实现为流式计数上限（原实现先 `.bytes()` 再判长度只能限盘、限不住内存）。
4. BUG-37 方案给「并发上限 2–4」，取 2。

## 六、不做什么（明确边界）

- 不重写下载器（BUG-55 只做 proxy 透传与封面加固，不动下载主链）。
- 不为 BUG-37 造跨平台进程树测试夹具（本机无法实测两条分支）。
- 不把 BUG-36 的其余长读锁点全部重构——超出本批范围，已记残余风险。
- 不做真实网络环境的 SSRF 渗透测试（只做单元级与本地伪造服务）。

## 七、最终实测（最终树）

| 命令 | 结果 |
| --- | --- |
| `cargo check --workspace --locked --tests` | CARGO_EXIT=0，`^error` 计数 0，Finished dev profile in 26.85s |
| `cargo test -p biliup-cli --locked --lib` | **1438 passed / 2 failed / 11 ignored**，205.62s |
| `cargo test -p biliup --locked --lib` | **335 passed / 0 failed / 8 ignored**，4.19s |
| `node scripts/gates.mjs --full` | **通过 14/14，失败 0** |
| `cargo test --workspace --locked`（提交后补跑，覆盖各 crate 的 tests/ 集成目标） | biliup 335/0 + 集成 target 1/0 + biliup-cli **1436 passed / 4 failed / 11 ignored**，238.87s |

2 个失败 = `external_emoji_font_is_streamed_from_the_preview_font_route`（404≠200）与 `external_emoji_font_has_a_valid_sfnt_header`（test font bundle），均为基线 worktree 2 次跑均红的既有失败，与本批无关。

前两轮曾出现的 `fleet::handback_actions::*`（30s Elapsed）与 `editor::tests::project_listing_*`（90s 读取超时）本轮未复现，仍按负载敏感 flaky 记录，不宣称已修。

workspace 口径的 4 个失败 = 基线既有 `external_emoji_font_*` ×2 + 已定性的负载敏感 flaky `fleet::handback_actions::*`（30s Elapsed）与 `editor::tests::project_listing_*`（90s 读取超时），与 Batch 3 记录的同一组一致；本批新增的锁测试在全量并行下通过。

本轮自查发现并修正的自身错误（留痕）：

1. 方案给的「sweep_pending 改 try_write」实测让 11 个 retention 用例返回 0，已撤回并改为周期入口探测。
2. 我先后写的两个「持读锁 + 派生等写锁任务」的锁测试在并行下互相死锁，整轮挂住（1422/1452 后停滞），已合并为一个只做 try_write 探测的用例。
3. 该用例最初断言「释放读锁后必定立刻执行」，并行下会被别的用例持锁干扰，已改为 30 秒内有界重试。
4. BUG-58 的 BEGIN IMMEDIATE 首轮实际没落地（worker 只加了测试），我补做后才通过——「子代理结论是待验证假设」的实例。
## 八、停止规则

- 编译 0 error、本批新增/改动的测试全绿、6 项核心突变双向成立 → 本批可提交。
- 全量里剩下的失败若非「基线既有」或「已定性的负载敏感 flaky」，一律视为回归，不得提交。

**未 push**（延续历史偏好）。
