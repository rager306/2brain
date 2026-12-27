//! Pure-domain gardener core (0 I/O, 0 `unsafe`, Miri-clean).
//!
//! - [`policy`]: declarative `2brain.gardener-policy/v1` loaded from YAML, fail-closed.
//! - [`dlp`]: compiled DLP engine producing the `CloudPayload` / `LocalPayload` egress typestates.
//! - [`fsm`]: sans-IO meta-prompt state machine, prompt rendering, decision normalizer, checkpoints.
//! - [`cognitive`]: `InfraNodus` state routing, freshness decay, source-hash staleness.
//! - [`sanitize`]: deterministic frontmatter / MOC / Related-bullet repairs.
//!
//! No vault-specific path, project name or MOC stem appears in this crate: all of it is policy data.

#![forbid(unsafe_code)]

pub mod claim_grounding;
pub mod cognitive;
pub mod dlp;
pub mod fsm;
mod fsm_eval;
pub mod policy;
mod policy_validate;
mod policy_yaml;
pub mod sanitize;
pub mod sleep_delta;
pub mod sleep_delta_merge;
pub mod sleep_policy;
pub(crate) mod types {

    use std::collections::BTreeMap;

    use serde::{Deserialize, Serialize};
    use thiserror::Error;

    /// Tolerance applied when range-checking `/v1/decisions` expected values.
    pub(crate) const SCORE_EPSILON: f64 = 1e-9;

    /// Egress route of a classified note.
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum DlpRoute {
        /// Tier-1: never leaves the vault, not even to a local model.
        HardBlocked,
        /// Tier-2: may only be processed by a local provider.
        LocalOnly,
        /// No tier hits; may go to a cloud provider after redaction.
        CloudEligible,
    }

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

    pub(crate) type StepResult = Result<(GardenerState, Vec<GardenerEffect>), FsmError>;

    pub(crate) fn is_valid_placeholder_name(name: &str) -> bool {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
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
}

pub use claim_grounding::{
    ClaimGroundingReport, ClaimMeasureKind, ERR_UNGROUNDED_CLAIMS, GroundedClaim,
    claim_scan_surface, extract_numeric_claims, verify_claim_grounding,
};
pub use cognitive::{
    CognitiveAction, CognitiveRecommendation, CognitiveState, CognitiveStateReport,
    DecayAssessment, DecayRecommendation, StalenessChange, assess_decay, classify_cognitive_state,
    decay_score, diff_source_hashes, effective_half_life,
};
pub use dlp::{
    ClassifiedNote, CloudPayload, DlpEngine, DlpMatch, DlpMatchKind, DlpRoute, DlpSurface, DlpTier,
    LocalPayload,
};
pub use fsm::{
    CHECKPOINT_SCHEMA, DecisionQuestion, DecisionQuestionKind, ExecutionMode, FinishKind, FsmError,
    GardenerCheckpoint, GardenerEffect, GardenerEvent, GardenerFsm, GardenerState, JudgeVerdict,
    PredicateExpr, Progress, RunManifest, StageRole, StageSpec, StageTransition, Target, Usage,
    normalize_expected_score, render_meta_prompt,
};
pub use fsm_eval::{SpreadCheckInput, SpreadEscalation, evaluate_spread_escalation};
pub use policy::{
    CognitiveStateThresholds, DEFAULT_MAX_MEDIA_BYTES, DlpPolicy, EntropyPolicy, FsmBudget,
    FsmPolicy, FsmThresholds, GardenerPolicy, HARD_MAX_MEDIA_BYTES, HygienePolicy, POLICY_SCHEMA,
    PolicyError, ProviderRef, ProvidersPolicy, default_allowed_media_mimes,
};
pub use policy_yaml::parse_policy_yaml;
pub use sanitize::{
    SanitizeError, append_moc_entries_dedup, check_note_substance, preserve_related_bullets,
    remap_superseded_mocs, sanitize_frontmatter,
};
pub use sleep_delta::{
    EvidenceCitation, EvidenceKind, GroundingIndex, GroundingStatus,
    LEGACY_AGY_DREAM_EXPORT_SCHEMA, MAX_DELTA_INPUT_LINES, ParsedSleepDeltaInput,
    SLEEP_CYCLE_SCHEMA, SLEEP_DELTA_INPUT_SCHEMA, SLEEP_DELTA_SCHEMA, ScreenedDeltaInput,
    ScreenedDeltaItem, SleepAuthorityContext, SleepDeltaError, SleepDeltaInputLine, SleepDeltaMeta,
    SleepDeltaOp, SleepDeltaOpKind, SleepRiskClass, SleepTargetAuthority,
    UNTRUSTED_EVIDENCE_FRAMING, classify_sleep_op_authority, is_valid_transcript_citation,
    normalize_evidence_sha256, parse_sleep_delta_input_jsonl, screen_delta_input_dlp,
    verify_op_grounding,
};
pub use sleep_delta_merge::{DeltaMergeError, DeltaMergeOptions, DeltaMergeResult, delta_merge};
pub use sleep_policy::{
    ApplyTarget, DEFAULT_MAX_CHURN_RATIO, DEFAULT_MAX_EDITED_NOTES_PER_CYCLE,
    DEFAULT_MAX_INDEX_BYTES, DEFAULT_MAX_INDEX_LINES, DEFAULT_MAX_NEW_NOTES_PER_CYCLE,
    DEFAULT_MAX_REMOVED_LINKS, DEFAULT_MAX_REPO_MEMORY_BYTES, DEFAULT_MAX_SHRINK_RATIO,
    DEFAULT_MAX_WIKI_TO_CORPUS_RATIO, SLEEP_POLICY_SCHEMA, SleepBudgetCandidate,
    SleepBudgetDecision, SleepBudgetDeferredReason, SleepBudgetInput, SleepPolicy,
    evaluate_sleep_cycle_budget, parse_sleep_policy_yaml, validate_memory_index_caps,
};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_wave43_5;
