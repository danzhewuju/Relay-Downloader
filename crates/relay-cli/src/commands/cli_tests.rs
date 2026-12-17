use super::*;
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, Method, Uri};
use axum::response::IntoResponse;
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
    let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
        let mut log = log.lock().unwrap();
        let body = responses.get(log.len()).cloned();
        log.push(format!("{method} {uri}"));
        async move {
            if !headers
                .get("authorization")
                .is_some_and(|value| value == "Bearer test-token")
            {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            match body {
                Some(Value::Null) => StatusCode::NO_CONTENT.into_response(),
                Some(body) if body["error"]["code"] == "not_found" => {
                    (StatusCode::NOT_FOUND, Json(body)).into_response()
                }
                Some(body) if body.get("error").is_some_and(Value::is_object) => {
                    (StatusCode::CONFLICT, Json(body)).into_response()
                }
                Some(body) => Json(body).into_response(),
                None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        ApiClient::new(&base, Some("test-token".into()), 1).unwrap(),
        requests,
    )
}

fn job_state(status: &str) -> Value {
    json!({
        "job_id": "j_1", "status": status, "bytes_done": 0, "bytes_total": 0,
        "files": [{"path": "a.bin", "size": 0, "bytes_done": 0, "status": "done"}],
        "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
    })
}

fn test_session(api: ApiClient) -> Session {
    Session {
        api,
        config: Config::default(),
        path: PathBuf::new(),
        persisted: false,
    }
}

#[tokio::test]
async fn unsupported_control_route_is_distinct_from_unknown_job() {
    let (api, requests) = scripted_api(vec![
        json!({"error":{"code":"not_found", "message":"接口不存在"}}),
        json!({"error":{"code":"not_found", "message":"任务不存在"}}),
    ])
    .await;
    let session = test_session(api);
    let pause = || control_job(&session, "j_10", JobControl::Pause, false);
    let missing_route = pause().await.unwrap_err();
    assert!(format!("{missing_route:#}").contains("升级服务端"));
    let missing_job = pause().await.unwrap_err();
    assert!(format!("{missing_job:#}").contains("任务不存在"));
    assert!(!format!("{missing_job:#}").contains("升级服务端"));
    assert_eq!(requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn controls_post_authenticated_requests_and_propagate_conflicts() {
    let (api, requests) = scripted_api(vec![
        Value::Null,
        Value::Null,
        Value::Null,
        json!({"error": {"code": "conflict", "message": "任务已取消"}}),
    ])
    .await;
    let session = test_session(api);
    for action in [JobControl::Pause, JobControl::Resume, JobControl::Cancel] {
        control_job(&session, "j_10", action, true).await.unwrap();
    }
    let err = control_job(&session, "j_10", JobControl::Resume, false)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("任务已取消"));
    assert_eq!(
        *requests.lock().unwrap(),
        [
            "POST /v1/jobs/j_10/pause",
            "POST /v1/jobs/j_10/resume",
            "POST /v1/jobs/j_10/cancel",
            "POST /v1/jobs/j_10/resume",
        ]
    );
}

#[tokio::test]
async fn deleting_a_job_only_sends_delete_for_removable_states() {
    for state in [
        "paused",
        "canceled",
        "failed",
        "removed",
        "queued",
        "fetching",
        "verifying",
        "partial",
        "ready",
    ] {
        let (api, requests) = scripted_api(vec![job_state(state), Value::Null]).await;
        let result = remove_job_record(&test_session(api), "j_1", true).await;
        if matches!(state, "paused" | "canceled" | "failed" | "removed") {
            result.unwrap();
            assert_eq!(
                *requests.lock().unwrap(),
                ["GET /v1/jobs/j_1", "DELETE /v1/jobs/j_1"]
            );
        } else {
            assert!(result.is_err());
            assert_eq!(*requests.lock().unwrap(), ["GET /v1/jobs/j_1"]);
        }
    }
}

#[tokio::test]
async fn paused_and_canceled_stop_watch_and_wait_without_downloading() {
    for (state, reason) in [("paused", "relay resume j_1"), ("canceled", "无法恢复")] {
        let mut job = job_state(state);
        job["files"][0]["status"] = json!(state);
        let (api, requests) =
            scripted_api(vec![job.clone(), job_state("fetching"), job.clone(), job]).await;
        assert_eq!(show_status(&api, "j_1", false).await.unwrap(), 0);
        assert_eq!(show_status(&api, "j_1", true).await.unwrap(), 1);
        assert_eq!(requests.lock().unwrap().len(), 3);
        let err = wait_job_ready(&api, "j_1").await.unwrap_err();
        assert!(format!("{err:#}").contains(reason));
        assert_eq!(*requests.lock().unwrap(), ["GET /v1/jobs/j_1"; 4]);
    }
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
