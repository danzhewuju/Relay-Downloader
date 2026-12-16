//! End-to-end API tests: a local upstream source, the real fetcher, the SQLite
//! store and the authenticated range endpoint.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri, Version};
use axum::response::{IntoResponse, Response};
use axum::Router;
use chrono::Utc;
use futures_util::{stream, StreamExt};
use relay_server::auth;
use relay_server::config::test_config;
use reqwest::{Client, Method};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const USER: &str = "demo";
const PASSWORD: &str = "correct-horse-123";
const OTHER_USER: &str = "other";
const OTHER_PASSWORD: &str = "another-horse-456";

struct TestEnv {
    base: String,
    upstream_base: String,
    state: Arc<relay_server::AppState>,
    package_dir: std::path::PathBuf,
    user_id: i64,
    client: Client,
    relay_task: JoinHandle<()>,
    upstream_task: JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        self.relay_task.abort();
        self.upstream_task.abort();
    }
}

fn payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| ((index as u64 * 31 + seed as u64) % 251) as u8)
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn upstream_handler(State(files): State<Arc<HashMap<String, Bytes>>>, uri: Uri) -> Response {
    match files.get(uri.path()) {
        Some(data) => (StatusCode::OK, data.clone()).into_response(),
        None => (StatusCode::NOT_FOUND, "missing").into_response(),
    }
}

async fn setup() -> TestEnv {
    setup_with_upstream(
        Router::new()
            .fallback(upstream_handler)
            .with_state(Arc::new(HashMap::from([
                (
                    String::from("/weights/model.bin"),
                    Bytes::from(payload(1_500_000, 7)),
                ),
                (String::from("/config.json"), Bytes::from(payload(4096, 11))),
                (String::from("/empty.bin"), Bytes::new()),
            ]))),
    )
    .await
}

