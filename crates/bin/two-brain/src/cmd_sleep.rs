//! Dual-mode Repository Sleep CLI (`2brain sleep run|status|review|accept|reject|rollback`)
//! (`ADR-0015` / `spec/04` C5).
//!
//! Runs 100% deterministically (`0` `tb-llm`, `0` network); `--cli-quota-protected` records
//! `llm_triage_deferred` metadata for external companion callers while continuing deterministic
//! audits. Optional LLM curation (`2brain garden`, `2brain enrich llm`) lives behind
//! `--features gardener`. Strictly CLI-only (never registered on MCP `TOOL_CATALOG`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use tb_app::{
    ActualizationOptions, App, MemberPaths, PlannedSleepOp, SleepExecutionMode, SleepPlanInput,
    SleepR12DecisionInput, SleepTombstoneKey, SleepTombstoneRecord, SleepTombstoneStorePort,
    VaultSnapshot, WorkspaceStore, build_sleep_r12_review_decision, plan_sleep_cycle,
    validate_sleep_op_scope_and_protection, verify_snapshot_code_anchors,
};
use tb_cognition::CodeAnchorState;
use tb_fs_git::FsWorkspaceStore;
use tb_gardener::{
    ApplyTarget, DeltaMergeOptions, DlpEngine, ScreenedDeltaInput, SleepDeltaOp, SleepDeltaOpKind,
    delta_merge, normalize_evidence_sha256, parse_sleep_delta_input_jsonl, screen_delta_input_dlp,
};
use tb_journal::{FileSleepTombstoneStore, RunReceiptStore};

use crate::cmd_sleep_activity::{
    build_deferred_active_report, check_idle_remaining_ms, print_grounding_warnings_text,
    print_rejected_approaches_text, verify_strict_grounding_live,
};
use crate::cmd_sleep_apply::{SleepApplyRequest, apply_sleep_ops, rollback_sleep_cycle};
use crate::cmd_sleep_store::{
    CycleLoadError, MAX_SLEEP_DELTA_BYTES, PersistedSleepCycleReport, StagedItemStatus,
    StagedSleepBundle, generate_cycle_id, list_cycle_reports, load_cycle_report_checked,
    load_sleep_dlp_engine, load_sleep_policy, load_staged_bundle_checked,
    measure_tracked_corpus_bytes, now_unix_ms, save_cycle_report, save_staged_bundle,
    validate_cycle_artifact_sizes, write_cycle_artifacts,
};
use crate::read_regular_file_to_string_nofollow;

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(crate) enum CliSleepMode {
    #[value(name = "dry-run")]
    DryRun,
    #[default]
    Staged,
    #[value(name = "safe-auto")]
    SafeAuto,
}

