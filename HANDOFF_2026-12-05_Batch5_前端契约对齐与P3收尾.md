# Batch 5 前端契约对齐与 P3 收尾（BUG-19~23 / BUG-40~46 / BUG-60~63）

日期：2026-12-05
对应方案：`live-stream-recorder-fix-plan-20261204.md` 第四节 Batch 5（16 项）
对应缺陷清单：`live-stream-recorder-bug-report-20261204.md`
开工门：`HANDOFF_2026-12-05_Batch5_开工门.md`

## 一、结论先写

按项区分的口径：**15 项落地**；**BUG-61 前提不成立**，未做投机修复（依据见开工门与下文）。

本批在实施后自查出 4 处「方案要求但首轮没做到位」的漏项与 1 处注释失实，均已补齐：

| 漏项 | 性质 | 处理 |
| --- | --- | --- |
| BUG-20 的 `loadDiagnostics()` 未改调 `/_miniapp/diagnostics` | 只改了 `binaryPath` 与 `connection-config`，诊断面板仍读 `runtime-status.lastError` | 已改为并行拉 `/_miniapp/diagnostics`（脱敏日志环）+ `runtime-status` 兜底，并对非 MiniApp 环境早退不发必 404 请求 |
| BUG-19 票据路径编码形态不一致 | **真实功能缺陷**：票据按解码形态签发、请求按编码形态比对，中文名/带空格的录像 100% 401 | 已修，并有 RED→GREEN 突变证据（见第三节） |
| BUG-41 的 `load()` 缺序号守卫 | 只做了 `openDetail` 的 `detailSeq`，列表加载竞态未处理 | 已补 `loadSeq` |
| BUG-42 的 `ShortVideoView` 无刷新补发 | 在途守卫直接 `return`，取消/重试后的刷新被吞 | 已补 `tasksPending` + `loadTasks(force)` |
| `useAuth.ts` 一处注释失实 | 注释声称「不会串成循环依赖」，实际 `client → useAuth → api/auth → client` 的环仍在 | 改成如实说明「环仍在，靠函数声明 + 运行时调用避免 TDZ」 |

## 二、逐项改法

### 前后端契约对齐（BUG-19 / 20 / 21 / 44）

