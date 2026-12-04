//! Native CLI entry point: argument parsing, logging and command dispatch.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::OnceLock;

use biliup::uploader::util::SubmitOption;
use clap::Parser;
use error_stack::ResultExt;
use futures::future::BoxFuture;
use time::macros::format_description;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, reload};

use crate::LogHandle;
use crate::cli::{AppError, AppResult, Cli, Commands, FleetOptions, expand_path};
use crate::downloader::{download, generate_json};
use crate::uploader::{
    append, comments, list, login, renew, reply, show, upload_by_command, upload_by_config,
};

pub const DEFAULT_LOG_FILTER: &str = "tower_http=debug,info";
pub const LOG_FILE: &str = "ds_update.log";

static LOG_HANDLE: OnceLock<LogHandle> = OnceLock::new();

/// Fills in the default subcommand: no subcommand, or the legacy `start`, means `server`.
pub fn with_default_command<I, T>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    match args.len() {
        0 => args.extend(["biliup".into(), "server".into()]),
        1 => args.push("server".into()),
        _ if args[1] == "start" => args[1] = "server".into(),
        _ => {}
    }
    args
}

/// Parses command-line arguments (including `argv[0]`) after applying [`with_default_command`].
pub fn parse<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    Cli::try_parse_from(with_default_command(args))
}

/// An explicit `--rust-log` wins over `RUST_LOG`, which wins over [`DEFAULT_LOG_FILTER`].
pub fn log_filter_directives(cli_value: Option<&str>, env_value: Option<&str>) -> String {
    cli_value
        .or(env_value.filter(|value| !value.trim().is_empty()))
        .unwrap_or(DEFAULT_LOG_FILTER)
        .to_owned()
}

pub fn writes_log_file(command: &Commands) -> bool {
    matches!(command, Commands::Server { .. })
}

/// Keeps the log file writer alive; drop it only after the command has finished.
pub struct Logging {
    handle: LogHandle,
    _file_guard: Option<WorkerGuard>,
}

impl Logging {
    pub fn handle(&self) -> LogHandle {
        self.handle.clone()
    }
}

/// Initialises logging for `cli`: console output, plus `ds_update.log` in the
/// working directory for the `server` command.
pub fn init_tracing(cli: &Cli) -> AppResult<Logging> {
    let env = std::env::var("RUST_LOG").ok();
    init_tracing_with(
        &log_filter_directives(cli.rust_log.as_deref(), env.as_deref()),
        writes_log_file(&cli.command),
    )
}

/// Installs the global subscriber on the first call. Later calls in the same
/// process keep the existing layers and only
/// swap the filter.
///
/// `try_init()` 失败（进程里已有别的 subscriber）时返回错误，绝不返回一个
/// 指向未安装 layer 的“死”日志句柄：那支句柄一路传进 `serve_on`、交给
/// `ServiceRegister` 后，Web UI 上调日志级别调的是一个不存在的 layer，
/// 静默无效。调用方应在此时报错退出，或复用已有的句柄。
pub fn init_tracing_with(filter: &str, log_file: bool) -> AppResult<Logging> {
    if let Some(handle) = LOG_HANDLE.get() {
        let _ = handle.modify(|current| *current = EnvFilter::new(filter));
        return Ok(Logging {
            handle: handle.clone(),
            _file_guard: None,
        });
    }

    let timer = tracing_subscriber::fmt::time::LocalTime::new(format_description!(
        "[year]-[month]-[day] [hour]:[minute]:[second]"
    ));
    let (filter_layer, handle) = reload::Layer::new(EnvFilter::new(filter));

    let (file_layer, file_guard) = if log_file {
        let file_appender = tracing_appender::rolling::never(".", LOG_FILE);
        let (file_writer, file_guard) = tracing_appender::non_blocking(file_appender);
        let file_layer = tracing_subscriber::fmt::layer()
            .with_timer(timer.clone())
            .with_writer(file_writer)
            .with_ansi(false);
        (Some(file_layer), Some(file_guard))
    } else {
        (None, None)
    };

    let installed = tracing_subscriber::registry()
        .with(filter_layer)
        .with(tracing_subscriber::fmt::layer().with_timer(timer))
        .with(file_layer)
        .try_init()
        .is_ok();
    if !installed {
        return Err(AppError::Custom(
            "日志订阅器已被外部安装，无法安装本进程的日志层；返回的句柄会指向一个未安装的 layer，Web UI 调日志级别将静默无效".into(),
        )
        .into());
    }
    let _ = LOG_HANDLE.set(handle.clone());
    Ok(Logging {
        handle,
        _file_guard: file_guard,
    })
}