impl From<CliSleepMode> for SleepExecutionMode {
    fn from(value: CliSleepMode) -> Self {
        match value {
            CliSleepMode::DryRun => Self::DryRun,
            CliSleepMode::Staged => Self::Staged,
            CliSleepMode::SafeAuto => Self::SafeAuto,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum CliApplyTarget {
    Branch,
    Live,
}

impl From<CliApplyTarget> for ApplyTarget {
    fn from(value: CliApplyTarget) -> Self {
        match value {
            CliApplyTarget::Branch => Self::Branch,
            CliApplyTarget::Live => Self::Live,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum SleepCommand {
    /// Run a Repository Sleep consolidation cycle (`staged` default, `safe-auto` branch/live).
    Run(SleepRunArgs),
    /// Show recent persisted sleep cycles for a workspace or repository.
    Status(SleepStatusArgs),
    /// Inspect staged review operations for a specific sleep cycle.
    Review(SleepReviewArgs),
    /// Accept and atomically apply staged operations from a sleep cycle.
    Accept(SleepAcceptArgs),
    /// Reject staged operations (optionally recording R12 negative memory or delta tombstones).
    Reject(SleepRejectArgs),
    /// Roll back an applied sleep cycle (delete sleep branch or path-scoped restoring commit).
    Rollback(SleepRollbackArgs),
}

#[derive(Debug, Args)]
pub(crate) struct SleepRunArgs {
    /// Path to the workspace or repository directory.
    workspace: PathBuf,
    /// Target member repository slug.
    #[arg(long = "repo")]
    repo: String,
    /// Execution mode (`dry-run`, `staged`, or `safe-auto`; default: `staged`).
    #[arg(long = "mode", value_enum, default_value_t = CliSleepMode::Staged)]
    mode: CliSleepMode,
    /// Apply target for `--mode safe-auto` (`branch` default, or opt-in `live`).
    #[arg(long = "apply-target", value_enum)]
    apply_target: Option<CliApplyTarget>,
    /// Optional inbound `2brain.sleep-delta-input/v1` (or `agy-dream.export/v1`) JSONL file.
    #[arg(long = "delta")]
    delta: Option<PathBuf>,
    /// Optional branch name override for `--apply-target branch`.
    #[arg(long = "branch")]
    branch: Option<String>,
    /// Optional explicit `.2brain/sleep-policy.yaml` path override.
    #[arg(long = "policy")]
    policy: Option<PathBuf>,
    /// Optional JSON file of pre-synthesized `2brain.sleep-delta/v1` ops (subject to full gates).
    #[arg(long = "ops")]
    ops: Option<PathBuf>,
    /// Override anti-collapse shrink limit during non-`safe-auto` staging/dry-run.
    #[arg(long = "allow-large-shrink")]
    allow_large_shrink: bool,
    /// Fail closed with `E_UNGROUNDED_CLAIMS` when any consolidated draft has ungrounded numeric claims.
    #[arg(long = "strict-grounding")]
    strict_grounding: bool,
    /// Minimum idle window (ms) before background sleep runs; active sessions defer cleanly with 0 mutations.
    #[arg(long = "idle-ms")]
    idle_ms: Option<u64>,
    /// Optional extra file/directory path(s) checked (`O_NOFOLLOW`) for recent session activity under `--idle-ms`.
    #[arg(long = "activity-path")]
    activity_paths: Vec<PathBuf>,
    /// Defer optional LLM triage phases when local quota is below threshold while still running deterministic 0-LLM audit.
    #[arg(long = "cli-quota-protected")]
    cli_quota_protected: bool,
    /// Current remaining local quota percentage (`0..=100`) evaluated under `--cli-quota-protected`.
    #[arg(long = "quota-remaining-pct")]
    quota_remaining_pct: Option<f64>,
    /// Minimum remaining quota percentage (`0..=100`, default `20.0`) required to permit optional LLM triage.
    #[arg(long = "quota-min-pct", default_value_t = 20.0)]
    quota_min_pct: f64,
    /// Emit machine-readable JSON (`2brain.sleep-cycle/v1`).
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SleepStatusArgs {
    /// Path to the workspace or repository directory.
    workspace: PathBuf,
    /// Optional repository slug filter.
    #[arg(long = "repo")]
    repo: Option<String>,
    /// Emit machine-readable JSON (`2brain.sleep-status/v1`).
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SleepReviewArgs {
    /// Path to the workspace or repository directory.
    workspace: PathBuf,
    /// Sleep cycle identifier (`--cycle <id>`).
    #[arg(long = "cycle")]
    cycle: String,
    /// Optional repository slug (required if multiple members exist).
    #[arg(long = "repo")]
    repo: Option<String>,
    /// Emit machine-readable JSON (`2brain.sleep-review/v1`).
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SleepAcceptArgs {
    /// Path to the workspace or repository directory.
    workspace: PathBuf,
    /// Sleep cycle identifier (`--cycle <id>`).
    #[arg(long = "cycle")]
    cycle: String,
    /// Optional repository slug.
    #[arg(long = "repo")]
    repo: Option<String>,
    /// Optional comma-separated list of op IDs to accept (default: all pending).
    #[arg(long = "only", value_delimiter = ',')]
    only: Vec<String>,
    /// Apply target (`live` default on manual accept, or `branch`).
    #[arg(long = "apply-target", value_enum, default_value_t = CliApplyTarget::Live)]
    apply_target: CliApplyTarget,
    /// Allow ops exceeding `max_shrink_ratio` or `max_removed_links` during manual accept.
    #[arg(long = "allow-large-shrink")]
    allow_large_shrink: bool,
    /// Refuse accepting staged ops that carry ungrounded numeric claim warnings (`E_UNGROUNDED_CLAIMS`).
    #[arg(long = "strict-grounding")]
    strict_grounding: bool,
    /// Emit machine-readable JSON (`2brain.sleep-accept/v1`).
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SleepRejectArgs {
    /// Path to the workspace or repository directory.
    workspace: PathBuf,
    /// Sleep cycle identifier (`--cycle <id>`).
    #[arg(long = "cycle")]
    cycle: String,
    /// Optional repository slug.
    #[arg(long = "repo")]
    repo: Option<String>,
    /// Comma-separated list of op IDs to reject.
    #[arg(long = "only", required = true, value_delimiter = ',')]
    only: Vec<String>,
    /// Reason explaining the rejection.
    #[arg(long = "reason", required = true)]
    reason: String,
    /// Persist suppression (R12 `review-decisions.jsonl` for vault notes, `sleep-tombstones.jsonl` for external deltas).
    #[arg(long = "tombstone")]
    tombstone: bool,
    /// Emit machine-readable JSON (`2brain.sleep-reject/v1`).
    #[arg(long = "json")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct SleepRollbackArgs {
    /// Path to the workspace or repository directory.
    workspace: PathBuf,
    /// Sleep cycle identifier (`--cycle <id>`).
    #[arg(long = "cycle")]
    cycle: String,
    /// Optional repository slug.
    #[arg(long = "repo")]
    repo: Option<String>,
    /// Emit machine-readable JSON (`2brain.sleep-rollback/v1`).
    #[arg(long = "json")]
    json: bool,
}

pub(crate) fn run_sleep(cmd: SleepCommand) {
    let code = match cmd {
        SleepCommand::Run(args) => cmd_sleep_run(args),
        SleepCommand::Status(args) => cmd_sleep_status(args),
        SleepCommand::Review(args) => cmd_sleep_review(args),
        SleepCommand::Accept(args) => cmd_sleep_accept(args),
        SleepCommand::Reject(args) => cmd_sleep_reject(args),
        SleepCommand::Rollback(args) => cmd_sleep_rollback(args),
    };
    if code != 0 {
        std::process::exit(code);
    }
}

struct LoadedSleepWs {
    canonical: PathBuf,
    store: FsWorkspaceStore,
    snap: VaultSnapshot,
    app: App<FsWorkspaceStore>,
}

fn load_workspace_for_sleep(workspace: &Path) -> Result<LoadedSleepWs, String> {
    let canonical = fs::canonicalize(workspace)
        .map_err(|e| format!("cannot resolve workspace '{}': {e}", workspace.display()))?;
    let (store, snap) = tb_fs_git::load_snapshot(&canonical)
        .map_err(|e| format!("cannot load workspace '{}': {e}", canonical.display()))?;
    let receipts = Arc::new(RunReceiptStore::for_workspace(&canonical));
    let app = App::new(store.clone(), snap.clone()).with_run_receipt_store(receipts);
    Ok(LoadedSleepWs {
        canonical,
        store,
        snap,
        app,
    })
}

fn resolve_member_for_cycle(
    ws: &LoadedSleepWs,
    explicit_repo: Option<&str>,
    cycle_id: &str,
) -> Result<(String, PathBuf, MemberPaths, PersistedSleepCycleReport), String> {
    if let Some(repo) = explicit_repo {
        let root = ws
            .store
            .member_root(repo)
            .ok_or_else(|| format!("unknown repository '{repo}'"))?;
        let report = match load_cycle_report_checked(&root, cycle_id, Some(repo)) {
            Ok(r) => r,
            Err(CycleLoadError::NotFound) => {
                return Err(format!("cycle '{cycle_id}' not found in repo '{repo}'"));
            }
            Err(CycleLoadError::Invalid(e)) => return Err(e),
        };
        return Ok((
            repo.to_owned(),
            root,
            ws.snap.member_paths_for(repo),
            report,
        ));
    }
    let mut matches = Vec::new();
    for repo in ws.snap.members.keys() {
        let Some(root) = ws.store.member_root(repo) else {
            continue;
        };
        match load_cycle_report_checked(&root, cycle_id, Some(repo)) {
            Ok(r) => matches.push((repo.clone(), root, ws.snap.member_paths_for(repo), r)),
            Err(CycleLoadError::NotFound) => {}
            Err(CycleLoadError::Invalid(e)) => return Err(e),
        }
    }
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(format!(
            "cycle '{cycle_id}' not found; specify --repo <slug>"
        )),
        _ => Err(format!(
            "cycle '{cycle_id}' is ambiguous across members; specify --repo <slug>"
        )),
    }
}

fn load_screened_delta(
    path: Option<&Path>,
    dlp: &DlpEngine,
) -> Result<Option<ScreenedDeltaInput>, String> {
    let Some(p) = path else {
        return Ok(None);
    };
    let raw = read_regular_file_to_string_nofollow(p, MAX_SLEEP_DELTA_BYTES, "sleep delta input")?;
    let parsed = parse_sleep_delta_input_jsonl(&raw).map_err(|e| e.to_string())?;
    Ok(Some(screen_delta_input_dlp(&parsed, dlp)))
}

fn load_extra_ops(path: Option<&Path>) -> Result<Vec<SleepDeltaOp>, String> {
    let Some(p) = path else {
        return Ok(Vec::new());
    };
    let raw = read_regular_file_to_string_nofollow(p, MAX_SLEEP_DELTA_BYTES, "sleep ops JSON")?;
    serde_json::from_str(&raw).map_err(|e| format!("invalid --ops JSON: {e}"))
}

fn collect_verified_code_refs(
    store: &FsWorkspaceStore,
    snap: &VaultSnapshot,
    repo: &str,
) -> BTreeSet<String> {
    verify_snapshot_code_anchors(store, snap, Some(repo))
        .into_iter()
        .flatten()
        .filter(|c| c.state == CodeAnchorState::Verified)
        .map(|c| c.anchor.path)
        .collect()
}

fn emit_json(payload: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(payload).expect("json serialization")
    );
}

fn fail(code: i32, msg: impl std::fmt::Display) -> i32 {
    eprintln!("error: {msg}");
    code
}

struct SleepRunOutcome {
    status: String,
    staged_ops: Vec<PlannedSleepOp>,
    applied_count: usize,
    branch_name: Option<String>,
    pre_cycle_commit: Option<String>,
    commit_sha: Option<String>,
    run_receipt_sha256: Option<String>,
}

struct SleepRunCtx<'a> {
    member_root: &'a Path,
    mp: &'a MemberPaths,
    args: &'a SleepRunArgs,
    cycle_id: &'a str,
    mode: SleepExecutionMode,
    apply_target: ApplyTarget,
}

fn unapplied_sleep_outcome(status: &str, staged_ops: Vec<PlannedSleepOp>) -> SleepRunOutcome {
    SleepRunOutcome {
        status: status.to_owned(),
        staged_ops,
        applied_count: 0,
        branch_name: None,
        pre_cycle_commit: None,
        commit_sha: None,
        run_receipt_sha256: None,
    }
}

fn non_applied_status(mode: SleepExecutionMode, staged_empty: bool) -> &'static str {
    match mode {
        SleepExecutionMode::DryRun => "dry_run",
        SleepExecutionMode::Staged => "staged",
        SleepExecutionMode::SafeAuto if staged_empty => "no_op",
        SleepExecutionMode::SafeAuto => "staged_only",
    }
}

fn execute_sleep_run_mode(
    ws: &LoadedSleepWs,
    ctx: &SleepRunCtx<'_>,
    plan: &tb_app::SleepCyclePlan,
) -> Result<SleepRunOutcome, String> {
    let mut staged_ops = plan.staged_review_ops.clone();
    if ctx.mode != SleepExecutionMode::SafeAuto {
        staged_ops.extend(plan.safe_auto_ops.clone());
        return Ok(unapplied_sleep_outcome(
            non_applied_status(ctx.mode, staged_ops.is_empty()),
            staged_ops,
        ));
    }
    if plan.safe_auto_ops.is_empty() {
        return Ok(unapplied_sleep_outcome(
            non_applied_status(ctx.mode, staged_ops.is_empty()),
            staged_ops,
        ));
    }
    let outcome = apply_sleep_ops(
        &SleepApplyRequest {
            canonical_ws: &ws.canonical,
            member_root: ctx.member_root,
            store: &ws.store,
            snap: &ws.snap,
            mp: ctx.mp,
            repo: &ctx.args.repo,
            cycle_id: ctx.cycle_id,
            target: ctx.apply_target,
            branch_override: ctx.args.branch.as_deref(),
            ops: &plan.safe_auto_ops,
        },
        &ws.app,
    )?;
    Ok(SleepRunOutcome {
        status: "applied".to_owned(),
        staged_ops,
        applied_count: plan.safe_auto_ops.len(),
        branch_name: outcome.branch_name,
        pre_cycle_commit: Some(outcome.pre_cycle_commit),
        commit_sha: Some(outcome.commit_sha),
        run_receipt_sha256: Some(outcome.run_receipt_sha256),
    })
}

struct PreparedSleepRun {
    ws: LoadedSleepWs,
    member_root: PathBuf,
    mp: MemberPaths,
    apply_target: ApplyTarget,
    plan: tb_app::SleepCyclePlan,
    delta_dlp_blocked: usize,
    llm_triage_deferred: bool,
    effective_idle_ms: Option<u64>,
}

enum SleepRunGateOutcome {
    DeferredActive {
        apply_target: ApplyTarget,
        idle_remaining_ms: u64,
        llm_triage_deferred: bool,
    },
    Ready(Box<PreparedSleepRun>),
}

fn validate_pct(name: &str, v: f64) -> Result<(), (i32, String)> {
    if !v.is_finite() || !(0.0..=100.0).contains(&v) {
        return Err((
            2,
            format!("{name} must be a finite percentage in 0..=100, got {v}"),
        ));
    }
    Ok(())
}

fn evaluate_quota_protection(
    protected: bool,
    remaining_pct: Option<f64>,
    min_pct: f64,
) -> Result<bool, (i32, String)> {
    validate_pct("--quota-min-pct", min_pct)?;
    if let Some(rem) = remaining_pct {
        validate_pct("--quota-remaining-pct", rem)?;
    }
    if !protected {
        return Ok(false);
    }
    // Fail-closed quota protection: if remaining quota is absent or below min_pct, defer LLM triage
    // while continuing deterministic 0-LLM drift audits and consolidation.
    Ok(remaining_pct.is_none_or(|rem| rem < min_pct))
}

fn build_sleep_plan_for_member(
    ws: &LoadedSleepWs,
    member_root: &Path,
    args: &SleepRunArgs,
    (policy, mode): (&tb_gardener::SleepPolicy, SleepExecutionMode),
) -> Result<(tb_app::SleepCyclePlan, MemberPaths, usize), (i32, String)> {
    let dlp = load_sleep_dlp_engine(member_root).map_err(|e| (2, e))?;
    let screened_delta = load_screened_delta(args.delta.as_deref(), &dlp).map_err(|e| (2, e))?;
    let extra_ops = load_extra_ops(args.ops.as_deref()).map_err(|e| (2, e))?;
    let tombstones = FileSleepTombstoneStore::for_member(member_root)
        .load_tombstones()
        .map_err(|e| (1, format!("cannot load sleep-tombstones.jsonl: {e}")))?;
    let (act_report, _gen) = ws
        .app
        .actualization_queue(ActualizationOptions {
            repo_filter: Some(&args.repo),
            limit: 100,
            ..ActualizationOptions::default()
        })
        .map_err(|e| (1, format!("actualization failed: {e}")))?;
    let mp = ws.snap.member_paths_for(&args.repo);
    let verified_code_refs = collect_verified_code_refs(&ws.store, &ws.snap, &args.repo);
    let verified_commits = BTreeSet::new();
    let corpus_bytes = measure_tracked_corpus_bytes(member_root, &mp);
    let plan = plan_sleep_cycle(
        &ws.snap,
        &SleepPlanInput {
            repo: &args.repo,
            policy,
            actualization: &act_report,
            screened_delta: screened_delta.as_ref(),
            extra_ops: &extra_ops,
            tombstones: &tombstones,
            verified_code_refs: &verified_code_refs,
            verified_commits: &verified_commits,
            corpus_bytes,
            safe_auto_mode: mode == SleepExecutionMode::SafeAuto,
            allow_large_shrink: args.allow_large_shrink,
            strict_grounding: args.strict_grounding || policy.strict_grounding,
            dlp: &dlp,
        },
    )
    .map_err(|e| (2, e.to_string()))?;
    let delta_dlp_blocked = screened_delta.as_ref().map_or(0, |s| s.dlp_blocked_count);
    Ok((plan, mp, delta_dlp_blocked))
}

fn prepare_sleep_run(
    args: &SleepRunArgs,
    mode: SleepExecutionMode,
) -> Result<SleepRunGateOutcome, (i32, String)> {
    let ws = load_workspace_for_sleep(&args.workspace).map_err(|e| (2, e))?;
    let member_root = ws
        .store
        .member_root(&args.repo)
        .ok_or_else(|| (2, format!("unknown repository '{}'", args.repo)))?;
    let policy = load_sleep_policy(&member_root, args.policy.as_deref()).map_err(|e| (2, e))?;
    let apply_target: ApplyTarget = args.apply_target.map_or(policy.apply_target, Into::into);
    let quota_protected = args.cli_quota_protected || policy.cli_quota_protected;
    let llm_triage_deferred = evaluate_quota_protection(
        quota_protected,
        args.quota_remaining_pct,
        args.quota_min_pct,
    )?;

    let effective_idle_ms = args.idle_ms.or(policy.idle_ms).filter(|&ms| ms > 0);
    if let Some(idle_remaining_ms) = check_idle_remaining_ms(
        &member_root,
        &args.activity_paths,
        effective_idle_ms,
        now_unix_ms(),
    )
    .map_err(|e| (2, e))?
    {
        return Ok(SleepRunGateOutcome::DeferredActive {
            apply_target,
            idle_remaining_ms,
            llm_triage_deferred,
        });
    }

    let (plan, mp, delta_dlp_blocked) =
        build_sleep_plan_for_member(&ws, &member_root, args, (&policy, mode))?;
    Ok(SleepRunGateOutcome::Ready(Box::new(PreparedSleepRun {
        ws,
        member_root,
        mp,
        apply_target,
        plan,
        delta_dlp_blocked,
        llm_triage_deferred,
        effective_idle_ms,
    })))
}

fn build_sleep_run_report(
    args: &SleepRunArgs,
    prep: &PreparedSleepRun,
    out: &SleepRunOutcome,
    (cycle_id, created_unix_ms, mode): (String, u64, SleepExecutionMode),
) -> PersistedSleepCycleReport {
    PersistedSleepCycleReport {
        schema_version: PersistedSleepCycleReport::schema_tag(),
        cycle_id,
        repo: args.repo.clone(),
        mode,
        apply_target: prep.apply_target,
        status: out.status.clone(),
        created_unix_ms,
        branch_name: out.branch_name.clone(),
        pre_cycle_commit: out.pre_cycle_commit.clone(),
        commit_sha: out.commit_sha.clone(),
        run_receipt_sha256: out.run_receipt_sha256.clone(),
        applied_count: out.applied_count,
        staged_count: out.staged_ops.len(),
        deferred_count: prep.plan.deferred_ops.len(),
        rejected_count: prep.plan.rejected_ops.len(),
        tombstone_suppressed_count: prep.plan.tombstone_suppressed_count,
        dlp_blocked_count: prep.delta_dlp_blocked + prep.plan.dlp_blocked_ops_count,
        churn_tripped: prep.plan.churn_tripped,
        wiki_to_corpus_warning: prep.plan.wiki_to_corpus_warning.clone(),
        overlay_schema_errors_delta: prep.plan.overlay_schema_errors_delta,
        overlay_newly_broken_links: prep.plan.overlay_newly_broken_links,
        rolled_back: false,
        grounding_warnings: prep.plan.grounding_warnings.clone(),
        rejected_approaches: prep.plan.rejected_approaches.clone(),
        rejected_approaches_truncated: prep.plan.rejected_approaches_truncated,
        idle_remaining_ms: None,
        llm_triage_deferred: prep.llm_triage_deferred,
    }
}

fn print_sleep_run_text(report: &PersistedSleepCycleReport) {
    println!(
        "sleep run [{}] repo={} mode={:?} status={} applied={} staged={} deferred={} rejected={}",
        report.cycle_id,
        report.repo,
        report.mode,
        report.status,
        report.applied_count,
        report.staged_count,
        report.deferred_count,
        report.rejected_count
    );
    print_grounding_warnings_text(&report.grounding_warnings);
    print_rejected_approaches_text(&report.rejected_approaches);
}

fn emit_sleep_run_output(report: &PersistedSleepCycleReport, as_json: bool) {
    if as_json {
        emit_json(&serde_json::to_value(report).expect("json report"));
    } else {
        print_sleep_run_text(report);
    }
}

fn recheck_idle_before_safe_auto(
    args: &SleepRunArgs,
    prep: &PreparedSleepRun,
    mode: SleepExecutionMode,
) -> Option<u64> {
    if mode != SleepExecutionMode::SafeAuto || prep.plan.safe_auto_ops.is_empty() {
        return None;
    }
    check_idle_remaining_ms(
        &prep.member_root,
        &args.activity_paths,
        prep.effective_idle_ms,
        now_unix_ms(),
    )
    .ok()
    .flatten()
}

fn preflight_sleep_artifacts(
    args: &SleepRunArgs,
    prep: &PreparedSleepRun,
    (cycle_id, created_unix_ms, mode): (&str, u64, SleepExecutionMode),
) -> Result<(), String> {
    if mode == SleepExecutionMode::DryRun {
        return Ok(());
    }
    let mut preview_staged = prep.plan.staged_review_ops.clone();
    if mode != SleepExecutionMode::SafeAuto {
        preview_staged.extend(prep.plan.safe_auto_ops.clone());
    }
    let preview_out = unapplied_sleep_outcome("staged", preview_staged);
    let preview_report = build_sleep_run_report(
        args,
        prep,
        &preview_out,
        (cycle_id.to_owned(), created_unix_ms, mode),
    );
    let preview_bundle = StagedSleepBundle::new(
        cycle_id.to_owned(),
        args.repo.clone(),
        created_unix_ms,
        preview_out.staged_ops,
    );
    validate_cycle_artifact_sizes(&preview_report, &preview_bundle)
}

fn persist_sleep_run_artifacts(
    member_root: &Path,
    mode: SleepExecutionMode,
    report: &PersistedSleepCycleReport,
    (staged_bundle, out): (&StagedSleepBundle, &SleepRunOutcome),
) -> Result<(), String> {
    if mode == SleepExecutionMode::DryRun {
        return Ok(());
    }
    write_cycle_artifacts(member_root, report, staged_bundle).map_err(|e| {
        if out.applied_count > 0 {
            format!(
                "outcome_unknown: sleep commit succeeded (branch={:?}, commit={:?}, receipt={:?}) but persisting cycle artifacts failed: {e}",
                out.branch_name, out.commit_sha, out.run_receipt_sha256
            )
        } else {
            format!("persisting sleep cycle artifacts: {e}")
        }
    })
}

fn execute_sleep_with_marker(
    args: &SleepRunArgs,
    prep: &PreparedSleepRun,
    (cycle_id, created_unix_ms, mode): (&str, u64, SleepExecutionMode),
) -> Result<SleepRunOutcome, String> {
    let write_marker = mode == SleepExecutionMode::SafeAuto && !prep.plan.safe_auto_ops.is_empty();
    let mark = |status: &str| {
        let out = unapplied_sleep_outcome(status, prep.plan.staged_review_ops.clone());
        let rep = build_sleep_run_report(
            args,
            prep,
            &out,
            (cycle_id.to_owned(), created_unix_ms, mode),
        );
        crate::cmd_sleep_activity::write_sleep_status_marker(
            &prep.member_root,
            &rep,
            out.staged_ops,
        )
    };
    if write_marker {
        mark("in_progress").map_err(|e| format!("persisting pre-commit sleep marker: {e}"))?;
    }
    let ctx = SleepRunCtx {
        member_root: &prep.member_root,
        mp: &prep.mp,
        args,
        cycle_id,
        mode,
        apply_target: prep.apply_target,
    };
    execute_sleep_run_mode(&prep.ws, &ctx, &prep.plan).inspect_err(|e| {
        if write_marker && !e.contains("outcome_unknown") {
            let _ = mark("failed");
        }
    })
}

fn finish_prepared_sleep_run(
    args: &SleepRunArgs,
    prep: &PreparedSleepRun,
    mode: SleepExecutionMode,
) -> i32 {
    if let Some(rem) = recheck_idle_before_safe_auto(args, prep, mode) {
        let report = build_deferred_active_report(
            &args.repo,
            mode,
            prep.apply_target,
            (rem, prep.llm_triage_deferred),
        );
        emit_sleep_run_output(&report, args.json);
        return 0;
    }
    let created_unix_ms = now_unix_ms();
    let cycle_id = generate_cycle_id(&args.repo, created_unix_ms);
    if let Err(e) = preflight_sleep_artifacts(args, prep, (&cycle_id, created_unix_ms, mode)) {
        return fail(2, e);
    }
    let out = match execute_sleep_with_marker(args, prep, (&cycle_id, created_unix_ms, mode)) {
        Ok(v) => v,
        Err(e) => return fail(1, e),
    };
    let report =
        build_sleep_run_report(args, prep, &out, (cycle_id.clone(), created_unix_ms, mode));
    let staged_bundle = StagedSleepBundle::new(
        cycle_id,
        args.repo.clone(),
        created_unix_ms,
        out.staged_ops.clone(),
    );
    if let Err(e) =
        persist_sleep_run_artifacts(&prep.member_root, mode, &report, (&staged_bundle, &out))
    {
        return fail(1, e);
    }
    emit_sleep_run_output(&report, args.json);
    0
}

fn cmd_sleep_run(args: SleepRunArgs) -> i32 {
    let mode: SleepExecutionMode = args.mode.into();
    if mode == SleepExecutionMode::SafeAuto && args.allow_large_shrink {
        return fail(
            2,
            "--allow-large-shrink is forbidden with --mode safe-auto (use manual `2brain sleep accept --allow-large-shrink`)",
        );
    }
    match prepare_sleep_run(&args, mode) {
        Ok(SleepRunGateOutcome::DeferredActive {
            apply_target,
            idle_remaining_ms,
            llm_triage_deferred,
        }) => {
            let report = build_deferred_active_report(
                &args.repo,
                mode,
                apply_target,
                (idle_remaining_ms, llm_triage_deferred),
            );
            emit_sleep_run_output(&report, args.json);
            0
        }
        Ok(SleepRunGateOutcome::Ready(prep)) => finish_prepared_sleep_run(&args, &prep, mode),
        Err((code, msg)) => fail(code, msg),
    }
}

fn collect_status_cycles(
    ws: &LoadedSleepWs,
    repo_filter: Option<&str>,
) -> Result<Vec<PersistedSleepCycleReport>, String> {
    let mut cycles = Vec::new();
    for repo in ws.snap.members.keys() {
        if repo_filter.is_some_and(|r| r != repo.as_str()) {
            continue;
        }
        if let Some(root) = ws.store.member_root(repo) {
            cycles.extend(list_cycle_reports(&root, repo)?);
        }
    }
    cycles.sort_by_key(|c| std::cmp::Reverse(c.created_unix_ms));
    Ok(cycles)
}

fn cmd_sleep_status(args: SleepStatusArgs) -> i32 {
    let ws = match load_workspace_for_sleep(&args.workspace) {
        Ok(v) => v,
        Err(e) => return fail(2, e),
    };
    if let Some(ref repo) = args.repo
        && !ws.snap.members.contains_key(repo.as_str())
    {
        return fail(2, format!("unknown repository '{repo}'"));
    }
    let cycles = match collect_status_cycles(&ws, args.repo.as_deref()) {
        Ok(c) => c,
        Err(e) => return fail(1, e),
    };
    if args.json {
        emit_json(&json!({
            "schema_version": "2brain.sleep-status/v1",
            "repo_filter": args.repo,
            "cycles_count": cycles.len(),
            "cycles": cycles,
        }));
    } else {
        println!("sleep status: {} cycle(s)", cycles.len());
        for c in &cycles {
            println!(
                "  - {} repo={} status={} applied={} staged={}",
                c.cycle_id, c.repo, c.status, c.applied_count, c.staged_count
            );
        }
    }
    0
}

fn cmd_sleep_review(args: SleepReviewArgs) -> i32 {
    let ws = match load_workspace_for_sleep(&args.workspace) {
        Ok(v) => v,
        Err(e) => return fail(2, e),
    };
    let (repo, member_root, _mp, report) =
        match resolve_member_for_cycle(&ws, args.repo.as_deref(), &args.cycle) {
            Ok(v) => v,
            Err(e) => return fail(2, e),
        };
    let staged = match load_staged_bundle_checked(&member_root, &args.cycle, &repo) {
        Ok(s) => s,
        Err(e) => return fail(2, e),
    };
    if args.json {
        emit_json(&json!({
            "schema_version": "2brain.sleep-review/v1",
            "cycle_id": report.cycle_id,
            "repo": report.repo,
            "report": report,
            "staged": staged,
        }));
    } else {
        println!(
            "sleep review [{}] repo={} staged_items={}",
            report.cycle_id,
            report.repo,
            staged.items.len()
        );
        for item in &staged.items {
            println!(
                "  - [{}] {:?} {} -> {} ({})",
                item.planned.op.op_id,
                item.status,
                item.planned.op.op_name(),
                item.planned.op.target.path,
                item.planned.op.rationale
            );
        }
    }
    0
}

struct AcceptSelectionCtx<'a> {
    ws: &'a LoadedSleepWs,
    repo: &'a str,
    member_root: &'a Path,
    args: &'a SleepAcceptArgs,
}

fn remerge_single_accepted_item(
    ctx: &AcceptSelectionCtx<'_>,
    planned: &PlannedSleepOp,
    (merge_opts, dlp, strict_grounding): (&DeltaMergeOptions, &DlpEngine, bool),
) -> Result<PlannedSleepOp, String> {
    validate_sleep_op_scope_and_protection(&ctx.ws.snap, ctx.repo, &planned.op)
        .map_err(|e| e.to_string())?;
    let existing = ctx
        .ws
        .snap
        .files
        .get(&planned.op.target)
        .map(|f| f.raw_text.as_ref());
    let remerged = delta_merge(&planned.op, existing, merge_opts, dlp)
        .map_err(|e| format!("op '{}' failed delta_merge: {e}", planned.op.op_id))?;
    if strict_grounding {
        verify_strict_grounding_live(&ctx.ws.snap, ctx.repo, planned, (existing, &remerged))?;
    }
    let mut updated = planned.clone();
    updated.merged_content = remerged.merged_content;
    updated.replacement_content = remerged.replacement_content;
    Ok(updated)
}

fn select_and_remerge_accepted_ops(
    ctx: &AcceptSelectionCtx<'_>,
    staged: &StagedSleepBundle,
) -> Result<(Vec<PlannedSleepOp>, BTreeSet<String>), String> {
    let filter: BTreeSet<&str> = ctx.args.only.iter().map(String::as_str).collect();
    let policy = load_sleep_policy(ctx.member_root, None)?;
    let strict_grounding = ctx.args.strict_grounding || policy.strict_grounding;
    let dlp = load_sleep_dlp_engine(ctx.member_root)?;
    let merge_opts = DeltaMergeOptions::from_policy(&policy, ctx.args.allow_large_shrink);
    let mut selected = Vec::new();
    let mut selected_ids = BTreeSet::new();
    for item in &staged.items {
        let is_match = item.status == StagedItemStatus::Pending
            && (filter.is_empty() || filter.contains(item.planned.op.op_id.as_str()));
        if !is_match {
            continue;
        }
        let updated = remerge_single_accepted_item(
            ctx,
            &item.planned,
            (&merge_opts, &dlp, strict_grounding),
        )?;
        selected_ids.insert(updated.op.op_id.clone());
        selected.push(updated);
    }
    let missing: Vec<&str> = filter
        .iter()
        .copied()
        .filter(|id| !selected_ids.contains(*id))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "unknown or non-pending op_id(s) in --only: {missing:?}"
        ));
    }
    if selected.is_empty() {
        return Err(format!(
            "no pending staged ops to accept in cycle '{}'",
            ctx.args.cycle
        ));
    }
    Ok((selected, selected_ids))
}

struct AcceptOutput<'a> {
    args: &'a SleepAcceptArgs,
    repo: &'a str,
    selected_ids: &'a BTreeSet<String>,
    target: ApplyTarget,
    outcome: &'a crate::cmd_sleep_apply::SleepApplyOutcome,
}

fn emit_accept_output(out: &AcceptOutput<'_>) {
    if out.args.json {
        emit_json(&json!({
            "schema_version": "2brain.sleep-accept/v1",
            "cycle_id": out.args.cycle,
            "repo": out.repo,
            "accepted_ids": out.selected_ids.iter().cloned().collect::<Vec<_>>(),
            "apply_target": out.target,
            "branch_name": out.outcome.branch_name,
            "commit_sha": out.outcome.commit_sha,
            "run_receipt_sha256": out.outcome.run_receipt_sha256,
        }));
    } else {
        println!(
            "sleep accept [{}]: applied {} op(s) commit={}",
            out.args.cycle,
            out.selected_ids.len(),
            out.outcome.commit_sha
        );
    }
}

struct PreparedAccept {
    ws: LoadedSleepWs,
    repo: String,
    member_root: PathBuf,
    mp: MemberPaths,
    report: PersistedSleepCycleReport,
    staged: StagedSleepBundle,
    selected: Vec<PlannedSleepOp>,
    selected_ids: BTreeSet<String>,
}

fn prepare_sleep_accept(args: &SleepAcceptArgs) -> Result<PreparedAccept, String> {
    let ws = load_workspace_for_sleep(&args.workspace)?;
    let (repo, member_root, mp, report) =
        resolve_member_for_cycle(&ws, args.repo.as_deref(), &args.cycle)?;
    if report.rolled_back {
        return Err(format!(
            "cannot accept ops from rolled-back cycle '{}'",
            args.cycle
        ));
    }
    let staged = load_staged_bundle_checked(&member_root, &args.cycle, &repo)?;
    let sel_ctx = AcceptSelectionCtx {
        ws: &ws,
        repo: &repo,
        member_root: &member_root,
        args,
    };
    let (selected, selected_ids) = select_and_remerge_accepted_ops(&sel_ctx, &staged)?;
    Ok(PreparedAccept {
        ws,
        repo,
        member_root,
        mp,
        report,
        staged,
        selected,
        selected_ids,
    })
}

fn persist_accepted_cycle_state(
    prep: &mut PreparedAccept,
    target: ApplyTarget,
    outcome: &crate::cmd_sleep_apply::SleepApplyOutcome,
) -> Result<(), String> {
    for item in &mut prep.staged.items {
        if prep.selected_ids.contains(&item.planned.op.op_id) {
            item.status = StagedItemStatus::Accepted;
        }
    }
    prep.report.apply_target = target;
    prep.report.branch_name = outcome.branch_name.clone();
    prep.report.pre_cycle_commit = Some(outcome.pre_cycle_commit.clone());
    prep.report.commit_sha = Some(outcome.commit_sha.clone());
    prep.report.run_receipt_sha256 = Some(outcome.run_receipt_sha256.clone());
    prep.report.applied_count += prep.selected.len();
    prep.report.status = "accepted".to_owned();
    save_staged_bundle(&prep.member_root, &prep.staged)
        .and_then(|()| save_cycle_report(&prep.member_root, &prep.report))
}

fn cmd_sleep_accept(args: SleepAcceptArgs) -> i32 {
    let mut prep = match prepare_sleep_accept(&args) {
        Ok(p) => p,
        Err(e) => return fail(2, e),
    };
    let target: ApplyTarget = args.apply_target.into();
    let outcome = match apply_sleep_ops(
        &SleepApplyRequest {
            canonical_ws: &prep.ws.canonical,
            member_root: &prep.member_root,
            store: &prep.ws.store,
            snap: &prep.ws.snap,
            mp: &prep.mp,
            repo: &prep.repo,
            cycle_id: &args.cycle,
            target,
            branch_override: None,
            ops: &prep.selected,
        },
        &prep.ws.app,
    ) {
        Ok(o) => o,
        Err(e) => return fail(1, e),
    };
    if let Err(e) = persist_accepted_cycle_state(&mut prep, target, &outcome) {
        return fail(
            1,
            format!(
                "outcome_unknown: sleep accept committed (branch={:?}, commit={}, receipt={}) but updating cycle state failed: {e}",
                outcome.branch_name, outcome.commit_sha, outcome.run_receipt_sha256
            ),
        );
    }
    emit_accept_output(&AcceptOutput {
        args: &args,
        repo: &prep.repo,
        selected_ids: &prep.selected_ids,
        target,
        outcome: &outcome,
    });
    0
}

struct RejectCtx<'a> {
    store: &'a FsWorkspaceStore,
    ts_store: &'a FileSleepTombstoneStore,
    args: &'a SleepRejectArgs,
    now_ms: u64,
}

