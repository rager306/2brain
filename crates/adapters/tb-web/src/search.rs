//! `ResearchSearchPort` & `ResearchFetchPort` HTTPS implementations plus `O_NOFOLLOW` secret loading.

use std::fmt;
use std::io::Read;
use std::path::Path;

use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};
use serde_json::Value;
use tb_app::{
    FetchPortRequest, FetchPortResponse, ResearchFetchPort, ResearchPortError, ResearchSearchPort,
    SearchHit, SearchPortRequest, SearchPortResponse,
};

use crate::connector::{PinnedGetOpts, PinnedHttpClient};
use crate::ssrf::{
    ValidatedUrl, percent_encode_rfc3986, validate_fetch_url, validate_search_endpoint,
};

const MAX_SECRET_FILE_BYTES: u64 = 4096;

/// Header-safe API key loaded via single-FD `O_NOFOLLOW`; never printed in logs or errors.
#[derive(Clone, Eq, PartialEq)]
pub struct RedactedSecret(String);

fn is_invalid_secret_char(c: char) -> bool {
    c.is_whitespace() || c.is_control()
}

impl RedactedSecret {
    pub fn new(raw: impl Into<String>) -> Result<Self, ResearchPortError> {
        let raw = raw.into();
        let has_bad = raw.chars().any(is_invalid_secret_char);
        if raw.is_empty() || has_bad {
            return Err(ResearchPortError::PolicyViolation(
                "API key must be a non-empty single token without whitespace or control chars"
                    .to_owned(),
            ));
        }
        Ok(Self(raw))
    }

    pub fn from_file_nofollow(path: &Path) -> Result<Self, ResearchPortError> {
        let fd = openat(
            CWD,
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| {
            ResearchPortError::PolicyViolation(format!(
                "cannot open secret file (symlinks refused): {e}"
            ))
        })?;
        let st = fstat(&fd).map_err(|e| {
            ResearchPortError::PolicyViolation(format!("cannot fstat secret file: {e}"))
        })?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(ResearchPortError::PolicyViolation(
                "secret file is not a regular file".to_owned(),
            ));
        }
        let mut buf = Vec::new();
        std::fs::File::from(fd)
            .take(MAX_SECRET_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| {
                ResearchPortError::PolicyViolation(format!("cannot read secret file: {e}"))
            })?;
        if buf.len() as u64 > MAX_SECRET_FILE_BYTES {
            return Err(ResearchPortError::PolicyViolation(
                "secret file exceeds 4096-byte cap".to_owned(),
            ));
        }
        let text = String::from_utf8(buf).map_err(|_| {
            ResearchPortError::PolicyViolation("secret file is not valid UTF-8".to_owned())
        })?;
        let trimmed = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(&text);
        Self::new(trimmed)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedSecret(<redacted>)")
    }
}

