//! Streamable HTTP transport for MCP 2.0 (`2026-07-28` stateless + optional legacy sessions).
//!
//! Security defaults (fail-closed):
//! - Non-loopback bind addresses require a Bearer token (`TWOBRAIN_HTTP_TOKEN` or token file).
//! - DNS rebinding protection (`Host` header allowlist) defaults to loopback hosts.
//! - Browser `Origin` validation is enforced by default (rejects any `Origin` header unless
//!   explicitly allowlisted, while non-browser MCP clients without `Origin` pass).
//! - Connection concurrency is bounded via a `tokio::sync::Semaphore`, and HTTP/1 header reads
//!   carry a strict timeout to resist slow-header DoS.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, WWW_AUTHENTICATE};
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{McpServerError, TwoBrainMcp, ct_eq};

const DEFAULT_MAX_CONCURRENT_CONNECTIONS: usize = 128;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_POST_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(5);
static HTTP_TRACE_SEQ: AtomicU64 = AtomicU64::new(1);

fn sanitize_inbound_request_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        .then(|| trimmed.to_owned())
}

fn next_http_trace_id() -> String {
    let seq = HTTP_TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("http-{}-{seq}", std::process::id())
}

/// Configuration for the Streamable HTTP MCP 2.0 listener.
#[derive(Clone, Debug)]
pub struct HttpServerConfig {
    /// TCP socket address to bind (e.g. `127.0.0.1:8787` or `127.0.0.1:0`).
    pub bind_addr: SocketAddr,
    /// Optional Bearer authentication token. Required when `bind_addr` is non-loopback.
    pub bearer_token: Option<String>,
    /// Additional allowed `Host` header entries beyond loopback defaults.
    pub allowed_hosts: Vec<String>,
    /// Allowed RFC 6454 `Origin` headers. Empty list rejects all browser `Origin` headers.
    pub allowed_origins: Vec<String>,
    /// Enable legacy stateful HTTP sessions (`Mcp-Session-Id` + `GET /mcp` SSE).
    /// `2026-07-28` requests are always served statelessly per SEP-2567.
    pub legacy_session_mode: bool,
    /// Maximum simultaneous HTTP TCP connections.
    pub max_concurrent_connections: usize,
    /// Maximum total time allowed to read and serve a single `POST` request (mitigates slow-body DoS).
    pub post_request_timeout: Duration,
}

impl HttpServerConfig {
    #[must_use]
    pub fn loopback(bind_addr: SocketAddr) -> Self {
        Self {
            bind_addr,
            bearer_token: None,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            legacy_session_mode: false,
            max_concurrent_connections: DEFAULT_MAX_CONCURRENT_CONNECTIONS,
            post_request_timeout: DEFAULT_POST_REQUEST_TIMEOUT,
        }
    }

