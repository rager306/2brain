#![cfg(feature = "research")]
//! Feature-gated `2brain research` bounded SPARC deep-research CLI (`ADR-0014` Wave 46).
//!
//! Runs strictly outside `2brain daemon` and `2brain mcp`. Enforces two-layer `DlpEngine`
//! query screening, mandatory Phase 1 local vault recall, `JoinSet` parallel fan-out with
//! straggler cutoff, at most one `(M, C, E)` refinement pass, and rehearsed writeback.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use tb_app::{
    App, FetchPortRequest, ResearchFetchPort, ResearchPortError, ResearchSearchPort,
    ResearchWritebackOptions, RunReceiptStorePort, SearchPortRequest,
    build_research_writeback_plan, collect_local_recall_witness, resolve_registry_writeback_config,
};
use tb_cognition::{AtomEffect, CriterionAlternative, CriterionAtom, CriterionSpec};
use tb_gardener::{ClassifiedNote, DlpEngine, GardenerPolicy, parse_policy_yaml};
use tb_journal::RunReceiptStore;
use tb_research::{
    BranchOutcome, BranchPlan, BranchStatus, FinalizedResearch, LocalRecallOutcome, QueryScreener,
    RawPassage, ResearchBudget, ResearchCriterion, ResearchSpec, SparcInit, default_alpha,
    slugify_safe, validate_safe_slug,
};
use tb_web::{
    FixtureResearchPort, HttpsFetchClient, HttpsSearchClient, MAX_FETCH_BYTES, RedactedSecret,
    SearchWireFormat, validate_search_endpoint,
};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::cmd_analytics::reject_empty_repo_flag;
use crate::cmd_daemon::{MAX_CLI_JSON_BYTES, read_regular_file_to_string_nofollow};
use crate::cmd_research_writeback::{WritebackExecCtx, emit_research_output, execute_writeback};
use crate::rehearsal::{check_git_clean_excluding_stage, resolve_git_toplevel_and_prefix};

const SHORT_TOKEN_ENTROPY_MIN_LEN: usize = 16;
const SHORT_TOKEN_ENTROPY_BITS: f64 = 4.2;

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum SearchProviderArg {
    Searxng,
    Brave,
}

impl From<SearchProviderArg> for SearchWireFormat {
    fn from(v: SearchProviderArg) -> Self {
        match v {
            SearchProviderArg::Searxng => Self::SearxngJson,
            SearchProviderArg::Brave => Self::BraveJson,
        }
    }
}

