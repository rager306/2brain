//! `2brain garden intake` & `resume` batch orchestration:
//! `R12` negative memory -> substance & MinHash gates -> DLP -> FSM -> collision-safe staging ->
//! worktree rehearsal -> atomic promote.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use serde_json::{Value, json};
use tb_app::{App, IndexedFile, ReviewDecision, RunReceiptStorePort, VaultSnapshot, search_doc};
use tb_cognition::MinHashDedupIndex;
use tb_contracts::Locator;
use tb_fs_git::FsWorkspaceStore;
use tb_gardener::{
    ClassifiedNote, DlpEngine, DlpRoute, ExecutionMode, FinishKind, GardenerCheckpoint,
    GardenerEvent, GardenerFsm, GardenerPolicy, GardenerState, RunManifest, check_note_substance,
};
use tb_journal::FileFeedbackStore;
use tb_llm::{AnthropicClient, GeminiDecisionsClient, HttpClient, OpenAiClient, SystemOneClient};
use tb_syntax::parse_document;

use super::intake_glue::{
    PrioritizeCtx, append_intake_episodes, emit_intake_findings, persist_intake_run_receipt,
    prioritize_candidates,
};

use super::moc::{collect_superseded_moc_map, extract_topics_from_fm, plan_moc_updates};
use super::note_runner::{FsmRunOutput, NoteRunCtx, run_note_with_mode};
use super::providers::{
    EgressPayloadRef, IntakeProviders, ProviderClients, ResolvedProvider, resolve_intake_providers,
};
use super::stage_store::{can_skip_on_resume, load_checkpoint_map, merge_and_write_stage_logs};
use super::{
    FinishKindLabel, compile_dlp_or_exit, file_stem, load_gardener_policy_or_exit,
    load_snapshot_or_exit, normalize_dir_filter, path_matches_dir,
};
use crate::cmd_analytics::reject_empty_repo_flag;
use crate::enrich::write_file_atomic_nofollow;
use crate::rehearsal::{
    PlannedPromotion, RehearsalApplyContext, check_git_clean_excluding_stage,
    partition_destination_collisions, rehearse_and_apply_promotions,
    resolve_git_toplevel_and_prefix,
};

pub(super) struct IntakeArgs {
    pub(super) workspace: PathBuf,
    pub(super) policy: Option<PathBuf>,
    pub(super) dir: Option<String>,
    pub(super) repo: Option<String>,
    pub(super) dest: String,
    pub(super) limit: Option<usize>,
    pub(super) stage_dir: Option<PathBuf>,
    pub(super) local_endpoint: Option<String>,
    pub(super) cloud_endpoint: Option<String>,
    pub(super) api_key_file: Option<PathBuf>,
    pub(super) mode: ExecutionMode,
    pub(super) resume: bool,
    pub(super) retry_held: bool,
    pub(super) prioritize: bool,
    pub(super) emit_findings: bool,
    pub(super) emit_episodes: Option<PathBuf>,
    pub(super) apply: bool,
    pub(super) dry_run: bool,
    pub(super) as_json: bool,
}

#[derive(Serialize)]
pub(super) struct IntakeItemReport {
    pub(super) src_path: String,
    dst_path: Option<String>,
    pub(super) route: DlpRoute,
    pub(super) phase: String,
    pub(super) reasons: Vec<String>,
    pub(super) usage_tokens: u64,
    cost_usd: f64,
    staged_path: Option<String>,
}

struct StageRunState {
    new_checkpoints: Vec<GardenerCheckpoint>,
    new_holds: Vec<GardenerCheckpoint>,
    item_reports: Vec<IntakeItemReport>,
    promotions: Vec<PlannedPromotion>,
    hard_blocked_count: usize,
    held_count: usize,
    skipped_count: usize,
    total_cost_usd: f64,
    staged_files_dir: PathBuf,
}

struct IntakeConfig<'a> {
    mode: ExecutionMode,
    policy: &'a GardenerPolicy,
    engine: &'a DlpEngine,
    providers: &'a IntakeProviders,
    clients: &'a ProviderClients<'a>,
    superseded_map: &'a BTreeMap<String, String>,
    prior_checkpoints: &'a BTreeMap<String, GardenerCheckpoint>,
    suppressed_notes: &'a BTreeMap<String, Option<String>>,
    dedup_index: &'a MinHashDedupIndex,
    retry_held: bool,
    resume: bool,
    target_repo: &'a str,
    dir_filter: Option<&'a str>,
    dest: &'a str,
}

