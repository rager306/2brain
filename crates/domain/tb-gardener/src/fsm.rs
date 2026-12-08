//! Sans-IO meta-prompt finite-state machine.
//!
//! The machine never performs I/O: callers feed [`GardenerEvent`]s and execute the returned
//! [`GardenerEffect`]s (provider calls, persistence). Stages, thresholds, transitions and caps
//! all come from [`FsmPolicy`]; no stage name or prompt text lives in this file.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::dlp::DlpRoute;
use crate::fsm_eval::{
    DecisionAnswerMaps, Outcome, classify_dlp_route, enter_stage, follow, hold, on_decision,
    over_budget, request_generation, spend,
};
use crate::policy::FsmPolicy;

/// Checkpoint schema identifier.
pub const CHECKPOINT_SCHEMA: &str = "2brain.gardener-checkpoint/v1";

/// Tolerance applied when range-checking `/v1/decisions` expected values.
pub(crate) const SCORE_EPSILON: f64 = 1e-9;

/// Errors raised by the pure FSM helpers.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum FsmError {
    /// A `{{name}}` placeholder had no value in the variable map.
    #[error("unresolved placeholder `{{{{{0}}}}}`")]
    UnresolvedPlaceholder(String),
    /// A `{{` was never closed or the placeholder name is malformed.
    #[error("malformed placeholder at byte {0}")]
    MalformedPlaceholder(usize),
    /// The rendered prompt was empty after trimming.
    #[error("rendered prompt is empty")]
    EmptyPrompt,
    /// `num_levels` was below the minimum of two.
    #[error("decision question needs at least 2 levels, got {0}")]
    InvalidLevels(u32),
    /// A raw expected value was NaN or infinite.
    #[error("expected value is not finite")]
    NonFiniteScore,
    /// A raw expected value fell outside `0..=num_levels-1`.
    #[error("expected value {raw} outside 0..={max}")]
    ScoreOutOfRange {
        /// Offending raw value.
        raw: f64,
        /// Largest legal raw value.
        max: u32,
    },
    /// The event is not legal in the current state.
    #[error("event `{event}` is not valid in state `{state}`")]
    WrongEvent {
        /// State label.
        state: &'static str,
        /// Event label.
        event: &'static str,
    },
    /// The state is terminal and accepts no further events.
    #[error("state `{0}` is terminal")]
    Terminal(&'static str),
    /// The state or a transition referenced a stage that the policy does not define.
    #[error("unknown stage `{0}`")]
    UnknownStage(String),
    /// A decision question received no answer.
    #[error("missing answer for decision question `{0}`")]
    MissingAnswer(String),
    /// An answer was supplied for a question the stage does not ask.
    #[error("unexpected answer for `{0}`")]
    UnexpectedAnswer(String),
    /// Checkpoint serialization or validation failed.
    #[error("checkpoint error: {0}")]
    Checkpoint(String),
}

/// Execution mode controlling pure-FSM, judge-only, and full judge+LLM cascades.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    /// Zero network calls: DLP, substance/MinHash guards, deterministic sanitizers, and rehearsal.
    PureFsm,
    /// Calibrated decision judge routing + deterministic sanitizers + rehearsal (no generative LLM).
    FsmJudge,
    /// Full cascade: Stage A calibrated judge -> Stage B generative LLM -> Stage C judge + rehearsal.
    #[default]
    FsmJudgeLlm,
}

impl ExecutionMode {
    /// Stable kebab-case label.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::PureFsm => "pure-fsm",
            Self::FsmJudge => "fsm-judge",
            Self::FsmJudgeLlm => "fsm-judge-llm",
        }
    }
}

/// How a stage participates in the pipeline.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageRole {
    /// Decision questions only; the stage passes or fails without generation.
    Gate,
    /// Decision (optional) → generation → judge, with bounded retries.
    Generate,
}

fn default_score_levels() -> u32 {
    5
}

/// Wire question shape for calibrated Stage A decision calls.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DecisionQuestionKind {
    /// Ordinal `0..=levels-1` expected score.
    #[default]
    Score,
    /// Binary `noul` probability in `0..=1`.
    Predicate,
    /// Categorical mutually-exclusive options (use `"none"` to indicate no action).
    Choice {
        /// Allowed categorical option values.
        options: Vec<String>,
    },
}

