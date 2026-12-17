//! Public API data types.
//!
//! Everything here is serialised with `serde` and is part of the frozen v1 wire
//! contract. User-facing messages are Chinese, machine-readable codes English.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

use crate::path::validate_path_set;

pub const DEFAULT_SESSION_SECONDS: i64 = 30 * 24 * 60 * 60;
pub const MAX_MANIFEST_FILES: usize = 5000;

// ---------------------------------------------------------------------------
// Input manifest
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSpec {
    pub path: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub files: Vec<FileSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    Empty,
    TooManyFiles {
        max: usize,
    },
    InvalidPath {
        index: usize,
        path: String,
        reason: String,
    },
    InvalidUrl {
        index: usize,
        path: String,
        reason: String,
    },
    InvalidSha256 {
        index: usize,
        path: String,
    },
    DuplicatePath {
        index: usize,
        path: String,
        reason: String,
    },
    Json(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ManifestError::Empty => f.write_str("清单为空：至少需要一个文件"),
            ManifestError::TooManyFiles { max } => {
                write!(f, "清单文件数超过上限（最多 {max} 个）")
            }
            ManifestError::InvalidPath {
                index,
                path,
                reason,
            } => write!(f, "第 {} 项路径 {:?} 无效：{}", index + 1, path, reason),
            ManifestError::InvalidUrl {
                index,
                path,
                reason,
            } => write!(
                f,
                "第 {} 项（{}）的来源 URL 无效：{}",
                index + 1,
                path,
                reason
            ),
            ManifestError::InvalidSha256 { index, path } => write!(
                f,
                "第 {} 项（{}）的 sha256 必须是 64 位十六进制字符",
                index + 1,
                path
            ),
            ManifestError::DuplicatePath {
                index,
                path,
                reason,
            } => write!(f, "第 {} 项路径 {:?} 冲突：{}", index + 1, path, reason),
            ManifestError::Json(message) => write!(f, "清单不是合法 JSON：{message}"),
        }
    }
}

impl std::error::Error for ManifestError {}

impl Manifest {
    /// Accept either `{"files": [...]}` or a bare `[...]` array.
    pub fn from_json_slice(bytes: &[u8]) -> Result<Self, ManifestError> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| ManifestError::Json(e.to_string()))?;
        if value.is_array() {
            let files =
                serde_json::from_value(value).map_err(|e| ManifestError::Json(e.to_string()))?;
            Ok(Manifest { files })
        } else {
            serde_json::from_value(value).map_err(|e| ManifestError::Json(e.to_string()))
        }
    }

    /// Trim to the limits and normalise every field, or fail with the first
    /// actionable problem. Consumes the manifest; the returned value is safe to
    /// persist and to publish.
    pub fn validated(mut self, max_files: usize) -> Result<Self, ManifestError> {
        if self.files.is_empty() {
            return Err(ManifestError::Empty);
        }
        if self.files.len() > max_files {
            return Err(ManifestError::TooManyFiles { max: max_files });
        }

        for (index, file) in self.files.iter_mut().enumerate() {
            if let Err(err) = crate::path::validate_relative_path(&file.path) {
                return Err(ManifestError::InvalidPath {
                    index,
                    path: file.path.clone(),
                    reason: err.to_string(),
                });
            }
            if let Err(reason) = validate_source_url(&file.url) {
                return Err(ManifestError::InvalidUrl {
                    index,
                    path: file.path.clone(),
                    reason,
                });
            }
            if let Some(sha) = file.sha256.as_mut() {
                if !is_sha256_hex(sha) {
                    return Err(ManifestError::InvalidSha256 {
                        index,
                        path: file.path.clone(),
                    });
                }
                *sha = sha.to_ascii_lowercase();
            }
        }

        let paths: Vec<&str> = self.files.iter().map(|f| f.path.as_str()).collect();
        if let Err((_, path, reason)) = validate_path_set(paths) {
            let index = self.files.iter().position(|f| f.path == path).unwrap_or(0);
            return Err(ManifestError::DuplicatePath {
                index,
                path: path.to_string(),
                reason: reason.to_string(),
            });
        }

        Ok(self)
    }

    /// Deterministic fingerprint over the normalised manifest, used for
    /// `Idempotency-Key` conflict detection: same key + different content = 409.
    pub fn fingerprint(&self) -> String {
        let mut files: Vec<&FileSpec> = self.files.iter().collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let mut hasher = Sha256::new();
        for file in files {
            hasher.update(file.path.as_bytes());
            hasher.update([0u8]);
            hasher.update(file.url.as_bytes());
            hasher.update([0u8]);
            hasher.update(file.sha256.as_deref().unwrap_or("").as_bytes());
            hasher.update([0u8]);
        }
        hex::encode(hasher.finalize())
    }
}

