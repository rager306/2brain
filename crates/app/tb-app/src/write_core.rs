//! Core file mutations, ADR-0009 idempotent outcome execution, post-write diagnostics,
//! and atomic inline ingest (`tb_ingest`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{Value, json};
use tb_contracts::Locator;
use tb_schema::Diagnostic;

use crate::{
    App, AppError, IdempotentOutcome, LinkResolution, OutcomeBegin, VaultSnapshot, WorkspaceStore,
    ingest,
};

impl<W: WorkspaceStore> App<W> {
    pub(crate) fn default_repo_name(&self) -> Option<String> {
        self.snapshot().members.keys().next().cloned()
    }

    pub(crate) fn parse_locator_arg(
        &self,
        args: &serde_json::Map<String, Value>,
    ) -> Result<Locator, AppError> {
        let repo = args
            .get("repo")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.default_repo_name())
            .ok_or_else(|| AppError::InvalidArguments("'repo' is required".into()))?;
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::InvalidArguments("'path' is required".into()))?;
        Locator::new(repo, path).map_err(|e| AppError::InvalidArguments(e.to_string()))
    }

    /// Refresh the snapshot synchronously after a committed mutation.
    ///
    /// Returns `Some(fresh)` only when the workspace store actually reloaded and swapped a
    /// new snapshot; returns `None` when reload is unsupported or fails (`KTD9` honesty).
    pub(crate) fn refresh_after_mutation(&self) -> Option<Arc<VaultSnapshot>> {
        self.reload_full_serialized().ok().flatten()
    }

    /// Incrementally refresh the snapshot synchronously after a bounded single-/two-file mutation.
    ///
    /// Delegates to [`WorkspaceStore::reload_snapshot_incremental`] under `self.refresh_lock` so
    /// untouched notes, schema registries, and posting blocks are shared via `Arc` without racing
    /// concurrent mutations or watcher reloads (Rule #2/#14/#22/#45). Coalesces unchanged
    /// snapshots (e.g. if a watcher reload already indexed the exact disk bytes) without bumping
    /// `Generation` or invalidating derived caches a second time.
    pub(crate) fn refresh_after_mutation_for(
        &self,
        changed: &[Locator],
    ) -> Option<Arc<VaultSnapshot>> {
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = self.snapshot();
        let next_gen = prev.generation.next();
        if let Ok(Some(fresh)) = self
            .store
            .reload_snapshot_incremental(&prev, changed, next_gen)
        {
            if crate::analytics::snapshot_content_unchanged(&prev, &fresh) {
                return Some(prev);
            }
            let arc = Arc::new(fresh);
            self.swap_snapshot_arc(Arc::clone(&arc));
            return Some(arc);
        }
        None
    }

    /// `tb_create_file`
    pub fn create_file(
        &self,
        locator: &Locator,
        content: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        self.create_file_scoped(locator, content, request_id, None)
    }

    /// `tb_create_file` with optional Rule #18 `scope_repo` confinement for `post_write_diagnostics`.
    pub fn create_file_scoped(
        &self,
        locator: &Locator,
        content: &str,
        request_id: Option<&str>,
        scope_repo: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: create {}", locator.path);
        let run = || {
            let _in_flight = self.begin_in_flight_mutation();
            let receipt = self.store.create_file(locator, content, &commit_msg)?;
            let mut payload = json!({ "create_file": receipt });
            attach_post_write_diagnostics(
                &mut payload,
                self.refresh_after_mutation_for(std::slice::from_ref(locator)),
                locator,
                scope_repo,
            );
            Ok(payload)
        };
        if let Some(req_id) = request_id {
            let args = json!({ "repo": locator.repo, "path": locator.path, "content": content });
            let pre = json!({});
            return self.execute_with_outcomes(
                req_id,
                "create_file",
                &locator.repo,
                &args,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    /// `tb_write_file`
    pub fn write_file(
        &self,
        locator: &Locator,
        expected_hash: &str,
        content: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        self.write_file_scoped(locator, expected_hash, content, request_id, None)
    }

    /// `tb_write_file` with optional Rule #18 `scope_repo` confinement for `post_write_diagnostics`.
    pub fn write_file_scoped(
        &self,
        locator: &Locator,
        expected_hash: &str,
        content: &str,
        request_id: Option<&str>,
        scope_repo: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: write {}", locator.path);
        let run = || {
            let _in_flight = self.begin_in_flight_mutation();
            let receipt =
                self.store
                    .write_file_cas(locator, expected_hash, content, &commit_msg)?;
            let mut payload = json!({ "write_file": receipt });
            attach_post_write_diagnostics(
                &mut payload,
                self.refresh_after_mutation_for(std::slice::from_ref(locator)),
                locator,
                scope_repo,
            );
            Ok(payload)
        };
        if let Some(req_id) = request_id {
            let args = json!({ "repo": locator.repo, "path": locator.path, "content": content });
            let pre = json!({ "expected_hash": expected_hash });
            return self.execute_with_outcomes(
                req_id,
                "write_file",
                &locator.repo,
                &args,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    /// `tb_edit_file`
    pub fn edit_file(
        &self,
        locator: &Locator,
        expected_hash: &str,
        old_str: &str,
        new_str: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        self.edit_file_scoped(locator, expected_hash, old_str, new_str, request_id, None)
    }

    /// `tb_edit_file` with optional Rule #18 `scope_repo` confinement for `post_write_diagnostics`.
    pub fn edit_file_scoped(
        &self,
        locator: &Locator,
        expected_hash: &str,
        old_str: &str,
        new_str: &str,
        request_id: Option<&str>,
        scope_repo: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: edit {}", locator.path);
        let run = || {
            let _in_flight = self.begin_in_flight_mutation();
            let receipt =
                self.store
                    .edit_file_cas(locator, expected_hash, old_str, new_str, &commit_msg)?;
            let mut payload = json!({ "edit_file": receipt });
            attach_post_write_diagnostics(
                &mut payload,
                self.refresh_after_mutation_for(std::slice::from_ref(locator)),
                locator,
                scope_repo,
            );
            Ok(payload)
        };
        if let Some(req_id) = request_id {
            let args = json!({
                "repo": locator.repo,
                "path": locator.path,
                "old_str": old_str,
                "new_str": new_str,
            });
            let pre = json!({ "expected_hash": expected_hash });
            return self.execute_with_outcomes(
                req_id,
                "edit_file",
                &locator.repo,
                &args,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    /// `tb_delete_file`
    pub fn delete_file(
        &self,
        locator: &Locator,
        expected_hash: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: delete {}", locator.path);
        let run = || {
            let _in_flight = self.begin_in_flight_mutation();
            let commit = self
                .store
                .delete_file_cas(locator, expected_hash, &commit_msg)?;
            self.refresh_after_mutation_for(std::slice::from_ref(locator));
            Ok(json!({
                "delete_file": {
                    "repo": locator.repo,
                    "path": locator.path,
                    "deleted": true,
                    "commit": commit,
                }
            }))
        };
        if let Some(req_id) = request_id {
            let args = json!({ "repo": locator.repo, "path": locator.path });
            let pre = json!({ "expected_hash": expected_hash });
            return self.execute_with_outcomes(
                req_id,
                "delete_file",
                &locator.repo,
                &args,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    /// `tb_rename`
    pub fn rename_file(
        &self,
        from: &Locator,
        to: &Locator,
        expected_hash: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: rename {} -> {}", from.path, to.path);
        let run = || {
            let _in_flight = self.begin_in_flight_mutation();
            let receipt = self
                .store
                .rename_file_cas(from, to, expected_hash, &commit_msg)?;
            self.refresh_after_mutation_for(&[from.clone(), to.clone()]);
            Ok(json!({ "rename": receipt }))
        };
        if let Some(req_id) = request_id {
            let args = json!({
                "repo": from.repo,
                "path": from.path,
                "new_path": to.path,
            });
            let pre = json!({ "expected_hash": expected_hash });
            return self.execute_with_outcomes(req_id, "rename", &from.repo, &args, &pre, run);
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    pub(crate) fn execute_with_outcomes<F>(
        &self,
        request_id: &str,
        verb: &str,
        workspace: &str,
        arguments: &Value,
        preconditions: &Value,
        action: F,
    ) -> Result<IdempotentOutcome, AppError>
    where
        F: FnOnce() -> Result<Value, AppError>,
    {
        match self
            .outcomes
            .begin_mutation(request_id, verb, workspace, arguments, preconditions)?
        {
            OutcomeBegin::Disabled => {
                let payload = action()?;
                Ok(IdempotentOutcome {
                    payload,
                    outcome_state: None,
                    replayed: false,
                })
            }
            OutcomeBegin::Replay {
                payload,
                outcome_state,
            } => Ok(IdempotentOutcome {
                payload,
                outcome_state: Some(outcome_state),
                replayed: true,
            }),
            OutcomeBegin::Reserved(mut session) => {
                session.record_prepared()?;
                match action() {
                    Ok(payload) => {
                        session.finish_committed(&payload)?;
                        Ok(IdempotentOutcome {
                            payload,
                            outcome_state: Some("committed"),
                            replayed: false,
                        })
                    }
                    Err(err) => {
                        // ADR-0009 D4 & Rule #7: `Prepared -> Rejected` is valid ONLY on definite
                        // pre-effect failures (zero disk state changed). Post-effect failures
                        // (`OutcomeUnknown`) advance `Prepared -> Executing` so crash recovery
                        // and `doctor` report `unresolved=1` (never `corrupt=1`). Never discard
                        // journal finalization errors: a failed append leaves the journal in
                        // `Prepared` (ambiguous), which must surface as `OutcomeUnknown`.
                        if err.is_post_effect() {
                            if let Err(fin_err) = session.finish_unknown() {
                                return Err(AppError::OutcomeUnknown(format!(
                                    "{err}; outcome journal finalization failed: {fin_err}"
                                )));
                            }
                            Err(err)
                        } else {
                            if let Err(fin_err) = session.finish_rejected(&err.to_string()) {
                                return Err(AppError::OutcomeUnknown(format!(
                                    "pre-effect failure ({err}), and recording rejected outcome failed: {fin_err}"
                                )));
                            }
                            Err(err)
                        }
                    }
                }
            }
        }
    }
}

const MAX_MCP_INGEST_BYTES: usize = 2 * 1024 * 1024; // 2 MiB inline MCP payload cap
pub(crate) const MAX_DURABLE_RESPONSE_BYTES: usize = 48 * 1024; // Stays safely under 64 KiB journal frame cap
/// Maximum number of per-file diagnostics attached to a self-verifying mutation receipt
/// (`post_write_diagnostics`), keeping serialized payloads well below ADR-0009's 64 KiB frame cap.
pub const MAX_POST_WRITE_DIAGNOSTICS: usize = 20;
const MAX_POST_WRITE_DIAG_MESSAGE_CHARS: usize = 256;

fn truncate_diag_message(msg: &str) -> String {
    if msg.chars().count() <= MAX_POST_WRITE_DIAG_MESSAGE_CHARS {
        return msg.to_owned();
    }
    let keep = MAX_POST_WRITE_DIAG_MESSAGE_CHARS.saturating_sub(3);
    let mut out: String = msg.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// Collect bounded, deterministic post-write diagnostics for a single mutated note directly
/// from an already-reloaded in-memory [`VaultSnapshot`] (zero extra disk scans).
///
/// Combines schema/frontmatter/UTF-8 diagnostics from `snap.diagnostics` with in-memory
/// wikilink resolution (`unresolved-link`, `ambiguous-link`), enforces Rule #18 `scope_repo`
/// isolation (never probing out-of-scope `::repo` targets), sorts `Severity::Error` ahead of
/// warnings/drift (Rule #36), truncates messages on UTF-8 char boundaries to `<= 256` chars,
/// and caps the returned vector at [`MAX_POST_WRITE_DIAGNOSTICS`] (`20`).
#[must_use]
pub fn collect_post_write_diagnostics(
    snap: &VaultSnapshot,
    locator: &Locator,
    scope_repo: Option<&str>,
) -> (Vec<Diagnostic>, usize, bool) {
    let mut items: Vec<Diagnostic> = snap
        .diagnostics
        .iter()
        .filter(|d| d.repo == locator.repo && d.path == locator.path)
        .cloned()
        .collect();

    if let Some(file) = snap.files.get(locator)
        && scope_repo.is_none_or(|sr| locator.repo == sr)
    {
        if let Some((degree, detached_nodes)) =
            tb_cognition::check_hub_overloaded_scoped(&snap.graph, locator, scope_repo)
        {
            items.push(Diagnostic {
                repo: locator.repo.clone(),
                path: locator.path.clone(),
                byte_start: 0,
                code: "hub-overloaded".to_owned(),
                severity: tb_schema::Severity::Warning,
                message: format!(
                    "overloaded hub '{}' (degree={degree}, detached={detached_nodes}): split into map + satellites",
                    locator.path
                ),
            });
        }

        let mut same_repo_targets: BTreeMap<Locator, usize> = BTreeMap::new();
        for wl in &file.doc.wikilinks {
            let explicit_repo = wl.repo.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if let (Some(sr), Some(target_repo)) = (scope_repo, explicit_repo)
                && target_repo != sr
            {
                // Rule #18 / Rule #28: skip probing out-of-scope repos to prevent existence oracles.
                continue;
            }
            match snap.resolve_link(&locator.repo, &wl.target, explicit_repo) {
                LinkResolution::Resolved(target_loc) => {
                    if target_loc.repo == locator.repo && target_loc != *locator {
                        same_repo_targets
                            .entry(target_loc)
                            .and_modify(|pos| {
                                if wl.byte_start < *pos {
                                    *pos = wl.byte_start;
                                }
                            })
                            .or_insert(wl.byte_start);
                    }
                }
                LinkResolution::Unresolved => {
                    items.push(Diagnostic {
                        repo: locator.repo.clone(),
                        path: locator.path.clone(),
                        byte_start: wl.byte_start,
                        code: "unresolved-link".to_owned(),
                        severity: tb_schema::Severity::Warning,
                        message: format!("unresolved wikilink '{}'", wl.raw),
                    });
                }
                LinkResolution::Ambiguous(matches) => {
                    let cands: Vec<String> = matches
                        .iter()
                        .filter(|m| scope_repo.is_none_or(|sr| m.repo == sr))
                        .map(|m| format!("{}::{}", m.repo, m.path))
                        .collect();
                    items.push(Diagnostic {
                        repo: locator.repo.clone(),
                        path: locator.path.clone(),
                        byte_start: wl.byte_start,
                        code: "ambiguous-link".to_owned(),
                        severity: tb_schema::Severity::Warning,
                        message: format!(
                            "ambiguous wikilink '{}' matches {}",
                            wl.raw,
                            cands.join(", ")
                        ),
                    });
                }
            }
        }
        // Include resolved same-repo targets linked via bare `supersedes`/`conflicts_with` edges.
        if let Some(nid) = snap.graph.node_id(locator) {
            for &dst_id in snap.graph.out_neighbors(nid).0 {
                if let Some(target_loc) = snap.graph.locator(dst_id)
                    && target_loc.repo == locator.repo
                    && target_loc != locator
                {
                    same_repo_targets.entry(target_loc.clone()).or_insert(0);
                }
            }
        }
        for (target_loc, first_byte_start) in same_repo_targets {
            if let Some((degree, detached_nodes)) =
                tb_cognition::check_hub_overloaded_scoped(&snap.graph, &target_loc, scope_repo)
            {
                items.push(Diagnostic {
                    repo: locator.repo.clone(),
                    path: locator.path.clone(),
                    byte_start: first_byte_start,
                    code: "hub-overloaded".to_owned(),
                    severity: tb_schema::Severity::Warning,
                    message: format!(
                        "linked hub '{}' is overloaded (degree={degree}, detached={detached_nodes}): split into map + satellites",
                        target_loc.path
                    ),
                });
            }
        }
    }

    items.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.byte_start.cmp(&b.byte_start))
            .then_with(|| a.code.cmp(&b.code))
            .then_with(|| a.message.cmp(&b.message))
    });

    let total = items.len();
    let truncated = total > MAX_POST_WRITE_DIAGNOSTICS;
    items.truncate(MAX_POST_WRITE_DIAGNOSTICS);
    for d in &mut items {
        d.message = truncate_diag_message(&d.message);
    }
    (items, total, truncated)
}

pub(crate) fn attach_post_write_diagnostics(
    payload: &mut Value,
    fresh: Option<Arc<VaultSnapshot>>,
    locator: &Locator,
    scope_repo: Option<&str>,
) {
    if let Some(snap) = fresh
        && let Some(obj) = payload.as_object_mut()
    {
        let (diags, total, truncated) = collect_post_write_diagnostics(&snap, locator, scope_repo);
        obj.insert("post_write_diagnostics".to_owned(), json!(diags));
        obj.insert("post_write_diagnostics_total".to_owned(), json!(total));
        obj.insert(
            "post_write_diagnostics_truncated".to_owned(),
            json!(truncated),
        );
    }
}

impl<W: WorkspaceStore> App<W> {
    /// Fail-closed inline ingest (`tb_ingest`) converting text/md/html/csv/json/jsonl payloads,
    /// enforcing schema/link/duplicate/description gates, requiring explicit CAS `expected_hash`
    /// for every refresh target, and committing atomically via `WorkspaceStore::commit_ingest_batch`.
    pub fn ingest_payload(
        &self,
        args: &serde_json::Map<String, Value>,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::InvalidArguments("'content' string is required".into()))?;
        if content.len() > MAX_MCP_INGEST_BYTES {
            return Err(AppError::InvalidArguments(format!(
                "ingest content exceeds max inline size ({} > {MAX_MCP_INGEST_BYTES} bytes)",
                content.len()
            )));
        }
        let format_str = args.get("format").and_then(Value::as_str).unwrap_or("md");
        let format = ingest::IngestFormat::parse_flag(format_str)
            .map_err(|e| AppError::InvalidArguments(e.to_string()))?
            .unwrap_or(ingest::IngestFormat::Markdown);
        let stem = args
            .get("stem")
            .or_else(|| args.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::InvalidArguments("'stem' (or 'title') is required".into()))?;
        let dest = args.get("dest").and_then(Value::as_str).unwrap_or("inbox");
        let initial_snap = self.snapshot();
        let target_repo = match args.get("repo").and_then(Value::as_str) {
            Some(r) => {
                let Some(meta) = initial_snap.members.get(r) else {
                    return Err(AppError::NotFound(format!("unknown repo '{r}'")));
                };
                if meta.role.eq_ignore_ascii_case("dependency") {
                    return Err(AppError::InvalidArguments(format!(
                        "policy/read_only_member: refusing to ingest into read-only dependency repo '{r}'"
                    )));
                }
                r.to_owned()
            }
            None => ingest::resolve_default_writable_repo(&initial_snap)
                .map_err(AppError::InvalidArguments)?,
        };
        let default_type = args
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let captured_date = args
            .get("date")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source_label = args
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(stem)
            .to_owned();
        let dry_run = args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let refresh = args
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_unresolved_links = args
            .get("allow_unresolved_links")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_ambiguous_links = args
            .get("allow_ambiguous_links")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parse_opt_f64 = |key: &str| -> Result<Option<f64>, AppError> {
            match args.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => v.as_f64().map(Some).ok_or_else(|| {
                    AppError::InvalidArguments(format!("'{key}' must be a finite number"))
                }),
            }
        };
        let dedup_score_threshold = parse_opt_f64("dedup_threshold")?;
        let minhash_threshold = parse_opt_f64("minhash_threshold")?;

        let conv_opts = ingest::ConvertOptions {
            repo: target_repo.clone(),
            dest_dir: dest.to_owned(),
            default_type,
            captured_date,
            source_label,
        };
        let drafts = ingest::convert_source(stem, format, content.as_bytes(), &conv_opts)
            .map_err(|e| AppError::InvalidArguments(e.to_string()))?;

        let mut batch_locators = BTreeSet::new();
        let mut duplicate_targets = BTreeSet::new();
        for d in &drafts {
            if !batch_locators.insert(d.locator.clone()) {
                duplicate_targets.insert(d.locator.clone());
            }
        }

        let gate_opts = ingest::IngestGateOptions {
            allow_unresolved_links,
            allow_ambiguous_links,
            refresh_existing: refresh,
            dedup_score_threshold,
            minhash_threshold,
        };

        if dry_run {
            let dedup_idx = self.dedup_index_cached(&initial_snap, Some(&target_repo));
            let mut reports = Vec::with_capacity(drafts.len());
            for d in &drafts {
                let mut rep = ingest::evaluate_ingest_draft_with_dedup(
                    &initial_snap,
                    d,
                    &batch_locators,
                    &gate_opts,
                    Some(dedup_idx.as_ref()),
                );
                if duplicate_targets.contains(&d.locator) {
                    rep.admitted = false;
                    rep.errors.push(format!(
                        "batch_collision: multiple records map to target '{}'",
                        d.locator.path
                    ));
                }
                reports.push(rep);
            }
            let all_admitted = reports.iter().all(|r| r.admitted);
            return Ok(IdempotentOutcome {
                payload: json!({
                    "ingest": {
                        "ok": all_admitted,
                        "dry_run": true,
                        "repo": target_repo,
                        "written": 0,
                        "reports": reports,
                    }
                }),
                outcome_state: None,
                replayed: false,
            });
        }

        // Collect explicit caller CAS hashes before entering outcome replay so preconditions are
        // stably bound to the request digest.
        let mut expected_hashes: BTreeMap<String, String> = BTreeMap::new();
        if let Some(map) = args.get("expected_hashes").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(h) = v.as_str() {
                    expected_hashes.insert(k.clone(), h.to_owned());
                }
            }
        }
        if let Some(single_hash) = args.get("expected_hash").and_then(Value::as_str)
            && drafts.len() == 1
        {
            expected_hashes
                .entry(drafts[0].locator.path.clone())
                .or_insert_with(|| single_hash.to_owned());
        }

        let repo_for_commit = target_repo.clone();
        let durable_bound = request_id.is_some();
        // Run snapshot-dependent gating, CAS checks, and commit INSIDE `run` so outcome-registry
        // retries with the same `request_id` replay cleanly instead of failing on post-commit state.
        let run = || {
            let snap = self.snapshot();
            let dedup_idx = self.dedup_index_cached(&snap, Some(&repo_for_commit));
            let mut reports = Vec::with_capacity(drafts.len());
            for d in &drafts {
                let mut rep = ingest::evaluate_ingest_draft_with_dedup(
                    &snap,
                    d,
                    &batch_locators,
                    &gate_opts,
                    Some(dedup_idx.as_ref()),
                );
                if duplicate_targets.contains(&d.locator) {
                    rep.admitted = false;
                    rep.errors.push(format!(
                        "batch_collision: multiple records map to target '{}'",
                        d.locator.path
                    ));
                }
                reports.push(rep);
            }

            if !reports.iter().all(|r| r.admitted) {
                let summary: Vec<String> = reports
                    .iter()
                    .filter(|r| !r.admitted)
                    .map(|r| format!("{}: {}", r.locator.path, r.errors.join("; ")))
                    .collect();
                return Err(AppError::InvalidArguments(format!(
                    "ingest gate rejected batch: {}",
                    summary.join(" | ")
                )));
            }

            let mut ops = Vec::with_capacity(drafts.len());
            for (d, rep) in drafts.iter().zip(reports.iter()) {
                let expected_hash = if rep.action == ingest::IngestAction::Refresh {
                    let caller_hash = expected_hashes.get(&d.locator.path).ok_or_else(|| {
                        AppError::InvalidArguments(format!(
                            "policy/freshness: refresh target '{}' requires expected_hash (or expected_hashes[\"{}\"])",
                            d.locator.path, d.locator.path
                        ))
                    })?;
                    if let Some(existing) = snap.files.get(&d.locator)
                        && caller_hash != &existing.short_hash
                        && !caller_hash.eq_ignore_ascii_case(&existing.sha256.to_hex())
                    {
                        return Err(AppError::CasMismatch(format!(
                            "expected_hash_mismatch on '{}': expected '{}', actual '{}'",
                            d.locator.path, caller_hash, existing.short_hash
                        )));
                    }
                    Some(caller_hash.clone())
                } else {
                    None
                };
                ops.push(ingest::IngestWriteOp {
                    locator: d.locator.clone(),
                    content: d.content.clone(),
                    expected_hash,
                });
            }

            let commit_msg = format!("2brain: ingest {} note(s)", ops.len());
            let changed_locs: Vec<Locator> = ops.iter().map(|o| o.locator.clone()).collect();
            let receipts = self
                .store
                .commit_ingest_batch(&repo_for_commit, &ops, &commit_msg)?;
            self.refresh_after_mutation_for(&changed_locs);

            let commit_sha = receipts.first().and_then(|r| r.commit.clone());
            let full_payload = json!({
                "ingest": {
                    "ok": true,
                    "dry_run": false,
                    "repo": repo_for_commit,
                    "written": receipts.len(),
                    "receipts": receipts,
                    "reports": reports,
                }
            });
            // Keep durable outcome-registry replay responses safely under the 64 KiB journal frame limit.
            if durable_bound && serde_json::to_vec(&full_payload).is_err_and(|_| true)
                || (durable_bound
                    && serde_json::to_vec(&full_payload)
                        .is_ok_and(|b| b.len() > MAX_DURABLE_RESPONSE_BYTES))
            {
                return Ok(json!({
                    "ingest": {
                        "ok": true,
                        "dry_run": false,
                        "repo": repo_for_commit,
                        "written": ops.len(),
                        "commit": commit_sha,
                        "summary_only": true,
                    }
                }));
            }
            Ok(full_payload)
        };
        if let Some(req_id) = request_id {
            let args_val = Value::Object(args.clone());
            let pre = json!({ "expected_hashes": expected_hashes });
            return self.execute_with_outcomes(
                req_id,
                "ingest",
                &target_repo,
                &args_val,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }
}
