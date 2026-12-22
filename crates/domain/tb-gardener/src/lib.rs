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
    PolicyError, ProviderRef, ProvidersPolicy, default_allowed_media_mimes, parse_policy_yaml,
};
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
