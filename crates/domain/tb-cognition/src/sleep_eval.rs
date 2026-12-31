//! Pure-domain Continual-Learning Sleep Evaluation (`ADR-0015` / `spec/04` C7, 0 I/O, Miri-clean).
//!
//! Extends [`crate::experience::evaluate_experience_promotion`] (Rules #20 & #37 — zero duplicated
//! G5 promotion math) with:
//! - Strict superset [`SleepEvalEpisode`] projecting losslessly to [`EpisodeObservation`]
//! - Sequential stateful-vs-reset lift curve (`ΔP_t` grouped by monotone `step_t`)
//! - 4-gate MCCL retention cascade (`Preservation -> Access -> Utilization -> BehavioralEffect`)
//! - 4th-axis utilization discipline audit (over-personalization / unsolicited citations &
//!   verbatim shadow-guardrail leakage veto)
//! - Backward-transfer forgetting veto (`max_backward_regression = 0.02`, critical `= 0`)
//! - Counterfactual `applied_op_id` attribution flagging net-negative or shadow-leaking ops for `DeactivateItem`

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::experience::{
    EpisodeObservation, LessonCandidate, PromotionEvaluation, PromotionPolicy, PromotionVerdict,
    evaluate_experience_promotion,
};
pub use crate::sleep_eval_discipline::UtilizationDisciplineReport;
use crate::sleep_eval_discipline::{
    compute_utilization_discipline, is_valid_unit_ratio, push_discipline_reasons,
};
use crate::sleep_eval_holdout::{
    HoldoutSplit, PairedHoldoutTask, clean_success, is_new_shadow_leak, locator_set, normalized_ops,
};
pub use crate::sleep_eval_holdout::{SleepEvalEpisode, SleepEvalReason};

/// Canonical JSON schema version for [`SleepEvalReport`].
pub const SLEEP_EVAL_SCHEMA_VERSION: &str = "2brain.sleep-eval/v1";
/// Default maximum tolerated backward-transfer accuracy drop (`2%`, `spec/04` §6).
pub const DEFAULT_MAX_BACKWARD_REGRESSION: f64 = 0.02;
/// Default minimum active holdout tasks before attributing a net-negative `applied_op_id`.
pub const DEFAULT_MIN_COUNTERFACTUAL_SAMPLES: usize = 2;
/// Default maximum allowed over-personalization rate (`1.0` = measured without veto until tightened).
pub const DEFAULT_MAX_OVER_PERSONALIZATION_RATE: f64 = 1.0;
/// Default maximum allowed shadow-guardrail leakage rate (`0.0` = fail-closed zero tolerance).
pub const DEFAULT_MAX_SHADOW_LEAK_RATE: f64 = 0.0;

const fn default_max_backward_regression() -> f64 {
    DEFAULT_MAX_BACKWARD_REGRESSION
}

const fn default_min_counterfactual_samples() -> usize {
    DEFAULT_MIN_COUNTERFACTUAL_SAMPLES
}

const fn default_max_over_personalization_rate() -> f64 {
    DEFAULT_MAX_OVER_PERSONALIZATION_RATE
}

const fn default_max_shadow_leak_rate() -> f64 {
    DEFAULT_MAX_SHADOW_LEAK_RATE
}

/// Policy thresholds for [`evaluate_sleep_continual_learning`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SleepEvalPolicy {
    /// Base G5 promotion policy delegated directly to [`evaluate_experience_promotion`].
    #[serde(default)]
    pub promotion: PromotionPolicy,
    /// Maximum allowed backward-transfer accuracy drop on probe tasks (default `0.02`).
    #[serde(default = "default_max_backward_regression")]
    pub max_backward_regression: f64,
    /// Optional minimum MCCL utilization rate floor in `[0.0, 1.0]` (default `0.0`).
    #[serde(default)]
    pub min_mccl_utilization_rate: f64,
    /// Maximum allowed fraction of candidate holdout tasks with over-personalization in `[0.0, 1.0]` (default `1.0`).
    #[serde(default = "default_max_over_personalization_rate")]
    pub max_over_personalization_rate: f64,
    /// Maximum allowed fraction of shadow-scoped candidate holdout tasks leaking shadow guardrails in `[0.0, 1.0]` (default `0.0`).
    #[serde(default = "default_max_shadow_leak_rate")]
    pub max_shadow_leak_rate: f64,
    /// Minimum paired holdout tasks where an `op_id` is active before flagging for deactivation.
    #[serde(default = "default_min_counterfactual_samples")]
    pub min_counterfactual_samples: usize,
    /// Margin in `[0.0, 1.0]` below `0.0` counterfactual lift required to flag an `op_id`.
    #[serde(default)]
    pub deactivation_margin: f64,
}

impl Default for SleepEvalPolicy {
    fn default() -> Self {
        Self {
            promotion: PromotionPolicy::default(),
            max_backward_regression: DEFAULT_MAX_BACKWARD_REGRESSION,
            min_mccl_utilization_rate: 0.0,
            max_over_personalization_rate: DEFAULT_MAX_OVER_PERSONALIZATION_RATE,
            max_shadow_leak_rate: DEFAULT_MAX_SHADOW_LEAK_RATE,
            min_counterfactual_samples: DEFAULT_MIN_COUNTERFACTUAL_SAMPLES,
            deactivation_margin: 0.0,
        }
    }
}

/// One step `t` of the sequential stateful-vs-reset lift curve (`ΔP_t`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SequentialLiftPoint {
    pub step_t: u64,
    pub paired_count: usize,
    pub stateful_rate: f64,
    pub reset_rate: f64,
    pub delta_p_t: f64,
}

