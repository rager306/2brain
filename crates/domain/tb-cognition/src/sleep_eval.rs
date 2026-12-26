//! Pure-domain Continual-Learning Sleep Evaluation (`ADR-0015` / `spec/04` C7, 0 I/O, Miri-clean).
//!
//! Extends [`crate::experience::evaluate_experience_promotion`] (Rules #20 & #37 — zero duplicated
//! G5 promotion math) with:
//! - Strict superset [`SleepEvalEpisode`] projecting losslessly to [`EpisodeObservation`]
//! - Sequential stateful-vs-reset lift curve (`ΔP_t` grouped by monotone `step_t`)
//! - 4-gate MCCL retention cascade (`Preservation -> Access -> Utilization -> BehavioralEffect`)
//! - Backward-transfer forgetting veto (`max_backward_regression = 0.02`, critical `= 0`)
//! - Counterfactual `applied_op_id` attribution flagging net-negative ops for `DeactivateItem`

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::experience::{
    EpisodeObservation, ExperienceArm, LessonCandidate, PromotionEvaluation, PromotionPolicy,
    PromotionReason, PromotionVerdict, evaluate_experience_promotion,
};
use crate::sleep_eval_holdout::{HoldoutSplit, PairedHoldoutTask, clean_success, normalized_ops};

/// Canonical JSON schema version for [`SleepEvalReport`].
pub const SLEEP_EVAL_SCHEMA_VERSION: &str = "2brain.sleep-eval/v1";
/// Default maximum tolerated backward-transfer accuracy drop (`2%`, `spec/04` §6).
pub const DEFAULT_MAX_BACKWARD_REGRESSION: f64 = 0.02;
/// Default minimum active holdout tasks before attributing a net-negative `applied_op_id`.
pub const DEFAULT_MIN_COUNTERFACTUAL_SAMPLES: usize = 2;

const fn default_max_backward_regression() -> f64 {
    DEFAULT_MAX_BACKWARD_REGRESSION
}

const fn default_min_counterfactual_samples() -> usize {
    DEFAULT_MIN_COUNTERFACTUAL_SAMPLES
}

/// One continual-learning evaluation episode — strict superset of [`EpisodeObservation`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SleepEvalEpisode {
    pub episode_id: String,
    pub task_id: String,
    pub family: String,
    pub arm: ExperienceArm,
    pub fulfilled: bool,
    pub critical_violation: bool,
    pub tokens_used: u64,
    /// Monotone sequence index `t` for stateful-vs-reset lift (`ΔP_t`).
    #[serde(default)]
    pub step_t: u64,
    /// Optional wall-clock latency in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// Ground-truth memory locators relevant to this task (for MCCL retention cascade).
    #[serde(default)]
    pub expected_locators: Vec<String>,
    /// Memory locators present in `.2brain/memory/` at step `t` (defaults to retrieved union cited).
    #[serde(default)]
    pub preserved_locators: Vec<String>,
    /// Memory locators retrieved into agent context during this episode.
    #[serde(default)]
    pub retrieved_locators: Vec<String>,
    /// Memory locators actually cited/utilized in the episode's reasoning or output.
    #[serde(default)]
    pub cited_locators: Vec<String>,
    /// Sleep delta `op_id`s / playbook items active during this episode.
    #[serde(default)]
    pub applied_op_ids: Vec<String>,
    /// Marks episodes probing retention of previously mastered tasks (backward-transfer veto).
    #[serde(default)]
    pub is_backward_probe: bool,
}

impl SleepEvalEpisode {
    /// Lossless projection into the base [`EpisodeObservation`] contract (`ADR-0015` Amendment #7).
    #[must_use]
    pub fn to_episode_observation(&self) -> EpisodeObservation {
        EpisodeObservation {
            episode_id: self.episode_id.clone(),
            task_id: self.task_id.clone(),
            family: self.family.clone(),
            arm: self.arm,
            fulfilled: self.fulfilled,
            critical_violation: self.critical_violation,
            tokens_used: self.tokens_used,
        }
    }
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
    pub recommend_deactivate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deactivate_reason: Option<String>,
}

/// Machine-readable continual-learning evaluation reasons layered over [`PromotionReason`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum SleepEvalReason {
    InvalidSleepPolicy { detail: String },
    InconsistentTaskMetadata { detail: String },
    BasePromotionFailed { reasons: Vec<PromotionReason> },
    BackwardTransferRegression { regression_bps: i64, max_bps: i64 },
    BackwardCriticalRegression { task_ids: Vec<String> },
    BackwardUnpairedFailure { task_ids: Vec<String> },
    McclUtilizationBelowFloor { rate_bps: i64, min_bps: i64 },
    NegativeOpAttribution { op_ids: Vec<String> },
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
    pub backward_transfer: BackwardTransferReport,
    pub op_attributions: Vec<OpAttribution>,
    pub deactivate_op_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_latency_ms_no_memory: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_latency_ms_candidate: Option<f64>,
    pub reasons: Vec<SleepEvalReason>,
}

