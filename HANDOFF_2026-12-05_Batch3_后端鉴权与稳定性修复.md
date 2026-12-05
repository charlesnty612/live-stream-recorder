> 本文为 Batch 3 施工留痕，供后续批次接续；证据与命令均可复现。声称与实测分离：凡标注「声称」「推测」「未实测」处均未在本会话做运行时/真实环境验证；「实测」处附具体命令与结果。特别注意：本批一次 stash pop 曾误判未生效，导致早期「对称验证」实为同一棵基线树，相关结论已作废并重做，详见四.3。

# Batch 3 施工交接：后端鉴权收口、转播/短视频/配置/上传通道稳定性

- 施工日期：2026-12-05
- 基准提交：`096bdf0`（Batch 0/1/2 之后）
- 修复方案：`live-stream-recorder-fix-plan-20261204.md` 的 Batch 3（BUG-24~33、BUG-47~50，共 14 项）
- 审查报告：`live-stream-recorder-bug-report-20261204.md`

## 一、开工门（做什么 / 不做什么 / DoD / 停止规则）

- **做什么**：修 BUG-24~33、BUG-47~50 共 14 项；配套 17 个新增/更新 Rust 测试；核心安全修复做反向突变验证；门禁验证后留痕提交。
- **不做什么**：不 push；不做真机桌面 E2E（无 biliup 二进制 + 无真实直播流）；不实现用户可配置 Hook 超时（见五.2）；不改变 BUG-30 本地 webhook 回环放行策略（见五.3）。
- **完成定义 DoD**：`cargo check -p biliup-cli --locked` 与 `cargo check --workspace --locked` 通过；Batch 3 相关测试全绿；`gates.mjs --full` 14/14；typecheck 与 build-miniapp 通过；`cargo test --workspace --locked` 跑完并记录失败集合；CHANGELOG/HANDOFF 有条目。
- **停止规则**：核心安全修复的反向突变无法判别、门禁静态项失败、或补丁无法稳定重入时停手报告。

## 二、错误前提检查（动手前核实）

1. **BUG-25 前提需兼容修正（实测源码 + 方案对照）**：方案称 `tasks.json` 为 `Vec<Task>`，但旧代码按 `HashMap<u64, Task>` 反序列化。实测确认线上可能同时存在两种格式，故实现为两者兼容（先试 Vec，失败回退 Map），而非单向转换。
2. **BUG-29 前提需实现修正（实测依赖源码）**：方案要求 `download.rs` 改 `try_send` + 积压告警，但实测 async-channel 2.5.0 的 `bounded()`/`unbounded()` 返回同一 `Sender<T>`，`force_send` 在无界队列永不淘汰消息；原全局通道 `bounded(16)+force_send` 会挤掉队头。故采用全局通道 `unbounded()`，**未实现方案所述的 download.rs try_send + 告警**（记为偏离，见五.6）。
3. **BUG-28 前提成立（实测源码）**：`app.rs::development_cors()` 与 `ws.rs::trusted_dev_origin` 在 release 构建下仍启用开发 CORS/WS 放行。改用 `cfg!(debug_assertions)` 编译期门禁，fail-closed。
4. **BUG-31 前提成立（实测源码）**：旧 `upload_lock.rs` 的 `release` 不校验锁所有权，且过期锁清理用 `remove_file` 存在 TOCTOU——双进程并发清理过期锁会互相删除活锁。改用随机 token + release 所有权校验 + 原子 rename 清理 + mtime 复核。
5. **BUG-49 前提需竞态修正（实测源码）**：方案要求每次 run_task 分配独立 CancellationToken/generation，但若旧 run_task 尚未取到 control，retry 已插入新 control，旧任务会误取新 control。改为 `RunControl { cancelled, superseded }` 显式传参，由 spawn 方创建。
6. 其余 BUG-24/26/27/30/32/33/47/48/50 前提均经源码核实，不再赘述。

## 三、修改清单（13 文件 + 17 个新增/更新测试）

