//! Claim-grounding witness indexing and `rejected_approach` summary/note helpers for `sleep.rs`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_gardener::{
    ERR_UNGROUNDED_CLAIMS, EvidenceCitation, EvidenceKind, GroundedClaim, GroundingStatus,
    ScreenedDeltaInput, ScreenedDeltaItem, SleepDeltaInputLine, SleepDeltaOp, SleepDeltaOpKind,
    SleepRiskClass, SleepTargetAuthority, verify_claim_grounding,
};
use tb_syntax::parse_document;

use crate::sleep_tombstones::SleepTombstoneKey;
use crate::{AppError, VaultSnapshot};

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

const MAX_PERSISTED_WITNESS_BYTES: usize = 8 * 1024;
const MAX_SLEEP_REJECTED_SUMMARIES: usize = 50;

/// Deduplicated citation-to-witness store (stores each delta item's text ONCE, avoiding
/// O(aliases * size) memory amplification, and binds `quote_sha256` to exact evidence digests).
pub(crate) struct CitationWitnessIndex {
    entries: Vec<(String, String)>,
    by_citation: BTreeMap<String, Vec<usize>>,
}

impl CitationWitnessIndex {
    pub(crate) fn from_screened(screened: Option<&ScreenedDeltaInput>) -> Self {
        let mut idx = Self {
            entries: Vec::new(),
            by_citation: BTreeMap::new(),
        };
        let Some(s) = screened else {
            return idx;
        };
        for item in &s.admitted {
            idx.insert_item(item);
        }
        idx
    }

    fn push_alias(&mut self, cit: &str, entry_idx: usize) {
        let slot = self.by_citation.entry(cit.trim().to_owned()).or_default();
        if !slot.contains(&entry_idx) {
            slot.push(entry_idx);
        }
    }

    fn insert_item(&mut self, item: &ScreenedDeltaItem) {
        let sha = item.normalized_text_sha256.clone();
        match &item.line {
            SleepDeltaInputLine::Delta {
                content,
                citation,
                citations,
                ..
            } => {
                let idx = self.entries.len();
                self.entries.push((sha, format!("{citation}\n{content}")));
                self.push_alias(citation, idx);
                for extra in citations {
                    self.push_alias(extra, idx);
                }
            }
            SleepDeltaInputLine::ErrorFix {
                error_signature,
                root_cause,
                fix,
                title,
                citation,
                ..
            } => {
                let idx = self.entries.len();
                let text = format!(
                    "{}\n{error_signature}\n{root_cause}\n{fix}",
                    title.as_deref().unwrap_or("")
                );
                self.entries.push((sha, text));
                if let Some(cit) = citation {
                    self.push_alias(cit, idx);
                }
            }
            SleepDeltaInputLine::Finding { id, detail, .. } => {
                let idx = self.entries.len();
                self.entries.push((sha, detail.clone()));
                self.push_alias(id, idx);
            }
            SleepDeltaInputLine::Meta { .. } => {}
        }
    }

    pub(crate) fn resolve<'a>(
        &'a self,
        ref_id: &str,
        quote_sha256: Option<&str>,
    ) -> Option<&'a str> {
        let indices = self.by_citation.get(ref_id)?;
        if let Some(want_sha) = quote_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            let first = *indices
                .iter()
                .find(|&&i| self.entries[i].0.eq_ignore_ascii_case(want_sha))?;
            return Some(self.entries[first].1.as_str());
        }
        // Fail closed on ambiguous citation collision when no `quote_sha256` disambiguates it.
        (indices.len() == 1).then(|| self.entries[indices[0]].1.as_str())
    }
}

pub(crate) struct GroundingCheckInput<'a> {
    pub(crate) op: &'a SleepDeltaOp,
    pub(crate) existing_text: Option<&'a str>,
    pub(crate) source_witness: Option<&'a str>,
    pub(crate) merged_content: &'a str,
    pub(crate) replacement_content: Option<&'a str>,
}

fn bound_persisted_witnesses(witnesses: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for &w in witnesses {
        let snippet: String = tb_gardener::extract_numeric_claims(w)
            .into_iter()
            .map(|c| c.raw)
            .collect::<Vec<_>>()
            .join(" ");
        if snippet.is_empty() {
            continue;
        }
        if used.saturating_add(snippet.len()) > MAX_PERSISTED_WITNESS_BYTES {
            break;
        }
        used += snippet.len();
        out.push(snippet);
    }
    out
}

fn push_evidence_witnesses<'a>(
    snap: &'a VaultSnapshot,
    citation_witnesses: &'a CitationWitnessIndex,
    op: &SleepDeltaOp,
    (witnesses, persist_sources): (&mut Vec<&'a str>, &mut Vec<&'a str>),
) {
    for ev in &op.evidence {
        let key = ev.ref_id.trim();
        match ev.kind {
            EvidenceKind::Transcript => {
                if let Some(text) = citation_witnesses.resolve(key, ev.quote_sha256.as_deref()) {
                    witnesses.push(text);
                    persist_sources.push(text);
                }
            }
            EvidenceKind::VaultNote => {
                if let Ok(loc) = Locator::new(&op.target.repo, key)
                    && let Some(f) = snap.files.get(&loc)
                {
                    witnesses.push(f.raw_text.as_ref());
                }
            }
            EvidenceKind::CodeRef | EvidenceKind::GitCommit => {}
        }
    }
}