fn record_rejection_suppression(
    ctx: &RejectCtx<'_>,
    item: &PlannedSleepOp,
) -> Result<(usize, usize), String> {
    if let Some(key) = &item.tombstone_key {
        ctx.ts_store
            .record_tombstone(SleepTombstoneRecord {
                schema_version: tb_app::SLEEP_TOMBSTONE_SCHEMA_VERSION.to_owned(),
                key: key.clone(),
                reason: ctx.args.reason.clone(),
                cycle_id: Some(ctx.args.cycle.clone()),
                recorded_unix_ms: ctx.now_ms,
            })
            .map_err(|e| format!("recording delta tombstone: {e}"))?;
        return Ok((0, 1));
    }
    if matches!(item.op.kind, SleepDeltaOpKind::CreateNote { .. }) {
        let sha256 = normalize_evidence_sha256(&item.merged_content);
        ctx.ts_store
            .record_tombstone(SleepTombstoneRecord {
                schema_version: tb_app::SLEEP_TOMBSTONE_SCHEMA_VERSION.to_owned(),
                key: SleepTombstoneKey::NormalizedTextSha256 { sha256 },
                reason: ctx.args.reason.clone(),
                cycle_id: Some(ctx.args.cycle.clone()),
                recorded_unix_ms: ctx.now_ms,
            })
            .map_err(|e| format!("recording create-note tombstone: {e}"))?;
        return Ok((0, 1));
    }
    let decided_at = format_unix_ms_as_iso_date(ctx.now_ms);
    let decision = build_sleep_r12_review_decision(&SleepR12DecisionInput {
        locator: &item.op.target,
        target_kind: "actualization",
        rationale: &ctx.args.reason,
        evidence_fingerprint: item.evidence_fingerprint.as_deref(),
        decided_at: &decided_at,
    })
    .map_err(|e| format!("building R12 review decision: {e}"))?;
    ctx.store
        .record_review_decision(decision)
        .map_err(|e| format!("recording R12 review decision: {e}"))?;
    Ok((1, 0))
}