| 文件 | 缺陷 | 改动 |
| :--- | :--- | :--- |
| `server/api/endpoints.rs` | BUG-24 | `delete_streamers_endpoint` 注入 `caller: Caller`，对无 `Field::StreamerHooks` 权限者 `strip_hooks`，防 operator 借删除响应窃取 ffmpeg 参数/hook 凭据。 |
| `server/api/permissions.rs` | BUG-27 | `POST /v1/files/reveal` 与 shortvideo parse/download/batch/enumerate/tasks cancel/retry 全部提升到 `RecordingControl`；同步更新 `access.rs` 权限矩阵断言（viewer 不再可 reveal）。 |
| `server/api/ws.rs`, `server/app.rs` | BUG-28 | `trusted_dev_origin` / `development_cors` 改 `cfg!(debug_assertions)` 编译期门禁，release 构建 fail-closed。 |
| `server/api/shortvideo.rs` | BUG-25/49/50 | `tasks.json` 兼容 Vec/Map + 解析失败 warn；`RunControl {cancelled, superseded}` 显式传参堵竞态；persist 锁序 `DISK_WRITE_LOCK`→`tasks`；enqueue images 分支推进 seq 避免与 audio seq=1 冲突。 |
| `server/api/relay.rs` | BUG-26/47/48 | `is_rtmp_target` 严校 rtmp/rtmps scheme、空白/控制字符、字面量公网 IP、IPv6 方括号；`-headers` 过滤 CRLF/NUL；`mask_target` 仅在 authority 内剥 user:pass@；`update` 纳入 streamer_id + 跨任务重复目标校验 + 清 sources + wakeup；persist 改唯一临时文件 + 0o600 + sync_all + 原子 rename，先落盘再提交内存。 |
| `server/common/webhook.rs` | BUG-30 | payload 用 `SAFE_TEMPLATE_FIELDS`/`SAFE_ROOM_FIELDS` 白名单剔除 user_cookie/credits/extra_fields/override；notify 加 `lookup_host` + 公网 IP 校验 + `resolve_to_addrs` DNS pinning（字面量回环放行以保留本地 webhook）。 |
| `server/core/download_manager.rs`, `server/core/monitor.rs` | BUG-29 | 全局上传通道 `bounded(16)` 改 `unbounded()`；`Monitor`/`DownloadManager` 加 `#[cfg(test)] uploader_capacity()` 供容量断言。 |
| `server/infrastructure/models/hook_step.rs` | BUG-33 | `.kill_on_drop(true)`；默认 1800s 代码级超时常量；`execute_command_result_with_timeout()` 超时后 abort I/O task 并 drop Child。 |
| `server/services/configuration.rs` | BUG-32 | `static APPLY_CONFIG_LOCK: Mutex<()>` 串行化 `apply_config`；3 处 RwLock unwrap 改 `unwrap_or_else(|e| e.into_inner())`。 |
| `upload_lock.rs` | BUG-31 | 随机 token + release 所有权校验；读失败/无 token 区分；原子 rename + mtime 复核清理过期锁，避免双进程 TOCTOU。 |

新增/更新测试 17 个（`--list` 实测总数 1426，基线 1409）：`persist_tasks_writes_atomically_without_temp_residue`、`rtmp_target_rejects_injection_and_private_ips`、`mask_target_strips_auth_credentials`、`mask_target_keeps_host_when_at_appears_in_key`、`run_control_superseded_stops_old_task`、`shortvideo_writes_and_reveal_require_recording_control`、`release_does_not_delete_a_recreated_lock`、`release_cleans_tokenless_lock`、`concurrent_stale_cleanup_only_one_wins`、`release_does_not_delete_unreadable_lock`、`deleting_a_streamer_strips_hooks_from_the_response_for_operator`、`tasks_json_array_format_is_loaded_on_startup`、`tasks_json_map_format_is_still_loaded`、`webhook_payload_strips_credential_fields`、`webhook_rejects_hostname_resolving_to_loopback`、`bug29_global_upload_channel_is_unbounded`、`hook_command_timeout_returns_error_quickly`。

## 四、验证证据

