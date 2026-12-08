#![cfg(feature = "gardener")]
//! Feature-gated LLM enrichment CLI (`2brain enrich llm`, `2brain.enrich-llm/v1`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use tb_app::VaultSnapshot;
use tb_app::enrich::{
    ENRICH_CACHE_SCHEMA_VERSION, EnrichmentCache, EnrichmentOptions, EnrichmentRecord, PlanStatus,
    plan_enrichment_with_options,
};
use tb_cognition::{ExperimentEvaluation, ExperimentVerdict};
use tb_fs_git::FsWorkspaceStore;
use tb_gardener::{ClassifiedNote, DlpEngine};
use tb_llm::{
    AnthropicClient, CloudEndpoint, HttpClient, LoopbackEndpoint, OpenAiClient, RedactedSecret,
    extract_json_object, generation_request_cloud, generation_request_local,
};

use crate::enrich::{
    ApplyPlanParams, EvalSuiteParams, evaluate_enrich_suite, execute_apply_plan, load_cache,
    load_suite_or_exit, load_workspace_or_exit, resolve_exclude_prefixes_or_exit,
    save_cache_atomic, validate_repo_or_exit,
};
use crate::eval_common::EvalSuite;

const ENRICH_MAX_OUTPUT_TOKENS: u32 = 2048;

pub(crate) struct EnrichLlmArgs {
    pub(crate) workspace: PathBuf,
    pub(crate) cache: PathBuf,
    pub(crate) policy: Option<PathBuf>,
    pub(crate) provider: String,
    pub(crate) endpoint: Option<String>,
    pub(crate) api_key_file: Option<PathBuf>,
    pub(crate) model: String,
    pub(crate) prompt_version: String,
    pub(crate) repo: Option<String>,
    pub(crate) exclude_prefix: Vec<String>,
    pub(crate) include_templates: bool,
    pub(crate) keywords_only: bool,
    pub(crate) only_missing: bool,
    pub(crate) concurrency: usize,
    pub(crate) limit: Option<usize>,
    pub(crate) suite: Option<PathBuf>,
    pub(crate) top_k: usize,
    pub(crate) overwrite: bool,
    pub(crate) apply: bool,
    pub(crate) dry_run: bool,
    pub(crate) as_json: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LlmProviderKind {
    OpenAi,
    Anthropic,
    Loopback,
}

#[derive(Clone)]
enum LlmEndpointTarget {
    Cloud(CloudEndpoint),
    Loopback(LoopbackEndpoint),
}

impl LlmEndpointTarget {
    fn is_cloud(&self) -> bool {
        matches!(self, Self::Cloud(_))
    }
}

struct PendingJob {
    repo: String,
    path: String,
    note_hash: String,
    request: tb_app::llm_port::GenerationRequest,
}

struct ResolvedLlmConfig {
    provider_norm: String,
    provider_kind: LlmProviderKind,
    endpoint: LlmEndpointTarget,
    secret: Option<RedactedSecret>,
    dlp_engine: DlpEngine,
    exclude_prefixes: Vec<String>,
    parsed_suite: Option<EvalSuite>,
}

struct WorkerOutcome {
    generated: usize,
    failed: usize,
    tokens_used: u64,
    errors: Vec<String>,
}

struct ApplyOutcome {
    applied: bool,
    written: usize,
    g5_blocked: bool,
}

struct ReportContext<'a> {
    args: &'a EnrichLlmArgs,
    provider_norm: &'a str,
    total_notes: usize,
    cached_hits: usize,
    pending_misses: usize,
    skipped_excluded: usize,
    skipped_dlp: usize,
    cache_len: usize,
    workers: &'a WorkerOutcome,
    apply: &'a ApplyOutcome,
    evaluation: Option<&'a ExperimentEvaluation>,
    errors: &'a [String],
}

