//! Cache-directory layout and the atomic rename that publishes a blob.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone)]
pub struct Storage {
    data_dir: PathBuf,
    tmp_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed,
    AlreadyPresent,
}

impl Storage {
    pub fn new(data_dir: &Path) -> io::Result<Self> {
        let blobs_dir = data_dir.join("blobs");
        let tmp_dir = data_dir.join("tmp");
        fs::create_dir_all(&blobs_dir)?;
        fs::create_dir_all(&tmp_dir)?;
        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            tmp_dir,
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Relative on-disk location recorded in `blobs.rel_path`:
    /// `blobs/ab/ab...` (two-level fan-out keeps directories small).
    pub fn rel_path(sha256_hex: &str) -> String {
        let prefix = sha256_hex.get(..2).unwrap_or("00");
        format!("blobs/{prefix}/{sha256_hex}")
    }

    pub fn blob_path(&self, rel_path: &str) -> PathBuf {
        self.data_dir.join(rel_path)
    }

    pub fn new_temp_path(&self) -> PathBuf {
        self.tmp_dir.join(format!("{}.part", uuid::Uuid::new_v4()))
    }

    /// A job has one sequential writer, even when it uses parallel Range requests.
    pub fn partial_path(&self, job_id: i64) -> PathBuf {
        self.tmp_dir.join(format!("job-{job_id}.part"))
    }

    pub fn discard_partial(&self, job_id: i64) -> io::Result<()> {
        match fs::remove_file(self.partial_path(job_id)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Move a fully written and fsynced temporary object into the cache. If the
    /// same digest is already cached the temporary file is discarded.
    pub fn install_blob(&self, temp: &Path, sha256_hex: &str) -> io::Result<InstallOutcome> {
        let rel_path = Self::rel_path(sha256_hex);
        let destination = self.blob_path(&rel_path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        if destination.exists() {
            let _ = fs::remove_file(temp);
            return Ok(InstallOutcome::AlreadyPresent);
        }
        match fs::rename(temp, &destination) {
            Ok(()) => Ok(InstallOutcome::Installed),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(temp);
                Ok(InstallOutcome::AlreadyPresent)
            }
            Err(error) => Err(error),
        }
    }

    /// Remove abandoned temporary files from crashed fetches.
    pub fn cleanup_tmp(
        &self,
        older_than: Duration,
        checkpoints: &HashSet<i64>,
    ) -> io::Result<usize> {
        let mut removed = 0;
        let now = SystemTime::now();
        for entry in fs::read_dir(&self.tmp_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let job = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| {
                    name.strip_prefix("job-")?
                        .strip_suffix(".part")?
                        .parse::<i64>()
                        .ok()
                });
            if job.is_some_and(|id| checkpoints.contains(&id)) {
                continue;
            }
            let modified = entry.metadata().and_then(|m| m.modified());
            let stale = match modified {
                Ok(modified) => now
                    .duration_since(modified)
                    .map(|age| age > older_than)
                    .unwrap_or(false),
                Err(_) => true,
            };
            if (job.is_some() || stale) && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_once_and_reuses_by_digest() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path()).unwrap();
        let sha = "a".repeat(64);
        let temp = storage.new_temp_path();
        std::fs::write(&temp, b"hello").unwrap();
        assert_eq!(
            storage.install_blob(&temp, &sha).unwrap(),
            InstallOutcome::Installed
        );
        assert!(storage.blob_path(&Storage::rel_path(&sha)).exists());

        let temp2 = storage.new_temp_path();
        std::fs::write(&temp2, b"hello").unwrap();
        assert_eq!(
            storage.install_blob(&temp2, &sha).unwrap(),
            InstallOutcome::AlreadyPresent
        );
        assert!(!temp2.exists());
    }
}
