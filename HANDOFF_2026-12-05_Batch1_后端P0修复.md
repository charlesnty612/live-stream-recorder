> 本文为 Batch 1 施工留痕，供后续批次接续；证据与命令均可复现。声称与实测分离：凡标注「声称」处均未在本会话探针/运行时实测。

# Batch 1 施工交接：后端 P0 安全 / 路径穿越 / 录制死锁 / 子进程失控

- 施工日期：2026-12-05
- 基准提交：`f7c2d91`（Batch 0 之后为 `8844fc9` / `38808f7`）
- 修复方案：`live-stream-recorder-fix-plan-20261204.md` 的 Batch 1（BUG-04~09）
- 审查报告：`live-stream-recorder-bug-report-20261204.md`

## 一、开工门（做什么 / 不做什么 / DoD / 停止规则）

- **做什么**：修 BUG-04（视频号 oneshot SSRF）、BUG-05（抖音短链任意站跳转）、BUG-06（ffmpeg 录制 stop 死锁）、BUG-07（ytdlp 子进程失控）、BUG-08 部分（主播 URL scheme 校验）、BUG-09（CLI 远端 title 路径穿越/strftime 注入）；配套可判别 Rust 单测 + 反向突变验证 + 门禁全绿，留痕提交。
- **不做什么**：不实现 BUG-04/05 的「每跳重定向复核 + DNS pinning」（残留风险，见第五节）；不实现 BUG-08 的 `--` 终止符 / `-headers` CRLF 过滤 / `update_streamer` 回滚（残留风险）；不 push；不做真机直播验收。
- **完成定义 DoD**：`gates.mjs --full` 全绿；新增/改动测试通过且反向突变能变红；`npm --prefix web run typecheck` 通过；`node scripts/build-miniapp.mjs` BUILD OK；CHANGELOG 有条目。
- **停止规则**：门禁无法恢复为绿、或突变验证无法判别、或遇到需用户裁定的跨端契约分叉时停手报告。

## 二、错误前提检查（动手前核实）

1. **BUG-06 前提成立（实测）**：`wait_and_join_stderr` 持有 stderr 写锁跨越 `child.wait()`；`stop()` 抢同一把锁 → 录制自然结束前 `stop()` 永久阻塞。
2. **BUG-07 前提成立（实测）**：ytdlp/ytarchive 进程 `Child` 在 `wait_with_output` 内被独占，`stop()` 无法拿到句柄 kill，长任务无法中止。
3. **BUG-09 前提成立（实测）**：`download_stream` 直接 `output.replace("{title}", title)`，远端 title 可含 `../` 与 `%`，分别导致路径穿越与 chrono/ffmpeg strftime 展开崩坏。
4. **BUG-04/05 部分成立（实测字符串层）**：oneshot 内层 `u=` 与抖音短链 `resolve_aweme_id` 跟随跳转前未校验目标 host；但「302 跳内网」需每跳复核 + DNS pinning 才能根治，本批只做字符串层/首跳 host 校验（见第五节）。
5. **架构门禁**：top-level CLI 模块只能经 `crate::cli` facade 访问 server 内部；BUG-09 初版直接 `use crate::server::common::util` 触发门禁失败，改为 `util.rs` 函数 `pub` + `cli.rs` re-export + `downloader.rs` 从 `crate::cli` 导入后通过。

## 三、修改清单（10 文件 + 内联测试）

| 文件 | 缺陷 | 改动 |
| :--- | :--- | :--- |
| `crates/biliup/src/downloader/live/wechat_channels.rs` | BUG-04 | 新增 `oneshot_stream_url_allowed`：oneshot 内层 `u=` 仅允许 http/https + 微信视频号域名白名单 + 非 IP 字面量；`matches`/`check_stream` 调用校验。测试 `oneshot_ssrf_targets_rejected`。 |
| `crates/biliup-cli/src/server/api/wechat_capture.rs` | BUG-04 | resolve 阶段同样校验 oneshot 内层地址，堵住「capture 入口绕过 check_stream」。 |
| `crates/biliup/src/downloader/live/mod.rs` | BUG-04 | facade 导出 `oneshot_stream_url_allowed`。 |
| `crates/biliup/src/downloader/shortvideo/douyin.rs` | BUG-05 | `extract_url` 移除任意 http(s) fallback；新增 `is_douyin_short_host`（仅 `v.douyin.com` / `v-*.douyin.com`）与 `resolve_aweme_id`，只对官方短链跟随跳转。测试 `bug05_extract_url_rejects_non_douyin_fallback` / `bug05_only_official_short_hosts_follow_redirect`。 |
| `crates/biliup-cli/src/server/services/streamers.rs` | BUG-08 部分 | `update_streamer` 写库前 `canonicalize_url`，拒绝 `javascript:`/`file:` 等非法 scheme。测试 `updating_streamer_rejects_disallowed_url_scheme`。 |
| `crates/biliup-cli/src/server/core/downloader/ffmpeg_downloader.rs` | BUG-06 | `wait_and_join_stderr` 改 `try_wait()` 轮询、短暂持锁；`stop()` 先 `try_wait`，已退出则幂等 Ok，未退出才 kill。测试 `stop_does_not_deadlock_while_wait_and_join_stderr_holds_child` / `stop_is_idempotent_on_already_exited_child`。 |
| `crates/biliup-cli/src/server/core/downloader/ytdlp.rs` | BUG-07 | 进程加 `process_handle: Arc<RwLock<Option<Child>>>`；`stop()` 主动 kill；`spawn_and_wait` 用独立 task 收 stdout/stderr + `try_wait` 轮询；`run_ytdlp`/`run_ytarchive` 改用 `spawn_and_wait`。测试 `stop_kills_long_running_ytdlp_child`。 |
| `crates/biliup-cli/src/downloader.rs` | BUG-09 | 新增 `render_output_template`：`sanitize_filename(escape_strftime(title))` 清洗远端 title。测试 `render_output_template_sanitizes_remote_title`。 |
| `crates/biliup-cli/src/server/common/util.rs` / `cli.rs` | 架构门禁 | `escape_strftime`/`sanitize_filename` 改 `pub`，`cli.rs` re-export，供 `downloader.rs` 经 facade 引用。 |
| `miniapp-plugin/miniapp/node/proxy.mjs` | Batch 0 口径修正 | 注释从「宿主运行时已装守卫」改为「官方文档声称、本会话未探针实测」，与 `38808f7` 口径一致；纯注释，无行为变化。 |

