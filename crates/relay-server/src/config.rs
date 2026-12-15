//! Server configuration: flags for the listener/storage plus resource and
//! source-policy limits from the environment.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_SOURCE_CONNECTIONS: usize = 4;

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    /// Hosts the fetcher may contact. Empty means "no source is allowed".
    /// Entries support `*` and `*.example.com` wildcards.
    pub allowed_source_hosts: Vec<String>,
    /// Development/acceptance escape hatch: allow `http://` and private source
    /// addresses. Never enable this on a public deployment.
    pub allow_private_sources: bool,
    /// Allow plain `http://` upstream sources on allow-listed public hosts.
    /// Integrity still depends on the optional manifest SHA-256.
    pub allow_http_sources: bool,
    pub max_job_bytes: u64,
    pub max_cache_bytes: u64,
    pub max_jobs_in_flight: usize,
    /// Maximum concurrent upstream requests per file. One disables Range reads.
    pub source_connections: usize,
    pub max_files_per_job: usize,
    pub max_active_downloads: usize,
    pub session_ttl_seconds: i64,
    pub min_free_bytes: u64,
    /// Optional human-manageable package tree. When set, each published job is
    /// additionally materialised under this root.
    pub package_dir: Option<PathBuf>,
    /// Per-host upstream tokens (`host=token`), attached only to same-origin
    /// requests and never forwarded across redirects.
    pub source_tokens: Vec<(String, String)>,
}

impl Config {
    pub fn from_env(
        listen: SocketAddr,
        data_dir: PathBuf,
        package_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        let allowed_source_hosts = env_list("RELAY_ALLOWED_SOURCE_HOSTS");
        let allow_private_sources = env_bool("RELAY_ALLOW_PRIVATE_SOURCES", false)?;
        let allow_http_sources = env_bool("RELAY_ALLOW_HTTP_SOURCES", false)?;
        let max_job_bytes = env_u64("RELAY_MAX_JOB_BYTES", 200 * 1024 * 1024 * 1024)?;
        let max_cache_bytes = env_u64("RELAY_MAX_CACHE_BYTES", 1024 * 1024 * 1024 * 1024)?;
        let max_jobs_in_flight = env_usize("RELAY_MAX_JOBS_IN_FLIGHT", 2)?;
        let source_connections = env_u64(
            "RELAY_SOURCE_CONNECTIONS",
            DEFAULT_SOURCE_CONNECTIONS as u64,
        )?;
        if !(1..=8).contains(&source_connections) {
            return Err("RELAY_SOURCE_CONNECTIONS 必须在 1 到 8 之间".to_owned());
        }
        let max_files_per_job = env_usize("RELAY_MAX_FILES_PER_JOB", 5000)?;
        let max_active_downloads = env_usize("RELAY_MAX_ACTIVE_DOWNLOADS", 64)?;
        let session_ttl_seconds = env_u64("RELAY_SESSION_TTL_SECONDS", 30 * 24 * 3600)? as i64;
        let min_free_bytes = env_u64("RELAY_MIN_FREE_BYTES", 1024 * 1024 * 1024)?;
        let source_tokens = env_source_tokens("RELAY_SOURCE_TOKENS");

        if max_jobs_in_flight == 0 {
            return Err("RELAY_MAX_JOBS_IN_FLIGHT 必须大于 0".to_owned());
        }
        if max_active_downloads == 0 {
            return Err("RELAY_MAX_ACTIVE_DOWNLOADS 必须大于 0".to_owned());
        }

        Ok(Self {
            listen,
            data_dir,
            allowed_source_hosts,
            allow_private_sources,
            allow_http_sources,
            max_job_bytes,
            max_cache_bytes,
            max_jobs_in_flight,
            source_connections: source_connections as usize,
            max_files_per_job,
            max_active_downloads,
            session_ttl_seconds,
            min_free_bytes,
            package_dir,
            source_tokens,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("relay.sqlite3")
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.data_dir.join("blobs")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.data_dir.join("tmp")
    }

    pub fn fetch_timeout(&self) -> Duration {
        Duration::from_secs(90)
    }

    /// Whether the configured allow-list permits this host.
    pub fn allows_host(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        self.allowed_source_hosts
            .iter()
            .any(|pattern| host_matches(pattern, &host))
    }

    pub fn token_for(&self, host: &str) -> Option<&str> {
        self.source_tokens
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(host))
            .map(|(_, token)| token.as_str())
    }
}

fn host_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    if pattern == "*" {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix("*.") {
        return host == suffix || host.ends_with(&format!(".{suffix}"));
    }
    pattern == host
}

fn env_list(name: &str) -> Vec<String> {
    match std::env::var(name) {
        Ok(value) => value
            .split(',')
            .map(|item| item.trim().to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn env_u64(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("{name} 必须是整数：{value}")),
        _ => Ok(default),
    }
}

fn env_usize(name: &str, default: usize) -> Result<usize, String> {
    Ok(env_u64(name, default as u64)? as usize)
}

fn env_bool(name: &str, default: bool) -> Result<bool, String> {
    match std::env::var(name) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" | "" => Ok(false),
            other => Err(format!("{name} 不是合法布尔值：{other}")),
        },
        Err(_) => Ok(default),
    }
}

fn env_source_tokens(name: &str) -> Vec<(String, String)> {
    env_list(name)
        .into_iter()
        .filter_map(|entry| {
            let (host, token) = entry.split_once('=')?;
            let host = host.trim().to_ascii_lowercase();
            let token = token.trim();
            if host.is_empty() || token.is_empty() {
                None
            } else {
                Some((host, token.to_owned()))
            }
        })
        .collect()
}

/// Test helper: a fully isolated configuration for a temporary data directory.
pub fn test_config(data_dir: &Path, allowed_hosts: Vec<String>) -> Config {
    Config {
        listen: "127.0.0.1:0".parse().expect("valid listen addr"),
        data_dir: data_dir.to_path_buf(),
        allowed_source_hosts: allowed_hosts,
        allow_private_sources: true,
        allow_http_sources: false,
        max_job_bytes: 64 * 1024 * 1024,
        max_cache_bytes: 256 * 1024 * 1024,
        max_jobs_in_flight: 2,
        source_connections: DEFAULT_SOURCE_CONNECTIONS,
        max_files_per_job: 100,
        max_active_downloads: 64,
        session_ttl_seconds: 3600,
        min_free_bytes: 0,
        package_dir: None,
        source_tokens: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::host_matches;

    #[test]
    fn host_wildcards_match_only_subdomains() {
        assert!(host_matches("*", "anything.example"));
        assert!(host_matches("example.org", "example.org"));
        assert!(host_matches("*.example.org", "example.org"));
        assert!(host_matches("*.example.org", "cdn.example.org"));
        assert!(!host_matches("*.example.org", "evil-example.org"));
        assert!(!host_matches("example.org", "example.org.evil.net"));
    }
}
