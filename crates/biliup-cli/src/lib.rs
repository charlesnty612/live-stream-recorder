pub mod cli;
pub mod downloader;
pub mod entry;
pub mod node_cli;
pub mod season_cli;
pub mod server;
pub mod tools;
pub mod upload_lock;
pub mod uploader;
pub mod web_user_cli;

// use crate::server::api::router::ApplicationController;
use crate::server::app::ApplicationController;
use crate::server::config::{Config, StreamerConfig};
use crate::server::core::download_manager::DownloadManager;
use crate::server::errors::{AppError, AppResult};
use crate::server::fleet::FleetOptions;
use crate::server::infrastructure::connection_pool::ConnectionManager;
use crate::server::infrastructure::connection_pool::ConnectionPool;
use crate::server::infrastructure::models::live_streamer::InsertLiveStreamer;
use crate::server::infrastructure::models::upload_streamer::{
    InsertUploadStreamer, is_noop_uploader,
};
use crate::server::infrastructure::repositories;
use crate::server::infrastructure::service_register::ServiceRegister;
use clap::ValueEnum;
use error_stack::{Report, ResultExt, bail};
use futures::future::BoxFuture;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tracing_subscriber::{EnvFilter, Registry, reload};

// 定义 Handle 的类型别名，简化代码
// EnvFilter: 我们使用的过滤器类型
// Registry: 基础的 Subscriber 类型
pub type LogHandle = reload::Handle<EnvFilter, Registry>;

pub async fn run(
    addr: (&str, u16),
    auth: bool,
    log_handle: LogHandle,
    config_path: Option<PathBuf>,
) -> AppResult<()> {
    run_with_cookie(
        addr,
        auth,
        false,
        log_handle,
        config_path,
        PathBuf::from("cookies.json"),
    )
    .await
}

pub async fn run_with_cookie(
    addr: (&str, u16),
    auth: bool,
    secure_session_cookie: bool,
    log_handle: LogHandle,
    config_path: Option<PathBuf>,
    user_cookie: PathBuf,
) -> AppResult<()> {
    let listener = bind(addr, auth).await?;
    serve_on(
        listener,
        auth,
        secure_session_cookie,
        None,
        log_handle,
        config_path,
        user_cookie,
        FleetOptions::default(),
        None,
    )
    .await
}

/// Resolves and binds the Web server address, refusing an unauthenticated
/// non-loopback bind.
pub async fn bind(addr: (&str, u16), auth: bool) -> AppResult<tokio::net::TcpListener> {
    let addr = addr
        .to_socket_addrs()
        .change_context(AppError::Unknown)?
        .next()
        .ok_or_else(|| {
            Report::new(AppError::Custom(
                "bind address resolved to no sockets".into(),
            ))
        })?;
    validate_server_exposure(addr, auth)?;
    tokio::net::TcpListener::bind(addr)
        .await
        .change_context(AppError::Unknown)
        .attach_with(|| format!("could not listen on {addr}"))
}

