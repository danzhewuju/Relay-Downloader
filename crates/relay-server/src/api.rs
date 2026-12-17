//! HTTP API: session auth, job submission/status/manifest, and byte-range file
//! reads. All resource lookups are scoped by the authenticated account; ids are
//! never treated as credentials.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Path, Query, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use relay_protocol::{
    error_codes, file_id as format_file_id, format_content_range, job_id as format_job_id,
    parse_file_id, parse_job_id, quoted_etag, ErrorPayload, FileListItem, FileListResponse,
    FileMetaResponse, JobCreatedResponse, JobFileProgress, JobFileState, JobListItem,
    JobListResponse, JobState, JobStatusResponse, LoginRequest, LoginResponse, Manifest,
    ManifestFile, ManifestResponse, RangeOutcome, RangeParseError,
};
use serde::Deserialize;
use tokio::io::SeekFrom;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf};

use crate::auth::{self, AuthUser};
use crate::db::{ControlOutcome, DbResult, DeleteJobOutcome, DeleteOutcome, JobAction};
use crate::error::ApiError;
use crate::AppState;

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/v1/auth/login", post(login))
        .route("/v1/auth/logout", post(logout))
        .route("/v1/files", get(list_files))
        .route("/v1/files/:file_id", get(get_file).delete(delete_file))
        .route("/v1/files/:file_id/meta", get(file_meta))
        .route("/v1/jobs", get(list_jobs).post(create_job))
        .route("/v1/jobs/:job_id", get(job_status).delete(delete_job))
        .route("/v1/jobs/:job_id/:action", post(control_job))
        .route("/v1/jobs/:job_id/manifest", get(job_manifest))
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .fallback(fallback)
        .with_state(state)
}

async fn fallback() -> ApiError {
    ApiError::not_found("接口不存在")
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

// ---------------------------------------------------------------------------
// Auth extractor + helpers
// ---------------------------------------------------------------------------

#[async_trait::async_trait]
impl FromRequestParts<Arc<AppState>> for AuthUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let token = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .ok_or_else(ApiError::unauthenticated)?;
        let digest = auth::token_digest(token);
        let db = state.db.clone();
        let session = db_call(move || db.find_session(&digest)).await?;
        let Some(session) = session else {
            return Err(ApiError::unauthenticated());
        };
        let now = Utc::now().timestamp();
        if session.revoked_at.is_some() || session.expires_at <= now {
            return Err(ApiError::session_expired());
        }
        Ok(AuthUser {
            user_id: session.user_id,
            username: session.username,
            session_id: session.id,
            expires_at: session.expires_at,
        })
    }
}

async fn db_call<T, F>(f: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> DbResult<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(ApiError::from(error)),
        Err(error) => Err(ApiError::internal(error)),
    }
}

fn to_datetime(timestamp: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(timestamp, 0).unwrap_or_else(Utc::now)
}

fn now() -> i64 {
    Utc::now().timestamp()
}

// ---------------------------------------------------------------------------
// Login / logout
// ---------------------------------------------------------------------------

