//! Pure `0`-I/O Repository Sleep Cycle planner & atomic-batch bridge (`ADR-0015` / `spec/04` C3/C5).
//!
//! Orchestrates deterministic synthesis from `ActualizationQueueReport` + DLP-screened
//! `2brain.sleep-delta-input/v1` signals + optional external ops, enforces `audit_only_paths`
//! hard refusal, `delta_merge` anti-collapse guards, `SleepCycleBudget` circuit breakers,
//! `SpeculativeOverlay` safety, and tombstone/R12 suppression.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_cognition::{ActualizationQueueReport, ActualizationReason, is_durable_kind};
use tb_contracts::Locator;
use tb_gardener::{
    DeltaMergeError, DeltaMergeOptions, DlpEngine, EvidenceCitation, EvidenceKind, GroundedClaim,
    GroundingIndex, GroundingStatus, ScreenedDeltaInput, ScreenedDeltaItem, SleepAuthorityContext,
    SleepBudgetCandidate, SleepBudgetInput, SleepDeltaInputLine, SleepDeltaOp, SleepDeltaOpKind,
    SleepPolicy, SleepRiskClass, SleepTargetAuthority, UNTRUSTED_EVIDENCE_FRAMING,
    classify_sleep_op_authority, delta_merge, evaluate_sleep_cycle_budget, verify_op_grounding,
};
use tb_syntax::parse_document;

use crate::atomic_batch::{AtomicWriteOp, is_protected_sleep_target};
use crate::overlay::{OverlaySpec, evaluate_overlay};
use crate::sleep_grounding::CitationWitnessIndex;
use crate::sleep_tombstones::{SleepTombstoneKey, SleepTombstoneRecord};
use crate::{AppError, VaultSnapshot};

/// Execution mode for `2brain sleep run` (`spec/04` §5.2).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SleepExecutionMode {
    DryRun,
    Staged,
    SafeAuto,
}

/// One per-op numeric claim grounding warning emitted by deterministic `claim_grounding` (`Issue #12`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClaimGroundingWarning {
    pub op_id: String,
    pub target: String,
    pub ungrounded_claims: Vec<GroundedClaim>,
}

/// Concise summary of a `rejected_approach` record surfaced in `2brain sleep` reports (`Issue #12`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RejectedApproachSummary {
    pub target: String,
    pub title: String,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    pub source: String,
}

/// One validated, pre-merged operation in a sleep cycle plan.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlannedSleepOp {
    pub op: SleepDeltaOp,
    pub authority: SleepTargetAuthority,
    pub grounding: GroundingStatus,
    pub merged_content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_content: Option<String>,
    pub delta_bytes: isize,
    pub shrink_ratio: f64,
    pub removed_links: usize,
    #[serde(default)]
    pub requires_large_shrink_override: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tombstone_key: Option<SleepTombstoneKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grounding_warnings: Vec<GroundedClaim>,
    /// True once deterministic `claim_grounding` verified this op (`false` on pre-Wave-49 bundles).
    #[serde(default)]
    pub grounding_checked: bool,
    /// Bounded source witness snippets persisted for live re-verification on `sleep accept --strict-grounding`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grounding_witnesses: Vec<String>,
}

/// One op deferred by budget/collision or rejected by `delta_merge`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkippedSleepOp {
    pub op_id: String,
    pub target: String,
    pub reason: String,
}

/// Pure input bundle for [`plan_sleep_cycle`].
pub struct SleepPlanInput<'a> {
    pub repo: &'a str,
    pub policy: &'a SleepPolicy,
    pub actualization: &'a ActualizationQueueReport,
    pub screened_delta: Option<&'a ScreenedDeltaInput>,
    pub extra_ops: &'a [SleepDeltaOp],
    pub tombstones: &'a [SleepTombstoneRecord],
    pub verified_code_refs: &'a BTreeSet<String>,
    pub verified_commits: &'a BTreeSet<String>,
    pub corpus_bytes: Option<u64>,
    pub safe_auto_mode: bool,
    pub allow_large_shrink: bool,
    pub strict_grounding: bool,
    pub dlp: &'a DlpEngine,
}

/// Complete deterministic plan produced by [`plan_sleep_cycle`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SleepCyclePlan {
    pub repo: String,
    pub safe_auto_ops: Vec<PlannedSleepOp>,
    pub staged_review_ops: Vec<PlannedSleepOp>,
    pub deferred_ops: Vec<SkippedSleepOp>,
    pub rejected_ops: Vec<SkippedSleepOp>,
    pub tombstone_suppressed_count: usize,
    pub dlp_blocked_ops_count: usize,
    pub churn_tripped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wiki_to_corpus_warning: Option<String>,
    pub overlay_schema_errors_delta: i64,
    pub overlay_newly_broken_links: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grounding_warnings: Vec<ClaimGroundingWarning>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_approaches: Vec<RejectedApproachSummary>,
    #[serde(default)]
    pub rejected_approaches_truncated: bool,
}

struct CandidateWithMeta {
    op: SleepDeltaOp,
    priority: u32,
    tombstone_key: Option<SleepTombstoneKey>,
    evidence_fingerprint: Option<String>,
    source_witness: Option<String>,
}

#[derive(Default)]
struct TombstoneLookup {
    citations: BTreeSet<String>,
    text_shas: BTreeSet<String>,
    error_sigs: BTreeSet<String>,
}

impl TombstoneLookup {
    fn from_records(records: &[SleepTombstoneRecord]) -> Self {
        let mut out = Self::default();
        for rec in records {
            match &rec.key {
                SleepTombstoneKey::Citation { citation } => {
                    out.citations.insert(citation.clone());
                }
                SleepTombstoneKey::NormalizedTextSha256 { sha256 } => {
                    out.text_shas.insert(sha256.clone());
                }
                SleepTombstoneKey::ErrorSignature { error_signature } => {
                    out.error_sigs.insert(error_signature.clone());
                }
            }
        }
        out
    }
}