#[derive(Debug, Args)]
pub struct ResearchCmd {
    /// Path to the workspace directory.
    pub workspace: PathBuf,
    /// Research topic / question (used to build default criteria if `--criteria` is omitted).
    #[arg(long = "query")]
    pub query: Option<String>,
    /// Optional JSON file containing a `ResearchSpec` (`>= 3` conjunctive acceptance criteria).
    #[arg(long = "criteria")]
    pub criteria: Option<PathBuf>,
    /// Optional target repository slug (`Rule #18` isolation; defaults to single writable repo).
    #[arg(long = "repo")]
    pub repo: Option<String>,
    /// Optional `2brain.gardener-policy/v1` YAML file for DLP query/note screening.
    #[arg(long = "dlp-policy")]
    pub dlp_policy: Option<PathBuf>,
    /// Run Phase 1 local recall only with zero external calls.
    #[arg(long = "local-only", conflicts_with_all = ["fixtures", "search_endpoint"])]
    pub local_only: bool,
    /// Offline JSON fixture bundle implementing search + fetch with zero network sockets.
    #[arg(long = "fixtures", conflicts_with = "search_endpoint")]
    pub fixtures: Option<PathBuf>,
    /// Operator-configured HTTPS search endpoint (`https://...`, port 443, no query/fragment).
    #[arg(long = "search-endpoint")]
    pub search_endpoint: Option<String>,
    /// Search JSON wire format (`searxng` or `brave`).
    #[arg(long = "search-provider", value_enum, default_value_t = SearchProviderArg::Searxng)]
    pub search_provider: SearchProviderArg,
    /// Optional API key file read via single-FD `O_NOFOLLOW` (sent in HTTP headers only).
    #[arg(long = "search-key-file")]
    pub search_key_file: Option<PathBuf>,
    /// Maximum SPARC depth (`1..=4`, default `2`; overrides `--criteria` JSON only when passed).
    #[arg(long = "max-depth")]
    pub max_depth: Option<u8>,
    /// Parallel branch breadth (`2..=5`, default `3`; overrides `--criteria` JSON only when passed).
    #[arg(long = "max-breadth")]
    pub max_breadth: Option<usize>,
    /// Per-branch operation budget (`8..=12`, default `8`; overrides `--criteria` JSON only when passed).
    #[arg(long = "branch-budget")]
    pub branch_budget: Option<u32>,
    /// Anytime-valid e-process significance level `alpha` in `(0.0, 1.0)` (default `0.05`).
    #[arg(long = "alpha")]
    pub alpha: Option<f64>,
    /// Global wall-clock budget in milliseconds (default `30000`).
    #[arg(long = "timeout-ms")]
    pub timeout_ms: Option<u64>,
    /// Per-branch straggler cutoff in milliseconds (default `10000`).
    #[arg(long = "straggler-cutoff-ms")]
    pub straggler_cutoff_ms: Option<u64>,
    /// Stage directory for drafts and `procedure.json` (default: `<ws>/.2brain/research-stage`).
    #[arg(long = "stage-dir")]
    pub stage_dir: Option<PathBuf>,
    /// Optional schema type for Evidence Plane notes (must exist in `SchemaRegistry`).
    #[arg(long = "evidence-type")]
    pub evidence_type: Option<String>,
    /// Optional schema type for Synthesis Plane note (must exist in `SchemaRegistry`).
    #[arg(long = "synthesis-type")]
    pub synthesis_type: Option<String>,
    /// Optional explicit `[a-z0-9-]` slug for `knowledge/<slug>.md`.
    #[arg(long = "slug")]
    pub slug: Option<String>,
    /// Apply staged creates after `SpeculativeOverlay` + detached `git worktree` `doctor --strict`.
    #[arg(long = "apply")]
    pub apply: bool,
    /// Append `EpisodeObservation` JSONL to this path for Wave 47 G5 evaluation (`O_NOFOLLOW`).
    #[arg(long = "emit-episodes")]
    pub emit_episodes: Option<PathBuf>,
    /// Emit machine-readable `2brain.research/v1` JSON output.
    #[arg(long = "json")]
    pub json: bool,
}

enum ResearchBackend {
    LocalOnly,
    Fixture(Arc<FixtureResearchPort>),
    Live {
        search: Arc<HttpsSearchClient>,
        fetch: Arc<HttpsFetchClient>,
    },
}

/// Fail-closed two-layer DLP query screener: rejects `HardBlocked`, `LocalOnly`, `redact_count > 0`
/// PII, and high-entropy short tokens (`>= 16` chars, `>= 4.2` bits/char) without URL/`[[...]]`
/// benign-range exemptions.
struct DlpQueryScreener {
    engine: DlpEngine,
    blocked_count: std::sync::atomic::AtomicUsize,
}

