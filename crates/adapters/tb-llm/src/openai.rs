//! OpenAI wire adapter: `/v1/decisions`, `/v1/responses`, `/v1/chat/completions`
//! (also the dialect of local OpenAI-compatible servers) and the Files/Batches APIs.

use std::collections::BTreeMap;

use bytes::Bytes;
use serde_json::{Value, json};
use tb_app::llm_port::{
    BatchItem, BatchResultLine, BatchState, BatchStatus, ChoiceAnswer, DecisionChoice,
    DecisionOutcome, DecisionQuestion, DecisionRequest, EgressClass, GenerationRequest,
    GenerationResponse, LlmBatchPort, LlmDecisionPort, LlmError, LlmGenerationPort, LlmUsage,
    PayloadClass, PredicateAnswer, ScoreAnswer, ScoreLevel,
};

use crate::egress::{EgressTarget, RedactedSecret};
use crate::http_client::{FilePart, HttpClient, HttpRequest};

/// Cap on a batch input file (provider limit is larger; this keeps memory bounded).
pub const MAX_BATCH_INPUT_BYTES: usize = 64 * 1024 * 1024;
/// Provider limit on `custom_id` length is not documented; keep ids short and printable.
const MAX_CUSTOM_ID_BYTES: usize = 128;

fn parse_err(msg: impl Into<String>) -> LlmError {
    LlmError::Parse(msg.into())
}

fn policy(msg: impl Into<String>) -> LlmError {
    LlmError::PolicyViolation(msg.into())
}

fn str_field<'a>(v: &'a Value, key: &str) -> Result<&'a str, LlmError> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| parse_err(format!("missing string field '{key}'")))
}

fn prob_field(v: &Value, key: &str) -> Result<f64, LlmError> {
    let p = v
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| parse_err(format!("missing number field '{key}'")))?;
    if p.is_finite() && (0.0..=1.0).contains(&p) {
        Ok(p)
    } else {
        Err(parse_err(format!("'{key}' out of [0,1]: {p}")))
    }
}

fn opt_confidence(v: &Value) -> Result<Option<f64>, LlmError> {
    match v.get("confidence") {
        None | Some(Value::Null) => Ok(None),
        Some(_) => prob_field(v, "confidence").map(Some),
    }
}

/// Parse `{input_tokens|prompt_tokens, output_tokens|completion_tokens, total_tokens}`.
pub(crate) fn parse_usage(v: Option<&Value>) -> LlmUsage {
    let Some(u) = v else {
        return LlmUsage::default();
    };
    let num = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| u.get(*k).and_then(Value::as_u64))
            .unwrap_or(0)
    };
    let input_tokens = num(&["input_tokens", "prompt_tokens"]);
    let output_tokens = num(&["output_tokens", "completion_tokens"]);
    let total_tokens = u
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    LlmUsage {
        input_tokens,
        output_tokens,
        total_tokens,
    }
}

/// Batch/file identifiers go into URL paths: allow only `[A-Za-z0-9_-]`.
fn valid_id(id: &str) -> Result<&str, LlmError> {
    let ok = !id.is_empty()
        && id.len() <= MAX_CUSTOM_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        Ok(id)
    } else {
        Err(policy("identifier must match [A-Za-z0-9_-]{1,128}"))
    }
}

fn decision_question_json(q: &DecisionQuestion) -> Value {
    match q {
        DecisionQuestion::Predicate { name, instructions } => {
            json!({"type": "predicate", "name": name, "instructions": instructions})
        }
        DecisionQuestion::Choice {
            name,
            instructions,
            choices,
        } => json!({
            "type": "choice",
            "name": name,
            "instructions": instructions,
            "choices": choices.iter()
                .map(|c| json!({"value": c.value, "description": c.description}))
                .collect::<Vec<_>>(),
        }),
        DecisionQuestion::Score {
            name,
            instructions,
            levels,
        } => json!({
            "type": "score",
            "name": name,
            "instructions": instructions,
            "levels": levels.iter()
                .map(|l| json!({"label": l.label, "description": l.description}))
                .collect::<Vec<_>>(),
        }),
    }
}

