//! Run the real scheduler against a local HTTP/1.1 origin, including cache publication.

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, StatusCode, Version};
use axum::response::Response;
use axum::Router;
use chrono::Utc;
use futures_util::{stream, StreamExt};
use relay_protocol::{format_content_range, parse_range, RangeOutcome};
use relay_server::config::{test_config, Config};
use relay_server::db::{CreateJobOutcome, NewJobFile};
use relay_server::storage::Storage;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Barrier;

const MIB: usize = 1024 * 1024;
const TAG: &str = "\"revision-1\"";

fn data(mib: usize) -> Bytes {
    let mut data = vec![0; mib * MIB + 17];
    for (index, chunk) in data.chunks_mut(65537).enumerate() {
        chunk.fill(index as u8);
    }
    Bytes::from(data)
}

async fn fetch(
    upstream: Router,
    configure: impl FnOnce(&mut Config),
    sha256: Option<String>,
    expected: Result<&[u8], &str>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/source", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(dir.path(), vec!["127.0.0.1".into()]);
    configure(&mut cfg);
    let state = relay_server::build_state(cfg).await.unwrap();
    let now = Utc::now().timestamp();
    let user = state.db.add_user("demo", "hash", now).unwrap();
    let file = NewJobFile {
        path: "model.bin".into(),
        url,
        sha256,
    };
    let CreateJobOutcome::Created(id) = state
        .db
        .create_job(user, &[file], "test", None, now)
        .unwrap()
    else {
        panic!("expected new job");
    };
    state.enqueue(id);
    let job = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let job = state.db.get_job_unscoped(id).unwrap().unwrap();
            if matches!(job.status.as_str(), "failed" | "ready") {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fetch timed out");
    server.abort();
    let file = state.db.get_job_files(id).unwrap().remove(0);
    assert_eq!(std::fs::read_dir(state.cfg.tmp_dir()).unwrap().count(), 0);
    match expected {
        Ok(data) => {
            assert_eq!(job.status, "ready", "{job:?}");
            assert_eq!(job.total_bytes, Some(data.len() as i64));
            assert_eq!(job.bytes_done, data.len() as i64);
            assert_eq!(file.bytes_done, job.bytes_done);
            let digest = hex::encode(Sha256::digest(data));
            assert_eq!(file.sha256.as_ref(), Some(&digest));
            let path = state.storage.blob_path(&Storage::rel_path(&digest));
            assert!(std::fs::read(path).unwrap() == data);
        }
        Err(message) => {
            assert_eq!(job.status, "failed", "{job:?}");
            assert!(job.error.as_deref().unwrap().contains(message), "{job:?}");
            assert!(job.manifest_id.is_none() && file.blob_id.is_none());
            assert_eq!(state.cache_usage().unwrap(), 0);
        }
    }
}

fn response(data: &Bytes, headers: &HeaderMap, etag: Option<&str>) -> Response {
    let len = data.len() as u64;
    let range = headers.get(header::RANGE).map(|v| v.to_str().unwrap());
    let mut builder = Response::builder().header(header::ACCEPT_RANGES, "bytes");
    if let Some(etag) = etag {
        builder = builder.header(header::ETAG, etag);
    }
    match parse_range(range, len).unwrap() {
        RangeOutcome::Full => builder.body(Body::from(data.clone())).unwrap(),
        RangeOutcome::Partial(part) => builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format_content_range(&part, len))
            .body(Body::from(
                data.slice(part.start as usize..=part.end as usize),
            ))
            .unwrap(),
    }
}

#[tokio::test]
async fn fetches_four_parts_concurrently_and_publishes_in_order() {
    let data = data(8);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let origin = data.clone();
    let barrier = Arc::new(Barrier::new(4));
    let upstream = Router::new().fallback(move |version: Version, headers: HeaderMap| {
        let data = origin.clone();
        let barrier = barrier.clone();
        let seen = seen.clone();
        async move {
            assert_eq!(version, Version::HTTP_11);
            assert_eq!(headers[header::ACCEPT_ENCODING], "identity");
            assert_eq!(headers[header::AUTHORIZATION], "Bearer test-token");
            let range = headers.get(header::RANGE).cloned();
            if range.is_some() {
                assert_eq!(headers[header::IF_RANGE], TAG);
            }
            seen.lock().unwrap().push(range.clone());
            let (mut parts, body) = response(&data, &headers, Some(TAG)).into_parts();
            let bytes = axum::body::to_bytes(body, data.len()).await.unwrap();
            parts
                .headers
                .insert(header::CONTENT_LENGTH, bytes.len().into());
            // Send headers, but hold every body open until all four are active.
            let first = stream::iter([Ok::<_, Infallible>(bytes.slice(..1))]);
            let rest = stream::once(async move {
                barrier.wait().await;
                if range.is_none() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok(bytes.slice(1..))
            });
            Response::from_parts(parts, Body::from_stream(first.chain(rest)))
        }
    });
    fetch(
        upstream,
        |cfg| {
            cfg.source_tokens
                .push(("127.0.0.1".into(), "test-token".into()))
        },
        None,
        Ok(&data),
    )
    .await;
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests.iter().flatten().count(), 3);
}