fn norm_locator(raw: &str) -> Option<String> {
    let t = raw.trim().to_ascii_lowercase();
    (!t.is_empty()).then_some(t)
}

fn locator_set(raws: &[String]) -> BTreeSet<String> {
    raws.iter().filter_map(|s| norm_locator(s)).collect()
}

fn validate_sleep_policy(policy: &SleepEvalPolicy) -> Vec<SleepEvalReason> {
    let mut errs = Vec::new();
    if !policy.max_backward_regression.is_finite()
        || !(0.0..=1.0).contains(&policy.max_backward_regression)
    {
        errs.push(SleepEvalReason::InvalidSleepPolicy {
            detail: "max_backward_regression must be finite in [0.0, 1.0]".to_owned(),
        });
    }
    if !policy.min_mccl_utilization_rate.is_finite()
        || !(0.0..=1.0).contains(&policy.min_mccl_utilization_rate)
    {
        errs.push(SleepEvalReason::InvalidSleepPolicy {
            detail: "min_mccl_utilization_rate must be finite in [0.0, 1.0]".to_owned(),
        });
    }
    if !policy.deactivation_margin.is_finite() || !(0.0..=1.0).contains(&policy.deactivation_margin)
    {
        errs.push(SleepEvalReason::InvalidSleepPolicy {
            detail: "deactivation_margin must be finite in [0.0, 1.0]".to_owned(),
        });
    }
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

type OpTallies = BTreeMap<String, (usize, usize, usize, usize)>;

fn tally_op_stats(split: &HoldoutSplit<'_>) -> OpTallies {
    let mut stats: OpTallies = BTreeMap::new();
    for item in &split.paired {
        let c_ok = usize::from(clean_success(item.cand));
        let n_ok = usize::from(clean_success(item.no_mem));
        let c_reg = usize::from(is_new_critical_regression(item));
        for op_id in normalized_ops(item.cand) {
            let entry = stats.entry(op_id).or_insert((0, 0, 0, 0));
            entry.0 += 1;
            entry.1 += c_ok;
            entry.2 += n_ok;
            entry.3 += c_reg;
        }
    }
    for (op_id, tasks) in &split.unpaired_crit_ops {
        let entry = stats.entry(op_id.clone()).or_insert((0, 0, 0, 0));
        entry.3 += tasks.len();
    }
    stats
}

fn build_op_attribution(
    op_id: String,
    counts: (usize, usize, usize, usize),
    policy: &SleepEvalPolicy,
) -> OpAttribution {
    let (tasks, c_ok, n_ok, crit_regs) = counts;
    let (cand_r, nm_r, lift) = if tasks > 0 {
        let nf = tasks as f64;
        let cr = c_ok as f64 / nf;
        let nr = n_ok as f64 / nf;
        (cr, nr, cr - nr)
    } else {
        (0.0, 0.0, 0.0)
    };
    let valid_margin =
        policy.deactivation_margin.is_finite() && (0.0..=1.0).contains(&policy.deactivation_margin);
    let neg_lift = policy.min_counterfactual_samples >= 1
        && valid_margin
        && tasks >= policy.min_counterfactual_samples
        && lift < -policy.deactivation_margin - 1e-12;
    let reason = if crit_regs > 0 {
        Some(format!(
            "op '{op_id}' associated with {crit_regs} held-out critical regression(s)"
        ))
    } else if neg_lift {
        Some(format!(
            "op '{op_id}' had net-negative counterfactual lift ({lift:+.3}) across {tasks} holdout task(s)"
        ))
    } else {
        None
    };
    OpAttribution {
        op_id,
        active_tasks: tasks,
        candidate_success_rate: cand_r,
        no_memory_success_rate: nm_r,
        counterfactual_lift: lift,
        critical_regressions: crit_regs,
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
    let backward_transfer = compute_backward_transfer(&split, policy.max_backward_regression);
    let (op_attributions, deactivate_op_ids) = compute_op_attributions(&split, policy);
    let (reasons, hard_reject) = collect_extra_reasons(&ReasonEvalCtx {
        base: &base_promotion,
        split: &split,
        backward: &backward_transfer,
        mccl: &mccl_cascade,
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
}