/// Build the `/v1/decisions` request body.
pub fn decision_body(req: &DecisionRequest) -> Value {
    json!({
        "model": req.model,
        "input": req.input,
        "questions": req.questions.iter().map(decision_question_json).collect::<Vec<_>>(),
    })
}

fn parse_choice_answer(
    name: &str,
    choices: &[DecisionChoice],
    a: &Value,
) -> Result<ChoiceAnswer, LlmError> {
    let choice = str_field(a, "choice")?;
    if !choices.iter().any(|c| c.value == choice) {
        return Err(parse_err(format!(
            "'{name}' chose unknown value '{choice}'"
        )));
    }
    let probs_arr = a
        .get("probabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| parse_err("missing 'probabilities'"))?;
    let mut probabilities = Vec::with_capacity(probs_arr.len());
    for p in probs_arr {
        let value = str_field(p, "value")?;
        if !choices.iter().any(|c| c.value == value) {
            return Err(parse_err(format!(
                "probability for unknown value '{value}'"
            )));
        }
        probabilities.push((value.to_string(), prob_field(p, "probability")?));
    }
    Ok(ChoiceAnswer {
        name: name.to_string(),
        choice: choice.to_string(),
        probabilities,
        confidence: opt_confidence(a)?,
    })
}

fn parse_score_answer(
    name: &str,
    levels: &[ScoreLevel],
    a: &Value,
) -> Result<ScoreAnswer, LlmError> {
    let max_score = (levels.len() - 1) as f64;
    let score = a
        .get("score")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s >= -1e-9 && *s <= max_score + 1e-9)
        .map(|s| s.clamp(0.0, max_score))
        .ok_or_else(|| parse_err(format!("'{name}' score missing or out of range")))?;
    let probs_arr = a
        .get("probabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| parse_err("missing 'probabilities'"))?;
    let mut probabilities = vec![0.0; levels.len()];
    for p in probs_arr {
        // Live responses carry `value` (0-based) and `label`; prefer `value`
        // and fall back to the level label when `value` is absent.
        let idx = match p.get("value").and_then(Value::as_u64) {
            Some(v) => usize::try_from(v).ok().filter(|v| *v < levels.len()),
            None => p
                .get("label")
                .and_then(Value::as_str)
                .and_then(|l| levels.iter().position(|lv| lv.label == l)),
        }
        .ok_or_else(|| parse_err("score level value/label out of range"))?;
        probabilities[idx] = prob_field(p, "probability")?;
    }
    Ok(ScoreAnswer {
        name: name.to_string(),
        score,
        probabilities,
        confidence: opt_confidence(a)?,
    })
}

/// Parse a `/v1/decisions` response against the request that produced it.
///
/// Fail-closed: unknown names, kind mismatches, missing/duplicate answers and
/// out-of-range probabilities are [`LlmError::Parse`] errors.
pub fn parse_decision_response(
    req: &DecisionRequest,
    body: &Value,
) -> Result<DecisionOutcome, LlmError> {
    let answers = body
        .get("answers")
        .and_then(Value::as_array)
        .ok_or_else(|| parse_err("missing 'answers' array"))?;
    let by_name: BTreeMap<&str, &DecisionQuestion> =
        req.questions.iter().map(|q| (q.name(), q)).collect();
    let mut outcome = DecisionOutcome {
        model: body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&req.model)
            .to_string(),
        usage: parse_usage(body.get("usage")),
        ..DecisionOutcome::default()
    };
    let mut seen = std::collections::BTreeSet::new();
    for a in answers {
        let name = str_field(a, "name")?;
        let kind = str_field(a, "type")?;
        let question = by_name
            .get(name)
            .ok_or_else(|| parse_err(format!("answer for unknown question '{name}'")))?;
        if !seen.insert(name.to_string()) {
            return Err(parse_err(format!("duplicate answer for '{name}'")));
        }
        match (kind, question) {
            ("predicate", DecisionQuestion::Predicate { .. }) => {
                outcome.predicates.push(PredicateAnswer {
                    name: name.to_string(),
                    probability: prob_field(a, "probability")?,
                    confidence: opt_confidence(a)?,
                });
            }
            ("choice", DecisionQuestion::Choice { choices, .. }) => {
                outcome.choices.push(parse_choice_answer(name, choices, a)?);
            }
            ("score", DecisionQuestion::Score { levels, .. }) => {
                outcome.scores.push(parse_score_answer(name, levels, a)?);
            }
            _ => {
                return Err(parse_err(format!(
                    "answer type '{kind}' does not match '{name}'"
                )));
            }
        }
    }
    if seen.len() != req.questions.len() {
        return Err(parse_err("response is missing answers for some questions"));
    }
    Ok(outcome)
}