fn slugify_ascii(raw: &str, max_len: usize) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "signal".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn quote_yaml_scalar(raw: &str) -> String {
    let escaped = sanitize_single_line(raw)
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn actualization_item_candidate(
    snap: &VaultSnapshot,
    idx: usize,
    item: &tb_cognition::ActualizationItem,
) -> Option<CandidateWithMeta> {
    let file = snap.files.get(&item.locator)?;
    let code_drift = item.reasons.iter().find_map(|r| match r {
        ActualizationReason::CodeAnchorMissing { path, detail, .. }
        | ActualizationReason::CodeAnchorChanged { path, detail, .. } => {
            Some((path.clone(), detail.clone()))
        }
        _ => None,
    });
    if let Some((code_path, detail)) = code_drift {
        let witness = format!("{code_path} {detail}");
        return Some(CandidateWithMeta {
            op: SleepDeltaOp {
                op_id: format!("act-drift-{idx}"),
                target: item.locator.clone(),
                expected_sha256: Some(file.sha256.to_hex()),
                risk_class: SleepRiskClass::SafeAuto,
                evidence: vec![EvidenceCitation {
                    kind: EvidenceKind::VaultNote,
                    ref_id: item.locator.path.clone(),
                    quote_sha256: None,
                }],
                rationale: format!("code anchor drift on '{code_path}'"),
                kind: SleepDeltaOpKind::FlagCodeDrift {
                    detail,
                    code_ref: code_path,
                },
            },
            priority: 90,
            tombstone_key: None,
            evidence_fingerprint: Some(item.evidence_fingerprint.clone()),
            source_witness: Some(witness),
        });
    }
    let has_decay = item
        .reasons
        .iter()
        .any(|r| matches!(r, ActualizationReason::TransientDecay { .. }));
    if !has_decay || is_durable_kind(file.declared_type.as_deref()) {
        return None;
    }
    Some(CandidateWithMeta {
        op: SleepDeltaOp {
            op_id: format!("act-fresh-{idx}"),
            target: item.locator.clone(),
            expected_sha256: Some(file.sha256.to_hex()),
            risk_class: SleepRiskClass::SafeAuto,
            evidence: vec![EvidenceCitation {
                kind: EvidenceKind::VaultNote,
                ref_id: item.locator.path.clone(),
                quote_sha256: None,
            }],
            rationale: "transient freshness decay detected".to_owned(),
            kind: SleepDeltaOpKind::UpdateFreshness {
                freshness: "aging".to_owned(),
                observed_at: None,
            },
        },
        priority: 70,
        tombstone_key: None,
        evidence_fingerprint: Some(item.evidence_fingerprint.clone()),
        source_witness: None,
    })
}

fn delta_item_tombstone_key(item: &ScreenedDeltaItem) -> SleepTombstoneKey {
    match &item.line {
        SleepDeltaInputLine::ErrorFix {
            error_signature, ..
        } => SleepTombstoneKey::ErrorSignature {
            error_signature: error_signature.trim().to_owned(),
        },
        SleepDeltaInputLine::Delta { citation, .. } => SleepTombstoneKey::Citation {
            citation: citation.trim().to_owned(),
        },
        _ => SleepTombstoneKey::NormalizedTextSha256 {
            sha256: item.normalized_text_sha256.clone(),
        },
    }
}

fn is_item_tombstoned(item: &ScreenedDeltaItem, lookup: &TombstoneLookup) -> bool {
    if lookup.text_shas.contains(&item.normalized_text_sha256) {
        return true;
    }
    match &item.line {
        SleepDeltaInputLine::Delta {
            citation,
            citations,
            ..
        } => {
            lookup.citations.contains(citation.trim())
                || citations
                    .iter()
                    .any(|c| lookup.citations.contains(c.trim()))
        }
        SleepDeltaInputLine::ErrorFix {
            error_signature,
            citation,
            ..
        } => {
            lookup.error_sigs.contains(error_signature.trim())
                || citation
                    .as_deref()
                    .is_some_and(|c| lookup.citations.contains(c.trim()))
        }
        _ => false,
    }
}

fn build_error_fix_candidate(
    repo: &str,
    idx: usize,
    item: &ScreenedDeltaItem,
) -> Option<CandidateWithMeta> {
    let SleepDeltaInputLine::ErrorFix {
        error_signature,
        root_cause,
        fix,
        title,
        citation,
        ..
    } = &item.line
    else {
        return None;
    };
    let short_sha = &item.normalized_text_sha256[..8];
    let path = format!(
        "inbox/error-fix-{}-{short_sha}.md",
        slugify_ascii(error_signature, 40)
    );
    let loc = Locator::new(repo, &path).ok()?;
    let heading = sanitize_single_line(title.as_deref().unwrap_or(error_signature.as_str()));
    let desc = quote_yaml_scalar(&format!("Error fix: {heading}"));
    let content = format!(
        "---\ntype: note\ndescription: {desc}\nstatus: proposed\nfreshness: fresh\n---\n# {heading}\n\n> {UNTRUSTED_EVIDENCE_FRAMING}\n\n## Signature\n`{}`\n\n## Root Cause\n{root_cause}\n\n## Fix\n{fix}\n",
        sanitize_single_line(error_signature)
    );
    let evidence = citation.as_deref().map_or_else(Vec::new, |c| {
        vec![EvidenceCitation {
            kind: EvidenceKind::Transcript,
            ref_id: c.trim().to_owned(),
            quote_sha256: Some(item.normalized_text_sha256.clone()),
        }]
    });
    Some(CandidateWithMeta {
        op: SleepDeltaOp {
            op_id: format!("delta-err-{idx}"),
            target: loc,
            expected_sha256: None,
            risk_class: SleepRiskClass::RequiresReview,
            evidence,
            rationale: format!(
                "extracted recurring error fix '{}'",
                sanitize_single_line(error_signature)
            ),
            kind: SleepDeltaOpKind::CreateNote {
                content,
                family: None,
                note_kind: Some("note".to_owned()),
            },
        },
        priority: 80,
        tombstone_key: Some(delta_item_tombstone_key(item)),
        evidence_fingerprint: None,
        source_witness: Some(format!(
            "{}\n{error_signature}\n{root_cause}\n{fix}",
            title.as_deref().unwrap_or("")
        )),
    })
}

fn build_finding_candidate(
    repo: &str,
    idx: usize,
    item: &ScreenedDeltaItem,
) -> Option<CandidateWithMeta> {
    let SleepDeltaInputLine::Finding {
        id,
        finding_type,
        detail,
        ..
    } = &item.line
    else {
        return None;
    };
    let short_sha = &item.normalized_text_sha256[..8];
    let path = format!("inbox/finding-{}-{short_sha}.md", slugify_ascii(id, 40));
    let loc = Locator::new(repo, &path).ok()?;
    let clean_id = sanitize_single_line(id);
    let clean_type = sanitize_single_line(finding_type);
    let desc = quote_yaml_scalar(&format!("Sleep finding ({clean_type}): {clean_id}"));
    let content = format!(
        "---\ntype: note\ndescription: {desc}\nstatus: proposed\nfreshness: fresh\n---\n# Finding: {clean_id}\n\n> {UNTRUSTED_EVIDENCE_FRAMING}\n\n- Type: `{clean_type}`\n\n{detail}\n"
    );
    Some(CandidateWithMeta {
        op: SleepDeltaOp {
            op_id: format!("delta-find-{idx}"),
            target: loc,
            expected_sha256: None,
            risk_class: SleepRiskClass::RequiresReview,
            evidence: Vec::new(),
            rationale: format!("sleep finding '{clean_id}' ({clean_type})"),
            kind: SleepDeltaOpKind::CreateNote {
                content,
                family: None,
                note_kind: Some("note".to_owned()),
            },
        },
        priority: 65,
        tombstone_key: Some(delta_item_tombstone_key(item)),
        evidence_fingerprint: None,
        source_witness: Some(format!("{id}\n{finding_type}\n{detail}")),
    })
}

fn build_standard_delta_op(
    loc: Locator,
    idx: usize,
    item: &ScreenedDeltaItem,
    (role, content, citation): (&str, &str, &str),
) -> SleepDeltaOp {
    let clean_cit = sanitize_single_line(citation);
    let desc = quote_yaml_scalar(&format!("Session delta from {clean_cit}"));
    let note = format!(
        "---\ntype: note\ndescription: {desc}\nstatus: proposed\nfreshness: fresh\n---\n# Session Evidence ({clean_cit})\n\n> {}\n\n- Role: `{}`\n\n{content}\n",
        item.evidence_framing,
        sanitize_single_line(role)
    );
    SleepDeltaOp {
        op_id: format!("delta-msg-{idx}"),
        target: loc,
        expected_sha256: None,
        risk_class: SleepRiskClass::RequiresReview,
        evidence: vec![EvidenceCitation {
            kind: EvidenceKind::Transcript,
            ref_id: citation.trim().to_owned(),
            quote_sha256: Some(item.normalized_text_sha256.clone()),
        }],
        rationale: format!("session delta evidence '{clean_cit}'"),
        kind: SleepDeltaOpKind::CreateNote {
            content: note,
            family: None,
            note_kind: Some("note".to_owned()),
        },
    }
}

fn build_delta_msg_candidate(
    snap: &VaultSnapshot,
    repo: &str,
    idx: usize,
    item: &ScreenedDeltaItem,
) -> Option<CandidateWithMeta> {
    let SleepDeltaInputLine::Delta {
        role,
        content,
        citation,
        ts,
        ..
    } = &item.line
    else {
        return None;
    };
    let short_sha = &item.normalized_text_sha256[..8];
    let is_rej = role.trim().eq_ignore_ascii_case("rejected_approach");
    let path = if is_rej {
        format!(
            "inbox/rejected-approach-{}-{short_sha}.md",
            slugify_ascii(citation, 36)
        )
    } else {
        format!("inbox/delta-{}-{short_sha}.md", slugify_ascii(citation, 40))
    };
    let loc = Locator::new(repo, &path).ok()?;
    let (op, priority) = if is_rej {
        let req = crate::sleep_grounding::RejectedOpRequest {
            loc,
            idx,
            item,
            content,
            citation,
            ts: ts.as_deref(),
            sanitize_single_line,
            quote_yaml_scalar,
        };
        (
            crate::sleep_grounding::build_rejected_approach_op(snap, &req),
            75,
        )
    } else {
        (
            build_standard_delta_op(loc, idx, item, (role, content, citation)),
            60,
        )
    };
    Some(CandidateWithMeta {
        op,
        priority,
        tombstone_key: Some(delta_item_tombstone_key(item)),
        evidence_fingerprint: None,
        source_witness: Some(format!("{citation}\n{content}")),
    })
}

fn build_signal_candidate(
    snap: &VaultSnapshot,
    repo: &str,
    idx: usize,
    item: &ScreenedDeltaItem,
) -> Option<CandidateWithMeta> {
    match item.line {
        SleepDeltaInputLine::ErrorFix { .. } => build_error_fix_candidate(repo, idx, item),
        SleepDeltaInputLine::Finding { .. } => build_finding_candidate(repo, idx, item),
        SleepDeltaInputLine::Delta { .. } => build_delta_msg_candidate(snap, repo, idx, item),
        SleepDeltaInputLine::Meta { .. } => None,
    }
}

/// Validate a single [`SleepDeltaOp`]'s repository confinement, `Locator`, and `audit_only_paths`.
pub fn validate_sleep_op_scope_and_protection(
    snap: &VaultSnapshot,
    repo: &str,
    op: &SleepDeltaOp,
) -> Result<(), AppError> {
    validate_writable_repo(snap, repo)?;
    if op.target.repo != repo {
        return Err(AppError::InvalidArguments(format!(
            "policy/revoked: sleep op '{}' targets '{}' outside repo '{repo}'",
            op.op_id, op.target.repo
        )));
    }
    Locator::new(&op.target.repo, &op.target.path).map_err(|e| {
        AppError::InvalidArguments(format!("invalid sleep target '{}': {e}", op.target.path))
    })?;
    let mp = snap.member_paths_for(repo);
    if is_protected_sleep_target(&mp, &op.target.path) {
        return Err(AppError::InvalidArguments(format!(
            "policy/audit_only: refusing sleep mutation to protected path '{}'",
            op.target.path
        )));
    }
    if let SleepDeltaOpKind::SupersedeNote {
        replacement_locator,
        ..
    } = &op.kind
    {
        if replacement_locator.repo != repo {
            return Err(AppError::InvalidArguments(format!(
                "policy/revoked: sleep supersede replacement '{}' targets '{}' outside repo '{repo}'",
                replacement_locator.path, replacement_locator.repo
            )));
        }
        Locator::new(&replacement_locator.repo, &replacement_locator.path).map_err(|e| {
            AppError::InvalidArguments(format!(
                "invalid replacement locator '{}': {e}",
                replacement_locator.path
            ))
        })?;
        if is_protected_sleep_target(&mp, &replacement_locator.path) {
            return Err(AppError::InvalidArguments(format!(
                "policy/audit_only: refusing sleep supersede replacement path '{}'",
                replacement_locator.path
            )));
        }
    }
    Ok(())
}

/// Validate that `repo` exists and has a writable member role (`own | primary | editable`).
pub fn validate_writable_repo(snap: &VaultSnapshot, repo: &str) -> Result<(), AppError> {
    let Some(member) = snap.members.get(repo) else {
        return Err(AppError::NotFound(format!("unknown repo '{repo}'")));
    };
    if !matches!(member.role.as_str(), "own" | "primary" | "editable") {
        return Err(AppError::InvalidArguments(format!(
            "policy/readonly_repo: refusing sleep on '{}' member '{repo}'",
            member.role
        )));
    }
    Ok(())
}

/// Evaluate `SpeculativeOverlay` across a batch of planned ops (0 schema/link regressions required).
pub fn evaluate_sleep_ops_overlay(
    snap: &VaultSnapshot,
    repo: &str,
    ops: &[PlannedSleepOp],
) -> (i64, usize) {
    if ops.is_empty() {
        return (0, 0);
    }
    let mut overlay = OverlaySpec::default();
    for item in ops {
        if let Ok(doc) = parse_document(item.merged_content.as_bytes()) {
            overlay.replaced.insert(item.op.target.clone(), doc);
        }
        if let (
            SleepDeltaOpKind::SupersedeNote {
                replacement_locator,
                ..
            },
            Some(rep_content),
        ) = (&item.op.kind, item.replacement_content.as_deref())
            && let Ok(doc) = parse_document(rep_content.as_bytes())
        {
            overlay.replaced.insert(replacement_locator.clone(), doc);
        }
    }
    let report = evaluate_overlay(snap, &overlay, Some(repo), 50);
    (
        report.net_schema_errors_delta,
        report.newly_broken_links_total,
    )
}

struct EvalCtx<'a> {
    snap: &'a VaultSnapshot,
    grounding_idx: &'a GroundingIndex,
    citation_witnesses: &'a crate::sleep_grounding::CitationWitnessIndex,
    merge_opts: &'a DeltaMergeOptions,
    dlp: &'a DlpEngine,
}