### 4.1 门禁（Batch 3 树实测，2026-12-05）
- `cargo check -p biliup-cli --locked`：**exit=0**（47.54s）。
- `cargo check --workspace --locked`：**exit=0**（1.55s）。
- `node scripts/gates.mjs --full`：**14/14 PASS**，exit=0。
- `npm --prefix web run typecheck`：exit=0；`node scripts/build-miniapp.mjs`：BUILD OK。
- **`cargo test --workspace --locked` 门禁偏离（实测）**：TEST_EXIT=101，biliup-cli lib **1411 passed / 4 failed / 11 ignored / 234.70s**。4 个失败见 4.3。方案第三节门禁要求此命令全绿，本批未达到（详见五.7）。

### 4.2 Batch 3 相关测试（Batch 3 树实测，共 110 个，全部通过）
按模块 filter 逐组跑（`cargo test -p biliup-cli --locked --lib <filter>`）：streamer_hook_tests 2/2、api::access::tests 6/6、api::relay::tests 42/42、api::shortvideo 8/8、common::webhook 8/8、core::download_manager::tests 2/2、hook_step 9/9、permissions::tests 12/12、services::configuration::tests 9/9、upload_lock:: 9/9（以上 107），加三个 flaky 可疑用例单跑 3/3（1.07s / 3.48s / 0.20s），合计 110 passed / 0 failed。

### 4.3 全量失败与基线对照（实测）
- **实测事实**：Batch 3 树 `cargo test --workspace --locked` 4 个失败：
  - `server::api::renders::tests::external_emoji_font_is_streamed_from_the_preview_font_route`
  - `server::common::processing::danmaku::tests::external_emoji_font_has_a_valid_sfnt_header`
  - `server::fleet::e2e_tests::handback_actions::an_upload_in_flight_finishes_once_when_its_row_is_released`
  - `server::workbench::editor::tests::project_listing_filters_before_cursor_and_delete_preserves_outputs`
- **实测事实**：前两个 external_emoji 失败在此前基线全量日志（stash 未 pop 时）中亦出现，属既有失败；三个可疑用例（上述 fleet/editor 两个 + `filter_deletion_waits_for_the_recorder_to_rename_the_part_file`）在基线与 Batch 3 两棵树上**单跑均通过**，耗时接近（基线 1.11/2.81/0.19s，Batch 3 1.07/3.48/0.20s）。
- **基线全量对照（实测，2026-12-05）**：在基线 worktree（HEAD=`096bdf0`）跑 `cargo test --workspace --locked` 两次，199.66s 与 208.69s，均 `1396 passed / 2 failed / 11 ignored`，两次失败都只有 external_emoji ×2；fleet handback 与 editor project 两次全量下**均通过**。Batch 3 树同命令第一次 234.70s `1411 passed / 4 failed`（多出 fleet handback + editor project），第二次同样 4 个 FAILED 稳定复现（因异常缓慢 >500s 被 cancel，未取最终汇总）。
- **失败性质（实测）**：external_emoji ×2 是字体资源 404/校验失败（基线既有）；fleet 为 `Elapsed(())`（30s 超时），editor 为「录像信息读取超时」（90s 超时），两者都是超时而非逻辑断言错误。
- **定性（同口径 workspace 实测对照）**：基线 `cargo test --workspace --locked` 2 次均通过（1396 passed / 2 failed，仅 external_emoji）；Batch 3 同命令**完整样本 2 次**——1 次 1411 passed / 4 failed（fleet + editor 超时）、1 次 1413 passed / 2 failed（通过），另有 1 次因超时被 cancel（出现 4 FAILED 但无最终汇总）。**同一棵树、同一命令结果不一致，Batch 3 的 fleet/editor 超时是负载敏感 flaky，不是确定性回归**。（`-p biliup-cli --lib` 口径 1 次 1413/2 通过，仅作旁证，不与 workspace 混算。）此前「二分回退 4 文件后恢复」的表象已核实为误判——`git checkout` 因前置重定向失败未执行，4 文件从未回退，该次通过实为 flaky。基线 2 次均通过但样本少，不能完全排除 Batch 3 的 17 个新增测试提高了 flaky 触发概率。
- **门禁口径（实测）**：基线本身也红（external_emoji ×2），方案第三节「保持全绿」在本机从未可达；不以「全绿」为验收前提，如实记录相对基线的增量失败。

