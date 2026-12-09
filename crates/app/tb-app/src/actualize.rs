//! Application-layer Knowledge Actualization Queue & Safe Hygiene Procedure Planning (`ADR-0014` Wave 44).

use std::collections::{BTreeMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use tb_cognition::{
    ACTUALIZATION_SCHEMA_VERSION, ActualizationAction, ActualizationItem, ActualizationNoteInput,
    ActualizationQueueReport, ActualizationRequest, CodeAnchorCheck, CodeAnchorRef,
    DecayPolicyParams, SourceHashDrift, audit_contradictions, build_actualization_queue,
    diff_snapshots, parse_iso_date_prefix,
};
use tb_contracts::{Generation, Locator};
use tb_syntax::{FrontmatterValue, parse_document};

use crate::procedures::{PROCEDURE_SCHEMA_VERSION, Postcondition, ProcedureSpec, ProcedureStep};
use crate::{
    App, AppError, ReviewDecision, VaultSnapshot, WorkspaceStore, search_doc, snapshot_node_meta,
};

/// Query parameters for [`App::actualization_queue`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ActualizationOptions<'a> {
    pub repo_filter: Option<&'a str>,
    pub as_of: Option<&'a str>,
    pub from_ref: Option<&'a str>,
    pub limit: usize,
    pub max_cascade_hops: usize,
}

/// Safe `2brain.procedure/v1` plan paired with quarantined items needing human/agent judgment.
#[derive(Clone, Debug, PartialEq)]
pub struct HygieneProcedurePlan {
    pub procedure: Option<ProcedureSpec>,
    pub safe_count: usize,
    pub quarantined: Vec<ActualizationItem>,
}

struct DriftCheckCtx<'a> {
    snap: &'a VaultSnapshot,
    owner: &'a Locator,
    repo_filter: Option<&'a str>,
}

/// Extract source-hash drifts (`source_hashes` mapping or `source_note`/`source` + `source_sha256`),
/// strictly confined to `repo_filter` when `Some` (Rule #18: never probe cross-repo files).
#[must_use]
pub fn extract_source_hash_drifts(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> Vec<SourceHashDrift> {
    let mut drifts = Vec::new();
    for (loc, file) in &snap.files {
        if repo_filter.is_some_and(|r| loc.repo != r) {
            continue;
        }
        let Some(ref fm) = file.doc.frontmatter else {
            continue;
        };
        let ctx = DriftCheckCtx {
            snap,
            owner: loc,
            repo_filter,
        };
        collect_mapping_drifts(&ctx, fm, &mut drifts);
        collect_single_source_drift(&ctx, fm, &mut drifts);
    }
    drifts
}

fn resolve_scoped_source(
    loc: &Locator,
    raw_target: &str,
    repo_filter: Option<&str>,
) -> Option<Locator> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((repo, path)) = trimmed.split_once("::") {
        let r = repo.trim();
        let p = path.trim();
        if repo_filter.is_some_and(|allowed| r != allowed) {
            return None;
        }
        return Locator::new(r, p).ok();
    }
    Locator::new(&loc.repo, trimmed).ok()
}

fn check_single_recorded_hash(
    ctx: &DriftCheckCtx<'_>,
    raw_source: &str,
    recorded_hash: &str,
    out: &mut Vec<SourceHashDrift>,
) {
    let trimmed_rec = recorded_hash.trim();
    if trimmed_rec.is_empty() {
        return;
    }
    let Some(target_loc) = resolve_scoped_source(ctx.owner, raw_source, ctx.repo_filter) else {
        return;
    };
    let Some(target_file) = ctx.snap.files.get(&target_loc) else {
        out.push(SourceHashDrift {
            locator: ctx.owner.clone(),
            source: raw_source.to_owned(),
            recorded: trimmed_rec.to_owned(),
            live: None,
        });
        return;
    };
    let live_hex = target_file.sha256.to_hex();
    let is_hex_prefix =
        trimmed_rec.len() >= 8 && trimmed_rec.bytes().all(|b| b.is_ascii_hexdigit());
    let prefix_ok = is_hex_prefix && live_hex.starts_with(&trimmed_rec.to_ascii_lowercase());
    if !prefix_ok && !trimmed_rec.eq_ignore_ascii_case(&live_hex) {
        out.push(SourceHashDrift {
            locator: ctx.owner.clone(),
            source: raw_source.to_owned(),
            recorded: trimmed_rec.to_owned(),
            live: Some(live_hex),
        });
    }
}

