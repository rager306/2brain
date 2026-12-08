//! Anthropic Messages adapter (`POST /v1/messages`).

use serde_json::{Value, json};
use tb_app::llm_port::{
    EgressClass, GenerationRequest, GenerationResponse, LlmError, LlmGenerationPort, LlmUsage,
};

use crate::egress::{EgressTarget, RedactedSecret};
use crate::http_client::{HttpClient, HttpRequest};

/// Pinned `anthropic-version` header value.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

const JSON_ONLY_INSTRUCTION: &str = "Respond with a single JSON object and nothing else.";

/// `/v1/messages` body: system prompt plus one user turn.
pub fn messages_body(req: &GenerationRequest) -> Value {
    let mut system = req.system.clone().unwrap_or_default();
    if req.json_output {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str(JSON_ONLY_INSTRUCTION);
    }
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_output_tokens,
        "messages": [{"role": "user", "content": req.user}],
    });
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    body
}

/// Parse a Messages response (text blocks are concatenated).
pub fn parse_messages(body: &Value) -> Result<GenerationResponse, LlmError> {
    let blocks = body
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| LlmError::Parse("missing content blocks".to_string()))?;
    let text: String = blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect();
    if text.is_empty() {
        return Err(LlmError::Parse("response has no text block".to_string()));
    }
    let usage = body.get("usage");
    let num = |k: &str| {
        usage
            .and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let (input_tokens, output_tokens) = (num("input_tokens"), num("output_tokens"));
    Ok(GenerationResponse {
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        text,
        finish_reason: body
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        usage: LlmUsage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens.saturating_add(output_tokens),
        },
    })
}

/// Extract one JSON value from model text: bare JSON, a fenced block, or the outermost
/// `{...}` span.
pub fn extract_json_object(text: &str) -> Result<Value, LlmError> {
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(v);
    }
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.trim().strip_suffix("```"))
        .map(str::trim);
    if let Some(v) = unfenced.and_then(|s| serde_json::from_str::<Value>(s).ok()) {
        return Ok(v);
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
        && start < end
        && let Ok(v) = serde_json::from_str::<Value>(&trimmed[start..=end])
    {
        return Ok(v);
    }
    Err(LlmError::Parse(
        "no JSON object found in model output".to_string(),
    ))
}

/// Anthropic client; endpoint and key are supplied per call.
#[derive(Clone)]
pub struct AnthropicClient {
    http: HttpClient,
}

impl AnthropicClient {
    #[must_use]
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    /// `POST /v1/messages` with `x-api-key` and `anthropic-version`.
    pub async fn messages<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        req: &GenerationRequest,
    ) -> Result<GenerationResponse, LlmError> {
        endpoint.class().admit(req.payload)?;
        let mut http_req =
            HttpRequest::post_json(endpoint.url("/v1/messages"), &messages_body(req))?
                .header("anthropic-version", ANTHROPIC_VERSION);
        match (endpoint.class(), secret) {
            (EgressClass::Cloud, None) => {
                return Err(LlmError::PolicyViolation(
                    "cloud endpoint requires an API key".to_string(),
                ));
            }
            (_, Some(s)) => http_req = http_req.secret_header("x-api-key", "", s),
            (EgressClass::Loopback, None) => {}
        }
        parse_messages(&self.http.send(&http_req).await?.json()?)
    }
}

/// An [`AnthropicClient`] bound to one endpoint and key.
pub struct AnthropicBackend<E: EgressTarget> {
    client: AnthropicClient,
    endpoint: E,
    secret: Option<RedactedSecret>,
}

impl<E: EgressTarget> AnthropicBackend<E> {
    #[must_use]
    pub fn new(client: AnthropicClient, endpoint: E, secret: Option<RedactedSecret>) -> Self {
        Self {
            client,
            endpoint,
            secret,
        }
    }

    /// Egress class of the bound endpoint.
    #[must_use]
    pub fn egress_class(&self) -> EgressClass {
        self.endpoint.class()
    }
}

impl<E: EgressTarget> LlmGenerationPort for AnthropicBackend<E> {
    async fn generate(&self, req: &GenerationRequest) -> Result<GenerationResponse, LlmError> {
        self.client
            .messages(&self.endpoint, self.secret.as_ref(), req)
            .await
    }
}
