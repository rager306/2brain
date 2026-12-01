//! Pure-domain offline ranker replay & G5-gated advisory weight recommender (0 I/O, Miri-clean).
//!
//! Compares baseline vs candidate `SearchWeights` / `FreshnessPolicy` rankings across recorded
//! holdout/feedback tasks using:
//! - Tie-aware **Kendall `tau_b`** over top-K ranking unions
//! - **NDCG@K** (bounded in `[0.0, 1.0]`, deduplicated per `Locator`)
//! - **MRR@K** (first relevant hit reciprocal rank)
//! - **Ratio12** (`score_1 / score_2 < 1.25` low-confidence rate)
//! - **G5 paired evaluation gate** ([`evaluate_paired_experiment`])
//!
//! All recommendations are strictly **advisory-only** (`advisory_only = true`,
//! `auto_applied = false`): this module never mutates `workspace.yaml` or `.2brain/repo.yaml`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_search::{DEFAULT_SYNONYM_WEIGHT, FreshnessPolicy, SearchWeights, SynonymTable};

use crate::experiment::{
    ExperimentEvaluation, ExperimentPolicy, ExperimentVerdict, PairedTaskOutcome,
    evaluate_paired_experiment,
};

pub const REPLAY_SCHEMA_VERSION: &str = "2brain.ranker-replay/v1";
pub const DEFAULT_RATIO12_LOW_CONFIDENCE_THRESHOLD: f64 = 1.25;
pub const MAX_RATIO12_CAP: f64 = 100.0;

/// Single ranked hit supplied to offline ranker replay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplayRankedItem {
    pub locator: Locator,
    pub score: f64,
}

fn default_stemming() -> bool {
    true
}

fn default_synonym_weight() -> f64 {
    DEFAULT_SYNONYM_WEIGHT
}

/// Immutable snapshot of BM25 field weights, freshness policy, stemming, and declarative synonyms.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RankerConfigSnapshot {
    pub weights: SearchWeights,
    pub freshness: FreshnessPolicy,
    #[serde(default = "default_stemming")]
    pub stemming: bool,
    #[serde(default = "default_synonym_weight")]
    pub synonym_weight: f64,
    #[serde(default)]
    pub synonyms: Vec<Vec<String>>,
}

impl Default for RankerConfigSnapshot {
    fn default() -> Self {
        Self {
            weights: SearchWeights::default(),
            freshness: FreshnessPolicy::default(),
            stemming: true,
            synonym_weight: DEFAULT_SYNONYM_WEIGHT,
            synonyms: Vec::new(),
        }
    }
}

impl RankerConfigSnapshot {
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let synonym_weight = if self.synonym_weight.is_finite()
            && self.synonym_weight > 0.0
            && self.synonym_weight <= 1.0
        {
            self.synonym_weight
        } else {
            DEFAULT_SYNONYM_WEIGHT
        };
        Self {
            weights: self.weights.sanitized(),
            freshness: self.freshness.sanitized(),
            stemming: self.stemming,
            synonym_weight,
            synonyms: self.synonyms.clone(),
        }
    }

    #[must_use]
    pub fn approx_eq(&self, other: &Self) -> bool {
        let a = self.sanitized();
        let b = other.sanitized();
        (a.weights.body - b.weights.body).abs() <= 1e-12
            && (a.weights.description - b.weights.description).abs() <= 1e-12
            && (a.weights.keywords - b.weights.keywords).abs() <= 1e-12
            && (a.weights.search_questions - b.weights.search_questions).abs() <= 1e-12
            && (a.weights.title - b.weights.title).abs() <= 1e-12
            && (a.freshness.transient_half_life_days - b.freshness.transient_half_life_days).abs()
                <= 1e-12
            && (a.freshness.min_transient_time_factor - b.freshness.min_transient_time_factor).abs()
                <= 1e-12
            && a.stemming == b.stemming
            && (a.synonym_weight - b.synonym_weight).abs() <= 1e-12
            && a.synonyms == b.synonyms
    }
}

/// One paired holdout/feedback replay task comparing baseline vs candidate ranked hits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplayTaskInput {
    pub task_id: String,
    pub family: String,
    pub query: String,
    pub expected_paths: Vec<String>,
    #[serde(default)]
    pub forbidden_top1_paths: Vec<String>,
    pub budget_cap_tokens: u64,
    pub baseline_hits: Vec<ReplayRankedItem>,
    pub candidate_hits: Vec<ReplayRankedItem>,
    pub baseline_tokens: u64,
    pub candidate_tokens: u64,
}

/// Configuration for [`evaluate_ranker_replay`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RankerReplayConfig {
    /// Cutoff `K` for Kendall `tau_b`, NDCG@K, and MRR@K.
    pub k: usize,
    /// Threshold below which `score_1 / score_2` is flagged as low confidence (default `1.25`).
    pub ratio12_low_confidence_threshold: f64,
    /// Preregistered G5 paired experiment policy.
    pub policy: ExperimentPolicy,
    pub baseline_config: RankerConfigSnapshot,
    pub candidate_config: RankerConfigSnapshot,
}

/// Per-task offline replay diagnostics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskReplayMetrics {
    pub task_id: String,
    pub family: String,
    pub kendall_tau_b: f64,
    pub baseline_ndcg: f64,
    pub candidate_ndcg: f64,
    pub ndcg_delta: f64,
    pub baseline_mrr: f64,
    pub candidate_mrr: f64,
    pub mrr_delta: f64,
    pub baseline_ratio12: Option<f64>,
    pub candidate_ratio12: Option<f64>,
    pub baseline_low_confidence: bool,
    pub candidate_low_confidence: bool,
    pub baseline_fulfilled: bool,
    pub candidate_fulfilled: bool,
    pub baseline_critical_violation: bool,
    pub candidate_critical_violation: bool,
}

/// Aggregate summary over all valid unique replay tasks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RankerReplaySummary {
    pub task_count: usize,
    pub k: usize,
    pub ratio12_threshold: f64,
    pub mean_kendall_tau_b: f64,
    pub min_kendall_tau_b: f64,
    pub baseline_mean_ndcg: f64,
    pub candidate_mean_ndcg: f64,
    pub ndcg_delta: f64,
    pub baseline_mean_mrr: f64,
    pub candidate_mean_mrr: f64,
    pub mrr_delta: f64,
    pub baseline_low_confidence_rate: f64,
    pub candidate_low_confidence_rate: f64,
    pub baseline_mean_ratio12: Option<f64>,
    pub candidate_mean_ratio12: Option<f64>,
}