/// One calibrated `/v1/decisions` or `/v1/systemone` question.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DecisionQuestion {
    /// Stable answer key.
    pub key: String,
    /// Question text sent to the decision provider.
    pub prompt: String,
    /// Number of ordinal levels `N`; raw expected values live in `0..=N-1`.
    #[serde(default = "default_score_levels")]
    pub levels: u32,
    /// Decision question kind (`score`, `predicate`/`noul`, or `choice`).
    #[serde(default)]
    pub kind: DecisionQuestionKind,
    /// Invert binary predicate probability (`p -> 1 - p`) when question polarity is opposite to action.
    #[serde(default)]
    pub invert: bool,
    /// Optional 2nd-axis confidence floor overriding stage/policy default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_confidence: Option<f64>,
}

/// Declarative predicate over a [`JudgeVerdict`]. Missing keys and NaN values fail closed.
#[derive(Clone, Debug, PartialEq)]
pub enum PredicateExpr {
    /// Every predicate in the verdict is `>= min`, and at least one exists.
    AllPredicatesGte(f64),
    /// The named predicate is `>= min`.
    PredicateGte {
        /// Predicate key.
        key: String,
        /// Inclusive lower bound.
        min: f64,
    },
    /// The named predicate is `<= max` (supports inverted-polarity checks cleanly).
    PredicateLte {
        /// Predicate key.
        key: String,
        /// Inclusive upper bound.
        max: f64,
    },
    /// The named score is `>= min`.
    ScoreGte {
        /// Score key.
        key: String,
        /// Inclusive lower bound.
        min: f64,
    },
    /// The named score is `<= max`.
    ScoreLte {
        /// Score key.
        key: String,
        /// Inclusive upper bound.
        max: f64,
    },
    /// The named 2nd-axis confidence is `>= min`.
    ConfidenceGte {
        /// Answer key whose confidence is checked.
        key: String,
        /// Inclusive lower bound in `0..=1`.
        min: f64,
    },
    /// The named choice is one of `allowed`.
    ChoiceIn {
        /// Choice key.
        key: String,
        /// Accepted values.
        allowed: Vec<String>,
    },
    /// The local (deterministic) validator accepted the output.
    LocalValid,
    /// All sub-expressions hold (empty `And` is false).
    And(Vec<PredicateExpr>),
    /// Any sub-expression holds (empty `Or` is false).
    Or(Vec<PredicateExpr>),
}

/// Declarative stage definition.
#[derive(Clone, Debug, PartialEq)]
pub struct StageSpec {
    /// Stage identifier (the key in the policy stage map).
    pub id: String,
    /// Role in the pipeline.
    pub role: StageRole,
    /// Meta-prompt template with `{{var}}` placeholders.
    pub prompt_template: String,
    /// Calibrated decision questions (may be empty for `Generate` stages).
    pub decision_questions: Vec<DecisionQuestion>,
    /// Judge gate over the verdict (ignored for `Gate` stages).
    pub gate_expr: PredicateExpr,
}

/// Where the machine goes when a stage resolves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Target {
    /// Enter another stage.
    Stage(String),
    /// Finish as [`GardenerState::ReadyForApply`].
    Ready,
    /// Finish as [`GardenerState::Hold`].
    Hold,
    /// Finish as [`GardenerState::Skipped`].
    Skip,
}

/// Stage outcome routing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StageTransition {
    /// Decision/judge passed.
    pub on_pass: Target,
    /// Judge failed after exhausting attempts.
    pub on_fail: Target,
    /// Decision said "do not act".
    pub on_skip: Target,
}

impl Default for StageTransition {
    fn default() -> Self {
        Self {
            on_pass: Target::Ready,
            on_fail: Target::Hold,
            on_skip: Target::Skip,
        }
    }
}

/// Provider usage accumulated for one note.
#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Tokens consumed.
    pub tokens: u64,
    /// Cost in USD.
    pub cost_usd: f64,
}

