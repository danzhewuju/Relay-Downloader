//! Upstream fetcher: policy-checked HTTP(S) reads, streaming SHA-256, retry
//! with backoff, and the atomic publish of a fully verified job manifest.

mod control;
mod ranges;
pub(crate) use control::Controls;
use control::Stop;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::StreamExt;
use relay_protocol::manifest_id;
use reqwest::header::{HeaderMap, ACCEPT_ENCODING, LOCATION, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode, Url};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::db::{Checkpoint, DbResult, JobFileRow};
use crate::storage::Storage;
use crate::AppState;

const MAX_ATTEMPTS: u32 = 5;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const SPACE_CHECK_INTERVAL: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
enum FetchError {
    Transient {
        message: String,
        retry_after: Option<Duration>,
    },
    Permanent(String),
    Quota(String),
    RangeUnsupported(&'static str),
    Stopped,
}

impl FetchError {
    fn transient(message: impl Into<String>) -> Self {
        Self::Transient {
            message: message.into(),
            retry_after: None,
        }
    }

    fn permanent(message: impl Into<String>) -> Self {
        Self::Permanent(message.into())
    }

    fn permanent_io(error: std::io::Error) -> Self {
        Self::permanent(format!("操作取件临时文件失败：{error}"))
    }

    fn quota(message: impl Into<String>) -> Self {
        Self::Quota(message.into())
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Transient { message, .. } => f.write_str(message),
            FetchError::Permanent(message) | FetchError::Quota(message) => f.write_str(message),
            FetchError::RangeUnsupported(reason) => f.write_str(reason),
            FetchError::Stopped => f.write_str("用户已停止取件"),
        }
    }
}

impl std::error::Error for FetchError {}

/// Consume the job queue, bounding how many jobs fetch at the same time.
pub async fn scheduler(state: Arc<AppState>, mut receiver: mpsc::Receiver<i64>) {
    while let Some(job_id) = receiver.recv().await {
        let Ok(permit) = state.fetch_semaphore.clone().acquire_owned().await else {
            break;
        };
        let task_state = state.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let slot = task_state.fetch_controls.slot(job_id);
            let mut writer = slot.lock().await;
            let db = task_state.db.clone();
            match db_task(move || db.set_job_fetching(job_id, Utc::now().timestamp())).await {
                Ok(true) => (),
                Ok(false) => return,
                Err(error) => {
                    tracing::error!(job = job_id, "cannot claim job: {error}");
                    return;
                }
            }
            let (signal, mut stop) = Stop::channel();
            *writer = Some(signal);
            drop(writer);
            let result = fetch_job(&task_state, job_id, &mut stop).await;
            let published = result.is_ok();
            match result {
                Ok(()) => tracing::info!(job = job_id, "job published"),
                Err(FetchError::Stopped) => tracing::info!(job = job_id, "fetch stopped"),
                Err(error) => {
                    tracing::warn!(job = job_id, "fetch failed: {error}");
                    let now = Utc::now().timestamp();
                    let message = format!("{error}");
                    let db = task_state.db.clone();
                    let _ = tokio::task::spawn_blocking(move || db.fail_job(job_id, &message, now))
                        .await;
                }
            }
            // Closing the receiver acknowledges that no more writes can arrive.
            drop(stop);
            drop(slot);
            if published && task_state.packages.is_some() {
                match crate::packages::materialize_job(&task_state, job_id).await {
                    Ok(count) => {
                        tracing::info!(job = job_id, files = count, "package view materialized")
                    }
                    Err(error) => {
                        tracing::warn!(job = job_id, "package view materialize failed: {error:#}")
                    }
                }
            }
        });
    }
}

async fn db_task<T, F>(f: F) -> Result<T, FetchError>
where
    T: Send + 'static,
    F: FnOnce() -> DbResult<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(FetchError::permanent(format!("数据库错误：{error}"))),
        Err(error) => Err(FetchError::permanent(format!("数据库任务失败：{error}"))),
    }
}

