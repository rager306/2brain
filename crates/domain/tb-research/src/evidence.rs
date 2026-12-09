//! Canonical two-sided log-space `EvidenceTree` e-process evaluator and conflict detector
//! (`0` I/O, Miri-clean, deterministic across parallel arrival orders).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use tb_cognition::{
    AtomStatus, CriterionAssessment, CriterionFragment, SufficiencyVerdict, evaluate_criterion,
};

use crate::retree::ReTreeNode;
use crate::spec::{LocalRecallWitness, ResearchCriterion, ResearchError};

/// Overall sufficiency verdict produced by Phase 4 `EvidenceTree` evaluation.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceVerdict {
    LocalSufficient,
    Sufficient,
    Conflicted,
    Unknown,
    Insufficient,
}

/// Unresolved conflict preserved side-by-side in both JSON and Markdown synthesis.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EvidenceConflict {
    pub criterion_id: String,
    pub supporting_sources: Vec<String>,
    pub refuting_sources: Vec<String>,
    pub summary: String,
}

/// Per-criterion deterministic assessment result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CriterionCheckOutcome {
    pub criterion_id: String,
    pub title: String,
    pub assessment: CriterionAssessment,
}

/// Anytime-valid two-sided log-space e-process state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EProcessState {
    pub alpha: f64,
    pub threshold_ln: f64,
    pub ln_e_support: f64,
    pub ln_e_refute: f64,
    pub observations_total: usize,
    pub observations_deduplicated: usize,
    pub duplicate_skips: usize,
    pub support_crossed: bool,
    pub refute_crossed: bool,
}

/// Complete Phase 4 evidence evaluation report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvidenceEvaluation {
    pub verdict: EvidenceVerdict,
    pub e_process: EProcessState,
    pub criteria: Vec<CriterionCheckOutcome>,
    pub conflicts: Vec<EvidenceConflict>,
    pub incomplete_branches: usize,
    pub any_truncated: bool,
    pub stopped_reason: String,
}

/// Canonicalize `-0.0` to `+0.0`, reject non-finite values fail-closed, and quantize to `1e-9`
/// so transcendental `f64::ln()` stays bit-identical across OS `libm` and Miri perturbations.
fn canonical_finite(val: f64, label: &str) -> Result<f64, ResearchError> {
    if !val.is_finite() {
        return Err(ResearchError::InvalidEvidence(format!(
            "non-finite e-process value for {label}"
        )));
    }
    let rounded = (val * 1_000_000_000.0).round() / 1_000_000_000.0;
    Ok(if rounded == 0.0 { 0.0 } else { rounded })
}

/// Sort `ReTreeNode`s canonically and deduplicate by BOTH `(canonical_url, content_sha256)`
/// AND `content_sha256` alone so mirrored copies across branches never inflate e-values.
#[must_use]
pub fn deduplicate_canonical_nodes(nodes: &[ReTreeNode]) -> (Vec<ReTreeNode>, usize) {
    let mut sorted = nodes.to_vec();
    sorted.sort_by(|a, b| {
        a.phase
            .cmp(&b.phase)
            .then_with(|| a.branch_id.cmp(&b.branch_id))
            .then_with(|| a.step_seq.cmp(&b.step_seq))
            .then_with(|| a.content_sha256.cmp(&b.content_sha256))
            .then_with(|| a.canonical_url.cmp(&b.canonical_url))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.truncated.cmp(&b.truncated))
            .then_with(|| a.node_id.cmp(&b.node_id))
    });
    let mut seen_pair = BTreeSet::new();
    let mut seen_sha = BTreeSet::new();
    let mut unique = Vec::with_capacity(sorted.len());
    let mut skips = 0usize;
    for node in sorted {
        let pair_key = (node.canonical_url.clone(), node.content_sha256.clone());
        let new_pair = seen_pair.insert(pair_key);
        let new_sha = seen_sha.insert(node.content_sha256.clone());
        if new_pair && new_sha {
            unique.push(node);
        } else {
            skips += 1;
        }
    }
    (unique, skips)
}

/// Evaluate local recall alone to check if Phase 1 short-circuits external fan-out.
pub fn evaluate_local_criteria(
    criteria: &[ResearchCriterion],
    witness: &LocalRecallWitness,
) -> Result<(Vec<CriterionCheckOutcome>, bool), ResearchError> {
    let frags: Vec<CriterionFragment<'_>> = witness
        .local_notes
        .iter()
        .map(|n| CriterionFragment {
            repo: &n.locator.repo,
            path: &n.locator.path,
            sha256: &n.sha256,
            text: &n.text,
        })
        .collect();
    let outcomes = evaluate_all_criteria(criteria, &frags, witness.bundle_truncated)?;
    let all_satisfied = !witness.bundle_truncated
        && witness.active_contradictions == 0
        && outcomes
            .iter()
            .all(|o| o.assessment.sufficiency == SufficiencyVerdict::Sufficient);
    Ok((outcomes, all_satisfied))
}