async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    payload: Result<Json<LoginRequest>, JsonRejection>,
) -> Result<Json<LoginResponse>, ApiError> {
    let Json(payload) = payload.map_err(|rejection| {
        ApiError::bad_request(error_codes::INVALID_CREDENTIALS, rejection.body_text())
    })?;
    let LoginRequest { username, password } = payload;
    let username = username.trim().to_owned();
    if username.is_empty() || username.len() > 64 || password.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            error_codes::INVALID_CREDENTIALS,
            "用户名或密码不正确",
        ));
    }
    if password.len() > 512 {
        return Err(ApiError::bad_request(
            error_codes::INVALID_CREDENTIALS,
            "密码过长",
        ));
    }

    let throttle_key = format!("{}|{}", address.ip(), username.to_lowercase());
    if let Some(wait) = state.login_limiter.retry_after(&throttle_key) {
        return Err(ApiError::too_many(wait));
    }

    let db = state.db.clone();
    let lookup = username.clone();
    let user = db_call(move || db.get_user(&lookup)).await?;
    let (stored_hash, user_id) = match &user {
        Some(user) => (user.password_hash.clone(), Some(user.id)),
        None => (String::from(auth::dummy_hash()), None),
    };
    let verified =
        tokio::task::spawn_blocking(move || auth::verify_password(&stored_hash, &password))
            .await
            .map_err(ApiError::internal)?;
    let Some(user_id) = user_id.filter(|_| verified) else {
        state.login_limiter.record_failure(&throttle_key);
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            error_codes::INVALID_CREDENTIALS,
            "用户名或密码不正确",
        ));
    };
    state.login_limiter.clear(&throttle_key);

    let (token, digest) = auth::generate_token();
    let now = now();
    let expires_at = now + state.cfg.session_ttl_seconds;
    let db = state.db.clone();
    db_call(move || db.create_session(user_id, &digest, now, expires_at)).await?;
    let display_name = user
        .map(|user| user.username)
        .unwrap_or_else(|| username.clone());
    tracing::info!(username = %display_name, "login succeeded");
    Ok(Json(LoginResponse {
        token,
        username: display_name,
        expires_at: to_datetime(expires_at),
    }))
}

async fn logout(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
) -> Result<StatusCode, ApiError> {
    let db = state.db.clone();
    let session_id = user.session_id;
    let now = now();
    db_call(move || db.revoke_session(session_id, now)).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

async fn create_job(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<JobCreatedResponse>), ApiError> {
    let idempotency_key = match headers.get("idempotency-key") {
        Some(value) => {
            let raw = value.to_str().map_err(|_| {
                ApiError::bad_request("invalid_idempotency_key", "Idempotency-Key 不是合法字符串")
            })?;
            let key = raw.trim();
            if key.len() < 8
                || key.len() > 128
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                return Err(ApiError::bad_request(
                    "invalid_idempotency_key",
                    "Idempotency-Key 必须是 8-128 个字母、数字、-、_ 或 . 字符",
                ));
            }
            Some(key.to_owned())
        }
        None => None,
    };

    let manifest = Manifest::from_json_slice(&body)
        .map_err(|error| ApiError::bad_request(error_codes::INVALID_MANIFEST, format!("{error}")))?
        .validated(state.cfg.max_files_per_job)
        .map_err(|error| {
            ApiError::bad_request(error_codes::INVALID_MANIFEST, format!("{error}"))
        })?;

    // Fail fast on a source the fetcher would reject anyway; the fetcher still
    // repeats the full DNS/address check before every request.
    for file in &manifest.files {
        let url = url::Url::parse(&file.url).map_err(|error| {
            ApiError::bad_request(error_codes::INVALID_MANIFEST, format!("{error}"))
        })?;
        if url.scheme() == "http"
            && !state.cfg.allow_private_sources
            && !state.cfg.allow_http_sources
        {
            return Err(ApiError::bad_request(
                error_codes::SOURCE_NOT_ALLOWED,
                "源站必须使用 https",
            ));
        }
        if let Some(host) = url.host_str() {
            if !state.cfg.allows_host(host) {
                return Err(ApiError::bad_request(
                    error_codes::SOURCE_NOT_ALLOWED,
                    format!("源站 {host} 不在服务器允许列表中"),
                ));
            }
        }
    }

    let db = state.db.clone();
    let usage = db_call(move || db.cache_usage()).await?;
    if usage >= state.cfg.max_cache_bytes {
        return Err(ApiError::quota("服务器缓存已满，请先清理后再提交任务"));
    }

    let fingerprint = manifest.fingerprint();
    let files: Vec<crate::db::NewJobFile> = manifest
        .files
        .into_iter()
        .map(|file| crate::db::NewJobFile {
            path: file.path,
            url: file.url,
            sha256: file.sha256,
        })
        .collect();

    let db = state.db.clone();
    let user_id = user.user_id;
    let key = idempotency_key.clone();
    // Enqueue in the same detached task as the insert. Disconnecting while the
    // insert commits must not leave a queued job waiting for a server restart.
    let queue_state = state.clone();
    let outcome = tokio::spawn(async move {
        let outcome =
            db_call(move || db.create_job(user_id, &files, &fingerprint, key.as_deref(), now()))
                .await?;
        if let crate::db::CreateJobOutcome::Created(job) = outcome {
            queue_state.enqueue(job);
        }
        Ok::<_, ApiError>(outcome)
    })
    .await
    .map_err(ApiError::internal)??;

    match outcome {
        crate::db::CreateJobOutcome::Created(job) => Ok((
            StatusCode::ACCEPTED,
            Json(JobCreatedResponse {
                job_id: format_job_id(job),
                status: JobState::Queued,
            }),
        )),
        crate::db::CreateJobOutcome::Existing(job) => {
            let db = state.db.clone();
            let existing = db_call(move || db.get_job(user_id, job)).await?;
            let status = existing
                .and_then(|row| JobState::from_db(&row.status))
                .unwrap_or(JobState::Queued);
            Ok((
                StatusCode::ACCEPTED,
                Json(JobCreatedResponse {
                    job_id: format_job_id(job),
                    status,
                }),
            ))
        }
    }
}

