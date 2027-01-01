//! 4th-axis memory utilization discipline audit for `2brain.sleep-eval/v1`
//! (over-personalization / unsolicited citations and verbatim shadow-guardrail leakage).
//!
//! Pure-domain, 0 I/O, Miri-clean.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::sleep_eval_holdout::{
    HoldoutSplit, SleepEvalReason, effective_irrelevant_citations, effective_shadow_leaks,
    locator_set,
};

/// 4th-axis memory utilization discipline audit: over-personalization (unsolicited/irrelevant
/// citations) and shadow-leakage (verbatim citation of silent guardrail notes).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UtilizationDisciplineReport {
    pub total_candidate_tasks: usize,
    pub over_personalized_count: usize,
    pub over_personalization_rate: f64,
    pub irrelevant_citations_total: usize,
    pub shadow_scoped_tasks: usize,
    pub shadow_leaked_count: usize,
    pub shadow_leak_rate: f64,
    pub shadow_leaks_total: usize,
    pub over_personalized_tasks: Vec<String>,
    pub shadow_leaked_tasks: Vec<String>,
    pub vetoed: bool,
}

#[derive(Default)]
struct DisciplineTallies {
    over_cnt: usize,
    irr_total: usize,
    shadow_scoped: usize,
    shadow_cnt: usize,
    shadow_total: usize,
    over_tasks: BTreeSet<String>,
    paired_shadow_tasks: BTreeSet<String>,
}

fn ratio_or_zero(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        num as f64 / den as f64
    }
}

pub(crate) fn is_valid_unit_ratio(val: f64) -> bool {
    val.is_finite() && (0.0..=1.0).contains(&val)
}

fn exceeds_unit_cap(count: usize, rate: f64, max_rate: f64) -> bool {
    count > 0 && is_valid_unit_ratio(max_rate) && rate > max_rate + 1e-12
}

fn vetoes_unit_cap(count: usize, rate: f64, max_rate: f64) -> bool {
    count > 0 && (!is_valid_unit_ratio(max_rate) || rate > max_rate + 1e-12)
}

fn tally_paired_discipline(split: &HoldoutSplit<'_>) -> DisciplineTallies {
    let mut acc = DisciplineTallies::default();
    for item in &split.paired {
        let irrelevant = effective_irrelevant_citations(item.cand);
        if !irrelevant.is_empty() {
            acc.over_cnt += 1;
            acc.irr_total = acc.irr_total.saturating_add(irrelevant.len());
            acc.over_tasks.insert(item.task_id.to_owned());
        }
        let leaks = effective_shadow_leaks(item.cand);
        let scoped = !locator_set(&item.cand.shadow_locators).is_empty() || !leaks.is_empty();
        if scoped {
            acc.shadow_scoped += 1;
        }
        if !leaks.is_empty() {
            acc.shadow_cnt += 1;
            acc.shadow_total = acc.shadow_total.saturating_add(leaks.len());
            acc.paired_shadow_tasks.insert(item.task_id.to_owned());
        }
    }
    acc
}

pub(crate) fn compute_utilization_discipline(
    split: &HoldoutSplit<'_>,
    max_over_rate: f64,
    max_shadow_rate: f64,
) -> (UtilizationDisciplineReport, Vec<String>) {
    let total = split.paired.len();
    let acc = tally_paired_discipline(split);
    let over_rate = ratio_or_zero(acc.over_cnt, total);
    let shadow_rate = ratio_or_zero(acc.shadow_cnt, acc.shadow_scoped);
    let over_veto = vetoes_unit_cap(total, over_rate, max_over_rate);
    let shadow_veto = !split.unpaired_shadow_leak_tasks.is_empty()
        || vetoes_unit_cap(acc.shadow_scoped, shadow_rate, max_shadow_rate);
    let paired_shadow_tasks: Vec<String> = acc.paired_shadow_tasks.iter().cloned().collect();
    let mut all_shadow_tasks = acc.paired_shadow_tasks;
    all_shadow_tasks.extend(split.unpaired_shadow_leak_tasks.iter().cloned());
    let report = UtilizationDisciplineReport {
        total_candidate_tasks: total,
        over_personalized_count: acc.over_cnt,
        over_personalization_rate: over_rate,
        irrelevant_citations_total: acc.irr_total,
        shadow_scoped_tasks: acc.shadow_scoped,
        shadow_leaked_count: acc.shadow_cnt,
        shadow_leak_rate: shadow_rate,
        shadow_leaks_total: acc.shadow_total,
        over_personalized_tasks: acc.over_tasks.into_iter().collect(),
        shadow_leaked_tasks: all_shadow_tasks.into_iter().collect(),
        vetoed: over_veto || shadow_veto,
    };
    (report, paired_shadow_tasks)
}

pub(crate) fn push_discipline_reasons(
    report: &UtilizationDisciplineReport,
    shadow_tasks: (&[String], &BTreeSet<String>),
    caps: (f64, f64),
    reasons: &mut Vec<SleepEvalReason>,
) -> bool {
    let (paired_shadow_tasks, unpaired_shadow_tasks) = shadow_tasks;
    let (max_over, max_shadow) = caps;
    let mut rejected = false;
    if exceeds_unit_cap(
        report.total_candidate_tasks,
        report.over_personalization_rate,
        max_over,
    ) {
        rejected = true;
        reasons.push(SleepEvalReason::OverPersonalizationExceeded {
            rate_bps: crate::experience::ratio_to_bps(report.over_personalization_rate),
            max_bps: crate::experience::ratio_to_bps(max_over),
            task_ids: report.over_personalized_tasks.clone(),
        });
    }
    if exceeds_unit_cap(
        report.shadow_scoped_tasks,
        report.shadow_leak_rate,
        max_shadow,
    ) {
        rejected = true;
        reasons.push(SleepEvalReason::ShadowLeakageDetected {
            rate_bps: crate::experience::ratio_to_bps(report.shadow_leak_rate),
            max_bps: crate::experience::ratio_to_bps(max_shadow),
            task_ids: paired_shadow_tasks.to_vec(),
        });
    }
    if !unpaired_shadow_tasks.is_empty() {
        rejected = true;
        reasons.push(SleepEvalReason::ShadowLeakageUnpaired {
            task_ids: unpaired_shadow_tasks.iter().cloned().collect(),
        });
    }
    rejected
}
