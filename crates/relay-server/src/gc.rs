//! Best-effort cache reclamation.
//!
//! Logical deletion is immediate; disk space is reclaimed only when a blob has
//! no live reference, no active read and is older than the grace period. Failures
//! are retried by the periodic loop and never resurrect a logical record.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;

use crate::AppState;

pub async fn collect_garbage(state: &Arc<AppState>) -> usize {
    let cutoff = Utc::now().timestamp() - 300;
    let candidates = match state.db.gc_candidates(cutoff, 100) {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!("gc candidate query failed: {error}");
            return 0;
        }
    };
    let mut reclaimed = 0;
    for blob in candidates {
        if state.active_reads(blob.id) > 0 {
            continue;
        }
        // Re-check references inside the delete transaction so a job that
        // started referencing this digest in the meantime wins.
        match state.db.delete_blob_if_unreferenced(blob.id) {
            Ok(true) => {
                let path = state.storage.blob_path(&blob.rel_path);
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => reclaimed += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => reclaimed += 1,
                    Err(error) => {
                        tracing::warn!(
                            blob = %blob.sha256,
                            path = %path.display(),
                            "failed to reclaim cache object, will retry later: {error}"
                        );
                        // Put the metadata row back so the next GC pass retries
                        // instead of leaking an untracked file forever.
                        let db = state.db.clone();
                        let sha256 = blob.sha256.clone();
                        let rel_path = blob.rel_path.clone();
                        let size = blob.size.max(0) as u64;
                        let now = Utc::now().timestamp();
                        let _ = tokio::task::spawn_blocking(move || {
                            db.ensure_blob(&sha256, size, &rel_path, now)
                        })
                        .await;
                    }
                }
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(blob = %blob.sha256, "gc delete failed: {error}"),
        }
    }
    if reclaimed > 0 {
        tracing::info!(reclaimed, "reclaimed unreferenced cache objects");
    }
    reclaimed
}

pub async fn gc_loop(state: Arc<AppState>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(600));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        collect_garbage(&state).await;
    }
}
