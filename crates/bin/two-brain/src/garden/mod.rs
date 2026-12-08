#![cfg(feature = "gardener")]
//! Autonomous knowledge-base gardener CLI
//! (`2brain garden dlp|hygiene|intake|resume|review|bench-judges`).

mod bench_judges;
mod bench_metrics;
mod dlp_hygiene;
mod hygiene_apply;
mod intake;
mod intake_glue;
mod moc;
mod note_runner;
mod providers;
mod rehearsal;
mod review;
mod stage_c_judge;
mod stage_store;

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use tb_app::VaultSnapshot;
use tb_gardener::{DlpEngine, ExecutionMode, FinishKind, GardenerPolicy, parse_policy_yaml};

use bench_judges::{BenchArgs, run_bench_judges};
use dlp_hygiene::{HygieneRunArgs, run_dlp, run_hygiene};
use intake::{IntakeArgs, run_intake};
use review::run_review;

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum GardenModeArg {
    #[value(name = "pure-fsm")]
    PureFsm,
    #[value(name = "fsm-judge")]
    FsmJudge,
    #[value(name = "fsm-judge-llm")]
    FsmJudgeLlm,
}

impl From<GardenModeArg> for ExecutionMode {
    fn from(value: GardenModeArg) -> Self {
        match value {
            GardenModeArg::PureFsm => Self::PureFsm,
            GardenModeArg::FsmJudge => Self::FsmJudge,
            GardenModeArg::FsmJudgeLlm => Self::FsmJudgeLlm,
        }
    }
}

#[derive(Debug, Args)]
pub struct IntakeCommonArgs {
    /// Path to the workspace directory.
    workspace: PathBuf,
    /// Optional `2brain.gardener-policy/v1` YAML policy file.
    #[arg(long = "policy")]
    policy: Option<PathBuf>,
    /// Source folder prefix inside the target repository (default: `inbox`).
    #[arg(long = "dir")]
    dir: Option<String>,
    /// Optional target repository slug (defaults to the single writable workspace member).
    #[arg(long = "repo")]
    repo: Option<String>,
    /// Destination folder inside the target repository for promoted notes (default: `knowledge`).
    #[arg(long = "dest", default_value = "knowledge")]
    dest: String,
    /// Optional maximum number of candidate notes to process.
    #[arg(long = "limit")]
    limit: Option<usize>,
    /// Directory for staged outputs (`staged/`, `checkpoint.jsonl`, `hold.jsonl`).
    #[arg(long = "stage-dir")]
    stage_dir: Option<PathBuf>,
    /// Optional loopback endpoint override (`http://127.0.0.1:...`) for local-only/loopback routing.
    #[arg(long = "local-endpoint")]
    local_endpoint: Option<String>,
    /// Optional cloud HTTPS endpoint override (`https://...`) for cloud-eligible routing.
    #[arg(long = "cloud-endpoint")]
    cloud_endpoint: Option<String>,
    /// Optional path to an API key file (read via `O_NOFOLLOW`).
    #[arg(long = "api-key-file")]
    api_key_file: Option<PathBuf>,
    /// Execution mode (`pure-fsm`, `fsm-judge`, `fsm-judge-llm`).
    #[arg(long = "mode", value_enum, default_value_t = GardenModeArg::FsmJudgeLlm)]
    mode: GardenModeArg,
    /// When `--resume` is set, re-run notes previously parked in `Hold`.
    #[arg(long = "retry-held")]
    retry_held: bool,
    /// Prioritize candidates by unified actualization priority and discourse bridge targets before `--limit`.
    #[arg(long = "prioritize")]
    prioritize: bool,
    /// Write stage-dir `finding.open` draft notes for held and hard-blocked candidates.
    #[arg(long = "emit-findings")]
    emit_findings: bool,
    /// Append `tb_cognition::EpisodeObservation` JSONL records to this path for G5 `evaluate-lesson`.
    #[arg(long = "emit-episodes")]
    emit_episodes: Option<PathBuf>,
    /// Apply staged promotions, MOC updates, and inbox removals after worktree rehearsal.
    #[arg(long = "apply")]
    apply: bool,
    /// Preview staging and decisions without mutating the workspace.
    #[arg(long = "dry-run")]
    dry_run: bool,
    /// Emit machine-readable JSON (`2brain.garden-intake/v1`).
    #[arg(long = "json")]
    json: bool,
}

