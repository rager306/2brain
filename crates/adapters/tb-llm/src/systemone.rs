//! `POST /v1/systemone` decision adapter (SubQ Snap `1.3`, Liquid `d1`, OpenRouter,
//! and local loopback decision servers such as `jev` / `d1-3B`).

use serde_json::{Value, json};
use tb_app::llm_port::{
    DecisionOutcome, DecisionRequest, EgressClass, LlmDecisionPort, LlmError, MediaKind,
    MediaSource,
};

use crate::base64;
use crate::decision_wire::{encode_keyed_questions, parse_keyed_decision_response};
use crate::egress::{EgressTarget, RedactedSecret};
use crate::http_client::{HttpClient, HttpRequest};

/// Provider limit on questions per `/v1/systemone` request.
pub const MAX_SYSTEMONE_QUESTIONS: usize = 256;
/// Provider limit on image attachments per `/v1/systemone` request.
pub const MAX_SYSTEMONE_IMAGES: usize = 16;
/// Provider limit on score levels per `/v1/systemone` question.
pub const MAX_SYSTEMONE_SCORE_LEVELS: usize = 10;

/// Build a `/v1/systemone` JSON request body.
///
/// Enforces up to `256` questions and up to `16` `Image` attachments (rejecting document, audio,
/// or video attachments fail-closed with [`LlmError::PolicyViolation`]).
pub fn systemone_body(req: &DecisionRequest) -> Result<Value, LlmError> {
    req.validate()?;
    if req.questions.len() > MAX_SYSTEMONE_QUESTIONS {
        return Err(LlmError::PolicyViolation(format!(
            "systemone allows at most {MAX_SYSTEMONE_QUESTIONS} questions, got {}",
            req.questions.len()
        )));
    }
    if req.media.len() > MAX_SYSTEMONE_IMAGES {
        return Err(LlmError::PolicyViolation(format!(
            "systemone allows at most {MAX_SYSTEMONE_IMAGES} images, got {}",
            req.media.len()
        )));
    }
    let mut images = Vec::with_capacity(req.media.len());
    for block in &req.media {
        if block.kind != MediaKind::Image {
            return Err(LlmError::PolicyViolation(format!(
                "systemone supports image attachments only (got {})",
                block.kind.as_str()
            )));
        }
        match &block.source {
            MediaSource::InlineBytes { mime_type, data } => {
                images.push(json!({
                    "mediaType": mime_type,
                    "base64": base64::encode(data),
                }));
            }
            MediaSource::HttpsUri { .. } => {
                return Err(LlmError::PolicyViolation(
                    "systemone requires inline base64 images (HTTPS URLs are not accepted)"
                        .to_owned(),
                ));
            }
        }
    }
    let questions = encode_keyed_questions(&req.questions, MAX_SYSTEMONE_SCORE_LEVELS, true)?;
    let mut body = json!({
        "model": req.model,
        "state": req.input,
        "questions": questions,
    });
    if !images.is_empty() {
        body["images"] = json!(images);
    }
    Ok(body)
}

/// Parse a `/v1/systemone` JSON response against the originating [`DecisionRequest`].
pub fn parse_systemone_response(
    req: &DecisionRequest,
    body: &Value,
) -> Result<DecisionOutcome, LlmError> {
    parse_keyed_decision_response(req, body)
}

/// `SystemOne` client; endpoint and secret are supplied per call.
#[derive(Clone)]
pub struct SystemOneClient {
    http: HttpClient,
}

impl SystemOneClient {
    #[must_use]
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    /// `POST /v1/systemone`.
    pub async fn systemone<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        req: &DecisionRequest,
    ) -> Result<DecisionOutcome, LlmError> {
        endpoint.class().admit(req.payload)?;
        let body = systemone_body(req)?;
        let mut http_req = HttpRequest::post_json(endpoint.url("/v1/systemone"), &body)?
            .header("Accept", "application/json");
        match (endpoint.class(), secret) {
            (EgressClass::Cloud, None) => {
                return Err(LlmError::PolicyViolation(
                    "cloud endpoint requires an API key".to_string(),
                ));
            }
            (_, Some(s)) => http_req = http_req.bearer(s),
            (EgressClass::Loopback, None) => {}
        }
        let resp = self.http.send(&http_req).await?.json()?;
        parse_systemone_response(req, &resp)
    }
}

/// [`SystemOneClient`] bound to a specific endpoint and optional key.
pub struct SystemOneBackend<E: EgressTarget> {
    client: SystemOneClient,
    endpoint: E,
    secret: Option<RedactedSecret>,
}

impl<E: EgressTarget> SystemOneBackend<E> {
    #[must_use]
    pub fn new(client: SystemOneClient, endpoint: E, secret: Option<RedactedSecret>) -> Self {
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

impl<E: EgressTarget> LlmDecisionPort for SystemOneBackend<E> {
    async fn decide(&self, req: &DecisionRequest) -> Result<DecisionOutcome, LlmError> {
        self.client
            .systemone(&self.endpoint, self.secret.as_ref(), req)
            .await
    }
}
