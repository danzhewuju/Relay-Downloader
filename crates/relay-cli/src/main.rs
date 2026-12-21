//! `relay` — native Relay Downloader client.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use relay_cli::commands::{self, Action, Globals};

#[derive(Debug, Parser)]
#[command(
    name = "relay",
    version,
    about = "Relay Downloader 下载中转客户端。直接运行 relay 打开交互菜单。",
    long_about = "运行 relay 打开交互菜单，首次使用时按提示配置服务器、账号和下载目录。\n\
                  也可以直接运行以下子命令，菜单和命令行共用配置和登录会话。",
    after_long_help = "常用流程
  relay login
  relay pull https://files.example.org/model.gguf
  relay jobs
  relay status j_1 --watch
  relay get j_1

pull 让服务器从源站取回文件，get 才会下载到本机。请用实际的任务 ID 替换 j_1。
关闭客户端后，服务器仍会继续取件。可用 relay pause j_1 暂停，relay resume j_1 继续。
relay cancel j_1 会清除未发布的缓存文件和断点，保留已取消记录，无法恢复。用 relay rm j_1 删除记录。
用 relay ls 查看可下载的文件 ID，或用 relay <子命令> --help 查看详细用法。"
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
    /// 本次运行覆盖配置中的代理地址（不写入配置）
    #[arg(long, global = true, value_name = "URL")]
    proxy: Option<String>,
    /// 本次运行覆盖配置中的代理用户名（不写入配置）
    #[arg(long, global = true, value_name = "用户名")]
    proxy_username: Option<String>,
    /// 本次运行覆盖配置中的代理密码（不写入配置）
    #[arg(long, global = true, value_name = "密码")]
    proxy_password: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 登录并将会话保存到系统凭据库
    Login,
    /// 撤销服务端会话并删除本地凭据
    Logout,
    /// 提交服务端取件任务（单个 URL 或 JSON 清单）
    #[command(after_long_help = "示例
  relay pull https://files.example.org/model.gguf --wait
  relay pull https://files.example.org/download/ --path weights/model.gguf
  relay pull --manifest files.json")]
    Pull {
        /// 文件直链，使用 --manifest 时填写本地 JSON 清单路径
        source: String,
        /// 从本地 JSON 清单提交多个文件
        #[arg(long)]
        manifest: bool,
        /// 指定单个 URL 对应的相对文件路径，例如 weights/model.gguf
        #[arg(long, conflicts_with = "manifest", value_name = "相对路径")]
        path: Option<String>,
        /// 等待取件完成，暂停或取消时返回 1。下载到本机请另用 relay get
        #[arg(long)]
        wait: bool,
    },
    /// 列出当前账号的任务 ID、状态和取件进度（最新在前）
    Jobs {
        /// 每页数量（1-100）
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
        /// 自动翻页列出全部任务
        #[arg(long)]
        all: bool,
    },
    /// 查看任务详情，使用 --watch 持续跟踪服务端取件
    Status {
        /// 任务 ID（j_…）
        id: String,
        /// 持续跟踪，任务暂停、取消、失败或已移除时返回 1。Ctrl+C 只退出跟踪
        #[arg(long)]
        watch: bool,
    },
    /// 暂停服务端取件，保留断点和已完成文件
    Pause {
        /// 任务 ID（j_…）
        id: String,
    },
    /// 继续已暂停的任务。源站不支持安全续传时会重下当前文件
    Resume {
        /// 任务 ID（j_…）
        id: String,
    },
    /// 取消取件，清除未发布的缓存文件和断点，保留已取消记录及本地副本，无法恢复
    Cancel {
        /// 活动或已暂停的任务 ID（j_…）
        id: String,
        /// 确认取消，非交互模式必须指定
        #[arg(short, long)]
        yes: bool,
    },
    /// 列出当前账号已发布的远端文件
    Ls {
        /// 按名称筛选
        q: Option<String>,
        /// 每页数量（1-200）
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: u32,
        /// 自动翻页列出全部
        #[arg(long)]
        all: bool,
    },
    /// 下载任务或文件到本机，在同目录再次执行即可续传
    Get {
        /// 任务 ID（j_…）或文件 ID（f_…）
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
        /// 本次运行的并发分段数（1-64）
        #[arg(short = 'j', long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=relay_protocol::MAX_JOBS as i64))]
        jobs: Option<u32>,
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
    /// 删除远端文件或已暂停、已取消、失败的任务记录及缓存，保留本地副本
    Rm {
        /// 一个或多个文件 ID（f_…），或单个可删除的任务 ID（j_…）
        #[arg(required = true, value_name = "ID")]
        ids: Vec<String>,
        /// 确认删除，非交互模式必须指定
        #[arg(short, long)]
        yes: bool,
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
                path,
                wait,
            } => Action::Pull {
                source,
                manifest,
                path,
                wait,
            },
            Command::Jobs { limit, all } => Action::Jobs { limit, all },
            Command::Pause { id } => Action::Pause { id },
            Command::Resume { id } => Action::Resume { id },
            Command::Cancel { id, yes } => Action::Cancel { id, yes },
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
                jobs: jobs.map(|count| count as usize),
                out,
                single_stream,
                force_lock,
            },
            Command::Rm { ids, yes } => Action::Rm { ids, yes },
            Command::Status { id, watch } => Action::Status { id, watch },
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
        proxy: cli.proxy,
        proxy_username: cli.proxy_username,
        proxy_password: cli.proxy_password,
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn menu_is_the_default_and_job_options_reach_dispatch() {
        assert!(Cli::try_parse_from(["relay"]).unwrap().command.is_none());
        let action =
            |args: &[&str]| Action::from(Cli::try_parse_from(args).unwrap().command.unwrap());
        assert!(matches!(
            action(&["relay", "jobs", "--limit", "100", "--all"]),
            Action::Jobs {
                limit: 100,
                all: true
            }
        ));
        assert!(matches!(
            action(&["relay", "status", "j_1", "--watch"]),
            Action::Status { id, watch: true } if id == "j_1"
        ));
        assert!(matches!(
            action(&["relay", "pull", "https://example.org/", "--path", "a/b", "--wait"]),
            Action::Pull { path: Some(path), wait: true, manifest: false, .. } if path == "a/b"
        ));
        assert!(matches!(
            action(&["relay", "pull", "--manifest", "files.json"]),
            Action::Pull {
                manifest: true,
                path: None,
                wait: false,
                ..
            }
        ));
    }

    #[test]
    fn job_control_accepts_one_job_and_requires_explicit_yes_flags() {
        let action =
            |args: &[&str]| Action::from(Cli::try_parse_from(args).unwrap().command.unwrap());
        assert!(
            matches!(action(&["relay", "pause", "j_10"]), Action::Pause { id } if id == "j_10")
        );
        assert!(
            matches!(action(&["relay", "resume", "j_10"]), Action::Resume { id } if id == "j_10")
        );
        for flag in ["-y", "--yes"] {
            assert!(
                matches!(action(&["relay", "cancel", "j_10", flag]), Action::Cancel { id, yes: true } if id == "j_10")
            );
            assert!(
                matches!(action(&["relay", "rm", flag, "j_10"]), Action::Rm { ids, yes: true } if ids == ["j_10"])
            );
        }
        assert!(matches!(
            action(&["relay", "cancel", "j_10"]),
            Action::Cancel { yes: false, .. }
        ));
        assert!(matches!(
            action(&["relay", "rm", "j_10"]),
            Action::Rm { yes: false, .. }
        ));
        for command in ["pause", "resume", "cancel"] {
            assert!(Cli::try_parse_from(["relay", command, "j_10", "j_11"]).is_err());
        }
    }

    #[test]
    fn rejects_missing_ids_conflicting_source_options_and_invalid_limits() {
        for command in ["get", "pause", "resume", "cancel", "rm"] {
            let err = Cli::try_parse_from(["relay", command]).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::MissingRequiredArgument);
        }
        let err = Cli::try_parse_from(["relay", "pull", "--manifest", "x.json", "--path", "a"])
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        for (args, max) in [
            (vec!["relay", "ls", "--limit"], 200),
            (vec!["relay", "jobs", "--limit"], 100),
            (
                vec!["relay", "get", "j_1", "--jobs"],
                relay_protocol::MAX_JOBS,
            ),
        ] {
            for n in [0, 1, max, max + 1] {
                let value = n.to_string();
                let parsed = Cli::try_parse_from(args.iter().copied().chain([value.as_str()]));
                assert_eq!(parsed.is_ok(), (1..=max).contains(&n), "{args:?} {n}");
            }
        }
    }

    #[test]
    fn parses_proxy_overrides_as_global_options() {
        let cli = Cli::try_parse_from([
            "relay",
            "--proxy",
            "http://127.0.0.1:7890",
            "--proxy-username",
            "proxy-user",
            "--proxy-password",
            "proxy-password",
            "jobs",
        ])
        .unwrap();
        assert_eq!(cli.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(cli.proxy_username.as_deref(), Some("proxy-user"));
        assert_eq!(cli.proxy_password.as_deref(), Some("proxy-password"));
    }
}