pub(crate) fn run_enrich_llm(args: EnrichLlmArgs) {
    let cfg = validate_and_resolve_llm_config(&args);
    let ws_path = resolve_workspace_path(&args);
    let (store, snap) = load_workspace_or_exit(&ws_path);
    validate_repo_or_exit(&snap, args.repo.as_deref());
    reject_readonly_apply_target(&args, &snap);

    let mut cache = load_cache(&args.cache).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(1);
    });
    let plan = plan_enrichment_with_options(
        &snap,
        &cache,
        &args.model,
        &args.prompt_version,
        args.only_missing,
        EnrichmentOptions {
            repo_filter: args.repo.as_deref(),
            exclude_prefixes: &cfg.exclude_prefixes,
            keywords_only: args.keywords_only,
        },
    );

    let review_decisions =
        tb_app::WorkspaceStore::load_review_decisions(&store).unwrap_or_else(|e| {
            eprintln!("error loading review decisions: {e}");
            std::process::exit(1);
        });
    let suppressed = build_enrich_suppressed_map(&review_decisions);
    let (jobs, skipped_dlp, skipped_r12) =
        build_redacted_llm_jobs((&args, &cfg), &snap, &plan, &suppressed);
    let mut workers = run_llm_workers(&args, &cfg, jobs);
    for rec in workers.records.drain(..) {
        cache.insert(rec);
    }
    if let Err(err) = save_cache_atomic(&args.cache, &cache) {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
    finish_enrich_llm(
        (&args, &cfg, &store, &snap),
        (&plan, &cache),
        (skipped_dlp, skipped_r12),
        &mut workers,
    );
}

fn finish_enrich_llm(
    (args, cfg, store, snap): (
        &EnrichLlmArgs,
        &ResolvedLlmConfig,
        &tb_fs_git::FsWorkspaceStore,
        &VaultSnapshot,
    ),
    (plan, cache): (&tb_app::enrich::EnrichmentPlanReport, &EnrichmentCache),
    (skipped_dlp, skipped_r12): (usize, usize),
    workers: &mut WorkersResult,
) {
    let opts = EnrichmentOptions {
        repo_filter: args.repo.as_deref(),
        exclude_prefixes: &cfg.exclude_prefixes,
        keywords_only: args.keywords_only,
    };
    let evaluation_opt = evaluate_optional_suite(args, cfg, snap, cache, opts);
    let apply_out = maybe_apply_enrichments(
        args,
        store,
        snap,
        cache,
        opts,
        evaluation_opt.as_ref(),
        &mut workers.outcome.errors,
    );

    emit_enrich_llm_report(&ReportContext {
        args,
        provider_norm: &cfg.provider_norm,
        total_notes: plan.total_notes,
        cached_hits: plan.cached_hits,
        pending_misses: plan.pending_misses,
        skipped_excluded: plan.skipped_excluded + skipped_r12,
        skipped_dlp,
        cache_len: cache.len(),
        workers: &workers.outcome,
        apply: &apply_out,
        evaluation: evaluation_opt.as_ref(),
        errors: &workers.outcome.errors,
    });

    if apply_out.g5_blocked
        || workers.outcome.failed > 0
        || (args.apply && !args.dry_run && !workers.outcome.errors.is_empty())
    {
        std::process::exit(1);
    }
}

fn validate_and_resolve_llm_config(args: &EnrichLlmArgs) -> ResolvedLlmConfig {
    crate::cmd_analytics::reject_empty_repo_flag("--repo", args.repo.as_deref());
    if args.concurrency == 0 || args.top_k == 0 || args.limit == Some(0) {
        eprintln!("error: --concurrency, --top-k, and --limit must be >= 1");
        std::process::exit(2);
    }
    let provider_norm = args.provider.trim().to_ascii_lowercase();
    let provider_kind = match provider_norm.as_str() {
        "openai" => LlmProviderKind::OpenAi,
        "anthropic" => LlmProviderKind::Anthropic,
        "loopback" => LlmProviderKind::Loopback,
        other => {
            eprintln!(
                "error: unknown --provider '{other}' (expected 'openai', 'anthropic', or 'loopback')"
            );
            std::process::exit(2);
        }
    };
    let endpoint = parse_endpoint_target(provider_kind, args.endpoint.as_deref());
    let secret = resolve_llm_secret(
        provider_kind,
        args.api_key_file.as_deref(),
        endpoint.is_cloud(),
    )
    .unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    let gardener_policy = crate::garden::load_gardener_policy_or_exit(args.policy.as_deref());
    let dlp_engine = DlpEngine::compile(&gardener_policy.dlp).unwrap_or_else(|e| {
        eprintln!("error compiling DLP rules: {e}");
        std::process::exit(2);
    });
    ResolvedLlmConfig {
        provider_norm,
        provider_kind,
        endpoint,
        secret,
        dlp_engine,
        exclude_prefixes: resolve_exclude_prefixes_or_exit(
            &args.exclude_prefix,
            args.include_templates,
        ),
        parsed_suite: args.suite.as_deref().map(load_suite_or_exit),
    }
}

