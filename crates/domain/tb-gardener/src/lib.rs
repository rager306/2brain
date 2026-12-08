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

pub mod cognitive;
pub mod dlp;
pub mod fsm;
pub mod policy;
mod policy_yaml;
pub mod sanitize;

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
    CHECKPOINT_SCHEMA, DecisionQuestion, FinishKind, FsmError, GardenerCheckpoint, GardenerEffect,
    GardenerEvent, GardenerFsm, GardenerState, JudgeVerdict, PredicateExpr, Progress, StageRole,
    StageSpec, StageTransition, Target, Usage, normalize_expected_score, render_meta_prompt,
};
pub use policy::{
    CognitiveStateThresholds, DlpPolicy, EntropyPolicy, FsmBudget, FsmPolicy, FsmThresholds,
    GardenerPolicy, HygienePolicy, POLICY_SCHEMA, PolicyError, ProviderRef, ProvidersPolicy,
    parse_policy_yaml,
};
pub use sanitize::{
    SanitizeError, append_moc_entries_dedup, preserve_related_bullets, remap_superseded_mocs,
    sanitize_frontmatter,
};

#[cfg(test)]
mod tests;
