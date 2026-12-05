+++
title = "更新日志"
description = "CHANGELOG"
date = 2021-05-01T08:20:00+00:00
updated = 2026-10-09T00:00:00+00:00
draft = false
weight = 20
sort_by = "weight"
template = "docs/page.html"

[extra]
lead = "CHANGELOG."
toc = true
top = false
+++

## 标签含义
- 💡新添加的功能
- 🔧已修复的问题
- ⚠️需要手动操作的更新信息

## Live Stream Recorder 发布历史（开源净版）

> 本节记录本仓库的发布历史。与下方的 `biliup/biliup` 上游同号版本互不对应。历史提交号指向不再公开的私有仓库，已从开源净版移除。

## 1.1.3

- 🔧 统一 FLV 空流语义：录制链路对空流严格报错，Python API 保留上游 KeepFile 语义。
- 🔧 修正发布命名空间守卫：发布改为「仓库归属 + 显式授权」双判定。
- 💡 补齐部署与配置文档：统一后端配置、就绪/存活区分与状态口径。

## 1.1.2

- 🔧 修复场次时长 `dur_ms=0`：短场次/碎片过滤场景下按真实媒体时长闭合索引。
- 🔧 整改复核返工：误删保护、取消/失败任务落盘、重复添加反馈、复合流回退、路径参数语义。
- 💡 新增任意直播间录制、开播监控/自动录制/下播结束/重启恢复与重复录制抑制。
- 🔧 发布与合规门禁：解包门禁覆盖实体包，历史资产清理仅 DryRun。

## 1.1.1

- 🔧 修复更新包形态与陈旧备份清理。

## 1.1.0

- 💡 微信视频号直播录制。

## 1.0.2

- 🔧 复审修复与版本同步，收紧签发校验。

## 1.0.1

- 🔧 更新清单离线签名（Ed25519）与本地令牌。

## 1.0.0

- 💡 Live Stream Recorder 首个发布版本。

## 未发布
- 🔧 [BUG-58 / BUG-36 收口] `delete_session` 在 `BEGIN IMMEDIATE` 写事务内复检 `session_group_members` 合集归属并对齐合集尾成员 `ended_at` 判定；`update_processed_path`、`covers::frame` 及 `api::editor` 三处媒体接口提前释放 `MEDIA_LIFECYCLE` 锁，避免大文件索引重建、FFmpeg 截帧及 90s 媒体探测阻塞全局媒体生命周期锁。
- 🔧 [收口加固] MiniApp `dispose()` 前置 `closing` 与 `clearTimeout` 立即打断在途启动；`opened-file` 严格按 `realpath` 真实扩展名校验，拒绝无后缀文件凭请求体伪造扩展名换票；视频号 `check_stream` 与抖音短视频服务客户端改用 fail-closed 逐跳重定向策略（上限 5 跳，仅放行各自白名单域名）；`update_streamer` 前置插件校验并在注册失败时回滚数据库、旧房间监控与旧上传配置；yt-dlp / ytarchive / streamlink / ffmpeg / sync_downloader 补齐 `--` 选项终止符、Header CRLF/NUL 过滤及前导 `-` 相对路径 `./` 防护。
- 🔧 修 AutoClip 连通性测试的两条越权/外泄通道：环境变量 key 增加与落盘 key 同等的域变更隔离（改地址后不能拿环境变量 key 去打新地址），请求禁自动重定向、拦截云元数据端点、响应体 8 MiB 硬上限。
- 🔧 修取帧 SSRF：每跳解析并校验公网地址、固定 DNS、禁 https→http 降级、跨源清空插件敏感头、限 3 跳；HLS 仍拒绝解码。
- 🔧 缓解媒体生命周期全局锁假死：导出/分析/取帧/预演在长耗时开始前释放读锁，周期清理改为拿不到写锁就跳过本轮（不排写优先队列）；跳过期同步跳过低磁盘暂停判断。源分段由 editor_sources 引用表保护，两条删除路径的 SQL 均已确认排除引用。
- 🔧 无头 Chromium 回收：Unix 进程组 + Drop killpg，Windows Job 对象 KILL_ON_JOB_CLOSE，并发上限 2。
- 🔧 核心 crates 健壮性：Actor 关闭超时显式 abort；下载完成信号改广播式 CancellationToken（重复 stop 不再卡 30s）；空上传路径列表不再越界 panic；封面下载加 scheme 白名单/UA/10 MiB 流式上限并移入 blocking 线程池；COS/KODO 分片并发按 1 兜底、3 处 unwrap 改错误返回；YouTube/General 补 kill_on_drop 与探测超时、archive.txt 改数据目录解析。
- 🔧 场次删除改 BEGIN IMMEDIATE 并在事务内复检 ended_at（原先 deferred BEGIN 在并发写时直接 database is locked，且已重新变活跃的场次会被级联删掉）。
- 🔧 Fleet 入站 QUIC 加握手并发上限、首帧 64 KiB、心跳采样下溢与条数上限。
- 🔧 修录像下载 401：桌面令牌直连模式下原生 `<a>` 带不了 `X-Desktop-Token`，改为先换一次性票据再下载；票据路径白名单只放行 `/static/` 下单段且扩展名属于媒体白名单的文件，`/static/../` 之类路径换不到票。
- 🔧 修「票据换到了却用不了」：换票接口按解码后的路径签发，中间件却按百分号编码的请求路径比对，中文主播名或带空格的文件名（默认模板 `{streamer}_%Q`）永远匹配不上、下载必 401。改为比对前解码请求路径；解码只用于相等判断，不放宽签发白名单。
- 🔧 修引擎连接配置回填字段错位：路径读的是 `cliPath`，接口实际返回 `binaryPath`；诊断面板改读 `/_miniapp/diagnostics` 的脱敏日志环，非 MiniApp 环境不再发必然 404 的请求。
- ⚠️引擎路径（`binaryPath`）改为页面只读：控制接口按 RCE 取舍拒绝改写可执行路径（Batch 0 起的既有决策），原来点「保存」会被静默丢弃却仍提示已保存。要换二进制请改数据目录下 `miniapp-config.json` 的 `binaryPath` 字段。
- 🔧 修桌面通知不触发：事件载荷的种类在 `kind`、正文在 `text`，原来读 `type`/`message` 被全部过滤掉；MiniApp 侧轮询去掉后端不认的 `?after=` 参数（`deny_unknown_fields` 会直接 400）。
- 🔧 修登录回车双提交（表单与输入框各绑一次回车，输错一次按两次计、加速触发登录锁）、401 吞掉后端原文（「密码错误」「账号被锁定」不再一律显示成「登录已失效」）、跳登录前不清身份缓存（后退可绕过守卫、换账号残留旧身份）。
- 🔧 修宿主守卫 401 被误判：`adminExists` 与 `getRelayLog` 把网关 401 当成「管理员已存在」或直接报错，改为只按 200/401 分流、其余仍抛错。
- 🔧 修页面卸载后仍注册定时器（微信视频号面板、主播列表、转播、短视频共 4 个含轮询的组件；卸载后 `await` 返回仍会起 `setInterval`）、翻页一次发两个请求、连续点开不同场次时旧响应覆盖新内容、写后刷新被在途请求吞掉、写按钮连点重复提交（取消/重试/保存 Cookie/重新读取）。
- 🔧 修短视频自动枚举一次提交超过 20 条必 400：默认只勾前 20 条并提示其余分批提交。
- 🔧 修 `sessionStorage` 顶层裸调：限制存储的环境下抛 `SecurityError` 会让页面白屏，改为读写包 `try/catch` 降级到内存态。
- 🔧 修协作者角色标签永远不显示：前端判 `helper`，后端字面量是 `operator`。
- 🔧 修锁中毒后的连锁 panic：斗鱼调度与上传模块共 35 处锁 `.unwrap()` 改 `.unwrap_or_else(|e| e.into_inner())`。
- 🔧 修切片压制闸门泄漏：失败路径提前删条目会让同一片段被并发压制，改为引用计数 + RAII，在最后一个持有者离开时清理。

