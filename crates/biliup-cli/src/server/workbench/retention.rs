//! 分段文件的生命周期：被引用就推迟删除、定时清理、磁盘水位兜底。
//!
//! - 删除点（后处理 `rm`、边录边传投稿后删临时文件、过滤删除小文件）都经过 [`remove`]：分段被引用
//!   （`pin_count > 0`）、所属场次在 `retain_until` 之前，或调用方要求再保留一段时间（「投稿后保留
//!   录像」）时，不立即删，把分段标成 `pending_delete`，文件原样留在盘上；
//! - [`spawn_sweeper`] 每分钟删掉到期且没人引用的 `pending_delete` 分段，并在录像所在磁盘的可用空间
//!   低于 `min_free_space` 时，按「没被引用的最旧 → 被引用的最旧」删已录完的分段；
//! - [`pin`] / [`unpin`]：给标记、切片等按场次时间区间登记引用，换算成分段的 `pin_count`；
//! - [`moved`]：后处理 `mv` 之后，关键帧索引跟着搬，分段的路径跟着改。
//!
//! 不在 `segments` 里的文件（工作台不支持的容器、升级前录的旧文件）一律按原来的方式立即删，
//! 清理任务和水位兜底也只处理有 `segments` 记录的文件。

use super::recorder::now_ms;
use super::{index, segment_path};
use crate::server::config::Config;
use crate::server::core::download_manager::DownloadManager;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use serde::{Deserialize, Serialize};
use sqlx::{Executor, Sqlite, SqliteConnection};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// 清理任务的间隔。
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// 磁盘可用空间查询失败的累计记录（M26）：`enforce_free_space` 每轮失败都记
/// 在这里，供 `GET /v1/system-stats` 亮出来；查询恢复后清零。
/// 只记“连续失败”的轮数，不记单次抖动。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskProbeFailure {
    /// 查询失败的目录。
    pub dir: String,
    /// 最近一次失败的原因。
    pub error: String,
    /// 连续失败的轮数（每轮每目录最多计一次）。
    pub consecutive_failures: u32,
    /// 最近一次失败的 Unix 毫秒。
    pub last_failed_at_ms: i64,
}

static DISK_PROBE_FAILURES: LazyLock<std::sync::RwLock<HashMap<PathBuf, DiskProbeFailure>>> =
    LazyLock::new(|| std::sync::RwLock::new(HashMap::new()));

/// 最近一轮水位检查里查询失败的目录（M26）：连续失败时前端据此亮出
/// “水位保护已失效”提示，而不是只在 debug 日志里躺着。
pub fn disk_probe_failures() -> Vec<DiskProbeFailure> {
    DISK_PROBE_FAILURES
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .values()
        .cloned()
        .collect()
}

fn record_disk_probe_failure(dir: &Path, error: &io::Error) {
    let mut failures = DISK_PROBE_FAILURES
        .write()
        .unwrap_or_else(|error| error.into_inner());
    let entry = failures
        .entry(dir.to_path_buf())
        .or_insert_with(|| DiskProbeFailure {
            dir: dir.display().to_string(),
            error: error.to_string(),
            consecutive_failures: 0,
            last_failed_at_ms: 0,
        });
    entry.error = error.to_string();
    entry.consecutive_failures += 1;
    entry.last_failed_at_ms = now_ms();
}

fn clear_disk_probe_failure(dir: &Path) {
    DISK_PROBE_FAILURES
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .remove(dir);
}

/// 因磁盘水位被暂停录制的房间 id（I5）：空间恢复后自动恢复。
/// 清理任务是唯一写入方，`GET /v1/system-stats` 只读。
static WATERMARK_PAUSED: LazyLock<std::sync::RwLock<HashSet<i64>>> =
    LazyLock::new(|| std::sync::RwLock::new(HashSet::new()));

/// 当前因磁盘水位被暂停录制的房间 id。
pub fn watermark_paused_rooms() -> Vec<i64> {
    WATERMARK_PAUSED
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .copied()
        .collect()
}

fn set_watermark_paused(ids: &HashSet<i64>) {
    *WATERMARK_PAUSED
        .write()
        .unwrap_or_else(|error| error.into_inner()) = ids.clone();
}

const HOUR_MS: i64 = 3_600_000;

/// Serialize cleanup's file operations with creation of media references and
/// retention changes. Pins cannot protect files selected by an earlier query.
pub(crate) static MEDIA_LIFECYCLE: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// Persist native processing inputs in the same transaction as the segment's
/// new path. Flatten earlier processing results so retries and multi-step
/// chains keep their original inputs without changing user hook arguments.
pub(crate) async fn record_processed_sources(
    conn: &mut SqliteConnection,
    output: &Path,
    sources: &[PathBuf],
) -> sqlx::Result<()> {
    let output = path_string(output);
    for source in sources {
        // Masking has its own immediate disposal of quarantined raw footage.
        if crate::server::common::processing::masking::is_unmasked(source) {
            continue;
        }
        let source = path_string(source);
        if source == output {
            continue;
        }
        sqlx::query(
            "INSERT OR IGNORE INTO processed_video_sources(output_path, source_path)
             SELECT ?1, source_path FROM processed_video_sources
             WHERE output_path = ?2 AND source_path != ?1",
        )
        .bind(&output)
        .bind(&source)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT OR IGNORE INTO processed_video_sources(output_path, source_path) VALUES (?, ?)",
        )
        .bind(&output)
        .bind(&source)
        .execute(&mut *conn)
        .await?;
        sqlx::query("DELETE FROM processed_video_sources WHERE output_path = ?")
            .bind(&source)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Called only after the output passes retention/reference checks. Missing
/// inputs are harmless (e.g. an interrupted previous cleanup); other failures
/// preserve the ownership records so cleanup can be retried.
async fn remove_processed_sources(pool: &ConnectionPool, output: &Path) -> io::Result<()> {
    let output = path_string(output);
    let sources: Vec<String> = sqlx::query_scalar(
        "SELECT source_path FROM processed_video_sources WHERE output_path = ? ORDER BY source_path",
    )
    .bind(&output)
    .fetch_all(pool)
    .await
    .map_err(io::Error::other)?;
    for source in sources {
        let shared: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM processed_video_sources WHERE source_path = ?1 AND output_path != ?2)
                OR EXISTS(SELECT 1 FROM editor_sources r JOIN segments g ON g.id=r.segment_id WHERE g.path=?1)",
        )
        .bind(&source).bind(&output).fetch_one(pool).await.map_err(io::Error::other)?;
        if shared {
            continue;
        }
        info!(path = %source, "清理分段处理的原片或中间文件");
        match tokio::fs::remove_file(&source).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        remove_index(Path::new(&source));
    }
    sqlx::query("DELETE FROM processed_video_sources WHERE output_path = ?")
        .bind(&output)
        .execute(pool)
        .await
        .map_err(io::Error::other)?;
    Ok(())
}

