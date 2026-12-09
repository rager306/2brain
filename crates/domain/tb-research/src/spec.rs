//! Specification, budget, local recall witness, and screened query types for `tb-research`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tb_cognition::{CriterionSpec, route_fingerprint};
use tb_contracts::Locator;
use thiserror::Error;

pub const RESEARCH_SCHEMA_VERSION: &str = "2brain.research/v1";
pub const MIN_ACCEPTANCE_CRITERIA: usize = 3;
pub const MAX_ACCEPTANCE_CRITERIA: usize = 16;
pub const MIN_BREADTH: usize = 2;
pub const MAX_BREADTH: usize = 5;
pub const MIN_PER_BRANCH_OPS: u32 = 8;
pub const MAX_PER_BRANCH_OPS: u32 = 12;
pub const MAX_DEPTH: u8 = 4;
pub const MAX_REFINEMENT_PASSES: u8 = 1;
pub const MAX_RETREE_WORDS: usize = 140;

/// Typed pure-domain error for `tb-research` (zero panics / unwraps in runtime paths).
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ResearchError {
    #[error("invalid research specification: {0}")]
    InvalidSpec(String),
    #[error("invalid research budget: {0}")]
    InvalidBudget(String),
    #[error("invalid slug or identifier: {0}")]
    InvalidSlug(String),
    #[error("outbound query blocked by DLP policy: {0}")]
    DlpBlocked(String),
    #[error("invalid evidence payload: {0}")]
    InvalidEvidence(String),
    #[error("synthesis requires non-empty verified evidence support: {0}")]
    EmptySupport(String),
}

/// Injectable pure-domain query screening port implemented by `tb-gardener::DlpEngine` at the boundary.
pub trait QueryScreener {
    /// Validate and screen an outbound query string. Returns `Err(reason)` if blocked.
    fn screen_query(&self, raw_query: &str) -> Result<String, String>;
}

/// Outbound query cleared by [`QueryScreener`].
///
/// Intentionally NOT `Deserialize` with a private inner field so unscreened strings can never
/// cross into external search ports.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ScreenedQuery {
    text: String,
}

