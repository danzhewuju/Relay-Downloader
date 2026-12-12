//! High-level commands: login, submit, list, download, delete, status, config,
//! and the interactive menu. Every command resolves configuration first and
//! never writes session tokens into TOML.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use rand::RngCore;
use relay_protocol::{
    format_size, parse_file_id, parse_job_id, FileSpec, JobCreatedResponse, JobState,
    JobStatusResponse, Manifest, ManifestResponse, MAX_MANIFEST_FILES,
};
use url::Url;

use crate::api::ApiClient;
use crate::config::{self, Config};
use crate::creds::CredentialStore;
use crate::download::{self, DownloadOptions, DownloadSummary, RemoteFile};
use crate::ui;

#[derive(Debug, Clone, Default)]
pub struct Globals {
    pub config: Option<PathBuf>,
    pub server: Option<String>,
    pub username: Option<String>,
}

#[derive(Debug)]
pub enum Action {
    Login,
    Logout,
    Pull {
        source: String,
        manifest: bool,
        wait: bool,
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
            wait,
        } => pull(&globals, &source, manifest, wait).await,
        Action::Ls { query, limit, all } => ls(&globals, query, limit, all).await,
        Action::Get {
            ids,
            jobs,
            out,
            single_stream,
            force_lock,
        } => get(&globals, ids, jobs, out, single_stream, force_lock).await,
        Action::Rm { ids, yes } => rm(&globals, ids, yes).await,
        Action::Status { id } => status(&globals, &id).await,
        Action::Config { show } => config_command(&globals, show),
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
    Ok((config, path))
}

