//! `2brain garden intake` pipeline: DLP -> GardenerFsm -> Stage C judge -> staging/rehearsal -> atomic promote.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use serde_json::{Value, json};
use tb_app::{IndexedFile, VaultSnapshot, search_doc};
use tb_contracts::Locator;
use tb_gardener::{
    ClassifiedNote, DlpEngine, DlpRoute, FinishKind, GardenerCheckpoint, GardenerEffect,
    GardenerEvent, GardenerFsm, GardenerPolicy, GardenerState, JudgeVerdict, Usage,
    normalize_expected_score, preserve_related_bullets, remap_superseded_mocs, render_meta_prompt,
    sanitize_frontmatter,
};
use tb_llm::{AnthropicClient, HttpClient, OpenAiClient, extract_json_object};
use tb_syntax::parse_document;

use super::moc::{collect_superseded_moc_map, extract_topics_from_fm, plan_moc_updates};

use super::providers::{
    EgressPayloadRef, IntakeProviders, ProviderClients, ResolvedProvider, build_stage_c_questions,
    call_decisions, call_generation, resolve_intake_providers,
};
use super::rehearsal::{
    PlannedPromotion, RehearsalApplyContext, check_git_clean_excluding_stage,
    rehearse_and_apply_promotions, resolve_git_toplevel_and_prefix,
};
use super::{
    FinishKindLabel, compile_dlp_or_exit, file_stem, load_gardener_policy_or_exit,
    load_snapshot_or_exit, normalize_dir_filter, path_matches_dir,
};
use crate::cmd_analytics::reject_empty_repo_flag;
use crate::enrich::write_file_atomic_nofollow;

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
    pub(super) apply: bool,
    pub(super) dry_run: bool,
    pub(super) as_json: bool,
}

#[derive(Serialize)]
struct IntakeItemReport {
    src_path: String,
    dst_path: Option<String>,
    route: DlpRoute,
    phase: String,
    reasons: Vec<String>,
    usage_tokens: u64,
    staged_path: Option<String>,
}

struct StageRunState<'a> {
    checkpoint_lines: String,
    hold_lines: String,
    item_reports: Vec<IntakeItemReport>,
    promotions: Vec<PlannedPromotion>,
    hard_blocked_count: usize,
    held_count: usize,
    skipped_count: usize,
    staged_files_dir: &'a Path,
}

struct IntakeConfig<'a> {
    policy: &'a GardenerPolicy,
    engine: &'a DlpEngine,
    providers: &'a IntakeProviders,
    clients: &'a ProviderClients<'a>,
    superseded_map: &'a BTreeMap<String, String>,
    target_repo: &'a str,
    dir_filter: Option<&'a str>,
    dest: &'a str,
}