/// Syntax-only URL check; the server additionally enforces the source policy
/// (allow-list, public address, no redirects to private ranges).
pub fn validate_source_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|e| format!("无法解析 URL：{e}"))?;
    match url.scheme() {
        "https" | "http" => {}
        other => return Err(format!("不支持的协议 {other}，只接受 https")),
    }
    if url.host_str().is_none() {
        return Err("URL 缺少主机名".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL 不能包含用户名或密码".to_string());
    }
    if url.fragment().is_some() {
        return Err("URL 不能包含片段（#...）".to_string());
    }
    Ok(())
}

pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Strong ETag representation of a SHA-256 digest.
pub fn quoted_etag(sha256_hex: &str) -> String {
    format!("\"{}\"", sha256_hex.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Job / file state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Fetching,
    Verifying,
    Paused,
    Canceled,
    Ready,
    Failed,
    Partial,
    Removed,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Fetching => "fetching",
            JobState::Verifying => "verifying",
            JobState::Paused => "paused",
            JobState::Canceled => "canceled",
            JobState::Ready => "ready",
            JobState::Failed => "failed",
            JobState::Partial => "partial",
            JobState::Removed => "removed",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        Some(match value {
            "queued" => JobState::Queued,
            "fetching" => JobState::Fetching,
            "verifying" => JobState::Verifying,
            "paused" => JobState::Paused,
            "canceled" => JobState::Canceled,
            "ready" => JobState::Ready,
            "failed" => JobState::Failed,
            "partial" => JobState::Partial,
            "removed" => JobState::Removed,
            _ => return None,
        })
    }

    /// Can make progress without another user action.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Fetching | Self::Verifying)
    }

    pub fn can_remove(self) -> bool {
        matches!(
            self,
            Self::Paused | Self::Canceled | Self::Failed | Self::Removed
        )
    }

    pub fn is_terminal(self) -> bool {
        !self.is_active() && self != Self::Paused
    }

    pub fn can_download_whole_job(self) -> bool {
        matches!(self, JobState::Ready)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobFileState {
    Pending,
    Fetching,
    Paused,
    Canceled,
    Done,
    Failed,
}

impl JobFileState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobFileState::Pending => "pending",
            JobFileState::Fetching => "fetching",
            JobFileState::Paused => "paused",
            JobFileState::Canceled => "canceled",
            JobFileState::Done => "done",
            JobFileState::Failed => "failed",
        }
    }

    pub fn from_db(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => JobFileState::Pending,
            "fetching" => JobFileState::Fetching,
            "paused" => JobFileState::Paused,
            "canceled" => JobFileState::Canceled,
            "done" => JobFileState::Done,
            "failed" => JobFileState::Failed,
            _ => return None,
        })
    }
}

// ---------------------------------------------------------------------------
// API response types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorInfo {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub error: ApiErrorInfo,
}

