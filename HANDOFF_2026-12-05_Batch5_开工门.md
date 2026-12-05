# Batch 5 开工门（2026-12-05 补记）

> 与 Batch 4 同例：本文件在实施后补写留痕。Batch 5 是 16 项跨 20 文件的收尾批次，方法论要求
> 非一次性小任务动手前写清范围与 DoD，故补记，本文定义的边界对最终验收有效。

- 批次：Batch 5（BUG-19~23、BUG-40~46、BUG-60~63，共 16 项）
- 基准 HEAD：22b33cf（Batch 0~4 已提交）
- 对应方案：`live-stream-recorder-fix-plan-20261204.md` 第四节 Batch 5
- 对应缺陷清单：`live-stream-recorder-bug-report-20261204.md`

## 一、做什么

按方案 Batch 5 逐项处理 16 项：前后端契约对齐（BUG-19/20/21/44）、登录与鉴权缓存及错误透传
（BUG-22/23/45）、定时器泄漏与竞态/防重入（BUG-40~43/46）、P3 收尾（BUG-60~63）。
每项实施后核实前提是否真的成立；前提不成立的如实记录，不做投机修复。

## 二、不做什么（+理由 +归属）

- 不 push：沿用全程约定，合入方式由用户决定。
- BUG-61 不做投机修复：方案要求 `downloader.rs::rolling()` 改用 `spawn_blocking`，前提是它会在
  单线程 runtime 下被调用。全仓核实结果是 `new_current_thread` 只出现在
  `crates/biliup/src/downloader/live/twitch.rs` 的测试与 `crates/stream-gears/src/lib.rs:491`
  （Python 上传绑定，不调 `rolling`），`block_in_place` 位于
  `crates/biliup-cli/src/server/core/downloader.rs:379`，生产路径没有单线程 runtime 调用链。
  在这种前提下改 `spawn_blocking` 不仅无收益，还会让原本 `block_in_place` 的语义变模糊。
  归属：若将来出现单线程 runtime 承载该 actor 的证据，再按新前提重评。
- 不做真机桌面 E2E：本机无真实直播流与完整 Sidecar 运行环境，方案验收门禁第 5 条
  「真机冒烟验收」不在本批 DoD 内（归属：用户真机阶段）。
- BUG-19 不放宽 `/static/` 的整段前缀：只放行「单段文件名 + 扩展名落在
  `router::ALLOWED_MEDIA_EXTENSIONS`」的路径，不接受方案字面的「放行 /static/」。

## 三、完成定义 DoD（可验证）

1. `cargo check -p biliup-cli --locked --tests` 通过（后端改了 app.rs、douyu_keeper.rs、
   uploader.rs、clips/export.rs）。
2. `cargo test -p biliup-cli --locked --lib` 跑完并记录失败集合；对照基线既有失败（`external_emoji_font_*` ×2）
   与已定性的负载敏感 flaky，不以「全绿」为绝对前提，但须如实标注。
3. `cargo test --workspace --locked` 跑一次，覆盖各 crate 的集成目标。
4. `npm --prefix web run typecheck` 无错；`node web/tests/frontend-behavior.test.cjs` 全 PASS；
   `node --test npm/tests/*.test.cjs` 无 regression。
5. `node scripts/gates.mjs --full` 14/14。
6. 契约类缺陷（BUG-19 票据、BUG-20 接口字段、BUG-21 事件载荷）要有能红的验证，不接受「读代码觉得对」。
7. CHANGELOG 与 HANDOFF 有条目；声称与实测分离。

## 四、停止规则

- 同一缺陷形状连续两次修不掉，停下复盘前提而不是继续加补丁。
- 测试数字与基线对照出现新的失败集合时，先定性（基线既有 / 负载 flaky / 本批回归）再继续。
- 前提被证伪的项（BUG-61）记录后不再尝试；不做「顺手」改造。