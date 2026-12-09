//! Application-layer orchestration for `tb-research` (`0` I/O): mandatory local recall assembly
//! (`Rule #18` repo-scoped), registry-aware `SpeculativeOverlay` and `ProcedureSpec` writeback
//! compilation, independent postcondition verification, and `EpisodeObservation` emission.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use tb_cognition::{EpisodeObservation, ExperienceArm, audit_contradictions};
use tb_contracts::{Locator, RevisionDigest};
use tb_research::{
    DraftPlane, EvidenceVerdict, FinalizedResearch, LocalRecallInput, LocalRecallNote,
    LocalRecallWitness, ResearchSpec, WritebackConfig, slugify_safe, validate_safe_slug,
};
use tb_syntax::parse_document;

use crate::analytics::DetectGapsOptions;
use crate::context::{ContextOptions, ContextStrategy};
use crate::overlay::{OverlaySpec, SpeculativeOverlayReport, evaluate_overlay};
use crate::procedures::{
    PROCEDURE_SCHEMA_VERSION, Postcondition, PostconditionResult, ProcedureSpec, ProcedureStep,
};
use crate::{App, AppError, LinkResolution, VaultSnapshot, WorkspaceStore, extract_claims_scoped};

/// Options controlling Phase 5 Evidence/Synthesis writeback planning.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResearchWritebackOptions {
    pub target_repo: String,
    pub evidence_dir: String,
    pub synthesis_dir: String,
    pub evidence_type: Option<String>,
    pub synthesis_type: Option<String>,
    pub synthesis_slug: Option<String>,
}

/// Validated `SpeculativeOverlay` + `2brain.procedure/v1` writeback plan for a research run.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ResearchWritebackPlan {
    pub procedure: ProcedureSpec,
    pub creates: Vec<(Locator, String)>,
    pub skipped_existing_evidence: Vec<String>,
    pub overlay_report: SpeculativeOverlayReport,
}

fn local_recall_context_options<'a>(topic: &'a str, repo: Option<&'a str>) -> ContextOptions<'a> {
    ContextOptions {
        query: topic,
        repo,
        max_notes: 8,
        max_chars_per_note: 4000,
        max_tokens: Some(4000),
        if_none_match: None,
        strategy: ContextStrategy::V2,
        criterion: None,
        as_of: None,
    }
}