/// Initialises logging and runs the command described by `cli`.
pub async fn run(cli: Cli) -> AppResult<()> {
    // Sidecar 契约：数据目录必须在 init_tracing 之前创建并切换，否则
    // ds_update.log / data/data.sqlite3 / 录像会落到宿主工作目录而非 dataDir。
    if let Some(dir) = std::env::var_os("AMOEBA_DATA_DIR") {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::env::set_current_dir(&dir))
            .change_context(AppError::Unknown)
            .attach_with(|| format!("could not switch to AMOEBA_DATA_DIR {}", dir.display()))?;
    }
    let logging = init_tracing(&cli)?;
    dispatch(cli, logging.handle()).await
}

/// 代理配置在命令分发前校验，非法时直接失败，不让客户端静默退回直连。
fn validate_cli_proxy(proxy: Option<&str>) -> AppResult<()> {
    match proxy {
        Some(proxy) => biliup::validate_proxy(proxy)
            .map_err(|reason| AppError::Custom(format!("代理地址无效：{reason}")).into()),
        None => Ok(()),
    }
}

/// Runs the command described by `cli`. Logging must already be initialised;
/// `log_handle` lets the Web UI change the log level at runtime.
pub async fn dispatch(cli: Cli, log_handle: LogHandle) -> AppResult<()> {
    let user_cookie = expand_path(cli.user_cookie);
    let proxy = cli.proxy.as_deref();
    // 先校验代理再进命令：客户端对非法代理的处理是「记日志后退回直连」，
    // 依赖代理换出口 IP 的用户会因此悄悄走真实地址。这里直接拒绝。
    validate_cli_proxy(proxy)?;

    match cli.command {
        Commands::Login => login(user_cookie, proxy).await?,
        Commands::Renew => renew(user_cookie, proxy).await?,
        Commands::Upload {
            video_path,
            config: None,
            line,
            limit,
            studio,
            submit,
        } => {
            let video_path: Vec<_> = video_path.into_iter().map(expand_path).collect();
            upload_by_command(
                studio,
                user_cookie,
                video_path,
                line,
                limit,
                submit.unwrap_or(SubmitOption::App),
                proxy,
            )
            .await?
        }
        Commands::Upload {
            video_path: _,
            config: Some(config),
            submit,
            ..
        } => upload_by_config(expand_path(config), user_cookie, submit, proxy).await?,
        Commands::Append {
            video_path,
            vid,
            line,
            limit,
            studio: _,
            submit,
        } => {
            let video_path: Vec<_> = video_path.into_iter().map(expand_path).collect();
            append(
                user_cookie,
                vid,
                video_path,
                line,
                limit,
                submit.unwrap_or(SubmitOption::App),
                proxy,
            )
            .await?
        }
        Commands::Show { vid } => show(user_cookie, vid, proxy).await?,
        Commands::Comments { vid, sort, pn, ps } => {
            comments(user_cookie, vid, sort, pn, ps, proxy).await?
        }
        Commands::Reply {
            vid,
            rpid,
            message,
            execute,
        } => reply(user_cookie, vid, rpid, message, execute, proxy).await?,
        Commands::DumpFlv { file_name } => generate_json(expand_path(file_name))?,
        Commands::Download {
            url,
            output,
            split_size,
            split_time,
        } => download(&url, output, split_size, split_time).await?,
        Commands::Server {
            bind,
            port,
            auth,
            secure_session_cookie,
            config,
            controller,
            relay_listen,
            relay_url,
            shutdown_on_stdin_eof,
            no_fleet,
        } => {
            // Sidecar 密钥与工具路径只从环境变量读取，不新增明文命令行参数，
            // 避免令牌出现在进程列表 / shell 历史里。
            let desktop_token = std::env::var("AMOEBA_DESKTOP_TOKEN")
                .ok()
                .filter(|token| !token.is_empty());
            let ffmpeg = std::env::var_os("AMOEBA_FFMPEG_PATH").map(PathBuf::from);
            let render_tools_dir =
                std::env::var_os("AMOEBA_RENDER_TOOLS_DIR").map(PathBuf::from);
            let enabled = |name: &str| {
                std::env::var(name)
                    .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "yes"))
            };
            let stdin_eof = shutdown_on_stdin_eof || enabled("AMOEBA_SHUTDOWN_ON_STDIN_EOF");
            let no_fleet = no_fleet || enabled("AMOEBA_NO_FLEET");
            let shutdown = if stdin_eof {
                Some(crate::cli::shutdown_signal_with_stdin_eof())
            } else {
                None
            };
            serve(ServeOptions {
                bind,
                port,
                auth,
                secure_session_cookie,
                desktop_token,
                config,
                // 分片 C 的透传点：CLI `--proxy` 原样进 ServeOptions.proxy，
                // `serve()` 再经进程级配置覆盖 Config.proxy。不要在这里丢弃它。
                proxy: proxy.map(str::to_owned),
                user_cookie,
                work_dir: None,
                log_handle,
                listener: None,
                shutdown,
                ffmpeg,
                render_tools_dir,
                fleet: FleetOptions {
                    controller,
                    relay_listen,
                    relay_urls: relay_url,
                    disabled: no_fleet,
                },
            })
            .await?
        }
        Commands::User { action } => crate::web_user_cli::run(action).await?,
        Commands::Node {
            action,
            ticket_file,
            ticket_env,
            ticket_stdin,
        } => {
            let (action, ticket_from_argv) =
                resolve_node_ticket(action, ticket_file, ticket_env, ticket_stdin)?;
            crate::node_cli::run(action).await?;
            if ticket_from_argv {
                println!(
                    "提示：票据是通过命令行传入的，已留在 shell 历史与进程记录里，\
                     建议清理（如 bash/zsh 用 history -d 删掉这一条，或清空相关历史）。"
                );
            }
        }
        Commands::Season(args) => crate::season_cli::run(args, user_cookie, proxy).await?,
        Commands::List {
            is_pubing,
            pubed,
            not_pubed,
            from_page,
            max_pages,
        } => {
            list(
                user_cookie,
                is_pubing,
                pubed,
                not_pubed,
                proxy,
                from_page,
                max_pages,
            )
            .await?
        }
    };
    Ok(())
}

