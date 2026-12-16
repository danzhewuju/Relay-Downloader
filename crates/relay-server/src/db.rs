//! SQLite persistence.
//!
//! One connection is opened per operation (`WAL` + busy timeout), which keeps
//! the async handlers free of a shared mutex while staying entirely local.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use relay_protocol::JobState;
use rusqlite::{params, Connection, OptionalExtension, Row};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("同一幂等键已用于不同内容")]
    IdempotencyConflict,
}

pub type DbResult<T> = Result<T, DbError>;

const JOB_FILE_COLUMNS: &str = "jf.id, jf.job_id, jf.path, jf.source_url, jf.expected_sha256, \
     jf.sha256, jf.size, jf.bytes_done, jf.status, jf.error, jf.blob_id, jf.cached_at, jf.deleted_at";

#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub created_at: i64,
    pub password_changed_at: i64,
}

#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: i64,
    pub user_id: i64,
    pub username: String,
    pub expires_at: i64,
    pub revoked_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct JobRow {
    pub id: i64,
    pub user_id: i64,
    pub status: String,
    pub total_bytes: Option<i64>,
    pub bytes_done: i64,
    pub error: Option<String>,
    pub idempotency_key: Option<String>,
    pub input_fingerprint: String,
    pub manifest_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug)]
