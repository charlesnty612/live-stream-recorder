# Batch 4 开工门（2026-12-05 补记）

> 本文件在三个实施 worker 已启动后补写，用于明确范围、DoD 与停止规则。方法论要求非一次性小任务动手前写清开工门；Batch 4 是 13 项跨约 18 文件的大批次，故补记并留痕。worker 启动早于本文，但本文定义的边界对最终验收有效。

- 批次：Batch 4（BUG-34~37、BUG-51~59，共 13 项）
- 基准 HEAD：09c8a1e（Batch 0~3 已提交）
- 实施分工（文件所有权互不重叠）：
  - worker A：BUG-34/35（SSRF）→ auto_clip.rs、auto_clip/settings.rs、auto_clip/model.rs、mosaic_frame.rs（+必要时 public_http.rs）
  - worker B：BUG-51~57（核心 crates 健壮性）→ monitor.rs、common/download.rs、sync_downloader.rs、streamlink.rs、common/upload.rs、core/live.rs、cover_downloader.rs、cos.rs、kodo.rs、general.rs、youtube.rs
  - worker C：BUG-36/37/58/59（锁/事务/并发）→ retention.rs、editor/export/jobs.rs、editor/analysis/mod.rs、editor/export/browser.rs、workbench/store.rs、fleet/controller.rs

## 一、做什么
按修复方案 Batch 4 逐项修 13 项缺陷：SSRF 收口（BUG-34/35）、锁饥饿与进程隔离（BUG-36/37）、核心监控/下载/上传健壮性（BUG-51~57）、Workbench 事务与 Fleet 抗 DoS（BUG-58/59）。每项配 Rust 回归测试，核心安全项做反向突变验证，收尾留痕提交。

## 二、不做什么（+理由 +归属批次）
- 不 push：沿用全程约定，合入方式由用户决定。
- 不做真机桌面 E2E：无 biliup 二进制与真实直播流，无法做启动→录制→导出的真实链路（理由同前批；归属：用户真机冒烟阶段）。
- BUG-37 的 Windows JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE 不计入本机可实测 DoD：本机为 Windows 但无 Windows API crate 依赖实战；若引入新 crate 需更新 Cargo.lock 并交叉验证，超出本批范围。本机只验证 Unix process_group(0)+killpg 与 Drop 回收路径（若代码用 cfg 平台分支）或源码级审查；Windows 分支标注「未实测」（归属：后续批次或真机）。
- BUG-36 是否做引用表重构视当前代码结构定：若数据库已有引用表（editor_exports/session 关联）可低风险改为「I/O 前释放读锁」，则做；若需要新建引用表且涉及迁移，则只做 try_write() 止血并把引用表重构记为「未实施 + 残留风险」（归属：后续批次）。验收时以 HANDOFF 实际落地为准，不预设。
- BUG-55 封面同步转码的完整重构：仅做 spawn_blocking + 体积上限 + scheme 校验；User-Agent 修正按最小改动处理，不做下载器整体重写（归属：后续批次）。

## 三、完成定义 DoD（可验证）
1. cargo check --workspace --locked 通过（必须 workspace 级：BUG-56/57 改的是 crates/biliup，单跑 -p biliup-cli 查不到）。
2. cargo test -p biliup-cli --locked --lib 各批 filter 相关测试全绿；新增测试逐项可跑。
3. 核心安全项（BUG-34/35 SSRF、BUG-58 事务、BUG-56 panic）反向突变：改回缺陷版测试变红、恢复变绿；无法突变的标源码级审查。
4. node scripts/gates.mjs --full 14/14；npm --prefix web run typecheck；node scripts/build-miniapp.mjs（本批未改前端/MiniApp 时为形式验证）。
5. cargo test --workspace --locked 跑完并记录失败集合；考虑到基线本身 red（external_emoji ×2）与已观测的负载敏感 flaky，不以「全绿」为绝对前提，但须如实对照基线并标注。
6. CHANGELOG + HANDOFF 有条目；声称与实测分离。
7. 收尾第一步先跑 workspace check（见 DoD 1），再谈测试；worker 不跑 cargo，主会话独自承担编译验证。

## 四、停止规则
- workspace check 失败且排查超过合理范围（如跨 crate API 断裂需大重构）→ 停手报告。
- 核心安全项反向突变无法判别 → 该项标「未验证」而非声称已修。
- 某项前提经读码证伪 → 判「未实施」并记录，不强行改。
- 遇到需用户裁定的跨端契约分叉（如 BUG-36 引用表迁移）→ 按「不做什么」止血并归属后续批次，不等待用户（个人自用工具尺度）。

## 五、验证顺序（收尾）
1. git status --short 确认三组 worker 实际改动文件，核对无越界。
2. cargo check --workspace --locked（先编译，尤其 crates/biliup）。
3. 聚焦测试 → 反向突变 → 门禁 → 全量 workspace 对照 → 留痕提交。