pub(super) fn run_intake(args: IntakeArgs) {
    let started = Instant::now();
    let (raw_dir, dir_filter) = validate_intake_args(&args);
    let policy = load_gardener_policy_or_exit(args.policy.as_deref());
    let engine = compile_dlp_or_exit(&policy);
    let providers = build_intake_providers(&args, &policy);
    let (canonical_ws, store, snap, target_repo, repo_root) = load_intake_workspace(&args);
    let effective_dry_run = !args.apply || args.dry_run;
    let git_context = (!effective_dry_run).then(|| preflight_live_apply(&repo_root, &canonical_ws));
    let stage_root = args
        .stage_dir
        .clone()
        .unwrap_or_else(|| canonical_ws.join(".2brain").join("gardener-stage"));
    let store_for_app = store.clone();
    let app = App::new(store_for_app, snap)
        .with_feedback_store(Arc::new(FileFeedbackStore::for_workspace(&canonical_ws)))
        .unwrap_or_else(|err| {
            eprintln!("error loading feedback store: {err}");
            std::process::exit(1);
        });
    let snap = app.snapshot();
    let candidates = if args.prioritize {
        let all = select_candidates(&snap, &target_repo, dir_filter.as_deref(), None);
        prioritize_candidates(
            &app,
            &PrioritizeCtx {
                snap: &snap,
                target_repo: &target_repo,
                limit: args.limit,
            },
            all,
        )
    } else {
        select_candidates(&snap, &target_repo, dir_filter.as_deref(), args.limit)
    };
    let mut run = execute_intake_candidates(
        &args,
        (&policy, &engine, &providers),
        (
            &store,
            &snap,
            &target_repo,
            &stage_root,
            dir_filter.as_deref(),
        ),
        &candidates,
    );
    finalize_intake_batch(
        FinalizeBatchCtx {
            args: &args,
            raw_dir,
            effective_dry_run,
            stage_root: &stage_root,
            canonical_ws: &canonical_ws,
            repo_root: &repo_root,
            git_context,
            target_repo: &target_repo,
            store: &store,
            snap: &snap,
            candidates: &candidates,
            started,
        },
        &mut run,
    );
}

fn validate_intake_args(args: &IntakeArgs) -> (&str, Option<String>) {
    reject_empty_repo_flag("--repo", args.repo.as_deref());
    if args.limit == Some(0) {
        eprintln!("error: --limit must be >= 1");
        std::process::exit(2);
    }
    let raw_dir = args.dir.as_deref().unwrap_or("inbox");
    let dir_filter = normalize_dir_filter(Some(raw_dir)).unwrap_or_else(|err| {
        eprintln!("error: {err}");
        std::process::exit(2);
    });
    (raw_dir, dir_filter)
}

fn load_intake_workspace(
    args: &IntakeArgs,
) -> (PathBuf, FsWorkspaceStore, VaultSnapshot, String, PathBuf) {
    let canonical_ws = fs::canonicalize(&args.workspace).unwrap_or_else(|e| {
        eprintln!(
            "error resolving workspace '{}': {e}",
            args.workspace.display()
        );
        std::process::exit(2);
    });
    let (store, snap) = load_snapshot_or_exit(&canonical_ws);
    let target_repo = resolve_target_repo_or_exit(&snap, args.repo.as_deref());
    let repo_root = fs::canonicalize(
        store
            .member_root(&target_repo)
            .unwrap_or_else(|| canonical_ws.clone()),
    )
    .unwrap_or_else(|_| canonical_ws.clone());
    (canonical_ws, store, snap, target_repo, repo_root)
}

fn execute_intake_candidates(
    args: &IntakeArgs,
    (policy, engine, providers): (&GardenerPolicy, &DlpEngine, &IntakeProviders),
    (store, snap, target_repo, stage_root, dir_filter): (
        &FsWorkspaceStore,
        &VaultSnapshot,
        &str,
        &Path,
        Option<&str>,
    ),
    candidates: &[(Locator, &IndexedFile)],
) -> StageRunState {
    let staged_files_dir = stage_root.join("staged");
    let prior_checkpoints = prevalidate_stage_logs(stage_root, args.resume);
    let suppressed_notes = load_suppressed_notes(store);
    let dedup_index = build_intake_dedup(snap, target_repo, dir_filter);
    let superseded_map = collect_superseded_moc_map(snap, target_repo);
    let http_client = HttpClient::new().unwrap_or_else(|e| {
        eprintln!("error initializing HTTP client: {e}");
        std::process::exit(1);
    });
    let (openai, anthropic, systemone, gemini) = (
        OpenAiClient::new(http_client.clone()),
        AnthropicClient::new(http_client.clone()),
        SystemOneClient::new(http_client.clone()),
        GeminiDecisionsClient::new(http_client),
    );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            eprintln!("error initializing tokio runtime: {e}");
            std::process::exit(1);
        });
    let clients = ProviderClients {
        openai: &openai,
        anthropic: &anthropic,
        systemone: &systemone,
        gemini: &gemini,
        rt: &rt,
    };
    let cfg = IntakeConfig {
        mode: args.mode,
        policy,
        engine,
        providers,
        clients: &clients,
        superseded_map: &superseded_map,
        prior_checkpoints: &prior_checkpoints,
        suppressed_notes: &suppressed_notes,
        dedup_index: &dedup_index,
        retry_held: args.retry_held,
        resume: args.resume,
        target_repo,
        dir_filter,
        dest: &args.dest,
    };
    let mut run = StageRunState {
        new_checkpoints: Vec::new(),
        new_holds: Vec::new(),
        item_reports: Vec::with_capacity(candidates.len()),
        promotions: Vec::new(),
        hard_blocked_count: 0,
        held_count: 0,
        skipped_count: 0,
        total_cost_usd: 0.0,
        staged_files_dir,
    };
    for (loc, file) in candidates {
        process_candidate_note(&cfg, &mut run, (loc, file));
    }
    run
}

