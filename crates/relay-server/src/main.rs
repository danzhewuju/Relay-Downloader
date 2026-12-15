//! `relay-server` entry point: serve the API or manage accounts.

use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand};

use relay_server::auth;
use relay_server::config::Config;
use relay_server::db::Database;
use relay_server::AppState;

#[derive(Debug, Parser)]
#[command(
    name = "relay-server",
    version,
    about = "Relay Downloader 服务端：缓存式下载中转 + 受鉴权的 Range 下载"
)]
struct Cli {
    #[arg(
        long,
        global = true,
        env = "RELAY_LISTEN",
        default_value = "127.0.0.1:8080"
    )]
    listen: SocketAddr,
    #[arg(
        long,
        global = true,
        env = "RELAY_DATA_DIR",
        default_value = "./relay-data"
    )]
    data_dir: PathBuf,
    /// 可选：把已发布任务按账号/任务/原始路径落到普通目录，便于人工管理
    #[arg(long, global = true, env = "RELAY_PACKAGE_DIR", value_name = "目录")]
    package_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 启动 HTTP 服务（未指定子命令时的默认行为）
    Serve,
    /// 管理账号（不开放自助注册）
    User {
        #[command(subcommand)]
        command: UserCommand,
    },
    /// 立即执行一次未被引用缓存对象的回收
    Gc,
}

#[derive(Debug, Subcommand)]
enum UserCommand {
    /// 创建账号并交互输入初始密码
    Add {
        username: String,
        /// 从标准输入读取密码（用于自动化）
        #[arg(long)]
        password_stdin: bool,
    },
    /// 重置密码并撤销该账号的全部会话
    Passwd {
        username: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// 列出账号
    List,
    /// 删除账号及其任务记录（不删除已缓存对象，交给 gc）
    Delete { username: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();
    let cfg = Config::from_env(cli.listen, cli.data_dir, cli.package_dir)
        .map_err(|error| anyhow::anyhow!(error))?;
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => serve(cfg).await,
        Command::User { command } => user_command(&cfg, command),
        Command::Gc => run_gc(cfg).await,
    }
}

async fn serve(cfg: Config) -> Result<()> {
    if cfg.allowed_source_hosts.is_empty() {
        tracing::warn!(
            "RELAY_ALLOWED_SOURCE_HOSTS 为空：所有 POST /v1/jobs 都会因源站未授权而被拒绝"
        );
    }
    if cfg.allow_private_sources {
        tracing::warn!("RELAY_ALLOW_PRIVATE_SOURCES=true：允许 http:// 与私网地址，仅用于本地验收");
    }
    if cfg.allow_http_sources {
        tracing::warn!(
            "RELAY_ALLOW_HTTP_SOURCES=true：允许允许列表内的明文 http 源站；内容完整性依赖清单中的 sha256"
        );
    }
    if !cfg.listen.ip().is_loopback() {
        tracing::warn!(
            listen = %cfg.listen,
            "relay-server 正在对外监听明文 HTTP；请只在可信网络使用，或在前面加 Caddy 等 TLS 终结"
        );
    }
    let state = relay_server::build_state(cfg.clone()).await?;
    let router = relay_server::app(state);
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("无法监听 {}", cfg.listen))?;
    let address = listener.local_addr()?;
    tracing::info!(
        listen = %address,
        data_dir = %cfg.data_dir.display(),
        package_dir = ?cfg.package_dir,
        allowed_hosts = ?cfg.allowed_source_hosts,
        source_connections = cfg.source_connections,
        "relay-server started"
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("HTTP 服务异常退出")?;
    tracing::info!("relay-server stopped");
    Ok(())
}

fn user_command(cfg: &Config, command: UserCommand) -> Result<()> {
    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("无法创建数据目录 {}", cfg.data_dir.display()))?;
    let db = Database::open(cfg.db_path())?;
    match command {
        UserCommand::Add {
            username,
            password_stdin,
        } => {
            validate_username(&username)?;
            if db.get_user(&username)?.is_some() {
                bail!("账号 {username} 已存在");
            }
            let password = read_new_password(password_stdin)?;
            let hash = auth::hash_password(&password).map_err(|error| anyhow::anyhow!(error))?;
            db.add_user(&username, &hash, Utc::now().timestamp())?;
            println!("已创建账号 {username}");
            Ok(())
        }
        UserCommand::Passwd {
            username,
            password_stdin,
        } => {
            let Some(user) = db.get_user(&username)? else {
                bail!("账号 {username} 不存在");
            };
            let password = read_new_password(password_stdin)?;
            let hash = auth::hash_password(&password).map_err(|error| anyhow::anyhow!(error))?;
            db.set_user_password(&username, &hash, Utc::now().timestamp())?;
            let revoked = db.revoke_all_sessions(user.id, Utc::now().timestamp())?;
            println!("已更新 {username} 的密码，并撤销 {revoked} 个会话");
            Ok(())
        }
        UserCommand::List => {
            let users = db.list_users()?;
            if users.is_empty() {
                println!("（没有账号）");
            } else {
                println!("{:<6} {:<24} 创建时间 (UTC)", "ID", "用户名");
                for user in users {
                    let created = chrono::DateTime::<Utc>::from_timestamp(user.created_at, 0)
                        .map(|time| format!("{}", time.format("%Y-%m-%d %H:%M")))
                        .unwrap_or_else(|| String::from("?"));
                    println!("{:<6} {:<24} {}", user.id, user.username, created);
                }
            }
            Ok(())
        }
        UserCommand::Delete { username } => {
            let Some(user) = db.get_user(&username)? else {
                bail!("账号 {username} 不存在");
            };
            db.revoke_all_sessions(user.id, Utc::now().timestamp())?;
            db.delete_user(&username)?;
            if let Some(root) = &cfg.package_dir {
                match relay_server::packages::PackageStore::new(root) {
                    Ok(store) => {
                        if let Err(error) = store.remove_user(user.id, &user.username) {
                            eprintln!("警告：账号已删除，但包目录清理失败：{error:#}");
                        }
                    }
                    Err(error) => eprintln!("警告：无法打开包目录：{error:#}"),
                }
            }
            println!("已删除账号 {username}（其缓存对象将在后台回收）");
            Ok(())
        }
    }
}

async fn run_gc(cfg: Config) -> Result<()> {
    let state: std::sync::Arc<AppState> = relay_server::build_state(cfg).await?;
    let reclaimed = relay_server::gc::collect_garbage(&state).await;
    println!("本次回收 {reclaimed} 个缓存对象");
    Ok(())
}

fn validate_username(username: &str) -> Result<()> {
    let trimmed = username.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        bail!("用户名长度必须为 1-64 个字符");
    }
    if trimmed
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        bail!("用户名不能包含空白或控制字符");
    }
    Ok(())
}

fn read_new_password(password_stdin: bool) -> Result<String> {
    let password = if password_stdin {
        let mut line = String::new();
        io::stdin().read_to_string(&mut line)?;
        line.trim_end_matches(['\r', '\n']).to_owned()
    } else {
        let first = rpassword::prompt_password("输入密码（至少 8 个字符）：")?;
        let second = rpassword::prompt_password("再次输入密码：")?;
        if first != second {
            bail!("两次输入的密码不一致");
        }
        first
    };
    if password.chars().count() < 8 {
        bail!("密码至少需要 8 个字符");
    }
    Ok(password)
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new("relay_server=info,tower_http=info")
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!("failed to install Ctrl-C handler: {error}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::error!("failed to install SIGTERM handler: {error}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