/// Judge output evaluated by [`PredicateExpr`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JudgeVerdict {
    /// Boolean-ish predicate confidences keyed by name.
    pub predicates: BTreeMap<String, f64>,
    /// Numeric scores keyed by name.
    pub scores: BTreeMap<String, f64>,
    /// Categorical choices keyed by name.
    pub choices: BTreeMap<String, String>,
    /// Result of the deterministic local validator.
    pub local_valid: bool,
    /// 2nd-axis confidence scores keyed by question name (`0..=1`).
    #[serde(default)]
    pub confidences: BTreeMap<String, f64>,
    /// Full calibrated option/level probability maps keyed by question name.
    #[serde(default)]
    pub probabilities: BTreeMap<String, BTreeMap<String, f64>>,
}

/// Per-run progress carried by non-terminal states.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    /// DLP routing chosen for this note.
    pub route: DlpRoute,
    /// Accumulated provider usage.
    pub spent: Usage,
    /// Generations requested in the current stage.
    pub attempts: u32,
}

/// Machine state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum GardenerState {
    /// Waiting for the DLP verdict.
    Queued,
    /// DLP passed; waiting for `Begin`.
    DlpClassified {
        /// Egress route.
        route: DlpRoute,
    },
    /// Waiting for decision answers.
    AwaitingDecision {
        /// Active stage.
        stage: String,
        /// Run progress.
        progress: Progress,
    },
    /// Waiting for a generated candidate.
    AwaitingGeneration {
        /// Active stage.
        stage: String,
        /// Run progress.
        progress: Progress,
    },
    /// Waiting for the judge verdict.
    AwaitingJudge {
        /// Active stage.
        stage: String,
        /// Run progress.
        progress: Progress,
    },
    /// Candidate accepted; the caller may apply it.
    ReadyForApply {
        /// Final progress.
        progress: Progress,
    },
    /// Stopped for human review.
    Hold {
        /// Stable machine-readable reasons.
        reasons: Vec<String>,
    },
    /// Nothing to do.
    Skipped,
    /// DLP tier-1 hit; never leaves the vault.
    HardBlocked,
}

impl GardenerState {
    /// Stable state label.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::DlpClassified { .. } => "dlp_classified",
            Self::AwaitingDecision { .. } => "awaiting_decision",
            Self::AwaitingGeneration { .. } => "awaiting_generation",
            Self::AwaitingJudge { .. } => "awaiting_judge",
            Self::ReadyForApply { .. } => "ready_for_apply",
            Self::Hold { .. } => "hold",
            Self::Skipped => "skipped",
            Self::HardBlocked => "hard_blocked",
        }
    }

    /// Whether no further events are accepted.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::ReadyForApply { .. } | Self::Hold { .. } | Self::Skipped | Self::HardBlocked
        )
    }
}

/// Input event.
#[derive(Clone, Debug, PartialEq)]
pub enum GardenerEvent {
    /// DLP verdict for the queued note.
    DlpClassified(DlpRoute),
    /// Start the entry stage.
    Begin,
    /// Raw answers keyed by question key.
    DecisionAnswered {
        /// Score expected values (`0..=N-1`) or predicate probabilities (`0..=1`).
        answers: BTreeMap<String, f64>,
        /// Optional 2nd-axis confidences (`0..=1`) keyed by question key.
        confidences: BTreeMap<String, f64>,
        /// Optional categorical selections keyed by question key.
        choices: BTreeMap<String, String>,
        /// Usage of the decision call.
        usage: Usage,
    },
    /// A candidate was generated.
    Generated {
        /// Usage of the generation call.
        usage: Usage,
    },
    /// The judge returned a verdict.
    Judged {
        /// Judge output.
        verdict: JudgeVerdict,
        /// Usage of the judge call.
        usage: Usage,
    },
    /// A provider call failed; the run holds for review.
    ProviderFailed {
        /// Short machine-readable reason (no secrets).
        reason: String,
    },
}

