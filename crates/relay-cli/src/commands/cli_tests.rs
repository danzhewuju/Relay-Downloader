use super::*;
use std::sync::{Arc, Mutex};

use axum::http::{Method, Uri};
use axum::{Json, Router};
use serde_json::{json, Value};

#[test]
fn explicit_path_skips_url_filename_inference_but_still_validates_paths() {
    for source in [
        "https://example.org/download/?id=42",
        "https://example.org/%FF",
    ] {
        assert!(build_url_manifest(source, None).is_err());
        let manifest = build_url_manifest(source, Some("模型/weights.gguf")).unwrap();
        assert_eq!(manifest.files[0].path, "模型/weights.gguf");
        assert_eq!(manifest.files[0].url, source);
        for invalid in ["", "/file", "../escape", "folder/"] {
            assert!(build_url_manifest(source, Some(invalid)).is_err());
        }
    }
    let manifest = build_manifest("https://example.org/a%20b.bin?id=42", false).unwrap();
    assert_eq!(manifest.files[0].path, "a b.bin");
}

// A finite script catches unexpected extra polls, downloads, and pagination loops.
async fn scripted_api(responses: Vec<Value>) -> (ApiClient, Arc<Mutex<Vec<String>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let responses = Arc::new(responses);
    let app = Router::new().fallback(move |method: Method, uri: Uri| {
        let mut log = log.lock().unwrap();
        let body = responses.get(log.len()).cloned().unwrap_or(Value::Null);
        log.push(format!("{method} {uri}"));
        async move { Json(body) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (ApiClient::new(&base, None, 1).unwrap(), requests)
}

fn job_state(status: &str) -> Value {
    json!({
        "job_id": "j_1", "status": status, "bytes_done": 0, "bytes_total": 0,
        "files": [{"path": "a.bin", "size": 0, "bytes_done": 0, "status": "done"}],
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
    })
}

#[tokio::test]
async fn partial_job_finds_files_beyond_twenty_pages() {
    let mut pages: Vec<_> = (1..=20)
        .map(|n| json!({"files": [], "next_cursor": n.to_string()}))
        .collect();
    pages.push(json!({"files": [
        {"file_id":"f_2", "job_id":"j_2", "path":"other.bin", "size":1, "cached_at":"2026-01-01T00:00:00Z"},
        {"file_id":"f_1", "job_id":"j_1", "path":"match.bin", "size":1, "cached_at":"2026-01-01T00:00:00Z"}
    ]}));
    let (api, log) = scripted_api(pages).await;
    assert_eq!(list_remaining_files(&api, "j_1").await.unwrap(), ["f_1"]);
    assert_eq!(log.lock().unwrap().len(), 21);
}

#[tokio::test]
async fn pull_wait_polls_until_ready_without_starting_a_download() {
    let (api, requests) = scripted_api(vec![
        json!({"job_id": "j_1", "status": "queued"}),
        job_state("verifying"),
        job_state("ready"),
    ])
    .await;
    let manifest = build_manifest("https://example.org/a.bin", false).unwrap();
    submit_pull(&api, &manifest, true).await.unwrap();
    assert_eq!(
        *requests.lock().unwrap(),
        ["POST /v1/jobs", "GET /v1/jobs/j_1", "GET /v1/jobs/j_1"]
    );
}

#[tokio::test]
async fn status_polls_only_with_watch_and_signals_terminal_failure() {
    let mut failed = job_state("failed");
    failed["error"] = json!("取件失败");
    let (api, requests) = scripted_api(vec![
        job_state("queued"),
        job_state("fetching"),
        failed.clone(),
        failed,
        job_state("removed"),
        job_state("ready"),
    ])
    .await;
    assert_eq!(show_status(&api, "j_1", false).await.unwrap(), 0);
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(show_status(&api, "j_1", true).await.unwrap(), 1);
    assert_eq!(requests.lock().unwrap().len(), 3);
    assert_eq!(show_status(&api, "j_1", false).await.unwrap(), 0);
    assert_eq!(show_status(&api, "j_1", true).await.unwrap(), 1);
    assert_eq!(show_status(&api, "j_1", true).await.unwrap(), 0);
    assert_eq!(requests.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn jobs_only_follows_cursors_with_all_and_stops_on_repetition() {
    let first = json!({"jobs": [{
        "job_id": "j_2", "status": "queued", "first_path": "b.bin", "file_count": 1,
        "bytes_done": 0, "created_at": "2026-01-01T00:00:00Z"
    }], "next_cursor": "j_2"});
    let (api, requests) =
        scripted_api(vec![first.clone(), first.clone(), json!({"jobs": []})]).await;
    list_job_pages(&api, 1, false).await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
    list_job_pages(&api, 1, true).await.unwrap();
    assert_eq!(
        *requests.lock().unwrap(),
        [
            "GET /v1/jobs?limit=1",
            "GET /v1/jobs?limit=1",
            "GET /v1/jobs?limit=1&cursor=j_2"
        ]
    );

    let (api, requests) = scripted_api(vec![first.clone(), first]).await;
    assert!(list_job_pages(&api, 1, true).await.is_err());
    assert_eq!(requests.lock().unwrap().len(), 2);
}
