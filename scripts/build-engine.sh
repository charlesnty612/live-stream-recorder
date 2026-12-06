#!/usr/bin/env bash
# 本地与 CI 共用的录播引擎构建脚本。
# 产出 engine-windows-x64.exe 与 engine-windows-x64.exe.sha256（位于仓库根）。
# 在仓库根运行，或在任意目录以 bash <repo>/scripts/build-engine.sh 运行。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
echo "[engine-build] repo root: $ROOT"

# --- 0. 前置：生成链所需的 tracked 文件必须存在（缺则 fail-closed） ---
for f in package.json package-lock.json web/package.json web/package-lock.json \
         public/editor-fonts/DMSans-Variable.woff2 \
         public/editor-fonts/DMMono-Regular.woff2 \
         public/editor-fonts/DMMono-Medium.woff2; do
  [ -f "$f" ] || { echo "[engine-build] ERROR: missing required file: $f" >&2; exit 1; }
done

# --- 1. 安装依赖（根 + web，与现有工作流一致；根 build 不装 web 依赖） ---
npm ci
npm ci --prefix web

# --- 2. 在工作树内用自身源码生成前端产物（禁止从主目录复制） ---
# npm run build 自动触发 prebuild -> prepare:editor（package.json:10），
# 生成 editor-runtime/core/timeline/builtin-modules.ts、public/editor-workers/denoise.js、
# resources/editor/export-runtime.js；随后 vite build 生成仓库根 out/。
npm run build
for f in out/index.html resources/editor/export-runtime.js \
         public/editor-workers/denoise.js editor-runtime/core/timeline/builtin-modules.ts; do
  [ -f "$f" ] || { echo "[engine-build] ERROR: generated artifact missing: $f" >&2; exit 1; }
done

# --- 3. 字体 ---
# 编译期嵌入的字体是 public/editor-fonts/*.woff2（已 tracked，第 0 步校验存在）。
# crates/biliup-cli/assets/render-tools/fonts 下的 NotoSansSC/NotoEmoji 只在运行时
# 由 tools.rs 读取，不以 include_bytes!/include_dir! 嵌入，故编译 exe 不需要取回。
# 守卫：若源码改为编译期嵌入渲染字体，则必须按固定 SHA-256 取回，否则停手。
if grep -r -n -E 'include_(bytes|dir)!.*render-tools/fonts' crates/ 2>/dev/null; then
  echo "[engine-build] ERROR: render fonts became compile-time embedded; fetch+verify them before building" >&2
  exit 1
fi
echo "[engine-build] render fonts are runtime-only; no fetch needed for the standalone exe"

# --- 3.5 预取 Rust 依赖（全新环境上 registry/src 与 git/checkouts 还不存在，先 fetch 再算裁剪前缀） ---
cargo fetch --locked

# --- 4. 动态计算三类裁剪前缀（registry 根 + git checkouts + 8.3 短路径） ---
CARGO_HOME_EFF="${CARGO_HOME:-$HOME/.cargo}"
AWS_SRC="$(find "$CARGO_HOME_EFF/registry/src" -maxdepth 2 -type d -name 'aws-lc-sys-*' 2>/dev/null | head -n1)"
[ -n "$AWS_SRC" ] || { echo "[engine-build] ERROR: aws-lc-sys source not found; cannot compute trim prefix" >&2; exit 1; }
REG_SRC="$(dirname "$AWS_SRC")"
GITCO_SRC="$CARGO_HOME_EFF/git/checkouts"
[ -d "$GITCO_SRC" ] || { echo "[engine-build] ERROR: git checkouts dir not found: $GITCO_SRC" >&2; exit 1; }

# 长路径（cygpath -w）给 Rust remap 与 MSVC /d1trimfile
REG_LONG="$(cygpath -w "$REG_SRC" 2>/dev/null || printf '%s' "$REG_SRC")"
GITCO_LONG="$(cygpath -w "$GITCO_SRC" 2>/dev/null || printf '%s' "$GITCO_SRC")"
# 8.3 短路径（cygpath -d）给 MSVC /d1trimfile：UTF-16LE 里的 __FILE__ 是 8.3 短路径形式，
# 长路径前缀匹配不到，所以短路径前缀也要裁。
REG_SHORT="$(cygpath -d "$REG_SRC" 2>/dev/null || printf '%s' "$REG_SRC")"
GITCO_SHORT="$(cygpath -d "$GITCO_SRC" 2>/dev/null || printf '%s' "$GITCO_SRC")"
echo "[engine-build] REG_LONG=$REG_LONG"
echo "[engine-build] GITCO_LONG=$GITCO_LONG"
echo "[engine-build] REG_SHORT=$REG_SHORT"
echo "[engine-build] GITCO_SHORT=$GITCO_SHORT"
# 若短路径退化成含空格的长路径，就不注入该条（避免 CFLAGS 被空白切碎）
has_space() { case "$1" in *" "*) return 0;; *) return 1;; esac; }

# --- 5. 编译期注入路径裁剪标志 ---
# MSVC 的 /d1trimfile 给 C 编译器（aws-lc-sys 的 __FILE__）：长路径与 8.3 短路径都要裁。
# rustc 的 --remap-path-prefix 给 Rust 代码（rust-srec 等 git 依赖的 file!()）：长路径。
# 注意 RUSTFLAGS 由 cargo 按空白切分，只放无空格路径；工作树路径含空格，不塞进来。
TRIM="/d1trimfile:${REG_LONG}\\ /d1trimfile:${GITCO_LONG}\\"
if ! has_space "$REG_SHORT" && [ "$REG_SHORT" != "$REG_LONG" ]; then TRIM="$TRIM /d1trimfile:${REG_SHORT}\\"; fi
if ! has_space "$GITCO_SHORT" && [ "$GITCO_SHORT" != "$GITCO_LONG" ]; then TRIM="$TRIM /d1trimfile:${GITCO_SHORT}\\"; fi
export CFLAGS="${CFLAGS:+$CFLAGS }$TRIM"
export CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }$TRIM"
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }--remap-path-prefix=${REG_LONG}=registry --remap-path-prefix=${GITCO_LONG}=gitcheckouts"
echo "[engine-build] CFLAGS=$CFLAGS"
echo "[engine-build] RUSTFLAGS=$RUSTFLAGS"

TARGET=x86_64-pc-windows-msvc
rustup target add "$TARGET" 2>/dev/null || true

# --- 6. 编译（不改 profile / 不 strip / 不加 LTO，沿用 Cargo.toml 既有设置） ---
cargo build --release --locked --target "$TARGET" --bin biliup
BIN="target/$TARGET/release/biliup.exe"
[ -f "$BIN" ] || { echo "[engine-build] ERROR: binary not found: $BIN" >&2; exit 1; }
cp "$BIN" engine-windows-x64.exe

# --- 7. 禁止项扫描（UTF-8 + UTF-16LE 双计，计数必须为 0） ---
node scripts/scan-engine-forbidden.mjs engine-windows-x64.exe

# --- 8. 写 SHA-256 ---
sha256sum engine-windows-x64.exe > engine-windows-x64.exe.sha256
cat engine-windows-x64.exe.sha256
echo "[engine-build] DONE: engine-windows-x64.exe ($(stat -c %s engine-windows-x64.exe) bytes)"
