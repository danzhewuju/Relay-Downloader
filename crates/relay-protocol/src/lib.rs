//! Shared wire types and validation rules for Relay Downloader.
//!
//! This crate intentionally contains no HTTP server or filesystem code: the
//! server and the native CLI must agree byte-for-byte on manifest validation,
//! byte-range arithmetic and the JSON shapes of the public API.

pub mod chunks;
pub mod ids;
pub mod path;
pub mod range;
pub mod types;

pub use chunks::{
    bit_get, bit_set, bitmap_words, plan_chunks, Chunk, DEFAULT_CHUNK_BYTES, DEFAULT_JOBS,
    MAX_CHUNK_BYTES, MAX_JOBS,
};
pub use ids::{file_id, job_id, manifest_id, parse_file_id, parse_job_id};
pub use path::{
    path_collision_key, validate_path_set, validate_relative_path, PathValidationError,
    MAX_COMPONENT_BYTES, MAX_PATH_BYTES,
};
pub use range::{format_content_range, parse_range, ByteRange, RangeOutcome, RangeParseError};
pub use types::{
    error_codes, is_sha256_hex, quoted_etag, validate_source_url, ApiErrorInfo, ErrorPayload,
    FileListItem, FileListResponse, FileMetaResponse, FileSpec, JobCreatedResponse,
    JobFileProgress, JobFileState, JobListItem, JobListResponse, JobState, JobStatusResponse,
    LoginRequest, LoginResponse, Manifest, ManifestError, ManifestFile, ManifestResponse,
    DEFAULT_SESSION_SECONDS, MAX_MANIFEST_FILES,
};

/// Format a byte count using binary units, matching the CLI table style.
pub fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let value = bytes as f64;
    if bytes < 1024 * 1024 {
        format!("{:.1} KiB", value / KIB)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", value / (KIB * KIB))
    } else if bytes < 1024u64.pow(4) {
        format!("{:.1} GiB", value / (KIB * KIB * KIB))
    } else {
        format!("{:.1} TiB", value / (KIB * KIB * KIB * KIB))
    }
}

#[cfg(test)]
mod tests {
    use super::format_size;

    #[test]
    fn formats_sizes_like_the_design_examples() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(8 * 1024 * 1024 * 1024), "8.0 GiB");
        assert_eq!(format_size(1024 * 1024), "1.0 MiB");
    }
}