/// Strictly advisory action emitted by [`evaluate_ranker_replay`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdvisoryAction {
    RecommendManualUpdate,
    RetainBaseline,
    CollectMoreEvidence,
}

/// Advisory-only weight & freshness recommendation (never auto-applied).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WeightRecommendation {
    pub advisory_only: bool,
    pub auto_applied: bool,
    pub action: AdvisoryAction,
    pub baseline: RankerConfigSnapshot,
    pub candidate: RankerConfigSnapshot,
    pub proposed_yaml_snippet: String,
    pub rationale: Vec<String>,
}

/// Full offline ranker replay report (`2brain.ranker-replay/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RankerReplayReport {
    pub schema_version: String,
    pub advisory_only: bool,
    pub auto_applied: bool,
    pub summary: RankerReplaySummary,
    pub g5_evaluation: ExperimentEvaluation,
    pub recommendation: WeightRecommendation,
    pub tasks: Vec<TaskReplayMetrics>,
}

/// Match either a repo-qualified spec (`repo::path`) or a repo-relative path (`path`).
#[must_use]
pub fn matches_replay_spec(spec: &str, loc: &Locator) -> bool {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return false;
    }
    match trimmed.split_once("::") {
        Some((r, p)) => loc.repo == r && loc.path == p,
        None => loc.path == trimmed,
    }
}

/// Deduplicate top-`k` hits by `Locator`, preserving first-seen rank order.
fn top_k_unique_locators(hits: &[ReplayRankedItem], k: usize) -> Vec<&Locator> {
    let mut seen: BTreeSet<&Locator> = BTreeSet::new();
    let mut out = Vec::with_capacity(k.min(hits.len()));
    for item in hits.iter().take(k) {
        if seen.insert(&item.locator) {
            out.push(&item.locator);
        }
    }
    out
}

/// Compute exact tie-aware Kendall `tau_b` in `[-1.0, 1.0]` over the union of top-`k` rankings.
///
/// Items present in only one top-`k` list receive the tied cutoff rank `k` in the other list.
/// Symmetric (`tau_b(a, b) == tau_b(b, a)`), deterministic, and guaranteed finite.
#[must_use]
pub fn kendall_tau_b_rankings(
    baseline: &[ReplayRankedItem],
    candidate: &[ReplayRankedItem],
    k: usize,
) -> f64 {
    let k = k.max(1);
    let list_a = top_k_unique_locators(baseline, k);
    let list_b = top_k_unique_locators(candidate, k);

    let mut rank_a: BTreeMap<&Locator, usize> = BTreeMap::new();
    for (idx, &loc) in list_a.iter().enumerate() {
        rank_a.insert(loc, idx);
    }
    let mut rank_b: BTreeMap<&Locator, usize> = BTreeMap::new();
    for (idx, &loc) in list_b.iter().enumerate() {
        rank_b.insert(loc, idx);
    }

    let mut union: BTreeSet<&Locator> = BTreeSet::new();
    union.extend(list_a.iter().copied());
    union.extend(list_b.iter().copied());

    if union.is_empty() {
        return 1.0;
    }
    let items: Vec<&Locator> = union.into_iter().collect();
    let ra: Vec<usize> = items
        .iter()
        .map(|loc| rank_a.get(loc).copied().unwrap_or(k))
        .collect();
    let rb: Vec<usize> = items
        .iter()
        .map(|loc| rank_b.get(loc).copied().unwrap_or(k))
        .collect();

    if items.len() < 2 {
        return if ra == rb { 1.0 } else { 0.0 };
    }

    let mut concordant: i64 = 0;
    let mut discordant: i64 = 0;
    let mut ties_a: u64 = 0;
    let mut ties_b: u64 = 0;
    let n = items.len();
    let total_pairs = (n as u64) * ((n as u64) - 1) / 2;

    for i in 0..n {
        for j in (i + 1)..n {
            let ca = ra[i].cmp(&ra[j]);
            let cb = rb[i].cmp(&rb[j]);
            if ca == Ordering::Equal {
                ties_a += 1;
            }
            if cb == Ordering::Equal {
                ties_b += 1;
            }
            match (ca, cb) {
                (Ordering::Less, Ordering::Less) | (Ordering::Greater, Ordering::Greater) => {
                    concordant += 1;
                }
                (Ordering::Less, Ordering::Greater) | (Ordering::Greater, Ordering::Less) => {
                    discordant += 1;
                }
                _ => {}
            }
        }
    }

    let strict_a = total_pairs.saturating_sub(ties_a);
    let strict_b = total_pairs.saturating_sub(ties_b);
    if strict_a == 0 || strict_b == 0 {
        return if ra == rb { 1.0 } else { 0.0 };
    }

    let denom = ((strict_a as f64) * (strict_b as f64)).sqrt();
    if !denom.is_finite() || denom <= 0.0 {
        return 0.0;
    }
    (((concordant - discordant) as f64) / denom).clamp(-1.0, 1.0)
}

/// Compute binary NDCG@K in `[0.0, 1.0]`, deduplicating hits by `Locator`.
#[must_use]
pub fn ndcg_at_k(hits: &[ReplayRankedItem], expected_paths: &[String], k: usize) -> f64 {
    let k = k.max(1);
    let unique_expected: BTreeSet<&str> = expected_paths
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if unique_expected.is_empty() {
        return 0.0;
    }

    let mut dcg = 0.0f64;
    let mut matched_hits = 0usize;
    let unique_hits = top_k_unique_locators(hits, k);
    for (rank, loc) in unique_hits.into_iter().enumerate() {
        if unique_expected
            .iter()
            .any(|spec| matches_replay_spec(spec, loc))
        {
            dcg += 1.0 / ((rank as f64) + 2.0).log2();
            matched_hits += 1;
        }
    }
    if matched_hits == 0 {
        return 0.0;
    }

    let ideal_count = unique_expected.len().max(matched_hits).min(k);
    let mut idcg = 0.0f64;
    for rank in 0..ideal_count {
        idcg += 1.0 / ((rank as f64) + 2.0).log2();
    }
    if idcg <= 0.0 || !idcg.is_finite() {
        return 0.0;
    }
    (dcg / idcg).clamp(0.0, 1.0)
}

/// Compute Reciprocal Rank@K (`1 / (rank + 1)` for first relevant hit in top-`k`, else `0.0`).
#[must_use]
pub fn mrr_at_k(hits: &[ReplayRankedItem], expected_paths: &[String], k: usize) -> f64 {
    let k = k.max(1);
    let unique_hits = top_k_unique_locators(hits, k);
    for (rank, loc) in unique_hits.into_iter().enumerate() {
        if expected_paths
            .iter()
            .any(|spec| matches_replay_spec(spec, loc))
        {
            return 1.0 / ((rank + 1) as f64);
        }
    }
    0.0
}