pub struct JobSummaryRow {
    pub id: i64,
    pub status: String,
    pub first_path: Option<String>,
    pub file_count: u64,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct JobFileRow {
    pub id: i64,
    pub job_id: i64,
    pub path: String,
    pub source_url: String,
    pub expected_sha256: Option<String>,
    pub sha256: Option<String>,
    pub size: Option<i64>,
    pub bytes_done: i64,
    pub status: String,
    pub error: Option<String>,
    pub blob_id: Option<i64>,
    pub cached_at: Option<i64>,
    pub deleted_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct BlobRow {
    pub id: i64,
    pub sha256: String,
    pub size: i64,
    pub rel_path: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct PublishedFileRow {
    pub file_id: i64,
    pub job_id: i64,
    pub path: String,
    pub size: i64,
    pub cached_at: i64,
}

#[derive(Debug, Clone)]
pub struct FileAccess {
    pub file: JobFileRow,
    pub job_status: String,
    pub manifest_id: Option<String>,
    pub blob_sha256: Option<String>,
    pub blob_size: Option<i64>,
    pub blob_rel_path: Option<String>,
    pub username: String,
}

#[derive(Debug, Clone)]
pub struct NewJobFile {
    pub path: String,
    pub url: String,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateJobOutcome {
    Created(i64),
    Existing(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted { job_id: i64, remaining: u64 },
    AlreadyDeleted { job_id: i64 },
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteJobOutcome {
    Deleted,
    AlreadyDeleted,
    NotRemovable,
    NotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobAction {
    Pause,
    Resume,
    Cancel,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ControlOutcome {
    Changed,
    Unchanged,
    Conflict,
    NotFound,
}

/// Files are fetched in order, so only one prefix per job can be incomplete.
pub struct Checkpoint {
    pub offset: u64,
    pub total: u64,
    pub etag: Option<Vec<u8>>,
    pub digest: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Database {
    path: Arc<PathBuf>,
    create_lock: Arc<Mutex<()>>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> DbResult<Self> {
        let path = path.as_ref().to_path_buf();
        let db = Self {
            path: Arc::new(path),
            create_lock: Arc::new(Mutex::new(())),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn conn(&self) -> DbResult<Connection> {
        let conn = Connection::open(self.path.as_path())?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(conn)
    }

    fn init_schema(&self) -> DbResult<()> {
        let conn = self.conn()?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                password_hash TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                password_changed_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                token_hash BLOB NOT NULL UNIQUE,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                revoked_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);

            CREATE TABLE IF NOT EXISTS jobs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id INTEGER NOT NULL REFERENCES users(id),
                status TEXT NOT NULL,
                total_bytes INTEGER,
                bytes_done INTEGER NOT NULL DEFAULT 0,
                error TEXT,
                idempotency_key TEXT,
                input_fingerprint TEXT NOT NULL,
                manifest_id TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_idempotency
                ON jobs(user_id, idempotency_key) WHERE idempotency_key IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_jobs_user ON jobs(user_id, id);

            CREATE TABLE IF NOT EXISTS blobs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                sha256 TEXT NOT NULL UNIQUE,
                size INTEGER NOT NULL,
                rel_path TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS job_files (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
                path TEXT NOT NULL,
                source_url TEXT NOT NULL,
                expected_sha256 TEXT,
                sha256 TEXT,
                size INTEGER,
                bytes_done INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                error TEXT,
                blob_id INTEGER REFERENCES blobs(id),
                cached_at INTEGER,
                deleted_at INTEGER,
                UNIQUE(job_id, path)
            );
            CREATE INDEX IF NOT EXISTS idx_job_files_job ON job_files(job_id);
            CREATE INDEX IF NOT EXISTS idx_job_files_published
                ON job_files(cached_at, id) WHERE deleted_at IS NULL;

            CREATE TABLE IF NOT EXISTS fetch_checkpoints (
                job_id INTEGER PRIMARY KEY REFERENCES jobs(id) ON DELETE CASCADE,
                file_id INTEGER NOT NULL UNIQUE REFERENCES job_files(id) ON DELETE CASCADE,
                offset INTEGER NOT NULL,
                total INTEGER NOT NULL,
                etag BLOB,
                digest BLOB NOT NULL
            );
            "#,
        )?;
        Ok(())
    }

    // ----------------------------------------------------------------- users

    pub fn add_user(&self, username: &str, password_hash: &str, now: i64) -> DbResult<i64> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO users (username, password_hash, created_at, password_changed_at)
             VALUES (?1, ?2, ?3, ?3)",
            params![username, password_hash, now],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_user(&self, username: &str) -> DbResult<Option<UserRow>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, username, password_hash, created_at, password_changed_at
             FROM users WHERE username = ?1",
            params![username],
            map_user,
        )
        .optional()
        .map_err(DbError::from)
    }

    pub fn get_user_by_id(&self, user_id: i64) -> DbResult<Option<UserRow>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, username, password_hash, created_at, password_changed_at
             FROM users WHERE id = ?1",
            params![user_id],
            map_user,
        )
        .optional()
        .map_err(DbError::from)
    }

    pub fn set_user_password(
        &self,
        username: &str,
        password_hash: &str,
        now: i64,
    ) -> DbResult<bool> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE users SET password_hash = ?1, password_changed_at = ?2 WHERE username = ?3",
            params![password_hash, now, username],
        )?;
        Ok(changed > 0)
    }

    pub fn list_users(&self) -> DbResult<Vec<UserRow>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, username, password_hash, created_at, password_changed_at
             FROM users ORDER BY id",
        )?;
        let rows = stmt.query_map([], map_user)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    /// Ready jobs, used to rebuild the optional package view on startup.
    pub fn list_ready_jobs(&self) -> DbResult<Vec<(i64, i64)>> {
        let conn = self.conn()?;
        let mut stmt =
            conn.prepare("SELECT id, user_id FROM jobs WHERE status = 'ready' ORDER BY id")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    pub fn delete_user(&self, username: &str) -> DbResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let user_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM users WHERE username = ?1",
                params![username],
                |row| row.get(0),
            )
            .optional()?;
        let Some(user_id) = user_id else {
            return Ok(false);
        };
        tx.execute(
            "DELETE FROM job_files WHERE job_id IN (SELECT id FROM jobs WHERE user_id = ?1)",
            params![user_id],
        )?;
        tx.execute("DELETE FROM jobs WHERE user_id = ?1", params![user_id])?;
        tx.execute("DELETE FROM sessions WHERE user_id = ?1", params![user_id])?;
        tx.execute("DELETE FROM users WHERE id = ?1", params![user_id])?;
        tx.commit()?;
        Ok(true)
    }

    // -------------------------------------------------------------- sessions

    pub fn create_session(
        &self,
        user_id: i64,
        token_hash: &[u8],
        now: i64,
        expires_at: i64,
    ) -> DbResult<i64> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT INTO sessions (user_id, token_hash, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![user_id, token_hash, now, expires_at],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn find_session(&self, token_hash: &[u8]) -> DbResult<Option<SessionRow>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT s.id, s.user_id, u.username, s.expires_at, s.revoked_at
             FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ?1",
            params![token_hash],
            |row| {
                Ok(SessionRow {
                    id: row.get(0)?,
                    user_id: row.get(1)?,
                    username: row.get(2)?,
                    expires_at: row.get(3)?,
                    revoked_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(DbError::from)
    }

    pub fn revoke_session(&self, session_id: i64, now: i64) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE sessions SET revoked_at = COALESCE(revoked_at, ?1) WHERE id = ?2",
            params![now, session_id],
        )?;
        Ok(())
    }

    pub fn revoke_all_sessions(&self, user_id: i64, now: i64) -> DbResult<usize> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE sessions SET revoked_at = ?1 WHERE user_id = ?2 AND revoked_at IS NULL",
            params![now, user_id],
        )?;
        Ok(changed)
    }