async fn fetch_job(state: &Arc<AppState>, job_id: i64, stop: &mut Stop) -> Result<(), FetchError> {
    let db = state.db.clone();
    let files = db_task(move || db.get_job_files(job_id)).await?;
    let mut completed_bytes: u64 = files
        .iter()
        .filter(|file| file.status == "done")
        .map(|file| file.size.unwrap_or(0).max(0) as u64)
        .sum();

    for file in files.iter().filter(|file| file.status != "done") {
        stop.check()?;
        let file_id = file.id;
        let db = state.db.clone();
        db_task(move || db.set_file_fetching(file_id)).await?;

        match fetch_one(state, file, completed_bytes, stop).await {
            Ok(size) => {
                completed_bytes = completed_bytes.saturating_add(size);
                let now = Utc::now().timestamp();
                let db = state.db.clone();
                db_task(move || db.set_job_bytes(job_id, completed_bytes, None, now)).await?;
            }
            Err(FetchError::Stopped) => return Err(FetchError::Stopped),
            Err(error) => {
                let message = format!("{}：{}", file.path, error);
                let file_id = file.id;
                let db = state.db.clone();
                let failure = message.clone();
                let _ = db_task(move || {
                    db.clear_checkpoint(job_id)?;
                    db.fail_file(file_id, &failure)
                })
                .await;
                let _ = state.storage.discard_partial(job_id);
                return Err(FetchError::permanent(message));
            }
        }
    }

    let now = Utc::now().timestamp();
    let db = state.db.clone();
    db_task(move || db.set_job_verifying(job_id, now)).await?;

    let db = state.db.clone();
    let files = db_task(move || db.get_job_files(job_id)).await?;
    if let Some(unfinished) = files.iter().find(|file| file.status != "done") {
        return Err(FetchError::permanent(format!(
            "文件 {} 未完成，无法发布清单",
            unfinished.path
        )));
    }
    let total: u64 = files
        .iter()
        .map(|file| file.size.unwrap_or(0).max(0) as u64)
        .sum();
    let nonce = format!("{:016x}", rand::random::<u64>());
    stop.check()?;
    let published_manifest = manifest_id(job_id, &nonce);
    let now = Utc::now().timestamp();
    let db = state.db.clone();
    db_task(move || db.publish_job(job_id, &published_manifest, total, now)).await
}

async fn fetch_one(
    state: &Arc<AppState>,
    file: &JobFileRow,
    completed_base: u64,
    stop: &mut Stop,
) -> Result<u64, FetchError> {
    let job_id = file.job_id;
    let url = Url::parse(&file.source_url)
        .map_err(|error| FetchError::permanent(format!("源站 URL 无效：{error}")))?;
    let mut connections = state.cfg.source_connections;
    let mut attempt = 1;
    loop {
        let delay = match try_fetch(state, file, &url, completed_base, connections, stop).await {
            Ok(size) => return Ok(size),
            Err(FetchError::RangeUnsupported(reason)) => {
                tracing::warn!(
                    job = job_id,
                    file = file.id,
                    reason,
                    "分段取件已中止，重新单连接取件"
                );
                let db = state.db.clone();
                db_task(move || db.clear_checkpoint(job_id)).await?;
                connections = 1;
                Duration::ZERO
            }
            Err(FetchError::Transient {
                message,
                retry_after,
            }) if attempt < MAX_ATTEMPTS => {
                let delay = retry_delay(attempt, retry_after);
                tracing::warn!(
                    file = %file.path,
                    attempt,
                    "源站临时错误：{message}；将在 {delay:?} 后重试"
                );
                attempt += 1;
                delay
            }
            Err(error) => return Err(error),
        };
        // Keep a validated checkpoint through transient errors, even during backoff.
        let file_id = file.id;
        let db = state.db.clone();
        let offset = db_task(move || {
            let offset = db.checkpoint(file_id)?.map_or(0, |prefix| prefix.offset);
            db.set_file_fetching(file_id)?;
            db.set_job_bytes(
                job_id,
                completed_base + offset,
                None,
                Utc::now().timestamp(),
            )?;
            Ok(offset)
        })
        .await?;
        if offset == 0 {
            state
                .storage
                .discard_partial(job_id)
                .map_err(FetchError::permanent_io)?;
        }
        if !delay.is_zero() {
            stop.until(tokio::time::sleep(delay)).await?;
        }
    }
}

fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    let backoff = retry_after.unwrap_or_else(|| Duration::from_secs((1u64 << attempt).min(30)));
    backoff + Duration::from_millis(rand::random::<u64>() % 750)
}