pub(crate) fn check_op_numeric_claim_grounding(
    snap: &VaultSnapshot,
    citation_witnesses: &CitationWitnessIndex,
    input: &GroundingCheckInput<'_>,
) -> (Vec<GroundedClaim>, Vec<String>) {
    let mut witnesses: Vec<&str> = Vec::new();
    let mut persist_sources: Vec<&str> = Vec::new();
    if let Some(old) = input.existing_text {
        witnesses.push(old);
    }
    if let Some(src) = input.source_witness {
        witnesses.push(src);
        persist_sources.push(src);
    }
    push_evidence_witnesses(
        snap,
        citation_witnesses,
        input.op,
        (&mut witnesses, &mut persist_sources),
    );
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for text in std::iter::once(input.merged_content).chain(input.replacement_content) {
        for claim in verify_claim_grounding(text, &witnesses).ungrounded {
            if seen.insert(claim.canonical.clone()) {
                out.push(claim);
            }
        }
    }
    (out, bound_persisted_witnesses(&persist_sources))
}

pub(crate) fn collect_and_enforce_grounding_warnings(
    safe_auto_ops: &[PlannedSleepOp],
    staged_review_ops: &[PlannedSleepOp],
    strict_grounding: bool,
) -> Result<Vec<ClaimGroundingWarning>, AppError> {
    let warnings: Vec<ClaimGroundingWarning> = safe_auto_ops
        .iter()
        .chain(staged_review_ops.iter())
        .filter(|p| !p.grounding_warnings.is_empty())
        .map(|p| ClaimGroundingWarning {
            op_id: p.op.op_id.clone(),
            target: p.op.target.path.clone(),
            ungrounded_claims: p.grounding_warnings.clone(),
        })
        .collect();
    if strict_grounding && !warnings.is_empty() {
        let details: Vec<String> = warnings
            .iter()
            .map(|w| {
                let claims: Vec<&str> = w
                    .ungrounded_claims
                    .iter()
                    .map(|c| c.canonical.as_str())
                    .collect();
                format!("{} ({}): [{}]", w.op_id, w.target, claims.join(", "))
            })
            .collect();
        return Err(AppError::InvalidArguments(format!(
            "{ERR_UNGROUNDED_CLAIMS}: refusing consolidation with ungrounded numeric claims: {}",
            details.join("; ")
        )));
    }
    Ok(warnings)
}

pub(crate) fn format_rejected_temporal_lines(
    ts: Option<&str>,
    quote_yaml_scalar: fn(&str) -> String,
) -> String {
    let Some(raw_ts) = ts.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    match tb_cognition::parse_iso_date_prefix(raw_ts) {
        Some(iso) => format!(
            "observed_at: {iso}\nrejected_at: {}\n",
            quote_yaml_scalar(raw_ts)
        ),
        None => format!("rejected_at: {}\n", quote_yaml_scalar(raw_ts)),
    }
}

pub(crate) struct RejectedOpRequest<'a> {
    pub(crate) loc: Locator,
    pub(crate) idx: usize,
    pub(crate) item: &'a ScreenedDeltaItem,
    pub(crate) content: &'a str,
    pub(crate) citation: &'a str,
    pub(crate) ts: Option<&'a str>,
    pub(crate) sanitize_single_line: fn(&str) -> String,
    pub(crate) quote_yaml_scalar: fn(&str) -> String,
}

pub(crate) fn build_rejected_approach_op(
    snap: &VaultSnapshot,
    req: &RejectedOpRequest<'_>,
) -> SleepDeltaOp {
    let clean_cit = (req.sanitize_single_line)(req.citation);
    let type_line = if snap
        .registry
        .resolve(&req.loc.repo, "rejected_approach")
        .is_some()
    {
        "type: rejected_approach"
    } else {
        "type: note\nkind: rejected_approach"
    };
    let clean_title = req
        .content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(80).collect::<String>())
        .unwrap_or_else(|| format!("Rejected approach ({clean_cit})"));
    let desc = (req.quote_yaml_scalar)(&format!("Rejected approach (do not retry): {clean_title}"));
    let temporal = format_rejected_temporal_lines(req.ts, req.quote_yaml_scalar);
    let note = format!(
        "---\n{type_line}\ndescription: {desc}\nstatus: active\nfreshness: fresh\n{temporal}rationale: {}\nprovenance: {}\n---\n# Rejected Approach: {}\n\n> {}\n\n## Rationale (Do Not Retry)\n\n{}\n\n## Provenance\n\n- `{clean_cit}`\n",
        (req.quote_yaml_scalar)(req.content),
        (req.quote_yaml_scalar)(&clean_cit),
        (req.sanitize_single_line)(&clean_title),
        req.item.evidence_framing,
        req.content,
    );
    SleepDeltaOp {
        op_id: format!("delta-rej-{}", req.idx),
        target: req.loc.clone(),
        expected_sha256: None,
        risk_class: SleepRiskClass::RequiresReview,
        evidence: vec![EvidenceCitation {
            kind: EvidenceKind::Transcript,
            ref_id: req.citation.trim().to_owned(),
            quote_sha256: Some(req.item.normalized_text_sha256.clone()),
        }],
        rationale: format!("rejected architectural approach '{clean_cit}'"),
        kind: SleepDeltaOpKind::CreateNote {
            content: note,
            family: None,
            note_kind: Some("rejected_approach".to_owned()),
        },
    }
}

