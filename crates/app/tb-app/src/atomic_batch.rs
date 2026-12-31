//! Atomic multi-file batch commit and `SupersedeNote` use cases (`ADR-0015` Amendment #3, `0` I/O).
//!
//! Executes multi-file mutations (including `SupersedeNote` = create replacement + splice
//! `status: superseded` & `superseded_by` on old note) under **ONE `write.lock` and ONE Git commit**
//! via [`WorkspaceStore::commit_atomic_batch`], with `SpeculativeOverlay` gating, Rule #18
//! scoping on both ops and postconditions, independent [`Postcondition`] verification, and durable
//! `2brain.run-receipt/v1` persistence.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_contracts::{Locator, RevisionDigest};
use tb_syntax::{FrontmatterValue, parse_document};

use crate::fpa::{DEFAULT_AUDIT_ONLY_PATHS, MemberPaths};
use crate::overlay::{OverlaySpec, evaluate_overlay};
use crate::procedures::{
    OperationStepResult, Postcondition, PostconditionResult, RunReceipt, finalize_receipt,
    postcondition_label,
};
use crate::{App, AppError, MutationReceipt, VaultSnapshot, WorkspaceStore};

/// One file operation inside [`WorkspaceStore::commit_atomic_batch`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AtomicWriteOp {
    /// Create a brand-new file (preflights strict absence with `SYMLINK_NOFOLLOW`).
    Create { locator: Locator, content: String },
    /// Overwrite an existing file guarded by CAS (`expected_hash` = guard or full SHA-256).
    WriteCas {
        locator: Locator,
        expected_hash: String,
        content: String,
    },
    /// Delete an existing file guarded by CAS (`expected_hash` = guard or full SHA-256).
    DeleteCas {
        locator: Locator,
        expected_hash: String,
    },
}

impl AtomicWriteOp {
    #[must_use]
    pub fn locator(&self) -> &Locator {
        match self {
            Self::Create { locator, .. }
            | Self::WriteCas { locator, .. }
            | Self::DeleteCas { locator, .. } => locator,
        }
    }

    #[must_use]
    pub fn op_label(&self) -> &'static str {
        match self {
            Self::Create { .. } => "create_file",
            Self::WriteCas { .. } => "write_file",
            Self::DeleteCas { .. } => "delete_file",
        }
    }
}

/// Request bundle for [`App::execute_atomic_batch_scoped`].
pub struct AtomicBatchSpec<'a> {
    pub procedure_id: &'a str,
    pub repo: &'a str,
    pub ops: &'a [AtomicWriteOp],
    pub postconditions: &'a [Postcondition],
    pub commit_message: &'a str,
    pub enforce_overlay: bool,
}

/// Request bundle for atomic `SupersedeNote` (`Create` replacement + `WriteCas` old note).
pub struct SupersedeNoteRequest<'a> {
    pub old_locator: &'a Locator,
    pub old_expected_hash: &'a str,
    pub new_locator: &'a Locator,
    pub new_content: &'a str,
    pub commit_message: Option<&'a str>,
    pub procedure_id: Option<&'a str>,
}

/// Normalize a path for protected-path checking (`\` -> `/`, collapse `//` and `.`, lowercase).
/// Returns `None` if the path contains `..` parent traversal or NUL (always treated as protected).
fn canonical_protection_key(raw: &str) -> Option<String> {
    if raw.contains('\0') {
        return None;
    }
    let replaced = raw.trim().replace('\\', "/");
    let mut segs = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        segs.push(seg.to_ascii_lowercase());
    }
    Some(segs.join("/"))
}

fn is_reserved_control_path(norm_lower: &str) -> bool {
    matches!(
        norm_lower,
        ".git"
            | ".2brain/engine"
            | ".2brain/gardener-stage"
            | ".2brain/research-stage"
            | ".2brain/repo.yaml"
            | ".2brain/sleep-policy.yaml"
            | ".2brain/gardener-policy.yaml"
            | ".2brain/ignore"
            | ".2brain/.gitignore"
            | "workspace.yaml"
    ) || norm_lower.starts_with(".git/")
        || norm_lower.starts_with(".2brain/engine/")
        || norm_lower.starts_with(".2brain/gardener-stage/")
        || norm_lower.starts_with(".2brain/research-stage/")
}