    pub fn purge_expired_sessions(&self, now: i64) -> DbResult<usize> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "DELETE FROM sessions WHERE expires_at < ?1 OR revoked_at IS NOT NULL",
            params![now],
        )?;
        Ok(changed)
    }

    // ------------------------------------------------------------------ jobs

    pub fn create_job(
        &self,
        user_id: i64,
        files: &[NewJobFile],
        fingerprint: &str,
        idempotency_key: Option<&str>,
        now: i64,
    ) -> DbResult<CreateJobOutcome> {
        let _guard = self.create_lock.lock().expect("job create lock poisoned");
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;

        if let Some(key) = idempotency_key {
            let existing: Option<(i64, String)> = tx
                .query_row(
                    "SELECT id, input_fingerprint FROM jobs
                     WHERE user_id = ?1 AND idempotency_key = ?2",
                    params![user_id, key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((job_id, existing_fingerprint)) = existing {
                if existing_fingerprint == fingerprint {
                    return Ok(CreateJobOutcome::Existing(job_id));
                }
                return Err(DbError::IdempotencyConflict);
            }
        }

        tx.execute(
            "INSERT INTO jobs
                (user_id, status, total_bytes, bytes_done, error, idempotency_key,
                 input_fingerprint, manifest_id, created_at, updated_at)
             VALUES (?1, 'queued', NULL, 0, NULL, ?2, ?3, NULL, ?4, ?4)",
            params![user_id, idempotency_key, fingerprint, now],
        )?;
        let job_id = tx.last_insert_rowid();
        {
            let mut stmt = tx.prepare(
                "INSERT INTO job_files
                    (job_id, path, source_url, expected_sha256, sha256, size,
                     bytes_done, status, error, blob_id, cached_at, deleted_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, NULL, 0, 'pending', NULL, NULL, NULL, NULL)",
            )?;
            for file in files {
                stmt.execute(params![job_id, file.path, file.url, file.sha256])?;
            }
        }
        tx.commit()?;
        Ok(CreateJobOutcome::Created(job_id))
    }

    pub fn list_jobs(
        &self,
        user_id: i64,
        before: Option<i64>,
        limit: u32,
    ) -> DbResult<Vec<JobSummaryRow>> {
        let conn = self.conn()?;
        // Exclude tombstones before LIMIT, including jobs removed before upgrade.
        let mut stmt = conn.prepare(
            "SELECT j.id, j.status, j.created_at,
                    (SELECT path FROM job_files WHERE job_id = j.id AND deleted_at IS NULL ORDER BY id LIMIT 1),
                    COUNT(f.id), COALESCE(SUM(MAX(f.bytes_done, 0)), 0),
                    CASE WHEN COUNT(f.size) = COUNT(f.id) THEN SUM(MAX(f.size, 0))
                         ELSE j.total_bytes END
             FROM (SELECT id, status, created_at, total_bytes FROM jobs
                   WHERE user_id = ?1 AND id <= ?2 AND status != 'removed'
                   ORDER BY id DESC LIMIT ?3) AS j
             LEFT JOIN job_files f ON f.job_id = j.id AND f.deleted_at IS NULL
             GROUP BY j.id ORDER BY j.id DESC",
        )?;
        let max_id = before.map_or(i64::MAX, |id| id.saturating_sub(1));
        let rows = stmt.query_map(params![user_id, max_id, limit], |row| {
            Ok(JobSummaryRow {
                id: row.get(0)?,
                status: row.get(1)?,
                created_at: row.get(2)?,
                first_path: row.get(3)?,
                file_count: row.get::<_, i64>(4)? as u64,
                bytes_done: row.get::<_, i64>(5)?.max(0) as u64,
                bytes_total: row.get::<_, Option<i64>>(6)?.map(|n| n.max(0) as u64),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    pub fn get_job(&self, user_id: i64, job_id: i64) -> DbResult<Option<JobRow>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, user_id, status, total_bytes, bytes_done, error, idempotency_key,
                    input_fingerprint, manifest_id, created_at, updated_at
             FROM jobs WHERE id = ?1 AND user_id = ?2",
            params![job_id, user_id],
            map_job,
        )
        .optional()
        .map_err(DbError::from)
    }

    pub fn get_job_unscoped(&self, job_id: i64) -> DbResult<Option<JobRow>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, user_id, status, total_bytes, bytes_done, error, idempotency_key,
                    input_fingerprint, manifest_id, created_at, updated_at
             FROM jobs WHERE id = ?1",
            params![job_id],
            map_job,
        )
        .optional()
        .map_err(DbError::from)
    }

    pub fn get_job_files(&self, job_id: i64) -> DbResult<Vec<JobFileRow>> {
        let conn = self.conn()?;
        let sql = format!(
            "SELECT {JOB_FILE_COLUMNS} FROM job_files jf WHERE jf.job_id = ?1 ORDER BY jf.id"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![job_id], map_job_file)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    pub fn get_job_file(&self, job_id: i64, path: &str) -> DbResult<Option<JobFileRow>> {
        let conn = self.conn()?;
        let sql = format!(
            "SELECT {JOB_FILE_COLUMNS} FROM job_files jf WHERE jf.job_id = ?1 AND jf.path = ?2"
        );
        conn.query_row(&sql, params![job_id, path], map_job_file)
            .optional()
            .map_err(DbError::from)
    }

    /// Only a queued job may start. Old queue entries can outlive pause or deletion.
    pub fn set_job_fetching(&self, job_id: i64, now: i64) -> DbResult<bool> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE jobs SET status = 'fetching', error = NULL, updated_at = ?1
             WHERE id = ?2 AND status = 'queued'",
            params![now, job_id],
        )?;
        Ok(changed > 0)
    }

    /// Called after the writer has stopped, under the same job lock as queue admission.
    pub fn control_job(
        &self,
        user_id: i64,
        job_id: i64,
        action: JobAction,
        now: i64,
    ) -> DbResult<ControlOutcome> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM jobs WHERE id = ?1 AND user_id = ?2",
                params![job_id, user_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(status) = status else {
            return Ok(ControlOutcome::NotFound);
        };
        let Some(current) = JobState::from_db(&status) else {
            return Ok(ControlOutcome::Conflict);
        };
        let next = match action {
            JobAction::Pause if current.is_active() => JobState::Paused,
            JobAction::Resume if current == JobState::Paused => JobState::Queued,
            JobAction::Cancel if current.is_active() || current == JobState::Paused => {
                JobState::Canceled
            }
            JobAction::Pause if current == JobState::Paused => {
                return Ok(ControlOutcome::Unchanged)
            }
            JobAction::Resume if current.is_active() => return Ok(ControlOutcome::Unchanged),
            JobAction::Cancel if current == JobState::Canceled => {
                return Ok(ControlOutcome::Unchanged)
            }
            _ => return Ok(ControlOutcome::Conflict),
        };
        match action {
            JobAction::Pause => {
                tx.execute(
                    "UPDATE job_files SET status = 'paused',
                        bytes_done = COALESCE((SELECT offset FROM fetch_checkpoints WHERE file_id = job_files.id), 0)
                     WHERE job_id = ?1 AND status != 'done'", [job_id],
                )?;
            }
            JobAction::Resume => {
                tx.execute("UPDATE job_files SET status = 'pending' WHERE job_id = ?1 AND status = 'paused'", [job_id])?;
            }
            JobAction::Cancel => {
                tx.execute("DELETE FROM fetch_checkpoints WHERE job_id = ?1", [job_id])?;
                tx.execute(
                    "UPDATE job_files SET status = 'canceled', blob_id = NULL, cached_at = NULL,
                     bytes_done = 0, error = NULL WHERE job_id = ?1",
                    [job_id],
                )?;
            }
        }
        tx.execute(
            "UPDATE jobs SET status = ?1, updated_at = ?2, error = NULL,
                bytes_done = (SELECT COALESCE(SUM(bytes_done), 0) FROM job_files WHERE job_id = ?3)
             WHERE id = ?3 AND user_id = ?4",
            params![next.as_str(), now, job_id, user_id],
        )?;
        tx.commit()?;
        Ok(ControlOutcome::Changed)
    }

    pub fn set_job_verifying(&self, job_id: i64, now: i64) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE jobs SET status = 'verifying', updated_at = ?1 WHERE id = ?2 AND status IN ('queued', 'fetching')",
            params![now, job_id],
        )?;
        Ok(())
    }

    pub fn set_job_bytes(
        &self,
        job_id: i64,
        bytes_done: u64,
        total_bytes: Option<u64>,
        now: i64,
    ) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE jobs SET bytes_done = ?1,
                    total_bytes = COALESCE(?2, total_bytes), updated_at = ?3
             WHERE id = ?4",
            params![
                bytes_done as i64,
                total_bytes.map(|v| v as i64),
                now,
                job_id
            ],
        )?;
        Ok(())
    }

    pub fn publish_job(
        &self,
        job_id: i64,
        manifest_id: &str,
        total_bytes: u64,
        now: i64,
    ) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE jobs SET status = 'ready', manifest_id = ?1, total_bytes = ?2,
                    bytes_done = ?2, error = NULL, updated_at = ?3
             WHERE id = ?4 AND status IN ('queued', 'fetching', 'verifying')",
            params![manifest_id, total_bytes as i64, now, job_id],
        )?;
        Ok(())
    }

    pub fn fail_job(&self, job_id: i64, error: &str, now: i64) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE jobs SET status = 'failed', error = ?1, updated_at = ?2
             WHERE id = ?3 AND status IN ('queued', 'fetching', 'verifying')",
            params![error, now, job_id],
        )?;
        Ok(())
    }

    pub fn set_file_fetching(&self, file_id: i64) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE job_files SET status = 'fetching', error = NULL,
                 size = (SELECT total FROM fetch_checkpoints WHERE file_id = ?1),
                 bytes_done = COALESCE((SELECT offset FROM fetch_checkpoints WHERE file_id = ?1), 0)
             WHERE id = ?1",
            params![file_id],
        )?;
        Ok(())
    }

    /// Record the current response's advertised length for progress only.
    pub fn set_file_size(&self, file_id: i64, size: i64) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE job_files SET size = ?1 WHERE id = ?2 AND status = 'fetching'",
            params![size, file_id],
        )?;
        Ok(())
    }

    pub fn set_file_progress(&self, file_id: i64, bytes_done: u64) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE job_files SET bytes_done = ?1 WHERE id = ?2",
            params![bytes_done as i64, file_id],
        )?;
        Ok(())
    }

    pub fn finish_file(
        &self,
        file_id: i64,
        job_id: i64,
        sha256: &str,
        size: u64,
        blob_id: i64,
        now: i64,
    ) -> DbResult<()> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM fetch_checkpoints WHERE file_id = ?1",
            [file_id],
        )?;
        tx.execute(
            "UPDATE job_files
             SET status = 'done', sha256 = ?1, size = ?2, bytes_done = ?2,
                 blob_id = ?3, cached_at = ?4, error = NULL
             WHERE id = ?5",
            params![sha256, size as i64, blob_id, now, file_id],
        )?;
        tx.execute(
            "UPDATE jobs SET
                bytes_done = (SELECT COALESCE(SUM(bytes_done), 0) FROM job_files WHERE job_id = ?1),
                updated_at = ?2
             WHERE id = ?1",
            params![job_id, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn fail_file(&self, file_id: i64, error: &str) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE job_files SET status = 'failed', error = ?1 WHERE id = ?2",
            params![error, file_id],
        )?;
        Ok(())
    }

    pub fn checkpoint(&self, file_id: i64) -> DbResult<Option<Checkpoint>> {
        Ok(self
            .conn()?
            .query_row(
                "SELECT offset, total, etag, digest FROM fetch_checkpoints WHERE file_id = ?1",
                [file_id],
                |row| {
                    Ok(Checkpoint {
                        offset: row.get(0)?,
                        total: row.get(1)?,
                        etag: row.get(2)?,
                        digest: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn save_checkpoint(&self, job_id: i64, file_id: i64, prefix: Checkpoint) -> DbResult<()> {
        self.conn()?.execute(
            "INSERT OR REPLACE INTO fetch_checkpoints (job_id, file_id, offset, total, etag, digest)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![job_id, file_id, prefix.offset, prefix.total, prefix.etag, prefix.digest],
        )?;
        Ok(())
    }

    pub fn clear_checkpoint(&self, job_id: i64) -> DbResult<()> {
        self.conn()?
            .execute("DELETE FROM fetch_checkpoints WHERE job_id = ?1", [job_id])?;
        Ok(())
    }

    pub fn checkpoint_jobs(&self) -> DbResult<std::collections::HashSet<i64>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT job_id FROM fetch_checkpoints")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Recover only automatic work. A user's pause survives a server restart.
    pub fn recover_jobs(&self, now: i64) -> DbResult<Vec<i64>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let job_ids: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM jobs WHERE status IN ('queued', 'fetching', 'verifying') ORDER BY id",
            )?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        tx.execute(
            "UPDATE job_files SET status = 'pending', error = NULL,
                 size = (SELECT total FROM fetch_checkpoints WHERE file_id = job_files.id),
                 bytes_done = COALESCE((SELECT offset FROM fetch_checkpoints WHERE file_id = job_files.id), 0)
             WHERE status IN ('fetching', 'pending')
               AND job_id IN (SELECT id FROM jobs WHERE status IN ('queued', 'fetching', 'verifying'))",
            [],
        )?;
        tx.execute(
            "UPDATE jobs SET status = 'queued', error = NULL, updated_at = ?1
             WHERE status IN ('queued', 'fetching', 'verifying')",
            params![now],
        )?;
        tx.commit()?;
        Ok(job_ids)
    }

    pub fn list_done_files_with_blob(&self) -> DbResult<Vec<(i64, i64, String)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT jf.id, jf.job_id, b.rel_path
             FROM job_files jf JOIN blobs b ON b.id = jf.blob_id
             WHERE jf.status = 'done' AND jf.deleted_at IS NULL
             ORDER BY jf.id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    // ----------------------------------------------------------------- blobs

    pub fn ensure_blob(&self, sha256: &str, size: u64, rel_path: &str, now: i64) -> DbResult<i64> {
        let conn = self.conn()?;
        conn.execute(
            "INSERT OR IGNORE INTO blobs (sha256, size, rel_path, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![sha256, size as i64, rel_path, now],
        )?;
        conn.query_row(
            "SELECT id FROM blobs WHERE sha256 = ?1",
            params![sha256],
            |row| row.get(0),
        )
        .map_err(DbError::from)
    }

    pub fn blob_by_id(&self, blob_id: i64) -> DbResult<Option<BlobRow>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, sha256, size, rel_path, created_at FROM blobs WHERE id = ?1",
            params![blob_id],
            map_blob,
        )
        .optional()
        .map_err(DbError::from)
    }

    pub fn cache_usage(&self) -> DbResult<u64> {
        let conn = self.conn()?;
        let total: i64 = conn.query_row(
            "SELECT (SELECT COALESCE(SUM(size), 0) FROM blobs)
            + (SELECT COALESCE(SUM(offset), 0) FROM fetch_checkpoints)",
            [],
            |row| row.get(0),
        )?;
        Ok(total.max(0) as u64)
    }

    /// Blobs with no live references, old enough to be safely reclaimed.
    pub fn gc_candidates(&self, older_than: i64, limit: u32) -> DbResult<Vec<BlobRow>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT b.id, b.sha256, b.size, b.rel_path, b.created_at
             FROM blobs b
             WHERE b.created_at <= ?1
               AND NOT EXISTS (
                   SELECT 1 FROM job_files jf
                   WHERE jf.blob_id = b.id AND jf.deleted_at IS NULL
               )
             ORDER BY b.id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![older_than, limit], map_blob)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    /// Delete the row only if it still has no live reference. Returns false when
    /// a new reference appeared since the candidate query.
    pub fn delete_blob_if_unreferenced(&self, blob_id: i64) -> DbResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;
        let refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM job_files WHERE blob_id = ?1 AND deleted_at IS NULL",
            params![blob_id],
            |row| row.get(0),
        )?;
        if refs > 0 {
            return Ok(false);
        }
        let deleted = tx.execute("DELETE FROM blobs WHERE id = ?1", params![blob_id])?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    pub fn blob_ref_count(&self, blob_id: i64) -> DbResult<u64> {
        let conn = self.conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM job_files WHERE blob_id = ?1 AND deleted_at IS NULL",
            params![blob_id],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    // ------------------------------------------------------------- published

    pub fn list_published_files(
        &self,
        user_id: i64,
        cursor: Option<(i64, i64)>,
        limit: u32,
        query: Option<&str>,
    ) -> DbResult<Vec<PublishedFileRow>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT jf.id, jf.job_id, jf.path, jf.size, jf.cached_at
             FROM job_files jf JOIN jobs j ON j.id = jf.job_id
             WHERE j.user_id = ?1
               AND j.status IN ('ready', 'partial')
               AND jf.deleted_at IS NULL
               AND jf.status = 'done'
               AND (?2 IS NULL OR instr(lower(jf.path), lower(?2)) > 0)
               AND (?3 IS NULL OR jf.cached_at < ?3 OR (jf.cached_at = ?3 AND jf.id < ?4))
             ORDER BY jf.cached_at DESC, jf.id DESC
             LIMIT ?5",
        )?;
        let (cursor_ts, cursor_id) = match cursor {
            Some((ts, id)) => (Some(ts), Some(id)),
            None => (None, None),
        };
        let rows = stmt.query_map(
            params![user_id, query, cursor_ts, cursor_id, i64::from(limit),],
            |row| {
                Ok(PublishedFileRow {
                    file_id: row.get(0)?,
                    job_id: row.get(1)?,
                    path: row.get(2)?,
                    size: row.get(3)?,
                    cached_at: row.get(4)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    /// Files that belong to the immutable published manifest of a job.
    pub fn manifest_files_for_job(&self, job_id: i64) -> DbResult<Vec<(i64, String, i64, String)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, path, size, sha256 FROM job_files
             WHERE job_id = ?1 AND deleted_at IS NULL AND status = 'done' AND sha256 IS NOT NULL
             ORDER BY id",
        )?;
        let rows = stmt.query_map(params![job_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(DbError::from)
    }

    /// Force a job to `failed` (used when a startup integrity check proves the
    /// cache no longer satisfies a previously published manifest).
    pub fn invalidate_job(&self, job_id: i64, error: &str, now: i64) -> DbResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE jobs SET status = 'failed', error = ?1, updated_at = ?2
             WHERE id = ?3 AND status != 'removed'",
            params![error, now, job_id],
        )?;
        Ok(())
    }

    pub fn get_file_access(&self, user_id: i64, file_id: i64) -> DbResult<Option<FileAccess>> {
        let conn = self.conn()?;
        let sql = format!(
            "SELECT {JOB_FILE_COLUMNS}, j.status, j.manifest_id, b.sha256, b.size, b.rel_path, u.username
             FROM job_files jf
             JOIN jobs j ON j.id = jf.job_id
             JOIN users u ON u.id = j.user_id
             LEFT JOIN blobs b ON b.id = jf.blob_id
             WHERE jf.id = ?1 AND j.user_id = ?2"
        );
        conn.query_row(&sql, params![file_id, user_id], |row| {
            Ok(FileAccess {
                file: map_job_file(row)?,
                job_status: row.get(13)?,
                manifest_id: row.get(14)?,
                blob_sha256: row.get(15)?,
                blob_size: row.get(16)?,
                blob_rel_path: row.get(17)?,
                username: row.get(18)?,
            })
        })
        .optional()
        .map_err(DbError::from)
    }

    /// Keep IDs for idempotent retries and release unpublished cache references.
    pub fn delete_job(&self, user_id: i64, job_id: i64, now: i64) -> DbResult<DeleteJobOutcome> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM jobs WHERE id = ?1 AND user_id = ?2",
                params![job_id, user_id],
                |row| row.get(0),
            )
            .optional()?;
        match status.as_deref() {
            None => return Ok(DeleteJobOutcome::NotFound),
            Some("removed") => return Ok(DeleteJobOutcome::AlreadyDeleted),
            Some("failed" | "paused" | "canceled") => {}
            _ => return Ok(DeleteJobOutcome::NotRemovable),
        }
        tx.execute("DELETE FROM fetch_checkpoints WHERE job_id = ?1", [job_id])?;
        tx.execute(
            "UPDATE job_files SET deleted_at = ?1, blob_id = NULL, error = NULL
             WHERE job_id = ?2 AND deleted_at IS NULL",
            params![now, job_id],
        )?;
        tx.execute(
            "UPDATE jobs SET status = 'removed', error = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, job_id],
        )?;
        tx.commit()?;
        Ok(DeleteJobOutcome::Deleted)
    }

    /// Logical delete. Tombstones answer 204 on repeat, hide from `ls`, and
    /// release the blob reference; unselected files stay downloadable.
    pub fn delete_file(&self, user_id: i64, file_id: i64, now: i64) -> DbResult<DeleteOutcome> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(i64, i64, Option<i64>, String)> = tx
            .query_row(
                "SELECT jf.id, jf.job_id, jf.deleted_at, j.status
                 FROM job_files jf JOIN jobs j ON j.id = jf.job_id
                 WHERE jf.id = ?1 AND j.user_id = ?2",
                params![file_id, user_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((_, job_id, deleted_at, job_status)) = row else {
            return Ok(DeleteOutcome::NotFound);
        };
        if deleted_at.is_some() {
            return Ok(DeleteOutcome::AlreadyDeleted { job_id });
        }
        if job_status != "ready" && job_status != "partial" {
            return Ok(DeleteOutcome::NotFound);
        }
        tx.execute(
            "UPDATE job_files SET deleted_at = ?1, blob_id = NULL WHERE id = ?2",
            params![now, file_id],
        )?;
        let remaining: i64 = tx.query_row(
            "SELECT COUNT(*) FROM job_files
             WHERE job_id = ?1 AND deleted_at IS NULL AND status = 'done'",
            params![job_id],
            |row| row.get(0),
        )?;
        let new_status = if remaining > 0 { "partial" } else { "removed" };
        tx.execute(
            "UPDATE jobs SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![new_status, now, job_id],
        )?;
        tx.commit()?;
        Ok(DeleteOutcome::Deleted {
            job_id,
            remaining: remaining.max(0) as u64,
        })
    }
}

