//! Segmented, resumable download engine.
//!
//! One task owns the target temporary file and receives every `(offset, bytes)`
//! pair, so workers never share a mutable file cursor. Completion is persisted
//! as a bitmap only after the temporary file is flushed; the target appears by
//! atomic rename after a full SHA-256 check.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use chrono::Utc;
use futures_util::StreamExt;
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use relay_protocol::{
    bit_get, bit_set, bitmap_words, plan_chunks, quoted_etag, validate_path_set, Chunk,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::api::{ApiClient, ApiError};

#[derive(Debug, Clone)]
pub struct RemoteFile {
    pub file_id: String,
    pub job_id: String,
    pub manifest_id: String,
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub dir: PathBuf,
    pub jobs: usize,
    /// Segment size in bytes (4 MB decimal by default).
    pub chunk_size: u64,
    pub single_stream: bool,
    pub force_lock: bool,
    pub progress: bool,
}

impl DownloadOptions {
    pub fn validate(&self) -> Result<()> {
        if self.jobs == 0 {
            bail!("并发数必须大于 0");
        }
        if self.chunk_size == 0 {
            bail!("分段大小必须大于 0");
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct FileOutcome {
    pub path: String,
    pub bytes: u64,
    pub verified: bool,
    pub skipped: bool,
}

#[derive(Debug, Default)]
pub struct DownloadSummary {
    pub files: Vec<FileOutcome>,
    pub failures: Vec<(String, String)>,
}

impl DownloadSummary {
    pub fn all_verified(&self) -> bool {
        self.failures.is_empty()
    }

    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|file| file.bytes).sum()
    }
}

#[derive(Debug)]
pub enum DownloadError {
    Message(String),
    Retryable(String),
    ChecksumMismatch,
    Api(ApiError),
}

impl DownloadError {
    fn retryable(&self) -> bool {
        match self {
            DownloadError::Retryable(_) => true,
            DownloadError::Api(error) => error.is_retryable(),
            _ => false,
        }
    }
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DownloadError::Message(message) | DownloadError::Retryable(message) => {
                f.write_str(message)
            }
            DownloadError::ChecksumMismatch => f.write_str("整文件 SHA-256 校验失败"),
            DownloadError::Api(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DownloadError {}

impl From<ApiError> for DownloadError {
    fn from(error: ApiError) -> Self {
        DownloadError::Api(error)
    }
}

impl From<std::io::Error> for DownloadError {
    fn from(error: std::io::Error) -> Self {
        DownloadError::Message(format!("本地文件操作失败：{error}"))
    }
}

pub async fn download_manifest(
    api: &ApiClient,
    files: &[RemoteFile],
    options: &DownloadOptions,
) -> Result<DownloadSummary> {
    options.validate()?;
    std::fs::create_dir_all(&options.dir)
        .with_context(|| format!("无法创建下载目录 {}", options.dir.display()))?;
    let targets = plan_targets(&options.dir, files)?;
    check_free_space(&options.dir, files, &targets)?;

    let multi = MultiProgress::new();
    if !options.progress {
        multi.set_draw_target(ProgressDrawTarget::hidden());
    }
    let mut summary = DownloadSummary::default();
    for (index, (file, target)) in files.iter().zip(&targets).enumerate() {
        if options.progress {
            println!("下载到本机 [{}/{}]：{}", index + 1, files.len(), file.path);
        }
        let bar = multi.add(ProgressBar::new(file.size));
        let style = ProgressStyle::with_template(
            "{wide_bar:.cyan/blue} {percent:>3}% {bytes}/{total_bytes} {bytes_per_sec} 剩余 {eta} {msg}",
        )
        .expect("download progress style");
        bar.set_style(style);
        if options.progress {
            bar.enable_steady_tick(Duration::from_millis(250));
            bar.set_message("准备中");
        }
        let outcome = download_one(api, file, target, options, &bar).await;
        match outcome {
            Ok(outcome) => {
                bar.finish_and_clear();
                summary.files.push(outcome);
            }
            Err(error) => {
                bar.abandon_with_message("失败");
                summary
                    .failures
                    .push((file.path.clone(), format!("{error}")));
            }
        }
    }
    multi.clear().ok();
    Ok(summary)
}

async fn download_one(
    api: &ApiClient,
    file: &RemoteFile,
    target: &Path,
    options: &DownloadOptions,
    bar: &ProgressBar,
) -> Result<FileOutcome, DownloadError> {
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if target.exists() {
        return handle_existing(file, target).await;
    }

    let artifacts = Artifacts::for_target(target);
    let _lock = LockGuard::acquire(&artifacts.lock, options.force_lock)
        .map_err(|error| DownloadError::Message(format!("{error:#}")))?;

    if file.size == 0 {
        return publish_empty(file, target, &artifacts, bar).await;
    }
    if options.single_stream {
        return single_stream(api, file, target, &artifacts, bar).await;
    }

    let mut attempt = 0;
    loop {
        attempt += 1;
        match segmented(api, file, target, &artifacts, options, bar).await {
            Ok(outcome) => return Ok(outcome),
            Err(DownloadError::ChecksumMismatch) if attempt < 2 => {
                cleanup_temp(&artifacts);
                bar.set_position(0);
                continue;
            }
            Err(error) => {
                if matches!(error, DownloadError::ChecksumMismatch) {
                    cleanup_temp(&artifacts);
                }
                return Err(error);
            }
        }
    }
}

async fn handle_existing(file: &RemoteFile, target: &Path) -> Result<FileOutcome, DownloadError> {
    reject_symlink(target)?;
    let metadata = std::fs::metadata(target)?;
    if !metadata.is_file() {
        return Err(DownloadError::Message(format!(
            "目标路径已存在但不是文件：{}",
            target.display()
        )));
    }
    if metadata.len() != file.size {
        return Err(DownloadError::Message(format!(
            "目标文件已存在但大小不同（{} 字节），不会覆盖：{}",
            metadata.len(),
            target.display()
        )));
    }
    let existing = hash_file(target)
        .await
        .map_err(|error| DownloadError::Message(format!("{error:#}")))?;
    if existing.eq_ignore_ascii_case(&file.sha256) {
        return Ok(FileOutcome {
            path: file.path.clone(),
            bytes: file.size,
            verified: true,
            skipped: true,
        });
    }
    Err(DownloadError::Message(format!(
        "目标文件已存在且 SHA-256 不同，不会覆盖：{}",
        target.display()
    )))
}

async fn publish_empty(
    file: &RemoteFile,
    target: &Path,
    artifacts: &Artifacts,
    bar: &ProgressBar,
) -> Result<FileOutcome, DownloadError> {
    let empty: [u8; 0] = [];
    let sha = hex::encode(Sha256::digest(empty));
    if !sha.eq_ignore_ascii_case(&file.sha256) {
        return Err(DownloadError::ChecksumMismatch);
    }
    let handle = tokio::fs::File::create(&artifacts.temp).await?;
    handle.sync_all().await?;
    drop(handle);
    publish_temp(&artifacts.temp, target, file).await?;
    let _ = std::fs::remove_file(&artifacts.state);
    bar.set_position(0);
    Ok(FileOutcome {
        path: file.path.clone(),
        bytes: 0,
        verified: true,
        skipped: false,
    })
}

async fn segmented(
    api: &ApiClient,
    file: &RemoteFile,
    target: &Path,
    artifacts: &Artifacts,
    options: &DownloadOptions,
    bar: &ProgressBar,
) -> Result<FileOutcome, DownloadError> {
    let chunks = plan_chunks(file.size, options.chunk_size);
    let words_len = bitmap_words(chunks.len());

    let temp_valid = std::fs::metadata(&artifacts.temp)
        .map(|metadata| metadata.len() == file.size)
        .unwrap_or(false);
    let mut resume = if temp_valid {
        load_state(&artifacts.state, file, options.chunk_size, words_len)
    } else {
        cleanup_temp(artifacts);
        None
    }
    .unwrap_or_else(|| ResumeState::new(file, options.chunk_size, words_len));
    resume.updated_at = Utc::now().timestamp();
    write_state_atomic(&artifacts.state, &resume)
        .map_err(|error| DownloadError::Message(format!("写入进度文件失败：{error}")))?;

    let temp = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&artifacts.temp)
        .await?;
    if temp.metadata().await?.len() != file.size {
        temp.set_len(file.size).await?;
    }

    let words = resume.done.clone();
    let completed: u64 = chunks
        .iter()
        .enumerate()
        .filter(|(index, _)| bit_get(&words, *index))
        .map(|(_, chunk)| chunk.len)
        .sum();
    bar.set_position(completed.min(file.size));
    // Previously saved bytes affect completeness, not this session's speed.
    bar.reset_eta();
    if completed >= file.size {
        temp.sync_all().await?;
        drop(temp);
        return verify_and_publish(file, target, artifacts, bar).await;
    }

    bar.set_message("下载中");
    let (sender, receiver) = mpsc::channel::<WriterMsg>(64);
    let aborted = Arc::new(AtomicBool::new(false));
    let concurrency = Arc::new(tokio::sync::Semaphore::new(options.jobs));
    let writer = tokio::spawn(writer_loop(
        temp,
        receiver,
        words.clone(),
        chunks.clone(),
        artifacts.state.clone(),
        resume.clone(),
        bar.clone(),
        aborted.clone(),
        file.size,
    ));

    let mut workers = JoinSet::new();
    for (index, chunk) in chunks.iter().enumerate() {
        if bit_get(&words, index) {
            continue;
        }
        let sender = sender.clone();
        let api = api.clone();
        let file_id = file.file_id.clone();
        let sha256 = file.sha256.clone();
        let aborted = aborted.clone();
        let concurrency = concurrency.clone();
        let chunk = *chunk;
        let file_size = file.size;
        workers.spawn(async move {
            let _permit = match concurrency.acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => {
                    return Err(DownloadError::Message(String::from(
                        "并发控制器已关闭，下载中止",
                    )))
                }
            };
            fetch_chunk(
                &api, &file_id, file_size, index, chunk, &sha256, sender, &aborted,
            )
            .await
        });
    }
    drop(sender);

    let mut first_error: Option<DownloadError> = None;
    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                if first_error.is_none() {
                    aborted.store(true, Ordering::Relaxed);
                    workers.abort_all();
                    first_error = Some(error);
                }
            }
            Err(join_error) => {
                if first_error.is_none() {
                    aborted.store(true, Ordering::Relaxed);
                    workers.abort_all();
                    first_error = Some(DownloadError::Message(format!(
                        "分段任务异常：{join_error}"
                    )));
                }
            }
        }
    }
    while workers.join_next().await.is_some() {}

    let writer_result = writer
        .await
        .map_err(|error| DownloadError::Message(format!("写入任务异常：{error}")))?;
    let words = match writer_result {
        Ok(words) => words,
        Err(message) => return Err(DownloadError::Message(message)),
    };
    if let Some(error) = first_error {
        return Err(error);
    }
    if !chunks
        .iter()
        .enumerate()
        .all(|(index, _)| bit_get(&words, index))
    {
        return Err(DownloadError::Message(String::from(
            "下载未完成：部分分段没有写入",
        )));
    }
    verify_and_publish(file, target, artifacts, bar).await
}