fn matches_protected_key(norm_lower: &str, custom_audit_only: &[String]) -> bool {
    if is_reserved_control_path(norm_lower) {
        return true;
    }
    if DEFAULT_AUDIT_ONLY_PATHS
        .iter()
        .any(|p| p.eq_ignore_ascii_case(norm_lower))
    {
        return true;
    }
    custom_audit_only
        .iter()
        .filter_map(|p| canonical_protection_key(p))
        .any(|p| p == norm_lower)
}

/// Return `true` iff `note_rel` (or its translated `member_root`-relative path) hits
/// `audit_only_paths`, `.2brain/engine/`, `.git/`, or parent traversal (`spec/04` §5.2).
#[must_use]
pub fn is_protected_sleep_target(mp: &MemberPaths, note_rel: &str) -> bool {
    let Some(note_key) = canonical_protection_key(note_rel) else {
        return true;
    };
    let member_rel = mp.note_rel_to_member_rel(&note_key);
    let Some(member_key) = canonical_protection_key(&member_rel) else {
        return true;
    };
    matches_protected_key(&note_key, &mp.audit_only_paths)
        || matches_protected_key(&member_key, &mp.audit_only_paths)
}

fn strip_matching_quotes(raw_key: &str) -> &str {
    raw_key
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            raw_key
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })
        .unwrap_or(raw_key)
}

fn extract_top_level_key(line: &str) -> Option<(&str, &str)> {
    if line.starts_with([' ', '\t', '#']) {
        return None;
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let (raw_key, rest) = trimmed.split_once(':')?;
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((strip_matching_quotes(raw_key.trim()), rest.trim_start()))
}

fn is_unsafe_scalar_value(lines: &[&str], idx: usize, rest: &str) -> bool {
    if rest.starts_with(['|', '>', '[', '{']) {
        return true;
    }
    lines[idx + 1..]
        .iter()
        .map(|l| l.trim_end_matches(['\r', '\n']))
        .find(|l| !l.trim().is_empty())
        .is_some_and(|l| l.starts_with([' ', '\t']))
}

struct FrontmatterBounds {
    close_idx: usize,
    insert_before_idx: usize,
}

fn is_ignorable_yaml_line(trimmed: &str) -> bool {
    trimmed.is_empty() || trimmed.starts_with('#')
}

fn locate_frontmatter_bounds(lines: &[&str]) -> Option<FrontmatterBounds> {
    let mut saw_content = false;
    let mut doc_end_idx: Option<usize> = None;
    for (offset, line) in lines[1..].iter().enumerate() {
        let idx = 1 + offset;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            return Some(FrontmatterBounds {
                close_idx: idx,
                insert_before_idx: doc_end_idx.unwrap_or(idx),
            });
        }
        let t = trimmed.trim();
        if is_ignorable_yaml_line(t) {
            continue;
        }
        if doc_end_idx.is_some() {
            return None;
        }
        if t == "..." {
            doc_end_idx = Some(idx);
            continue;
        }
        if !saw_content && t.starts_with(['{', '[']) {
            return None;
        }
        saw_content = true;
    }
    None
}

fn is_valid_wiki_inner(inner: &str) -> bool {
    !inner.is_empty() && !inner.contains("[[") && !inner.contains("]]")
}

fn format_superseded_by_yaml(link_target: &str) -> Option<String> {
    let trimmed = link_target.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    if trimmed.contains(['"', '\\']) {
        return None;
    }
    let inner = trimmed
        .strip_prefix("[[")
        .and_then(|s| s.strip_suffix("]]"))
        .unwrap_or(trimmed);
    is_valid_wiki_inner(inner).then(|| format!("\"[[{inner}]]\""))
}

fn untouched_keys_preserved(
    orig_fm: Option<&BTreeMap<String, FrontmatterValue>>,
    new_fm: &BTreeMap<String, FrontmatterValue>,
) -> bool {
    let no_modified_or_extra = new_fm.iter().all(|(k, v)| {
        k == "status" || k == "superseded_by" || orig_fm.and_then(|m| m.get(k)) == Some(v)
    });
    let no_dropped = orig_fm.is_none_or(|old_map| {
        old_map
            .iter()
            .all(|(k, v)| k == "status" || k == "superseded_by" || new_fm.get(k) == Some(v))
    });
    no_modified_or_extra && no_dropped
}

fn has_expected_superseded_fields(
    new_fm: &BTreeMap<String, FrontmatterValue>,
    expected_sup: &str,
) -> bool {
    let status_ok =
        matches!(new_fm.get("status"), Some(FrontmatterValue::String(s)) if s == "superseded");
    let sup_ok = matches!(
        new_fm.get("superseded_by"),
        Some(FrontmatterValue::String(s)) if s == expected_sup
    );
    status_ok && sup_ok
}