fn validate_reject_targets(
    staged: &StagedSleepBundle,
    filter: &BTreeSet<&str>,
) -> Result<(), String> {
    let known: BTreeSet<&str> = staged
        .items
        .iter()
        .map(|i| i.planned.op.op_id.as_str())
        .collect();
    let missing: Vec<&str> = filter
        .iter()
        .copied()
        .filter(|id| !known.contains(id))
        .collect();
    if !missing.is_empty() {
        return Err(format!("unknown op_id(s) in --only: {missing:?}"));
    }
    let has_accepted = staged.items.iter().any(|i| {
        filter.contains(i.planned.op.op_id.as_str()) && i.status == StagedItemStatus::Accepted
    });
    if has_accepted {
        return Err("cannot reject already-accepted staged op(s)".to_owned());
    }
    Ok(())
}

fn apply_rejections(
    ctx: &RejectCtx<'_>,
    staged: &mut StagedSleepBundle,
    filter: &BTreeSet<&str>,
) -> Result<(Vec<String>, usize, usize), String> {
    let mut rejected_ids = Vec::new();
    let mut r12_recorded = 0usize;
    let mut tombstones_recorded = 0usize;
    for item in &mut staged.items {
        if !filter.contains(item.planned.op.op_id.as_str()) {
            continue;
        }
        item.status = StagedItemStatus::Rejected;
        item.decision_reason = Some(ctx.args.reason.clone());
        rejected_ids.push(item.planned.op.op_id.clone());
        if ctx.args.tombstone {
            let (r12, ts) = record_rejection_suppression(ctx, &item.planned)?;
            r12_recorded += r12;
            tombstones_recorded += ts;
        }
    }
    Ok((rejected_ids, r12_recorded, tombstones_recorded))
}

