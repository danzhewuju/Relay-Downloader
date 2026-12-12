//! Optional human-manageable package view over the immutable blob cache.
//!
//! When `RELAY_PACKAGE_DIR` is configured, every published job is also
//! materialised as `<root>/<user-id>_<username>/j_<id>/<relative path>`.
//! Files are hard-linked to the cache on the same filesystem (falling back to a
//! copy across filesystems), so managing the tree does not duplicate model
//! bytes on the common setup.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use relay_protocol::validate_relative_path;

use crate::AppState;

#[derive(Debug, Clone)]
pub struct PackageStore {
    root: PathBuf,
    canonical_root: PathBuf,
}

impl PackageStore {
    pub fn new(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root)
            .with_context(|| format!("无法创建包目录 {}", root.display()))?;
        let canonical_root = std::fs::canonicalize(root)
            .with_context(|| format!("无法解析包目录 {}", root.display()))?;
        if !canonical_root.is_dir() {
            bail!("包目录不是目录：{}", canonical_root.display());
        }
        Ok(Self {
            root: root.to_path_buf(),
            canonical_root,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn user_dir(&self, user_id: i64, username: &str) -> PathBuf {
        self.root
            .join(format!("{}_{}", user_id, sanitize_username(username)))
    }

    pub fn job_dir(&self, user_id: i64, username: &str, job_id: i64) -> PathBuf {
        self.user_dir(user_id, username).join(format!("j_{job_id}"))
    }

    /// Hard-link one cached blob into the package tree. A copy is used only when
    /// the package root lives on another filesystem.
    pub fn materialize_file(
        &self,
        user_id: i64,
        username: &str,
        job_id: i64,
        relative_path: &str,
        blob_path: &Path,
    ) -> Result<PathBuf> {
        let job_dir = self.job_dir(user_id, username, job_id);
        let target = safe_join(&job_dir, relative_path)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("无法创建包目录 {}", parent.display()))?;
            let canonical_parent = std::fs::canonicalize(parent)
                .with_context(|| format!("无法解析包目录 {}", parent.display()))?;
            if !canonical_parent.starts_with(&self.canonical_root) {
                bail!(
                    "包目录经符号链接逃逸出根目录：{}",
                    canonical_parent.display()
                );
            }
        }

        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                std::fs::remove_file(&target)?;
            }
            Ok(metadata) => {
                if !metadata.is_file() {
                    bail!("包路径已存在但不是文件：{}", target.display());
                }
                let source_len = std::fs::metadata(blob_path)?.len();
                if metadata.len() == source_len {
                    return Ok(target);
                }
                std::fs::remove_file(&target)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        match std::fs::hard_link(blob_path, &target) {
            Ok(()) => Ok(target),
            Err(link_error) => {
                tracing::warn!(
                    target = %target.display(),
                    "hard link failed ({link_error}); copying the cache object instead"
                );
                std::fs::copy(blob_path, &target)
                    .map(|_| target.clone())
                    .with_context(|| {
                        format!(
                            "无法把缓存对象放入包目录（硬链接失败：{link_error}）：{}",
                            target.display()
                        )
                    })
            }
        }
    }

    pub fn remove_file(
        &self,
        user_id: i64,
        username: &str,
        job_id: i64,
        relative_path: &str,
    ) -> Result<()> {
        let job_dir = self.job_dir(user_id, username, job_id);
        let target = safe_join(&job_dir, relative_path)?;
        match std::fs::remove_file(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("无法删除包文件 {}", target.display()))
            }
        }
        prune_empty_dirs(target.parent(), &job_dir);
        Ok(())
    }

    pub fn remove_job(&self, user_id: i64, username: &str, job_id: i64) -> Result<()> {
        let job_dir = self.job_dir(user_id, username, job_id);
        match std::fs::remove_dir_all(&job_dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                Err(error).with_context(|| format!("无法删除任务包目录 {}", job_dir.display()))
            }
        }
    }

    pub fn remove_user(&self, user_id: i64, username: &str) -> Result<()> {
        let user_dir = self.user_dir(user_id, username);
        match std::fs::remove_dir_all(&user_dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                Err(error).with_context(|| format!("无法删除账号包目录 {}", user_dir.display()))
            }
        }
    }
}

fn safe_join(base: &Path, relative_path: &str) -> Result<PathBuf> {
    validate_relative_path(relative_path)
        .map_err(|error| anyhow::anyhow!("包路径无效（{relative_path}）：{error}"))?;
    let target = base.join(relative_path);
    if !target.starts_with(base) {
        bail!("包路径逃逸任务目录：{relative_path}");
    }
    Ok(target)
}

fn sanitize_username(username: &str) -> String {
    let mut cleaned = String::new();
    for character in username.chars() {
        if character.is_control()
            || matches!(
                character,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            )
        {
            cleaned.push('_');
        } else {
            cleaned.push(character);
        }
    }
    let trimmed = cleaned.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        String::from("user")
    } else {
        trimmed.to_owned()
    }
}