struct RoundtripCheck<'a> {
    orig_fm: Option<&'a BTreeMap<String, FrontmatterValue>>,
    orig_body: &'a str,
    out: &'a str,
    expected_sup: &'a str,
}

fn verify_roundtrip_preservation(check: &RoundtripCheck<'_>) -> bool {
    let Ok(reparsed) = parse_document(check.out.as_bytes()) else {
        return false;
    };
    let body_unchanged = reparsed.frontmatter_error.is_none()
        && check.out.get(reparsed.body_offset..) == Some(check.orig_body);
    let Some(new_fm) = reparsed.frontmatter.as_ref().filter(|_| body_unchanged) else {
        return false;
    };
    has_expected_superseded_fields(new_fm, check.expected_sup)
        && untouched_keys_preserved(check.orig_fm, new_fm)
}

/// Splice top-level `status: superseded` and `superseded_by: "[[<target>]]"` into YAML frontmatter
/// preserving untouched frontmatter keys, CRLF/LF line endings, body prose, and `Related` links.
///
/// Fails closed (`None`) on malformed/flow-root/multiline frontmatter or any round-trip drift
/// (Rules #21 & #39).
#[must_use]
pub fn splice_superseded_frontmatter(raw: &str, superseded_by_target: &str) -> Option<String> {
    let orig_doc = parse_document(raw.as_bytes()).ok()?;
    if orig_doc.frontmatter_error.is_some() {
        return None;
    }
    let orig_body = raw.get(orig_doc.body_offset..).unwrap_or("");
    let quoted_link = format_superseded_by_yaml(superseded_by_target)?;
    let expected_val = quoted_link.trim_matches('"');
    let nl = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = raw.split_inclusive('\n').collect();
    let first = lines.first()?.trim_end_matches(['\r', '\n']);

    let out = if first != "---" {
        let mut s = format!("---{nl}status: superseded{nl}superseded_by: {quoted_link}{nl}---{nl}");
        s.push_str(raw);
        s
    } else {
        let bounds = locate_frontmatter_bounds(&lines)?;
        let ctx = SpliceCtx {
            nl,
            quoted_link: &quoted_link,
        };
        rewrite_superseded_fm(&lines, bounds, &ctx)?
    };

    let check = RoundtripCheck {
        orig_fm: orig_doc.frontmatter.as_ref(),
        orig_body,
        out: &out,
        expected_sup: expected_val,
    };
    verify_roundtrip_preservation(&check).then_some(out)
}

struct SpliceCtx<'a> {
    nl: &'a str,
    quoted_link: &'a str,
}

struct RewriteFlags {
    replaced_status: bool,
    replaced_sup: bool,
}

fn rewrite_one_fm_line(
    fm_lines: &[&str],
    idx: usize,
    ctx: &SpliceCtx<'_>,
    (flags, out): (&mut RewriteFlags, &mut String),
) -> Option<()> {
    let line = fm_lines[idx];
    let nl = ctx.nl;
    let quoted_link = ctx.quoted_link;
    match extract_top_level_key(line) {
        Some(("status", rest)) => {
            if is_unsafe_scalar_value(fm_lines, idx, rest) {
                return None;
            }
            if !flags.replaced_status {
                out.push_str(&format!("status: superseded{nl}"));
                flags.replaced_status = true;
            }
        }
        Some(("superseded_by", rest)) => {
            if is_unsafe_scalar_value(fm_lines, idx, rest) {
                return None;
            }
            if !flags.replaced_sup {
                out.push_str(&format!("superseded_by: {quoted_link}{nl}"));
                flags.replaced_sup = true;
            }
        }
        _ => out.push_str(line),
    }
    Some(())
}

fn rewrite_superseded_fm(
    lines: &[&str],
    bounds: FrontmatterBounds,
    ctx: &SpliceCtx<'_>,
) -> Option<String> {
    let mut out = String::with_capacity(lines.iter().map(|l| l.len()).sum::<usize>() + 64);
    let mut flags = RewriteFlags {
        replaced_status: false,
        replaced_sup: false,
    };
    let fm_slice = &lines[..bounds.insert_before_idx];
    let nl = ctx.nl;
    let quoted_link = ctx.quoted_link;
    out.push_str(lines[0]);
    for idx in 1..bounds.insert_before_idx {
        rewrite_one_fm_line(fm_slice, idx, ctx, (&mut flags, &mut out))?;
    }
    if !flags.replaced_status {
        out.push_str(&format!("status: superseded{nl}"));
    }
    if !flags.replaced_sup {
        out.push_str(&format!("superseded_by: {quoted_link}{nl}"));
    }
    for line in &lines[bounds.insert_before_idx..] {
        out.push_str(line);
    }
    let _ = bounds.close_idx;
    Some(out)
}

