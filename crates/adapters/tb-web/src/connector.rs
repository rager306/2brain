//! DNS-pinned `SocketAddr` + `tokio-rustls` + `hyper 1` HTTP/1.1 client with zero redirects,
//! `Accept-Encoding: identity`, header/buffer bounds, and streaming `<= 2 MiB` body caps.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HOST, USER_AGENT,
};
use http::{HeaderValue, Method, Request};
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use tb_app::ResearchPortError;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::ssrf::{MAX_FETCH_BYTES, ValidatedUrl, is_globally_routable_ip};

const ERROR_SNIPPET_BYTES: usize = 512;
const MAX_HTTP_HEADERS: usize = 100;
const MAX_HTTP_BUF_BYTES: usize = 64 * 1024;
const USER_AGENT_VALUE: &str = "2brain-research/0.8";

/// Completed bounded 2xx HTTP response.
#[derive(Clone, Debug)]
pub struct PinnedHttpResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Bytes,
    pub truncated: bool,
}

/// Request options for a DNS-pinned bounded GET call.
#[derive(Copy, Clone, Debug)]
pub struct PinnedGetOpts<'a> {
    pub headers: &'a [(&'a str, &'a str)],
    pub sensitive: &'a [&'a str],
    pub max_bytes: usize,
    pub timeout_ms: u64,
}

/// DNS-pinned HTTPS client reusing one `rustls` root-store config across requests.
#[derive(Clone)]
pub struct PinnedHttpClient {
    tls_config: Arc<rustls::ClientConfig>,
}

impl PinnedHttpClient {
    pub fn new() -> Result<Self, ResearchPortError> {
        #[expect(
            deprecated,
            reason = "ring avoids aws-lc-sys CMake and OpenSSL-licensed build deps in MIT-only workspace"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| ResearchPortError::Transport(format!("TLS versions failed: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            tls_config: Arc::new(config),
        })
    }

    /// Execute one bounded GET request wrapped in a single outer timeout covering
    /// DNS lookup + IP validation + TCP dial + TLS SNI handshake + HTTP headers + body.
    pub async fn get_pinned(
        &self,
        target: &ValidatedUrl,
        opts: PinnedGetOpts<'_>,
    ) -> Result<PinnedHttpResponse, ResearchPortError> {
        let cap = opts.max_bytes.clamp(1, MAX_FETCH_BYTES);
        let timeout = Duration::from_millis(opts.timeout_ms.max(1));
        let work = self.execute_get_pinned(target, opts, cap);
        tokio::time::timeout(timeout, work).await.map_err(|_| {
            ResearchPortError::Timeout(format!(
                "request to '{}' timed out after {} ms",
                target.host, opts.timeout_ms
            ))
        })?
    }

    async fn execute_get_pinned(
        &self,
        target: &ValidatedUrl,
        opts: PinnedGetOpts<'_>,
        cap: usize,
    ) -> Result<PinnedHttpResponse, ResearchPortError> {
        let pinned_addr = resolve_and_validate_addr(target).await?;
        let req = build_get_request(target, opts.headers)?;
        let tcp = TcpStream::connect(pinned_addr)
            .await
            .map_err(|e| ResearchPortError::Transport(format!("TCP connect failed: {e}")))?;

        let response = if target.plain_http_test {
            send_over_stream(TokioIo::new(tcp), req).await?
        } else {
            let sni = ServerName::try_from(target.host.clone()).map_err(|e| {
                ResearchPortError::PolicyViolation(format!("invalid TLS SNI host: {e}"))
            })?;
            let tls_stream = TlsConnector::from(Arc::clone(&self.tls_config))
                .connect(sni, tcp)
                .await
                .map_err(|e| ResearchPortError::Transport(format!("TLS handshake failed: {e}")))?;
            send_over_stream(TokioIo::new(tls_stream), req).await?
        };

        handle_response(response, cap, opts.sensitive).await
    }
}

async fn resolve_and_validate_addr(target: &ValidatedUrl) -> Result<SocketAddr, ResearchPortError> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((target.host.as_str(), target.port))
        .await
        .map_err(|e| {
            ResearchPortError::Transport(format!("DNS lookup failed for '{}': {e}", target.host))
        })?
        .collect();
    if addrs.is_empty() {
        return Err(ResearchPortError::SsrfBlocked(format!(
            "DNS returned zero addresses for '{}'",
            target.host
        )));
    }
    for addr in &addrs {
        let allowed = if target.plain_http_test {
            addr.ip().is_loopback()
        } else {
            is_globally_routable_ip(addr.ip())
        };
        if !allowed {
            return Err(ResearchPortError::SsrfBlocked(format!(
                "DNS for '{}' resolved to blocked IP '{}'",
                target.host,
                addr.ip()
            )));
        }
    }
    addrs
        .into_iter()
        .next()
        .ok_or_else(|| ResearchPortError::SsrfBlocked("no validated address".to_owned()))
}

fn build_get_request(
    target: &ValidatedUrl,
    extra_headers: &[(&str, &str)],
) -> Result<Request<Empty<Bytes>>, ResearchPortError> {
    let bracketed_host = if target.host.contains(':') {
        format!("[{}]", target.host)
    } else {
        target.host.clone()
    };
    let host_hdr = if target.plain_http_test {
        format!("{bracketed_host}:{}", target.port)
    } else {
        bracketed_host
    };
    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(&target.path_and_query)
        .header(HOST, host_hdr)
        .header(ACCEPT_ENCODING, "identity")
        .header(USER_AGENT, USER_AGENT_VALUE);
    for (name, val) in extra_headers {
        let hv = HeaderValue::from_str(val).map_err(|_| {
            ResearchPortError::PolicyViolation(format!("invalid header value for '{name}'"))
        })?;
        builder = builder.header(*name, hv);
    }
    builder
        .body(Empty::new())
        .map_err(|e| ResearchPortError::PolicyViolation(format!("invalid HTTP request: {e}")))
}