fn parse_endpoint_target(kind: LlmProviderKind, raw: Option<&str>) -> LlmEndpointTarget {
    let url = match (kind, raw) {
        (_, Some(u)) => u.trim().to_owned(),
        (LlmProviderKind::OpenAi, None) => "https://api.openai.com".to_owned(),
        (LlmProviderKind::Anthropic, None) => "https://api.anthropic.com".to_owned(),
        (LlmProviderKind::Loopback, None) => {
            eprintln!("error: --endpoint is required when --provider loopback");
            std::process::exit(2);
        }
    };
    let res = if kind == LlmProviderKind::Loopback || url.starts_with("http://") {
        LoopbackEndpoint::parse(&url).map(LlmEndpointTarget::Loopback)
    } else {
        CloudEndpoint::parse(&url).map(LlmEndpointTarget::Cloud)
    };
    res.unwrap_or_else(|err| {
        eprintln!("error: invalid --endpoint: {err}");
        std::process::exit(2);
    })
}

fn resolve_llm_secret(
    kind: LlmProviderKind,
    api_key_file: Option<&Path>,
    required: bool,
) -> Result<Option<RedactedSecret>, String> {
    if let Some(path) = api_key_file {
        return RedactedSecret::from_file_nofollow(path)
            .map(Some)
            .map_err(|e| format!("invalid --api-key-file '{}': {e}", path.display()));
    }
    let env_name = match kind {
        LlmProviderKind::Anthropic => "ANTHROPIC_API_KEY",
        LlmProviderKind::OpenAi | LlmProviderKind::Loopback => "OPENAI_API_KEY",
    };
    if let Ok(raw) = std::env::var(env_name)
        && !raw.trim().is_empty()
    {
        return RedactedSecret::new(raw.trim())
            .map(Some)
            .map_err(|e| format!("invalid API key in {env_name}: {e}"));
    }
    if required {
        Err(format!(
            "cloud endpoint requires an API key via --api-key-file or {env_name}"
        ))
    } else {
        Ok(None)
    }
}

fn resolve_workspace_path(args: &EnrichLlmArgs) -> PathBuf {
    if args.apply && !args.dry_run {
        fs::canonicalize(&args.workspace).unwrap_or_else(|e| {
            eprintln!(
                "error resolving workspace '{}': {e}",
                args.workspace.display()
            );
            std::process::exit(1);
        })
    } else {
        args.workspace.clone()
    }
}

fn reject_readonly_apply_target(args: &EnrichLlmArgs, snap: &VaultSnapshot) {
    if args.apply
        && !args.dry_run
        && let Some(repo) = args.repo.as_deref()
        && let Some(meta) = snap.members.get(repo)
        && meta.role.eq_ignore_ascii_case("dependency")
    {
        eprintln!("error: refusing --apply on read-only dependency repo '{repo}'");
        std::process::exit(2);
    }
}

fn build_enrich_suppressed_map(
    decisions: &[tb_app::ReviewDecision],
) -> std::collections::BTreeMap<String, Option<String>> {
    let mut map = std::collections::BTreeMap::new();
    for d in decisions {
        if !(d.target_kind.eq_ignore_ascii_case("note")
            || d.target_kind.eq_ignore_ascii_case("enrich"))
        {
            continue;
        }
        let suppress = d.decision.eq_ignore_ascii_case("dismiss")
            || d.decision.eq_ignore_ascii_case("defer")
            || d.decision.eq_ignore_ascii_case("keep_separate");
        if suppress {
            map.insert(
                d.id.clone(),
                d.evidence_fingerprint
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase()),
            );
        } else {
            map.remove(&d.id);
        }
    }
    map
}

fn fingerprint_matches_hash(note_hash: &str, opt_fp: Option<&str>) -> bool {
    let Some(fp) = opt_fp else {
        return true;
    };
    let valid_hex = matches!(fp.len(), 16 | 64) && fp.bytes().all(|b| b.is_ascii_hexdigit());
    valid_hex
        && note_hash
            .get(..fp.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(fp))
}

fn is_enrich_suppressed(
    suppressed: &std::collections::BTreeMap<String, Option<String>>,
    repo: &str,
    path: &str,
    note_hash: &str,
) -> bool {
    let qualified = format!("{repo}::{path}");
    for key in [qualified.as_str(), path] {
        if let Some(opt_fp) = suppressed.get(key) {
            return fingerprint_matches_hash(note_hash, opt_fp.as_deref());
        }
    }
    false
}

