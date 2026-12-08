//! Thin pure-Rust HTTP/TLS LLM adapter (`hyper 1` + `hyper-rustls` with `ring` and
//! webpki roots; no OpenSSL, no `reqwest`, no `unsafe`).
//!
//! Implements the `tb-app::llm_port` ports for OpenAI (`/v1/decisions`,
//! `/v1/responses`, `/v1/chat/completions`, Files + Batches), Anthropic
//! (`/v1/messages`) and loopback OpenAI-compatible servers. Wired only by `two-brain`
//! under `--features gardener`.

#![forbid(unsafe_code)]

pub mod anthropic;
pub mod egress;
pub mod http_client;
pub mod openai;

pub use anthropic::{AnthropicBackend, AnthropicClient, extract_json_object};
pub use egress::{
    CloudEndpoint, EgressTarget, LoopbackEndpoint, RedactedSecret, batch_item_cloud,
    decision_request_cloud, decision_request_local, generation_request_cloud,
    generation_request_local,
};
pub use http_client::{HttpClient, RetryPolicy};
pub use openai::{GenerationApi, OpenAiBackend, OpenAiClient};

#[cfg(test)]
mod tests;