impl ScreenedQuery {
    /// Screen a raw outbound query through `screener`, failing closed on empty/control/DLP hits.
    pub fn screen(raw_query: &str, screener: &dyn QueryScreener) -> Result<Self, ResearchError> {
        let trimmed = raw_query.trim();
        if trimmed.is_empty() {
            return Err(ResearchError::DlpBlocked(
                "outbound query cannot be empty".to_owned(),
            ));
        }
        if trimmed.chars().any(|c| c.is_control()) {
            return Err(ResearchError::DlpBlocked(
                "outbound query contains control characters".to_owned(),
            ));
        }
        let cleared = screener
            .screen_query(trimmed)
            .map_err(ResearchError::DlpBlocked)?;
        let cleared_trimmed = cleared.trim();
        if cleared_trimmed.is_empty() {
            return Err(ResearchError::DlpBlocked(
                "screened query became empty after DLP check".to_owned(),
            ));
        }
        Ok(Self {
            text: cleared_trimmed.to_owned(),
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// One conjunctive acceptance criterion inside a [`ResearchSpec`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResearchCriterion {
    pub id: String,
    pub title: String,
    pub criterion: CriterionSpec,
    #[serde(default)]
    pub search_hints: Vec<String>,
}

/// Bounded execution budget compiled in SPARC Phase 2.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResearchBudget {
    pub max_depth: u8,
    pub max_breadth: usize,
    pub per_branch_ops: u32,
    pub max_tokens: u64,
    pub max_cost_microusd: u64,
    pub wall_clock_ms: u64,
    pub straggler_cutoff_ms: u64,
    #[serde(default)]
    pub spent_ops: u32,
    #[serde(default)]
    pub spent_tokens: u64,
    #[serde(default)]
    pub spent_cost_microusd: u64,
}

impl Default for ResearchBudget {
    fn default() -> Self {
        Self {
            max_depth: 2,
            max_breadth: 3,
            per_branch_ops: 8,
            max_tokens: 40_000,
            max_cost_microusd: 500_000,
            wall_clock_ms: 30_000,
            straggler_cutoff_ms: 10_000,
            spent_ops: 0,
            spent_tokens: 0,
            spent_cost_microusd: 0,
        }
    }
}

fn check_bounds_u32(val: u32, lo: u32, hi: u32, label: &str) -> Result<(), ResearchError> {
    if !(lo..=hi).contains(&val) {
        return Err(ResearchError::InvalidBudget(format!(
            "{label} must be {lo}..={hi} (got {val})"
        )));
    }
    Ok(())
}

fn check_bounds_usize(val: usize, lo: usize, hi: usize, label: &str) -> Result<(), ResearchError> {
    if !(lo..=hi).contains(&val) {
        return Err(ResearchError::InvalidBudget(format!(
            "{label} must be {lo}..={hi} (got {val})"
        )));
    }
    Ok(())
}

impl ResearchBudget {
    /// Fail-closed validation enforcing `ADR-0014` Wave 46 bounded research limits.
    pub fn validate(&self) -> Result<(), ResearchError> {
        check_bounds_u32(
            u32::from(self.max_depth),
            1,
            u32::from(MAX_DEPTH),
            "max_depth",
        )?;
        check_bounds_usize(self.max_breadth, MIN_BREADTH, MAX_BREADTH, "max_breadth")?;
        check_bounds_u32(
            self.per_branch_ops,
            MIN_PER_BRANCH_OPS,
            MAX_PER_BRANCH_OPS,
            "per_branch_ops",
        )?;
        if self.max_tokens == 0 || self.wall_clock_ms == 0 {
            return Err(ResearchError::InvalidBudget(
                "max_tokens and wall_clock_ms must be >= 1".to_owned(),
            ));
        }
        if self.straggler_cutoff_ms == 0 || self.straggler_cutoff_ms > self.wall_clock_ms {
            return Err(ResearchError::InvalidBudget(format!(
                "straggler_cutoff_ms must be 1..={} (got {})",
                self.wall_clock_ms, self.straggler_cutoff_ms
            )));
        }
        Ok(())
    }

    #[must_use]
    pub fn total_op_cap(&self) -> u32 {
        let breadth = u32::try_from(self.max_breadth).unwrap_or(u32::MAX);
        breadth.saturating_mul(self.per_branch_ops)
    }

    pub fn consume(&mut self, ops: u32, tokens: u64, cost_microusd: u64) {
        self.spent_ops = self.spent_ops.saturating_add(ops);
        self.spent_tokens = self.spent_tokens.saturating_add(tokens);
        self.spent_cost_microusd = self.spent_cost_microusd.saturating_add(cost_microusd);
    }

    #[must_use]
    pub const fn is_exhausted(&self) -> bool {
        self.spent_tokens >= self.max_tokens
            || (self.max_cost_microusd > 0 && self.spent_cost_microusd >= self.max_cost_microusd)
    }
}

/// Top-level SPARC Phase 1 research specification (`>= 3` conjunctive ACs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResearchSpec {
    pub task_id: String,
    pub topic: String,
    pub scope: String,
    pub criteria: Vec<ResearchCriterion>,
    #[serde(default)]
    pub budget: ResearchBudget,
    #[serde(default = "default_alpha")]
    pub alpha: f64,
}

#[must_use]
pub const fn default_alpha() -> f64 {
    0.05
}

fn check_non_empty_len(val: &str, max: usize, label: &str) -> Result<(), ResearchError> {
    if val.trim().is_empty() || val.len() > max {
        return Err(ResearchError::InvalidSpec(format!(
            "{label} must be 1..={max} non-empty characters"
        )));
    }
    Ok(())
}

fn is_valid_alpha_bound(alpha: f64) -> bool {
    alpha.is_finite() && alpha > 0.0 && alpha < 1.0
}

impl ResearchSpec {
    /// Fail-closed validation of `>= 3` conjunctive acceptance criteria, alpha, and budget.
    pub fn validate(&self) -> Result<(), ResearchError> {
        check_non_empty_len(&self.task_id, 128, "task_id")?;
        check_non_empty_len(&self.topic, 512, "topic")?;
        check_non_empty_len(&self.scope, 512, "scope")?;
        if !is_valid_alpha_bound(self.alpha) {
            return Err(ResearchError::InvalidSpec(format!(
                "alpha must be finite and strictly within (0.0, 1.0) (got {})",
                self.alpha
            )));
        }
        let count = self.criteria.len();
        if !(MIN_ACCEPTANCE_CRITERIA..=MAX_ACCEPTANCE_CRITERIA).contains(&count) {
            return Err(ResearchError::InvalidSpec(format!(
                "criteria must contain {MIN_ACCEPTANCE_CRITERIA}..={MAX_ACCEPTANCE_CRITERIA} conjunctive acceptance criteria (got {count})"
            )));
        }
        self.budget.validate()?;
        validate_criteria_list(&self.criteria)
    }

