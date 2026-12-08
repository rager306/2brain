//! LLM ports and wire-neutral DTOs (0 I/O, 0 network dependencies).
//!
//! `tb-app` stays free of `tokio`/`hyper`: the traits use native async-fn-in-trait
//! (`impl Future + Send`), which needs no runtime crate. Concrete HTTP/TLS adapters
//! live in `crates/adapters/tb-llm` and are wired only by `two-brain`.
//!
//! Egress is fail-closed: every request names its [`PayloadClass`] and every endpoint
//! names its [`EgressClass`]; [`EgressClass::admit`] is the single admission rule.

use std::collections::BTreeSet;
use std::future::Future;

use thiserror::Error;

/// Upper bound on questions per `/v1/decisions` request (provider limit).
pub const MAX_DECISION_QUESTIONS: usize = 400;

/// Classification of a payload produced by the local DLP scanner.
///
/// `HardBlocked` content has no representation here on purpose: it can never be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PayloadClass {
    /// May only be sent to a loopback endpoint.
    LocalOnly,
    /// DLP-cleared; may be sent to a cloud endpoint.
    CloudEligible,
}

/// Where an endpoint sends bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EgressClass {
    /// Remote HTTPS provider.
    Cloud,
    /// Validated loopback server (`127.0.0.1`, `[::1]`, `localhost`).
    Loopback,
}

impl EgressClass {
    /// The single admission rule: cloud endpoints accept only `CloudEligible` payloads.
    pub fn admit(self, payload: PayloadClass) -> Result<(), LlmError> {
        match (self, payload) {
            (Self::Cloud, PayloadClass::LocalOnly) => Err(LlmError::PolicyViolation(
                "local-only payload refused by cloud endpoint".to_string(),
            )),
            _ => Ok(()),
        }
    }
}

/// Failure classes of an LLM call. Messages never contain credentials.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum LlmError {
    /// Definitive HTTP rejection (`400/401/403/404/422/...`): never retried.
    #[error("non-retryable HTTP {status}: {message}")]
    NonRetryableHttp { status: u16, message: String },
    /// Transient HTTP failure (`429/5xx`) that exhausted its retry budget.
    #[error("retryable HTTP {status} (retries exhausted): {message}")]
    RetryableHttp { status: u16, message: String },
    /// Connect/TLS/IO/timeout failure that exhausted its retry budget.
    #[error("transport error: {0}")]
    Transport(String),
    /// Response body did not match the expected wire shape.
    #[error("parse error: {0}")]
    Parse(String),
    /// Request refused locally before any byte left the process.
    #[error("policy violation: {0}")]
    PolicyViolation(String),
}

/// Token accounting reported by a provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LlmUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

impl LlmUsage {
    /// Saturating sum (never panics or wraps).
    #[must_use]
    pub fn saturating_add(self, other: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            total_tokens: self.total_tokens.saturating_add(other.total_tokens),
        }
    }
}

/// One selectable option of a [`DecisionQuestion::Choice`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionChoice {
    pub value: String,
    pub description: String,
}

/// One ordered level of a [`DecisionQuestion::Score`]; its 0-based index is its wire value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScoreLevel {
    pub label: String,
    pub description: String,
}

/// A typed question asked of the decision model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecisionQuestion {
    /// True/false with a probability.
    Predicate { name: String, instructions: String },
    /// Exactly one of `choices`.
    Choice {
        name: String,
        instructions: String,
        choices: Vec<DecisionChoice>,
    },
    /// Rubric score over ordered `levels` (expected value is 0-based).
    Score {
        name: String,
        instructions: String,
        levels: Vec<ScoreLevel>,
    },
}

impl DecisionQuestion {
    /// Unique question name echoed back by the provider.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Predicate { name, .. } | Self::Choice { name, .. } | Self::Score { name, .. } => {
                name
            }
        }
    }
}

/// `POST /v1/decisions` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionRequest {
    pub model: String,
    pub input: String,
    pub questions: Vec<DecisionQuestion>,
    pub payload: PayloadClass,
}