fn is_valid_alpha(alpha: f64) -> bool {
    alpha.is_finite() && alpha > 0.0 && alpha < 1.0
}

/// Evaluate the complete Phase 4 `EvidenceTree` e-process, conjunctive criteria, and conflicts.
pub fn evaluate_evidence_tree(
    criteria: &[ResearchCriterion],
    witness: &LocalRecallWitness,
    nodes: &[ReTreeNode],
    (alpha, incomplete_branches): (f64, usize),
) -> Result<EvidenceEvaluation, ResearchError> {
    if !is_valid_alpha(alpha) {
        return Err(ResearchError::InvalidEvidence(format!(
            "alpha must be finite in (0.0, 1.0) (got {alpha})"
        )));
    }
    let threshold_ln = canonical_finite((1.0 / alpha).ln(), "threshold_ln")?;
    let (unique_nodes, duplicate_skips) = deduplicate_canonical_nodes(nodes);
    let any_truncated = witness.bundle_truncated || unique_nodes.iter().any(|n| n.truncated);
    let effective_truncated = any_truncated || incomplete_branches > 0;

    let (ln_e_support, ln_e_refute) = accumulate_e_process(criteria, witness, &unique_nodes)?;
    let support_crossed = ln_e_support >= threshold_ln;
    let refute_crossed = ln_e_refute >= threshold_ln;

    let combined_frags = collect_combined_fragments(witness, &unique_nodes);
    let check_outcomes = evaluate_all_criteria(criteria, &combined_frags, effective_truncated)?;
    let conflicts = extract_conflicts(&check_outcomes, witness.active_contradictions);

    let all_satisfied = check_outcomes
        .iter()
        .all(|o| o.assessment.sufficiency == SufficiencyVerdict::Sufficient);
    let (verdict, stopped_reason) = classify_verdict(
        &conflicts,
        refute_crossed,
        effective_truncated,
        (all_satisfied, support_crossed, incomplete_branches),
    );

    Ok(EvidenceEvaluation {
        verdict,
        e_process: EProcessState {
            alpha,
            threshold_ln,
            ln_e_support,
            ln_e_refute,
            observations_total: nodes.len(),
            observations_deduplicated: unique_nodes.len(),
            duplicate_skips,
            support_crossed,
            refute_crossed,
        },
        criteria: check_outcomes,
        conflicts,
        incomplete_branches,
        any_truncated,
        stopped_reason,
    })
}

fn evaluate_all_criteria(
    criteria: &[ResearchCriterion],
    frags: &[CriterionFragment<'_>],
    bundle_truncated: bool,
) -> Result<Vec<CriterionCheckOutcome>, ResearchError> {
    let mut outcomes = Vec::with_capacity(criteria.len());
    for item in criteria {
        let assessment = evaluate_criterion(&item.criterion, frags, bundle_truncated)
            .map_err(ResearchError::InvalidEvidence)?;
        outcomes.push(CriterionCheckOutcome {
            criterion_id: item.id.clone(),
            title: item.title.clone(),
            assessment,
        });
    }
    Ok(outcomes)
}

fn collect_combined_fragments<'a>(
    witness: &'a LocalRecallWitness,
    unique_nodes: &'a [ReTreeNode],
) -> Vec<CriterionFragment<'a>> {
    let mut frags = Vec::with_capacity(witness.local_notes.len() + unique_nodes.len());
    for n in &witness.local_notes {
        frags.push(CriterionFragment {
            repo: &n.locator.repo,
            path: &n.locator.path,
            sha256: &n.sha256,
            text: &n.text,
        });
    }
    for node in unique_nodes {
        frags.push(CriterionFragment {
            repo: "external",
            path: &node.canonical_url,
            sha256: &node.content_sha256,
            text: &node.summary,
        });
    }
    frags
}

fn accumulate_e_process(
    criteria: &[ResearchCriterion],
    witness: &LocalRecallWitness,
    unique_nodes: &[ReTreeNode],
) -> Result<(f64, f64), ResearchError> {
    let mut ln_sup = 0.0f64;
    let mut ln_ref = 0.0f64;
    for note in &witness.local_notes {
        let frag = CriterionFragment {
            repo: &note.locator.repo,
            path: &note.locator.path,
            sha256: &note.sha256,
            text: &note.text,
        };
        let (e_s, e_r) = score_single_fragment(criteria, frag)?;
        ln_sup = canonical_finite(ln_sup + e_s.ln(), "ln_e_support")?;
        ln_ref = canonical_finite(ln_ref + e_r.ln(), "ln_e_refute")?;
    }
    for node in unique_nodes {
        let frag = CriterionFragment {
            repo: "external",
            path: &node.canonical_url,
            sha256: &node.content_sha256,
            text: &node.summary,
        };
        let (e_s, e_r) = score_single_fragment(criteria, frag)?;
        ln_sup = canonical_finite(ln_sup + e_s.ln(), "ln_e_support")?;
        ln_ref = canonical_finite(ln_ref + e_r.ln(), "ln_e_refute")?;
    }
    Ok((ln_sup, ln_ref))
}

