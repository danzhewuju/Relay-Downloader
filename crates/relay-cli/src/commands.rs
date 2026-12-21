//! High-level commands: login, submit, list, control, download, delete, status, config,
//! and the interactive menu. Every command resolves configuration first and
//! never writes session tokens into TOML.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use indicatif::{ProgressBar, ProgressStyle};
use rand::RngCore;
use relay_protocol::{
    format_size, parse_file_id, parse_job_id, FileSpec, JobCreatedResponse, JobFileState,
    JobListItem, JobState, JobStatusResponse, Manifest, ManifestResponse, MAX_MANIFEST_FILES,
};
use reqwest::StatusCode;
use url::Url;

use crate::api::ApiClient;
use crate::config::{self, Config};
use crate::creds::CredentialStore;
use crate::download::{self, DownloadOptions, DownloadSummary, RemoteFile};
use crate::ui;

mod browse;
use browse::{
    fetch_job_page, menu_browse, menu_new_download, menu_view_job, print_file_page, print_job_page,
    PageHistory,
};

#[derive(Debug, Clone, Default)]
pub struct Globals {
    pub config: Option<PathBuf>,
    pub server: Option<String>,
    pub username: Option<String>,
    pub proxy: Option<String>,
    pub proxy_username: Option<String>,
    pub proxy_password: Option<String>,
}

#[derive(Debug)]
pub enum Action {
    Login,
    Logout,
    Pull {
        source: String,
        manifest: bool,
        path: Option<String>,
        wait: bool,
    },
    Jobs {
        limit: u32,
        all: bool,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Cancel {
        id: String,
        yes: bool,
    },
    Ls {
        query: Option<String>,
        limit: u32,
        all: bool,
    },
    Get {
        ids: Vec<String>,
        jobs: Option<usize>,
        out: Option<PathBuf>,
        single_stream: bool,
        force_lock: bool,
    },
    Rm {
        ids: Vec<String>,
        yes: bool,
    },
    Status {
        id: String,
        watch: bool,
    },
    Config {
        show: bool,
    },
    Menu,
}

pub async fn run(action: Action, globals: Globals) -> Result<i32> {
    match action {
        Action::Login => login(&globals).await,
        Action::Logout => logout(&globals).await,
        Action::Pull {
            source,
            manifest,
            path,
            wait,
        } => pull(&globals, &source, manifest, path.as_deref(), wait).await,
        Action::Jobs { limit, all } => jobs(&globals, limit, all).await,
        Action::Pause { id } => control(&globals, &id, JobControl::Pause, false).await,
        Action::Resume { id } => control(&globals, &id, JobControl::Resume, false).await,
        Action::Cancel { id, yes } => control(&globals, &id, JobControl::Cancel, yes).await,
        Action::Ls { query, limit, all } => ls(&globals, query, limit, all).await,
        Action::Get {
            ids,
            jobs,
            out,
            single_stream,
            force_lock,
        } => get(&globals, ids, jobs, out, single_stream, force_lock).await,
        Action::Rm { ids, yes } => rm(&globals, ids, yes).await,
        Action::Status { id, watch } => status(&globals, &id, watch).await,
        Action::Config { show } => config_command(&globals, show).await,
        Action::Menu => menu(&globals).await,
    }
}

// ---------------------------------------------------------------------------
// Configuration / session
// ---------------------------------------------------------------------------

fn load_config(globals: &Globals) -> Result<(Config, PathBuf)> {
    let path = config::resolve_config_path(globals.config.as_deref())?;
    let mut config = Config::load(&path)?;
    if let Some(server) = &globals.server {
        config.server = server.trim().trim_end_matches('/').to_owned();
    }
    if let Some(username) = &globals.username {
        config.username = username.trim().to_owned();
    }
    if globals.proxy.is_some()
        || globals.proxy_username.is_some()
        || globals.proxy_password.is_some()
    {
        let (proxy, username, password) = config::normalize_proxy_settings(
            globals.proxy.as_deref().or(config.proxy.as_deref()),
            globals
                .proxy_username
                .as_deref()
                .or(config.proxy_username.as_deref()),
            globals
                .proxy_password
                .as_deref()
                .or(config.proxy_password.as_deref()),
        )?;
        config.proxy = proxy;
        config.proxy_username = username;
        config.proxy_password = password;
    }
    Ok((config, path))
}

fn temporary_overrides(globals: &Globals) -> bool {
    globals.server.is_some()
        || globals.username.is_some()
        || globals.proxy.is_some()
        || globals.proxy_username.is_some()
        || globals.proxy_password.is_some()
}

fn save_config(globals: &Globals, config: &Config, path: &Path) -> Result<()> {
    if temporary_overrides(globals) {
        // Never persist command-line identity or proxy overrides.
        let mut saved = Config::load(path)?;
        saved.download_dir.clone_from(&config.download_dir);
        saved.jobs = config.jobs;
        saved.chunk_mb = config.chunk_mb;
        saved.save(path)?;
        println!("已保存下载设置。命令行指定的身份和代理仅本次生效。");
    } else {
        config.save(path)?;
        println!("配置已保存：{}", path.display());
    }
    Ok(())
}

fn ensure_configured(config: &mut Config) -> Result<()> {
    if !ui::is_interactive_terminal() {
        bail!("尚未配置服务器或用户名：请先运行 relay login，或使用 --config 指定配置文件");
    }
    if config.server.trim().is_empty() {
        loop {
            let server = ui::read_line("服务器地址（如 https://relay.example.org）", None)?;
            match ApiClient::new_with_proxy(
                &server,
                None,
                config.jobs,
                config.proxy.as_deref(),
                config.proxy_username.as_deref(),
                config.proxy_password.as_deref(),
            ) {
                Ok(_) => {
                    config.server = server.trim().trim_end_matches('/').to_owned();
                    break;
                }
                Err(error) => println!("地址不可用：{error:#}"),
            }
        }
    }
    if config.username.trim().is_empty() {
        config.username = ui::read_line("用户名", None)?;
    }
    if !config.is_configured() {
        bail!("用户名不能为空");
    }
    let default_dir = if config.download_dir.as_os_str().is_empty() {
        config::default_download_dir()
    } else {
        config.download_dir.clone()
    };
    let dir_text = format!("{}", default_dir.display());
    let dir = ui::read_line("默认下载目录", Some(&dir_text))?;
    config.download_dir = PathBuf::from(dir.trim());
    Ok(())
}

async fn authenticate(config: &Config, interactive: bool) -> Result<(ApiClient, bool)> {
    let store = CredentialStore::new();
    let token = store.get(&config.server, &config.username);
    let mut api = ApiClient::new_with_proxy(
        &config.server,
        token,
        config.jobs,
        config.proxy.as_deref(),
        config.proxy_username.as_deref(),
        config.proxy_password.as_deref(),
    )?;
    if api.has_token() {
        match api.list_files(None, 1, None).await {
            Ok(_) => return Ok((api, true)),
            Err(error) if error.is_unauthorized() => {
                let _ = store.delete(&config.server, &config.username);
                api.set_token(None);
                if !interactive {
                    bail!("会话已过期，请重新运行 relay login（下载断点会保留）");
                }
                println!("会话已过期，请重新登录。");
            }
            Err(error) => return Err(error).context("验证会话失败"),
        }
    }
    if !interactive {
        bail!("未登录：请先运行 relay login");
    }
    println!("登录 {} @ {}", config.username, api.server());
    let password = ui::read_password("密码（留空取消）")?;
    if password.is_empty() {
        bail!("已取消登录");
    }
    let response = api
        .login(&config.username, &password)
        .await
        .map_err(|error| anyhow!("登录失败：{error}"))?;
    let persisted = if store.is_available() {
        match store.set(&config.server, &config.username, &response.token) {
            Ok(()) => true,
            Err(error) => {
                println!("警告：无法写入系统凭据库（{error}），本次会话只保存在进程内存中。");
                false
            }
        }
    } else {
        false
    };
    println!(
        "登录成功：{}（会话有效期至 {}）",
        response.username,
        response.expires_at.format("%Y-%m-%d %H:%M UTC")
    );
    if !persisted {
        println!(
            "注意：系统凭据库不可用，本次会话只保存在进程内存中。请直接运行 relay 进入菜单，在同一进程内完成下载。"
        );
    }
    Ok((api, persisted))
}

struct Session {
    config: Config,
    path: PathBuf,
    api: ApiClient,
    persisted: bool,
}

impl Session {
    async fn open(globals: &Globals, interactive: bool) -> Result<Self> {
        let (mut config, path) = load_config(globals)?;
        let first_setup = !config.is_configured();
        if first_setup {
            if interactive {
                ensure_configured(&mut config)?;
            } else {
                bail!("尚未配置服务器或用户名：请先运行 relay login");
            }
        }
        let (api, persisted) = authenticate(&config, interactive).await?;
        if first_setup {
            save_config(globals, &config, &path)?;
        }
        Ok(Self {
            config,
            path,
            api,
            persisted,
        })
    }

