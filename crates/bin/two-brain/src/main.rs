//! Composition root producing the single `2brain` binary (MIT).

mod backup;
mod bench;
mod cmd_analytics;
mod cmd_daemon;
mod cmd_experiment_sleep;
mod cmd_extract;
#[cfg(feature = "research")]
mod cmd_research;
#[cfg(feature = "research")]
mod cmd_research_writeback;
mod cmd_sleep;
mod cmd_sleep_activity;
mod cmd_sleep_apply;
mod cmd_sleep_store;
mod cmd_workflows;
mod daemon_log;
mod doctor;
mod doctor_quarantine;
mod doctor_tombstones;
mod enrich;
#[cfg(feature = "gardener")]
mod enrich_llm;
mod env_config;
mod eval_common;
#[cfg(feature = "gardener")]
mod garden;
mod guide;
mod ingest;
mod init;
mod ipc_cli;
#[cfg_attr(
    not(any(feature = "gardener", feature = "research")),
    expect(
        dead_code,
        reason = "rehearsal promoted to default build in Wave 48B for Wave 48C sleep CLI"
    )
)]
mod rehearsal;
mod schema_cmd;
#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{CommandFactory, Parser, Subcommand};

use cmd_daemon::{DaemonCommand, HybridCliArgs};
pub(crate) use cmd_daemon::{
    MAX_CLI_JSON_BYTES, MAX_ENRICH_CACHE_BYTES, read_regular_file_to_string_nofollow,
    read_regular_file_to_string_nofollow_optional,
};

#[derive(Debug, Parser)]
#[command(
    name = "2brain",
    version,
    about = "Single-binary typed knowledge graph and MCP 2.0 server (MIT)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, clap::Args)]