fn build_intake_providers(args: &IntakeArgs, policy: &GardenerPolicy) -> IntakeProviders {
    if args.mode == ExecutionMode::PureFsm {
        return IntakeProviders {
            local: None,
            cloud: None,
            judge: None,
            judge_secondary: None,
        };
    }
    resolve_intake_providers(
        policy,
        args.local_endpoint.as_deref(),
        args.cloud_endpoint.as_deref(),
        (
            args.api_key_file.as_deref(),
            args.mode == ExecutionMode::FsmJudgeLlm,
        ),
    )
}

fn prevalidate_stage_logs(stage_root: &Path, resume: bool) -> BTreeMap<String, GardenerCheckpoint> {
    let checkpoints =
        load_checkpoint_map(&stage_root.join("checkpoint.jsonl")).unwrap_or_else(|e| {
            eprintln!("error loading checkpoint.jsonl: {e}");
            std::process::exit(1);
        });
    if let Err(e) = load_checkpoint_map(&stage_root.join("hold.jsonl")) {
        eprintln!("error loading hold.jsonl: {e}");
        std::process::exit(1);
    }
    if resume { checkpoints } else { BTreeMap::new() }
}

fn load_suppressed_notes(store: &FsWorkspaceStore) -> BTreeMap<String, Option<String>> {
    let review_decisions =
        tb_app::WorkspaceStore::load_review_decisions(store).unwrap_or_else(|e| {
            eprintln!("error loading review decisions: {e}");
            std::process::exit(1);
        });
    build_suppressed_note_map(&review_decisions)
}

fn build_intake_dedup(
    snap: &VaultSnapshot,
    target_repo: &str,
    dir_filter: Option<&str>,
) -> MinHashDedupIndex {
    MinHashDedupIndex::build(
        snap.files
            .iter()
            .filter(|(loc, _)| loc.repo == target_repo && !path_matches_dir(&loc.path, dir_filter))
            .map(|(loc, file)| (loc.clone(), file.body())),
    )
}

struct FinalizeBatchCtx<'a> {
    args: &'a IntakeArgs,
    raw_dir: &'a str,
    effective_dry_run: bool,
    stage_root: &'a Path,
    canonical_ws: &'a Path,
    repo_root: &'a Path,
    git_context: Option<(PathBuf, String)>,
    target_repo: &'a str,
    store: &'a FsWorkspaceStore,
    snap: &'a VaultSnapshot,
    candidates: &'a [(Locator, &'a IndexedFile)],
    started: Instant,
}

fn preflight_live_apply(repo_root: &Path, canonical_ws: &Path) -> (PathBuf, String) {
    if let Err(err) = tb_journal::RunReceiptStore::for_workspace(canonical_ws).check_ready() {
        eprintln!("error pre-checking run receipt store: {err}");
        std::process::exit(1);
    }
    preflight_clean_git(repo_root)
}

fn finalize_intake_side_effects<'a>(
    ctx: &FinalizeBatchCtx<'a>,
    run: &StageRunState,
    commit_sha: Option<&str>,
) -> (Option<String>, Option<Vec<String>>, Option<String>) {
    let receipt_sha = commit_sha.map(|sha| {
        persist_intake_run_receipt(ctx.canonical_ws, ctx.target_repo, sha, &run.promotions)
            .unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            })
    });
    let findings = ctx.args.emit_findings.then(|| {
        emit_intake_findings(ctx.stage_root, ctx.target_repo, &run.item_reports).unwrap_or_else(
            |e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            },
        )
    });
    let ep_path = ctx.args.emit_episodes.as_deref().map(|path| {
        append_intake_episodes(path, ctx.target_repo, ctx.args.mode, &run.item_reports)
            .unwrap_or_else(|e| {
                eprintln!("error: {e}");
                std::process::exit(1);
            });
        path.display().to_string()
    });
    (receipt_sha, findings, ep_path)
}

