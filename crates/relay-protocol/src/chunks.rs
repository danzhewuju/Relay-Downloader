//! Fixed-size segment planning and bitmap helpers used for resumable downloads.

/// Number of parallel segment requests per download task (design default).
pub const DEFAULT_JOBS: usize = 16;
/// Segment size in bytes (design default: 4 MB decimal).
pub const DEFAULT_CHUNK_BYTES: u64 = 4_000_000;
pub const MAX_JOBS: usize = 64;
pub const MAX_CHUNK_BYTES: u64 = 64_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    pub offset: u64,
    pub len: u64,
}

impl Chunk {
    /// Inclusive last byte offset, valid only for a non-empty chunk.
    pub fn end_inclusive(&self) -> u64 {
        self.offset + self.len - 1
    }

    /// `Range: bytes=start-end` value for this chunk.
    pub fn range_header(&self) -> String {
        format!("bytes={}-{}", self.offset, self.end_inclusive())
    }
}

/// Split a file into deterministic segments: all chunks are `chunk_size`
/// except the last one, and a zero-length file produces no segments.
pub fn plan_chunks(total: u64, chunk_size: u64) -> Vec<Chunk> {
    assert!(chunk_size > 0, "chunk size must be positive");
    if total == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::with_capacity(total.div_ceil(chunk_size) as usize);
    let mut offset = 0;
    while offset < total {
        let len = chunk_size.min(total - offset);
        chunks.push(Chunk { offset, len });
        offset += len;
    }
    chunks
}

/// Number of `u64` words needed to hold `count` bits.
pub fn bitmap_words(count: usize) -> usize {
    count.div_ceil(64)
}

pub fn bit_get(words: &[u64], index: usize) -> bool {
    let word = index / 64;
    let bit = index % 64;
    words.get(word).is_some_and(|w| w & (1u64 << bit) != 0)
}

pub fn bit_set(words: &mut [u64], index: usize) {
    let word = index / 64;
    let bit = index % 64;
    if let Some(slot) = words.get_mut(word) {
        *slot |= 1u64 << bit;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_exact_chunks_and_tail() {
        let chunks = plan_chunks(10, 4);
        assert_eq!(
            chunks,
            vec![
                Chunk { offset: 0, len: 4 },
                Chunk { offset: 4, len: 4 },
                Chunk { offset: 8, len: 2 },
            ]
        );
        let chunks = plan_chunks(8, 4);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[1].end_inclusive(), 7);
        assert!(plan_chunks(0, 4).is_empty());
        assert_eq!(plan_chunks(1, 4), vec![Chunk { offset: 0, len: 1 }]);
        assert_eq!(plan_chunks(4, 100).len(), 1);
    }

    #[test]
    fn chunk_headers_match_the_design_example() {
        let chunk = Chunk {
            offset: 0,
            len: 4_000_000,
        };
        assert_eq!(chunk.range_header(), "bytes=0-3999999");
    }

    #[test]
    fn bitmaps_round_trip() {
        let mut words = vec![0u64; bitmap_words(100)];
        assert!(!bit_get(&words, 3));
        bit_set(&mut words, 3);
        bit_set(&mut words, 64);
        assert!(bit_get(&words, 3));
        assert!(bit_get(&words, 64));
        assert!(!bit_get(&words, 65));
        assert_eq!(bitmap_words(0), 0);
        assert_eq!(bitmap_words(64), 1);
        assert_eq!(bitmap_words(65), 2);
    }
}