### 4.4 反向突变验证（compaction 前会话记录，本会话未重做）
以下突变在 compaction 前完成并记录，本会话 stash pop 后仅复跑测试确认恢复后变绿，**未重新执行反向突变**：BUG-24（strip_hooks 去掉→operator 见凭据测试红）、BUG-27（权限提升回退→reveal 权限测试红）、BUG-29（生产通道改回 bounded(16)→`Some(16)` vs `None` 红）、BUG-31（Stale/Unknown 分支改回 remove_file→并发测试 wins=2 红）、BUG-33（移除 timeout→测试等 9.44s 红）。BUG-25/26/30/47/48/49/50 仅有单测/源码级审查，未做反向突变。

### 4.5 一次误判的更正（过程留痕）
本会话第一次 `git stash pop` 后误读输出，以改动已恢复，据此做的「三个可疑用例对称验证」与一次 `cargo check` 实际跑在同一棵基线树上。后发现 `git diff --stat` 为空、`git stash list` 仍有 stash，确认为误判。重新执行 `git stash pop`（POP_EXIT=0、13 个 M 文件、stash 清空）后，**4.1/4.2/4.3 全部在真正的 Batch 3 树上重做**。早期误判得出的「与 Batch 3 无关」结论已作废。

## 五、已知限制 / 残留风险（不得声称已修复）

1. **BUG-28 未做 release 构建实测**：`cfg!(debug_assertions)` 编译期门禁仅源码级审查 + debug 构建验证，未做 release 构建实测、无法反向突变。声称「release fail-closed」依据 Rust cfg 语义，未实测。
2. **BUG-33 超时非用户可配置**：默认 1800s 是代码级常量，方案「可配置超时」未完全实现。理由：调用方是用户自定义 hook，300s 可能误杀合法转码/上传钩子。
3. **BUG-30 字面量回环放行**：为保留本地 webhook，字面量 127.0.0.1/localhost 放行；域名解析到私网/链路本地则拒绝并 pin 到公网地址。与方案「公网 IP 校验 + DNS Pinning」严格口径存在例外，未实测真实 DNS 重绑定攻击。
4. **BUG-31 Windows 回滚路径残留风险**：`fs::rename(&quarantine, &self.lock_path)` 在目标已存在时可能失败，导致被误隔离的活锁滞留在 `.stale-*.tmp`。极低概率，未实测。
5. **BUG-47/50 仅源码级 + 现有测试**：没有专门反向突变测试；BUG-49 有 `run_control_superseded` 单测，但无强制真实下载并发的集成测试。
6. **BUG-29 偏离方案**：未实现 download.rs `try_send` + 积压告警，仅将全局通道改 unbounded（理由见二.2）。队列无界意味着极端情况下内存增长无上限，未做积压压测。
7. **workspace 全量测试负载敏感、结果不稳定（见 4.3）**：Batch 3 同口径 workspace 完整样本 2 次——1 次 4 failed、1 次 2 failed；基线 2 次均 2 failed。fleet handback + editor project 是超时型 flaky（30s/90s），同一棵树同一命令结果不一致，判定为负载敏感 flaky 而非确定性回归；但基线样本仅 2 次，不能完全排除 Batch 3 新增测试提高 flaky 概率。基线本身也红（external_emoji ×2），方案第三节「保持全绿」在本机从未可达（门禁口径如实标注）。
8. **Batch 1/2 残留风险延续**：SSRF redirect 每跳复核/DNS pinning 未全实现、BUG-18 未实施、Dockerfile 非 root 未镜像构建实测等，见前批 HANDOFF。

## 六、下一步

- Batch 4（Workbench/AutoClip/Editor/Fleet 高危安全与全局锁饥饿重构 + 核心 Crates，BUG-34~37/51~59）接续。
- **风险 7 处理**：fleet/editor 超时判定为负载敏感 flaky（同一 Batch 3 树、同口径 workspace 完整样本 1 失败 1 通过），非确定性回归；按个人自用工具尺度可接受。如后续要求「全绿」，正确做法是在低负载环境重跑，或提高这两个测试的超时阈值（属测试脆弱性整改，非 Batch 3 生产代码问题）。此前一次「回退 4 文件后恢复」的二分结论已撤回（回退命令未执行）。
- 本批未 push，待用户决定合入方式。反向突变（4.4）建议在下一次会话抽 20% 抽查重做，避免「声称已验证」与「实测」混淆。