impl DlpQueryScreener {
    fn new(engine: DlpEngine) -> Self {
        Self {
            engine,
            blocked_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn blocked(&self) -> usize {
        self.blocked_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn is_note_cloud_eligible(&self, path: &str, raw_text: &str) -> bool {
        match self.engine.classify(path, raw_text) {
            ClassifiedNote::CloudEligible(payload) => payload.redact_count() == 0,
            ClassifiedNote::HardBlocked { .. } | ClassifiedNote::LocalOnly(_) => false,
        }
    }
}

impl QueryScreener for DlpQueryScreener {
    fn screen_query(&self, raw_query: &str) -> Result<String, String> {
        // Neutralize `://` and `[[...]]` so URL / wikilink benign ranges cannot mask embedded secrets.
        let unescaped = raw_query.replace("://", " ").replace(['[', ']'], " ");
        match self.engine.classify("research-query.md", &unescaped) {
            ClassifiedNote::HardBlocked { .. } => {
                self.blocked_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err("tier-1 secret matched outbound query".to_owned());
            }
            ClassifiedNote::LocalOnly(_) => {
                self.blocked_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err("tier-2 private term matched outbound query".to_owned());
            }
            ClassifiedNote::CloudEligible(payload) if payload.redact_count() > 0 => {
                self.blocked_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Err("PII redaction rule matched outbound query".to_owned());
            }
            ClassifiedNote::CloudEligible(_) => {}
        }
        if has_high_entropy_short_token(raw_query) {
            self.blocked_count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Err("high-entropy token blocked from outbound cloud query".to_owned());
        }
        Ok(raw_query.to_owned())
    }
}

fn is_high_entropy_token(tok: &str) -> bool {
    if tok.len() < SHORT_TOKEN_ENTROPY_MIN_LEN {
        return false;
    }
    let mixed =
        tok.bytes().any(|b| b.is_ascii_digit()) && tok.bytes().any(|b| b.is_ascii_alphabetic());
    mixed && shannon_entropy_bits(tok.as_bytes()) >= SHORT_TOKEN_ENTROPY_BITS
}

fn is_ident_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

fn is_base64_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '/' | '=' | '-')
}

fn has_high_entropy_short_token(text: &str) -> bool {
    let ident_hit = text
        .split(|c: char| !is_ident_token_char(c))
        .any(is_high_entropy_token);
    if ident_hit {
        return true;
    }
    text.split(|c: char| !is_base64_token_char(c))
        .any(is_high_entropy_token)
}

#[expect(clippy::cast_precision_loss, reason = "token lengths are small")]
fn shannon_entropy_bits(bytes: &[u8]) -> f64 {
    if bytes.is_empty() {
        return 0.0;
    }
    let mut counts = [0u32; 256];
    for &b in bytes {
        counts[usize::from(b)] += 1;
    }
    let total = bytes.len() as f64;
    let mut h = 0.0f64;
    for &c in &counts {
        if c > 0 {
            let p = f64::from(c) / total;
            h -= p * p.log2();
        }
    }
    h
}

pub fn run_research(cmd: ResearchCmd) {
    if let Err((code, msg)) = run_research_inner(cmd) {
        eprintln!("error: {msg}");
        std::process::exit(code);
    }
}

type GitApplyContext = (PathBuf, PathBuf, String);

fn preflight_apply_git_context(
    apply: bool,
    store: &tb_fs_git::FsWorkspaceStore,
    target_repo: &str,
    canonical_ws: &Path,
) -> Result<Option<GitApplyContext>, (i32, String)> {
    if !apply {
        return Ok(None);
    }
    let repo_root = store
        .member_root(target_repo)
        .ok_or_else(|| (1, format!("missing root for repo '{target_repo}'")))?;
    let (git_top, member_pfx) = resolve_git_toplevel_and_prefix(&repo_root).map_err(|e| (2, e))?;
    check_git_clean_excluding_stage(&git_top, &member_pfx).map_err(|e| (2, e))?;
    RunReceiptStore::for_workspace(canonical_ws)
        .check_ready()
        .map_err(|e| (1, format!("RunReceiptStore readiness check failed: {e}")))?;
    Ok(Some((repo_root, git_top, member_pfx)))
}

struct SparcPipelineCtx<'a> {
    backend: &'a ResearchBackend,
    screener: &'a DlpQueryScreener,
    wb_cfg: &'a tb_research::WritebackConfig,
}