#[derive(Debug, Deserialize)]
struct JobsQuery {
    cursor: Option<String>,
    limit: Option<u32>,
}

async fn list_jobs(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Query(query): Query<JobsQuery>,
) -> Result<Json<JobListResponse>, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let before = query
        .cursor
        .as_deref()
        .map(|cursor| {
            parse_job_id(cursor).ok_or_else(|| {
                ApiError::bad_request("invalid_cursor", "分页游标无效，请从第一页重新开始")
            })
        })
        .transpose()?;
    let db = state.db.clone();
    let mut rows = db_call(move || db.list_jobs(user.user_id, before, limit + 1)).await?;
    let next_cursor = if rows.len() > limit as usize {
        rows.truncate(limit as usize);
        rows.last().map(|row| format_job_id(row.id))
    } else {
        None
    };
    let jobs = rows
        .into_iter()
        .map(|row| JobListItem {
            job_id: format_job_id(row.id),
            status: JobState::from_db(&row.status).unwrap_or(JobState::Queued),
            first_path: row.first_path,
            file_count: row.file_count,
            bytes_done: row.bytes_done,
            bytes_total: row.bytes_total,
            created_at: to_datetime(row.created_at),
        })
        .collect();
    Ok(Json(JobListResponse { jobs, next_cursor }))
}