    fn download_options(
        &self,
        out: Option<&Path>,
        jobs: Option<usize>,
        single_stream: bool,
        force_lock: bool,
    ) -> Result<DownloadOptions> {
        Ok(DownloadOptions {
            dir: config::absolute_download_dir(&self.config, out)?,
            jobs: jobs.unwrap_or(self.config.jobs),
            chunk_size: self.config.chunk_size(),
            single_stream,
            force_lock,
            progress: ui::is_interactive_terminal(),
        })
    }
}

// ---------------------------------------------------------------------------
// login / logout
// ---------------------------------------------------------------------------

async fn login(globals: &Globals) -> Result<i32> {
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    println!(
        "当前账号：{} @ {}",
        session.config.username,
        session.api.server()
    );
    Ok(0)
}

async fn logout(globals: &Globals) -> Result<i32> {
    let (config, _path) = load_config(globals)?;
    if !config.is_configured() {
        bail!("尚未配置服务器或用户名");
    }
    let store = CredentialStore::new();
    let Some(token) = store.get(&config.server, &config.username) else {
        println!("没有保存的会话（{} @ {}）", config.username, config.server);
        return Ok(0);
    };
    let api = ApiClient::new_with_proxy(
        &config.server,
        Some(token),
        config.jobs,
        config.proxy.as_deref(),
        config.proxy_username.as_deref(),
        config.proxy_password.as_deref(),
    )?;
    revoke_session(&api, &config, true).await?;
    Ok(0)
}

async fn revoke_session(api: &ApiClient, config: &Config, persisted: bool) -> Result<()> {
    match api.logout().await {
        Ok(()) => {}
        Err(error) if error.is_unauthorized() => {}
        Err(error) => eprintln!("警告：撤销服务端会话失败，令牌可能仍然有效。{error}"),
    }
    if persisted {
        CredentialStore::new().delete(&config.server, &config.username)?;
        println!("已退出并删除本地凭据");
    } else {
        println!("已退出本次临时会话。");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// pull
// ---------------------------------------------------------------------------

fn build_url_manifest(source: &str, path_override: Option<&str>) -> Result<Manifest> {
    let url = Url::parse(source).with_context(|| format!("URL 无效：{source}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("只接受 http/https URL");
    }
    let path = if let Some(path) = path_override {
        path.to_owned()
    } else {
        let segment = url
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .filter(|name| !name.is_empty())
            .context("无法从 URL 推断文件名，请使用 --path 指定相对路径")?;
        percent_encoding::percent_decode_str(segment)
            .decode_utf8()
            .context("URL 中的文件名不是合法 UTF-8，请使用 --path 指定")?
            .into_owned()
    };
    let manifest = Manifest {
        files: vec![FileSpec {
            path,
            url: source.to_owned(),
            sha256: None,
        }],
    };
    manifest
        .validated(MAX_MANIFEST_FILES)
        .map_err(|error| anyhow!("{error}"))
}

fn build_manifest(source: &str, is_manifest: bool) -> Result<Manifest> {
    if is_manifest {
        let bytes =
            std::fs::read(source).with_context(|| format!("无法读取清单文件 {}", source))?;
        return Manifest::from_json_slice(&bytes)
            .map_err(|error| anyhow!("{error}"))?
            .validated(MAX_MANIFEST_FILES)
            .map_err(|error| anyhow!("{error}"));
    }
    build_url_manifest(source, None)
}

fn random_key() -> String {
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

async fn submit_with_retry(
    api: &ApiClient,
    manifest: &Manifest,
    key: &str,
) -> Result<JobCreatedResponse> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match api.create_job(manifest, key).await {
            Ok(job) => return Ok(job),
            Err(error) if error.is_network() && attempt < 3 => {
                eprintln!("提交失败（{error}），2 秒后用同一幂等键重试…");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(error) => return Err(anyhow!("提交任务失败：{error}")),
        }
    }
}

fn job_state_label(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "排队中",
        JobState::Fetching => "服务端取件中",
        JobState::Verifying => "校验缓存中",
        JobState::Paused => "已暂停",
        JobState::Canceled => "已取消",
        JobState::Ready => "可下载",
        JobState::Failed => "失败",
        JobState::Partial => "部分文件已删除",
        JobState::Removed => "全部文件已删除",
    }
}

#[derive(Default)]
struct FetchSpeed {
    samples: VecDeque<(Instant, u64)>,
}

impl FetchSpeed {
    fn sample(&mut self, now: Instant, bytes: u64, state: JobState) -> Option<u64> {
        if state != JobState::Fetching {
            self.samples.clear();
            return None;
        }
        if self.samples.back().is_some_and(|&(_, last)| bytes < last) {
            // A source retry starts the current file from the beginning.
            self.samples.clear();
        }
        self.samples.push_back((now, bytes));
        while self.samples.len() > 2 && now - self.samples[0].0 > Duration::from_secs(5) {
            self.samples.pop_front();
        }
        let (start, previous) = self.samples[0];
        let elapsed = (now - start).as_secs_f64();
        (elapsed > 0.0).then(|| ((bytes - previous) as f64 / elapsed).round() as u64)
    }
}

fn format_job_bytes(done: u64, total: Option<u64>) -> String {
    match total {
        Some(total) if total > 0 => format!(
            "{} / {} ({:.1}%)",
            format_size(done),
            format_size(total),
            100.0 * done.min(total) as f64 / total as f64
        ),
        Some(total) => format!("{} / {}", format_size(done), format_size(total)),
        None => format!("{} / 总大小未知", format_size(done)),
    }
}

fn format_eta(done: u64, total: Option<u64>, speed: u64) -> Option<String> {
    let remaining = total?.checked_sub(done)?;
    if speed == 0 || remaining == 0 {
        return None;
    }
    let seconds = remaining / speed + u64::from(remaining % speed != 0);
    Some(format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    ))
}

fn fetch_progress_line(status: &JobStatusResponse, speed: Option<u64>) -> String {
    let mut line = format!(
        "{} · {}",
        job_state_label(status.status),
        format_job_bytes(status.bytes_done, status.bytes_total)
    );
    if status.status == JobState::Fetching {
        match speed {
            Some(speed) => {
                line.push_str(&format!(" · {}/s", format_size(speed)));
                if let Some(eta) = format_eta(status.bytes_done, status.bytes_total, speed) {
                    line.push_str(&format!(" · 预计剩余 {eta}"));
                }
            }
            None => line.push_str(" · 正在测速…"),
        }
    }
    line
}

fn fetch_progress_bar() -> ProgressBar {
    if !ui::is_interactive_terminal() {
        return ProgressBar::hidden();
    }
    let bar = ProgressBar::new_spinner();
    bar.set_style(ProgressStyle::with_template("{spinner:.cyan} {msg}").expect("progress style"));
    bar
}

async fn read_job_status(api: &ApiClient, id: &str) -> Result<JobStatusResponse> {
    api.job_status(id)
        .await
        .with_context(|| format!("查询任务 {id} 失败"))
}

async fn track_job(
    api: &ApiClient,
    status: &mut JobStatusResponse,
    bar: &ProgressBar,
) -> Result<()> {
    let mut speed_meter = FetchSpeed::default();
    let mut last_line = String::new();
    while status.status.is_active() {
        let speed = speed_meter.sample(Instant::now(), status.bytes_done, status.status);
        let line = fetch_progress_line(status, speed);
        if !bar.is_hidden() {
            bar.set_message(line);
            bar.tick();
        } else if line != last_line {
            println!("{line}");
            last_line = line;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        *status = read_job_status(api, &status.job_id).await?;
    }
    Ok(())
}

async fn watch_job(api: &ApiClient, job_id: &str) -> Result<JobStatusResponse> {
    let mut status = read_job_status(api, job_id).await?;
    let bar = fetch_progress_bar();
    let result = track_job(api, &mut status, &bar).await;
    bar.finish_and_clear();
    result?;
    Ok(status)
}

async fn show_status(api: &ApiClient, id: &str, watch: bool) -> Result<i32> {
    let status = if watch {
        watch_job(api, id).await?
    } else {
        read_job_status(api, id).await?
    };
    print_job_details(&status);
    Ok(i32::from(
        watch && !matches!(status.status, JobState::Ready | JobState::Partial),
    ))
}

async fn wait_job_ready(api: &ApiClient, job_id: &str) -> Result<JobStatusResponse> {
    let status = watch_job(api, job_id).await?;
    match status.status {
        JobState::Ready | JobState::Partial => Ok(status),
        JobState::Paused => bail!("任务 {job_id} 已暂停，请运行 relay resume {job_id} 继续取件。"),
        JobState::Canceled => bail!("任务 {job_id} 已取消，无法恢复。如需下载，请重新提交任务。"),
        JobState::Removed => bail!("任务的全部文件已被删除，无法下载"),
        _ => bail!(
            "服务端取件失败：{}",
            status.error.as_deref().unwrap_or("服务器未提供原因")
        ),
    }
}

async fn pull(
    globals: &Globals,
    source: &str,
    is_manifest: bool,
    path: Option<&str>,
    wait: bool,
) -> Result<i32> {
    let manifest = match (is_manifest, path) {
        (true, Some(_)) => bail!("--manifest 和 --path 不能同时使用"),
        (false, Some(_)) => build_url_manifest(source, path)?,
        (_, None) => build_manifest(source, is_manifest)?,
    };
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    submit_pull(&session.api, &manifest, wait).await?;
    Ok(0)
}

async fn submit_pull(api: &ApiClient, manifest: &Manifest, wait: bool) -> Result<()> {
    println!("清单包含 {} 个文件：", manifest.files.len());
    for file in manifest.files.iter().take(10) {
        println!("  {}", file.path);
    }
    if manifest.files.len() > 10 {
        println!("  …（其余 {} 个）", manifest.files.len() - 10);
    }

    let key = random_key();
    let created = submit_with_retry(api, manifest, &key).await?;
    println!(
        "任务已提交：{}（状态：{}）",
        created.job_id,
        job_state_label(created.status)
    );

    if wait {
        let status = wait_job_ready(api, &created.job_id).await?;
        if status.status == JobState::Partial {
            bail!("部分文件已删除，请运行 relay ls 查看剩余文件");
        }
        println!(
            "服务端取件完成：{} 个文件，{}",
            status.files.len(),
            format_size(status.bytes_total.unwrap_or(status.bytes_done))
        );
    } else {
        println!("跟踪取件进度请运行 relay status {} --watch", created.job_id);
    }
    println!("下载到本机请运行 relay get {}", created.job_id);
    Ok(())
}

async fn jobs(globals: &Globals, limit: u32, all: bool) -> Result<i32> {
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    println!(
        "服务器：{}  账号：{}",
        session.api.server(),
        session.config.username
    );
    list_job_pages(&session.api, limit, all).await?;
    Ok(0)
}

async fn list_job_pages(api: &ApiClient, limit: u32, all: bool) -> Result<()> {
    let mut pages = PageHistory::default();
    let mut count = 0;
    loop {
        let page = fetch_job_page(api, pages.cursor(), limit).await?;
        if !page.jobs.is_empty() {
            print_job_page(&page.jobs, false);
            count += page.jobs.len();
        }
        if !all {
            if page.next_cursor.is_some() {
                println!("还有更多任务，运行 relay jobs --all 查看全部。");
            }
            break;
        }
        if !pages.advance(page.next_cursor)? {
            break;
        }
    }
    if count == 0 {
        println!("当前账号暂无任务。");
    } else {
        println!("已列出 {count} 个任务。");
    }
    Ok(())
}

#[cfg(test)]
mod cli_tests;

// ---------------------------------------------------------------------------
// ls
// ---------------------------------------------------------------------------

async fn ls(globals: &Globals, query: Option<String>, limit: u32, all: bool) -> Result<i32> {
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    println!(
        "服务器：{}  账号：{}",
        session.api.server(),
        session.config.username
    );
    let mut pages = PageHistory::default();
    let mut count = 0;
    loop {
        let page = session
            .api
            .list_files(pages.cursor(), limit, query.as_deref())
            .await
            .context("无法加载远端文件")?;
        count += page.files.len();
        if !page.files.is_empty() {
            print_file_page(&page.files, false);
        }
        if !all && page.next_cursor.is_some() {
            println!("已显示前 {count} 个文件，添加 --all 可查看全部。");
            return Ok(0);
        }
        if !pages.advance(page.next_cursor)? {
            break;
        }
    }
    if count == 0 {
        if query.is_some() {
            println!("没有匹配的文件。运行 relay ls 查看全部远端文件。");
        } else {
            println!("暂无可下载的远端文件。运行 relay jobs 查看取件状态。");
        }
    } else {
        println!("共 {count} 个文件");
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// get
// ---------------------------------------------------------------------------

fn remote_from_manifest(manifest: ManifestResponse) -> Vec<RemoteFile> {
    manifest
        .files
        .into_iter()
        .map(|file| RemoteFile {
            file_id: file.file_id,
            job_id: manifest.job_id.clone(),
            manifest_id: manifest.manifest_id.clone(),
            path: file.path,
            size: file.size,
            sha256: file.sha256,
        })
        .collect()
}

async fn download_single_file(
    api: &ApiClient,
    file_id: &str,
    options: &DownloadOptions,
) -> Result<DownloadSummary> {
    let meta = api
        .file_meta(file_id)
        .await
        .map_err(|error| anyhow!("{error}"))?;
    let file = RemoteFile {
        file_id: meta.file_id,
        job_id: meta.job_id,
        manifest_id: meta.manifest_id,
        path: meta.path,
        size: meta.size,
        sha256: meta.sha256,
    };
    download::download_manifest(api, &[file], options).await
}

async fn list_remaining_files(api: &ApiClient, job_id: &str) -> Result<Vec<String>> {
    let mut pages = PageHistory::default();
    let mut ids = Vec::new();
    loop {
        let page = api
            .list_files(pages.cursor(), 200, None)
            .await
            .map_err(|error| anyhow!("{error}"))?;
        for file in page.files {
            if file.job_id == job_id {
                ids.push(file.file_id);
            }
        }
        if !pages.advance(page.next_cursor)? {
            break;
        }
    }
    Ok(ids)
}

async fn download_job(
    api: &ApiClient,
    job_id: &str,
    options: &DownloadOptions,
) -> Result<DownloadSummary> {
    let status = wait_job_ready(api, job_id).await?;
    match status.status {
        JobState::Ready => {
            let manifest = api
                .job_manifest(job_id)
                .await
                .map_err(|error| anyhow!("{error}"))?;
            let files = remote_from_manifest(manifest);
            download::download_manifest(api, &files, options).await
        }
        JobState::Partial => {
            println!("任务不完整：部分文件已被删除，剩余文件仍可单独下载。");
            let ids = list_remaining_files(api, job_id).await?;
            if ids.is_empty() {
                bail!("任务没有剩余可下载的文件");
            }
            println!(
                "剩余 {} 个文件：{}",
                ids.len(),
                ids.iter().take(10).cloned().collect::<Vec<_>>().join(" ")
            );
            if !ui::is_interactive_terminal() {
                bail!("非交互模式下请改用 relay get <文件 ID> 逐个下载剩余文件");
            }
            if !ui::confirm(&format!("是否下载这 {} 个文件？", ids.len()), true)? {
                return Ok(DownloadSummary::default());
            }
            let mut summary = DownloadSummary::default();
            for id in ids {
                match download_single_file(api, &id, options).await {
                    Ok(part) => {
                        summary.files.extend(part.files);
                        summary.failures.extend(part.failures);
                    }
                    Err(error) => summary.failures.push((id, format!("{error:#}"))),
                }
            }
            Ok(summary)
        }
        other => bail!("任务状态为 {}，无法下载", job_state_label(other)),
    }
}

fn print_outcomes(summary: &DownloadSummary) {
    for file in &summary.files {
        if file.skipped {
            println!("跳过（本地已有相同文件）：{}", file.path);
        } else {
            println!(
                "完成：{}（{}，SHA-256 校验通过）",
                file.path,
                format_size(file.bytes)
            );
        }
    }
    for (path, error) in &summary.failures {
        eprintln!("失败：{path}：{error}");
    }
}

fn finish_downloads(summary: &DownloadSummary) -> Result<i32> {
    print_outcomes(summary);
    if summary.files.is_empty() && summary.failures.is_empty() {
        println!("没有需要写入的文件。");
        return Ok(0);
    }
    if summary.all_verified() {
        println!(
            "全部文件校验通过：{} 个文件，{}",
            summary.files.len(),
            format_size(summary.bytes())
        );
        Ok(0)
    } else {
        eprintln!(
            "有 {} 项未完成。处理上方错误后，在同一目录重试可复用已有下载进度。",
            summary.failures.len()
        );
        Ok(1)
    }
}

async fn get(
    globals: &Globals,
    ids: Vec<String>,
    jobs: Option<usize>,
    out: Option<PathBuf>,
    single_stream: bool,
    force_lock: bool,
) -> Result<i32> {
    if ids.is_empty() {
        bail!("请至少指定一个任务 ID（j_…）或文件 ID（f_…）");
    }
    if let Some(id) = ids
        .iter()
        .find(|id| parse_file_id(id).is_none() && parse_job_id(id).is_none())
    {
        bail!("无法识别的 ID {id}。运行 relay jobs 查任务 ID，或 relay ls 查文件 ID。");
    }
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    let options = session.download_options(out.as_deref(), jobs, single_stream, force_lock)?;
    println!(
        "下载到：{}（并发 {}，分段 {}）",
        options.dir.display(),
        options.jobs,
        format_size(options.chunk_size)
    );
    let mut all = DownloadSummary::default();
    for id in &ids {
        let result = if parse_file_id(id).is_some() {
            download_single_file(&session.api, id, &options).await
        } else {
            download_job(&session.api, id, &options).await
        };
        match result {
            Ok(part) => {
                all.files.extend(part.files);
                all.failures.extend(part.failures);
            }
            Err(error) => all.failures.push((id.clone(), format!("{error:#}"))),
        }
    }
    finish_downloads(&all)
}

// ---------------------------------------------------------------------------
// Remote job control
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobControl {
    Pause,
    Resume,
    Cancel,
}

impl JobControl {
    fn label(self) -> &'static str {
        match self {
            Self::Pause => "暂停",
            Self::Resume => "继续",
            Self::Cancel => "取消",
        }
    }

    fn allowed(self, state: JobState) -> bool {
        match self {
            Self::Pause => state.is_active(),
            Self::Resume => state == JobState::Paused,
            Self::Cancel => state.is_active() || state == JobState::Paused,
        }
    }
}

fn validate_job_id(id: &str) -> Result<()> {
    if parse_job_id(id).is_none() {
        bail!("请提供任务 ID（j_…），运行 relay jobs 可查看任务列表。");
    }
    Ok(())
}

async fn control(globals: &Globals, id: &str, action: JobControl, yes: bool) -> Result<i32> {
    validate_job_id(id)?;
    let interactive = ui::is_interactive_terminal();
    if action == JobControl::Cancel && !yes && !interactive {
        bail!("非交互终端取消任务必须同时加 -y 或 --yes");
    }
    let session = Session::open(globals, interactive).await?;
    control_job(&session, id, action, yes).await?;
    Ok(0)
}

async fn control_job(session: &Session, id: &str, action: JobControl, yes: bool) -> Result<()> {
    if action == JobControl::Cancel && !yes {
        println!(
            "服务器：{}  账号：{}",
            session.api.server(),
            session.config.username
        );
        if !ui::confirm(
            &format!("确认取消任务 {id}？服务器将清理该任务已缓存的未发布文件和断点，保留已取消记录及本地副本。取消后无法恢复。"),
            false,
        )? {
            println!("未取消任务 {id}。");
            return Ok(());
        }
    }
    let result = match action {
        JobControl::Pause => session.api.pause_job(id).await,
        JobControl::Resume => session.api.resume_job(id).await,
        JobControl::Cancel => session.api.cancel_job(id).await,
    };
    if let Err(error) = result {
        if error.status == Some(StatusCode::METHOD_NOT_ALLOWED)
            || error.is_code(StatusCode::NOT_FOUND, "http_error")
            || (error.is_code(StatusCode::NOT_FOUND, "not_found") && error.message == "接口不存在")
        {
            bail!("当前服务器不支持{}任务，请升级服务端。", action.label());
        }
        return Err(error).with_context(|| format!("{}任务 {id} 失败", action.label()));
    }
    match action {
        JobControl::Pause => println!("任务 {id} 已暂停。运行 relay resume {id} 可继续取件。"),
        JobControl::Resume => {
            println!("任务 {id} 已恢复取件。已完成文件会保留，源站不支持安全续传时会重下当前文件。")
        }
        JobControl::Cancel => println!("任务 {id} 已取消，无法恢复。可用 relay rm {id} 删除记录。"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// rm
// ---------------------------------------------------------------------------

async fn remove_job_record(session: &Session, id: &str, yes: bool) -> Result<()> {
    let job = read_job_status(&session.api, id).await?;
    if !job.status.can_remove() {
        if job.status.is_active() {
            bail!("任务仍在进行中，请先暂停或取消任务，再删除记录。")
        }
        bail!("任务仍有远端文件，请按文件 ID 删除。删完最后一个文件后，任务会自动移出列表。")
    }
    println!(
        "服务器：{}  账号：{}",
        session.api.server(),
        session.config.username
    );
    print_job_details(&job);
    if !yes {
        if !ui::is_interactive_terminal() {
            bail!("非交互终端删除必须同时加 --yes");
        }
        if !ui::confirm(
            &format!("确认删除任务 {id} 的记录及远端缓存和断点？删除后无法恢复，本地副本会保留。"),
            false,
        )? {
            println!("已取消。");
            return Ok(());
        }
    }
    match session.api.delete_job(id).await {
        Ok(()) => println!("已移除任务记录 {id}。"),
        Err(error) if error.status == Some(StatusCode::METHOD_NOT_ALLOWED) => {
            bail!("当前服务器不支持删除任务记录，请升级服务端。")
        }
        Err(error) => return Err(error).context("删除任务记录失败"),
    }
    Ok(())
}

async fn rm(globals: &Globals, ids: Vec<String>, yes: bool) -> Result<i32> {
    if ids.is_empty() {
        bail!("请指定文件 ID（f_…）或单个已暂停、已取消或失败的任务 ID（j_…）");
    }
    let single_job = ids.len() == 1 && parse_job_id(&ids[0]).is_some();
    if !single_job && ids.iter().any(|id| parse_file_id(id).is_none()) {
        bail!(
            "请指定一个或多个文件 ID（f_…），或单独指定一个已暂停、已取消或失败的任务 ID（j_…）。"
        );
    }
    if !yes && !ui::is_interactive_terminal() {
        bail!("非交互终端删除必须同时加 --yes");
    }
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    if single_job {
        remove_job_record(&session, &ids[0], yes).await?;
        return Ok(0);
    }
    remove_files(&session, &ids, yes).await
}

async fn remove_files(session: &Session, ids: &[String], yes: bool) -> Result<i32> {
    let mut selected = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(parse_file_id(id).context("无效文件 ID")?) {
            continue;
        }
        match session.api.file_meta(id).await {
            Ok(meta) => selected.push(meta),
            Err(error) => bail!("无法读取 {id}：{error}"),
        }
    }
    println!(
        "服务器：{}  账号：{}",
        session.api.server(),
        session.config.username
    );
    let mut rows = Vec::new();
    for meta in &selected {
        rows.push(vec![
            meta.file_id.clone(),
            meta.job_id.clone(),
            meta.path.clone(),
            format_size(meta.size),
        ]);
    }
    ui::print_table(&["文件 ID", "任务 ID", "相对路径", "逻辑大小"], &rows);
    let mut job_ids: Vec<String> = selected.iter().map(|meta| meta.job_id.clone()).collect();
    job_ids.sort();
    job_ids.dedup();
    for job_id in &job_ids {
        if let Ok(status) = session.api.job_status(job_id).await {
            let file_count = status.files.len();
            let logical_size: u64 = status.files.iter().filter_map(|file| file.size).sum();
            let selected_count = selected
                .iter()
                .filter(|meta| &meta.job_id == job_id)
                .count();
            println!(
                "任务 {job_id} 共 {file_count} 个文件（{}），选中 {selected_count} 个。",
                format_size(logical_size)
            );
            if selected_count == file_count {
                println!("删除后，任务 {job_id} 将自动移出列表。");
            }
        }
    }
    let total: u64 = selected.iter().map(|meta| meta.size).sum();
    println!(
        "将删除 {} 个远端文件记录，逻辑大小合计 {}；本地副本不会被删除。",
        selected.len(),
        format_size(total)
    );

    if !yes {
        if !ui::is_interactive_terminal() {
            bail!("非交互终端删除必须同时加 --yes");
        }
        if !ui::confirm("确认删除这些远端文件？", false)? {
            println!("已取消，未做任何修改。");
            return Ok(0);
        }
    }

    let mut failures = 0;
    for meta in &selected {
        match session.api.delete_file(&meta.file_id).await {
            Ok(()) => println!("已删除：{}（{}）", meta.file_id, meta.path),
            Err(error) => {
                failures += 1;
                eprintln!("删除失败：{}：{error}", meta.file_id);
            }
        }
    }
    if failures == 0 {
        println!("全部 {} 个文件记录已删除。", selected.len());
        Ok(0)
    } else {
        eprintln!("{} 个成功，{failures} 个失败。", selected.len() - failures);
        Ok(1)
    }
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

async fn status(globals: &Globals, id: &str, watch: bool) -> Result<i32> {
    validate_job_id(id)?;
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    show_status(&session.api, id, watch).await
}

fn print_job_details(status: &JobStatusResponse) {
    println!(
        "任务 {} · {} · {}",
        status.job_id,
        job_state_label(status.status),
        format_job_bytes(status.bytes_done, status.bytes_total)
    );
    if status.status == JobState::Paused {
        println!("运行 relay resume {} 可继续取件。已完成文件会保留，源站不支持安全续传时会重下当前文件。", status.job_id);
    } else if status.status == JobState::Canceled {
        println!("任务已取消，无法恢复。如需下载，请重新提交任务。");
    }
    if let Some(error) = &status.error {
        println!("错误：{error}");
    }
    if let Some(manifest_id) = &status.manifest_id {
        println!("清单：{manifest_id}");
    }
    let rows: Vec<Vec<String>> = status
        .files
        .iter()
        .map(|file| {
            vec![
                file.path.clone(),
                file.size
                    .map(format_size)
                    .unwrap_or_else(|| String::from("未知")),
                format_size(file.bytes_done),
                match file.status {
                    JobFileState::Pending => "等待",
                    JobFileState::Fetching => "取件中",
                    JobFileState::Paused => "已暂停",
                    JobFileState::Canceled => "已取消",
                    JobFileState::Done => "完成",
                    JobFileState::Failed => "失败",
                }
                .to_owned(),
                file.error.clone().unwrap_or_default(),
            ]
        })
        .collect();
    ui::print_table(&["相对路径", "大小", "已取", "状态", "错误"], &rows);
}

// ---------------------------------------------------------------------------
// config
// ---------------------------------------------------------------------------

async fn config_command(globals: &Globals, show: bool) -> Result<i32> {
    let (config, path) = load_config(globals)?;
    println!("配置文件：{}", path.display());
    let interactive = ui::is_interactive_terminal() && !show;
    if !interactive {
        println!("server = {:?}", config.server);
        println!("username = {:?}", config.username);
        println!("proxy = {:?}", config.proxy);
        println!("proxy_username = {:?}", config.proxy_username);
        println!(
            "proxy_password = {:?}",
            config.proxy_password.as_ref().map(|_| "******")
        );
        println!("download_dir = {:?}", config.download_dir.display());
        println!("jobs = {}", config.jobs);
        println!("chunk_mb = {}", config.chunk_mb);
        return Ok(0);
    }

    edit_config(globals, &config, &path, None).await?;
    Ok(0)
}

fn read_settings(current: &Config) -> Result<Option<Config>> {
    println!("回车沿用当前值，输入 /cancel 取消本次修改，代理地址输入 /clear 可清除代理。");
    let mut values = [
        ("服务器地址", current.server.clone()),
        ("用户名", current.username.clone()),
        ("代理地址", current.proxy.clone().unwrap_or_default()),
        (
            "代理用户名",
            current.proxy_username.clone().unwrap_or_default(),
        ),
        ("默认下载目录", current.download_dir.display().to_string()),
        ("并发数", current.jobs.to_string()),
        ("分段大小 (MB)", current.chunk_mb.to_string()),
    ];
    for (label, value) in &mut values {
        *value = ui::read_line(label, Some(value))?;
        if value == "/cancel" {
            return Ok(None);
        }
    }
    let [(_, server), (_, username), (_, proxy), (_, proxy_username), (_, dir), (_, jobs), (_, chunk)] =
        values;
    let proxy_input = proxy.trim();
    let proxy = if proxy_input == "/clear" {
        None
    } else if proxy_input.is_empty() {
        None
    } else {
        Some(proxy_input)
    };
    let proxy_username = if proxy.is_some() {
        Some(proxy_username.trim())
    } else {
        None
    };
    let proxy_password = if proxy.is_none() {
        None
    } else if current.proxy_password.is_some() {
        let password = ui::read_password("代理密码（回车沿用当前，输入 /clear 清除）")?;
        match password.as_str() {
            "" => current.proxy_password.clone(),
            "/clear" => None,
            "/cancel" => return Ok(None),
            _ => Some(password),
        }
    } else {
        let password = ui::read_password("代理密码（无代理认证可直接回车）")?;
        match password.as_str() {
            "" => None,
            "/cancel" => return Ok(None),
            _ => Some(password),
        }
    };
    let (proxy, proxy_username, proxy_password) =
        config::normalize_proxy_settings(proxy, proxy_username, proxy_password.as_deref())?;
    let draft = Config {
        server: server.trim_end_matches('/').to_owned(),
        username,
        proxy,
        proxy_username,
        proxy_password,
        download_dir: PathBuf::from(dir),
        jobs: jobs.parse().context("并发数必须是整数")?,
        chunk_mb: chunk.parse().context("分段大小必须是整数")?,
    };
    draft.validate()?;
    if !draft.is_configured() {
        bail!("服务器地址和用户名不能为空");
    }
    if !ui::confirm("确认应用设置？切换账号或服务器需验证登录。", false)? {
        return Ok(None);
    }
    Ok(Some(draft))
}

async fn edit_config(
    globals: &Globals,
    current: &Config,
    path: &Path,
    session: Option<&mut Session>,
) -> Result<()> {
    if temporary_overrides(globals) {
        println!("本次使用了命令行指定的身份或代理，仅下载设置会写入配置文件。");
    }
    let Some(draft) = read_settings(current)? else {
        println!("已取消，设置未变更。");
        return Ok(());
    };
    apply_settings(
        globals,
        path,
        current,
        &draft,
        session,
        authenticate(&draft, true),
    )
    .await
}

// Keep the old connection and settings together until both operations succeed.
async fn apply_settings(
    globals: &Globals,
    path: &Path,
    current: &Config,
    draft: &Config,
    session: Option<&mut Session>,
    verify: impl std::future::Future<Output = Result<(ApiClient, bool)>>,
) -> Result<()> {
    let connection = if current.server != draft.server
        || current.username != draft.username
        || current.proxy != draft.proxy
        || current.proxy_username != draft.proxy_username
        || current.proxy_password != draft.proxy_password
    {
        Some(verify.await?)
    } else {
        None
    };
    save_config(globals, draft, path)?;
    if let Some(session) = session {
        if let Some((api, persisted)) = connection {
            session.api = api;
            session.persisted = persisted;
        }
        session.config.clone_from(draft);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Interactive menu
// ---------------------------------------------------------------------------

async fn menu(globals: &Globals) -> Result<i32> {
    if !ui::is_interactive_terminal() {
        bail!("当前不是交互终端；请使用 relay --help 查看短命令");
    }
    let session = Session::open(globals, true).await?;
    menu_loop(session, globals).await
}

async fn menu_loop(mut session: Session, globals: &Globals) -> Result<i32> {
    loop {
        println!("\nRelay Downloader");
        println!(
            "当前账号：{} @ {}",
            session.config.username,
            session.api.server()
        );
        if temporary_overrides(globals) {
            println!("命令行指定的身份或代理仅本次生效。");
        }
        println!(
            "默认下载目录：{}\n",
            config::absolute_download_dir(&session.config, None)?.display()
        );
        println!("1) 新建下载");
        println!("2) 浏览远端文件");
        println!("3) 查看任务");
        println!("4) 设置");
        println!("5) 注销并退出");
        println!("?) 快捷命令");
        if session.persisted {
            println!("0) 退出（保留会话）");
        } else {
            println!("0) 退出（未保存凭据，下次需重新登录）");
        }
        let choice = ui::read_line("请选择", Some("0"))?;
        let result = match choice.trim() {
            "1" => menu_new_download(&session).await,
            "2" => menu_browse(&session).await,
            "3" => menu_view_job(&session).await,
            "4" => {
                let current = session.config.clone();
                let path = session.path.clone();
                edit_config(globals, &current, &path, Some(&mut session))
                    .await
                    .context("未应用设置，继续使用原会话")
            }
            "5" | "logout" => {
                if !ui::confirm("确认注销并退出？下次需登录。", false)? {
                    continue;
                }
                revoke_session(&session.api, &session.config, session.persisted).await?;
                return Ok(0);
            }
            "?" | "help" => {
                print_shortcuts();
                continue;
            }
            "0" | "q" | "quit" => {
                println!("再见。");
                return Ok(0);
            }
            _ => {
                println!("无效选项，请输入 0 至 5 或 ?。");
                continue;
            }
        };
        if let Err(error) = result {
            eprintln!("错误：{error:#}");
        }
    }
}

fn print_shortcuts() {
    println!("\n列表操作");
    println!("  序号 查看详情    g 序号 下载    d 序号 删除    s 筛选文件");
    println!("  任务列表中可用 p 序号 暂停    r 序号 继续    c 序号 取消");
    println!("  p 上一页    n 下一页    h 首页    r 刷新当前页    0 返回");
    println!("\n任务详情");
    println!("  p 暂停    r 继续    c 取消    d 删除    输入后按回车");
    println!("  跟踪时直接按回车只会返回。关闭客户端后，服务端仍会继续取件。");
    println!("  取消会清除未发布的缓存文件和断点，保留已取消记录及本地副本，无法恢复。");
    println!("  取消和删除默认不执行。");
    println!("\n终端命令（将示例 ID 换成实际值）");
    println!("  relay pull <URL> [--wait]    提交下载，可等待取件完成");
    println!("  relay jobs [--all]           查看任务");
    println!("  relay status j_1 --watch     跟踪任务进度");
    println!("  relay pause j_1              暂停服务端取件");
    println!("  relay resume j_1             继续已暂停的任务");
    println!("  relay cancel j_1             取消活动或已暂停的任务");
    println!("  relay ls [关键词] [--all]    浏览远端文件");
    println!("  relay get j_1 或 relay get f_1    下载任务或单个文件");
    println!("  relay rm f_1 或 relay rm j_1      删除远端文件或已暂停、已取消、失败的任务记录");
    println!("  非交互模式下，cancel 和 rm 必须加 -y 或 --yes 确认。");
}

#[cfg(test)]
mod session_tests;

#[cfg(test)]
mod job_view_tests {
    use super::*;

    #[test]
    fn fetch_speed_counts_only_bytes_transferred_since_sampling() {
        let mut meter = FetchSpeed::default();
        let start = Instant::now();
        let sample = |meter: &mut FetchSpeed, seconds, bytes| {
            meter.sample(
                start + Duration::from_secs(seconds),
                bytes,
                JobState::Fetching,
            )
        };
        assert_eq!(sample(&mut meter, 0, 10_000), None);
        assert_eq!(sample(&mut meter, 1, 12_000), Some(2_000));
        assert_eq!(sample(&mut meter, 2, 12_000), Some(1_000));
        assert_eq!(sample(&mut meter, 8, 12_000), Some(0));
        assert_eq!(sample(&mut meter, 9, 1_000), None); // retry reset
        assert_eq!(sample(&mut meter, 10, 3_000), Some(2_000));
        assert_eq!(
            meter.sample(start + Duration::from_secs(11), 3_000, JobState::Verifying),
            None
        );
        assert_eq!(sample(&mut meter, 12, 3_000), None);
    }

    #[test]
    fn unknown_total_shows_speed_without_percentage_or_eta() {
        let mut status = JobStatusResponse {
            job_id: "j_1".into(),
            status: JobState::Fetching,
            bytes_done: 1024,
            bytes_total: None,
            files: vec![],
            error: None,
            manifest_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let line = fetch_progress_line(&status, Some(2048));
        assert!(line.contains("总大小未知"));
        assert!(line.contains("2.0 KiB/s"));
        assert!(!line.contains('%'));
        assert!(!line.contains("预计剩余"));

        status.bytes_total = Some(4096);
        let line = fetch_progress_line(&status, Some(2048));
        assert!(line.contains("25.0%"));
        assert!(line.contains("预计剩余 00:00:02"));
        assert!(!fetch_progress_line(&status, Some(0)).contains("预计剩余"));
        assert!(fetch_progress_line(&status, None).contains("正在测速"));
    }
}