fn postcondition_repo(pc: &Postcondition) -> &str {
    match pc {
        Postcondition::FileExists { repo, .. }
        | Postcondition::ContainsText { repo, .. }
        | Postcondition::NotContainsText { repo, .. }
        | Postcondition::Sha256Matches { repo, .. }
        | Postcondition::ZeroDiagnostics { repo, .. }
        | Postcondition::LinkResolves { repo, .. } => repo.as_str(),
    }
}

fn validate_postconditions_scope(
    postconditions: &[Postcondition],
    scope_repo: Option<&str>,
) -> Result<(), AppError> {
    let Some(allowed) = scope_repo else {
        return Ok(());
    };
    for pc in postconditions {
        let repo = postcondition_repo(pc);
        if repo != allowed {
            return Err(AppError::InvalidArguments(format!(
                "policy/revoked: postcondition targets repository '{repo}' outside scope '{allowed}'"
            )));
        }
        if let Postcondition::LinkResolves { target, .. } = pc
            && let Some((_, explicit_repo)) = target.split_once("::")
            && explicit_repo.trim() != allowed
        {
            return Err(AppError::InvalidArguments(format!(
                "policy/revoked: LinkResolves target '{target}' references repository outside scope '{allowed}'"
            )));
        }
    }
    Ok(())
}

fn validate_batch_ops(
    snap: &VaultSnapshot,
    repo: &str,
    ops: &[AtomicWriteOp],
) -> Result<(), AppError> {
    let mp = snap.member_paths_for(repo);
    let mut seen = BTreeSet::new();
    for op in ops {
        let loc = op.locator();
        if loc.repo != repo {
            return Err(AppError::InvalidArguments(format!(
                "atomic batch mixes repositories ('{}' vs '{repo}')",
                loc.repo
            )));
        }
        Locator::new(&loc.repo, &loc.path).map_err(|e| {
            AppError::InvalidArguments(format!("invalid locator '{}': {e}", loc.path))
        })?;
        if !seen.insert(loc.path.as_str()) {
            return Err(AppError::InvalidArguments(format!(
                "duplicate target path '{}' in atomic batch",
                loc.path
            )));
        }
        if is_protected_sleep_target(&mp, &loc.path) {
            return Err(AppError::InvalidArguments(format!(
                "policy/audit_only: refusing mutation to protected path '{}'",
                loc.path
            )));
        }
    }
    Ok(())
}

fn validate_batch_preconditions(
    snap: &VaultSnapshot,
    spec: &AtomicBatchSpec<'_>,
    scope_repo: Option<&str>,
) -> Result<(), AppError> {
    if spec.procedure_id.trim().is_empty() {
        return Err(AppError::InvalidArguments(
            "atomic batch procedure_id must be non-empty".into(),
        ));
    }
    if spec.ops.is_empty() {
        return Err(AppError::InvalidArguments(
            "atomic batch must contain at least one operation".into(),
        ));
    }
    if let Some(allowed) = scope_repo
        && spec.repo != allowed
    {
        return Err(AppError::InvalidArguments(format!(
            "policy/revoked: atomic batch targets repository '{}' outside scope '{allowed}'",
            spec.repo
        )));
    }
    validate_postconditions_scope(spec.postconditions, scope_repo)?;
    let Some(member) = snap.members.get(spec.repo) else {
        return Err(AppError::NotFound(format!("unknown repo '{}'", spec.repo)));
    };
    if !matches!(member.role.as_str(), "own" | "primary" | "editable") {
        return Err(AppError::InvalidArguments(format!(
            "policy/readonly_repo: refusing atomic batch on '{}' member '{}'",
            member.role, spec.repo
        )));
    }
    validate_batch_ops(snap, spec.repo, spec.ops)
}