fn build_redacted_llm_jobs(
    (args, cfg): (&EnrichLlmArgs, &ResolvedLlmConfig),
    snap: &VaultSnapshot,
    plan: &tb_app::enrich::EnrichmentPlanReport,
    suppressed: &std::collections::BTreeMap<String, Option<String>>,
) -> (Vec<PendingJob>, usize, usize) {
    let sys_prompt = if args.keywords_only {
        "Extract concise search keywords for the knowledge-graph note. Respond with a single JSON object: {\"keywords\": [\"...\"], \"search_questions\": []}."
    } else {
        "Extract concise search keywords and natural search questions for the knowledge-graph note. Respond with a single JSON object: {\"keywords\": [\"...\"], \"search_questions\": [\"...\"]}."
    };
    let mut skipped_dlp = 0usize;
    let mut skipped_r12 = 0usize;
    let mut jobs = Vec::new();
    for item in plan
        .items
        .iter()
        .filter(|i| i.status == PlanStatus::Pending)
    {
        if args.limit.is_some_and(|lim| jobs.len() >= lim) {
            break;
        }
        if is_enrich_suppressed(suppressed, &item.repo, &item.path, &item.note_hash) {
            skipped_r12 += 1;
            continue;
        }
        let Ok(loc) = tb_contracts::Locator::new(&item.repo, &item.path) else {
            continue;
        };
        let Some(file) = snap.files.get(&loc) else {
            continue;
        };
        match build_single_job(args, cfg, item, &file.raw_text, sys_prompt) {
            Some(job) => jobs.push(job),
            None => skipped_dlp += 1,
        }
    }
    (jobs, skipped_dlp, skipped_r12)
}

fn build_single_job(
    args: &EnrichLlmArgs,
    cfg: &ResolvedLlmConfig,
    item: &tb_app::enrich::EnrichmentWorkItem,
    raw_text: &str,
    sys_prompt: &str,
) -> Option<PendingJob> {
    let req = match cfg.dlp_engine.classify(&item.path, raw_text) {
        ClassifiedNote::HardBlocked { .. } => return None,
        ClassifiedNote::LocalOnly(lp) => {
            if cfg.endpoint.is_cloud() {
                return None;
            }
            let excerpt: String = lp.body().trim().chars().take(1200).collect();
            let prompt = format!(
                "Title: {}\nDescription: {}\nPath: {}\n\n{excerpt}",
                item.title,
                item.description.as_deref().unwrap_or(""),
                lp.path()
            );
            generation_request_local(
                &lp,
                &args.model,
                Some(sys_prompt.to_owned()),
                prompt,
                ENRICH_MAX_OUTPUT_TOKENS,
                true,
            )
        }
        ClassifiedNote::CloudEligible(cp) => {
            let prompt = build_cloud_prompt(&cp);
            let ClassifiedNote::CloudEligible(rechecked) =
                cfg.dlp_engine.classify(cp.path(), &prompt)
            else {
                return None;
            };
            generation_request_cloud(
                &rechecked,
                &args.model,
                Some(sys_prompt.to_owned()),
                rechecked.body().to_owned(),
                ENRICH_MAX_OUTPUT_TOKENS,
                true,
            )
        }
    };
    Some(PendingJob {
        repo: item.repo.clone(),
        path: item.path.clone(),
        note_hash: item.note_hash.clone(),
        request: req,
    })
}

fn build_cloud_prompt(cp: &tb_gardener::CloudPayload) -> String {
    let cloud_fm = tb_syntax::parse_document(cp.frontmatter_raw().as_bytes())
        .ok()
        .and_then(|doc| doc.frontmatter);
    let redacted_title = cloud_fm
        .as_ref()
        .and_then(|fm| tb_app::search_doc::frontmatter_str(fm, &["title"]))
        .or_else(|| {
            cp.body()
                .lines()
                .find_map(|l| l.trim().strip_prefix("# ").map(str::trim))
        })
        .unwrap_or_else(|| {
            Path::new(cp.path())
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(cp.path())
        });
    let redacted_desc = cloud_fm
        .as_ref()
        .and_then(|fm| tb_app::search_doc::frontmatter_str(fm, &["description"]))
        .unwrap_or("");
    let excerpt: String = cp.body().trim().chars().take(1200).collect();
    format!(
        "Title: {redacted_title}\nDescription: {redacted_desc}\nPath: {}\n\n{excerpt}",
        cp.path()
    )
}

