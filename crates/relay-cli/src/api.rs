//! Authenticated HTTP client for the relay-server API.

use std::net::IpAddr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use relay_protocol::{
    ErrorPayload, FileListResponse, FileMetaResponse, JobCreatedResponse, JobListResponse,
    JobStatusResponse, LoginRequest, LoginResponse, Manifest, ManifestResponse,
};
use reqwest::header::{ACCEPT_ENCODING, RANGE};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use url::Url;

use crate::config::normalize_proxy_settings;

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: Option<StatusCode>,
    pub code: String,
    pub message: String,
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub fn network(error: reqwest::Error) -> Self {
        Self {
            status: None,
            code: String::from("network"),
            message: format!("无法连接服务器：{error}"),
            retry_after: None,
        }
    }

    pub fn decode(error: reqwest::Error) -> Self {
        Self {
            status: None,
            code: String::from("invalid_response"),
            message: format!("服务器响应无法解析：{error}"),
            retry_after: None,
        }
    }

    pub fn is_unauthorized(&self) -> bool {
        self.status == Some(StatusCode::UNAUTHORIZED)
    }

    pub fn is_network(&self) -> bool {
        self.status.is_none() && self.code == "network"
    }

    pub fn is_retryable(&self) -> bool {
        match self.status {
            None => self.code == "network",
            Some(status) => {
                status == StatusCode::TOO_MANY_REQUESTS
                    || status == StatusCode::REQUEST_TIMEOUT
                    || status.is_server_error()
            }
        }
    }

    pub fn is_code(&self, status: StatusCode, code: &str) -> bool {
        self.status == Some(status) && self.code == code
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

async fn parse_error(response: Response) -> ApiError {
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let body = response.text().await.unwrap_or_default();
    if let Ok(payload) = serde_json::from_str::<ErrorPayload>(&body) {
        return ApiError {
            status: Some(status),
            code: payload.error.code,
            message: payload.error.message,
            retry_after,
        };
    }
    ApiError {
        status: Some(status),
        code: String::from("http_error"),
        message: format!("服务器返回 HTTP {status}"),
        retry_after,
    }
}

#[derive(Debug, Clone)]
pub struct ApiClient {
    base: Url,
    token: Option<String>,
    client: Client,
}

impl ApiClient {
    pub fn new(server: &str, token: Option<String>, concurrency: usize) -> Result<Self> {
        Self::new_with_proxy(server, token, concurrency, None, None, None)
    }

    pub fn new_with_proxy(
        server: &str,
        token: Option<String>,
        concurrency: usize,
        proxy: Option<&str>,
        proxy_username: Option<&str>,
        proxy_password: Option<&str>,
    ) -> Result<Self> {
        let trimmed = server.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            bail!("服务器地址为空");
        }
        let base = Url::parse(trimmed).with_context(|| format!("服务器地址无效：{server}"))?;
        let host = base
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("服务器地址缺少主机名"))?;
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<IpAddr>()
                .map(|address| address.is_loopback())
                .unwrap_or(false);
        match base.scheme() {
            "https" => {}
            "http" => {
                if !loopback {
                    eprintln!(
                        "警告：正在使用明文 HTTP 连接 {trimmed}。登录密码、会话令牌和下载内容不会被加密，仅建议在可信网络或内网中使用；公网部署建议使用 Caddy 等提供 HTTPS。"
                    );
                }
            }
            other => bail!("不支持的服务器协议 {other}，请使用 http 或 https"),
        }
        let (proxy, proxy_username, proxy_password) =
            normalize_proxy_settings(proxy, proxy_username, proxy_password)?;
        let mut builder = Client::builder();
        if let Some(proxy_url) = proxy.as_deref() {
            let mut configured_proxy = reqwest::Proxy::all(proxy_url).context("创建代理失败")?;
            if let (Some(username), Some(password)) =
                (proxy_username.as_deref(), proxy_password.as_deref())
            {
                configured_proxy = configured_proxy.basic_auth(username, password);
            }
            builder = builder.proxy(configured_proxy);
        }
        let client = builder
            .http1_only()
            .pool_max_idle_per_host(concurrency.max(1))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(180))
            .user_agent(concat!("model-relay/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("创建 HTTP 客户端失败")?;
        Ok(Self {
            base,
            token,
            client,
        })
    }

    pub fn server(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base.as_str().trim_end_matches('/'), path)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, ApiError> {
        let request = match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        };
        let response = request.send().await.map_err(ApiError::network)?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(parse_error(response).await)
        }
    }

    async fn send_json<T>(&self, request: RequestBuilder) -> Result<T, ApiError>
    where
        T: serde::de::DeserializeOwned,
    {
        let response = self.send(request).await?;
        response.json::<T>().await.map_err(ApiError::decode)
    }

    pub async fn login(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<LoginResponse, ApiError> {
        let request = self
            .client
            .post(self.endpoint("/v1/auth/login"))
            .json(&LoginRequest {
                username: username.to_owned(),
                password: password.to_owned(),
            })
            .header(ACCEPT_ENCODING, "identity");
        let login: LoginResponse = self.send_json(request).await?;
        self.token = Some(login.token.clone());
        Ok(login)
    }

    pub async fn logout(&self) -> Result<(), ApiError> {
        let request = self.client.post(self.endpoint("/v1/auth/logout"));
        let _ = self.send(request).await?;
        Ok(())
    }

    pub async fn list_files(
        &self,
        cursor: Option<&str>,
        limit: u32,
        query: Option<&str>,
    ) -> Result<FileListResponse, ApiError> {
        let mut request = self
            .client
            .get(self.endpoint("/v1/files"))
            .query(&[("limit", format!("{limit}"))]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        if let Some(query) = query {
            request = request.query(&[("q", query)]);
        }
        self.send_json(request).await
    }

    pub async fn delete_file(&self, file_id: &str) -> Result<(), ApiError> {
        let request = self
            .client
            .delete(self.endpoint(&format!("/v1/files/{file_id}")));
        let _ = self.send(request).await?;
        Ok(())
    }

    pub async fn create_job(
        &self,
        manifest: &Manifest,
        idempotency_key: &str,
    ) -> Result<JobCreatedResponse, ApiError> {
        let request = self
            .client
            .post(self.endpoint("/v1/jobs"))
            .header("idempotency-key", idempotency_key)
            .header(ACCEPT_ENCODING, "identity")
            .json(manifest);
        self.send_json(request).await
    }

    pub async fn list_jobs(
        &self,
        cursor: Option<&str>,
        limit: u32,
    ) -> Result<JobListResponse, ApiError> {
        let mut request = self
            .client
            .get(self.endpoint("/v1/jobs"))
            .query(&[("limit", limit)]);
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        self.send_json(request).await
    }

    pub async fn job_status(&self, job_id: &str) -> Result<JobStatusResponse, ApiError> {
        let request = self
            .client
            .get(self.endpoint(&format!("/v1/jobs/{job_id}")));
        self.send_json(request).await
    }

    async fn post_job_action(&self, job_id: &str, action: &str) -> Result<(), ApiError> {
        let request = self
            .client
            .post(self.endpoint(&format!("/v1/jobs/{job_id}/{action}")));
        self.send(request).await?;
        Ok(())
    }

    pub async fn pause_job(&self, job_id: &str) -> Result<(), ApiError> {
        self.post_job_action(job_id, "pause").await
    }

    pub async fn resume_job(&self, job_id: &str) -> Result<(), ApiError> {
        self.post_job_action(job_id, "resume").await
    }

    pub async fn cancel_job(&self, job_id: &str) -> Result<(), ApiError> {
        self.post_job_action(job_id, "cancel").await
    }

    pub async fn delete_job(&self, job_id: &str) -> Result<(), ApiError> {
        let request = self
            .client
            .delete(self.endpoint(&format!("/v1/jobs/{job_id}")));
        self.send(request).await?;
        Ok(())
    }

    pub async fn job_manifest(&self, job_id: &str) -> Result<ManifestResponse, ApiError> {
        let request = self
            .client
            .get(self.endpoint(&format!("/v1/jobs/{job_id}/manifest")));
        self.send_json(request).await
    }

    pub async fn file_meta(&self, file_id: &str) -> Result<FileMetaResponse, ApiError> {
        let request = self
            .client
            .get(self.endpoint(&format!("/v1/files/{file_id}/meta")));
        self.send_json(request).await
    }

    pub async fn open_range(
        &self,
        file_id: &str,
        start: u64,
        end_inclusive: u64,
    ) -> Result<Response, ApiError> {
        let request = self
            .client
            .get(self.endpoint(&format!("/v1/files/{file_id}")))
            .header(RANGE, format!("bytes={start}-{end_inclusive}"))
            .header(ACCEPT_ENCODING, "identity");
        self.send(request).await
    }

    pub async fn open_full(&self, file_id: &str) -> Result<Response, ApiError> {
        let request = self
            .client
            .get(self.endpoint(&format!("/v1/files/{file_id}")))
            .header(ACCEPT_ENCODING, "identity");
        self.send(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_endpoints() {
        assert!(ApiClient::new("http://relay.example.org:8080", None, 4).is_ok());
        assert!(ApiClient::new("https://relay.example.org", None, 4).is_ok());
        assert!(ApiClient::new("ftp://relay.example.org", None, 4).is_err());
    }

    #[test]
    fn accepts_authenticated_http_and_socks_proxies() {
        assert!(ApiClient::new_with_proxy(
            "https://relay.example.org",
            None,
            4,
            Some("http://proxy.example.org:8080"),
            Some("demo"),
            Some("secret"),
        )
        .is_ok());
        assert!(ApiClient::new_with_proxy(
            "https://relay.example.org",
            None,
            4,
            Some("socks5h://proxy.example.org:1080"),
            None,
            None,
        )
        .is_ok());
    }

    #[tokio::test]
    async fn sends_basic_auth_to_an_authenticated_http_proxy() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            loop {
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(count > 0, "proxy connection closed before request headers");
                request.extend_from_slice(&buffer[..count]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8(request).unwrap();
            let expected = format!(
                "proxy-authorization: basic {}",
                STANDARD.encode("alice:secret")
            )
            .to_ascii_lowercase();
            assert!(request
                .lines()
                .any(|line| line.to_ascii_lowercase() == expected));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });

        let proxy_url = format!("http://{address}");
        let api = ApiClient::new_with_proxy(
            "http://relay.example.org",
            None,
            1,
            Some(&proxy_url),
            Some("alice"),
            Some("secret"),
        )
        .unwrap();
        let response = api.client.get("http://example.org/").send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        proxy.await.unwrap();
    }
}