async fn control_job(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path((raw_job_id, action)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let job_id = parse_job_id(&raw_job_id).ok_or_else(|| ApiError::not_found("任务不存在"))?;
    let action = match action.as_str() {
        "pause" => JobAction::Pause,
        "resume" => JobAction::Resume,
        "cancel" => JobAction::Cancel,
        _ => return Err(ApiError::not_found("接口不存在")),
    };
    // Once signaled, finish the transition even if the caller closes the CLI.
    tokio::spawn(async move {
        let user_id = user.user_id;
        let slot = state.fetch_controls.slot(job_id);
        let writer = slot.lock().await;
        if let Some(signal) = writer.as_ref().filter(|_| action != JobAction::Resume) {
            let db = state.db.clone();
            let job = db_call(move || db.get_job(user_id, job_id))
                .await?
                .ok_or_else(|| ApiError::not_found("任务不存在"))?;
            if JobState::from_db(&job.status).is_some_and(JobState::is_active) {
                let _ = signal.send(Some(action));
                signal.closed().await;
            }
        }
        let db = state.db.clone();
        let outcome = db_call(move || db.control_job(user_id, job_id, action, now())).await?;
        match outcome {
            ControlOutcome::NotFound => return Err(ApiError::not_found("任务不存在")),
            ControlOutcome::Conflict => {
                return Err(ApiError::conflict(
                    error_codes::JOB_STATE_CONFLICT,
                    match action {
                        JobAction::Pause => "只能暂停排队或正在取件、校验的任务",
                        JobAction::Resume => "只能继续已暂停的任务",
                        JobAction::Cancel => "只能取消尚未完成或已暂停的任务",
                    },
                ))
            }
            ControlOutcome::Changed if action == JobAction::Resume => state.enqueue(job_id),
            _ => (),
        }
        if action == JobAction::Cancel {
            state.storage.discard_partial(job_id)?;
        }
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(ApiError::internal)?
}

async fn delete_job(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path(raw_job_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let job_id = parse_job_id(&raw_job_id).ok_or_else(|| ApiError::not_found("任务不存在"))?;
    let db = state.db.clone();
    let user_id = user.user_id;
    let storage = state.storage.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let outcome = db.delete_job(user_id, job_id, now())?;
        if matches!(
            outcome,
            DeleteJobOutcome::Deleted | DeleteJobOutcome::AlreadyDeleted
        ) {
            storage.discard_partial(job_id)?;
        }
        Ok::<_, ApiError>(outcome)
    })
    .await
    .map_err(ApiError::internal)??;
    match outcome {
        DeleteJobOutcome::NotFound => Err(ApiError::not_found("任务不存在")),
        DeleteJobOutcome::NotRemovable => Err(ApiError::conflict(
            error_codes::JOB_NOT_REMOVABLE,
            "只能删除已暂停、已取消或失败的任务。运行中的任务请先暂停或取消。",
        )),
        DeleteJobOutcome::AlreadyDeleted => Ok(StatusCode::NO_CONTENT),
        DeleteJobOutcome::Deleted => {
            // A previously published job can fail a startup integrity check.
            if let Some(store) = state.packages.clone() {
                tokio::task::spawn_blocking(move || {
                    if let Err(error) = store.remove_job(user_id, &user.username, job_id) {
                        tracing::warn!(job = job_id, "package cleanup failed: {error:#}");
                    }
                });
            }
            tokio::spawn(async move {
                crate::gc::collect_garbage(&state).await;
            });
            Ok(StatusCode::NO_CONTENT)
        }
    }
}

async fn job_status(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path(raw_job_id): Path<String>,
) -> Result<Json<JobStatusResponse>, ApiError> {
    let Some(job_id) = parse_job_id(&raw_job_id) else {
        return Err(ApiError::not_found("任务不存在"));
    };
    let db = state.db.clone();
    let user_id = user.user_id;
    let job = db_call(move || db.get_job(user_id, job_id)).await?;
    let Some(job) = job else {
        return Err(ApiError::not_found("任务不存在"));
    };
    let db = state.db.clone();
    let mut files = db_call(move || db.get_job_files(job_id)).await?;
    files.retain(|file| file.deleted_at.is_none());

    let bytes_done: u64 = files.iter().map(|file| file.bytes_done.max(0) as u64).sum();
    // The published total includes files that may have been deleted since.
    let total = files
        .iter()
        .map(|file| file.size.map(|size| size.max(0) as u64))
        .sum::<Option<u64>>()
        .or_else(|| job.total_bytes.map(|size| size.max(0) as u64));
    let status = JobState::from_db(&job.status).unwrap_or(JobState::Queued);
    let file_progress = files
        .into_iter()
        .map(|file| JobFileProgress {
            path: file.path,
            size: file.size.map(|value| value.max(0) as u64),
            bytes_done: file.bytes_done.max(0) as u64,
            status: JobFileState::from_db(&file.status).unwrap_or(JobFileState::Pending),
            error: file.error,
        })
        .collect();

    Ok(Json(JobStatusResponse {
        job_id: format_job_id(job.id),
        status,
        bytes_done,
        bytes_total: total,
        files: file_progress,
        error: job.error,
        manifest_id: job.manifest_id,
        created_at: to_datetime(job.created_at),
        updated_at: to_datetime(job.updated_at),
    }))
}

async fn job_manifest(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path(raw_job_id): Path<String>,
) -> Result<Json<ManifestResponse>, ApiError> {
    let Some(job_id) = parse_job_id(&raw_job_id) else {
        return Err(ApiError::not_found("任务不存在"));
    };
    let db = state.db.clone();
    let user_id = user.user_id;
    let job = db_call(move || db.get_job(user_id, job_id)).await?;
    let Some(job) = job else {
        return Err(ApiError::not_found("任务不存在"));
    };
    match job.status.as_str() {
        "ready" => {}
        "partial" => {
            return Err(ApiError::conflict(
                error_codes::JOB_PARTIAL,
                "任务不完整：部分文件已被删除。剩余文件仍可按文件 ID 下载。",
            ));
        }
        "removed" => {
            return Err(ApiError::gone(
                error_codes::JOB_REMOVED,
                "任务的全部文件已被删除",
            ));
        }
        "failed" => {
            let message = job.error.unwrap_or_else(|| String::from("服务端取件失败"));
            return Err(ApiError::conflict(error_codes::JOB_FAILED, message));
        }
        "paused" => {
            return Err(ApiError::conflict(
                error_codes::JOB_NOT_READY,
                "任务已暂停，请先继续取件",
            ))
        }
        "canceled" => {
            return Err(ApiError::conflict(
                error_codes::JOB_NOT_READY,
                "任务已取消，请重新提交",
            ))
        }
        _ => {
            return Err(ApiError::conflict(
                error_codes::JOB_NOT_READY,
                "服务端取件尚未完成，请稍后重试",
            ));
        }
    }
    let Some(manifest_id) = job.manifest_id else {
        return Err(ApiError::internal("ready job without manifest id"));
    };
    let db = state.db.clone();
    let files = db_call(move || db.manifest_files_for_job(job_id)).await?;
    let files = files
        .into_iter()
        .map(|(file, path, size, sha256)| ManifestFile {
            file_id: format_file_id(file),
            path,
            size: size.max(0) as u64,
            sha256,
        })
        .collect();
    Ok(Json(ManifestResponse {
        manifest_id,
        job_id: format_job_id(job.id),
        files,
    }))
}

// ---------------------------------------------------------------------------
// Published file listing / deletion
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct FilesQuery {
    cursor: Option<String>,
    limit: Option<u32>,
    q: Option<String>,
}

async fn list_files(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Query(query): Query<FilesQuery>,
) -> Result<Json<FileListResponse>, ApiError> {
    let limit = query.limit.unwrap_or(100).clamp(1, 200);
    let cursor = match query.cursor.as_deref() {
        None => None,
        Some(raw) => Some(decode_cursor(raw).ok_or_else(|| {
            ApiError::bad_request("invalid_cursor", "分页游标无效，请从第一页重新开始")
        })?),
    };
    let filter = match query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) if value.len() <= 256 => Some(value.to_owned()),
        Some(_) => return Err(ApiError::bad_request("invalid_query", "筛选关键词过长")),
        None => None,
    };

    let db = state.db.clone();
    let user_id = user.user_id;
    let page_limit = limit + 1;
    let rows =
        db_call(move || db.list_published_files(user_id, cursor, page_limit, filter.as_deref()))
            .await?;
    let has_more = rows.len() > limit as usize;
    let mut rows = rows;
    if has_more {
        rows.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        rows.last()
            .map(|row| encode_cursor(row.cached_at, row.file_id))
    } else {
        None
    };
    let files = rows
        .into_iter()
        .map(|row| FileListItem {
            file_id: format_file_id(row.file_id),
            job_id: format_job_id(row.job_id),
            path: row.path,
            size: row.size.max(0) as u64,
            cached_at: to_datetime(row.cached_at),
        })
        .collect();
    Ok(Json(FileListResponse { files, next_cursor }))
}