/// 删除点要用到的上下文：数据库，以及删之前还要保留多久。
#[derive(Debug, Clone)]
pub struct Retention {
    pub pool: ConnectionPool,
    /// 大于 0 时分段一律先标 `pending_delete`，到期后由清理任务删除（「投稿后保留录像」）。
    pub keep_for_ms: i64,
}

impl Retention {
    /// 过滤删除之类不算「投稿后」的删除点：只看引用与场次保留期。
    pub fn without_delay(pool: ConnectionPool) -> Self {
        Self {
            pool,
            keep_for_ms: 0,
        }
    }

    /// 按配置里的 `retention_hours` 保留。
    pub fn after_upload(pool: ConnectionPool, config: &Config) -> Self {
        Self {
            pool,
            keep_for_ms: hours_to_ms(config.retention_hours),
        }
    }
}

fn hours_to_ms(hours: u64) -> i64 {
    i64::try_from(hours)
        .unwrap_or(i64::MAX)
        .saturating_mul(HOUR_MS)
}

/// [`remove`] 对每个路径的处理结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposal {
    /// 分段文件已删，行标 `deleted`。
    Deleted,
    /// 留在盘上等清理任务：分段行标 `pending_delete`，或是这样一个分段的弹幕文件。
    Deferred,
    /// 不是工作台记录的分段，按原来的方式删了。
    Untracked,
}

#[derive(Debug, sqlx::FromRow)]
struct Tracked {
    id: i64,
    danmaku_path: Option<String>,
    pin_count: i64,
    rendering: bool,
    editing: bool,
    retain_until: Option<i64>,
}

async fn tracked(pool: &ConnectionPool, path: &Path) -> sqlx::Result<Option<Tracked>> {
    sqlx::query_as(
        "SELECT g.id, g.danmaku_path, g.pin_count,
                MAX(COALESCE(s.retain_until, 0), COALESCE((
                    SELECT MAX(gs.retain_until)
                    FROM session_group_members gm JOIN stream_sessions gs ON gs.id = gm.group_session_id
                    WHERE gm.source_session_id = s.id), 0)) AS retain_until,
                EXISTS (SELECT 1 FROM render_sources r JOIN render_jobs j ON j.id = r.job_id
                        WHERE r.segment_id = g.id AND j.state IN ('queued','running')) AS rendering,
                EXISTS (SELECT 1 FROM editor_sources r JOIN segments e ON e.id=r.segment_id
                        WHERE e.path=g.path) AS editing
         FROM segments g JOIN stream_sessions s ON s.id = g.session_id
         WHERE g.path = ? AND g.state IN ('recording', 'finished', 'missing', 'pending_delete')
         ORDER BY g.id DESC LIMIT 1",
    )
    .bind(path_string(path))
    .fetch_optional(pool)
    .await
}

/// 删除点：删掉 `paths`（视频与弹幕文件混在一起，与后处理拿到的列表相同）。
///
/// 工作台记录的分段在被引用、场次保留期内或 `keep_for_ms > 0` 时推迟删除，同一批里它的弹幕文件
/// 跟着留下；其余的立即删，分段行标 `deleted`，关键帧索引一起删。数据库出错时停止删除，避免
/// 无法确认引用或保留期时丢失源录像。
/// 删文件出错时返回错误，与原来的 `rm` 一样停在出错的那个文件。
pub async fn remove(retention: &Retention, paths: &[&Path]) -> io::Result<Vec<Disposal>> {
    let _lifecycle = MEDIA_LIFECYCLE.write().await;
    let now = now_ms();
    let mut outcome: Vec<Option<Disposal>> = vec![None; paths.len()];
    let mut kept_danmaku: Vec<PathBuf> = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        let segment = tracked(&retention.pool, path).await.map_err(|e| {
            warn!(path = %path.display(), error = %e, "查询分段记录失败，保留文件并停止删除");
            io::Error::other(e)
        })?;
        let Some(segment) = segment else {
            continue;
        };
        let referenced = segment.rendering
            || segment.editing
            || segment.pin_count > 0
            || segment.retain_until.is_some_and(|t| t > now);
        if referenced || retention.keep_for_ms > 0 {
            let danmaku = danmaku_in_batch(path, segment.danmaku_path.as_deref(), paths);
            defer(
                &retention.pool,
                segment.id,
                retention.keep_for_ms,
                now,
                danmaku.as_deref(),
            )
            .await
            .map_err(|e| {
                warn!(path = %path.display(), error = %e, "标记推迟删除失败，保留文件并停止删除");
                io::Error::other(e)
            })?;
            info!(
                path = %path.display(),
                referenced,
                keep_hours = retention.keep_for_ms / HOUR_MS,
                "分段被引用或在保留期内，暂不删除，到期后由清理任务删除"
            );
            outcome[i] = Some(Disposal::Deferred);
            kept_danmaku.extend(danmaku);
            continue;
        }
        if let Err(error) = async {
            remove_processed_sources(&retention.pool, path).await?;
            delete_video(path).await
        }
        .await
        {
            // A locked source must not leave a successful upload permanently
            // uncollected. Retry the whole group through the normal sweeper.
            let danmaku = danmaku_in_batch(path, segment.danmaku_path.as_deref(), paths);
            defer(&retention.pool, segment.id, 0, now, danmaku.as_deref())
                .await
                .map_err(io::Error::other)?;
            return Err(error);
        }
        if let Err(e) = set_deleted(&retention.pool, segment.id).await {
            warn!(path = %path.display(), error = %e, "分段已删除，但更新分段状态失败");
        }
        outcome[i] = Some(Disposal::Deleted);
    }
    for (i, path) in paths.iter().enumerate() {
        if outcome[i].is_some() {
            continue;
        }
        if kept_danmaku.iter().any(|kept| kept == path) {
            outcome[i] = Some(Disposal::Deferred);
            continue;
        }
        remove_processed_sources(&retention.pool, path).await?;
        delete_video(path).await?;
        outcome[i] = Some(Disposal::Untracked);
    }
    Ok(outcome.into_iter().flatten().collect())
}