impl GardenerEvent {
    /// Convenience constructor for score/predicate answers without separate confidence/choice maps.
    #[must_use]
    pub fn decision_answered(answers: BTreeMap<String, f64>, usage: Usage) -> Self {
        Self::DecisionAnswered {
            answers,
            confidences: BTreeMap::new(),
            choices: BTreeMap::new(),
            usage,
        }
    }

    const fn label(&self) -> &'static str {
        match self {
            Self::DlpClassified(_) => "dlp_classified",
            Self::Begin => "begin",
            Self::DecisionAnswered { .. } => "decision_answered",
            Self::Generated { .. } => "generated",
            Self::Judged { .. } => "judged",
            Self::ProviderFailed { .. } => "provider_failed",
        }
    }
}

/// Final disposition reported by [`GardenerEffect::Finished`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishKind {
    /// Candidate accepted.
    ReadyForApply,
    /// Needs review.
    Hold,
    /// Nothing to do.
    Skipped,
    /// DLP tier-1 block.
    HardBlocked,
}

/// Output effect for the driver to execute.
#[derive(Clone, Debug, PartialEq)]
pub enum GardenerEffect {
    /// Ask the decision provider the stage questions.
    RequestDecision {
        /// Stage id.
        stage: String,
        /// Egress route.
        route: DlpRoute,
        /// Questions to ask.
        questions: Vec<DecisionQuestion>,
    },
    /// Generate a candidate (1-based attempt number).
    RequestGeneration {
        /// Stage id.
        stage: String,
        /// Egress route.
        route: DlpRoute,
        /// Attempt number within the stage.
        attempt: u32,
    },
    /// Judge the candidate.
    RequestJudge {
        /// Stage id.
        stage: String,
        /// Egress route.
        route: DlpRoute,
    },
    /// The run reached a terminal state.
    Finished(FinishKind),
}

/// Render a meta-prompt, substituting `{{name}}` from `vars` in a single pass.
///
/// Substituted values are never re-scanned, so variable content cannot inject placeholders.
///
/// # Errors
/// [`FsmError::UnresolvedPlaceholder`] for an unknown variable, [`FsmError::MalformedPlaceholder`]
/// for an unterminated or ill-named placeholder, and [`FsmError::EmptyPrompt`] for a blank result.
pub fn render_meta_prompt(
    template: &str,
    vars: &BTreeMap<String, String>,
) -> Result<String, FsmError> {
    let mut out = String::with_capacity(template.len());
    let mut cursor = 0;
    while let Some(rel) = template[cursor..].find("{{") {
        let open = cursor + rel;
        out.push_str(&template[cursor..open]);
        let name_start = open + 2;
        let close = template[name_start..]
            .find("}}")
            .map(|r| name_start + r)
            .ok_or(FsmError::MalformedPlaceholder(open))?;
        let name = template[name_start..close].trim();
        if !is_valid_placeholder_name(name) {
            return Err(FsmError::MalformedPlaceholder(open));
        }
        let value = vars
            .get(name)
            .ok_or_else(|| FsmError::UnresolvedPlaceholder(name.to_owned()))?;
        out.push_str(value);
        cursor = close + 2;
    }
    out.push_str(&template[cursor..]);
    if out.trim().is_empty() {
        return Err(FsmError::EmptyPrompt);
    }
    Ok(out)
}

/// Validate template syntax without variables; returns placeholder names in order.
///
/// # Errors
/// [`FsmError::MalformedPlaceholder`] or [`FsmError::EmptyPrompt`].
pub fn template_placeholders(template: &str) -> Result<Vec<String>, FsmError> {
    let mut names = Vec::new();
    let mut cursor = 0;
    while let Some(rel) = template[cursor..].find("{{") {
        let open = cursor + rel;
        let name_start = open + 2;
        let close = template[name_start..]
            .find("}}")
            .map(|r| name_start + r)
            .ok_or(FsmError::MalformedPlaceholder(open))?;
        let name = template[name_start..close].trim();
        if !is_valid_placeholder_name(name) {
            return Err(FsmError::MalformedPlaceholder(open));
        }
        names.push(name.to_owned());
        cursor = close + 2;
    }
    if template.trim().is_empty() {
        return Err(FsmError::EmptyPrompt);
    }
    Ok(names)
}