fn finalize_intake_batch(ctx: FinalizeBatchCtx<'_>, run: &mut StageRunState) {
    downgrade_destination_collisions(run, ctx.args.mode, ctx.candidates);
    if let Err(err) =
        merge_and_write_stage_logs(ctx.stage_root, &run.new_checkpoints, &run.new_holds)
    {
        eprintln!("error writing stage logs: {err}");
        std::process::exit(1);
    }

    let moc_updates = plan_moc_updates(ctx.snap, ctx.target_repo, &run.promotions);
    let (rollback_tag, commit_sha, applied) =
        if !ctx.effective_dry_run && !run.promotions.is_empty() {
            let (git_toplevel, member_prefix) = ctx
                .git_context
                .as_ref()
                .expect("git context validated upfront");
            let (tag, commit) = rehearse_and_apply_promotions(&RehearsalApplyContext {
                canonical_ws: ctx.canonical_ws,
                repo_root: ctx.repo_root,
                git_toplevel: git_toplevel.as_path(),
                member_prefix: member_prefix.as_str(),
                target_repo: ctx.target_repo,
                store: ctx.store,
                snap: ctx.snap,
                promotions: &run.promotions,
                moc_updates: &moc_updates,
            })
            .unwrap_or_else(|err| {
                eprintln!("error: {err}");
                std::process::exit(1);
            });
            (Some(tag), Some(commit), true)
        } else {
            (None, None, false)
        };
    let (run_receipt_sha256, findings_written, episodes_path) =
        finalize_intake_side_effects(&ctx, run, commit_sha.as_deref());

    emit_intake_report(&IntakeReportInput {
        as_json: ctx.args.as_json,
        mode: ctx.args.mode,
        canonical_ws: ctx.canonical_ws,
        target_repo: ctx.target_repo,
        raw_dir: ctx.raw_dir,
        effective_dry_run: ctx.effective_dry_run,
        applied,
        stage_root: ctx.stage_root,
        rollback_tag: rollback_tag.as_deref(),
        commit_sha: commit_sha.as_deref(),
        run_receipt_sha256: run_receipt_sha256.as_deref(),
        findings_written: findings_written.as_deref(),
        episodes_path: episodes_path.as_deref(),
        total_candidates: ctx.candidates.len(),
        run,
        moc_updates_count: moc_updates.len(),
        elapsed_ms: ctx.started.elapsed().as_secs_f64() * 1000.0,
    });
}

fn build_suppressed_note_map(decisions: &[ReviewDecision]) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    for d in decisions {
        if !(d.target_kind.eq_ignore_ascii_case("note")
            || d.target_kind.eq_ignore_ascii_case("garden"))
        {
            continue;
        }
        let suppress = d.decision.eq_ignore_ascii_case("dismiss")
            || d.decision.eq_ignore_ascii_case("defer")
            || d.decision.eq_ignore_ascii_case("keep_separate");
        if suppress {
            out.insert(
                d.id.clone(),
                d.evidence_fingerprint
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase()),
            );
        } else {
            out.remove(&d.id);
        }
    }
    out
}

fn matches_fingerprint_prefix(opt_fp: Option<&String>, note_hash: &str) -> bool {
    let Some(fp) = opt_fp else {
        return true;
    };
    let valid_len = matches!(fp.len(), 16 | 64) && fp.bytes().all(|b| b.is_ascii_hexdigit());
    valid_len
        && note_hash
            .get(..fp.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(fp))
}

fn is_suppressed_by_r12(
    suppressed: &BTreeMap<String, Option<String>>,
    loc: &Locator,
    note_hash: &str,
) -> bool {
    let qualified = format!("{}::{}", loc.repo, loc.path);
    [&qualified, &loc.path]
        .into_iter()
        .find_map(|key| suppressed.get(key))
        .is_some_and(|opt_fp| matches_fingerprint_prefix(opt_fp.as_ref(), note_hash))
}

fn blank_manifest(mode: ExecutionMode, comparison: &str) -> RunManifest {
    RunManifest {
        mode,
        model_id: None,
        secondary_model_id: None,
        rubric_id: None,
        threshold: None,
        comparison: Some(comparison.to_owned()),
        confidence: None,
        bypassed_callback: false,
        cost_usd: 0.0,
    }
}