#[tokio::test]
async fn unsupported_or_malformed_probe_keeps_the_original_get() {
    let data = data(8);
    for status in [
        StatusCode::OK,
        StatusCode::PARTIAL_CONTENT,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let count = Arc::new(AtomicUsize::new(0));
        let hits = count.clone();
        let origin = data.clone();
        let upstream = Router::new().fallback(move |headers: HeaderMap| {
            hits.fetch_add(1, SeqCst);
            let reply = if !headers.contains_key(header::RANGE) || status == StatusCode::OK {
                response(&origin, &HeaderMap::new(), Some(TAG))
            } else if status == StatusCode::PARTIAL_CONTENT {
                let mut reply = response(&origin, &headers, Some(TAG));
                reply
                    .headers_mut()
                    .insert(header::CONTENT_RANGE, "bytes 0-1/2".parse().unwrap());
                reply
            } else {
                Response::builder()
                    .status(status)
                    .body(Body::empty())
                    .unwrap()
            };
            async move { reply }
        });
        fetch(upstream, |_| {}, None, Ok(&data)).await;
        assert_eq!(count.load(SeqCst), 2);
    }
}

#[tokio::test]
async fn retries_only_the_failed_range_on_the_authorized_redirect_target() {
    // Two full 8 MiB parts followed by a short tail outside the initial window.
    let data = data(16);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let location = format!("http://{}/file?revision=1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let origin = data.clone();
    let cdn = Router::new().fallback(move |headers: HeaderMap| {
        assert!(!headers.contains_key(header::AUTHORIZATION));
        let mut seen = seen.lock().unwrap();
        seen.push(headers.get(header::RANGE).cloned());
        let reply = if seen.len() == 3 {
            Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::RETRY_AFTER, "0")
                .body(Body::empty())
                .unwrap()
        } else {
            response(&origin, &headers, Some(TAG))
        };
        async move { reply }
    });
    let cdn_task = tokio::spawn(async move { axum::serve(listener, cdn).await.unwrap() });
    let upstream = Router::new().fallback(move |headers: HeaderMap| {
        assert_eq!(headers[header::AUTHORIZATION], "Bearer test-token");
        assert!(!headers.contains_key(header::RANGE));
        let location = location.clone();
        async move { axum::response::Redirect::temporary(&location) }
    });
    fetch(
        upstream,
        |cfg| {
            cfg.source_connections = 2;
            cfg.source_tokens
                .push(("127.0.0.1".into(), "test-token".into()));
        },
        None,
        Ok(&data),
    )
    .await;
    cdn_task.abort();
    let seen = requests.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen[0].is_none() && seen[1].is_some() && seen[2].is_some());
    assert_eq!(seen[2], seen[3]);
}

#[tokio::test]
async fn changed_etag_discards_partial_file_and_restarts_with_new_length() {
    let data = data(8);
    let new_data = Bytes::from_static(b"latest revision");
    let origin = data.clone();
    let replacement = new_data.clone();
    let full_gets = Arc::new(AtomicUsize::new(0));
    let hits = full_gets.clone();
    let upstream = Router::new().fallback(move |headers: HeaderMap| {
        let changed = Some("\"revision-2\"");
        let reply = if let Some(range) = headers.get(header::RANGE) {
            let tag = if range
                .to_str()
                .unwrap()
                .starts_with(&format!("bytes={}-", origin.len().div_ceil(3)))
            {
                Some(TAG)
            } else {
                changed
            };
            response(&origin, &headers, tag)
        } else if hits.fetch_add(1, SeqCst) == 0 {
            response(&origin, &headers, Some(TAG))
        } else {
            response(&replacement, &headers, changed)
        };
        async move { reply }
    });
    fetch(
        upstream,
        |cfg| cfg.source_connections = 3,
        None,
        Ok(&new_data),
    )
    .await;
    assert_eq!(full_gets.load(SeqCst), 2);
}

#[tokio::test]
async fn disabled_small_unvalidated_and_over_quota_files_do_not_probe() {
    let data = data(8);
    for (connections, etag, len, over_quota) in [
        (1, Some(TAG), data.len(), false),
        (4, Some(TAG), 1000, false),
        (4, Some("W/\"weak\""), data.len(), false),
        (4, None, data.len(), false),
        (4, Some(TAG), data.len(), true),
    ] {
        let origin = data.slice(..len);
        let upstream = Router::new().fallback(move |headers: HeaderMap| {
            assert!(!headers.contains_key(header::RANGE));
            let reply = response(&origin, &headers, etag);
            async move { reply }
        });
        fetch(
            upstream,
            |cfg| {
                cfg.source_connections = connections;
                if over_quota {
                    cfg.max_job_bytes = 1024;
                }
            },
            None,
            if over_quota {
                Err("最大字节数")
            } else {
                Ok(&data[..len])
            },
        )
        .await;
    }
}

#[tokio::test]
async fn manifest_digest_allows_untagged_ranges_but_mismatch_never_publishes() {
    let data = data(8);
    let count = Arc::new(AtomicUsize::new(0));
    let hits = count.clone();
    let upstream = Router::new().fallback(move |headers: HeaderMap| {
        if headers.contains_key(header::RANGE) {
            assert!(!headers.contains_key(header::IF_RANGE));
            hits.fetch_add(1, SeqCst);
        }
        let reply = response(&data, &headers, None);
        async move { reply }
    });
    fetch(
        upstream,
        |cfg| cfg.source_connections = 2,
        Some("0".repeat(64)),
        Err("SHA-256"),
    )
    .await;
    assert_eq!(count.load(SeqCst), 1);
}