    /// Validate security invariants before binding any socket.
    pub fn validate(&self) -> Result<(), McpServerError> {
        if let Some(ref token) = self.bearer_token
            && token.trim().is_empty()
        {
            return Err(McpServerError::Transport(
                "HTTP bearer token must not be empty or whitespace".to_owned(),
            ));
        }
        if !self.bind_addr.ip().is_loopback() && self.bearer_token.is_none() {
            return Err(McpServerError::Transport(format!(
                "refusing to bind non-loopback address '{}' without Bearer auth; set TWOBRAIN_HTTP_TOKEN or --http-token-file",
                self.bind_addr
            )));
        }
        if self.max_concurrent_connections == 0 {
            return Err(McpServerError::Transport(
                "max_concurrent_connections must be at least 1".to_owned(),
            ));
        }
        if self.post_request_timeout.is_zero() {
            return Err(McpServerError::Transport(
                "post_request_timeout must be non-zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Handle to a running bound HTTP server (useful for tests and programmatic callers).
pub struct BoundHttpServer {
    pub local_addr: SocketAddr,
    pub shutdown: CancellationToken,
    pub handle: JoinHandle<Result<(), McpServerError>>,
}

impl TwoBrainMcp {
    /// Bind and spawn the Streamable HTTP MCP 2.0 server, returning its actual address and shutdown token.
    pub async fn bind_http(
        self,
        config: HttpServerConfig,
    ) -> Result<BoundHttpServer, McpServerError> {
        config.validate()?;

        let listener = TcpListener::bind(config.bind_addr).await.map_err(|e| {
            McpServerError::Transport(format!("failed to bind HTTP {}: {e}", config.bind_addr))
        })?;
        let local_addr = listener.local_addr().map_err(|e| {
            McpServerError::Transport(format!("failed to read bound HTTP address: {e}"))
        })?;

        let shutdown = CancellationToken::new();
        let mut allowed_hosts = vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "::1".to_owned(),
        ];
        for host in &config.allowed_hosts {
            let trimmed = host.trim();
            if !trimmed.is_empty()
                && !allowed_hosts
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(trimmed))
            {
                allowed_hosts.push(trimmed.to_owned());
            }
        }

        let mut rmcp_cfg = StreamableHttpServerConfig::default()
            .with_legacy_session_mode(config.legacy_session_mode)
            .with_json_response(!config.legacy_session_mode)
            .with_allowed_hosts(allowed_hosts)
            .with_cancellation_token(shutdown.child_token());
        if config.allowed_origins.is_empty() {
            rmcp_cfg = rmcp_cfg.enforce_origin_validation();
        } else {
            rmcp_cfg = rmcp_cfg.with_allowed_origins(config.allowed_origins.clone());
        }

        let shared_handler = self;
        let mcp_service: Arc<StreamableHttpService<TwoBrainMcp, LocalSessionManager>> =
            Arc::new(StreamableHttpService::new(
                move || Ok(shared_handler.for_session()),
                Arc::new(LocalSessionManager::default()),
                rmcp_cfg,
            ));

        let bearer_token = config.bearer_token.map(Arc::<str>::from);
        let post_timeout = config.post_request_timeout;
        let conn_slots = Arc::new(Semaphore::new(config.max_concurrent_connections));
        let loop_shutdown = shutdown.clone();

        let handle = tokio::spawn(async move {
            let mut active = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    () = loop_shutdown.cancelled() => break,
                    accept_res = listener.accept() => {
                        let (stream, _peer) = match accept_res {
                            Ok(pair) => pair,
                            Err(err) => {
                                // Transient accept errors (e.g. EMFILE/ECONNRESET) should not kill the listener.
                                emit_http_lifecycle_event(
                                    "http.accept_error",
                                    json!({ "error": err.to_string() }),
                                );
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                continue;
                            }
                        };
                        let Ok(permit) = Arc::clone(&conn_slots).try_acquire_owned() else {
                            emit_http_lifecycle_event(
                                "http.connection_shed",
                                json!({ "max_concurrent_connections": config.max_concurrent_connections }),
                            );
                            drop(stream);
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let svc = Arc::clone(&mcp_service);
                        let tok = bearer_token.clone();
                        let conn_ct = loop_shutdown.child_token();
                        active.spawn(async move {
                            let _permit = permit;
                            let io = TokioIo::new(stream);
                            let builder = http1::Builder::new()
                                .timer(TokioTimer::new())
                                .header_read_timeout(HEADER_READ_TIMEOUT)
                                .keep_alive(true)
                                .clone();
                            let conn = builder.serve_connection(
                                io,
                                service_fn(move |req: Request<Incoming>| {
                                    let svc = Arc::clone(&svc);
                                    let tok = tok.clone();
                                    async move {
                                        Ok::<_, Infallible>(
                                            route_request(req, &svc, tok.as_deref(), post_timeout)
                                                .await,
                                        )
                                    }
                                }),
                            );
                            tokio::pin!(conn);
                            tokio::select! {
                                _ = conn.as_mut() => {}
                                () = conn_ct.cancelled() => {
                                    conn.as_mut().graceful_shutdown();
                                    let _ = tokio::time::timeout(SHUTDOWN_GRACE_PERIOD, conn).await;
                                }
                            }
                        });
                        // Reap completed connection tasks so JoinSet never grows unboundedly.
                        while active.try_join_next().is_some() {}
                    }
                }
            }
            let _ = tokio::time::timeout(SHUTDOWN_GRACE_PERIOD, async {
                while active.join_next().await.is_some() {}
            })
            .await;
            Ok(())
        });

        Ok(BoundHttpServer {
            local_addr,
            shutdown,
            handle,
        })
    }

    /// Serve MCP 2.0 over Streamable HTTP until SIGINT/SIGTERM.
    pub async fn serve_http(self, config: HttpServerConfig) -> Result<(), McpServerError> {
        let auth_mode = if config.bearer_token.is_some() {
            "bearer"
        } else {
            "none(loopback-only)"
        };
        let session_mode = if config.legacy_session_mode {
            "legacy-sessions+stateless-2026"
        } else {
            "stateless-json"
        };
        let bound = self.bind_http(config).await?;
        emit_http_lifecycle_event(
            "http.listen",
            json!({
                "addr": bound.local_addr.to_string(),
                "auth": auth_mode,
                "mode": session_mode,
                "version": env!("CARGO_PKG_VERSION"),
            }),
        );

        wait_for_shutdown_signal().await;
        bound.shutdown.cancel();
        let res = bound
            .handle
            .await
            .map_err(|e| McpServerError::Transport(format!("HTTP server task panicked: {e}")))?;
        emit_http_lifecycle_event(
            "http.shutdown",
            json!({ "outcome": if res.is_ok() { "ok" } else { "error" } }),
        );
        res
    }
}

struct HttpRequestMeta {
    trace_id: String,
    method: String,
    path: String,
    has_session_id: bool,
    protocol_version: Option<String>,
    mcp_method: Option<String>,
    mcp_tool: Option<String>,
}

impl HttpRequestMeta {
    fn from_request(req: &Request<Incoming>) -> Self {
        let headers = req.headers();
        let hdr = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(ToOwned::to_owned)
        };
        let trace_id = hdr("x-request-id")
            .and_then(|v| sanitize_inbound_request_id(&v))
            .unwrap_or_else(next_http_trace_id);
        Self {
            trace_id,
            method: req.method().as_str().to_owned(),
            path: req.uri().path().to_owned(),
            has_session_id: headers.contains_key("mcp-session-id"),
            protocol_version: hdr("mcp-protocol-version"),
            mcp_method: hdr("mcp-method"),
            mcp_tool: hdr("mcp-name"),
        }
    }
}

fn format_http_access_event(
    meta: &HttpRequestMeta,
    status: StatusCode,
    elapsed_ms: u64,
    reason: Option<&str>,
) -> String {
    let ts_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let outcome = if status.is_success() {
        "ok"
    } else {
        "rejected"
    };
    let mut obj = serde_json::Map::new();
    obj.insert("schema".into(), json!("2brain.log/v1"));
    obj.insert("ts_unix".into(), json!(ts_unix));
    obj.insert("component".into(), json!("http"));
    obj.insert("event".into(), json!("http.request"));
    obj.insert("trace_id".into(), json!(meta.trace_id));
    obj.insert("method".into(), json!(meta.method));
    obj.insert("path".into(), json!(meta.path));
    obj.insert("status".into(), json!(status.as_u16()));
    obj.insert("outcome".into(), json!(outcome));
    obj.insert("elapsed_ms".into(), json!(elapsed_ms));
    obj.insert("has_session_id".into(), json!(meta.has_session_id));
    if let Some(ref pv) = meta.protocol_version {
        obj.insert("protocol_version".into(), json!(pv));
    }
    if let Some(ref mm) = meta.mcp_method {
        obj.insert("mcp_method".into(), json!(mm));
    }
    if let Some(ref mt) = meta.mcp_tool {
        obj.insert("mcp_tool".into(), json!(mt));
    }
    if let Some(r) = reason {
        obj.insert("reason".into(), json!(r));
    }
    serde_json::Value::Object(obj).to_string()
}

fn emit_http_lifecycle_event(event: &str, details: serde_json::Value) {
    let ts_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut obj = serde_json::Map::new();
    obj.insert("schema".into(), json!("2brain.log/v1"));
    obj.insert("ts_unix".into(), json!(ts_unix));
    obj.insert("component".into(), json!("http"));
    obj.insert("event".into(), json!(event));
    if let serde_json::Value::Object(map) = details {
        for (k, v) in map {
            obj.insert(k, v);
        }
    }
    eprintln!("{}", serde_json::Value::Object(obj));
}

struct McpRoutePolicy<'a> {
    bearer_token: Option<&'a str>,
    post_timeout: Duration,
    trace_id: &'a str,
}