async fn verify_and_publish(
    file: &RemoteFile,
    target: &Path,
    artifacts: &Artifacts,
    bar: &ProgressBar,
) -> Result<FileOutcome, DownloadError> {
    bar.set_message("校验文件中");
    let actual = hash_file(&artifacts.temp)
        .await
        .map_err(|error| DownloadError::Message(format!("{error:#}")))?;
    if !actual.eq_ignore_ascii_case(&file.sha256) {
        return Err(DownloadError::ChecksumMismatch);
    }
    publish_temp(&artifacts.temp, target, file).await?;
    let _ = std::fs::remove_file(&artifacts.state);
    bar.set_position(file.size);
    Ok(FileOutcome {
        path: file.path.clone(),
        bytes: file.size,
        verified: true,
        skipped: false,
    })
}

async fn publish_temp(temp: &Path, target: &Path, file: &RemoteFile) -> Result<(), DownloadError> {
    reject_symlink(target)?;
    if target.exists() {
        let existing = hash_file(target)
            .await
            .map_err(|error| DownloadError::Message(format!("{error:#}")))?;
        if existing.eq_ignore_ascii_case(&file.sha256) {
            let _ = tokio::fs::remove_file(temp).await;
            return Ok(());
        }
        return Err(DownloadError::Message(format!(
            "目标文件在下载期间出现且内容不同，已保留临时文件：{}",
            target.display()
        )));
    }
    match tokio::fs::rename(temp, target).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing = hash_file(target)
                .await
                .map_err(|hash_error| DownloadError::Message(format!("{hash_error:#}")))?;
            if existing.eq_ignore_ascii_case(&file.sha256) {
                let _ = tokio::fs::remove_file(temp).await;
                Ok(())
            } else {
                Err(DownloadError::Message(format!(
                    "发布目标文件时发现冲突：{}",
                    target.display()
                )))
            }
        }
        Err(error) => Err(DownloadError::Message(format!("发布目标文件失败：{error}"))),
    }
}

