//! Google Gemini Developer API Decisions adapter (`POST /v1beta/decisions`,
//! models `gemini-decision-2` / `gemini-decision-1`) supporting text and native multimodal blocks
//! (`image`, `document`, `audio`, `video`) plus single-retry HTTP `404`/`429` fallback within
//! remaining deadline headroom (`Issue #12`).

use std::time::{Duration, Instant};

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
/// Primary calibrated Gemini decision model.
pub const GEMINI_DECISION_V2_MODEL: &str = "gemini-decision-2";
/// Single-retry fallback model when `gemini-decision-2` returns HTTP `404` or `429`.
pub const GEMINI_DECISION_V1_MODEL: &str = "gemini-decision-1";
/// Minimum remaining deadline headroom required before issuing a single fallback retry.
pub const MIN_FALLBACK_DEADLINE_HEADROOM_MS: u64 = 400;

/// Single-retry fallback policy for calibrated Gemini decisions (`Issue #12`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeminiDecisionFallbackConfig {
    pub fallback_model: Option<String>,
    pub min_headroom: Duration,
    pub total_deadline: Duration,
}

impl GeminiDecisionFallbackConfig {
    /// Default policy: `gemini-decision-2 -> gemini-decision-1` when `remaining >= 400ms`.
    #[must_use]
    pub fn for_request(model: &str, total_deadline: Duration) -> Self {
        let fallback_model =
            (model == GEMINI_DECISION_V2_MODEL).then(|| GEMINI_DECISION_V1_MODEL.to_owned());
        Self {
            fallback_model,
            min_headroom: Duration::from_millis(MIN_FALLBACK_DEADLINE_HEADROOM_MS),
            total_deadline,
        }
    }
}

fn is_fallback_trigger(err: &LlmError) -> bool {
    matches!(
        err,
        LlmError::NonRetryableHttp { status: 404, .. }
            | LlmError::RetryableHttp { status: 429, .. }
    )
}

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