/// 把 `node join` 的票据来源解析成最终票据。票据不要写进命令行历史：
/// 优先用 --ticket-file / --ticket-env / --ticket-stdin；同时给多个来源
/// 或一个都没给时报错。返回的 bool 表示票据是否来自命令行参数（来自
/// 命令行时，成功后要提示用户清理 shell 历史）。
/// 注意：`NodeAction::Join` 保持原形（`ticket: String`），票据来源选项挂
/// 在 `Commands::Node` 上——`node_cli.rs` 不在本分片文件清单内，Join 加
/// 字段会让它编译失败。
pub(crate) fn resolve_node_ticket(
    action: crate::cli::NodeAction,
    ticket_file: Option<PathBuf>,
    ticket_env: Option<String>,
    ticket_stdin: bool,
) -> AppResult<(crate::cli::NodeAction, bool)> {
    use crate::cli::NodeAction;
    use std::io::BufRead;
    let NodeAction::Join {
        ticket,
        allow_hooks,
        ..
    } = action
    else {
        if ticket_file.is_some() || ticket_env.is_some() || ticket_stdin {
            return Err(error_stack::Report::new(AppError::Custom(
                "票据来源选项（--ticket-file / --ticket-env / --ticket-stdin）只对 `node join` 有效".to_string(),
            )));
        }
        return Ok((action, false));
    };
    let mut sources = 0u8;
    if !ticket.is_empty() {
        sources += 1;
    }
    if ticket_file.is_some() {
        sources += 1;
    }
    if ticket_env.is_some() {
        sources += 1;
    }
    if ticket_stdin {
        sources += 1;
    }
    if sources > 1 {
        return Err(error_stack::Report::new(AppError::Custom(
            "node join 的票据只能给一个来源：命令行参数、--ticket-file、--ticket-env、--ticket-stdin 四选一".to_string(),
        )));
    }
    let ticket_from_argv = !ticket.is_empty();
    let ticket = if !ticket.is_empty() {
        ticket
    } else if let Some(path) = ticket_file {
        std::fs::read_to_string(&path)
            .map_err(|e| {
                error_stack::Report::new(AppError::Custom(format!(
                    "读取票据文件 {} 失败：{e}",
                    path.display()
                )))
            })?
            .trim()
            .to_string()
    } else if let Some(name) = ticket_env {
        std::env::var(&name)
            .map_err(|_| {
                error_stack::Report::new(AppError::Custom(format!(
                    "环境变量 {name} 未设置，无法读取加入票据"
                )))
            })?
            .trim()
            .to_string()
    } else if ticket_stdin {
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .change_context_lazy(|| AppError::Unknown)?;
        line.trim().to_string()
    } else {
        return Err(error_stack::Report::new(AppError::Custom(
            "node join 需要一个加入票据：直接传参（会进 shell 历史，不推荐）\
             或用 --ticket-file <PATH> / --ticket-env <NAME> / --ticket-stdin 传入"
                .to_string(),
        )));
    };
    if ticket.is_empty() {
        return Err(error_stack::Report::new(AppError::Custom(
            "加入票据为空".to_string(),
        )));
    }
    Ok((
        NodeAction::Join {
            ticket,
            allow_hooks,
        },
        ticket_from_argv,
    ))
}