/// `/v1/chat/completions` body. Local servers get `max_tokens`; OpenAI cloud gets
/// `max_completion_tokens`.
pub fn chat_body(req: &GenerationRequest, class: EgressClass) -> Value {
    let mut messages = Vec::new();
    if let Some(system) = &req.system {
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.push(json!({"role": "user", "content": req.user}));
    let mut body = json!({"model": req.model, "messages": messages});
    let key = match class {
        EgressClass::Cloud => "max_completion_tokens",
        EgressClass::Loopback => "max_tokens",
    };
    body[key] = json!(req.max_output_tokens);
    if req.json_output {
        body["response_format"] = json!({"type": "json_object"});
    }
    body
}

/// Parse a chat completion object (also the `body` of a batch result line).
pub fn parse_chat_completion(body: &Value) -> Result<GenerationResponse, LlmError> {
    let choice = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .ok_or_else(|| parse_err("missing choices[0]"))?;
    let content = choice
        .get("message")
        .and_then(|m| m.get("content"))
        .ok_or_else(|| parse_err("missing message.content"))?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => {
            return Err(parse_err(
                "message.content is not text (refusal or tool call?)",
            ));
        }
    };
    Ok(GenerationResponse {
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        text,
        finish_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        usage: parse_usage(body.get("usage")),
    })
}

/// `/v1/responses` body.
pub fn responses_body(req: &GenerationRequest) -> Value {
    let mut body = json!({
        "model": req.model,
        "input": req.user,
        "max_output_tokens": req.max_output_tokens,
    });
    if let Some(system) = &req.system {
        body["instructions"] = json!(system);
    }
    if req.json_output {
        body["text"] = json!({"format": {"type": "json_object"}});
    }
    body
}

/// Parse a `/v1/responses` object (`output_text` shortcut or `output[].content[]`).
pub fn parse_responses(body: &Value) -> Result<GenerationResponse, LlmError> {
    let text = if let Some(t) = body
        .get("output_text")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    {
        t.to_string()
    } else {
        let mut out = String::new();
        let items = body
            .get("output")
            .and_then(Value::as_array)
            .ok_or_else(|| parse_err("missing output"))?;
        for item in items {
            if item.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            for part in item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if part.get("type").and_then(Value::as_str) == Some("output_text")
                    && let Some(t) = part.get("text").and_then(Value::as_str)
                {
                    out.push_str(t);
                }
            }
        }
        if out.is_empty() {
            return Err(parse_err("no output_text in response"));
        }
        out
    };
    let finish_reason = match body.get("status").and_then(Value::as_str) {
        Some("incomplete") => Some(
            body.get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("incomplete")
                .to_string(),
        ),
        Some(s) => Some(s.to_string()),
        None => None,
    };
    Ok(GenerationResponse {
        model: body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        text,
        finish_reason,
        usage: parse_usage(body.get("usage")),
    })
}

fn batch_state(s: &str) -> BatchState {
    match s {
        "validating" => BatchState::Validating,
        "in_progress" => BatchState::InProgress,
        "finalizing" => BatchState::Finalizing,
        "completed" => BatchState::Completed,
        "failed" => BatchState::Failed,
        "expired" => BatchState::Expired,
        "cancelling" => BatchState::Cancelling,
        "cancelled" => BatchState::Cancelled,
        other => BatchState::Other(other.chars().take(64).collect()),
    }
}