pub(super) fn run_intake(args: IntakeArgs) {
    let started = Instant::now();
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
    let policy = load_gardener_policy_or_exit(args.policy.as_deref());
    let engine = compile_dlp_or_exit(&policy);
    let providers = resolve_intake_providers(
        &policy,
        args.local_endpoint.as_deref(),
        args.cloud_endpoint.as_deref(),
        args.api_key_file.as_deref(),
    );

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

    let effective_dry_run = !args.apply || args.dry_run;
    let git_context = if effective_dry_run {
        None
    } else {
        Some(preflight_clean_git(&repo_root))
    };

    let stage_root = args
        .stage_dir
        .unwrap_or_else(|| canonical_ws.join(".2brain").join("gardener-stage"));
    let staged_files_dir = stage_root.join("staged");
    let superseded_map = collect_superseded_moc_map(&snap, &target_repo);
    let candidates = select_candidates(&snap, &target_repo, dir_filter.as_deref(), args.limit);

    let http_client = HttpClient::new().unwrap_or_else(|e| {
        eprintln!("error initializing HTTP client: {e}");
        std::process::exit(1);
    });
    let openai = OpenAiClient::new(http_client.clone());
    let anthropic = AnthropicClient::new(http_client);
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
        rt: &rt,
    };
    let cfg = IntakeConfig {
        policy: &policy,
        engine: &engine,
        providers: &providers,
        clients: &clients,
        superseded_map: &superseded_map,
        target_repo: &target_repo,
        dir_filter: dir_filter.as_deref(),
        dest: &args.dest,
    };

    let mut run = StageRunState {
        checkpoint_lines: String::new(),
        hold_lines: String::new(),
        item_reports: Vec::with_capacity(candidates.len()),
        promotions: Vec::new(),
        hard_blocked_count: 0,
        held_count: 0,
        skipped_count: 0,
        staged_files_dir: &staged_files_dir,
    };
    for (loc, file) in &candidates {
        process_candidate_note(&cfg, &mut run, (loc, file));
    }
    write_stage_logs(&stage_root, &run);

    let moc_updates = plan_moc_updates(&snap, &target_repo, &run.promotions);
    let (rollback_tag, commit_sha, applied) = if !effective_dry_run && !run.promotions.is_empty() {
        let (git_toplevel, member_prefix) = git_context.expect("git context validated upfront");
        let (tag, commit) = rehearse_and_apply_promotions(&RehearsalApplyContext {
            canonical_ws: &canonical_ws,
            repo_root: &repo_root,
            git_toplevel: &git_toplevel,
            member_prefix: &member_prefix,
            target_repo: &target_repo,
            store: &store,
            snap: &snap,
            promotions: &run.promotions,
            moc_updates: &moc_updates,
        });
        (Some(tag), Some(commit), true)
    } else {
        (None, None, false)
    };

    emit_intake_report(&IntakeReportInput {
        as_json: args.as_json,
        canonical_ws: &canonical_ws,
        target_repo: &target_repo,
        raw_dir,
        effective_dry_run,
        applied,
        stage_root: &stage_root,
        rollback_tag: rollback_tag.as_deref(),
        commit_sha: commit_sha.as_deref(),
        total_candidates: candidates.len(),
        run: &run,
        moc_updates_count: moc_updates.len(),
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    });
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

fn process_candidate_note(
    cfg: &IntakeConfig<'_>,
    run: &mut StageRunState<'_>,
    (loc, file): (&Locator, &IndexedFile),
) {
    let classified = cfg.engine.classify(&loc.path, &file.raw_text);
    let route = classified.route();
    let note_hash = file.sha256.to_hex();
    let mut state = GardenerFsm::step(
        GardenerState::Queued,
        GardenerEvent::DlpClassified(route),
        &cfg.policy.fsm,
    )
    .unwrap_or_else(|e| {
        eprintln!("internal FSM error: {e}");
        std::process::exit(1);
    })
    .0;

    let payload_owned = match classified {
        ClassifiedNote::HardBlocked { reasons, .. } => {
            record_hard_blocked(run, (loc, &note_hash), state, reasons);
            return;
        }
        other => other,
    };
    let Some(active_provider) = select_active_provider(route, cfg.providers) else {
        let reason = if route == DlpRoute::LocalOnly {
            "no_local_provider"
        } else {
            "no_provider_configured"
        };
        record_unconfigured_hold(run, (loc, &note_hash), route, reason);
        return;
    };

    let (s0, mut effects) = GardenerFsm::step(state, GardenerEvent::Begin, &cfg.policy.fsm)
        .unwrap_or_else(|e| {
            eprintln!("internal FSM begin error: {e}");
            std::process::exit(1);
        });
    state = s0;
    let payload_ref = match &payload_owned {
        ClassifiedNote::LocalOnly(p) => EgressPayloadRef::Local(p),
        ClassifiedNote::CloudEligible(p) => EgressPayloadRef::Cloud(p),
        ClassifiedNote::HardBlocked { .. } => unreachable!(),
    };

    let fsm_out = drive_note_fsm(
        &NoteRunCtx {
            cfg,
            active_provider,
            loc,
            file,
            payload_ref: &payload_ref,
        },
        (state, &mut effects),
    );
    state = fsm_out.state.clone();
    append_checkpoint_line(&mut run.checkpoint_lines, loc, &note_hash, &state);
    record_terminal_outcome(cfg, run, (loc, file), (state, fsm_out));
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

struct FsmRunOutput {
    state: GardenerState,
    last_staged_text: Option<String>,
    last_sanitized_text: Option<String>,
    spent_tokens: u64,
}

struct NoteRunCtx<'a> {
    cfg: &'a IntakeConfig<'a>,
    active_provider: &'a ResolvedProvider,
    loc: &'a Locator,
    file: &'a IndexedFile,
    payload_ref: &'a EgressPayloadRef<'a>,
}