async fn send_over_stream<S>(
    io: TokioIo<S>,
    req: Request<Empty<Bytes>>,
) -> Result<http::Response<Incoming>, ResearchPortError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = http1::Builder::new()
        .max_buf_size(MAX_HTTP_BUF_BYTES)
        .max_headers(MAX_HTTP_HEADERS)
        .handshake(io)
        .await
        .map_err(|e| ResearchPortError::Transport(format!("HTTP/1.1 handshake failed: {e}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
        .send_request(req)
        .await
        .map_err(|e| ResearchPortError::Transport(format!("HTTP request failed: {e}")))
}

async fn handle_response(
    response: http::Response<Incoming>,
    cap: usize,
    sensitive: &[&str],
) -> Result<PinnedHttpResponse, ResearchPortError> {
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(ResearchPortError::PolicyViolation(format!(
            "HTTP {status} redirect refused by SSRF policy"
        )));
    }
    if !(200..300).contains(&status) {
        let (err_bytes, _) = read_capped_body(response.into_body(), 4096).await?;
        let raw = String::from_utf8_lossy(&err_bytes);
        let msg = scrub_and_truncate(&raw, sensitive);
        return Err(if matches!(status, 429 | 500 | 502 | 503 | 504) {
            ResearchPortError::RetryableHttp {
                status,
                message: msg,
            }
        } else {
            ResearchPortError::NonRetryableHttp {
                status,
                message: msg,
            }
        });
    }
    validate_response_headers(response.headers(), cap)?;
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("text/plain")
        .to_owned();
    let (bytes, exceeded) = read_capped_body(response.into_body(), cap).await?;
    if exceeded {
        return Err(ResearchPortError::PolicyViolation(format!(
            "response body exceeded {cap}-byte cap"
        )));
    }
    Ok(PinnedHttpResponse {
        status,
        content_type,
        body: Bytes::from(bytes),
        truncated: false,
    })
}

fn check_identity_encoding(headers: &http::HeaderMap) -> Result<(), ResearchPortError> {
    for raw in headers.get_all(CONTENT_ENCODING) {
        let text = raw.to_str().map_err(|_| {
            ResearchPortError::PolicyViolation(
                "non-ASCII Content-Encoding header refused".to_owned(),
            )
        })?;
        for part in text.split(',') {
            let norm = part.trim().to_ascii_lowercase();
            if !norm.is_empty() && norm != "identity" {
                return Err(ResearchPortError::PolicyViolation(format!(
                    "compressed Content-Encoding '{norm}' refused (identity required)"
                )));
            }
        }
    }
    Ok(())
}

fn check_content_length_cap(
    headers: &http::HeaderMap,
    cap: usize,
) -> Result<(), ResearchPortError> {
    for raw in headers.get_all(CONTENT_LENGTH) {
        let text = raw.to_str().map_err(|_| {
            ResearchPortError::PolicyViolation("non-ASCII Content-Length header refused".to_owned())
        })?;
        let len = text.trim().parse::<usize>().map_err(|_| {
            ResearchPortError::PolicyViolation(format!("invalid Content-Length '{text}' refused"))
        })?;
        if len > cap {
            return Err(ResearchPortError::PolicyViolation(format!(
                "Content-Length {len} exceeds {cap}-byte cap"
            )));
        }
    }
    Ok(())
}

fn check_allowed_content_type(headers: &http::HeaderMap) -> Result<(), ResearchPortError> {
    let mut saw_any = false;
    for raw in headers.get_all(CONTENT_TYPE) {
        saw_any = true;
        let ct = raw.to_str().map_err(|_| {
            ResearchPortError::PolicyViolation("non-ASCII Content-Type header refused".to_owned())
        })?;
        let mime = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if mime.is_empty() || !is_allowed_text_mime(&mime) {
            return Err(ResearchPortError::PolicyViolation(format!(
                "binary or unsupported Content-Type '{mime}' refused"
            )));
        }
    }
    if !saw_any {
        return Err(ResearchPortError::PolicyViolation(
            "missing Content-Type header refused".to_owned(),
        ));
    }
    Ok(())
}

fn validate_response_headers(
    headers: &http::HeaderMap,
    cap: usize,
) -> Result<(), ResearchPortError> {
    check_identity_encoding(headers)?;
    check_content_length_cap(headers, cap)?;
    check_allowed_content_type(headers)
}

fn is_allowed_text_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/markdown"
        )
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

async fn read_capped_body(
    mut body: Incoming,
    cap: usize,
) -> Result<(Vec<u8>, bool), ResearchPortError> {
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame
            .map_err(|e| ResearchPortError::Transport(format!("response body read failed: {e}")))?;
        if let Ok(data) = frame.into_data() {
            if out.len().saturating_add(data.len()) > cap {
                return Ok((out, true));
            }
            out.extend_from_slice(&data);
        }
    }
    Ok((out, false))
}

fn scrub_and_truncate(raw: &str, sensitive: &[&str]) -> String {
    let mut clean = raw.to_owned();
    for secret in sensitive {
        if !secret.is_empty() {
            clean = clean.replace(secret, "<redacted>");
        }
    }
    let flat: String = clean
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = flat.trim();
    if trimmed.len() <= ERROR_SNIPPET_BYTES {
        return trimmed.to_owned();
    }
    let mut end = ERROR_SNIPPET_BYTES;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}
