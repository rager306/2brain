//! Feature-gated SSRF-hardened HTTPS search/fetch adapter and deterministic offline fixture
//! port for Wave 46 (`ADR-0014`).
//!
//! Pure Rust (`tokio` + `tokio-rustls` + `webpki-roots` + `hyper 1`), zero OpenSSL, zero `unsafe`,
//! isolated strictly outside `2brain daemon` and `2brain mcp`.

#![forbid(unsafe_code)]

pub mod connector;
pub mod fixture;
pub mod search;
pub mod ssrf;

#[cfg(test)]
mod tests;

pub use connector::{PinnedHttpClient, PinnedHttpResponse};
pub use fixture::{FixturePage, FixtureResearchPort, ResearchFixtureBundle};
pub use search::{
    HttpsFetchClient, HttpsSearchClient, RedactedSecret, SearchWireFormat, parse_search_hits,
};
pub use ssrf::{
    MAX_FETCH_BYTES, ValidatedUrl, is_globally_routable_ip, percent_encode_rfc3986,
    validate_fetch_url, validate_search_endpoint,
};
