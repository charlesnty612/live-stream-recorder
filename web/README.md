# Live Stream Recorder · 前端

基于 [biliup](https://github.com/biliup/biliup) 的 Rust 录制后端二次开发，前端整体重写为 **Vue 3 + Vite + Naive UI**。

产品对外名称：**Live Stream Recorder**。

## 目录

```
biliup/
├── crates/            # Rust 后端：录制、平台解析、HTTP API、弹幕
├── web/               # 新前端（本目录）
├── out/               # 前端构建产物，rust-embed 会编进二进制
├── tauri-app/         # Tauri 桌面壳（进程内启动 biliup 服务）
├── editor-runtime/    # 独立编辑器内核，由 scripts/prepare-editor.mjs 打包，不参与 Web 前端构建
└── package.json       # 根脚本：dev/build 转发到 web/
```

## 开发

先启动后端（任选其一）：

```bash
# 已编译的二进制
biliup.exe server --auth -p 19159

# 或从源码
cargo run -p biliup-cli -- server --auth -p 19159
```

再启动前端：

```bash
npm --prefix web install
npm --prefix web run dev
```

打开 `http://localhost:5173`。Vite 会把 `/v1`、`/static` 代理到 `127.0.0.1:19159`，登录 Cookie 同源。

首次启动且没有 Web 用户时，登录页会自动切换为「创建管理员账号」。

## 构建

```bash
npm run build          # 输出到 out/，供 rust-embed 使用
```

打包桌面端需要 Rust 工具链（stable-x86_64-pc-windows-msvc）和 Visual Studio Build Tools 的 C++ 工作负载：

```bash
npm install          # 根依赖：esbuild / ajv / typegpu，用于生成 Rust 内嵌的编辑器运行时
npm run build        # prebuild 会先执行 scripts/prepare-editor.mjs
cd tauri-app && npm install && npm run tauri build
```

日常改 Rust 插件/后端时不要每次走 release（开了 LTO，单线程十几分钟）：

```bash
cargo check -p biliup-cli                  # 类型检查，最快
cargo build --profile fast -p biliup-cli   # 可运行的 fast 构建，保留优化但关 LTO
```

`fast` profile 定义在根 `Cargo.toml`：`lto = false`、`codegen-units = 16`、`incremental = true`。第一次会按该配置重编依赖，之后改代码只重编 `biliup` / `biliup-cli`。

发布用的 `release` profile 已改为 `lto = "thin"`、`codegen-units = 4`，比原来的 full LTO 快很多。修改 profile 后的第一次构建会因为指纹失效而全量重编一次，之后恢复正常的增量速度。

国内网络下建议先让 cargo 走 git CLI，否则拉取 `hua0512/rust-srec` 这个 git 依赖会超时：

```bash
export CARGO_NET_GIT_FETCH_WITH_CLI=true
cargo fetch
```

也可以直接运行 `scripts/build-desktop.ps1`，脚本会自动处理前端构建、依赖和打包。

产物：

```
tauri-app/src-tauri/target/release/bundle/nsis/LiveStreamRecorder_0.4.1_x64-setup.exe
tauri-app/src-tauri/target/release/bundle/msi/LiveStreamRecorder_0.4.1_x64_en-US.msi
```

桌面版默认不启用 Web 认证（`--auth` 关闭），`/v1/me` 返回 `auth_enabled: false`，界面显示「本机用户 / 本机模式」。部署成服务器版时加上 `--auth` 即走登录页。

## 首版功能

- 登录 / 首次初始化管理员，退出登录
- 直播间管理：添加（抖音/快手/B站/虎牙/斗鱼等）、编辑、删除、暂停/恢复监控
- 直播状态轮询：录制中 / 检测中 / 已暂停 / 未开播，实时码率
- 概览统计：监控总数、录制中、检测中、上传任务
- 录像库：按场次分页、搜索、主播筛选、场次详情、分段下载、在文件夹中定位
- 作品备份：抖音单条视频/图集/音频解析下载（仅本人或已授权内容），支持画质选择、任务进度、取消/重试
- 录制设置：保存目录、文件名前缀、分段大小/时长、碎片过滤阈值、检测间隔、下载器、FFmpeg 路径
- 抖音专用：画质（origin/uhd/hd/sd/ld）、FLV/HLS、真原画、双屏/连屏、弹幕开关

## 尚未接入

原 biliup WebUI 还包含直播预览、实时弹幕、切片工作台、压制、投稿、上传队列、Fleet 多机、用户权限等页面。首版聚焦抖音录制闭环，这些页面后续按需补。

## 品牌资源

`web/src/assets/` 下的 Logo、登录背景、空状态插图由 `mmx image generate` 生成：

```bash
mmx image generate --prompt "..." --width 1024 --height 1024 --out src/assets/icon-source.png
```

Tauri 图标由 `npx tauri icon web/src/assets/icon-source.png` 生成到 `tauri-app/src-tauri/icons/`。

## 与上游的关系

- 后端保留 biliup 的 MIT 许可与目录结构，录制、解析、API 逻辑不做改动，便于持续 merge 上游修复。
- 前端为独立实现，只依赖 `/v1/*` HTTP 契约。
- 使用路由为 hash 模式，因为 biliup 的静态托管没有 SPA fallback；后续如果改 Rust 的 `spa.rs`，可切换为 history 模式。