/// 同一批里属于这个分段的弹幕文件：分段记下的弹幕路径，或同名 `.xml`。
fn danmaku_in_batch(video: &Path, recorded: Option<&str>, paths: &[&Path]) -> Option<PathBuf> {
    let sibling = video.with_extension("xml");
    paths
        .iter()
        .find(|p| {
            **p != video
                && (recorded.is_some_and(|r| segment_path(Path::new(r)) == segment_path(p))
                    || **p == sibling)
        })
        .map(|p| p.to_path_buf())
}

async fn defer(
    pool: &ConnectionPool,
    id: i64,
    keep_for_ms: i64,
    now: i64,
    danmaku: Option<&Path>,
) -> sqlx::Result<()> {
    let delete_after = (keep_for_ms > 0).then(|| now.saturating_add(keep_for_ms));
    sqlx::query(
        "UPDATE segments SET state = 'pending_delete',
             delete_after = CASE WHEN ?1 IS NULL THEN delete_after
                                 ELSE MAX(COALESCE(delete_after, 0), ?1) END,
             danmaku_path = COALESCE(danmaku_path, ?2)
         WHERE id = ?3",
    )
    .bind(delete_after)
    .bind(danmaku.map(path_string))
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_deleted(pool: &ConnectionPool, id: i64) -> sqlx::Result<()> {
    set_state(pool, id, "deleted").await
}

async fn set_state(pool: &ConnectionPool, id: i64, state: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE segments SET state = ? WHERE id = ?")
        .bind(state)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// 删视频（或弹幕）文件并删掉它的关键帧索引缓存。
async fn delete_video(path: &Path) -> io::Result<()> {
    info!("删除 - Removing: {}", path.display());
    tokio::fs::remove_file(path).await?;
    remove_index(path);
    Ok(())
}

/// 删 `video` 的关键帧索引缓存。索引任务还在边写边建时不删：它关段时还会再存一次，删了会留下
/// 孤儿缓存；这种分段由录制器在索引任务处理完之后删（过滤删除的分段关段时带 `discard`）。
fn remove_index(video: &Path) {
    if !index::live::is_live(video) {
        index::remove(video);
    }
}

/// 后处理 `mv` 把 `from` 搬到了 `to`：关键帧索引换成新路径对应的缓存（搬不过去就删掉，用到时重建）；
/// 给了数据库时，分段的 `path` / `index_path`，或记着这个弹幕文件的分段的 `danmaku_path` 跟着改。
pub async fn moved(pool: Option<&ConnectionPool>, from: &Path, to: &Path) {
    // 后处理只在录制任务结束后执行，这时不该还有索引任务在写；万一有，不去抢它的缓存
    let index_moved = !index::live::is_live(from)
        && match index::rename(from, to) {
            Ok(moved) => moved,
            Err(e) => {
                debug!(error = %e, "关键帧索引没能跟着搬，删掉，用到时重建");
                index::remove(from);
                false
            }
        };
    let Some(pool) = pool else {
        return;
    };
    let to_index = index::index_path(to);
    if let Err(e) = update_moved(pool, from, to, index_moved.then_some(&to_index)).await {
        warn!(from = %from.display(), to = %to.display(), error = %e, "文件已移动，但更新分段路径失败");
    }
}

async fn update_moved(
    pool: &ConnectionPool,
    from: &Path,
    to: &Path,
    index: Option<&PathBuf>,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE segments SET path = ?, index_path = ? WHERE path = ? AND state != 'deleted'",
    )
    .bind(path_string(to))
    .bind(index.map(|p| path_string(p)))
    .bind(path_string(from))
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE segments SET danmaku_path = ? WHERE danmaku_path = ?")
        .bind(path_string(to))
        .bind(path_string(from))
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE processed_video_sources SET output_path = ? WHERE output_path = ?")
        .bind(path_string(to))
        .bind(path_string(from))
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE processed_video_sources SET source_path = ? WHERE source_path = ?")
        .bind(path_string(to))
        .bind(path_string(from))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// ===== 引用 =====

/// 以 `owner`（如 `marker:12`、`clip:5`）的名义引用场次时间 `[from_ms, to_ms]`。
///
/// 同一个 `owner` 再次调用是改区间，不会重复计数；区间可以伸进仍在录的尾部，之后写出来的分段同样
/// 算被引用。与区间重叠的分段 `pin_count` 加一，被引用的分段在删除点推迟删除，水位兜底时也排在最后。
/// 可以传事务（`&mut *tx`），与调用方自己的写入一起提交。
pub async fn pin(
    conn: &mut SqliteConnection,
    owner: &str,
    session_id: i64,
    from_ms: i64,
    to_ms: i64,
) -> sqlx::Result<()> {
    let (from_ms, to_ms) = (from_ms.min(to_ms), from_ms.max(to_ms));
    let previous: Option<i64> =
        sqlx::query_scalar("SELECT session_id FROM segment_pins WHERE owner = ?")
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
    sqlx::query(
        "INSERT INTO segment_pins (owner, session_id, from_ms, to_ms) VALUES (?, ?, ?, ?)
         ON CONFLICT (owner) DO UPDATE SET
             session_id = excluded.session_id, from_ms = excluded.from_ms, to_ms = excluded.to_ms",
    )
    .bind(owner)
    .bind(session_id)
    .bind(from_ms)
    .bind(to_ms)
    .execute(&mut *conn)
    .await?;
    if let Some(previous) = previous.filter(|p| *p != session_id) {
        refresh_pin_counts(&mut *conn, previous).await?;
    }
    refresh_pin_counts(&mut *conn, session_id).await
}

/// 撤销 `owner` 的引用，返回之前是否有。引用全部释放的 `pending_delete` 分段由下一轮清理任务删除。
pub async fn unpin(conn: &mut SqliteConnection, owner: &str) -> sqlx::Result<bool> {
    let session: Option<i64> =
        sqlx::query_scalar("DELETE FROM segment_pins WHERE owner = ? RETURNING session_id")
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
    match session {
        Some(session_id) => {
            refresh_pin_counts(&mut *conn, session_id).await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// 重算来源场次的引用，或合并场次所有成员的引用。合并场次区间保留在合并坐标中，
/// 与来源分段比较时才应用成员偏移。仍在录的分段（`end_ms` 为空）算到无穷远。
pub(crate) async fn refresh_pin_counts<'e, E>(executor: E, session_id: i64) -> sqlx::Result<()>
where
    E: Executor<'e, Database = Sqlite>,
{
    sqlx::query(
        "UPDATE segments SET pin_count = (
             SELECT COUNT(*) FROM segment_pins p
             WHERE (p.session_id = segments.session_id
               AND p.to_ms >= segments.start_ms
               AND (segments.end_ms IS NULL OR p.from_ms < segments.end_ms))
                OR EXISTS (
                    SELECT 1 FROM session_group_members gm
                    WHERE gm.group_session_id = p.session_id
                      AND gm.source_session_id = segments.session_id
                      AND p.to_ms >= segments.start_ms + gm.offset_ms
                      AND (segments.end_ms IS NULL OR p.from_ms < segments.end_ms + gm.offset_ms)))
         WHERE session_id = ?1 OR session_id IN (
             SELECT source_session_id FROM session_group_members WHERE group_session_id = ?1)",
    )
    .bind(session_id)
    .execute(executor)
    .await?;
    Ok(())
}

/// 「保留这场」：`retain_until`（Unix 毫秒）之前，这一场的分段在删除点一律推迟删除；`None` 取消。
/// 场次不存在返回 `false`。
pub async fn set_session_retention(
    pool: &ConnectionPool,
    session_id: i64,
    retain_until: Option<i64>,
) -> sqlx::Result<bool> {
    let _lifecycle = MEDIA_LIFECYCLE.read().await;
    let done = sqlx::query("UPDATE stream_sessions SET retain_until = ? WHERE id = ?")
        .bind(retain_until)
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

// ===== 清理任务 =====

#[derive(Debug, sqlx::FromRow)]
struct Doomed {
    id: i64,
    path: String,
    index_path: Option<String>,
    danmaku_path: Option<String>,
}

/// 删一个分段的文件：视频、关键帧索引、弹幕。视频本来就不在了也算删掉；其它错误（Windows 上
/// 文件正被读取等）返回错误，留到下一轮。
async fn delete_segment_files(pool: &ConnectionPool, segment: &Doomed) -> io::Result<()> {
    let video = Path::new(&segment.path);
    remove_processed_sources(pool, video).await?;
    match std::fs::remove_file(video) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    remove_index(video);
    if let Some(index_path) = &segment.index_path
        && Path::new(index_path) != index::index_path(video)
    {
        let _ = std::fs::remove_file(index_path);
    }
    if let Some(danmaku) = &segment.danmaku_path {
        let _ = std::fs::remove_file(danmaku);
    }
    Ok(())
}

/// 删掉到期（`delete_after` 已过）、没有引用、场次也不在保留期内的 `pending_delete` 分段，
/// 返回删了几个。
pub async fn sweep_pending(pool: &ConnectionPool, now: i64) -> sqlx::Result<usize> {
    // BUG-36：手动与测试路径照旧等写锁，保证「到期必删」的确定性。周期任务的
    // 跳过逻辑在循环体里（见 sweep_once_when_idle）。注意 remove() 与 sweep_once
    // 同样会排进写优先队列，只要还有跨 ffprobe/转码的长读锁存在，这条路仍可能
    // 挡住前台读锁——残余风险已记进 Batch 4 HANDOFF，不在此处假装已消除。
    let lifecycle = MEDIA_LIFECYCLE.write().await;
    sweep_pending_holding(pool, now, &lifecycle).await
}

/// sweep_pending 的本体：调用方必须已经持有 MEDIA_LIFECYCLE 写锁。
async fn sweep_pending_holding(
    pool: &ConnectionPool,
    now: i64,
    _lifecycle: &tokio::sync::RwLockWriteGuard<'_, ()>,
) -> sqlx::Result<usize> {
    let due: Vec<Doomed> = sqlx::query_as(
        "SELECT g.id, g.path, g.index_path, g.danmaku_path
         FROM segments g JOIN stream_sessions s ON s.id = g.session_id
         WHERE g.state = 'pending_delete' AND g.pin_count = 0
           AND NOT EXISTS (SELECT 1 FROM editor_sources r JOIN segments e ON e.id=r.segment_id WHERE e.path=g.path)
           AND NOT EXISTS (SELECT 1 FROM render_sources r JOIN render_jobs j ON j.id = r.job_id
                           WHERE r.segment_id = g.id AND j.state IN ('queued','running'))
           AND (g.delete_after IS NULL OR g.delete_after <= ?1)
           AND (s.retain_until IS NULL OR s.retain_until <= ?1)
           AND NOT EXISTS (
               SELECT 1 FROM session_group_members gm JOIN stream_sessions gs ON gs.id = gm.group_session_id
               WHERE gm.source_session_id = s.id AND gs.retain_until > ?1)
         ORDER BY g.id",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    let mut deleted = 0;
    for segment in &due {
        if index::live::is_live(Path::new(&segment.path)) {
            continue;
        }
        match delete_segment_files(pool, segment).await {
            Ok(()) => {
                set_deleted(pool, segment.id).await?;
                info!(path = segment.path, "保留期已过且没有引用，已删除分段");
                deleted += 1;
            }
            Err(e) => warn!(path = segment.path, error = %e, "删除到期分段失败，下一轮再试"),
        }
    }
    Ok(deleted)
}

#[derive(Debug, sqlx::FromRow)]
struct Candidate {
    id: i64,
    path: String,
    index_path: Option<String>,
    danmaku_path: Option<String>,
    referenced: bool,
}

/// 磁盘水位兜底：分段所在磁盘的可用空间低于 `min_free` 字节时，按「没被引用的最旧 → 被引用的
/// 最旧」删已录完（`finished` / `pending_delete`）的分段，直到可用空间回到阈值以上。正在录的分段、
/// 索引任务还没处理完的分段不删；不同磁盘各自判断。`available` 返回某个目录所在磁盘的可用字节数。返回删了几个。
pub async fn enforce_free_space<F>(
    pool: &ConnectionPool,
    min_free: u64,
    now: i64,
    mut available: F,
) -> sqlx::Result<usize>
where
    F: FnMut(&Path) -> io::Result<u64>,
{
    let lifecycle = MEDIA_LIFECYCLE.write().await;
    enforce_free_space_holding(pool, min_free, now, available, &lifecycle).await
}

/// enforce_free_space 的本体：调用方必须已经持有 MEDIA_LIFECYCLE 写锁。
async fn enforce_free_space_holding<F>(
    pool: &ConnectionPool,
    min_free: u64,
    now: i64,
    mut available: F,
    _lifecycle: &tokio::sync::RwLockWriteGuard<'_, ()>,
) -> sqlx::Result<usize>
where
    F: FnMut(&Path) -> io::Result<u64>,
{
    let candidates: Vec<Candidate> = sqlx::query_as(
        "SELECT g.id, g.path, g.index_path, g.danmaku_path,
                (g.pin_count > 0 OR COALESCE(s.retain_until, 0) > ?1
                 OR EXISTS (
                     SELECT 1 FROM session_group_members gm JOIN stream_sessions gs ON gs.id = gm.group_session_id
                     WHERE gm.source_session_id = s.id AND gs.retain_until > ?1)) AS referenced
         FROM segments g JOIN stream_sessions s ON s.id = g.session_id
         WHERE g.state IN ('finished', 'pending_delete')
           AND NOT EXISTS (SELECT 1 FROM editor_sources r JOIN segments e ON e.id=r.segment_id WHERE e.path=g.path)
           AND NOT EXISTS (SELECT 1 FROM render_sources r JOIN render_jobs j ON j.id = r.job_id
                           WHERE r.segment_id = g.id AND j.state IN ('queued','running'))
         ORDER BY referenced, COALESCE(s.started_at, 0) + g.start_ms, g.id",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    // 同一轮里只有删了文件才会多出空间，其间按目录缓存查询结果
    let mut free: HashMap<PathBuf, u64> = HashMap::new();
    // 同一轮里同一目录只告警一次：多个分段同盘时不要把同一条失败刷满日志。
    let mut warned_this_round: HashSet<PathBuf> = HashSet::new();
    let mut deleted = 0;
    for candidate in &candidates {
        let video = Path::new(&candidate.path);
        if index::live::is_live(video) {
            continue;
        }
        let dir = match video.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let space = match free.get(&dir) {
            Some(space) => *space,
            None => match available(&dir) {
                Ok(space) => {
                    clear_disk_probe_failure(&dir);
                    *free.entry(dir.clone()).or_insert(space)
                }
                Err(e) => {
                    // M26：查询失败不是“跳过就行”的小事——该盘的水位保护本轮
                    // 直接不生效。至少记 warn（带目录与错误），并累计进
                    // `disk_probe_failures()` 供系统状态亮出来。
                    if warned_this_round.insert(dir.clone()) {
                        record_disk_probe_failure(&dir, &e);
                        warn!(dir = %dir.display(), error = %e, "查询磁盘可用空间失败，本轮该盘的水位保护不生效");
                    }
                    continue;
                }
            },
        };
        if space >= min_free {
            continue;
        }
        if std::fs::metadata(video).is_err() {
            set_state(pool, candidate.id, "missing").await?;
            continue;
        }
        let doomed = Doomed {
            id: candidate.id,
            path: candidate.path.clone(),
            index_path: candidate.index_path.clone(),
            danmaku_path: candidate.danmaku_path.clone(),
        };
        match delete_segment_files(pool, &doomed).await {
            Ok(()) => {
                set_deleted(pool, candidate.id).await?;
                warn!(
                    path = candidate.path,
                    referenced = candidate.referenced,
                    available_mib = space / 1024 / 1024,
                    min_free_mib = min_free / 1024 / 1024,
                    "磁盘可用空间低于阈值，已删除最旧的分段"
                );
                deleted += 1;
                free.clear();
            }
            Err(e) => warn!(path = candidate.path, error = %e, "磁盘水位兜底删除分段失败"),
        }
    }
    Ok(deleted)
}

/// 目录所在磁盘对当前用户可用的字节数。
///
/// 实现在 `biliup::downloader::util`：分段创建前的硬底线也要用它，但那发生在
/// `biliup` crate 内部。这里保留同名导出，现有调用方与测试无需改动。
pub use biliup::downloader::util::available_space;

/// 异常退出留下的 `.part` 分段不会进数据库，清理任务看不见（典型：MP4 没写完 moov，
/// 代码刻意保留 `.part` 供手动恢复）。超过 `max_age` 没有写入的直接删：
/// 正在写的文件 mtime 一直在更新，不会误伤。只扫录制目录一层（录像直接写在服务工作目录下）。
///
/// `active_parts` 是数据库里 `state='recording'` 的分段对应的 `.part` 路径。Unix 上
/// `unlink` 对已打开的文件也会成功，长时间没有新数据的卡死录制不受 mtime 保护，
/// 所以必须按数据库状态显式跳过。返回删了几个。
pub fn sweep_orphan_parts(dir: &Path, max_age: Duration, active_parts: &HashSet<PathBuf>) -> usize {
    const MEDIA_PART_SUFFIXES: [&str; 5] = [
        ".flv.part",
        ".ts.part",
        ".mp4.part",
        ".mkv.part",
        ".webm.part",
    ];
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut deleted = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !MEDIA_PART_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
        {
            continue;
        }
        if active_parts.contains(&normalize_path(&path)) {
            continue;
        }
        // `DirEntry::metadata` 不跟随符号链接，避免把链接目标当成候选
        let stale = entry.metadata().is_ok_and(|metadata| {
            metadata.is_file()
                && metadata
                    .modified()
                    .ok()
                    .and_then(|modified| now.duration_since(modified).ok())
                    .is_some_and(|age| age >= max_age)
        });
        if !stale {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                warn!(path = %path.display(), "清理无人认领的 .part 分段");
                deleted += 1;
            }
            Err(error) => debug!(path = %path.display(), %error, "清理 .part 失败，下一轮再试"),
        }
    }
    deleted
}

/// 路径比较用：去掉 `.` 组件，让数据库里的 `./a.flv.part` 与目录扫描出的 `a.flv.part` 相等。
fn normalize_path(path: &Path) -> PathBuf {
    path.components()
        .filter(|component| !matches!(component, std::path::Component::CurDir))
        .collect()
}

/// 数据库里分段所在的目录集合（M16）：孤儿清理与水位检查不能只认工作目录，
/// 分段可能写在别的目录（例如绝对路径的录制目录）。
async fn segment_dirs(pool: &ConnectionPool) -> sqlx::Result<HashSet<PathBuf>> {
    let paths = sqlx::query_scalar::<_, String>("SELECT DISTINCT path FROM segments")
        .fetch_all(pool)
        .await?;
    Ok(paths
        .into_iter()
        .filter_map(|path| {
            Path::new(&path)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
        })
        .collect())
}

/// 边录边传写盘的目录（M16）：配了 `sync_save_dir` 就用它，未配时用默认的
/// 临时目录 `temp_dir/biliup-sync`（按 worker 分目录，同盘）。
///
/// 默认目录下的实际文件在 `biliup-sync/worker-{id}/`，孤儿 `.part` 清理只扫一层，
/// 所以这里把现有 worker 子目录也列出来；配置了 `sync_save_dir` 时文件直接写在
/// 该目录下，不需要再枚举。
///
/// N7：只认 `worker-` 加纯十进制数字的子目录——该目录是应用自有命名空间，但用户/别的程序
/// 也可能在这里建目录（`worker-backup`、`worker-1.txt` 之类）；把它们列进清理集合
/// 等于让水位探测和孤儿清理碰到别人的数据。
/// 读目录失败要留一条 warn，否则 worker 子目录被静默漏掉、孤儿清理退回只扫根目录。
fn sync_dirs(config: &Config) -> Vec<PathBuf> {
    sync_dirs_with_root(config, &default_sync_root())
}

/// 未配置 `sync_save_dir` 时的临时根：`temp_dir/biliup-sync`。
///
/// 单独抽出来是为了让测试注入 `tempfile::tempdir()`：清理测试以前直接读写这个
/// 共享目录，跑测试会碰到真实用户数据，并行时还得靠进程内的 Mutex 串行。
fn default_sync_root() -> PathBuf {
    std::env::temp_dir().join("biliup-sync")
}

/// [`sync_dirs`] 的可注入版本：`root` 是未配置 `sync_save_dir` 时列 worker 子目录的根。
fn sync_dirs_with_root(config: &Config, root: &Path) -> Vec<PathBuf> {
    match &config.sync_save_dir {
        Some(dir) if !dir.trim().is_empty() => vec![PathBuf::from(dir)],
        _ => {
            let mut dirs = vec![root.to_path_buf()];
            match std::fs::read_dir(root) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = match entry {
                            Ok(entry) => entry,
                            Err(error) => {
                                warn!(
                                    dir = %root.display(),
                                    %error,
                                    "枚举 sync 临时目录时读取条目失败，已跳过"
                                );
                                continue;
                            }
                        };
                        if !is_worker_sync_dir(&entry.file_name().to_string_lossy()) {
                            continue;
                        }
                        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                            dirs.push(entry.path());
                        }
                    }
                }
                Err(error) => warn!(
                    dir = %root.display(),
                    %error,
                    "列举 sync 临时目录失败，本轮只清理根目录"
                ),
            }
            dirs.sort();
            dirs
        }
    }
}

/// sync 临时目录下的 worker 子目录命名（M16/N7）：写入方固定用 `worker-{id}`，`id` 是
/// `i64` 的十进制写法。因此只认 `worker-` 后面全是十进制数字的名字：`worker-backup`、
/// `worker-1.txt`、`worker-` 都不算，避免把别人的目录带进清理/水位集合。
fn is_worker_sync_dir(name: &str) -> bool {
    name.strip_prefix("worker-")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

/// 录制与边录边传可能写盘的目录集合：工作目录 + 数据库里分段所在目录 +
/// `sync_save_dir` / sync 临时目录。孤儿清理与水位检查都按这个集合扫，
/// 而不是只认 `"."`。
async fn recording_dirs(pool: &ConnectionPool, config: &Config) -> Vec<PathBuf> {
    let mut dirs: HashSet<PathBuf> = HashSet::new();
    dirs.insert(PathBuf::from("."));
    match segment_dirs(pool).await {
        Ok(found) => dirs.extend(found),
        Err(error) => warn!(%error, "查询分段所在目录失败，孤儿清理只扫工作目录与 sync 目录"),
    }
    dirs.extend(sync_dirs(config));
    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    dirs.sort();
    dirs
}

/// 在多个目录里各扫一次孤儿 `.part`（M16）。某目录扫失败记 warn 继续扫下一个。
async fn sweep_orphan_parts_in_dirs(
    pool: &ConnectionPool,
    dirs: &[PathBuf],
    max_age: Duration,
) -> usize {
    let mut deleted = 0;
    for dir in dirs {
        match sweep_orphan_parts_once(pool, dir, max_age).await {
            Ok(count) => deleted += count,
            Err(error) => warn!(dir = %dir.display(), %error, "清理孤儿 .part 失败，下次再试"),
        }
    }
    deleted
}

/// 低于水位阈值的目录（M16/I5）：返回 `(目录, 可用字节)`。
/// 查询失败的目录记 warn 并累计进 `disk_probe_failures()`，按 fail-open 跳过
/// （不拿“查不到”当作“没空间”去暂停录制）。
fn dirs_below_threshold<F>(dirs: &[PathBuf], min_free: u64, mut available: F) -> Vec<(PathBuf, u64)>
where
    F: FnMut(&Path) -> io::Result<u64>,
{
    let mut below = Vec::new();
    for dir in dirs {
        match available(dir) {
            Ok(space) => {
                clear_disk_probe_failure(dir);
                if space < min_free {
                    below.push((dir.clone(), space));
                }
            }
            Err(error) => {
                record_disk_probe_failure(dir, &error);
                warn!(dir = %dir.display(), error = %error, "查询磁盘可用空间失败，该盘的水位检查本轮跳过");
            }
        }
    }
    below
}

/// 扫一次孤儿 `.part`：活动分段来自数据库，与 `min_free_space` 水位无关。
///
/// 水位只决定「删不删已录完的分段」；异常退出留下的 `.part` 不属于任何场次记录，
/// 无论用户是否配置水位都应该在过期后回收。
pub(crate) async fn sweep_orphan_parts_once(
    pool: &ConnectionPool,
    dir: &Path,
    max_age: Duration,
) -> sqlx::Result<usize> {
    let paths =
        sqlx::query_scalar::<_, String>("SELECT path FROM segments WHERE state = 'recording'")
            .fetch_all(pool)
            .await?;
    let active_parts: HashSet<PathBuf> = paths
        .into_iter()
        .map(|path| normalize_path(Path::new(&format!("{path}.part"))))
        .collect();
    Ok(sweep_orphan_parts(dir, max_age, &active_parts))
}

/// 跑一轮：先删到期的 `pending_delete`，再按 `min_free_space` 做水位兜底。
pub async fn sweep_once_when_idle(
    pool: &ConnectionPool,
    min_free_space: Option<u64>,
) -> sqlx::Result<bool> {
    // BUG-36：tokio 的 RwLock 是写优先的，一旦把写锁排进队列，之后所有读锁都要等它；
    // 取帧、代理同步、导出预演还要持读锁几百毫秒到几秒，排一次队就能让全站请求一起
    // 卡住。周期清理可以等下一分钟，绝不允许排队，所以先 try_write 探测，拿不到就跳过。
    // 手动删除与测试仍走 sweep_once（等锁、到期必删），语义不变。
    let now = now_ms();
    let Ok(lifecycle) = MEDIA_LIFECYCLE.try_write() else {
        debug!("生命周期写锁被长任务持有，本轮周期清理跳过，下一分钟再试");
        return Ok(false);
    };
    sweep_pending_holding(pool, now, &lifecycle).await?;
    if let Some(min_free) = min_free_space.filter(|v| *v > 0) {
        enforce_free_space_holding(pool, min_free, now, available_space, &lifecycle).await?;
    }
    Ok(true)
}

pub async fn sweep_once(pool: &ConnectionPool, min_free_space: Option<u64>) -> sqlx::Result<()> {
    let now = now_ms();
    sweep_pending(pool, now).await?;
    if let Some(min_free) = min_free_space.filter(|v| *v > 0) {
        enforce_free_space(pool, min_free, now, available_space).await?;
    }
    Ok(())
}

/// 启动每分钟一次的清理任务。返回的句柄 drop 时任务停止。
///
/// `managers` 供水位触发后暂停/恢复当前录制用（I5）：删已录完的分段腾不出
/// 空间时，正在录的房间继续写只会把盘写满。
pub fn spawn_sweeper(
    pool: ConnectionPool,
    config: Arc<RwLock<Config>>,
    managers: Arc<DownloadManager>,
) -> SweeperGuard {
    /// 孤儿 `.part` 的清理周期：以一分钟一次的 tick 计，6 小时一次。
    const ORPHAN_SWEEP_EVERY_TICKS: u64 = 360;
    /// 多久没写入才算孤儿（7 天）。
    const ORPHAN_PART_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
    /// 水位暂停后仍低于阈值时，每 10 分钟重报一次（与 M15 的重报节奏一致）。
    const WATERMARK_REMIND_AFTER: Duration = Duration::from_secs(10 * 60);

    let task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut tick: u64 = 0;
        // 因水位被暂停的房间 id：空间恢复后由这里恢复。
        let mut watermark_paused: HashSet<i64> = HashSet::new();
        let mut last_pause_warn: Option<std::time::Instant> = None;
        loop {
            ticker.tick().await;
            crate::server::auto_clip::cleanup::sweep(&pool, now_ms()).await;
            let snapshot = config
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            // 与 `min_free_space` 无关：异常退出留下的 `.part` 不进数据库，任何配置下
            // 都要回收，否则默认用户会一直攒着这些永不启用的孤儿文件。
            // M16：按“数据库里分段所在目录 + sync_save_dir + sync 临时目录”扫，
            // 不再只认工作目录 `"."`。
            if tick.is_multiple_of(ORPHAN_SWEEP_EVERY_TICKS) {
                let dirs = recording_dirs(&pool, &snapshot).await;
                let deleted = sweep_orphan_parts_in_dirs(&pool, &dirs, ORPHAN_PART_MAX_AGE).await;
                if deleted > 0 {
                    info!(
                        deleted,
                        dirs = dirs.len(),
                        "已清理超过 7 天的孤儿 .part 分段"
                    );
                }
            }
            tick = tick.wrapping_add(1);
            let min_free_space = snapshot.min_free_space;
            // 本轮清理是否真的执行了：没执行（写锁被长任务占着）时不能进入下面的水位
            // 暂停判断——清理还没机会腾空间就暂停直播会误伤，下一分钟再判。
            let swept = match sweep_once_when_idle(&pool, min_free_space).await {
                Ok(swept) => swept,
                Err(e) => {
                    warn!(error = %e, "分段清理任务出错，下一分钟再试");
                    false
                }
            };
            // I5(2)：水位触发后暂停当前录制（可恢复），而不是仅靠
            // “新分段创建失败 → 本场次结束”。删已录完的分段腾不出空间时，
            // 正在录的房间继续写只会把盘写满；先暂停，空间恢复到水位以上后再恢复。
            // 只在配了水位（非空且 > 0）时生效。
            if swept && let Some(min_free) = min_free_space.filter(|v| *v > 0) {
                let dirs = recording_dirs(&pool, &snapshot).await;
                let below = dirs_below_threshold(&dirs, min_free, available_space);
                if !below.is_empty() {
                    let paused = managers.pause_working_rooms().await;
                    for id in paused {
                        watermark_paused.insert(id);
                    }
                    set_watermark_paused(&watermark_paused);
                    let now = std::time::Instant::now();
                    let due = last_pause_warn.is_none()
                        || last_pause_warn
                            .is_some_and(|at| now.duration_since(at) >= WATERMARK_REMIND_AFTER);
                    if due {
                        last_pause_warn = Some(now);
                        if watermark_paused.is_empty() {
                            warn!(below = ?below, min_free_mib = min_free / 1024 / 1024, "磁盘可用空间低于水位，但没有正在录制的房间可暂停");
                        } else {
                            error!(below = ?below, rooms = ?watermark_paused, min_free_mib = min_free / 1024 / 1024, "磁盘可用空间低于水位，已暂停当前录制；空间恢复到水位以上后自动恢复");
                        }
                    }
                } else if !watermark_paused.is_empty() {
                    managers
                        .resume_rooms(&watermark_paused.iter().copied().collect::<Vec<_>>())
                        .await;
                    info!(rooms = ?watermark_paused, "磁盘空间已恢复到水位以上，已恢复录制");
                    watermark_paused.clear();
                    set_watermark_paused(&watermark_paused);
                    last_pause_warn = None;
                }
            }
        }
    });
    SweeperGuard(task)
}