async fn single_stream(
    api: &ApiClient,
    file: &RemoteFile,
    target: &Path,
    artifacts: &Artifacts,
    bar: &ProgressBar,
) -> Result<FileOutcome, DownloadError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        cleanup_temp(artifacts);
        bar.set_position(0);
        match single_stream_once(api, file, target, artifacts, bar).await {
            Ok(outcome) => return Ok(outcome),
            Err(error) if attempt < 3 && error.retryable() => {
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn single_stream_once(
    api: &ApiClient,
    file: &RemoteFile,
    target: &Path,
    artifacts: &Artifacts,
    bar: &ProgressBar,
) -> Result<FileOutcome, DownloadError> {
    let response = api.open_full(&file.file_id).await?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        return Err(DownloadError::Message(format!(
            "单流模式期望 HTTP 200，实际为 {status}"
        )));
    }
    let mut handle = tokio::fs::File::create(&artifacts.temp).await?;
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    bar.set_message("下载中");
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk
            .map_err(|error| DownloadError::Retryable(format!("读取单流数据失败：{error}")))?;
        handle.write_all(&bytes).await?;
        hasher.update(&bytes);
        written += bytes.len() as u64;
        bar.set_position(written.min(file.size));
    }
    bar.set_message("校验文件中");
    handle.sync_all().await?;
    drop(handle);
    if written != file.size {
        return Err(DownloadError::Retryable(format!(
            "单流下载提前结束：收到 {written} / {} 字节",
            file.size
        )));
    }
    let sha = hex::encode(hasher.finalize());
    if !sha.eq_ignore_ascii_case(&file.sha256) {
        return Err(DownloadError::ChecksumMismatch);
    }
    publish_temp(&artifacts.temp, target, file).await?;
    let _ = std::fs::remove_file(&artifacts.state);
    Ok(FileOutcome {
        path: file.path.clone(),
        bytes: file.size,
        verified: true,
        skipped: false,
    })
}

