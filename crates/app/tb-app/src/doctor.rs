//! Application-layer `2brain doctor` DAG orchestrator and SpeculativeOverlay-verified `FixPlan`.
//!
//! Aggregates workspace configuration, review-decision journal integrity, schema diagnostics,
//! 6-class broken-link root causes (with per-commit Git rename history), anchor drift,
//! description & claim audits, and repo-scoped graph health/fragility under strict Rule #18
//! isolation and Rule #12 partial-effect honesty.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use tb_cognition::{
    AnchorDriftFinding, BrokenLinkCause, BrokenLinkFinding, CheckCategory, CheckStatus,
    DoctorCheck, DoctorFinding, DoctorReport, FixSafety, GovernanceNoteItem, GovernanceTaskItem,
    LiveTargetInfo, analyze_fragility_scoped as run_fragility_scoped,
    audit_contradictions as run_contradictions, check_anchor_drift, classify_broken_link,
    evaluate_doctor_dag, evaluate_governance_check, is_confident_fuzzy_autofix,
    placeholder_ignore_dir, suggest_schema_types,
};
use tb_contracts::{Locator, TaskPacket, TaskStatus};
use tb_schema::Severity;
use tb_syntax::{FrontmatterValue, WikiLink, parse_document};

use crate::ingest::{DescriptionIssueKind, IngestWriteOp, audit_descriptions};
use crate::overlay::{OverlaySpec, SpeculativeOverlayReport, evaluate_overlay};
use crate::{
    App, AppError, LinkResolution, VaultSnapshot, WorkspaceStore, compute_snapshot_health,
    extract_claims_scoped, file_stem,
};

/// Known check IDs registered by the workspace doctor orchestrator.
pub const WORKSPACE_CHECK_IDS: &[&str] = &[
    "config/manifests-and-ignore",
    "journals/review-decisions",
    "schema/types-and-frontmatter",
    "links/broken",
    "links/ambiguous-and-anchors",
    "content/descriptions-and-claims",
    "graph/connectivity-and-fragility",
    "governance/open-work",
];

/// Host-level check IDs accepted by `--only` when invoked from the CLI.
pub const HOST_CHECK_IDS: &[&str] = &[
    "env/daemon-socket",
    "env/legacy-drift",
    "env/stale-worktrees",
    "journals/outcome-registry",
    "journals/audit-log",
    "journals/sleep-tombstones",
    "journals/json-stores",
];

/// Maximum number of Git commits inspected for rename history during doctor runs.
const MAX_GIT_RENAME_COMMITS: usize = 500;

/// Allowlist of writable workspace member roles (Rule #17).
fn is_writable_member(snap: &VaultSnapshot, repo: &str) -> bool {
    snap.members
        .get(repo)
        .is_some_and(|m| matches!(m.role.as_str(), "own" | "primary" | "editable"))
}

/// Options controlling `run_workspace_doctor` and `App::doctor`.
#[derive(Clone, Debug)]
pub struct DoctorOptions {
    /// Optional repository slug enforcing Rule #18 isolation.
    pub repo_filter: Option<String>,
    /// Optional filter list of category names (`links`, `schema`, ...) or exact check IDs.
    pub only: Vec<String>,
    /// Treat warnings as non-healthy (`exit_code = 1`).
    pub strict: bool,
    /// Maximum detailed findings emitted per check (`1..=500`, default `50`).
    pub limit: usize,
    /// Whether to inspect offline Git rename history (`git log --diff-filter=R -M`).
    pub include_git_renames: bool,
    /// Pre-filtered governance task summaries loaded from the workspace `TaskStorePort`.
    pub governance_tasks: Vec<GovernanceTaskItem>,
    /// Optional read-only load error when inspecting `.2brain/engine/tasks`.
    pub governance_task_error: Option<String>,
    /// Set to `true` when no `TaskStorePort` was available (e.g. legacy raw socket without task store).
    pub governance_tasks_unavailable: bool,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            repo_filter: None,
            only: Vec::new(),
            strict: false,
            limit: 50,
            include_git_renames: true,
            governance_tasks: Vec::new(),
            governance_task_error: None,
            governance_tasks_unavailable: false,
        }
    }
}

/// Convert persisted [`TaskPacket`]s into pure-domain [`GovernanceTaskItem`]s under Rule #18
/// `repo_filter` isolation (excluding unscoped or cross-repo tasks when restricted).
#[must_use]
pub fn filter_governance_tasks(
    tasks: &[TaskPacket],
    repo_filter: Option<&str>,
) -> Vec<GovernanceTaskItem> {
    tasks
        .iter()
        .filter(|pkt| match repo_filter {
            None => true,
            Some(allowed) => {
                !pkt.scope_repos.is_empty() && pkt.scope_repos.iter().all(|r| r == allowed)
            }
        })
        .map(|pkt| {
            let status = match pkt.status {
                TaskStatus::Open => "open",
                TaskStatus::Paused => "paused",
                TaskStatus::Blocked => "blocked",
                TaskStatus::Completed => "completed",
                TaskStatus::Cancelled => "cancelled",
            };
            let unresolved_pending_ops = pkt
                .pending_operations
                .iter()
                .filter(|op| {
                    !matches!(
                        op.state.trim().to_ascii_lowercase().as_str(),
                        "committed" | "rejected" | "compensated" | "reconciled"
                    )
                })
                .count();
            GovernanceTaskItem {
                task_id: pkt.task_id.clone(),
                title: pkt.title.clone(),
                status: status.to_owned(),
                unchecked_steps: pkt.unchecked_steps.len(),
                unresolved_pending_ops,
            }
        })
        .collect()
}

/// Full structured output of a workspace doctor run, including detailed broken-link and anchor
/// findings so CLI/app fix-planners can construct span-exact edits without re-scanning.
#[derive(Clone, Debug)]
pub struct DoctorRunOutput {
    pub report: DoctorReport,
    pub broken_links: Vec<BrokenLinkFinding>,
    pub anchor_drifts: Vec<AnchorDriftFinding>,
}

/// One span-exact edit planned by `2brain doctor --fix`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DoctorFixEdit {
    pub locator: Locator,
    pub expected_hash: String,
    pub fix_safety: FixSafety,
    pub check_id: String,
    pub reason: String,
    pub old_snippet: String,
    pub new_snippet: String,
    pub byte_start: usize,
    pub byte_end: usize,
}

/// Complete, SpeculativeOverlay-verified fix plan produced before touching disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DoctorFixPlan {
    pub edits: Vec<DoctorFixEdit>,
    pub files_touched: usize,
    pub overlay: SpeculativeOverlayReport,
    pub monotonic: bool,
    pub blocked_reason: Option<String>,
    /// Internal per-file patched text (omitted from serialized JSON output).
    #[serde(skip)]
    pub patched_files: BTreeMap<Locator, (String, String)>,
}

/// Outcome of executing or dry-running a [`DoctorFixPlan`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DoctorApplyResult {
    pub applied: bool,
    pub dry_run: bool,
    pub files_modified: usize,
    pub edits_applied: usize,
    pub commits: Vec<String>,
    pub overlay: SpeculativeOverlayReport,
    pub blocked_reason: Option<String>,
}

/// Validate `--only` filter entries against all known categories and check IDs.
pub fn validate_only_filters(only: &[String], allow_host_checks: bool) -> Result<(), AppError> {
    for raw in only {
        let token = raw.trim();
        if token.is_empty() {
            return Err(AppError::InvalidArguments(
                "'only' filter must not contain empty entries".into(),
            ));
        }
        let is_cat = CheckCategory::parse(token).is_some();
        let is_ws_id = WORKSPACE_CHECK_IDS.contains(&token);
        let is_host_id = allow_host_checks && HOST_CHECK_IDS.contains(&token);
        if !is_cat && !is_ws_id && !is_host_id {
            let mut valid: Vec<&str> = CheckCategory::ALL
                .iter()
                .map(|c| c.as_str())
                .chain(WORKSPACE_CHECK_IDS.iter().copied())
                .collect();
            if allow_host_checks {
                valid.extend_from_slice(HOST_CHECK_IDS);
            }
            return Err(AppError::InvalidArguments(format!(
                "unknown doctor filter '{token}'; valid categories/check IDs: {}",
                valid.join(", ")
            )));
        }
    }
    Ok(())
}

/// Return true if `(check_id, category)` is selected by `only` (empty `only` selects everything).
#[must_use]
pub fn filter_matches(only: &[String], check_id: &str, category: CheckCategory) -> bool {
    if only.is_empty() {
        return true;
    }
    only.iter().any(|raw| {
        let token = raw.trim();
        token == check_id || CheckCategory::parse(token) == Some(category)
    })
}

/// Collapse per-commit Git rename groups `(old -> new)` ordered newest-first into a lookup map
/// `(repo, old_path_or_stem) -> Vec<live_new_locator>`, filtering strictly to live `snap.files`.
///
/// Resolving each commit's rename set simultaneously against strictly newer commits guarantees
/// that same-commit shifts/swaps (`m.md -> a.md` + `z.md -> m.md`) map `m -> a` and `z -> m`,
/// never flattening `z -> a`.
fn build_live_git_rename_map(
    snap: &VaultSnapshot,
    commit_groups: &[Vec<(Locator, Locator)>],
    repo_filter: Option<&str>,
) -> BTreeMap<(String, String), Vec<Locator>> {
    let mut resolved_latest: BTreeMap<Locator, Locator> = BTreeMap::new();
    for group in commit_groups {
        // Snapshot the state from strictly newer commits before resolving this commit's pairs.
        let newer_snapshot = resolved_latest.clone();
        let mut updates: Vec<(Locator, Locator)> = Vec::new();
        for (old_loc, new_loc) in group {
            if let Some(allowed) = repo_filter
                && (old_loc.repo != allowed || new_loc.repo != allowed)
            {
                continue;
            }
            if old_loc.repo != new_loc.repo {
                continue;
            }
            let target = newer_snapshot
                .get(new_loc)
                .cloned()
                .unwrap_or_else(|| new_loc.clone());
            updates.push((old_loc.clone(), target));
        }
        for (old_loc, target) in updates {
            resolved_latest.entry(old_loc).or_insert(target);
        }
    }

    let mut by_key: BTreeMap<(String, String), BTreeSet<Locator>> = BTreeMap::new();
    for (old_loc, final_loc) in resolved_latest {
        // Rule #29: only live files in the current snapshot may be suggested as rename targets.
        if !snap.files.contains_key(&final_loc) || snap.files.contains_key(&old_loc) {
            continue;
        }
        let repo = old_loc.repo.clone();
        let no_ext = old_loc
            .path
            .strip_suffix(".md")
            .unwrap_or(&old_loc.path)
            .to_owned();
        let stem = file_stem(&old_loc.path).to_owned();
        by_key
            .entry((repo.clone(), old_loc.path.clone()))
            .or_default()
            .insert(final_loc.clone());
        by_key
            .entry((repo.clone(), no_ext))
            .or_default()
            .insert(final_loc.clone());
        by_key.entry((repo, stem)).or_default().insert(final_loc);
    }

    by_key
        .into_iter()
        .map(|(k, set)| (k, set.into_iter().collect()))
        .collect()
}

