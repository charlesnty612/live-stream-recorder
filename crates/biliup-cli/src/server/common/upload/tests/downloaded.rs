use super::*;
use crate::server::common::downloaded::{self, HookFile};
use crate::server::infrastructure::connection_pool::ConnectionManager;
use crate::server::infrastructure::context::Worker;

async fn context(dir: &Path, hook: Option<&str>, post: Option<Vec<HookStep>>) -> Context {
    context_with_template(dir, hook, post, false).await
}

/// 同上，但可指定房间是否挂了投稿模板：模板存在时缺省后处理才是 `rm`（见 execute_postprocessor）。
async fn context_with_template(
    dir: &Path,
    hook: Option<&str>,
    post: Option<Vec<HookStep>>,
    upload_template: bool,
) -> Context {
    let base = test_context(Config::default());
    let mut room = base.live_streamer().clone();
    if upload_template {
        room.upload_streamers_id = Some(1);
    }
    room.downloaded_processor = hook.map(|run| {
        vec![HookStep::Run {
            run: run.into(),
            json: true,
        }]
    });
    room.postprocessor = post;
    let pool = ConnectionManager::new_pool(dir.join("db.sqlite3").to_str().unwrap())
        .await
        .unwrap();
    sqlx::query("INSERT INTO stream_sessions (id,name,url,title,date,live_cover_path) VALUES (1,'test','https://www.douyu.com/1','test','2026-10-23 00:00:00','')")
        .execute(&pool).await.unwrap();
    Context::new(
        1,
        Arc::new(Worker::new(
            room,
            None,
            Arc::new(std::sync::RwLock::new(Config::default())),
            Default::default(),
        )),
        pool,
        base.live_stream().clone(),
    )
}

fn echo(text: &str) -> String {
    if cfg!(windows) {
        format!("echo {text}")
    } else {
        format!("printf '%s\\n' '{}'", text.replace('\'', "'\"'\"'"))
    }
}

#[tokio::test]
async fn session_hook_waits_for_all_segments_and_runs_once() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("calls.txt");
    let cmd = format!("{} >> \"{}\"", echo("called"), marker.display());
    let ctx = context(dir.path(), Some(&cmd), Some(vec![])).await;
    let a = dir.path().join("a.mp4");
    let b = dir.path().join("b.webm");
    std::fs::write(&a, b"video").unwrap();
    std::fs::write(&b, b"video").unwrap();
    let (tx, rx) = async_channel::unbounded();
    let (uploaded_tx, uploaded_rx) = async_channel::unbounded();
    let task_ctx = ctx.clone();
    let task = tokio::spawn(async move {
        pipeline_upload_videos(rx, &[], &task_ctx, |path| {
            uploaded_tx.try_send(path.clone()).unwrap();
            async move { Ok(Video::new(&path.to_string_lossy())) }
        })
        .await
        .unwrap()
    });
    tx.send(SegmentInfo::new(a.clone(), None, None, 0))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), uploaded_rx.recv())
            .await
            .is_err()
    );
    assert!(
        !marker.exists(),
        "the first segment is not a session-end event"
    );
    tx.send(SegmentInfo::new(b.clone(), None, None, 1))
        .await
        .unwrap();
    ctx.download_end
        .finish(chrono::Utc::now().timestamp(), true);
    drop(tx);
    let result = task.await.unwrap();
    assert_eq!(result.paths, [a.clone(), b]);
    let duplicate = downloaded::run(
        vec![HookFile {
            video: a,
            danmaku: None,
        }],
        &ctx,
    )
    .await
    .unwrap();
    assert!(
        duplicate.is_empty(),
        "duplicate completion must not upload old inputs"
    );
    assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
}

#[tokio::test]
async fn payload_matches_python_contract_and_uses_recording_end_time() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path(), None, Some(vec![])).await;
    let end = ctx.streamer_info().date.timestamp() + 10;
    ctx.download_end.finish(end, true);
    let payload: serde_json::Value = serde_json::from_slice(&downloaded::payload(
        &[
            HookFile {
                video: "a.mp4".into(),
                danmaku: Some("a.xml".into()),
            },
            HookFile {
                video: "b.mp4".into(),
                danmaku: None,
            },
        ],
        &ctx,
    ))
    .unwrap();
    assert_eq!(payload["url"], ctx.streamer_info().url);
    assert_eq!(payload["end_time"], end);
    assert_eq!(payload["file_list"], serde_json::json!(["a.mp4", "b.mp4"]));
    assert_eq!(payload.as_object().unwrap().len(), 6);
}