fn collect_mapping_drifts(
    ctx: &DriftCheckCtx<'_>,
    fm: &BTreeMap<String, FrontmatterValue>,
    out: &mut Vec<SourceHashDrift>,
) {
    let Some(FrontmatterValue::Map(map)) = fm.get("source_hashes") else {
        return;
    };
    for (src_key, val) in map {
        if let Some(rec) = val.as_str() {
            check_single_recorded_hash(ctx, src_key, rec, out);
        }
    }
}

fn collect_single_source_drift(
    ctx: &DriftCheckCtx<'_>,
    fm: &BTreeMap<String, FrontmatterValue>,
    out: &mut Vec<SourceHashDrift>,
) {
    let Some(recorded) = search_doc::frontmatter_str(fm, &["source_sha256", "source_hash"]) else {
        return;
    };
    let Some(src_path) = search_doc::frontmatter_str(fm, &["source_note", "source"]) else {
        return;
    };
    check_single_recorded_hash(ctx, src_path, recorded, out);
}

fn map_trimmed_str(map: &BTreeMap<String, FrontmatterValue>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(FrontmatterValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn map_commit_sha(map: &BTreeMap<String, FrontmatterValue>) -> Option<String> {
    match map.get("commit_sha") {
        Some(FrontmatterValue::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        }
        Some(FrontmatterValue::Int(i)) if *i >= 0 => Some(i.to_string()),
        _ => None,
    }
}

fn parse_code_ref_entry(loc: &Locator, item: &FrontmatterValue) -> Option<CodeAnchorRef> {
    match item {
        FrontmatterValue::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| CodeAnchorRef {
                locator: loc.clone(),
                path: trimmed.to_owned(),
                symbol: None,
                commit_sha: None,
                line_hint: None,
            })
        }
        FrontmatterValue::Map(map) => {
            let path = map_trimmed_str(map, "path")?;
            let line_hint = match map.get("line_hint").or_else(|| map.get("line")) {
                Some(FrontmatterValue::Int(n)) if *n > 0 => u32::try_from(*n).ok(),
                _ => None,
            };
            Some(CodeAnchorRef {
                locator: loc.clone(),
                path,
                symbol: map_trimmed_str(map, "symbol"),
                commit_sha: map_commit_sha(map),
                line_hint,
            })
        }
        _ => None,
    }
}

fn collect_note_code_anchors(
    loc: &Locator,
    file: &crate::IndexedFile,
    out: &mut Vec<CodeAnchorRef>,
) {
    let Some(FrontmatterValue::Seq(items)) = file
        .doc
        .frontmatter
        .as_ref()
        .and_then(|fm| fm.get("code_refs"))
    else {
        return;
    };
    for item in items {
        if let Some(anchor) = parse_code_ref_entry(loc, item) {
            out.push(anchor);
        }
    }
}

