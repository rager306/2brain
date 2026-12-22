//! Thin pure-Rust HTTP/TLS LLM adapter (`hyper 1` + `hyper-rustls` with `ring` and
//! webpki roots; no OpenSSL, no `reqwest`, no `unsafe`).
//!
//! Implements the `tb-app::llm_port` ports for OpenAI (`/v1/decisions`,
//! `/v1/responses`, `/v1/chat/completions`, Files + Batches), Anthropic
//! (`/v1/messages`) and loopback OpenAI-compatible servers. Wired only by `two-brain`
//! under `--features gardener`.

#![forbid(unsafe_code)]

pub mod anthropic;
pub mod base64;
mod decision_wire;
pub mod egress;
pub mod gemini_decisions;
pub mod http_client;
pub mod openai;
pub mod systemone;

pub use anthropic::{AnthropicBackend, AnthropicClient, extract_json_object};
pub use egress::{
    CloudEndpoint, EgressTarget, LoopbackEndpoint, RedactedSecret, attach_decision_media,
    batch_item_cloud, decision_request_cloud, decision_request_local, generation_request_cloud,
    generation_request_local,
};
pub use gemini_decisions::{
    DecisionTarget, GEMINI_DECISION_V1_MODEL, GEMINI_DECISION_V2_MODEL,
    GeminiDecisionFallbackConfig, GeminiDecisionsBackend, GeminiDecisionsClient,
    MAX_GEMINI_DECISION_QUESTIONS, MIN_FALLBACK_DEADLINE_HEADROOM_MS, gemini_decision_body,
    parse_gemini_decision_response,
};
pub use http_client::{HttpClient, RetryPolicy};
pub use openai::{GenerationApi, OpenAiBackend, OpenAiClient};
pub use systemone::{
    MAX_SYSTEMONE_IMAGES, MAX_SYSTEMONE_QUESTIONS, SystemOneBackend, SystemOneClient,
    parse_systemone_response, systemone_body,
};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_judges;