fn is_valid_placeholder_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Map a raw 0-based `/v1/decisions` expected value (`0..=N-1`) onto the ordinal `1..=N` scale.
///
/// # Errors
/// [`FsmError::InvalidLevels`] when `num_levels < 2`, [`FsmError::NonFiniteScore`] for NaN/∞, and
/// [`FsmError::ScoreOutOfRange`] outside `0..=num_levels-1` (within a `1e-9` tolerance).
pub fn normalize_expected_score(raw_0_based: f64, num_levels: u32) -> Result<f64, FsmError> {
    if num_levels < 2 {
        return Err(FsmError::InvalidLevels(num_levels));
    }
    if !raw_0_based.is_finite() {
        return Err(FsmError::NonFiniteScore);
    }
    let max = num_levels - 1;
    if raw_0_based < -SCORE_EPSILON || raw_0_based > f64::from(max) + SCORE_EPSILON {
        return Err(FsmError::ScoreOutOfRange {
            raw: raw_0_based,
            max,
        });
    }
    Ok(raw_0_based.clamp(0.0, f64::from(max)) + 1.0)
}

/// Audit manifest metadata stored alongside a [`GardenerCheckpoint`] (HarnessMM CCS ledger).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunManifest {
    /// FSM execution mode (`pure-fsm`, `fsm-judge`, `fsm-judge-llm`).
    pub mode: ExecutionMode,
    /// Primary judge or generator model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Secondary cross-family judge invoked for gray-zone `Agreement Gate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary_model_id: Option<String>,
    /// Rubric / policy identifier or entry stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rubric_id: Option<String>,
    /// Threshold applied when routing decision scores/predicates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    /// Calibrated agreement / comparison outcome (`agree`, `disagree`, `gray_zone`, `deterministic`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<String>,
    /// Minimum observed 2nd-axis decision/judge confidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    /// `true` when any deterministic rehearsal/validator callback was bypassed (always `false` in guarded flows).
    #[serde(default)]
    pub bypassed_callback: bool,
    /// Estimated total USD spend recorded for this note.
    #[serde(default)]
    pub cost_usd: f64,
}

/// Persisted machine snapshot (`2brain.gardener-checkpoint/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GardenerCheckpoint {
    /// Schema identifier; must equal [`CHECKPOINT_SCHEMA`].
    pub schema: String,
    /// Note path.
    pub path: String,
    /// Content digest of the note the run started from.
    pub note_hash: String,
    /// Machine state.
    pub state: GardenerState,
    /// Optional provenance & calibration manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<RunManifest>,
}

impl GardenerCheckpoint {
    /// Build a checkpoint with the current schema id.
    #[must_use]
    pub fn new(
        path: impl Into<String>,
        note_hash: impl Into<String>,
        state: GardenerState,
    ) -> Self {
        Self {
            schema: CHECKPOINT_SCHEMA.to_owned(),
            path: path.into(),
            note_hash: note_hash.into(),
            state,
            manifest: None,
        }
    }

    /// Attach a [`RunManifest`] to this checkpoint.
    #[must_use]
    pub fn with_manifest(mut self, manifest: RunManifest) -> Self {
        self.manifest = Some(manifest);
        self
    }

    /// Serialize to compact JSON.
    ///
    /// # Errors
    /// [`FsmError::Checkpoint`] if serialization fails (e.g. a non-finite cost).
    pub fn to_json(&self) -> Result<String, FsmError> {
        serde_json::to_string(self).map_err(|e| FsmError::Checkpoint(e.to_string()))
    }

    /// Parse and validate JSON.
    ///
    /// # Errors
    /// [`FsmError::Checkpoint`] on malformed JSON, unknown fields, or a schema mismatch.
    pub fn from_json(json: &str) -> Result<Self, FsmError> {
        let checkpoint: Self =
            serde_json::from_str(json).map_err(|e| FsmError::Checkpoint(e.to_string()))?;
        if checkpoint.schema != CHECKPOINT_SCHEMA {
            return Err(FsmError::Checkpoint(format!(
                "unsupported schema `{}`",
                checkpoint.schema
            )));
        }
        Ok(checkpoint)
    }
}