pub(crate) struct ActualizeCmd {
    /// Path to the workspace directory.
    path: PathBuf,
    /// Optional repository slug filter (`Rule #18` isolation).
    #[arg(long = "repo")]
    repo: Option<String>,
    /// Optional ISO-8601 date (`YYYY-MM-DD`) for temporal claims & decay evaluation.
    #[arg(long = "as-of")]
    as_of: Option<String>,
    /// Optional baseline Git ref (e.g. `HEAD~5`) for change-driven decay comparison.
    #[arg(long = "from-ref")]
    from_ref: Option<String>,
    /// Maximum queued items to return (`1..=200`, default `25`).
    #[arg(long = "limit", default_value_t = 25)]
    limit: usize,
    /// Maximum `ReTree` inbound dependency cascade hops (`0..=4`, default `2`).
    #[arg(long = "max-cascade-hops", default_value_t = 2)]
    max_cascade_hops: usize,
    /// Emit machine-readable JSON (`2brain.actualization/v1`).
    #[arg(long = "json")]
    json: bool,
    /// Bypass any running workspace daemon and load the workspace directly in-process.
    #[arg(long = "in-process")]
    in_process: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print build, architecture, and protocol surface details.
    Info {
        /// Emit machine-readable JSON (`2brain.info/v1`) including live MCP catalog counts.
        #[arg(long = "json")]
        json: bool,
    },
    /// Print offline agent guides and done-when checklists (`overview`, `llms`, `search`, `mutate`, `doctor`, `enrich`, `ingest`, `workflows`, `eval`).
    Guide {
        /// Guide topic (defaults to `overview`).
        topic: Option<String>,
        /// List available guide topics.
        #[arg(long = "list")]
        list: bool,
    },
    /// Inspect declarative `--json` output schemas (`2brain.cli-schema/v1`) for CLI commands.
    Schema {
        /// Optional command name (e.g. `doctor`, `health`, `experiment replay-ranker`).
        command: Vec<String>,
        /// Emit machine-readable JSON output (`2brain.cli-schema/v1`).
        #[arg(long = "json", conflicts_with = "fields")]
        json: bool,
        /// Emit compact `path (kind)` field lines with zero JSON boilerplate.
        #[arg(long = "fields", conflicts_with = "json")]
        fields: bool,
    },
    /// Scaffold a new schema-valid 2brain workspace (`workspace.yaml`, starter types, linked notes, optional `git init`).
    Init {
        /// Path to the target workspace directory to create or initialize.
        workspace: PathBuf,
        /// Primary member repository slug (`[a-z0-9][a-z0-9_-]*`, max 64 chars; defaults to sanitized directory name or `vault`).
        #[arg(long = "name")]
        name: Option<String>,
        /// Skip running `git init` in the new workspace.
        #[arg(long = "no-git")]
        no_git: bool,
        /// Overwrite existing scaffold files if `workspace.yaml` or `.2brain/` already exists (never follows symlinks or touches `.git/` or `.2brain/engine/`).
        #[arg(long = "force")]
        force: bool,
        /// Initialize in-repo memory under `.2brain/memory/` inside an existing code repository without modifying existing repository files or re-running `git init`.
        #[arg(long = "in-repo")]
        in_repo: bool,
        /// Emit machine-readable JSON output (`2brain.init/v1`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Emit a deterministic ~500-token Markdown digest of a workspace (scale, active governance, top communities, hubs, diagnostics).
    Wakeup(cmd_analytics::WakeupCliArgs),
    /// Read-only parse, schema validation, CSR graph health, and description quality check on a workspace.
    Check {
        /// Path to the workspace directory.
        path: PathBuf,
        /// List individual notes with missing, weak, or stale (disconnected) frontmatter descriptions.
        #[arg(long = "audit-descriptions")]
        audit_descriptions: bool,
        /// Maximum number of description audit findings to list.
        #[arg(long = "limit", default_value_t = 25)]
        limit: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run structured DAG diagnostics across host, journals, config, schema, 6-class broken links, anchors, content, and graph health, with optional SpeculativeOverlay-verified fixes.
    Doctor {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Optional repository slug to scope diagnostics and fixes.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Filter checks by category (`env`, `journals`, `config`, `schema`, `links`, `content`, `graph`, `governance`) or exact check ID (repeatable).
        #[arg(long = "only")]
        only: Vec<String>,
        /// Apply Tier 1 Safe fixes automatically (stale socket cleanup, permissions, pre-effect outcome recovery, deterministic git-rename/case-drift links).
        #[arg(long = "fix")]
        fix: bool,
        /// Also include Tier 2 Unsafe semantic fixes (high-confidence fuzzy MOC link rewrites); requires `--fix`.
        #[arg(long = "unsafe-fixes")]
        unsafe_fixes: bool,
        /// Preview planned fixes and SpeculativeOverlay monotonicity check without writing to disk.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Treat warnings as errors (exit code 1).
        #[arg(long = "strict")]
        strict: bool,
        /// Maximum detailed findings listed per check (default: 50).
        #[arg(long = "limit", default_value_t = 50)]
        limit: usize,
        /// Optional audit.jsonl path to verify cryptographic hash-chain integrity.
        #[arg(long = "audit-log")]
        audit_log: Option<PathBuf>,
        /// Emit machine-readable JSON (`2brain.doctor/v1`) strictly to stdout.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run InfraNodus & cognitive topology + dual-layer gap analysis on a workspace.
    Analyze {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Number of top-betweenness hubs to mask for Peel-the-Onion.
        #[arg(long = "peel-top-k", default_value_t = 5)]
        peel_top_k: usize,
        /// Maximum rows per section.
        #[arg(long = "limit", default_value_t = 5)]
        limit: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
    /// Audit D03 claims, R14 temporal validity, and Polysingularity contradictions.
    AuditClaims {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Optional ISO-8601 date (`YYYY-MM-DD`) to evaluate temporal validity against.
        #[arg(long = "as-of")]
        as_of: Option<String>,
        /// Maximum conflicts to print.
        #[arg(long = "limit", default_value_t = 25)]
        limit: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
    /// Analyze Hub Fragility (articulation points & overloaded MOC map+satellite splits).
    Fragility {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Maximum fragile hubs to print.
        #[arg(long = "limit", default_value_t = 15)]
        limit: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
    /// Compute transparent multi-axis Vault Health Grade (A-F, Gini degree balance, K-Core depth, HITS authorities).
    Health {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Optional repository slug to scope the grade.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
    /// Surface unexpected rare cross-community bridges and low-degree 2-hop mediators (`2brain.surprising/v1`).
    Surprising {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Optional repository slug to scope community detection and bridge scoring.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Maximum surprising connections to print (default: 15).
        #[arg(long = "limit", default_value_t = 15)]
        limit: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
    /// Detect offline hypothesis-only unlinked prose mentions (`2brain.unlinked-mentions/v1`, ADR-0011).
    Mentions {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Optional repository slug to scope dictionary, scan, DF, and graph distance (Rule #18 isolation).
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Maximum document frequency before C4 anti-hub-collapse rejection (default: 10).
        #[arg(long = "max-df", default_value_t = tb_cognition::DEFAULT_MAX_DF)]
        max_df: usize,
        /// Minimum undirected graph distance between mentioning and target notes (default: 3; excludes d=1 and d=2).
        #[arg(long = "min-distance", default_value_t = tb_cognition::DEFAULT_MIN_GRAPH_DISTANCE)]
        min_distance: usize,
        /// Exclude note paths matching this segment prefix (repeatable; defaults to `templates/` and `ops/sessions/` unless `--include-defaults`).
        #[arg(long = "exclude-prefix", value_name = "PREFIX")]
        exclude_prefix: Vec<String>,
        /// Include default excluded prefixes (`templates/`, `ops/sessions/`).
        #[arg(long = "include-defaults")]
        include_defaults: bool,
        /// Maximum unlinked mentions to return (default: 20).
        #[arg(long = "limit", default_value_t = 20)]
        limit: usize,
        /// Emit machine-readable JSON output (`2brain.unlinked-mentions/v1`).
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
    /// Detect near-duplicate notes via length-stratified LSH + CMS + 64-slot MinHash (`2brain.near-duplicates/v1`).
    Duplicates {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Optional repository slug to scope near-duplicate scanning (Rule #18).
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Minimum estimated Jaccard similarity in `[0.05, 1.0]` (default: 0.65).
        #[arg(long = "min-jaccard", default_value_t = tb_cognition::DEFAULT_MIN_DUPLICATE_JACCARD)]
        min_jaccard: f64,
        /// Maximum near-duplicate pairs to return in `1..=500` (default: 50).
        #[arg(long = "limit", default_value_t = 50)]
        limit: usize,
        /// Emit machine-readable JSON output (`2brain.near-duplicates/v1`).
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
    /// Compute reverse-reachability Epistemic Blast Radius for mutating/renaming/deleting a note.
    BlastRadius {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Member-relative path of the target note.
        target_path: String,
        /// Optional repository slug of the target note (defaults to entry repo).
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Optional repository slug confining traversal and epistemic caveats strictly to one repo.
        #[arg(long = "scope-repo")]
        scope_repo: Option<String>,
        /// Maximum reverse BFS hops (1..=6, default 3).
        #[arg(long = "max-hops", default_value_t = 3)]
        max_hops: usize,
        /// Maximum dependent notes to display.
        #[arg(long = "limit", default_value_t = 50)]
        limit: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
    /// Build prioritized knowledge actualization queue combining source-hash drift, change-driven
    /// decay, contradictions, feedback-reinforced half-life, and `ReTree` cascades (`2brain.actualization/v1`).
    Actualize {
        #[command(flatten)]
        args: ActualizeCmd,
    },
    /// Compute structural & topological Difference Graph (`G(T1) -> G(T2)`) and Change-Driven Decay.
    Diff {
        /// Path to the workspace directory (must be a Git repository).
        path: PathBuf,
        /// Baseline Git ref (e.g. `HEAD~10`, commit SHA, tag).
        from_ref: String,
        /// Optional target Git ref (defaults to live working tree).
        to_ref: Option<String>,
        /// Maximum rows per section.
        #[arg(long = "limit", default_value_t = 10)]
        limit: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run or inspect the Unix-socket workspace daemon.
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
    /// Manage the opt-in ADR-0009 durable outcome registry for a workspace.
    Outcomes {
        #[command(subcommand)]
        command: OutcomesCommand,
    },
    /// Create a SHA-256 verified backup snapshot of a workspace (refuses symlinks and non-empty targets).
    Backup {
        /// Path to the source workspace directory.
        workspace: PathBuf,
        /// Empty or non-existent output directory for the backup bundle.
        #[arg(long = "out")]
        out: PathBuf,
        /// Emit machine-readable JSON summary.
        #[arg(long = "json")]
        json: bool,
    },
    /// Verify a backup's SHA-256 manifest and restore it into a new/empty directory, validating workspace load.
    Restore {
        /// Path to the backup directory containing `manifest.sha256.json`.
        backup: PathBuf,
        /// Empty or non-existent target directory to restore into.
        #[arg(long = "to")]
        to: PathBuf,
        /// Emit machine-readable JSON summary.
        #[arg(long = "json")]
        json: bool,
    },
    /// Create, inspect, list, and CAS-checkpoint durable D08 TaskPackets for cross-client handoff.
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Execute or preview a declarative D09 ProcedureSpec with independent postconditions and D10 RunReceipt.
    Procedure {
        #[command(subcommand)]
        command: ProcedureCommand,
    },
    /// Run G5 evaluation gates (U13 verified experience promotion, U14 paired experiments & diagnostic PPR).
    Experiment {
        #[command(subcommand)]
        command: ExperimentCommand,
    },
    /// Read-only performance benchmark on a workspace (cold load, incremental refresh, BM25, cognitive suite, RSS).
    Bench {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Number of repeated iterations for incremental/search timings.
        #[arg(long = "iterations", default_value_t = 5)]
        iterations: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    /// Offline note enrichment (`keywords`, `search_questions`) with deterministic `(note_hash, model, prompt_version)` cache and G5 evaluation.
    Enrich {
        #[command(subcommand)]
        command: enrich::EnrichCommand,
    },
    /// Autonomous knowledge-base gardener (`dlp`, `hygiene`, `intake`; requires `--features gardener`).
    #[cfg(feature = "gardener")]
    Garden {
        #[command(subcommand)]
        command: garden::GardenCommand,
    },
    /// Bounded 5-phase SPARC deep research with mandatory local recall, ReTree compression, and EvidenceTree e-process (requires `--features research`).
    #[cfg(feature = "research")]
    Research(cmd_research::ResearchCmd),
    /// Convert external sources (.md, .txt, .html, .csv, .json, .jsonl, error-fix logs) into typed Markdown notes with fail-closed schema/link/dedup validation.
    Ingest {
        /// Path to the target workspace directory.
        workspace: PathBuf,
        /// Path to a source file or directory to ingest.
        source: PathBuf,
        /// Destination folder inside the target repo (default: `inbox`).
        #[arg(long = "dest", default_value = "inbox")]
        dest: String,
        /// Target member repository name (defaults to workspace entry repo).
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Default frontmatter `type` when the source lacks one.
        #[arg(long = "type")]
        default_type: Option<String>,
        /// Optional capture date (`YYYY-MM-DD`) stored in frontmatter `captured`.
        #[arg(long = "date")]
        date: Option<String>,
        /// Input format (`auto`, `md`, `txt`, `html`, `csv`, `json`, `jsonl`, `error-fix`).
        #[arg(long = "format", default_value = "auto")]
        format: String,
        /// Downgrade unresolved outgoing `[[wikilinks]]` from hard error to warning.
        #[arg(long = "allow-unresolved-links")]
        allow_unresolved_links: bool,
        /// Downgrade ambiguous stem `[[wikilinks]]` from hard error to warning.
        #[arg(long = "allow-ambiguous-links")]
        allow_ambiguous_links: bool,
        /// Overwrite existing target notes via CAS `write_file`.
        #[arg(long = "refresh")]
        refresh: bool,
        /// Reject notes whose top BM25 near-duplicate score meets or exceeds this threshold.
        #[arg(long = "dedup-threshold")]
        dedup_threshold: Option<f64>,
        /// Validate and report without writing any files.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Emit machine-readable JSON report.
        #[arg(long = "json")]
        json: bool,
    },
    /// Native offline extractors (`error-fixes` from logs/JSONL, `transcript-corrections` from AGY transcripts).
    Extract {
        #[command(subcommand)]
        command: cmd_extract::ExtractCommand,
    },
    /// Repository Sleep Phase consolidation (`run`, `status`, `review`, `accept`, `reject`, `rollback`; CLI-only).
    Sleep {
        #[command(subcommand)]
        command: cmd_sleep::SleepCommand,
    },
    /// Serve MCP 2.0 (2026-07-28 stateless + legacy + SEP-2640 skills + SEP-2663 tasks) over stdio or Streamable HTTP.
    Mcp {
        /// Unix socket path OR workspace directory of a running `2brain daemon` (omit with --in-process or --info).
        socket: Option<PathBuf>,
        /// Load the workspace directly in-process (zero IPC daemon needed).
        #[arg(long = "in-process")]
        in_process: Option<PathBuf>,
        /// Serve MCP 2.0 over Streamable HTTP at `<ip>:<port>` instead of stdio (e.g. `127.0.0.1:8787`).
        #[arg(long = "http")]
        http: Option<SocketAddr>,
        /// Path to a file containing the Bearer auth token for `--http` (alternative to `TWOBRAIN_HTTP_TOKEN` env var).
        #[arg(long = "http-token-file")]
        http_token_file: Option<PathBuf>,
        /// Additional allowed `Host` header entries for `--http` DNS-rebinding protection (repeatable).
        #[arg(long = "http-allow-host")]
        http_allow_hosts: Vec<String>,
        /// Allowed RFC 6454 browser `Origin` entries for `--http` (repeatable; empty rejects all browser origins).
        #[arg(long = "http-allow-origin")]
        http_allow_origins: Vec<String>,
        /// Enable stateful legacy HTTP sessions (`Mcp-Session-Id` + `GET /mcp` SSE) for pre-2026-07-28 clients.
        #[arg(long = "http-legacy-sessions")]
        http_legacy_sessions: bool,
        /// Enable the 11 core mutating tools (fail-closed by default).
        #[arg(long = "allow-mutations")]
        allow_mutations: bool,
        /// Enable repository dependency mutations (implies --allow-mutations).
        #[arg(long = "allow-composition")]
        allow_composition: bool,
        /// Enable workspace member shape mutations (implies --allow-mutations).
        #[arg(long = "allow-workspace-shape")]
        allow_workspace_shape: bool,
        /// Enable the fail-closed inline `tb_ingest` MCP tool (implies --allow-mutations).
        #[arg(long = "allow-ingest")]
        allow_ingest: bool,
        /// Enable the 5 opt-in D08/D09/D10/U8 workflow tools (tb_task_checkpoint, tb_task_resume, tb_task_list, tb_task_next_step, tb_run_procedure).
        #[arg(long = "allow-workflows")]
        allow_workflows: bool,
        /// Acknowledge durable outcome-registry tracking for request_id mutations.
        #[arg(long = "outcome-registry")]
        outcome_registry: bool,
        /// Enable the 16 v2 cognitive & epistemic tools (tb_orient, tb_wakeup, tb_analyze_topology, tb_detect_gaps, tb_audit_bias, tb_audit_contradictions, tb_fragility_report, tb_blast_radius, tb_health_grade, tb_doctor, tb_surprising_connections, tb_actualization_queue, tb_diff_graphs, tb_record_decision, tb_list_decisions, tb_record_feedback).
        #[arg(long = "allow-cognitive")]
        allow_cognitive: bool,
        /// Require a short-lived HMAC risk_ack_token from tb_preview_mutation before destructive high blast-radius mutations (delete_file, rename, rename_type).
        #[arg(long = "require-risk-ack")]
        require_risk_ack: bool,
        /// Optional audit principal label (accepted for client compatibility; not authentication).
        #[arg(long = "principal")]
        principal: Option<String>,
        /// Tool list schema verbosity (`full` (default), `concise` compact typed schemas, or `facade` 2–4 router surface).
        #[arg(long = "tools", default_value = "full")]
        tools: String,
        /// Tool payload representation (`both`, `text`, or `structured`).
        #[arg(long = "payload", default_value = "both")]
        payload: String,
        /// Optional JSON policy file path (revoked_repos, allowed_repos, egress_destination, allow_external_egress, audit_log_path).
        #[arg(long = "policy")]
        policy: Option<PathBuf>,
        /// Optional hash-chained JSONL audit log path for mutations and policy refusals.
        #[arg(long = "audit-log")]
        audit_log: Option<PathBuf>,
        /// Optional hybrid static-embedding reranker flags (only valid with `--in-process` and `--features hybrid-rerank`).
        #[command(flatten)]
        hybrid: Box<HybridCliArgs>,
        /// Print MCP protocol surface and launch information, then exit.
        #[arg(long = "info")]
        info: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum OutcomesCommand {
    /// Enable the opt-in outcome registry fence (`registry.version`) for a workspace.
    Enable {
        /// Path to the workspace directory.
        workspace: PathBuf,
    },
    /// Configure the admission quota (`quota.json`) for a workspace's outcome registry.
    Quota {
        /// Maximum number of live journal records.
        #[arg(long = "max-records")]
        max_records: usize,
        /// Maximum total bytes across live journals and tombstones.
        #[arg(long = "max-bytes")]
        max_bytes: u64,
        /// Path to the workspace directory.
        workspace: PathBuf,
    },
    /// Show enabled state and live journal/tombstone usage for a workspace's outcome registry.
    Status {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run crash-safe startup recovery on pre-effect outcome journals.
    Recover {
        /// Path to the workspace directory.
        workspace: PathBuf,
    },
    /// Compact terminal outcome journals older than `--max-age-secs` into tombstones.
    Compact {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Retention age in seconds before compacting terminal journals (default: 7 days).
        #[arg(long = "max-age-secs", default_value_t = 7 * 24 * 60 * 60)]
        max_age_secs: u64,
    },
    /// Prune oldest tombstones until total tombstone bytes <= `--max-bytes`.
    Prune {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Maximum tombstone bytes to retain.
        #[arg(long = "max-bytes")]
        max_bytes: u64,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum TaskCommand {
    /// Create a new durable D08 TaskPacket (revision 1).
    Create {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Task identifier (`[a-zA-Z0-9_-]{1,64}`).
        #[arg(long = "id")]
        id: String,
        /// Human-readable task title.
        #[arg(long = "title")]
        title: String,
        /// Declared scope repositories (repeatable).
        #[arg(long = "scope-repo")]
        scope_repos: Vec<String>,
        /// Critical obligations in `key=value` form (repeatable, e.g. `--obligation publish=false`).
        #[arg(long = "obligation")]
        obligations: Vec<String>,
        /// Maximum action budget.
        #[arg(long = "max-actions", default_value_t = 16)]
        max_actions: u32,
        /// Maximum token budget.
        #[arg(long = "max-tokens", default_value_t = 32_000)]
        max_tokens: u64,
        /// Principal/client label creating this task.
        #[arg(long = "by", default_value = "cli")]
        by: String,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    /// Show a persisted D08 TaskPacket by id.
    #[command(alias = "resume")]
    Show {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Task identifier.
        id: String,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    /// List persisted D08 TaskPackets in a workspace.
    List {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    /// Optimistically CAS-checkpoint a D08 TaskPacket from a JSON file (`--expected-revision`).
    Checkpoint {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Expected current revision for optimistic concurrency check.
        #[arg(long = "expected-revision")]
        expected_revision: u64,
        /// Path to a JSON file containing the updated TaskPacket.
        #[arg(long = "packet")]
        packet_file: PathBuf,
        /// Explicitly allow dropping critical obligations (default: false).
        #[arg(long = "allow-drop-critical")]
        allow_drop_critical: bool,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run the U8/R13/CV1 bounded investigation controller (`InvestigationSession`) on a persisted
    /// D08 TaskPacket against candidate routes and live scoped workspace content revisions.
    NextStep {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Task identifier.
        id: String,
        /// Path to a JSON file containing an array of CandidateRoute objects.
        #[arg(long = "candidates")]
        candidates_file: PathBuf,
        /// Optional explicit source generation override (defaults to content-bound scoped workspace hash).
        #[arg(long = "source-generation")]
        source_generation: Option<u64>,
        /// Optional scope/policy digest bound into route-exhaustion fingerprints.
        #[arg(long = "policy-digest", default_value = "local")]
        policy_digest: String,
        /// Signal explicit user cancellation (`TerminationReason::UserCancelled`).
        #[arg(long = "cancelled")]
        cancelled: bool,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ProcedureCommand {
    /// Execute or dry-run a declarative D09 ProcedureSpec JSON file and emit a D10 RunReceipt.
    Run {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Path to a `2brain.procedure/v1` JSON specification file.
        spec: PathBuf,
        /// Preview steps without mutating disk (cannot weaken `dry_run: true` in spec).
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Explicit authority grants held by caller (repeatable, e.g. `--grant mutations --grant procedures`).
        #[arg(long = "grant")]
        grants: Vec<String>,
        /// Emit machine-readable JSON RunReceipt.
        #[arg(long = "json")]
        json: bool,
    },
    /// Inspect persisted D10 RunReceipts for a workspace ordered newest-first.
    History {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Maximum number of recent receipts to return (`1..=1000`, default: 20).
        #[arg(long = "limit", default_value_t = 20)]
        limit: usize,
        /// Bypass any running workspace daemon and read `.2brain/engine/runs/` directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
        /// Emit machine-readable JSON (`2brain.run-receipt-history/v1`).
        #[arg(long = "json")]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ExperimentCommand {
    /// Evaluate a U13/AE18 experience promotion candidate JSON (`{lesson, observations, policy}`).
    EvaluateLesson {
        /// Path to the JSON evaluation input file.
        input: PathBuf,
        /// Trusted baseline grants overriding `policy.baseline_grants` from input JSON (repeatable).
        #[arg(long = "baseline-grant")]
        baseline_grants: Vec<String>,
        /// Trusted allowed scopes overriding `policy.allowed_scopes` from input JSON (repeatable).
        #[arg(long = "allowed-scope")]
        allowed_scopes: Vec<String>,
        /// Emit machine-readable JSON report.
        #[arg(long = "json")]
        json: bool,
    },
    /// Evaluate a U14/AE19-20 paired experiment JSON (`{policy, outcomes, null_z_score}`).
    EvaluateArm {
        /// Path to the JSON evaluation input file.
        input: PathBuf,
        /// Emit machine-readable JSON report.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run diagnostic bounded Personalized PageRank (CV4/M23) with duplicate-origin normalization.
    Ppr {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Seed note path(s) (`path` or `repo::path`, repeatable).
        #[arg(long = "seed", required = true)]
        seeds: Vec<String>,
        /// Damping factor alpha in (0, 1).
        #[arg(long = "damping", default_value_t = 0.85)]
        damping: f64,
        /// Maximum iterations.
        #[arg(long = "max-iter", default_value_t = 100)]
        max_iter: usize,
        /// Disable duplicate-origin seed normalization (for ablation comparisons).
        #[arg(long = "no-origin-dedup")]
        no_origin_dedup: bool,
        /// Maximum ranked rows to return.
        #[arg(long = "limit", default_value_t = 20)]
        limit: usize,
        /// Emit machine-readable JSON report.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run isolated U14 hybrid reranker experiment (requires `--features hybrid-rerank`) under the G5 paired gate.
    HybridEval {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Path to a paired query suite JSON (`tasks` with `expected_paths` and `forbidden_top1_paths` for SEM-48).
        #[arg(long = "suite", visible_alias = "tasks")]
        suite: PathBuf,
        /// Optional JSON static embedding table (`{dim, vectors: {token: [f32; dim]}}`); defaults to deterministic subword projection.
        #[arg(long = "model-vectors")]
        model_vectors: Option<PathBuf>,
        /// Semantic blend weight alpha in [0.0, 1.0] (default: 0.25; conflicts with --auto-alpha).
        #[arg(long = "alpha")]
        alpha: Option<f64>,
        /// Derive continuous query-conditioned alpha from QueryClass instead of fixed alpha.
        #[arg(long = "auto-alpha")]
        auto_alpha: bool,
        /// Optional repository slug to scope search queries and document vectors.
        #[arg(long = "repo")]
        repo: Option<String>,
        /// BM25 candidate pool size to rerank.
        #[arg(long = "pool", default_value_t = 32)]
        pool: usize,
        /// Top-k cutoff.
        #[arg(long = "top-k", visible_alias = "k", default_value_t = 5)]
        top_k: usize,
        /// Optional explicit BM25 `min_should_match` applied symmetrically to both arms (e.g. `1` for relaxed paraphrase recall).
        #[arg(long = "min-should-match")]
        min_should_match: Option<usize>,
        /// Disable SEM-48 negation guard (ablation only).
        #[arg(long = "no-negation-guard")]
        no_negation_guard: bool,
        /// Hard RAM ceiling in MiB for model + document vectors.
        #[arg(long = "max-ram-mib", default_value_t = 32)]
        max_ram_mib: usize,
        /// Enable first-stage dense semantic recall + Reciprocal Rank Fusion (RRF) alongside BM25.
        #[arg(long = "semantic-recall")]
        semantic_recall: bool,
        /// Maximum first-stage semantic recall candidates per query (`>= 1`, default: `25`; requires `--semantic-recall`).
        #[arg(long = "recall-top-k")]
        recall_top_k: Option<usize>,
        /// Minimum cosine similarity in `[0.0, 1.0]` for semantic recall admission (default: `0.25`; requires `--semantic-recall`).
        #[arg(long = "recall-min-cos")]
        recall_min_cos: Option<f64>,
        /// Reciprocal Rank Fusion smoothing constant `k > 0` (default: `60.0`; requires `--semantic-recall`).
        #[arg(long = "rrf-k")]
        rrf_k: Option<f64>,
        /// Emit machine-readable JSON report.
        #[arg(long = "json")]
        json: bool,
    },
    /// Run paired G5 evaluation of `tb_context` v2 (kernel-seeded PPR + orthogonal slots + graded fidelity)
    /// against legacy lexical `baseline`, including null-graph Z-score control.
    ContextEval {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Path to a paired query suite JSON (`tasks` with `expected_paths` and `forbidden_top1_paths`).
        #[arg(long = "suite", visible_alias = "tasks")]
        suite: PathBuf,
        /// Maximum notes per context pack.
        #[arg(long = "max-notes", visible_aliases = ["k", "top-k"], default_value_t = 6)]
        max_notes: usize,
        /// Maximum characters per note.
        #[arg(long = "max-chars-per-note", default_value_t = 1200)]
        max_chars_per_note: usize,
        /// Optional overall token budget for v2 graded-fidelity packing.
        #[arg(long = "max-tokens")]
        max_tokens: Option<usize>,
        /// Baseline context strategy (`baseline` or `v2`, default: `baseline`).
        #[arg(long = "baseline-strategy", default_value = "baseline")]
        baseline_strategy: String,
        /// Candidate context strategy (`v2` or `v2_cochange`, default: `v2`).
        #[arg(long = "candidate-strategy", default_value = "v2")]
        candidate_strategy: String,
        /// Skip null-graph Z-score computation (faster iteration; omits `null_z_score`).
        #[arg(long = "skip-null-z")]
        skip_null_z: bool,
        /// Emit machine-readable JSON report (compatible with `2brain experiment evaluate-arm`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Offline deterministic ranker replay (`Kendall tau_b`, `NDCG@K`, `MRR@K`, `Ratio12`)
    /// comparing baseline vs candidate `SearchWeights` / `FreshnessPolicy` under the G5 gate.
    /// Strictly advisory-only: never mutates `workspace.yaml` or `.2brain/repo.yaml`.
    ReplayRanker {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Path to a holdout/feedback task suite JSON (`EvalSuite` format).
        #[arg(long = "tasks", visible_alias = "suite")]
        tasks: PathBuf,
        /// Optional JSON file overriding candidate BM25 field weights (`{body, description, keywords, search_questions, title}`).
        #[arg(long = "candidate-weights")]
        candidate_weights: Option<PathBuf>,
        /// Optional JSON file overriding candidate freshness policy (`{transient_half_life_days, min_transient_time_factor}`).
        #[arg(long = "candidate-freshness")]
        candidate_freshness: Option<PathBuf>,
        /// Optional YAML or JSON file overriding candidate declarative synonym groups (`[[term, ...]]`, `{synonyms: [...]}`, or `{search: {synonyms: [...]}}`).
        #[arg(long = "candidate-synonyms", visible_alias = "synonyms")]
        candidate_synonyms: Option<PathBuf>,
        /// Optional candidate synonym match weight in `(0.0, 1.0]` (default: workspace or `0.45`).
        #[arg(long = "candidate-synonym-weight")]
        candidate_synonym_weight: Option<f64>,
        /// Optional candidate EN+RU conservative stemming toggle (`true` or `false`).
        #[arg(long = "candidate-stemming")]
        candidate_stemming: Option<bool>,
        /// Optional member repository filter (Rule #18 isolation).
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Optional reference date (`YYYY-MM-DD`) for deterministic transient freshness decay.
        #[arg(long = "as-of")]
        as_of: Option<String>,
        /// Top-K cutoff for Kendall tau_b, NDCG@K, and MRR@K.
        #[arg(long = "k", visible_alias = "top-k", default_value_t = 10)]
        k: usize,
        /// Optional explicit BM25 `min_should_match` applied symmetrically to both arms.
        #[arg(long = "min-should-match")]
        min_should_match: Option<usize>,
        /// Ratio12 low-confidence threshold (`score_1 / score_2 < threshold`, default `1.25`).
        #[arg(long = "ratio12-threshold", default_value_t = tb_cognition::DEFAULT_RATIO12_LOW_CONFIDENCE_THRESHOLD)]
        ratio12_threshold: f64,
        /// Emit machine-readable `2brain.ranker-replay/v1` JSON report.
        #[arg(long = "json")]
        json: bool,
    },
    /// Evaluate a Repository Sleep consolidation cycle (`ΔP_t`, 4-gate MCCL cascade, backward-transfer forgetting veto, counterfactual `applied_op_id` attribution; `2brain.sleep-eval/v1`).
    EvalSleep(cmd_experiment_sleep::EvalSleepArgs),
    /// Run pure-Rust `Beta(α, β)` Thompson Sampling Bandit over `T0..T3` cascade tiers from unified `EpisodeObservation` trails (`2brain.bandit/v1`, strictly advisory-only).
    Bandit(cmd_experiment_sleep::BanditArgs),
}

fn run_info_command(json: bool) {
    let catalog = tb_mcp::catalog_summary();
    let features: &[&str] = &[
        #[cfg(feature = "hybrid-rerank")]
        "hybrid-rerank",
        #[cfg(feature = "gardener")]
        "gardener",
        #[cfg(feature = "research")]
        "research",
    ];
    if json {
        let payload = serde_json::json!({
            "schema_version": "2brain.info/v1",
            "version": env!("CARGO_PKG_VERSION"),
            "license": "MIT",
            "architecture": "hexagonal/onion (17 crates, 1 binary)",
            "protocol": "MCP 2026-07-28 (stateless) + legacy + SEP-2640 skills + SEP-2663 tasks",
            "features": features,
            "mcp_catalog": catalog,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
    } else {
        println!(
            "2brain {} (clean-room MIT monorepo)",
            env!("CARGO_PKG_VERSION")
        );
        println!("  architecture hexagonal/onion (17 crates, 1 binary)");
        println!("  protocol     MCP 2026-07-28 (stateless) + legacy + SEP-2640 skills + tasks");
        println!("  layers       domain (0 I/O) -> app (ports) -> adapters -> cli");
        println!(
            "  tools        {}",
            cmd_daemon::format_mcp_info_tools_line(&catalog)
        );
    }
}

fn run_guide_command(topic: Option<String>, list: bool) {
    if list {
        for &t in guide::AVAILABLE_TOPICS {
            println!("{t}");
        }
        return;
    }
    match guide::render_guide(topic.as_deref()) {
        Ok((_, body)) => print!("{body}"),
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    }
}

fn run_actualize_cmd(args: ActualizeCmd) {
    cmd_analytics::run_actualize(cmd_analytics::ActualizeCliArgs {
        path: &args.path,
        repo: args.repo.as_deref(),
        as_of: args.as_of.as_deref(),
        from_ref: args.from_ref.as_deref(),
        limit: args.limit,
        max_cascade_hops: args.max_cascade_hops,
        json_out: args.json,
        in_process: args.in_process,
    });
}

fn exit_if_nonzero(code: i32) {
    if code != 0 {
        std::process::exit(code);
    }
}

fn dispatch_daemon(command: DaemonCommand) {
    match command {
        DaemonCommand::Start { workspace, hybrid } => {
            cmd_daemon::run_daemon_start(&workspace, &hybrid)
        }
        DaemonCommand::Status { workspace } => cmd_daemon::run_daemon_status(&workspace),
    }
}

fn is_broken_pipe_stdout_panic(msg: &str) -> bool {
    if !msg.contains("failed printing to stdout") {
        return false;
    }
    msg.contains("Broken pipe") || msg.contains("os error 32")
}

/// Exit silently with code 0 when a downstream pipe closes stdout (`EPIPE` / `BrokenPipe`),
/// preventing `println!` / `print!` across CLI commands from panicking with exit code `101`.
fn install_broken_pipe_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("");
        if is_broken_pipe_stdout_panic(msg) {
            std::process::exit(0);
        }
        default_hook(info);
    }));
}

fn main() {
    install_broken_pipe_hook();
    dispatch_cli(Cli::parse());
}

fn dispatch_cli(cli: Cli) {
    match cli.command {
        Command::Info { json } => run_info_command(json),
        Command::Guide { topic, list } => run_guide_command(topic, list),
        Command::Schema {
            command,
            json,
            fields,
        } => {
            schema_cmd::run_schema_command(&Cli::command(), &command, json, fields);
        }
        Command::Init {
            workspace,
            name,
            no_git,
            force,
            in_repo,
            json,
        } => exit_if_nonzero(init::run_init(&init::InitCliArgs {
            workspace,
            name,
            no_git,
            force,
            in_repo,
            json,
        })),
        Command::Wakeup(args) => cmd_analytics::run_wakeup(&args),
        Command::Check {
            path,
            audit_descriptions,
            limit,
            json,
        } => cmd_analytics::run_check(&path, audit_descriptions, limit, json),
        Command::Doctor {
            path,
            repo,
            only,
            fix,
            unsafe_fixes,
            dry_run,
            strict,
            limit,
            audit_log,
            json,
        } => exit_if_nonzero(doctor::run_doctor(&doctor::DoctorCliArgs {
            path,
            repo,
            only,
            fix,
            unsafe_fixes,
            dry_run,
            strict,
            limit,
            audit_log,
            json,
        })),
        Command::Analyze {
            path,
            peel_top_k,
            limit,
            json,
            in_process,
        } => cmd_analytics::run_analyze(&path, peel_top_k, limit, json, in_process),
        Command::AuditClaims {
            path,
            as_of,
            limit,
            json,
            in_process,
        } => {
            cmd_analytics::run_audit_claims(&path, as_of.as_deref(), limit, json, in_process);
        }
        Command::Fragility {
            path,
            limit,
            json,
            in_process,
        } => cmd_analytics::run_fragility(&path, limit, json, in_process),
        Command::Health {
            path,
            repo,
            json,
            in_process,
        } => cmd_analytics::run_health(&path, repo.as_deref(), json, in_process),
        Command::Surprising {
            path,
            repo,
            limit,
            json,
            in_process,
        } => cmd_analytics::run_surprising(&path, repo.as_deref(), limit, json, in_process),
        Command::Mentions {
            path,
            repo,
            max_df,
            min_distance,
            exclude_prefix,
            include_defaults,
            limit,
            json,
            in_process,
        } => cmd_analytics::run_mentions(
            &path,
            repo.as_deref(),
            max_df,
            min_distance,
            &exclude_prefix,
            include_defaults,
            limit,
            json,
            in_process,
        ),
        Command::Duplicates {
            path,
            repo,
            min_jaccard,
            limit,
            json,
            in_process,
        } => cmd_analytics::run_duplicates(
            &path,
            repo.as_deref(),
            min_jaccard,
            limit,
            json,
            in_process,
        ),
        Command::BlastRadius {
            path,
            target_path,
            repo,
            scope_repo,
            max_hops,
            limit,
            json,
            in_process,
        } => cmd_analytics::run_blast_radius(
            &path,
            &target_path,
            repo.as_deref(),
            scope_repo.as_deref(),
            max_hops,
            limit,
            json,
            in_process,
        ),
        Command::Actualize { args } => run_actualize_cmd(args),
        Command::Diff {
            path,
            from_ref,
            to_ref,
            limit,
            json,
        } => cmd_analytics::run_diff(&path, &from_ref, to_ref.as_deref(), limit, json),
        Command::Daemon { command } => dispatch_daemon(command),
        Command::Outcomes { command } => cmd_workflows::run_outcomes_command(command),
        Command::Backup {
            workspace,
            out,
            json,
        } => backup::run_backup(&workspace, &out, json),
        Command::Restore { backup, to, json } => backup::run_restore(&backup, &to, json),
        Command::Task { command } => cmd_workflows::run_task_command(command),
        Command::Procedure { command } => cmd_workflows::run_procedure_command(command),
        Command::Experiment { command } => cmd_workflows::run_experiment_command(command),
        Command::Bench {
            path,
            iterations,
            json,
        } => bench::run_bench(&path, iterations, json),
        Command::Enrich { command } => enrich::run_enrich_command(command),
        #[cfg(feature = "gardener")]
        Command::Garden { command } => garden::run_garden_command(command),
        #[cfg(feature = "research")]
        Command::Research(cmd) => cmd_research::run_research(cmd),
        Command::Ingest {
            workspace,
            source,
            dest,
            repo,
            default_type,
            date,
            format,
            allow_unresolved_links,
            allow_ambiguous_links,
            refresh,
            dedup_threshold,
            dry_run,
            json,
        } => ingest::run_ingest(ingest::IngestCliArgs {
            workspace,
            source,
            dest,
            repo,
            default_type,
            date,
            format,
            allow_unresolved_links,
            allow_ambiguous_links,
            refresh,
            dedup_threshold,
            dry_run,
            as_json: json,
        }),
        Command::Extract { command } => cmd_extract::run_extract(command),
        Command::Sleep { command } => cmd_sleep::run_sleep(command),
        Command::Mcp {
            socket,
            in_process,
            http,
            http_token_file,
            http_allow_hosts,
            http_allow_origins,
            http_legacy_sessions,
            allow_mutations,
            allow_composition,
            allow_workspace_shape,
            allow_ingest,
            allow_workflows,
            outcome_registry,
            allow_cognitive,
            require_risk_ack,
            principal,
            tools,
            payload,
            policy: policy_file,
            audit_log,
            hybrid,
            info,
        } => cmd_daemon::run_mcp_command(cmd_daemon::McpLaunchArgs {
            socket,
            in_process,
            http,
            http_token_file,
            http_allow_hosts,
            http_allow_origins,
            http_legacy_sessions,
            allow_mutations,
            allow_composition,
            allow_workspace_shape,
            allow_ingest,
            allow_workflows,
            outcome_registry,
            allow_cognitive,
            require_risk_ack,
            principal,
            tools,
            payload,
            policy_file,
            audit_log,
            hybrid,
            info,
        }),
    }
}
