//! HTTP byte-range parsing and formatting for the download endpoint.
//!
//! Only a single range is supported; multi-range requests are rejected so the
//! server never has to fabricate a `multipart/byteranges` body.

use std::fmt;

/// Inclusive byte range, ready for `Content-Range`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    pub fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeOutcome {
    /// No `Range` header: answer 200 with the whole representation.
    Full,
    /// Satisfiable single range: answer 206.
    Partial(ByteRange),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeParseError {
    /// Syntax we do not accept (including multi-range requests).
    Malformed,
    /// Syntactically valid but outside the representation: answer 416.
    Unsatisfiable,
}

impl fmt::Display for RangeParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RangeParseError::Malformed => f.write_str("Range 请求头格式不受支持"),
            RangeParseError::Unsatisfiable => f.write_str("请求的区间超出文件大小"),
        }
    }
}

/// Parse `Range: bytes=...` against a known representation length.
///
/// `end` values beyond EOF are clamped (RFC 9110). A start at or beyond EOF,
/// or a zero-length suffix, is unsatisfiable.
pub fn parse_range(header: Option<&str>, len: u64) -> Result<RangeOutcome, RangeParseError> {
    let Some(raw) = header else {
        return Ok(RangeOutcome::Full);
    };
    let raw = raw.trim();
    let Some((unit, spec)) = raw.split_once('=') else {
        return Err(RangeParseError::Malformed);
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(RangeParseError::Malformed);
    }
    if spec.contains(',') {
        return Err(RangeParseError::Malformed);
    }
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(RangeParseError::Malformed);
    }

    let (start_s, end_s) = spec.split_once('-').ok_or(RangeParseError::Malformed)?;

    if start_s.is_empty() {
        // suffix-byte-range-spec: `-N` means the final N bytes.
        if end_s.is_empty() || !end_s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(RangeParseError::Malformed);
        }
        let suffix: u64 = end_s.parse().map_err(|_| RangeParseError::Malformed)?;
        if suffix == 0 || len == 0 {
            return Err(RangeParseError::Unsatisfiable);
        }
        let start = len.saturating_sub(suffix);
        return Ok(RangeOutcome::Partial(ByteRange {
            start,
            end: len - 1,
        }));
    }

    if !start_s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RangeParseError::Malformed);
    }
    let start: u64 = start_s.parse().map_err(|_| RangeParseError::Malformed)?;
    if !end_s.is_empty() && !end_s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RangeParseError::Malformed);
    }
    if len == 0 || start >= len {
        return Err(RangeParseError::Unsatisfiable);
    }
    let end = if end_s.is_empty() {
        len - 1
    } else {
        let requested: u64 = end_s.parse().map_err(|_| RangeParseError::Malformed)?;
        if requested < start {
            return Err(RangeParseError::Malformed);
        }
        requested.min(len - 1)
    };
    Ok(RangeOutcome::Partial(ByteRange { start, end }))
}

/// `Content-Range: bytes 0-3999999/100000000`
pub fn format_content_range(range: &ByteRange, total: u64) -> String {
    format!("bytes {}-{}/{}", range.start, range.end, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn partial(header: &str, len: u64) -> ByteRange {
        match parse_range(Some(header), len) {
            Ok(RangeOutcome::Partial(r)) => r,
            other => panic!("expected partial, got {other:?}"),
        }
    }

    #[test]
    fn full_when_absent() {
        assert_eq!(parse_range(None, 10), Ok(RangeOutcome::Full));
        assert_eq!(parse_range(Some(""), 10), Err(RangeParseError::Malformed));
    }

    #[test]
    fn parses_design_example() {
        let r = partial("bytes=0-3999999", 100_000_000);
        assert_eq!(r.start, 0);
        assert_eq!(r.end, 3_999_999);
        assert_eq!(r.len(), 4_000_000);
        assert_eq!(
            format_content_range(&r, 100_000_000),
            "bytes 0-3999999/100000000"
        );
    }

    #[test]
    fn clamps_end_and_handles_open_and_suffix_ranges() {
        assert_eq!(partial("bytes=5-999", 10), ByteRange { start: 5, end: 9 });
        assert_eq!(partial("bytes=5-", 10), ByteRange { start: 5, end: 9 });
        assert_eq!(partial("bytes=-3", 10), ByteRange { start: 7, end: 9 });
        assert_eq!(partial("bytes=-100", 10), ByteRange { start: 0, end: 9 });
        assert_eq!(partial("BYTES=0-0", 10), ByteRange { start: 0, end: 0 });
    }

    #[test]
    fn rejects_unsatisfiable_and_malformed() {
        assert_eq!(
            parse_range(Some("bytes=10-20"), 10),
            Err(RangeParseError::Unsatisfiable)
        );
        assert_eq!(
            parse_range(Some("bytes=0-"), 0),
            Err(RangeParseError::Unsatisfiable)
        );
        assert_eq!(
            parse_range(Some("bytes=-0"), 10),
            Err(RangeParseError::Unsatisfiable)
        );
        for bad in [
            "bytes=0-1,3-4",
            "items=0-1",
            "bytes=abc-def",
            "bytes=5-1",
            "bytes=-",
            "bytes=1-2-3",
            "bytes= 1 - 2 ",
        ] {
            assert_eq!(
                parse_range(Some(bad), 100),
                Err(RangeParseError::Malformed),
                "{bad}"
            );
        }
    }

    #[test]
    fn suffix_larger_than_file_starts_at_zero() {
        let r = partial("bytes=-1000", 10);
        assert_eq!(r, ByteRange { start: 0, end: 9 });
    }
}