/// Parse a Batch object.
pub fn parse_batch(body: &Value) -> Result<BatchStatus, LlmError> {
    let counts = body.get("request_counts");
    let count = |k: &str| {
        counts
            .and_then(|c| c.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let opt = |k: &str| {
        body.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Ok(BatchStatus {
        id: str_field(body, "id")?.to_string(),
        state: batch_state(str_field(body, "status")?),
        output_file_id: opt("output_file_id"),
        error_file_id: opt("error_file_id"),
        total: count("total"),
        completed: count("completed"),
        failed: count("failed"),
    })
}

/// Encode batch items as JSONL for the endpoint selected by `api`.
pub fn build_batch_jsonl(
    items: &[BatchItem],
    class: EgressClass,
    api: GenerationApi,
) -> Result<Vec<u8>, LlmError> {
    if items.is_empty() {
        return Err(policy("batch has no items"));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for item in items {
        class.admit(item.request.payload)?;
        if item.custom_id.is_empty()
            || item.custom_id.len() > MAX_CUSTOM_ID_BYTES
            || item.custom_id.chars().any(char::is_control)
            || !seen.insert(item.custom_id.as_str())
        {
            return Err(policy(format!(
                "empty, overlong or duplicate custom_id '{}'",
                item.custom_id.chars().take(32).collect::<String>()
            )));
        }
        let body = match api {
            GenerationApi::ChatCompletions => chat_body(&item.request, class),
            GenerationApi::Responses => responses_body(&item.request),
        };
        let line = json!({
            "custom_id": item.custom_id,
            "method": "POST",
            "url": api.path(),
            "body": body,
        });
        serde_json::to_writer(&mut out, &line)
            .map_err(|e| parse_err(format!("encode batch: {e}")))?;
        out.push(b'\n');
        if out.len() > MAX_BATCH_INPUT_BYTES {
            return Err(policy("batch input exceeds size cap"));
        }
    }
    Ok(out)
}

/// Parse a downloaded batch output/error JSONL file. Malformed lines fail closed.
pub fn parse_batch_results(
    bytes: &[u8],
    api: GenerationApi,
) -> Result<Vec<BatchResultLine>, LlmError> {
    let text = std::str::from_utf8(bytes).map_err(|_| parse_err("batch results are not UTF-8"))?;
    let mut lines = Vec::new();
    for (no, raw) in text.lines().enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(raw)
            .map_err(|e| parse_err(format!("batch result line {}: {e}", no + 1)))?;
        let custom_id = str_field(&v, "custom_id")?.to_string();
        let result = if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            Err(err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("batch item failed")
                .chars()
                .take(512)
                .collect())
        } else {
            let response = v.get("response").ok_or_else(|| {
                parse_err(format!("batch result line {} has no response", no + 1))
            })?;
            let status = response
                .get("status_code")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let body = response.get("body").unwrap_or(&Value::Null);
            if status == 200 {
                Ok(match api {
                    GenerationApi::ChatCompletions => parse_chat_completion(body)?,
                    GenerationApi::Responses => parse_responses(body)?,
                })
            } else {
                Err(format!(
                    "status {status}: {}",
                    body.get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("request failed")
                        .chars()
                        .take(512)
                        .collect::<String>()
                ))
            }
        };
        lines.push(BatchResultLine { custom_id, result });
    }
    Ok(lines)
}

/// OpenAI-dialect client. Endpoint and secret are supplied per call so the same
/// client serves cloud and loopback targets.
#[derive(Clone)]
pub struct OpenAiClient {
    http: HttpClient,
}

impl OpenAiClient {
    #[must_use]
    pub fn new(http: HttpClient) -> Self {
        Self { http }
    }

    fn request_for<E: EgressTarget>(
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        payload: PayloadClass,
        build: impl FnOnce() -> Result<HttpRequest, LlmError>,
    ) -> Result<HttpRequest, LlmError> {
        endpoint.class().admit(payload)?;
        Self::authorize(endpoint, secret, build()?)
    }

    fn authorize<E: EgressTarget>(
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        req: HttpRequest,
    ) -> Result<HttpRequest, LlmError> {
        match (endpoint.class(), secret) {
            (EgressClass::Cloud, None) => Err(policy("cloud endpoint requires an API key")),
            (_, Some(s)) => Ok(req.bearer(s)),
            (EgressClass::Loopback, None) => Ok(req),
        }
    }

    async fn post_json_with_policy<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        payload: Option<PayloadClass>,
        path_and_body: (&str, &Value),
    ) -> Result<Value, LlmError> {
        let (path, body) = path_and_body;
        let http_req = match payload {
            Some(cls) => Self::request_for(endpoint, secret, cls, || {
                HttpRequest::post_json(endpoint.url(path), body)
            })?,
            None => Self::authorize(
                endpoint,
                secret,
                HttpRequest::post_json(endpoint.url(path), body)?,
            )?,
        };
        self.http.send(&http_req).await?.json()
    }

    async fn get_authorized<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        path: &str,
    ) -> Result<crate::http_client::HttpResponse, LlmError> {
        let http_req = Self::authorize(endpoint, secret, HttpRequest::get(endpoint.url(path)))?;
        self.http.send(&http_req).await
    }

    /// `POST /v1/decisions`.
    pub async fn decisions<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        req: &DecisionRequest,
    ) -> Result<DecisionOutcome, LlmError> {
        req.validate()?;
        if !req.media.is_empty() {
            return Err(policy(
                "openai /v1/decisions does not support media attachments",
            ));
        }
        if req.questions.len() > 400 {
            return Err(policy(format!(
                "openai /v1/decisions allows at most 400 questions, got {}",
                req.questions.len()
            )));
        }
        let body = self
            .post_json_with_policy(
                endpoint,
                secret,
                Some(req.payload),
                ("/v1/decisions", &decision_body(req)),
            )
            .await?;
        parse_decision_response(req, &body)
    }

    /// `POST /v1/responses`.
    pub async fn responses<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        req: &GenerationRequest,
    ) -> Result<GenerationResponse, LlmError> {
        let body = self
            .post_json_with_policy(
                endpoint,
                secret,
                Some(req.payload),
                ("/v1/responses", &responses_body(req)),
            )
            .await?;
        parse_responses(&body)
    }

    /// `POST /v1/chat/completions`.
    pub async fn chat_completions<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        req: &GenerationRequest,
    ) -> Result<GenerationResponse, LlmError> {
        let body = self
            .post_json_with_policy(
                endpoint,
                secret,
                Some(req.payload),
                ("/v1/chat/completions", &chat_body(req, endpoint.class())),
            )
            .await?;
        parse_chat_completion(&body)
    }

    /// `POST /v1/files` (`purpose=batch`); returns the file id.
    pub async fn upload_batch_file<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        jsonl: &[u8],
        payload: PayloadClass,
    ) -> Result<String, LlmError> {
        if jsonl.len() > MAX_BATCH_INPUT_BYTES {
            return Err(policy("batch input exceeds size cap"));
        }
        let http_req = Self::request_for(endpoint, secret, payload, || {
            HttpRequest::post_multipart(
                endpoint.url("/v1/files"),
                &[("purpose", "batch")],
                &FilePart {
                    field: "file",
                    filename: "batch.jsonl",
                    content_type: "application/jsonl",
                    data: jsonl,
                },
            )
        })?;
        let body = self.http.send(&http_req).await?.json()?;
        Ok(valid_id(str_field(&body, "id")?)?.to_string())
    }

    /// `POST /v1/batches` over the endpoint selected by `api`, 24h window.
    pub async fn create_batch<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        input_file_id: &str,
        api: GenerationApi,
    ) -> Result<BatchStatus, LlmError> {
        valid_id(input_file_id)?;
        let req_body = json!({
            "input_file_id": input_file_id,
            "endpoint": api.path(),
            "completion_window": "24h",
        });
        let resp = self
            .post_json_with_policy(endpoint, secret, None, ("/v1/batches", &req_body))
            .await?;
        parse_batch(&resp)
    }

    /// `GET /v1/batches/{id}`.
    pub async fn get_batch<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        batch_id: &str,
    ) -> Result<BatchStatus, LlmError> {
        valid_id(batch_id)?;
        let resp = self
            .get_authorized(endpoint, secret, &format!("/v1/batches/{batch_id}"))
            .await?
            .json()?;
        parse_batch(&resp)
    }

    /// `GET /v1/files/{id}/content`.
    pub async fn download_file_content<E: EgressTarget>(
        &self,
        endpoint: &E,
        secret: Option<&RedactedSecret>,
        file_id: &str,
    ) -> Result<Bytes, LlmError> {
        valid_id(file_id)?;
        Ok(self
            .get_authorized(endpoint, secret, &format!("/v1/files/{file_id}/content"))
            .await?
            .body)
    }
}