async fn handle_mcp_route(
    mut req: Request<Incoming>,
    mcp_service: &StreamableHttpService<TwoBrainMcp, LocalSessionManager>,
    policy: McpRoutePolicy<'_>,
) -> (Response<BoxBody<Bytes, Infallible>>, Option<&'static str>) {
    if let Some(expected) = policy.bearer_token
        && !verify_bearer_header(req.headers(), expected)
    {
        return (
            json_response(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "unauthorized" }),
                Some((WWW_AUTHENTICATE.as_str(), "Bearer realm=\"2brain\"")),
            ),
            Some("unauthorized"),
        );
    }
    if let Ok(hdr_val) = http::HeaderValue::from_str(policy.trace_id) {
        req.headers_mut().insert("x-request-id", hdr_val);
    }
    if req.method() == Method::POST {
        match tokio::time::timeout(policy.post_timeout, mcp_service.handle(req)).await {
            Ok(resp) => {
                let reason = (resp.status() == StatusCode::FORBIDDEN).then_some("forbidden");
                (resp, reason)
            }
            Err(_) => (
                json_response(
                    StatusCode::REQUEST_TIMEOUT,
                    json!({ "error": "request_timeout" }),
                    Some((CONNECTION.as_str(), "close")),
                ),
                Some("request_timeout"),
            ),
        }
    } else {
        let resp = mcp_service.handle(req).await;
        let reason = (resp.status() == StatusCode::FORBIDDEN).then_some("forbidden");
        (resp, reason)
    }
}

