#![cfg(feature = "gardener")]
//! Autonomous knowledge-base gardener CLI (`2brain garden dlp|hygiene|intake`).
//!
//! Pure-domain policy, DLP typestates, sans-IO FSM, cognitive routing, and sanitizers
//! come from `tb-gardener`; HTTP/TLS calls go through `tb-llm`; all file reads/writes
//! enforce single-FD `O_NOFOLLOW` confinement and atomic dirfd replacement.

mod dlp_hygiene;
mod intake;
mod moc;
mod providers;
mod rehearsal;

use std::path::{Path, PathBuf};

use clap::Subcommand;
use tb_app::VaultSnapshot;
use tb_gardener::{DlpEngine, FinishKind, GardenerPolicy, parse_policy_yaml};

use dlp_hygiene::{run_dlp, run_hygiene};
use intake::{IntakeArgs, run_intake};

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
    /// Inspect vault cognitive topology, freshness decay, fragility, and contradictions (`2brain.garden-hygiene/v1`).
    Hygiene {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Optional `2brain.gardener-policy/v1` YAML policy file.
        #[arg(long = "policy")]
        policy: Option<PathBuf>,
        /// Optional repository slug filter.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Emit machine-readable JSON (`2brain.garden-hygiene/v1`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Drive DLP -> GardenerFsm -> Stage C judge -> isolated worktree rehearsal -> atomic promote (`2brain.garden-intake/v1`).
    Intake {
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
        /// Apply staged promotions, MOC updates, and inbox removals after worktree rehearsal.
        #[arg(long = "apply")]
        apply: bool,
        /// Preview staging and decisions without mutating the workspace.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Emit machine-readable JSON (`2brain.garden-intake/v1`).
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
            json,
        } => run_hygiene(&workspace, policy.as_deref(), repo.as_deref(), json),
        GardenCommand::Intake {
            workspace,
            policy,
            dir,
            repo,
            dest,
            limit,
            stage_dir,
            local_endpoint,
            cloud_endpoint,
            api_key_file,
            apply,
            dry_run,
            json,
        } => run_intake(IntakeArgs {
            workspace,
            policy,
            dir,
            repo,
            dest,
            limit,
            stage_dir,
            local_endpoint,
            cloud_endpoint,
            api_key_file,
            apply,
            dry_run,
            as_json: json,
        }),
    }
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
