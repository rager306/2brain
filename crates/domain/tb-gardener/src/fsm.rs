//! Sans-IO meta-prompt finite-state machine.
//!
//! The machine never performs I/O: callers feed [`GardenerEvent`]s and execute the returned
//! [`GardenerEffect`]s (provider calls, persistence). Stages, thresholds, transitions and caps
//! all come from [`FsmPolicy`]; no stage name or prompt text lives in this file.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::fsm_eval::{
    DecisionAnswerMaps, Outcome, classify_dlp_route, enter_stage, follow, hold, on_decision,
    over_budget, request_generation, spend,
};
use crate::policy::FsmPolicy;
pub use crate::types::{
    DecisionQuestion, DecisionQuestionKind, ExecutionMode, FinishKind, FsmError, GardenerEffect,
    GardenerState, JudgeVerdict, PredicateExpr, Progress, StageRole, StageSpec, StageTransition,
    Target, Usage, normalize_expected_score, template_placeholders,
};
use crate::types::{DlpRoute, StepResult, is_valid_placeholder_name};

/// Checkpoint schema identifier.
pub const CHECKPOINT_SCHEMA: &str = "2brain.gardener-checkpoint/v1";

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