/// Extract declared `code_refs` anchors from snapshot frontmatter, grouped strictly by repo
/// and honoring `Rule #18` `repo_filter`.
#[must_use]
pub fn extract_code_anchor_refs(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> BTreeMap<String, Vec<CodeAnchorRef>> {
    let mut by_repo: BTreeMap<String, Vec<CodeAnchorRef>> = BTreeMap::new();
    for (loc, file) in &snap.files {
        if repo_filter.is_some_and(|r| loc.repo != r) {
            continue;
        }
        let mut refs = Vec::new();
        collect_note_code_anchors(loc, file, &mut refs);
        if !refs.is_empty() {
            by_repo.entry(loc.repo.clone()).or_default().extend(refs);
        }
    }
    by_repo
}

/// Verify all extracted `code_refs` in scope through the hexagonal [`WorkspaceStore`] port.
pub fn verify_snapshot_code_anchors<W: WorkspaceStore>(
    store: &W,
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> Result<Vec<CodeAnchorCheck>, AppError> {
    let (checks, errors) = verify_snapshot_code_anchors_detailed(store, snap, repo_filter);
    if let Some((_, first_err)) = errors.into_iter().next() {
        return Err(first_err);
    }
    Ok(checks)
}

/// Verify all extracted `code_refs` per repo without letting one repo's confinement/IO error
/// skip verification of remaining repositories; returns `(checks, per_repo_errors)`.
#[must_use]
pub fn verify_snapshot_code_anchors_detailed<W: WorkspaceStore>(
    store: &W,
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> (Vec<CodeAnchorCheck>, Vec<(String, AppError)>) {
    let by_repo = extract_code_anchor_refs(snap, repo_filter);
    let mut all = Vec::new();
    let mut errors = Vec::new();
    for (repo, refs) in by_repo {
        if refs.is_empty() {
            continue;
        }
        match store.verify_code_anchors(&repo, &refs) {
            Ok(checks) => all.extend(checks),
            Err(err) => errors.push((repo, err.into())),
        }
    }
    (all, errors)
}

fn code_anchor_cause_and_label(
    state: tb_cognition::CodeAnchorState,
) -> Option<(&'static str, &'static str)> {
    match state {
        tb_cognition::CodeAnchorState::Verified => None,
        tb_cognition::CodeAnchorState::MissingFile => Some(("code-anchor-missing", "missing file")),
        tb_cognition::CodeAnchorState::MissingSymbol => {
            Some(("code-anchor-missing-symbol", "missing symbol"))
        }
        tb_cognition::CodeAnchorState::CommitChanged => {
            Some(("code-anchor-changed", "changed since commit"))
        }
        tb_cognition::CodeAnchorState::UnreachableCommit => {
            Some(("code-anchor-unreachable-commit", "unreachable commit"))
        }
        tb_cognition::CodeAnchorState::InvalidRef => Some(("code-anchor-invalid", "invalid ref")),
    }
}

fn push_code_anchor_errors(
    errors: Vec<(String, AppError)>,
    (redacted, cap): (bool, usize),
    findings: &mut Vec<tb_cognition::DoctorFinding>,
) -> usize {
    let mut error_count = 0usize;
    for (repo, err) in errors {
        error_count += 1;
        if findings.len() < cap {
            let message = if redacted {
                format!("code_refs verification failed confinement/read check for '{repo}'")
            } else {
                format!("code_refs verification failed for '{repo}': {err}")
            };
            findings.push(tb_cognition::DoctorFinding {
                check_id: "content/descriptions-and-claims".to_owned(),
                category: tb_cognition::CheckCategory::Content,
                severity: tb_cognition::CheckStatus::Error,
                locator: None,
                line: None,
                cause: "code-anchor-error".to_owned(),
                message,
                fix_safety: tb_cognition::FixSafety::Manual,
                suggestions: Vec::new(),
                fix_command: None,
            });
        }
    }
    error_count
}

fn push_code_anchor_checks(
    checks: Vec<CodeAnchorCheck>,
    (redacted, cap): (bool, usize),
    findings: &mut Vec<tb_cognition::DoctorFinding>,
) -> usize {
    let mut warn_count = 0usize;
    for check in checks {
        let Some((cause, label)) = code_anchor_cause_and_label(check.state) else {
            continue;
        };
        warn_count += 1;
        if findings.len() < cap {
            let detail = if redacted {
                label
            } else {
                check.detail.as_deref().unwrap_or(label)
            };
            findings.push(tb_cognition::DoctorFinding {
                check_id: "content/descriptions-and-claims".to_owned(),
                category: tb_cognition::CheckCategory::Content,
                severity: tb_cognition::CheckStatus::Warn,
                locator: Some(check.anchor.locator),
                line: check.anchor.line_hint.map(|l| l as usize),
                cause: cause.to_owned(),
                message: format!("code_ref '{}': {detail}", check.anchor.path),
                fix_safety: tb_cognition::FixSafety::Manual,
                suggestions: Vec::new(),
                fix_command: None,
            });
        }
    }
    warn_count
}

/// Append fail-closed `code_refs` doctor findings (`(warn_count, error_count)`) while
/// redacting host error strings under Rule #18 `repo_filter`.
pub(crate) fn append_code_anchor_doctor_findings<W: WorkspaceStore>(
    store: &W,
    snap: &VaultSnapshot,
    (repo_filter, cap): (Option<&str>, usize),
    findings: &mut Vec<tb_cognition::DoctorFinding>,
) -> (usize, usize) {
    let (checks, errors) = verify_snapshot_code_anchors_detailed(store, snap, repo_filter);
    let redacted = repo_filter.is_some();
    let error_count = push_code_anchor_errors(errors, (redacted, cap), findings);
    let warn_count = push_code_anchor_checks(checks, (redacted, cap), findings);
    (warn_count, error_count)
}

fn filter_r12_actualization_decisions(
    decisions: &[ReviewDecision],
    repo_filter: Option<&str>,
) -> BTreeMap<String, (String, Option<String>)> {
    let mut latest = BTreeMap::new();
    for d in decisions {
        let kind_ok = d.target_kind.eq_ignore_ascii_case("actualization")
            || d.target_kind.eq_ignore_ascii_case("note");
        if !kind_ok {
            continue;
        }
        if let Some(allowed) = repo_filter
            && !d.id.starts_with(&format!("{allowed}::"))
        {
            continue;
        }
        latest.insert(
            d.id.clone(),
            (d.decision.clone(), d.evidence_fingerprint.clone()),
        );
    }
    latest
}

fn today_utc_epoch_days() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    (secs / 86_400) as i64
}

fn build_single_note_input(
    loc: &Locator,
    file: &crate::IndexedFile,
    feedback_counts: &BTreeMap<Locator, u32>,
    today_days: i64,
) -> ActualizationNoteInput {
    let fm = file.doc.frontmatter.as_ref();
    let explicit_fresh = fm
        .and_then(|m| search_doc::frontmatter_str(m, &["freshness"]))
        .map(str::to_ascii_lowercase);
    let meta = search_doc::extract_freshness_meta(file);
    let freshness_class = match explicit_fresh.as_deref() {
        Some("transient" | "volatile") => explicit_fresh.clone(),
        _ if meta.is_transient => Some("transient".to_owned()),
        _ => None,
    };
    let age_days = meta
        .doc_epoch_days
        .map(|doc_d| today_days.saturating_sub(doc_d).max(0) as f64);
    let fm_reinf = match fm.and_then(|m| m.get("reinforcements")) {
        Some(FrontmatterValue::Int(i)) if *i > 0 => u32::try_from(*i).unwrap_or(u32::MAX),
        _ => 0,
    };
    let fb_reinf = feedback_counts.get(loc).copied().unwrap_or(0);
    ActualizationNoteInput {
        locator: loc.clone(),
        sha256: file.sha256.to_hex(),
        kind: file.declared_type.clone(),
        freshness_class,
        current_freshness: explicit_fresh,
        age_days,
        reinforcements: fm_reinf.saturating_add(fb_reinf),
    }
}

fn build_note_inputs(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
    feedback_counts: &BTreeMap<Locator, u32>,
    today_days: i64,
) -> Vec<ActualizationNoteInput> {
    snap.files
        .iter()
        .filter(|(loc, _)| repo_filter.is_none_or(|r| loc.repo == r))
        .map(|(loc, file)| build_single_note_input(loc, file, feedback_counts, today_days))
        .collect()
}

fn parse_validated_as_of(raw: Option<&str>) -> Result<Option<&str>, AppError> {
    raw.map(|s| {
        parse_iso_date_prefix(s).ok_or_else(|| {
            AppError::InvalidArguments(format!(
                "invalid 'as_of' date '{s}': expected ISO-8601 YYYY-MM-DD"
            ))
        })
    })
    .transpose()
}

fn validate_actualization_opts<'a>(
    opts: ActualizationOptions<'a>,
) -> Result<(usize, Option<&'a str>), AppError> {
    let limit = if opts.limit == 0 { 25 } else { opts.limit };
    if !(1..=200).contains(&limit) {
        return Err(AppError::InvalidArguments(format!(
            "invalid 'limit' ({limit}): expected 1..=200"
        )));
    }
    if opts.max_cascade_hops > 4 {
        return Err(AppError::InvalidArguments(format!(
            "invalid 'max_cascade_hops' ({}): expected 0..=4",
            opts.max_cascade_hops
        )));
    }
    let as_of = parse_validated_as_of(opts.as_of)?;
    Ok((limit, as_of))
}

fn load_optional_snapshot_diff<W: WorkspaceStore>(
    store: &W,
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
    from_ref: Option<&str>,
) -> Result<Option<tb_cognition::SnapshotDiffReport>, AppError> {
    let Some(ref_name) = from_ref else {
        return Ok(None);
    };
    let repo_name = repo_filter
        .map(str::to_owned)
        .or_else(|| snap.members.keys().next().cloned())
        .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
    let before_snap = store.load_snapshot_at_git_ref(&repo_name, ref_name)?;
    let before_meta = snapshot_node_meta(&before_snap);
    let after_meta = snapshot_node_meta(snap);
    Ok(Some(diff_snapshots(
        &before_snap.graph,
        &before_meta,
        &snap.graph,
        &after_meta,
        200,
    )))
}

impl<W: WorkspaceStore> App<W> {
    /// Build a prioritized knowledge actualization queue combining source-hash drift, optional
    /// Git `from_ref` change-driven decay, contradictions, feedback-reinforced decay, `ReTree`
    /// inbound cascade invalidation, and `R12` negative memory (`2brain.actualization/v1`, Rule #18).
    pub fn actualization_queue(
        &self,
        opts: ActualizationOptions<'_>,
    ) -> Result<(ActualizationQueueReport, Generation), AppError> {
        let (limit, validated_as_of) = validate_actualization_opts(opts)?;
        let snap = self.snapshot();
        let gen_before = snap.generation;
        if let Some(r) = opts.repo_filter
            && !snap.members.contains_key(r)
        {
            return Err(AppError::InvalidArguments(format!("unknown repo '{r}'")));
        }

        let today_days = validated_as_of
            .and_then(tb_search::parse_iso_date_exact)
            .unwrap_or_else(today_utc_epoch_days);
        let fb_counts = self.feedback_selection_counts();
        let notes = build_note_inputs(&snap, opts.repo_filter, &fb_counts, today_days);
        let drifts = extract_source_hash_drifts(&snap, opts.repo_filter);
        let code_checks = verify_snapshot_code_anchors(&self.store, &snap, opts.repo_filter)?;
        let claims = crate::extract_claims_scoped(&snap, opts.repo_filter);
        let contradictions = audit_contradictions(&claims, validated_as_of, 100);
        let snap_diff =
            load_optional_snapshot_diff(&self.store, &snap, opts.repo_filter, opts.from_ref)?;
        let decisions = self.store.load_review_decisions()?;
        let prior = filter_r12_actualization_decisions(&decisions, opts.repo_filter);
        let policy = DecayPolicyParams::default();
        let report = build_actualization_queue(&ActualizationRequest {
            graph: &snap.graph,
            notes: &notes,
            source_drifts: &drifts,
            code_anchor_checks: &code_checks,
            contradictions: Some(&contradictions),
            snapshot_diff: snap_diff.as_ref(),
            prior_decisions: &prior,
            decay_policy: &policy,
            repo_filter: opts.repo_filter,
            as_of: validated_as_of,
            from_ref: opts.from_ref,
            max_cascade_hops: opts.max_cascade_hops,
            limit,
        });

        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok((report, gen_before))
    }
}

fn is_unsafe_top_level_freshness(lines: &[&str], idx: usize) -> bool {
    let rest = lines[idx]
        .strip_prefix("freshness:")
        .unwrap_or("")
        .trim_start();
    if rest.starts_with('|') || rest.starts_with('>') {
        return true;
    }
    rest.is_empty()
        && lines
            .get(idx + 1)
            .is_some_and(|next| next.starts_with(' ') || next.starts_with('\t'))
}

fn find_frontmatter_close(lines: &[&str]) -> Option<usize> {
    let mut saw_content = false;
    for (offset, line) in lines[1..].iter().enumerate() {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if !saw_content && !trimmed.trim().is_empty() {
            saw_content = true;
            if trimmed.trim_start().starts_with(['{', '[']) {
                return None;
            }
        }
        if trimmed == "---" || trimmed == "..." {
            return Some(1 + offset);
        }
    }
    None
}

struct FreshnessSplice<'a> {
    target: &'a str,
    replaced: bool,
    out: String,
}