#[derive(Debug)]
enum WriterMsg {
    Data { offset: u64, bytes: Bytes },
    ChunkDone { index: usize },
}

async fn writer_loop(
    mut file: tokio::fs::File,
    mut receiver: mpsc::Receiver<WriterMsg>,
    mut words: Vec<u64>,
    chunks: Vec<Chunk>,
    state_path: PathBuf,
    mut state: ResumeState,
    bar: ProgressBar,
    aborted: Arc<AtomicBool>,
    total: u64,
) -> Result<Vec<u64>, String> {
    let mut completed: u64 = chunks
        .iter()
        .enumerate()
        .filter(|(index, _)| bit_get(&words, *index))
        .map(|(_, chunk)| chunk.len)
        .sum();
    bar.set_position(completed.min(total));
    let mut completed_chunks = 0usize;
    let mut last_checkpoint = Instant::now();

    while let Some(message) = receiver.recv().await {
        match message {
            WriterMsg::Data { offset, bytes } => {
                if let Err(error) = file.seek(std::io::SeekFrom::Start(offset)).await {
                    aborted.store(true, Ordering::Relaxed);
                    return Err(format!("定位临时文件失败：{error}"));
                }
                if let Err(error) = file.write_all(&bytes).await {
                    aborted.store(true, Ordering::Relaxed);
                    return Err(format!("写入临时文件失败：{error}"));
                }
            }
            WriterMsg::ChunkDone { index } => {
                if !bit_get(&words, index) {
                    bit_set(&mut words, index);
                    if let Some(chunk) = chunks.get(index) {
                        completed = completed.saturating_add(chunk.len);
                    }
                    bar.set_position(completed.min(total));
                }
                completed_chunks += 1;
            }
        }
        if completed_chunks >= 8 || last_checkpoint.elapsed() >= Duration::from_secs(2) {
            if let Err(error) = checkpoint(&mut file, &state_path, &mut state, &words).await {
                aborted.store(true, Ordering::Relaxed);
                return Err(error);
            }
            completed_chunks = 0;
            last_checkpoint = Instant::now();
        }
    }

    if let Err(error) = file.sync_all().await {
        aborted.store(true, Ordering::Relaxed);
        return Err(format!("同步临时文件失败：{error}"));
    }
    if let Err(error) = checkpoint(&mut file, &state_path, &mut state, &words).await {
        aborted.store(true, Ordering::Relaxed);
        return Err(error);
    }
    Ok(words)
}