/// Compute `Ratio12 = score_1 / score_2` over the first two **distinct** `Locator`s and whether
/// the top-1 hit is low-confidence.
///
/// - Empty hits or non-finite/non-positive `score_1`: `(None, true)` (low confidence).
/// - Single unique positive hit or `score_2 <= 0.0` (finite): `(None, false)` (clear separation).
/// - Two finite positive scores: `(Some((s1 / s2).min(MAX_RATIO12_CAP)), ratio < threshold)`.
#[must_use]
pub fn compute_ratio12(hits: &[ReplayRankedItem], threshold: f64) -> (Option<f64>, bool) {
    let Some(first) = hits.first() else {
        return (None, true);
    };
    if !first.score.is_finite() || first.score <= 0.0 {
        return (None, true);
    }
    let Some(second) = hits.iter().skip(1).find(|h| h.locator != first.locator) else {
        return (None, false);
    };
    if !second.score.is_finite() {
        return (None, true);
    }
    if second.score <= 0.0 {
        return (None, false);
    }
    let ratio = (first.score / second.score).min(MAX_RATIO12_CAP);
    if !ratio.is_finite() {
        return (None, false);
    }
    (Some(ratio), ratio < threshold)
}

fn validate_ranker_config(label: &str, cfg: &RankerConfigSnapshot, errors: &mut Vec<String>) {
    for (name, w) in [
        ("body", cfg.weights.body),
        ("description", cfg.weights.description),
        ("keywords", cfg.weights.keywords),
        ("search_questions", cfg.weights.search_questions),
        ("title", cfg.weights.title),
    ] {
        if !w.is_finite() || w < 0.0 {
            errors.push(format!(
                "invalid {label}.weights.{name} ({w}): must be finite and >= 0.0"
            ));
        }
    }
    let hl = cfg.freshness.transient_half_life_days;
    if !hl.is_finite() || hl <= 0.0 {
        errors.push(format!(
            "invalid {label}.freshness.transient_half_life_days ({hl}): must be finite and > 0.0"
        ));
    }
    let floor = cfg.freshness.min_transient_time_factor;
    if !floor.is_finite() || !(0.01..=1.0).contains(&floor) {
        errors.push(format!(
            "invalid {label}.freshness.min_transient_time_factor ({floor}): must be finite in [0.01, 1.0]"
        ));
    }
    if !cfg.synonym_weight.is_finite() || cfg.synonym_weight <= 0.0 || cfg.synonym_weight > 1.0 {
        errors.push(format!(
            "invalid {label}.synonym_weight ({}): must be finite in (0.0, 1.0]",
            cfg.synonym_weight
        ));
    } else if !cfg.synonyms.is_empty()
        && let Err(err) = SynonymTable::from_groups(cfg.synonyms.clone(), cfg.synonym_weight)
    {
        errors.push(format!("invalid {label}.synonyms: {err}"));
    }
}