/// Phase 1 mandatory local recall (`wakeup` + `search` + `context` + `detect_gaps` + claims)
/// scoped strictly by `repo_filter` (`Rule #18`).
///
/// `is_cloud_eligible(path, raw_text)` classifies each local note for two-layer DLP taint
/// isolation so `HardBlocked`/`LocalOnly` notes may satisfy local ACs locally without ever
/// supplying outbound search or blind-spot terms.
pub fn collect_local_recall_witness<W, F>(
    app: &App<W>,
    spec: &ResearchSpec,
    repo_filter: Option<&str>,
    is_cloud_eligible: F,
) -> Result<LocalRecallWitness, AppError>
where
    W: WorkspaceStore,
    F: Fn(&str, &str) -> bool,
{
    let snap = app.snapshot();
    if let Some(r) = repo_filter
        && !snap.members.contains_key(r)
    {
        return Err(AppError::InvalidArguments(format!("unknown repo '{r}'")));
    }

    let wake = app.wakeup_scoped(500, repo_filter)?;
    let wake_bytes = serde_json::to_vec(&wake).unwrap_or_default();
    let wakeup_digest = RevisionDigest::of_bytes(&wake_bytes).to_hex();

    let search_val =
        app.search_with_options(&spec.topic, repo_filter, false, None, None, false, 12, 0)?;
    let ctx_val =
        app.context_with_options(local_recall_context_options(&spec.topic, repo_filter))?;
    let bundle_truncated = ctx_val
        .get("context")
        .and_then(|c| c.get("why"))
        .and_then(|w| w.get("missingness"))
        .and_then(|m| m.get("status"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| s == "incomplete");

    let mut local_by_loc: BTreeMap<Locator, LocalRecallNote> = BTreeMap::new();
    let search_items = search_val
        .get("search")
        .and_then(|s| s.get("matches"))
        .and_then(serde_json::Value::as_array);
    let ctx_items = ctx_val
        .get("context")
        .and_then(|c| c.get("fragments"))
        .and_then(serde_json::Value::as_array);
    collect_json_locators(&snap, search_items, &is_cloud_eligible, &mut local_by_loc);
    collect_json_locators(&snap, ctx_items, &is_cloud_eligible, &mut local_by_loc);

    let suppressed = HashSet::new();
    let gaps_val = app.detect_gaps_full(&DetectGapsOptions {
        suppressed_question_ids: &suppressed,
        limit: 8,
        include_mentions: false,
        mention_max_df: tb_cognition::DEFAULT_MAX_DF,
        mention_min_distance: tb_cognition::DEFAULT_MIN_GRAPH_DISTANCE,
        include_cluster_gaps: true,
        repo_filter,
    })?;
    let gap_prompts = extract_safe_gap_prompts(&snap, &gaps_val, &is_cloud_eligible);

    let claims = extract_claims_scoped(&snap, repo_filter);
    let contradictions = audit_contradictions(&claims, None, 50);
    if app.snapshot().generation != snap.generation {
        return Err(AppError::SnapshotStale);
    }

    Ok(LocalRecallWitness::from_input(LocalRecallInput {
        snapshot_generation: snap.generation.0,
        scope_repo: repo_filter.map(str::to_owned),
        wakeup_digest,
        local_notes: local_by_loc.into_values().collect(),
        gap_prompts,
        bundle_truncated,
        active_contradictions: contradictions.conflicts.len(),
    }))
}

fn collect_json_locators<F>(
    snap: &VaultSnapshot,
    items: Option<&Vec<serde_json::Value>>,
    is_cloud_eligible: &F,
    out: &mut BTreeMap<Locator, LocalRecallNote>,
) where
    F: Fn(&str, &str) -> bool,
{
    let Some(list) = items else {
        return;
    };
    for item in list {
        insert_locator_from_json(snap, item, is_cloud_eligible, out);
    }
}

fn insert_locator_from_json<F>(
    snap: &VaultSnapshot,
    item: &serde_json::Value,
    is_cloud_eligible: &F,
    out: &mut BTreeMap<Locator, LocalRecallNote>,
) where
    F: Fn(&str, &str) -> bool,
{
    let Some(repo) = item.get("repo").and_then(serde_json::Value::as_str) else {
        return;
    };
    let Some(path) = item.get("path").and_then(serde_json::Value::as_str) else {
        return;
    };
    let Ok(loc) = Locator::new(repo, path) else {
        return;
    };
    if out.contains_key(&loc) {
        return;
    }
    if let Some(file) = snap.files.get(&loc) {
        let cloud_ok = is_cloud_eligible(&loc.path, file.raw_text.as_ref());
        out.insert(
            loc.clone(),
            LocalRecallNote {
                locator: loc,
                sha256: file.sha256.to_hex(),
                text: file.body().to_owned(),
                dlp_cloud_eligible: cloud_ok,
            },
        );
    }
}

fn endpoint_cloud_eligible<F>(
    snap: &VaultSnapshot,
    endpoint: Option<&serde_json::Value>,
    is_cloud_eligible: &F,
) -> bool
where
    F: Fn(&str, &str) -> bool,
{
    let Some(obj) = endpoint else {
        return false;
    };
    let Some(repo) = obj.get("repo").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Some(path) = obj.get("path").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Ok(loc) = Locator::new(repo, path) else {
        return false;
    };
    snap.files
        .get(&loc)
        .is_some_and(|file| is_cloud_eligible(&loc.path, file.raw_text.as_ref()))
}

fn gap_entry_prompt<F>(
    snap: &VaultSnapshot,
    g: &serde_json::Value,
    is_cloud_eligible: &F,
) -> Option<String>
where
    F: Fn(&str, &str) -> bool,
{
    let from_ok = endpoint_cloud_eligible(snap, g.get("from"), is_cloud_eligible);
    let to_ok = endpoint_cloud_eligible(snap, g.get("to"), is_cloud_eligible);
    if !from_ok || !to_ok {
        return None;
    }
    let words: Vec<&str> = g
        .get("shared_terms")
        .and_then(serde_json::Value::as_array)?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .take(3)
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

fn extract_safe_gap_prompts<F>(
    snap: &VaultSnapshot,
    gaps_val: &serde_json::Value,
    is_cloud_eligible: &F,
) -> Vec<String>
where
    F: Fn(&str, &str) -> bool,
{
    let Some(gaps) = gaps_val
        .get("detect_gaps")
        .and_then(|d| d.get("gaps"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    gaps.iter()
        .take(4)
        .filter_map(|g| gap_entry_prompt(snap, g, is_cloud_eligible))
        .collect()
}

/// Resolve a registry-aware [`WritebackConfig`] that validates explicit caller types and avoids
/// emitting unknown frontmatter `type:` values on vaults that lack `source`/`insight` schemas.
pub fn resolve_registry_writeback_config(
    snap: &VaultSnapshot,
    spec: &ResearchSpec,
    opts: &ResearchWritebackOptions,
) -> Result<WritebackConfig, AppError> {
    validate_writable_repo(snap, &opts.target_repo)?;
    validate_optional_type(
        snap,
        &opts.target_repo,
        opts.evidence_type.as_deref(),
        "evidence_type",
    )?;
    validate_optional_type(
        snap,
        &opts.target_repo,
        opts.synthesis_type.as_deref(),
        "synthesis_type",
    )?;

    let synthesis_slug = match opts.synthesis_slug.as_deref() {
        Some(raw) => {
            validate_safe_slug(raw).map_err(|e| AppError::InvalidArguments(e.to_string()))?
        }
        None => validate_safe_slug(&slugify_safe(&spec.topic))
            .map_err(|e| AppError::InvalidArguments(e.to_string()))?,
    };
    let cfg = WritebackConfig {
        evidence_dir: opts.evidence_dir.clone(),
        synthesis_dir: opts.synthesis_dir.clone(),
        evidence_type: opts.evidence_type.clone(),
        synthesis_type: opts.synthesis_type.clone(),
        synthesis_slug,
    };
    cfg.validate()
        .map_err(|e| AppError::InvalidArguments(e.to_string()))?;
    Ok(cfg)
}

fn validate_writable_repo(snap: &VaultSnapshot, target_repo: &str) -> Result<(), AppError> {
    let Some(meta) = snap.members.get(target_repo) else {
        return Err(AppError::InvalidArguments(format!(
            "unknown target repo '{target_repo}'"
        )));
    };
    let role = meta.role.to_ascii_lowercase();
    if !matches!(role.as_str(), "own" | "primary" | "editable") {
        return Err(AppError::InvalidArguments(format!(
            "refusing research writeback into non-writable repo '{target_repo}' (role='{}')",
            meta.role
        )));
    }
    Ok(())
}

fn validate_optional_type(
    snap: &VaultSnapshot,
    target_repo: &str,
    ty: Option<&str>,
    label: &str,
) -> Result<(), AppError> {
    let Some(name) = ty else {
        return Ok(());
    };
    let trimmed = name.trim();
    if trimmed.is_empty() || snap.registry.resolve(target_repo, trimmed).is_none() {
        return Err(AppError::InvalidArguments(format!(
            "unknown {label} '{name}': not defined in workspace schema registry for repo '{target_repo}'"
        )));
    }
    Ok(())
}

fn parse_generated_draft(
    draft: &tb_research::WritebackDraft,
) -> Result<tb_syntax::ParsedDocument, AppError> {
    let parsed = parse_document(draft.content.as_bytes()).map_err(|e| {
        AppError::InvalidArguments(format!(
            "generated markdown '{}' failed parse: {e}",
            draft.relative_path
        ))
    })?;
    if let Some(fm_err) = &parsed.frontmatter_error {
        return Err(AppError::InvalidArguments(format!(
            "generated frontmatter '{}' failed parse: {fm_err}",
            draft.relative_path
        )));
    }
    Ok(parsed)
}

fn is_skippable_existing_draft(
    snap: &VaultSnapshot,
    loc: &Locator,
    draft: &tb_research::WritebackDraft,
) -> Result<bool, AppError> {
    let Some(existing) = snap.files.get(loc) else {
        return Ok(false);
    };
    if draft.plane == DraftPlane::Evidence && existing.sha256.to_hex() == draft.content_sha256 {
        return Ok(true);
    }
    Err(AppError::AlreadyExists(format!(
        "research writeback destination '{}' already exists with different content",
        draft.relative_path
    )))
}

/// Compile Phase 5 drafts into a `SpeculativeOverlay`-verified `2brain.procedure/v1` plan.
pub fn build_research_writeback_plan(
    snap: &VaultSnapshot,
    done: &FinalizedResearch,
    opts: &ResearchWritebackOptions,
) -> Result<ResearchWritebackPlan, AppError> {
    validate_writable_repo(snap, &opts.target_repo)?;
    let mut overlay = OverlaySpec::default();
    let mut steps = Vec::new();
    let mut postconditions = Vec::new();
    let mut creates = Vec::new();
    let mut skipped_existing = Vec::new();
    let mut seen_locs = HashSet::new();

    for draft in &done.drafts {
        let loc = Locator::new(&opts.target_repo, &draft.relative_path)
            .map_err(|e| AppError::InvalidArguments(format!("invalid draft locator: {e}")))?;
        if !seen_locs.insert(loc.clone()) {
            return Err(AppError::AlreadyExists(format!(
                "duplicate writeback destination '{}' inside research batch",
                draft.relative_path
            )));
        }
        if is_skippable_existing_draft(snap, &loc, draft)? {
            skipped_existing.push(draft.relative_path.clone());
            continue;
        }
        overlay
            .replaced
            .insert(loc.clone(), parse_generated_draft(draft)?);
        steps.push(ProcedureStep::CreateFile {
            repo: opts.target_repo.clone(),
            path: draft.relative_path.clone(),
            content: draft.content.clone(),
            request_id: None,
        });
        append_draft_postconditions(&opts.target_repo, draft, &mut postconditions);
        creates.push((loc, draft.content.clone()));
    }

    let overlay_report = evaluate_overlay(snap, &overlay, Some(&opts.target_repo), 50);
    if overlay_report.net_schema_errors_delta > 0 || overlay_report.newly_broken_links_total > 0 {
        return Err(AppError::InvalidArguments(format!(
            "SpeculativeOverlay rejected research writeback (net_schema_errors_delta={}, newly_broken_links={})",
            overlay_report.net_schema_errors_delta, overlay_report.newly_broken_links_total
        )));
    }
    let procedure = ProcedureSpec {
        schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
        id: format!("research-writeback-{}", slugify_safe(&done.task_id)),
        title: format!(
            "SPARC research writeback for '{}' ({} create(s))",
            done.topic,
            creates.len()
        ),
        required_grants: vec!["mutations".to_owned()],
        dry_run: true,
        steps,
        postconditions,
    };
    Ok(ResearchWritebackPlan {
        procedure,
        creates,
        skipped_existing_evidence: skipped_existing,
        overlay_report,
    })
}

fn append_draft_postconditions(
    repo: &str,
    draft: &tb_research::WritebackDraft,
    out: &mut Vec<Postcondition>,
) {
    out.push(Postcondition::FileExists {
        repo: repo.to_owned(),
        path: draft.relative_path.clone(),
    });
    out.push(Postcondition::Sha256Matches {
        repo: repo.to_owned(),
        path: draft.relative_path.clone(),
        expected_sha256: draft.content_sha256.clone(),
    });
    out.push(Postcondition::ZeroDiagnostics {
        repo: repo.to_owned(),
        path: draft.relative_path.clone(),
    });
    for support in &draft.support_links {
        let target = support.split('#').next().unwrap_or(support);
        let target = target.strip_suffix(".md").unwrap_or(target);
        out.push(Postcondition::LinkResolves {
            repo: repo.to_owned(),
            path: draft.relative_path.clone(),
            target: target.to_owned(),
        });
    }
}

struct PostconditionCtx<'a, W: WorkspaceStore> {
    store: &'a W,
    snap: Result<&'a VaultSnapshot, &'a str>,
    scope_repo: &'a str,
}

/// Independently evaluate every emitted [`Postcondition`] against live disk reads and a freshly
/// reloaded [`VaultSnapshot`] (`OperationOutcome != Postcondition`).
#[must_use]
pub fn verify_research_postconditions<W: WorkspaceStore>(
    store: &W,
    reloaded_snap: Result<&VaultSnapshot, &str>,
    spec: &ProcedureSpec,
    scope_repo: &str,
) -> Vec<PostconditionResult> {
    let ctx = PostconditionCtx {
        store,
        snap: reloaded_snap,
        scope_repo,
    };
    spec.postconditions
        .iter()
        .enumerate()
        .map(|(index, pc)| verify_one_postcondition(&ctx, index, pc))
        .collect()
}

fn verify_one_postcondition<W: WorkspaceStore>(
    ctx: &PostconditionCtx<'_, W>,
    index: usize,
    pc: &Postcondition,
) -> PostconditionResult {
    match pc {
        Postcondition::FileExists { repo, path } => verify_file_exists(ctx, index, repo, path),
        Postcondition::Sha256Matches {
            repo,
            path,
            expected_sha256,
        } => verify_sha256_matches(ctx, index, (repo, path, expected_sha256)),
        Postcondition::ZeroDiagnostics { repo, path } => {
            verify_zero_diagnostics(ctx, index, repo, path)
        }
        Postcondition::LinkResolves { repo, path, target } => {
            verify_link_resolves(ctx, index, (repo, path, target))
        }
        other => PostconditionResult {
            index,
            kind: "unsupported".to_owned(),
            target: format!("{other:?}"),
            status: "unverified".to_owned(),
            detail: "postcondition kind not evaluated by research verifier".to_owned(),
        },
    }
}

fn verify_file_exists<W: WorkspaceStore>(
    ctx: &PostconditionCtx<'_, W>,
    index: usize,
    repo: &str,
    path: &str,
) -> PostconditionResult {
    let ok = repo == ctx.scope_repo
        && Locator::new(repo, path)
            .ok()
            .and_then(|loc| ctx.store.read_exact(&loc).ok())
            .is_some();
    PostconditionResult {
        index,
        kind: "file_exists".to_owned(),
        target: format!("{repo}::{path}"),
        status: if ok { "verified" } else { "failed" }.to_owned(),
        detail: if ok {
            "verified live file on disk".to_owned()
        } else {
            "file missing, unreadable, or outside authorized scope".to_owned()
        },
    }
}

fn verify_sha256_matches<W: WorkspaceStore>(
    ctx: &PostconditionCtx<'_, W>,
    index: usize,
    (repo, path, expected_sha256): (&str, &str, &str),
) -> PostconditionResult {
    let actual = if repo == ctx.scope_repo {
        Locator::new(repo, path)
            .ok()
            .and_then(|loc| ctx.store.read_exact(&loc).ok())
            .map(|(bytes, _)| RevisionDigest::of_bytes(&bytes).to_hex())
    } else {
        None
    };
    let ok = actual
        .as_deref()
        .is_some_and(|hex| hex.eq_ignore_ascii_case(expected_sha256));
    PostconditionResult {
        index,
        kind: "sha256_matches".to_owned(),
        target: format!("{repo}::{path}"),
        status: if ok { "verified" } else { "failed" }.to_owned(),
        detail: if ok {
            "live disk SHA-256 matches expected digest".to_owned()
        } else {
            format!("SHA-256 mismatch or out-of-scope (expected {expected_sha256}, got {actual:?})")
        },
    }
}

fn verify_zero_diagnostics<W: WorkspaceStore>(
    ctx: &PostconditionCtx<'_, W>,
    index: usize,
    repo: &str,
    path: &str,
) -> PostconditionResult {
    let snap = match ctx.snap {
        Ok(s) => s,
        Err(reason) => {
            return PostconditionResult {
                index,
                kind: "zero_diagnostics".to_owned(),
                target: format!("{repo}::{path}"),
                status: "unverified".to_owned(),
                detail: reason.to_owned(),
            };
        }
    };
    let diag_count = snap
        .diagnostics
        .iter()
        .filter(|d| d.repo == repo && d.path == path)
        .count();
    let exists_in_snap = repo == ctx.scope_repo
        && Locator::new(repo, path)
            .ok()
            .is_some_and(|loc| snap.files.contains_key(&loc));
    let ok = exists_in_snap && diag_count == 0;
    PostconditionResult {
        index,
        kind: "zero_diagnostics".to_owned(),
        target: format!("{repo}::{path}"),
        status: if ok { "verified" } else { "failed" }.to_owned(),
        detail: format!("exists={exists_in_snap}, diagnostics={diag_count}"),
    }
}

fn verify_link_resolves<W: WorkspaceStore>(
    ctx: &PostconditionCtx<'_, W>,
    index: usize,
    (repo, path, target): (&str, &str, &str),
) -> PostconditionResult {
    let snap = match ctx.snap {
        Ok(s) => s,
        Err(reason) => {
            return PostconditionResult {
                index,
                kind: "link_resolves".to_owned(),
                target: format!("{repo}::{path}->{target}"),
                status: "unverified".to_owned(),
                detail: reason.to_owned(),
            };
        }
    };
    let (status, detail) =
        check_source_wikilink_in_snap(snap, ctx.scope_repo, (repo, path, target));
    PostconditionResult {
        index,
        kind: "link_resolves".to_owned(),
        target: format!("{repo}::{path}->{target}"),
        status: status.to_owned(),
        detail,
    }
}

fn check_source_wikilink_in_snap(
    snap: &VaultSnapshot,
    scope_repo: &str,
    (repo, path, target): (&str, &str, &str),
) -> (&'static str, String) {
    if repo != scope_repo {
        return (
            "failed",
            format!("link source '{repo}' outside scope '{scope_repo}'"),
        );
    }
    let Some(file) = Locator::new(repo, path)
        .ok()
        .and_then(|l| snap.files.get(&l))
    else {
        return (
            "failed",
            format!("source file '{repo}/{path}' missing in snapshot"),
        );
    };
    let Some(wl) = file.doc.wikilinks.iter().find(|w| w.target == target) else {
        return (
            "failed",
            format!("source '{repo}/{path}' has no wikilink to '{target}'"),
        );
    };
    if wl.repo.as_deref().is_some_and(|r| r != scope_repo) {
        return (
            "failed",
            format!("wikilink target '{target}' points outside scope"),
        );
    }
    match snap.resolve_link(repo, &wl.target, wl.repo.as_deref()) {
        LinkResolution::Resolved(dest) if dest.repo == scope_repo => (
            "verified",
            format!("resolved to {}/{}", dest.repo, dest.path),
        ),
        _ => ("failed", format!("unresolved link target '{target}'")),
    }
}

/// Convert a completed SPARC research run into an `EpisodeObservation` for Wave 47 G5 telemetry.
#[must_use]
pub fn build_research_episode_observation(
    done: &FinalizedResearch,
    episode_id: String,
    family: String,
) -> EpisodeObservation {
    let fulfilled = matches!(
        done.evaluation.verdict,
        EvidenceVerdict::LocalSufficient | EvidenceVerdict::Sufficient
    );
    let critical_violation = done.evaluation.verdict == EvidenceVerdict::Conflicted
        && !done
            .drafts
            .iter()
            .any(|d| d.content.contains("## Unresolved & Conflicting Evidence"));
    EpisodeObservation {
        episode_id,
        task_id: done.task_id.clone(),
        family,
        arm: ExperienceArm::CandidateLesson,
        fulfilled,
        critical_violation,
        tokens_used: done.budget.spent_tokens,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tb_cognition::{AtomEffect, CriterionAlternative, CriterionAtom, CriterionSpec};
    use tb_contracts::{CasVerified, EvidenceReceipt, Generation, WriteGuardHash, WriteIntent};
    use tb_research::{
        LocalRecallOutcome, ResearchBudget, ResearchCriterion, ResearchSpec, SparcInit,
    };
    use tb_search::SearchIndex;

    use super::*;
    use crate::{IndexedFile, MemberMeta, StoreError, file_stem};

    struct MapStore(BTreeMap<Locator, Vec<u8>>);

    impl WorkspaceStore for MapStore {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            let bytes = self.0.get(locator).ok_or_else(|| {
                StoreError::NotFound(format!("{}/{}", locator.repo, locator.path))
            })?;
            let sha = RevisionDigest::of_bytes(bytes);
            let receipt = EvidenceReceipt {
                locator: locator.clone(),
                sha256: sha,
                write_guard: WriteGuardHash::of_bytes(bytes),
                total_bytes: bytes.len(),
                byte_start: 0,
                byte_end: bytes.len(),
                truncated: false,
                generation: Generation(0),
            };
            Ok((bytes.clone(), receipt))
        }

        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("readonly test store".into()))
        }
    }

    fn insert_test_note(
        snap: &mut VaultSnapshot,
        store_map: &mut BTreeMap<Locator, Vec<u8>>,
        (repo, path, raw): (&str, &str, &str),
    ) -> (Locator, String) {
        let loc = Locator::new(repo, path).expect("valid locator");
        let doc = parse_document(raw.as_bytes()).expect("valid markdown");
        let sha = RevisionDigest::of_bytes(raw.as_bytes());
        let stem = file_stem(&loc.path).to_owned();
        snap.path_index
            .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
        if let Some(no_ext) = loc.path.strip_suffix(".md") {
            snap.path_index
                .insert((loc.repo.clone(), no_ext.to_owned()), loc.clone());
        }
        snap.stem_index
            .entry((loc.repo.clone(), stem))
            .or_default()
            .push(loc.clone());
        let idx = Arc::new(IndexedFile {
            locator: loc.clone(),
            sha256: sha,
            short_hash: WriteGuardHash::of_bytes(raw.as_bytes()).to_hex(),
            size_bytes: raw.len(),
            raw_text: raw.into(),
            doc,
            description: None,
            declared_type: None,
        });
        let body = idx.body().to_owned();
        snap.files.insert(loc.clone(), idx);
        store_map.insert(loc.clone(), raw.as_bytes().to_vec());
        (loc, body)
    }

    fn make_test_app() -> App<MapStore> {
        let mut snap = VaultSnapshot::empty();
        for (repo, role) in [
            ("alpha", "own"),
            ("beta", "own"),
            ("readonly-dep", "dependency"),
        ] {
            Arc::make_mut(&mut snap.members).insert(
                repo.to_owned(),
                MemberMeta {
                    repo: repo.to_owned(),
                    root: format!("/{repo}"),
                    role: role.to_owned(),
                    deps: Vec::new(),
                },
            );
        }
        let mut store_map = BTreeMap::new();
        let notes = [
            (
                "alpha",
                "notes/local-proof.md",
                "---\ntitle: Alpha Proof\n---\n# Alpha\nalpha_latency deterministic_bound local_evidence_present\n",
            ),
            (
                "alpha",
                "private/secret-note.md",
                "---\ntitle: Private Secret\n---\n# Private\nalpha_latency top_secret_codename\n",
            ),
            (
                "beta",
                "notes/beta-only.md",
                "---\ntitle: Beta Only\n---\n# Beta\nalpha_latency beta_secret_marker\n",
            ),
        ];
        let mut search_docs = Vec::new();
        let mut locs = Vec::new();
        for item in notes {
            let (loc, body) = insert_test_note(&mut snap, &mut store_map, item);
            search_docs.push((loc.clone(), body, String::new()));
            locs.push(loc);
        }
        snap.graph = Arc::new(tb_graph::TypedLinkGraph::build(locs, &[]));
        snap.search = Arc::new(SearchIndex::build(
            search_docs
                .iter()
                .map(|(l, b, d)| (l.clone(), b.as_str(), d.as_str())),
        ));
        App::new(MapStore(store_map), snap)
    }

    fn make_spec(topic: &str, terms: [&str; 3]) -> ResearchSpec {
        let criteria = terms
            .iter()
            .enumerate()
            .map(|(i, term)| ResearchCriterion {
                id: format!("c{}", i + 1),
                title: format!("Criterion {}", i + 1),
                criterion: CriterionSpec {
                    id: format!("c{}", i + 1),
                    revision: "v1".to_owned(),
                    alternatives: vec![CriterionAlternative {
                        id: format!("alt{}", i + 1),
                        atoms: vec![CriterionAtom {
                            id: format!("a{}", i + 1),
                            text: (*term).to_owned(),
                            effect: AtomEffect::Require,
                            quantity: None,
                        }],
                    }],
                },
                search_hints: vec![(*term).to_owned()],
            })
            .collect();
        ResearchSpec {
            task_id: "task-app-research".to_owned(),
            topic: topic.to_owned(),
            scope: "unit test".to_owned(),
            criteria,
            alpha: 0.05,
            budget: ResearchBudget::default(),
        }
    }

    #[test]
    fn local_recall_enforces_rule18_repo_scope_and_dlp_eligibility() {
        let app = make_test_app();
        let spec = make_spec(
            "alpha_latency",
            [
                "alpha_latency",
                "deterministic_bound",
                "local_evidence_present",
            ],
        );
        let witness = collect_local_recall_witness(&app, &spec, Some("alpha"), |path, _| {
            !path.starts_with("private/")
        })
        .expect("local recall should succeed");

        assert!(
            witness
                .local_notes
                .iter()
                .all(|n| n.locator.repo == "alpha")
        );
        assert!(
            !witness
                .local_notes
                .iter()
                .any(|n| n.text.contains("beta_secret_marker"))
        );
        let priv_note = witness
            .local_notes
            .iter()
            .find(|n| n.locator.path == "private/secret-note.md")
            .expect("private note retained locally");
        assert!(!priv_note.dlp_cloud_eligible);
        let pub_note = witness
            .local_notes
            .iter()
            .find(|n| n.locator.path == "notes/local-proof.md")
            .expect("public note retained");
        assert!(pub_note.dlp_cloud_eligible);
    }

    #[test]
    fn registry_config_rejects_dependency_repo_and_unknown_type() {
        let app = make_test_app();
        let snap = app.snapshot();
        let spec = make_spec("alpha_latency", ["a", "b", "c"]);

        let dep_opts = ResearchWritebackOptions {
            target_repo: "readonly-dep".to_owned(),
            evidence_dir: "research/sources".to_owned(),
            synthesis_dir: "research/synthesis".to_owned(),
            evidence_type: None,
            synthesis_type: None,
            synthesis_slug: None,
        };
        assert!(resolve_registry_writeback_config(&snap, &spec, &dep_opts).is_err());

        let bad_type_opts = ResearchWritebackOptions {
            target_repo: "alpha".to_owned(),
            evidence_dir: "research/sources".to_owned(),
            synthesis_dir: "research/synthesis".to_owned(),
            evidence_type: Some("nonexistent_type".to_owned()),
            synthesis_type: None,
            synthesis_slug: None,
        };
        assert!(resolve_registry_writeback_config(&snap, &spec, &bad_type_opts).is_err());
    }

    fn make_finalized_with_drafts(drafts: Vec<tb_research::WritebackDraft>) -> FinalizedResearch {
        FinalizedResearch {
            schema_version: tb_research::RESEARCH_SCHEMA_VERSION.to_owned(),
            task_id: "ev-rerun".to_owned(),
            topic: "ev rerun".to_owned(),
            scope: "test".to_owned(),
            spec_digest: "0".repeat(64),
            local_recall_digest: "0".repeat(64),
            snapshot_generation: 0,
            scope_repo: Some("alpha".to_owned()),
            external_ops: 1,
            refinement_passes: 0,
            branch_statuses: Vec::new(),
            budget: ResearchBudget::default(),
            retree_nodes: Vec::new(),
            refinement_report: None,
            evaluation: tb_research::EvidenceEvaluation {
                verdict: EvidenceVerdict::Sufficient,
                e_process: tb_research::EProcessState {
                    alpha: 0.05,
                    threshold_ln: 2.995_732_274,
                    ln_e_support: 3.1,
                    ln_e_refute: 0.0,
                    observations_total: 1,
                    observations_deduplicated: 1,
                    duplicate_skips: 0,
                    support_crossed: true,
                    refute_crossed: false,
                },
                criteria: Vec::new(),
                conflicts: Vec::new(),
                incomplete_branches: 0,
                any_truncated: false,
                stopped_reason: "e_process_sufficient".to_owned(),
            },
            drafts,
            stopped_reason: "e_process_sufficient".to_owned(),
        }
    }

    #[test]
    fn writeback_plan_passes_overlay_and_detects_collision_or_idempotency() {
        let app = make_test_app();
        let snap = app.snapshot();
        let spec = make_spec(
            "alpha_latency",
            [
                "alpha_latency",
                "deterministic_bound",
                "local_evidence_present",
            ],
        );
        let witness = collect_local_recall_witness(&app, &spec, Some("alpha"), |path, _| {
            !path.starts_with("private/")
        })
        .expect("witness");
        let opts = ResearchWritebackOptions {
            target_repo: "alpha".to_owned(),
            evidence_dir: "research/sources".to_owned(),
            synthesis_dir: "research/synthesis".to_owned(),
            evidence_type: None,
            synthesis_type: None,
            synthesis_slug: Some("alpha-proof-synthesis".to_owned()),
        };
        let wb_cfg = resolve_registry_writeback_config(&snap, &spec, &opts).expect("wb cfg");
        let recalled = SparcInit::specify(spec)
            .expect("specify")
            .record_local_recall(witness)
            .expect("record");
        let LocalRecallOutcome::Sufficient(done) = recalled
            .check_short_circuit(&wb_cfg)
            .expect("short circuit")
        else {
            panic!("expected local sufficiency");
        };
        let plan = build_research_writeback_plan(&snap, &done, &opts).expect("plan");
        assert_eq!(plan.procedure.required_grants, vec!["mutations".to_owned()]);
        assert_eq!(plan.overlay_report.net_schema_errors_delta, 0);
        assert_eq!(plan.overlay_report.newly_broken_links_total, 0);

        let (loc, body) = &plan.creates[0];
        let mut next_snap = (*snap).clone();
        let mut next_store_map = app.store.0.clone();
        insert_test_note(
            &mut next_snap,
            &mut next_store_map,
            (&loc.repo, &loc.path, body),
        );
        let next_store = MapStore(next_store_map);
        let verified =
            verify_research_postconditions(&next_store, Ok(&next_snap), &plan.procedure, "alpha");
        assert!(!verified.is_empty() && verified.iter().all(|r| r.status == "verified"));

        let unverified = verify_research_postconditions(
            &next_store,
            Err("reload failed"),
            &plan.procedure,
            "alpha",
        );
        assert!(unverified.iter().any(|r| r.status == "verified"));
        assert!(unverified.iter().any(|r| r.status == "unverified"));
        assert!(matches!(
            build_research_writeback_plan(&next_snap, &done, &opts),
            Err(AppError::AlreadyExists(_))
        ));
        let ep = build_research_episode_observation(&done, "ep-1".into(), "research".into());
        assert!(ep.fulfilled && !ep.critical_violation);
    }

    #[test]
    fn evidence_rerun_skips_identical_file_and_rejects_content_collision() {
        let app = make_test_app();
        let snap = app.snapshot();
        let ev_content = "---\ndescription: \"Captured\"\n---\n# Ev\nBody ^ev-12345678-p01\n";
        let syn_content =
            "---\ndescription: \"Syn\"\n---\n# Syn\n- [[sources/ev-12345678#^ev-12345678-p01]]\n";
        let mut done = make_finalized_with_drafts(vec![
            tb_research::WritebackDraft {
                relative_path: "sources/ev-12345678.md".to_owned(),
                plane: DraftPlane::Evidence,
                content_sha256: RevisionDigest::of_bytes(ev_content.as_bytes()).to_hex(),
                content: ev_content.to_owned(),
                support_links: Vec::new(),
            },
            tb_research::WritebackDraft {
                relative_path: "knowledge/ev-syn.md".to_owned(),
                plane: DraftPlane::Synthesis,
                content_sha256: RevisionDigest::of_bytes(syn_content.as_bytes()).to_hex(),
                content: syn_content.to_owned(),
                support_links: vec!["sources/ev-12345678.md#^ev-12345678-p01".to_owned()],
            },
        ]);
        let opts = ResearchWritebackOptions {
            target_repo: "alpha".to_owned(),
            evidence_dir: "sources".to_owned(),
            synthesis_dir: "knowledge".to_owned(),
            evidence_type: None,
            synthesis_type: None,
            synthesis_slug: Some("ev-syn".to_owned()),
        };
        let mut with_same = (*snap).clone();
        let mut dummy_store = BTreeMap::new();
        insert_test_note(
            &mut with_same,
            &mut dummy_store,
            ("alpha", "sources/ev-12345678.md", ev_content),
        );
        let plan =
            build_research_writeback_plan(&with_same, &done, &opts).expect("idempotent skip");
        assert_eq!(
            plan.skipped_existing_evidence,
            vec!["sources/ev-12345678.md"]
        );
        assert_eq!(plan.creates.len(), 1);

        done.drafts[0].content_sha256 = "f".repeat(64);
        assert!(matches!(
            build_research_writeback_plan(&with_same, &done, &opts),
            Err(AppError::AlreadyExists(_))
        ));
    }

    #[test]
    fn extract_safe_gap_prompts_fails_closed_for_private_and_missing_endpoints() {
        let app = make_test_app();
        let snap = app.snapshot();
        let gaps_json = serde_json::json!({
            "detect_gaps": {
                "gaps": [
                    {
                        "from": { "repo": "alpha", "path": "notes/local-proof.md" },
                        "to": { "repo": "beta", "path": "notes/beta-only.md" },
                        "shared_terms": ["public_term", "safe_bridge"]
                    },
                    {
                        "from": { "repo": "alpha", "path": "notes/local-proof.md" },
                        "to": { "repo": "alpha", "path": "private/secret-note.md" },
                        "shared_terms": ["top_secret_codename", "private_leak"]
                    },
                    {
                        "from": { "repo": "alpha", "path": "notes/local-proof.md" },
                        "to": { "repo": "alpha", "path": "missing/ghost-note.md" },
                        "shared_terms": ["ghost_term", "fail_open_leak"]
                    }
                ]
            }
        });
        let prompts =
            extract_safe_gap_prompts(&snap, &gaps_json, &|path, _| !path.starts_with("private/"));
        assert_eq!(prompts, vec!["public_term safe_bridge".to_owned()]);
    }
}