fn tally_criterion_atoms(
    res: &CriterionAssessment,
    req_total: &mut usize,
    req_hits: &mut usize,
    excl_hits: &mut usize,
) {
    for atom in res.alternatives.iter().flat_map(|alt| &alt.atoms) {
        match atom.status {
            AtomStatus::Supported => {
                *req_total += 1;
                *req_hits += 1;
            }
            AtomStatus::Missing => *req_total += 1,
            AtomStatus::Contradicted => *excl_hits += 1,
            AtomStatus::Clear => {}
        }
    }
}

#[expect(clippy::cast_precision_loss, reason = "atom counts are bounded <= 128")]
fn score_single_fragment(
    criteria: &[ResearchCriterion],
    frag: CriterionFragment<'_>,
) -> Result<(f64, f64), ResearchError> {
    let mut req_total = 0usize;
    let mut req_hits = 0usize;
    let mut excl_hits = 0usize;
    let slice = [frag];
    for item in criteria {
        let res = evaluate_criterion(&item.criterion, &slice, false)
            .map_err(ResearchError::InvalidEvidence)?;
        tally_criterion_atoms(&res, &mut req_total, &mut req_hits, &mut excl_hits);
    }
    let ratio = if req_total == 0 {
        0.0
    } else {
        req_hits as f64 / req_total as f64
    };
    if excl_hits > 0 {
        let e_ref = (1.5 + 0.5 * (excl_hits as f64)).clamp(1.5, 3.0);
        Ok((0.75, e_ref))
    } else if req_hits > 0 {
        let e_sup = (1.35 + 1.15 * ratio).clamp(1.35, 2.5);
        Ok((e_sup, 0.85))
    } else {
        Ok((0.98, 0.98))
    }
}

fn collect_outcome_conflict(out: &CriterionCheckOutcome) -> Option<EvidenceConflict> {
    let mut sup_sources = BTreeSet::new();
    let mut ref_sources = BTreeSet::new();
    for atom in out.assessment.alternatives.iter().flat_map(|a| &a.atoms) {
        let dest = match atom.status {
            AtomStatus::Supported => &mut sup_sources,
            AtomStatus::Contradicted => &mut ref_sources,
            AtomStatus::Missing | AtomStatus::Clear => continue,
        };
        for ev in &atom.evidence {
            dest.insert(format!("{}::{}", ev.repo, ev.path));
        }
    }
    if ref_sources.is_empty() {
        return None;
    }
    Some(EvidenceConflict {
        criterion_id: out.criterion_id.clone(),
        supporting_sources: sup_sources.into_iter().collect(),
        refuting_sources: ref_sources.into_iter().collect(),
        summary: format!(
            "Criterion '{}' ({}) received contradicting counterevidence",
            out.criterion_id, out.title
        ),
    })
}

fn extract_conflicts(
    outcomes: &[CriterionCheckOutcome],
    active_local_contradictions: usize,
) -> Vec<EvidenceConflict> {
    let mut conflicts: Vec<EvidenceConflict> = outcomes
        .iter()
        .filter_map(collect_outcome_conflict)
        .collect();
    if active_local_contradictions > 0 {
        conflicts.push(EvidenceConflict {
            criterion_id: "local_vault_claims".to_owned(),
            supporting_sources: Vec::new(),
            refuting_sources: vec![format!(
                "{active_local_contradictions} active local contradiction(s)"
            )],
            summary: "Local vault claim audit reported unresolved contradictions".to_owned(),
        });
    }
    conflicts
}

fn classify_verdict(
    conflicts: &[EvidenceConflict],
    refute_crossed: bool,
    effective_truncated: bool,
    (all_satisfied, support_crossed, incomplete_branches): (bool, bool, usize),
) -> (EvidenceVerdict, String) {
    if !conflicts.is_empty() || refute_crossed {
        return (
            EvidenceVerdict::Conflicted,
            "unresolved_conflicts_detected".to_owned(),
        );
    }
    if effective_truncated {
        let reason = if incomplete_branches > 0 {
            "straggler_cutoff_incomplete"
        } else {
            "truncated_evidence_bundle"
        };
        return (EvidenceVerdict::Unknown, reason.to_owned());
    }
    if all_satisfied && support_crossed {
        return (
            EvidenceVerdict::Sufficient,
            "e_process_sufficient".to_owned(),
        );
    }
    if all_satisfied {
        return (
            EvidenceVerdict::Insufficient,
            "criteria_matched_below_e_threshold".to_owned(),
        );
    }
    (
        EvidenceVerdict::Insufficient,
        "criteria_incomplete".to_owned(),
    )
}