fn cmd_sleep_reject(args: SleepRejectArgs) -> i32 {
    let ws = match load_workspace_for_sleep(&args.workspace) {
        Ok(v) => v,
        Err(e) => return fail(2, e),
    };
    let (repo, member_root, _mp, _report) =
        match resolve_member_for_cycle(&ws, args.repo.as_deref(), &args.cycle) {
            Ok(v) => v,
            Err(e) => return fail(2, e),
        };
    let mut staged = match load_staged_bundle_checked(&member_root, &args.cycle, &repo) {
        Ok(s) => s,
        Err(e) => return fail(2, e),
    };
    let filter: BTreeSet<&str> = args.only.iter().map(String::as_str).collect();
    if let Err(e) = validate_reject_targets(&staged, &filter) {
        return fail(2, e);
    }
    let ts_store = FileSleepTombstoneStore::for_member(&member_root);
    let rctx = RejectCtx {
        store: &ws.store,
        ts_store: &ts_store,
        args: &args,
        now_ms: now_unix_ms(),
    };
    let (rejected_ids, r12_recorded, tombstones_recorded) =
        match apply_rejections(&rctx, &mut staged, &filter) {
            Ok(v) => v,
            Err(e) => return fail(1, e),
        };
    if let Err(e) = save_staged_bundle(&member_root, &staged) {
        return fail(1, format!("saving staged bundle: {e}"));
    }
    if args.json {
        emit_json(&json!({
            "schema_version": "2brain.sleep-reject/v1",
            "cycle_id": args.cycle,
            "repo": repo,
            "rejected_ids": rejected_ids,
            "r12_decisions_recorded": r12_recorded,
            "delta_tombstones_recorded": tombstones_recorded,
        }));
    } else {
        println!(
            "sleep reject [{}]: rejected {} op(s) (r12={}, tombstones={})",
            args.cycle,
            rejected_ids.len(),
            r12_recorded,
            tombstones_recorded
        );
    }
    0
}