fn downgrade_destination_collisions(
    run: &mut StageRunState,
    mode: ExecutionMode,
    candidates: &[(Locator, &IndexedFile)],
) {
    let owned = std::mem::take(&mut run.promotions);
    let (unique, collided) = partition_destination_collisions(owned);
    run.promotions = unique;
    if collided.is_empty() {
        return;
    }
    let hash_by_path: BTreeMap<&str, String> = candidates
        .iter()
        .map(|(l, f)| (l.path.as_str(), f.sha256.to_hex()))
        .collect();
    for c in collided {
        let reason = format!("duplicate_promotion_destination:{}", c.dst_loc.path);
        run.held_count += 1;
        let hold_state = GardenerState::Hold {
            reasons: vec![reason.clone()],
        };
        let note_hash = hash_by_path
            .get(c.src_loc.path.as_str())
            .cloned()
            .unwrap_or_default();
        let cp = GardenerCheckpoint::new(&c.src_loc.path, note_hash, hold_state)
            .with_manifest(blank_manifest(mode, "destination_collision"));
        run.new_holds.push(cp.clone());
        run.new_checkpoints.push(cp);
        if let Some(rep) = run
            .item_reports
            .iter_mut()
            .find(|r| r.src_path == c.src_loc.path)
        {
            rep.phase = "hold".to_owned();
            rep.dst_path = None;
            rep.staged_path = None;
            rep.reasons = vec![reason];
        }
    }
}

fn resolve_target_repo_or_exit(snap: &VaultSnapshot, explicit: Option<&str>) -> String {
    match explicit {
        Some(r) => {
            let Some(meta) = snap.members.get(r) else {
                eprintln!("error: unknown --repo '{r}' in workspace");
                std::process::exit(2);
            };
            if meta.role.eq_ignore_ascii_case("dependency") {
                eprintln!("error: refusing to garden read-only dependency repo '{r}'");
                std::process::exit(2);
            }
            r.to_owned()
        }
        None => tb_app::ingest::resolve_default_writable_repo(snap).unwrap_or_else(|err| {
            eprintln!("error: {err}");
            std::process::exit(2);
        }),
    }
}

fn preflight_clean_git(repo_root: &Path) -> (PathBuf, String) {
    let (git_toplevel, member_prefix) =
        resolve_git_toplevel_and_prefix(repo_root).unwrap_or_else(|err| {
            eprintln!("error: {err}");
            std::process::exit(1);
        });
    if let Err(err) = check_git_clean_excluding_stage(&git_toplevel, &member_prefix) {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
    (git_toplevel, member_prefix)
}

fn select_candidates<'a>(
    snap: &'a VaultSnapshot,
    target_repo: &str,
    dir_filter: Option<&str>,
    limit: Option<usize>,
) -> Vec<(Locator, &'a IndexedFile)> {
    let mut candidates = Vec::new();
    for (loc, file) in &snap.files {
        if loc.repo != target_repo || !path_matches_dir(&loc.path, dir_filter) {
            continue;
        }
        candidates.push((loc.clone(), file.as_ref()));
        if limit.is_some_and(|lim| candidates.len() >= lim) {
            break;
        }
    }
    candidates
}

struct PreparedCandidate<'a> {
    note_hash: String,
    route: DlpRoute,
    payload_owned: ClassifiedNote,
    active_provider: Option<&'a ResolvedProvider>,
    dup_hint: Option<String>,
}

fn process_candidate_note(
    cfg: &IntakeConfig<'_>,
    run: &mut StageRunState,
    (loc, file): (&Locator, &IndexedFile),
) {
    let Some(prep) = precheck_candidate_eligibility(cfg, run, loc, file) else {
        return;
    };
    let payload_ref = match &prep.payload_owned {
        ClassifiedNote::LocalOnly(p) => EgressPayloadRef::Local(p),
        ClassifiedNote::CloudEligible(p) => EgressPayloadRef::Cloud(p),
        ClassifiedNote::HardBlocked { .. } => unreachable!(),
    };
    let fsm_out = run_note_with_mode(
        &NoteRunCtx {
            mode: cfg.mode,
            policy: cfg.policy,
            engine: cfg.engine,
            providers: cfg.providers,
            clients: cfg.clients,
            active_provider: prep.active_provider,
            superseded_map: cfg.superseded_map,
            loc,
            file,
            payload_ref: &payload_ref,
            dup_hint: prep.dup_hint.as_deref(),
        },
        prep.route,
    );
    let state = fsm_out.state.clone();
    let cp = GardenerCheckpoint::new(&loc.path, &prep.note_hash, state.clone())
        .with_manifest(fsm_out.manifest.clone());
    run.new_checkpoints.push(cp);
    record_terminal_outcome(cfg, run, (loc, file), (state, fsm_out));
}

fn precheck_candidate_eligibility<'a>(
    cfg: &IntakeConfig<'a>,
    run: &mut StageRunState,
    loc: &Locator,
    file: &IndexedFile,
) -> Option<PreparedCandidate<'a>> {
    let note_hash = file.sha256.to_hex();
    let (route, payload_owned) = check_resume_r12_dlp(cfg, run, (loc, file, &note_hash))?;
    if let Err(reason) = check_note_substance(&file.raw_text) {
        record_hold(run, (cfg.mode, route), (loc, &note_hash), reason);
        return None;
    }
    check_prefilter_and_provider(cfg, run, (loc, file, &note_hash), (route, payload_owned))
}