struct WorkersResult {
    records: Vec<EnrichmentRecord>,
    outcome: WorkerOutcome,
}

fn run_llm_workers(
    args: &EnrichLlmArgs,
    cfg: &ResolvedLlmConfig,
    jobs: Vec<PendingJob>,
) -> WorkersResult {
    let mut records = Vec::new();
    let mut outcome = WorkerOutcome {
        generated: 0,
        failed: 0,
        tokens_used: 0,
        errors: Vec::new(),
    };
    if jobs.is_empty() {
        return WorkersResult { records, outcome };
    }
    let http_client = HttpClient::new().unwrap_or_else(|e| {
        eprintln!("error initializing HTTP client: {e}");
        std::process::exit(1);
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(args.concurrency.clamp(1, 4))
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            eprintln!("error initializing tokio runtime: {e}");
            std::process::exit(1);
        });
    let raw_results = rt.block_on(execute_worker_pool(args, cfg, http_client, jobs));
    for res in raw_results {
        match res {
            Ok((rec, toks)) => {
                records.push(rec);
                outcome.generated += 1;
                outcome.tokens_used = outcome.tokens_used.saturating_add(toks);
            }
            Err(err) => {
                outcome.failed += 1;
                outcome.errors.push(err);
            }
        }
    }
    WorkersResult { records, outcome }
}

async fn execute_worker_pool(
    args: &EnrichLlmArgs,
    cfg: &ResolvedLlmConfig,
    http_client: HttpClient,
    jobs: Vec<PendingJob>,
) -> Vec<Result<(EnrichmentRecord, u64), String>> {
    let openai = Arc::new(OpenAiClient::new(http_client.clone()));
    let anthropic = Arc::new(AnthropicClient::new(http_client));
    let sem = Arc::new(tokio::sync::Semaphore::new(args.concurrency));
    let ep_arc = Arc::new(cfg.endpoint.clone());
    let sec_arc = Arc::new(cfg.secret.clone());
    let model = args.model.clone();
    let prompt_ver = args.prompt_version.clone();
    let kw_only = args.keywords_only;
    let kind = cfg.provider_kind;

    let mut join_set = tokio::task::JoinSet::new();
    for job in jobs {
        let permit = sem.clone().acquire_owned().await.expect("semaphore open");
        let openai = Arc::clone(&openai);
        let anthropic = Arc::clone(&anthropic);
        let ep = Arc::clone(&ep_arc);
        let sec = Arc::clone(&sec_arc);
        let model_c = model.clone();
        let prompt_c = prompt_ver.clone();
        join_set.spawn(async move {
            let _permit = permit;
            run_single_worker_job(
                &openai,
                &anthropic,
                kind,
                &ep,
                sec.as_ref().as_ref(),
                job,
                &model_c,
                &prompt_c,
                kw_only,
            )
            .await
        });
    }
    let mut out = Vec::new();
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(res) => out.push(res),
            Err(e) => out.push(Err(format!("worker task failed: {e}"))),
        }
    }
    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker task closure boundary across JoinSet"
)]
async fn run_single_worker_job(
    openai: &OpenAiClient,
    anthropic: &AnthropicClient,
    kind: LlmProviderKind,
    ep: &LlmEndpointTarget,
    secret: Option<&RedactedSecret>,
    job: PendingJob,
    model: &str,
    prompt_ver: &str,
    kw_only: bool,
) -> Result<(EnrichmentRecord, u64), String> {
    let resp = match (kind, ep) {
        (LlmProviderKind::Anthropic, LlmEndpointTarget::Cloud(c)) => {
            anthropic.messages(c, secret, &job.request).await
        }
        (LlmProviderKind::Anthropic, LlmEndpointTarget::Loopback(l)) => {
            anthropic.messages(l, secret, &job.request).await
        }
        (_, LlmEndpointTarget::Cloud(c)) => openai.chat_completions(c, secret, &job.request).await,
        (_, LlmEndpointTarget::Loopback(l)) => {
            openai.chat_completions(l, secret, &job.request).await
        }
    }
    .map_err(|e| format!("{}/{}: {e}", job.repo, job.path))?;

    let val = extract_json_object(&resp.text)
        .map_err(|e| format!("{}/{}: invalid LLM JSON: {e}", job.repo, job.path))?;
    let obj = val
        .as_object()
        .ok_or_else(|| format!("{}/{}: expected JSON object from LLM", job.repo, job.path))?;
    let mut rec = EnrichmentRecord {
        schema_version: ENRICH_CACHE_SCHEMA_VERSION.to_owned(),
        repo: job.repo.clone(),
        path: job.path.clone(),
        note_hash: job.note_hash,
        model: model.to_owned(),
        prompt_version: prompt_ver.to_owned(),
        keywords: extract_string_list(obj, "keywords"),
        search_questions: if kw_only {
            Vec::new()
        } else {
            extract_string_list(obj, "search_questions")
        },
    };
    rec.sanitize()
        .map_err(|e| format!("{}/{}: {e}", job.repo, job.path))?;
    Ok((rec, resp.usage.total_tokens))
}

