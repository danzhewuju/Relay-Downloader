//! Startup integrity tests: a published row whose bytes disappeared must stop
//! being advertised as downloadable after a restart.

use chrono::Utc;
use relay_server::config::test_config;
use relay_server::db::{CreateJobOutcome, Database, NewJobFile};
use relay_server::storage::Storage;

#[test]
fn source_connection_limit_is_validated_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    for value in ["0", "9", "invalid", "1", "4", "8"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_relay-server"))
            .arg("--data-dir")
            .arg(dir.path())
            .args(["user", "list"])
            .env("RELAY_SOURCE_CONNECTIONS", value)
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.success(),
            matches!(value, "1" | "4" | "8"),
            "{value}: {error}"
        );
        if !output.status.success() {
            assert!(error.contains("RELAY_SOURCE_CONNECTIONS"), "{error}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn published_job_with_missing_cache_is_marked_failed_on_startup() {
    let dir = tempfile::tempdir().expect("temp dir");
    let cfg = test_config(dir.path(), vec![]);
    std::fs::create_dir_all(&cfg.data_dir).expect("data dir");
    let storage = Storage::new(&cfg.data_dir).expect("storage");
    let db = Database::open(cfg.db_path()).expect("db");
    let now = Utc::now().timestamp();
    let user = db.add_user("demo", "hash", now).expect("user");
    let job = match db
        .create_job(
            user,
            &[NewJobFile {
                path: String::from("weights/model.bin"),
                url: String::from("https://example.org/model.bin"),
                sha256: None,
            }],
            "fingerprint",
            None,
            now,
        )
        .expect("job")
    {
        CreateJobOutcome::Created(job) => job,
        CreateJobOutcome::Existing(_) => panic!("unexpected existing job"),
    };
    let file = db.get_job_files(job).expect("files").remove(0);
    let sha = "a".repeat(64);
    let rel_path = Storage::rel_path(&sha);
    let blob = db.ensure_blob(&sha, 1024, &rel_path, now).expect("blob");
    let blob_path = storage.blob_path(&rel_path);
    std::fs::create_dir_all(blob_path.parent().unwrap()).expect("blob dir");
    std::fs::write(&blob_path, vec![0u8; 1024]).expect("blob");
    db.finish_file(file.id, job, &sha, 1024, blob, now)
        .expect("finish");
    db.publish_job(job, "m_1_test", 1024, now).expect("publish");

    std::fs::remove_file(&blob_path).expect("remove cache object");

    let state = relay_server::build_state(cfg).await.expect("state");
    let job_row = state
        .db
        .get_job_unscoped(job)
        .expect("job query")
        .expect("job row");
    assert_eq!(job_row.status, "failed", "{job_row:?}");
    let files = state.db.get_job_files(job).expect("files");
    assert_eq!(files[0].status, "failed");
    assert!(files[0]
        .error
        .as_deref()
        .unwrap_or_default()
        .contains("缓存对象丢失"));
}