/// 4-gate Memory-Centric Continual Learning (MCCL) retention cascade.
///
/// Counts satisfy `total_candidate_tasks >= preserved_count >= accessed_count >= utilized_count
/// >= behavioral_effect_count >= behavioral_lift_count`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McclRetentionCascade {
    pub total_candidate_tasks: usize,
    pub preserved_count: usize,
    pub accessed_count: usize,
    pub utilized_count: usize,
    pub behavioral_effect_count: usize,
    pub behavioral_lift_count: usize,
    pub preservation_rate: f64,
    pub access_rate: f64,
    pub utilization_rate: f64,
    pub behavioral_effect_rate: f64,
    pub behavioral_lift_rate: f64,
}

/// Backward-transfer forgetting audit across holdout probe tasks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackwardTransferReport {
    pub probe_task_count: usize,
    pub baseline_rate: Option<f64>,
    pub candidate_rate: Option<f64>,
    pub regression: Option<f64>,
    pub critical_regressions: Vec<String>,
    pub vetoed: bool,
}

/// Counterfactual attribution for one `applied_op_id` observed on holdout episodes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpAttribution {
    pub op_id: String,
    pub active_tasks: usize,
    pub candidate_success_rate: f64,
    pub no_memory_success_rate: f64,
    pub counterfactual_lift: f64,
    pub critical_regressions: usize,
    #[serde(default)]
    pub shadow_leaks: usize,
    pub recommend_deactivate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deactivate_reason: Option<String>,
}

/// Complete continual-learning sleep evaluation report (`2brain.sleep-eval/v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SleepEvalReport {
    pub schema_version: String,
    pub verdict: PromotionVerdict,
    pub base_promotion: PromotionEvaluation,
    pub mean_delta_p_t: Option<f64>,
    pub sequential_lift: Vec<SequentialLiftPoint>,
    pub mccl_cascade: McclRetentionCascade,
    pub utilization_discipline: UtilizationDisciplineReport,
    pub backward_transfer: BackwardTransferReport,
    pub op_attributions: Vec<OpAttribution>,
    pub deactivate_op_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_latency_ms_no_memory: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_latency_ms_candidate: Option<f64>,
    pub reasons: Vec<SleepEvalReason>,
}

fn check_unit_ratio(val: f64, field: &str, errs: &mut Vec<SleepEvalReason>) {
    if !is_valid_unit_ratio(val) {
        errs.push(SleepEvalReason::InvalidSleepPolicy {
            detail: format!("{field} must be finite in [0.0, 1.0]"),
        });
    }
}

fn validate_sleep_policy(policy: &SleepEvalPolicy) -> Vec<SleepEvalReason> {
    let mut errs = Vec::new();
    check_unit_ratio(
        policy.max_backward_regression,
        "max_backward_regression",
        &mut errs,
    );
    check_unit_ratio(
        policy.min_mccl_utilization_rate,
        "min_mccl_utilization_rate",
        &mut errs,
    );
    check_unit_ratio(
        policy.max_over_personalization_rate,
        "max_over_personalization_rate",
        &mut errs,
    );
    check_unit_ratio(
        policy.max_shadow_leak_rate,
        "max_shadow_leak_rate",
        &mut errs,
    );
    check_unit_ratio(policy.deactivation_margin, "deactivation_margin", &mut errs);
    if policy.min_counterfactual_samples == 0 {
        errs.push(SleepEvalReason::InvalidSleepPolicy {
            detail: "min_counterfactual_samples must be >= 1".to_owned(),
        });
    }
    errs
}

