#!/usr/bin/env bash
# 升级前 data/ 快照 / 预检 / 恢复入口 / 副本库演练说明。
# 所有子命令默认 DryRun（只打印将执行的动作），显式 -apply 才真正改动文件。
# 设计原则：不在生产库上直接演练；已发布迁移保持只读，任何结构变更走新增迁移。
set -euo pipefail

die() { echo "错误: $*" >&2; exit 1; }
usage() {
  cat <<'USAGE'
用法：bash scripts/db-maintenance.sh <子命令> [data-dir] [-apply]
  snapshot   [data-dir] [-apply]   升级前把 data/*.sqlite3* 复制到带时间戳的备份目录并生成 SHA-256 manifest
  preflight  [data-dir]            只读预检：列出库文件、迁移版本（若有 sqlite3）与高风险迁移清单
  restore    <snapshot-dir> [data-dir] [-apply]  校验 manifest 后从快照恢复
  rehearse                         打印副本库演练步骤（不执行任何破坏性操作）
USAGE
}

[[ $# -ge 1 ]] || { usage; exit 2; }
CMD="$1"; shift
DATA_DIR="data"
APPLY=0
SNAPSHOT_DIR=""
ARGS=()
for arg in "$@"; do
  case "$arg" in
    -apply) APPLY=1;;
    -h|--help) usage; exit 0;;
    *) ARGS+=("$arg");;
  esac
done

HIGH_RISK="  迁移 2  两表批量 UPDATE（tags 占位/覆写 file_size）——旧库空 tags 曾卡死升级
  迁移 3  DELETE FROM configuration ——会清理配置身份行，误操作可能丢管理员绑定
  迁移 7  RENAME TABLE / UPDATE 回填 / RENAME COLUMN ——就地改名，失败需靠快照回退"

case "$CMD" in
  rehearse)
    cat <<'EOF'
==> 副本库演练步骤（方案第 4 节）
  1. 停掉写入进程，对 data/ 执行一次 snapshot（带 -apply 生成真实快照）。
  2. 把 data/*.sqlite3* 复制到临时目录（副本库），绝不在生产库上演练。
  3. 在副本库上执行升级，观察 _sqlx_migrations 校验和与关键表数据。
  4. 若升级中断或数据异常：用 restore <snapshot-dir> <临时 data-dir> -apply 回退副本。
  5. 确认副本升级成功后，才对真实 data/ 执行升级；真实库全程不删历史迁移文件。
EOF
    exit 0
    ;;
  snapshot)
    [[ ${#ARGS[@]} -le 1 ]] || die "snapshot 最多接受一个 data-dir"
    [[ ${#ARGS[@]} -eq 1 ]] && DATA_DIR="${ARGS[0]}"
    [[ -d "$DATA_DIR" ]] || die "data 目录不存在: $DATA_DIR"
    stamp="$(date -u +%Y%m%dT%H%M%SZ)"
    backup_dir="${DATA_DIR}.snapshot-${stamp}"
    echo "==> 快照源: $DATA_DIR"
    echo "==> 快照目标: $backup_dir"
    if [[ $APPLY -ne 1 ]]; then
      echo "==> DryRun：未复制任何文件；加 -apply 才创建快照。"
      find "$DATA_DIR" -maxdepth 1 -type f -name '*.sqlite3*' -print
      exit 0
    fi
    mkdir -p "$backup_dir"
    manifest="${backup_dir}/SHA256SUMS"
    : > "$manifest"
    found=0
    while IFS= read -r -d '' f; do
      cp -p "$f" "${backup_dir}/"
      (cd "${backup_dir}" && sha256sum "$(basename "$f")" >> SHA256SUMS)
      found=$((found + 1))
    done < <(find "$DATA_DIR" -maxdepth 1 -type f -name '*.sqlite3*' -print0)
    echo "==> 已快照 $found 个文件；manifest: $manifest"
    ;;
  preflight)
    [[ ${#ARGS[@]} -le 1 ]] || die "preflight 最多接受一个 data-dir"
    [[ ${#ARGS[@]} -eq 1 ]] && DATA_DIR="${ARGS[0]}"
    [[ -d "$DATA_DIR" ]] || die "data 目录不存在: $DATA_DIR"
    echo "==> 预检目录: $DATA_DIR（只读，不修改任何文件）"
    find "$DATA_DIR" -maxdepth 1 -type f -name '*.sqlite3*' -printf '%f  %s bytes
' | sort
    echo "==> 高风险迁移清单（升级前应在副本库演练）:"
    echo "$HIGH_RISK"
    if command -v sqlite3 >/dev/null 2>&1; then
      for db in "$DATA_DIR"/*.sqlite3; do
        [[ -f "$db" ]] || continue
        echo "==> 迁移版本: $(basename "$db")"
        sqlite3 "$db" "SELECT version || ' ' || success FROM _sqlx_migrations ORDER BY version;" 2>/dev/null || echo "    （无 _sqlx_migrations 或 sqlite3 读取失败）"
      done
    else
      echo "==> 未安装 sqlite3：跳过迁移版本读取，请人工核对 _sqlx_migrations。"
    fi
    ;;
  restore)
    [[ ${#ARGS[@]} -ge 1 && ${#ARGS[@]} -le 2 ]] || die "restore 需要 <snapshot-dir> [data-dir]"
    SNAPSHOT_DIR="${ARGS[0]}"
    [[ ${#ARGS[@]} -eq 2 ]] && DATA_DIR="${ARGS[1]}"
    [[ -d "$SNAPSHOT_DIR" ]] || die "快照目录不存在: $SNAPSHOT_DIR"
    [[ -f "${SNAPSHOT_DIR}/SHA256SUMS" ]] || die "快照缺少 SHA256SUMS，拒绝恢复"
    echo "==> 校验快照 manifest: ${SNAPSHOT_DIR}/SHA256SUMS"
    (cd "$SNAPSHOT_DIR" && sha256sum -c SHA256SUMS) || die "快照校验失败，拒绝恢复"
    echo "==> 恢复目标: $DATA_DIR"
    if [[ $APPLY -ne 1 ]]; then
      echo "==> DryRun：未恢复任何文件；加 -apply 才执行恢复。"
      exit 0
    fi
    mkdir -p "$DATA_DIR"
    # BUG-10：覆写前把目标目录既有 sqlite3*（含残留 -wal/-shm）移入带时间戳的回滚备份，
    # 避免失败升级遗留的 WAL 在重启后重放到旧主库造成永久损坏。
    rollbackup="${DATA_DIR}.pre-restore-$(date -u +%Y%m%dT%H%M%SZ)"
    mkdir -p "$rollbackup"
    moved=0
    for f in "$DATA_DIR"/*.sqlite3*; do
      [[ -f "$f" ]] || continue
      mv "$f" "$rollbackup/"
      moved=$((moved + 1))
    done
    [[ $moved -gt 0 ]] && echo "==> 目标目录既有 $moved 个库文件已移入 $rollbackup"
    for f in "${SNAPSHOT_DIR}"/*.sqlite3*; do
      [[ -f "$f" ]] || continue
      case "$(basename "$f")" in SHA256SUMS) continue;; esac
      cp -p "$f" "${DATA_DIR}/"
      echo "==> 已恢复: $(basename "$f")"
    done
    ;;
  *)
    usage; exit 2;;
esac