    /// Deterministic SHA-256 revision digest over topic, scope, and ordered criteria.
    #[must_use]
    pub fn spec_digest(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"2brain.research-spec/v1\0");
        hash_str(&mut h, self.task_id.trim());
        hash_str(&mut h, self.topic.trim());
        hash_str(&mut h, self.scope.trim());
        let mut cids: Vec<(&str, String)> = self
            .criteria
            .iter()
            .map(|c| (c.id.trim(), c.criterion.canonical_sha256()))
            .collect();
        cids.sort_by(|a, b| a.0.cmp(b.0));
        for (id, sha) in cids {
            hash_str(&mut h, id);
            hash_str(&mut h, &sha);
        }
        hex_digest(h.finalize())
    }
}

fn is_safe_criterion_id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':')
}

fn validate_single_criterion<'a>(
    idx: usize,
    item: &'a ResearchCriterion,
    seen: &mut BTreeSet<&'a str>,
) -> Result<(), ResearchError> {
    let id = item.id.trim();
    if id.is_empty() || id.len() > 128 {
        return Err(ResearchError::InvalidSpec(format!(
            "criteria[{idx}].id must be 1..=128 non-empty characters"
        )));
    }
    if item.id != id || !id.bytes().all(is_safe_criterion_id_byte) {
        return Err(ResearchError::InvalidSpec(format!(
            "criteria[{idx}].id '{id}' must contain only [A-Za-z0-9_.:-] without whitespace"
        )));
    }
    if !seen.insert(id) {
        return Err(ResearchError::InvalidSpec(format!(
            "duplicate acceptance criterion id '{id}'"
        )));
    }
    if item.title.trim().is_empty() || item.title.len() > 256 {
        return Err(ResearchError::InvalidSpec(format!(
            "criteria[{idx}].title must be 1..=256 non-empty characters"
        )));
    }
    item.criterion
        .validate()
        .map_err(|e| ResearchError::InvalidSpec(format!("criteria[{idx}] ({id}): {e}")))
}

fn validate_criteria_list(criteria: &[ResearchCriterion]) -> Result<(), ResearchError> {
    let mut seen = BTreeSet::new();
    for (idx, item) in criteria.iter().enumerate() {
        validate_single_criterion(idx, item, &mut seen)?;
    }
    Ok(())
}

/// One local vault note surfaced by mandatory Phase 1 recall.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalRecallNote {
    pub locator: Locator,
    pub sha256: String,
    pub text: String,
    /// `true` ONLY when `DlpEngine::classify(locator.path, raw_text)` returned `CloudEligible`
    /// with `redact_count == 0`. `false` notes may satisfy local ACs locally but NEVER supply
    /// outbound query or blind-spot terms.
    pub dlp_cloud_eligible: bool,
}

/// Mandatory Phase 1 witness proving local vault recall ran before any external search.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalRecallWitness {
    pub snapshot_generation: u64,
    pub scope_repo: Option<String>,
    pub wakeup_digest: String,
    pub local_notes: Vec<LocalRecallNote>,
    pub gap_prompts: Vec<String>,
    pub bundle_truncated: bool,
    pub active_contradictions: usize,
    pub recall_digest: String,
}

/// Input parts for building a canonical [`LocalRecallWitness`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalRecallInput {
    pub snapshot_generation: u64,
    pub scope_repo: Option<String>,
    pub wakeup_digest: String,
    pub local_notes: Vec<LocalRecallNote>,
    pub gap_prompts: Vec<String>,
    pub bundle_truncated: bool,
    pub active_contradictions: usize,
}

