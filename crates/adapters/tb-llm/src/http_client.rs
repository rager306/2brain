//! Pure-Rust HTTP client: `hyper 1` + `hyper-rustls` (ring, webpki roots).
//!
//! * `https://` goes through an HTTPS-only connector (no downgrade, TLS 1.2/1.3).
//! * `http://` goes through a plain connector and is reachable only with an endpoint
//!   that passed [`crate::egress`] validation (loopback; `cfg(test)` mock servers).
//! * Redirects are never followed (a `3xx` is a non-retryable failure).
//! * Deterministic capped exponential backoff on `429/500/502/503/504` and transport
//!   errors; immediate fail-closed on every other non-2xx status.
//! * Error snippets are bounded to 512 bytes and scrubbed of sensitive header values.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use http::{HeaderValue, Method, Request};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::Value;
use tb_app::llm_port::LlmError;

use crate::egress::RedactedSecret;

/// Maximum bytes of an error body echoed into [`LlmError`] messages.
pub const ERROR_SNIPPET_BYTES: usize = 512;
/// Bytes of an error body read before scrubbing and truncating.
const ERROR_READ_BYTES: usize = 4096;

/// Retry, timeout and size limits.
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    /// Retries after the first attempt.
    pub max_retries: u32,
    /// Delay before the first retry; doubles per retry.
    pub base_delay: Duration,
    /// Cap on any single delay (also caps `Retry-After`).
    pub max_delay: Duration,
    /// Deadline for one attempt, including reading the body.
    pub request_timeout: Duration,
    /// Cap on a successful response body.
    pub max_response_bytes: usize,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
            request_timeout: Duration::from_secs(120),
            max_response_bytes: 64 * 1024 * 1024,
        }
    }
}

impl RetryPolicy {
    /// Deterministic delay before retry number `retry` (0-based).
    #[must_use]
    pub fn backoff(&self, retry: u32) -> Duration {
        let factor = 1u32.checked_shl(retry.min(20)).unwrap_or(u32::MAX);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }

    /// Delay before retry number `retry` with `0..=25%` jitter to avoid `429`/`529` thundering herds.
    #[must_use]
    pub fn backoff_jittered(&self, retry: u32) -> Duration {
        let base = self.backoff(retry);
        let jitter = base.saturating_mul(jitter_quarter_pct()) / 100;
        base.saturating_add(jitter).min(self.max_delay)
    }
}

fn jitter_quarter_pct() -> u32 {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    nanos.wrapping_add(seq.wrapping_mul(17)) % 26
}

/// A request description reusable across retries.
#[derive(Clone)]
pub struct HttpRequest {
    method: Method,
    url: String,
    headers: Vec<(&'static str, String)>,
    sensitive: Vec<String>,
    content_type: Option<String>,
    body: Bytes,
}

impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("body_bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

impl HttpRequest {
    #[must_use]
    pub fn get(url: String) -> Self {
        Self {
            method: Method::GET,
            url,
            headers: Vec::new(),
            sensitive: Vec::new(),
            content_type: None,
            body: Bytes::new(),
        }
    }

    pub fn post_json(url: String, body: &Value) -> Result<Self, LlmError> {
        let bytes = serde_json::to_vec(body)
            .map_err(|e| LlmError::Parse(format!("encode request: {e}")))?;
        Ok(Self {
            method: Method::POST,
            url,
            headers: Vec::new(),
            sensitive: Vec::new(),
            content_type: Some("application/json".to_string()),
            body: Bytes::from(bytes),
        })
    }

    pub fn post_multipart(
        url: String,
        fields: &[(&str, &str)],
        file: &FilePart<'_>,
    ) -> Result<Self, LlmError> {
        let (content_type, body) = multipart_body(fields, file)?;
        Ok(Self {
            method: Method::POST,
            url,
            headers: Vec::new(),
            sensitive: Vec::new(),
            content_type: Some(content_type),
            body: Bytes::from(body),
        })
    }

    /// Add a non-secret header.
    #[must_use]
    pub fn header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }

    /// Add a header carrying `secret` (marked sensitive, scrubbed from error snippets).
    #[must_use]
    pub fn secret_header(
        mut self,
        name: &'static str,
        prefix: &str,
        secret: &RedactedSecret,
    ) -> Self {
        self.sensitive.push(secret.expose().to_string());
        self.headers
            .push((name, format!("{prefix}{}", secret.expose())));
        self
    }

    /// `Authorization: Bearer <secret>`.
    #[must_use]
    pub fn bearer(self, secret: &RedactedSecret) -> Self {
        self.secret_header(AUTHORIZATION.as_str(), "Bearer ", secret)
    }

    fn build(&self) -> Result<Request<Full<Bytes>>, LlmError> {
        let mut builder = Request::builder()
            .method(self.method.clone())
            .uri(&self.url);
        if let Some(ct) = &self.content_type {
            builder = builder.header(CONTENT_TYPE, ct);
        }
        for (name, value) in &self.headers {
            let mut hv = HeaderValue::from_str(value).map_err(|_| {
                LlmError::PolicyViolation(format!("invalid header value for {name}"))
            })?;
            if self.sensitive.iter().any(|s| value.contains(s.as_str())) {
                hv.set_sensitive(true);
            }
            builder = builder.header(*name, hv);
        }
        builder
            .body(Full::new(self.body.clone()))
            .map_err(|e| LlmError::PolicyViolation(format!("invalid request: {e}")))
    }

    fn is_plain_http(&self) -> bool {
        self.url.starts_with("http://")
    }

    fn is_http_or_https(&self) -> bool {
        self.is_plain_http() || self.url.starts_with("https://")
    }

    fn scrub(&self, text: &str) -> String {
        let mut out = text.to_string();
        for secret in &self.sensitive {
            out = out.replace(secret.as_str(), "<redacted>");
        }
        out
    }
}

/// A successful (2xx) response.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Bytes,
}