async fn setup_with_upstream(upstream_app: Router) -> TestEnv {
    let dir = tempfile::tempdir().expect("temp dir");
    let package_dir = dir.path().join("packages");
    let mut cfg = test_config(dir.path(), vec![String::from("127.0.0.1")]);
    cfg.package_dir = Some(package_dir.clone());
    let state = relay_server::build_state(cfg).await.expect("state");

    let upstream_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("upstream bind");
    let upstream_addr = upstream_listener.local_addr().expect("upstream addr");
    let upstream_task = tokio::spawn(async move {
        let _ = axum::serve(upstream_listener, upstream_app).await;
    });

    let relay_listener = TcpListener::bind("127.0.0.1:0").await.expect("relay bind");
    let relay_addr = relay_listener.local_addr().expect("relay addr");
    let relay_router = relay_server::app(state.clone());
    let relay_task = tokio::spawn(async move {
        let _ = axum::serve(
            relay_listener,
            relay_router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let hash = auth::hash_password(PASSWORD).expect("hash");
    let user_id = state
        .db
        .add_user(USER, &hash, Utc::now().timestamp())
        .expect("user");
    let other_hash = auth::hash_password(OTHER_PASSWORD).expect("hash");
    state
        .db
        .add_user(OTHER_USER, &other_hash, Utc::now().timestamp())
        .expect("user");

    TestEnv {
        base: format!("http://{relay_addr}"),
        upstream_base: format!("http://{upstream_addr}"),
        state,
        package_dir,
        user_id,
        client: Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("client"),
        relay_task,
        upstream_task,
        _dir: dir,
    }
}

async fn login(env: &TestEnv, username: &str, password: &str) -> Result<String, Value> {
    let response = env
        .client
        .post(format!("{}/v1/auth/login", env.base))
        .json(&json!({"username": username, "password": password}))
        .send()
        .await
        .expect("login request");
    let status = response.status();
    let body: Value = response.json().await.expect("login json");
    if status.is_success() {
        Ok(String::from(body["token"].as_str().expect("token")))
    } else {
        Err(body)
    }
}

async fn submit(
    env: &TestEnv,
    token: &str,
    manifest: &Value,
    idempotency_key: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = env
        .client
        .post(format!("{}/v1/jobs", env.base))
        .bearer_auth(token)
        .json(manifest);
    if let Some(key) = idempotency_key {
        request = request.header("idempotency-key", key);
    }
    let response = request.send().await.expect("submit request");
    let status = response.status();
    let body: Value = response.json().await.expect("submit json");
    (status, body)
}

async fn submit_file(env: &TestEnv, token: &str, path: &str) -> String {
    let manifest =
        json!({"files": [{"path": path, "url": format!("{}/{path}", env.upstream_base)}]});
    let (status, created) = submit(env, token, &manifest, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    created["job_id"].as_str().unwrap().to_owned()
}

async fn assert_job_action(
    env: &TestEnv,
    token: &str,
    id: &str,
    action: &str,
    expected: StatusCode,
) {
    let url = format!("{}/v1/jobs/{id}", env.base);
    let request = match action {
        "delete" => env.client.delete(url),
        _ => env.client.post(format!("{url}/{action}")),
    };
    let response = request.bearer_auth(token).send().await.unwrap();
    assert_eq!(response.status(), expected, "{action} {id}");
}

async fn job_status(env: &TestEnv, token: &str, job_id: &str) -> Value {
    env.client
        .get(format!("{}/v1/jobs/{job_id}", env.base))
        .bearer_auth(token)
        .send()
        .await
        .expect("job status request")
        .error_for_status()
        .expect("job status")
        .json()
        .await
        .expect("job status json")
}

async fn wait_for_job(
    env: &TestEnv,
    token: &str,
    job_id: &str,
    matches_status: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let body = job_status(env, token, job_id).await;
        if matches_status(&body) {
            return body;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job did not reach the expected status: {body}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_ready(env: &TestEnv, token: &str, job_id: &str) -> Value {
    wait_for_job(env, token, job_id, |body| {
        matches!(
            body["status"].as_str(),
            Some("ready" | "failed" | "partial" | "removed")
        )
    })
    .await
}

fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition did not become true in time"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_job_controls_skip_stale_entries_and_resume_once() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let upstream = Router::new().fallback(move |uri: Uri| {
        seen.lock().unwrap().push(uri.path().to_owned());
        async { "ok" }
    });
    let env = setup_with_upstream(upstream).await;
    let token = login(&env, USER, PASSWORD).await.unwrap();
    let other = login(&env, OTHER_USER, OTHER_PASSWORD).await.unwrap();

    // Hold every slot so the controls run before any upstream requests.
    let slots = &env.state.fetch_semaphore;
    let mut held = slots
        .try_acquire_many(env.state.cfg.max_jobs_in_flight as u32)
        .unwrap();
    let paused = submit_file(&env, &token, "paused").await;
    let canceled = submit_file(&env, &token, "canceled").await;
    let deleted = submit_file(&env, &token, "deleted").await;
    let missing = relay_protocol::job_id(999_999);
    for action in ["pause", "resume", "cancel", "delete"] {
        assert_job_action(&env, &other, &paused, action, StatusCode::NOT_FOUND).await;
        assert_job_action(&env, &token, &missing, action, StatusCode::NOT_FOUND).await;
    }
    assert_eq!(job_status(&env, &token, &paused).await["status"], "queued");
    assert_job_action(&env, &token, &paused, "delete", StatusCode::CONFLICT).await;
    for _ in 0..2 {
        assert_job_action(&env, &token, &paused, "pause", StatusCode::NO_CONTENT).await;
    }
    assert_job_action(&env, &token, &canceled, "cancel", StatusCode::NO_CONTENT).await;
    assert_job_action(&env, &token, &deleted, "pause", StatusCode::NO_CONTENT).await;
    assert_job_action(&env, &token, &deleted, "delete", StatusCode::NO_CONTENT).await;

    // With just one slot the last job can finish only after the earlier entries drain.
    let marker = submit_file(&env, &token, "marker").await;
    drop(held.split(1).unwrap());
    assert_eq!(wait_ready(&env, &token, &marker).await["status"], "ready");
    assert_eq!(*requests.lock().unwrap(), ["/marker"]);
    let job = job_status(&env, &token, &paused).await;
    assert_eq!(job["status"], "paused");
    assert_eq!(job["files"][0]["status"], "paused");
    assert_eq!(
        job_status(&env, &token, &canceled).await["status"],
        "canceled"
    );
    assert_eq!(
        job_status(&env, &token, &deleted).await["status"],
        "removed"
    );
    for action in ["pause", "resume", "cancel", "delete"] {
        assert_job_action(&env, &token, &marker, action, StatusCode::CONFLICT).await;
    }

    let gate = tokio::time::timeout(Duration::from_secs(5), slots.acquire())
        .await
        .expect("marker released its slot")
        .unwrap();
    tokio::join!(
        assert_job_action(&env, &token, &paused, "resume", StatusCode::NO_CONTENT),
        assert_job_action(&env, &token, &paused, "resume", StatusCode::NO_CONTENT),
    );
    assert_eq!(job_status(&env, &token, &paused).await["status"], "queued");
    drop(gate);
    assert_eq!(wait_ready(&env, &token, &paused).await["status"], "ready");
    assert_eq!(*requests.lock().unwrap(), ["/marker", "/paused"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_releases_completed_blobs_and_keeps_history_until_deleted() {
    let upstream = Router::new().fallback(|uri: Uri| async move {
        if uri.path() == "/second" {
            std::future::pending::<()>().await;
        }
        "first"
    });
    let env = setup_with_upstream(upstream).await;
    let token = login(&env, USER, PASSWORD).await.unwrap();
    let manifest = json!({"files": [
        {"path": "first", "url": format!("{}/first", env.upstream_base)},
        {"path": "second", "url": format!("{}/second", env.upstream_base)}
    ]});
    let (status, created) = submit(&env, &token, &manifest, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let id = created["job_id"].as_str().unwrap();
    let job = wait_for_job(&env, &token, id, |job| {
        job["files"][1]["status"] == "fetching"
    })
    .await;
    assert_eq!(job["files"][0]["status"], "done");
    let db = &env.state.db;
    let first = db
        .get_job_file(relay_protocol::parse_job_id(id).unwrap(), "first")
        .unwrap()
        .unwrap();
    let blob = first.blob_id.unwrap();
    assert_job_action(&env, &token, id, "pause", StatusCode::NO_CONTENT).await;
    assert_eq!(db.blob_ref_count(blob).unwrap(), 1);
    for _ in 0..2 {
        assert_job_action(&env, &token, id, "cancel", StatusCode::NO_CONTENT).await;
    }
    assert_eq!(db.blob_ref_count(blob).unwrap(), 0);
    for action in ["pause", "resume"] {
        assert_job_action(&env, &token, id, action, StatusCode::CONFLICT).await;
    }
    let job = job_status(&env, &token, id).await;
    assert_eq!(job["status"], "canceled");
    assert_eq!(job["files"][0]["status"], "canceled");
    assert_eq!(job["files"][1]["status"], "canceled");
    assert!(job["manifest_id"].is_null());

    let list = || {
        env.client
            .get(format!("{}/v1/jobs", env.base))
            .bearer_auth(&token)
    };
    let page: relay_protocol::JobListResponse = list().send().await.unwrap().json().await.unwrap();
    assert_eq!(page.jobs.len(), 1);
    assert_eq!(page.jobs[0].job_id, id);
    assert_eq!(page.jobs[0].status, relay_protocol::JobState::Canceled);
    for _ in 0..2 {
        assert_job_action(&env, &token, id, "delete", StatusCode::NO_CONTENT).await;
    }
    let page: relay_protocol::JobListResponse = list().send().await.unwrap().json().await.unwrap();
    assert!(page.jobs.is_empty());
    assert_job_action(&env, &token, id, "resume", StatusCode::CONFLICT).await;
}

// The first GET never finishes. A control must interrupt a blocked network read
// and persist the writer's exact offset, even before the first progress tick.
fn stalled_prefix() -> Response {
    let first = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"abc"))]);
    Response::builder()
        .header(header::ETAG, "\"v1\"")
        .header(header::CONTENT_LENGTH, 6)
        .body(Body::from_stream(first.chain(stream::pending())))
        .unwrap()
}

async fn wait_for_prefix(env: &TestEnv, id: &str) -> std::path::PathBuf {
    let path = env
        .state
        .storage
        .partial_path(relay_protocol::parse_job_id(id).unwrap());
    wait_until(|| path.metadata().is_ok_and(|m| m.len() == 3)).await;
    path
}

#[tokio::test]
async fn resume_uses_checked_prefix_and_never_mixes_revisions() {
    let requests = Arc::new(Mutex::new(HashMap::<String, Vec<HeaderMap>>::new()));
    let seen = requests.clone();
    let upstream = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let mut seen = seen.lock().unwrap();
        let history = seen.entry(uri.path().to_owned()).or_default();
        let range = headers.contains_key(header::RANGE);
        history.push(headers);
        let response = if history.len() == 1 {
            stalled_prefix()
        } else if range && uri.path() != "/ignored" {
            let tag = if uri.path() == "/changed" {
                "\"v2\""
            } else {
                "\"v1\""
            };
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::ETAG, tag)
                .header(header::CONTENT_RANGE, "bytes 3-5/6")
                .body(Body::from("def"))
                .unwrap()
        } else {
            Body::from("UVWXYZ").into_response()
        };
        async move { response }
    });
    let env = setup_with_upstream(upstream).await;
    let token = login(&env, USER, PASSWORD).await.unwrap();
    for name in ["resume", "changed", "corrupt", "ignored"] {
        let id = submit_file(&env, &token, name).await;
        let numeric = relay_protocol::parse_job_id(&id).unwrap();
        let path = wait_for_prefix(&env, &id).await;
        let usage = env.state.cache_usage().unwrap();
        assert_job_action(&env, &token, &id, "pause", StatusCode::NO_CONTENT).await;
        assert_eq!(env.state.cache_usage().unwrap(), usage + 3);
        let db = &env.state.db;
        let checkpoints = db.checkpoint_jobs().unwrap();
        assert!(checkpoints.contains(&numeric));
        env.state
            .storage
            .cleanup_tmp(Duration::ZERO, &checkpoints)
            .unwrap();
        assert!(db.recover_jobs(Utc::now().timestamp()).unwrap().is_empty());
        let paused = job_status(&env, &token, &id).await;
        assert_eq!(paused["status"], "paused");
        assert_eq!(paused["bytes_done"], 3);
        assert_eq!(paused["bytes_total"], 6);
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");
        if name == "corrupt" {
            std::fs::write(&path, b"xxx").unwrap();
        }
        assert_job_action(&env, &token, &id, "resume", StatusCode::NO_CONTENT).await;
        let done = wait_ready(&env, &token, &id).await;
        assert_eq!(done["status"], "ready", "{done}");
        let file = db.get_job_files(numeric).unwrap().remove(0);
        let expected = if name == "resume" {
            b"abcdef"
        } else {
            b"UVWXYZ"
        };
        assert_eq!(file.sha256.unwrap(), sha256_hex(expected));
        assert!(!path.exists() && db.checkpoint_jobs().unwrap().is_empty());
        let history = &requests.lock().unwrap()[&format!("/{name}")];
        assert_eq!(history.len(), if name == "changed" { 3 } else { 2 });
        if name != "corrupt" {
            assert_eq!(history[1][header::RANGE], "bytes=3-5");
            assert_eq!(history[1][header::IF_RANGE], "\"v1\"");
        }
        if matches!(name, "changed" | "corrupt") {
            assert!(!history.last().unwrap().contains_key(header::RANGE));
        }
    }
}