/// Rebuild the streaming hash without loading a large partial file into memory.
/// A crash during a previous resume can leave extra, uncommitted bytes at EOF.
async fn restore_prefix(
    path: &Path,
    prefix: &Checkpoint,
    stop: &mut Stop,
) -> Result<(tokio::fs::File, Sha256), FetchError> {
    let mut handle = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .await
        .map_err(|_| FetchError::RangeUnsupported("无法读取断点文件"))?;
    let mut hasher = Sha256::new();
    let mut remaining = prefix.offset;
    let mut buffer = vec![0; 1024 * 1024];
    while remaining > 0 {
        stop.check()?;
        let len = remaining.min(buffer.len() as u64) as usize;
        handle
            .read_exact(&mut buffer[..len])
            .await
            .map_err(|_| FetchError::RangeUnsupported("断点文件不完整"))?;
        hasher.update(&buffer[..len]);
        remaining -= len as u64;
    }
    if hasher.clone().finalize()[..] != prefix.digest {
        return Err(FetchError::RangeUnsupported("断点文件校验失败"));
    }
    handle
        .set_len(prefix.offset)
        .await
        .map_err(FetchError::permanent_io)?;
    Ok((handle, hasher))
}

async fn try_fetch(
    state: &Arc<AppState>,
    file: &JobFileRow,
    url: &Url,
    completed_base: u64,
    connections: usize,
    stop: &mut Stop,
) -> Result<u64, FetchError> {
    let job_id = file.job_id;
    let file_id = file.id;
    let temp_path = state.storage.partial_path(job_id);
    let db = state.db.clone();
    let mut prefix = db_task(move || db.checkpoint(file_id)).await?;
    let mut plan = prefix
        .as_ref()
        .map(|p| ranges::Plan::resume(p, file, connections))
        .transpose()?;
    let mut restored = match &prefix {
        Some(prefix) => Some(restore_prefix(&temp_path, prefix, stop).await?),
        None => None,
    };
    let (source, response) = stop
        .until(open_source(state, url, connections, plan.as_ref()))
        .await??;
    // A 200 response to If-Range is a complete replacement. Consume that
    // response directly, without appending to the prefix or requesting it twice.
    if plan.is_some() && response.status() == StatusCode::OK {
        drop(restored.take());
        let db = state.db.clone();
        db_task(move || {
            db.clear_checkpoint(job_id)?;
            db.set_file_fetching(file_id)?;
            db.set_job_bytes(job_id, completed_base, None, Utc::now().timestamp())
        })
        .await?;
        state
            .storage
            .discard_partial(job_id)
            .map_err(FetchError::permanent_io)?;
        prefix = None;
        plan = None;
    }
    let offset = prefix.as_ref().map_or(0, |p| p.offset);
    let content_length = prefix
        .as_ref()
        .map(|p| p.total)
        .or_else(|| response.content_length());
    let etag = ranges::validator(&response);
    let resumable =
        ranges::identity(&response) && (etag.is_some() || file.expected_sha256.is_some());
    let cfg = &state.cfg;

    if let Some(length) = content_length {
        if completed_base.saturating_add(length) > cfg.max_job_bytes {
            return Err(FetchError::quota(format!(
                "单个任务超过服务器允许的最大字节数（{}）",
                relay_protocol::format_size(cfg.max_job_bytes)
            )));
        }
        let db = state.db.clone();
        let usage = db_task(move || db.cache_usage()).await?;
        if usage.saturating_add(length - offset) > cfg.max_cache_bytes {
            return Err(FetchError::quota("服务器缓存总量将超过配额，请先清理"));
        }
        crate::disk::ensure_space(&cfg.data_dir, length - offset, cfg.min_free_bytes)
            .map_err(FetchError::quota)?;
        let size = i64::try_from(length)
            .map_err(|_| FetchError::quota("源站声明的文件大小超出可记录范围"))?;
        let file_id = file.id;
        let db = state.db.clone();
        db_task(move || db.set_file_size(file_id, size)).await?;
    }

    let mut chunks = stop
        .until(ranges::body(&source, response, connections, file, plan))
        .await?;
    let (mut handle, mut hasher) = match restored {
        Some(pair) => pair,
        None => {
            let handle = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
                .await
                .map_err(FetchError::permanent_io)?;
            (handle, Sha256::new())
        }
    };
    let mut written = offset;
    let mut last_progress = Instant::now();
    let mut last_space_check = offset;

    while let Ok(Some(chunk)) = stop.until(chunks.next()).await {
        let chunk = chunk?;
        handle
            .write_all(&chunk)
            .await
            .map_err(|error| FetchError::permanent(format!("写入缓存文件失败：{error}")))?;
        hasher.update(&chunk);
        written += chunk.len() as u64;

        if let Some(expected) = content_length {
            if written > expected {
                return Err(FetchError::permanent("源站返回的字节数超过 Content-Length"));
            }
        }
        if completed_base.saturating_add(written) > cfg.max_job_bytes {
            return Err(FetchError::quota("取件字节数超过单个任务配额"));
        }
        if last_progress.elapsed() >= PROGRESS_INTERVAL {
            let now = Utc::now().timestamp();
            let db = state.db.clone();
            let file_id = file.id;
            let done = written;
            let base = completed_base;
            let _ = db_task(move || {
                db.set_file_progress(file_id, done)?;
                db.set_job_bytes(job_id, base.saturating_add(done), None, now)
            })
            .await;
            last_progress = Instant::now();
        }
        if written - last_space_check >= SPACE_CHECK_INTERVAL {
            crate::disk::ensure_space(&cfg.data_dir, 0, cfg.min_free_bytes)
                .map_err(FetchError::quota)?;
            let db = state.db.clone();
            let usage = db_task(move || db.cache_usage()).await?;
            if usage.saturating_add(written - offset) > cfg.max_cache_bytes {
                return Err(FetchError::quota("取件过程中缓存总量超过配额，已中止"));
            }
            last_space_check = written;
        }
    }

    drop(chunks);
    handle
        .flush()
        .await
        .map_err(|error| FetchError::permanent(format!("刷写缓存文件失败：{error}")))?;
    // Cancellation never needs a durable prefix. The controller will unlink
    // the file after recording the canceled state, including during re-hashing.
    if stop.canceling() {
        return Err(FetchError::Stopped);
    }
    handle
        .sync_all()
        .await
        .map_err(|error| FetchError::permanent(format!("同步缓存文件失败：{error}")))?;
    drop(handle);

    if stop.check().is_err() && content_length != Some(written) {
        if let Some(total) = content_length.filter(|_| stop.pausing() && resumable && written > 0) {
            let prefix = Checkpoint {
                offset: written,
                total,
                etag: etag.map(|v| v.as_bytes().to_vec()),
                digest: hasher.finalize().to_vec(),
            };
            let db = state.db.clone();
            db_task(move || db.save_checkpoint(job_id, file_id, prefix)).await?;
        } else if stop.pausing() {
            state
                .storage
                .discard_partial(job_id)
                .map_err(FetchError::permanent_io)?;
        }
        return Err(FetchError::Stopped);
    }

    if let Some(expected) = content_length {
        if written != expected {
            return Err(FetchError::transient(format!(
                "源站连接提前结束：收到 {written} / {expected} 字节"
            )));
        }
    }

    let sha256 = hex::encode(hasher.finalize());
    if let Some(expected_sha256) = &file.expected_sha256 {
        if !expected_sha256.eq_ignore_ascii_case(&sha256) {
            return Err(FetchError::permanent(
                "取回内容的 SHA-256 与清单声明不一致，已丢弃本次结果",
            ));
        }
    }

    publish_file(state, &temp_path, &sha256, written, file, job_id).await?;
    Ok(written)
}