fn check_resume_r12_dlp(
    cfg: &IntakeConfig<'_>,
    run: &mut StageRunState,
    (loc, file, note_hash): (&Locator, &IndexedFile, &str),
) -> Option<(DlpRoute, ClassifiedNote)> {
    if cfg.resume
        && can_skip_on_resume(
            cfg.prior_checkpoints.get(&loc.path),
            note_hash,
            cfg.retry_held,
        )
    {
        run.skipped_count += 1;
        run.item_reports.push(IntakeItemReport {
            src_path: loc.path.clone(),
            dst_path: None,
            route: DlpRoute::CloudEligible,
            phase: "resumed_skip".to_owned(),
            reasons: vec!["checkpoint_already_processed".to_owned()],
            usage_tokens: 0,
            cost_usd: 0.0,
            staged_path: None,
        });
        return None;
    }
    if is_suppressed_by_r12(cfg.suppressed_notes, loc, note_hash) {
        record_non_promote(
            run,
            NonPromoteEntry {
                loc,
                note_hash,
                route: DlpRoute::CloudEligible,
                state: GardenerState::Skipped,
                reasons: vec!["suppressed_by_review_decision".to_owned()],
                manifest: blank_manifest(cfg.mode, "suppressed_by_review_decision"),
                push_hold: false,
            },
        );
        return None;
    }
    classify_or_hard_block(cfg, run, (loc, file, note_hash))
}

fn classify_or_hard_block(
    cfg: &IntakeConfig<'_>,
    run: &mut StageRunState,
    (loc, file, note_hash): (&Locator, &IndexedFile, &str),
) -> Option<(DlpRoute, ClassifiedNote)> {
    let classified = cfg.engine.classify(&loc.path, &file.raw_text);
    let route = classified.route();
    let dlp_state = GardenerFsm::step(
        GardenerState::Queued,
        GardenerEvent::DlpClassified(route),
        &cfg.policy.fsm,
    )
    .unwrap_or_else(|e| {
        eprintln!("internal FSM error: {e}");
        std::process::exit(1);
    })
    .0;
    if let ClassifiedNote::HardBlocked { reasons, .. } = classified {
        record_non_promote(
            run,
            NonPromoteEntry {
                loc,
                note_hash,
                route: DlpRoute::HardBlocked,
                state: dlp_state,
                reasons: reasons.into_iter().map(|m| m.rule_id).collect(),
                manifest: blank_manifest(cfg.mode, "hard_blocked"),
                push_hold: false,
            },
        );
        return None;
    }
    Some((route, classified))
}

fn is_missing_non_pure_provider(
    mode: ExecutionMode,
    active_provider: Option<&ResolvedProvider>,
    judge: Option<&ResolvedProvider>,
) -> bool {
    mode != ExecutionMode::PureFsm && active_provider.is_none() && judge.is_none()
}

fn check_prefilter_and_provider<'a>(
    cfg: &IntakeConfig<'a>,
    run: &mut StageRunState,
    (loc, file, note_hash): (&Locator, &IndexedFile, &str),
    (route, payload_owned): (DlpRoute, ClassifiedNote),
) -> Option<PreparedCandidate<'a>> {
    let dup_match = cfg.dedup_index.query(file.body(), 0.85, Some(loc), 1);
    let dup_hint = dup_match.first().map(|m| {
        format!(
            "[NEAR_DUPLICATE_PREFILTER: candidate={} jaccard={:.2}]",
            m.locator.path, m.jaccard
        )
    });
    if cfg.mode == ExecutionMode::PureFsm
        && let Some(m) = dup_match.first()
    {
        let reason = format!("near_duplicate_prefilter:{}", m.locator.path);
        record_hold(run, (cfg.mode, route), (loc, note_hash), &reason);
        return None;
    }
    let active_provider = select_active_provider(route, cfg.providers);
    if is_missing_non_pure_provider(cfg.mode, active_provider, cfg.providers.judge.as_ref()) {
        let reason = if route == DlpRoute::LocalOnly {
            "no_local_provider"
        } else {
            "no_provider_configured"
        };
        record_hold(run, (cfg.mode, route), (loc, note_hash), reason);
        return None;
    }
    Some(PreparedCandidate {
        note_hash: note_hash.to_owned(),
        route,
        payload_owned,
        active_provider,
        dup_hint,
    })
}