fn merge_with_shrink_quarantine(
    ctx: &EvalCtx<'_>,
    op: &SleepDeltaOp,
    existing_text: Option<&str>,
) -> Result<(tb_gardener::DeltaMergeResult, bool), (SkippedSleepOp, bool)> {
    match delta_merge(op, existing_text, ctx.merge_opts, ctx.dlp) {
        Ok(m) => Ok((m, false)),
        Err(
            DeltaMergeError::ShrinkLimitExceeded { .. }
            | DeltaMergeError::RemovedLinksLimitExceeded { .. },
        ) if !ctx.merge_opts.allow_large_shrink => {
            let override_opts = DeltaMergeOptions {
                allow_large_shrink: true,
                ..ctx.merge_opts.clone()
            };
            delta_merge(op, existing_text, &override_opts, ctx.dlp)
                .map(|m| (m, true))
                .map_err(|err| skip_from_merge_err(op, err))
        }
        Err(err) => Err(skip_from_merge_err(op, err)),
    }
}

fn skip_from_merge_err(op: &SleepDeltaOp, err: DeltaMergeError) -> (SkippedSleepOp, bool) {
    let dlp_blocked = matches!(err, DeltaMergeError::DlpHardBlocked(_));
    (
        SkippedSleepOp {
            op_id: op.op_id.clone(),
            target: op.target.path.clone(),
            reason: err.to_string(),
        },
        dlp_blocked,
    )
}