/// Options for [`serve`]; the fields mirror `biliup server`.
pub struct ServeOptions {
    pub bind: String,
    pub port: u16,
    pub auth: bool,
    pub secure_session_cookie: bool,
    /// 桌面壳的本地服务访问令牌（I22）：每次启动随机生成，只注入自己的 WebView。
    /// `Some` 时 `/v1` 业务接口要求 `X-Desktop-Token` header（封面/头像图片除外）；
    /// 静态 SPA 与短链桥接不走这一层。服务器部署 / CLI 为 `None`（沿用账号鉴权）。
    pub desktop_token: Option<String>,
    pub config: Option<PathBuf>,
    /// 服务端代理（CLI `--proxy` 的值，由分片 C 在 `dispatch` 的 server 分支里
    /// 从 `cli.proxy` 透传过来）：`serve()` 在 `serve_on` 加载配置后用它覆盖
    /// [`Config::proxy`]，再一路传到 StreamGears、`StatelessClient`、
    /// `login_by_cookies`。`None` = 用配置文件里的代理（或直连）。
    /// 接口约定：分片 C 只负责把 `cli.proxy` 原样放进本字段，不做二次校验
    /// （`dispatch` 入口已校验过）；本分片负责字段之后的所有服务端透传。
    pub proxy: Option<String>,
    pub user_cookie: PathBuf,
    /// The server keeps `data/`, `ds_update.log` and recordings relative to the
    /// working directory. When set, the directory is created and the whole
    /// process switches to it before the server starts.
    pub work_dir: Option<PathBuf>,
    pub log_handle: LogHandle,
    /// Serve on this already-bound socket instead of binding `bind`:`port`, so
    /// the host knows the actual port (e.g. after falling back to port 0).
    pub listener: Option<std::net::TcpListener>,
    /// Stop the server when this future completes. When set, the server does
    /// not install its own Ctrl+C / SIGTERM handlers; the host owns signals.
    pub shutdown: Option<BoxFuture<'static, ()>>,
    /// An ffmpeg shipped with the host (the desktop app passes the one in its
    /// installer). Used when the `ffmpeg_path` setting is empty, before `PATH`.
    pub ffmpeg: Option<PathBuf>,
    /// Render tools directory shipped with the host: the `fonts/` shared by
    /// the danmaku preview and FFmpeg. (Danmaku conversion is built in.)
    pub render_tools_dir: Option<PathBuf>,
    /// Fleet controller options (`--controller`, `--relay-listen`, `--relay-url`).
    /// By default the controller is ready while local recording stays unmanaged;
    /// existing `data/node.json` or a join ticket selects the node role instead.
    pub fleet: FleetOptions,
}

/// CLI `--proxy` 透传给服务端的代理地址（进程级配置：`serve_on` 是对外稳定签名，
/// 不为一个模块多开参数）。
/// 由 [`serve`] 在启动时写入，[`crate::serve_on`] 在加载配置后用它覆盖
/// [`Config::proxy`]。桌面壳不经过 CLI 时保持 `None`（用配置文件里的代理）。
static SERVER_PROXY: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// 写入本次启动的服务端代理（`None` = 不覆盖配置文件里的代理）。
pub fn set_server_proxy(proxy: Option<String>) {
    *SERVER_PROXY
        .write()
        .unwrap_or_else(|error| error.into_inner()) = proxy;
}