impl DecisionRequest {
    /// Structural validation performed before any network I/O.
    pub fn validate(&self) -> Result<(), LlmError> {
        let bad = |msg: String| Err(LlmError::PolicyViolation(msg));
        if self.model.trim().is_empty() {
            return bad("decision request has an empty model".to_string());
        }
        if self.questions.is_empty() || self.questions.len() > MAX_DECISION_QUESTIONS {
            return bad(format!(
                "decision request needs 1..={MAX_DECISION_QUESTIONS} questions, got {}",
                self.questions.len()
            ));
        }
        let mut seen = BTreeSet::new();
        for q in &self.questions {
            if q.name().trim().is_empty() || !seen.insert(q.name()) {
                return bad(format!("empty or duplicate question name '{}'", q.name()));
            }
            match q {
                DecisionQuestion::Predicate { .. } => {}
                DecisionQuestion::Choice { name, choices, .. } => {
                    let values: BTreeSet<_> = choices.iter().map(|c| c.value.as_str()).collect();
                    if choices.len() < 2 || values.len() != choices.len() {
                        return bad(format!("choice '{name}' needs >= 2 distinct values"));
                    }
                }
                DecisionQuestion::Score { name, levels, .. } => {
                    if levels.len() < 2 {
                        return bad(format!("score '{name}' needs >= 2 levels"));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Answer to a [`DecisionQuestion::Predicate`].
#[derive(Clone, Debug, PartialEq)]
pub struct PredicateAnswer {
    pub name: String,
    /// Probability in `[0, 1]` that the predicate holds.
    pub probability: f64,
}

/// Answer to a [`DecisionQuestion::Choice`].
#[derive(Clone, Debug, PartialEq)]
pub struct ChoiceAnswer {
    pub name: String,
    pub choice: String,
    pub probabilities: Vec<(String, f64)>,
    pub confidence: Option<f64>,
}

/// Answer to a [`DecisionQuestion::Score`].
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreAnswer {
    pub name: String,
    /// Probability-weighted 0-based expected level.
    pub score: f64,
    /// Probability per level, indexed by 0-based level.
    pub probabilities: Vec<f64>,
    pub confidence: Option<f64>,
}

/// Parsed `/v1/decisions` response, split by question kind (order preserved per kind).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DecisionOutcome {
    pub model: String,
    pub predicates: Vec<PredicateAnswer>,
    pub choices: Vec<ChoiceAnswer>,
    pub scores: Vec<ScoreAnswer>,
    pub usage: LlmUsage,
}

/// Plain text generation request (system + single user turn).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationRequest {
    pub model: String,
    pub system: Option<String>,
    pub user: String,
    pub max_output_tokens: u32,
    /// Ask the provider for a single JSON object where it supports it.
    pub json_output: bool,
    pub payload: PayloadClass,
}

/// Generated text plus accounting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationResponse {
    pub model: String,
    pub text: String,
    pub finish_reason: Option<String>,
    pub usage: LlmUsage,
}

/// One request inside an asynchronous batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchItem {
    pub custom_id: String,
    pub request: GenerationRequest,
}

/// Provider batch lifecycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchState {
    Validating,
    InProgress,
    Finalizing,
    Completed,
    Failed,
    Expired,
    Cancelling,
    Cancelled,
    Other(String),
}

impl BatchState {
    /// Terminal states never change again.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Expired | Self::Cancelled
        )
    }
}

/// Snapshot of a submitted batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchStatus {
    pub id: String,
    pub state: BatchState,
    pub output_file_id: Option<String>,
    pub error_file_id: Option<String>,
    pub total: u64,
    pub completed: u64,
    pub failed: u64,
}

/// One line of a downloaded batch result file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchResultLine {
    pub custom_id: String,
    pub result: Result<GenerationResponse, String>,
}

/// Typed judgements (`/v1/decisions`).
pub trait LlmDecisionPort: Send + Sync {
    fn decide(
        &self,
        req: &DecisionRequest,
    ) -> impl Future<Output = Result<DecisionOutcome, LlmError>> + Send;
}

/// Free-form generation.
pub trait LlmGenerationPort: Send + Sync {
    fn generate(
        &self,
        req: &GenerationRequest,
    ) -> impl Future<Output = Result<GenerationResponse, LlmError>> + Send;
}

/// Asynchronous discounted batches.
pub trait LlmBatchPort: Send + Sync {
    fn submit(
        &self,
        items: &[BatchItem],
    ) -> impl Future<Output = Result<BatchStatus, LlmError>> + Send;

    fn status(&self, batch_id: &str) -> impl Future<Output = Result<BatchStatus, LlmError>> + Send;

    fn results(
        &self,
        output_file_id: &str,
    ) -> impl Future<Output = Result<Vec<BatchResultLine>, LlmError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(questions: Vec<DecisionQuestion>) -> DecisionRequest {
        DecisionRequest {
            model: "m".into(),
            input: "x".into(),
            questions,
            payload: PayloadClass::CloudEligible,
        }
    }

    fn pred(name: &str) -> DecisionQuestion {
        DecisionQuestion::Predicate {
            name: name.into(),
            instructions: "?".into(),
        }
    }

    #[test]
    fn cloud_refuses_local_only_payloads() {
        assert!(
            EgressClass::Cloud
                .admit(PayloadClass::CloudEligible)
                .is_ok()
        );
        assert!(matches!(
            EgressClass::Cloud.admit(PayloadClass::LocalOnly),
            Err(LlmError::PolicyViolation(_))
        ));
        assert!(EgressClass::Loopback.admit(PayloadClass::LocalOnly).is_ok());
        assert!(
            EgressClass::Loopback
                .admit(PayloadClass::CloudEligible)
                .is_ok()
        );
    }

    #[test]
    fn decision_validation_rejects_malformed_requests() {
        assert!(req(vec![pred("a"), pred("b")]).validate().is_ok());
        assert!(req(vec![]).validate().is_err());
        assert!(req(vec![pred("a"), pred("a")]).validate().is_err());
        assert!(req(vec![pred(" ")]).validate().is_err());
        let one_choice = DecisionQuestion::Choice {
            name: "c".into(),
            instructions: "?".into(),
            choices: vec![DecisionChoice {
                value: "a".into(),
                description: String::new(),
            }],
        };
        assert!(req(vec![one_choice]).validate().is_err());
        let one_level = DecisionQuestion::Score {
            name: "s".into(),
            instructions: "?".into(),
            levels: vec![ScoreLevel {
                label: "l".into(),
                description: String::new(),
            }],
        };
        assert!(req(vec![one_level]).validate().is_err());
        let many = (0..=MAX_DECISION_QUESTIONS)
            .map(|i| pred(&format!("q{i}")))
            .collect();
        assert!(req(many).validate().is_err());
    }

    #[test]
    fn usage_addition_saturates_and_batch_terminal_states() {
        let big = LlmUsage {
            input_tokens: u64::MAX,
            output_tokens: 1,
            total_tokens: 1,
        };
        let sum = big.saturating_add(big);
        assert_eq!(sum.input_tokens, u64::MAX);
        assert_eq!(sum.output_tokens, 2);
        assert!(BatchState::Completed.is_terminal());
        assert!(!BatchState::InProgress.is_terminal());
        assert!(!BatchState::Other("x".into()).is_terminal());
    }
}
