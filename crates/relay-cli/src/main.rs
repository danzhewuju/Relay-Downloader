//! `relay` — native Relay Downloader client.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use relay_cli::commands::{self, Action, Globals};

#[derive(Debug, Parser)]
#[command(
    name = "relay",
    version,
    about = "Relay Downloader 原生客户端：缓存式下载中转的分段续传下载",
    long_about = "不指定子命令时进入交互菜单；首次运行会引导配置服务器、账号和下载目录。"
)]
struct Cli {
    /// 使用指定的配置文件，而不是平台默认位置
    #[arg(long, global = true, value_name = "路径")]
    config: Option<PathBuf>,
    /// 本次运行覆盖配置中的服务器地址（不写入配置）
    #[arg(long, global = true, value_name = "地址")]
    server: Option<String>,
    /// 本次运行覆盖配置中的用户名（不写入配置）
    #[arg(long, global = true, value_name = "用户名")]
    username: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 登录并将会话保存到系统凭据库
    Login,
    /// 撤销服务端会话并删除本地凭据
    Logout,
    /// 提交下载任务（单个 URL 或 --manifest 清单文件）
    Pull {
        /// 模型文件 URL，或清单 JSON 路径
        source: String,
        /// 把 source 当作 JSON 清单文件
        #[arg(long)]
        manifest: bool,
        /// 提交后等待服务端取件完成
        #[arg(long)]
        wait: bool,
    },
    /// 列出当前账号已发布的远端文件
    Ls {
        /// 按名称筛选
        q: Option<String>,
        /// 每页数量（1-200）
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// 自动翻页列出全部
        #[arg(long)]
        all: bool,
    },
    /// 下载任务或单个文件；同目录再次执行即续传
    Get {
        /// 任务 ID（j_…）或文件 ID（f_…）
        ids: Vec<String>,
        /// 本次运行的并发分段数
        #[arg(short = 'j', long, value_name = "N")]
        jobs: Option<usize>,
        /// 本次运行的下载目录
        #[arg(short = 'o', long, value_name = "目录")]
        out: Option<PathBuf>,
        /// 服务器忽略 Range 时，明确改用单流下载
        #[arg(long)]
        single_stream: bool,
        /// 确认没有其他下载进程时，强制接管遗留锁
        #[arg(long)]
        force_lock: bool,
    },
    /// 删除远端文件或清理失败任务记录（保留本地副本）
    Rm {
        /// 一个或多个文件 ID（f_…），或单个失败任务 ID（j_…）
        ids: Vec<String>,
        /// 非交互模式必须显式确认
        #[arg(long)]
        yes: bool,
    },
    /// 查看服务端取件进度与文件状态
    Status {
        /// 任务 ID（j_…）
        id: String,
    },
    /// 显示或交互修改配置
    Config {
        /// 只显示配置，不进入交互修改
        #[arg(long)]
        show: bool,
    },
}

impl From<Command> for Action {
    fn from(command: Command) -> Self {
        match command {
            Command::Login => Action::Login,
            Command::Logout => Action::Logout,
            Command::Pull {
                source,
                manifest,
                wait,
            } => Action::Pull {
                source,
                manifest,
                wait,
            },
            Command::Ls { q, limit, all } => Action::Ls {
                query: q,
                limit,
                all,
            },
            Command::Get {
                ids,
                jobs,
                out,
                single_stream,
                force_lock,
            } => Action::Get {
                ids,
                jobs,
                out,
                single_stream,
                force_lock,
            },
            Command::Rm { ids, yes } => Action::Rm { ids, yes },
            Command::Status { id } => Action::Status { id },
            Command::Config { show } => Action::Config { show },
        }
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let globals = Globals {
        config: cli.config,
        server: cli.server,
        username: cli.username,
    };
    let action = cli.command.map(Action::from).unwrap_or(Action::Menu);
    match commands::run(action, globals).await {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("错误：{error:#}");
            std::process::exit(1);
        }
    }
}
