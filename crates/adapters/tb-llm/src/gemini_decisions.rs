//! Google Gemini Developer API Decisions adapter (`POST /v1beta/decisions`,
//! model `gemini-decision-1`) supporting text and native multimodal blocks
//! (`image`, `document`, `audio`, `video`).

use serde_json::{Value, json};
use tb_app::llm_port::{
    DecisionOutcome, DecisionRequest, EgressClass, LlmDecisionPort, LlmError, MediaBlock,
    MediaSource,
};

use crate::base64;
use crate::decision_wire::{encode_keyed_questions, parse_keyed_decision_response};
use crate::egress::{EgressTarget, RedactedSecret};
use crate::http_client::{HttpClient, HttpRequest};

/// Provider limit on isolated questions per `v1beta/decisions` call.
pub const MAX_GEMINI_DECISION_QUESTIONS: usize = 1000;
/// Maximum ordinal score levels accepted per Gemini decision score question.
pub const MAX_GEMINI_SCORE_LEVELS: usize = 100;

fn encode_media_block(block: &MediaBlock) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "type".to_owned(),
        Value::String(block.kind.as_str().to_owned()),
    );
    match &block.source {
        MediaSource::InlineBytes { mime_type, data } => {
            obj.insert("data".to_owned(), Value::String(base64::encode(data)));
            obj.insert("mime_type".to_owned(), Value::String(mime_type.clone()));
        }
        MediaSource::HttpsUri { uri, mime_type } => {
            obj.insert("uri".to_owned(), Value::String(uri.trim().to_owned()));
            if let Some(m) = mime_type {
                obj.insert("mime_type".to_owned(), Value::String(m.clone()));
            }
        }
    }
    if let Some(res) = block.resolution {
        obj.insert(
            "resolution".to_owned(),
            Value::String(res.as_str().to_owned()),
        );
    }
    Value::Object(obj)
}

/// Build the `/v1beta/decisions` request JSON body.
pub fn gemini_decision_body(req: &DecisionRequest) -> Result<Value, LlmError> {
    req.validate()?;
    if req.questions.len() > MAX_GEMINI_DECISION_QUESTIONS {
        return Err(LlmError::PolicyViolation(format!(
            "gemini decisions allows at most {MAX_GEMINI_DECISION_QUESTIONS} questions, got {}",
            req.questions.len()
        )));
    }
    let input = if req.media.is_empty() {
        Value::String(req.input.clone())
    } else {
        let mut parts = Vec::with_capacity(1 + req.media.len());
        parts.push(json!({"type": "text", "text": req.input}));
        for block in &req.media {
            parts.push(encode_media_block(block));
        }
        Value::Array(parts)
    };
    let questions = encode_keyed_questions(&req.questions, MAX_GEMINI_SCORE_LEVELS, false)?;
    Ok(json!({
        "model": req.model,
        "input": input,
        "questions": questions,
    }))
}

/// Parse a Gemini `/v1beta/decisions` response against the request.
pub fn parse_gemini_decision_response(
    req: &DecisionRequest,
    body: &Value,
) -> Result<DecisionOutcome, LlmError> {
    parse_keyed_decision_response(req, body)
}

/// Gemini Developer API `decisions` client using `x-goog-api-key`.
#[derive(Clone)]
pub struct GeminiDecisionsClient {
    http: HttpClient,
}

impl GeminiDecisionsClient {
    #[must_use]
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    /// `POST /v1beta/decisions`.
    pub async fn decisions<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        req: &DecisionRequest,
    ) -> Result<DecisionOutcome, LlmError> {
        endpoint.class().admit(req.payload)?;
        let body = gemini_decision_body(req)?;
        let mut http_req = HttpRequest::post_json(endpoint.url("/v1beta/decisions"), &body)?
            .header("Accept", "application/json");
        match (endpoint.class(), secret) {
            (EgressClass::Cloud, None) => {
                return Err(LlmError::PolicyViolation(
                    "gemini decisions cloud endpoint requires GEMINI_API_KEY".to_string(),
                ));
            }
            (_, Some(s)) => http_req = http_req.secret_header("x-goog-api-key", "", s),
            (EgressClass::Loopback, None) => {}
        }
        let resp = self.http.send(&http_req).await?.json()?;
        parse_gemini_decision_response(req, &resp)
    }
}

/// [`GeminiDecisionsClient`] bound to a specific endpoint and optional API key.
pub struct GeminiDecisionsBackend<E: EgressTarget> {
    client: GeminiDecisionsClient,
    endpoint: E,
    secret: Option<RedactedSecret>,
}

impl<E: EgressTarget> GeminiDecisionsBackend<E> {
    #[must_use]
    pub fn new(client: GeminiDecisionsClient, endpoint: E, secret: Option<RedactedSecret>) -> Self {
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

impl<E: EgressTarget> LlmDecisionPort for GeminiDecisionsBackend<E> {
    async fn decide(&self, req: &DecisionRequest) -> Result<DecisionOutcome, LlmError> {
        self.client
            .decisions(&self.endpoint, self.secret.as_ref(), req)
            .await
    }
}