impl HttpResponse {
    /// Parse the body as JSON.
    pub fn json(&self) -> Result<Value, LlmError> {
        serde_json::from_slice(&self.body)
            .map_err(|e| LlmError::Parse(format!("invalid JSON: {e}")))
    }
}

/// File part of a `multipart/form-data` upload.
pub struct FilePart<'a> {
    pub field: &'a str,
    pub filename: &'a str,
    pub content_type: &'a str,
    pub data: &'a [u8],
}

fn header_safe(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(|c| c.is_control() || c == '"' || c == '\\')
}

/// Encode a `multipart/form-data` body; returns `(content_type, body)`.
pub fn multipart_body(
    fields: &[(&str, &str)],
    file: &FilePart<'_>,
) -> Result<(String, Vec<u8>), LlmError> {
    let ok = fields.iter().all(|(n, _)| header_safe(n))
        && header_safe(file.field)
        && header_safe(file.filename)
        && header_safe(file.content_type);
    if !ok {
        return Err(LlmError::PolicyViolation(
            "multipart field names must not contain quotes or control characters".to_string(),
        ));
    }
    let mut counter = 0u32;
    let boundary = loop {
        let candidate = format!("----2brain-llm-{counter:08x}");
        let needle = candidate.as_bytes();
        let clash = file.data.windows(needle.len()).any(|w| w == needle)
            || fields.iter().any(|(_, v)| v.contains(&candidate));
        if !clash {
            break candidate;
        }
        counter += 1;
    };
    let mut body = Vec::with_capacity(file.data.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            file.field, file.filename, file.content_type
        )
        .as_bytes(),
    );
    body.extend_from_slice(file.data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Ok((format!("multipart/form-data; boundary={boundary}"), body))
}

enum Failure {
    Retry {
        error: LlmError,
        retry_after: Option<Duration>,
    },
    Fatal(LlmError),
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504 | 529)
}

type TlsClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;
type PlainClient = Client<HttpConnector, Full<Bytes>>;

/// Retrying HTTP client (cheap to clone).
#[derive(Clone)]
pub struct HttpClient {
    tls: TlsClient,
    plain: PlainClient,
    policy: RetryPolicy,
}

impl HttpClient {
    /// Build with the default [`RetryPolicy`].
    pub fn new() -> Result<Self, LlmError> {
        Self::with_policy(RetryPolicy::default())
    }

    pub fn with_policy(policy: RetryPolicy) -> Result<Self, LlmError> {
        #[expect(
            deprecated,
            reason = "ring avoids aws-lc-sys CMake and OpenSSL-licensed build deps in MIT-only workspace"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(provider)
            .map_err(|e| LlmError::Transport(format!("TLS configuration failed: {e}")))?
            .https_only()
            .enable_http1()
            .enable_http2()
            .build();
        let tls = Client::builder(TokioExecutor::new()).build(connector);
        let plain = Client::builder(TokioExecutor::new()).build(HttpConnector::new());
        Ok(Self { tls, plain, policy })
    }

    #[must_use]
    pub fn request_timeout(&self) -> Duration {
        self.policy.request_timeout
    }