fn prune_empty_dirs(mut current: Option<&Path>, stop_at: &Path) {
    while let Some(directory) = current {
        if directory == stop_at || !directory.starts_with(stop_at) {
            break;
        }
        if std::fs::remove_dir(directory).is_err() {
            break;
        }
        current = directory.parent();
    }
}

/// Materialise a published job into the package tree. Returns the number of
/// files linked/copied; individual failures are logged and do not fail the job.
pub async fn materialize_job(state: &Arc<AppState>, job_id: i64) -> Result<usize> {
    let Some(store) = state.packages.clone() else {
        return Ok(0);
    };
    let db = state.db.clone();
    let job = tokio::task::spawn_blocking(move || db.get_job_unscoped(job_id)).await??;
    let Some(job) = job else {
        return Ok(0);
    };
    if job.status != "ready" {
        return Ok(0);
    }
    let user_id = job.user_id;
    let db = state.db.clone();
    let user = tokio::task::spawn_blocking(move || db.get_user_by_id(user_id)).await??;
    let Some(user) = user else {
        return Ok(0);
    };
    let db = state.db.clone();
    let files = tokio::task::spawn_blocking(move || db.get_job_files(job_id)).await??;

    let mut materialized = 0usize;
    for file in files {
        if file.status != "done" || file.deleted_at.is_some() {
            continue;
        }
        let Some(blob_id) = file.blob_id else {
            continue;
        };
        let db = state.db.clone();
        let blob = tokio::task::spawn_blocking(move || db.blob_by_id(blob_id)).await??;
        let Some(blob) = blob else {
            continue;
        };
        let blob_path = state.storage.blob_path(&blob.rel_path);
        let store = store.clone();
        let username = user.username.clone();
        let relative_path = file.path.clone();
        let result = tokio::task::spawn_blocking(move || {
            store.materialize_file(user_id, &username, job_id, &relative_path, &blob_path)
        })
        .await;
        match result {
            Ok(Ok(_)) => materialized += 1,
            Ok(Err(error)) => {
                tracing::warn!(job = job_id, path = %file.path, "package materialize failed: {error:#}")
            }
            Err(error) => {
                tracing::warn!(job = job_id, path = %file.path, "package task failed: {error}")
            }
        }
    }
    Ok(materialized)
}

/// Rebuild/repair the package view for every ready job (startup and manual use).
pub async fn sync_all(state: &Arc<AppState>) -> Result<usize> {
    if state.packages.is_none() {
        return Ok(0);
    }
    let db = state.db.clone();
    let jobs = tokio::task::spawn_blocking(move || db.list_ready_jobs()).await??;
    let mut total = 0usize;
    for (job_id, _user_id) in jobs {
        total += materialize_job(state, job_id).await?;
    }
    Ok(total)
}

pub async fn remove_file_link(
    state: &Arc<AppState>,
    user_id: i64,
    username: &str,
    job_id: i64,
    relative_path: &str,
    remove_job_dir: bool,
) {
    let Some(store) = state.packages.clone() else {
        return;
    };
    let username = username.to_owned();
    let relative_path = relative_path.to_owned();
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        store.remove_file(user_id, &username, job_id, &relative_path)?;
        if remove_job_dir {
            store.remove_job(user_id, &username, job_id)?;
        }
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(job = job_id, "package cleanup failed: {error:#}");
        }
        Err(error) => tracing::warn!(job = job_id, "package cleanup task failed: {error}"),
    }
}

pub fn remove_user_packages(state: &Arc<AppState>, user_id: i64, username: &str) -> Result<()> {
    let Some(store) = &state.packages else {
        return Ok(());
    };
    store.remove_user(user_id, username)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_usernames_for_directories() {
        assert_eq!(sanitize_username("demo"), "demo");
        assert_eq!(sanitize_username("../../etc"), "_.._etc");
        assert_eq!(sanitize_username("a/b"), "a_b");
        assert_eq!(sanitize_username(".."), "user");
        assert_eq!(sanitize_username("  "), "user");
    }

    #[test]
    fn materializes_and_removes_without_duplicating_space() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("packages");
        let store = PackageStore::new(&root).unwrap();
        let blob = dir.path().join("blob");
        std::fs::write(&blob, b"payload").unwrap();
        let target = store
            .materialize_file(1, "demo", 12, "weights/model.bin", &blob)
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"payload");
        assert_eq!(
            target,
            root.join("1_demo").join("j_12").join("weights/model.bin")
        );
        store
            .remove_file(1, "demo", 12, "weights/model.bin")
            .unwrap();
        assert!(!target.exists());
        assert!(!root.join("1_demo/j_12/weights").exists());
        store
            .materialize_file(1, "demo", 12, "a.bin", &blob)
            .unwrap();
        store.remove_job(1, "demo", 12).unwrap();
        assert!(!root.join("1_demo/j_12").exists());
    }

    #[test]
    fn rejects_escape_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = PackageStore::new(dir.path()).unwrap();
        let blob = dir.path().join("blob");
        std::fs::write(&blob, b"x").unwrap();
        assert!(store
            .materialize_file(1, "demo", 1, "../escape.bin", &blob)
            .is_err());
        assert!(store
            .materialize_file(1, "demo", 1, "/etc/passwd", &blob)
            .is_err());
    }
}