/// 读回本次启动的服务端代理。
pub(crate) fn server_proxy() -> Option<String> {
    SERVER_PROXY
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

/// Runs the Web server until shutdown. It only needs a tokio runtime, so an
/// embedding host (e.g. the desktop app) can spawn it on its own runtime after
/// calling [`init_tracing_with`].
pub async fn serve(opts: ServeOptions) -> AppResult<()> {
    if let Some(dir) = &opts.work_dir {
        std::fs::create_dir_all(dir)
            .and_then(|()| std::env::set_current_dir(dir))
            .change_context(AppError::Unknown)
            .attach_with(|| format!("could not switch to work dir {}", dir.display()))?;
    }
    crate::tools::set_bundled_ffmpeg(opts.ffmpeg);
    crate::tools::set_bundled_render_tools(opts.render_tools_dir);
    // 服务端代理：CLI `--proxy` 优先于配置文件里的 `proxy`，在 `serve_on`
    // 加载配置后覆盖（见 `crate::serve_on`）。
    set_server_proxy(opts.proxy);
    let listener = match opts.listener {
        Some(listener) => listener
            .set_nonblocking(true)
            .and_then(|()| tokio::net::TcpListener::from_std(listener))
            .change_context(AppError::Unknown)?,
        None => crate::bind((&opts.bind, opts.port), opts.auth).await?,
    };
    crate::serve_on(
        listener,
        opts.auth,
        opts.secure_session_cookie,
        opts.desktop_token,
        opts.log_handle,
        opts.config,
        opts.user_cookie,
        opts.fleet,
        opts.shutdown,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalized(args: &[&str]) -> Vec<String> {
        with_default_command(args.iter().copied())
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect()
    }

    /// M14：重复初始化复用已安装的句柄，不返回死句柄。
    /// （`try_init` 失败且 `LOG_HANDLE` 未设置时返回错误的那条分支，
    /// 需子进程预装外部 subscriber 才能走到，单元测试里无法构造。）
    #[test]
    fn repeated_init_reuses_the_installed_handle() {
        let _first = init_tracing_with("info", false).expect("首次安装应成功");
        let _second = init_tracing_with("debug", false)
            .expect("重复初始化应复用已有句柄，而不是返回死句柄");
    }

    #[test]
    fn default_command_is_server() {
        assert_eq!(normalized(&[]), ["biliup", "server"]);
        assert_eq!(normalized(&["biliup"]), ["biliup", "server"]);
        assert_eq!(
            normalized(&["biliup", "start", "--port", "1"]),
            ["biliup", "server", "--port", "1"]
        );
        assert_eq!(normalized(&["biliup", "renew"]), ["biliup", "renew"]);
        assert_eq!(normalized(&["biliup", "--help"]), ["biliup", "--help"]);
        assert_eq!(
            normalized(&["biliup", "-u", "start"]),
            ["biliup", "-u", "start"]
        );
    }

    #[test]
    fn an_invalid_cli_proxy_is_rejected_before_command_dispatch() {
        assert!(validate_cli_proxy(None).is_ok());
        assert!(validate_cli_proxy(Some("http://127.0.0.1:7890")).is_ok());

        let error = validate_cli_proxy(Some("not a url")).unwrap_err();
        assert!(format!("{error:#}").contains("代理地址无效"));
    }

    /// I13：CLI `--proxy` 经进程级配置透传给服务端；桌面壳不经过 CLI 时为 `None`。
    #[test]
    fn server_proxy_round_trips_through_process_wide_config() {
        set_server_proxy(Some("http://127.0.0.1:7890".to_string()));
        assert_eq!(
            server_proxy().as_deref(),
            Some("http://127.0.0.1:7890")
        );
        set_server_proxy(None);
        assert_eq!(server_proxy(), None);
    }

    #[test]
    fn parse_without_arguments_starts_server() {
        let cli = parse(["biliup"]).unwrap();
        assert!(matches!(cli.command, Commands::Server { port: 19159, .. }));
        assert!(cli.rust_log.is_none());
        let cli = parse(["biliup", "start", "--port", "0"]).unwrap();
        assert!(matches!(cli.command, Commands::Server { port: 0, .. }));
    }

    #[test]
    fn help_and_version_are_errors_with_zero_exit_code() {
        for flag in ["--help", "--version"] {
            let err = parse(["biliup", flag]).err().unwrap();
            assert_eq!(err.exit_code(), 0, "{flag}");
        }
        let err = parse(["biliup", "--bad-flag"]).err().unwrap();
        assert_ne!(err.exit_code(), 0);
    }

    #[test]
    fn explicit_rust_log_overrides_env() {
        let cli = parse(["biliup", "--rust-log", "debug", "server"]).unwrap();
        assert_eq!(cli.rust_log.as_deref(), Some("debug"));
        assert_eq!(
            log_filter_directives(cli.rust_log.as_deref(), Some("warn")),
            "debug"
        );
    }

    #[test]
    fn env_rust_log_applies_without_flag() {
        assert_eq!(log_filter_directives(None, Some("warn")), "warn");
        assert_eq!(log_filter_directives(None, Some(" ")), DEFAULT_LOG_FILTER);
        assert_eq!(log_filter_directives(None, None), DEFAULT_LOG_FILTER);
    }

    #[test]
    fn log_file_is_written_only_by_the_server_command() {
        let server = parse(["biliup"]).unwrap();
        let renew = parse(["biliup", "renew"]).unwrap();
        let list = parse(["biliup", "list"]).unwrap();

        assert!(writes_log_file(&server.command));
        assert!(!writes_log_file(&renew.command));
        assert!(!writes_log_file(&list.command));
    }

    #[test]
    fn node_join_ticket_prefers_file_env_or_stdin_over_history() {
        use crate::cli::NodeAction;
        // 文件来源：读首行内容，去空白，不标记为“来自命令行”。
        let dir = tempfile::tempdir().unwrap();
        let ticket_file = dir.path().join("ticket.txt");
        std::fs::write(&ticket_file, "  bfleet-from-file\n").unwrap();
        let (action, from_argv) = resolve_node_ticket(
            NodeAction::Join {
                ticket: String::new(),
                allow_hooks: false,
            },
            Some(ticket_file),
            None,
            false,
        )
        .unwrap();
        assert!(!from_argv);
        assert!(
            matches!(action, NodeAction::Join { ref ticket, .. } if ticket == "bfleet-from-file")
        );

        // 多个来源同时给、一个都不给，都报错。
        let err = resolve_node_ticket(
            NodeAction::Join {
                ticket: "bfleetabc".into(),
                allow_hooks: false,
            },
            None,
            Some("BILIUP_NODE_TICKET".into()),
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("四选一"), "{err:?}");
        assert!(
            resolve_node_ticket(
                NodeAction::Join {
                    ticket: String::new(),
                    allow_hooks: false,
                },
                None,
                None,
                false,
            )
            .is_err()
        );

        // 命令行来源仍可用，但标记为来自命令行（调用方据此提示清理历史）。
        let (action, from_argv) = resolve_node_ticket(
            NodeAction::Join {
                ticket: "bfleetabc".into(),
                allow_hooks: true,
            },
            None,
            None,
            false,
        )
        .unwrap();
        assert!(from_argv);
        assert!(
            matches!(action, NodeAction::Join { ref ticket, allow_hooks: true, .. } if ticket == "bfleetabc")
        );

        // 票据来源选项挂在 leave 上时报错。
        assert!(resolve_node_ticket(NodeAction::Leave, None, None, true).is_err());
    }

    /// 顶层 CLI 模块只经 cli.rs 的门面引用 server，不得直接深入内部子树。
    #[test]
    fn top_level_cli_modules_only_use_server_public_facade() {
        // 模式在运行时拼接：本测试源码自身不含被禁的连续字面量，不会自触发。
        let direct_use = ["use ", "crate", "::server::"].concat();
        let modules = [
            ("cli.rs", include_str!("cli.rs")),
            ("downloader.rs", include_str!("downloader.rs")),
            ("node_cli.rs", include_str!("node_cli.rs")),
            ("web_user_cli.rs", include_str!("web_user_cli.rs")),
            ("entry.rs", include_str!("entry.rs")),
        ];
        for (name, src) in modules {
            if name == "cli.rs" {
                // 门面文件是唯一允许直接指向 server 的位置。
                assert!(
                    src.contains("pub use crate::"),
                    "cli.rs must keep the server public facade"
                );
            } else {
                assert!(
                    !src.contains(&direct_use),
                    "{name} must import server items via the cli facade"
                );
            }
        }
    }
}