fn run_research_inner(cmd: ResearchCmd) -> Result<(), (i32, String)> {
    reject_empty_repo_flag("--repo", cmd.repo.as_deref());
    let spec = load_or_build_spec(&cmd).map_err(|e| (2, e))?;
    let dlp_engine = load_dlp_engine(cmd.dlp_policy.as_deref()).map_err(|e| (2, e))?;
    let screener = DlpQueryScreener::new(dlp_engine);
    let backend = build_backend(&cmd).map_err(|e| (2, e))?;

    let (store, snap) = tb_fs_git::load_snapshot(&cmd.workspace).map_err(|e| {
        (
            1,
            format!("loading workspace '{}': {e}", cmd.workspace.display()),
        )
    })?;
    let target_repo = resolve_target_repo(&snap, cmd.repo.as_deref()).map_err(|e| (2, e))?;
    let canonical_ws = fs::canonicalize(&cmd.workspace).map_err(|e| {
        (
            1,
            format!("canonicalize workspace '{}': {e}", cmd.workspace.display()),
        )
    })?;
    let git_context = preflight_apply_git_context(cmd.apply, &store, &target_repo, &canonical_ws)?;

    let wb_opts = ResearchWritebackOptions {
        target_repo: target_repo.clone(),
        evidence_dir: "sources".to_owned(),
        synthesis_dir: "knowledge".to_owned(),
        evidence_type: cmd.evidence_type.clone(),
        synthesis_type: cmd.synthesis_type.clone(),
        synthesis_slug: cmd.slug.clone(),
    };
    let wb_cfg = resolve_registry_writeback_config(&snap, &spec, &wb_opts)
        .map_err(|e| (2, e.to_string()))?;

    let app = App::new(store, snap.clone());
    let witness = collect_local_recall_witness(&app, &spec, Some(&target_repo), |p, raw| {
        screener.is_note_cloud_eligible(p, raw)
    })
    .map_err(|e| (1, format!("local recall failed: {e}")))?;

    let pctx = SparcPipelineCtx {
        backend: &backend,
        screener: &screener,
        wb_cfg: &wb_cfg,
    };
    let finalized = drive_sparc_pipeline(spec, witness, &pctx)?;
    let writeback_plan = build_research_writeback_plan(&snap, &finalized, &wb_opts)
        .map_err(|e| (1, format!("writeback planning failed: {e}")))?;

    let stage_root = cmd.stage_dir.clone().unwrap_or_else(|| {
        canonical_ws
            .join(".2brain")
            .join("research-stage")
            .join(slugify_safe(&finalized.task_id))
    });
    let exec_out = execute_writeback(
        &WritebackExecCtx {
            canonical_ws: &canonical_ws,
            stage_root: &stage_root,
            target_repo: &target_repo,
            snap: &snap,
            store: app.store(),
            finalized: &finalized,
            plan: &writeback_plan,
            apply: cmd.apply,
            git_context: git_context.as_ref(),
            emit_episodes: cmd.emit_episodes.as_deref(),
        },
        screener.blocked(),
    )?;

    emit_research_output(cmd.json, &finalized, &writeback_plan, exec_out);
    Ok(())
}

fn finalize_local_only_unmet(
    recalled: tb_research::SparcRecalled,
    wb_cfg: &tb_research::WritebackConfig,
) -> Result<FinalizedResearch, (i32, String)> {
    let fanned = recalled
        .compile_plan(&LocalOnlyDummyScreener)
        .map_err(|e| (1, e.to_string()))?
        .ingest_fanout(Vec::new())
        .map_err(|e| (1, e.to_string()))?;
    let assess = fanned.analyze_refinement();
    fanned
        .skip_refinement(assess.report)
        .evaluate_evidence()
        .map_err(|e| (1, e.to_string()))?
        .finalize(wb_cfg)
        .map_err(|e| (1, e.to_string()))
}