fn check_supersede_replacement_absent(
    snap: &VaultSnapshot,
    op: &SleepDeltaOp,
) -> Result<(), (SkippedSleepOp, bool)> {
    if let SleepDeltaOpKind::SupersedeNote {
        replacement_locator,
        ..
    } = &op.kind
        && snap.files.contains_key(replacement_locator)
    {
        return Err((
            SkippedSleepOp {
                op_id: op.op_id.clone(),
                target: replacement_locator.path.clone(),
                reason: format!(
                    "replacement locator '{}' already exists in snapshot",
                    replacement_locator.path
                ),
            },
            false,
        ));
    }
    Ok(())
}

fn evaluate_single_candidate(
    ctx: &EvalCtx<'_>,
    cand: CandidateWithMeta,
) -> Result<(PlannedSleepOp, u32), (SkippedSleepOp, bool)> {
    check_supersede_replacement_absent(ctx.snap, &cand.op)?;
    let existing_file = ctx.snap.files.get(&cand.op.target);
    let existing_text = existing_file.map(|f| f.raw_text.as_ref());
    let grounding = verify_op_grounding(&cand.op, ctx.grounding_idx);
    let recall_meta = ctx.snap.recall_meta_for(&cand.op.target);
    let mut authority = classify_sleep_op_authority(
        &cand.op,
        &SleepAuthorityContext {
            is_protected_target: false,
            is_protected_replacement: false,
            target_kind: existing_file.and_then(|f| f.declared_type.as_deref()),
            target_family: recall_meta.family.as_deref(),
            grounding: Some(grounding),
        },
    );
    let (merged, requires_large_shrink_override) =
        merge_with_shrink_quarantine(ctx, &cand.op, existing_text)?;
    if requires_large_shrink_override {
        authority = SleepTargetAuthority::RequiresReview;
    }
    let prior_bytes = existing_text.map_or(0usize, str::len);
    let added_rep = merged.replacement_content.as_ref().map_or(0, String::len);
    let delta_bytes = (merged.merged_content.len() + added_rep) as isize - prior_bytes as isize;
    let (grounding_warnings, grounding_witnesses) =
        crate::sleep_grounding::check_op_numeric_claim_grounding(
            ctx.snap,
            ctx.citation_witnesses,
            &crate::sleep_grounding::GroundingCheckInput {
                op: &cand.op,
                existing_text,
                source_witness: cand.source_witness.as_deref(),
                merged_content: &merged.merged_content,
                replacement_content: merged.replacement_content.as_deref(),
            },
        );
    Ok((
        PlannedSleepOp {
            op: cand.op,
            authority,
            grounding,
            merged_content: merged.merged_content,
            replacement_content: merged.replacement_content,
            delta_bytes,
            shrink_ratio: merged.shrink_ratio,
            removed_links: merged.removed_links,
            requires_large_shrink_override,
            tombstone_key: cand.tombstone_key,
            evidence_fingerprint: cand.evidence_fingerprint,
            grounding_warnings,
            grounding_checked: true,
            grounding_witnesses,
        },
        cand.priority,
    ))
}