fn handle_healthz_route(
    method: &Method,
) -> (
    Response<BoxBody<Bytes, Infallible>>,
    Option<&'static str>,
    bool,
) {
    if *method != Method::GET {
        return (
            json_response(
                StatusCode::METHOD_NOT_ALLOWED,
                json!({ "error": "method_not_allowed" }),
                Some(("Allow", "GET")),
            ),
            Some("method_not_allowed"),
            true,
        );
    }
    (
        json_response(
            StatusCode::OK,
            json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "transport": "streamable-http",
                "protocol": "2026-07-28",
            }),
            None,
        ),
        None,
        false,
    )
}

async fn route_request(
    req: Request<Incoming>,
    mcp_service: &StreamableHttpService<TwoBrainMcp, LocalSessionManager>,
    bearer_token: Option<&str>,
    post_timeout: Duration,
) -> Response<BoxBody<Bytes, Infallible>> {
    let started = Instant::now();
    let meta = HttpRequestMeta::from_request(&req);
    let (resp, reason, should_log) = match req.uri().path() {
        "/healthz" => handle_healthz_route(req.method()),
        "/mcp" | "/" => {
            let (resp, reason) = handle_mcp_route(
                req,
                mcp_service,
                McpRoutePolicy {
                    bearer_token,
                    post_timeout,
                    trace_id: &meta.trace_id,
                },
            )
            .await;
            (resp, reason, true)
        }
        _ => (
            json_response(StatusCode::NOT_FOUND, json!({ "error": "not_found" }), None),
            Some("not_found"),
            true,
        ),
    };
    let mut resp = resp;
    if let Ok(hdr_val) = http::HeaderValue::from_str(&meta.trace_id) {
        resp.headers_mut().insert("x-request-id", hdr_val);
    }
    if should_log {
        eprintln!(
            "{}",
            format_http_access_event(
                &meta,
                resp.status(),
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                reason
            )
        );
    }
    resp
}

fn verify_bearer_header(headers: &http::HeaderMap, expected_token: &str) -> bool {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let Some(first) = values.next() else {
        return false;
    };
    // Fail closed if multiple Authorization headers are present.
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let Some((scheme, token)) = raw.split_once(' ') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer") && ct_eq(token.as_bytes(), expected_token.as_bytes())
}