- 💡斗鱼 Web 登录 Cookie 支持使用 `LTP0` 与配套 `dy_did` 自动续期，保存调度状态并更新运行中的请求；房间配置可明确继承全局登录、使用独立 Cookie 或匿名取流。说明见[斗鱼登录、Cookie 续期与画质设置](@/docs/tutorials/douyu-cookie-guide.md)。
- 💡增加画面遮挡编辑器：在真实直播截帧上圈选马赛克、模糊或纯色区域，分段关闭后处理；待遮挡原片不会进入投稿或切片导出。分段时长支持预设、自定义和主播级继承／关闭。
- 🔧必要遮挡在碎片过滤之前执行，工作台引用而保留的小分段也会完成遮挡。默认不自动合并本地分段；快速合并与后处理脚本说明见[录制分段、画面遮挡与本地合并](@/docs/tutorials/recording-and-masking.md)。
- 🔧落盘 FLV 分段自动检查 AAC 音频包时间戳；发现重复或回退时修复并重新编码音频为 192 kbps AAC，正常音频保持复制。遮挡任务复用同一修复步骤；输出需通过严格递增校验，失败保留原片且不进入投稿或后处理。已有录像与边录边传不自动追溯处理，说明见[FLV 音频时间戳检查与自动修复](@/docs/tutorials/recording-and-masking.md#flv-yin-pin-shi-jian-chuo-jian-cha-yu-zi-dong-xiu-fu)。
- ⚠️没有配置下载插件（`downloader`）的主播，默认下载插件从 stream-gears 改为 mesio。显式配置了 `downloader` 的不受影响；想保持原样，把 `downloader` 设为 `stream-gears` 即可。mesio 写出的 FLV 带关键帧索引（`onMetaData.keyframes`）、每段时间戳从 0 开始，播放器可以拖动进度条；能录 HEVC / Enhanced-FLV 和 B 站 `hls_fmp4`。行为上的变化：
  - 不转封装，容器跟随源站：FLV 流存 `.flv`，HLS TS 存 `.ts`，HLS fMP4（如 B 站 `hls_fmp4`）存 `.mp4`；配置的 `format` 与实际容器不一致时只在日志里提示。
  - 录制中直接写最终文件名，不再先写 `.part` 再改名。
  - 斗鱼网宿 CDN 断开重连时，相邻两段之间会有 2.6–5.8 秒的重复画面（stream-gears 会丢掉这段回灌）。
- 🔧stream-gears：断流、读超时、下播时不再丢掉最后一个 GOP（通常 1–10 秒）；分段钩子在文件写完（flush）之后才触发，盘满等写入错误不再被静默吞掉。
- 🔧`ffmpeg-external` / `ffmpeg-internal` 不再被静默换成 stream-gears，改为按 ffmpeg 录制。
- 🔧`segment_time` 在 stream-gears、mesio、ffmpeg 下按同一种写法解析：`HH:MM:SS`、`MM:SS` 或秒数（如 `3600`），和 ffmpeg 一致。以前 stream-gears 遇到 `3600`、`01:00` 这类写法下载任务会 panic 中断，mesio 会静默当成不分段；现在都能正确分段，确实写错的值会在日志里提示并按不分段录制。
- 💡WebUI 的「视频分段大小（file_size）」改成数值 + 单位（MB / GB）输入，按 1024 进制换算（1 GB = 1024 MB，与 Windows 资源管理器一致），配置文件里存的仍是字节数，旧配置原样可读。
- 🔧主播「配置覆写」里把已有的 `file_size` 清空后保存，现在会真正写成「不按大小分段」；以前清空后保存，原来的值原样留着。
- 🔧请求 MP4 输出（`format: mp4`）时，未配置下载插件或配置为 stream-gears 的主播改用 ffmpeg 真正转封装，避免只改扩展名得到无法播放的文件；边录边传与显式 mesio 保持原样。
- ⚠️未完成的录像一律保留、不删除：断流、出错、暂停或删除房间、退出程序时，已写下的 FLV / TS 照常作为分段保存并上传；ffmpeg 录 MP4 被中止（未写完 moov、无法播放）时不进入上传流程，但 `.mp4.part` 文件留在录像目录里供手动处理。
- 🔧斗鱼 CDN 切换时录制不再中断：时间戳归 0（`Non-monotonous DTS ... previous: 4877, current: 0`）按音频、视频轨道分别平移接上，不再因音视频交错把时间轴越拉越长；切换瞬间的空 tag / 残缺 tag 跳过，重发的 FLV 文件头跳过，连接在 tag 中间断开按正常断流结束。一个有效 tag 都还没读到时仍按原样报错。
- 🔧HLS 清单出现媒体序号跳号时自动切段，避免同一文件内时间戳跳变。
- 🔧抖音弹幕 PushFrame、gzip、Response 解码失败改为显式错误；损坏的聊天消息跳过并告警，重复解码错误限频告警。
- ⚠️主播的「ffmpeg参数」（`opt_args`）重新生效：用 ffmpeg 录制时和 1.0.7 一样作为输出参数传给 ffmpeg（加在输出文件名之前）；其它下载插件不使用，只在日志里提示。以前填过、一直没起作用的参数升级后会开始生效，请检查。
- ⚠️「ffmpeg参数」能让 ffmpeg 往任意路径写文件，现在和处理器里的 run 命令一样只有超级管理员能查看和修改，其他角色保存主播时保持原值。Fleet 里设了 ffmpeg 参数的房间只派给加入时带了 `--allow-hooks`（或启用「本机」时勾选「允许钩子」）的节点。已经派到不允许钩子的节点上的这类房间，节点升级后会被节点移除、停止录制，控制面显示为失败并给出原因；要继续录制，请把房间改派到允许钩子的节点、让节点带 `--allow-hooks` 重新加入（「本机」重新启用时勾选「允许钩子」），或者清空这些房间的 ffmpeg 参数。
- 🔧 [Batch 0 / BUG-01] Sidecar 不再向引擎 argv 注入不存在的 `--desktop-token`（该参数会让 clap 以 exit 2 退出、Sidecar 模式完全不可用），令牌仅经 `AMOEBA_DESKTOP_TOKEN` 环境变量注入；启动日志不再打印含令牌的命令行。
- 🔧 [Batch 0 / BUG-02] `opened-file` 扩展名白名单改在 `realpath` 之后判定，并复核读取时真实路径，堵住「clip.mp4 → secret.txt」符号链接绕过白名单读取任意文件；控制接口增加回环 Host + 严格同源 Origin（含端口）纵深校验。
- 🔧 [Batch 0 / BUG-03] 配置合并改为字段白名单并拒绝 `__proto__`/`constructor`/`prototype`；禁止经控制接口改写 `binaryPath`（RCE 面），拒绝 `remote.baseUrl` 指向 169.254 元数据段（SSRF）。说明：原 `merge()` 的 `__proto__` 赋值只改配置对象自身原型，且所有出口 `clone` 后不可外部观测，实际危害有限；本次收紧为零容忍。
- 🔧 [Batch 0 / BUG-10] 数据库恢复在覆写前把目标目录既有 `*.sqlite3*`（含残留 `-wal`/`-shm`）移入带时间戳的回滚备份，避免失败升级遗留 WAL 重放到旧主库造成损坏。
- 🔧 [Batch 0 / BUG-11] 发布工作流 `prepare` job 的 checkout 改用 `steps.release.outputs.sha`，修复自引用 `needs.prepare.outputs.sha` 恒空导致补发历史 tag 时检出错误分支。
- 💡 [Batch 0] 新增 `npm/tests/miniapp-batch0.test.cjs` 回归套件（10 项），覆盖以上 5 个 P0 缺陷；反向突变验证基线 9 红/1 通过（唯一基线通过项为「白名单内扩展名签发 token」正向测试）、恢复后 10 绿。
- 🔧 [Batch 1 / BUG-04] 微信视频号 oneshot 内层直播地址新增 http/https + 域名白名单 + 非 IP 字面量校验，堵住构造 oneshot 跳转内网/文件的 SSRF；capture 入口同步校验。注：仅字符串层/首跳 host 校验，reqwest 默认重定向下 302 跳内网未拦，方案要求的每跳复核 + DNS pinning 尚未实现。
- 🔧 [Batch 1 / BUG-05] 抖音短链跳转只跟随 `v.douyin.com` / `v-*.douyin.com` 官方域名，移除任意 http(s) fallback；同站点跳转至非抖音站的 SSRF 面收窄。每跳重定向复核仍未实现。
- 🔧 [Batch 1 / BUG-06] ffmpeg 录制 `wait_and_join_stderr` 改 `try_wait()` 轮询、短暂持锁，`stop()` 先探测进程是否已退出再决定 kill，消除「进程自然结束时 stop 永久阻塞」的死锁，并让 stop 幂等。
- 🔧 [Batch 1 / BUG-07] ytdlp/ytarchive 进程句柄改为可共享持有，`stop()` 主动 kill 长任务子进程；stdout/stderr 收集与 `try_wait()` 轮询拆到独立任务，避免独占 Child 导致无法中止。
- 🔧 [Batch 1 / BUG-08 部分] `update_streamer` 写库前统一走 URL scheme 白名单校验，拒绝 `javascript:`/`file:` 等非流地址入库；`--` 参数终止符、Header CRLF 过滤与 `add_room` 失败回滚仍未实现。
- 🔧 [Batch 1 / BUG-09] CLI 下载把远端 title 代入输出模板前先转义 strftime 占位符并清洗路径非法字符，避免 title 含 `../` 写文件到任意目录或含 `%` 让 chrono/ffmpeg 展开崩坏。
- 💡 [Batch 1] 新增 BUG-04/05/06/07/08/09 内联 Rust 回归测试，逐项反向突变验证（缺陷版变红、恢复后变绿）；全门禁 `gates.mjs --full` 14/14 PASS，前端 typecheck 与 MiniApp 构建通过。
- 🔧 [Batch 2 / BUG-12/13] Sidecar 的 start/restart/dispose 改为串行状态机；restart 先停旧进程再重读配置，切换 mode 与更新 remote.token 立即生效；旧进程 exit 不再误伤新进程；拉起前让出事件循环避免 spawnSync 阻塞就绪探测；探活改 setTimeout 尾递归。
- 🔧 [Batch 2 / BUG-14/15/16] WS 反代 https 上游改用 tls.connect 并注入完整 remote 凭据、加连接超时与双端销毁；HTTP 反代完整剔除逐跳头、按 RFC 合并多值头、客户端断开即销毁上游；静态/opened-file 流式发送挂错误与关闭回调，修正 `bytes=-500` 后缀 Range；路由判定前安全解码路径防编码绕过。
- 🔧 [Batch 2 / BUG-38] 日志脱敏显式覆盖 Bearer/Basic 且防 base64 内 '=' 误判；事件与探活两处轮询改 setTimeout 尾递归防并发堆积；有界去重避免重复广播；engine/proxy 日志统一走脱敏环。
- 🔧 [Batch 2 / BUG-17] exe-patch 无 --expect-size 时补丁声明大小也不得超 1 GiB（防声明伪造绕过解压上限）；自检失败立即删除坏补丁。
- 🔧 [Batch 2 / BUG-39] Dockerfile 保留 ffprobe（仅删 ffplay），改以非 root 用户运行（用户与 /opt 属主在 VOLUME 声明前配置）。
- 💡 [Batch 2] 新增 `npm/tests/miniapp-batch2.test.cjs`（11 项，含 start/restart 非阻塞行为测试）；核心项反向突变变红、恢复后变绿；全门禁 14/14、typecheck、MiniApp 构建通过。
- ⚠️ [Batch 2 / BUG-18] 未实施：release.yml 的 vendored OpenSSL 补丁暂保留——reqwest 0.13.4 默认 rustls；该补丁的 default-features=false **推测可能**是为去掉无法交叉编译到 Android 的 aws-lc-rs/rustls-platform-verifier（依据 features 定义推断，本机无 NDK、未交叉编译实测）。删除有破坏 Android 发布的风险，待有 NDK 环境专项验证后再定。Dockerfile 非 root 与 https WS 亦未做镜像构建/真实网络实测。
- 🔧 [Batch 3 / BUG-24] 删除主播响应按需剥离 hook/ffmpeg 参数：无 `StreamerHooks` 权限的 operator 通过删除接口拿不到他人 hook 凭据。
- 🔧 [Batch 3 / BUG-25] 短视频 `tasks.json` 同时兼容 `Vec<Task>` 与旧 `HashMap<u64, Task>` 两种格式，解析异常打 warn，不再因格式变化丢任务。
- 🔧 [Batch 3 / BUG-26] 转播 RTMP 目标严校 scheme（rtmp/rtmps）、禁空白/控制字符与字面量公网 IP、正确拒绝 `[::1]` 等 IPv6 回环；`-headers` 过滤 CRLF/NUL；日志脱敏仅在 authority 内剥 `user:pass@`。
- 🔧 [Batch 3 / BUG-27] `POST /v1/files/reveal` 与短视频写/控制路由从 FileView 提升到 RecordingControl；同步修正权限矩阵断言。
- 🔧 [Batch 3 / BUG-28] 开发 CORS 与 WS 放行改 `cfg!(debug_assertions)` 编译期门禁，发布构建 fail-closed。**仅源码级 + debug 构建验证，未做 release 构建实测。**
- 🔧 [Batch 3 / BUG-29] 全局上传通道由 `bounded(16)+force_send`（会挤掉队头）改 `unbounded()`。**偏离方案**：未实现 download.rs `try_send` + 积压告警，极端积压下内存无上限，未做积压压测。
- 🔧 [Batch 3 / BUG-30] Webhook payload 用字段白名单剔除 `user_cookie`/`credits`/`override` 等敏感字段；notify 增加公网 IP 校验 + DNS Pinning。**例外**：字面量回环地址放行以保留本地 webhook；域名解析到私网/链路本地拒绝。未实测 DNS 重绑定攻击。
- 🔧 [Batch 3 / BUG-31] 上传锁加随机 token + release 所有权校验 + 原子 rename 清理过期锁，堵住双进程并发清理误删活锁的 TOCTOU。Windows 回滚路径极低概率残留 `.stale-*.tmp`（未实测）。
- 🔧 [Batch 3 / BUG-32] `apply_config` 加全局锁串行化，3 处 RwLock `.unwrap()` 改 poison 恢复。
- 🔧 [Batch 3 / BUG-33] Hook 子进程加 `.kill_on_drop(true)` + 默认 1800s 超时，超时中止 I/O task 并回收进程。**超时为代码级常量，非用户可配置**（方案「可配置超时」未完全实现）。
- 🔧 [Batch 3 / BUG-47] 转播 `update` 把 `streamer_id` 纳入变更判定，补跨任务重复目标校验，清理 sources 缓存并唤醒调度。
- 🔧 [Batch 3 / BUG-48] 转播任务持久化改唯一临时文件 + `0o600` + `sync_all()` + 原子 rename，先落盘成功再提交内存。
- 🔧 [Batch 3 / BUG-49] 短视频 `RunControl {cancelled, superseded}` 显式传参 + 锁序调整，堵住 retry 与旧 run_task 的取控竞态；有单测，**无真实下载并发集成测试**。
- 🔧 [Batch 3 / BUG-50] 短视频 enqueue 的 images 分支推进 seq，消除与 audio `seq=1` 的覆盖冲突。
- 💡 [Batch 3] 新增/更新 17 个 Rust 测试（测试总数 1409→1426）；110 个 Batch 3 相关测试在 Batch 3 树全部通过。核心安全项（BUG-24/27/29/31/33）反向突变在 compaction 前完成（缺陷版变红、恢复变绿），本会话未重做。
- ⚠️ [Batch 3] 验证缺口：`cargo test --workspace --locked` 同口径实测——基线 2 次均 1396 passed / 2 failed（仅 external_emoji ×2）；Batch 3 完整样本 2 次，1 次 1411 passed / 4 failed（fleet + editor 超时）、1 次 1413 passed / 2 failed（通过），另 1 次 cancel（出现 4 FAILED 无汇总）。fleet（30s Elapsed）/ editor（90s 超时）为超时型 flaky，**同一棵树同一命令结果不一致，判定为负载敏感 flaky，非确定性回归**；基线样本少，不能完全排除 Batch 3 新增测试提高 flaky 概率。基线本身也红，方案「保持全绿」在本机从未可达。

## 1.2.1
**Full Changelog**:[v1.2.0...v1.2.1](https://github.com/biliup/biliup/compare/v1.2.0...v1.2.1)


## 1.2.0
### What's Changed
- chore(Douyu): 适配新版本斗鱼 by @xxxxuanran in [#1603](https://github.com/biliup/biliup/pull/1603)
- feat: upload_by_config 支持通过 Web 提交视频配置 by @gwy15 in [#1605](https://github.com/biliup/biliup/pull/1605)
- fix(Huya): WEB_ROOM_DATA_REGEX 正则错误匹配 html 转义 by @xxxxuanran in [#1606](https://github.com/biliup/biliup/pull/1606)
- fix(server): 上传失败后重建 segment 通道，避免后续段被静默丢弃 by @Micuks in [#1623](https://github.com/biliup/biliup/pull/1623)
- refactor: Implementing the Danmaku client in Rust by @xxxxuanran in [#1570](https://github.com/biliup/biliup/pull/1570)
- feat(hook): 启用 segment_processor 阶段，新增 remux:mp4 内建钩子 by @Micuks in [#1626](https://github.com/biliup/biliup/pull/1626)
- feat: Add comments and reply commands by @fchange in [#1628](https://github.com/biliup/biliup/pull/1628)
- chore(doc): update CHANGELOG.md and other docs by @XenoAmess in [#1631](https://github.com/biliup/biliup/pull/1631)

### New Contributors
- @gwy15 made their first contribution in [#1605](https://github.com/biliup/biliup/pull/1605)
- @Micuks made their first contribution in [#1623](https://github.com/biliup/biliup/pull/1623)
- @fchange made their first contribution in [#1628](https://github.com/biliup/biliup/pull/1628)
- @XenoAmess made their first contribution in [#1631](https://github.com/biliup/biliup/pull/1631)

**Full Changelog**:[v1.1.29...v1.2.0](https://github.com/biliup/biliup/compare/v1.1.29...v1.2.0)


## 1.1.29
### What's Changed
- Fix(Huya): refactor anticode generation using getCdnTokenInfoEx API by @xxxxuanran in [#1575](https://github.com/biliup/biliup/pull/1575)
- fix: filename extraction using os.path.basename by @lovegaoshi in [#1579](https://github.com/biliup/biliup/pull/1579)
- feat: 命令行支持通过 Web 接口投稿 by @zhangaoyun in [#1580](https://github.com/biliup/biliup/pull/1580)
- feat: 添加合集（SEASON）管理功能 by @112292454 in [#1598](https://github.com/biliup/biliup/pull/1598)
- New Configuration File Parameters by @Sora3QwQ in [#1600](https://github.com/biliup/biliup/pull/1600)

### New Contributors
- @lovegaoshi made their first contribution in [#1579](https://github.com/biliup/biliup/pull/1579)
- @zhangaoyun made their first contribution in [#1580](https://github.com/biliup/biliup/pull/1580)
- @112292454 made their first contribution in [#1598](https://github.com/biliup/biliup/pull/1598)

**Full Changelog**:[v1.1.28...v1.1.29](https://github.com/biliup/biliup/compare/v1.1.28...v1.1.29)

## 1.1.28
### What's Changed
- fix(Douyu): extract stream_id from HLS stream by @xxxxuanran in [#1560](https://github.com/biliup/biliup/pull/1560)
- feat: 断点续传、标题自动截断及限流重试优化 by @DzmingLi in [#1558](https://github.com/biliup/biliup/pull/1558)

**Full Changelog**:[v1.1.27...v1.1.28](https://github.com/biliup/biliup/compare/v1.1.27...v1.1.28)

## 1.1.27
**Full Changelog**:[v1.1.26...v1.1.27](https://github.com/biliup/biliup/compare/v1.1.26...v1.1.27)

## 1.1.26
### What's Changed
- feat: 添加 biliup-cli的Nix flake 支持和路径处理改进等 by @DzmingLi in [#1550](https://github.com/biliup/biliup/pull/1550)
- fix: 修复 shellexpand::tilde 类型错误并优化 Nix 构建 by @DzmingLi in [#1552](https://github.com/biliup/biliup/pull/1552)
- fix(douyu): force use of constructed URLs for hs-h5 by @Sora3QwQ in [#1549](https://github.com/biliup/biliup/pull/1549)

### New Contributors
- @DzmingLi made their first contribution in [#1550](https://github.com/biliup/biliup/pull/1550)
- @Sora3QwQ made their first contribution in [#1549](https://github.com/biliup/biliup/pull/1549)

**Full Changelog**:[v1.1.25...v1.1.26](https://github.com/biliup/biliup/compare/v1.1.25...v1.1.26)

## 1.1.25
**Full Changelog**:[v1.1.24...v1.1.25](https://github.com/biliup/biliup/compare/v1.1.24...v1.1.25)

## 1.1.24
**Full Changelog**:[v1.1.23...v1.1.24](https://github.com/biliup/biliup/compare/v1.1.23...v1.1.24)

## 1.1.23
**Full Changelog**:[v1.1.22...v1.1.23](https://github.com/biliup/biliup/compare/v1.1.22...v1.1.23)

## 1.1.22
**Full Changelog**:[v1.1.21...v1.1.22](https://github.com/biliup/biliup/compare/v1.1.21...v1.1.22)

## 1.1.21
**Full Changelog**:[v1.1.20...v1.1.21](https://github.com/biliup/biliup/compare/v1.1.20...v1.1.21)

## 1.1.20
**Full Changelog**:[v1.1.19...v1.1.20](https://github.com/biliup/biliup/compare/v1.1.19...v1.1.20)

## 1.1.19
**Full Changelog**:[v1.1.18...v1.1.19](https://github.com/biliup/biliup/compare/v1.1.18...v1.1.19)

## 1.1.18
**Full Changelog**:[v1.1.17...v1.1.18](https://github.com/biliup/biliup/compare/v1.1.17...v1.1.18)

## 1.1.17
**Full Changelog**:[v1.1.16...v1.1.17](https://github.com/biliup/biliup/compare/v1.1.16...v1.1.17)

## 1.1.16
**Full Changelog**:[v1.1.15...v1.1.16](https://github.com/biliup/biliup/compare/v1.1.15...v1.1.16)

## 1.1.15
**Full Changelog**:[v1.1.14...v1.1.15](https://github.com/biliup/biliup/compare/v1.1.14...v1.1.15)

## 1.1.14
**Full Changelog**:[v1.1.13...v1.1.14](https://github.com/biliup/biliup/compare/v1.1.13...v1.1.14)

## 1.1.13
**Full Changelog**:[v1.1.12...v1.1.13](https://github.com/biliup/biliup/compare/v1.1.12...v1.1.13)

## 1.1.12
**Full Changelog**:[v1.1.11...v1.1.12](https://github.com/biliup/biliup/compare/v1.1.11...v1.1.12)

## 1.1.11
**Full Changelog**:[v1.1.10...v1.1.11](https://github.com/biliup/biliup/compare/v1.1.10...v1.1.11)

## 1.1.10
**Full Changelog**:[v1.1.9...v1.1.10](https://github.com/biliup/biliup/compare/v1.1.9...v1.1.10)

## 1.1.9
**Full Changelog**:[v1.1.8...v1.1.9](https://github.com/biliup/biliup/compare/v1.1.8...v1.1.9)

## 1.1.8
### What's Changed
- Fix null/"null" values in JSON fields for livestreamers tables by @tdh62 in [#1485](https://github.com/biliup/biliup/pull/1485)

### New Contributors
- @tdh62 made their first contribution in [#1485](https://github.com/biliup/biliup/pull/1485)

**Full Changelog**:[v1.1.7...v1.1.8](https://github.com/biliup/biliup/compare/v1.1.7...v1.1.8)

## 1.1.7
**Full Changelog**:[v1.1.6...v1.1.7](https://github.com/biliup/biliup/compare/v1.1.6...v1.1.7)

## 1.1.6
### What's Changed
- Update Termux-publish.yml by @Heporis in [#1474](https://github.com/biliup/biliup/pull/1474)

**Full Changelog**:[v1.1.5...v1.1.6](https://github.com/biliup/biliup/compare/v1.1.5...v1.1.6)

## 1.1.5
### What's Changed
- chore: Docker Build CI 改用 native arm64 runner by @xxxxuanran in [#1470](https://github.com/biliup/biliup/pull/1470)

**Full Changelog**:[v1.1.4...v1.1.5](https://github.com/biliup/biliup/compare/v1.1.4...v1.1.5)

## 1.1.4
**Full Changelog**:[v1.1.3...v1.1.4](https://github.com/biliup/biliup/compare/v1.1.3...v1.1.4)

## 1.1.3
### What's Changed
- Fix(Docker): Run with wheel instead by @xxxxuanran in [#1468](https://github.com/biliup/biliup/pull/1468)

**Full Changelog**:[v1.1.2...v1.1.3](https://github.com/biliup/biliup/compare/v1.1.2...v1.1.3)

## 1.1.2
### What's Changed
- chore: 同步更新 UploadLines by @xxxxuanran in [#1466](https://github.com/biliup/biliup/pull/1466)

**Full Changelog**:[v1.1.1...v1.1.2](https://github.com/biliup/biliup/compare/v1.1.1...v1.1.2)

## 1.1.1
**Full Changelog**:[v1.1.0...v1.1.1](https://github.com/biliup/biliup/compare/v1.1.0...v1.1.1)

## 1.1.0
### What's Changed
- Flextv由原地址 https://www.flextv.co.k 更改为 https://www.ttinglive.com by @897601689 in [#1430](https://github.com/biliup/biliup/pull/1430)
- Fix(bilibili-rs): Usu https instead of http by @HsuJv in [#1429](https://github.com/biliup/biliup/pull/1429)
- refactor(Douyu): 去除对 JSEngine 的强依赖 by @xxxxuanran in [#1448](https://github.com/biliup/biliup/pull/1448)
- fix(Douyin): add abogus by @xxxxuanran in [#1451](https://github.com/biliup/biliup/pull/1451)
- feat: plugins.Picarto by @cykac04 in [#1452](https://github.com/biliup/biliup/pull/1452)
- Fix: Enhance filename handling for percent signs by @Ninzore in [#1458](https://github.com/biliup/biliup/pull/1458)
- fix(upload): fix glitches in max_upload_limit by @DetectiveLemon in [#1459](https://github.com/biliup/biliup/pull/1459)
- Fix api missing NSFW streams by @cykac04 in [#1454](https://github.com/biliup/biliup/pull/1454)

### New Contributors
- @HsuJv made their first contribution in [#1429](https://github.com/biliup/biliup/pull/1429)
- @cykac04 made their first contribution in [#1452](https://github.com/biliup/biliup/pull/1452)
- @Ninzore made their first contribution in [#1458](https://github.com/biliup/biliup/pull/1458)

**Full Changelog**:[v0.4.102...v1.1.0](https://github.com/biliup/biliup/compare/v0.4.102...v1.1.0)

## 1.0.7
### What's Changed
- 修复扫码接口鉴权失败的问题 by @XiaoMiku01 in [#1417](https://github.com/biliup/biliup/pull/1417)
- Update Termux-publish.yml by @Heporis in [#1419](https://github.com/biliup/biliup/pull/1419)

**Full Changelog**:[v1.0.6...v1.0.7](https://github.com/biliup/biliup/compare/v1.0.6...v1.0.7)

## 1.0.6
### What's Changed
- 修改充电参数open_elec为charging_pay by @897601689 in [#1410](https://github.com/biliup/biliup/pull/1410)
- fix(huya): change huya presenter_uid type from i32 to i64 by @xxxxuanran in [#1412](https://github.com/biliup/biliup/pull/1412)
- feat(bbrs): upload_by_config 支持 submit 选择 by @xxxxuanran in [#1413](https://github.com/biliup/biliup/pull/1413)

**Full Changelog**:[v1.0.5...v1.0.6](https://github.com/biliup/biliup/compare/v1.0.5...v1.0.6)

## 1.0.5
**Full Changelog**:[v1.0.4...v1.0.5](https://github.com/biliup/biliup/compare/v1.0.4...v1.0.5)

## 1.0.4
### What's Changed
- 增加app接口 修改稿件 by @897601689 in [#1399](https://github.com/biliup/biliup/pull/1399)
- feat(stream-gears): 支持直播流下载的多条件分割 by @xxxxuanran in [#1400](https://github.com/biliup/biliup/pull/1400)
- feat(biliup-rs): 新增 BCut Android 投稿接口 by @xxxxuanran in [#1402](https://github.com/biliup/biliup/pull/1402)
- fix(blive): parse error by @xxxxuanran in [#1405](https://github.com/biliup/biliup/pull/1405)

### New Contributors
- @897601689 made their first contribution in [#1399](https://github.com/biliup/biliup/pull/1399)

**Full Changelog**:[v1.0.3...v1.0.4](https://github.com/biliup/biliup/compare/v1.0.3...v1.0.4)

## 1.0.3
### What's Changed
- 更改Termux的wheel发布至Release by @Heporis in [#1371](https://github.com/biliup/biliup/pull/1371)
- Fix: Prioritize defined title format for sync-downloader by @ransxd in [#1315](https://github.com/biliup/biliup/pull/1315)
- 添加登录页面 by @XiaoMiku01 in [#1375](https://github.com/biliup/biliup/pull/1375)
- fix(douyin): 修复抖音直播流获取问题 by @xxxxuanran in [#1378](https://github.com/biliup/biliup/pull/1378)
- 优化登录功能 by @XiaoMiku01 in [#1386](https://github.com/biliup/biliup/pull/1386)
- feat(Huya): 支持 Huya Wup 协议以获取正确直播流 by @xxxxuanran in [#1385](https://github.com/biliup/biliup/pull/1385)
- remove: blive hack feature by @xxxxuanran in [#1394](https://github.com/biliup/biliup/pull/1394)

**Full Changelog**:[v1.0.2...v1.0.3](https://github.com/biliup/biliup/compare/v1.0.2...v1.0.3)

## 1.0.2
### What's Changed
- 为aarch64架构termux平台自动构建 by @Heporis in [#1369](https://github.com/biliup/biliup/pull/1369)

**Full Changelog**:[v0.4.102...v1.0.2](https://github.com/biliup/biliup/compare/v0.4.102...v1.0.2)

## 1.0.1
### What's Changed
- feat: 新增上传重试次数限制和上传结果webhook通知 by @unknown-o in [#1355](https://github.com/biliup/biliup/pull/1355)

**Full Changelog**:[v1.0.0...v1.0.1](https://github.com/biliup/biliup/compare/v1.0.0...v1.0.1)

## 1.0.0
### What's Changed
- Fix pyinstaller copy metadata by @ForgQi in [#1357](https://github.com/biliup/biliup/pull/1357)

**Full Changelog**:[v0.4.102...v1.0.0](https://github.com/biliup/biliup/compare/v0.4.102...v1.0.0)

## 0.4.102
### What's Changed
- fix: 回滚文件名编解码返回逻辑以修复直接出现 unicode 的问题 by @ZXGU183 in [#1325](https://github.com/biliup/biliup/pull/1325)
- fix(Docker): 声明字符编码以解决乱码问题 by @ZXGU183 in [#1338](https://github.com/biliup/biliup/pull/1338)
- fix(Upload): bili_web 上传插件适配 biliup-rs 生成的 cookie file，stream-gears 上传接口默认修改为 app by @xxxxuanran in [#1347](https://github.com/biliup/biliup/pull/1347)
- 修复B站弹幕问题 by @unknown-o in [#1342](https://github.com/biliup/biliup/pull/1342)

### New Contributors
- @ZXGU183 made their first contribution in [#1325](https://github.com/biliup/biliup/pull/1325)

**Full Changelog**:[v0.4.100...v0.4.102](https://github.com/biliup/biliup/compare/v0.4.100...v0.4.102)

## 0.4.101
### What's Changed
- fix: 回滚文件名编解码返回逻辑以修复直接出现 unicode 的问题 by @ZXGU183 in [#1325](https://github.com/biliup/biliup/pull/1325)
- fix(Docker): 声明字符编码以解决乱码问题 by @ZXGU183 in [#1338](https://github.com/biliup/biliup/pull/1338)
- fix(Upload): bili_web 上传插件适配 biliup-rs 生成的 cookie file，stream-gears 上传接口默认修改为 app by @xxxxuanran in [#1347](https://github.com/biliup/biliup/pull/1347)
- 修复B站弹幕问题 by @unknown-o in [#1342](https://github.com/biliup/biliup/pull/1342)

### New Contributors
- @ZXGU183 made their first contribution in [#1325](https://github.com/biliup/biliup/pull/1325)

**Full Changelog**:[v0.4.100...v0.4.101](https://github.com/biliup/biliup/compare/v0.4.100...v0.4.101)

## 0.4.100
### What's Changed
- Feat(Youtube): 拆分 YoutubeLive，添加 ytarchive 支持 by @xxxxuanran in [#1307](https://github.com/biliup/biliup/pull/1307)

**Full Changelog**:[v0.4.99...v0.4.100](https://github.com/biliup/biliup/compare/v0.4.99...v0.4.100)

## 0.4.99
### What's Changed
- 可能修复了边录边传稿件标题为直播间标题和简介未格式化的情况 by @ransxd in [#1297](https://github.com/biliup/biliup/pull/1297)
- fix(Plugins.Huya): 修复当标题存在转义字符时正则匹配失败的问题 by @Kataick in [#1301](https://github.com/biliup/biliup/pull/1301)
- fix(Danmaku.bilibili): 修复B站弹幕连接异常 by @DetectiveLemon in [#1311](https://github.com/biliup/biliup/pull/1311)

### New Contributors
- @ransxd made their first contribution in [#1297](https://github.com/biliup/biliup/pull/1297)

**Full Changelog**:[v0.4.98...v0.4.99](https://github.com/biliup/biliup/compare/v0.4.98...v0.4.99)

## 0.4.98
### What's Changed
- fix(Plugins.Huya): Update HuYaUA by @xxxxuanran in [#1291](https://github.com/biliup/biliup/pull/1291)

**Full Changelog**:[v0.4.97...v0.4.98](https://github.com/biliup/biliup/compare/v0.4.97...v0.4.98)

## 0.4.97
### What's Changed
- fix: 修复播完自动上传时，仅自己可见状态失效 by @gweesin in [#1276](https://github.com/biliup/biliup/pull/1276)
- feat: 适配TwitCasting,TwitCasting添加Cookie,TwitCasting添加画质选择 by @CoolZxp in [#1282](https://github.com/biliup/biliup/pull/1282)

**Full Changelog**:[v0.4.96...v0.4.97](https://github.com/biliup/biliup/compare/v0.4.96...v0.4.97)

## 0.4.96
### What's Changed
- feat: 移动端响应式增强 by @gweesin in [#1266](https://github.com/biliup/biliup/pull/1266)
- fix(huya): update ua ts calculation and mobile api key error by @xxxxuanran in [#1271](https://github.com/biliup/biliup/pull/1271)

**Full Changelog**:[v0.4.95...v0.4.96](https://github.com/biliup/biliup/compare/v0.4.95...v0.4.96)

## 0.4.95
### What's Changed
- docs: 修复开发环境缺失的步骤 by @gweesin in [#1262](https://github.com/biliup/biliup/pull/1262)
- chore(Dockerfile): 更新Dockerfile配置 by @SimonGino in [#1260](https://github.com/biliup/biliup/pull/1260)
- feat: 支持仅自己可见开关 by @gweesin in [#1261](https://github.com/biliup/biliup/pull/1261)
- fix: ncp and sass should not production dependencies by @gweesin in [#1265](https://github.com/biliup/biliup/pull/1265)
- feat: 抖音真原画 by @xxxxuanran in [#1267](https://github.com/biliup/biliup/pull/1267)

### New Contributors
- @gweesin made their first contribution in [#1262](https://github.com/biliup/biliup/pull/1262)
- @SimonGino made their first contribution in [#1260](https://github.com/biliup/biliup/pull/1260)

**Full Changelog**:[v0.4.94...v0.4.95](https://github.com/biliup/biliup/compare/v0.4.94...v0.4.95)

## 0.4.94
### What's Changed
- 增加+ by @TajangSec in [#1249](https://github.com/biliup/biliup/pull/1249)
- feat(douyu): 构建斗鱼直播 tct & hs 流链接 by @xxxxuanran in [#1256](https://github.com/biliup/biliup/pull/1256)

### New Contributors
- @TajangSec made their first contribution in [#1249](https://github.com/biliup/biliup/pull/1249)

**Full Changelog**:[v0.4.93...v0.4.94](https://github.com/biliup/biliup/compare/v0.4.93...v0.4.94)

## 0.4.93
### What's Changed
- refactor: plugins.Huya by @xxxxuanran in [#1238](https://github.com/biliup/biliup/pull/1238)

**Full Changelog**:[v0.4.92...v0.4.93](https://github.com/biliup/biliup/compare/v0.4.92...v0.4.93)

## 0.4.92
### What's Changed
- fix 修复一些边录边传下载器的bug by @XiaoMiku01 in [#1220](https://github.com/biliup/biliup/pull/1220)
- mod: 修改原始弹幕录制逻辑 by @unknown-o in [#1217](https://github.com/biliup/biliup/pull/1217)
- feat: Implement WBI signing mechanism for Bilibili API requests by @xxxxuanran in [#1223](https://github.com/biliup/biliup/pull/1223)

**Full Changelog**:[v0.4.91...v0.4.92](https://github.com/biliup/biliup/compare/v0.4.91...v0.4.92)

## 0.4.91
### What's Changed
- webui: 录制时间范围改用TimePicker，选择时间 by @ruinmi in [#1211](https://github.com/biliup/biliup/pull/1211)
- fix: stream-gears上传投稿参数错误 by @hxzll in [#1221](https://github.com/biliup/biliup/pull/1221)
- fix: 修复streamlink下载器header参数 by @dreammu in [#1218](https://github.com/biliup/biliup/pull/1218)

### New Contributors
- @hxzll made their first contribution in [#1221](https://github.com/biliup/biliup/pull/1221)

**Full Changelog**:[v0.4.90...v0.4.91](https://github.com/biliup/biliup/compare/v0.4.90...v0.4.91)

## 0.4.90
### What's Changed
- Add 添加实时日志展示 by @XiaoMiku01 in [#1210](https://github.com/biliup/biliup/pull/1210)
- Bump version to 0.4.90 by @xxxxuanran in [#1215](https://github.com/biliup/biliup/pull/1215)

**Full Changelog**:[v0.4.89...v0.4.90](https://github.com/biliup/biliup/compare/v0.4.89...v0.4.90)

## 0.4.89
### What's Changed
- fix: 移除streamlink的弃用参数 by @dreammu in [#1201](https://github.com/biliup/biliup/pull/1201)
- Fix 修复一些问题 by @XiaoMiku01 in [#1207](https://github.com/biliup/biliup/pull/1207)
- Update README.md by @viondw in [#1205](https://github.com/biliup/biliup/pull/1205)
- feat: 支持B站完整弹幕录制 by @unknown-o in [#1186](https://github.com/biliup/biliup/pull/1186)
- feature: 关键词不录播 by @ruinmi in [#1200](https://github.com/biliup/biliup/pull/1200)
- fix: 回归下载器选择streamlink时的正常行为 by @dreammu in [#1202](https://github.com/biliup/biliup/pull/1202)

**Full Changelog**:[v0.4.88...v0.4.89](https://github.com/biliup/biliup/compare/v0.4.88...v0.4.89)

## 0.4.88
### What's Changed
- fix(Huya): 星秀区下载错误 by @xxxxuanran in [#1197](https://github.com/biliup/biliup/pull/1197)

**Full Changelog**:[v0.4.87...v0.4.88](https://github.com/biliup/biliup/compare/v0.4.87...v0.4.88)

## 0.4.87
### What's Changed
- Update dependencies and Python version requirements by @xxxxuanran in [#1185](https://github.com/biliup/biliup/pull/1185)

**Full Changelog**:[v0.4.86...v0.4.87](https://github.com/biliup/biliup/compare/v0.4.86...v0.4.87)

## 0.4.86
### What's Changed
- Update pyproject.toml by @ZRdRy in [#1183](https://github.com/biliup/biliup/pull/1183)

### New Contributors
- @ZRdRy made their first contribution in [#1183](https://github.com/biliup/biliup/pull/1183)

**Full Changelog**:[v0.4.85...v0.4.86](https://github.com/biliup/biliup/compare/v0.4.85...v0.4.86)

## 0.4.85
### What's Changed
- Fix: 解决边录边传中默认值错误导致的异常 by @XiaoMiku01 in [#1159](https://github.com/biliup/biliup/pull/1159)
- B站弹幕部分的参数兼容DanmakuFactory可识别用户名 by @rslywhj in [#1172](https://github.com/biliup/biliup/pull/1172)
- fix非详细弹幕content丢失 by @rslywhj in [#1175](https://github.com/biliup/biliup/pull/1175)
- feat: Use system certificate store by default by @xxxxuanran in [#1176](https://github.com/biliup/biliup/pull/1176)
- Dev 修复边录边传的一些bug by @XiaoMiku01 in [#1167](https://github.com/biliup/biliup/pull/1167)
- logo readme up by @viondw in [#1164](https://github.com/biliup/biliup/pull/1164)

### New Contributors
- @rslywhj made their first contribution in [#1172](https://github.com/biliup/biliup/pull/1172)

**Full Changelog**:[v0.4.84...v0.4.85](https://github.com/biliup/biliup/compare/v0.4.84...v0.4.85)

## 0.4.84
### What's Changed
- Update layout.tsx by @q8018414 in [#1156](https://github.com/biliup/biliup/pull/1156)
- 相似备注检查跳过自身；格式化用户模板提交之数据 by @xxxxuanran in [#1157](https://github.com/biliup/biliup/pull/1157)
- Bumping version by @ForgQi in [#1158](https://github.com/biliup/biliup/pull/1158)

### New Contributors
- @q8018414 made their first contribution in [#1156](https://github.com/biliup/biliup/pull/1156)

**Full Changelog**:[v0.4.83...v0.4.84](https://github.com/biliup/biliup/compare/v0.4.83...v0.4.84)

## 0.4.83
### What's Changed
- README changelog Update by @viondw in [#1153](https://github.com/biliup/biliup/pull/1153)
- feat: Add override configuration support for streamers by @xxxxuanran in [#1151](https://github.com/biliup/biliup/pull/1151)

**Full Changelog**:[v0.4.82...v0.4.83](https://github.com/biliup/biliup/compare/v0.4.82...v0.4.83)

## 0.4.82
### What's Changed
- perf: 优化B站弹幕录制 by @unknown-o in [#1126](https://github.com/biliup/biliup/pull/1126)
- Style(webui): 执行前端代码格式化 by @alpzmj9 in [#1141](https://github.com/biliup/biliup/pull/1141)
- 💡Dev 适配 [biliup/biliup-rs#186](https://github.com/biliup/biliup-rs/pull/186) 测试边录边上传功能 by @XiaoMiku01 in [#1140](https://github.com/biliup/biliup/pull/1140)
- feat: Add Kilakila streaming platform support by @xxxxuanran in [#1148](https://github.com/biliup/biliup/pull/1148)


**Full Changelog**:[v0.4.81...v0.4.82](https://github.com/biliup/biliup/compare/v0.4.81...v0.4.82)

## 0.4.81
### What's Changed
- feat: B站弹幕录制优化 by @unknown-o in [#1120](https://github.com/biliup/biliup/pull/1120)

### New Contributors
- @unknown-o made their first contribution in [#1120](https://github.com/biliup/biliup/pull/1120)


**Full Changelog**:[v0.4.80...v0.4.81](https://github.com/biliup/biliup/compare/v0.4.80...v0.4.81)

## 0.4.80
### What's Changed
- fix: dtime by @xxxxuanran in [#1121](https://github.com/biliup/biliup/pull/1121)
- 修复延迟发布（来自赞助者的要求）。 resolves [#1106](https://github.com/biliup/biliup/pull/1106)
- 更换播放器以支持 mp4 封装和 HEVC on FLV。 fixes [#1117](https://github.com/biliup/biliup/pull/1117)
- fixes [#1116](https://github.com/biliup/biliup/pull/1116)


**Full Changelog**:[v0.4.79...v0.4.80](https://github.com/biliup/biliup/compare/v0.4.79...v0.4.80)

## 0.4.79
### What's Changed
- web ui 功能更改；增加录制时间范围功能 by @ruinmi in [#1017](https://github.com/biliup/biliup/pull/1017)
- style: refactor mobile client header style by @see-more in [#1064](https://github.com/biliup/biliup/pull/1064)
- Update README.md Docker by @viondw in [#1080](https://github.com/biliup/biliup/pull/1080)
- fix(huya): skip query param generation for "xingxiu" streamers by @xxxxuanran in [#1099](https://github.com/biliup/biliup/pull/1099)
- Feat(webui): 深色模式添加自动跟随系统，添加格式化配置文件。 by @alpzmj9 in [#1109](https://github.com/biliup/biliup/pull/1109)
- feat: enhance dashboard and plugin by @xxxxuanran in [#1114](https://github.com/biliup/biliup/pull/1114)

### New Contributors
- @ruinmi made their first contribution in [#1017](https://github.com/biliup/biliup/pull/1017)
- @see-more made their first contribution in [#1064](https://github.com/biliup/biliup/pull/1064)


**Full Changelog**:[v0.4.78...v0.4.79](https://github.com/biliup/biliup/compare/v0.4.78...v0.4.79)

## 0.4.78
### What's Changed
- Fix(Douyin): 修复 PCWeb 直播页电台类型直播录制 by @xxxxuanran in [#1044](https://github.com/biliup/biliup/pull/1044)
- Fix(Upload): 重传时未能从数据库获取直播信息 by @xxxxuanran in [#1045](https://github.com/biliup/biliup/pull/1045)


**Full Changelog**:[v0.4.77...v0.4.78](https://github.com/biliup/biliup/compare/v0.4.77...v0.4.78)

## 0.4.77
### What's Changed
- fix[build]: 修复直接提交 commit时，ci 构建失败的问题 by @XiaoMiku01 in [#1037](https://github.com/biliup/biliup/pull/1037)
- fix: 虎牙弹幕丢失 ([#949](https://github.com/biliup/biliup/pull/949)) by @CoolZxp in [#1035](https://github.com/biliup/biliup/pull/1035)
- fix(Huya): platform_id error by @xxxxuanran in [#1039](https://github.com/biliup/biliup/pull/1039)

### New Contributors
- @XiaoMiku01 made their first contribution in [#1037](https://github.com/biliup/biliup/pull/1037)



**Full Changelog**:[v0.4.76...v0.4.77](https://github.com/biliup/biliup/compare/v0.4.76...v0.4.77)

## 0.4.76
### What's Changed
- 修复v0.4.75抖音默认开启录制弹幕的问题 by @hfdem in [#1022](https://github.com/biliup/biliup/pull/1022)
- fix(webui): 修复直播历史与历史记录排序问题 by @Kataick in [#1025](https://github.com/biliup/biliup/pull/1025)
- flx(build): 修复[#1025](https://github.com/biliup/biliup/pull/1025) npm会编译失败的问题 by @Kataick in [#1031](https://github.com/biliup/biliup/pull/1031)

### New Contributors
- @hfdem made their first contribution in [#1022](https://github.com/biliup/biliup/pull/1022)



**Full Changelog**:[v0.4.75...v0.4.76](https://github.com/biliup/biliup/compare/v0.4.75...v0.4.76)

## 0.4.75
### What's Changed
- 支持抖音短链录制弹幕 by @xxxxuanran in [#1015](https://github.com/biliup/biliup/pull/1015)


**Full Changelog**:[v0.4.74...v0.4.75](https://github.com/biliup/biliup/compare/v0.4.74...v0.4.75)

## 0.4.74
### What's Changed
- 修复变量未定义 by @xxxxuanran in [#1012](https://github.com/biliup/biliup/pull/1012)


**Full Changelog**:[v0.4.73...v0.4.74](https://github.com/biliup/biliup/compare/v0.4.73...v0.4.74)

## 0.4.73
### What's Changed
- 适配抖音短链、电台、多屏直播 by @xxxxuanran in [#1010](https://github.com/biliup/biliup/pull/1010)


**Full Changelog**:[v0.4.72...v0.4.73](https://github.com/biliup/biliup/compare/v0.4.72...v0.4.73)

## 0.4.71-0.4.72
### What's Changed
- update Readme by @xxxxuanran in [#992](https://github.com/biliup/biliup/pull/992)
- fix: 在没有配置最大码率时跳过码率选择 by @xxxxuanran in [#993](https://github.com/biliup/biliup/pull/993)
- feat: Add cache during runtime by @xxxxuanran in [#995](https://github.com/biliup/biliup/pull/995)


**Full Changelog**:[v0.4.71...v0.4.72](https://github.com/biliup/biliup/compare/v0.4.71...v0.4.72)

## 0.4.69-0.4.70
### What's Changed
- Add by @viondw in [#976](https://github.com/biliup/biliup/pull/976)
- feat: danmaku xml 兼容b站格式 by @BugKun in [#985](https://github.com/biliup/biliup/pull/985)
- 减少douyu通过发送请求获取房间号次数 by @Kataick in [#950](https://github.com/biliup/biliup/pull/950)
- feat(Huya): use the api to get live streams by @xxxxuanran in [#986](https://github.com/biliup/biliup/pull/986)

### New Contributors
- @BugKun made their first contribution in [#985](https://github.com/biliup/biliup/pull/985)


**Full Changelog**:[v0.4.70...v0.4.71](https://github.com/biliup/biliup/compare/v0.4.70...v0.4.71)

## 0.4.69-0.4.70
### What's Changed
- fix: first run error by @xxxxuanran in [#968](https://github.com/biliup/biliup/pull/968)


**Full Changelog**:[v0.4.69...v0.4.70](https://github.com/biliup/biliup/compare/v0.4.69...v0.4.70)

## 0.4.68-0.4.69
### What's Changed
- 🔧feat(download): Support hls for huya, douyin by @xxxxuanran in [#958](https://github.com/biliup/biliup/pull/958)
- fix: val name err by @xxxxuanran in [#962](https://github.com/biliup/biliup/pull/962)
- Minimal import by @xxxxuanran in [#963](https://github.com/biliup/biliup/pull/963)
- 🔧fix(douyin-danmaku): include signature parameter by @xxxxuanran in [#967](https://github.com/biliup/biliup/pull/967)


**Full Changelog**:[v0.4.68...v0.4.69](https://github.com/biliup/biliup/compare/v0.4.68...v0.4.69)

## 0.4.60-0.4.68
### What's Changed
- 🔧修正不存在配置时出现的错误引用 by @xxxxuanran in [#933](https://github.com/biliup/biliup/pull/933)
- Update CHANGELOG.md by @viondw in [#932](https://github.com/biliup/biliup/pull/932)
- 🔧更新 CC 平台 by @xxxxuanran in [#936](https://github.com/biliup/biliup/pull/936)
- 限制 Twitch 同时查询数量 by @xxxxuanran in [#941](https://github.com/biliup/biliup/pull/941)
- feat(Douyu): 拒绝互动游戏 by @xxxxuanran in [#943](https://github.com/biliup/biliup/pull/943)
- Fix(Blive): 原画优先 by @xxxxuanran in [#946](https://github.com/biliup/biliup/pull/946)


**Full Changelog**:[v0.4.60...v0.4.68](https://github.com/biliup/biliup/compare/v0.4.60...v0.4.68)

## 0.4.59-0.4.60
### What's Changed
- Update README.md by @viondw in [#930](https://github.com/biliup/biliup/pull/930)
- 行为调整 by @xxxxuanran in [#25](https://github.com/biliup/biliup/pull/925)
- 适配白色背景 by @viondw in [#931](https://github.com/biliup/biliup/pull/931)


**Full Changelog**:[v0.4.59...v0.4.60](https://github.com/biliup/biliup/compare/v0.4.59...v0.4.60)

## 0.4.58-0.4.59
⚠️⚠️⚠️⚠️⚠️此版本twitch无法正常下载，建议降级v0.4.57,待修复。
### What's Changed
- Update README.md by @ikun1993 in [#926](https://github.com/biliup/biliup/pull/926)
- 下载流程调整 by @CoolZxp in [#927](https://github.com/biliup/biliup/pull/927)


**Full Changelog**:[v0.4.58...v0.4.59](https://github.com/biliup/biliup/compare/v0.4.58...v0.4.59)

## 0.4.57-0.4.58
⚠️⚠️⚠️⚠️⚠️此版本twitch无法正常下载，建议降级v0.4.57,待修复。
### What's Changed
- 🔧使上传转载来源生效 by @CoolZxp in [#910](https://github.com/biliup/biliup/pull/910)
- [#909](https://github.com/biliup/biliup/pull/909)补充 by @xxxxuanran in [#916](https://github.com/biliup/biliup/pull/916)
- 下载流程优化 by @CoolZxp in [#917](https://github.com/biliup/biliup/pull/917)
- 避免streamlink进程残留 by @CoolZxp in [#918](https://github.com/biliup/biliup/pull/918)
- 精简 Docker 镜像 by @xxxxuanran in [#921](https://github.com/biliup/biliup/pull/921)


**Full Changelog**:[v0.4.57...v0.4.58](https://github.com/biliup/biliup/compare/v0.4.57...v0.4.58)

## 0.4.56-0.4.57
### What's Changed
- 下载流程调整 by @CoolZxp in [#906](https://github.com/biliup/biliup/pull/906)


**Full Changelog**: [#v0.4.56...v0.4.57](https://github.com/biliup/biliup/compare/v0.4.56...v0.4.57)

## 0.4.55-0.4.56
### What's Changed
- 🔧修复按大小分段 by @CoolZxp in [#904](https://github.com/biliup/biliup/pull/904)


**Full Changelog**: [v0.4.55...v0.4.6](https://github.com/biliup/biliup/compare/v0.4.55...v0.4.56)

## 0.4.54-0.4.55
### What's Changed
- Update README.md by @viondw in [#899](https://github.com/biliup/biliup/pull/899)
- Update CHANGELOG.md by @viondw in [#900](https://github.com/biliup/biliup/pull/900)
- 🔧防止分段后处理超出预期的执行次数 by @Kataick in [#902](https://github.com/biliup/biliup/pull/895)
- 下载功能调整 by @CoolZxp in [#902](https://github.com/biliup/biliup/pull/902)
- Webui 优化 by @xxxxuanran in [#903](https://github.com/biliup/biliup/pull/903)


**Full Changelog**: [v0.4.54...v0.4.55](https://github.com/biliup/biliup/compare/v0.4.54...v0.4.55)

## 0.4.52-0.4.54
### What's Chang
- 💡任务平台
- 💡QRcode扫码登陆


**Full Changelog**：[v0.4.52-v0.4.54](https://github.com/biliup/biliup/compare/v0.4.52...v0.4.54)

## 0.4.52
### What's Chang
- Update CHANGELOG.md by @viondw in [#880](https://github.com/biliup/biliup/pull/880)
- 🔧缓解 HTTP 漏洞 by @xxxxuanran in [#877](https://github.com/biliup/biliup/pull/877)
- Update CHANGELOG.md by @viondw in [#882](https://github.com/biliup/biliup/pull/882)
- Update bug-report.yaml by @xxxxuanran in [#885](https://github.com/biliup/biliup/pull/885)
- remove some shields by @Kataick in [#886](https://github.com/biliup/biliup/pull/886)
- 小小美化一下 by @viondw in [#888](https://github.com/biliup/biliup/pull/888)
- Update cookie.tsx by @ikun1993 in [#889](https://github.com/biliup/biliup/pull/889)
- 优化显示 by @viondw in [#890](https://github.com/biliup/biliup/pull/890)
- 优化排版/链接 by @viondw in [#891](https://github.com/biliup/biliup/pull/891)


**Full Changelog**：[v0.4.51...v0.4.52](https://github.com/biliup/biliup/compare/v0.4.51...v0.4.52)

## 0.4.51
### What's Chang
* 💡新增分段后处理功能(返回当前分段的视频文件 只支持run指令) by @Kataick in [#868](https://github.com/biliup/biliup/pull/868)
* 🔧修复WebUI 405 Method Not Allowed by @CoolZxp in [#878](https://github.com/biliup/biliup/pull/878)


**Full Changelog**: [v0.4.50...v0.4.51](https://github.com/biliup/biliup/compare/v0.4.50...v0.4.51)

## 0.4.50
### What's Changed
* 🔧修复排序错误 by @xxxxuanran in [#865](https://github.com/biliup/biliup/pull/865)
* 🔧修复Youtube在下载完成前的意外错误 by @CoolZxp in [#869](https://github.com/biliup/biliup/pull/869)
* 💡适配FlexTv by @CoolZxp in [#870](https://github.com/biliup/biliup/pull/870)
* 🔧避免虎牙在选取码率时发生错误后依旧继续执行 by @CoolZxp in [#871](https://github.com/biliup/biliup/pull/871)
* 💡适配 Twitcasting.TV by @xxxxuanran in [#874](https://github.com/biliup/biliup/pull/874)


**Full Changelog**: [v0.4.49...v0.4.50](https://github.com/biliup/biliup/compare/v0.4.49...v0.4.50)

## 0.4.47-0.4.49
### What's Changed
* 修复录播管理页卡片重叠问题 by @alpzmj9 in [#851](https://github.com/biliup/biliup/pull/851)
* 录播管理页面卡片样式优化 by @alpzmj9 in [#861](https://github.com/biliup/biliup/pull/861)
* 调整功能 by @xxxxuanran in [#860](https://github.com/biliup/biliup/pull/860)
* Fix：日志格式以及丢失问题 by @alpzmj9 in [#864](https://github.com/biliup/biliup/pull/864)

**Full Changelog**: [v0.4.28...v0.4.49](https://github.com/biliup/biliup/compare/v0.4.48...v0.4.49)

## 0.4.40-0.4.46
* 添加日志下载按钮
* 修复一些bug


## 0.4.39
* 🔧修复少量bug by @boxie123 in [#832](https://github.com/biliup/biliup/pull/832)


**Full Changelog**: [v0.4.38...v0.4.39](https://github.com/biliup/biliup/compare/v0.4.38...v0.4.39)

## 0.4.38
* WebUI交互优化 by @alpzmj9 in [#826](https://github.com/biliup/biliup/pull/826)
* Fix: datetime被过滤、新建空间配置无法保存 by @boxie123 in [#827](https://github.com/biliup/biliup/pull/827)


**Full Changelog**: [v0.4.37...v0.4.38](https://github.com/biliup/biliup/compare/v0.4.37...v0.4.38)

## 0.4.37
* 🔧紧急修复`URL build`报错 by @boxie123 in [#823](https://github.com/biliup/biliup/pull/823)
* UI代码组件化，修复部分选项BUG，文字表述优化，新增日志配置项。 by @alpzmj9 in [#822](https://github.com/biliup/biliup/pull/822)
* Refactoring database using sqlalchemy by @boxie123 in [#818](https://github.com/biliup/biliup/pull/818)


**Full Changelog**: [v0.4.36...v0.4.37](https://github.com/biliup/biliup/compare/v0.4.36...v0.4.37)

## 0.4.36
* 修复码率类型错误、部分选项默认开启、投稿标签添加限制 by @boxie123 in [#815](https://github.com/biliup/biliup/pull/815)
* 保证生成的视频文件后缀为小写 by @Kataick in [#813](https://github.com/biliup/biliup/pull/813)
* 增加找不到 cookies 时文件时未知提示 by @buyfakett in [#816](https://github.com/biliup/biliup/pull/816)
* Fix: refined the webui. by @alpzmj9 in [#817](https://github.com/biliup/biliup/pull/817)
* 添加--no-access-log参数、修改webui启动提示 by @boxie123 in [#821](https://github.com/biliup/biliup/pull/821)

### New Contributors
* @buyfakett made their first contribution in [#816](https://github.com/biliup/biliup/pull/816)
* @alpzmj9 made their first contribution in [#817](https://github.com/biliup/biliup/pull/817)

**Full Changelog**: [v0.4.35...v0.4.36](https://github.com/biliup/biliup/compare/v0.4.35...v0.4.36)

## 0.4.35
* 添加 webui 缺失的配置项，修复账号信息显示问题 by @boxie123 in [#792](https://github.com/biliup/biliup/pull/792)
* 🔧Fix: 上传插件和简介艾特无法取消选择、分段大小单位错误 by @boxie123 in [#796](https://github.com/biliup/biliup/pull/796)
* 🔧Fix: Twitch录制报错 by @boxie123 in [#800](https://github.com/biliup/biliup/pull/800)
* 🔧修复webui的某些输入框类型问题 by @Kataick in [#814](https://github.com/biliup/biliup/pull/814)


**Full Changelog**: [v0.4.34...v0.4.35](https://github.com/biliup/biliup/compare/v0.4.34...v0.4.35)

## 0.4.34
- 更新时间：2024.01.27
- 新增随机UA功能以及统一使用来解决部分平台请求API/弹幕录制风控问题[@Kataick](https://github.com/Kataick)
- 优化webui处理时间的函数[@Kataick](https://github.com/Kataick)
- 🔧解决文件上传乱序的问题 [@storyxc](https://github.com/storyxc)
- 🔧解决从旧版Config中读取postprocessor指令并写入数据库的格式错误，导致postprocessor无法执行的问题 [@boxie123](https://github.com/boxie123)


## 0.4.32-0.4.33
⚠️⚠️⚠️⚠️⚠️⚠️超大版本更新，在升级到此版本之前请认真阅读说明。
- 🔧自动修正stream_gears设置不支持的format [@Kataick](https://github.com/Kataick)
- 🔧修复分段下载时streamlink不会退出的问题  [@dreammu](https://github.com/dreammu)
- 💡AfreecaTV添加账号密码登陆,直播间标题 [@CoolZxp](https://github.com/CoolZxp)
- 🔧修复快手直播录制,因风控严格暂时移除快手cdn及流类型选择 [@CoolZxp](https://github.com/CoolZxp)
- 🔧优化 BiliLive 部分运行逻辑 （添加登录验证，原画链接复用 使用移动端房间信息，获取正确 emoji 标题）[@xxxxuanran](https://github.com/xxxxuanran)
- 💡数据库存档 （代理原本的config文件，在此版本之后，老版本的config将会在第一次启动被读取并写入新的数据库中，之后将不在使用config文件）[@boxie123](https://github.com/boxie123)
- 🔧修复在py3.7版本运行问题 [@CoolZxp](https://github.com/CoolZxp)
- 💡添加bigo支持 [@CoolZxp](https://github.com/CoolZxp)
- 🔧兼容 stream-gears 在无 Cookie 时的下载 [@xxxxuanran](https://github.com/xxxxuanran)
- 🔧标题为空时下载报错 [@boxie123](https://github.com/boxie123)
- 🔧修复弹幕重新连接时覆盖原有弹幕问题 [@CoolZxp](https://github.com/CoolZxp)
- 🔧修复斗鱼下播后可能会录制回放问题 [@CoolZxp](https://github.com/CoolZxp)
- 🔧修复使用biliup-rs上传后内存不会清空的问题[@CoolZxp](https://github.com/CoolZxp)
- 🔧猫耳FM提供格式默认值[@xxxxuanran](https://github.com/xxxxuanran)
- 💡新增WEBUI支持，可在WEBUI进行所有的设置与管理。 [@boxie123](https://github.com/boxie123)

## 0.4.31
- 更新时间：2023.09.12
- 🔧修复抖音弹幕问题[@CoolZxp](https://github.com/CoolZxp)

## 0.4.30 ⚠️⚠️有重大问题，请勿使用该版本。
- 更新时间：2023.09.12
- 🔧youtube配置说明修改[@CoolZxp](https://github.com/CoolZxp)
- 🔧避免Windows可能的弹幕录制任务关闭失败[@CoolZxp](https://github.com/CoolZxp)
- 🔧为部分检测添加超时时间避免检测时间过长[@CoolZxp](https://github.com/CoolZxp)
- 🔧调整弹幕录制日志[@CoolZxp](https://github.com/CoolZxp)
- 🔧斗鱼录制及弹幕对URL支持同步[@CoolZxp](https://github.com/CoolZxp)
- 🔧修复斗鱼弹幕缺失[@CoolZxp](https://github.com/CoolZxp)
- 🔧修复Bilibili弹幕缺失[@CoolZxp](https://github.com/CoolZxp)
- 🔧抖音录制及弹幕对URL支持同步[@CoolZxp](https://github.com/CoolZxp)
- 🔧抖音弹幕也会使用配置内的Cookie[@CoolZxp](https://github.com/CoolZxp)
- 🔧适配新版抖音录制及弹幕[@CoolZxp](https://github.com/CoolZxp)
- 🔧优化Bilibili提示报错[@Kataick](https://github.com/Kataick)
- 🔧补全yaml配置文件抖音画质符号[@Kataick](https://github.com/Kataick)
- 💡youtube添加缓存[@CoolZxp](https://github.com/CoolZxp)
- 💡youtube跳过检测after_date日期后的视频及直播[@CoolZxp](https://github.com/CoolZxp)
- ⚠️修改preprocessor(下载直播),downloaded_processor(上传直播)时返回的开播及下播时间为时间戳[@Kataick](https://github.com/Kataick)


## 0.4.29
- 更新时间：2023.08.04
- 🔧youtube配置说明修改[@CoolZxp](https://github.com/CoolZxp)
- 🔧将上传录像时可以开始新的录制调整为默认功能[@CoolZxp](https://github.com/CoolZxp)
- 🔧下载上传逻辑调整[@CoolZxp](https://github.com/CoolZxp)
- 🔧上传后正确的删除弹幕[@CoolZxp](https://github.com/CoolZxp)
- 🔧downloaded_processor的时间被正确格式化以及明确时间默认值[@Kataick](https://github.com/Kataick)
- 🔧downloaded_processor的参数被正确格式化[@Kataick](https://github.com/Kataick)
- 🔧bili_web强制选择UpOS模式下的线路[@1toldyou](https://github.com/1toldyou)
- 🔧正确的检测进程空闲状态[@CoolZxp](https://github.com/CoolZxp)
- 🔧正确的重启进程[@CoolZxp](https://github.com/CoolZxp)
- 💡youtube添加单独下载直播和回放选项[@CoolZxp](https://github.com/CoolZxp)
- 💡youtube添加streams playlists shorts类型链接支持[@CoolZxp](https://github.com/CoolZxp)
- 💡youtube添加筛选无效时提示[@CoolZxp](https://github.com/CoolZxp)
- 💡youtube不会在运行目录产生多余文件了[@CoolZxp](https://github.com/CoolZxp)
- 💡封面下载支持webp[@CoolZxp](https://github.com/CoolZxp)
- 💡启动时删除临时缓存文件[@CoolZxp](https://github.com/CoolZxp)

## 0.4.28
- 更新时间：2023.07.30
- 🔧在读取youtube缓存失败时增加提示[@CoolZxp](https://github.com/CoolZxp)
- 🔧调整twitch日志输出[@CoolZxp](https://github.com/CoolZxp)
- 🔧调整twitch youtube封面下载逻辑[@CoolZxp](https://github.com/CoolZxp)
- 🔧修复youtube视频录制异常中断时多余文件不删除[@CoolZxp](https://github.com/CoolZxp)
- 🔧兼容低版本python[@CoolZxp](https://github.com/CoolZxp)
- 🔧斗鱼请求优化[@CoolZxp](https://github.com/CoolZxp)
- 🔧斗鱼适配移动端url[@CoolZxp](https://github.com/CoolZxp)
- 🔧斗鱼避免下播时可能的异常[@CoolZxp](https://github.com/CoolZxp)
- 🔧避免上传时由于操作文件权限不足导致后处理失败[@CoolZxp](https://github.com/CoolZxp)
- 🔧补充downloaded_processor toml配置[@Kataick](https://github.com/Kataick)
- 🔧删除多余日志输出[@Kataick](https://github.com/Kataick)
- 🔧让检测后能更快的开始下载[@CoolZxp](https://github.com/CoolZxp)
- 🔧修复快手录制问题[@CoolZxp](https://github.com/CoolZxp)
- 💡上传后封面自动删除[@CoolZxp](https://github.com/CoolZxp)
- 💡downloaded_processor增加返回参数(下播时间和视频列表)[@Kataick](https://github.com/Kataick)
- 💡stream-gears升级至0.1.19


## 0.4.27
- 更新时间：2023.07.29
- 🔧修复虎牙拉流403分段问题[@CoolZxp](https://github.com/CoolZxp)
- 🔧统一download.py的输出格式[@Kataick](https://github.com/Kataick)
- 🔧修复抖音弹幕分段与录制stop的问题[@CoolZxp](https://github.com/CoolZxp)
- 🔧调整直播流获取失败及下播延迟检测功能[@CoolZxp](https://github.com/CoolZxp)
- 🔧优化下载流程与下载日志逻辑以及下播检测延迟阈值[@CoolZxp](https://github.com/CoolZxp)
- 🔧虎牙画质修复[@CoolZxp](https://github.com/CoolZxp)
- 🔧调整封面下载逻辑[@CoolZxp](https://github.com/CoolZxp)
- 🔧调整批量检测功能[@CoolZxp](https://github.com/CoolZxp)
- 🔧优化youtube与twitch下载策略[@CoolZxp](https://github.com/CoolZxp)
- 💡添加斗鱼,虎牙,哔哩哔哩,抖音自选画质[@CoolZxp](https://github.com/CoolZxp)

## 0.4.26
- 更新时间：2023.07.27
- 🔧修复虎牙直播流下载的问题。 [@xxxxuanran](https://github.com/xxxxuanran)

## 0.4.25
- 更新时间：2023.07.27
- 💡新增NOW直播[@Kataick](https://github.com/Kataick)
- 💡新增映客直播[@Kataick](https://github.com/Kataick)
- 💡增加downloaded_processor功能，支持结束录制时执行指定Shell指令[@Kataick](https://github.com/Kataick)

## 0.4.24
- 🔧修复哔哩哔哩flv流403的问题。 [@xxxxuanran](https://github.com/xxxxuanran)
  
## 0.4.23
- 更新时间：2023.07.17
- 🔧preprocessor增加开播时返回主播名字和开播地址 [@Kataick](https://github.com/Kataick)
- 🔧修复当获取流失败后会触发获取流频繁的问题 [@Kataick](https://github.com/Kataick)
- 🔧优化设置大delay会出现漏录的问题 [@Kataick](https://github.com/Kataick)
- 🔧优化在config中读取值的代码写法 [@Kataick](https://github.com/Kataick)
- 🔧增加对yt-dlp的lazy_playlist功能支持 [@Kataick](https://github.com/Kataick)
- 🔧修复format为mp4时无法时间分段的问题 [@Kataick](https://github.com/Kataick)
- 🔧修复bilibili导致进程卡死问题(get_play_info) [@Kataick](https://github.com/Kataick)
- 🔧修复afreecaTV导致进程卡死问题 [@Kataick](https://github.com/Kataick)
- 🔧修复快手导致进程卡死问题 [@Kataick](https://github.com/Kataick)
- 🔧去除 quickjs 依赖。相对应的修改了 Readme 和 Douyu [@xxxxuanran](https://github.com/xxxxuanran)
- 🔧Bililive 兼容 `APEX分区。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧Kuaishou 新增 协议切换 和 CDN 优选。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧修正快手 HLS 流原画 [@xxxxuanran](https://github.com/xxxxuanran) 
- 🔧修复biliup-rs的参数绑定[@hguandl](https://github.com/hguandl)
- 💡增加由于地区限制导致无法下载指定区域直播间的提示。[@xxxxuanran](https://github.com/xxxxuanran)
- 💡增加对biliup-rs的支持(杜比音效、Hi-Res、转载、充电) [@Kataick](https://github.com/Kataick)
- 💡bili_web上传插件新增简介@功能 [@zzc10086](https://github.com/zzc10086)
- 💡增加抖音弹幕录制支持 [@KNaiFen](https://github.com/KNaiFen)

## 0.4.22
- 更新时间：2023.06.29
- 🔧优化虎牙错误提示和抖音代码与错误提示。[@Kataick](https://github.com/Kataick)
- 🔧优化获取直播流失败时增加等待重试。[@Kataick](https://github.com/Kataick)
- 🔧修复ffmpeg时长分段时弹幕文件不会跟着分段的问题、修复防止重复请求流的功能工作异常的问题。[@KNaiFen](https://github.com/KNaiFen)
- 🔧修正CHANGELOG更新日志、修正README.MD。[@KNaiFen](https://github.com/KNaiFen)
- 🔧弹幕报错记录增加文件名部分，方便排查BUG。[@KNaiFen](https://github.com/KNaiFen)
- 🔧yaml、toml配置文件注释修正，格式修正。[@KNaiFen](https://github.com/KNaiFen)
- 💡「BETA」增加未上传完录像时同一主播重新开播是否立刻开始录制功能。[@Kataick](https://github.com/Kataick)
- 💡「BETA」增加cn01的fmp4流获取真原画流功能。[@haha114514](https://github.com/haha114514)

## 0.4.21
- 更新时间：2023.06.11
- 🔧抖音增加获取错误时的提示并优化纯数字房间号的代码。[@Kataick](https://github.com/Kataick)
- 🔧修复虎牙与抖音关闭连接导致进程终止问题。[@Kataick](https://github.com/Kataick)
- 🔧同步yaml配置文件的更新到toml中。[@Kataick](https://github.com/Kataick)
- 🔧NICO标题获取从BS4改为正则，开播后仍然重复请求的BUG的修复。[@KNaiFen](https://github.com/KNaiFen)
- 🔧添加quickjs依赖。[@haha114514](https://github.com/haha114514)
- 💡新增NICO录播。[@KNaiFen](https://github.com/KNaiFen)
- 💡增加NICO用户配置文件模板。[@KNaiFen](https://github.com/KNaiFen)
- 💡增加Twitch的去广告开关（解决广告分段问题）[@KNaiFen](https://github.com/KNaiFen)
- 💡增加Twitch弹幕录播、修复斗鱼、虎牙的弹幕录制BUG并增加报错提示，修改了XML文件的删除部分，修改了部分代码的协程的调用，优化断流时频繁重复请求。[@KNaiFen](https://github.com/KNaiFen)

## 0.4.20
- 更新时间：2023.05.25
- 🔧修复抖音可能导致进程卡死问题。[@KkakaMann](https://github.com/KkakaMann)
- 🔧改正部分下载器的日志等级，避免刷屏。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧尝试修复斗鱼下载失败的问题，同时禁用主线路。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧修正快手日志提示，尝试规避风控。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧修正Windows下自动过滤删除文件由于占用权限问题，导致整体卡住的问题。[@haha114514](https://github.com/haha114514)

## 0.4.19
- 更新时间：2023.05.11
- 🔧修复新版本urllib3.connectionpool下xrange报错的问题。[@zclkkk](https://github.com/zclkkk)
- 🔧修复新版本urllib3 2下method_whitelist报错的问题。[@Weidows](https://github.com/Weidows)

## 0.4.18
- 更新时间：2023.04.21
- 🔧修复录制B站直播，自动上传标题里面的title为下播前的最后一个标题的bug（正确的应该是开播之后的第一个标题）。[@haha114514](https://github.com/haha114514)
- 🔧streamlink下载稳定与内存占用优化。[@haha114514](https://github.com/haha114514)
- 🔧修复多余弹幕文件自动过滤失效的问题。[@haha114514](https://github.com/haha114514)
- 🔧增加B站fmp4流的等待时间，因为有些主播开播到推流时间较慢。[@zclkkk](https://github.com/zclkkk)
- 💡B站直播优选CDN支持同时添加多个节点。[@haha114514](https://github.com/haha114514)
- 💡新增B站自定义fmp4流获取不到时，重新获取一遍flv直播流的API。[@haha114514](https://github.com/haha114514)
- 💡新增对快手平台的支持。[@xxxxuanran](https://github.com/xxxxuanran)

## 0.4.17
- 更新时间：2023.03.24
- 🔧修复不填B站自定义API就无法开始录制的问题。[@xxxxuanran](https://github.com/xxxxuanran)

## 0.4.16 ⚠️⚠️有重大问题，请勿使用该版本。
- 更新时间：2023.03.23
- 🔧修复B站自定义API不生效的问题。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧修复部分config示例的错误。[@haha114514](https://github.com/haha114514)

## 0.4.15
- 更新时间：2023.03.21
- 🔧修复上一版本关于b站下载部分的优化相关的问题。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧优化YouTube下载相关参数。[@haha114514](https://github.com/haha114514)

## 0.4.14
- 更新时间：2023.03.19
- 🔧回滚@xxxxuanran关于b站下载部分的优化。[@haha114514](https://github.com/haha114514)

## 0.4.13 ⚠️⚠️有重大问题，请勿使用该版本。
- 更新时间：2023.03.19
- 🔧优化部分下载逻辑，并将封面下载功能移动到download.py中，方便以后适配更多平台的直播间封面下载。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧修复配置文件错误。[@xxxxuanran](https://github.com/xxxxuanran)
- 🔧优化streamlink下载参数。[@haha114514](https://github.com/haha114514)
- 💡新增跳过斗鱼scdn，并增加了斗鱼与虎牙最新的CDN的支持。[@xxxxuanran](https://github.com/xxxxuanran)
- 💡新增指定YouTube视频下载时间范围区间的功能。[@haha114514](https://github.com/haha114514)
- ⚠️上一条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。

## 0.4.12
- 更新时间：2023.03.17
- 🔧修复优选CDN与直播流不生效的问题。[@haha114514](https://github.com/haha114514)
- 🔧优化streamlink下载参数。[@haha114514](https://github.com/haha114514)
- 🔧完善依赖列表,将最低的yt-dlp版本要求升级到2023.3.3，解决2022年版本已无法解析YouTube视频的问题。并且将streamlink最低要求版本升级到5.3.0，提升hls流录制稳定性。[@haha114514](https://github.com/haha114514)

## 0.4.11
- 更新时间：2023.03.07
- 🔧修复上一版本的封面上传问题。[@haha114514](https://github.com/haha114514)

## 0.4.10 ⚠️⚠️有重大问题，请勿使用该版本。
- 更新时间：2023.03.07
- 🔧修复上一版本的封面上传问题。[@haha114514](https://github.com/haha114514)
- 🔧优化上传过滤文件规则。[@haha114514](https://github.com/haha114514)
- 💡修改判断逻辑，支持cn-gotcha01 flv流的自选域名。[@haha114514](https://github.com/haha114514)
- 💡增加YouTube转载视频自动获取视频封面并用作投稿封面的功能。[@haha114514](https://github.com/haha114514)

## 0.4.9 ⚠️⚠️有重大问题，请勿使用该版本。
- 更新时间：2023.03.06
- 🔧biliup-rs上传器自动过滤xml文件，避免上传xml弹幕文件导致整个投稿转码失败的问题。[@haha114514](https://github.com/haha114514)
- 🔧修复自动获取封面不生效的问题[@haha114514](https://github.com/haha114514)

## 0.4.8
- 更新时间：2023.03.04
- 🔧在最后处理文件的时候，自动删除多余的xml弹幕文件，只保留有同样文件名视频的弹幕xml文件[@haha114514](https://github.com/haha114514)
- 🔧优化ffmpeg录制hls流的参数[@haha114514](https://github.com/haha114514)
- 💡新增streamlink+ffmpeg混合下载器选项[@haha114514](https://github.com/haha114514)
- 💡新增B站直播hls_fmp4流的获取（目前只有streamlink+ffmpeg混合模式才能稳定下载）[@haha114514](https://github.com/haha114514)
- ⚠️上两条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。

## 0.4.7 
- 更新时间：2023.02.28
- 🔧修复0.4.5的BUG并添加缺失的依赖[@haha114514](https://github.com/haha114514)

## 0.4.5 ⚠️⚠️有重大问题，请勿使用该版本。
- 更新时间：2023.02.28
- 💡新增斗鱼，虎牙，B站的弹幕录制功能，默认关闭，需要在config文件中开启，只支持FFMPEG（目前）[@KNaiFen](https://github.com/KNaiFen) （感谢：[THMonster/danmaku](https://github.com/THMonster/danmaku) ）
- 🔧修复了BILIBILI录制中OV05节点的BUG[@haha114514](https://github.com/haha114514)
- ⚠️由于为Config新增了弹幕录制的设置，如需使用相关功能请参考最新的config示例添加缺失的部分。
- 🔧优化代码[@ForgQi](https://github.com/ForgQi)

## 0.4.4 ⚠️⚠️本次修改了config内部分参数的名称，请需要使用的用户参考最新的config示例修改
-  更新时间：2023.02.20
- 💡统一了Config中关键词替换的关键词。 [@haha114514](https://github.com/haha114514)
- ⚠️⚠️请注意修改file_name与title和Description中关键词替换的部分。目前全部统一为streamer，title和url了。
- 💡新增cn-gotcha01和ov-gotcha05自选ip/节点的设置。 [@haha114514](https://github.com/haha114514)
- ⚠️上一条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。
- 🔧修复上一版本由于新增的哔哩哔哩直播自定义下载CDN导致报错的问题。 [@haha114514](https://github.com/haha114514)
- 🔧修复过多请求开播API导致IP被限制访问的问题。[@ForgQi](https://github.com/ForgQi)

## 0.4.3
-  更新时间：2023.02.15
- 💡为YouTube视频下载增加指定音视频编码的设置。 [@haha114514](https://github.com/haha114514)
- ⚠️上一条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。
- 🔧修复上一版本由于新增的哔哩哔哩直播自定义下载CDN导致报错的问题。 [@haha114514](https://github.com/haha114514)

## 0.4.2 ⚠️⚠️此版本存在重大BUG，导致很多情况下无法录制B站直播，请勿使用。
-  更新时间：2023.02.15
- 💡为YouTube视频下载增加指定封装格式，最大纵向分辨率，最大单视频大小的设置。 [@haha114514](https://github.com/haha114514)
- ⚠️上一条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。
- 🔧修复上一版本由于新增的哔哩哔哩登录Cookie导致报错的问题。 [@haha114514](https://github.com/haha114514)
- 🔧修复Twitch的Clips无法下载的问题。 [@haha114514](https://github.com/haha114514)
- 🔧为上一版本的B站Fallback机制启用开关。[@haha114514](https://github.com/haha114514)
- ⚠️上一条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。

## 0.4.1
-  更新时间：2023.02.13
- 💡增加Preprocessor功能，支持开始录制时执行指定Shell指令 [@haha114514](https://github.com/haha114514)
- 💡为上传标题与简介增加streamers变量 [@haha114514](https://github.com/haha114514)
- ⚠️上两条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。
- 🔧修复访问acfun过于频繁导致ip被拉黑之后报错卡住的问题 [@haha114514](https://github.com/haha114514)
- 🔧修复嵌入示例中延后发布时间的错误 [@stevenlele](https://github.com/setvenlele)
- 🔧修复twitch_cookie配置不生效问题 [@v2wy](https://github.com/v2wy)
- 🔧尝试为B站直播录制启用Fallback机制，当指定CDN反复无法下载之后，自动尝试另外的CDN [@xxxxuanran](https://github.com/xxxxuanran)
- 🔧增加Cookie登录B站功能，可用于下载付费直播与大航海专属直播 [@xxxxuanran](https://github.com/xxxxuanran)
- ⚠️上一条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。

## 0.4.0
-  更新时间：2023.02.10
- ⚠️修改cookie在配置文件中的位置 [@haha114514](https://github.com/haha114514)
- 🔧修复斗鱼直播间被关闭一直报错的问题 [@v2wy](https://github.com/v2wy)
- 🔧修改probe_version参数，增加两个常用的网页上传地址 [@FairyWorld](https://github.com/FairyWorld)

## 0.3.12
-  更新时间：2023.02.05
- 🔧为readme文档添加关于主要支持录制的直播平台的介绍以及删掉关于上传CDN描述中已经失效的节点 [@haha114514](https://github.com/haha114514)
- 🔧修复ffmpeg录制参数缺失.part后缀，导致录制出来的文件都没有.part后缀的问题 [@haha114514](https://github.com/haha114514)
- 🔧修复了ffmpeg录制情况下，按大小分段录制时，分段之后上一段的.part后缀不会被去掉的问题 [@haha114514](https://github.com/haha114514)
- 🔧完善config示例，增加postprocessor可参考用法的描述 [@haha114514](https://github.com/haha114514)
- ⚠️上一条由于为Config新增了一些设置，如需使用相关功能请参考最新的config示例添加缺失的部分。

## 0.3.11
-  更新时间：2023.02.02
- 🔧修复config.yaml示例中filename_prefix配置格式 [@FairyWorld](https://github.com/FairyWorld)
- 🔧添加config.toml示例中缺失的关于downloader的设置 [@haha114514](https://github.com/haha114514)
- 🔧修改postprocessor，避免出现指令有问题导致反复从头开始执行任务的问题 [@haha114514](https://github.com/haha114514)
- 🔧去掉自动替换文件名中空格为_字符的功能，避免和录播完毕自动改名冲突 [@haha114514](https://github.com/haha114514)
- 🔧修复由于上一版的修改导致stream-gears录制文件名重复出现分段覆盖的问题[@haha114514](https://github.com/haha114514)

## 0.3.10 ⚠️⚠️此版本存在stream-gears录制文件名重复导致覆盖上一段分段的问题，请勿使用
-  更新时间：2023.02.01
- 💡添加全局与单个主播自定义录播文件命名设置 [@haha114514](https://github.com/haha114514)
- ⚠️新增与主播自定义录播文件命名设置的两个参数，如需使用此功能，请老版本用户参考config的示例添加。[@haha114514](https://github.com/haha114514)
- 💡启用了文件名过滤特殊字符的功能，避免文件名中出现特殊字符，导致ffmpeg无法录制的问题。[@haha114514](https://github.com/haha114514)

## 0.3.9 
-  更新时间：2023.01.31
- 💡添加一个虎牙的CDN线路 [@ForgQi](https://github.com/ForgQi)
- 🔧虎牙无法正确获取房间标题的问题 [@luckycat0426](https://github.com/luckycat0426)
- 💡哔哩哔哩直播流协议.可选 stream（Flv）、hls [@xxxxuanran](https://github.com/xxxxuanran)
- 💡哔哩哔哩直播优选CDN [@xxxxuanran](https://github.com/xxxxuanran)
- 💡哔哩哔哩直播强制原画（仅限HLS流的 cn-gotcha01 CDN） [@xxxxuanran](https://github.com/xxxxuanran)
- 💡自定义哔哩哔哩直播API [@xxxxuanran](https://github.com/xxxxuanran)
- 💡Twitch自定义用户Cookie，作用是可以不让广告嵌入到视频流中 [@KNaiFen](https://github.com/KNaiFen)