impl fmt::Display for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Wire format spoken by [`HttpsSearchClient`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SearchWireFormat {
    /// SearXNG-style JSON (`?q=...&format=json`, top-level `results[]`), optional `Authorization: Bearer`.
    SearxngJson,
    /// Brave-style JSON (`?q=...&count=...`, `web.results[]`), optional `X-Subscription-Token`.
    BraveJson,
}

/// SSRF-hardened HTTPS search adapter (`ResearchSearchPort`).
#[derive(Clone)]
pub struct HttpsSearchClient {
    http: PinnedHttpClient,
    endpoint: ValidatedUrl,
    wire: SearchWireFormat,
    api_key: Option<RedactedSecret>,
}

impl HttpsSearchClient {
    fn from_validated(
        endpoint: ValidatedUrl,
        wire: SearchWireFormat,
        api_key: Option<RedactedSecret>,
    ) -> Result<Self, ResearchPortError> {
        Ok(Self {
            http: PinnedHttpClient::new()?,
            endpoint,
            wire,
            api_key,
        })
    }

    pub fn new(
        endpoint_url: &str,
        wire: SearchWireFormat,
        api_key: Option<RedactedSecret>,
    ) -> Result<Self, ResearchPortError> {
        Self::from_validated(validate_search_endpoint(endpoint_url)?, wire, api_key)
    }

    #[cfg(test)]
    pub(crate) fn new_test_loopback(
        endpoint_url: &str,
        wire: SearchWireFormat,
        api_key: Option<RedactedSecret>,
    ) -> Result<Self, ResearchPortError> {
        Self::from_validated(
            crate::ssrf::validate_test_loopback_url(endpoint_url)?,
            wire,
            api_key,
        )
    }

    fn build_query_target(&self, req: &SearchPortRequest) -> ValidatedUrl {
        let encoded_q = percent_encode_rfc3986(req.query.as_str());
        let base_path = if self.endpoint.path_and_query.is_empty() {
            "/"
        } else {
            self.endpoint.path_and_query.as_str()
        };
        let pq = match self.wire {
            SearchWireFormat::SearxngJson => format!("{base_path}?q={encoded_q}&format=json"),
            SearchWireFormat::BraveJson => {
                format!("{base_path}?q={encoded_q}&count={}", req.limit.clamp(1, 20))
            }
        };
        ValidatedUrl {
            host: self.endpoint.host.clone(),
            port: self.endpoint.port,
            path_and_query: pq,
            canonical_url: self.endpoint.canonical_url.clone(),
            plain_http_test: self.endpoint.plain_http_test,
        }
    }
}

impl ResearchSearchPort for HttpsSearchClient {
    async fn search(
        &self,
        req: &SearchPortRequest,
    ) -> Result<SearchPortResponse, ResearchPortError> {
        let target = self.build_query_target(req);
        let mut headers: Vec<(&str, String)> = vec![("accept", "application/json".to_owned())];
        let mut sensitive: Vec<&str> = Vec::new();
        if let Some(ref key) = self.api_key {
            sensitive.push(key.expose());
            match self.wire {
                SearchWireFormat::BraveJson => {
                    headers.push(("x-subscription-token", key.expose().to_owned()));
                }
                SearchWireFormat::SearxngJson => {
                    headers.push(("authorization", format!("Bearer {}", key.expose())));
                }
            }
        }
        let header_refs: Vec<(&str, &str)> =
            headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp = self
            .http
            .get_pinned(
                &target,
                PinnedGetOpts {
                    headers: &header_refs,
                    sensitive: &sensitive,
                    max_bytes: 1024 * 1024,
                    timeout_ms: req.timeout_ms,
                },
            )
            .await?;
        let val: Value = serde_json::from_slice(&resp.body)
            .map_err(|e| ResearchPortError::Parse(format!("invalid search JSON: {e}")))?;
        let hits = parse_search_hits(&val, self.wire, req.limit.clamp(1, 20))?;
        Ok(SearchPortResponse {
            provider: match self.wire {
                SearchWireFormat::SearxngJson => "searxng_json".to_owned(),
                SearchWireFormat::BraveJson => "brave_json".to_owned(),
            },
            hits,
            tokens_used: (req.query.as_str().len() as u64 / 4).max(1),
            cost_microusd: 0,
        })
    }
}

/// Parse SearXNG (`results[]`) or Brave (`web.results[]`) JSON responses without panics.
pub fn parse_search_hits(
    val: &Value,
    wire: SearchWireFormat,
    limit: usize,
) -> Result<Vec<SearchHit>, ResearchPortError> {
    let arr = match wire {
        SearchWireFormat::SearxngJson => val.get("results").and_then(Value::as_array),
        SearchWireFormat::BraveJson => val
            .get("web")
            .and_then(|w| w.get("results"))
            .and_then(Value::as_array),
    }
    .ok_or_else(|| {
        ResearchPortError::Parse("search JSON missing expected results array".to_owned())
    })?;
    let mut hits = Vec::with_capacity(arr.len().min(limit));
    for item in arr.iter().take(limit) {
        let Some(url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let snippet = item
            .get("content")
            .or_else(|| item.get("description"))
            .or_else(|| item.get("snippet"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        hits.push(SearchHit {
            url: url.to_owned(),
            title,
            snippet,
        });
    }
    Ok(hits)
}

/// SSRF-hardened HTTPS page fetch adapter (`ResearchFetchPort`).
#[derive(Clone)]
pub struct HttpsFetchClient {
    http: PinnedHttpClient,
    #[cfg(test)]
    allow_test_loopback: bool,
}

impl HttpsFetchClient {
    pub fn new() -> Result<Self, ResearchPortError> {
        Ok(Self {
            http: PinnedHttpClient::new()?,
            #[cfg(test)]
            allow_test_loopback: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_test_loopback() -> Result<Self, ResearchPortError> {
        Ok(Self {
            http: PinnedHttpClient::new()?,
            allow_test_loopback: true,
        })
    }
}

impl ResearchFetchPort for HttpsFetchClient {
    async fn fetch(&self, req: &FetchPortRequest) -> Result<FetchPortResponse, ResearchPortError> {
        #[cfg(test)]
        let target = if self.allow_test_loopback {
            crate::ssrf::validate_test_loopback_url(&req.url)?
        } else {
            validate_fetch_url(&req.url)?
        };
        #[cfg(not(test))]
        let target = validate_fetch_url(&req.url)?;

        let resp = self
            .http
            .get_pinned(
                &target,
                PinnedGetOpts {
                    headers: &[],
                    sensitive: &[],
                    max_bytes: req.max_bytes,
                    timeout_ms: req.timeout_ms,
                },
            )
            .await?;
        let bytes_read = resp.body.len();
        let body = String::from_utf8(resp.body.to_vec())
            .map_err(|_| ResearchPortError::Parse("fetched body is not valid UTF-8".to_owned()))?;
        Ok(FetchPortResponse {
            canonical_url: target.canonical_url,
            content_type: resp.content_type,
            body,
            truncated: resp.truncated,
            bytes_read,
        })
    }
}