fn run_refinement_phase(
    rt: &tokio::runtime::Runtime,
    fanned: tb_research::SparcFannedOut,
    ctx: &SparcPipelineCtx<'_>,
    cutoff_ms: u64,
) -> Result<tb_research::SparcRefined, (i32, String)> {
    let assess = fanned.analyze_refinement();
    if !assess.needs_gap_fill || assess.proposed_raw_queries.is_empty() {
        return Ok(fanned.skip_refinement(assess.report));
    }
    match fanned.plan_refinement_pass(&assess, ctx.screener) {
        Ok(ref_branches) if !ref_branches.is_empty() => {
            let ref_outcomes = rt.block_on(execute_branches_parallel(
                ref_branches,
                ctx.backend,
                cutoff_ms,
            ));
            fanned
                .apply_refinement_pass(assess.report, ref_outcomes)
                .map_err(|e| (1, e.to_string()))
        }
        Ok(_) | Err(_) => Ok(fanned.skip_refinement(assess.report)),
    }
}

fn drive_sparc_pipeline(
    spec: ResearchSpec,
    witness: tb_research::LocalRecallWitness,
    ctx: &SparcPipelineCtx<'_>,
) -> Result<FinalizedResearch, (i32, String)> {
    let recalled = SparcInit::specify(spec)
        .map_err(|e| (2, e.to_string()))?
        .record_local_recall(witness)
        .map_err(|e| (1, e.to_string()))?;
    let recalled = match recalled
        .check_short_circuit(ctx.wb_cfg)
        .map_err(|e| (1, e.to_string()))?
    {
        LocalRecallOutcome::Sufficient(done) => return Ok(*done),
        LocalRecallOutcome::NeedsExternal(state) => *state,
    };

    if matches!(ctx.backend, ResearchBackend::LocalOnly) {
        return finalize_local_only_unmet(recalled, ctx.wb_cfg);
    }

    let planned = recalled
        .compile_plan(ctx.screener)
        .map_err(|e| (2, e.to_string()))?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| (1, format!("initializing tokio runtime: {e}")))?;

    let wall_ms = planned.plan().budget.wall_clock_ms;
    let deadline = Instant::now() + Duration::from_millis(wall_ms);
    let base_cutoff_ms = planned.plan().budget.straggler_cutoff_ms.min(wall_ms);
    let fanout_outcomes = rt.block_on(execute_branches_parallel(
        planned.plan().branches.clone(),
        ctx.backend,
        base_cutoff_ms,
    ));
    let fanned = planned
        .ingest_fanout(fanout_outcomes)
        .map_err(|e| (1, e.to_string()))?;

    let remaining_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    let refine_cutoff = u64::try_from(remaining_ms)
        .unwrap_or(u64::MAX)
        .min(base_cutoff_ms);
    let refined = if refine_cutoff == 0 {
        let report = fanned.analyze_refinement().report;
        fanned.skip_refinement(report)
    } else {
        run_refinement_phase(&rt, fanned, ctx, refine_cutoff)?
    };
    refined
        .evaluate_evidence()
        .map_err(|e| (1, e.to_string()))?
        .finalize(ctx.wb_cfg)
        .map_err(|e| (1, e.to_string()))
}

struct LocalOnlyDummyScreener;
impl QueryScreener for LocalOnlyDummyScreener {
    fn screen_query(&self, raw: &str) -> Result<String, String> {
        Ok(raw.to_owned())
    }
}

fn straggler_outcome(branch_id: String, op_cap: u32) -> BranchOutcome {
    BranchOutcome {
        branch_id,
        status: BranchStatus::StragglerCutoff {
            completed_ops: 0,
            remaining_ops: op_cap,
        },
        passages: Vec::new(),
        ops_executed: 1,
        tokens_used: 0,
        cost_microusd: 0,
    }
}

