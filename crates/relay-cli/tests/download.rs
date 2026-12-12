//! Downloader integration tests against a local HTTP range server.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::Router;
use relay_cli::api::ApiClient;
use relay_cli::download::{download_manifest, DownloadOptions, RemoteFile};
use relay_protocol::{format_content_range, parse_range, quoted_etag, RangeOutcome};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Clone)]
struct UpstreamState {
    data: Arc<Vec<u8>>,
    sha256: String,
    requests: Arc<Mutex<Vec<(u64, u64)>>>,
    ignore_range: bool,
    corrupt: bool,
}

async fn serve(State(state): State<UpstreamState>, headers: HeaderMap) -> Response {
    let len = state.data.len() as u64;
    let parsed = if state.ignore_range {
        Ok(RangeOutcome::Full)
    } else {
        parse_range(
            headers
                .get(header::RANGE)
                .and_then(|value| value.to_str().ok()),
            len,
        )
    };
    match parsed {
        Ok(RangeOutcome::Full) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ETAG, quoted_etag(&state.sha256))
            .body(Body::from(state.data.as_ref().clone()))
            .expect("response"),
        Ok(RangeOutcome::Partial(range)) => {
            state
                .requests
                .lock()
                .expect("requests")
                .push((range.start, range.end));
            let slice = &state.data[range.start as usize..=range.end as usize];
            let mut bytes = slice.to_vec();
            if state.corrupt && !bytes.is_empty() {
                bytes[0] ^= 0xff;
            }
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_RANGE, format_content_range(&range, len))
                .header(header::CONTENT_LENGTH, format!("{}", bytes.len()))
                .header(header::ETAG, quoted_etag(&state.sha256))
                .body(Body::from(bytes))
                .expect("response")
        }
        Err(_) => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{len}"))
            .body(Body::empty())
            .expect("response"),
    }
}

async fn start_upstream(
    data: Vec<u8>,
    ignore_range: bool,
    corrupt: bool,
) -> (String, Arc<Mutex<Vec<(u64, u64)>>>, JoinHandle<()>) {
    let sha256 = hex::encode(Sha256::digest(&data));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let state = UpstreamState {
        data: Arc::new(data),
        sha256,
        requests: requests.clone(),
        ignore_range,
        corrupt,
    };
    let app = Router::new().fallback(serve).with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}"), requests, handle)
}

fn payload(len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| ((index as u64 * 37 + 11) % 251) as u8)
        .collect()
}

fn remote(data: &[u8]) -> RemoteFile {
    RemoteFile {
        file_id: String::from("f_1"),
        job_id: String::from("j_1"),
        manifest_id: String::from("m_1_test"),
        path: String::from("weights/model.bin"),
        size: data.len() as u64,
        sha256: hex::encode(Sha256::digest(data)),
    }
}