fn map_user(row: &Row<'_>) -> rusqlite::Result<UserRow> {
    Ok(UserRow {
        id: row.get(0)?,
        username: row.get(1)?,
        password_hash: row.get(2)?,
        created_at: row.get(3)?,
        password_changed_at: row.get(4)?,
    })
}

fn map_job(row: &Row<'_>) -> rusqlite::Result<JobRow> {
    Ok(JobRow {
        id: row.get(0)?,
        user_id: row.get(1)?,
        status: row.get(2)?,
        total_bytes: row.get(3)?,
        bytes_done: row.get(4)?,
        error: row.get(5)?,
        idempotency_key: row.get(6)?,
        input_fingerprint: row.get(7)?,
        manifest_id: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn map_job_file(row: &Row<'_>) -> rusqlite::Result<JobFileRow> {
    Ok(JobFileRow {
        id: row.get(0)?,
        job_id: row.get(1)?,
        path: row.get(2)?,
        source_url: row.get(3)?,
        expected_sha256: row.get(4)?,
        sha256: row.get(5)?,
        size: row.get(6)?,
        bytes_done: row.get(7)?,
        status: row.get(8)?,
        error: row.get(9)?,
        blob_id: row.get(10)?,
        cached_at: row.get(11)?,
        deleted_at: row.get(12)?,
    })
}

fn map_blob(row: &Row<'_>) -> rusqlite::Result<BlobRow> {
    Ok(BlobRow {
        id: row.get(0)?,
        sha256: row.get(1)?,
        size: row.get(2)?,
        rel_path: row.get(3)?,
        created_at: row.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("test.sqlite3")).unwrap();
        (dir, db)
    }

    fn add_user(db: &Database, name: &str) -> i64 {
        db.add_user(name, "hash", 100).unwrap()
    }

    fn create_job(db: &Database, user_id: i64) -> i64 {
        match db
            .create_job(
                user_id,
                &[NewJobFile {
                    path: "a.bin".into(),
                    url: "https://example.org/a.bin".into(),
                    sha256: None,
                }],
                "fingerprint",
                None,
                100,
            )
            .unwrap()
        {
            CreateJobOutcome::Created(id) => id,
            CreateJobOutcome::Existing(_) => panic!("expected a new job"),
        }
    }

    #[test]
    fn users_are_case_insensitive_and_deletable() {
        let (_dir, db) = db();
        let id = add_user(&db, "Demo");
        assert_eq!(db.get_user("demo").unwrap().unwrap().id, id);
        assert!(db.set_user_password("DEMO", "new-hash", 200).unwrap());
        assert_eq!(
            db.get_user("demo").unwrap().unwrap().password_hash,
            "new-hash"
        );
        assert!(db.delete_user("demo").unwrap());
        assert!(db.get_user("demo").unwrap().is_none());
        assert!(!db.delete_user("demo").unwrap());
    }

    #[test]
    fn idempotency_key_is_scoped_and_content_checked() {
        let (_dir, db) = db();
        let user = add_user(&db, "demo");
        let files = [NewJobFile {
            path: "a.bin".into(),
            url: "https://example.org/a.bin".into(),
            sha256: None,
        }];
        let first = db
            .create_job(user, &files, "fp-1", Some("key-1"), 100)
            .unwrap();
        let CreateJobOutcome::Created(first_id) = first else {
            panic!("expected created");
        };
        let second = db
            .create_job(user, &files, "fp-1", Some("key-1"), 100)
            .unwrap();
        assert_eq!(second, CreateJobOutcome::Existing(first_id));
        let conflict = db.create_job(user, &files, "fp-2", Some("key-1"), 100);
        assert!(matches!(conflict, Err(DbError::IdempotencyConflict)));
        let other_user = add_user(&db, "other");
        let scoped = db
            .create_job(other_user, &files, "fp-1", Some("key-1"), 100)
            .unwrap();
        assert!(matches!(scoped, CreateJobOutcome::Created(_)));
    }

    #[test]
    fn deleting_a_file_transitions_job_and_hides_it() {
        let (_dir, db) = db();
        let user = add_user(&db, "demo");
        let job = create_job(&db, user);
        let file = db.get_job_files(job).unwrap().remove(0);
        let blob = db
            .ensure_blob(&"a".repeat(64), 10, "blobs/aa/file", 100)
            .unwrap();
        db.finish_file(file.id, job, &"a".repeat(64), 10, blob, 100)
            .unwrap();
        db.publish_job(job, "m_1_x", 10, 100).unwrap();

        assert_eq!(
            db.list_published_files(user, None, 10, None).unwrap().len(),
            1
        );
        assert_eq!(
            db.delete_file(user, file.id, 200).unwrap(),
            DeleteOutcome::Deleted {
                job_id: job,
                remaining: 0
            }
        );
        assert_eq!(
            db.delete_file(user, file.id, 200).unwrap(),
            DeleteOutcome::AlreadyDeleted { job_id: job }
        );
        assert_eq!(db.get_job_unscoped(job).unwrap().unwrap().status, "removed");
        assert!(db.list_jobs(user, None, 10).unwrap().is_empty());
        assert!(db
            .list_published_files(user, None, 10, None)
            .unwrap()
            .is_empty());
        // The tombstone releases the blob reference.
        assert_eq!(db.blob_ref_count(blob).unwrap(), 0);
        assert!(db.delete_blob_if_unreferenced(blob).unwrap());
    }

    #[test]
    fn removing_failed_job_releases_only_its_own_blob_references() {
        let (_dir, db) = db();
        let user = add_user(&db, "demo");
        let ready = create_job(&db, user);
        let failed = create_job(&db, user);
        let sha = "a".repeat(64);
        let blob = db.ensure_blob(&sha, 10, "blobs/aa/file", 100).unwrap();
        for job in [ready, failed] {
            let file = db.get_job_files(job).unwrap().remove(0);
            db.finish_file(file.id, job, &sha, 10, blob, 100).unwrap();
        }
        db.publish_job(ready, "m_1_x", 10, 100).unwrap();
        db.set_job_verifying(failed, 110).unwrap();
        assert_eq!(
            db.delete_job(user, failed, 120).unwrap(),
            DeleteJobOutcome::NotRemovable
        );
        assert_eq!(db.blob_ref_count(blob).unwrap(), 2);
        db.fail_job(failed, "verification failed", 130).unwrap();
        assert_eq!(
            db.delete_job(user, failed, 140).unwrap(),
            DeleteJobOutcome::Deleted
        );
        assert_eq!(db.blob_ref_count(blob).unwrap(), 1);
        assert!(!db.delete_blob_if_unreferenced(blob).unwrap());
        let visible = db.list_jobs(user, None, 10).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, ready);
        assert_eq!(db.manifest_files_for_job(ready).unwrap().len(), 1);
    }

    #[test]
    fn published_list_orders_and_paginates_by_cursor() {
        let (_dir, db) = db();
        let user = add_user(&db, "demo");
        let mut job_ids = Vec::new();
        for index in 0..3 {
            let job = create_job(&db, user);
            let file = db.get_job_files(job).unwrap().remove(0);
            let sha = format!("{:064x}", index);
            let blob = db
                .ensure_blob(&sha, 10, &format!("blobs/x{index}"), 100 + index as i64)
                .unwrap();
            db.finish_file(file.id, job, &sha, 10, blob, 1000 + index as i64)
                .unwrap();
            db.publish_job(job, &format!("m_{job}_x"), 10, 1000 + index as i64)
                .unwrap();
            job_ids.push(job);
        }
        let page = db.list_published_files(user, None, 2, None).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].path, "a.bin");
        assert!(page[0].cached_at >= page[1].cached_at);
        let cursor = (page[1].cached_at, page[1].file_id);
        let next = db
            .list_published_files(user, Some(cursor), 2, None)
            .unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(
            db.list_published_files(user, None, 10, Some("a.bin"))
                .unwrap()
                .len(),
            3
        );
        assert!(db
            .list_published_files(user, None, 10, Some("missing"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_new_fetch_attempt_clears_the_previous_length_and_progress() {
        let (_dir, db) = db();
        let user = add_user(&db, "demo");
        let job = create_job(&db, user);
        let file = db.get_job_files(job).unwrap().remove(0);
        db.set_file_fetching(file.id).unwrap();
        db.set_file_size(file.id, 1000).unwrap();
        db.set_file_progress(file.id, 123).unwrap();

        db.set_file_fetching(file.id).unwrap();
        let file_row = db.get_job_file(job, "a.bin").unwrap().unwrap();
        assert_eq!(file_row.status, "fetching");
        assert_eq!(file_row.size, None);
        assert_eq!(file_row.bytes_done, 0);
    }

    #[test]
    fn recovery_requeues_unfinished_jobs_and_resets_the_in_flight_file() {
        let (_dir, db) = db();
        let user = add_user(&db, "demo");
        let job = create_job(&db, user);
        let file = db.get_job_files(job).unwrap().remove(0);
        db.set_file_fetching(file.id).unwrap();
        db.set_file_size(file.id, 1000).unwrap();
        db.set_file_progress(file.id, 123).unwrap();
        db.set_job_fetching(job, 150).unwrap();

        let recovered = db.recover_jobs(200).unwrap();
        assert_eq!(recovered, vec![job]);
        let job_row = db.get_job_unscoped(job).unwrap().unwrap();
        assert_eq!(job_row.status, "queued");
        let file_row = db.get_job_file(job, "a.bin").unwrap().unwrap();
        assert_eq!(file_row.status, "pending");
        assert_eq!(file_row.size, None);
        assert_eq!(file_row.bytes_done, 0);
    }
}