async fn run_branch_with_cutoff(
    sem: Arc<Semaphore>,
    branch: BranchPlan,
    backend: ResearchBackend,
    cutoff_ms: u64,
) -> BranchOutcome {
    let _permit = sem.acquire_owned().await;
    let branch_id = branch.branch_id.clone();
    let op_cap = branch.op_cap;
    let work = run_single_branch(branch, &backend, cutoff_ms);
    tokio::time::timeout(Duration::from_millis(cutoff_ms), work)
        .await
        .unwrap_or_else(|_| straggler_outcome(branch_id, op_cap))
}

async fn execute_branches_parallel(
    branches: Vec<BranchPlan>,
    backend: &ResearchBackend,
    straggler_cutoff_ms: u64,
) -> Vec<BranchOutcome> {
    let sem = Arc::new(Semaphore::new(branches.len().clamp(1, 5)));
    let mut set = JoinSet::new();
    for branch in branches {
        set.spawn(run_branch_with_cutoff(
            Arc::clone(&sem),
            branch,
            clone_backend(backend),
            straggler_cutoff_ms,
        ));
    }
    let mut outcomes = Vec::new();
    let mut join_fail_idx = 0usize;
    while let Some(res) = set.join_next().await {
        match res {
            Ok(outcome) => outcomes.push(outcome),
            Err(err) => {
                join_fail_idx += 1;
                outcomes.push(BranchOutcome {
                    branch_id: format!("join-error-{join_fail_idx}"),
                    status: BranchStatus::Failed {
                        reason: format!("branch task failed: {err}"),
                    },
                    passages: Vec::new(),
                    ops_executed: 1,
                    tokens_used: 0,
                    cost_microusd: 0,
                });
            }
        }
    }
    outcomes
}

fn clone_backend(backend: &ResearchBackend) -> ResearchBackend {
    match backend {
        ResearchBackend::LocalOnly => ResearchBackend::LocalOnly,
        ResearchBackend::Fixture(p) => ResearchBackend::Fixture(Arc::clone(p)),
        ResearchBackend::Live { search, fetch } => ResearchBackend::Live {
            search: Arc::clone(search),
            fetch: Arc::clone(fetch),
        },
    }
}

async fn dispatch_search(
    backend: &ResearchBackend,
    req: &SearchPortRequest,
) -> Result<tb_app::SearchPortResponse, ResearchPortError> {
    match backend {
        ResearchBackend::LocalOnly => Ok(tb_app::SearchPortResponse {
            provider: "local".to_owned(),
            hits: Vec::new(),
            tokens_used: 0,
            cost_microusd: 0,
        }),
        ResearchBackend::Fixture(p) => p.search(req).await,
        ResearchBackend::Live { search, .. } => search.search(req).await,
    }
}

async fn dispatch_fetch(
    backend: &ResearchBackend,
    req: &FetchPortRequest,
) -> Result<tb_app::FetchPortResponse, ResearchPortError> {
    match backend {
        ResearchBackend::Fixture(p) => p.fetch(req).await,
        ResearchBackend::Live { fetch, .. } => fetch.fetch(req).await,
        ResearchBackend::LocalOnly => Err(ResearchPortError::PolicyViolation(
            "fetch disabled in local-only mode".to_owned(),
        )),
    }
}

async fn run_single_branch(
    branch: BranchPlan,
    backend: &ResearchBackend,
    timeout_ms: u64,
) -> BranchOutcome {
    if matches!(backend, ResearchBackend::LocalOnly) {
        return BranchOutcome {
            branch_id: branch.branch_id,
            status: BranchStatus::Completed,
            passages: Vec::new(),
            ops_executed: 0,
            tokens_used: 0,
            cost_microusd: 0,
        };
    }
    let search_req = SearchPortRequest {
        query: branch.query,
        limit: usize::try_from(branch.op_cap.saturating_sub(1))
            .unwrap_or(4)
            .min(4),
        timeout_ms,
    };
    let resp = match dispatch_search(backend, &search_req).await {
        Ok(r) => r,
        Err(ResearchPortError::Timeout(_)) => {
            return straggler_outcome(branch.branch_id, branch.op_cap);
        }
        Err(e) => {
            return BranchOutcome {
                branch_id: branch.branch_id,
                status: BranchStatus::Failed {
                    reason: e.to_string(),
                },
                passages: Vec::new(),
                ops_executed: 1,
                tokens_used: 0,
                cost_microusd: 0,
            };
        }
    };
    fetch_branch_hits(branch.branch_id, branch.op_cap, resp, (backend, timeout_ms)).await
}