/// Endpoint + optional API key bundle for [`GeminiDecisionsClient::decisions_with_fallback`].
#[derive(Copy, Clone)]
pub struct DecisionTarget<'a, E: EgressTarget> {
    pub endpoint: &'a E,
    pub secret: Option<&'a RedactedSecret>,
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

    /// `POST /v1beta/decisions` with automatic single-retry HTTP `404`/`429` fallback from
    /// `gemini-decision-2` to `gemini-decision-1` within remaining deadline headroom.
    pub async fn decisions<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        req: &DecisionRequest,
    ) -> Result<DecisionOutcome, LlmError> {
        let cfg = GeminiDecisionFallbackConfig::for_request(
            &req.model,
            self.http.policy().request_timeout,
        );
        let target = DecisionTarget { endpoint, secret };
        self.decisions_with_fallback(target, req, &cfg).await
    }

    /// `POST /v1beta/decisions` with explicit [`GeminiDecisionFallbackConfig`].
    ///
    /// Enforces a single absolute end-to-end deadline covering request construction, transient
    /// retries on non-fallback errors (`500`/`502`/`503`/`504`/`529`/transport), and at most one
    /// fallback attempt on HTTP `404`/`429` when remaining headroom is `>= min_headroom` and `> 0`.
    pub async fn decisions_with_fallback<E: EgressTarget>(
        &self,
        target: DecisionTarget<'_, E>,
        req: &DecisionRequest,
        fallback: &GeminiDecisionFallbackConfig,
    ) -> Result<DecisionOutcome, LlmError> {
        target.endpoint.class().admit(req.payload)?;
        let deadline = Instant::now() + fallback.total_deadline;
        let primary_req = build_decision_http_request(target.endpoint, target.secret, req)?;

        let Some(fb_model) = fallback
            .fallback_model
            .as_deref()
            .filter(|m| *m != req.model)
        else {
            let resp = self.http.send(&primary_req).await?.json()?;
            return parse_gemini_decision_response(req, &resp);
        };

        match self
            .send_primary_until_fallback(&primary_req, deadline)
            .await
        {
            Ok(resp) => parse_gemini_decision_response(req, &resp.json()?),
            Err(PrimaryOutcome::FallbackTrigger(primary_err)) => {
                let ctx = FallbackAttemptCtx {
                    target,
                    req,
                    fb_model,
                    deadline,
                    fallback,
                    primary_err,
                };
                self.send_fallback_attempt(ctx).await
            }
            Err(PrimaryOutcome::Fatal(err)) => Err(err),
        }
    }

    async fn try_primary_once(
        &self,
        primary_req: &HttpRequest,
        retry: u32,
        deadline: Instant,
    ) -> Result<Option<crate::http_client::HttpResponse>, PrimaryOutcome> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PrimaryOutcome::Fatal(LlmError::Transport(
                "decision deadline exhausted".into(),
            )));
        }
        match self
            .http
            .send_once_with_timeout(primary_req, remaining)
            .await
        {
            Ok(resp) => Ok(Some(resp)),
            Err(err) if is_fallback_trigger(&err) => Err(PrimaryOutcome::FallbackTrigger(err)),
            Err(err) => {
                self.sleep_for_retry_or_fail(err, retry, deadline).await?;
                Ok(None)
            }
        }
    }

    async fn send_primary_until_fallback(
        &self,
        primary_req: &HttpRequest,
        deadline: Instant,
    ) -> Result<crate::http_client::HttpResponse, PrimaryOutcome> {
        let mut retry = 0u32;
        loop {
            if let Some(resp) = self.try_primary_once(primary_req, retry, deadline).await? {
                return Ok(resp);
            }
            retry += 1;
        }
    }

    async fn sleep_for_retry_or_fail(
        &self,
        err: LlmError,
        retry: u32,
        deadline: Instant,
    ) -> Result<(), PrimaryOutcome> {
        let retryable = matches!(err, LlmError::RetryableHttp { .. } | LlmError::Transport(_));
        if !retryable || retry >= self.http.policy().max_retries {
            return Err(PrimaryOutcome::Fatal(err));
        }
        let delay = self.http.policy().backoff_jittered(retry);
        if deadline.saturating_duration_since(Instant::now()) <= delay {
            return Err(PrimaryOutcome::Fatal(err));
        }
        tokio::time::sleep(delay).await;
        Ok(())
    }

    async fn send_fallback_attempt<E: EgressTarget>(
        &self,
        ctx: FallbackAttemptCtx<'_, E>,
    ) -> Result<DecisionOutcome, LlmError> {
        if !has_fallback_headroom(ctx.deadline, ctx.fallback.min_headroom) {
            return Err(ctx.primary_err);
        }
        let mut fb_req = ctx.req.clone();
        fb_req.model = ctx.fb_model.to_owned();
        let fb_http = build_decision_http_request(ctx.target.endpoint, ctx.target.secret, &fb_req)?;
        let post_build_rem = ctx.deadline.saturating_duration_since(Instant::now());
        if post_build_rem.is_zero() || post_build_rem < ctx.fallback.min_headroom {
            return Err(ctx.primary_err);
        }
        let resp = self
            .http
            .send_once_with_timeout(&fb_http, post_build_rem)
            .await?
            .json()?;
        parse_gemini_decision_response(&fb_req, &resp)
    }
}

struct FallbackAttemptCtx<'a, E: EgressTarget> {
    target: DecisionTarget<'a, E>,
    req: &'a DecisionRequest,
    fb_model: &'a str,
    deadline: Instant,
    fallback: &'a GeminiDecisionFallbackConfig,
    primary_err: LlmError,
}

enum PrimaryOutcome {
    FallbackTrigger(LlmError),
    Fatal(LlmError),
}

fn has_fallback_headroom(deadline: Instant, min_headroom: Duration) -> bool {
    let rem = deadline.saturating_duration_since(Instant::now());
    !rem.is_zero() && rem >= min_headroom
}

fn build_decision_http_request<E: EgressTarget>(
    endpoint: &E,
    secret: Option<&RedactedSecret>,
    req: &DecisionRequest,
) -> Result<HttpRequest, LlmError> {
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
    Ok(http_req)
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