fn collect_delta_candidates(
    snap: &VaultSnapshot,
    input: &SleepPlanInput<'_>,
    out: &mut Vec<CandidateWithMeta>,
) -> usize {
    let Some(s) = input.screened_delta else {
        return 0;
    };
    let ts_lookup = TombstoneLookup::from_records(input.tombstones);
    let mut suppressed = 0usize;
    for (idx, item) in s.admitted.iter().enumerate() {
        if is_item_tombstoned(item, &ts_lookup) {
            suppressed += 1;
        } else if let Some(cand) = build_signal_candidate(snap, input.repo, idx, item) {
            out.push(cand);
        }
    }
    suppressed
}

fn collect_sleep_candidates(
    snap: &VaultSnapshot,
    input: &SleepPlanInput<'_>,
) -> Result<(Vec<CandidateWithMeta>, usize), AppError> {
    let mut out: Vec<CandidateWithMeta> = input
        .actualization
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.locator.repo == input.repo)
        .filter_map(|(idx, item)| actualization_item_candidate(snap, idx, item))
        .collect();
    let suppressed = collect_delta_candidates(snap, input, &mut out);
    out.extend(input.extra_ops.iter().cloned().map(|op| CandidateWithMeta {
        op,
        priority: 75,
        tombstone_key: None,
        evidence_fingerprint: None,
        source_witness: None,
    }));
    let mut seen_ids = BTreeSet::new();
    for cand in &out {
        validate_sleep_op_scope_and_protection(snap, input.repo, &cand.op)?;
        if !seen_ids.insert(cand.op.op_id.clone()) {
            return Err(AppError::InvalidArguments(format!(
                "duplicate sleep op_id '{}'",
                cand.op.op_id
            )));
        }
    }
    Ok((out, suppressed))
}

fn dedup_colliding_targets(
    mut entries: Vec<(PlannedSleepOp, u32)>,
    deferred: &mut Vec<SkippedSleepOp>,
) -> BTreeMap<String, (PlannedSleepOp, u32)> {
    entries.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.op.target.path.cmp(&b.0.op.target.path))
            .then_with(|| a.0.op.op_id.cmp(&b.0.op.op_id))
    });
    let mut claimed_paths = BTreeSet::new();
    let mut kept = BTreeMap::new();
    for (planned, prio) in entries {
        let mut paths = vec![planned.op.target.path.clone()];
        if let SleepDeltaOpKind::SupersedeNote {
            replacement_locator,
            ..
        } = &planned.op.kind
        {
            paths.push(replacement_locator.path.clone());
        }
        if paths.iter().any(|p| claimed_paths.contains(p)) {
            deferred.push(SkippedSleepOp {
                op_id: planned.op.op_id,
                target: planned.op.target.path,
                reason: "target_path_collision".to_owned(),
            });
            continue;
        }
        claimed_paths.extend(paths);
        kept.insert(planned.op.op_id.clone(), (planned, prio));
    }
    kept
}

fn build_budget_candidates(
    merged_ops: &BTreeMap<String, (PlannedSleepOp, u32)>,
) -> Vec<SleepBudgetCandidate> {
    let mut out = Vec::with_capacity(merged_ops.len());
    for (p, prio) in merged_ops.values() {
        match &p.op.kind {
            SleepDeltaOpKind::SupersedeNote {
                replacement_locator,
                ..
            } => {
                let rep_bytes = p
                    .replacement_content
                    .as_ref()
                    .map_or(0i64, |s| s.len() as i64);
                let old_delta = (p.delta_bytes as i64).saturating_sub(rep_bytes);
                out.push(SleepBudgetCandidate {
                    op_id: p.op.op_id.clone(),
                    target_path: p.op.target.path.clone(),
                    is_create: false,
                    delta_bytes: old_delta,
                    priority: *prio,
                });
                out.push(SleepBudgetCandidate {
                    op_id: format!("{}::replacement", p.op.op_id),
                    target_path: replacement_locator.path.clone(),
                    is_create: true,
                    delta_bytes: rep_bytes,
                    priority: *prio,
                });
            }
            _ => out.push(SleepBudgetCandidate {
                op_id: p.op.op_id.clone(),
                target_path: p.op.target.path.clone(),
                is_create: matches!(p.op.kind, SleepDeltaOpKind::CreateNote { .. }),
                delta_bytes: p.delta_bytes as i64,
                priority: *prio,
            }),
        }
    }
    out
}

fn record_budget_deferred(
    merged_ops: &BTreeMap<String, (PlannedSleepOp, u32)>,
    budget: &tb_gardener::SleepBudgetDecision,
    deferred_ops: &mut Vec<SkippedSleepOp>,
) {
    let mut deferred_ids = BTreeSet::new();
    for (op_id, reason) in &budget.deferred {
        let base_id = op_id.strip_suffix("::replacement").unwrap_or(op_id);
        if deferred_ids.insert(base_id.to_owned()) {
            deferred_ops.push(SkippedSleepOp {
                op_id: base_id.to_owned(),
                target: merged_ops
                    .get(base_id)
                    .map_or_else(String::new, |(p, _)| p.op.target.path.clone()),
                reason: format!("{reason:?}"),
            });
        }
    }
}

fn partition_budget_admitted(
    merged_ops: BTreeMap<String, (PlannedSleepOp, u32)>,
    budget: &tb_gardener::SleepBudgetDecision,
    deferred_ops: &mut Vec<SkippedSleepOp>,
) -> (Vec<PlannedSleepOp>, Vec<PlannedSleepOp>) {
    record_budget_deferred(&merged_ops, budget, deferred_ops);
    let admitted_set: BTreeSet<&str> = budget.admitted_op_ids.iter().map(String::as_str).collect();
    let mut safe_auto = Vec::new();
    let mut staged = Vec::new();
    for (op_id, (planned, _)) in merged_ops {
        if !is_op_fully_admitted(&admitted_set, &op_id, &planned) {
            continue;
        }
        if planned.authority == SleepTargetAuthority::SafeAuto {
            safe_auto.push(planned);
        } else {
            staged.push(planned);
        }
    }
    (safe_auto, staged)
}

fn is_op_fully_admitted(admitted: &BTreeSet<&str>, op_id: &str, planned: &PlannedSleepOp) -> bool {
    if !admitted.contains(op_id) {
        return false;
    }
    if !matches!(planned.op.kind, SleepDeltaOpKind::SupersedeNote { .. }) {
        return true;
    }
    let rep_key = format!("{op_id}::replacement");
    admitted.contains(rep_key.as_str())
}

