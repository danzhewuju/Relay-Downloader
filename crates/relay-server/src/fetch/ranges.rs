//! Feed the existing sequential writer and hasher from a bounded window of GETs.

use std::time::Duration;

use axum::body::Bytes;
use futures_util::stream::{self, BoxStream, StreamExt};
use relay_protocol::{format_content_range, ByteRange, Chunk};
use reqwest::header::{
    HeaderValue, ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_RANGE, ETAG, IF_RANGE, RANGE,
};
use reqwest::{Response, StatusCode};

use super::{classify_status, retry_delay, FetchError, JobFileRow, Source};
use crate::db::Checkpoint;

const MIN_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PART_BYTES: u64 = 8 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PART_ATTEMPTS: u32 = 3;

fn single(response: Response) -> BoxStream<'static, Result<Bytes, FetchError>> {
    response
        .bytes_stream()
        .map(|item| item.map_err(read_error))
        .boxed()
}

pub(super) fn validator(response: &Response) -> Option<HeaderValue> {
    response
        .headers()
        .get(ETAG)
        .filter(|v| strong_etag(v))
        .cloned()
}

pub(super) async fn body<'a>(
    source: &'a Source<'_>,
    initial: Response,
    connections: usize,
    file: &JobFileRow,
    resume: Option<Plan>,
) -> BoxStream<'a, Result<Bytes, FetchError>> {
    if let Some(plan) = resume {
        if plan.count() == 1 {
            return single(initial);
        }
        return plan.stream(source, connections, vec![initial]);
    }
    let Some(total) = initial.content_length().filter(|&n| n >= MIN_FILE_BYTES) else {
        return single(initial);
    };
    let headers = initial.headers();
    if connections <= 1
        || !identity(&initial)
        || headers
            .get(ACCEPT_RANGES)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"none"))
    {
        return single(initial);
    }

    // A matching length alone cannot rule out mixing revisions of a mutable URL.
    let etag = validator(&initial);
    if etag.is_none() && file.expected_sha256.is_none() {
        tracing::info!(
            file = file.id,
            "源站缺少强 ETag 且清单未指定 SHA-256，使用单连接取件"
        );
        return single(initial);
    }
    let plan = Plan {
        start: 0,
        total,
        part_size: total.div_ceil(connections as u64).min(MAX_PART_BYTES),
        etag,
    };

    // Keep the original GET intact until one real Range request succeeds. If the
    // server ignores Range, finish that GET without issuing more full downloads.
    // Some origins serialize connections and cannot respond while the first GET is open.
    let second = match tokio::time::timeout(PROBE_TIMEOUT, plan.open(source, plan.part(1))).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => {
            tracing::info!(file = file.id, %error, "源站 Range 探测失败，继续单连接取件");
            return single(initial);
        }
        Err(_) => {
            tracing::info!(file = file.id, "源站 Range 探测超时，继续单连接取件");
            return single(initial);
        }
    };
    tracing::info!(
        file = file.id,
        connections,
        part_bytes = plan.part_size,
        "源站 Range 并发取件"
    );

    plan.stream(source, connections, vec![initial, second])
}

#[derive(Clone)]
pub(super) struct Plan {
    start: u64,
    total: u64,
    part_size: u64,
    etag: Option<HeaderValue>,
}

impl Plan {
    pub(super) fn resume(
        prefix: &Checkpoint,
        file: &JobFileRow,
        connections: usize,
    ) -> Result<Self, FetchError> {
        let etag = prefix
            .etag
            .as_deref()
            .and_then(|v| HeaderValue::from_bytes(v).ok())
            .filter(strong_etag);
        if (etag.is_none() && file.expected_sha256.is_none())
            || prefix.offset == 0
            || prefix.offset >= prefix.total
        {
            return Err(FetchError::RangeUnsupported("断点缺少可验证的版本或长度"));
        }
        let remaining = prefix.total - prefix.offset;
        let part_size = if connections == 1 || remaining < MIN_FILE_BYTES {
            remaining
        } else {
            remaining.div_ceil(connections as u64).min(MAX_PART_BYTES)
        };
        Ok(Self {
            start: prefix.offset,
            total: prefix.total,
            part_size,
            etag,
        })
    }

    fn count(&self) -> u64 {
        (self.total - self.start).div_ceil(self.part_size)
    }