fn quote_yaml_scalar(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_proposed_yaml(cfg: &RankerConfigSnapshot) -> String {
    let clean = cfg.sanitized();
    let mut out = format!(
        "# Advisory only — review G5 replay report before committing to workspace.yaml\n\
         search:\n\
         \x20\x20stemming: {}\n\
         \x20\x20weights:\n\
         \x20\x20\x20\x20body: {:.4}\n\
         \x20\x20\x20\x20description: {:.4}\n\
         \x20\x20\x20\x20keywords: {:.4}\n\
         \x20\x20\x20\x20search_questions: {:.4}\n\
         \x20\x20\x20\x20title: {:.4}\n\
         \x20\x20freshness:\n\
         \x20\x20\x20\x20transient_half_life_days: {:.2}\n\
         \x20\x20\x20\x20min_transient_time_factor: {:.4}",
        clean.stemming,
        clean.weights.body,
        clean.weights.description,
        clean.weights.keywords,
        clean.weights.search_questions,
        clean.weights.title,
        clean.freshness.transient_half_life_days,
        clean.freshness.min_transient_time_factor,
    );
    if !clean.synonyms.is_empty() || (clean.synonym_weight - DEFAULT_SYNONYM_WEIGHT).abs() > 1e-9 {
        out.push_str(&format!("\n  synonym_weight: {:.4}", clean.synonym_weight));
    }
    if !clean.synonyms.is_empty() {
        out.push_str("\n  synonyms:");
        for group in &clean.synonyms {
            let items: Vec<String> = group.iter().map(|s| quote_yaml_scalar(s)).collect();
            out.push_str(&format!("\n    - [{}]", items.join(", ")));
        }
    }
    out
}

/// Evaluate an offline ranker replay batch under the G5 paired gate and emit an advisory-only
/// weight/freshness recommendation.
#[must_use]
pub fn evaluate_ranker_replay(
    cfg: &RankerReplayConfig,
    tasks: &[ReplayTaskInput],
) -> RankerReplayReport {
    let mut validation_errors: Vec<String> = Vec::new();
    if cfg.k == 0 {
        validation_errors.push("invalid cutoff k=0 (must be >= 1)".to_owned());
    }
    let k = cfg.k.max(1);

    let threshold_valid = cfg.ratio12_low_confidence_threshold.is_finite()
        && cfg.ratio12_low_confidence_threshold > 1.0;
    if !threshold_valid {
        validation_errors
            .push("invalid ratio12_low_confidence_threshold (must be finite and > 1.0)".to_owned());
    }
    let ratio_threshold = if threshold_valid {
        cfg.ratio12_low_confidence_threshold
    } else {
        DEFAULT_RATIO12_LOW_CONFIDENCE_THRESHOLD
    };

    validate_ranker_config(
        "baseline_config",
        &cfg.baseline_config,
        &mut validation_errors,
    );
    validate_ranker_config(
        "candidate_config",
        &cfg.candidate_config,
        &mut validation_errors,
    );

    let base_cfg = cfg.baseline_config.sanitized();
    let cand_cfg = cfg.candidate_config.sanitized();

    let mut outcomes = Vec::with_capacity(tasks.len());
    let mut per_task = Vec::with_capacity(tasks.len());
    let mut seen_ids: BTreeSet<&str> = BTreeSet::new();

    let mut tau_sum = 0.0f64;
    let mut tau_min = 1.0f64;
    let mut base_ndcg_sum = 0.0f64;
    let mut cand_ndcg_sum = 0.0f64;
    let mut base_mrr_sum = 0.0f64;
    let mut cand_mrr_sum = 0.0f64;
    let mut base_low_conf = 0usize;
    let mut cand_low_conf = 0usize;
    let mut base_ratio_sum = 0.0f64;
    let mut base_ratio_cnt = 0usize;
    let mut cand_ratio_sum = 0.0f64;
    let mut cand_ratio_cnt = 0usize;

    for task in tasks {
        if task.baseline_hits.iter().any(|h| !h.score.is_finite())
            || task.candidate_hits.iter().any(|h| !h.score.is_finite())
        {
            validation_errors.push(format!(
                "non-finite hit score in replay task '{}'",
                task.task_id
            ));
        }
        let b_ndcg = ndcg_at_k(&task.baseline_hits, &task.expected_paths, k);
        let c_ndcg = ndcg_at_k(&task.candidate_hits, &task.expected_paths, k);
        let b_mrr = mrr_at_k(&task.baseline_hits, &task.expected_paths, k);
        let c_mrr = mrr_at_k(&task.candidate_hits, &task.expected_paths, k);
        let b_ok = b_mrr > 0.0;
        let c_ok = c_mrr > 0.0;
        let b_crit = task.baseline_hits.first().is_some_and(|top| {
            task.forbidden_top1_paths
                .iter()
                .any(|f| matches_replay_spec(f, &top.locator))
        });
        let c_crit = task.candidate_hits.first().is_some_and(|top| {
            task.forbidden_top1_paths
                .iter()
                .any(|f| matches_replay_spec(f, &top.locator))
        });

        // Feed every row into G5 evaluator so duplicate/empty task_id rows fail closed identically.
        outcomes.push(PairedTaskOutcome {
            task_id: task.task_id.clone(),
            family: task.family.clone(),
            budget_cap_tokens: task.budget_cap_tokens,
            baseline_fulfilled: b_ok,
            candidate_fulfilled: c_ok,
            baseline_critical_violation: b_crit,
            candidate_critical_violation: c_crit,
            baseline_rank_score: b_mrr,
            candidate_rank_score: c_mrr,
            baseline_ndcg: Some(b_ndcg),
            candidate_ndcg: Some(c_ndcg),
            baseline_tokens: task.baseline_tokens,
            candidate_tokens: task.candidate_tokens,
        });

        // Aggregate summary metrics only across valid unique task rows (mirroring G5).
        if task.task_id.trim().is_empty()
            || task.family.trim().is_empty()
            || !seen_ids.insert(task.task_id.as_str())
        {
            continue;
        }

        let tau = kendall_tau_b_rankings(&task.baseline_hits, &task.candidate_hits, k);
        let (b_r12, b_lc) = compute_ratio12(&task.baseline_hits, ratio_threshold);
        let (c_r12, c_lc) = compute_ratio12(&task.candidate_hits, ratio_threshold);

        tau_sum += tau;
        tau_min = tau_min.min(tau);
        base_ndcg_sum += b_ndcg;
        cand_ndcg_sum += c_ndcg;
        base_mrr_sum += b_mrr;
        cand_mrr_sum += c_mrr;
        if b_lc {
            base_low_conf += 1;
        }
        if c_lc {
            cand_low_conf += 1;
        }
        if let Some(r) = b_r12 {
            base_ratio_sum += r;
            base_ratio_cnt += 1;
        }
        if let Some(r) = c_r12 {
            cand_ratio_sum += r;
            cand_ratio_cnt += 1;
        }

        per_task.push(TaskReplayMetrics {
            task_id: task.task_id.clone(),
            family: task.family.clone(),
            kendall_tau_b: tau,
            baseline_ndcg: b_ndcg,
            candidate_ndcg: c_ndcg,
            ndcg_delta: c_ndcg - b_ndcg,
            baseline_mrr: b_mrr,
            candidate_mrr: c_mrr,
            mrr_delta: c_mrr - b_mrr,
            baseline_ratio12: b_r12,
            candidate_ratio12: c_r12,
            baseline_low_confidence: b_lc,
            candidate_low_confidence: c_lc,
            baseline_fulfilled: b_ok,
            candidate_fulfilled: c_ok,
            baseline_critical_violation: b_crit,
            candidate_critical_violation: c_crit,
        });
    }

    let mut g5_evaluation = evaluate_paired_experiment(&cfg.policy, &outcomes, None);
    let n = per_task.len();
    let (
        mean_tau,
        min_tau,
        base_mean_ndcg,
        cand_mean_ndcg,
        base_mean_mrr,
        cand_mean_mrr,
        base_lc_rate,
        cand_lc_rate,
    ) = if n == 0 {
        (1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
    } else {
        let nf = n as f64;
        (
            tau_sum / nf,
            tau_min,
            base_ndcg_sum / nf,
            cand_ndcg_sum / nf,
            base_mrr_sum / nf,
            cand_mrr_sum / nf,
            (base_low_conf as f64) / nf,
            (cand_low_conf as f64) / nf,
        )
    };
    let ndcg_delta = cand_mean_ndcg - base_mean_ndcg;
    let mrr_delta = cand_mean_mrr - base_mean_mrr;

    let summary = RankerReplaySummary {
        task_count: n,
        k,
        ratio12_threshold: ratio_threshold,
        mean_kendall_tau_b: mean_tau,
        min_kendall_tau_b: min_tau,
        baseline_mean_ndcg: base_mean_ndcg,
        candidate_mean_ndcg: cand_mean_ndcg,
        ndcg_delta,
        baseline_mean_mrr: base_mean_mrr,
        candidate_mean_mrr: cand_mean_mrr,
        mrr_delta,
        baseline_low_confidence_rate: base_lc_rate,
        candidate_low_confidence_rate: cand_lc_rate,
        baseline_mean_ratio12: (base_ratio_cnt > 0)
            .then_some(base_ratio_sum / (base_ratio_cnt as f64)),
        candidate_mean_ratio12: (cand_ratio_cnt > 0)
            .then_some(cand_ratio_sum / (cand_ratio_cnt as f64)),
    };

    let mut rationale = Vec::new();
    let has_validation_errors = !validation_errors.is_empty();
    if has_validation_errors {
        g5_evaluation.verdict = ExperimentVerdict::RetainBaseline;
        for err in validation_errors {
            g5_evaluation.notes.push(err.clone());
            rationale.push(err);
        }
    }

    let configs_identical = base_cfg.approx_eq(&cand_cfg);
    let action = if has_validation_errors {
        AdvisoryAction::RetainBaseline
    } else if configs_identical {
        let msg = "candidate SearchConfig matches baseline (identity replay)";
        if g5_evaluation.verdict != ExperimentVerdict::RetainBaseline {
            g5_evaluation.verdict = ExperimentVerdict::RetainBaseline;
            g5_evaluation.notes.push(msg.to_owned());
        }
        rationale.push(msg.to_owned());
        AdvisoryAction::RetainBaseline
    } else {
        match g5_evaluation.verdict {
            ExperimentVerdict::PromoteCandidate => {
                let utility_gain = g5_evaluation.utility_gain.unwrap_or(0.0);
                if ndcg_delta < -1e-9 || mrr_delta < -1e-9 {
                    let msg = format!(
                        "G5 fulfillment passed but ranking regressed (ndcg_delta={ndcg_delta:+.4}, mrr_delta={mrr_delta:+.4}); retain baseline"
                    );
                    g5_evaluation.verdict = ExperimentVerdict::RetainBaseline;
                    g5_evaluation.notes.push(msg.clone());
                    rationale.push(msg);
                    AdvisoryAction::RetainBaseline
                } else if utility_gain <= 1e-12 && ndcg_delta <= 1e-9 && mrr_delta <= 1e-9 {
                    let msg = "no measurable improvement over baseline (utility_gain, ndcg, and mrr unchanged); retain simpler baseline".to_owned();
                    g5_evaluation.verdict = ExperimentVerdict::RetainBaseline;
                    g5_evaluation.notes.push(msg.clone());
                    rationale.push(msg);
                    AdvisoryAction::RetainBaseline
                } else {
                    rationale.push(format!(
                        "G5 gate passed across {n} tasks (ndcg@{k} {base_mean_ndcg:.4} -> {cand_mean_ndcg:.4}, mrr@{k} {base_mean_mrr:.4} -> {cand_mean_mrr:.4}, mean_tau_b={mean_tau:.4})"
                    ));
                    if mean_tau < 0.70 {
                        rationale.push(format!(
                            "substantial rank-order shift detected (mean Kendall tau_b={mean_tau:.3} < 0.70); inspect per-task diffs before committing"
                        ));
                    }
                    if cand_lc_rate > base_lc_rate + 0.05 {
                        rationale.push(format!(
                            "warning: low-confidence Ratio12 rate increased ({:.1}% -> {:.1}%)",
                            base_lc_rate * 100.0,
                            cand_lc_rate * 100.0
                        ));
                    }
                    AdvisoryAction::RecommendManualUpdate
                }
            }
            ExperimentVerdict::RetainBaseline => {
                rationale.push(format!(
                    "G5 gate rejected candidate (ndcg_delta={ndcg_delta:+.4}, mrr_delta={mrr_delta:+.4}); retain baseline"
                ));
                AdvisoryAction::RetainBaseline
            }
            ExperimentVerdict::Inconclusive => {
                rationale.push(
                    "insufficient task or family coverage for G5 promotion; collect more replay tasks"
                        .to_owned(),
                );
                AdvisoryAction::CollectMoreEvidence
            }
        }
    };

    let proposed_yaml_snippet = format_proposed_yaml(&cand_cfg);
    let recommendation = WeightRecommendation {
        advisory_only: true,
        auto_applied: false,
        action,
        baseline: base_cfg,
        candidate: cand_cfg,
        proposed_yaml_snippet,
        rationale,
    };

    RankerReplayReport {
        schema_version: REPLAY_SCHEMA_VERSION.to_owned(),
        advisory_only: true,
        auto_applied: false,
        summary,
        g5_evaluation,
        recommendation,
        tasks: per_task,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(path: &str) -> Locator {
        Locator::new("vault", path).unwrap()
    }

    fn hit(path: &str, score: f64) -> ReplayRankedItem {
        ReplayRankedItem {
            locator: loc(path),
            score,
        }
    }

    fn base_policy() -> ExperimentPolicy {
        ExperimentPolicy {
            experiment_id: "replay-test".to_owned(),
            arm_name: "candidate-weights".to_owned(),
            rollback_ref: "git:HEAD".to_owned(),
            min_tasks: 2,
            min_families: 2,
            min_utility_gain: 0.0,
            max_token_overhead_ratio: 1.25,
            min_null_z_score: None,
            reject_rank_regression: true,
            require_positive_lift: true,
        }
    }

    #[test]
    fn kendall_tau_b_exact_identities_reversals_and_disjoint_unions() {
        let abc = vec![hit("a.md", 3.0), hit("b.md", 2.0), hit("c.md", 1.0)];
        let cba = vec![hit("c.md", 3.0), hit("b.md", 2.0), hit("a.md", 1.0)];
        assert!((kendall_tau_b_rankings(&abc, &abc, 5) - 1.0).abs() < 1e-12);
        assert!((kendall_tau_b_rankings(&abc, &cba, 5) + 1.0).abs() < 1e-12);
        assert!((kendall_tau_b_rankings(&[], &[], 5) - 1.0).abs() < 1e-12);
        assert_eq!(kendall_tau_b_rankings(&[hit("a.md", 1.0)], &[], 5), 0.0);

        // Disjoint 2-element lists: union has 4 items, 4 discordant pairs, 1 tie each -> -4/5 = -0.8.
        let ab = vec![hit("a.md", 2.0), hit("b.md", 1.0)];
        let cd = vec![hit("c.md", 2.0), hit("d.md", 1.0)];
        let tau_disjoint = kendall_tau_b_rankings(&ab, &cd, 5);
        assert!((tau_disjoint + 0.8).abs() < 1e-12, "got {tau_disjoint}");
        assert!((tau_disjoint - kendall_tau_b_rankings(&cd, &ab, 5)).abs() < 1e-12);
    }

    #[test]
    fn ndcg_mrr_and_ratio12_handle_duplicates_and_low_confidence() {
        let hits = vec![
            hit("noise.md", 1.10),
            hit("target.md", 1.00),
            hit("target.md", 0.90), // duplicate must not inflate NDCG
        ];
        let expected = vec!["target.md".to_owned()];
        let ndcg = ndcg_at_k(&hits, &expected, 5);
        let expected_ndcg = 1.0 / 3.0_f64.log2();
        assert!((ndcg - expected_ndcg).abs() < 1e-12);
        assert!((mrr_at_k(&hits, &expected, 5) - 0.5).abs() < 1e-12);

        let (r12, low_conf) = compute_ratio12(&hits, 1.25);
        assert!(low_conf);
        assert!((r12.unwrap() - 1.1).abs() < 1e-12);

        let confident = vec![hit("target.md", 2.5), hit("noise.md", 1.0)];
        let (r12_hi, low_hi) = compute_ratio12(&confident, 1.25);
        assert!(!low_hi);
        assert!((r12_hi.unwrap() - 2.5).abs() < 1e-12);

        assert_eq!(compute_ratio12(&[], 1.25), (None, true));
        assert_eq!(compute_ratio12(&[hit("only.md", 1.0)], 1.25), (None, false));
    }

    #[test]
    fn replay_promotes_advisory_update_when_g5_passes_and_never_auto_applies() {
        let base = RankerConfigSnapshot::default();
        let mut cand = base.clone();
        cand.weights.keywords = 3.0;
        let cfg = RankerReplayConfig {
            k: 5,
            ratio12_low_confidence_threshold: 1.25,
            policy: base_policy(),
            baseline_config: base,
            candidate_config: cand,
        };
        let tasks = vec![
            ReplayTaskInput {
                task_id: "t1".into(),
                family: "exact".into(),
                query: "cas guard".into(),
                expected_paths: vec!["cas.md".into()],
                forbidden_top1_paths: vec![],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("other.md", 1.2), hit("cas.md", 1.0)],
                candidate_hits: vec![hit("cas.md", 2.0), hit("other.md", 1.0)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
            ReplayTaskInput {
                task_id: "t2".into(),
                family: "paraphrase".into(),
                query: "symlink rule".into(),
                expected_paths: vec!["symlink.md".into()],
                forbidden_top1_paths: vec!["bad.md".into()],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("other.md", 1.0)],
                candidate_hits: vec![hit("symlink.md", 1.8), hit("other.md", 1.0)],
                baseline_tokens: 100,
                candidate_tokens: 105,
            },
        ];

        let report = evaluate_ranker_replay(&cfg, &tasks);
        assert!(report.advisory_only);
        assert!(!report.auto_applied);
        assert!(report.recommendation.advisory_only);
        assert!(!report.recommendation.auto_applied);
        assert_eq!(
            report.g5_evaluation.verdict,
            ExperimentVerdict::PromoteCandidate
        );
        assert_eq!(
            report.recommendation.action,
            AdvisoryAction::RecommendManualUpdate
        );
        assert!(report.summary.ndcg_delta > 0.0);
        assert!(report.summary.mrr_delta > 0.0);
        assert!(
            report
                .recommendation
                .proposed_yaml_snippet
                .contains("keywords: 3.0000")
        );
    }

    #[test]
    fn replay_fails_closed_on_critical_violation_and_invalid_threshold() {
        let base = RankerConfigSnapshot::default();
        let mut cand = base.clone();
        cand.weights.description = 4.0;

        let tasks = vec![
            ReplayTaskInput {
                task_id: "t1".into(),
                family: "f1".into(),
                query: "q1".into(),
                expected_paths: vec!["good.md".into()],
                forbidden_top1_paths: vec!["forbidden.md".into()],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("good.md", 2.0)],
                candidate_hits: vec![hit("forbidden.md", 3.0), hit("good.md", 2.0)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
            ReplayTaskInput {
                task_id: "t2".into(),
                family: "f2".into(),
                query: "q2".into(),
                expected_paths: vec!["ok.md".into()],
                forbidden_top1_paths: vec![],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("ok.md", 2.0)],
                candidate_hits: vec![hit("ok.md", 2.5)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
        ];

        let cfg = RankerReplayConfig {
            k: 5,
            ratio12_low_confidence_threshold: 1.25,
            policy: base_policy(),
            baseline_config: base.clone(),
            candidate_config: cand.clone(),
        };
        let report = evaluate_ranker_replay(&cfg, &tasks);
        assert_eq!(
            report.g5_evaluation.verdict,
            ExperimentVerdict::RetainBaseline
        );
        assert_eq!(report.recommendation.action, AdvisoryAction::RetainBaseline);

        // Invalid threshold (<= 1.0 or NaN) fails closed even on clean tasks.
        let bad_cfg = RankerReplayConfig {
            k: 5,
            ratio12_low_confidence_threshold: f64::NAN,
            policy: base_policy(),
            baseline_config: base.clone(),
            candidate_config: cand.clone(),
        };
        let clean_tasks = vec![
            ReplayTaskInput {
                forbidden_top1_paths: vec![],
                candidate_hits: vec![hit("good.md", 3.0)],
                ..tasks[0].clone()
            },
            tasks[1].clone(),
        ];
        let bad_report = evaluate_ranker_replay(&bad_cfg, &clean_tasks);
        assert_eq!(
            bad_report.g5_evaluation.verdict,
            ExperimentVerdict::RetainBaseline
        );
        assert_eq!(
            bad_report.recommendation.action,
            AdvisoryAction::RetainBaseline
        );

        // Regression (B3): zero-improvement candidate must NOT receive RecommendManualUpdate.
        let tied_tasks = vec![
            ReplayTaskInput {
                task_id: "t1".into(),
                family: "f1".into(),
                query: "q1".into(),
                expected_paths: vec!["good.md".into()],
                forbidden_top1_paths: vec![],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("good.md", 2.0), hit("other.md", 1.0)],
                candidate_hits: vec![hit("good.md", 2.1), hit("other.md", 1.0)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
            ReplayTaskInput {
                task_id: "t2".into(),
                family: "f2".into(),
                query: "q2".into(),
                expected_paths: vec!["ok.md".into()],
                forbidden_top1_paths: vec![],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("ok.md", 2.0)],
                candidate_hits: vec![hit("ok.md", 2.0)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
        ];
        let zero_gain = evaluate_ranker_replay(&cfg, &tied_tasks);
        assert_eq!(
            zero_gain.recommendation.action,
            AdvisoryAction::RetainBaseline,
            "zero improvement must retain simpler baseline"
        );

        // Regression (B3): invalid candidate weight (NaN / negative), k=0, and non-finite hit
        // scores must fail closed to RetainBaseline.
        let mut bad_cand = base.clone();
        bad_cand.weights.keywords = -1.0;
        let bad_weight_cfg = RankerReplayConfig {
            k: 5,
            ratio12_low_confidence_threshold: 1.25,
            policy: base_policy(),
            baseline_config: base,
            candidate_config: bad_cand,
        };
        let bad_weight_rep = evaluate_ranker_replay(&bad_weight_cfg, &clean_tasks);
        assert_eq!(
            bad_weight_rep.g5_evaluation.verdict,
            ExperimentVerdict::RetainBaseline
        );
        assert_eq!(
            bad_weight_rep.recommendation.action,
            AdvisoryAction::RetainBaseline
        );

        let k0_cfg = RankerReplayConfig {
            k: 0,
            ..cfg.clone()
        };
        assert_eq!(
            evaluate_ranker_replay(&k0_cfg, &clean_tasks)
                .g5_evaluation
                .verdict,
            ExperimentVerdict::RetainBaseline
        );

        let nan_hit_tasks = vec![
            ReplayTaskInput {
                candidate_hits: vec![hit("good.md", f64::NAN)],
                ..clean_tasks[0].clone()
            },
            clean_tasks[1].clone(),
        ];
        assert_eq!(
            evaluate_ranker_replay(&cfg, &nan_hit_tasks)
                .g5_evaluation
                .verdict,
            ExperimentVerdict::RetainBaseline
        );

        // Regression (B4): compute_ratio12 deduplicates duplicate locators and detects exact tiny ties.
        let dup_hits = vec![hit("a.md", 2.0), hit("a.md", 1.9), hit("b.md", 0.5)];
        let (dup_r12, dup_low) = compute_ratio12(&dup_hits, 1.25);
        assert!(!dup_low);
        assert!((dup_r12.unwrap() - 4.0).abs() < 1e-12);

        let tiny_tie = vec![hit("a.md", 5e-13), hit("b.md", 5e-13)];
        let (tiny_r12, tiny_low) = compute_ratio12(&tiny_tie, 1.25);
        assert!(
            tiny_low,
            "identical tiny positive scores must flag low confidence"
        );
        assert!((tiny_r12.unwrap() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn replay_g5_verdict_matches_advisory_action_on_zero_lift_and_mrr_drop() {
        let base = RankerConfigSnapshot::default();
        let mut cand = base.clone();
        cand.weights.keywords = 2.8;

        // Even with relaxed policy flags, replay must keep g5_evaluation.verdict and
        // recommendation.action strictly aligned on zero-lift ties and MRR drops.
        for strict_flags in [true, false] {
            let mut pol = base_policy();
            pol.reject_rank_regression = strict_flags;
            pol.require_positive_lift = strict_flags;
            let cfg = RankerReplayConfig {
                k: 5,
                ratio12_low_confidence_threshold: 1.25,
                policy: pol,
                baseline_config: base.clone(),
                candidate_config: cand.clone(),
            };

            // (a) Tied tasks -> both RetainBaseline
            let tied = vec![
                ReplayTaskInput {
                    task_id: "t1".into(),
                    family: "f1".into(),
                    query: "q1".into(),
                    expected_paths: vec!["a.md".into()],
                    forbidden_top1_paths: vec![],
                    budget_cap_tokens: 1000,
                    baseline_hits: vec![hit("a.md", 2.0), hit("b.md", 1.0)],
                    candidate_hits: vec![hit("a.md", 2.1), hit("b.md", 1.0)],
                    baseline_tokens: 100,
                    candidate_tokens: 100,
                },
                ReplayTaskInput {
                    task_id: "t2".into(),
                    family: "f2".into(),
                    query: "q2".into(),
                    expected_paths: vec!["c.md".into()],
                    forbidden_top1_paths: vec![],
                    budget_cap_tokens: 1000,
                    baseline_hits: vec![hit("c.md", 2.0)],
                    candidate_hits: vec![hit("c.md", 2.0)],
                    baseline_tokens: 100,
                    candidate_tokens: 100,
                },
            ];
            let rep_tied = evaluate_ranker_replay(&cfg, &tied);
            assert_eq!(
                rep_tied.g5_evaluation.verdict,
                ExperimentVerdict::RetainBaseline
            );
            assert_eq!(
                rep_tied.recommendation.action,
                AdvisoryAction::RetainBaseline
            );

            // (b) MRR drops on t1 (rank 1 -> rank 2) while fulfillment stays 100% -> both RetainBaseline
            let mrr_drop = vec![
                ReplayTaskInput {
                    task_id: "t1".into(),
                    family: "f1".into(),
                    query: "q1".into(),
                    expected_paths: vec!["a.md".into(), "b.md".into()],
                    forbidden_top1_paths: vec![],
                    budget_cap_tokens: 1000,
                    baseline_hits: vec![hit("a.md", 3.0), hit("x.md", 2.0), hit("y.md", 1.0)],
                    candidate_hits: vec![hit("x.md", 3.0), hit("a.md", 2.0), hit("b.md", 1.0)],
                    baseline_tokens: 100,
                    candidate_tokens: 100,
                },
                ReplayTaskInput {
                    task_id: "t2".into(),
                    family: "f2".into(),
                    query: "q2".into(),
                    expected_paths: vec!["c.md".into()],
                    forbidden_top1_paths: vec![],
                    budget_cap_tokens: 1000,
                    baseline_hits: vec![hit("c.md", 2.0)],
                    candidate_hits: vec![hit("c.md", 2.0)],
                    baseline_tokens: 100,
                    candidate_tokens: 100,
                },
            ];
            let rep_drop = evaluate_ranker_replay(&cfg, &mrr_drop);
            assert!(rep_drop.summary.mrr_delta < 0.0);
            assert_eq!(
                rep_drop.g5_evaluation.verdict,
                ExperimentVerdict::RetainBaseline
            );
            assert_eq!(
                rep_drop.recommendation.action,
                AdvisoryAction::RetainBaseline
            );
        }

        // B1 regression: identity replay (baseline == candidate) with empty or insufficient tasks
        // must synchronize g5_evaluation.verdict == RetainBaseline with recommendation.action.
        let mut relaxed_pol = base_policy();
        relaxed_pol.require_positive_lift = false;
        let id_cfg = RankerReplayConfig {
            k: 5,
            ratio12_low_confidence_threshold: 1.25,
            policy: relaxed_pol,
            baseline_config: base.clone(),
            candidate_config: base,
        };
        let empty_id = evaluate_ranker_replay(&id_cfg, &[]);
        assert_eq!(
            empty_id.g5_evaluation.verdict,
            ExperimentVerdict::RetainBaseline
        );
        assert_eq!(
            empty_id.recommendation.action,
            AdvisoryAction::RetainBaseline
        );
        assert!(
            empty_id
                .g5_evaluation
                .notes
                .iter()
                .any(|n| n.contains("identity replay"))
        );

        let one_task = vec![ReplayTaskInput {
            task_id: "t-only".into(),
            family: "f1".into(),
            query: "q".into(),
            expected_paths: vec!["a.md".into()],
            forbidden_top1_paths: vec![],
            budget_cap_tokens: 1000,
            baseline_hits: vec![hit("a.md", 2.0)],
            candidate_hits: vec![hit("a.md", 2.0)],
            baseline_tokens: 100,
            candidate_tokens: 100,
        }];
        let short_id = evaluate_ranker_replay(&id_cfg, &one_task);
        assert_eq!(
            short_id.g5_evaluation.verdict,
            ExperimentVerdict::RetainBaseline
        );
        assert_eq!(
            short_id.recommendation.action,
            AdvisoryAction::RetainBaseline
        );
    }

    #[test]
    fn t9_replay_evaluates_synonyms_and_stemming_without_identity_false_positive() {
        let base = RankerConfigSnapshot::default();
        let mut cand_syn = base.clone();
        cand_syn.synonyms = vec![vec!["песочница".into(), "sandbox".into()]];
        assert!(!base.approx_eq(&cand_syn));

        let mut cand_stem = base.clone();
        cand_stem.stemming = false;
        assert!(!base.approx_eq(&cand_stem));

        let tasks = vec![
            ReplayTaskInput {
                task_id: "t1".into(),
                family: "ru".into(),
                query: "песочница".into(),
                expected_paths: vec!["sandbox.md".into()],
                forbidden_top1_paths: vec![],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("noise.md", 1.0)],
                candidate_hits: vec![hit("sandbox.md", 2.0), hit("noise.md", 1.0)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
            ReplayTaskInput {
                task_id: "t2".into(),
                family: "en".into(),
                query: "sandbox".into(),
                expected_paths: vec!["sandbox.md".into()],
                forbidden_top1_paths: vec![],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("sandbox.md", 2.0)],
                candidate_hits: vec![hit("sandbox.md", 2.0)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
        ];

        let cfg = RankerReplayConfig {
            k: 5,
            ratio12_low_confidence_threshold: 1.25,
            policy: base_policy(),
            baseline_config: base.clone(),
            candidate_config: cand_syn,
        };
        let rep = evaluate_ranker_replay(&cfg, &tasks);
        assert_eq!(
            rep.g5_evaluation.verdict,
            ExperimentVerdict::PromoteCandidate
        );
        assert_eq!(
            rep.recommendation.action,
            AdvisoryAction::RecommendManualUpdate
        );
        assert!(
            rep.recommendation
                .proposed_yaml_snippet
                .contains("stemming: true")
        );
        assert!(
            rep.recommendation
                .proposed_yaml_snippet
                .contains("synonym_weight: 0.4500")
        );
        assert!(
            rep.recommendation
                .proposed_yaml_snippet
                .contains("песочница")
        );

        // SEM-48 negation group inside candidate_config.synonyms must fail closed.
        let mut bad_syn = base.clone();
        bad_syn.synonyms = vec![vec!["allow".into(), "not allow".into()]];
        let bad_cfg = RankerReplayConfig {
            candidate_config: bad_syn,
            ..cfg
        };
        let bad_rep = evaluate_ranker_replay(&bad_cfg, &tasks);
        assert_eq!(
            bad_rep.g5_evaluation.verdict,
            ExperimentVerdict::RetainBaseline
        );
        assert!(
            bad_rep
                .g5_evaluation
                .notes
                .iter()
                .any(|n| n.contains("SEM-48"))
        );

        // NB5: `quote_yaml_scalar` escapes all ASCII control characters (`\x00..\x1f`, `\x7f`).
        assert_eq!(
            quote_yaml_scalar("a\x00b\x1bc\x7fd"),
            "\"a\\u0000b\\u001bc\\u007fd\""
        );
    }

    #[test]
    fn t6_replay_supports_title_weight_identity_validation_and_yaml_snippet() {
        let base = RankerConfigSnapshot::default();
        let mut cand = base.clone();
        cand.weights.title = 1.5;
        assert!(
            !base.approx_eq(&cand),
            "changing only weights.title must not be treated as identity replay"
        );

        let tasks = vec![
            ReplayTaskInput {
                task_id: "t1".into(),
                family: "slug-a".into(),
                query: "memory kernel".into(),
                expected_paths: vec!["rust-memory-kernel.md".into()],
                forbidden_top1_paths: vec![],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("noise.md", 1.0)],
                candidate_hits: vec![hit("rust-memory-kernel.md", 3.0), hit("noise.md", 1.0)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
            ReplayTaskInput {
                task_id: "t2".into(),
                family: "slug-b".into(),
                query: "async runtime".into(),
                expected_paths: vec!["async-runtime.md".into()],
                forbidden_top1_paths: vec![],
                budget_cap_tokens: 1000,
                baseline_hits: vec![hit("async-runtime.md", 2.0)],
                candidate_hits: vec![hit("async-runtime.md", 2.5)],
                baseline_tokens: 100,
                candidate_tokens: 100,
            },
        ];

        let cfg = RankerReplayConfig {
            k: 5,
            ratio12_low_confidence_threshold: 1.25,
            policy: base_policy(),
            baseline_config: base.clone(),
            candidate_config: cand,
        };
        let rep = evaluate_ranker_replay(&cfg, &tasks);
        assert_eq!(
            rep.g5_evaluation.verdict,
            ExperimentVerdict::PromoteCandidate
        );
        assert_eq!(
            rep.recommendation.action,
            AdvisoryAction::RecommendManualUpdate
        );
        assert!(
            rep.recommendation
                .proposed_yaml_snippet
                .contains("    title: 1.5000"),
            "proposed YAML snippet must emit title weight:\n{}",
            rep.recommendation.proposed_yaml_snippet
        );

        // Negative or NaN weights.title must fail closed to RetainBaseline.
        for bad_title in [-0.5, f64::NAN, f64::INFINITY] {
            let mut bad_cand = base.clone();
            bad_cand.weights.title = bad_title;
            let bad_rep = evaluate_ranker_replay(
                &RankerReplayConfig {
                    candidate_config: bad_cand,
                    ..cfg.clone()
                },
                &tasks,
            );
            assert_eq!(
                bad_rep.g5_evaluation.verdict,
                ExperimentVerdict::RetainBaseline
            );
            assert!(
                bad_rep
                    .g5_evaluation
                    .notes
                    .iter()
                    .any(|n| n.contains("weights.title")),
                "expected weights.title error for {bad_title}: {:?}",
                bad_rep.g5_evaluation.notes
            );
        }
    }
}