fn evaluate_sleep_candidates_batch(
    snap: &VaultSnapshot,
    input: &SleepPlanInput<'_>,
    raw_candidates: Vec<CandidateWithMeta>,
) -> (Vec<(PlannedSleepOp, u32)>, Vec<SkippedSleepOp>, usize) {
    let grounding_idx = GroundingIndex {
        verified_citations: input
            .screened_delta
            .map_or_else(BTreeSet::new, |s| s.verified_citations.clone()),
        verified_code_refs: input.verified_code_refs.clone(),
        verified_commits: input.verified_commits.clone(),
        vault_note_paths: snap
            .files
            .keys()
            .filter(|l| l.repo == input.repo)
            .map(|l| l.path.clone())
            .collect(),
    };
    let merge_opts = DeltaMergeOptions::from_policy(input.policy, input.allow_large_shrink);
    let citation_witnesses = CitationWitnessIndex::from_screened(input.screened_delta);
    let eval_ctx = EvalCtx {
        snap,
        grounding_idx: &grounding_idx,
        citation_witnesses: &citation_witnesses,
        merge_opts: &merge_opts,
        dlp: input.dlp,
    };
    let mut evaluated = Vec::new();
    let mut rejected_ops = Vec::new();
    let mut dlp_blocked_ops_count = 0usize;
    for cand in raw_candidates {
        match evaluate_single_candidate(&eval_ctx, cand) {
            Ok(pair) => evaluated.push(pair),
            Err((skip, dlp_blocked)) => {
                dlp_blocked_ops_count += usize::from(dlp_blocked);
                rejected_ops.push(skip);
            }
        }
    }
    (evaluated, rejected_ops, dlp_blocked_ops_count)
}

fn check_safe_auto_churn(
    input: &SleepPlanInput<'_>,
    repo_stats: (usize, u64),
    safe_auto_ops: &mut Vec<PlannedSleepOp>,
    staged_review_ops: &mut Vec<PlannedSleepOp>,
) -> bool {
    if !input.safe_auto_mode || safe_auto_ops.is_empty() {
        return false;
    }
    let safe_map: BTreeMap<String, (PlannedSleepOp, u32)> = safe_auto_ops
        .iter()
        .map(|p| (p.op.op_id.clone(), (p.clone(), 1)))
        .collect();
    let safe_cands = build_budget_candidates(&safe_map);
    let safe_budget = evaluate_sleep_cycle_budget(
        input.policy,
        &SleepBudgetInput {
            existing_memory_notes: repo_stats.0,
            existing_memory_bytes: repo_stats.1,
            tracked_corpus_bytes: input.corpus_bytes,
            safe_auto_mode: true,
        },
        &safe_cands,
    );
    if safe_budget.churn_circuit_broken {
        staged_review_ops.append(safe_auto_ops);
        return true;
    }
    false
}

fn repo_memory_stats(snap: &VaultSnapshot, repo: &str) -> (usize, u64) {
    snap.files
        .iter()
        .filter(|(l, _)| l.repo == repo)
        .fold((0usize, 0u64), |(c, b), (_, f)| {
            (c + 1, b + f.size_bytes as u64)
        })
}

fn format_wiki_to_corpus_warning(
    budget: &tb_gardener::SleepBudgetDecision,
    max_ratio: f64,
) -> Option<String> {
    budget.wiki_to_corpus_warning.then(|| {
        format!(
            "memory-to-corpus ratio {:.3} exceeds cap {:.3}",
            budget.wiki_to_corpus_ratio.unwrap_or(0.0),
            max_ratio
        )
    })
}

/// Plan a deterministic Repository Sleep cycle (`0` I/O, fail-closed on `audit_only_paths`).
pub fn plan_sleep_cycle(
    snap: &VaultSnapshot,
    input: &SleepPlanInput<'_>,
) -> Result<SleepCyclePlan, AppError> {
    validate_writable_repo(snap, input.repo)?;
    let (raw_candidates, tombstone_suppressed_count) = collect_sleep_candidates(snap, input)?;
    let (evaluated, rejected_ops, dlp_blocked_ops_count) =
        evaluate_sleep_candidates_batch(snap, input, raw_candidates);
    let mut deferred_ops = Vec::new();
    let merged_ops = dedup_colliding_targets(evaluated, &mut deferred_ops);
    let repo_stats = repo_memory_stats(snap, input.repo);
    let budget = evaluate_sleep_cycle_budget(
        input.policy,
        &SleepBudgetInput {
            existing_memory_notes: repo_stats.0,
            existing_memory_bytes: repo_stats.1,
            tracked_corpus_bytes: input.corpus_bytes,
            safe_auto_mode: false,
        },
        &build_budget_candidates(&merged_ops),
    );
    let (mut safe_auto_ops, mut staged_review_ops) =
        partition_budget_admitted(merged_ops, &budget, &mut deferred_ops);
    let churn_tripped = check_safe_auto_churn(
        input,
        repo_stats,
        &mut safe_auto_ops,
        &mut staged_review_ops,
    );
    let (overlay_schema_errors_delta, overlay_newly_broken_links) =
        evaluate_sleep_ops_overlay(snap, input.repo, &safe_auto_ops);
    if overlay_schema_errors_delta > 0 || overlay_newly_broken_links > 0 {
        staged_review_ops.append(&mut safe_auto_ops);
    }
    let wiki_to_corpus_warning =
        format_wiki_to_corpus_warning(&budget, input.policy.max_wiki_to_corpus_ratio);
    let strict = input.strict_grounding || input.policy.strict_grounding;
    let grounding_warnings = crate::sleep_grounding::collect_and_enforce_grounding_warnings(
        &safe_auto_ops,
        &staged_review_ops,
        strict,
    )?;
    let (rejected_approaches, rejected_approaches_truncated) =
        crate::sleep_grounding::collect_sleep_rejected_approaches(
            snap,
            input.repo,
            &safe_auto_ops,
            &staged_review_ops,
        );
    Ok(SleepCyclePlan {
        repo: input.repo.to_owned(),
        safe_auto_ops,
        staged_review_ops,
        deferred_ops,
        rejected_ops,
        tombstone_suppressed_count,
        dlp_blocked_ops_count,
        churn_tripped,
        wiki_to_corpus_warning,
        overlay_schema_errors_delta,
        overlay_newly_broken_links,
        grounding_warnings,
        rejected_approaches,
        rejected_approaches_truncated,
    })
}