async fn fetch_branch_hits(
    branch_id: String,
    op_cap: u32,
    resp: tb_app::SearchPortResponse,
    (backend, timeout_ms): (&ResearchBackend, u64),
) -> BranchOutcome {
    let mut passages = Vec::new();
    let mut ops_executed = 1u32;
    let mut tokens_used = resp.tokens_used;
    let mut status = BranchStatus::Completed;

    for (idx, hit) in resp.hits.into_iter().enumerate() {
        if ops_executed >= op_cap {
            break;
        }
        let fetch_req = FetchPortRequest {
            url: hit.url.clone(),
            max_bytes: MAX_FETCH_BYTES,
            timeout_ms,
        };
        let fetch_res = dispatch_fetch(backend, &fetch_req).await;
        ops_executed = ops_executed.saturating_add(1);
        match fetch_res {
            Ok(page) => {
                let tok = (page.bytes_read as u64 / 4).max(1);
                tokens_used = tokens_used.saturating_add(tok);
                passages.push(RawPassage {
                    url: page.canonical_url,
                    title: hit.title,
                    raw_text: page.body,
                    truncated: page.truncated,
                    step_seq: u32::try_from(idx + 1).unwrap_or(u32::MAX),
                    tokens_used: tok,
                    cost_microusd: 0,
                });
            }
            Err(ResearchPortError::Timeout(_)) => {
                status = BranchStatus::StragglerCutoff {
                    completed_ops: ops_executed,
                    remaining_ops: op_cap.saturating_sub(ops_executed),
                };
                break;
            }
            Err(e) => {
                status = BranchStatus::Failed {
                    reason: e.to_string(),
                }
            }
        }
    }

    BranchOutcome {
        branch_id,
        status,
        passages,
        ops_executed,
        tokens_used,
        cost_microusd: resp.cost_microusd,
    }
}

fn apply_optional_cli_overrides(spec: &mut ResearchSpec, cmd: &ResearchCmd) {
    if let Some(d) = cmd.max_depth {
        spec.budget.max_depth = d;
    }
    if let Some(b) = cmd.max_breadth {
        spec.budget.max_breadth = b;
    }
    if let Some(ops) = cmd.branch_budget {
        spec.budget.per_branch_ops = ops;
    }
    if let Some(t) = cmd.timeout_ms {
        spec.budget.wall_clock_ms = t;
    }
    if let Some(c) = cmd.straggler_cutoff_ms {
        spec.budget.straggler_cutoff_ms = c;
    }
    if let Some(a) = cmd.alpha {
        spec.alpha = a;
    }
}