async fn checkpoint(
    file: &mut tokio::fs::File,
    state_path: &Path,
    state: &mut ResumeState,
    words: &[u64],
) -> Result<(), String> {
    file.sync_data()
        .await
        .map_err(|error| format!("同步临时文件失败：{error}"))?;
    state.done = words.to_vec();
    state.updated_at = Utc::now().timestamp();
    write_state_atomic(state_path, state).map_err(|error| format!("写入进度文件失败：{error}"))
}

async fn fetch_chunk(
    api: &ApiClient,
    file_id: &str,
    file_size: u64,
    index: usize,
    chunk: Chunk,
    expected_sha256: &str,
    sender: mpsc::Sender<WriterMsg>,
    aborted: &AtomicBool,
) -> Result<(), DownloadError> {
    let mut attempt = 0;
    loop {
        if aborted.load(Ordering::Relaxed) {
            return Err(DownloadError::Message(String::from("下载已中止")));
        }
        attempt += 1;
        match fetch_chunk_once(
            api,
            file_id,
            file_size,
            index,
            chunk,
            expected_sha256,
            &sender,
            aborted,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) if attempt < 4 && error.retryable() => {
                tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_chunk_once(
    api: &ApiClient,
    file_id: &str,
    file_size: u64,
    index: usize,
    chunk: Chunk,
    expected_sha256: &str,
    sender: &mpsc::Sender<WriterMsg>,
    aborted: &AtomicBool,
) -> Result<(), DownloadError> {
    let response = api
        .open_range(file_id, chunk.offset, chunk.end_inclusive())
        .await?;
    let status = response.status();
    if status == reqwest::StatusCode::OK {
        return Err(DownloadError::Message(String::from(
            "服务器忽略了 Range 请求并返回 200；已停止分段写入。请检查中间代理，或使用 --single-stream 明确改为单流下载",
        )));
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(DownloadError::Message(format!(
            "分段请求期望 HTTP 206，实际为 {status}"
        )));
    }
    let expected_range = format!(
        "bytes {}-{}/{}",
        chunk.offset,
        chunk.end_inclusive(),
        file_size
    );
    let actual_range = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok());
    if actual_range != Some(expected_range.as_str()) {
        return Err(DownloadError::Message(format!(
            "分段响应区间不符：期望 {expected_range}，实际 {actual_range:?}"
        )));
    }
    if let Some(length) = response.content_length() {
        if length != chunk.len {
            return Err(DownloadError::Message(format!(
                "分段响应长度不符：期望 {}，实际 {length}",
                chunk.len
            )));
        }
    }
    if let Some(etag) = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
    {
        if etag != quoted_etag(expected_sha256) {
            return Err(DownloadError::Message(String::from(
                "远端文件内容已变化（ETag 与清单摘要不一致），请重新创建任务",
            )));
        }
    }

    let mut offset = chunk.offset;
    let mut received = 0u64;
    let mut stream = response.bytes_stream();
    while let Some(item) = stream.next().await {
        if aborted.load(Ordering::Relaxed) {
            return Err(DownloadError::Message(String::from("下载已中止")));
        }
        let bytes =
            item.map_err(|error| DownloadError::Retryable(format!("读取分段数据失败：{error}")))?;
        if bytes.is_empty() {
            continue;
        }
        received += bytes.len() as u64;
        if received > chunk.len {
            return Err(DownloadError::Message(String::from(
                "服务器返回的数据超过请求区间",
            )));
        }
        sender
            .send(WriterMsg::Data {
                offset,
                bytes: bytes.clone(),
            })
            .await
            .map_err(|_| DownloadError::Message(String::from("写入器已停止")))?;
        offset += bytes.len() as u64;
    }
    if received != chunk.len {
        return Err(DownloadError::Retryable(format!(
            "分段提前结束：收到 {received} / {} 字节",
            chunk.len
        )));
    }
    sender
        .send(WriterMsg::ChunkDone { index })
        .await
        .map_err(|_| DownloadError::Message(String::from("写入器已停止")))?;
    Ok(())
}

struct Artifacts {
    temp: PathBuf,
    state: PathBuf,
    lock: PathBuf,
}

impl Artifacts {
    fn for_target(target: &Path) -> Self {
        Self {
            temp: append_suffix(target, ".relay-part"),
            state: append_suffix(target, ".relay-part.state"),
            lock: append_suffix(target, ".relay-part.lock"),
        }
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn plan_targets(dir: &Path, files: &[RemoteFile]) -> Result<Vec<PathBuf>> {
    validate_path_set(files.iter().map(|file| file.path.as_str()))
        .map_err(|(_, path, reason)| anyhow!("清单路径冲突（{path}）：{reason}"))?;
    let canonical_dir = std::fs::canonicalize(dir)
        .with_context(|| format!("无法解析下载目录 {}", dir.display()))?;

    let mut targets = Vec::with_capacity(files.len());
    let mut target_set: HashSet<PathBuf> = HashSet::new();
    for file in files {
        let target = dir.join(&file.path);
        if !target.starts_with(dir) {
            bail!("路径逃逸下载目录：{}", file.path);
        }
        targets.push(target.clone());
        target_set.insert(target);
    }

    for target in &targets {
        let artifacts = Artifacts::for_target(target);
        for artifact in [artifacts.temp, artifacts.state, artifacts.lock] {
            if target_set.contains(&artifact) {
                bail!(
                    "清单中存在与临时文件同名的条目，无法安全下载：{}",
                    artifact.display()
                );
            }
        }
    }

    for target in &targets {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("无法创建目录 {}", parent.display()))?;
            let canonical_parent = std::fs::canonicalize(parent)
                .with_context(|| format!("无法解析目录 {}", parent.display()))?;
            if !canonical_parent.starts_with(&canonical_dir) {
                bail!(
                    "目标路径经符号链接或目录联接逃逸出下载目录：{}",
                    target.display()
                );
            }
        }
    }

    check_existing_names(&targets)?;
    Ok(targets)
}

fn check_existing_names(targets: &[PathBuf]) -> Result<()> {
    let mut by_parent: HashMap<&Path, Vec<&PathBuf>> = HashMap::new();
    for target in targets {
        if let Some(parent) = target.parent() {
            by_parent.entry(parent).or_default().push(target);
        }
    }
    for (parent, group) in by_parent {
        let mut existing: HashMap<String, String> = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                let name = entry
                    .file_name()
                    .into_string()
                    .unwrap_or_else(|_| String::from("?"));
                existing.insert(name.to_lowercase(), name);
            }
        }
        for target in group {
            let Some(name) = target.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            if let Some(found) = existing.get(&name.to_lowercase()) {
                if found != name {
                    bail!(
                        "目标目录中已存在仅大小写不同的条目 {found}，与 {name} 冲突；请先处理该文件"
                    );
                }
                if parent.join(found).is_dir() {
                    bail!("目标路径 {found} 已存在且是目录，无法写入同名文件");
                }
            }
        }
    }
    Ok(())
}