/// The pure transition function.
#[derive(Copy, Clone, Debug, Default)]
pub struct GardenerFsm;

pub(crate) type StepResult = Result<(GardenerState, Vec<GardenerEffect>), FsmError>;

impl GardenerFsm {
    /// Advance one event.
    ///
    /// # Errors
    /// [`FsmError`] for events illegal in `state`, terminal states, unknown stages, or malformed
    /// decision answers. Policy outcomes (hold, skip, budget) are states, not errors.
    pub fn step(state: GardenerState, event: GardenerEvent, policy: &FsmPolicy) -> StepResult {
        if state.is_terminal() {
            return Err(FsmError::Terminal(state.label()));
        }
        if let GardenerEvent::ProviderFailed { reason } = &event {
            return Ok(hold(vec![format!("provider_failed: {reason}")]));
        }
        let state_label = state.label();
        let event_label = event.label();
        match (state, event) {
            (GardenerState::Queued, GardenerEvent::DlpClassified(route)) => {
                classify_dlp_route(route)
            }
            (GardenerState::DlpClassified { route }, GardenerEvent::Begin) => {
                let progress = Progress {
                    route,
                    spent: Usage::default(),
                    attempts: 0,
                };
                enter_stage(policy, &policy.entry_stage, progress)
            }
            (
                GardenerState::AwaitingDecision { stage, progress },
                GardenerEvent::DecisionAnswered {
                    answers,
                    confidences,
                    choices,
                    usage,
                },
            ) => step_decision(
                policy,
                &stage,
                progress,
                DecisionPayload {
                    answers,
                    confidences,
                    choices,
                    usage,
                },
            ),
            (
                GardenerState::AwaitingGeneration { stage, progress },
                GardenerEvent::Generated { usage },
            ) => step_generation(policy, stage, progress, usage),
            (
                GardenerState::AwaitingJudge { stage, progress },
                GardenerEvent::Judged { verdict, usage },
            ) => step_judge(policy, stage, progress, (verdict, usage)),
            _ => Err(FsmError::WrongEvent {
                state: state_label,
                event: event_label,
            }),
        }
    }
}

struct DecisionPayload {
    answers: BTreeMap<String, f64>,
    confidences: BTreeMap<String, f64>,
    choices: BTreeMap<String, String>,
    usage: Usage,
}

fn step_decision(
    policy: &FsmPolicy,
    stage: &str,
    mut progress: Progress,
    payload: DecisionPayload,
) -> StepResult {
    spend(&mut progress, payload.usage);
    if let Some(reasons) = over_budget(&progress, policy) {
        return Ok(hold(reasons));
    }
    on_decision(
        policy,
        stage,
        progress,
        &DecisionAnswerMaps {
            answers: &payload.answers,
            confidences: &payload.confidences,
            choices: &payload.choices,
        },
    )
}

fn step_generation(
    policy: &FsmPolicy,
    stage: String,
    mut progress: Progress,
    usage: Usage,
) -> StepResult {
    spend(&mut progress, usage);
    if let Some(reasons) = over_budget(&progress, policy) {
        return Ok(hold(reasons));
    }
    let route = progress.route;
    Ok((
        GardenerState::AwaitingJudge {
            stage: stage.clone(),
            progress,
        },
        vec![GardenerEffect::RequestJudge { stage, route }],
    ))
}

fn step_judge(
    policy: &FsmPolicy,
    stage: String,
    mut progress: Progress,
    (verdict, usage): (JudgeVerdict, Usage),
) -> StepResult {
    spend(&mut progress, usage);
    if let Some(reasons) = over_budget(&progress, policy) {
        return Ok(hold(reasons));
    }
    let spec = policy.stage(&stage)?;
    if spec.gate_expr.eval(&verdict) {
        return follow(policy, &stage, Outcome::Pass, progress);
    }
    if progress.attempts < policy.budget.max_generation_attempts {
        return Ok(request_generation(stage, progress));
    }
    follow(policy, &stage, Outcome::Fail, progress)
}