fn drive_note_fsm(
    ctx: &NoteRunCtx<'_>,
    start: (GardenerState, &mut Vec<GardenerEffect>),
) -> FsmRunOutput {
    let (mut state, effects) = start;
    let mut last_staged_text = None;
    let mut last_sanitized_text = None;
    let mut spent_tokens = 0u64;

    while !state.is_terminal() {
        spent_tokens = spent_tokens.max(state_tokens(&state));
        let Some(effect) = effects.pop() else {
            break;
        };
        let event = match effect {
            GardenerEffect::Finished(_) => break,
            GardenerEffect::RequestDecision { questions, .. } => execute_decision_effect(
                ctx.cfg.clients,
                ctx.active_provider,
                ctx.payload_ref,
                &questions,
            ),
            GardenerEffect::RequestGeneration { stage, .. } => {
                execute_generation_effect(ctx, &stage, &mut last_staged_text)
            }
            GardenerEffect::RequestJudge { stage, route } => execute_judge_effect(
                ctx,
                &stage,
                route,
                (
                    last_staged_text.as_deref().unwrap_or(""),
                    &mut last_sanitized_text,
                ),
            ),
        };
        let (ns, ne) = GardenerFsm::step(state, event, &ctx.cfg.policy.fsm).unwrap_or_else(|e| {
            eprintln!("internal FSM step error: {e}");
            std::process::exit(1);
        });
        state = ns;
        *effects = ne;
    }
    FsmRunOutput {
        state,
        last_staged_text,
        last_sanitized_text,
        spent_tokens,
    }
}

fn state_tokens(state: &GardenerState) -> u64 {
    match state {
        GardenerState::AwaitingDecision { progress, .. }
        | GardenerState::AwaitingGeneration { progress, .. }
        | GardenerState::AwaitingJudge { progress, .. }
        | GardenerState::ReadyForApply { progress } => progress.spent.tokens,
        _ => 0,
    }
}

fn execute_decision_effect(
    clients: &ProviderClients<'_>,
    provider: &ResolvedProvider,
    payload_ref: &EgressPayloadRef<'_>,
    questions: &[tb_gardener::DecisionQuestion],
) -> GardenerEvent {
    if provider.kind.eq_ignore_ascii_case("anthropic") {
        return GardenerEvent::ProviderFailed {
            reason: "decisions_unsupported_on_anthropic".to_owned(),
        };
    }
    let port_qs: Vec<tb_app::llm_port::DecisionQuestion> = questions
        .iter()
        .map(|q| tb_app::llm_port::DecisionQuestion::Score {
            name: q.key.clone(),
            instructions: q.prompt.clone(),
            levels: (0..q.levels)
                .map(|i| tb_app::llm_port::ScoreLevel {
                    label: format!("level_{i}"),
                    description: format!("Ordinal level {i} of {}", q.levels),
                })
                .collect(),
        })
        .collect();
    let input = format!(
        "Path: {}\n\n{}{}",
        payload_ref.path(),
        payload_ref.frontmatter_raw(),
        payload_ref.body()
    );
    match clients.rt.block_on(call_decisions(
        clients.openai,
        provider,
        payload_ref,
        (input, port_qs),
    )) {
        Ok(outcome) => {
            let answers = outcome
                .scores
                .into_iter()
                .map(|s| (s.name, s.score))
                .collect();
            GardenerEvent::DecisionAnswered {
                answers,
                usage: Usage {
                    tokens: outcome.usage.total_tokens,
                    cost_usd: 0.0,
                },
            }
        }
        Err(err) => GardenerEvent::ProviderFailed {
            reason: err.to_string(),
        },
    }
}

