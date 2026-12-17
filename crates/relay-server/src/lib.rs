//! Relay Downloader server: authenticated cache-first download relay.
//!
//! The public API is intentionally small: login/session, job submission and
//! progress, immutable manifests, and a byte-range file endpoint. Upstream
//! fetching always finishes before a client can read a byte.

pub mod api;
pub mod auth;
pub mod config;
pub mod db;
pub mod disk;
pub mod error;
pub mod fetch;
pub mod gc;
pub mod packages;
pub mod storage;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use chrono::Utc;
use tokio::sync::mpsc;
use tokio::sync::Semaphore;

use crate::auth::LoginLimiter;
use crate::config::Config;
use crate::db::Database;
use crate::storage::Storage;

pub struct AppState {
    pub cfg: Config,
    pub db: Database,
    pub storage: Storage,
    pub queue: mpsc::Sender<i64>,
    pub read_counts: Mutex<HashMap<i64, usize>>,
    pub(crate) fetch_controls: fetch::Controls,
    pub fetch_semaphore: Arc<Semaphore>,
    pub download_semaphore: Arc<Semaphore>,
    pub packages: Option<packages::PackageStore>,
    pub login_limiter: LoginLimiter,
    pub started_at: Instant,
}

impl AppState {
    /// Track an in-flight read so the garbage collector cannot remove a blob
    /// that a client is still streaming after its logical file was deleted.
    pub fn begin_read(self: &Arc<Self>, blob_id: i64) -> ReadGuard {
        *self
            .read_counts
            .lock()
            .expect("read counter poisoned")
            .entry(blob_id)
            .or_insert(0) += 1;
        ReadGuard {
            state: self.clone(),
            blob_id,
        }
    }

    pub fn active_reads(&self, blob_id: i64) -> usize {
        self.read_counts
            .lock()
            .expect("read counter poisoned")
            .get(&blob_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn cache_usage(&self) -> Result<u64, crate::db::DbError> {
        self.db.cache_usage()
    }

    /// Enqueue a job without blocking the request. If the bounded queue is
    /// momentarily full a background task waits for space instead of dropping
    /// the job (startup recovery will pick up a job lost to a crash anyway).
    pub fn enqueue(&self, job_id: i64) {
        match self.queue.try_send(job_id) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                let queue = self.queue.clone();
                tokio::spawn(async move {
                    if queue.send(job_id).await.is_err() {
                        tracing::error!(job = job_id, "fetch queue is closed");
                    }
                });
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::error!(job = job_id, "fetch queue is closed");
            }
        }
    }
}

pub struct ReadGuard {
    state: Arc<AppState>,
    blob_id: i64,
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        let mut counts = self
            .state
            .read_counts
            .lock()
            .expect("read counter poisoned");
        if let Some(count) = counts.get_mut(&self.blob_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.blob_id);
            }
        }
    }
}

/// Open the database, verify cached objects and requeue unfinished jobs.
pub async fn build_state(cfg: Config) -> anyhow::Result<Arc<AppState>> {
    std::fs::create_dir_all(&cfg.data_dir)?;
    let storage = Storage::new(&cfg.data_dir)?;
    let db = Database::open(cfg.db_path())?;
    let removed = storage
        .cleanup_tmp(Duration::from_secs(24 * 60 * 60), &db.checkpoint_jobs()?)
        .unwrap_or(0);
    if removed > 0 {
        tracing::info!(removed, "removed abandoned temporary fetch files");
    }

    let packages = match cfg.package_dir.clone() {
        Some(root) => Some(packages::PackageStore::new(&root)?),
        None => None,
    };
    let (queue, receiver) = mpsc::channel(256);
    let state = Arc::new(AppState {
        fetch_semaphore: Arc::new(Semaphore::new(cfg.max_jobs_in_flight)),
        download_semaphore: Arc::new(Semaphore::new(cfg.max_active_downloads)),
        packages,
        cfg,
        db,
        storage,
        queue,
        read_counts: Mutex::new(HashMap::new()),
        fetch_controls: fetch::Controls::default(),
        login_limiter: LoginLimiter::new(),
        started_at: Instant::now(),
    });

    verify_cached_objects(&state)?;
    let now = Utc::now().timestamp();
    state.db.purge_expired_sessions(now)?;
    let recovered = state.db.recover_jobs(now)?;

    tokio::spawn(fetch::scheduler(state.clone(), receiver));
    tokio::spawn(gc::gc_loop(state.clone()));
    if state.packages.is_some() {
        let sync_state = state.clone();
        tokio::spawn(async move {
            match packages::sync_all(&sync_state).await {
                Ok(count) => tracing::info!(count, "package view synced"),
                Err(error) => tracing::warn!("package view sync failed: {error:#}"),
            }
        });
    }
    for job_id in &recovered {
        tracing::info!(job = job_id, "requeued unfinished job after restart");
        state.enqueue(*job_id);
    }
    Ok(state)
}

/// Startup integrity check: a database row without its bytes must never be
/// advertised as downloadable. Mark affected files/jobs failed instead.
fn verify_cached_objects(state: &Arc<AppState>) -> anyhow::Result<()> {
    let rows = state.db.list_done_files_with_blob()?;
    let mut missing_jobs = HashSet::new();
    for (file_id, job_id, rel_path) in rows {
        let path = state.storage.blob_path(&rel_path);
        let healthy = std::fs::metadata(&path)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false);
        if !healthy {
            tracing::error!(
                file = file_id,
                job = job_id,
                path = %path.display(),
                "cached object is missing; marking job failed"
            );
            state
                .db
                .fail_file(file_id, "缓存对象丢失，请重新提交任务")?;
            missing_jobs.insert(job_id);
        }
    }
    let now = Utc::now().timestamp();
    for job_id in missing_jobs {
        state
            .db
            .invalidate_job(job_id, "缓存对象丢失，请重新提交任务", now)?;
    }
    Ok(())
}

pub fn app(state: Arc<AppState>) -> Router {
    api::router(state)
}