    // Only contiguous parts reach the writer. Dropping the stream stops every GET.
    fn stream<'a>(
        self,
        source: &'a Source<'_>,
        connections: usize,
        opened: Vec<Response>,
    ) -> BoxStream<'a, Result<Bytes, FetchError>> {
        let mut opened = opened.into_iter();
        stream::iter(0..self.count())
            .map(move |index| {
                let part = self.part(index);
                let response = opened.next();
                let plan = self.clone();
                async move { plan.download(source, part, response).await }
            })
            .buffered(connections)
            .boxed()
    }

    fn part(&self, index: u64) -> Chunk {
        let offset = self.start + index * self.part_size;
        Chunk {
            offset,
            len: self.part_size.min(self.total - offset),
        }
    }

    pub(super) fn first_request(&self, source: &Source<'_>) -> reqwest::RequestBuilder {
        self.request(source, self.part(0))
    }

    pub(super) fn validate_first(
        &self,
        source: &Source<'_>,
        response: Response,
    ) -> Result<Response, FetchError> {
        self.validate(source, self.part(0), response)
    }

    fn request(&self, source: &Source<'_>, part: Chunk) -> reqwest::RequestBuilder {
        let mut request = source.request().header(RANGE, part.range_header());
        if let Some(etag) = &self.etag {
            request = request.header(IF_RANGE, etag);
        }
        request
    }

    async fn open(&self, source: &Source<'_>, part: Chunk) -> Result<Response, FetchError> {
        let response = self
            .request(source, part)
            .send()
            .await
            .map_err(read_error)?;
        self.validate(source, part, response)
    }

    fn validate(
        &self,
        source: &Source<'_>,
        part: Chunk,
        response: Response,
    ) -> Result<Response, FetchError> {
        let status = response.status();
        if status != StatusCode::PARTIAL_CONTENT {
            // Do not follow a new redirect using a pinned client's credentials.
            // A full restart goes through the normal per-hop policy checks.
            if status.is_server_error() || matches!(status.as_u16(), 408 | 425 | 429) {
                return Err(classify_status(status, &source.url, response.headers()));
            }
            return Err(FetchError::RangeUnsupported("源站未返回 HTTP 206"));
        }
        let range = ByteRange {
            start: part.offset,
            end: part.end_inclusive(),
        };
        let expected = format_content_range(&range, self.total);
        let headers = response.headers();
        if headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) != Some(expected.as_str())
            || response.content_length().is_some_and(|n| n != part.len)
            || !identity(&response)
        {
            return Err(FetchError::RangeUnsupported("分段区间、长度或编码不符"));
        }
        if self
            .etag
            .as_ref()
            .is_some_and(|tag| headers.get(ETAG) != Some(tag))
        {
            return Err(FetchError::RangeUnsupported("分段 ETag 变化或缺失"));
        }
        Ok(response)
    }

    async fn download(
        &self,
        source: &Source<'_>,
        part: Chunk,
        mut opened: Option<Response>,
    ) -> Result<Bytes, FetchError> {
        // No bytes from this part have reached the writer, so retries are local.
        let mut attempt = 1;
        loop {
            let response = match opened.take() {
                Some(response) => Ok(response),
                None => self.open(source, part).await,
            };
            let result = match response {
                Ok(response) => read_part(response, part.len as usize).await,
                Err(error) => Err(error),
            };
            match result {
                Err(FetchError::Transient {
                    message,
                    retry_after,
                }) => {
                    if attempt == PART_ATTEMPTS {
                        if let Some(delay) = retry_after {
                            tokio::time::sleep(delay).await;
                        }
                        return Err(FetchError::RangeUnsupported("源站分段重试次数已耗尽"));
                    }
                    let delay = retry_delay(attempt, retry_after);
                    tracing::warn!(
                        offset = part.offset,
                        attempt,
                        "分段读取失败：{message}，将在 {delay:?} 后重试"
                    );
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                }
                other => return other,
            }
        }
    }
}

async fn read_part(mut response: Response, len: usize) -> Result<Bytes, FetchError> {
    // Only the initial, ordinary GET is allowed to extend beyond its prefix.
    let prefix = response.status() == StatusCode::OK;
    let mut data = Vec::with_capacity(len);
    while let Some(bytes) = response.chunk().await.map_err(read_error)? {
        let remaining = len - data.len();
        if prefix && bytes.len() >= remaining {
            data.extend_from_slice(&bytes[..remaining]);
            break;
        }
        if bytes.len() > remaining {
            return Err(FetchError::RangeUnsupported("分段数据超出请求范围"));
        }
        data.extend_from_slice(&bytes);
    }
    if data.len() != len {
        return Err(FetchError::transient("源站分段连接提前结束"));
    }
    Ok(Bytes::from(data))
}

fn read_error(error: reqwest::Error) -> FetchError {
    FetchError::transient(format!("读取源站数据失败：{}", error.without_url()))
}

pub(super) fn identity(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_ENCODING)
        .map_or(true, |v| v.as_bytes().eq_ignore_ascii_case(b"identity"))
}

fn strong_etag(value: &HeaderValue) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2
        && bytes[0] == b'"'
        && bytes[bytes.len() - 1] == b'"'
        && bytes[1..bytes.len() - 1]
            .iter()
            .all(|&b| b == b'!' || (b'#'..=b'~').contains(&b) || b >= 128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_original_get_can_extend_past_the_part_boundary() {
        let response = |status: StatusCode| {
            axum::http::Response::builder()
                .status(status)
                .body("abc")
                .unwrap()
                .into()
        };
        assert_eq!(read_part(response(StatusCode::OK), 2).await.unwrap(), "ab");
        assert!(matches!(
            read_part(response(StatusCode::PARTIAL_CONTENT), 2).await,
            Err(FetchError::RangeUnsupported(_))
        ));
        assert!(matches!(
            read_part(response(StatusCode::PARTIAL_CONTENT), 4).await,
            Err(FetchError::Transient { .. })
        ));
    }
}