impl IntakeCommonArgs {
    fn into_intake_args(self, resume: bool) -> IntakeArgs {
        IntakeArgs {
            workspace: self.workspace,
            policy: self.policy,
            dir: self.dir,
            repo: self.repo,
            dest: self.dest,
            limit: self.limit,
            stage_dir: self.stage_dir,
            local_endpoint: self.local_endpoint,
            cloud_endpoint: self.cloud_endpoint,
            api_key_file: self.api_key_file,
            mode: self.mode.into(),
            resume,
            retry_held: self.retry_held,
            prioritize: self.prioritize,
            emit_findings: self.emit_findings,
            emit_episodes: self.emit_episodes,
            apply: self.apply,
            dry_run: self.dry_run,
            as_json: self.json,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum GardenCommand {
    /// Classify workspace notes into HardBlocked / LocalOnly / CloudEligible without leaking secrets (`2brain.garden-dlp/v1`).
    Dlp {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Optional `2brain.gardener-policy/v1` YAML policy file.
        #[arg(long = "policy")]
        policy: Option<PathBuf>,
        /// Optional directory prefix filter (e.g. `inbox`, `knowledge`, or `all`).
        #[arg(long = "dir")]
        dir: Option<String>,
        /// Optional repository slug filter.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Emit machine-readable JSON (`2brain.garden-dlp/v1`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Inspect vault cognitive topology, freshness decay, fragility, contradictions, duplicates,
    /// mentions, bridges, cluster gaps, and unified actualization queue (`2brain.garden-hygiene/v1`).
    Hygiene {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Optional `2brain.gardener-policy/v1` YAML policy file.
        #[arg(long = "policy")]
        policy: Option<PathBuf>,
        /// Optional repository slug filter.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Optional ISO-8601 date (`YYYY-MM-DD`) for temporal claims & decay evaluation.
        #[arg(long = "as-of")]
        as_of: Option<String>,
        /// Optional baseline Git ref (e.g. `HEAD~5`) for change-driven decay comparison.
        #[arg(long = "from-ref")]
        from_ref: Option<String>,
        /// Write generated safe `2brain.procedure/v1` freshness plan to this JSON path (`O_NOFOLLOW`).
        #[arg(long = "emit-procedure")]
        emit_procedure: Option<PathBuf>,
        /// Write stage-dir `finding.open` draft notes for quarantined actualization items.
        #[arg(long = "emit-findings")]
        emit_findings: bool,
        /// Execute safe freshness updates via `run_procedure_scoped` after `evaluate_overlay` check.
        #[arg(long = "apply")]
        apply: bool,
        /// Preview plan generation without mutating workspace notes (overrides `--apply`).
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Emit machine-readable JSON (`2brain.garden-hygiene/v1`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Drive DLP -> GardenerFsm -> judge/LLM cascade -> isolated worktree rehearsal -> atomic promote (`2brain.garden-intake/v1`).
    Intake {
        #[command(flatten)]
        common: IntakeCommonArgs,
        /// Skip notes whose `checkpoint.jsonl` already completed on the exact same content hash.
        #[arg(long = "resume")]
        resume: bool,
    },
    /// Resume an interrupted or `--limit`-bounded gardener run from `checkpoint.jsonl` (`2brain.garden-intake/v1`).
    Resume {
        #[command(flatten)]
        common: IntakeCommonArgs,
    },
    /// Inspect held notes (`hold.jsonl`) and stale-hash holds from a gardener stage directory (`2brain.garden-review/v1`).
    Review {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Optional repository slug.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Stage directory path (defaults to `<workspace>/.2brain/gardener-stage`).
        #[arg(long = "stage-dir")]
        stage_dir: Option<PathBuf>,
        /// Emit machine-readable JSON (`2brain.garden-review/v1`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Benchmark calibrated decision judges head-to-head on a labelled JSON corpus (`2brain.garden-bench-judges/v1`).
    BenchJudges {
        /// Path to labelled JSON corpus (e.g. `labelled.json`).
        labels: PathBuf,
        /// One or more judge specs `<provider>:<model>[:<endpoint_url>]`.
        #[arg(long = "judge", required = true)]
        judges: Vec<String>,
        /// Binary noul probability threshold in `[0.5, 1.0]`.
        #[arg(long = "threshold", default_value_t = 0.7)]
        threshold: f64,
        /// Maximum concurrent requests per judge.
        #[arg(long = "concurrency", default_value_t = 4)]
        concurrency: usize,
        /// Optional limit on evaluated notes.
        #[arg(long = "limit")]
        limit: Option<usize>,
        /// Optional image/PDF/audio/video smoke file (requires `--allow-multimodal-cloud-egress`).
        #[arg(long = "media-smoke")]
        media_smoke: Option<PathBuf>,
        /// Explicit opt-in allowing multimodal attachment egress to cloud judges.
        #[arg(long = "allow-multimodal-cloud-egress")]
        allow_multimodal_cloud_egress: bool,
        /// Optional path to write the full JSON benchmark report.
        #[arg(long = "out")]
        out: Option<PathBuf>,
        /// Emit machine-readable JSON (`2brain.garden-bench-judges/v1`).
        #[arg(long = "json")]
        json: bool,
    },
}

pub fn run_garden_command(command: GardenCommand) {
    match command {
        GardenCommand::Dlp {
            workspace,
            policy,
            dir,
            repo,
            json,
        } => run_dlp(
            &workspace,
            policy.as_deref(),
            dir.as_deref(),
            repo.as_deref(),
            json,
        ),
        GardenCommand::Hygiene {
            workspace,
            policy,
            repo,
            as_of,
            from_ref,
            emit_procedure,
            emit_findings,
            apply,
            dry_run,
            json,
        } => run_hygiene(HygieneRunArgs {
            workspace,
            policy,
            repo,
            as_of,
            from_ref,
            emit_procedure,
            emit_findings,
            apply,
            dry_run,
            as_json: json,
        }),
        GardenCommand::Intake { .. } | GardenCommand::Resume { .. } => dispatch_intake(command),
        GardenCommand::Review {
            workspace,
            repo,
            stage_dir,
            json,
        } => run_review(&workspace, repo.as_deref(), stage_dir.as_deref(), json),
        GardenCommand::BenchJudges {
            labels,
            judges,
            threshold,
            concurrency,
            limit,
            media_smoke,
            allow_multimodal_cloud_egress,
            out,
            json,
        } => run_bench_judges(BenchArgs {
            labels,
            judges,
            threshold,
            concurrency,
            limit,
            media_smoke,
            allow_multimodal_cloud_egress,
            out,
            as_json: json,
        }),
    }
}

fn dispatch_intake(command: GardenCommand) {
    let args = match command {
        GardenCommand::Intake { common, resume } => common.into_intake_args(resume),
        GardenCommand::Resume { common } => common.into_intake_args(true),
        _ => unreachable!(),
    };
    run_intake(args);
}

pub(crate) fn file_stem(rel_path: &str) -> &str {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    name.strip_suffix(".md").unwrap_or(name)
}

pub(crate) fn load_gardener_policy_or_exit(policy_path: Option<&Path>) -> GardenerPolicy {
    let Some(path) = policy_path else {
        return GardenerPolicy::default();
    };
    let raw = crate::read_regular_file_to_string_nofollow(
        path,
        crate::MAX_CLI_JSON_BYTES,
        "gardener policy",
    )
    .unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    match parse_policy_yaml(&raw) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error parsing gardener policy '{}': {err}", path.display());
            std::process::exit(2);
        }
    }
}

pub(crate) fn compile_dlp_or_exit(policy: &GardenerPolicy) -> DlpEngine {
    match DlpEngine::compile(&policy.dlp) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("error compiling DLP rules: {err}");
            std::process::exit(2);
        }
    }
}

pub(crate) fn normalize_dir_filter(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let norm = raw
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_owned();
    if norm.is_empty() || norm == "." {
        return Err(format!(
            "invalid --dir '{raw}': expected 'all' or a path prefix"
        ));
    }
    if norm.eq_ignore_ascii_case("all") {
        return Ok(None);
    }
    Ok(Some(norm))
}

pub(crate) fn path_matches_dir(rel_path: &str, dir_prefix: Option<&str>) -> bool {
    let Some(prefix) = dir_prefix else {
        return true;
    };
    rel_path == prefix
        || rel_path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(crate) fn load_snapshot_or_exit(
    workspace: &Path,
) -> (tb_fs_git::FsWorkspaceStore, VaultSnapshot) {
    match tb_fs_git::load_snapshot(workspace) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    }
}

pub(crate) fn validate_repo_filter_or_exit(snap: &VaultSnapshot, repo: Option<&str>) {
    if let Some(r) = repo
        && !snap.members.contains_key(r)
    {
        eprintln!("error: unknown --repo '{r}' in workspace");
        std::process::exit(2);
    }
}

pub(crate) trait FinishKindLabel {
    fn as_label(&self) -> &'static str;
}

impl FinishKindLabel for FinishKind {
    fn as_label(&self) -> &'static str {
        match self {
            Self::ReadyForApply => "ready_for_apply",
            Self::Hold => "hold",
            Self::Skipped => "skipped",
            Self::HardBlocked => "hard_blocked",
        }
    }
}