fn extract_string_list(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Vec<String> {
    obj.get(key)
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn evaluate_optional_suite(
    args: &EnrichLlmArgs,
    cfg: &ResolvedLlmConfig,
    snap: &VaultSnapshot,
    cache: &EnrichmentCache,
    options: EnrichmentOptions<'_>,
) -> Option<ExperimentEvaluation> {
    cfg.parsed_suite.as_ref().map(|suite| {
        let (_, _, _, _, eval) = evaluate_enrich_suite(EvalSuiteParams {
            snap,
            cache,
            model: &args.model,
            prompt_version: &args.prompt_version,
            overwrite: args.overwrite,
            options,
            parsed_suite: suite,
            top_k: args.top_k,
            min_should_match: None,
        });
        eval
    })
}

fn maybe_apply_enrichments(
    args: &EnrichLlmArgs,
    store: &FsWorkspaceStore,
    snap: &VaultSnapshot,
    cache: &EnrichmentCache,
    options: EnrichmentOptions<'_>,
    evaluation: Option<&ExperimentEvaluation>,
    errors: &mut Vec<String>,
) -> ApplyOutcome {
    if !args.apply {
        return ApplyOutcome {
            applied: false,
            written: 0,
            g5_blocked: false,
        };
    }
    if let Some(eval) = evaluation
        && eval.verdict != ExperimentVerdict::PromoteCandidate
    {
        errors.push(format!(
            "G5 gate refused --apply: verdict is {:?} (PromoteCandidate required)",
            eval.verdict
        ));
        return ApplyOutcome {
            applied: false,
            written: 0,
            g5_blocked: true,
        };
    }
    let (_, written, write_errs) = execute_apply_plan(ApplyPlanParams {
        store,
        snap,
        cache,
        model: &args.model,
        prompt_version: &args.prompt_version,
        overwrite: args.overwrite,
        options,
        dry_run: args.dry_run,
    });
    let applied = write_errs.is_empty() && !args.dry_run;
    errors.extend(write_errs);
    ApplyOutcome {
        applied,
        written,
        g5_blocked: false,
    }
}

fn emit_enrich_llm_report(ctx: &ReportContext<'_>) {
    if ctx.args.as_json {
        let mut payload = json!({
            "schema_version": "2brain.enrich-llm/v1",
            "cache": ctx.args.cache.display().to_string(),
            "provider": ctx.provider_norm,
            "model": ctx.args.model,
            "prompt_version": ctx.args.prompt_version,
            "total_notes": ctx.total_notes,
            "cache_hits": ctx.cached_hits,
            "pending": ctx.pending_misses,
            "generated": ctx.workers.generated,
            "skipped_excluded": ctx.skipped_excluded,
            "skipped_dlp": ctx.skipped_dlp,
            "failed": ctx.workers.failed,
            "total_cache_entries": ctx.cache_len,
            "tokens_used": ctx.workers.tokens_used,
            "dry_run": ctx.args.dry_run,
            "applied": ctx.apply.applied,
            "written": ctx.apply.written,
            "errors": ctx.errors,
        });
        if let Some(eval) = ctx.evaluation {
            payload["evaluation"] = serde_json::to_value(eval).expect("json");
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }
    println!(
        "2brain enrich llm provider={} model={} prompt={} generated={} cached={} skipped_dlp={} skipped_excluded={} failed={} tokens={} applied={} written={}",
        ctx.provider_norm,
        ctx.args.model,
        ctx.args.prompt_version,
        ctx.workers.generated,
        ctx.cached_hits,
        ctx.skipped_dlp,
        ctx.skipped_excluded,
        ctx.workers.failed,
        ctx.workers.tokens_used,
        ctx.apply.applied,
        ctx.apply.written,
    );
    for err in ctx.errors {
        eprintln!("  [error] {err}");
    }
}