/// Convert validated [`PlannedSleepOp`]s into [`AtomicWriteOp`]s for single-commit atomic execution.
#[must_use]
pub fn planned_ops_to_atomic_batch(ops: &[PlannedSleepOp]) -> Vec<AtomicWriteOp> {
    let mut out = Vec::with_capacity(ops.len());
    for item in ops {
        match &item.op.kind {
            SleepDeltaOpKind::CreateNote { .. } => {
                out.push(AtomicWriteOp::Create {
                    locator: item.op.target.clone(),
                    content: item.merged_content.clone(),
                });
            }
            SleepDeltaOpKind::SupersedeNote {
                replacement_locator,
                ..
            } => {
                if let Some(rep) = &item.replacement_content {
                    out.push(AtomicWriteOp::Create {
                        locator: replacement_locator.clone(),
                        content: rep.clone(),
                    });
                }
                out.push(AtomicWriteOp::WriteCas {
                    locator: item.op.target.clone(),
                    expected_hash: item.op.expected_sha256.clone().unwrap_or_default(),
                    content: item.merged_content.clone(),
                });
            }
            _ => out.push(AtomicWriteOp::WriteCas {
                locator: item.op.target.clone(),
                expected_hash: item.op.expected_sha256.clone().unwrap_or_default(),
                content: item.merged_content.clone(),
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tb_cognition::ActualizationSummary;
    use tb_contracts::RevisionDigest;
    use tb_gardener::{
        DlpPolicy, EntropyPolicy, parse_sleep_delta_input_jsonl, screen_delta_input_dlp,
    };

    fn test_dlp() -> DlpEngine {
        DlpEngine::compile(&DlpPolicy {
            tier1_phrases: vec!["LEAKED_SECRET".to_owned()],
            tier1_regexes: Vec::new(),
            tier2_phrases: Vec::new(),
            tier2_regexes: Vec::new(),
            tier2_path_patterns: Vec::new(),
            redact_regexes: Vec::new(),
            entropy: EntropyPolicy {
                threshold: 8.0,
                min_len: 128,
            },
            allow_multimodal_cloud_egress: false,
            max_media_bytes: 1024,
            allowed_media_mimes: vec!["image/png".to_owned()],
        })
        .unwrap()
    }

    fn stub_snapshot() -> VaultSnapshot {
        let mut snap = VaultSnapshot::empty();
        let mut members = BTreeMap::new();
        members.insert(
            "svc".to_owned(),
            crate::MemberMeta {
                repo: "svc".to_owned(),
                root: "/tmp/svc".into(),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
        snap.members = Arc::new(members);
        let raw = "---\ntype: fact\ndescription: Auth flow\n---\n# Auth\nBody\n";
        let loc = Locator::new("svc", "facts/auth.md").unwrap();
        let doc = parse_document(raw.as_bytes()).unwrap();
        let sha = RevisionDigest::of_bytes(raw.as_bytes());
        snap.files.insert(
            loc.clone(),
            Arc::new(crate::IndexedFile {
                locator: loc,
                sha256: sha,
                short_hash: sha.to_hex()[..16].to_owned(),
                size_bytes: raw.len(),
                raw_text: raw.to_owned().into_boxed_str(),
                doc,
                description: Some("Auth flow".into()),
                declared_type: Some("fact".into()),
            }),
        );
        snap
    }

    fn empty_actualization() -> ActualizationQueueReport {
        ActualizationQueueReport {
            schema_version: "2brain.actualization/v1".to_owned(),
            as_of: None,
            from_ref: None,
            repo_filter: Some("svc".to_owned()),
            truncated: false,
            summary: ActualizationSummary::default(),
            items: Vec::new(),
        }
    }

    #[test]
    fn plan_sleep_cycle_hard_refuses_audit_only_and_control_files() {
        let snap = stub_snapshot();
        let dlp = test_dlp();
        let policy = SleepPolicy::default();
        let act = empty_actualization();
        let empty = BTreeSet::new();

        for target in ["AGENTS.md", ".2brain/sleep-policy.yaml", "workspace.yaml"] {
            let bad = SleepDeltaOp {
                op_id: "evil-1".to_owned(),
                target: Locator::new("svc", target).unwrap(),
                expected_sha256: None,
                risk_class: SleepRiskClass::SafeAuto,
                evidence: Vec::new(),
                rationale: "modify policy".to_owned(),
                kind: SleepDeltaOpKind::CreateNote {
                    content: "# hacked\n".to_owned(),
                    family: None,
                    note_kind: None,
                },
            };
            let err = plan_sleep_cycle(
                &snap,
                &SleepPlanInput {
                    repo: "svc",
                    policy: &policy,
                    actualization: &act,
                    screened_delta: None,
                    extra_ops: &[bad],
                    tombstones: &[],
                    verified_code_refs: &empty,
                    verified_commits: &empty,
                    corpus_bytes: Some(1_000_000),
                    safe_auto_mode: true,
                    allow_large_shrink: false,
                    strict_grounding: false,
                    dlp: &dlp,
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("policy/audit_only"),
                "target={target}"
            );
        }
    }

    #[test]
    fn plan_sleep_cycle_suppresses_tombstones_and_dedups_target_collisions() {
        let snap = stub_snapshot();
        let dlp = test_dlp();
        let policy = SleepPolicy::default();
        let act = empty_actualization();
        let empty = BTreeSet::new();
        let delta_raw = concat!(
            r#"{"kind":"meta","schema":"2brain.sleep-delta-input/v1","producer":"test"}"#,
            "\n",
            r#"{"kind":"error_fix","error_signature":"EPIPE","root_cause":"closed","fix":"retry","citation":"c1:2"}"#,
            "\n"
        );
        let parsed = parse_sleep_delta_input_jsonl(delta_raw).unwrap();
        let screened = screen_delta_input_dlp(&parsed, &dlp);
        let ts = vec![SleepTombstoneRecord {
            schema_version: crate::SLEEP_TOMBSTONE_SCHEMA_VERSION.to_owned(),
            key: SleepTombstoneKey::ErrorSignature {
                error_signature: "EPIPE".to_owned(),
            },
            reason: "noise".to_owned(),
            cycle_id: Some("c0".to_owned()),
            recorded_unix_ms: 1,
        }];
        let plan = plan_sleep_cycle(
            &snap,
            &SleepPlanInput {
                repo: "svc",
                policy: &policy,
                actualization: &act,
                screened_delta: Some(&screened),
                extra_ops: &[],
                tombstones: &ts,
                verified_code_refs: &empty,
                verified_commits: &empty,
                corpus_bytes: Some(1_000_000),
                safe_auto_mode: false,
                allow_large_shrink: false,
                strict_grounding: false,
                dlp: &dlp,
            },
        )
        .unwrap();
        assert_eq!(plan.tombstone_suppressed_count, 1);
        assert!(plan.staged_review_ops.is_empty());
    }

    fn run_plan_with(
        snap: &VaultSnapshot,
        screened: Option<&ScreenedDeltaInput>,
        extra_ops: &[SleepDeltaOp],
        strict_grounding: bool,
    ) -> Result<SleepCyclePlan, AppError> {
        let dlp = test_dlp();
        let policy = SleepPolicy::default();
        let act = empty_actualization();
        let empty = BTreeSet::new();
        plan_sleep_cycle(
            snap,
            &SleepPlanInput {
                repo: "svc",
                policy: &policy,
                actualization: &act,
                screened_delta: screened,
                extra_ops,
                tombstones: &[],
                verified_code_refs: &empty,
                verified_commits: &empty,
                corpus_bytes: Some(1_000_000),
                safe_auto_mode: false,
                allow_large_shrink: false,
                strict_grounding,
                dlp: &dlp,
            },
        )
    }

    fn insert_test_note(
        snap: &mut VaultSnapshot,
        path: &str,
        raw: &str,
        (desc, kind): (&str, &str),
    ) {
        let loc = Locator::new("svc", path).unwrap();
        let doc = parse_document(raw.as_bytes()).unwrap();
        let sha = RevisionDigest::of_bytes(raw.as_bytes());
        snap.files.insert(
            loc.clone(),
            Arc::new(crate::IndexedFile {
                locator: loc,
                sha256: sha,
                short_hash: sha.to_hex()[..16].to_owned(),
                size_bytes: raw.len(),
                raw_text: raw.to_owned().into_boxed_str(),
                doc,
                description: Some(desc.into()),
                declared_type: Some(kind.into()),
            }),
        );
    }

    #[test]
    fn w49a_claim_grounding_warns_by_default_and_fails_closed_under_strict_grounding() {
        let snap = stub_snapshot();
        let dlp = test_dlp();
        let delta_raw = concat!(
            r#"{"kind":"meta","schema":"2brain.sleep-delta-input/v1","producer":"test"}"#,
            "\n",
            r#"{"kind":"delta","role":"user","content":"Observed 2200 ms latency on http://localhost:8080 with 0o600 socket and 100 steps","citation":"c9:1"}"#,
            "\n"
        );
        let screened =
            screen_delta_input_dlp(&parse_sleep_delta_input_jsonl(delta_raw).unwrap(), &dlp);
        let extra = SleepDeltaOp {
            op_id: "op-halluc".to_owned(),
            target: Locator::new("svc", "inbox/summary.md").unwrap(),
            expected_sha256: None,
            risk_class: SleepRiskClass::RequiresReview,
            evidence: vec![EvidenceCitation {
                kind: EvidenceKind::Transcript,
                ref_id: "c9:1".to_owned(),
                quote_sha256: None,
            }],
            rationale: "consolidate metrics".to_owned(),
            kind: SleepDeltaOpKind::CreateNote {
                content: "---\ntype: note\ndescription: Latency 2200ms on port 8080\n---\n# Metrics\n\nSocket 0600, ran 100 steps, p99 450ms and 0777.\n".to_owned(),
                family: None,
                note_kind: Some("note".to_owned()),
            },
        };

        let plan =
            run_plan_with(&snap, Some(&screened), std::slice::from_ref(&extra), false).unwrap();
        let keys: Vec<&str> = plan.grounding_warnings[0]
            .ungrounded_claims
            .iter()
            .map(|c| c.canonical.as_str())
            .collect();
        assert_eq!(keys, vec!["450ms", "octal:0777"]);

        let err = run_plan_with(&snap, Some(&screened), &[extra], true).unwrap_err();
        assert!(err.to_string().contains(tb_gardener::ERR_UNGROUNDED_CLAIMS));
        assert!(err.to_string().contains("450ms"));
    }

    #[test]
    fn w49b_rejected_approach_preserved_from_agy_dream_export_and_surfaced_in_recall() {
        let mut snap = stub_snapshot();
        let dlp = test_dlp();
        let delta_raw = concat!(
            r#"{"kind":"meta","schema":"agy-dream.export/v1","producer":"agy-dream"}"#,
            "\n",
            r#"{"kind":"delta","role":"rejected_approach","content":"Avoid regex-automata lookbehind for claim grounding — unsupported without fancy-regex","citation":"sess49:3","ts":"2026-12-19"}"#,
            "\n"
        );
        let screened =
            screen_delta_input_dlp(&parse_sleep_delta_input_jsonl(delta_raw).unwrap(), &dlp);
        let plan = run_plan_with(&snap, Some(&screened), &[], false).unwrap();
        let op = &plan.staged_review_ops[0];
        assert!(op.op.target.path.starts_with("inbox/rejected-approach-"));
        assert!(op.merged_content.contains("status: active"));
        assert!(op.merged_content.contains("rejected_at: \"2026-12-19\""));
        assert_eq!(plan.rejected_approaches.len(), 1);

        insert_test_note(
            &mut snap,
            &op.op.target.path,
            &op.merged_content,
            ("Rejected approach: regex-automata lookbehind", "note"),
        );
        insert_test_note(
            &mut snap,
            "inbox/hidden-rejected.md",
            "---\ntype: rejected_approach\nstatus: rejected\nrationale: hidden\n---\n# Hidden\nregex-automata lookbehind\n",
            ("hidden", "rejected_approach"),
        );
        let empty_locs = BTreeSet::new();
        let query_rej = |repo: Option<&str>, as_of: Option<&str>| {
            crate::fpa::collect_matching_rejected_approaches(
                &snap,
                &crate::fpa::RejectedRecallQuery {
                    query: "regex lookbehind grounding",
                    repo,
                    fpa: crate::FpaOptions::default(),
                    validated_as_of: as_of,
                    not_yet_known_locs: &empty_locs,
                    active_as_of_locs: &empty_locs,
                    linked_from: None,
                    limit: 5,
                },
            )
        };
        let hits = query_rej(Some("svc"), None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, op.op.target.path);
        assert!(query_rej(Some("svc"), Some("2026-12-01")).is_empty());
        assert!(query_rej(Some("other"), None).is_empty());
    }
}
