//! Zero-I/O hexagonal ports for external deep-research search and page fetching (`ADR-0014` Wave 46).
//!
//! Mirrors `tb-app::llm_port`: native `impl Future + Send` traits with zero `tokio`/`hyper`/`rustls`
//! dependencies in `tb-app`. Concrete adapters live in `crates/adapters/tb-web` and are wired only
//! by `two-brain` under `--features research`.

use std::future::Future;

use serde::{Deserialize, Serialize};
use tb_research::ScreenedQuery;
use thiserror::Error;

/// Failure classes returned by external search or fetch adapters. Messages never contain secrets.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ResearchPortError {
    #[error("policy violation: {0}")]
    PolicyViolation(String),
    #[error("ssrf blocked: {0}")]
    SsrfBlocked(String),
    #[error("request timed out: {0}")]
    Timeout(String),
    #[error("non-retryable HTTP {status}: {message}")]
    NonRetryableHttp { status: u16, message: String },
    #[error("retryable HTTP {status}: {message}")]
    RetryableHttp { status: u16, message: String },
    #[error("transport error: {0}")]
    Transport(String),
    #[error("parse error: {0}")]
    Parse(String),
}

/// Outbound search request carrying a compile-time DLP-screened [`ScreenedQuery`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchPortRequest {
    pub query: ScreenedQuery,
    pub limit: usize,
    pub timeout_ms: u64,
}

/// One search result hit returned by a [`ResearchSearchPort`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub url: String,
    pub title: String,
    pub snippet: String,
}

/// Search response returned by a [`ResearchSearchPort`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SearchPortResponse {
    pub provider: String,
    pub hits: Vec<SearchHit>,
    pub tokens_used: u64,
    pub cost_microusd: u64,
}

/// Outbound single-page fetch request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FetchPortRequest {
    pub url: String,
    pub max_bytes: usize,
    pub timeout_ms: u64,
}

/// Page fetch response returned by a [`ResearchFetchPort`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FetchPortResponse {
    pub canonical_url: String,
    pub content_type: String,
    pub body: String,
    pub truncated: bool,
    pub bytes_read: usize,
}

/// Driven port for external web/index search (implemented by `tb-web` or offline fixtures).
pub trait ResearchSearchPort: Send + Sync {
    fn search(
        &self,
        req: &SearchPortRequest,
    ) -> impl Future<Output = Result<SearchPortResponse, ResearchPortError>> + Send;
}

/// Driven port for external page fetching (implemented by `tb-web` or offline fixtures).
pub trait ResearchFetchPort: Send + Sync {
    fn fetch(
        &self,
        req: &FetchPortRequest,
    ) -> impl Future<Output = Result<FetchPortResponse, ResearchPortError>> + Send;
}