fn select_active_provider(
    route: DlpRoute,
    providers: &IntakeProviders,
) -> Option<&ResolvedProvider> {
    match route {
        DlpRoute::LocalOnly => providers.local.as_ref(),
        DlpRoute::CloudEligible => providers.cloud.as_ref().or(providers.local.as_ref()),
        DlpRoute::HardBlocked => unreachable!(),
    }
}

struct NonPromoteEntry<'a> {
    loc: &'a Locator,
    note_hash: &'a str,
    route: DlpRoute,
    state: GardenerState,
    reasons: Vec<String>,
    manifest: RunManifest,
    push_hold: bool,
}

fn record_hold(
    run: &mut StageRunState,
    (mode, route): (ExecutionMode, DlpRoute),
    (loc, note_hash): (&Locator, &str),
    reason: &str,
) {
    record_non_promote(
        run,
        NonPromoteEntry {
            loc,
            note_hash,
            route,
            state: GardenerState::Hold {
                reasons: vec![reason.to_owned()],
            },
            reasons: vec![reason.to_owned()],
            manifest: blank_manifest(mode, reason),
            push_hold: true,
        },
    );
}

fn record_non_promote(run: &mut StageRunState, entry: NonPromoteEntry<'_>) {
    match &entry.state {
        GardenerState::HardBlocked => run.hard_blocked_count += 1,
        GardenerState::Hold { .. } => run.held_count += 1,
        _ => run.skipped_count += 1,
    }
    let phase = entry.state.label().to_owned();
    let cp = GardenerCheckpoint::new(&entry.loc.path, entry.note_hash, entry.state)
        .with_manifest(entry.manifest);
    if entry.push_hold {
        run.new_holds.push(cp.clone());
    }
    run.new_checkpoints.push(cp);
    run.item_reports.push(IntakeItemReport {
        src_path: entry.loc.path.clone(),
        dst_path: None,
        route: entry.route,
        phase,
        reasons: entry.reasons,
        usage_tokens: 0,
        cost_usd: 0.0,
        staged_path: None,
    });
}

fn record_terminal_outcome(
    cfg: &IntakeConfig<'_>,
    run: &mut StageRunState,
    (loc, file): (&Locator, &IndexedFile),
    (state, fsm_out): (GardenerState, FsmRunOutput),
) {
    let route = state_route_or_default(&state);
    run.total_cost_usd += fsm_out.cost_usd;
    match state {
        GardenerState::ReadyForApply { progress } => {
            stage_ready_promotion(cfg, run, (loc, file), (progress.route, fsm_out));
        }
        GardenerState::Hold { reasons } => {
            run.held_count += 1;
            let cp = GardenerCheckpoint::new(
                &loc.path,
                file.sha256.to_hex(),
                GardenerState::Hold {
                    reasons: reasons.clone(),
                },
            )
            .with_manifest(fsm_out.manifest);
            run.new_holds.push(cp);
            run.item_reports.push(IntakeItemReport {
                src_path: loc.path.clone(),
                dst_path: None,
                route,
                phase: "hold".to_owned(),
                reasons,
                usage_tokens: fsm_out.spent_tokens,
                cost_usd: fsm_out.cost_usd,
                staged_path: None,
            });
        }
        GardenerState::Skipped | GardenerState::HardBlocked => {
            if matches!(state, GardenerState::Skipped) {
                run.skipped_count += 1;
            } else {
                run.hard_blocked_count += 1;
            }
            run.item_reports.push(IntakeItemReport {
                src_path: loc.path.clone(),
                dst_path: None,
                route,
                phase: state.label().to_owned(),
                reasons: Vec::new(),
                usage_tokens: fsm_out.spent_tokens,
                cost_usd: fsm_out.cost_usd,
                staged_path: None,
            });
        }
        _ => {}
    }
}

fn stage_ready_promotion(
    cfg: &IntakeConfig<'_>,
    run: &mut StageRunState,
    (loc, file): (&Locator, &IndexedFile),
    (route, fsm_out): (DlpRoute, FsmRunOutput),
) {
    let final_text = fsm_out
        .last_sanitized_text
        .or(fsm_out.last_staged_text)
        .unwrap_or_else(|| file.raw_text.to_string());
    let dst_path = build_promoted_dest_path(&loc.path, cfg.dir_filter, cfg.dest);
    let dst_loc = Locator::new(cfg.target_repo, &dst_path).unwrap_or_else(|err| {
        eprintln!("error: invalid promoted locator '{dst_path}': {err}");
        std::process::exit(1);
    });
    let staged_out = run.staged_files_dir.join(&dst_path);
    if let Err(err) = write_file_atomic_nofollow(&staged_out, final_text.as_bytes()) {
        eprintln!("error staging '{}': {err}", staged_out.display());
        std::process::exit(1);
    }
    let parsed_final = parse_document(final_text.as_bytes()).ok();
    let fm = parsed_final.as_ref().and_then(|d| d.frontmatter.as_ref());
    let description = fm
        .and_then(|m| search_doc::frontmatter_str(m, &["description"]))
        .unwrap_or("")
        .to_owned();
    let topics = extract_topics_from_fm(fm);
    let stem = file_stem(&dst_loc.path).to_owned();
    run.promotions.push(PlannedPromotion {
        src_loc: loc.clone(),
        dst_loc,
        new_content: final_text,
        stem,
        description,
        topics,
    });
    run.item_reports.push(IntakeItemReport {
        src_path: loc.path.clone(),
        dst_path: Some(dst_path),
        route,
        phase: FinishKind::ReadyForApply.as_label().to_owned(),
        reasons: Vec::new(),
        usage_tokens: fsm_out.spent_tokens,
        cost_usd: fsm_out.cost_usd,
        staged_path: Some(staged_out.display().to_string()),
    });
}