fn json_response(
    status: StatusCode,
    payload: serde_json::Value,
    extra_header: Option<(&str, &str)>,
) -> Response<BoxBody<Bytes, Infallible>> {
    let body = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "no-store");
    if let Some((k, v)) = extra_header {
        builder = builder.header(k, v);
    }
    builder
        .body(Full::new(Bytes::from(body)).boxed())
        .expect("static HTTP response headers are valid")
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LaunchPolicy;
    use std::net::{IpAddr, Ipv4Addr};
    use tb_app::{App, StoreError, VaultSnapshot, WorkspaceStore};
    use tb_contracts::{CasVerified, EvidenceReceipt, Locator, WriteIntent};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    struct DummyStore;
    impl WorkspaceStore for DummyStore {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::NotFound(locator.path.clone()))
        }
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("dummy".into()))
        }
    }

    async fn raw_http_request(addr: SocketAddr, raw: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(raw.as_bytes()).await.expect("write");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn non_loopback_bind_without_bearer_token_fails_closed() {
        let cfg = HttpServerConfig::loopback(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
            8787,
        ));
        let err = cfg
            .validate()
            .expect_err("must reject unauthenticated 0.0.0.0");
        assert!(err.to_string().contains("non-loopback"));
    }

    #[test]
    fn verify_bearer_rejects_missing_wrong_and_duplicate_headers() {
        let mut h = http::HeaderMap::new();
        assert!(!verify_bearer_header(&h, "secret"));

        h.insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert!(!verify_bearer_header(&h, "secret"));

        h.insert(AUTHORIZATION, "Bearer secret".parse().unwrap());
        assert!(verify_bearer_header(&h, "secret"));

        h.append(AUTHORIZATION, "Bearer secret".parse().unwrap());
        assert!(!verify_bearer_header(&h, "secret"));
    }

    #[tokio::test]
    async fn streamable_http_serves_healthz_auth_origin_guard_and_stateless_mcp_2026() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                allow_cognitive: true,
                ..LaunchPolicy::default()
            },
        );
        let mut cfg =
            HttpServerConfig::loopback(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        cfg.bearer_token = Some("top-secret-token".to_owned());

        let bound = server.bind_http(cfg).await.expect("bind http");
        let addr = bound.local_addr;

        // 1. /healthz returns 200 OK without auth.
        let health = raw_http_request(
            addr,
            &format!(
                "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        assert!(health.starts_with("HTTP/1.1 200 OK"), "health={health}");
        assert!(health.contains("\"status\":\"ok\""));

        // 2. /mcp without Bearer token fails closed with 401.
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let unauth = raw_http_request(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2026-07-28\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                addr.port(),
                body.len(),
                body
            ),
        )
        .await;
        assert!(
            unauth.starts_with("HTTP/1.1 401 Unauthorized"),
            "unauth={unauth}"
        );

        // 3. /mcp with valid Bearer token + disallowed Origin fails closed with 403.
        let bad_origin = raw_http_request(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer top-secret-token\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2026-07-28\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                addr.port(),
                body.len(),
                body
            ),
        )
        .await;
        assert!(
            bad_origin.starts_with("HTTP/1.1 403"),
            "bad_origin={bad_origin}"
        );

        // 4. /mcp with valid Bearer token + MCP 2026-07-28 stateless tools/list succeeds with JSON response.
        let ok = raw_http_request(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer top-secret-token\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/list\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                addr.port(),
                body.len(),
                body
            ),
        )
        .await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "ok={ok}");
        assert!(ok.contains("tb_overview"), "ok={ok}");
        assert!(ok.contains("tb_orient"), "ok={ok}");

        // 5. Stateless MCP 2026-07-28 tools/call (tb_overview) works directly over HTTP JSON.
        let call_body = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "tb_overview",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let call_resp = raw_http_request(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer top-secret-token\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/call\r\nMcp-Name: tb_overview\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                addr.port(),
                call_body.len(),
                call_body
            ),
        )
        .await;
        assert!(
            call_resp.starts_with("HTTP/1.1 200 OK"),
            "call_resp={call_resp}"
        );
        assert!(
            call_resp.contains("structuredContent"),
            "call_resp={call_resp}"
        );

        // 6. Unknown path returns 404 Not Found.
        let missing = raw_http_request(
            addr,
            &format!(
                "GET /nope HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        assert!(
            missing.starts_with("HTTP/1.1 404 Not Found"),
            "missing={missing}"
        );

        bound.shutdown.cancel();
        let res = bound.handle.await.expect("join");
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn slow_post_body_times_out_and_releases_connection_slot() {
        let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
        let server = TwoBrainMcp::new(app, LaunchPolicy::default());
        let mut cfg =
            HttpServerConfig::loopback(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        cfg.max_concurrent_connections = 1;
        cfg.post_request_timeout = Duration::from_millis(120);

        let bound = server.bind_http(cfg).await.expect("bind http");
        let addr = bound.local_addr;

        // Send POST headers promising a 1024-byte body, then stall without sending the body.
        let mut stalled = TcpStream::connect(addr).await.expect("connect stalled");
        let headers = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: tools/list\r\nContent-Length: 1024\r\n\r\n",
            addr.port()
        );
        stalled
            .write_all(headers.as_bytes())
            .await
            .expect("write headers");

        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), stalled.read_to_end(&mut buf))
            .await
            .expect("server must close stalled connection after timeout")
            .expect("read timeout response");
        let resp = String::from_utf8_lossy(&buf);
        assert!(
            resp.starts_with("HTTP/1.1 408 Request Timeout"),
            "expected 408 Request Timeout, got: {resp}"
        );

        // Connection slot must now be free for a subsequent client.
        let health = raw_http_request(
            addr,
            &format!(
                "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        assert!(
            health.starts_with("HTTP/1.1 200 OK"),
            "slot was not released after slow-body timeout: {health}"
        );

        bound.shutdown.cancel();
        let res = bound.handle.await.expect("join");
        assert!(res.is_ok());
    }

    #[test]
    fn wave51b_http_access_log_formats_jsonl_and_redacts_secrets() {
        let meta = HttpRequestMeta {
            trace_id: "http-test-1".to_owned(),
            method: "POST".to_owned(),
            path: "/mcp".to_owned(),
            has_session_id: true,
            protocol_version: Some("2026-07-28".to_owned()),
            mcp_method: Some("tools/call".to_owned()),
            mcp_tool: Some("tb_search".to_owned()),
        };
        let line =
            format_http_access_event(&meta, StatusCode::UNAUTHORIZED, 4, Some("unauthorized"));
        let parsed: serde_json::Value = serde_json::from_str(&line).expect("valid JSONL");
        assert_eq!(parsed["schema"], "2brain.log/v1");
        assert_eq!(parsed["component"], "http");
        assert_eq!(parsed["event"], "http.request");
        assert_eq!(parsed["status"], 401);
        assert_eq!(parsed["outcome"], "rejected");
        assert_eq!(parsed["reason"], "unauthorized");
        assert_eq!(parsed["mcp_tool"], "tb_search");
        assert!(!line.contains("Authorization"));
    }

    async fn legacy_http_post(addr: SocketAddr, session_id: Option<&str>, body: &str) -> String {
        let sess_hdr = session_id
            .map(|id| format!("Mcp-Session-Id: {id}\r\n"))
            .unwrap_or_default();
        raw_http_request(
            addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{sess_hdr}Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                addr.port(),
                body.len(),
                body
            ),
        )
        .await
    }

    fn extract_header_ci(raw_http: &str, name: &str) -> Option<String> {
        let head = raw_http.split("\r\n\r\n").next()?;
        for line in head.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case(name)
            {
                return Some(v.trim().to_owned());
            }
        }
        None
    }

    struct OneNoteStore(Locator, Vec<u8>);
    impl WorkspaceStore for OneNoteStore {
        fn read_exact(&self, loc: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            if loc != &self.0 {
                return Err(StoreError::NotFound(loc.path.clone()));
            }
            Ok((
                self.1.clone(),
                EvidenceReceipt {
                    locator: loc.clone(),
                    sha256: tb_contracts::RevisionDigest::of_bytes(&self.1),
                    write_guard: tb_contracts::WriteGuardHash::of_bytes(&self.1),
                    total_bytes: self.1.len(),
                    byte_start: 0,
                    byte_end: self.1.len(),
                    truncated: false,
                    generation: tb_contracts::Generation(1),
                },
            ))
        }
        fn commit_verified(&self, _: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("one-note-store".into()))
        }
    }

    #[tokio::test]
    async fn wave51b_http_legacy_sessions_isolate_read_ledger_end_to_end() {
        let mut snap = VaultSnapshot::empty();
        let loc = Locator::new("vault", "notes/a.md").unwrap();
        let body = b"# Alpha\n";
        let expected_hash = tb_contracts::WriteGuardHash::of_bytes(body).to_hex();
        Arc::make_mut(&mut snap.members).insert(
            "vault".into(),
            tb_app::MemberMeta {
                repo: "vault".into(),
                root: "/tmp/vault".into(),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
        snap.generation = tb_contracts::Generation(1);

        let app = Arc::new(App::new(OneNoteStore(loc, body.to_vec()), snap));
        let server = TwoBrainMcp::new(
            app,
            LaunchPolicy {
                allow_mutations: true,
                ..LaunchPolicy::default()
            },
        );
        let mut cfg =
            HttpServerConfig::loopback(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        cfg.legacy_session_mode = true;
        let bound = server.bind_http(cfg).await.expect("bind legacy http");

        let init_body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }
        })
        .to_string();
        let init_a = legacy_http_post(bound.local_addr, None, &init_body).await;
        let init_b = legacy_http_post(bound.local_addr, None, &init_body).await;
        let sid_a = extract_header_ci(&init_a, "mcp-session-id").expect("session A header");
        let sid_b = extract_header_ci(&init_b, "mcp-session-id").expect("session B header");
        assert_ne!(sid_a, sid_b);

        let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
        let _ = legacy_http_post(bound.local_addr, Some(&sid_a), &notif).await;
        let _ = legacy_http_post(bound.local_addr, Some(&sid_b), &notif).await;

        let read_req = json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "tb_content", "arguments": { "repo": "vault", "path": "notes/a.md" } }
        })
        .to_string();
        let read_a = legacy_http_post(bound.local_addr, Some(&sid_a), &read_req).await;
        assert!(read_a.contains("# Alpha"), "read_a={read_a}");

        let write_req = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "tb_write_file", "arguments": { "repo": "vault", "path": "notes/a.md", "content": "# New\n", "expected_hash": expected_hash } }
        })
        .to_string();
        let write_b = legacy_http_post(bound.local_addr, Some(&sid_b), &write_req).await;
        assert!(write_b.contains("policy/prior_read"), "write_b={write_b}");
        let write_a = legacy_http_post(bound.local_addr, Some(&sid_a), &write_req).await;
        assert!(!write_a.contains("policy/prior_read"), "write_a={write_a}");
        assert!(
            write_a.contains("write_file_cas unsupported"),
            "Session A must pass SEM-02 and reach WorkspaceStore::write_file_cas, got: {write_a}"
        );

        bound.shutdown.cancel();
        let _ = bound.handle.await;
    }

    #[tokio::test]
    async fn wave53_http_echoes_request_id_and_propagates_trace_id_to_dispatcher() {
        struct TraceRecordingDispatcher {
            seen: Arc<std::sync::Mutex<Option<String>>>,
        }
        impl tb_app::AppDispatcher for TraceRecordingDispatcher {
            fn call_read(
                &self,
                _verb: &str,
                _args: &serde_json::Map<String, serde_json::Value>,
            ) -> Result<serde_json::Value, tb_app::AppError> {
                *self.seen.lock().unwrap() = tb_app::trace_ctx::current_trace_id();
                Ok(json!({ "overview": { "notes": 0 } }))
            }
            fn call_mutation(
                &self,
                verb: &str,
                _args: &serde_json::Map<String, serde_json::Value>,
            ) -> Result<tb_app::IdempotentOutcome, tb_app::AppError> {
                Err(tb_app::AppError::Unsupported(verb.to_owned()))
            }
        }

        let seen = Arc::new(std::sync::Mutex::new(None));
        let disp: Arc<dyn tb_app::AppDispatcher> = Arc::new(TraceRecordingDispatcher {
            seen: Arc::clone(&seen),
        });
        let server = TwoBrainMcp::new(disp, LaunchPolicy::default());
        let cfg = HttpServerConfig::loopback(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        let bound = server.bind_http(cfg).await.expect("bind http");
        let body = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "tb_overview",
                "arguments": {},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let resp = raw_http_request(
            bound.local_addr,
            &format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Request-Id: req-trace-42\r\nMcp-Method: tools/call\r\nMcp-Name: tb_overview\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2026-07-28\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                bound.local_addr.port(),
                body.len(),
                body
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "resp={resp}");
        assert_eq!(
            extract_header_ci(&resp, "x-request-id").as_deref(),
            Some("req-trace-42")
        );
        assert_eq!(
            seen.lock().unwrap().as_deref(),
            Some("req-trace-42"),
            "POST /mcp must propagate trace_id across rmcp spawn into AppDispatcher"
        );

        bound.shutdown.cancel();
        let _ = bound.handle.await;
    }
}