fn execute_generation_effect(
    ctx: &NoteRunCtx<'_>,
    stage: &str,
    last_staged_text: &mut Option<String>,
) -> GardenerEvent {
    let spec = ctx.cfg.policy.fsm.stage(stage).unwrap_or_else(|e| {
        eprintln!("unknown stage '{stage}': {e}");
        std::process::exit(1);
    });
    let vars = BTreeMap::from([
        ("path".to_owned(), ctx.payload_ref.path().to_owned()),
        (
            "frontmatter".to_owned(),
            ctx.payload_ref.frontmatter_raw().to_owned(),
        ),
        ("body".to_owned(), ctx.payload_ref.body().to_owned()),
        (
            "note_hash".to_owned(),
            ctx.payload_ref.note_hash().to_owned(),
        ),
        (
            "title".to_owned(),
            file_stem(ctx.payload_ref.path()).to_owned(),
        ),
    ]);
    let prompt = match render_meta_prompt(&spec.prompt_template, &vars) {
        Ok(p) => p,
        Err(err) => {
            return GardenerEvent::ProviderFailed {
                reason: format!("prompt_render_failed: {err}"),
            };
        }
    };
    match ctx.cfg.clients.rt.block_on(call_generation(
        ctx.cfg.clients,
        ctx.active_provider,
        ctx.payload_ref,
        prompt,
    )) {
        Ok(resp) => {
            *last_staged_text = Some(resp.text);
            GardenerEvent::Generated {
                usage: Usage {
                    tokens: resp.usage.total_tokens,
                    cost_usd: 0.0,
                },
            }
        }
        Err(err) => GardenerEvent::ProviderFailed {
            reason: err.to_string(),
        },
    }
}

fn execute_judge_effect(
    ctx: &NoteRunCtx<'_>,
    stage: &str,
    route: DlpRoute,
    (candidate_raw, last_sanitized_text): (&str, &mut Option<String>),
) -> GardenerEvent {
    let spec = ctx.cfg.policy.fsm.stage(stage).unwrap_or_else(|e| {
        eprintln!("unknown stage '{stage}': {e}");
        std::process::exit(1);
    });
    let local_valid = apply_local_stage_c_sanitization(ctx, candidate_raw, last_sanitized_text);
    let verdict = JudgeVerdict {
        local_valid,
        ..JudgeVerdict::default()
    };
    let judge_qs = build_stage_c_questions(&spec.gate_expr);
    if judge_qs.is_empty() || !local_valid {
        return GardenerEvent::Judged {
            verdict,
            usage: Usage::default(),
        };
    }

    let judge_target = ctx
        .cfg
        .providers
        .judge
        .as_ref()
        .unwrap_or(ctx.active_provider);
    if route == DlpRoute::LocalOnly && !judge_target.endpoint.is_loopback() {
        return GardenerEvent::ProviderFailed {
            reason: "local_only_note_refused_cloud_judge".to_owned(),
        };
    }

    let redacted_staged = prepare_judge_candidate(
        ctx,
        candidate_raw,
        last_sanitized_text.as_deref(),
        judge_target.endpoint.is_loopback(),
    );
    let Some((safe_class, staged_input)) = reclassify_staged_for_judge(
        ctx.cfg.engine,
        &ctx.loc.path,
        &redacted_staged,
        judge_target,
    ) else {
        return GardenerEvent::ProviderFailed {
            reason: "staged_note_blocked_for_cloud_judge".to_owned(),
        };
    };
    let safe_ref = match &safe_class {
        ClassifiedNote::LocalOnly(p) => EgressPayloadRef::Local(p),
        ClassifiedNote::CloudEligible(p) => EgressPayloadRef::Cloud(p),
        ClassifiedNote::HardBlocked { .. } => unreachable!(),
    };

    if judge_target.kind.eq_ignore_ascii_case("anthropic") {
        evaluate_anthropic_judge(
            ctx.cfg.clients,
            judge_target,
            &safe_ref,
            (&staged_input, verdict),
        )
    } else {
        evaluate_openai_judge(
            ctx.cfg.clients,
            judge_target,
            &safe_ref,
            ((staged_input, judge_qs), verdict),
        )
    }
}