impl FreshnessSplice<'_> {
    fn push_line(&mut self, lines: &[&str], idx: usize) -> Option<()> {
        let line = lines[idx];
        if !line.starts_with("freshness:") {
            self.out.push_str(line);
            return Some(());
        }
        if is_unsafe_top_level_freshness(lines, idx) {
            return None;
        }
        if !self.replaced {
            self.out.push_str(&format!("freshness: {}\n", self.target));
            self.replaced = true;
        }
        Some(())
    }
}

fn rewrite_frontmatter_with_freshness(
    lines: &[&str],
    close_idx: usize,
    raw_len: usize,
    target_freshness: &str,
) -> Option<String> {
    let mut state = FreshnessSplice {
        target: target_freshness,
        replaced: false,
        out: String::with_capacity(raw_len + 32),
    };
    state.out.push_str(lines[0]);
    for idx in 1..close_idx {
        state.push_line(lines, idx)?;
    }
    if !state.replaced {
        state
            .out
            .push_str(&format!("freshness: {target_freshness}\n"));
    }
    for line in &lines[close_idx..] {
        state.out.push_str(line);
    }
    Some(state.out)
}

/// Splice or insert top-level (column-0) `freshness: <target>` cleanly into YAML frontmatter.
/// Returns `None` if frontmatter is flow-root, malformed, uses block scalars, or fails round-trip
/// parse so callers quarantine unsafe notes rather than aborting a batch.
#[must_use]
pub fn splice_freshness_frontmatter(raw: &str, target_freshness: &str) -> Option<String> {
    let lines: Vec<&str> = raw.split_inclusive('\n').collect();
    let first = lines.first()?.trim_end_matches(['\r', '\n']);
    let out = if first != "---" {
        let mut s = format!("---\nfreshness: {target_freshness}\n---\n");
        s.push_str(raw);
        s
    } else {
        let close_idx = find_frontmatter_close(&lines)?;
        rewrite_frontmatter_with_freshness(&lines, close_idx, raw.len(), target_freshness)?
    };
    let reparsed = parse_document(out.as_bytes()).ok()?;
    reparsed.frontmatter_error.is_none().then_some(out)
}