/// Runs the Web server on an already-bound `listener`. With `shutdown`, the
/// server stops when that future completes and does not install its own
/// Ctrl+C / SIGTERM handlers, leaving signals to the embedding host.
#[allow(clippy::too_many_arguments)]
pub async fn serve_on(
    listener: tokio::net::TcpListener,
    auth: bool,
    secure_session_cookie: bool,
    desktop_token: Option<String>,
    log_handle: LogHandle,
    config_path: Option<PathBuf>,
    user_cookie: PathBuf,
    fleet: FleetOptions,
    shutdown: Option<BoxFuture<'static, ()>>,
) -> AppResult<()> {
    let addr = listener.local_addr().change_context(AppError::Unknown)?;
    validate_server_exposure(addr, auth)?;
    server::fleet::reject_config_file(config_path.as_deref())?;

    // let config = Arc::new(AppConfig::parse());

    tracing::info!(
        "environment loaded and configuration parsed, initializing Postgres connection and running migrations..."
    );
    let conn_pool = ConnectionManager::new_pool("data/data.sqlite3")
        .await
        .attach("could not initialize the database connection pool")?;
    // 先收尾上次异常退出留下的分段与场次，再开始监控录制
    if let Err(e) = server::workbench::recover(&conn_pool).await {
        tracing::warn!(error = %e, "切片工作台启动收尾失败，不影响录制与上传");
    }
    server::workbench::clips::remove_leftovers(std::path::Path::new(
        server::infrastructure::service_register::CLIPS_DIR,
    ));
    match server::workbench::clips::recover(&conn_pool, server::workbench::recorder::now_ms()).await
    {
        Ok(0) => {}
        Ok(n) => tracing::info!(clips = n, "上次没导出完的切片已记为失败，可以重试"),
        Err(e) => tracing::warn!(error = %e, "收尾没导出完的切片失败"),
    }
    match server::workbench::clips::recover_submits(
        &conn_pool,
        server::workbench::recorder::now_ms(),
    )
    .await
    {
        Ok(0) => {}
        Ok(n) => tracing::warn!(
            clips = n,
            "上次投稿到一半服务退出了，这些切片的投稿结果未知：再次发布前请先到 B 站稿件管理确认是否已投稿"
        ),
        Err(e) => tracing::warn!(error = %e, "标记投稿结果未知的切片失败"),
    }

    if let Some(configuration) =
        repositories::register_bilibili_cookie(&conn_pool, &user_cookie).await?
    {
        tracing::info!(
            cookie_file = %configuration.value,
            "registered CLI Bilibili cookie file for Web UI"
        );
    }

    let mut loaded_config = if let Some(path) = config_path.as_deref() {
        let config = Config::load(path)?;
        tracing::info!(config = %path.display(), "loaded server config file");
        config
    } else {
        repositories::get_config(&conn_pool).await?
    };
    // CLI `--proxy` 优先于配置文件里的代理：`entry::serve` 已把它写进程级配置。
    if let Some(proxy) = crate::entry::server_proxy() {
        loaded_config.proxy = Some(proxy);
    }
    if let Some(proxy) = &loaded_config.proxy {
        tracing::info!(
            proxy = %redact_proxy_url(proxy),
            "服务端代理已配置（录制拉流与上传投稿共用）"
        );
    }
    tools::set_configured_ffmpeg(loaded_config.ffmpeg_path.as_deref());
    tools::set_configured_render_fonts(loaded_config.render_fonts_dir.as_deref());
    tools::warn_legacy_danmaku_factory_path(loaded_config.danmaku_factory_path.as_deref());
    if cfg!(windows) {
        tracing::info!(
            create_no_window = biliup::tools::hides_console_windows(),
            "child processes get CREATE_NO_WINDOW only when this process has no console"
        );
    }

    let config = Arc::new(RwLock::new(loaded_config));
    server::auto_clip::runner::install(conn_pool.clone(), config.clone()).await;
    let download_manager = DownloadManager::new(
        config
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .pool1_size,
        config
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .pool2_size,
        conn_pool.clone(),
    );
    let service_register = ServiceRegister::new(
        conn_pool.clone(),
        config.clone(),
        download_manager,
        log_handle,
    )
    .await;
    // 清理任务在 ServiceRegister 之后启动：水位暂停/恢复要用到 DownloadManager。
    let _sweeper = server::workbench::retention::spawn_sweeper(
        conn_pool.clone(),
        config.clone(),
        service_register.managers.clone(),
    );

    if let Some(path) = config_path.as_deref() {
        import_config_streamers(path, &service_register).await?;
    } else {
        import_database_streamers(&service_register).await?;
    }

    let fleet = server::fleet::start(&fleet, &service_register).await?;

    tracing::info!("migrations successfully ran, initializing axum server...");
    ApplicationController::serve(
        listener,
        auth,
        secure_session_cookie,
        desktop_token,
        service_register,
        fleet,
        shutdown,
    )
    .await
    .attach("could not initialize application routes")?;
    Ok(())
}

/// 代理 URL 脱敏：只留 `scheme://host:port`，账密绝不能进日志
///（代理 URL 的标准写法允许 `http://user:password@host:port`）。
fn redact_proxy_url(proxy: &str) -> String {
    match proxy.split_once("://") {
        Some((scheme, rest)) => match rest.rsplit_once('@') {
            Some((_, host)) => format!("{scheme}://{host}"),
            None => proxy.to_string(),
        },
        None => proxy.to_string(),
    }
}

fn validate_server_exposure(addr: SocketAddr, auth: bool) -> AppResult<()> {
    if !addr.ip().is_loopback() && !auth {
        bail!(AppError::Custom(format!(
            "refusing to expose the unauthenticated Web API on {addr}; use a loopback bind address or enable --auth"
        )));
    }
    Ok(())
}