/// Which OpenAI generation endpoint backs [`LlmGenerationPort`] and batches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GenerationApi {
    ChatCompletions,
    Responses,
}

impl GenerationApi {
    /// Request path, also the batch `endpoint` / JSONL `url`.
    #[must_use]
    pub fn path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/v1/chat/completions",
            Self::Responses => "/v1/responses",
        }
    }
}

/// An [`OpenAiClient`] bound to one endpoint and key; implements the `tb-app` ports.
pub struct OpenAiBackend<E: EgressTarget> {
    client: OpenAiClient,
    endpoint: E,
    secret: Option<RedactedSecret>,
    generation_api: GenerationApi,
}

impl<E: EgressTarget> OpenAiBackend<E> {
    #[must_use]
    pub fn new(
        client: OpenAiClient,
        endpoint: E,
        secret: Option<RedactedSecret>,
        generation_api: GenerationApi,
    ) -> Self {
        Self {
            client,
            endpoint,
            secret,
            generation_api,
        }
    }

    /// Egress class of the bound endpoint (for typestate gates at integration).
    #[must_use]
    pub fn egress_class(&self) -> EgressClass {
        self.endpoint.class()
    }
}

impl<E: EgressTarget> LlmDecisionPort for OpenAiBackend<E> {
    async fn decide(&self, req: &DecisionRequest) -> Result<DecisionOutcome, LlmError> {
        self.client
            .decisions(&self.endpoint, self.secret.as_ref(), req)
            .await
    }
}