async fn ensure_configured(config: &mut Config, path: &Path) -> Result<()> {
    if !ui::is_interactive_terminal() {
        bail!("尚未配置服务器或用户名：请先运行 relay login，或使用 --config 指定配置文件");
    }
    if config.server.trim().is_empty() {
        loop {
            let server = ui::read_line("服务器 HTTPS 地址", None)?;
            match ApiClient::new(&server, None, config.jobs) {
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
    let default_dir = if config.download_dir.as_os_str().is_empty() {
        config::default_download_dir()
    } else {
        config.download_dir.clone()
    };
    let dir_text = format!("{}", default_dir.display());
    let dir = ui::read_line("默认下载目录", Some(&dir_text))?;
    config.download_dir = PathBuf::from(dir.trim());
    config.save(path)?;
    println!("配置已保存：{}", path.display());
    Ok(())
}

async fn login_flow(
    api: &mut ApiClient,
    config: &mut Config,
    store: &CredentialStore,
) -> Result<()> {
    if !ui::is_interactive_terminal() {
        bail!("当前不是交互终端，无法隐藏输入密码；请在有终端的会话中运行 relay login");
    }
    if config.username.trim().is_empty() {
        config.username = ui::read_line("用户名", None)?;
    }
    let password = ui::read_password("密码")?;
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
    Ok(())
}

struct Session {
    config: Config,
    path: PathBuf,
    api: ApiClient,
}

impl Session {
    async fn open(globals: &Globals, interactive: bool) -> Result<Self> {
        let (mut config, path) = load_config(globals)?;
        if !config.is_configured() {
            if interactive {
                ensure_configured(&mut config, &path).await?;
            } else {
                bail!("尚未配置服务器或用户名：请先运行 relay login");
            }
        }
        let store = CredentialStore::new();
        let token = store.get(&config.server, &config.username);
        let mut api = ApiClient::new(&config.server, token.clone(), config.jobs)?;
        let mut authenticated = token.is_some();
        if authenticated {
            match api.list_files(None, 1, None).await {
                Ok(_) => {}
                Err(error) if error.is_unauthorized() => {
                    let _ = store.delete(&config.server, &config.username);
                    api.set_token(None);
                    authenticated = false;
                    if !interactive {
                        bail!("会话已过期，请重新运行 relay login（下载断点会保留）");
                    }
                    println!("会话已过期，请重新登录。");
                }
                Err(error) => return Err(anyhow!("{error}")),
            }
        }
        if !authenticated {
            if !interactive {
                bail!("未登录：请先运行 relay login");
            }
            login_flow(&mut api, &mut config, &store).await?;
            config.save(&path)?;
        }
        Ok(Self { config, path, api })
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
    let (mut config, path) = load_config(globals)?;
    let interactive = ui::is_interactive_terminal();
    if config.server.trim().is_empty() {
        if !interactive {
            bail!("配置缺少服务器地址，请先运行 relay login 或编辑配置文件");
        }
        loop {
            let server = ui::read_line("服务器 HTTPS 地址", None)?;
            match ApiClient::new(&server, None, config.jobs) {
                Ok(_) => {
                    config.server = server.trim().trim_end_matches('/').to_owned();
                    break;
                }
                Err(error) => println!("地址不可用：{error:#}"),
            }
        }
    }
    if config.username.trim().is_empty() && interactive {
        config.username = ui::read_line("用户名", None)?;
    }
    if !config.is_configured() {
        bail!("请先配置服务器地址和用户名");
    }

    let store = CredentialStore::new();
    let token = store.get(&config.server, &config.username);
    let mut api = ApiClient::new(&config.server, token, config.jobs)?;
    if api.has_token() {
        match api.list_files(None, 1, None).await {
            Ok(_) => {
                config.save(&path)?;
                println!("当前会话仍然有效：{} @ {}", config.username, config.server);
                return Ok(0);
            }
            Err(error) if error.is_unauthorized() => {
                let _ = store.delete(&config.server, &config.username);
                api.set_token(None);
            }
            Err(error) => return Err(anyhow!("{error}")),
        }
    }
    login_flow(&mut api, &mut config, &store).await?;
    config.save(&path)?;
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
    let api = ApiClient::new(&config.server, Some(token), config.jobs)?;
    match api.logout().await {
        Ok(()) => {}
        Err(error) if error.is_unauthorized() => {}
        Err(error) => eprintln!("撤销服务端会话失败（本地凭据仍会删除）：{error}"),
    }
    store.delete(&config.server, &config.username)?;
    println!("已退出并删除本地凭据");
    Ok(0)
}

// ---------------------------------------------------------------------------
// pull
// ---------------------------------------------------------------------------

fn build_url_manifest(source: &str, path_override: Option<&str>) -> Result<Manifest> {
    let url = Url::parse(source).with_context(|| format!("URL 无效：{source}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("只接受 http/https URL");
    }
    let segment = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or("");
    let decoded = percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .context("URL 中的文件名不是合法 UTF-8，请使用 --path 指定")?
        .into_owned();
    let path = path_override
        .map(str::to_owned)
        .unwrap_or_else(|| decoded.clone());
    if path.is_empty() {
        bail!("无法从 URL 推断文件名，请使用 --path 指定相对路径");
    }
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
        JobState::Ready => "可下载",
        JobState::Failed => "失败",
        JobState::Partial => "部分文件已删除",
        JobState::Removed => "全部文件已删除",
    }
}

async fn wait_job_ready(api: &ApiClient, job_id: &str) -> Result<JobStatusResponse> {
    let animated = ui::is_interactive_terminal();
    let mut last_line = String::new();
    loop {
        let status = api
            .job_status(job_id)
            .await
            .map_err(|error| anyhow!("查询任务失败：{error}"))?;
        match status.status {
            JobState::Ready | JobState::Partial => {
                if animated {
                    println!();
                }
                return Ok(status);
            }
            JobState::Failed => {
                if animated {
                    println!();
                }
                bail!(
                    "服务端取件失败：{}",
                    status
                        .error
                        .unwrap_or_else(|| String::from("服务器未提供原因"))
                );
            }
            JobState::Removed => {
                if animated {
                    println!();
                }
                bail!("任务的全部文件已被删除，无法下载");
            }
            state => {
                let total = status
                    .bytes_total
                    .map(format_size)
                    .unwrap_or_else(|| String::from("未知"));
                let text = format!(
                    "{}：{} / {}",
                    job_state_label(state),
                    format_size(status.bytes_done),
                    total
                );
                if animated {
                    print!("\r{text}");
                    std::io::stdout().flush().ok();
                } else if text != last_line {
                    println!("{text}");
                }
                last_line = text;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn pull(globals: &Globals, source: &str, is_manifest: bool, wait: bool) -> Result<i32> {
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    let manifest = build_manifest(source, is_manifest)?;
    println!("清单包含 {} 个文件：", manifest.files.len());
    for file in manifest.files.iter().take(10) {
        println!("  {}", file.path);
    }
    if manifest.files.len() > 10 {
        println!("  …（其余 {} 个）", manifest.files.len() - 10);
    }

    let key = random_key();
    let created = submit_with_retry(&session.api, &manifest, &key).await?;
    println!(
        "任务已提交：{}（状态：{}）",
        created.job_id,
        job_state_label(created.status)
    );

    if wait {
        let status = wait_job_ready(&session.api, &created.job_id).await?;
        println!(
            "服务端取件完成：{} 个文件，{}",
            status.files.len(),
            format_size(status.bytes_total.unwrap_or(status.bytes_done))
        );
        if status.status == JobState::Ready && ui::confirm("现在开始下载？", true)? {
            let options = session.download_options(None, None, false, false)?;
            let summary = download_job(&session.api, &created.job_id, &options).await?;
            return finish_downloads(&summary);
        }
    } else {
        println!(
            "运行 relay get {} 开始下载；可随时中断，再次执行会续传。",
            created.job_id
        );
    }
    Ok(0)
}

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
    let limit = limit.clamp(1, 200);
    let mut cursor: Option<String> = None;
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut pages = 0;
    loop {
        pages += 1;
        let page = session
            .api
            .list_files(cursor.as_deref(), limit, query.as_deref())
            .await
            .map_err(|error| anyhow!("{error}"))?;
        for file in &page.files {
            rows.push(vec![
                file.file_id.clone(),
                file.job_id.clone(),
                file.path.clone(),
                format_size(file.size),
                format!("{}", file.cached_at.format("%Y-%m-%d %H:%M")),
            ]);
        }
        if !all || pages >= 100 {
            break;
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    if rows.is_empty() {
        println!("（没有已发布的文件）");
    } else {
        ui::print_table(
            &["文件 ID", "任务 ID", "相对路径", "大小", "缓存时间 (UTC)"],
            &rows,
        );
        println!("共 {} 个文件", rows.len());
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
    let mut cursor: Option<String> = None;
    let mut ids = Vec::new();
    for _ in 0..20 {
        let page = api
            .list_files(cursor.as_deref(), 200, None)
            .await
            .map_err(|error| anyhow!("{error}"))?;
        for file in page.files {
            if file.job_id == job_id {
                ids.push(file.file_id);
            }
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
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
            "有 {} 个文件未完成；本地断点已保留，重新执行同一命令可继续。",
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
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    let options = session.download_options(out.as_deref(), jobs, single_stream, force_lock)?;
    println!(
        "下载到：{}（并发 {}，分段 {}）",
        options.dir.display(),
        options.jobs,
        format_size(options.chunk_size)
    );
    let mut all = DownloadSummary::default();
    let mut exit_code = 0;
    for id in &ids {
        let result = if parse_file_id(id).is_some() {
            download_single_file(&session.api, id, &options).await
        } else if parse_job_id(id).is_some() {
            download_job(&session.api, id, &options).await
        } else {
            Err(anyhow!("无法识别的 ID：{id}（应以 f_ 或 j_ 开头）"))
        };
        match result {
            Ok(part) => {
                all.files.extend(part.files);
                all.failures.extend(part.failures);
            }
            Err(error) => {
                eprintln!("错误：{error:#}");
                exit_code = 1;
            }
        }
    }
    let summary_code = finish_downloads(&all)?;
    Ok(exit_code.max(summary_code))
}

// ---------------------------------------------------------------------------
// rm
// ---------------------------------------------------------------------------

async fn rm(globals: &Globals, ids: Vec<String>, yes: bool) -> Result<i32> {
    if ids.is_empty() {
        bail!("请至少指定一个文件 ID（f_…）");
    }
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    let mut selected = Vec::new();
    for id in &ids {
        if parse_file_id(id).is_none() {
            bail!("删除只针对单个文件，请使用 f_ 开头的文件 ID（收到 {id}）");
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
                "任务 {job_id}：共 {file_count} 个文件（逻辑大小 {}），本次选中 {selected_count} 个",
                format_size(logical_size)
            );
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

async fn status(globals: &Globals, id: &str) -> Result<i32> {
    if parse_job_id(id).is_none() {
        bail!("请提供任务 ID（j_…）");
    }
    let session = Session::open(globals, ui::is_interactive_terminal()).await?;
    let status = session
        .api
        .job_status(id)
        .await
        .map_err(|error| anyhow!("{error}"))?;
    println!(
        "任务 {}  状态：{}  已取：{} / {}",
        status.job_id,
        job_state_label(status.status),
        format_size(status.bytes_done),
        status
            .bytes_total
            .map(format_size)
            .unwrap_or_else(|| String::from("未知"))
    );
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
                    relay_protocol::JobFileState::Pending => "等待",
                    relay_protocol::JobFileState::Fetching => "取件中",
                    relay_protocol::JobFileState::Done => "完成",
                    relay_protocol::JobFileState::Failed => "失败",
                }
                .to_owned(),
                file.error.clone().unwrap_or_default(),
            ]
        })
        .collect();
    ui::print_table(&["相对路径", "大小", "已取", "状态", "错误"], &rows);
    Ok(0)
}

// ---------------------------------------------------------------------------
// config
// ---------------------------------------------------------------------------

fn config_command(globals: &Globals, show: bool) -> Result<i32> {
    let (mut config, path) = load_config(globals)?;
    println!("配置文件：{}", path.display());
    let interactive = ui::is_interactive_terminal() && !show;
    if !interactive {
        println!("server = {:?}", config.server);
        println!("username = {:?}", config.username);
        println!("download_dir = {:?}", config.download_dir.display());
        println!("jobs = {}", config.jobs);
        println!("chunk_mb = {}", config.chunk_mb);
        return Ok(0);
    }

    let server = ui::read_line("服务器地址", Some(&config.server))?;
    config.store_server(&server);
    let username = ui::read_line("用户名", Some(&config.username))?;
    config.username = username.trim().to_owned();
    let dir_text = format!("{}", config.download_dir.display());
    let dir = ui::read_line("默认下载目录", Some(&dir_text))?;
    config.download_dir = PathBuf::from(dir.trim());
    let jobs_text = ui::read_line("并发数", Some(&format!("{}", config.jobs)))?;
    config.jobs = jobs_text.trim().parse().context("并发数必须是整数")?;
    let chunk_text = ui::read_line("分段大小 (MB)", Some(&format!("{}", config.chunk_mb)))?;
    config.chunk_mb = chunk_text.trim().parse().context("分段大小必须是整数")?;
    if !config.server.is_empty() {
        ApiClient::new(&config.server, None, config.jobs)?;
    }
    config.validate()?;
    config.save(&path)?;
    println!("配置已保存：{}", path.display());
    println!("提示：更改服务器或用户名后，需要重新运行 relay login。");
    Ok(0)
}

impl Config {
    fn store_server(&mut self, server: &str) {
        self.server = server.trim().trim_end_matches('/').to_owned();
    }
}

// ---------------------------------------------------------------------------
// Interactive menu
// ---------------------------------------------------------------------------

async fn menu(globals: &Globals) -> Result<i32> {
    if !ui::is_interactive_terminal() {
        bail!("当前不是交互终端；请使用 relay --help 查看短命令");
    }
    let (mut config, path) = load_config(globals)?;
    if !config.is_configured() {
        ensure_configured(&mut config, &path).await?;
    }
    let session = Session::open(globals, true).await?;
    menu_loop(session).await
}

async fn menu_loop(mut session: Session) -> Result<i32> {
    loop {
        println!();
        println!(
            "Relay Downloader — {}（{}）",
            session.api.server(),
            session.config.username
        );
        println!("1) 新建下载");
        println!("2) 浏览远端文件");
        println!("3) 查看任务");
        println!("4) 设置");
        println!("0) 退出");
        let choice = ui::read_line("请选择", Some("0"))?;
        match choice.trim() {
            "1" => {
                if let Err(error) = menu_new_download(&session).await {
                    eprintln!("错误：{error:#}");
                }
            }
            "2" => {
                if let Err(error) = menu_browse(&session).await {
                    eprintln!("错误：{error:#}");
                }
            }
            "3" => {
                if let Err(error) = menu_view_job(&session).await {
                    eprintln!("错误：{error:#}");
                }
            }
            "4" => {
                let mut config = session.config.clone();
                if let Err(error) = edit_config(&mut config, &session.path) {
                    eprintln!("错误：{error:#}");
                } else {
                    session.config = config;
                }
            }
            "0" | "q" | "quit" => {
                println!("再见。");
                return Ok(0);
            }
            _ => println!("无效选项。"),
        }
    }
}

fn edit_config(config: &mut Config, path: &Path) -> Result<()> {
    let server = ui::read_line("服务器地址", Some(&config.server))?;
    config.store_server(&server);
    let username = ui::read_line("用户名", Some(&config.username))?;
    config.username = username.trim().to_owned();
    let dir_text = format!("{}", config.download_dir.display());
    let dir = ui::read_line("默认下载目录", Some(&dir_text))?;
    config.download_dir = PathBuf::from(dir.trim());
    let jobs_text = ui::read_line("并发数", Some(&format!("{}", config.jobs)))?;
    config.jobs = jobs_text.trim().parse().context("并发数必须是整数")?;
    let chunk_text = ui::read_line("分段大小 (MB)", Some(&format!("{}", config.chunk_mb)))?;
    config.chunk_mb = chunk_text.trim().parse().context("分段大小必须是整数")?;
    if !config.server.is_empty() {
        ApiClient::new(&config.server, None, config.jobs)?;
    }
    config.validate()?;
    config.save(path)?;
    println!("配置已保存：{}", path.display());
    Ok(())
}

async fn menu_new_download(session: &Session) -> Result<()> {
    let source = ui::read_line("输入模型 URL，或本地 JSON 清单文件路径", None)?;
    let is_manifest = !(source.starts_with("http://") || source.starts_with("https://"));
    let manifest = build_manifest(&source, is_manifest)?;
    println!("清单包含 {} 个文件。", manifest.files.len());
    let created = submit_with_retry(&session.api, &manifest, &random_key()).await?;
    println!("任务已提交：{}", created.job_id);
    if ui::confirm("现在等待服务端取件完成？", true)? {
        let status = wait_job_ready(&session.api, &created.job_id).await?;
        println!(
            "服务端取件完成：{} 个文件，{}",
            status.files.len(),
            format_size(status.bytes_total.unwrap_or(status.bytes_done))
        );
        if status.status == JobState::Ready && ui::confirm("现在开始下载？", true)? {
            let options = session.download_options(None, None, false, false)?;
            let summary = download_job(&session.api, &created.job_id, &options).await?;
            finish_downloads(&summary)?;
        }
    }
    Ok(())
}

async fn menu_browse(session: &Session) -> Result<()> {
    let filter = ui::read_line("按名称筛选（留空显示全部）", Some(""))?;
    let query = if filter.trim().is_empty() {
        None
    } else {
        Some(filter.trim().to_owned())
    };
    let page = session
        .api
        .list_files(None, 50, query.as_deref())
        .await
        .map_err(|error| anyhow!("{error}"))?;
    if page.files.is_empty() {
        println!("（没有匹配的远端文件）");
        return Ok(());
    }
    let mut rows = Vec::new();
    for (index, file) in page.files.iter().enumerate() {
        rows.push(vec![
            format!("{}", index + 1),
            file.file_id.clone(),
            file.job_id.clone(),
            ui::truncate(&file.path, 48),
            format_size(file.size),
            format!("{}", file.cached_at.format("%Y-%m-%d %H:%M")),
        ]);
    }
    ui::print_table(
        &[
            "序号",
            "文件 ID",
            "任务 ID",
            "相对路径",
            "大小",
            "缓存时间 (UTC)",
        ],
        &rows,
    );
    let choice = ui::read_line("输入序号进行操作（0 返回）", Some("0"))?;
    let index: usize = match choice.trim().parse() {
        Ok(value) => value,
        Err(_) => {
            println!("无效序号。");
            return Ok(());
        }
    };
    if index == 0 {
        return Ok(());
    }
    let Some(file) = page.files.get(index - 1) else {
        println!("序号超出范围。");
        return Ok(());
    };
    println!("已选择：{}（{}）", file.path, file.file_id);

    let action = ui::read_line("1) 下载  2) 删除  0) 返回", Some("0"))?;
    match action.trim() {
        "1" => {
            let options = session.download_options(None, None, false, false)?;
            let summary = download_single_file(&session.api, &file.file_id, &options).await?;
            finish_downloads(&summary)?;
        }
        "2" => {
            if !ui::confirm(
                &format!("确认删除远端文件记录 {}？本地副本不会被删除。", file.path),
                false,
            )? {
                println!("已取消。");
                return Ok(());
            }
            session
                .api
                .delete_file(&file.file_id)
                .await
                .map_err(|error| anyhow!("{error}"))?;
            println!("已删除 {}", file.file_id);
        }
        _ => {}
    }
    Ok(())
}

async fn menu_view_job(session: &Session) -> Result<()> {
    let id = ui::read_line("输入任务 ID（j_…）", None)?;
    if parse_job_id(&id).is_none() {
        bail!("任务 ID 应以 j_ 开头");
    }
    let status = session
        .api
        .job_status(&id)
        .await
        .map_err(|error| anyhow!("{error}"))?;
    println!(
        "任务 {}  状态：{}  已取：{} / {}",
        status.job_id,
        job_state_label(status.status),
        format_size(status.bytes_done),
        status
            .bytes_total
            .map(format_size)
            .unwrap_or_else(|| String::from("未知"))
    );
    if let Some(error) = &status.error {
        println!("错误：{error}");
    }
    let rows: Vec<Vec<String>> = status
        .files
        .iter()
        .map(|file| {
            vec![
                ui::truncate(&file.path, 48),
                file.size
                    .map(format_size)
                    .unwrap_or_else(|| String::from("未知")),
                format_size(file.bytes_done),
                file.status.as_str().to_owned(),
            ]
        })
        .collect();
    ui::print_table(&["相对路径", "大小", "已取", "状态"], &rows);
    if status.status == JobState::Ready && ui::confirm("现在下载这个任务？", true)? {
        let options = session.download_options(None, None, false, false)?;
        let summary = download_job(&session.api, &id, &options).await?;
        finish_downloads(&summary)?;
    }
    Ok(())
}
