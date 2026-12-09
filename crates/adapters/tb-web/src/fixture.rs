//! Deterministic offline JSON fixture replay port implementing `ResearchSearchPort` and
//! `ResearchFetchPort` with zero network sockets.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tb_app::{
    FetchPortRequest, FetchPortResponse, ResearchFetchPort, ResearchPortError, ResearchSearchPort,
    SearchHit, SearchPortRequest, SearchPortResponse,
};

use crate::ssrf::validate_fetch_url;

/// One recorded page inside a [`ResearchFixtureBundle`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FixturePage {
    pub body: String,
    #[serde(default = "default_content_type")]
    pub content_type: String,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub simulate_timeout: bool,
    #[serde(default)]
    pub simulated_latency_ms: u64,
}

fn default_content_type() -> String {
    "text/plain".to_owned()
}

/// Complete offline fixture bundle loaded from JSON (`2brain research --fixtures <file>`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResearchFixtureBundle {
    #[serde(default)]
    pub default_hits: Vec<SearchHit>,
    /// Case-insensitive substring key -> deterministic hits.
    #[serde(default)]
    pub search_by_substring: BTreeMap<String, Vec<SearchHit>>,
    /// Exact URL -> simulated page body / latency / timeout.
    #[serde(default)]
    pub pages: BTreeMap<String, FixturePage>,
}

/// Deterministic zero-socket [`ResearchSearchPort`] + [`ResearchFetchPort`] backed by a fixture file.
#[derive(Clone, Debug)]
pub struct FixtureResearchPort {
    bundle: ResearchFixtureBundle,
}

impl FixtureResearchPort {
    pub fn from_json_str(raw: &str) -> Result<Self, ResearchPortError> {
        let bundle: ResearchFixtureBundle = serde_json::from_str(raw)
            .map_err(|e| ResearchPortError::Parse(format!("invalid fixture JSON: {e}")))?;
        Ok(Self { bundle })
    }

    #[must_use]
    pub fn new(bundle: ResearchFixtureBundle) -> Self {
        Self { bundle }
    }
}

impl ResearchSearchPort for FixtureResearchPort {
    async fn search(
        &self,
        req: &SearchPortRequest,
    ) -> Result<SearchPortResponse, ResearchPortError> {
        let q_lower = req.query.as_str().to_ascii_lowercase();
        let mut matched: Vec<SearchHit> = Vec::new();
        for (needle, hits) in &self.bundle.search_by_substring {
            if q_lower.contains(&needle.to_ascii_lowercase()) {
                matched.extend(hits.iter().cloned());
            }
        }
        if matched.is_empty() {
            matched.extend(self.bundle.default_hits.iter().cloned());
        }
        matched.truncate(req.limit.clamp(1, 20));
        Ok(SearchPortResponse {
            provider: "fixture".to_owned(),
            hits: matched,
            tokens_used: (req.query.as_str().len() as u64 / 4).max(1),
            cost_microusd: 0,
        })
    }
}

impl ResearchFetchPort for FixtureResearchPort {
    async fn fetch(&self, req: &FetchPortRequest) -> Result<FetchPortResponse, ResearchPortError> {
        // Still enforce SSRF/HTTPS URL validation on fixture URLs!
        let validated = validate_fetch_url(&req.url)?;
        let Some(page) = self
            .bundle
            .pages
            .get(&req.url)
            .or_else(|| self.bundle.pages.get(&validated.canonical_url))
        else {
            return Err(ResearchPortError::NonRetryableHttp {
                status: 404,
                message: format!("fixture page not found for '{}'", req.url),
            });
        };
        if page.simulate_timeout || page.simulated_latency_ms > req.timeout_ms {
            return Err(ResearchPortError::Timeout(format!(
                "fixture simulated straggler timeout ({} ms > {} ms) for '{}'",
                page.simulated_latency_ms, req.timeout_ms, req.url
            )));
        }
        let max_bytes = req.max_bytes.max(1);
        let (body, truncated) = if page.body.len() > max_bytes {
            let mut end = max_bytes;
            while !page.body.is_char_boundary(end) {
                end -= 1;
            }
            (page.body[..end].to_owned(), true)
        } else {
            (page.body.clone(), page.truncated)
        };
        let bytes_read = body.len();
        Ok(FetchPortResponse {
            canonical_url: validated.canonical_url,
            content_type: page.content_type.clone(),
            body,
            truncated,
            bytes_read,
        })
    }
}