fn target_freshness_for(action: ActualizationAction) -> Option<&'static str> {
    match action {
        ActualizationAction::MarkStale => Some("stale"),
        ActualizationAction::MarkAging => Some("aging"),
        _ => None,
    }
}

fn try_build_safe_step(
    snap: &VaultSnapshot,
    repo: &str,
    item: &ActualizationItem,
    seen_paths: &mut HashSet<String>,
) -> Result<Option<(ProcedureStep, String)>, ()> {
    let target_val = if item.locator.repo == repo && item.safe_for_auto_apply {
        target_freshness_for(item.recommended_action).ok_or(())?
    } else {
        return Err(());
    };
    let Some(file) = snap.files.get(&item.locator) else {
        return Ok(None);
    };
    let next_content = if file.doc.frontmatter_error.is_none() {
        splice_freshness_frontmatter(&file.raw_text, target_val).ok_or(())?
    } else {
        return Err(());
    };
    if next_content == file.raw_text.as_ref() || !seen_paths.insert(item.locator.path.clone()) {
        return Ok(None);
    }
    Ok(Some((
        ProcedureStep::WriteFile {
            repo: repo.to_owned(),
            path: item.locator.path.clone(),
            expected_hash: file.sha256.to_hex(),
            content: next_content,
            request_id: None,
        },
        target_val.to_owned(),
    )))
}