fn extract_aliases(fm: Option<&BTreeMap<String, FrontmatterValue>>) -> Vec<String> {
    let Some(map) = fm else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in ["aliases", "alias"] {
        if let Some(val) = map.get(key) {
            match val {
                FrontmatterValue::String(s) => {
                    if !s.trim().is_empty() {
                        out.push(s.trim().to_owned());
                    }
                }
                FrontmatterValue::Seq(items) => {
                    for item in items {
                        if let FrontmatterValue::String(s) = item
                            && !s.trim().is_empty()
                        {
                            out.push(s.trim().to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

fn build_live_targets(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> (Vec<LiveTargetInfo>, HashMap<Locator, usize>) {
    let mut targets = Vec::new();
    let mut index = HashMap::new();
    for (loc, file) in &snap.files {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        let stem = file_stem(&loc.path);
        let unique_stem = snap
            .stem_index
            .get(&(loc.repo.clone(), stem.to_owned()))
            .is_some_and(|v| v.len() == 1);
        let aliases = extract_aliases(file.doc.frontmatter.as_ref());
        // Rule #18: compute in-degree strictly from unmasked (same-repo when scoped) neighbors.
        let in_degree = snap.graph.node_id(loc).map_or(0, |nid| {
            snap.graph
                .in_neighbors(nid)
                .0
                .iter()
                .filter(|&&src_id| {
                    repo_filter.is_none_or(|allowed| {
                        snap.graph
                            .locator(src_id)
                            .is_some_and(|sl| sl.repo == allowed)
                    })
                })
                .count()
        });
        let idx = targets.len();
        targets.push(LiveTargetInfo::new(
            loc.clone(),
            unique_stem,
            file.declared_type.clone(),
            &aliases,
            in_degree,
        ));
        index.insert(loc.clone(), idx);
    }
    (targets, index)
}

/// Run all workspace-layer doctor checks on `snap` and `store`, optionally merging pre-computed
/// host checks (provided by the CLI) before evaluating the DAG `cascade-skip` graph.
pub fn run_workspace_doctor<W: WorkspaceStore>(
    store: &W,
    snap: &VaultSnapshot,
    opts: &DoctorOptions,
    host_checks: Vec<DoctorCheck>,
) -> Result<DoctorRunOutput, AppError> {
    validate_only_filters(&opts.only, !host_checks.is_empty())?;
    let cap = opts.limit.clamp(1, 500);
    let repo_filter = opts.repo_filter.as_deref();

    let run_links_broken = filter_matches(&opts.only, "links/broken", CheckCategory::Links);
    let run_config = filter_matches(
        &opts.only,
        "config/manifests-and-ignore",
        CheckCategory::Config,
    );
    let need_links = run_links_broken || run_config;
    let need_anchors = filter_matches(
        &opts.only,
        "links/ambiguous-and-anchors",
        CheckCategory::Links,
    );

    let (live_targets, live_index_owned) = if need_links {
        build_live_targets(snap, repo_filter)
    } else {
        (Vec::new(), HashMap::new())
    };
    let live_by_locator: HashMap<&Locator, usize> =
        live_index_owned.iter().map(|(k, &v)| (k, v)).collect();

    let git_renames = if run_links_broken && opts.include_git_renames {
        let groups = store
            .load_git_renames(repo_filter, MAX_GIT_RENAME_COMMITS)
            .unwrap_or_default();
        build_live_git_rename_map(snap, &groups, repo_filter)
    } else {
        BTreeMap::new()
    };

    let mut unresolved_raw: Vec<(&Locator, &WikiLink, String)> = Vec::new();
    let mut inbound_counts: HashMap<(String, String), usize> = HashMap::new();
    let mut ambiguous_items: Vec<(&Locator, &WikiLink, Vec<Locator>)> = Vec::new();
    let mut anchor_drifts: Vec<AnchorDriftFinding> = Vec::new();

    if need_links || need_anchors {
        for (loc, file) in &snap.files {
            if let Some(allowed) = repo_filter
                && loc.repo != allowed
            {
                continue;
            }
            for wl in &file.doc.wikilinks {
                let eff_repo = wl.repo.as_deref().unwrap_or(loc.repo.as_str());
                if let Some(allowed) = repo_filter
                    && eff_repo != allowed
                {
                    // Rule #18: never probe out-of-scope or revoked repositories.
                    continue;
                }
                match snap.resolve_link(&loc.repo, &wl.target, wl.repo.as_deref()) {
                    LinkResolution::Resolved(target_loc) => {
                        if need_anchors
                            && let Some(ref anchor) = wl.anchor
                            && let Some(target_file) = snap.files.get(&target_loc)
                            && let Some(suggestions) =
                                check_anchor_drift(&target_file.doc.anchors, anchor)
                        {
                            let fix_safety = if suggestions.len() == 1 {
                                FixSafety::Unsafe
                            } else {
                                FixSafety::Manual
                            };
                            anchor_drifts.push(AnchorDriftFinding {
                                source: loc.clone(),
                                line: wl.line,
                                byte_start: wl.byte_start,
                                byte_end: wl.byte_end,
                                raw: wl.raw.clone(),
                                resolved_target: target_loc,
                                missing_anchor: anchor.clone(),
                                fix_safety,
                                suggestions,
                            });
                        }
                    }
                    LinkResolution::Ambiguous(cands) => {
                        if need_anchors {
                            ambiguous_items.push((loc, wl, cands));
                        }
                    }
                    LinkResolution::Unresolved => {
                        if need_links {
                            let norm_key = (
                                eff_repo.to_owned(),
                                wl.target
                                    .trim()
                                    .strip_suffix(".md")
                                    .unwrap_or(wl.target.trim())
                                    .to_ascii_lowercase(),
                            );
                            *inbound_counts.entry(norm_key).or_insert(0) += 1;
                            unresolved_raw.push((loc, wl, eff_repo.to_owned()));
                        }
                    }
                }
            }
        }
    }

    let mut broken_links: Vec<BrokenLinkFinding> = Vec::with_capacity(unresolved_raw.len());
    let mut broken_link_breakdown: BTreeMap<String, usize> = BTreeMap::new();
    let mut placeholder_dirs: BTreeSet<String> = BTreeSet::new();
    let mut missing_concept_demand: BTreeMap<String, usize> = BTreeMap::new();

    for (loc, wl, eff_repo) in unresolved_raw {
        let norm_key = (
            eff_repo.clone(),
            wl.target
                .trim()
                .strip_suffix(".md")
                .unwrap_or(wl.target.trim())
                .to_ascii_lowercase(),
        );
        let inbound = inbound_counts.get(&norm_key).copied().unwrap_or(1);
        let finding = classify_broken_link(
            loc,
            wl.line,
            wl.byte_start,
            wl.byte_end,
            &wl.raw,
            &wl.target,
            wl.field.as_deref(),
            wl.repo.as_deref(),
            wl.anchor.as_deref(),
            &eff_repo,
            &live_targets,
            &live_by_locator,
            &git_renames,
            inbound,
        );
        *broken_link_breakdown
            .entry(finding.cause.as_str().to_owned())
            .or_insert(0) += 1;
        if finding.cause == BrokenLinkCause::TemplatePlaceholder
            && let Some(dir) = placeholder_ignore_dir(&loc.path)
        {
            placeholder_dirs.insert(dir);
        }
        if finding.cause == BrokenLinkCause::MissingConcept && finding.high_demand_stub_candidate {
            missing_concept_demand.insert(wl.target.trim().to_owned(), inbound);
        }
        broken_links.push(finding);
    }
    if !anchor_drifts.is_empty() {
        *broken_link_breakdown
            .entry(BrokenLinkCause::BrokenAnchor.as_str().to_owned())
            .or_insert(0) += anchor_drifts.len();
    }

    let placeholder_directories: Vec<String> = placeholder_dirs.into_iter().collect();
    let mut high_demand_stubs: Vec<(String, usize)> = missing_concept_demand.into_iter().collect();
    high_demand_stubs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut checks: Vec<DoctorCheck> = Vec::new();
    for hc in host_checks {
        if filter_matches(&opts.only, &hc.id, hc.category) {
            checks.push(hc);
        }
    }

    if run_config {
        checks.push(build_config_check(
            snap,
            repo_filter,
            &placeholder_directories,
            cap,
        ));
    }
    if filter_matches(
        &opts.only,
        "journals/review-decisions",
        CheckCategory::Journals,
    ) {
        checks.push(build_review_decisions_check(store, repo_filter));
    }
    if filter_matches(
        &opts.only,
        "schema/types-and-frontmatter",
        CheckCategory::Schema,
    ) {
        checks.push(build_schema_check(snap, repo_filter, cap));
    }
    if run_links_broken {
        checks.push(build_broken_links_check(&broken_links, cap));
    }
    if need_anchors {
        checks.push(build_ambiguous_and_anchors_check(
            &ambiguous_items,
            &anchor_drifts,
            cap,
        ));
    }
    if filter_matches(
        &opts.only,
        "content/descriptions-and-claims",
        CheckCategory::Content,
    ) {
        checks.push(build_content_check(store, snap, repo_filter, cap));
    }
    if filter_matches(
        &opts.only,
        "graph/connectivity-and-fragility",
        CheckCategory::Graph,
    ) {
        checks.push(build_graph_check(snap, repo_filter, cap));
    }
    if filter_matches(
        &opts.only,
        "governance/open-work",
        CheckCategory::Governance,
    ) {
        checks.push(build_governance_check(
            snap,
            repo_filter,
            &opts.governance_tasks,
            opts.governance_task_error.as_deref(),
            opts.governance_tasks_unavailable,
            cap,
        ));
    }

    let report = evaluate_doctor_dag(
        checks,
        opts.strict,
        opts.repo_filter.clone(),
        broken_link_breakdown,
        placeholder_directories,
        high_demand_stubs,
    );

    // B5: if `links/broken` was excluded or cascade-skipped, clear broken_links so callers cannot
    // act on skipped/unselected link diagnostics.
    let links_broken_active = report
        .checks
        .iter()
        .any(|c| c.id == "links/broken" && c.status != CheckStatus::Skip);
    if !links_broken_active {
        broken_links.clear();
    }

    Ok(DoctorRunOutput {
        report,
        broken_links,
        anchor_drifts,
    })
}

fn build_config_check(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
    placeholder_directories: &[String],
    cap: usize,
) -> DoctorCheck {
    let mut findings = Vec::new();
    let mut error_count = 0usize;
    let mut warn_count = 0usize;
    let mut unsafe_fix_count = 0usize;
    let mut manual_issue_count = 0usize;

    for d in snap.diagnostics.iter() {
        if let Some(allowed) = repo_filter
            && d.repo != allowed
        {
            continue;
        }
        let is_config_code = matches!(
            d.code.as_str(),
            "invalid-workspace-manifest"
                | "invalid-workspace-member"
                | "invalid-repo-manifest"
                | "invalid-memory-root"
                | "invalid-ignore"
                | "invalid-ignore-pattern"
                | "invalid-search-config"
                | "symlink-escape"
                | "invalid-utf8"
        );
        if !is_config_code {
            continue;
        }
        let sev = match d.severity {
            Severity::Error => {
                error_count += 1;
                CheckStatus::Error
            }
            Severity::Warning | Severity::Drift => {
                warn_count += 1;
                CheckStatus::Warn
            }
        };
        manual_issue_count += 1;
        if findings.len() < cap {
            findings.push(DoctorFinding {
                check_id: "config/manifests-and-ignore".to_owned(),
                category: CheckCategory::Config,
                severity: sev,
                locator: Locator::new(&d.repo, &d.path).ok(),
                line: None,
                cause: d.code.clone(),
                message: d.message.clone(),
                fix_safety: FixSafety::Manual,
                suggestions: Vec::new(),
                fix_command: None,
            });
        }
    }

    // Rule #18 (B2): only check cross-member `deps` existence in unscoped mode so revoked member
    // names can never be probed as an existence oracle under `--policy`.
    if repo_filter.is_none() {
        for member in snap.members.values() {
            for dep in &member.deps {
                if !snap.members.contains_key(dep) {
                    warn_count += 1;
                    manual_issue_count += 1;
                    if findings.len() < cap {
                        findings.push(DoctorFinding {
                            check_id: "config/manifests-and-ignore".to_owned(),
                            category: CheckCategory::Config,
                            severity: CheckStatus::Warn,
                            locator: Locator::new(&member.repo, ".2brain/repo.yaml").ok(),
                            line: None,
                            cause: "unresolved-repo-dep".to_owned(),
                            message: format!(
                                "member '{}' declares dependency '{dep}' which is not present in workspace members",
                                member.repo
                            ),
                            fix_safety: FixSafety::Manual,
                            suggestions: vec![format!(
                                "remove '{dep}' from .2brain/repo.yaml deps or add member to workspace.yaml"
                            )],
                            fix_command: None,
                        });
                    }
                }
            }
        }
    }

    for dir in placeholder_directories {
        warn_count += 1;
        unsafe_fix_count += 1;
        if findings.len() < cap {
            findings.push(DoctorFinding {
                check_id: "config/manifests-and-ignore".to_owned(),
                category: CheckCategory::Config,
                severity: CheckStatus::Warn,
                locator: None,
                line: None,
                cause: "missing-ignore-for-templates".to_owned(),
                message: format!(
                    "skill/template directory '{dir}' is indexed and emits placeholder broken links"
                ),
                fix_safety: FixSafety::Unsafe,
                suggestions: vec![format!("add '{dir}' to .2brain/ignore")],
                fix_command: Some(format!("printf '%s\\n' '{dir}' >> .2brain/ignore")),
            });
        }
    }

    let issue_count = error_count + warn_count;
    let status = if error_count > 0 {
        CheckStatus::Error
    } else if warn_count > 0 {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    let summary = if issue_count == 0 {
        format!(
            "Workspace manifests and ignore rules valid ({} member(s), {} indexed notes)",
            snap.members
                .keys()
                .filter(|r| repo_filter.is_none_or(|a| r.as_str() == a))
                .count(),
            snap.files
                .keys()
                .filter(|l| repo_filter.is_none_or(|a| l.repo == a))
                .count()
        )
    } else {
        format!("{error_count} error(s), {warn_count} warning(s) in workspace config/ignore")
    };
    let fix_safety = if unsafe_fix_count > 0 && error_count == 0 {
        FixSafety::Unsafe
    } else {
        FixSafety::Manual
    };

    DoctorCheck {
        id: "config/manifests-and-ignore".to_owned(),
        category: CheckCategory::Config,
        depends_on: Vec::new(),
        status,
        summary,
        fix_safety,
        issue_count,
        safe_fix_count: 0,
        unsafe_fix_count,
        manual_issue_count,
        skip_reason: None,
        findings,
    }
}

fn build_review_decisions_check<W: WorkspaceStore>(
    store: &W,
    repo_filter: Option<&str>,
) -> DoctorCheck {
    match store.load_review_decisions() {
        Ok(decisions) => {
            let summary = if repo_filter.is_some() {
                "review-decisions.jsonl integrity verified".to_owned()
            } else {
                format!(
                    "review-decisions.jsonl valid ({} recorded decision(s))",
                    decisions.len()
                )
            };
            DoctorCheck {
                id: "journals/review-decisions".to_owned(),
                category: CheckCategory::Journals,
                depends_on: vec!["config/manifests-and-ignore".to_owned()],
                status: CheckStatus::Pass,
                summary,
                fix_safety: FixSafety::Manual,
                issue_count: 0,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 0,
                skip_reason: None,
                findings: Vec::new(),
            }
        }
        Err(err) => {
            // Rule #18 (B2): redact raw parse details when repo_filter is active so malformed
            // lines belonging to revoked repositories cannot leak through error strings.
            let msg = if repo_filter.is_some() {
                "workspace review-decisions.jsonl failed strict integrity validation".to_owned()
            } else {
                err.to_string()
            };
            DoctorCheck {
                id: "journals/review-decisions".to_owned(),
                category: CheckCategory::Journals,
                depends_on: vec!["config/manifests-and-ignore".to_owned()],
                status: CheckStatus::Error,
                summary: format!("review-decisions.jsonl failed strict validation: {msg}"),
                fix_safety: FixSafety::Manual,
                issue_count: 1,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 1,
                skip_reason: None,
                findings: vec![DoctorFinding {
                    check_id: "journals/review-decisions".to_owned(),
                    category: CheckCategory::Journals,
                    severity: CheckStatus::Error,
                    locator: None,
                    line: None,
                    cause: "corrupt-review-decisions".to_owned(),
                    message: msg,
                    fix_safety: FixSafety::Manual,
                    suggestions: vec![
                        "Inspect and repair malformed JSONL lines in .2brain/engine/review-decisions.jsonl"
                            .to_owned(),
                    ],
                    fix_command: None,
                }],
            }
        }
    }
}

fn build_schema_check(snap: &VaultSnapshot, repo_filter: Option<&str>, cap: usize) -> DoctorCheck {
    let available_types: Vec<String> = snap
        .registry
        .iter()
        .filter(|t| repo_filter.is_none_or(|a| t.repo == a) && !t.is_abstract)
        .map(|t| t.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut findings = Vec::new();
    let mut error_count = 0usize;
    let mut warn_count = 0usize;

    for d in snap.diagnostics.iter() {
        if let Some(allowed) = repo_filter
            && d.repo != allowed
        {
            continue;
        }
        let is_schema_code = matches!(
            d.code.as_str(),
            "frontmatter-parse-error"
                | "unknown-type"
                | "abstract-type-instantiated"
                | "type-cycle"
                | "missing-required-field"
                | "invalid-field-value"
                | "invalid-type-def"
                | "type-read-error"
        );
        if !is_schema_code {
            continue;
        }
        let sev = match d.severity {
            Severity::Error => {
                error_count += 1;
                CheckStatus::Error
            }
            Severity::Warning | Severity::Drift => {
                warn_count += 1;
                CheckStatus::Warn
            }
        };
        if findings.len() < cap {
            let suggestions = if d.code == "unknown-type" {
                extract_quoted_token(&d.message)
                    .map(|tok| suggest_schema_types(tok, &available_types, 3))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            findings.push(DoctorFinding {
                check_id: "schema/types-and-frontmatter".to_owned(),
                category: CheckCategory::Schema,
                severity: sev,
                locator: Locator::new(&d.repo, &d.path).ok(),
                line: None,
                cause: d.code.clone(),
                message: d.message.clone(),
                fix_safety: FixSafety::Manual,
                suggestions,
                fix_command: None,
            });
        }
    }

    let issue_count = error_count + warn_count;
    let status = if error_count > 0 {
        CheckStatus::Error
    } else if warn_count > 0 {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    let summary = if issue_count == 0 {
        format!(
            "Schema validation clean ({} registered type(s))",
            available_types.len()
        )
    } else {
        format!("{error_count} schema error(s), {warn_count} warning(s)")
    };

    DoctorCheck {
        id: "schema/types-and-frontmatter".to_owned(),
        category: CheckCategory::Schema,
        depends_on: vec!["config/manifests-and-ignore".to_owned()],
        status,
        summary,
        fix_safety: FixSafety::Manual,
        issue_count,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: issue_count,
        skip_reason: None,
        findings,
    }
}

fn extract_quoted_token(msg: &str) -> Option<&str> {
    let start = msg.find('\'')?;
    let rest = &msg[start + 1..];
    let end = rest.find('\'')?;
    Some(&rest[..end])
}

fn build_broken_links_check(broken: &[BrokenLinkFinding], cap: usize) -> DoctorCheck {
    let real_broken = broken
        .iter()
        .filter(|b| b.cause != BrokenLinkCause::TemplatePlaceholder)
        .count();
    let placeholder_count = broken.len() - real_broken;
    let safe_count = broken
        .iter()
        .filter(|b| b.fix_safety == FixSafety::Safe)
        .count();
    let unsafe_count = broken
        .iter()
        .filter(|b| b.fix_safety == FixSafety::Unsafe)
        .count();
    let manual_count = broken.len() - safe_count - unsafe_count;

    let mut ordered: Vec<&BrokenLinkFinding> = broken.iter().collect();
    ordered.sort_by(|a, b| {
        let rank = |c: BrokenLinkCause| match c {
            BrokenLinkCause::GitRenamed => 0,
            BrokenLinkCause::CaseOrFolderDrift => 1,
            BrokenLinkCause::FuzzyAliasOrMoc => 2,
            BrokenLinkCause::MissingConcept => 3,
            BrokenLinkCause::BrokenAnchor => 4,
            BrokenLinkCause::TemplatePlaceholder => 5,
        };
        rank(a.cause)
            .cmp(&rank(b.cause))
            .then_with(|| b.inbound_count.cmp(&a.inbound_count))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.target.cmp(&b.target))
    });

    let findings: Vec<DoctorFinding> = ordered
        .into_iter()
        .take(cap)
        .map(|b| {
            let sev = if b.cause == BrokenLinkCause::TemplatePlaceholder {
                CheckStatus::Warn
            } else {
                CheckStatus::Error
            };
            let suggestions: Vec<String> = b
                .suggestions
                .iter()
                .map(|s| format!("[[{}]] ({:.2}, {})", s.target, s.score, s.reason))
                .collect();
            let message = match b.cause {
                BrokenLinkCause::TemplatePlaceholder => {
                    format!("placeholder link '{}' in skill/template note", b.raw)
                }
                BrokenLinkCause::GitRenamed => format!(
                    "broken link '{}' was renamed in git history -> [[{}]]",
                    b.raw,
                    b.suggestions.first().map_or("", |s| s.target.as_str())
                ),
                BrokenLinkCause::CaseOrFolderDrift => format!(
                    "broken link '{}' matches unique note via case/folder drift -> [[{}]]",
                    b.raw,
                    b.suggestions.first().map_or("", |s| s.target.as_str())
                ),
                BrokenLinkCause::FuzzyAliasOrMoc => format!(
                    "broken link '{}' has fuzzy/MOC candidate -> [[{}]]",
                    b.raw,
                    b.suggestions.first().map_or("", |s| s.target.as_str())
                ),
                BrokenLinkCause::MissingConcept => {
                    if b.high_demand_stub_candidate {
                        format!(
                            "missing concept '{}' referenced {} times (high-demand stub candidate)",
                            b.raw, b.inbound_count
                        )
                    } else {
                        format!("missing concept '{}' (no matching note)", b.raw)
                    }
                }
                BrokenLinkCause::BrokenAnchor => format!("broken anchor in '{}'", b.raw),
            };
            DoctorFinding {
                check_id: "links/broken".to_owned(),
                category: CheckCategory::Links,
                severity: sev,
                locator: Some(b.source.clone()),
                line: Some(b.line),
                cause: b.cause.as_str().to_owned(),
                message,
                fix_safety: b.fix_safety,
                suggestions,
                fix_command: b.fix_command.clone(),
            }
        })
        .collect();

    let status = if real_broken > 0 {
        CheckStatus::Error
    } else if placeholder_count > 0 {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    let fix_safety = if safe_count > 0 {
        FixSafety::Safe
    } else if unsafe_count > 0 {
        FixSafety::Unsafe
    } else {
        FixSafety::Manual
    };
    let summary = if broken.is_empty() {
        "Zero broken wikilinks".to_owned()
    } else {
        format!(
            "{} broken link(s) ({real_broken} real, {placeholder_count} template placeholders; {safe_count} safe-fix, {unsafe_count} unsafe-fix)",
            broken.len()
        )
    };

    DoctorCheck {
        id: "links/broken".to_owned(),
        category: CheckCategory::Links,
        depends_on: vec!["config/manifests-and-ignore".to_owned()],
        status,
        summary,
        fix_safety,
        issue_count: broken.len(),
        safe_fix_count: safe_count,
        unsafe_fix_count: unsafe_count,
        manual_issue_count: manual_count,
        skip_reason: None,
        findings,
    }
}

fn build_ambiguous_and_anchors_check(
    ambiguous: &[(&Locator, &WikiLink, Vec<Locator>)],
    anchor_drifts: &[AnchorDriftFinding],
    cap: usize,
) -> DoctorCheck {
    let mut findings = Vec::new();
    for (loc, wl, cands) in ambiguous {
        if findings.len() >= cap {
            break;
        }
        let suggestions: Vec<String> = cands
            .iter()
            .take(3)
            .map(|c| format!("[[{}]]", c.path.strip_suffix(".md").unwrap_or(&c.path)))
            .collect();
        findings.push(DoctorFinding {
            check_id: "links/ambiguous-and-anchors".to_owned(),
            category: CheckCategory::Links,
            severity: CheckStatus::Error,
            locator: Some((*loc).clone()),
            line: Some(wl.line),
            cause: "ambiguous-link".to_owned(),
            message: format!(
                "ambiguous wikilink '{}' matches {} notes; qualify with relative path",
                wl.raw,
                cands.len()
            ),
            fix_safety: FixSafety::Manual,
            suggestions,
            fix_command: None,
        });
    }
    let unsafe_anchor_count = anchor_drifts
        .iter()
        .filter(|d| d.fix_safety == FixSafety::Unsafe)
        .count();
    for drift in anchor_drifts {
        if findings.len() >= cap {
            break;
        }
        findings.push(DoctorFinding {
            check_id: "links/ambiguous-and-anchors".to_owned(),
            category: CheckCategory::Links,
            severity: CheckStatus::Error,
            locator: Some(drift.source.clone()),
            line: Some(drift.line),
            cause: BrokenLinkCause::BrokenAnchor.as_str().to_owned(),
            message: format!(
                "broken anchor '#{}' in '{}' (target '{}' has no matching heading/block)",
                drift.missing_anchor, drift.raw, drift.resolved_target.path
            ),
            fix_safety: drift.fix_safety,
            suggestions: drift.suggestions.clone(),
            fix_command: None,
        });
    }
    let issue_count = ambiguous.len() + anchor_drifts.len();
    let status = if issue_count > 0 {
        CheckStatus::Error
    } else {
        CheckStatus::Pass
    };
    let summary = if issue_count == 0 {
        "Zero ambiguous links and zero broken heading/block anchors".to_owned()
    } else {
        format!(
            "{} ambiguous link(s), {} broken heading/block anchor(s)",
            ambiguous.len(),
            anchor_drifts.len()
        )
    };
    DoctorCheck {
        id: "links/ambiguous-and-anchors".to_owned(),
        category: CheckCategory::Links,
        depends_on: vec!["config/manifests-and-ignore".to_owned()],
        status,
        summary,
        fix_safety: FixSafety::Manual,
        issue_count,
        safe_fix_count: 0,
        unsafe_fix_count: unsafe_anchor_count,
        manual_issue_count: issue_count - unsafe_anchor_count,
        skip_reason: None,
        findings,
    }
}

fn push_description_findings(
    desc: &crate::ingest::DescriptionAuditReport,
    cap: usize,
    findings: &mut Vec<DoctorFinding>,
) {
    for item in &desc.findings {
        if findings.len() >= cap {
            break;
        }
        let kind = match item.kind {
            DescriptionIssueKind::Missing => "missing-description",
            DescriptionIssueKind::Weak => "weak-description",
            DescriptionIssueKind::Stale => "stale-description",
        };
        findings.push(DoctorFinding {
            check_id: "content/descriptions-and-claims".to_owned(),
            category: CheckCategory::Content,
            severity: CheckStatus::Warn,
            locator: Some(item.locator.clone()),
            line: None,
            cause: kind.to_owned(),
            message: match &item.description {
                Some(d) => format!("{kind}: '{d}'"),
                None => format!("{kind}: frontmatter lacks a concise description"),
            },
            fix_safety: FixSafety::Manual,
            suggestions: Vec::new(),
            fix_command: None,
        });
    }
}

fn push_contradiction_findings(
    contradictions: &tb_cognition::ContradictionAuditReport,
    cap: usize,
    findings: &mut Vec<DoctorFinding>,
) {
    for conflict in &contradictions.conflicts {
        if findings.len() >= cap {
            break;
        }
        findings.push(DoctorFinding {
            check_id: "content/descriptions-and-claims".to_owned(),
            category: CheckCategory::Content,
            severity: CheckStatus::Warn,
            locator: conflict.poles.first().map(|p| p.locator.clone()),
            line: None,
            cause: "claim-contradiction".to_owned(),
            message: format!(
                "claim contradiction ({:?}): {}",
                conflict.kind, conflict.explanation
            ),
            fix_safety: FixSafety::Manual,
            suggestions: Vec::new(),
            fix_command: None,
        });
    }
}

fn build_content_check<W: WorkspaceStore>(
    store: &W,
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
    cap: usize,
) -> DoctorCheck {
    let desc = audit_descriptions(snap, repo_filter, cap);
    // Rule #18 (B2): scope claims BEFORE resolving `supersedes`/`conflicts_with` and `is_claim_relevant`.
    let claims = extract_claims_scoped(snap, repo_filter);
    let contradictions = run_contradictions(&claims, None, cap);

    let mut findings = Vec::new();
    push_description_findings(&desc, cap, &mut findings);
    push_contradiction_findings(&contradictions, cap, &mut findings);
    let (code_warns, code_errs) = crate::actualize::append_code_anchor_doctor_findings(
        store,
        snap,
        (repo_filter, cap),
        &mut findings,
    );

    let desc_issues = desc.summary.missing + desc.summary.weak + desc.summary.stale;
    let conflict_count = contradictions.total_conflicts;
    let claims_total = contradictions.temporal_summary.total_claims;
    let issue_count = desc_issues + conflict_count + code_warns + code_errs;
    let status = if code_errs > 0 {
        CheckStatus::Error
    } else if issue_count > 0 {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    let summary = if issue_count == 0 {
        format!(
            "All {} descriptions healthy; {claims_total} claims / 0 contradictions",
            desc.summary.total
        )
    } else if code_warns + code_errs > 0 {
        format!(
            "descriptions: {} missing / {} weak / {} stale; claims: {conflict_count} contradiction(s) across {claims_total} claims; code_refs: {code_warns} drift(s), {code_errs} error(s)",
            desc.summary.missing, desc.summary.weak, desc.summary.stale
        )
    } else {
        format!(
            "descriptions: {} missing / {} weak / {} stale; claims: {conflict_count} contradiction(s) across {claims_total} claims",
            desc.summary.missing, desc.summary.weak, desc.summary.stale
        )
    };

    DoctorCheck {
        id: "content/descriptions-and-claims".to_owned(),
        category: CheckCategory::Content,
        depends_on: vec!["config/manifests-and-ignore".to_owned()],
        status,
        summary,
        fix_safety: FixSafety::Manual,
        issue_count,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: issue_count,
        skip_reason: None,
        findings,
    }
}

fn build_graph_check(snap: &VaultSnapshot, repo_filter: Option<&str>, cap: usize) -> DoctorCheck {
    let health = compute_snapshot_health(snap, repo_filter);
    let kinds: BTreeMap<Locator, Option<String>> = snap
        .files
        .iter()
        .filter(|(loc, _)| repo_filter.is_none_or(|a| loc.repo == a))
        .map(|(loc, f)| (loc.clone(), f.declared_type.clone()))
        .collect();
    // Rule #18 (B2): mask out-of-scope nodes BEFORE articulation-point/degree/betweenness discovery.
    let fragility = run_fragility_scoped(&snap.graph, &kinds, repo_filter, cap);
    let overloaded: Vec<_> = fragility
        .fragile_hubs
        .iter()
        .filter(|h| h.recommended_action == "split_into_map_and_satellites")
        .collect();

    let mut findings = Vec::new();
    let low_grade = health.node_count > 0 && health.score < 70.0;
    if low_grade {
        findings.push(DoctorFinding {
            check_id: "graph/connectivity-and-fragility".to_owned(),
            category: CheckCategory::Graph,
            severity: CheckStatus::Warn,
            locator: None,
            line: None,
            cause: "low-health-grade".to_owned(),
            message: format!(
                "vault health grade is {:?} ({:.1}/100, below 70.0 threshold)",
                health.grade, health.score
            ),
            fix_safety: FixSafety::Manual,
            suggestions: Vec::new(),
            fix_command: None,
        });
    }
    for hub in overloaded.iter().take(cap.saturating_sub(findings.len())) {
        findings.push(DoctorFinding {
            check_id: "graph/connectivity-and-fragility".to_owned(),
            category: CheckCategory::Graph,
            severity: CheckStatus::Warn,
            locator: Some(hub.locator.clone()),
            line: None,
            cause: "overloaded-hub".to_owned(),
            message: format!(
                "overloaded hub '{}' (degree={}, recommend map+satellite split)",
                hub.locator.path, hub.degree
            ),
            fix_safety: FixSafety::Manual,
            suggestions: Vec::new(),
            fix_command: None,
        });
    }

    let issue_count = fragility.overloaded_hub_count + usize::from(low_grade);
    let status = if issue_count > 0 {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    let summary = format!(
        "Grade {:?} ({:.1}/100): nodes={} edges={} isolated={} overloaded_hubs={} gini={:.3}",
        health.grade,
        health.score,
        health.node_count,
        health.edge_count,
        health.isolated_count,
        fragility.overloaded_hub_count,
        health.gini_degree,
    );

    DoctorCheck {
        id: "graph/connectivity-and-fragility".to_owned(),
        category: CheckCategory::Graph,
        depends_on: vec!["config/manifests-and-ignore".to_owned()],
        status,
        summary,
        fix_safety: FixSafety::Manual,
        issue_count,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: issue_count,
        skip_reason: None,
        findings,
    }
}

fn extract_frontmatter_recurs_links(
    fm: Option<&BTreeMap<String, FrontmatterValue>>,
) -> Vec<String> {
    let Some(map) = fm else {
        return Vec::new();
    };
    let Some(val) = map.get("recurs") else {
        return Vec::new();
    };
    let mut raw = Vec::new();
    match val {
        FrontmatterValue::String(s) => {
            if !s.trim().is_empty() {
                raw.push(s.trim().to_owned());
            }
        }
        FrontmatterValue::Seq(items) => {
            for item in items {
                if let FrontmatterValue::String(s) = item
                    && !s.trim().is_empty()
                {
                    raw.push(s.trim().to_owned());
                }
            }
        }
        _ => {}
    }
    raw
}

fn strip_wikilink_brackets(raw: &str) -> (&str, Option<&str>) {
    let trimmed = raw
        .trim()
        .strip_prefix("[[")
        .and_then(|s| s.strip_suffix("]]"))
        .unwrap_or(raw.trim());
    let no_alias = trimmed.split('|').next().unwrap_or(trimmed);
    let no_anchor = no_alias.split('#').next().unwrap_or(no_alias);
    match no_anchor.split_once("::") {
        Some((t, r)) => (t.trim(), Some(r.trim())),
        None => (no_anchor.trim(), None),
    }
}

/// Count direct + chained `recurs` references on a `correction.open` note without crossing
/// `repo_filter` boundaries (Rule #18) and without looping on cyclic links.
fn count_recurs_chain(snap: &VaultSnapshot, start: &Locator, repo_filter: Option<&str>) -> usize {
    let mut visited: BTreeSet<Locator> = BTreeSet::new();
    visited.insert(start.clone());
    let mut queue: std::collections::VecDeque<Locator> = std::collections::VecDeque::new();
    queue.push_back(start.clone());
    let mut count = 0usize;

    while let Some(cur) = queue.pop_front() {
        let Some(file) = snap.files.get(&cur) else {
            continue;
        };
        let links = extract_frontmatter_recurs_links(file.doc.frontmatter.as_ref());
        for raw_link in links {
            count = count.saturating_add(1);
            if count >= 64 {
                return count;
            }
            let (target, explicit_repo) = strip_wikilink_brackets(&raw_link);
            if let (Some(allowed), Some(r)) = (repo_filter, explicit_repo)
                && r != allowed
            {
                continue;
            }
            if let LinkResolution::Resolved(next_loc) =
                snap.resolve_link(&cur.repo, target, explicit_repo)
                && repo_filter.is_none_or(|allowed| next_loc.repo == allowed)
                && visited.insert(next_loc.clone())
            {
                queue.push_back(next_loc);
            }
        }
    }
    count
}

/// Collect open `tb-govern` notes (`finding.open`, `correction.open`) scoped to `repo_filter`.
///
/// Enforces Rule #36 whitespace-trimmed `::repo` qualifier parsing and Rule #18 repo isolation
/// (both note filtering and cycle-safe `recurs` chain counting). Returns `(open_findings,
/// open_corrections)` sorted deterministically (`open_findings` by `locator ASC`;
/// `open_corrections` by `recurs_count DESC, locator ASC`).
pub(crate) fn collect_open_governance_notes(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> (Vec<GovernanceNoteItem>, Vec<GovernanceNoteItem>) {
    let mut open_findings: Vec<GovernanceNoteItem> = Vec::new();
    let mut open_corrections: Vec<GovernanceNoteItem> = Vec::new();

    for (loc, file) in &snap.files {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        let Some(raw_type) = file.declared_type.as_deref() else {
            continue;
        };
        let base_type = raw_type
            .split_once("::")
            .map_or(raw_type.trim(), |(n, _)| n.trim());
        let tldr = file
            .doc
            .frontmatter
            .as_ref()
            .and_then(|fm| fm.get("tldr"))
            .and_then(|v| match v {
                FrontmatterValue::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                _ => None,
            })
            .or_else(|| file.description.clone());

        if base_type == "finding.open" {
            open_findings.push(GovernanceNoteItem {
                locator: loc.clone(),
                kind: "finding.open".to_owned(),
                summary: tldr,
                recurs_count: 0,
            });
        } else if base_type == "correction.open" {
            let recurs_count = count_recurs_chain(snap, loc, repo_filter);
            open_corrections.push(GovernanceNoteItem {
                locator: loc.clone(),
                kind: "correction.open".to_owned(),
                summary: tldr,
                recurs_count,
            });
        }
    }

    open_findings.sort_by(|a, b| a.locator.cmp(&b.locator));
    open_corrections.sort_by(|a, b| {
        b.recurs_count
            .cmp(&a.recurs_count)
            .then_with(|| a.locator.cmp(&b.locator))
    });
    (open_findings, open_corrections)
}

fn build_governance_check(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
    governance_tasks: &[GovernanceTaskItem],
    governance_task_error: Option<&str>,
    governance_tasks_unavailable: bool,
    cap: usize,
) -> DoctorCheck {
    let (open_findings, open_corrections) = collect_open_governance_notes(snap, repo_filter);

    let mut check =
        evaluate_governance_check(&open_findings, &open_corrections, governance_tasks, cap);

    if let Some(err_msg) = governance_task_error {
        let msg = if repo_filter.is_some() {
            "workspace task store failed strict read-only inspection".to_owned()
        } else {
            err_msg.to_owned()
        };
        check.status = CheckStatus::Error;
        check.issue_count = check.issue_count.saturating_add(1);
        check.manual_issue_count = check.manual_issue_count.saturating_add(1);
        check.summary = format!("task store inspection failed: {msg}");
        // NB2: always surface the ERROR finding at index 0 and truncate to cap so Warn findings
        // can never crowd out an Error finding.
        check.findings.insert(
            0,
            DoctorFinding {
                check_id: "governance/open-work".to_owned(),
                category: CheckCategory::Governance,
                severity: CheckStatus::Error,
                locator: None,
                line: None,
                cause: "corrupt-task-store".to_owned(),
                message: msg,
                fix_safety: FixSafety::Manual,
                suggestions: vec![
                    "inspect malformed task packet JSON files under .2brain/engine/tasks/"
                        .to_owned(),
                ],
                fix_command: None,
            },
        );
        check.findings.truncate(cap.max(1));
    } else if governance_tasks_unavailable {
        check
            .summary
            .push_str(" (task_store unavailable: task packets not inspected)");
    }

    check
}

/// Format a replacement wikilink preserving canonical `tb-syntax` grammar:
/// `[[target[:field][::repo][#anchor][|alias]]]` (B1: never invert `::repo` or drop `:field`).
fn rewrite_wikilink_raw(
    raw: &str,
    new_target: &str,
    field: Option<&str>,
    target_repo: Option<&str>,
    anchor: Option<&str>,
) -> Option<String> {
    let inner = raw.strip_prefix("[[")?.strip_suffix("]]")?;
    let alias_part = inner.split_once('|').map(|(_, alias)| alias);
    let mut rebuilt = String::with_capacity(raw.len() + 16);
    rebuilt.push_str("[[");
    rebuilt.push_str(new_target);
    if let Some(f) = field {
        rebuilt.push(':');
        rebuilt.push_str(f);
    }
    if let Some(repo) = target_repo {
        rebuilt.push_str("::");
        rebuilt.push_str(repo);
    }
    if let Some(anc) = anchor {
        rebuilt.push('#');
        rebuilt.push_str(anc);
    }
    if let Some(alias) = alias_part {
        rebuilt.push('|');
        rebuilt.push_str(alias);
    }
    rebuilt.push_str("]]");
    Some(rebuilt)
}

/// Return true if byte position `col_offset` inside a single YAML line lies inside an unquoted
/// inline `# ...` comment (B4).
fn is_inside_yaml_comment(line: &str, col_offset: usize) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = line.as_bytes();
    let limit = col_offset.min(bytes.len());
    for (i, &b) in bytes[..limit].iter().enumerate() {
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return true;
        }
    }
    false
}

/// Locate the exact `(byte_start, byte_end)` span for a wikilink, handling both body links
/// (exact parsed byte offsets) and frontmatter links (`0..0` offsets, skipping YAML comments).
fn resolve_wikilink_span(
    raw_text: &str,
    body_offset: usize,
    finding: &BrokenLinkFinding,
    used_spans: &BTreeSet<(usize, usize)>,
) -> Option<(usize, usize)> {
    if finding.byte_end > finding.byte_start {
        let span = (finding.byte_start, finding.byte_end);
        if !used_spans.contains(&span) && raw_text.get(span.0..span.1) == Some(finding.raw.as_str())
        {
            return Some(span);
        }
        return None;
    }
    let fm_end = body_offset.min(raw_text.len());
    let fm_slice = raw_text.get(..fm_end)?;
    let mut search_from = 0usize;
    while let Some(rel) = fm_slice.get(search_from..)?.find(&finding.raw) {
        let start = search_from + rel;
        let end = start + finding.raw.len();
        let line_start = fm_slice[..start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = fm_slice[start..]
            .find('\n')
            .map_or(fm_slice.len(), |i| start + i);
        let line = &fm_slice[line_start..line_end];
        let col = start - line_start;
        if !is_inside_yaml_comment(line, col) && !used_spans.contains(&(start, end)) {
            return Some((start, end));
        }
        search_from = end;
    }
    None
}

/// Build a SpeculativeOverlay-verified [`DoctorFixPlan`] from `output`.
///
/// - Refuses to plan edits if `links/broken` was excluded (`--only`) or cascade-skipped (B5).
/// - Uses an explicit writable-role allowlist (`own | primary | editable`, Rule #17 / NB1).
/// - Rejects any edit that introduces a frontmatter YAML error, alters wikilink count, fails to
///   resolve a broken link, introduces a newly broken link, introduces an ambiguous stem, or
///   increases schema errors (B4).
#[must_use]
pub fn build_doctor_fix_plan(
    snap: &VaultSnapshot,
    output: &DoctorRunOutput,
    repo_filter: Option<&str>,
    include_unsafe: bool,
) -> DoctorFixPlan {
    // B5: only build link rewrites when `links/broken` actually ran and was not cascade-skipped.
    let links_broken_active = output
        .report
        .checks
        .iter()
        .any(|c| c.id == "links/broken" && c.status != CheckStatus::Skip);
    if !links_broken_active {
        let empty_overlay = evaluate_overlay(snap, &OverlaySpec::default(), repo_filter, 50);
        return DoctorFixPlan {
            edits: Vec::new(),
            files_touched: 0,
            overlay: empty_overlay,
            monotonic: true,
            blocked_reason: None,
            patched_files: BTreeMap::new(),
        };
    }

    let mut per_file_edits: BTreeMap<Locator, Vec<DoctorFixEdit>> = BTreeMap::new();
    let mut used_spans_per_file: HashMap<Locator, BTreeSet<(usize, usize)>> = HashMap::new();

    for finding in &output.broken_links {
        if let Some(allowed) = repo_filter
            && finding.source.repo != allowed
        {
            continue;
        }
        // NB1 / Rule #17: strict allowlist of writable member roles.
        if !is_writable_member(snap, &finding.source.repo) {
            continue;
        }
        let eligible = match finding.fix_safety {
            FixSafety::Safe => true,
            FixSafety::Unsafe => include_unsafe && is_confident_fuzzy_autofix(finding),
            FixSafety::Manual => false,
        };
        if !eligible {
            continue;
        }
        let Some(best) = finding.suggestions.first() else {
            continue;
        };
        let Some(file) = snap.files.get(&finding.source) else {
            continue;
        };
        let used = used_spans_per_file
            .entry(finding.source.clone())
            .or_default();
        let Some((byte_start, byte_end)) =
            resolve_wikilink_span(&file.raw_text, file.doc.body_offset, finding, used)
        else {
            continue;
        };
        if used.iter().any(|&(s, e)| byte_start < e && s < byte_end) {
            continue;
        }
        // Preserve contributing `:field` only for body links (frontmatter fields live in YAML keys).
        let inline_field = if finding.byte_end > finding.byte_start {
            finding.field.as_deref()
        } else {
            None
        };
        let Some(new_raw) = rewrite_wikilink_raw(
            &finding.raw,
            &best.target,
            inline_field,
            finding.target_repo.as_deref(),
            finding.anchor.as_deref(),
        ) else {
            continue;
        };
        if new_raw == finding.raw {
            continue;
        }
        used.insert((byte_start, byte_end));
        per_file_edits
            .entry(finding.source.clone())
            .or_default()
            .push(DoctorFixEdit {
                locator: finding.source.clone(),
                expected_hash: file.short_hash.clone(),
                fix_safety: finding.fix_safety,
                check_id: "links/broken".to_owned(),
                reason: format!(
                    "{} -> [[{}]] ({})",
                    finding.cause.as_str(),
                    best.target,
                    best.reason
                ),
                old_snippet: finding.raw.clone(),
                new_snippet: new_raw,
                byte_start,
                byte_end,
            });
    }

    let mut flat_edits = Vec::new();
    let mut overlay_spec = OverlaySpec::default();
    let mut patched_files: BTreeMap<Locator, (String, String)> = BTreeMap::new();
    let mut blocked_reasons: Vec<String> = Vec::new();

    for (loc, mut edits) in per_file_edits {
        let Some(file) = snap.files.get(&loc) else {
            continue;
        };
        edits.sort_by_key(|a| std::cmp::Reverse(a.byte_start));
        let mut updated = file.raw_text.to_string();
        for edit in &edits {
            if updated.get(edit.byte_start..edit.byte_end) == Some(edit.old_snippet.as_str()) {
                updated.replace_range(edit.byte_start..edit.byte_end, &edit.new_snippet);
            }
        }
        match parse_document(updated.as_bytes()) {
            Ok(parsed) => {
                // B4: fail closed if splicing broke frontmatter YAML or dropped/altered wikilinks.
                if file.doc.frontmatter_error.is_none() && parsed.frontmatter_error.is_some() {
                    blocked_reasons.push(format!(
                        "edit in '{}' introduced frontmatter YAML parse error",
                        loc.path
                    ));
                } else if parsed.wikilinks.len() != file.doc.wikilinks.len() {
                    blocked_reasons.push(format!(
                        "edit in '{}' altered wikilink count ({} -> {})",
                        loc.path,
                        file.doc.wikilinks.len(),
                        parsed.wikilinks.len()
                    ));
                }
                overlay_spec.replaced.insert(loc.clone(), parsed);
                patched_files.insert(loc, (file.short_hash.clone(), updated));
                edits.reverse();
                flat_edits.extend(edits);
            }
            Err(err) => {
                blocked_reasons.push(format!("edit in '{}' failed UTF-8 parse: {err}", loc.path));
            }
        }
    }

    let overlay = evaluate_overlay(snap, &overlay_spec, repo_filter, 50);
    if overlay.newly_broken_links_total > 0 {
        blocked_reasons.push(format!(
            "overlay detected {} newly broken link(s)",
            overlay.newly_broken_links_total
        ));
    }
    if !overlay.newly_ambiguous_stems.is_empty() {
        blocked_reasons.push(format!(
            "overlay detected {} newly ambiguous stem(s)",
            overlay.newly_ambiguous_stems.len()
        ));
    }
    if overlay.net_schema_errors_delta > 0 {
        blocked_reasons.push(format!(
            "overlay detected +{} schema error regression(s)",
            overlay.net_schema_errors_delta
        ));
    }
    if !flat_edits.is_empty() && overlay.resolved_broken_links_total < flat_edits.len() {
        blocked_reasons.push(format!(
            "overlay resolved only {} of {} planned link edit(s)",
            overlay.resolved_broken_links_total,
            flat_edits.len()
        ));
    }

    let monotonic = blocked_reasons.is_empty();
    let blocked_reason = if monotonic {
        None
    } else {
        Some(blocked_reasons.join("; "))
    };

    DoctorFixPlan {
        edits: flat_edits,
        files_touched: patched_files.len(),
        overlay,
        monotonic,
        blocked_reason,
        patched_files,
    }
}

/// Apply a verified [`DoctorFixPlan`] atomically per repository under `write.lock` + single Git commit.
/// Refuses fail-closed if `!plan.monotonic` or `dry_run == true`.
/// Enforces Rule #12 partial-effect honesty if a multi-repo batch fails after an earlier repo committed.
pub fn apply_doctor_fix_plan<W: WorkspaceStore>(
    store: &W,
    snap: &VaultSnapshot,
    plan: &DoctorFixPlan,
    dry_run: bool,
) -> Result<DoctorApplyResult, AppError> {
    if dry_run || plan.patched_files.is_empty() || !plan.monotonic {
        return Ok(DoctorApplyResult {
            applied: false,
            dry_run,
            files_modified: 0,
            edits_applied: 0,
            commits: Vec::new(),
            overlay: plan.overlay.clone(),
            blocked_reason: plan.blocked_reason.clone(),
        });
    }

    let mut by_repo: BTreeMap<String, Vec<IngestWriteOp>> = BTreeMap::new();
    for (loc, (expected_hash, content)) in &plan.patched_files {
        if !is_writable_member(snap, &loc.repo) {
            return Err(AppError::InvalidArguments(format!(
                "policy/read_only_member: refusing doctor write to non-writable member '{}'",
                loc.repo
            )));
        }
        by_repo
            .entry(loc.repo.clone())
            .or_default()
            .push(IngestWriteOp {
                locator: loc.clone(),
                content: content.clone(),
                expected_hash: Some(expected_hash.clone()),
            });
    }

    let mut commits = Vec::new();
    let mut committed_repos: Vec<String> = Vec::new();
    let mut files_modified = 0usize;

    for (repo, ops) in by_repo {
        let count = ops.len();
        let edit_cnt = plan.edits.iter().filter(|e| e.locator.repo == repo).count();
        let msg = format!("doctor: apply {edit_cnt} verified fix(es) across {count} file(s)");
        match store.commit_ingest_batch(&repo, &ops, &msg) {
            Ok(receipts) => {
                files_modified += receipts.len();
                let sha = receipts.into_iter().find_map(|r| r.commit);
                if let Some(ref c) = sha {
                    commits.push(c.clone());
                }
                committed_repos.push(match sha {
                    Some(c) => format!("{repo}@{c}"),
                    None => repo,
                });
            }
            Err(err) => {
                // B6 / Rule #12: once an earlier repo committed durably, never hide partial effects
                // behind a pre-effect error like CasMismatch.
                if !committed_repos.is_empty() {
                    return Err(AppError::OutcomeUnknown(format!(
                        "partial doctor apply: committed [{}] before repo '{repo}' failed ({err})",
                        committed_repos.join(", ")
                    )));
                }
                return Err(AppError::from(err));
            }
        }
    }

    Ok(DoctorApplyResult {
        applied: true,
        dry_run: false,
        files_modified,
        edits_applied: plan.edits.len(),
        commits,
        overlay: plan.overlay.clone(),
        blocked_reason: None,
    })
}

impl<W: WorkspaceStore> App<W> {
    /// Read-only `tb_doctor` use case with Generation release fence (Rule #9) and Rule #18 repo scope.
    pub fn doctor(&self, opts: DoctorOptions) -> Result<serde_json::Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let out = run_workspace_doctor(&self.store, &snap, &opts, Vec::new())?;
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(serde_json::json!({
            "doctor": out.report,
            "generation": gen_before.0,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IndexedFile, MemberMeta, MutationReceipt, StoreError};
    use tb_contracts::{CasVerified, EvidenceReceipt, Generation, RevisionDigest, WriteIntent};
    use tb_graph::TypedLinkGraph;
    use tb_schema::SchemaRegistry;
    use tb_search::SearchIndex;
    use tb_syntax::EdgeKind;

    struct DummyStore {
        renames: Vec<Vec<(Locator, Locator)>>,
        corrupt_decisions: bool,
        fail_repo_on_commit: Option<String>,
    }

    impl WorkspaceStore for DummyStore {
        fn read_exact(&self, _locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::Unsupported("dummy".into()))
        }

        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("dummy".into()))
        }

        fn commit_ingest_batch(
            &self,
            repo: &str,
            items: &[IngestWriteOp],
            _commit_message: &str,
        ) -> Result<Vec<MutationReceipt>, StoreError> {
            if self.fail_repo_on_commit.as_deref() == Some(repo) {
                return Err(StoreError::CasMismatch(format!("stale hash in {repo}")));
            }
            Ok(items
                .iter()
                .map(|i| MutationReceipt {
                    repo: i.locator.repo.clone(),
                    path: i.locator.path.clone(),
                    sha256: RevisionDigest::of_bytes(i.content.as_bytes()).to_hex(),
                    hash: "abcdef0123456789".to_owned(),
                    commit: Some(format!("deadbeef-{repo}")),
                })
                .collect())
        }

        fn load_review_decisions(&self) -> Result<Vec<crate::ReviewDecision>, StoreError> {
            if self.corrupt_decisions {
                Err(StoreError::Io(
                    "malformed JSONL at line 1: secret-repo-id leaked".into(),
                ))
            } else {
                Ok(Vec::new())
            }
        }

        fn load_git_renames(
            &self,
            repo_filter: Option<&str>,
            _max_commits: usize,
        ) -> Result<Vec<Vec<(Locator, Locator)>>, StoreError> {
            Ok(self
                .renames
                .iter()
                .map(|grp| {
                    grp.iter()
                        .filter(|(old, new)| {
                            repo_filter.is_none_or(|a| old.repo == a && new.repo == a)
                        })
                        .cloned()
                        .collect()
                })
                .filter(|g: &Vec<_>| !g.is_empty())
                .collect())
        }
    }

    fn make_indexed(repo: &str, path: &str, raw: &str) -> IndexedFile {
        let loc = Locator::new(repo, path).expect("valid locator");
        let doc = parse_document(raw.as_bytes()).expect("valid utf8");
        IndexedFile {
            locator: loc,
            sha256: RevisionDigest::of_bytes(raw.as_bytes()),
            short_hash: "1234567890abcdef".to_owned(),
            size_bytes: raw.len(),
            raw_text: raw.into(),
            description: doc.description.clone(),
            declared_type: doc.declared_type.clone(),
            doc,
        }
    }

    fn build_snap_with_edges(
        notes: &[(&str, &str, &str)],
        edges: &[(Locator, Locator, EdgeKind)],
    ) -> VaultSnapshot {
        let mut members = BTreeMap::new();
        let mut files = BTreeMap::new();
        let mut path_index = BTreeMap::new();
        let mut stem_index: BTreeMap<(String, String), Vec<Locator>> = BTreeMap::new();
        let mut nodes = Vec::new();
        for &(repo, path, raw) in notes {
            members
                .entry(repo.to_owned())
                .or_insert_with(|| MemberMeta {
                    repo: repo.to_owned(),
                    root: format!("/tmp/{repo}"),
                    role: "own".to_owned(),
                    deps: Vec::new(),
                });
            let f = make_indexed(repo, path, raw);
            let loc = f.locator.clone();
            nodes.push(loc.clone());
            path_index.insert((repo.to_owned(), path.to_owned()), loc.clone());
            if let Some(no_ext) = path.strip_suffix(".md") {
                path_index.insert((repo.to_owned(), no_ext.to_owned()), loc.clone());
            }
            stem_index
                .entry((repo.to_owned(), file_stem(path).to_owned()))
                .or_default()
                .push(loc.clone());
            files.insert(loc, std::sync::Arc::new(f));
        }
        VaultSnapshot {
            generation: Generation(1),
            members: std::sync::Arc::new(members),
            files,
            registry: std::sync::Arc::new(SchemaRegistry::new()),
            graph: std::sync::Arc::new(TypedLinkGraph::build(nodes, edges)),
            search: std::sync::Arc::new(SearchIndex::build(std::iter::empty())),
            diagnostics: std::sync::Arc::new(Vec::new()),
            path_index,
            stem_index,
            indexed_symlinks: BTreeSet::new(),
            member_paths: std::sync::Arc::new(BTreeMap::new()),
            recall_index: std::sync::Arc::new(BTreeMap::new()),
        }
    }

    fn build_snap(notes: &[(&str, &str, &str)]) -> VaultSnapshot {
        build_snap_with_edges(notes, &[])
    }

    #[test]
    fn b1_rewrite_preserves_contributing_field_repo_suffix_anchor_and_alias() {
        let snap = build_snap(&[
            (
                "docs",
                "notes/new-target.md",
                "---\ndescription: Canonical note\n---\n# Real Heading\nBody text.\n",
            ),
            (
                "vault",
                "inbox/source.md",
                "---\ndescription: Source note\ntopics: [\"[[old-target::docs]]\"]\n---\nSee [[old-target:grounds::docs#Real Heading|My Label]].\n",
            ),
        ]);
        let store = DummyStore {
            renames: vec![vec![(
                Locator::new("docs", "notes/old-target.md").unwrap(),
                Locator::new("docs", "notes/new-target.md").unwrap(),
            )]],
            corrupt_decisions: false,
            fail_repo_on_commit: None,
        };
        let out = run_workspace_doctor(&store, &snap, &DoctorOptions::default(), Vec::new())
            .expect("doctor runs");
        let plan = build_doctor_fix_plan(&snap, &out, None, false);
        assert!(plan.monotonic, "blocked: {:?}", plan.blocked_reason);
        assert_eq!(plan.edits.len(), 2);
        let (_, patched) = plan
            .patched_files
            .get(&Locator::new("vault", "inbox/source.md").unwrap())
            .expect("patched");
        assert!(patched.contains("topics: [\"[[new-target::docs]]\"]"));
        assert!(patched.contains("[[new-target:grounds::docs#Real Heading|My Label]]"));
        // Verify re-parse keeps contributing EdgeKind::Contributing & repo="docs".
        let reparsed = parse_document(patched.as_bytes()).unwrap();
        let body_link = reparsed
            .wikilinks
            .iter()
            .find(|w| w.byte_end > w.byte_start)
            .unwrap();
        assert_eq!(body_link.target, "new-target");
        assert_eq!(body_link.field.as_deref(), Some("grounds"));
        assert_eq!(body_link.repo.as_deref(), Some("docs"));
        assert_eq!(body_link.anchor.as_deref(), Some("Real Heading"));
        assert_eq!(body_link.alias.as_deref(), Some("My Label"));
    }

    #[test]
    fn b3_same_commit_rename_shift_maps_z_to_m_not_a() {
        let snap = build_snap(&[
            ("vault", "notes/a.md", "---\ndescription: A\n---\nA\n"),
            ("vault", "notes/m.md", "---\ndescription: M\n---\nM\n"),
            (
                "vault",
                "inbox/ref.md",
                "---\ndescription: Ref\n---\nLinks [[z]].\n",
            ),
        ]);
        // Single commit performing simultaneous `m.md -> a.md` and `z.md -> m.md`.
        let store = DummyStore {
            renames: vec![vec![
                (
                    Locator::new("vault", "notes/m.md").unwrap(),
                    Locator::new("vault", "notes/a.md").unwrap(),
                ),
                (
                    Locator::new("vault", "notes/z.md").unwrap(),
                    Locator::new("vault", "notes/m.md").unwrap(),
                ),
            ]],
            corrupt_decisions: false,
            fail_repo_on_commit: None,
        };
        let out = run_workspace_doctor(&store, &snap, &DoctorOptions::default(), Vec::new())
            .expect("doctor");
        assert_eq!(out.broken_links.len(), 1);
        assert_eq!(out.broken_links[0].cause, BrokenLinkCause::GitRenamed);
        assert_eq!(out.broken_links[0].suggestions[0].target, "m");
    }

    #[test]
    fn b4_frontmatter_inline_comment_is_skipped_and_yaml_breakage_is_blocked() {
        let snap = build_snap(&[
            (
                "vault",
                "notes/new-target.md",
                "---\ndescription: New\n---\nBody\n",
            ),
            (
                "vault",
                "inbox/commented.md",
                "---\ndescription: Test # see [[old-target]]\ntopics: [\"[[old-target]]\"]\n---\nBody\n",
            ),
        ]);
        let store = DummyStore {
            renames: vec![vec![(
                Locator::new("vault", "notes/old-target.md").unwrap(),
                Locator::new("vault", "notes/new-target.md").unwrap(),
            )]],
            corrupt_decisions: false,
            fail_repo_on_commit: None,
        };
        let out = run_workspace_doctor(&store, &snap, &DoctorOptions::default(), Vec::new())
            .expect("doctor");
        let plan = build_doctor_fix_plan(&snap, &out, None, false);
        assert!(plan.monotonic, "blocked: {:?}", plan.blocked_reason);
        let (_, patched) = plan
            .patched_files
            .get(&Locator::new("vault", "inbox/commented.md").unwrap())
            .unwrap();
        assert!(patched.contains("description: Test # see [[old-target]]"));
        assert!(patched.contains("topics: [\"[[new-target]]\"]"));

        // Apostrophe inside single-quoted YAML breaks YAML parse -> plan MUST be blocked.
        let snap_quote = build_snap(&[
            (
                "vault",
                "notes/bob's-note.md",
                "---\ndescription: Bob\n---\nBody\n",
            ),
            (
                "vault",
                "inbox/q.md",
                "---\ndescription: Q\ntopics: ['[[old-bob]]']\n---\nBody\n",
            ),
        ]);
        let store_quote = DummyStore {
            renames: vec![vec![(
                Locator::new("vault", "notes/old-bob.md").unwrap(),
                Locator::new("vault", "notes/bob's-note.md").unwrap(),
            )]],
            corrupt_decisions: false,
            fail_repo_on_commit: None,
        };
        let out_q = run_workspace_doctor(
            &store_quote,
            &snap_quote,
            &DoctorOptions::default(),
            Vec::new(),
        )
        .expect("doctor");
        let plan_q = build_doctor_fix_plan(&snap_quote, &out_q, None, false);
        assert!(!plan_q.monotonic);
        assert!(
            plan_q
                .blocked_reason
                .as_deref()
                .unwrap_or("")
                .contains("frontmatter YAML")
        );
    }

    #[test]
    fn b2_b5_b6_repo_isolation_only_guard_and_multi_repo_partial_honesty() {
        // B2: Cross-repo graph edges, member.deps, claims, and corrupt decisions never leak under repo_filter.
        let pub_a = Locator::new("public", "notes/a.md").unwrap();
        let pub_b = Locator::new("public", "notes/b.md").unwrap();
        let sec_h = Locator::new("secret", "notes/hidden.md").unwrap();
        let mut snap = build_snap_with_edges(
            &[
                (
                    "public",
                    "notes/a.md",
                    "---\ndescription: Public A\nconflicts_with: [\"[[hidden::secret]]\"]\n---\nLinks [[hidden::secret]] and [[b]].\n",
                ),
                (
                    "public",
                    "notes/b.md",
                    "---\ndescription: Public B\n---\nClean.\n",
                ),
                (
                    "secret",
                    "notes/hidden.md",
                    "---\ndescription: Secret\n---\nBroken [[missing-secret]].\n",
                ),
            ],
            &[
                (pub_a.clone(), pub_b.clone(), EdgeKind::Navigational),
                (sec_h.clone(), pub_a.clone(), EdgeKind::Navigational),
            ],
        );
        std::sync::Arc::make_mut(&mut snap.members)
            .get_mut("public")
            .unwrap()
            .deps = vec!["secret".to_owned()];

        let store = DummyStore {
            renames: Vec::new(),
            corrupt_decisions: true,
            fail_repo_on_commit: None,
        };
        let opts = DoctorOptions {
            repo_filter: Some("public".to_owned()),
            ..DoctorOptions::default()
        };
        let out = run_workspace_doctor(&store, &snap, &opts, Vec::new()).expect("doctor");
        assert!(out.broken_links.is_empty());
        // Config check did not emit unresolved-repo-dep oracle for `secret`.
        let cfg = out
            .report
            .checks
            .iter()
            .find(|c| c.id == "config/manifests-and-ignore")
            .unwrap();
        assert_eq!(cfg.status, CheckStatus::Pass);
        // Review-decisions error message redacted secret-repo-id.
        let rev = out
            .report
            .checks
            .iter()
            .find(|c| c.id == "journals/review-decisions")
            .unwrap();
        assert!(!rev.summary.contains("secret-repo-id"));
        // Content check has 0 claims (did not count cross-repo conflicts_with to `secret`).
        let content = out
            .report
            .checks
            .iter()
            .find(|c| c.id == "content/descriptions-and-claims")
            .unwrap();
        assert!(content.summary.contains("0 claims"));

        // B5: `--only config` produces zero link edits even when broken links exist.
        let snap_b5 = build_snap(&[
            ("vault", "notes/new.md", "---\ndescription: N\n---\nN\n"),
            (
                "vault",
                "inbox/ref.md",
                "---\ndescription: R\n---\n[[old]]\n",
            ),
        ]);
        let store_b5 = DummyStore {
            renames: vec![vec![(
                Locator::new("vault", "notes/old.md").unwrap(),
                Locator::new("vault", "notes/new.md").unwrap(),
            )]],
            corrupt_decisions: false,
            fail_repo_on_commit: None,
        };
        let out_only_cfg = run_workspace_doctor(
            &store_b5,
            &snap_b5,
            &DoctorOptions {
                only: vec!["config".to_owned()],
                ..DoctorOptions::default()
            },
            Vec::new(),
        )
        .unwrap();
        let plan_only_cfg = build_doctor_fix_plan(&snap_b5, &out_only_cfg, None, false);
        assert!(plan_only_cfg.edits.is_empty());
        assert!(out_only_cfg.report.broken_link_breakdown.is_empty());

        // B6: Multi-repo partial apply failure returns AppError::OutcomeUnknown naming committed repo.
        let snap_b6 = build_snap(&[
            ("a_repo", "notes/new-a.md", "---\ndescription: A\n---\nA\n"),
            (
                "a_repo",
                "inbox/ra.md",
                "---\ndescription: RA\n---\n[[old-a]]\n",
            ),
            ("b_repo", "notes/new-b.md", "---\ndescription: B\n---\nB\n"),
            (
                "b_repo",
                "inbox/rb.md",
                "---\ndescription: RB\n---\n[[old-b]]\n",
            ),
        ]);
        let store_b6 = DummyStore {
            renames: vec![vec![
                (
                    Locator::new("a_repo", "notes/old-a.md").unwrap(),
                    Locator::new("a_repo", "notes/new-a.md").unwrap(),
                ),
                (
                    Locator::new("b_repo", "notes/old-b.md").unwrap(),
                    Locator::new("b_repo", "notes/new-b.md").unwrap(),
                ),
            ]],
            corrupt_decisions: false,
            fail_repo_on_commit: Some("b_repo".to_owned()),
        };
        let out_b6 =
            run_workspace_doctor(&store_b6, &snap_b6, &DoctorOptions::default(), Vec::new())
                .unwrap();
        let plan_b6 = build_doctor_fix_plan(&snap_b6, &out_b6, None, false);
        let err = apply_doctor_fix_plan(&store_b6, &snap_b6, &plan_b6, false).unwrap_err();
        assert!(matches!(err, AppError::OutcomeUnknown(_)));
        assert!(err.to_string().contains("a_repo@deadbeef-a_repo"));
    }

    #[test]
    fn corrupt_task_store_error_finding_never_dropped_when_cap_filled_by_warns() {
        let snap = build_snap(&[
            (
                "vault",
                "gov/f1.md",
                "---\ntype: finding.open\ntldr: Finding 1\n---\nBody\n",
            ),
            (
                "vault",
                "gov/f2.md",
                "---\ntype: finding.open\ntldr: Finding 2\n---\nBody\n",
            ),
        ]);
        let store = DummyStore {
            renames: Vec::new(),
            corrupt_decisions: false,
            fail_repo_on_commit: None,
        };
        let out = run_workspace_doctor(
            &store,
            &snap,
            &DoctorOptions {
                only: vec!["governance".to_owned()],
                limit: 1,
                governance_task_error: Some("malformed task json".to_owned()),
                ..DoctorOptions::default()
            },
            Vec::new(),
        )
        .unwrap();
        let chk = &out.report.checks[0];
        assert_eq!(chk.status, CheckStatus::Error);
        assert_eq!(chk.findings.len(), 1);
        assert_eq!(chk.findings[0].severity, CheckStatus::Error);
        assert_eq!(chk.findings[0].cause, "corrupt-task-store");
    }
}