fn options(dir: &Path) -> DownloadOptions {
    DownloadOptions {
        dir: dir.to_path_buf(),
        jobs: 4,
        chunk_size: 100_000,
        single_stream: false,
        force_lock: false,
        progress: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_every_segment_and_publishes_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(1_000_000);
    let (base, requests, handle) = start_upstream(data.clone(), false, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let file = remote(&data);
    let summary = download_manifest(&api, &[file.clone()], &options(dir.path()))
        .await
        .expect("download");
    assert!(summary.all_verified(), "{:?}", summary.failures);
    assert_eq!(summary.files.len(), 1);
    assert!(!summary.files[0].skipped);
    let target = dir.path().join(&file.path);
    assert_eq!(std::fs::read(&target).unwrap(), data);
    assert!(!dir.path().join("weights/model.bin.relay-part").exists());
    assert!(!dir
        .path()
        .join("weights/model.bin.relay-part.state")
        .exists());
    assert!(!dir
        .path()
        .join("weights/model.bin.relay-part.lock")
        .exists());
    let mut ranges = requests.lock().unwrap().clone();
    ranges.sort_unstable();
    assert_eq!(ranges.len(), 10);
    assert_eq!(ranges[0], (0, 99_999));
    assert_eq!(ranges[9], (900_000, 999_999));
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumes_from_the_persisted_bitmap() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(1_000_000);
    let (base, requests, handle) = start_upstream(data.clone(), false, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let file = remote(&data);

    let weights = dir.path().join("weights");
    std::fs::create_dir_all(&weights).unwrap();
    let temp = weights.join("model.bin.relay-part");
    let state_path = weights.join("model.bin.relay-part.state");
    let mut temp_file = std::fs::File::create(&temp).unwrap();
    use std::io::Write;
    temp_file.set_len(1_000_000).unwrap();
    temp_file.write_all(&data[..400_000]).unwrap();
    temp_file.flush().unwrap();
    drop(temp_file);
    let state = serde_json::json!({
        "version": 1,
        "manifest_id": file.manifest_id,
        "file_id": file.file_id,
        "path": file.path,
        "size": file.size,
        "sha256": file.sha256,
        "chunk_size": 100_000,
        "done": [15u64],
        "updated_at": 1
    });
    std::fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();

    let mut options = options(dir.path());
    options.jobs = 2;
    let summary = download_manifest(&api, &[file], &options)
        .await
        .expect("download");
    assert!(summary.all_verified(), "{:?}", summary.failures);
    assert_eq!(
        std::fs::read(dir.path().join("weights/model.bin")).unwrap(),
        data
    );
    let ranges = requests.lock().unwrap().clone();
    assert_eq!(ranges.len(), 6);
    assert!(
        ranges.iter().all(|(start, _)| *start >= 400_000),
        "unexpected refetch: {ranges:?}"
    );
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ignored_range_fails_with_actionable_message() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(300_000);
    let (base, _requests, handle) = start_upstream(data.clone(), true, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let summary = download_manifest(&api, &[remote(&data)], &options(dir.path()))
        .await
        .expect("summary");
    assert!(!summary.all_verified());
    let (_, error) = &summary.failures[0];
    assert!(error.contains("--single-stream"), "{error}");
    assert!(!dir.path().join("weights/model.bin").exists());
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_stream_handles_servers_that_ignore_range() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(300_000);
    let (base, _requests, handle) = start_upstream(data.clone(), true, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let mut options = options(dir.path());
    options.single_stream = true;
    let summary = download_manifest(&api, &[remote(&data)], &options)
        .await
        .expect("download");
    assert!(summary.all_verified(), "{:?}", summary.failures);
    assert_eq!(
        std::fs::read(dir.path().join("weights/model.bin")).unwrap(),
        data
    );
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checksum_mismatch_is_rejected_and_nothing_is_published() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(300_000);
    let (base, _requests, handle) = start_upstream(data.clone(), false, true).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let summary = download_manifest(&api, &[remote(&data)], &options(dir.path()))
        .await
        .expect("summary");
    assert!(!summary.all_verified());
    let (_, error) = &summary.failures[0];
    assert!(error.contains("SHA-256"), "{error}");
    assert!(!dir.path().join("weights/model.bin").exists());
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn existing_target_with_matching_hash_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(250_000);
    let (base, requests, handle) = start_upstream(data.clone(), false, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let file = remote(&data);
    let target = dir.path().join(&file.path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, &data).unwrap();
    let summary = download_manifest(&api, &[file], &options(dir.path()))
        .await
        .expect("download");
    assert!(summary.all_verified());
    assert!(summary.files[0].skipped);
    assert!(requests.lock().unwrap().is_empty());
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn respects_the_jobs_concurrency_limit() {
    #[derive(Clone)]
    struct SlowState {
        data: Arc<Vec<u8>>,
        sha256: String,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    }

    async fn serve_slow(State(state): State<SlowState>, headers: HeaderMap) -> Response {
        let current = state.active.fetch_add(1, Ordering::SeqCst) + 1;
        state.max_active.fetch_max(current, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(15)).await;
        let len = state.data.len() as u64;
        let range = match parse_range(
            headers
                .get(header::RANGE)
                .and_then(|value| value.to_str().ok()),
            len,
        )
        .expect("range")
        {
            RangeOutcome::Partial(range) => range,
            RangeOutcome::Full => relay_protocol::ByteRange {
                start: 0,
                end: len - 1,
            },
        };
        let bytes = state.data[range.start as usize..=range.end as usize].to_vec();
        let response = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_RANGE, format_content_range(&range, len))
            .header(header::CONTENT_LENGTH, format!("{}", bytes.len()))
            .header(header::ETAG, quoted_etag(&state.sha256))
            .body(Body::from(bytes))
            .expect("response");
        state.active.fetch_sub(1, Ordering::SeqCst);
        response
    }

    let dir = tempfile::tempdir().unwrap();
    let data = payload(1_000_000);
    let sha256 = hex::encode(Sha256::digest(&data));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let state = SlowState {
        data: Arc::new(data.clone()),
        sha256,
        active,
        max_active: max_active.clone(),
    };
    let app = Router::new().fallback(serve_slow).with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let api = ApiClient::new(&base, Some(String::from("token")), 2).unwrap();
    let mut options = options(dir.path());
    options.jobs = 2;
    let summary = download_manifest(&api, &[remote(&data)], &options)
        .await
        .expect("download");
    assert!(summary.all_verified(), "{:?}", summary.failures);
    let observed = max_active.load(Ordering::SeqCst);
    assert!(
        observed <= 2,
        "observed {observed} concurrent range requests"
    );
    assert!(observed >= 1);
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_file_is_verified_without_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let (base, requests, handle) = start_upstream(Vec::new(), false, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let file = RemoteFile {
        file_id: String::from("f_9"),
        job_id: String::from("j_9"),
        manifest_id: String::from("m_9_test"),
        path: String::from("empty.bin"),
        size: 0,
        sha256: hex::encode(Sha256::digest([])),
    };
    let summary = download_manifest(&api, &[file], &options(dir.path()))
        .await
        .expect("download");
    assert!(summary.all_verified(), "{:?}", summary.failures);
    assert_eq!(
        std::fs::metadata(dir.path().join("empty.bin"))
            .unwrap()
            .len(),
        0
    );
    assert!(requests.lock().unwrap().is_empty());
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fresh_lock_blocks_until_force_lock() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(200_000);
    let (base, requests, handle) = start_upstream(data.clone(), false, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let file = remote(&data);
    let weights = dir.path().join("weights");
    std::fs::create_dir_all(&weights).unwrap();
    let lock = weights.join("model.bin.relay-part.lock");
    std::fs::write(&lock, "pid=1").unwrap();

    let summary = download_manifest(&api, std::slice::from_ref(&file), &options(dir.path()))
        .await
        .expect("summary");
    assert!(!summary.all_verified());
    assert!(summary.failures[0].1.contains("另一个下载进程"));
    assert!(requests.lock().unwrap().is_empty());
    assert!(!dir.path().join("weights/model.bin").exists());

    let mut forced = options(dir.path());
    forced.force_lock = true;
    let summary = download_manifest(&api, &[file], &forced)
        .await
        .expect("download");
    assert!(summary.all_verified(), "{:?}", summary.failures);
    assert_eq!(
        std::fs::read(dir.path().join("weights/model.bin")).unwrap(),
        data
    );
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn existing_target_with_different_content_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(250_000);
    let (base, _requests, handle) = start_upstream(data.clone(), false, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let file = remote(&data);
    let target = dir.path().join(&file.path);
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, b"different existing bytes").unwrap();
    let summary = download_manifest(&api, &[file], &options(dir.path()))
        .await
        .expect("summary");
    assert!(!summary.all_verified());
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"different existing bytes".to_vec()
    );
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn case_insensitive_existing_name_stops_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(100_000);
    let (base, requests, handle) = start_upstream(data.clone(), false, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let weights = dir.path().join("weights");
    std::fs::create_dir_all(&weights).unwrap();
    std::fs::write(weights.join("Model.bin"), b"occupied").unwrap();
    let error = download_manifest(&api, &[remote(&data)], &options(dir.path()))
        .await
        .expect_err("must reject the collision");
    let message = format!("{error:#}");
    assert!(message.contains("大小写"), "{message}");
    assert!(requests.lock().unwrap().is_empty());
    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn path_escape_is_rejected_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let data = payload(100_000);
    let (base, requests, handle) = start_upstream(data.clone(), false, false).await;
    let api = ApiClient::new(&base, Some(String::from("token")), 4).unwrap();
    let mut file = remote(&data);
    file.path = String::from("../escape.bin");
    let error = download_manifest(&api, &[file], &options(dir.path()))
        .await
        .expect_err("must reject escape");
    assert!(!format!("{error:#}").is_empty());
    assert!(requests.lock().unwrap().is_empty());
    handle.abort();
}