/// [`spawn_sweeper`] 的句柄，drop 时停掉清理任务。
pub struct SweeperGuard(tokio::task::JoinHandle<()>);

impl Drop for SweeperGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn path_string(path: &Path) -> String {
    segment_path(path).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod lock_tests {
    use super::*;
    use crate::server::infrastructure::connection_pool::ConnectionManager;

    async fn empty_pool() -> ConnectionPool {
        let dir = tempfile::tempdir().unwrap();
        ConnectionManager::new_pool(dir.path().join("d.sqlite3").to_str().unwrap())
            .await
            .unwrap()
    }

    /// BUG-36 的锁语义契约：
    /// - 读锁被长任务持有时，周期清理用 try_write 探测，立刻返回「本轮跳过」，绝不排队；
    /// - 读锁释放后，周期清理真的执行（返回「已跑」）。
    ///
    /// 这里只持读锁 + try_write 探测，不「持读锁同时派生一个等写锁的任务」：后者在
    /// libtest 并行下两个用例会互相占读锁、互相等写锁形成死锁（实测整轮挂住）。
    #[tokio::test]
    async fn periodic_cleanup_skips_while_the_lifecycle_read_lock_is_held() {
        let pool = empty_pool().await;
        let read = MEDIA_LIFECYCLE.read().await;
        let skipped = tokio::time::timeout(
            Duration::from_secs(10),
            sweep_once_when_idle(&pool, Some(1)),
        )
        .await
        .expect("周期清理不得排队等写锁（写优先队列会拖住所有读锁）");
        assert!(!skipped.unwrap(), "拿不到写锁时必须报告本轮跳过");
        drop(read);

        // 读锁释放后必须真的能跑，但不能假设「全局独占」：libtest 并行跑时别的用例
        // （编辑器/分析）随时可能正持着读锁，try_write 那一瞬间失败是**正确**行为。
        // 所以这里给 30 秒预算反复重试：只要锁空出来就必然会跑成功，永不成功才是缺陷。
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let swept = tokio::time::timeout(
                Duration::from_secs(10),
                sweep_once_when_idle(&pool, Some(1)),
            )
            .await
            .expect("周期清理不得排队等写锁");
            if swept.unwrap() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "读锁早已释放，周期清理却始终报告跳过（try_write 探测写坏了？）"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