#[tokio::test]
async fn unvalidated_source_restarts_only_the_incomplete_file() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let upstream = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        assert!(!headers.contains_key(header::RANGE));
        let mut paths = seen.lock().unwrap();
        paths.push(uri.path().to_owned());
        let response = if paths.len() == 2 {
            let mut response = stalled_prefix();
            response.headers_mut().remove(header::ETAG);
            response
        } else {
            Body::from("complete").into_response()
        };
        async move { response }
    });
    let env = setup_with_upstream(upstream).await;
    let token = login(&env, USER, PASSWORD).await.unwrap();
    let manifest = json!({"files": [
        {"path": "one", "url": format!("{}/one", env.upstream_base)},
        {"path": "two", "url": format!("{}/two", env.upstream_base)}
    ]});
    let (_, created) = submit(&env, &token, &manifest, None).await;
    let id = created["job_id"].as_str().unwrap();
    let path = wait_for_prefix(&env, id).await;
    assert_job_action(&env, &token, id, "pause", StatusCode::NO_CONTENT).await;
    let paused = job_status(&env, &token, id).await;
    assert_eq!(paused["bytes_done"], 8);
    assert_eq!(paused["files"][1]["bytes_done"], 0);
    assert!(!path.exists());
    assert_job_action(&env, &token, id, "resume", StatusCode::NO_CONTENT).await;
    assert_eq!(wait_ready(&env, &token, id).await["status"], "ready");
    assert_eq!(*requests.lock().unwrap(), ["/one", "/two", "/two"]);
}