fn check_batch_overlay(snap: &VaultSnapshot, spec: &AtomicBatchSpec<'_>) -> Result<(), AppError> {
    if !spec.enforce_overlay {
        return Ok(());
    }
    let mut overlay = OverlaySpec::default();
    for op in spec.ops {
        match op {
            AtomicWriteOp::Create { locator, content }
            | AtomicWriteOp::WriteCas {
                locator, content, ..
            } => {
                let doc = parse_document(content.as_bytes()).map_err(|e| {
                    AppError::InvalidArguments(format!(
                        "overlay parse failed for '{}': {e}",
                        locator.path
                    ))
                })?;
                if let Some(ref fm_err) = doc.frontmatter_error {
                    return Err(AppError::InvalidArguments(format!(
                        "overlay frontmatter error in '{}': {fm_err}",
                        locator.path
                    )));
                }
                overlay.replaced.insert(locator.clone(), doc);
            }
            AtomicWriteOp::DeleteCas { locator, .. } => {
                overlay.deleted.insert(locator.clone());
            }
        }
    }
    let report = evaluate_overlay(snap, &overlay, Some(spec.repo), 50);
    if report.net_schema_errors_delta > 0 || report.newly_broken_links_total > 0 {
        return Err(AppError::InvalidArguments(format!(
            "SpeculativeOverlay gate failed (net_schema_errors_delta={}, newly_broken_links={})",
            report.net_schema_errors_delta, report.newly_broken_links_total
        )));
    }
    Ok(())
}

fn build_step_results_ok(
    ops: &[AtomicWriteOp],
    receipts: &[MutationReceipt],
) -> Vec<OperationStepResult> {
    ops.iter()
        .enumerate()
        .map(|(idx, op)| OperationStepResult {
            index: idx,
            op: op.op_label().to_owned(),
            target: format!("{}/{}", op.locator().repo, op.locator().path),
            status: "committed".to_owned(),
            commit: receipts.get(idx).and_then(|r| r.commit.clone()),
            error: None,
        })
        .collect()
}

fn build_step_results_err(
    ops: &[AtomicWriteOp],
    status: &str,
    err_msg: &str,
) -> Vec<OperationStepResult> {
    ops.iter()
        .enumerate()
        .map(|(idx, op)| OperationStepResult {
            index: idx,
            op: op.op_label().to_owned(),
            target: format!("{}/{}", op.locator().repo, op.locator().path),
            status: status.to_owned(),
            commit: None,
            error: Some(err_msg.to_owned()),
        })
        .collect()
}

fn build_skipped_postconditions(
    postconditions: &[Postcondition],
    reason: &str,
) -> Vec<PostconditionResult> {
    postconditions
        .iter()
        .enumerate()
        .map(|(idx, pc)| {
            let (kind, target) = postcondition_label(pc);
            PostconditionResult {
                index: idx,
                kind: kind.to_owned(),
                target,
                status: "unverified".to_owned(),
                detail: reason.to_owned(),
            }
        })
        .collect()
}

fn matches_snapshot_cas(expected: &str, file: &crate::IndexedFile) -> bool {
    let norm = expected.strip_prefix("sha256:").unwrap_or(expected);
    norm == file.short_hash || norm.eq_ignore_ascii_case(&file.sha256.to_hex())
}

fn build_supersede_postconditions(
    req: &SupersedeNoteRequest<'_>,
    target_link: &str,
) -> [Postcondition; 5] {
    let new_sha = RevisionDigest::of_bytes(req.new_content.as_bytes()).to_hex();
    [
        Postcondition::Sha256Matches {
            repo: req.new_locator.repo.clone(),
            path: req.new_locator.path.clone(),
            expected_sha256: new_sha,
        },
        Postcondition::ContainsText {
            repo: req.old_locator.repo.clone(),
            path: req.old_locator.path.clone(),
            needle: "status: superseded".to_owned(),
        },
        Postcondition::LinkResolves {
            repo: req.old_locator.repo.clone(),
            path: req.old_locator.path.clone(),
            target: target_link.to_owned(),
        },
        Postcondition::ZeroDiagnostics {
            repo: req.new_locator.repo.clone(),
            path: req.new_locator.path.clone(),
        },
        Postcondition::ZeroDiagnostics {
            repo: req.old_locator.repo.clone(),
            path: req.old_locator.path.clone(),
        },
    ]
}