fn check_free_space(dir: &Path, files: &[RemoteFile], targets: &[PathBuf]) -> Result<()> {
    let mut needed = 0u64;
    for (file, target) in files.iter().zip(targets) {
        if !target.exists() {
            needed = needed.saturating_add(file.size);
        }
    }
    if needed == 0 {
        return Ok(());
    }
    let free = free_bytes(dir).context("无法读取磁盘剩余空间")?;
    let required = needed.saturating_add(16 * 1024 * 1024);
    if free < required {
        bail!(
            "磁盘剩余空间不足：预计需要 {}，当前可用 {}",
            relay_protocol::format_size(required),
            relay_protocol::format_size(free)
        );
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ResumeState {
    version: u32,
    manifest_id: String,
    file_id: String,
    path: String,
    size: u64,
    sha256: String,
    chunk_size: u64,
    done: Vec<u64>,
    updated_at: i64,
}

impl ResumeState {
    fn new(file: &RemoteFile, chunk_size: u64, words_len: usize) -> Self {
        Self {
            version: 1,
            manifest_id: file.manifest_id.clone(),
            file_id: file.file_id.clone(),
            path: file.path.clone(),
            size: file.size,
            sha256: file.sha256.clone(),
            chunk_size,
            done: vec![0u64; words_len],
            updated_at: Utc::now().timestamp(),
        }
    }
}

fn load_state(
    path: &Path,
    file: &RemoteFile,
    chunk_size: u64,
    words_len: usize,
) -> Option<ResumeState> {
    let text = std::fs::read_to_string(path).ok()?;
    let state: ResumeState = serde_json::from_str(&text).ok()?;
    let valid = state.version == 1
        && state.manifest_id == file.manifest_id
        && state.file_id == file.file_id
        && state.path == file.path
        && state.size == file.size
        && state.sha256 == file.sha256
        && state.chunk_size == chunk_size
        && state.done.len() == words_len;
    if valid {
        Some(state)
    } else {
        let _ = std::fs::remove_file(path);
        None
    }
}

fn write_state_atomic(path: &Path, state: &ResumeState) -> io::Result<()> {
    let json =
        serde_json::to_vec(state).map_err(|error| io::Error::new(io::ErrorKind::Other, error))?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, json)?;
    std::fs::rename(&temporary, path)
}

fn cleanup_temp(artifacts: &Artifacts) {
    let _ = std::fs::remove_file(&artifacts.temp);
    let _ = std::fs::remove_file(&artifacts.state);
}

fn reject_symlink(target: &Path) -> Result<(), DownloadError> {
    match std::fs::symlink_metadata(target) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(DownloadError::Message(format!(
            "目标路径是符号链接，拒绝写入：{}",
            target.display()
        ))),
        _ => Ok(()),
    }
}