async fn import_config_streamers(path: &Path, service_register: &ServiceRegister) -> AppResult<()> {
    let streamers: Vec<_> = {
        let config = service_register
            .config
            .read()
            .unwrap_or_else(|error| error.into_inner());
        config
            .streamers
            .iter()
            .flat_map(|(remark, streamer)| {
                let global_uploader = config.uploader.clone();
                streamer
                    .url
                    .iter()
                    .map(|url| {
                        (
                            remark.clone(),
                            url.clone(),
                            streamer.clone(),
                            global_uploader.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    };

    let mut imported = 0usize;
    // 单个房间失败只记 error 并跳过，继续导入其余房间：一个房间的数据问题
    // （甚至一次瞬态 DB 抖动）不能升级成整个服务无法启动。
    let mut failed: Vec<String> = Vec::new();
    for (remark, url, streamer, global_uploader) in streamers {
        let outcome: AppResult<()> = async {
            // 先把纯数据部分算完：房间行本身不在这里写库。上传模板的 `tid`/`dtime`
            // 越界校验在 `to_upload_streamer_insert`（下面 `import_upload_config` 内）完成，
            // 必须在写库之前触发，否则本次刚新建的 `config:{remark}` 模板会留下脏行。
            let insert = to_live_streamer_insert(&remark, &url, &streamer, None)?;
            // 本次导入对数据库做的改动，`add_room` 失败时按相反顺序撤销：
            // 直播间（新建的删掉、已有的写回快照）与本次的 `config:{remark}` 模板
            // （新建的删掉、覆盖已有的写回旧值）都要回到导入前的样子。
            let upload_upsert =
                import_upload_config(&remark, &streamer, global_uploader, service_register).await?;
            let upload_id = upload_upsert.as_ref().map(|cfg| cfg.streamer.id);
            let upserted = repositories::upsert_live_streamer_by_url(
                &service_register.pool,
                InsertLiveStreamer {
                    upload_streamers_id: upload_id,
                    ..insert
                },
            )
            .await;
            let upserted = match upserted {
                Ok(upserted) => upserted,
                Err(error) => {
                    // 直播间一行都没写成：只需要撤掉/还原本次的上传模板。
                    rollback_upload_template(
                        &service_register.pool,
                        upload_upsert.as_ref(),
                        &remark,
                        &url,
                    )
                    .await;
                    return Err(error);
                }
            };
            let room = service_register.worker(
                upserted.streamer.clone(),
                upload_upsert.as_ref().map(|cfg| cfg.streamer.clone()),
            );
            match service_register.managers.add_room(room).await {
                Ok(()) => {}
                Err(error) => {
                    // 顺序：先删/还原直播间行，再处理模板（模板可能被直播间引用）。
                    rollback_imported_room(
                        &service_register.pool,
                        &upserted,
                        upload_upsert.as_ref(),
                    )
                    .await;
                    return Err(Report::new(AppError::Custom(error.to_string())));
                }
            }
            Ok(())
        }
        .await;
        match outcome {
            Ok(()) => imported += 1,
            Err(error) => {
                let reason = format!("{error:#}");
                tracing::error!(remark, url, reason, "导入配置主播失败，已跳过该房间");
                failed.push(format!("{remark}（{url}）：{reason}"));
            }
        }
    }
    if failed.is_empty() {
        tracing::info!(config = %path.display(), imported, "imported config streamers");
    } else {
        // 启动成功后在日志里汇总列出失败的房间（前端汇总展示由前端分片接）。
        tracing::warn!(
            config = %path.display(),
            imported,
            failed = failed.len(),
            failed_rooms = ?failed,
            "启动导入完成，但有房间导入失败（已跳过，不影响服务启动）"
        );
    }
    Ok(())
}

async fn import_database_streamers(service_register: &ServiceRegister) -> AppResult<()> {
    let streamers = repositories::get_all_streamer(&service_register.pool).await?;
    let mut imported = 0usize;
    // 单个房间失败只记 error 并跳过，继续导入其余房间：一个脏房间不能把整个服务砖掉。
    let mut failed: Vec<String> = Vec::new();
    for live_streamer in streamers {
        let outcome: AppResult<()> = async {
            let upload_config =
                repositories::get_upload_config(&service_register.pool, live_streamer.id).await?;

            service_register
                .managers
                .add_room(service_register.worker(live_streamer.clone(), upload_config))
                .await?;
            Ok(())
        }
        .await;
        match outcome {
            Ok(()) => imported += 1,
            Err(error) => {
                let reason = format!("{error:#}");
                tracing::error!(
                    id = live_streamer.id,
                    url = live_streamer.url,
                    reason,
                    "从数据库导入主播失败，已跳过该房间"
                );
                failed.push(format!(
                    "{}（{}）：{reason}",
                    live_streamer.remark, live_streamer.url
                ));
            }
        }
    }
    if failed.is_empty() {
        tracing::info!(imported, "imported database streamers");
    } else {
        // 启动成功后在日志里汇总列出失败的房间（前端汇总展示由前端分片接）。
        tracing::warn!(
            imported,
            failed = failed.len(),
            failed_rooms = ?failed,
            "启动导入完成，但有房间导入失败（已跳过，不影响服务启动）"
        );
    }
    Ok(())
}

async fn import_upload_config(
    remark: &str,
    streamer: &StreamerConfig,
    global_uploader: Option<String>,
    service_register: &ServiceRegister,
) -> AppResult<Option<repositories::UpsertedUploadStreamer>> {
    let Some(payload) = to_upload_streamer_insert(remark, streamer, global_uploader)? else {
        return Ok(None);
    };

    repositories::upsert_upload_streamer_by_template_name(&service_register.pool, payload)
        .await
        .map(Some)
}

/// `add_room` 失败后的补偿：把这次导入对数据库的改动撤掉，失败只记 error。
///
/// 顺序很重要：先处理直播间，再处理模板。模板可能被直播间行通过
/// `upload_streamers_id` 引用（且 `ON DELETE CASCADE`），必须先解开引用再回滚模板。
///
/// - 直播间是本次新建的：删掉它（`upserted.inserted`）；
/// - 直播间本来就有：写回 `upserted.previous` 里的快照值。只“不删”是不够的——
///   upsert 已经把用户的 remark / 处理器 / 上传模板关联覆盖成配置文件里的值；
/// - 模板：本次新建的删掉；命中已有行的把 `previous` 旧值写回。
///   同一个 remark 的多个 URL 共用一个模板，第一条导入成功后模板就被引用了，
///   所以删除是「没人引用才删」，不会连带删掉已导入成功的房间。
async fn rollback_imported_room(
    pool: &ConnectionPool,
    upserted: &repositories::UpsertedStreamer,
    upload_upsert: Option<&repositories::UpsertedUploadStreamer>,
) {
    let id = upserted.streamer.id;
    let url = upserted.streamer.url.clone();
    if upserted.inserted {
        match repositories::del_streamer(pool, id).await {
            Ok(_) => tracing::info!(id, url, "回滚本次导入新建的直播间行"),
            Err(error) => tracing::error!(
                id,
                url,
                reason = %format!("{error:#}"),
                "回滚导入新建的直播间行失败，留下一条脏行"
            ),
        }
    } else if let Some(previous) = upserted.previous.clone() {
        match repositories::restore_live_streamer(pool, previous).await {
            Ok(_) => tracing::info!(id, url, "已把直播间恢复成导入前的配置"),
            Err(error) => tracing::error!(
                id,
                url,
                reason = %format!("{error:#}"),
                "恢复导入前的直播间配置失败，保留导入写入的值"
            ),
        }
    }
    // 直播间先删/还原完，再回滚模板（此时模板的直播间引用已解开）。
    rollback_upload_template(pool, upload_upsert, &upserted.streamer.remark, &url).await;
}

/// 回滚本次的 `config:{remark}` 上传模板。直播间写入失败或加入监控失败后调用；
/// 调用前必须已经删掉/还原了引用它的直播间行。
///
/// 配置导入虽然独占 `config:{remark}` 这个名字，每次启动都会按配置文件重写，但用户
/// 可见状态仍须在导入失败时恢复到导入前：新建的模板删掉，覆盖已有模板的把 `previous`
/// 旧值写回，而不是因为「下次启动照样覆盖」就不还原。
async fn rollback_upload_template(
    pool: &ConnectionPool,
    upload_upsert: Option<&repositories::UpsertedUploadStreamer>,
    remark: &str,
    url: &str,
) {
    let Some(upload) = upload_upsert else {
        return;
    };
    if !upload.inserted {
        if let Some(previous) = upload.previous.clone() {
            match repositories::restore_upload_streamer(pool, previous).await {
                Ok(_) => tracing::info!(url, remark, "已把覆盖的上传模板恢复成导入前的配置"),
                Err(error) => tracing::error!(
                    url,
                    remark,
                    reason = %format!("{error:#}"),
                    "恢复导入前的上传模板失败，保留导入写入的值"
                ),
            }
        }
        return;
    }
    let upload_id = upload.streamer.id;
    match repositories::del_upload_streamer_if_unused(pool, upload_id).await {
        Ok(true) => tracing::info!(upload_id, url, remark, "回滚本次导入新建的上传模板"),
        Ok(false) => tracing::info!(
            upload_id,
            url,
            remark,
            "上传模板仍被其它直播间或切片引用，保留不删"
        ),
        Err(error) => tracing::error!(
            upload_id,
            url,
            remark,
            reason = %format!("{error:#}"),
            "回滚导入新建的上传模板失败，留下一条脏行"
        ),
    }
}

fn to_upload_streamer_insert(
    remark: &str,
    streamer: &StreamerConfig,
    global_uploader: Option<String>,
) -> AppResult<Option<InsertUploadStreamer>> {
    let uploader = streamer.uploader.clone().or(global_uploader);
    if is_noop_uploader(uploader.as_deref()) {
        return Ok(None);
    }

    if !has_upload_config(streamer) && uploader.is_none() {
        return Ok(None);
    }

    Ok(Some(InsertUploadStreamer {
        id: None,
        template_name: format!("config:{remark}"),
        title: streamer.title.clone(),
        tid: streamer
            .tid
            .map(|value| {
                u16::try_from(value).map_err(|_| {
                    Report::new(AppError::Custom(format!(
                        "streamer {remark} tid 超出 u16 范围: {value}"
                    )))
                })
            })
            .transpose()?,
        tid_v2: streamer.tid_v2,
        copyright: streamer.copyright,
        copyright_source: streamer.copyright_source.clone(),
        cover_path: streamer
            .cover_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        description: streamer.description.clone(),
        dynamic: streamer.dynamic.clone(),
        dtime: streamer
            .dtime
            .map(|value| {
                u32::try_from(value).map_err(|_| {
                    Report::new(AppError::Custom(format!(
                        "streamer {remark} dtime 超出 u32 范围: {value}"
                    )))
                })
            })
            .transpose()?,
        dolby: streamer.dolby,
        hires: streamer.hires,
        charging_pay: streamer.charging_pay,
        no_reprint: streamer.no_reprint,
        uploader,
        user_cookie: streamer.user_cookie.clone(),
        tags: streamer.tags.clone().unwrap_or_default(),
        credits: streamer
            .credits
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .change_context(AppError::Unknown)?,
        up_selection_reply: streamer.up_selection_reply,
        up_close_reply: streamer.up_close_reply,
        up_close_danmu: streamer.up_close_danmu,
        extra_fields: streamer.extra_fields.clone(),
        is_only_self: streamer.is_only_self,
    }))
}

fn has_upload_config(streamer: &StreamerConfig) -> bool {
    streamer.title.is_some()
        || streamer.tid.is_some()
        || streamer.tid_v2.is_some()
        || streamer.copyright.is_some()
        || streamer.copyright_source.is_some()
        || streamer.cover_path.is_some()
        || streamer.description.is_some()
        || streamer.credits.is_some()
        || streamer.dynamic.is_some()
        || streamer.dtime.is_some()
        || streamer.dolby.is_some()
        || streamer.hires.is_some()
        || streamer.charging_pay.is_some()
        || streamer.no_reprint.is_some()
        || streamer.up_selection_reply.is_some()
        || streamer.up_close_reply.is_some()
        || streamer.up_close_danmu.is_some()
        || streamer.is_only_self.is_some()
        || streamer.user_cookie.is_some()
        || streamer.tags.is_some()
        || streamer.extra_fields.is_some()
}

fn to_live_streamer_insert(
    remark: &str,
    url: &str,
    streamer: &StreamerConfig,
    upload_streamers_id: Option<i64>,
) -> AppResult<InsertLiveStreamer> {
    Ok(InsertLiveStreamer {
        url: url.to_string(),
        remark: remark.to_string(),
        filename_prefix: streamer.filename_prefix.clone(),
        time_range: streamer.time_range.clone(),
        upload_streamers_id,
        format: streamer.format.clone(),
        override_cfg: streamer
            .override_cfg
            .clone()
            .map(|cfg| serde_json::from_value(serde_json::Value::Object(cfg.into_iter().collect())))
            .transpose()
            .change_context(AppError::Unknown)?,
        preprocessor: streamer.preprocessor.clone(),
        segment_processor: streamer.segment_processor.clone(),
        downloaded_processor: streamer.downloaded_processor.clone(),
        postprocessor: streamer.postprocessor.clone(),
        opt_args: streamer
            .opt_args
            .as_ref()
            .map(|args| serde_json::Value::Array(args.iter().cloned().map(Into::into).collect())),
        excluded_keywords: streamer.excluded_keywords.as_ref().map(|keywords| {
            serde_json::Value::Array(keywords.iter().cloned().map(Into::into).collect())
        }),
    })
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum UploadLine {
    Bldsa,
    Cnbldsa,
    Andsa,
    Atdsa,
    Bda2,
    Cnbd,
    Anbd,
    Atbd,
    Tx,
    Cntx,
    Antx,
    Attx,
    Txa,
    Alia,
    Estx,
    Akbd,
}

#[cfg(test)]
mod server_exposure_tests {
    use super::{redact_proxy_url, validate_server_exposure};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    /// I13：代理 URL 进日志前必须脱敏，账密不能原样写进日志。
    #[test]
    fn proxy_urls_are_redacted_before_logging() {
        assert_eq!(
            redact_proxy_url("http://user:password@127.0.0.1:7890"),
            "http://127.0.0.1:7890"
        );
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:7890"),
            "http://127.0.0.1:7890"
        );
        assert_eq!(redact_proxy_url("not a url"), "not a url");
    }

    #[test]
    fn unauthenticated_server_is_limited_to_loopback() {
        for ip in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            assert!(validate_server_exposure(SocketAddr::new(ip, 19159), false).is_ok());
        }
        assert!(
            validate_server_exposure(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 19159),
                false,
            )
            .is_err()
        );
    }

    /// The Web administrator is bootstrapped over the network on first visit, so
    /// an authenticated server must start on a non-loopback bind even when no
    /// administrator exists yet — a container or headless host has no way to
    /// reach a loopback-only bind to initialize one.
    #[test]
    fn authenticated_server_can_bind_non_loopback_before_bootstrap() {
        assert!(
            validate_server_exposure(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 19159),
                true,
            )
            .is_ok()
        );
    }
}

#[cfg(test)]
mod tid_v2_config_tests {
    use super::{has_upload_config, to_upload_streamer_insert};
    use crate::server::config::StreamerConfig;

    #[test]
    fn upload_insert_propagates_tid_v2() {
        let streamer = StreamerConfig {
            tid: Some(95),
            tid_v2: Some(2102),
            tags: Some(vec!["tag".into()]),
            ..Default::default()
        };
        assert!(has_upload_config(&streamer));
        let insert = to_upload_streamer_insert("demo", &streamer, None)
            .unwrap()
            .expect("should create insert");
        assert_eq!(insert.tid, Some(95));
        assert_eq!(insert.tid_v2, Some(2102));
    }

    #[test]
    fn upload_insert_tid_only_keeps_tid_v2_none() {
        let streamer = StreamerConfig {
            tid: Some(171),
            ..Default::default()
        };
        let insert = to_upload_streamer_insert("demo", &streamer, None)
            .unwrap()
            .expect("should create insert");
        assert_eq!(insert.tid, Some(171));
        assert!(insert.tid_v2.is_none());
    }
}

/// 配置导入的补偿：`add_room` 失败时，本次新建的直播间与 `config:{remark}` 模板都要撤掉；
/// 已有直播间要写回导入前的快照，而不是「只保住行不删」。
///
/// 这里直接驱动导入的写库步骤 + 回滚步骤：真实的 `add_room` 在测试里几乎不会失败
/// （`General` 插件匹配任意 http 地址），失败原因不在本模块的覆盖范围内。
#[cfg(test)]
mod config_import_rollback_tests {
    use super::{import_config_streamers, rollback_imported_room, rollback_upload_template};
    use crate::server::config::{Config, StreamerConfig};
    use crate::server::core::download_manager::DownloadManager;
    use crate::server::infrastructure::connection_pool::ConnectionManager;
    use crate::server::infrastructure::models::live_streamer::InsertLiveStreamer;
    use crate::server::infrastructure::models::upload_streamer::InsertUploadStreamer;
    use crate::server::infrastructure::repositories;
    use crate::server::infrastructure::service_register::ServiceRegister;
    use std::path::Path;
    use std::sync::{Arc, RwLock};
    use tracing_subscriber::{EnvFilter, reload};

    async fn register() -> (tempfile::TempDir, ServiceRegister) {
        let dir = tempfile::tempdir().unwrap();
        let pool = ConnectionManager::new_pool(dir.path().join("data.sqlite3").to_str().unwrap())
            .await
            .unwrap();
        let config = Arc::new(RwLock::new(Config::default()));
        let managers = DownloadManager::new(1, 1, pool.clone());
        let (_layer, log_handle) = reload::Layer::new(EnvFilter::new("info"));
        let register = ServiceRegister::new(pool, config, managers, log_handle).await;
        (dir, register)
    }

    fn template(name: &str) -> InsertUploadStreamer {
        InsertUploadStreamer {
            id: None,
            template_name: name.into(),
            title: Some("配置文件里的标题".into()),
            tid: None,
            tid_v2: None,
            copyright: None,
            copyright_source: None,
            cover_path: None,
            description: None,
            dynamic: None,
            dtime: None,
            dolby: None,
            hires: None,
            charging_pay: None,
            no_reprint: None,
            uploader: Some("bili_web".into()),
            user_cookie: None,
            tags: Vec::new(),
            credits: None,
            up_selection_reply: None,
            up_close_reply: None,
            up_close_danmu: None,
            extra_fields: None,
            is_only_self: None,
        }
    }

    fn room(url: &str, remark: &str, upload_id: Option<i64>) -> InsertLiveStreamer {
        InsertLiveStreamer {
            url: url.into(),
            remark: remark.into(),
            filename_prefix: None,
            time_range: None,
            upload_streamers_id: upload_id,
            format: None,
            override_cfg: None,
            preprocessor: None,
            segment_processor: None,
            downloaded_processor: None,
            postprocessor: None,
            opt_args: None,
            excluded_keywords: None,
        }
    }

    async fn count(register: &ServiceRegister, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&register.pool)
            .await
            .unwrap()
    }

    /// `add_room` 失败后的回滚：本次新建的直播间和本次新建的模板都不能留在库里。
    #[tokio::test]
    async fn failed_room_creation_rolls_back_the_new_room_and_its_template() {
        let (_dir, register) = register().await;
        let upload = repositories::upsert_upload_streamer_by_template_name(
            &register.pool,
            template("config:新房间"),
        )
        .await
        .unwrap();
        assert!(upload.inserted);
        let upserted = repositories::upsert_live_streamer_by_url(
            &register.pool,
            room("https://a/1", "新房间", Some(upload.streamer.id)),
        )
        .await
        .unwrap();
        assert!(upserted.inserted);

        rollback_imported_room(&register.pool, &upserted, Some(&upload)).await;

        assert_eq!(
            count(&register, "SELECT COUNT(*) FROM livestreamers").await,
            0,
            "加不进监控的新建直播间要回滚，不能留脏行"
        );
        assert_eq!(
            count(&register, "SELECT COUNT(*) FROM uploadstreamers").await,
            0,
            "本次新建的 config: 模板也要一起回滚"
        );
    }

    /// 已有直播间走回滚时是「写回快照」，不是「只不删」。
    #[tokio::test]
    async fn failed_import_restores_the_existing_room_instead_of_just_keeping_it() {
        let (_dir, register) = register().await;
        let url = "https://a/2";
        let user_template = repositories::upsert_upload_streamer_by_template_name(
            &register.pool,
            template("用户自己的模板"),
        )
        .await
        .unwrap();
        let original = repositories::upsert_live_streamer_by_url(
            &register.pool,
            room(url, "用户原名", Some(user_template.streamer.id)),
        )
        .await
        .unwrap();
        assert!(original.inserted);

        // 导入过程：先 upsert 模板、再覆盖直播间，然后 add_room 失败。
        let imported_template = repositories::upsert_upload_streamer_by_template_name(
            &register.pool,
            template("config:配置文件名字"),
        )
        .await
        .unwrap();
        assert!(imported_template.inserted);
        let overwritten = repositories::upsert_live_streamer_by_url(
            &register.pool,
            room(url, "配置文件名字", Some(imported_template.streamer.id)),
        )
        .await
        .unwrap();
        assert!(!overwritten.inserted);
        assert_eq!(overwritten.streamer.remark, "配置文件名字");

        rollback_imported_room(&register.pool, &overwritten, Some(&imported_template)).await;

        let stored = repositories::get_streamer(&register.pool, original.streamer.id)
            .await
            .unwrap();
        assert_eq!(
            stored.remark, "用户原名",
            "已有直播间要恢复快照值，而不是留着被覆盖的名字"
        );
        assert_eq!(
            stored.upload_streamers_id,
            Some(user_template.streamer.id),
            "上传模板关联也要恢复成用户原来的那份"
        );
        assert_eq!(
            count(&register, "SELECT COUNT(*) FROM livestreamers").await,
            1,
            "已有直播间不能被删"
        );
        assert_eq!(
            count(
                &register,
                "SELECT COUNT(*) FROM uploadstreamers WHERE template_name = 'config:配置文件名字'"
            )
            .await,
            0,
            "本次新建的 config: 模板要回滚"
        );
        assert_eq!(
            count(
                &register,
                "SELECT COUNT(*) FROM uploadstreamers WHERE template_name = '用户自己的模板'"
            )
            .await,
            1,
            "用户原有模板不能动"
        );
    }

    /// 同一个 remark 的多个 URL 共用一个 `config:` 模板：第一条导入成功后模板已被引用，
    /// 第二条失败时只能撤直播间，模板必须留着（否则级联删会把第一条删掉）。
    #[tokio::test]
    async fn rollback_keeps_a_template_shared_with_an_imported_room() {
        let (_dir, register) = register().await;
        let shared = repositories::upsert_upload_streamer_by_template_name(
            &register.pool,
            template("config:共享"),
        )
        .await
        .unwrap();
        assert!(shared.inserted);
        // 第一个 URL 导入成功并留在库里（引用模板）。
        repositories::upsert_live_streamer_by_url(
            &register.pool,
            room("https://a/first", "共享", Some(shared.streamer.id)),
        )
        .await
        .unwrap();
        // 第二个 URL：模板命中已有行（inserted=false），直播间是新建的。
        let second_template = repositories::upsert_upload_streamer_by_template_name(
            &register.pool,
            template("config:共享"),
        )
        .await
        .unwrap();
        assert!(!second_template.inserted);
        let second = repositories::upsert_live_streamer_by_url(
            &register.pool,
            room(
                "https://a/second",
                "共享",
                Some(second_template.streamer.id),
            ),
        )
        .await
        .unwrap();
        assert!(second.inserted);

        // 第二条 add_room 失败：只撤它自己新建的直播间行，不动第一条。
        rollback_imported_room(&register.pool, &second, Some(&second_template)).await;
        assert_eq!(
            count(&register, "SELECT COUNT(*) FROM livestreamers").await,
            1,
            "第一条导入成功的房间必须留着"
        );
        let remaining: String = sqlx::query_scalar("SELECT url FROM livestreamers")
            .fetch_one(&register.pool)
            .await
            .unwrap();
        assert_eq!(remaining, "https://a/first");
        assert_eq!(
            count(&register, "SELECT COUNT(*) FROM uploadstreamers").await,
            1,
            "仍被引用的模板不能删"
        );

        // 没有引用之后，同一个模板才允许被回滚删掉。
        sqlx::query("DELETE FROM livestreamers")
            .execute(&register.pool)
            .await
            .unwrap();
        rollback_imported_room(&register.pool, &second, Some(&shared)).await;
        assert_eq!(
            count(&register, "SELECT COUNT(*) FROM uploadstreamers").await,
            0
        );
    }

    /// 已有 `config:` 模板被覆盖 + `add_room` 失败：模板内容恢复旧值、直播间恢复快照；
    /// 同一批导入里新建的模板必须被删掉。
    #[tokio::test]
    async fn add_room_failure_restores_overwritten_template_and_room_and_deletes_new_template() {
        let (_dir, register) = register().await;

        // —— 场景一：已有模板被覆盖，已有直播间被改写 ——
        let mut old_tpl = template("config:覆盖");
        old_tpl.title = Some("用户旧标题".into());
        let existing_tpl =
            repositories::upsert_upload_streamer_by_template_name(&register.pool, old_tpl)
                .await
                .unwrap();
        assert!(existing_tpl.inserted);
        let original_room = repositories::upsert_live_streamer_by_url(
            &register.pool,
            room(
                "https://a/overwrite",
                "用户原名",
                Some(existing_tpl.streamer.id),
            ),
        )
        .await
        .unwrap();
        assert!(original_room.inserted);

        // 导入覆盖：同名模板与新房间关联都写进库。
        let mut new_tpl = template("config:覆盖");
        new_tpl.title = Some("配置文件新标题".into());
        let overwritten_tpl =
            repositories::upsert_upload_streamer_by_template_name(&register.pool, new_tpl)
                .await
                .unwrap();
        assert!(!overwritten_tpl.inserted);
        assert_eq!(
            overwritten_tpl.streamer.title.as_deref(),
            Some("配置文件新标题")
        );
        let overwritten_room = repositories::upsert_live_streamer_by_url(
            &register.pool,
            room(
                "https://a/overwrite",
                "配置文件名字",
                Some(overwritten_tpl.streamer.id),
            ),
        )
        .await
        .unwrap();
        assert!(!overwritten_room.inserted);

        // add_room 失败：先还原直播间，再还原被覆盖的模板。
        rollback_imported_room(&register.pool, &overwritten_room, Some(&overwritten_tpl)).await;

        let tpl_after: String =
            sqlx::query_scalar("SELECT title FROM uploadstreamers WHERE id = ?")
                .bind(existing_tpl.streamer.id)
                .fetch_one(&register.pool)
                .await
                .unwrap();
        assert_eq!(tpl_after, "用户旧标题", "被覆盖的模板要恢复旧内容");
        let room_after = repositories::get_streamer(&register.pool, original_room.streamer.id)
            .await
            .unwrap();
        assert_eq!(room_after.remark, "用户原名", "直播间要恢复快照");
        assert_eq!(
            room_after.upload_streamers_id,
            Some(existing_tpl.streamer.id),
            "直播间的模板关联也要恢复"
        );

        // —— 场景二：本次新建的模板在失败后要删掉 ——
        let created_tpl = repositories::upsert_upload_streamer_by_template_name(
            &register.pool,
            template("config:新建"),
        )
        .await
        .unwrap();
        assert!(created_tpl.inserted);
        let created_room = repositories::upsert_live_streamer_by_url(
            &register.pool,
            room("https://a/new", "新建", Some(created_tpl.streamer.id)),
        )
        .await
        .unwrap();
        rollback_imported_room(&register.pool, &created_room, Some(&created_tpl)).await;
        assert_eq!(
            count(
                &register,
                "SELECT COUNT(*) FROM uploadstreamers WHERE template_name = 'config:新建'"
            )
            .await,
            0,
            "本次新建的模板必须被删"
        );
        // 直接驱动单模板回滚分支（命中已有行时的旧值写回）也覆盖到。
        rollback_upload_template(
            &register.pool,
            Some(&overwritten_tpl),
            "覆盖",
            "https://a/x",
        )
        .await;
        let tpl_after_again: String =
            sqlx::query_scalar("SELECT title FROM uploadstreamers WHERE id = ?")
                .bind(existing_tpl.streamer.id)
                .fetch_one(&register.pool)
                .await
                .unwrap();
        assert_eq!(
            tpl_after_again, "用户旧标题",
            "重复回滚也不能破坏已恢复的旧值"
        );
    }

    /// `to_upload_streamer_insert` 的错误（如 `tid` 越界）必须在写库之前就暴露：
    /// 否则本次新建的 `config:` 模板会作为一条没人用的脏行留下。
    #[tokio::test]
    async fn invalid_room_config_leaves_no_template_behind() {
        let (_dir, register) = register().await;
        register.config.write().unwrap().streamers.insert(
            "坏房间".into(),
            StreamerConfig {
                url: vec!["https://a/bad".into()],
                title: Some("标题".into()),
                tid: Some(u32::from(u16::MAX) + 1),
                uploader: Some("bili_web".into()),
                ..Default::default()
            },
        );

        import_config_streamers(Path::new("config.toml"), &register)
            .await
            .unwrap();

        assert_eq!(
            count(&register, "SELECT COUNT(*) FROM uploadstreamers").await,
            0,
            "越界配置不能留下 config: 模板"
        );
        assert_eq!(
            count(&register, "SELECT COUNT(*) FROM livestreamers").await,
            0
        );
    }
}