#[tokio::test]
async fn hook_reports_exact_replacement_and_unrelated_files_are_never_uploaded() {
    let dir = tempfile::tempdir().unwrap();
    let before = dir.path().join("input.webm");
    let after = dir.path().join("result.mp4");
    let unrelated = dir.path().join("unrelated.mp4");
    for path in [&before, &after, &unrelated] {
        std::fs::write(path, b"video").unwrap();
    }
    let report = format!(
        "BILIUP_OUTPUT={}",
        serde_json::json!({"files":[{"video":after}]})
    );
    let ctx = context(dir.path(), Some(&echo(&report)), Some(vec![])).await;
    let result = pipeline_upload_videos(
        futures::stream::iter([SegmentInfo::new(before.clone(), None, None, 0)]),
        &[],
        &ctx,
        |path| {
            assert_eq!(path, after);
            async move { Ok(Video::new(&path.to_string_lossy())) }
        },
    )
    .await
    .unwrap();
    assert_eq!(result.paths, [after]);
    assert!(before.exists() && unrelated.exists());
}

/// 缺省后处理的清理契约（本工具改过上游行为，必须按本仓产品意图验，不能沿用上游断言）。
///
/// 产品意图见 `execute_postprocessor` 注释：本工具是本地录屏工具，**没有投稿模板时默认保留录像**，
/// 只有挂了投稿模板才回落到 `rm`；显式配了 `rm` 才删。此前断言按上游「缺省即删」写，
/// 所以在提交 21e1ffa「保留本地录像」之后一直是失败状态——是**断言陈旧**，不是清理逻辑坏了。
///
/// 四个分支都覆盖：无模板×无后处理=保留、有模板×无后处理=删、显式 rm=删、Run 不碰文件。
#[tokio::test]
async fn default_cleanup_only_happens_when_a_upload_template_exists() {
    // 分支 1：没有投稿模板、也没有任何后处理 → 保留（本工具的核心产品选择）。
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path(), None, None).await;
    let video = dir.path().join("video.mp4");
    std::fs::write(&video, b"video").unwrap();
    execute_postprocessor(vec![video.clone()], &ctx)
        .await
        .unwrap();
    assert!(
        video.exists(),
        "没有投稿模板时默认保留录像，不能「录完就删」"
    );

    // 分支 2：挂了投稿模板但没配后处理 → 回落到 rm，删。
    let dir = tempfile::tempdir().unwrap();
    let ctx = context_with_template(dir.path(), None, None, true).await;
    let video = dir.path().join("video.mp4");
    std::fs::write(&video, b"video").unwrap();
    execute_postprocessor(vec![video.clone()], &ctx)
        .await
        .unwrap();
    assert!(!video.exists(), "有投稿模板时缺省后处理是 rm");

    // 分支 3：显式配了 rm → 删（有无模板都一样）。
    for upload_template in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context_with_template(
            dir.path(),
            None,
            Some(vec![HookStep::Remove("rm".into())]),
            upload_template,
        )
        .await;
        let video = dir.path().join("video.mp4");
        std::fs::write(&video, b"video").unwrap();
        execute_postprocessor(vec![video.clone()], &ctx)
            .await
            .unwrap();
        assert!(!video.exists(), "显式 rm 必须删除");
    }

    // 分支 4：非 rm 的后处理不碰文件（Run 只做通知）。
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(
        dir.path(),
        None,
        Some(vec![HookStep::Run {
            run: echo("notified"),
            json: false,
        }]),
    )
    .await;
    let video = dir.path().join("video.mp4");
    std::fs::write(&video, b"video").unwrap();
    execute_postprocessor(vec![video.clone()], &ctx)
        .await
        .unwrap();
    assert!(video.exists(), "Run 步骤不应删除录像");
}

#[tokio::test]
async fn empty_and_sync_sessions_still_get_one_completion_hook() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("calls.txt");
    let cmd = format!("{} >> \"{}\"", echo("called"), marker.display());
    let ctx = context(dir.path(), Some(&cmd), Some(vec![])).await;
    let session = Arc::new(tokio::sync::Mutex::new(
        crate::server::common::sync::SyncSession::default(),
    ));
    for _ in 0..2 {
        crate::server::common::sync::finish_downloaded_session(&session, &ctx)
            .await
            .unwrap();
    }
    assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
}

#[tokio::test]
async fn malformed_result_keeps_original_files_and_prevents_upload() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path(), Some(&echo("BILIUP_OUTPUT={bad}")), Some(vec![])).await;
    let video = dir.path().join("video.mp4");
    std::fs::write(&video, b"video").unwrap();
    let result = pipeline_upload_videos(
        futures::stream::iter([SegmentInfo::new(video.clone(), None, None, 0)]),
        &[],
        &ctx,
        |_| async { panic!("invalid hook output must not be uploaded") },
    )
    .await;
    assert!(result.is_err());
    assert!(video.exists());
}