#[tokio::test]
async fn cancellation_and_paused_deletion_reclaim_parts_without_waiting_for_origin() {
    let upstream = Router::new().fallback(|| async { stalled_prefix() });
    let env = setup_with_upstream(upstream).await;
    let token = login(&env, USER, PASSWORD).await.unwrap();
    let other = login(&env, OTHER_USER, OTHER_PASSWORD).await.unwrap();
    for action in ["cancel", "delete"] {
        let id = submit_file(&env, &token, action).await;
        let path = wait_for_prefix(&env, &id).await;
        assert_job_action(&env, &other, &id, "cancel", StatusCode::NOT_FOUND).await;
        assert_eq!(job_status(&env, &token, &id).await["status"], "fetching");
        if action == "delete" {
            assert_job_action(&env, &token, &id, "pause", StatusCode::NO_CONTENT).await;
            assert!(path.exists());
        }
        assert_job_action(&env, &token, &id, action, StatusCode::NO_CONTENT).await;
        assert!(!path.exists());
        assert_eq!(env.state.cache_usage().unwrap(), 0);
        assert!(env
            .state
            .db
            .recover_jobs(Utc::now().timestamp())
            .unwrap()
            .is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_list_is_account_scoped_and_pages_newest_first() {
    let env = setup().await;
    let token = login(&env, USER, PASSWORD).await.unwrap();
    let other_token = login(&env, OTHER_USER, OTHER_PASSWORD).await.unwrap();
    let endpoint = format!("{}/v1/jobs", env.base);

    assert_eq!(
        env.client.get(&endpoint).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let list = |token: &str| env.client.get(&endpoint).bearer_auth(token);
    let empty: relay_protocol::JobListResponse = list(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(empty.jobs.is_empty());
    assert!(empty.next_cursor.is_none());

    let valid = json!({"files": [
        {"path": "模型/config.json", "url": format!("{}/config.json", env.upstream_base)},
        {"path": "模型/empty.bin", "url": format!("{}/empty.bin", env.upstream_base)}
    ]});
    let missing = json!({"files": [
        {"path": "missing.bin", "url": format!("{}/missing.bin", env.upstream_base)}
    ]});
    let (code, oldest) = submit(&env, &token, &valid, None).await;
    assert_eq!(code, StatusCode::ACCEPTED);
    let (code, foreign) = submit(&env, &other_token, &valid, None).await;
    assert_eq!(code, StatusCode::ACCEPTED);
    let (code, newest) = submit(&env, &token, &missing, None).await;
    assert_eq!(code, StatusCode::ACCEPTED);
    let oldest = oldest["job_id"].as_str().unwrap();
    let foreign = foreign["job_id"].as_str().unwrap();
    let newest = newest["job_id"].as_str().unwrap();
    assert_eq!(wait_ready(&env, &token, oldest).await["status"], "ready");
    assert_eq!(wait_ready(&env, &token, newest).await["status"], "failed");

    let first: relay_protocol::JobListResponse = list(&token)
        .query(&[("limit", 1)])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first.jobs.len(), 1);
    assert_eq!(first.jobs[0].job_id, newest);
    assert_eq!(first.jobs[0].status, relay_protocol::JobState::Failed);
    assert_eq!(first.jobs[0].bytes_total, None);

    let cursor = first.next_cursor.unwrap();
    // A newly submitted job must not shift the next page or repeat an item.
    assert_eq!(
        submit(&env, &token, &missing, None).await.0,
        StatusCode::ACCEPTED
    );
    let second: relay_protocol::JobListResponse = list(&token)
        .query(&[("limit", "1"), ("cursor", cursor.as_str())])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(second.next_cursor.is_none());
    assert_eq!(second.jobs.len(), 1);
    let job = &second.jobs[0];
    assert_eq!(job.job_id, oldest);
    assert_eq!(job.status, relay_protocol::JobState::Ready);
    assert_eq!(job.first_path.as_deref(), Some("模型/config.json"));
    assert_eq!(job.file_count, 2);
    assert_eq!(job.bytes_done, 4096);
    assert_eq!(job.bytes_total, Some(4096));

    let other: relay_protocol::JobListResponse = list(&other_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(other.jobs.len(), 1);
    assert_eq!(other.jobs[0].job_id, foreign);
    let invalid = list(&token)
        .query(&[("cursor", "f_1")])
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&invalid.json().await.unwrap()), "invalid_cursor");

    let remove = |id: &str, token: &str| {
        env.client
            .delete(format!("{endpoint}/{id}"))
            .bearer_auth(token)
    };
    assert_eq!(
        remove(newest, &other_token).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        remove(oldest, &token).send().await.unwrap().status(),
        StatusCode::CONFLICT
    );
    for _ in 0..2 {
        assert_eq!(
            remove(newest, &token).send().await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
    }
    // The deleted job between the newest and oldest must not consume a page slot.
    let page: relay_protocol::JobListResponse = list(&token)
        .query(&[("limit", 2)])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.jobs.len(), 2);
    assert_eq!(page.jobs[1].job_id, oldest);
    assert!(page.next_cursor.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_cache_download_delete_flow() {
    let env = setup().await;
    let token = login(&env, USER, PASSWORD).await.expect("login");
    let other_token = login(&env, OTHER_USER, OTHER_PASSWORD)
        .await
        .expect("other login");
    assert!(login(&env, USER, "wrong-password").await.is_err());

    let config_bytes = payload(4096, 11);
    let manifest = json!({
        "files": [
            {
                "path": "weights/model.bin",
                "url": format!("{}/weights/model.bin", env.upstream_base)
            },
            {
                "path": "config.json",
                "url": format!("{}/config.json", env.upstream_base),
                "sha256": sha256_hex(&config_bytes)
            },
            {
                "path": "中文 目录/空文件.bin",
                "url": format!("{}/empty.bin", env.upstream_base)
            }
        ]
    });

    let (status, created) = submit(&env, &token, &manifest, Some("flow-key-0001")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let job_id = String::from(created["job_id"].as_str().expect("job id"));
    assert_eq!(created["status"], "queued");

    let job = wait_ready(&env, &token, &job_id).await;
    assert_eq!(job["status"], "ready", "{job}");
    assert_eq!(job["bytes_total"].as_u64(), Some(1_500_000 + 4096));

    // The optional package view is populated after the API reports `ready`.
    // Wait for the files, including creation of the user and job directories.
    let job_package_dir = env
        .package_dir
        .join(format!("{}_{USER}", env.user_id))
        .join(&job_id);
    let packaged_model = job_package_dir.join("weights/model.bin");
    let packaged_config = job_package_dir.join("config.json");
    let packaged_empty = job_package_dir.join("中文 目录/空文件.bin");
    wait_until(|| {
        packaged_model.is_file() && packaged_config.is_file() && packaged_empty.is_file()
    })
    .await;
    assert_eq!(
        std::fs::read(&packaged_model).expect("packaged model"),
        payload(1_500_000, 7)
    );

    let response = env
        .client
        .get(format!("{}/v1/jobs/{job_id}/manifest", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("manifest");
    assert_eq!(response.status(), StatusCode::OK);
    let manifest_response: Value = response.json().await.expect("manifest json");
    assert_eq!(
        manifest_response["files"].as_array().expect("files").len(),
        3
    );
    let files = manifest_response["files"].as_array().expect("files");
    let model = files
        .iter()
        .find(|file| file["path"] == "weights/model.bin")
        .expect("model file");
    let model_id = String::from(model["file_id"].as_str().expect("file id"));
    let model_sha = String::from(model["sha256"].as_str().expect("sha"));
    assert_eq!(model["size"].as_u64(), Some(1_500_000));
    assert_eq!(model_sha, sha256_hex(&payload(1_500_000, 7)));

    // HEAD: strong ETag + range advertisement, no body.
    let head = env
        .client
        .head(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("head");
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers()["accept-ranges"], "bytes");
    assert_eq!(head.headers()["content-length"], "1500000");
    assert_eq!(head.headers()["etag"], format!("\"{model_sha}\"").as_str());

    // Single range.
    let response = env
        .client
        .get(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&token)
        .header("range", "bytes=0-3999999")
        .send()
        .await
        .expect("range");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers()["content-range"],
        "bytes 0-1499999/1500000"
    );
    assert_eq!(response.headers()["content-length"], "1500000");
    let body = response.bytes().await.expect("range body");
    assert_eq!(body.len(), 1_500_000);
    assert_eq!(sha256_hex(&body), model_sha);

    // A middle range matches the source bytes exactly.
    let expected = payload(1_500_000, 7);
    let response = env
        .client
        .get(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&token)
        .header("range", "bytes=1000-1999")
        .send()
        .await
        .expect("middle range");
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers()["content-range"],
        "bytes 1000-1999/1500000"
    );
    let body = response.bytes().await.expect("middle range body");
    assert_eq!(&body[..], &expected[1000..2000]);

    // Full representation (no Range): 200, strong ETag, exact bytes.
    let response = env
        .client
        .get(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("full file");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["etag"],
        format!("\"{model_sha}\"").as_str()
    );
    assert_eq!(response.headers()["content-length"], "1500000");
    let body = response.bytes().await.expect("full body");
    assert_eq!(sha256_hex(&body), model_sha);

    // Unsatisfiable range.
    let response = env
        .client
        .get(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&token)
        .header("range", "bytes=999999999-")
        .send()
        .await
        .expect("unsat range");
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(response.headers()["content-range"], "bytes */1500000");
    let body: Value = response.json().await.expect("unsat json");
    assert_eq!(error_code(&body), "range_not_satisfiable");

    // Authentication and ownership.
    let response = env
        .client
        .get(format!("{}/v1/files/{model_id}", env.base))
        .send()
        .await
        .expect("anonymous");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = env
        .client
        .get(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&other_token)
        .send()
        .await
        .expect("foreign file");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = env
        .client
        .delete(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&other_token)
        .send()
        .await
        .expect("foreign delete");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // List starts with all three files.
    let response = env
        .client
        .get(format!("{}/v1/files", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("list");
    let listing: Value = response.json().await.expect("list json");
    assert_eq!(listing["files"].as_array().expect("files").len(), 3);

    // Delete one file: immediate hide, partial manifest, others still usable.
    let response = env
        .client
        .delete(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("delete");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = env
        .client
        .delete(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("repeat delete");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = env
        .client
        .get(format!("{}/v1/files/{model_id}", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("deleted file");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    wait_until(|| !packaged_model.exists()).await;

    let response = env
        .client
        .get(format!("{}/v1/jobs/{job_id}", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("partial job");
    let job: Value = response.json().await.expect("partial job json");
    assert_eq!(job["status"], "partial");
    assert_eq!(job["files"].as_array().unwrap().len(), 2);
    assert_eq!(job["bytes_total"], 4096);
    assert_eq!(job["bytes_done"], 4096);
    let list_jobs = || {
        env.client
            .get(format!("{}/v1/jobs", env.base))
            .bearer_auth(&token)
    };
    let page: relay_protocol::JobListResponse =
        list_jobs().send().await.unwrap().json().await.unwrap();
    assert_eq!(page.jobs.len(), 1);
    assert_eq!(page.jobs[0].first_path.as_deref(), Some("config.json"));
    assert_eq!(page.jobs[0].file_count, 2);
    assert_eq!(page.jobs[0].bytes_total, Some(4096));
    assert_eq!(page.jobs[0].bytes_done, 4096);
    assert_eq!(
        env.client
            .delete(format!("{}/v1/jobs/{job_id}", env.base))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let response = env
        .client
        .get(format!("{}/v1/jobs/{job_id}/manifest", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("partial manifest");
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = response.json().await.expect("partial manifest json");
    assert_eq!(error_code(&body), "job_partial");

    let config = files
        .iter()
        .find(|file| file["path"] == "config.json")
        .expect("config file");
    let config_id = String::from(config["file_id"].as_str().expect("config id"));
    let meta = env
        .client
        .get(format!("{}/v1/files/{config_id}/meta", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("partial meta");
    assert_eq!(meta.status(), StatusCode::OK);
    let meta: Value = meta.json().await.expect("meta json");
    assert_eq!(meta["job_id"], job_id);
    assert_eq!(meta["path"], "config.json");
    assert_eq!(meta["size"].as_u64(), Some(4096));

    let response = env
        .client
        .get(format!("{}/v1/files/{config_id}", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("remaining file");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.bytes().await.expect("config body");
    assert_eq!(&body[..], &config_bytes[..]);

    // Delete the remaining two files: the job is removed and its manifest is gone.
    for file in files {
        let id = file["file_id"].as_str().expect("file id");
        let response = env
            .client
            .delete(format!("{}/v1/files/{id}", env.base))
            .bearer_auth(&token)
            .send()
            .await
            .expect("delete remaining");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    wait_until(|| !job_package_dir.exists()).await;
    let page: relay_protocol::JobListResponse =
        list_jobs().send().await.unwrap().json().await.unwrap();
    assert!(page.jobs.is_empty());
    assert!(page.next_cursor.is_none());
    let removed = wait_ready(&env, &token, &job_id).await;
    assert_eq!(removed["status"], "removed");
    assert_eq!(removed["files"], json!([]));
    assert_eq!(removed["bytes_total"], 0);
    let response = env
        .client
        .get(format!("{}/v1/jobs/{job_id}/manifest", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("removed manifest");
    assert_eq!(response.status(), StatusCode::GONE);
    let body: Value = response.json().await.expect("removed manifest json");
    assert_eq!(error_code(&body), "job_removed");

    // Logout invalidates the session without touching the other account.
    let response = env
        .client
        .post(format!("{}/v1/auth/logout", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("logout");
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let response = env
        .client
        .get(format!("{}/v1/files", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("after logout");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.expect("logout json");
    assert_eq!(error_code(&body), "session_expired");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idempotency_pagination_and_filters() {
    let env = setup().await;
    let token = login(&env, USER, PASSWORD).await.expect("login");
    let manifest = json!({
        "files": [
            {
                "path": "weights/model.bin",
                "url": format!("{}/weights/model.bin", env.upstream_base),
                "sha256": sha256_hex(&payload(1_500_000, 7))
            },
            {
                "path": "config.json",
                "url": format!("{}/config.json", env.upstream_base),
                "sha256": sha256_hex(&payload(4096, 11))
            }
        ]
    });

    let (first_status, first) = submit(&env, &token, &manifest, Some("idem-key-0001")).await;
    assert_eq!(first_status, StatusCode::ACCEPTED);
    let first_id = String::from(first["job_id"].as_str().expect("job id"));
    let (second_status, second) = submit(&env, &token, &manifest, Some("idem-key-0001")).await;
    assert_eq!(second_status, StatusCode::ACCEPTED);
    assert_eq!(second["job_id"], first_id);

    let conflicting = json!({
        "files": [
            {
                "path": "other.bin",
                "url": format!("{}/config.json", env.upstream_base)
            }
        ]
    });
    let (status, body) = submit(&env, &token, &conflicting, Some("idem-key-0001")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(error_code(&body), "idempotency_conflict");

    let job = wait_ready(&env, &token, &first_id).await;
    assert_eq!(job["status"], "ready", "{job}");

    // Pagination: limit=1 yields two stable pages.
    let response = env
        .client
        .get(format!("{}/v1/files", env.base))
        .bearer_auth(&token)
        .query(&[("limit", "1")])
        .send()
        .await
        .expect("page one");
    let page: Value = response.json().await.expect("page json");
    assert_eq!(page["files"].as_array().expect("files").len(), 1);
    let cursor = String::from(page["next_cursor"].as_str().expect("cursor"));
    let response = env
        .client
        .get(format!("{}/v1/files", env.base))
        .bearer_auth(&token)
        .query(&[("limit", "1"), ("cursor", cursor.as_str())])
        .send()
        .await
        .expect("page two");
    let page: Value = response.json().await.expect("page json");
    assert_eq!(page["files"].as_array().expect("files").len(), 1);
    assert!(page["next_cursor"].is_null());

    let response = env
        .client
        .get(format!("{}/v1/files", env.base))
        .bearer_auth(&token)
        .query(&[("q", "model")])
        .send()
        .await
        .expect("filtered");
    let filtered: Value = response.json().await.expect("filtered json");
    assert_eq!(filtered["files"].as_array().expect("files").len(), 1);

    let response = env
        .client
        .get(format!("{}/v1/files", env.base))
        .bearer_auth(&token)
        .query(&[("q", "does-not-exist")])
        .send()
        .await
        .expect("empty filter");
    let empty: Value = response.json().await.expect("empty json");
    assert!(empty["files"].as_array().expect("files").is_empty());

    let response = env
        .client
        .get(format!("{}/v1/files", env.base))
        .bearer_auth(&token)
        .query(&[("cursor", "not-a-cursor")])
        .send()
        .await
        .expect("bad cursor");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // A wrong password never reveals whether the account exists.
    let missing_user = login(&env, "no-such-user", "whatever-password")
        .await
        .expect_err("must fail");
    assert_eq!(error_code(&missing_user), "invalid_credentials");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_reports_known_lengths_before_publishing() {
    check_fetching_lengths(true).await;
    check_fetching_lengths(false).await;
}

async fn check_fetching_lengths(last_has_length: bool) {
    let (release_known, known_gate) = oneshot::channel();
    let (release_last, last_gate) = oneshot::channel();
    let known_gate = Arc::new(Mutex::new(Some(known_gate)));
    let last_gate = Arc::new(Mutex::new(Some(last_gate)));
    let upstream = Router::new().fallback(move |version: Version, uri: Uri| {
        let known_gate = known_gate.clone();
        let last_gate = last_gate.clone();
        async move {
            assert_eq!(version, Version::HTTP_11);
            let is_first = uri.path() == "/first";
            let gate = if is_first { known_gate } else { last_gate };
            let gate = gate.lock().unwrap().take().expect("one request per file");
            let first = futures_util::stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"a"))]);
            let rest = futures_util::stream::once(async move {
                gate.await.expect("release upstream body");
                Ok(Bytes::from_static(b"bc"))
            });
            use futures_util::StreamExt;
            let mut response = Body::from_stream(first.chain(rest)).into_response();
            if is_first || last_has_length {
                response
                    .headers_mut()
                    .insert(header::CONTENT_LENGTH, HeaderValue::from_static("3"));
            }
            response
        }
    });
    let env = setup_with_upstream(upstream).await;
    let token = login(&env, USER, PASSWORD).await.expect("login");
    let manifest = json!({
        "files": [
            {"path": "a.bin", "url": format!("{}/first", env.upstream_base)},
            {"path": "b.bin", "url": format!("{}/last", env.upstream_base)}
        ]
    });
    let (status, created) = submit(&env, &token, &manifest, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let job_id = created["job_id"].as_str().expect("job id");

    let job = wait_for_job(&env, &token, job_id, |body| {
        body["files"][0]["size"].as_u64() == Some(3)
    })
    .await;
    assert_eq!(job["status"], "fetching");
    assert_eq!(job["files"][0]["status"], "fetching");
    assert_eq!(job["files"][1]["status"], "pending");
    assert!(job["bytes_total"].is_null(), "{job}");
    release_known.send(()).expect("release known response");

    let last_size = last_has_length.then_some(3);
    let job = wait_for_job(&env, &token, job_id, |body| {
        body["files"][1]["status"] == "fetching" && body["files"][1]["size"].as_u64() == last_size
    })
    .await;
    assert_eq!(job["status"], "fetching");
    assert_eq!(job["files"][0]["status"], "done");
    assert_eq!(job["bytes_total"].as_u64(), last_has_length.then_some(6));
    let list: relay_protocol::JobListResponse = env
        .client
        .get(format!("{}/v1/jobs", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.jobs.len(), 1);
    assert_eq!(list.jobs[0].job_id, job_id);
    assert_eq!(list.jobs[0].status, relay_protocol::JobState::Fetching);
    assert_eq!(list.jobs[0].bytes_done, 3);
    assert_eq!(list.jobs[0].bytes_total, last_has_length.then_some(6));
    release_last.send(()).expect("release last response");

    let job = wait_ready(&env, &token, job_id).await;
    assert_eq!(job["status"], "ready", "{job}");
    assert_eq!(job["files"][1]["size"].as_u64(), Some(3));
    assert_eq!(job["bytes_total"].as_u64(), Some(6));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_source_fails_the_job_with_an_actionable_error() {
    let env = setup().await;
    let token = login(&env, USER, PASSWORD).await.expect("login");
    let manifest = json!({
        "files": [{
            "path": "missing.bin",
            "url": format!("{}/no-such-file.bin", env.upstream_base)
        }]
    });
    let (status, created) = submit(&env, &token, &manifest, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let job_id = String::from(created["job_id"].as_str().expect("job id"));
    let job = wait_ready(&env, &token, &job_id).await;
    assert_eq!(job["status"], "failed", "{job}");
    assert!(
        job["error"]
            .as_str()
            .unwrap_or_default()
            .contains("不存在或已失效"),
        "{job}"
    );
    let response = env
        .client
        .get(format!("{}/v1/jobs/{job_id}/manifest", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("failed manifest");
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = response.json().await.expect("manifest error");
    assert_eq!(error_code(&body), "job_failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manifest_rejects_path_escape_and_unauthorized_source() {
    let env = setup().await;
    let token = login(&env, USER, PASSWORD).await.expect("login");

    let escape = json!({
        "files": [{"path": "../escape.bin", "url": format!("{}/config.json", env.upstream_base)}]
    });
    let (status, body) = submit(&env, &token, &escape, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&body), "invalid_manifest");

    let disallowed = json!({
        "files": [{"path": "a.bin", "url": "https://not-allowed.example/a.bin"}]
    });
    let (status, body) = submit(&env, &token, &disallowed, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_code(&body), "source_not_allowed");

    // Unknown / foreign jobs are indistinguishable from missing ones.
    let response = env
        .client
        .get(format!("{}/v1/jobs/j_999999", env.base))
        .bearer_auth(&token)
        .send()
        .await
        .expect("unknown job");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let method_check = env
        .client
        .request(Method::POST, format!("{}/v1/jobs", env.base))
        .bearer_auth(&token)
        .body("{}")
        .send()
        .await
        .expect("bad body");
    assert_eq!(method_check.status(), StatusCode::BAD_REQUEST);
}