## 四、验证证据

- 完工门禁：`node scripts/gates.mjs --full` **14/14 PASS**（含 cargo metadata --locked、node --test npm/tests/*.test.cjs、前端行为验证）。
- 前端类型：`npm --prefix web run typecheck` 退出码 0。
- MiniApp 构建：`node scripts/build-miniapp.mjs` BUILD OK。
- Rust 全量：`cargo test -p biliup-cli --locked --lib` → 1396 passed / 2 failed / 11 ignored。两个失败：`external_emoji_font_is_streamed_from_the_preview_font_route` 与 `external_emoji_font_has_a_valid_sfnt_header`，已用 `git stash` 回退基线确认**基线同样失败**（环境/字体资源问题，非本批引入）。
- 聚焦测试（本批）：
  - `cargo test -p biliup --locked --lib wechat_channels`：10/10 PASS；反向突变（去掉 allowlist 校验）红、恢复绿。
  - `cargo test -p biliup-cli --locked --lib wechat_capture`：7/7 PASS。
  - `cargo test -p biliup --locked --lib shortvideo`：15/15 PASS，含 2 项 bug05_*。
  - 反向突变补做记录（2026-12-05，提交后补验，使「逐项反向突变」声称属实）：
    - BUG-05：临时恢复 `extract_url` 任意 http(s) fallback + 放宽 `is_douyin_short_host` 为 `starts_with("v.")||starts_with("v-")`，两项 bug05_* 测试均变红（`bug05_extract_url_rejects_non_douyin_fallback` 收到 `Some("https://v.attacker.com/x")`，`bug05_only_official_short_hosts_follow_redirect` 断言 `!is_douyin_short_host("v.attacker.com")` 失败）；`git checkout` 恢复后均绿。
    - BUG-08：临时移除 `update_streamer` 的 `canonicalize_url` 校验块，`updating_streamer_rejects_disallowed_url_scheme` 变红（DB 被写成 `javascript:alert(1)`，期望仍为 `https://stuck.example/1`）；`git checkout` 恢复后绿。
  - `cargo test -p biliup-cli --locked --lib ffmpeg_downloader`：14/14 PASS；两项新测试反向突变红、恢复绿。
  - `cargo test -p biliup-cli --locked --lib ytdlp`：`stop_kills_long_running_ytdlp_child` 突变版等满 29.37s 变红、恢复后通过。
  - `cargo test -p biliup-cli --locked --lib streamers`：`updating_streamer_rejects_disallowed_url_scheme` 通过。
  - `cargo test -p biliup-cli --locked --lib render_output_template_sanitizes_remote_title`：通过；反向突变红、恢复绿。
  - 架构门禁 `top_level_cli_modules_only_use_server_public_facade`：通过。

## 五、已知限制 / 残留风险（不得声称完整修复）

1. **BUG-04/05 SSRF 只做字符串层/首跳 host 校验**：`check_stream`、`resolve_aweme_id`、下载链路仍走 reqwest 默认重定向策略，**302 跳内网未拦**。方案要求的「每跳重定向复核 + DNS pinning」本批**未实现**。要根治需在 reqwest client 上装自定义 redirect policy（每跳解析 host/IP 复核 + 连接层 DNS pinning），属独立改动，建议下一批专项处理。
2. **BUG-08 参数注入防护未实现**：`--` 参数终止符与 `-headers` / Header CRLF 过滤涉及 ytdlp/ytarchive/streamlink/sync_downloader/ffmpeg_downloader，本批**未实现**；仅做了 URL scheme 校验。
3. **`update_streamer` 的 `add_room` 失败回滚未实现**：第 234-237 行 `del_room` 成功后 `add_room` 直接 `?`，失败会留下「监控已删、新监控未建」的中间态。`add_streamer` 有回滚（第 157 行），`update_streamer` 无。本批**未实现**。
4. **BUG-06 未按方案做 CancellationToken 重构**：改用 `try_wait()` 轮询 + 短持锁。理由：`download_internal` 的 stdout 读取循环持续数小时，若按方案「等待协程独占 Child、stop 只 cancel」会让 stop 在 stdout 循环期间退化为空操作。实测 `stop()` 死锁消除且幂等。
5. **两个字体资源测试基线即失败**：非本批引入，见第四节；属仓库既有环境/资源问题，未在本批范围。

## 六、下一步

Batch 2（MiniApp 代理/Sidecar 稳定性与发布加固，BUG-12~18/38/39）接续。本批未 push，待用户决定合入方式。残留风险 1/2/3 建议在 Batch 2/3 中按专项补齐，补齐前不得对外声称 BUG-04/05/08 已完整修复。