fn truncate_summary_field(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

fn fm_trimmed_string(
    fm: Option<&BTreeMap<String, tb_syntax::FrontmatterValue>>,
    key: &str,
) -> Option<String> {
    fm.and_then(|m| m.get(key))
        .and_then(tb_syntax::FrontmatterValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn summary_from_planned_op(p: &PlannedSleepOp) -> Option<RejectedApproachSummary> {
    let is_rej = matches!(
        &p.op.kind,
        SleepDeltaOpKind::CreateNote { note_kind: Some(k), .. }
            if k.eq_ignore_ascii_case("rejected_approach")
    );
    if !is_rej {
        return None;
    }
    let doc = parse_document(p.merged_content.as_bytes()).ok();
    let fm = doc.as_ref().and_then(|d| d.frontmatter.as_ref());
    let title = fm_trimmed_string(fm, "description")
        .map(|d| {
            d.strip_prefix("Rejected approach (do not retry):")
                .map(str::trim)
                .unwrap_or(&d)
                .to_owned()
        })
        .unwrap_or_else(|| p.op.rationale.clone());
    let rationale = fm_trimmed_string(fm, "rationale").unwrap_or_else(|| p.op.rationale.clone());
    let provenance = fm_trimmed_string(fm, "provenance")
        .or_else(|| p.op.evidence.first().map(|e| e.ref_id.clone()));
    Some(RejectedApproachSummary {
        target: p.op.target.path.clone(),
        title: truncate_summary_field(&title, 120),
        rationale: truncate_summary_field(&rationale, 280),
        provenance: provenance.map(|s| truncate_summary_field(&s, 128)),
        source: "cycle_staged".to_owned(),
    })
}

fn summary_from_vault_file(
    snap: &VaultSnapshot,
    loc: &Locator,
    file: &crate::IndexedFile,
) -> RejectedApproachSummary {
    let fm = file.doc.frontmatter.as_ref();
    let title = snap
        .recall_meta_for(loc)
        .title
        .unwrap_or_else(|| crate::file_stem(&loc.path).to_owned());
    let rationale = fm_trimmed_string(fm, "rationale")
        .or_else(|| file.description.clone())
        .unwrap_or_else(|| title.clone());
    RejectedApproachSummary {
        target: loc.path.clone(),
        title: truncate_summary_field(&title, 120),
        rationale: truncate_summary_field(&rationale, 280),
        provenance: fm_trimmed_string(fm, "provenance").map(|s| truncate_summary_field(&s, 128)),
        source: "vault_active".to_owned(),
    }
}

fn push_capped_summary(
    out: &mut Vec<RejectedApproachSummary>,
    seen_targets: &mut BTreeSet<String>,
    truncated: &mut bool,
    summary: RejectedApproachSummary,
) {
    if !seen_targets.insert(summary.target.clone()) {
        return;
    }
    if out.len() >= MAX_SLEEP_REJECTED_SUMMARIES {
        *truncated = true;
    } else {
        out.push(summary);
    }
}

fn is_active_vault_rejected_note(
    snap: &VaultSnapshot,
    repo: &str,
    loc: &Locator,
    file: &crate::IndexedFile,
) -> bool {
    loc.repo == repo
        && crate::fpa::is_rejected_approach_note(file)
        && !crate::fpa::is_fpa_excluded(&snap.recall_meta_for(loc), crate::FpaOptions::default())
}

pub(crate) fn collect_sleep_rejected_approaches(
    snap: &VaultSnapshot,
    repo: &str,
    safe_auto_ops: &[PlannedSleepOp],
    staged_review_ops: &[PlannedSleepOp],
) -> (Vec<RejectedApproachSummary>, bool) {
    let mut out = Vec::new();
    let mut seen_targets = BTreeSet::new();
    let mut truncated = false;
    let planned_summaries = safe_auto_ops
        .iter()
        .chain(staged_review_ops.iter())
        .filter_map(summary_from_planned_op);
    for summary in planned_summaries {
        push_capped_summary(&mut out, &mut seen_targets, &mut truncated, summary);
    }
    let vault_summaries = snap
        .files
        .iter()
        .filter(|(loc, file)| is_active_vault_rejected_note(snap, repo, loc, file))
        .map(|(loc, file)| summary_from_vault_file(snap, loc, file));
    for summary in vault_summaries {
        push_capped_summary(&mut out, &mut seen_targets, &mut truncated, summary);
    }
    (out, truncated)
}