impl<E: EgressTarget> LlmGenerationPort for OpenAiBackend<E> {
    async fn generate(&self, req: &GenerationRequest) -> Result<GenerationResponse, LlmError> {
        match self.generation_api {
            GenerationApi::ChatCompletions => {
                self.client
                    .chat_completions(&self.endpoint, self.secret.as_ref(), req)
                    .await
            }
            GenerationApi::Responses => {
                self.client
                    .responses(&self.endpoint, self.secret.as_ref(), req)
                    .await
            }
        }
    }
}

impl<E: EgressTarget> LlmBatchPort for OpenAiBackend<E> {
    async fn submit(&self, items: &[BatchItem]) -> Result<BatchStatus, LlmError> {
        let jsonl = build_batch_jsonl(items, self.endpoint.class(), self.generation_api)?;
        // `build_batch_jsonl` admitted every item; the file itself is cloud-eligible
        // only if all items are, so gate it with the strictest class present.
        let payload = if items
            .iter()
            .any(|i| i.request.payload == PayloadClass::LocalOnly)
        {
            PayloadClass::LocalOnly
        } else {
            PayloadClass::CloudEligible
        };
        let file_id = self
            .client
            .upload_batch_file(&self.endpoint, self.secret.as_ref(), &jsonl, payload)
            .await?;
        self.client
            .create_batch(
                &self.endpoint,
                self.secret.as_ref(),
                &file_id,
                self.generation_api,
            )
            .await
    }

    async fn status(&self, batch_id: &str) -> Result<BatchStatus, LlmError> {
        self.client
            .get_batch(&self.endpoint, self.secret.as_ref(), batch_id)
            .await
    }

    async fn results(&self, output_file_id: &str) -> Result<Vec<BatchResultLine>, LlmError> {
        let bytes = self
            .client
            .download_file_content(&self.endpoint, self.secret.as_ref(), output_file_id)
            .await?;
        parse_batch_results(&bytes, self.generation_api)
    }
}