fn apply_local_stage_c_sanitization(
    ctx: &NoteRunCtx<'_>,
    candidate_raw: &str,
    last_sanitized_text: &mut Option<String>,
) -> bool {
    let sanitized = sanitize_frontmatter(candidate_raw, &ctx.file.raw_text).map(|s| {
        let (remapped, _) = remap_superseded_mocs(&s, ctx.cfg.superseded_map);
        let (with_rel, _) = preserve_related_bullets(&remapped, &ctx.file.raw_text);
        with_rel
    });
    match sanitized {
        Ok(s) => {
            *last_sanitized_text = Some(s);
            true
        }
        Err(_) => false,
    }
}

fn prepare_judge_candidate(
    ctx: &NoteRunCtx<'_>,
    candidate_raw: &str,
    local_sanitized: Option<&str>,
    is_loopback: bool,
) -> String {
    if is_loopback {
        return local_sanitized.unwrap_or(candidate_raw).to_owned();
    }
    let redacted_src = format!(
        "{}{}",
        ctx.payload_ref.frontmatter_raw(),
        ctx.payload_ref.body()
    );
    sanitize_frontmatter(candidate_raw, &redacted_src).map_or_else(
        |_| candidate_raw.to_owned(),
        |s| {
            let (remapped, _) = remap_superseded_mocs(&s, ctx.cfg.superseded_map);
            let (with_rel, _) = preserve_related_bullets(&remapped, &redacted_src);
            with_rel
        },
    )
}

fn reclassify_staged_for_judge(
    engine: &DlpEngine,
    path: &str,
    redacted_staged: &str,
    judge_target: &ResolvedProvider,
) -> Option<(ClassifiedNote, String)> {
    let rechecked = engine.classify(path, redacted_staged);
    let is_loopback = judge_target.endpoint.is_loopback();
    match rechecked {
        ClassifiedNote::HardBlocked { .. } => None,
        ClassifiedNote::LocalOnly(lp) if is_loopback => {
            let txt = format!("{}{}", lp.frontmatter_raw(), lp.body());
            Some((ClassifiedNote::LocalOnly(lp), txt))
        }
        ClassifiedNote::LocalOnly(_) => None,
        ClassifiedNote::CloudEligible(cp) => {
            let txt = format!("{}{}", cp.frontmatter_raw(), cp.body());
            Some((ClassifiedNote::CloudEligible(cp), txt))
        }
    }
}

fn evaluate_anthropic_judge(
    clients: &ProviderClients<'_>,
    judge_target: &ResolvedProvider,
    safe_ref: &EgressPayloadRef<'_>,
    (staged_input, mut verdict): (&str, JudgeVerdict),
) -> GardenerEvent {
    let prompt = format!(
        "Evaluate this staged note and respond with JSON {{\"predicates\": {{\"quality_ok\": 0.9}}, \"scores\": {{}}, \"choices\": {{}}}} (scores on 1..=5 scale):\n\n{staged_input}"
    );
    let resp = match clients
        .rt
        .block_on(call_generation(clients, judge_target, safe_ref, prompt))
    {
        Ok(r) => r,
        Err(err) => {
            return GardenerEvent::ProviderFailed {
                reason: err.to_string(),
            };
        }
    };
    let v = match extract_json_object(&resp.text) {
        Ok(val) => val,
        Err(err) => {
            return GardenerEvent::ProviderFailed {
                reason: format!("anthropic_judge_invalid_json: {err}"),
            };
        }
    };
    if !parse_anthropic_judge_sections(&v, &mut verdict) {
        return GardenerEvent::ProviderFailed {
            reason: "anthropic_judge_missing_sections".to_owned(),
        };
    }
    GardenerEvent::Judged {
        verdict,
        usage: Usage {
            tokens: resp.usage.total_tokens,
            cost_usd: 0.0,
        },
    }
}