async fn publish_file(
    state: &Arc<AppState>,
    temp_path: &Path,
    sha256: &str,
    size: u64,
    file: &JobFileRow,
    job_id: i64,
) -> Result<(), FetchError> {
    let storage = state.storage.clone();
    let temp = temp_path.to_path_buf();
    let digest = sha256.to_owned();
    tokio::task::spawn_blocking(move || storage.install_blob(&temp, &digest))
        .await
        .map_err(|error| FetchError::permanent(format!("安装缓存对象任务失败：{error}")))?
        .map_err(|error| FetchError::permanent(format!("安装缓存对象失败：{error}")))?;

    let rel_path = Storage::rel_path(sha256);
    let now = Utc::now().timestamp();
    let db = state.db.clone();
    let digest = sha256.to_owned();
    let blob_id = db_task(move || db.ensure_blob(&digest, size, &rel_path, now)).await?;

    let db = state.db.clone();
    let digest = sha256.to_owned();
    let file_id = file.id;
    db_task(move || db.finish_file(file_id, job_id, &digest, size, blob_id, now)).await?;
    Ok(())
}

/// Reuse the final hop's pinned HTTP/1.1 client and its authorization decision.
struct Source<'a> {
    client: Client,
    url: Url,
    token: Option<&'a str>,
}