impl LocalRecallWitness {
    /// Construct a witness with a canonical content-bound SHA-256 digest.
    #[must_use]
    pub fn from_input(mut input: LocalRecallInput) -> Self {
        input.local_notes.sort_by(|a, b| {
            a.locator
                .cmp(&b.locator)
                .then_with(|| a.sha256.cmp(&b.sha256))
        });
        input.gap_prompts.sort();
        input.gap_prompts.dedup();
        let recall_digest = compute_recall_digest(&input);
        Self {
            snapshot_generation: input.snapshot_generation,
            scope_repo: input.scope_repo,
            wakeup_digest: input.wakeup_digest,
            local_notes: input.local_notes,
            gap_prompts: input.gap_prompts,
            bundle_truncated: input.bundle_truncated,
            active_contradictions: input.active_contradictions,
            recall_digest,
        }
    }
}

fn compute_recall_digest(input: &LocalRecallInput) -> String {
    let mut h = Sha256::new();
    h.update(b"2brain.local-recall-witness/v1\0");
    h.update(input.snapshot_generation.to_le_bytes());
    hash_str(&mut h, input.scope_repo.as_deref().unwrap_or(""));
    hash_str(&mut h, &input.wakeup_digest);
    h.update([u8::from(input.bundle_truncated)]);
    h.update((input.active_contradictions as u64).to_le_bytes());
    for note in &input.local_notes {
        hash_str(&mut h, &note.locator.repo);
        hash_str(&mut h, &note.locator.path);
        hash_str(&mut h, &note.sha256);
        h.update([u8::from(note.dlp_cloud_eligible)]);
    }
    for gap in &input.gap_prompts {
        hash_str(&mut h, gap);
    }
    hex_digest(h.finalize())
}

/// Parameters for compiling one deterministic [`BranchPlan`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchPlanSpec {
    pub branch_id: String,
    pub focus: String,
    pub target_criteria: Vec<String>,
    pub query: ScreenedQuery,
}

/// One non-overlapping read-only research track inside a [`ResearchPlan`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BranchPlan {
    pub branch_id: String,
    pub focus: String,
    pub target_criteria: Vec<String>,
    pub query: ScreenedQuery,
    pub op_cap: u32,
    pub fingerprint: String,
}

/// Deterministic Phase 2 parallel execution plan (`2..=5` branches).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ResearchPlan {
    pub plan_digest: String,
    pub branches: Vec<BranchPlan>,
    pub budget: ResearchBudget,
}

impl ResearchPlan {
    /// Build a deterministic `BranchPlan` with a content-bound `route_fingerprint`.
    #[must_use]
    pub fn make_branch(
        spec: &ResearchSpec,
        witness: &LocalRecallWitness,
        plan_spec: BranchPlanSpec,
    ) -> BranchPlan {
        let scope_label = witness.scope_repo.as_deref().unwrap_or("workspace");
        let fp = route_fingerprint(
            &spec.task_id,
            &spec.spec_digest(),
            scope_label,
            witness.snapshot_generation,
            "research_branch",
            plan_spec.query.as_str(),
        );
        BranchPlan {
            branch_id: plan_spec.branch_id,
            focus: plan_spec.focus,
            target_criteria: plan_spec.target_criteria,
            query: plan_spec.query,
            op_cap: spec.budget.per_branch_ops,
            fingerprint: fp,
        }
    }
}

fn is_safe_slug_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'
}

/// Enforce strict single-segment ASCII slug grammar: `[a-z0-9][a-z0-9-]{0,62}[a-z0-9]` (or 1 char).
pub fn validate_safe_slug(raw: &str) -> Result<String, ResearchError> {
    let s = raw.trim();
    if raw != s {
        return Err(ResearchError::InvalidSlug(format!(
            "slug '{raw}' must not have leading or trailing whitespace"
        )));
    }
    if s.is_empty() || s.len() > 64 {
        return Err(ResearchError::InvalidSlug(format!(
            "slug '{raw}' must be 1..=64 trimmed characters"
        )));
    }
    if s.starts_with('-') || s.ends_with('-') {
        return Err(ResearchError::InvalidSlug(format!(
            "slug '{raw}' must not start or end with '-'"
        )));
    }
    if !s.bytes().all(is_safe_slug_byte) {
        return Err(ResearchError::InvalidSlug(format!(
            "slug '{raw}' must match [a-z0-9-] with no slashes, dots, or uppercase"
        )));
    }
    Ok(s.to_owned())
}

/// Derive a deterministic safe `[a-z0-9-]` slug (1..=48 chars) from arbitrary text.
#[must_use]
pub fn slugify_safe(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "research-item".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn hash_str(h: &mut Sha256, s: &str) {
    h.update((s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

pub(crate) fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    let bytes = digest.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}