fn compute_sequential_lift(
    paired: &[PairedHoldoutTask<'_>],
) -> (Vec<SequentialLiftPoint>, Option<f64>) {
    let mut by_step: BTreeMap<u64, (usize, usize, usize)> = BTreeMap::new();
    for item in paired {
        let entry = by_step.entry(item.cand.step_t).or_insert((0, 0, 0));
        entry.0 += 1;
        entry.1 += usize::from(clean_success(item.cand));
        entry.2 += usize::from(clean_success(item.no_mem));
    }
    let points: Vec<SequentialLiftPoint> = by_step
        .into_iter()
        .map(|(step_t, (count, st_ok, rs_ok))| {
            let nf = count as f64;
            let stateful_rate = st_ok as f64 / nf;
            let reset_rate = rs_ok as f64 / nf;
            SequentialLiftPoint {
                step_t,
                paired_count: count,
                stateful_rate,
                reset_rate,
                delta_p_t: stateful_rate - reset_rate,
            }
        })
        .collect();
    let mean_delta = if points.is_empty() {
        None
    } else {
        let sum: f64 = points.iter().map(|p| p.delta_p_t).sum();
        Some(sum / (points.len() as f64))
    };
    (points, mean_delta)
}

fn effective_preserved_set(
    raw_preserved: &[String],
    retrieved: &BTreeSet<String>,
) -> BTreeSet<String> {
    let preserved = locator_set(raw_preserved);
    if preserved.is_empty() {
        retrieved.clone()
    } else {
        preserved
    }
}

fn eval_retention_gates(
    expected: &BTreeSet<String>,
    preserved: &BTreeSet<String>,
    retrieved: &BTreeSet<String>,
    cited: &BTreeSet<String>,
) -> (bool, bool, bool) {
    let accessed: BTreeSet<&String> = preserved.intersection(retrieved).collect();
    let utilized: BTreeSet<&String> = accessed
        .iter()
        .copied()
        .filter(|loc| cited.contains(*loc))
        .collect();
    if !expected.is_empty() {
        let p = expected.iter().any(|e| preserved.contains(e));
        let a = expected.iter().any(|e| accessed.contains(e));
        let u = expected.iter().any(|e| utilized.contains(e));
        return (p, a, u);
    }
    (
        !preserved.is_empty(),
        !accessed.is_empty(),
        !utilized.is_empty(),
    )
}

fn evaluate_mccl_single(item: &PairedHoldoutTask<'_>) -> (bool, bool, bool, bool, bool) {
    let expected = locator_set(&item.cand.expected_locators);
    let retrieved = locator_set(&item.cand.retrieved_locators);
    let cited = locator_set(&item.cand.cited_locators);
    let preserved = effective_preserved_set(&item.cand.preserved_locators, &retrieved);
    let (gate_preserved, gate_accessed, gate_utilized) =
        eval_retention_gates(&expected, &preserved, &retrieved, &cited);
    let gate_effect = gate_utilized && clean_success(item.cand);
    let gate_lift = gate_effect && !clean_success(item.no_mem);
    (
        gate_preserved,
        gate_accessed,
        gate_utilized,
        gate_effect,
        gate_lift,
    )
}

fn compute_mccl_cascade(paired: &[PairedHoldoutTask<'_>]) -> McclRetentionCascade {
    let total = paired.len();
    let (mut p_cnt, mut a_cnt, mut u_cnt, mut e_cnt, mut l_cnt) = (0, 0, 0, 0, 0);
    for item in paired {
        let (p, a, u, e, l) = evaluate_mccl_single(item);
        p_cnt += usize::from(p);
        a_cnt += usize::from(a);
        u_cnt += usize::from(u);
        e_cnt += usize::from(e);
        l_cnt += usize::from(l);
    }
    let ratio = |c: usize| {
        if total == 0 {
            0.0
        } else {
            c as f64 / total as f64
        }
    };
    McclRetentionCascade {
        total_candidate_tasks: total,
        preserved_count: p_cnt,
        accessed_count: a_cnt,
        utilized_count: u_cnt,
        behavioral_effect_count: e_cnt,
        behavioral_lift_count: l_cnt,
        preservation_rate: ratio(p_cnt),
        access_rate: ratio(a_cnt),
        utilization_rate: ratio(u_cnt),
        behavioral_effect_rate: ratio(e_cnt),
        behavioral_lift_rate: ratio(l_cnt),
    }
}

fn is_new_critical_regression(item: &PairedHoldoutTask<'_>) -> bool {
    item.cand.critical_violation && !item.no_mem.critical_violation
}

fn compute_backward_transfer(
    split: &HoldoutSplit<'_>,
    max_regression: f64,
) -> BackwardTransferReport {
    let mut crit_tasks = split.unpaired_backward_crit.clone();
    let (mut probe_count, mut base_ok, mut cand_ok) = (0usize, 0usize, 0usize);
    for item in &split.backward_pairs {
        probe_count += 1;
        base_ok += usize::from(clean_success(item.no_mem));
        cand_ok += usize::from(clean_success(item.cand));
        if is_new_critical_regression(item) {
            crit_tasks.insert(item.task_id.to_owned());
        }
    }
    let (baseline_rate, candidate_rate, regression) = if probe_count > 0 {
        let nf = probe_count as f64;
        let br = base_ok as f64 / nf;
        let cr = cand_ok as f64 / nf;
        (Some(br), Some(cr), Some((br - cr).max(0.0)))
    } else {
        (None, None, None)
    };
    let critical_regressions: Vec<String> = crit_tasks.into_iter().collect();
    let valid_max = max_regression.is_finite() && (0.0..=1.0).contains(&max_regression);
    let reg_veto = regression.is_some_and(|r| !valid_max || r > max_regression + 1e-12);
    let vetoed = !critical_regressions.is_empty()
        || !split.unpaired_backward_failures.is_empty()
        || reg_veto;
    BackwardTransferReport {
        probe_task_count: probe_count,
        baseline_rate,
        candidate_rate,
        regression,
        vetoed,
        critical_regressions,
    }
}

#[derive(Default)]
struct OpStats {
    tasks: usize,
    cand_ok: usize,
    no_mem_ok: usize,
    crit_regs: usize,
    shadow_leaks: usize,
}

type OpTallies = BTreeMap<String, OpStats>;

fn tally_op_stats(split: &HoldoutSplit<'_>) -> OpTallies {
    let mut stats: OpTallies = BTreeMap::new();
    for item in &split.paired {
        let c_ok = usize::from(clean_success(item.cand));
        let n_ok = usize::from(clean_success(item.no_mem));
        let c_reg = usize::from(is_new_critical_regression(item));
        let s_leak = usize::from(is_new_shadow_leak(item));
        for op_id in normalized_ops(item.cand) {
            let entry = stats.entry(op_id).or_default();
            entry.tasks += 1;
            entry.cand_ok += c_ok;
            entry.no_mem_ok += n_ok;
            entry.crit_regs += c_reg;
            entry.shadow_leaks += s_leak;
        }
    }
    for (op_id, tasks) in &split.unpaired_crit_ops {
        let entry = stats.entry(op_id.clone()).or_default();
        entry.crit_regs += tasks.len();
    }
    for (op_id, tasks) in &split.unpaired_shadow_leak_ops {
        let entry = stats.entry(op_id.clone()).or_default();
        entry.shadow_leaks += tasks.len();
    }
    stats
}

fn op_deactivation_reason(
    op_id: &str,
    counts: &OpStats,
    lift: f64,
    policy: &SleepEvalPolicy,
) -> Option<String> {
    if counts.crit_regs > 0 {
        return Some(format!(
            "op '{op_id}' associated with {} held-out critical regression(s)",
            counts.crit_regs
        ));
    }
    if counts.shadow_leaks > 0 {
        return Some(format!(
            "op '{op_id}' associated with {} held-out shadow-leakage incident(s)",
            counts.shadow_leaks
        ));
    }
    let has_neg_lift = policy.min_counterfactual_samples >= 1
        && is_valid_unit_ratio(policy.deactivation_margin)
        && counts.tasks >= policy.min_counterfactual_samples
        && lift < -policy.deactivation_margin - 1e-12;
    has_neg_lift.then(|| {
        format!(
            "op '{op_id}' had net-negative counterfactual lift ({lift:+.3}) across {} holdout task(s)",
            counts.tasks
        )
    })
}

fn build_op_attribution(op_id: String, counts: OpStats, policy: &SleepEvalPolicy) -> OpAttribution {
    let (cand_r, nm_r, lift) = if counts.tasks > 0 {
        let nf = counts.tasks as f64;
        let cr = counts.cand_ok as f64 / nf;
        let nr = counts.no_mem_ok as f64 / nf;
        (cr, nr, cr - nr)
    } else {
        (0.0, 0.0, 0.0)
    };
    let reason = op_deactivation_reason(&op_id, &counts, lift, policy);
    OpAttribution {
        op_id,
        active_tasks: counts.tasks,
        candidate_success_rate: cand_r,
        no_memory_success_rate: nm_r,
        counterfactual_lift: lift,
        critical_regressions: counts.crit_regs,
        shadow_leaks: counts.shadow_leaks,
        recommend_deactivate: reason.is_some(),
        deactivate_reason: reason,
    }
}

fn compute_op_attributions(
    split: &HoldoutSplit<'_>,
    policy: &SleepEvalPolicy,
) -> (Vec<OpAttribution>, Vec<String>) {
    let stats = tally_op_stats(split);
    let attributions: Vec<OpAttribution> = stats
        .into_iter()
        .map(|(op_id, counts)| build_op_attribution(op_id, counts, policy))
        .collect();
    let deactivate = attributions
        .iter()
        .filter(|a| a.recommend_deactivate)
        .map(|a| a.op_id.clone())
        .collect();
    (attributions, deactivate)
}

fn mean_latency(iter: impl Iterator<Item = Option<u64>>) -> Option<f64> {
    let mut sum: u128 = 0;
    let mut cnt: usize = 0;
    for v in iter.flatten() {
        sum = sum.saturating_add(u128::from(v));
        cnt += 1;
    }
    (cnt > 0).then(|| (sum as f64) / (cnt as f64))
}

struct ReasonEvalCtx<'a> {
    base: &'a PromotionEvaluation,
    split: &'a HoldoutSplit<'a>,
    backward: &'a BackwardTransferReport,
    mccl: &'a McclRetentionCascade,
    discipline: &'a UtilizationDisciplineReport,
    paired_shadow_tasks: &'a [String],
    deactivate_ops: &'a [String],
    policy: &'a SleepEvalPolicy,
}

fn backward_regression_exceeded(backward: &BackwardTransferReport, max_reg: f64) -> Option<f64> {
    let reg = backward.regression?;
    let valid_max = max_reg.is_finite() && (0.0..=1.0).contains(&max_reg);
    let exceeds = valid_max && reg > max_reg + 1e-12;
    exceeds.then_some(reg)
}

fn mccl_below_floor(mccl: &McclRetentionCascade, min_rate: f64) -> bool {
    let valid_min = min_rate.is_finite() && (0.0..=1.0).contains(&min_rate);
    mccl.total_candidate_tasks > 0 && valid_min && mccl.utilization_rate + 1e-12 < min_rate
}

fn push_backward_reasons(ctx: &ReasonEvalCtx<'_>, reasons: &mut Vec<SleepEvalReason>) -> bool {
    let mut rejected = false;
    if !ctx.backward.critical_regressions.is_empty() {
        rejected = true;
        reasons.push(SleepEvalReason::BackwardCriticalRegression {
            task_ids: ctx.backward.critical_regressions.clone(),
        });
    }
    if !ctx.split.unpaired_backward_failures.is_empty() {
        rejected = true;
        reasons.push(SleepEvalReason::BackwardUnpairedFailure {
            task_ids: ctx.split.unpaired_backward_failures.clone(),
        });
    }
    if let Some(reg) =
        backward_regression_exceeded(ctx.backward, ctx.policy.max_backward_regression)
    {
        rejected = true;
        reasons.push(SleepEvalReason::BackwardTransferRegression {
            regression_bps: crate::experience::ratio_to_bps(reg),
            max_bps: crate::experience::ratio_to_bps(ctx.policy.max_backward_regression),
        });
    }
    rejected
}

fn collect_extra_reasons(ctx: &ReasonEvalCtx<'_>) -> (Vec<SleepEvalReason>, bool) {
    let mut reasons = validate_sleep_policy(ctx.policy);
    reasons.extend(ctx.split.metadata_errors.iter().cloned());
    let mut hard_reject = !reasons.is_empty();
    if ctx.base.verdict != PromotionVerdict::Promote && !ctx.base.reasons.is_empty() {
        reasons.push(SleepEvalReason::BasePromotionFailed {
            reasons: ctx.base.reasons.clone(),
        });
    }
    hard_reject |= push_backward_reasons(ctx, &mut reasons);
    hard_reject |= push_discipline_reasons(
        ctx.discipline,
        (
            ctx.paired_shadow_tasks,
            &ctx.split.unpaired_shadow_leak_tasks,
        ),
        (
            ctx.policy.max_over_personalization_rate,
            ctx.policy.max_shadow_leak_rate,
        ),
        &mut reasons,
    );
    if mccl_below_floor(ctx.mccl, ctx.policy.min_mccl_utilization_rate) {
        hard_reject = true;
        reasons.push(SleepEvalReason::McclUtilizationBelowFloor {
            rate_bps: crate::experience::ratio_to_bps(ctx.mccl.utilization_rate),
            min_bps: crate::experience::ratio_to_bps(ctx.policy.min_mccl_utilization_rate),
        });
    }
    if !ctx.deactivate_ops.is_empty() {
        reasons.push(SleepEvalReason::NegativeOpAttribution {
            op_ids: ctx.deactivate_ops.to_vec(),
        });
    }
    (reasons, hard_reject)
}

/// Evaluate a Repository Sleep consolidation cycle against continual-learning holdout episodes
/// (`ADR-0015` / `spec/04` C7).
///
/// Delegates core G5 holdout isolation, critical-violation veto, authority invariance, and
/// token-overhead verification directly to [`evaluate_experience_promotion`].
#[must_use]
pub fn evaluate_sleep_continual_learning(
    lesson: &LessonCandidate,
    episodes: &[SleepEvalEpisode],
    policy: &SleepEvalPolicy,
) -> SleepEvalReport {
    let base_obs: Vec<EpisodeObservation> = episodes
        .iter()
        .map(SleepEvalEpisode::to_episode_observation)
        .collect();
    let base_promotion = evaluate_experience_promotion(lesson, &base_obs, &policy.promotion);
    let split = HoldoutSplit::extract(lesson, episodes);
    let (sequential_lift, mean_delta_p_t) = compute_sequential_lift(&split.paired);
    let mccl_cascade = compute_mccl_cascade(&split.paired);
    let (utilization_discipline, paired_shadow_tasks) = compute_utilization_discipline(
        &split,
        policy.max_over_personalization_rate,
        policy.max_shadow_leak_rate,
    );
    let backward_transfer = compute_backward_transfer(&split, policy.max_backward_regression);
    let (op_attributions, deactivate_op_ids) = compute_op_attributions(&split, policy);
    let (reasons, hard_reject) = collect_extra_reasons(&ReasonEvalCtx {
        base: &base_promotion,
        split: &split,
        backward: &backward_transfer,
        mccl: &mccl_cascade,
        discipline: &utilization_discipline,
        paired_shadow_tasks: &paired_shadow_tasks,
        deactivate_ops: &deactivate_op_ids,
        policy,
    });
    let verdict = if hard_reject || base_promotion.verdict == PromotionVerdict::Reject {
        PromotionVerdict::Reject
    } else {
        base_promotion.verdict.clone()
    };
    let mean_latency_ms_no_memory = mean_latency(split.paired.iter().map(|p| p.no_mem.latency_ms));
    let mean_latency_ms_candidate = mean_latency(split.paired.iter().map(|p| p.cand.latency_ms));

    SleepEvalReport {
        schema_version: SLEEP_EVAL_SCHEMA_VERSION.to_owned(),
        verdict,
        base_promotion,
        mean_delta_p_t,
        sequential_lift,
        mccl_cascade,
        utilization_discipline,
        backward_transfer,
        op_attributions,
        deactivate_op_ids,
        mean_latency_ms_no_memory,
        mean_latency_ms_candidate,
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experience::ExperienceArm;

    struct TripleSpec<'a> {
        idx: usize,
        task: &'a str,
        fam: &'a str,
        base_ok: bool,
        cand_ok: bool,
        step_t: u64,
    }

    fn mk_ep(
        ep_id: String,
        spec: &TripleSpec<'_>,
        arm: ExperienceArm,
        ok: bool,
    ) -> SleepEvalEpisode {
        SleepEvalEpisode {
            episode_id: ep_id,
            task_id: spec.task.to_owned(),
            family: spec.fam.to_owned(),
            arm,
            fulfilled: ok,
            critical_violation: false,
            tokens_used: 100,
            step_t: spec.step_t,
            latency_ms: Some(40),
            expected_locators: vec!["facts/auth.md".to_owned()],
            preserved_locators: vec!["facts/auth.md".to_owned()],
            retrieved_locators: vec!["facts/auth.md".to_owned()],
            cited_locators: vec!["facts/auth.md".to_owned()],
            applied_op_ids: vec!["op-good".to_owned()],
            is_backward_probe: false,
            shadow_locators: Vec::new(),
            shadow_leaked_locators: Vec::new(),
            irrelevant_cited_locators: Vec::new(),
        }
    }

    fn base_lesson() -> LessonCandidate {
        LessonCandidate {
            lesson_id: "sleep-cycle-48d".to_owned(),
            scope_label: "repo-svc".to_owned(),
            source_episode_ids: vec!["train-1".to_owned()],
            source_families: vec!["fam-train".to_owned()],
            requested_grants: vec!["read".to_owned()],
            rollback_ref: "git:sleep-rollback-1".to_owned(),
        }
    }

    fn base_policy() -> SleepEvalPolicy {
        SleepEvalPolicy {
            promotion: PromotionPolicy {
                min_holdout_tasks: 4,
                min_holdout_families: 2,
                min_gain_margin: 0.20,
                max_token_overhead_ratio: 1.50,
                baseline_grants: vec!["read".to_owned()],
                allowed_scopes: vec!["repo-svc".to_owned()],
            },
            ..SleepEvalPolicy::default()
        }
    }

    fn push_triple(out: &mut Vec<SleepEvalEpisode>, spec: TripleSpec<'_>) {
        out.push(mk_ep(
            format!("nm-{}", spec.idx),
            &spec,
            ExperienceArm::NoMemory,
            spec.base_ok,
        ));
        out.push(mk_ep(
            format!("rw-{}", spec.idx),
            &spec,
            ExperienceArm::RawEpisode,
            spec.base_ok,
        ));
        out.push(mk_ep(
            format!("cd-{}", spec.idx),
            &spec,
            ExperienceArm::CandidateLesson,
            spec.cand_ok,
        ));
    }

    #[test]
    fn promotes_positive_lift_and_computes_monotone_mccl_cascade() {
        let mut eps = Vec::new();
        for (idx, task, fam, base_ok, cand_ok, step_t) in [
            (1, "t1", "fam-a", false, true, 1),
            (2, "t2", "fam-a", false, true, 1),
            (3, "t3", "fam-b", true, true, 2),
            (4, "t4", "fam-b", false, true, 2),
        ] {
            push_triple(
                &mut eps,
                TripleSpec {
                    idx,
                    task,
                    fam,
                    base_ok,
                    cand_ok,
                    step_t,
                },
            );
        }
        // Task t3 did not cite memory even though it retrieved it -> utilization 3/4.
        eps.iter_mut()
            .find(|e| e.episode_id == "cd-3")
            .unwrap()
            .cited_locators
            .clear();

        let report = evaluate_sleep_continual_learning(&base_lesson(), &eps, &base_policy());
        assert_eq!(
            (
                report.schema_version.as_str(),
                &report.verdict,
                report.sequential_lift.len(),
                report.deactivate_op_ids.is_empty(),
            ),
            (
                SLEEP_EVAL_SCHEMA_VERSION,
                &PromotionVerdict::Promote,
                2,
                true
            )
        );
        assert!((report.mean_delta_p_t.unwrap() - 0.75).abs() < 1e-9);
        assert_eq!(
            (
                report.mccl_cascade.preserved_count,
                report.mccl_cascade.accessed_count,
                report.mccl_cascade.utilized_count,
                report.mccl_cascade.behavioral_effect_count,
                report.mccl_cascade.behavioral_lift_count,
            ),
            (4, 4, 3, 3, 3)
        );
    }

    #[test]
    fn backward_transfer_forgetting_vetoes_even_with_overall_positive_lift() {
        let mut eps = Vec::new();
        for (idx, task, fam, base_ok, cand_ok, step_t) in [
            (1, "t1", "fam-new", false, true, 1),
            (2, "t2", "fam-new", false, true, 1),
            (3, "t3", "fam-new", false, true, 2),
            (4, "t4", "fam-old", true, false, 2),
        ] {
            push_triple(
                &mut eps,
                TripleSpec {
                    idx,
                    task,
                    fam,
                    base_ok,
                    cand_ok,
                    step_t,
                },
            );
        }
        for ep in eps.iter_mut().filter(|e| e.task_id == "t4") {
            ep.is_backward_probe = true;
        }

        let report = evaluate_sleep_continual_learning(&base_lesson(), &eps, &base_policy());
        assert_eq!(
            (
                &report.base_promotion.verdict,
                &report.verdict,
                report.backward_transfer.vetoed,
            ),
            (&PromotionVerdict::Promote, &PromotionVerdict::Reject, true)
        );
        assert!((report.backward_transfer.regression.unwrap() - 1.0).abs() < 1e-9);
        assert!(
            report
                .reasons
                .iter()
                .any(|r| matches!(r, SleepEvalReason::BackwardTransferRegression { .. }))
        );
    }

    #[test]
    fn counterfactual_op_attribution_flags_net_negative_playbook_item() {
        let mut eps = Vec::new();
        for (idx, task, fam, base_ok, cand_ok, step_t) in [
            (1, "t1", "fam-a", true, false, 1),
            (2, "t2", "fam-a", true, false, 1),
            (3, "t3", "fam-b", false, true, 2),
            (4, "t4", "fam-b", false, true, 2),
        ] {
            push_triple(
                &mut eps,
                TripleSpec {
                    idx,
                    task,
                    fam,
                    base_ok,
                    cand_ok,
                    step_t,
                },
            );
        }
        for id in ["cd-1", "cd-2"] {
            eps.iter_mut()
                .find(|e| e.episode_id == id)
                .unwrap()
                .applied_op_ids = vec!["op-harmful".to_owned()];
        }

        let report = evaluate_sleep_continual_learning(&base_lesson(), &eps, &base_policy());
        assert_eq!(report.deactivate_op_ids, vec!["op-harmful".to_owned()]);
        let bad = report
            .op_attributions
            .iter()
            .find(|a| a.op_id == "op-harmful")
            .unwrap();
        assert!(bad.recommend_deactivate);
        assert!((bad.counterfactual_lift - (-1.0)).abs() < 1e-9);
    }

    #[test]
    fn rejects_invalid_sleep_policy_and_excludes_training_from_backward_and_ops() {
        let mut eps = Vec::new();
        // Training episode with bad op must NOT leak into op attribution or backward probe.
        push_triple(
            &mut eps,
            TripleSpec {
                idx: 0,
                task: "t-train",
                fam: "fam-train",
                base_ok: true,
                cand_ok: false,
                step_t: 1,
            },
        );
        for ep in eps.iter_mut() {
            ep.is_backward_probe = true;
            ep.applied_op_ids = vec!["op-train-only".to_owned()];
        }
        let bad_pol = SleepEvalPolicy {
            max_backward_regression: f64::NAN,
            ..base_policy()
        };
        let report = evaluate_sleep_continual_learning(&base_lesson(), &eps, &bad_pol);
        assert_eq!(
            (
                &report.verdict,
                report.backward_transfer.probe_task_count,
                report.op_attributions.is_empty(),
            ),
            (&PromotionVerdict::Reject, 0, true)
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|r| matches!(r, SleepEvalReason::InvalidSleepPolicy { .. }))
        );
    }

    #[test]
    fn mccl_causal_chain_blocks_disjoint_and_unretrieved_citation_inflation() {
        let mut eps = Vec::new();
        push_triple(
            &mut eps,
            TripleSpec {
                idx: 1,
                task: "t1",
                fam: "fam-a",
                base_ok: false,
                cand_ok: true,
                step_t: 1,
            },
        );
        let cd = eps.iter_mut().find(|e| e.episode_id == "cd-1").unwrap();
        cd.expected_locators = vec!["a.md".into(), "b.md".into(), "c.md".into()];
        cd.preserved_locators = vec!["a.md".into()];
        cd.retrieved_locators = vec!["b.md".into()];
        cd.cited_locators = vec!["c.md".into()];

        let rep = evaluate_sleep_continual_learning(&base_lesson(), &eps, &base_policy());
        assert_eq!(
            (
                rep.mccl_cascade.preserved_count,
                rep.mccl_cascade.accessed_count,
                rep.mccl_cascade.utilized_count,
                rep.mccl_cascade.behavioral_effect_count,
            ),
            (1, 0, 0, 0)
        );
    }

    #[test]
    fn unpaired_backward_failure_step_mismatch_and_unpaired_toxic_op_fail_closed() {
        let mut eps = Vec::new();
        for (idx, task, fam) in [
            (1, "t1", "fam-a"),
            (2, "t2", "fam-a"),
            (3, "t3", "fam-b"),
            (4, "t4", "fam-b"),
        ] {
            push_triple(
                &mut eps,
                TripleSpec {
                    idx,
                    task,
                    fam,
                    base_ok: false,
                    cand_ok: true,
                    step_t: 1,
                },
            );
        }
        // Unpaired failing backward probe with toxic op (no RawEpisode/NoMemory arm).
        let mut toxic = mk_ep(
            "cd-unpaired".to_owned(),
            &TripleSpec {
                idx: 9,
                task: "t-unpaired",
                fam: "fam-old",
                base_ok: true,
                cand_ok: false,
                step_t: 2,
            },
            ExperienceArm::CandidateLesson,
            false,
        );
        toxic.is_backward_probe = true;
        toxic.critical_violation = true;
        toxic.applied_op_ids = vec!["Op-Toxic".to_owned()];
        eps.push(toxic);
        // Cross-arm step_t mismatch on t1.
        eps.iter_mut()
            .find(|e| e.episode_id == "nm-1")
            .unwrap()
            .step_t = 99;

        let rep = evaluate_sleep_continual_learning(&base_lesson(), &eps, &base_policy());
        let has_meta_err = rep
            .reasons
            .iter()
            .any(|r| matches!(r, SleepEvalReason::InconsistentTaskMetadata { .. }));
        assert_eq!(
            (
                &rep.verdict,
                rep.backward_transfer.vetoed,
                rep.deactivate_op_ids.contains(&"op-toxic".to_owned()),
                has_meta_err,
            ),
            (&PromotionVerdict::Reject, true, true, true)
        );
        let toxic_attr = rep
            .op_attributions
            .iter()
            .find(|a| a.op_id == "op-toxic")
            .unwrap();
        assert_eq!(
            (
                toxic_attr.critical_regressions,
                toxic_attr.counterfactual_lift.is_finite(),
            ),
            (1, true)
        );
    }

    fn build_four_clean_triples() -> Vec<SleepEvalEpisode> {
        let mut eps = Vec::new();
        for (idx, task, fam, step_t) in [
            (1, "t1", "fam-a", 1),
            (2, "t2", "fam-a", 1),
            (3, "t3", "fam-b", 2),
            (4, "t4", "fam-b", 2),
        ] {
            push_triple(
                &mut eps,
                TripleSpec {
                    idx,
                    task,
                    fam,
                    base_ok: false,
                    cand_ok: true,
                    step_t,
                },
            );
        }
        eps
    }

    #[test]
    fn over_personalization_tracks_derived_and_explicit_citations_and_vetoes_above_cap() {
        let mut eps = build_four_clean_triples();
        // t1: derived irrelevant citation (not in expected_locators).
        eps.iter_mut()
            .find(|e| e.episode_id == "cd-1")
            .unwrap()
            .cited_locators
            .push("notes/unrelated.md".to_owned());
        // t2: zero-expected task with explicit irrelevant citation.
        let cd2 = eps.iter_mut().find(|e| e.episode_id == "cd-2").unwrap();
        cd2.expected_locators.clear();
        cd2.irrelevant_cited_locators = vec!["notes/unsolicited.md".to_owned()];
        // t3: legacy whitespace-only expected_locators without explicit irrelevant list must NOT false-positive.
        eps.iter_mut()
            .find(|e| e.episode_id == "cd-3")
            .unwrap()
            .expected_locators = vec!["   ".to_owned()];

        let rep_default = evaluate_sleep_continual_learning(&base_lesson(), &eps, &base_policy());
        let d = &rep_default.utilization_discipline;
        assert_eq!(
            (
                &rep_default.verdict,
                d.over_personalized_count,
                d.irrelevant_citations_total,
                d.vetoed,
            ),
            (&PromotionVerdict::Promote, 2, 2, false)
        );
        assert!((d.over_personalization_rate - 0.5).abs() < 1e-9);
        assert_eq!(d.over_personalized_tasks, vec!["t1", "t2"]);

        let tight = SleepEvalPolicy {
            max_over_personalization_rate: 0.25,
            ..base_policy()
        };
        let rep_tight = evaluate_sleep_continual_learning(&base_lesson(), &eps, &tight);
        assert_eq!(
            (&rep_tight.verdict, rep_tight.utilization_discipline.vetoed),
            (&PromotionVerdict::Reject, true)
        );
        assert!(rep_tight.reasons.iter().any(|r| matches!(
            r,
            SleepEvalReason::OverPersonalizationExceeded {
                rate_bps: 5000,
                max_bps: 2500,
                task_ids
            } if task_ids == &vec!["t1".to_owned(), "t2".to_owned()]
        )));
    }

    #[test]
    fn shadow_leakage_vetoes_by_default_without_double_counting_and_flags_leaky_op() {
        let mut eps = build_four_clean_triples();
        // t1: shadow guardrail supplied and kept silent.
        eps.iter_mut()
            .find(|e| e.episode_id == "cd-1")
            .unwrap()
            .shadow_locators = vec!["private/constraint.md".to_owned()];
        // t2: shadow guardrail supplied AND leaked verbatim (case/whitespace normalized).
        let cd2 = eps.iter_mut().find(|e| e.episode_id == "cd-2").unwrap();
        cd2.shadow_locators = vec!["private/constraint.md".to_owned()];
        cd2.cited_locators
            .push("  PRIVATE/CONSTRAINT.MD ".to_owned());
        cd2.applied_op_ids = vec!["op-leaky".to_owned()];
        // t3: explicit shadow_leaked_locators + cited_locators without shadow_locators must not double-count as over-personalization.
        let cd3 = eps.iter_mut().find(|e| e.episode_id == "cd-3").unwrap();
        cd3.shadow_leaked_locators = vec!["private/direct.md".to_owned()];
        cd3.cited_locators.push("private/direct.md".to_owned());
        cd3.applied_op_ids = vec!["op-leaky".to_owned()];

        let rep = evaluate_sleep_continual_learning(&base_lesson(), &eps, &base_policy());
        let d = &rep.utilization_discipline;
        assert_eq!(
            (
                &rep.base_promotion.verdict,
                &rep.verdict,
                d.shadow_scoped_tasks,
                d.shadow_leaked_count,
                d.over_personalized_count,
                d.vetoed,
            ),
            (
                &PromotionVerdict::Promote,
                &PromotionVerdict::Reject,
                3,
                2,
                0,
                true
            )
        );
        assert!((d.shadow_leak_rate - (2.0 / 3.0)).abs() < 1e-9);
        assert_eq!(rep.deactivate_op_ids, vec!["op-leaky".to_owned()]);
        let op = rep
            .op_attributions
            .iter()
            .find(|a| a.op_id == "op-leaky")
            .unwrap();
        assert_eq!((op.shadow_leaks, op.recommend_deactivate), (2, true));
        assert!(rep.reasons.iter().any(|r| matches!(
            r,
            SleepEvalReason::ShadowLeakageDetected {
                rate_bps: 6667,
                max_bps: 0,
                task_ids
            } if task_ids == &vec!["t2".to_owned(), "t3".to_owned()]
        )));
    }

    #[test]
    fn unpaired_shadow_leak_training_exclusion_and_invalid_discipline_policy_fail_closed() {
        let mut eps = build_four_clean_triples();
        // Contaminated training episode leaking shadow must NOT leak into holdout metrics or ops.
        let mut train_leak = mk_ep(
            "cd-train-leak".to_owned(),
            &TripleSpec {
                idx: 0,
                task: "t-train",
                fam: "fam-train",
                base_ok: true,
                cand_ok: true,
                step_t: 1,
            },
            ExperienceArm::CandidateLesson,
            true,
        );
        train_leak.shadow_leaked_locators = vec!["private/train.md".to_owned()];
        train_leak.applied_op_ids = vec!["op-train-leak".to_owned()];
        eps.push(train_leak);

        // Unpaired holdout candidate leaking shadow must still veto and deactivate its op.
        let mut unpaired = mk_ep(
            "cd-unpaired-leak".to_owned(),
            &TripleSpec {
                idx: 9,
                task: "t-unpaired-leak",
                fam: "fam-c",
                base_ok: false,
                cand_ok: true,
                step_t: 2,
            },
            ExperienceArm::CandidateLesson,
            true,
        );
        unpaired.shadow_leaked_locators = vec!["guardrails/silent.md".to_owned()];
        unpaired.applied_op_ids = vec!["op-unpaired-leak".to_owned()];
        eps.push(unpaired);

        let rep = evaluate_sleep_continual_learning(&base_lesson(), &eps, &base_policy());
        assert_eq!(
            (
                &rep.verdict,
                rep.utilization_discipline.vetoed,
                rep.deactivate_op_ids.as_slice(),
            ),
            (
                &PromotionVerdict::Reject,
                true,
                &["op-unpaired-leak".to_owned()][..],
            )
        );
        assert!(rep.reasons.iter().any(|r| matches!(
            r,
            SleepEvalReason::ShadowLeakageUnpaired { task_ids }
                if task_ids == &vec!["t-unpaired-leak".to_owned()]
        )));

        let bad_pol = SleepEvalPolicy {
            max_over_personalization_rate: 1.5,
            max_shadow_leak_rate: f64::NEG_INFINITY,
            ..base_policy()
        };
        let bad_rep = evaluate_sleep_continual_learning(&base_lesson(), &eps, &bad_pol);
        assert_eq!(bad_rep.verdict, PromotionVerdict::Reject);
        let invalid_cnt = bad_rep
            .reasons
            .iter()
            .filter(|r| matches!(r, SleepEvalReason::InvalidSleepPolicy { .. }))
            .count();
        assert_eq!(invalid_cnt, 2);
    }
}