async fn delete_file(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path(raw_file_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let Some(file_id) = parse_file_id(&raw_file_id) else {
        return Err(ApiError::not_found("文件不存在"));
    };
    let db = state.db.clone();
    let user_id = user.user_id;
    let access = db_call(move || db.get_file_access(user_id, file_id))
        .await
        .ok()
        .flatten();
    let db = state.db.clone();
    let outcome = db_call(move || db.delete_file(user_id, file_id, now())).await?;
    match outcome {
        DeleteOutcome::Deleted { remaining, .. } => {
            if let Some(access) = access {
                if access.file.deleted_at.is_none() {
                    let cleanup_state = state.clone();
                    let username = access.username.clone();
                    let path = access.file.path.clone();
                    let job_id = access.file.job_id;
                    tokio::spawn(async move {
                        crate::packages::remove_file_link(
                            &cleanup_state,
                            user_id,
                            &username,
                            job_id,
                            &path,
                            remaining == 0,
                        )
                        .await;
                    });
                }
            }
            let state = state.clone();
            tokio::spawn(async move {
                crate::gc::collect_garbage(&state).await;
            });
            Ok(StatusCode::NO_CONTENT)
        }
        DeleteOutcome::AlreadyDeleted { .. } => Ok(StatusCode::NO_CONTENT),
        DeleteOutcome::NotFound => Err(ApiError::not_found("文件不存在")),
    }
}

// ---------------------------------------------------------------------------
// File metadata / bytes
// ---------------------------------------------------------------------------

struct LoadedFile {
    blob_id: i64,
    size: u64,
    sha256: String,
    rel_path: String,
}

async fn load_downloadable(
    state: &Arc<AppState>,
    user_id: i64,
    file_id: i64,
) -> Result<LoadedFile, ApiError> {
    let db = state.db.clone();
    let access = db_call(move || db.get_file_access(user_id, file_id)).await?;
    let Some(access) = access else {
        return Err(ApiError::not_found("文件不存在"));
    };
    let published = access.file.deleted_at.is_none()
        && access.file.status == "done"
        && matches!(access.job_status.as_str(), "ready" | "partial");
    if !published {
        return Err(ApiError::not_found("文件不存在或已被移除"));
    }
    let (Some(blob_id), Some(sha256), Some(size), Some(rel_path)) = (
        access.file.blob_id,
        access.blob_sha256,
        access.blob_size,
        access.blob_rel_path,
    ) else {
        return Err(ApiError::not_found("缓存对象缺失，无法下载"));
    };
    if size < 0 {
        return Err(ApiError::internal("negative blob size"));
    }
    let on_disk = state.storage.blob_path(&rel_path);
    match tokio::fs::metadata(&on_disk).await {
        Ok(metadata) if metadata.is_file() && metadata.len() == size as u64 => {}
        _ => {
            tracing::error!(file = file_id, path = %on_disk.display(), "cached object missing");
            return Err(ApiError::not_found("缓存对象缺失，无法下载"));
        }
    }
    Ok(LoadedFile {
        blob_id,
        size: size as u64,
        sha256,
        rel_path,
    })
}

async fn file_meta(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path(raw_file_id): Path<String>,
) -> Result<Json<FileMetaResponse>, ApiError> {
    let Some(file_id) = parse_file_id(&raw_file_id) else {
        return Err(ApiError::not_found("文件不存在"));
    };
    let db = state.db.clone();
    let user_id = user.user_id;
    let access = db_call(move || db.get_file_access(user_id, file_id)).await?;
    let Some(access) = access else {
        return Err(ApiError::not_found("文件不存在"));
    };
    if access.file.deleted_at.is_some()
        || access.file.status != "done"
        || !matches!(access.job_status.as_str(), "ready" | "partial")
    {
        return Err(ApiError::not_found("文件不存在或已被移除"));
    }
    let Some(manifest_id) = access.manifest_id else {
        return Err(ApiError::internal("published file without manifest id"));
    };
    let (Some(sha256), Some(size)) = (access.blob_sha256, access.blob_size) else {
        return Err(ApiError::not_found("缓存对象缺失，无法下载"));
    };
    Ok(Json(FileMetaResponse {
        file_id: format_file_id(access.file.id),
        job_id: format_job_id(access.file.job_id),
        manifest_id,
        path: access.file.path,
        size: size.max(0) as u64,
        sha256,
    }))
}

async fn get_file(
    State(state): State<Arc<AppState>>,
    user: AuthUser,
    Path(raw_file_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let Some(file_id) = parse_file_id(&raw_file_id) else {
        return Err(ApiError::not_found("文件不存在"));
    };
    let loaded = load_downloadable(&state, user.user_id, file_id).await?;
    let blob_path = state.storage.blob_path(&loaded.rel_path);
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());

    let range = match relay_protocol::parse_range(range_header, loaded.size) {
        Ok(RangeOutcome::Full) => None,
        Ok(RangeOutcome::Partial(range)) => Some(range),
        Err(error) => {
            let message = match error {
                RangeParseError::Malformed => "Range 请求头格式不受支持（只接受单个 bytes 区间）",
                RangeParseError::Unsatisfiable => "请求的区间超出文件大小",
            };
            let mut response = (
                StatusCode::RANGE_NOT_SATISFIABLE,
                Json(ErrorPayload::new(
                    error_codes::RANGE_NOT_SATISFIABLE,
                    message,
                )),
            )
                .into_response();
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{}", loaded.size))
                    .map_err(ApiError::internal)?,
            );
            response
                .headers_mut()
                .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            return Ok(response);
        }
    };

    let (start, length, status) = match range {
        Some(range) => (range.start, range.len(), StatusCode::PARTIAL_CONTENT),
        None => (0, loaded.size, StatusCode::OK),
    };

    let permit = state
        .download_semaphore
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("download semaphore closed"))?;
    let guard = state.begin_read(loaded.blob_id);
    let mut file = match tokio::fs::File::open(&blob_path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ApiError::not_found("缓存对象缺失，无法下载"));
        }
        Err(error) => return Err(ApiError::internal(error)),
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(ApiError::internal)?;
    }
    let limited = file.take(length);
    let stream = FileStream {
        file: limited,
        _guard: guard,
        _permit: permit,
        buffer: vec![0u8; 64 * 1024],
        done: false,
    };

    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&format!("{length}")).map_err(ApiError::internal)?,
        )
        .header(header::ETAG, quoted_etag(&loaded.sha256))
        .header(header::CACHE_CONTROL, "private, no-store")
        .body(Body::from_stream(stream))
        .map_err(ApiError::internal)?;
    if let Some(range) = range {
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format_content_range(&range, loaded.size))
                .map_err(ApiError::internal)?,
        );
    }
    Ok(response)
}

/// Streams a file region in 64 KiB chunks and holds a read guard for its whole
/// lifetime, so a logical delete cannot reclaim the object mid-download.
struct FileStream {
    file: tokio::io::Take<tokio::fs::File>,
    _guard: crate::ReadGuard,
    _permit: tokio::sync::OwnedSemaphorePermit,
    buffer: Vec<u8>,
    done: bool,
}

impl futures_util::Stream for FileStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        let mut read_buffer = ReadBuf::new(&mut this.buffer);
        match Pin::new(&mut this.file).poll_read(cx, &mut read_buffer) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(error)) => {
                this.done = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(Ok(())) => {
                let filled = read_buffer.filled();
                if filled.is_empty() {
                    this.done = true;
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Ok(Bytes::copy_from_slice(filled))))
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Cursor helpers
// ---------------------------------------------------------------------------

fn encode_cursor(cached_at: i64, file_id: i64) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{cached_at}:{file_id}"))
}

fn decode_cursor(raw: &str) -> Option<(i64, i64)> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (timestamp, file_id) = text.split_once(':')?;
    Some((timestamp.parse().ok()?, file_id.parse().ok()?))
}