fn validate_supersede_locators(
    req: &SupersedeNoteRequest<'_>,
    scope_repo: Option<&str>,
) -> Result<(), AppError> {
    let out_of_scope = scope_repo
        .is_some_and(|allowed| req.old_locator.repo != allowed || req.new_locator.repo != allowed);
    if out_of_scope {
        return Err(AppError::InvalidArguments(format!(
            "policy/revoked: SupersedeNote targets repository outside scope '{}'",
            scope_repo.unwrap_or_default()
        )));
    }
    if req.old_locator.repo != req.new_locator.repo {
        return Err(AppError::InvalidArguments(format!(
            "SupersedeNote requires same repository ('{}' != '{}')",
            req.old_locator.repo, req.new_locator.repo
        )));
    }
    if req.old_locator == req.new_locator {
        return Err(AppError::InvalidArguments(
            "SupersedeNote old_locator and new_locator must differ".into(),
        ));
    }
    Ok(())
}

fn prepare_superseded_old_content(
    snap: &VaultSnapshot,
    req: &SupersedeNoteRequest<'_>,
    scope_repo: Option<&str>,
) -> Result<(String, String), AppError> {
    validate_supersede_locators(req, scope_repo)?;
    let old_file = snap.files.get(req.old_locator).ok_or_else(|| {
        AppError::NotFound(format!("{}/{}", req.old_locator.repo, req.old_locator.path))
    })?;
    if !matches_snapshot_cas(req.old_expected_hash, old_file) {
        return Err(AppError::CasMismatch(format!(
            "snapshot revision of '{}' does not match expected_hash '{}'; reload before superseding",
            req.old_locator.path, req.old_expected_hash
        )));
    }
    if snap.recall_meta_for(req.old_locator).status.as_deref() == Some("superseded") {
        return Err(AppError::InvalidArguments(format!(
            "note '{}' is already superseded; refusing to overwrite supersession chain",
            req.old_locator.path
        )));
    }
    let target_link = req
        .new_locator
        .path
        .strip_suffix(".md")
        .unwrap_or(&req.new_locator.path)
        .to_owned();
    let updated_old =
        splice_superseded_frontmatter(&old_file.raw_text, &target_link).ok_or_else(|| {
            AppError::InvalidArguments(format!(
                "cannot safely splice superseded frontmatter on '{}'",
                req.old_locator.path
            ))
        })?;
    Ok((target_link, updated_old))
}