fn format_unix_ms_as_iso_date(unix_ms: u64) -> String {
    let days = (unix_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn cmd_sleep_rollback(args: SleepRollbackArgs) -> i32 {
    let ws = match load_workspace_for_sleep(&args.workspace) {
        Ok(v) => v,
        Err(e) => return fail(2, e),
    };
    let (repo, member_root, mp, mut report) =
        match resolve_member_for_cycle(&ws, args.repo.as_deref(), &args.cycle) {
            Ok(v) => v,
            Err(e) => return fail(2, e),
        };
    let outcome = match rollback_sleep_cycle(&ws.store, &member_root, &mp, &report) {
        Ok(o) => o,
        Err(e) => return fail(1, e),
    };
    report.rolled_back = true;
    report.status = "rolled_back".to_owned();
    if let Err(e) = save_cycle_report(&member_root, &report) {
        return fail(
            1,
            format!(
                "outcome_unknown: rollback completed (method={}, restoring_commit={:?}) but saving report failed: {e}",
                outcome.method, outcome.restoring_commit_sha
            ),
        );
    }
    if args.json {
        emit_json(&json!({
            "schema_version": "2brain.sleep-rollback/v1",
            "cycle_id": report.cycle_id,
            "repo": repo,
            "method": outcome.method,
            "branch_deleted": outcome.branch_deleted,
            "restoring_commit_sha": outcome.restoring_commit_sha,
        }));
    } else {
        println!(
            "sleep rollback [{}]: method={} branch_deleted={:?} restoring_commit={:?}",
            report.cycle_id, outcome.method, outcome.branch_deleted, outcome.restoring_commit_sha
        );
    }
    0
}