fn parse_anthropic_judge_sections(v: &Value, verdict: &mut JudgeVerdict) -> bool {
    let preds = v.get("predicates").and_then(Value::as_object);
    let scores = v.get("scores").and_then(Value::as_object);
    let choices = v.get("choices").and_then(Value::as_object);
    if preds.is_none() && scores.is_none() && choices.is_none() {
        return false;
    }
    insert_judge_f64_map(preds, &mut verdict.predicates, false);
    insert_judge_f64_map(scores, &mut verdict.scores, true);
    if let Some(obj) = choices {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                verdict.choices.insert(k.clone(), s.to_owned());
            }
        }
    }
    true
}

fn insert_judge_f64_map(
    obj: Option<&serde_json::Map<String, Value>>,
    dest: &mut BTreeMap<String, f64>,
    require_finite: bool,
) {
    let Some(map) = obj else {
        return;
    };
    for (k, val) in map {
        if let Some(f) = val.as_f64()
            && (!require_finite || f.is_finite())
        {
            dest.insert(k.clone(), f);
        }
    }
}

fn evaluate_openai_judge(
    clients: &ProviderClients<'_>,
    judge_target: &ResolvedProvider,
    safe_ref: &EgressPayloadRef<'_>,
    (input_and_qs, mut verdict): (
        (String, Vec<tb_app::llm_port::DecisionQuestion>),
        JudgeVerdict,
    ),
) -> GardenerEvent {
    match clients.rt.block_on(call_decisions(
        clients.openai,
        judge_target,
        safe_ref,
        input_and_qs,
    )) {
        Ok(outcome) => {
            for p in outcome.predicates {
                verdict.predicates.insert(p.name, p.probability);
            }
            for s in outcome.scores {
                let score = normalize_expected_score(s.score, 5).unwrap_or(s.score);
                verdict.scores.insert(s.name, score);
            }
            for c in outcome.choices {
                verdict.choices.insert(c.name, c.choice);
            }
            GardenerEvent::Judged {
                verdict,
                usage: Usage {
                    tokens: outcome.usage.total_tokens,
                    cost_usd: 0.0,
                },
            }
        }
        Err(err) => GardenerEvent::ProviderFailed {
            reason: err.to_string(),
        },
    }
}

fn record_hard_blocked(
    run: &mut StageRunState<'_>,
    (loc, note_hash): (&Locator, &str),
    state: GardenerState,
    reasons: Vec<tb_gardener::DlpMatch>,
) {
    run.hard_blocked_count += 1;
    append_checkpoint_line(&mut run.checkpoint_lines, loc, note_hash, &state);
    run.item_reports.push(IntakeItemReport {
        src_path: loc.path.clone(),
        dst_path: None,
        route: DlpRoute::HardBlocked,
        phase: state.label().to_owned(),
        reasons: reasons.into_iter().map(|m| m.rule_id).collect(),
        usage_tokens: 0,
        staged_path: None,
    });
}

fn record_unconfigured_hold(
    run: &mut StageRunState<'_>,
    (loc, note_hash): (&Locator, &str),
    route: DlpRoute,
    reason: &str,
) {
    let hold_state = GardenerState::Hold {
        reasons: vec![reason.to_owned()],
    };
    run.held_count += 1;
    let cp = GardenerCheckpoint::new(&loc.path, note_hash, hold_state.clone());
    if let Ok(line) = cp.to_json() {
        run.checkpoint_lines.push_str(&line);
        run.checkpoint_lines.push('\n');
        run.hold_lines.push_str(&line);
        run.hold_lines.push('\n');
    }
    run.item_reports.push(IntakeItemReport {
        src_path: loc.path.clone(),
        dst_path: None,
        route,
        phase: hold_state.label().to_owned(),
        reasons: vec![reason.to_owned()],
        usage_tokens: 0,
        staged_path: None,
    });
}