    #[must_use]
    pub fn retry_backoff_for(&self, retry: u32) -> Option<Duration> {
        (retry < self.policy.max_retries).then(|| self.policy.backoff_jittered(retry))
    }

    /// Send with retries. Returns only 2xx responses.
    pub async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, LlmError> {
        if !req.is_http_or_https() {
            return Err(LlmError::PolicyViolation(
                "request URL must be http:// or https://".to_string(),
            ));
        }
        let mut retry = 0u32;
        loop {
            match self.attempt(req).await {
                Ok(resp) => return Ok(resp),
                Err(Failure::Fatal(e)) => return Err(e),
                Err(Failure::Retry { error, retry_after }) => {
                    if retry >= self.policy.max_retries {
                        return Err(error);
                    }
                    let delay = retry_after.map_or_else(
                        || self.policy.backoff_jittered(retry),
                        |d| d.min(self.policy.max_delay),
                    );
                    tokio::time::sleep(delay).await;
                    retry += 1;
                }
            }
        }
    }

    /// Send a single HTTP attempt bounded by `timeout` (no automatic retry loop).
    /// Used by fallback chains such as `gemini-decision-2 -> gemini-decision-1` so a 404/429
    /// can fail over within remaining deadline headroom instead of retrying the same model.
    pub async fn send_once_with_timeout(
        &self,
        req: &HttpRequest,
        timeout: Duration,
    ) -> Result<HttpResponse, LlmError> {
        if !req.is_http_or_https() {
            return Err(LlmError::PolicyViolation(
                "request URL must be http:// or https://".to_string(),
            ));
        }
        match self.attempt_with_timeout(req, timeout).await {
            Ok(resp) => Ok(resp),
            Err(Failure::Fatal(e) | Failure::Retry { error: e, .. }) => Err(e),
        }
    }

    async fn attempt(&self, req: &HttpRequest) -> Result<HttpResponse, Failure> {
        self.attempt_with_timeout(req, self.policy.request_timeout)
            .await
    }

    async fn attempt_with_timeout(
        &self,
        req: &HttpRequest,
        timeout: Duration,
    ) -> Result<HttpResponse, Failure> {
        let request = req.build().map_err(Failure::Fatal)?;
        let cap = self.policy.max_response_bytes;
        let work = async {
            let response = if req.is_plain_http() {
                self.plain.request(request).await
            } else {
                self.tls.request(request).await
            }
            .map_err(|e| Failure::Retry {
                error: LlmError::Transport(format!("request failed: {e}")),
                retry_after: None,
            })?;
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            if (200..300).contains(&status) {
                let (body, truncated) = read_capped(response.into_body(), cap).await?;
                if truncated {
                    return Err(Failure::Fatal(LlmError::Parse(format!(
                        "response body exceeds {cap} bytes"
                    ))));
                }
                return Ok(HttpResponse {
                    status,
                    body: Bytes::from(body),
                });
            }
            let (body, _) = read_capped(response.into_body(), ERROR_READ_BYTES)
                .await
                .unwrap_or_default();
            let message = snippet(&req.scrub(&String::from_utf8_lossy(&body)));
            if retryable_status(status) {
                Err(Failure::Retry {
                    error: LlmError::RetryableHttp { status, message },
                    retry_after,
                })
            } else {
                Err(Failure::Fatal(LlmError::NonRetryableHttp {
                    status,
                    message,
                }))
            }
        };
        tokio::time::timeout(timeout, work)
            .await
            .unwrap_or_else(|_| {
                Err(Failure::Retry {
                    error: LlmError::Transport(format!("timed out after {timeout:?}")),
                    retry_after: None,
                })
            })
    }
}

async fn read_capped(mut body: Incoming, cap: usize) -> Result<(Vec<u8>, bool), Failure> {
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| Failure::Retry {
            error: LlmError::Transport(format!("body read failed: {e}")),
            retry_after: None,
        })?;
        if let Ok(data) = frame.into_data() {
            let room = cap.saturating_sub(buf.len());
            if data.len() > room {
                buf.extend_from_slice(&data[..room]);
                return Ok((buf, true));
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok((buf, false))
}

/// Truncate to [`ERROR_SNIPPET_BYTES`] on a char boundary and flatten whitespace.
fn snippet(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.len() <= ERROR_SNIPPET_BYTES {
        return flat.to_string();
    }
    let mut end = ERROR_SNIPPET_BYTES;
    while !flat.is_char_boundary(end) {
        end -= 1;
    }
    flat[..end].to_string()
}