fn load_or_build_spec(cmd: &ResearchCmd) -> Result<ResearchSpec, String> {
    if let Some(ref crit_path) = cmd.criteria {
        let raw = read_regular_file_to_string_nofollow(
            crit_path,
            MAX_CLI_JSON_BYTES,
            "research criteria",
        )?;
        let mut spec: ResearchSpec = serde_json::from_str(&raw)
            .map_err(|e| format!("parsing criteria JSON '{}': {e}", crit_path.display()))?;
        apply_optional_cli_overrides(&mut spec, cmd);
        spec.validate().map_err(|e| e.to_string())?;
        return Ok(spec);
    }
    let query = cmd
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "either --criteria <json> or non-empty --query <topic> is required".to_owned()
        })?;
    let slug = validate_safe_slug(&slugify_safe(query)).map_err(|e| e.to_string())?;
    let make_ac = |id: &str, title: &str, needle: &str| ResearchCriterion {
        id: id.to_owned(),
        title: title.to_owned(),
        criterion: CriterionSpec {
            id: id.to_owned(),
            revision: "v1".to_owned(),
            alternatives: vec![CriterionAlternative {
                id: "main".to_owned(),
                atoms: vec![CriterionAtom {
                    id: format!("{id}-req"),
                    text: needle.to_owned(),
                    effect: AtomEffect::Require,
                    quantity: None,
                }],
            }],
        },
        search_hints: vec![needle.to_owned()],
    };
    let mut spec = ResearchSpec {
        task_id: format!("research-{slug}"),
        topic: query.to_owned(),
        scope: "workspace-research".to_owned(),
        criteria: vec![
            make_ac("ac1", "Core definition and mechanism", query),
            make_ac("ac2", "Empirical benchmarks or trade-offs", "trade-off"),
            make_ac("ac3", "Known limitations or edge cases", "limitation"),
        ],
        budget: ResearchBudget::default(),
        alpha: default_alpha(),
    };
    apply_optional_cli_overrides(&mut spec, cmd);
    spec.validate().map_err(|e| e.to_string())?;
    Ok(spec)
}

fn load_dlp_engine(policy_path: Option<&Path>) -> Result<DlpEngine, String> {
    let policy = match policy_path {
        Some(p) => {
            let raw = read_regular_file_to_string_nofollow(p, MAX_CLI_JSON_BYTES, "DLP policy")?;
            parse_policy_yaml(&raw).map_err(|e| format!("parsing DLP policy: {e}"))?
        }
        None => GardenerPolicy::default(),
    };
    DlpEngine::compile(&policy.dlp).map_err(|e| format!("compiling DLP rules: {e}"))
}

fn build_backend(cmd: &ResearchCmd) -> Result<ResearchBackend, String> {
    if cmd.local_only {
        return Ok(ResearchBackend::LocalOnly);
    }
    if let Some(ref fix_path) = cmd.fixtures {
        let raw = read_regular_file_to_string_nofollow(
            fix_path,
            MAX_CLI_JSON_BYTES,
            "research fixtures",
        )?;
        let port = FixtureResearchPort::from_json_str(&raw).map_err(|e| e.to_string())?;
        return Ok(ResearchBackend::Fixture(Arc::new(port)));
    }
    let Some(ref endpoint) = cmd.search_endpoint else {
        return Err(
            "specify one research transport: --local-only, --fixtures <json>, or --search-endpoint <https://...>"
                .to_owned(),
        );
    };
    validate_search_endpoint(endpoint).map_err(|e| e.to_string())?;
    let api_key = match cmd.search_key_file.as_deref() {
        Some(p) => Some(RedactedSecret::from_file_nofollow(p).map_err(|e| e.to_string())?),
        None => None,
    };
    let search = HttpsSearchClient::new(endpoint, cmd.search_provider.into(), api_key)
        .map_err(|e| e.to_string())?;
    let fetch = HttpsFetchClient::new().map_err(|e| e.to_string())?;
    Ok(ResearchBackend::Live {
        search: Arc::new(search),
        fetch: Arc::new(fetch),
    })
}

fn resolve_target_repo(
    snap: &tb_app::VaultSnapshot,
    explicit: Option<&str>,
) -> Result<String, String> {
    if let Some(r) = explicit {
        let Some(meta) = snap.members.get(r) else {
            return Err(format!("unknown --repo '{r}' in workspace"));
        };
        let role = meta.role.to_ascii_lowercase();
        if !matches!(role.as_str(), "own" | "primary" | "editable") {
            return Err(format!(
                "refusing research writeback into non-writable repo '{r}' (role='{}')",
                meta.role
            ));
        }
        return Ok(r.to_owned());
    }
    tb_app::ingest::resolve_default_writable_repo(snap).map_err(|e| e.to_string())
}