impl Source<'_> {
    fn request(&self) -> reqwest::RequestBuilder {
        let request = self
            .client
            .get(self.url.clone())
            .header(ACCEPT_ENCODING, "identity");
        match self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }
}

async fn open_source<'a>(
    state: &'a AppState,
    initial: &Url,
    connections: usize,
    resume: Option<&ranges::Plan>,
) -> Result<(Source<'a>, Response), FetchError> {
    let mut current = initial.clone();
    for _ in 0..=5 {
        let addresses = resolve_and_check(&state.cfg, &current).await?;
        let source = Source {
            client: build_client(&current, addresses[0], connections)?,
            token: if current.origin() == initial.origin() {
                state.cfg.token_for(initial.host_str().unwrap_or_default())
            } else {
                None
            },
            url: current.clone(),
        };
        let request = match resume {
            Some(plan) => plan.first_request(&source),
            None => source.request(),
        };
        let response = request.send().await.map_err(|error| {
            FetchError::transient(format!("连接源站失败：{}", error.without_url()))
        })?;
        let status = response.status();
        if status == StatusCode::OK {
            return Ok((source, response));
        }
        if let Some(plan) = resume.filter(|_| !status.is_redirection()) {
            let response = plan.validate_first(&source, response)?;
            return Ok((source, response));
        }
        if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| FetchError::permanent("源站重定向缺少 Location"))?;
            current = current
                .join(location)
                .map_err(|error| FetchError::permanent(format!("源站重定向 URL 无效：{error}")))?;
            continue;
        }
        return Err(classify_status(status, &current, response.headers()));
    }
    Err(FetchError::permanent("源站重定向次数过多"))
}

fn build_client(url: &Url, address: SocketAddr, connections: usize) -> Result<Client, FetchError> {
    let mut builder = Client::builder()
        .user_agent(concat!("model-relay-server/", env!("CARGO_PKG_VERSION")))
        // HTTP/2 flow control throttled large upstream downloads on the HF CDN.
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(connections);
    if let Some(host) = url.host_str() {
        if host.parse::<IpAddr>().is_err() {
            // Pin the connection to the address we validated, so a second DNS
            // answer cannot turn a public host into a private one.
            builder = builder.resolve(host, address);
        }
    }
    builder
        .build()
        .map_err(|error| FetchError::permanent(format!("创建源站 HTTP 客户端失败：{error}")))
}