fn append_checkpoint_line(buf: &mut String, loc: &Locator, note_hash: &str, state: &GardenerState) {
    let cp = GardenerCheckpoint::new(&loc.path, note_hash, state.clone());
    if let Ok(line) = cp.to_json() {
        buf.push_str(&line);
        buf.push('\n');
    }
}

fn record_terminal_outcome(
    cfg: &IntakeConfig<'_>,
    run: &mut StageRunState<'_>,
    (loc, file): (&Locator, &IndexedFile),
    (state, fsm_out): (GardenerState, FsmRunOutput),
) {
    let route = state_route_or_default(&state);
    match state {
        GardenerState::ReadyForApply { progress } => {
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
                route: progress.route,
                phase: FinishKind::ReadyForApply.as_label().to_owned(),
                reasons: Vec::new(),
                usage_tokens: progress.spent.tokens,
                staged_path: Some(staged_out.display().to_string()),
            });
        }
        GardenerState::Hold { reasons } => {
            run.held_count += 1;
            let cp = GardenerCheckpoint::new(
                &loc.path,
                file.sha256.to_hex(),
                GardenerState::Hold {
                    reasons: reasons.clone(),
                },
            );
            if let Ok(line) = cp.to_json() {
                run.hold_lines.push_str(&line);
                run.hold_lines.push('\n');
            }
            run.item_reports.push(IntakeItemReport {
                src_path: loc.path.clone(),
                dst_path: None,
                route,
                phase: "hold".to_owned(),
                reasons,
                usage_tokens: fsm_out.spent_tokens,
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
                staged_path: None,
            });
        }
        _ => {}
    }
}

fn state_route_or_default(state: &GardenerState) -> DlpRoute {
    match state {
        GardenerState::ReadyForApply { progress } => progress.route,
        GardenerState::HardBlocked => DlpRoute::HardBlocked,
        _ => DlpRoute::CloudEligible,
    }
}

fn write_stage_logs(stage_root: &Path, run: &StageRunState<'_>) {
    if let Err(err) = write_file_atomic_nofollow(
        &stage_root.join("checkpoint.jsonl"),
        run.checkpoint_lines.as_bytes(),
    ) {
        eprintln!("error writing checkpoint.jsonl: {err}");
        std::process::exit(1);
    }
    if let Err(err) =
        write_file_atomic_nofollow(&stage_root.join("hold.jsonl"), run.hold_lines.as_bytes())
    {
        eprintln!("error writing hold.jsonl: {err}");
        std::process::exit(1);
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
    canonical_ws: &'a Path,
    target_repo: &'a str,
    raw_dir: &'a str,
    effective_dry_run: bool,
    applied: bool,
    stage_root: &'a Path,
    rollback_tag: Option<&'a str>,
    commit_sha: Option<&'a str>,
    total_candidates: usize,
    run: &'a StageRunState<'a>,
    moc_updates_count: usize,
    elapsed_ms: f64,
}

fn emit_intake_report(input: &IntakeReportInput<'_>) {
    if input.as_json {
        let payload = json!({
            "schema_version": "2brain.garden-intake/v1",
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
            "items": input.run.item_reports,
            "elapsed_ms": input.elapsed_ms,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }
    println!(
        "2brain garden intake ({}) repo={} total={} promoted={} held={} skipped={} hard_blocked={} moc_updates={} ({:.1} ms)",
        if input.effective_dry_run {
            "dry-run"
        } else {
            "applied"
        },
        input.target_repo,
        input.total_candidates,
        input.run.promotions.len(),
        input.run.held_count,
        input.run.skipped_count,
        input.run.hard_blocked_count,
        input.moc_updates_count,
        input.elapsed_ms,
    );
    if let Some(tag) = input.rollback_tag {
        println!("  rollback_tag {tag}");
    }
    if let Some(sha) = input.commit_sha {
        println!("  commit       {sha}");
    }
}