fn build_postconditions(repo: &str, path: &str, target_val: &str, out: &mut Vec<Postcondition>) {
    out.push(Postcondition::ContainsText {
        repo: repo.to_owned(),
        path: path.to_owned(),
        needle: format!("freshness: {target_val}"),
    });
    out.push(Postcondition::ZeroDiagnostics {
        repo: repo.to_owned(),
        path: path.to_owned(),
    });
}

/// Convert safe `MarkAging`/`MarkStale` items in an actualization queue into a granted
/// `2brain.procedure/v1` spec, quarantining contradictions, drift, durable, or malformed YAML items.
#[must_use]
pub fn build_hygiene_procedure_plan(
    snap: &VaultSnapshot,
    queue: &ActualizationQueueReport,
    repo: &str,
) -> HygieneProcedurePlan {
    let mut steps = Vec::new();
    let mut postconditions = Vec::new();
    let mut quarantined = Vec::new();
    let mut seen_paths = HashSet::new();

    for item in &queue.items {
        match try_build_safe_step(snap, repo, item, &mut seen_paths) {
            Ok(Some((step, target_val))) => {
                build_postconditions(repo, &item.locator.path, &target_val, &mut postconditions);
                steps.push(step);
            }
            Ok(None) => {}
            Err(()) => quarantined.push(item.clone()),
        }
    }

    let safe_count = steps.len();
    let procedure = (!steps.is_empty()).then(|| ProcedureSpec {
        schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
        id: "garden-hygiene-actualize".to_owned(),
        title: format!("Hygiene freshness updates for '{repo}' ({safe_count} note(s))"),
        required_grants: vec!["mutations".to_owned()],
        dry_run: false,
        steps,
        postconditions,
    });
    let _ = ACTUALIZATION_SCHEMA_VERSION;
    HygieneProcedurePlan {
        procedure,
        safe_count,
        quarantined,
    }
}