async fn resolve_and_check(cfg: &Config, url: &Url) -> Result<Vec<SocketAddr>, FetchError> {
    match url.scheme() {
        "https" => {}
        "http" if cfg.allow_private_sources || cfg.allow_http_sources => {}
        _ => return Err(FetchError::permanent("源站必须使用 https")),
    }
    let host = url
        .host_str()
        .ok_or_else(|| FetchError::permanent("源站 URL 缺少主机名"))?;
    if !cfg.allows_host(host) {
        return Err(FetchError::permanent(format!(
            "源站 {host} 不在 RELAY_ALLOWED_SOURCE_HOSTS 允许列表中"
        )));
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| FetchError::permanent("无法确定源站端口"))?;

    if let Ok(ip) = host.parse::<IpAddr>() {
        if !cfg.allow_private_sources && !is_public_ip(ip) {
            return Err(FetchError::permanent(format!(
                "源站地址 {ip} 不是公网地址，已拒绝"
            )));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let resolved = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| FetchError::transient(format!("解析源站域名失败：{error}")))?;
    let addresses: Vec<SocketAddr> = resolved.collect();
    if addresses.is_empty() {
        return Err(FetchError::transient("源站域名没有可用地址"));
    }
    if !cfg.allow_private_sources {
        for address in &addresses {
            if !is_public_ip(address.ip()) {
                return Err(FetchError::permanent(format!(
                    "源站 {host} 解析到非公网地址 {}，已拒绝",
                    address.ip()
                )));
            }
        }
    }
    Ok(addresses)
}

fn classify_status(status: StatusCode, url: &Url, headers: &HeaderMap) -> FetchError {
    let safe = display_url(url);
    match status.as_u16() {
        401 | 403 => FetchError::permanent(format!(
            "源站拒绝访问（签名链接可能已过期，或缺少访问令牌）：{safe}"
        )),
        404 | 410 => FetchError::permanent(format!("源站文件不存在或已失效：{safe}")),
        408 | 425 | 429 => FetchError::Transient {
            message: format!("源站限流或暂时不可用（HTTP {status}）：{safe}"),
            retry_after: parse_retry_after(headers),
        },
        500..=599 => FetchError::Transient {
            message: format!("源站服务器错误（HTTP {status}）：{safe}"),
            retry_after: parse_retry_after(headers),
        },
        206 => FetchError::permanent("源站返回了意外的 206 响应"),
        _ => FetchError::permanent(format!("源站返回 HTTP {status}：{safe}")),
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(|seconds| Duration::from_secs(seconds.min(120)))
}

/// Log-safe URL: keep scheme/host/path, drop query strings that may carry
/// signed credentials.
fn display_url(url: &Url) -> String {
    let mut safe = format!("{}://{}", url.scheme(), url.host_str().unwrap_or("?"));
    if let Some(port) = url.port() {
        safe.push_str(&format!(":{port}"));
    }
    safe.push_str(url.path());
    safe
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let segments = v6.segments();
            if v6 == Ipv6Addr::UNSPECIFIED || v6 == Ipv6Addr::LOCALHOST {
                return false;
            }
            if segments[0] & 0xfe00 == 0xfc00 {
                return false; // unique local fc00::/7
            }
            if segments[0] & 0xffc0 == 0xfe80 {
                return false; // link local fe80::/10
            }
            if segments[0] & 0xff00 == 0xff00 {
                return false; // multicast ff00::/8
            }
            if segments[0] == 0x2001 && segments[1] == 0x0db8 {
                return false; // documentation
            }
            if segments[0] == 0x2001 && segments[1] == 0 {
                return false; // Teredo 2001::/32
            }
            if segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0010 {
                return false; // ORCHID 2001:10::/28
            }
            if segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0020 {
                return false; // ORCHIDv2 2001:20::/28
            }
            if segments[0] == 0x2001 && segments[1] == 2 {
                return false; // benchmarking 2001:2::/48
            }
            if segments[0] == 0x0064 && segments[1] == 0xff9b {
                return false; // NAT64
            }
            if segments[0] == 0x2002 {
                return false; // 6to4
            }
            true
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let [a, b, c, _] = octets;
    if a == 0 || a == 10 || a == 127 {
        return false;
    }
    if a == 100 && (64..=127).contains(&b) {
        return false; // 100.64.0.0/10 CGNAT
    }
    if a == 169 && b == 254 {
        return false; // link local / cloud metadata
    }
    if a == 172 && (16..=31).contains(&b) {
        return false;
    }
    if a == 192 && b == 168 {
        return false;
    }
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return false;
    }
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    if a == 198 && b == 51 && c == 100 {
        return false;
    }
    if a == 192 && b == 88 && c == 99 {
        return false; // 6to4 relay anycast
    }
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    if a >= 224 {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_and_metadata_addresses_are_not_public() {
        for ip in [
            "127.0.0.1",
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "2001:db8::1",
            "2001::1",
            "192.88.99.1",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(!is_public_ip(ip), "{ip} should not be public");
        }
        for ip in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(is_public_ip(ip), "{ip} should be public");
        }
    }

    #[test]
    fn safe_url_drops_query() {
        let url = Url::parse("https://example.org/a.bin?token=secret").unwrap();
        assert_eq!(display_url(&url), "https://example.org/a.bin");
    }
}