impl ErrorPayload {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: ApiErrorInfo {
                code: code.into(),
                message: message.into(),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginResponse {
    pub token: String,
    pub username: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobCreatedResponse {
    pub job_id: String,
    pub status: JobState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobListItem {
    pub job_id: String,
    pub status: JobState,
    pub first_path: Option<String>,
    pub file_count: u64,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobListResponse {
    pub jobs: Vec<JobListItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobFileProgress {
    pub path: String,
    pub size: Option<u64>,
    pub bytes_done: u64,
    pub status: JobFileState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatusResponse {
    pub job_id: String,
    pub status: JobState,
    pub bytes_done: u64,
    /// `None` while at least one source length is still unknown.
    pub bytes_total: Option<u64>,
    pub files: Vec<JobFileProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestFile {
    pub file_id: String,
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestResponse {
    pub manifest_id: String,
    pub job_id: String,
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileMetaResponse {
    pub file_id: String,
    pub job_id: String,
    pub manifest_id: String,
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileListItem {
    pub file_id: String,
    pub job_id: String,
    pub path: String,
    pub size: u64,
    pub cached_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileListResponse {
    pub files: Vec<FileListItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Machine-readable error codes used by both ends.
pub mod error_codes {
    pub const INVALID_CREDENTIALS: &str = "invalid_credentials";
    pub const UNAUTHENTICATED: &str = "unauthenticated";
    pub const SESSION_EXPIRED: &str = "session_expired";
    pub const RATE_LIMITED: &str = "rate_limited";
    pub const NOT_FOUND: &str = "not_found";
    pub const INVALID_MANIFEST: &str = "invalid_manifest";
    pub const MANIFEST_TOO_LARGE: &str = "manifest_too_large";
    pub const SOURCE_NOT_ALLOWED: &str = "source_not_allowed";
    pub const IDEMPOTENCY_CONFLICT: &str = "idempotency_conflict";
    pub const JOB_NOT_READY: &str = "job_not_ready";
    pub const JOB_NOT_REMOVABLE: &str = "job_not_removable";
    pub const JOB_STATE_CONFLICT: &str = "job_state_conflict";
    pub const JOB_PARTIAL: &str = "job_partial";
    pub const JOB_REMOVED: &str = "job_removed";
    pub const JOB_FAILED: &str = "job_failed";
    pub const RANGE_NOT_SATISFIABLE: &str = "range_not_satisfiable";
    pub const QUOTA_EXCEEDED: &str = "quota_exceeded";
    pub const INTERNAL: &str = "internal";
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(path: &str, url: &str) -> FileSpec {
        FileSpec {
            path: path.into(),
            url: url.into(),
            sha256: None,
        }
    }

    #[test]
    fn parses_object_and_array_manifests() {
        let object =
            br#"{"files":[{"path":"config.json","url":"https://example.org/config.json"}]}"#;
        let parsed = Manifest::from_json_slice(object).unwrap();
        assert_eq!(parsed.files.len(), 1);

        let array = br#"[{"path":"a.bin","url":"https://example.org/a.bin"}]"#;
        let parsed = Manifest::from_json_slice(array).unwrap();
        assert_eq!(parsed.files[0].path, "a.bin");

        assert!(Manifest::from_json_slice(b"not json").is_err());
        assert!(Manifest::from_json_slice(b"{}").is_err());
    }

    #[test]
    fn validates_and_normalises() {
        let manifest = Manifest {
            files: vec![FileSpec {
                path: "weights/model.gguf".into(),
                url: "https://example.org/model.gguf?X-Amz-Signature=abc".into(),
                sha256: Some("A".repeat(64)),
            }],
        };
        let validated = manifest.validated(10).unwrap();
        assert_eq!(
            validated.files[0].sha256.as_deref(),
            Some("a".repeat(64).as_str())
        );

        let empty = Manifest { files: vec![] };
        assert_eq!(empty.validated(10).unwrap_err(), ManifestError::Empty);

        let bad_path = Manifest {
            files: vec![spec("../escape", "https://example.org/a")],
        };
        assert!(matches!(
            bad_path.validated(10),
            Err(ManifestError::InvalidPath { .. })
        ));

        let bad_url = Manifest {
            files: vec![spec("a", "file:///etc/passwd")],
        };
        assert!(matches!(
            bad_url.validated(10),
            Err(ManifestError::InvalidUrl { .. })
        ));
    }

    #[test]
    fn rejects_case_insensitive_duplicates() {
        let manifest = Manifest {
            files: vec![
                spec("Config.json", "https://example.org/a"),
                spec("config.json", "https://example.org/b"),
            ],
        };
        assert!(matches!(
            manifest.validated(10),
            Err(ManifestError::DuplicatePath { .. })
        ));
    }

    #[test]
    fn fingerprint_is_order_insensitive_and_content_sensitive() {
        let a = Manifest {
            files: vec![
                spec("a", "https://example.org/a"),
                spec("b", "https://example.org/b"),
            ],
        };
        let b = Manifest {
            files: vec![
                spec("b", "https://example.org/b"),
                spec("a", "https://example.org/a"),
            ],
        };
        assert_eq!(a.fingerprint(), b.fingerprint());
        let c = Manifest {
            files: vec![spec("a", "https://example.org/a2")],
        };
        assert_ne!(a.fingerprint(), c.fingerprint());
    }

    #[test]
    fn etag_is_quoted_lowercase() {
        assert_eq!(
            quoted_etag(&"A".repeat(64)),
            format!("\"{}\"", "a".repeat(64))
        );
    }

    #[test]
    fn job_state_round_trips() {
        for state in [
            JobState::Queued,
            JobState::Fetching,
            JobState::Verifying,
            JobState::Paused,
            JobState::Canceled,
            JobState::Ready,
            JobState::Failed,
            JobState::Partial,
            JobState::Removed,
        ] {
            assert_eq!(JobState::from_db(state.as_str()), Some(state));
        }
        assert_eq!(JobState::from_db("bogus"), None);
        assert!(JobState::Removed.is_terminal());
        assert!(!JobState::Fetching.is_terminal());
        assert!(!JobState::Paused.is_active() && !JobState::Paused.is_terminal());
        assert!(JobState::Canceled.is_terminal());
        assert!(JobState::Paused.can_remove() && JobState::Canceled.can_remove());
        for state in [JobFileState::Paused, JobFileState::Canceled] {
            assert_eq!(JobFileState::from_db(state.as_str()), Some(state));
        }
    }
}