fn state_route_or_default(state: &GardenerState) -> DlpRoute {
    match state {
        GardenerState::ReadyForApply { progress } => progress.route,
        GardenerState::HardBlocked => DlpRoute::HardBlocked,
        _ => DlpRoute::CloudEligible,
    }
}

fn build_promoted_dest_path(src_path: &str, src_prefix: Option<&str>, dest_dir: &str) -> String {
    let rel_tail = match src_prefix {
        Some(p) => src_path
            .strip_prefix(&format!("{p}/"))
            .or_else(|| src_path.strip_prefix(p))
            .unwrap_or(src_path)
            .trim_start_matches('/'),
        None => src_path.trim_start_matches('/'),
    };
    let clean_dest = dest_dir.trim().trim_matches('/');
    if clean_dest.is_empty() || rel_tail.starts_with(&format!("{clean_dest}/")) {
        rel_tail.to_owned()
    } else {
        format!("{clean_dest}/{rel_tail}")
    }
}

struct IntakeReportInput<'a> {
    as_json: bool,
    mode: ExecutionMode,
    canonical_ws: &'a Path,
    target_repo: &'a str,
    raw_dir: &'a str,
    effective_dry_run: bool,
    applied: bool,
    stage_root: &'a Path,
    rollback_tag: Option<&'a str>,
    commit_sha: Option<&'a str>,
    run_receipt_sha256: Option<&'a str>,
    findings_written: Option<&'a [String]>,
    episodes_path: Option<&'a str>,
    total_candidates: usize,
    run: &'a StageRunState,
    moc_updates_count: usize,
    elapsed_ms: f64,
}

fn insert_intake_optional_fields(payload: &mut Value, input: &IntakeReportInput<'_>) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    if let Some(sha) = input.run_receipt_sha256 {
        obj.insert("run_receipt_sha256".into(), json!(sha));
    }
    if let Some(findings) = input.findings_written {
        obj.insert("findings_written".into(), Value::from(findings.to_vec()));
    }
    if let Some(ep) = input.episodes_path {
        obj.insert("episodes_path".into(), json!(ep));
    }
}

fn emit_intake_report(input: &IntakeReportInput<'_>) {
    if input.as_json {
        let mut payload = json!({
            "schema_version": "2brain.garden-intake/v1",
            "mode": input.mode.as_label(),
            "workspace": input.canonical_ws.display().to_string(),
            "repo": input.target_repo,
            "dir": input.raw_dir,
            "dry_run": input.effective_dry_run,
            "applied": input.applied,
            "stage_dir": input.stage_root.display().to_string(),
            "rollback_tag": input.rollback_tag,
            "commit": input.commit_sha,
            "total": input.total_candidates,
            "promoted": input.run.promotions.len(),
            "held": input.run.held_count,
            "skipped": input.run.skipped_count,
            "hard_blocked": input.run.hard_blocked_count,
            "moc_updates": input.moc_updates_count,
            "cost_usd": input.run.total_cost_usd,
            "items": input.run.item_reports,
            "elapsed_ms": input.elapsed_ms,
        });
        insert_intake_optional_fields(&mut payload, input);
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }
    println!(
        "2brain garden intake ({}, mode={}) repo={} total={} promoted={} held={} skipped={} hard_blocked={} moc_updates={} cost=${:.5} ({:.1} ms)",
        if input.effective_dry_run {
            "dry-run"
        } else {
            "applied"
        },
        input.mode.as_label(),
        input.target_repo,
        input.total_candidates,
        input.run.promotions.len(),
        input.run.held_count,
        input.run.skipped_count,
        input.run.hard_blocked_count,
        input.moc_updates_count,
        input.run.total_cost_usd,
        input.elapsed_ms,
    );
    if let Some(tag) = input.rollback_tag {
        println!("  rollback_tag {tag}");
    }
    if let Some(sha) = input.commit_sha {
        println!("  commit       {sha}");
    }
}
