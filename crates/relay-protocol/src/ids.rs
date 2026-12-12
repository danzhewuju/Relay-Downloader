//! Opaque-but-stable identifiers exposed by the public API.
//!
//! The numeric part is a SQLite `INTEGER PRIMARY KEY AUTOINCREMENT`, so an id
//! is never reused after a logical delete. Ids are *not* access credentials:
//! every request is authorised by session and owner, and foreign ids answer 404.

/// `f_42` for file id 42.
pub fn file_id(id: i64) -> String {
    format!("f_{id}")
}

/// `j_17` for job id 17.
pub fn job_id(id: i64) -> String {
    format!("j_{id}")
}

/// Immutable manifest id, published together with the first `ready` state.
pub fn manifest_id(job: i64, nonce: &str) -> String {
    format!("m_{job}_{nonce}")
}

fn parse_prefixed(value: &str, prefix: &str) -> Option<i64> {
    let rest = value.strip_prefix(prefix)?;
    if rest.is_empty() || rest.starts_with('+') || rest.starts_with('-') {
        return None;
    }
    let id: i64 = rest.parse().ok()?;
    (id > 0).then_some(id)
}

pub fn parse_file_id(value: &str) -> Option<i64> {
    parse_prefixed(value, "f_")
}

pub fn parse_job_id(value: &str) -> Option<i64> {
    parse_prefixed(value, "j_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_garbage() {
        assert_eq!(file_id(42), "f_42");
        assert_eq!(parse_file_id("f_42"), Some(42));
        assert_eq!(parse_job_id("j_17"), Some(17));
        assert_eq!(parse_file_id("f_0"), None);
        assert_eq!(parse_file_id("f_-3"), None);
        assert_eq!(parse_file_id("j_1"), None);
        assert_eq!(parse_file_id("42"), None);
        assert_eq!(parse_file_id("f_"), None);
        assert_eq!(parse_file_id("f_1x"), None);
        assert_eq!(parse_job_id("j_999999999999999999999"), None);
        assert_eq!(manifest_id(7, "deadbeef"), "m_7_deadbeef");
    }
}