struct LockGuard {
    path: PathBuf,
}

impl LockGuard {
    fn acquire(path: &Path, force: bool) -> Result<Self> {
        if path.exists() {
            let stale = std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .map(|age| age > Duration::from_secs(3600))
                .unwrap_or(false);
            if force || stale {
                let _ = std::fs::remove_file(path);
            } else {
                bail!(
                    "另一个下载进程正在写入同一目标（锁文件 {}）。确认没有其他进程后可加 --force-lock",
                    path.display()
                );
            }
        }
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                bail!(
                    "另一个下载进程正在写入同一目标（锁文件 {}）",
                    path.display()
                )
            }
            Err(error) => {
                return Err(error).with_context(|| format!("无法创建锁文件 {}", path.display()))
            }
        };
        use std::io::Write;
        let _ = writeln!(
            file,
            "pid={} started={}",
            std::process::id(),
            Utc::now().to_rfc3339()
        );
        Ok(Self {
            path: path.to_path_buf(),
        })
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn hash_file(path: &Path) -> Result<String> {
    let display = format!("{}", path.display());
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> io::Result<String> {
        use std::io::Read;
        let mut file = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1024 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .map_err(|error| anyhow!("哈希任务失败：{error}"))?
    .with_context(|| format!("读取文件失败：{display}"))
}

#[cfg(windows)]
fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut available_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: pointers are valid for the call and the path is null-terminated.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available_to_caller,
            &mut total,
            &mut total_free,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(available_to_caller)
    }
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: valid C string and aligned struct.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

#[cfg(not(any(windows, unix)))]
fn free_bytes(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free space probe is not implemented on this platform",
    ))
}

/// Parse a `Content-Range` value (exposed for tests).
pub fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

/// Exposed for integration tests to assert segment planning.
pub fn planned_ranges(size: u64, chunk_size: u64) -> Vec<(u64, u64)> {
    plan_chunks(size, chunk_size)
        .into_iter()
        .map(|chunk| (chunk.offset, chunk.end_inclusive()))
        .collect()
}
