//! Client configuration: TOML located per platform, with CLI overrides applied
//! by the caller (never persisted).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use relay_protocol::{DEFAULT_CHUNK_BYTES, DEFAULT_JOBS, MAX_CHUNK_BYTES, MAX_JOBS};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub download_dir: PathBuf,
    #[serde(default = "default_jobs")]
    pub jobs: usize,
    #[serde(default = "default_chunk_mb")]
    pub chunk_mb: u64,
    /// Proxy URL used for all client-to-relay requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Optional Basic authentication username for the proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_username: Option<String>,
    /// Optional Basic authentication password for the proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_password: Option<String>,
}

fn default_jobs() -> usize {
    DEFAULT_JOBS
}

fn default_chunk_mb() -> u64 {
    DEFAULT_CHUNK_BYTES / 1_000_000
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: String::new(),
            username: String::new(),
            download_dir: default_download_dir(),
            jobs: DEFAULT_JOBS,
            chunk_mb: default_chunk_mb(),
            proxy: None,
            proxy_username: None,
            proxy_password: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let mut config: Config = toml::from_str(&text)
                    .with_context(|| format!("配置文件格式错误：{}", path.display()))?;
                config.normalize()?;
                Ok(config)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let config = Config::default();
                config.validate()?;
                Ok(config)
            }
            Err(error) => {
                Err(error).with_context(|| format!("无法读取配置文件 {}", path.display()))
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut config = self.clone();
        config.normalize()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("无法创建配置目录 {}", parent.display()))?;
        }
        let text = toml::to_string_pretty(&config).context("序列化配置失败")?;
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, text)
            .with_context(|| format!("无法写入 {}", temporary.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))
                .with_context(|| format!("无法保护配置文件 {}", temporary.display()))?;
        }
        std::fs::rename(&temporary, path)
            .with_context(|| format!("无法保存配置文件 {}", path.display()))?;
        Ok(())
    }

    pub fn normalize(&mut self) -> Result<()> {
        self.server = self.server.trim().trim_end_matches('/').to_owned();
        self.username = self.username.trim().to_owned();
        let (proxy, username, password) = normalize_proxy_settings(
            self.proxy.as_deref(),
            self.proxy_username.as_deref(),
            self.proxy_password.as_deref(),
        )?;
        self.proxy = proxy;
        self.proxy_username = username;
        self.proxy_password = password;
        self.validate()
    }

    pub fn validate(&self) -> Result<()> {
        if self.jobs == 0 || self.jobs > MAX_JOBS {
            bail!("jobs 必须在 1-{MAX_JOBS} 之间");
        }
        if self.chunk_mb == 0 || self.chunk_mb > MAX_CHUNK_BYTES / 1_000_000 {
            bail!("chunk_mb 必须在 1-{} 之间", MAX_CHUNK_BYTES / 1_000_000);
        }
        normalize_proxy_settings(
            self.proxy.as_deref(),
            self.proxy_username.as_deref(),
            self.proxy_password.as_deref(),
        )?;
        Ok(())
    }

    pub fn chunk_size(&self) -> u64 {
        self.chunk_mb * 1_000_000
    }

    pub fn is_configured(&self) -> bool {
        !self.server.is_empty() && !self.username.is_empty()
    }
}

/// Normalize and validate the proxy settings used by the CLI and HTTP client.
pub fn normalize_proxy_settings(
    proxy: Option<&str>,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<(Option<String>, Option<String>, Option<String>)> {
    let proxy = proxy
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    if let Some(proxy) = &proxy {
        let parsed = Url::parse(proxy).context("代理地址无效")?;
        if parsed.host_str().is_none() {
            bail!("代理地址缺少主机名");
        }
        match parsed.scheme() {
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h" => {}
            other => bail!(
                "不支持的代理协议 {other}，请使用 http、https、socks4、socks4a、socks5 或 socks5h"
            ),
        }
    }

    let username = username
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let password = password
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    if username.is_some() != password.is_some() {
        bail!("代理用户名和代理密码必须同时配置");
    }
    if proxy.is_none() && (username.is_some() || password.is_some()) {
        bail!("配置代理认证前请先配置代理地址");
    }
    Ok((proxy, username, password))
}

pub fn resolve_config_path(explicit: Option<&Path>) -> Result<PathBuf> {
    match explicit {
        Some(path) => Ok(path.to_path_buf()),
        None => default_config_path(),
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.trim().is_empty() {
                return Ok(PathBuf::from(appdata)
                    .join("ModelRelay")
                    .join("config.toml"));
            }
        }
        if let Some(config_dir) = dirs::config_dir() {
            return Ok(config_dir.join("ModelRelay").join("config.toml"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(config_dir) = dirs::config_dir() {
            return Ok(config_dir.join("ModelRelay").join("config.toml"));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return Ok(PathBuf::from(xdg).join("model-relay").join("config.toml"));
            }
        }
        if let Some(home) = dirs::home_dir() {
            return Ok(home.join(".config").join("model-relay").join("config.toml"));
        }
    }
    bail!("无法确定默认配置目录，请使用 --config <路径> 指定")
}

pub fn default_download_dir() -> PathBuf {
    if let Some(downloads) = dirs::download_dir() {
        return downloads.join("ModelRelay");
    }
    if let Some(home) = dirs::home_dir() {
        return home.join("ModelRelay");
    }
    PathBuf::from("ModelRelay")
}

/// Resolve a possibly-relative download directory against the process CWD.
pub fn absolute_download_dir(config: &Config, override_dir: Option<&Path>) -> Result<PathBuf> {
    let raw = override_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| config.download_dir.clone());
    let dir = if raw.is_absolute() {
        raw
    } else {
        std::env::current_dir()
            .context("无法获取当前目录")?
            .join(raw)
    };
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_design() {
        let config = Config::default();
        assert_eq!(config.jobs, 16);
        assert_eq!(config.chunk_mb, 4);
        assert_eq!(config.chunk_size(), 4_000_000);
        config.validate().unwrap();
    }

    #[test]
    fn round_trips_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.server = String::from("https://relay.example.org");
        config.username = String::from("demo");
        config.download_dir = PathBuf::from(r"D:\Models");
        config.jobs = 8;
        config.chunk_mb = 2;
        config.proxy = Some("socks5://proxy.example.org:1080".into());
        config.proxy_username = Some("demo-proxy".into());
        config.proxy_password = Some("secret".into());
        config.save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.server, config.server);
        assert_eq!(loaded.username, "demo");
        assert_eq!(loaded.jobs, 8);
        assert_eq!(loaded.chunk_mb, 2);
        assert_eq!(
            loaded.proxy.as_deref(),
            Some("socks5://proxy.example.org:1080")
        );
        assert_eq!(loaded.proxy_username.as_deref(), Some("demo-proxy"));
        assert_eq!(loaded.proxy_password.as_deref(), Some("secret"));
    }

    #[test]
    fn rejects_out_of_range_values() {
        let mut config = Config::default();
        config.jobs = 0;
        assert!(config.validate().is_err());
        config.jobs = 16;
        config.chunk_mb = 999;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validates_proxy_schemes_and_credentials_as_a_pair() {
        let mut config = Config::default();
        config.proxy = Some("http://proxy.example.org:8080".into());
        config.proxy_username = Some("demo".into());
        assert!(config.validate().is_err());

        config.proxy_password = Some("secret".into());
        assert!(config.validate().is_ok());

        config.proxy = Some("ftp://proxy.example.org:21".into());
        assert!(config.validate().is_err());
    }
}
