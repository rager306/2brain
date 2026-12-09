//! Pure-domain 5-phase SPARC bounded deep-research engine (`ADR-0014` Wave 46).
//!
//! Zero I/O, zero `unsafe`, deterministic and Miri-clean.

#![forbid(unsafe_code)]

pub mod evidence;
pub mod retree;
pub mod sparc;
pub mod spec;
pub mod writeback;

#[cfg(test)]
mod tests;

pub use evidence::{
    CriterionCheckOutcome, EProcessState, EvidenceConflict, EvidenceEvaluation, EvidenceVerdict,
    deduplicate_canonical_nodes, evaluate_evidence_tree, evaluate_local_criteria,
};
pub use retree::{
    BranchOutcome, BranchStatus, RawPassage, ReTreeNode, build_retree_node, compress_to_word_limit,
    sanitize_untrusted_scalar, sanitize_untrusted_text, validate_evidence_url,
};
pub use sparc::{
    FinalizedResearch, LocalRecallOutcome, RefinementAssessment, SparcEvaluated, SparcFannedOut,
    SparcInit, SparcPlanned, SparcRecalled, SparcRefined, SparcSpecified,
};
pub use spec::{
    BranchPlan, BranchPlanSpec, LocalRecallInput, LocalRecallNote, LocalRecallWitness,
    MAX_ACCEPTANCE_CRITERIA, MAX_BREADTH, MAX_DEPTH, MAX_PER_BRANCH_OPS, MAX_REFINEMENT_PASSES,
    MAX_RETREE_WORDS, MIN_ACCEPTANCE_CRITERIA, MIN_BREADTH, MIN_PER_BRANCH_OPS, QueryScreener,
    RESEARCH_SCHEMA_VERSION, ResearchBudget, ResearchCriterion, ResearchError, ResearchPlan,
    ResearchSpec, ScreenedQuery, default_alpha, slugify_safe, validate_safe_slug,
};
pub use writeback::{
    DraftPlane, WritebackConfig, WritebackDraft, WritebackInput, compile_writeback_drafts,
    yaml_quote_safe,
};