**BUG-19 录像下载 401：原生 `<a>` 带不了 `X-Desktop-Token`**
- 后端 `app.rs` 新增 `is_desktop_recording_file_path`：只认 `/static/` 之后**恰好一段**、非空、不是 `.`/`..`、
  不含 `/` `\` `\0`、不以点号开头，且扩展名必须在 `router::ALLOWED_MEDIA_EXTENSIONS`
  （mp4/flv/3gp/webm/mkv/ts）内，并接入 `desktop_ticket_route_allowed`。
  口径偏离：方案字面写「放行 `/static/`」，实测那样会让 `/static/../data.sqlite3` 也换到票，故按单段 + 扩展名白名单收窄。
- 前端 `sessions.ts` 新增 `recordingFileUrlWithTicket`：`POST /v1/desktop-ticket?method=GET&path=...` 换一次性票据，
  拼进查询串返回；`RecordingsView.vue` 新增 `onDownload`，`hasDesktopToken()` 为真时 `preventDefault()` 再换票，
  用 `<a download>` 的 `click()` 触发下载（不用 `window.open`：`await` 之后用户激活已过期，会被内嵌 WebView 的弹窗拦截静默吞掉）。

**BUG-19 追加修复（自查发现，见第三节）**：票据比对改为按解码形态。

**BUG-20 引擎连接配置字段错位**
- `SettingsView.vue` 字段 `cliPath` → `binaryPath`；`loadRuntimeStatus` 改为并行拉 `/_miniapp/runtime-status`
  与 `/_miniapp/connection-config`（新增 `ConnectionConfig` 接口），路径从后者回填。
  核实过 Node 侧 `config.mjs` 的 `DEFAULT_CONFIG` 确实是 `binaryPath` / `ffmpegPath`，回填不会一直是空。
- **口径决策（用户裁定，非本批遗漏）**：`binaryPath` 保持**禁止 HTTP 覆盖**——这是 Batch 0 `8844fc9`
  按 RCE 面做的既有取舍（`config.mjs:110` 的 `delete safe.binaryPath`），当时 HANDOFF 已写「如后续有此需求，
  改为受控白名单路径再放开」。因此页面上的引擎路径字段改为**只读**并显式说明「要换二进制请改数据目录下的
  `miniapp-config.json` 的 `binaryPath`」，`saveConnectionConfig` 不再提交该字段、提示语也不再暗示路径被写入。
  若照原样保留可编辑输入框，用户点「保存」会被静默丢弃却仍看到「已保存」——那是把缺陷换个面孔，不是修好。
- `loadDiagnostics()` 改调 `/_miniapp/diagnostics`：该端点实测存在（`miniapp-plugin/miniapp/node/proxy.mjs:230`，
  返回 `{ lines: eventHub.snapshot() }`，条目为 `{ts, level, message, fields}`），新增 `DiagnosticLine` 与
  `formatDiagnosticLine` 按行拼装，`runtime-status.lastError` 作为无日志时的兜底。

**BUG-21 通知读错字段 + 轮询参数非法**
- `AppShell.vue` 改读 `payload.kind` / `payload.text`。前提核实：后端 `activity_events.rs` 的 `kind` 字面量确实是
  `start`/`end`/`file`/`render`，与白名单一致；`type` 恒为 `activity`。
- `events.mjs` 移除 `?after=`。前提核实：后端 `ListQuery` 是 `deny_unknown_fields`，只认 `limit`，带 `after` 直接 400，
  增量去重交给有界 `seenIds`。

**BUG-44 自动枚举超过 20 条必 400**
- `ShortVideoView.vue` 默认只勾前 20 条（`selected: index < selectable`），超额时提示「只默认勾选前 20 条，其余分批提交」。

### 登录、鉴权缓存与错误透传（BUG-22 / 23 / 45）

**BUG-22 回车双提交 + 401 吞掉后端原文**
- `LoginView.vue` 去掉两处 `<n-input>` 的 `@keyup.enter`（现文件里 `keyup.enter` 命中 1 处，位于注释说明，非绑定），
  `submit` 加 `if (loading.value) return` 早退兜底。
- `client.ts` 401 分支优先解析响应体 `message` / `error`，取不到才退回「登录已失效」。

**BUG-23 401 跳登录前不清身份缓存**
- `useAuth.ts` 在**模块顶层**导出 `resetAuth()`（`me = null`、`loaded = false`）；`client.ts` 401 分支调用；
  登录成功后 `await loadMe(true)` 强制刷新。注释已按实际依赖环改写（见第一节）。

**BUG-45 `adminExists` / `getRelayLog` 把宿主守卫 401 当未注册**
- `api/auth.ts::adminExists` 补 `isHostGuardUnauthorized` 分流，且仅在 `!== 200 && !== 401` 时抛错，
  保留 401=已存在走登录、404=未注册的既有语义。
- `api/relay.ts::getRelayLog` 补同一分流并补导入。
### 定时器泄漏、竞态与防重入（BUG-40 / 41 / 42 / 43 / 46）

**BUG-40 `await` 之后注册定时器，组件已卸载**
- `WechatCapturePanel.vue` 补 `unmounted` 标志：`refreshStatus` 在 `await` 后早退、`startPolling` 早退、
  `onBeforeUnmount` 置位。
- `StreamersView` / `RelayView` / `ShortVideoView` 在 `await` 之后加 `if (unmounted) return` 再注册 `setInterval`。

**BUG-41 翻页双请求 + 响应乱序覆盖**
- `RecordingsView.vue` 的 `watch(keyword)` 与 `watch(streamerId)` 改为 `if (page.value !== 1) page.value = 1 else load()`：
  改页码由 `watch(page)` 触发 `load()`，原来「改页码 + 显式 load()」是一次操作两个请求。
- 新增 `loadSeq`（列表）与 `detailSeq`（详情）递增序号：`await` 之后 `if (seq !== loadSeq) return`，
  `finally` 里只在序号仍是最新时才复位 `loading`/`detailLoading`。

**BUG-42 写后刷新被在途加载吞掉**
- `StreamersView` / `RelayView` 新增 `pendingRefresh`：`loadInFlight` 时置位，`finally` 补发 `void load(true)`。
- `ShortVideoView` 改用同一目标的另一种写法：`loadTasks(force)`，在途且 `force` 时置 `tasksPending`，
  本轮结束后 `void loadTasks(true)` 补发；纯轮询重复触发不排队（避免无意义叠加请求）。
  写路径（新建下载、批量下载、取消、重试）与手动刷新按钮传 `true`。

**BUG-43 写按钮连点重复提交**
- `RelayView` 用 `toggling: Set<number>` 按任务 id 记录在途。
- `ShortVideoView` 用 `canceling` / `retrying: Set<number>`，`savingCookie` 布尔（保存与清除都复用）。
- `SettingsView` 的「重新读取」按钮 `:disabled="loading || saving"`。

**BUG-46 `sessionStorage` 顶层裸调导致白屏**
- `ShortVideoView.vue` 读写改装 `readAuthorized()` / `writeAuthorized()`，内部 `try/catch` 降级到内存态；
  存储不可用时不抛 `SecurityError`，仅「关标签页即失效」。

### P3 收尾（BUG-60 / 61 / 62 / 63）

**BUG-60 角色字面量错**
- `AppShell.vue` 判 `'helper'` → `'operator'`（后端角色字面量是 `operator`，协作者标签永远显示不出来）。

**BUG-61 `rolling()` 在单线程 runtime 下 panic —— 前提不成立，未改**
- 全仓核实：`new_current_thread` 只出现在 `crates/biliup/src/downloader/live/twitch.rs` 的测试与
  `crates/stream-gears/src/lib.rs:491`（Python 上传绑定，不调 `rolling`）；`block_in_place` 位于
  `crates/biliup-cli/src/server/core/downloader.rs:379`，生产路径没有「单线程 runtime 调用 `rolling()`」的链路。
- 不按方案改 `spawn_blocking`：那会在真的单线程 runtime 下让 actor 无人轮询，把 panic 换成挂死。
  若将来出现单线程 runtime 承载该 actor 的证据，按新前提重评。

**BUG-62 锁中毒后 `.unwrap()` 连锁 panic**
- `services/douyu_keeper.rs`（30 处）与 `crates/biliup-cli/src/uploader.rs`（5 处）的锁改
  `.unwrap_or_else(|e| e.into_inner())`；复核 `grep -c 'lock().unwrap()'` 两文件均为 **0**。

**BUG-63 `remuxing` 条目清理与失败路径不一致**
- `workbench/clips/export.rs` 的 `remuxing` 改 `Arc<std::sync::Mutex<HashMap<i64, RemuxGate>>>`，
  新增 `RemuxGate { gate, holders }` 与 RAII `RemuxLease`（`Drop` 减计数、归零移除），`remux_lease(&self, clip)` 借出闸门。
- 口径偏离：未采用方案暗示的「错误路径提前删条目」——那会让同一 clip 的两个请求各自建闸门、并发写同一个 `.mp4.part`，
  破坏串行化。引用计数保证「最后一个持有者离开才清理」，成功与失败路径统一。
## 三、自查补漏：BUG-19 票据路径编码形态不一致（真实功能缺陷）

### 缺陷

`issue_desktop_ticket` 用 `axum::extract::Query::<TicketRequestQuery>` 取 `path`，serde_urlencoded 会做百分号解码，
因此票据里存的是**解码形态**（`/static/团战 _ 翻盘.mp4`）；而 `require_desktop_token` 消费票据时传入的是
`request.uri().path()` 即**原始编码形态**（`/static/%E5%9B%A2%E6%88%98%20_%20%E7%BF%BB%E7%9B%98.mp4`）。
`consume` 用 `grant.path == path` 严格相等，两者永远不相等。

影响面不是边角：默认录制文件名模板是 `{streamer}_%Q`（`services/configuration.rs`），中文主播名与空格经
前端 `encodeURIComponent` 必然被编码，所以 BUG-19 要修的下载按钮对**绝大多数真实录像**仍然是 401，
相当于本批该项只修好了 ASCII 无空格的文件名。

### 验证（先红后绿，不靠推理）

新增 `server::app::tests::desktop_ticket_matches_percent_encoded_recording_names`：按解码形态签发
`/static/团战 _ 翻盘.mp4` 的票，再以编码形态 `GET /static/%E5%9B%A2%E6%88%98%20_%20%E7%BF%BB%E7%9B%98.mp4?desktop_ticket=...` 请求，
断言放行；同时断言编码与被编码的穿越路径都换不到票。

| 阶段 | 命令 | 结果 |
| --- | --- | --- |
| RED（未修） | `cargo test -p biliup-cli --lib desktop_ticket_matches_percent_encoded_recording_names` | **FAILED**，`left: 401` / `right: 200` |
| GREEN（已修） | 同上 | **ok. 1 passed; 0 failed** |

### 改法

- `require_desktop_token` 里新增 `ticket_path`：`percent_encoding::percent_decode_str(&path).decode_utf8_lossy()`，
  **只**用于票据比对；`is_public_desktop_asset(&path)` 继续看原始编码路径，既有豁免范围不变（该函数只覆盖
  `/v1/streamers/{id}/{cover,avatar}`，实测不含 `/static/`，所以票据不匹配时确实落到 401，RED 证据有效）。
- 签发端的 `is_desktop_recording_file_path` 未放宽：解码只用于「是否等于某张已签发的票」，
  能不能换到票仍由单段 + 扩展名白名单决定。解码不会凭空造出授权。
- `crates/biliup-cli/Cargo.toml` 增加 `percent-encoding = "2"`。选它而不是已有的 `urlencoding`：后者是 query 语义，
  会把路径里的字面 `+` 当空格。该 crate 已在 `Cargo.lock` 中（由 `url` 引入，版本 2.3.2），本次仅新增一条依赖边，
  锁文件 `+1` 行、包集合不变。

## 四、验证记录

本机 win32，全部亲自跑；不采信子代理自述。

| 命令 | 结果 |
| --- | --- |
| `npm --prefix web run typecheck` | 通过（无输出，TCEXIT=0），在本批最后一次改动后复跑 |
| `node web/tests/frontend-behavior.test.cjs` | 全 PASS，`OPEN_LINK_CASES=10 FAIL=0`、`POLL_GUARD_CASES=6 FAIL=0` |
| `node --test npm/tests/*.test.cjs` | 32 tests / 30 pass / 0 fail / 2 skipped |
| `cargo test -p biliup-cli --locked --lib` | **1438 passed / 4 failed / 11 ignored**，248.41s；4 个失败逐条定性见下方「实测数字」 |
| `cargo test --workspace --locked` | biliup **335 passed / 0 failed / 8 ignored** + 集成 target **1 passed / 0 failed** + biliup-cli **1440 passed / 2 failed / 11 ignored**；2 个失败均为基线既有 `external_emoji_font_*`，**本轮无负载 flaky 复现** |
| `node scripts/gates.mjs --full` | **通过 14/14，失败 0**（含 `cargo metadata --locked`，证明锁文件一致） |

### 实测数字与失败定性（补记）

实测数字（本机 win32，全部亲自跑）：

| 命令 | 结果 |
| --- | --- |
| `cargo test -p biliup-cli --locked --lib` | **1438 passed / 4 failed / 11 ignored**，248.41s（`--locked` 通过，说明新增 `percent-encoding` 已同步进 Cargo.lock） |
| `cargo test -p biliup-cli --locked --lib handback_actions::` | **2 passed / 0 failed**（隔离重跑） |
| `cargo test -p biliup-cli --locked --lib project_listing` | **1 passed / 0 failed**（隔离重跑） |

4 个失败逐项定性（不靠「跟上次同一组」推断，逐条对照 + 隔离重跑）：

| 失败用例 | 定性 | 依据 |
| --- | --- | --- |
| `renders::tests::external_emoji_font_is_streamed_from_the_preview_font_route` | 基线既有 | 404≠200，Batch 3 基线 worktree 两次跑均红 |
| `danmaku::tests::external_emoji_font_has_a_valid_sfnt_header` | 基线既有 | 「test font bundle」断言，同上 |
| `fleet::e2e_tests::handback_actions::an_upload_in_flight_finishes_once_when_its_row_is_released` | 负载敏感 flaky | 全量时 30s `Elapsed`；**隔离重跑 ok** |
| `workbench::editor::tests::project_listing_filters_before_cursor_and_delete_preserves_outputs` | 负载敏感 flaky | 全量时读超时；**隔离重跑 ok** |

用例总数核对：1438 + 4 + 11 = **1453**；Batch 4 终树同口径为 1451，多出的 2 条正是本批在 `app.rs` 新增的
`recording_downloads_can_use_a_desktop_ticket_but_not_to_traverse` 与
`desktop_ticket_matches_percent_encoded_recording_names`。数字对得上，没有凭空增减。

## 五、声称与实测分离：哪些项只是源码级审查

本批只有 BUG-19 的票据编码缺陷做了「红→绿」突变证据。以下项**没有**可失败的验证，属于源码级审查或行为测试覆盖，
不宣称做过突变：

| 项 | 现有验证 | 缺什么 |
| --- | --- | --- |
| BUG-19 后端路径白名单 | `app.rs` 单测 `recording_downloads_can_use_a_desktop_ticket_but_not_to_traverse` 断言编码与被编码的穿越路径都换不到票 | 未做反向突变（把 `is_desktop_recording_file_path` 改成 `starts_with` 再跑，预期该用例变红） |
| BUG-20 回填 + 诊断面板 | 源码核对 `config.mjs` 的 `DEFAULT_CONFIG` 键名、`proxy.mjs:230` 的 diagnostics 返回结构；`vue-tsc` 类型检查 | 没有跑真实 MiniApp 验证回填值与诊断日志真的显示出来（无真机环境） |
| BUG-20 路径只读 | 源码改动 + 类型检查 | 未在页面上实际点过一次「保存」确认提示语与只读生效 |
| BUG-21 通知字段 / `?after=` | 核对后端 `activity_events.rs` 的 `kind` 字面量与 `ListQuery` 的 `deny_unknown_fields` | 未构造真实事件验证通知弹出；`events.mjs` 未跑端到端轮询 |
| BUG-22/23/40~46/60/62/63 | `frontend-behavior.test.cjs`（轮询守卫/URL scheme/健康探测为既有断言覆盖）与源码核对 | 除既有覆盖外，本批新增行为多未写新断言；BUG-62/63 只做了 `grep` 计数与代码阅读 |

结论：不要把这批读成「16 项都验证过」。准确说法是——**BUG-19 的编码缺陷有突变证据，其余是源码级审查 + 既有行为测试 + 类型检查**，真机链路整体未验。

## 六、残留与风险

- **BUG-19 票据路径解码用的是 `decode_utf8_lossy`**：非法 UTF-8 会被替换成 U+FFFD。这只影响「是否等于某张票」的比对，
  不会放宽授权（攻击者要拿到票本身就得先有桌面令牌，那已经等于完全授权）。理论上的边界是两条不同的非法字节串
  可能 lossy 成同一字符串，但两者都必须先各自换到票才谈得上混淆。
- **BUG-19 未覆盖「文件名含 `%` 或 `#`」的极端情况**：前端 `encodeURIComponent` 会编码它们，`percent-decode` 还原后相等，
  这条路径是对的；但若将来有别的客户端不经 `encodeURIComponent` 直接拼 URL，不在本批保证范围内。
- **BUG-21 的 `seenIds` 有界集合**：上限 500，超出按插入顺序淘汰最早一条。极长时间运行后，若后端返回超过 500 条历史事件，
  早期事件可能被重复广播一次。属可接受的降级，未做持久化位点。
- **BUG-42 的补发是「本轮结束立即补发一次」**：若补发期间又进入在途状态，`tasksPending` 会被重新置位，仍会再补发一次；
  不会形成长链，但高频写操作下请求次数会略增。
- **本批未做真机桌面 E2E**（同开工门「不做什么」第 3 条）：日志导出、通知点击、换票下载都没有在真实 MiniApp + 真实
  录像文件上跑过，只做了单测/行为测试/类型检查层面的验证。归属：用户真机冒烟阶段。
- **BUG-61 未改**：这不是「已修」，是「前提不成立」。若后续出现单线程 runtime 承载 `downloader` actor 的证据，需重评。