impl<W: WorkspaceStore + 'static> App<W> {
    /// Execute a single-repo multi-file batch atomically under ONE `write.lock` + ONE Git commit,
    /// independently verify [`Postcondition`]s, and persist `2brain.run-receipt/v1` (`ADR-0015` #3).
    pub fn execute_atomic_batch_scoped(
        &self,
        spec: &AtomicBatchSpec<'_>,
        scope_repo: Option<&str>,
    ) -> Result<RunReceipt, AppError> {
        let snap = self.snapshot();
        validate_batch_preconditions(&snap, spec, scope_repo)?;
        check_batch_overlay(&snap, spec)?;

        // Rule #46: pre-effect readiness gate before touching disk.
        if let Some(ref rs) = self.run_receipt_store {
            rs.check_ready()?;
        }

        let touched: Vec<Locator> = spec.ops.iter().map(|o| o.locator().clone()).collect();
        let _in_flight = self.begin_in_flight_mutation();
        let receipt = match self
            .store
            .commit_atomic_batch(spec.repo, spec.ops, spec.commit_message)
        {
            Ok(receipts) => {
                let _ = self.refresh_after_mutation_for(&touched);
                let step_results = build_step_results_ok(spec.ops, &receipts);
                let (post_outcome, post_results) =
                    self.verify_postconditions_scoped(spec.postconditions, scope_repo);
                finalize_receipt(
                    spec.procedure_id,
                    false,
                    "committed",
                    post_outcome,
                    step_results,
                    post_results,
                )
            }
            Err(err) => self.handle_atomic_batch_err(spec, &touched, err.into()),
        };

        self.persist_run_receipt(spec.procedure_id, receipt)
    }

    fn handle_atomic_batch_err(
        &self,
        spec: &AtomicBatchSpec<'_>,
        touched: &[Locator],
        app_err: AppError,
    ) -> RunReceipt {
        let is_unknown = app_err.is_post_effect();
        if is_unknown {
            let _ = self.refresh_after_mutation_for(touched);
        }
        let op_outcome = if is_unknown { "unknown" } else { "failed" };
        let skip_reason = if is_unknown {
            "skipped: atomic batch returned outcome_unknown and requires reconciliation"
        } else {
            "skipped because atomic batch failed before commit (rolled back)"
        };
        finalize_receipt(
            spec.procedure_id,
            false,
            op_outcome,
            "unverified",
            build_step_results_err(spec.ops, op_outcome, &app_err.to_string()),
            build_skipped_postconditions(spec.postconditions, skip_reason),
        )
    }

    /// Execute `SupersedeNote` atomically: create replacement note + splice `status: superseded`
    /// and `superseded_by` onto the old note under ONE `write.lock`, ONE Git commit, and ONE
    /// persisted `2brain.run-receipt/v1` (`ADR-0015` Amendment #3).
    pub fn supersede_note_atomic(
        &self,
        req: &SupersedeNoteRequest<'_>,
        scope_repo: Option<&str>,
    ) -> Result<RunReceipt, AppError> {
        let snap = self.snapshot();
        let (target_link, updated_old) = prepare_superseded_old_content(&snap, req, scope_repo)?;
        let ops = [
            AtomicWriteOp::Create {
                locator: req.new_locator.clone(),
                content: req.new_content.to_owned(),
            },
            AtomicWriteOp::WriteCas {
                locator: req.old_locator.clone(),
                expected_hash: req.old_expected_hash.to_owned(),
                content: updated_old,
            },
        ];
        let postconditions = build_supersede_postconditions(req, &target_link);
        let default_msg = format!(
            "2brain: supersede {} with {}",
            req.old_locator.path, req.new_locator.path
        );
        let spec = AtomicBatchSpec {
            procedure_id: req.procedure_id.unwrap_or("sleep-supersede-note"),
            repo: &req.old_locator.repo,
            ops: &ops,
            postconditions: &postconditions,
            commit_message: req.commit_message.unwrap_or(&default_msg),
            enforce_overlay: true,
        };
        self.execute_atomic_batch_scoped(&spec, scope_repo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tb_contracts::{CasVerified, EvidenceReceipt, Generation, WriteIntent};

    use crate::{MemberMeta, RunReceiptStorePort, StoreError};

    struct StubStore {
        fail_post_effect: bool,
    }

    impl WorkspaceStore for StubStore {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::NotFound(locator.path.clone()))
        }

        fn commit_verified(&self, _: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("stub".into()))
        }

        fn commit_atomic_batch(
            &self,
            _repo: &str,
            ops: &[AtomicWriteOp],
            _commit_message: &str,
        ) -> Result<Vec<MutationReceipt>, StoreError> {
            if self.fail_post_effect {
                return Err(StoreError::PostEffectFailure("rollback incomplete".into()));
            }
            Ok(ops
                .iter()
                .map(|o| MutationReceipt {
                    repo: o.locator().repo.clone(),
                    path: o.locator().path.clone(),
                    sha256: "0".repeat(64),
                    hash: "0".repeat(16),
                    commit: Some("abc1234".into()),
                })
                .collect())
        }
    }

    struct FailingReceiptStore;

    impl RunReceiptStorePort for FailingReceiptStore {
        fn check_ready(&self) -> Result<(), AppError> {
            Ok(())
        }
        fn record_receipt(&self, _: RunReceipt) -> Result<RunReceipt, AppError> {
            Err(AppError::Io("disk full".into()))
        }
        fn list_receipts(&self, _: usize) -> Result<crate::RunReceiptHistory, AppError> {
            Err(AppError::Io("disk full".into()))
        }
    }

    fn snap_with_note(repo: &str, path: &str, raw: &str) -> VaultSnapshot {
        let mut snap = VaultSnapshot::empty();
        let mut members = BTreeMap::new();
        members.insert(
            repo.to_owned(),
            MemberMeta {
                repo: repo.to_owned(),
                root: "/tmp/stub".into(),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
        snap.members = Arc::new(members);
        let loc = Locator::new(repo, path).unwrap();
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
                description: Some("desc".into()),
                declared_type: None,
            }),
        );
        snap.generation = Generation(1);
        snap
    }

    #[test]
    fn splice_superseded_frontmatter_handles_crlf_quoted_keys_and_rejects_unsafe() {
        let raw = "---\r\n\"status\": accepted\r\ndescription: Auth flow\r\n---\r\n# Auth\r\n\r\nBody\r\n";
        let out = splice_superseded_frontmatter(raw, "facts/auth-v2").unwrap();
        assert!(out.contains("status: superseded\r\n"));
        assert!(out.contains("superseded_by: \"[[facts/auth-v2]]\"\r\n"));
        assert!(out.ends_with("# Auth\r\n\r\nBody\r\n"));

        assert!(
            splice_superseded_frontmatter("---\n# comment\n{type: fact}\n---\nBody\n", "v2")
                .is_none()
        );
        assert!(
            splice_superseded_frontmatter("---\nstatus: # comment\n  accepted\n---\nBody\n", "v2")
                .is_none()
        );
        assert!(
            splice_superseded_frontmatter("---\nstatus: accepted\n---\nBody\n", "a]]").is_none()
        );
    }

    #[test]
    fn is_protected_sleep_target_blocks_normalized_case_and_traversal_variants() {
        let mp = MemberPaths {
            note_root_rel: Some(".2brain/memory".into()),
            code_root_rel: ".".into(),
            audit_only_paths: vec!["AGENTS.md".into(), ".2brain/memory/facts/pinned.md".into()],
        };
        assert!(is_protected_sleep_target(&mp, "/./AGENTS.md"));
        assert!(is_protected_sleep_target(&mp, "agents.md"));
        assert!(is_protected_sleep_target(&mp, ".2brain//engine/write.lock"));
        assert!(is_protected_sleep_target(&mp, ".git\\HEAD"));
        assert!(is_protected_sleep_target(&mp, "foo/../AGENTS.md"));
        assert!(is_protected_sleep_target(&mp, "./facts/pinned.md"));
        assert!(!is_protected_sleep_target(&mp, "facts/auth.md"));
    }

    fn stub_app_with_failing_receipt() -> App<StubStore> {
        let raw = "---\ndescription: Old\nstatus: accepted\n---\n# Old\n";
        let snap = snap_with_note("svc", "facts/old.md", raw);
        App::new(
            StubStore {
                fail_post_effect: false,
            },
            snap,
        )
        .with_run_receipt_store(Arc::new(FailingReceiptStore))
    }

    #[test]
    fn atomic_batch_enforces_rule18_postconditions_and_outcome_unknown_escalation() {
        let app = stub_app_with_failing_receipt();
        let ops = [AtomicWriteOp::Create {
            locator: Locator::new("svc", "facts/new.md").unwrap(),
            content: "---\ndescription: New\n---\n# New\n".into(),
        }];
        let bad_pcs = [Postcondition::ContainsText {
            repo: "secret".into(),
            path: "keys.md".into(),
            needle: "API".into(),
        }];
        let err = app
            .execute_atomic_batch_scoped(
                &AtomicBatchSpec {
                    procedure_id: "p1",
                    repo: "svc",
                    ops: &ops,
                    postconditions: &bad_pcs,
                    commit_message: "msg",
                    enforce_overlay: false,
                },
                Some("svc"),
            )
            .unwrap_err();
        assert!(err.to_string().contains("policy/revoked"));

        // Receipt write failure AFTER committed batch escalates to OutcomeUnknown (Rule #46).
        let esc_err = app
            .execute_atomic_batch_scoped(
                &AtomicBatchSpec {
                    procedure_id: "p2",
                    repo: "svc",
                    ops: &ops,
                    postconditions: &[],
                    commit_message: "msg",
                    enforce_overlay: false,
                },
                Some("svc"),
            )
            .unwrap_err();
        assert!(matches!(esc_err, AppError::OutcomeUnknown(_)));
    }

    #[test]
    fn supersede_note_atomic_enforces_scope_and_snapshot_cas() {
        let app = stub_app_with_failing_receipt();
        let revoked_err = app
            .supersede_note_atomic(
                &SupersedeNoteRequest {
                    old_locator: &Locator::new("secret", "missing.md").unwrap(),
                    old_expected_hash: "deadbeef",
                    new_locator: &Locator::new("secret", "new.md").unwrap(),
                    new_content: "# New\n",
                    commit_message: None,
                    procedure_id: None,
                },
                Some("svc"),
            )
            .unwrap_err();
        assert!(revoked_err.to_string().contains("policy/revoked"));

        let cas_err = app
            .supersede_note_atomic(
                &SupersedeNoteRequest {
                    old_locator: &Locator::new("svc", "facts/old.md").unwrap(),
                    old_expected_hash: "wronghash0000000",
                    new_locator: &Locator::new("svc", "facts/new.md").unwrap(),
                    new_content: "---\ndescription: New\n---\n# New\n",
                    commit_message: None,
                    procedure_id: None,
                },
                Some("svc"),
            )
            .unwrap_err();
        assert!(matches!(cas_err, AppError::CasMismatch(_)));
    }
}
