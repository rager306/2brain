//! Composition root producing the single `2brain` binary (MIT).

mod backup;
mod bench;
mod doctor;
mod enrich;
mod eval_common;
mod guide;
mod ingest;
mod init;
mod ipc_cli;
mod schema_cmd;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Args, CommandFactory, Parser, Subcommand};
use notify::{RecursiveMode, Watcher};
use tb_app::{
    App, AppDispatcher, MAX_STORED_RUN_RECEIPTS, ProcedureSpec, RunReceiptHistory,
    RunReceiptStorePort, TaskStorePort,
};
use tb_contracts::{
    TASK_PACKET_SCHEMA_VERSION, TaskBudget, TaskObligation, TaskPacket, TaskStatus,
};
use tb_ipc::IpcClient;
use tb_journal::{FileOutcomeStore, FileTaskStore, RunReceiptStore};
use tb_mcp::{
    AuditRecorder, EgressPolicy, HttpServerConfig, LaunchPolicy, PayloadMode, ResourceUpdateHub,
    TwoBrainMcp,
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
        /// Emit machine-readable JSON output (`2brain.init/v1`).
        #[arg(long = "json")]
        json: bool,
    },
    /// Emit a deterministic ~500-token Markdown digest of a workspace (scale, active governance, top communities, hubs, diagnostics).
    Wakeup {
        /// Path to the workspace directory.
        path: PathBuf,
        /// Optional repository slug to scope the wakeup digest (Rule #18 isolation).
        #[arg(long = "repo")]
        repo: Option<String>,
        /// Token budget ceiling (default: 500).
        #[arg(long = "max-tokens", default_value_t = 500)]
        max_tokens: usize,
        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
        /// Bypass any running workspace daemon and load the workspace directly in-process.
        #[arg(long = "in-process")]
        in_process: bool,
    },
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
        /// Enable the 15 v2 cognitive & epistemic tools (tb_orient, tb_wakeup, tb_analyze_topology, tb_detect_gaps, tb_audit_bias, tb_audit_contradictions, tb_fragility_report, tb_blast_radius, tb_health_grade, tb_doctor, tb_surprising_connections, tb_diff_graphs, tb_record_decision, tb_list_decisions, tb_record_feedback).
        #[arg(long = "allow-cognitive")]
        allow_cognitive: bool,
        /// Require a short-lived HMAC risk_ack_token from tb_preview_mutation before destructive high blast-radius mutations (delete_file, rename, rename_type).
        #[arg(long = "require-risk-ack")]
        require_risk_ack: bool,
        /// Optional audit principal label (accepted for client compatibility; not authentication).
        #[arg(long = "principal")]
        principal: Option<String>,
        /// Tool list schema verbosity (`full` [default], `concise` compact typed schemas, or `facade` 2–4 router surface).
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

/// Optional CLI flags enabling the resident F16 hybrid reranker with idle-TTL eviction
/// (`--features hybrid-rerank`, off by default).
#[derive(Debug, Clone, Default, Args)]
struct HybridCliArgs {
    /// Path to a JSON static embedding table (`{dim, vectors: {token: [f32; dim]}}`).
    #[arg(long = "hybrid-model")]
    model: Option<PathBuf>,
    /// Semantic blend weight alpha in `[0.0, 1.0]` (default: `0.25`).
    #[arg(long = "hybrid-alpha")]
    alpha: Option<f64>,
    /// Derive continuous query-conditioned alpha from `QueryClass` instead of fixed alpha.
    #[arg(long = "hybrid-auto-alpha")]
    auto_alpha: bool,
    /// BM25 candidate pool size to rerank (default: `32`).
    #[arg(long = "hybrid-pool")]
    pool: Option<usize>,
    /// Idle TTL in seconds before resident F16 document vectors are evicted (`0` disables eviction; default: `1800` = 30m).
    #[arg(long = "hybrid-idle-ttl-secs")]
    idle_ttl_secs: Option<u64>,
    /// Hard RAM ceiling in MiB for static vocabulary + packed F16 document vectors (default: `32`).
    #[arg(long = "hybrid-max-ram-mib")]
    max_ram_mib: Option<usize>,
    /// Disable the `SEM-48` negation polarity guard (ablation only).
    #[arg(long = "hybrid-no-negation-guard")]
    no_negation_guard: bool,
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
}

impl HybridCliArgs {
    fn has_any_flag(&self) -> bool {
        self.model.is_some()
            || self.alpha.is_some()
            || self.auto_alpha
            || self.pool.is_some()
            || self.idle_ttl_secs.is_some()
            || self.max_ram_mib.is_some()
            || self.no_negation_guard
            || self.semantic_recall
            || self.recall_top_k.is_some()
            || self.recall_min_cos.is_some()
            || self.rrf_k.is_some()
    }
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Start the workspace daemon listening on `$2BRAIN_HOME/engine/run/<slug>.sock`.
    Start {
        /// Path to the workspace directory.
        workspace: PathBuf,
        /// Optional hybrid static-embedding reranker flags (`--features hybrid-rerank`).
        #[command(flatten)]
        hybrid: HybridCliArgs,
    },
    /// Print the expected socket path and connectivity status for a workspace.
    Status {
        /// Path to the workspace directory.
        workspace: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum OutcomesCommand {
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
enum TaskCommand {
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
enum ProcedureCommand {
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
enum ExperimentCommand {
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
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Command::Info { json } => {
            let catalog = tb_mcp::catalog_summary();
            let features: &[&str] = &[
                #[cfg(feature = "hybrid-rerank")]
                "hybrid-rerank",
            ];
            if json {
                let payload = serde_json::json!({
                    "schema_version": "2brain.info/v1",
                    "version": env!("CARGO_PKG_VERSION"),
                    "license": "MIT",
                    "architecture": "hexagonal/onion (13 crates, 1 binary)",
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
                println!("  architecture hexagonal/onion (13 crates, 1 binary)");
                println!(
                    "  protocol     MCP 2026-07-28 (stateless) + legacy + SEP-2640 skills + tasks"
                );
                println!("  layers       domain (0 I/O) -> app (ports) -> adapters -> cli");
                println!("  tools        {}", format_mcp_info_tools_line(&catalog));
            }
        }
        Command::Guide { topic, list } => {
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
            json,
        } => {
            let code = init::run_init(&init::InitCliArgs {
                workspace,
                name,
                no_git,
                force,
                json,
            });
            if code != 0 {
                std::process::exit(code);
            }
        }
        Command::Wakeup {
            path,
            repo,
            max_tokens,
            json,
            in_process,
        } => run_wakeup(&path, repo.as_deref(), max_tokens, json, in_process),
        Command::Check {
            path,
            audit_descriptions,
            limit,
            json,
        } => run_check(&path, audit_descriptions, limit, json),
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
        } => {
            let code = doctor::run_doctor(&doctor::DoctorCliArgs {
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
            });
            if code != 0 {
                std::process::exit(code);
            }
        }
        Command::Analyze {
            path,
            peel_top_k,
            limit,
            json,
            in_process,
        } => run_analyze(&path, peel_top_k, limit, json, in_process),
        Command::AuditClaims {
            path,
            as_of,
            limit,
            json,
            in_process,
        } => {
            run_audit_claims(&path, as_of.as_deref(), limit, json, in_process);
        }
        Command::Fragility {
            path,
            limit,
            json,
            in_process,
        } => run_fragility(&path, limit, json, in_process),
        Command::Health {
            path,
            repo,
            json,
            in_process,
        } => run_health(&path, repo.as_deref(), json, in_process),
        Command::Surprising {
            path,
            repo,
            limit,
            json,
            in_process,
        } => run_surprising(&path, repo.as_deref(), limit, json, in_process),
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
        } => run_mentions(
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
        } => run_duplicates(&path, repo.as_deref(), min_jaccard, limit, json, in_process),
        Command::BlastRadius {
            path,
            target_path,
            repo,
            scope_repo,
            max_hops,
            limit,
            json,
            in_process,
        } => run_blast_radius(
            &path,
            &target_path,
            repo.as_deref(),
            scope_repo.as_deref(),
            max_hops,
            limit,
            json,
            in_process,
        ),
        Command::Diff {
            path,
            from_ref,
            to_ref,
            limit,
            json,
        } => run_diff(&path, &from_ref, to_ref.as_deref(), limit, json),
        Command::Daemon { command } => match command {
            DaemonCommand::Start { workspace, hybrid } => run_daemon_start(&workspace, &hybrid),
            DaemonCommand::Status { workspace } => run_daemon_status(&workspace),
        },
        Command::Outcomes { command } => match command {
            OutcomesCommand::Enable { workspace } => {
                let root = tb_journal::outcome_registry_root(&workspace);
                if let Err(err) = tb_journal::enable(&root) {
                    eprintln!("error enabling outcome registry: {err}");
                    std::process::exit(1);
                }
                println!("enabled outcome registry at {}", root.display());
            }
            OutcomesCommand::Quota {
                max_records,
                max_bytes,
                workspace,
            } => {
                let root = tb_journal::outcome_registry_root(&workspace);
                if let Err(err) = tb_journal::configure_quota(&root, max_records, max_bytes) {
                    eprintln!("error configuring outcome quota: {err}");
                    std::process::exit(1);
                }
                println!(
                    "configured outcome quota at {} (max_records={max_records}, max_bytes={max_bytes})",
                    root.display()
                );
            }
            OutcomesCommand::Status { workspace, json } => {
                let root = tb_journal::outcome_registry_root(&workspace);
                let reg = tb_journal::open_registry(&root);
                let enabled = reg.is_enabled();
                let (records, bytes) = if enabled {
                    match reg.usage() {
                        Ok(u) => u,
                        Err(err) => {
                            eprintln!("error reading outcome usage: {err}");
                            std::process::exit(1);
                        }
                    }
                } else {
                    (0, 0)
                };
                if json {
                    let payload = serde_json::json!({
                        "root": root.display().to_string(),
                        "enabled": enabled,
                        "live_records": records,
                        "total_bytes": bytes,
                    });
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&payload).expect("json serialization")
                    );
                } else {
                    println!(
                        "outcomes status ({}): enabled={enabled} live_records={records} total_bytes={bytes}",
                        root.display()
                    );
                }
            }
            OutcomesCommand::Recover { workspace } => {
                match tb_journal::recover_outcome_registry(&workspace) {
                    Ok(rec) => println!(
                        "recovered outcome registry: rejected={} unresolved={} corrupt={}",
                        rec.rejected, rec.unresolved, rec.corrupt
                    ),
                    Err(err) => {
                        eprintln!("error recovering outcome registry: {err}");
                        std::process::exit(1);
                    }
                }
            }
            OutcomesCommand::Compact {
                workspace,
                max_age_secs,
            } => {
                let root = tb_journal::outcome_registry_root(&workspace);
                let reg = tb_journal::open_registry(&root);
                if !reg.is_enabled() {
                    println!("outcome registry is not enabled at {}", root.display());
                    return;
                }
                match reg.compact(Duration::from_secs(max_age_secs)) {
                    Ok(n) => println!("compacted {n} terminal journal(s) at {}", root.display()),
                    Err(err) => {
                        eprintln!("error compacting outcome registry: {err}");
                        std::process::exit(1);
                    }
                }
            }
            OutcomesCommand::Prune {
                workspace,
                max_bytes,
            } => {
                let root = tb_journal::outcome_registry_root(&workspace);
                let reg = tb_journal::open_registry(&root);
                if !reg.is_enabled() {
                    println!("outcome registry is not enabled at {}", root.display());
                    return;
                }
                match reg.prune_tombstones_to(max_bytes) {
                    Ok((removed, freed)) => println!(
                        "pruned {removed} tombstone(s), freed {freed} byte(s) at {}",
                        root.display()
                    ),
                    Err(err) => {
                        eprintln!("error pruning outcome tombstones: {err}");
                        std::process::exit(1);
                    }
                }
            }
        },
        Command::Backup {
            workspace,
            out,
            json,
        } => backup::run_backup(&workspace, &out, json),
        Command::Restore { backup, to, json } => backup::run_restore(&backup, &to, json),
        Command::Task { command } => run_task_command(command),
        Command::Procedure { command } => run_procedure_command(command),
        Command::Experiment { command } => run_experiment_command(command),
        Command::Bench {
            path,
            iterations,
            json,
        } => bench::run_bench(&path, iterations, json),
        Command::Enrich { command } => enrich::run_enrich_command(command),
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
        } => {
            let payload_mode = match PayloadMode::parse(&payload) {
                Ok(m) => m,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let egress = match policy_file {
                Some(ref path) => match load_egress_policy(path) {
                    Ok(p) => Some(p),
                    Err(err) => {
                        eprintln!("error loading --policy '{}': {err}", path.display());
                        std::process::exit(2);
                    }
                },
                None => None,
            };
            let audit_path = audit_log.or_else(|| {
                egress
                    .as_ref()
                    .and_then(|e| e.audit_log_path.as_ref())
                    .map(PathBuf::from)
            });
            let audit: Option<Arc<dyn AuditRecorder>> = audit_path.map(|p| {
                Arc::new(FileAuditAdapter {
                    log: tb_journal::FileAuditLog::new(p),
                }) as Arc<dyn AuditRecorder>
            });
            let tools_mode = match tb_mcp::ToolsMode::parse(&tools) {
                Ok(m) => m,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let effective_mutations =
                allow_mutations || allow_composition || allow_workspace_shape || allow_ingest;
            let policy = LaunchPolicy {
                allow_mutations: effective_mutations,
                allow_composition,
                allow_workspace_shape,
                allow_ingest,
                allow_workflows,
                outcome_registry,
                allow_cognitive,
                require_risk_ack,
                tools_mode,
                payload_mode,
                principal,
                egress,
            };
            if info {
                if hybrid.has_any_flag() {
                    eprintln!("error: --hybrid-* flags cannot be combined with --info");
                    std::process::exit(2);
                }
                let catalog = tb_mcp::catalog_summary();
                println!(
                    "2brain {} (clean-room MIT single binary)",
                    env!("CARGO_PKG_VERSION")
                );
                println!("  tools        {}", format_mcp_info_tools_line(&catalog));
                println!(
                    "  protocol     MCP 2026-07-28 (stateless) + legacy + SEP-2640 skills + SEP-2663 tasks"
                );
                println!("  transports   stdio (default), streamable-http (--http <ip>:<port>)");
                return;
            }
            let http_cfg = match http {
                Some(bind_addr) => {
                    let bearer_token = match resolve_http_token(http_token_file.as_deref()) {
                        Ok(t) => t,
                        Err(err) => {
                            eprintln!("error loading HTTP auth token: {err}");
                            std::process::exit(2);
                        }
                    };
                    let mut cfg = HttpServerConfig::loopback(bind_addr);
                    cfg.bearer_token = bearer_token;
                    cfg.allowed_hosts = http_allow_hosts;
                    cfg.allowed_origins = http_allow_origins;
                    cfg.legacy_session_mode = http_legacy_sessions;
                    if let Err(err) = cfg.validate() {
                        eprintln!("error validating HTTP configuration: {err}");
                        std::process::exit(2);
                    }
                    Some(cfg)
                }
                None => None,
            };
            if let Some(workspace) = in_process {
                run_mcp_in_process(&workspace, policy, http_cfg, audit, &hybrid);
            } else if let Some(target) = socket {
                if hybrid.has_any_flag() {
                    eprintln!(
                        "error: --hybrid-* flags apply to '2brain daemon start' or '2brain mcp --in-process' (not socket proxy mode)"
                    );
                    std::process::exit(2);
                }
                let (resolved_sock, task_store) = if target.is_dir() {
                    match std::fs::canonicalize(&target) {
                        Ok(canonical) => (
                            tb_ipc::socket_path_for(&canonical),
                            Some(Arc::new(FileTaskStore::for_workspace(&canonical))
                                as Arc<dyn TaskStorePort>),
                        ),
                        Err(err) => {
                            eprintln!("error resolving workspace '{}': {err}", target.display());
                            std::process::exit(2);
                        }
                    }
                } else {
                    if policy.allow_workflows {
                        eprintln!(
                            "error: --allow-workflows requires passing a workspace directory (not a raw .sock path) so TaskPacket storage can be opened"
                        );
                        std::process::exit(2);
                    }
                    (target, None)
                };
                run_mcp_over_socket(&resolved_sock, policy, http_cfg, audit, task_store);
            } else {
                eprintln!(
                    "error: pass <socket-or-workspace> or --in-process <workspace> to '2brain mcp'"
                );
                std::process::exit(2);
            }
        }
    }
}

fn reject_empty_repo_flag(flag: &str, value: Option<&str>) {
    if let Some(raw) = value
        && raw.trim().is_empty()
    {
        eprintln!("error: {flag} must not be empty");
        std::process::exit(2);
    }
}

fn run_wakeup(
    path: &std::path::Path,
    repo: Option<&str>,
    max_tokens: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    let clamped_tokens = max_tokens.clamp(128, 4_000);
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("max_tokens".into(), serde_json::json!(clamped_tokens));
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    let out = match ipc_cli::call_read_over_ipc(path, in_process, "wakeup", &ipc_args) {
        ipc_cli::IpcReadOutcome::Ok(val) if val.get("wakeup").is_some() => val,
        ipc_cli::IpcReadOutcome::ClientError(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
        ipc_cli::IpcReadOutcome::Ok(_) | ipc_cli::IpcReadOutcome::Fallback => {
            let (store, snapshot) = match tb_fs_git::load_snapshot(path) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("error loading workspace '{}': {err}", path.display());
                    std::process::exit(1);
                }
            };
            let app = App::new(store, snapshot);
            match app.wakeup_scoped(clamped_tokens, repo) {
                Ok(v) => v,
                Err(
                    err @ (tb_app::AppError::InvalidArguments(_) | tb_app::AppError::NotFound(_)),
                ) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
                Err(err) => {
                    eprintln!("error building wakeup digest: {err}");
                    std::process::exit(1);
                }
            }
        }
    };
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&out).expect("json serialization")
        );
    } else if let Some(md) = out
        .get("wakeup")
        .and_then(|w| w.get("digest"))
        .and_then(serde_json::Value::as_str)
    {
        print!("{md}");
    }
}

fn run_analyze(
    path: &std::path::Path,
    peel_top_k: usize,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("peel_top_k".into(), serde_json::json!(peel_top_k));
    ipc_args.insert("limit".into(), serde_json::json!(limit));
    let (topo, gaps, elapsed_ms, timing_banner) =
        match ipc_cli::call_read_over_ipc(path, in_process, "cli_analyze", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => {
                let parsed = val
                    .as_object_mut()
                    .and_then(|obj| Some((obj.remove("topology")?, obj.remove("gaps")?)))
                    .and_then(|(t, g)| {
                        let topo: tb_cognition::TopologyReport = serde_json::from_value(t).ok()?;
                        let gaps: tb_cognition::GapReport = serde_json::from_value(g).ok()?;
                        Some((topo, gaps))
                    });
                if let Some((topo, gaps)) = parsed {
                    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                    (topo, gaps, elapsed, format!("ipc={elapsed:.1} ms"))
                } else {
                    load_and_run_analyze_in_process(path, peel_top_k, limit)
                }
            }
            ipc_cli::IpcReadOutcome::Fallback => {
                load_and_run_analyze_in_process(path, peel_top_k, limit)
            }
        };

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "topology": topo,
                "gaps": gaps,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }

    println!("2brain analyze ({timing_banner})");
    println!(
        "  graph        nodes={} edges={} communities={} Q={:.4} (null={:.4}±{:.4}, Z={:.2}) NMI={:.3} (min={:.3})",
        topo.node_count,
        topo.edge_count,
        topo.communities.community_count,
        topo.communities.modularity,
        topo.communities.null_mean_modularity,
        topo.communities.null_std_modularity,
        topo.communities.modularity_z_score,
        topo.communities.mean_nmi,
        topo.communities.min_nmi,
    );
    println!("  top_communities:");
    for c in &topo.communities.communities {
        let reps: Vec<&str> = c.representatives.iter().map(|l| l.path.as_str()).collect();
        println!(
            "    #{} size={} ext={} dens={:.3} quadrant={:?} reps={}",
            c.id,
            c.size,
            c.external_edges,
            c.density,
            c.quadrant,
            reps.join(", ")
        );
    }
    println!("  top_gateways (bc/deg):");
    for g in &topo.top_gateways {
        println!(
            "    {} bc={:.4} deg={} ratio={:.4}",
            g.locator.path, g.betweenness, g.degree, g.gateway_ratio
        );
    }
    println!(
        "  peel_the_onion (masked={} residual_communities={}):",
        topo.peel.masked_hubs.len(),
        topo.peel.residual_community_count
    );
    for g in &topo.peel.residual_gateways {
        println!(
            "    {} bc={:.4} deg={} ratio={:.4}",
            g.locator.path, g.betweenness, g.degree, g.gateway_ratio
        );
    }
    println!(
        "  dual_layer_gaps (evaluated={} anti_tautology_filtered={} template_terms_filtered={}):",
        gaps.candidate_pairs_evaluated,
        gaps.filtered_by_anti_tautology,
        gaps.template_terms_filtered
    );
    for gap in &gaps.gaps {
        println!(
            "    [{}] {} <-> {} (sim={:.3}, dist={:?}, terms={})",
            gap.question_id,
            gap.from.path,
            gap.to.path,
            gap.lexical_similarity,
            gap.graph_distance,
            gap.shared_terms.join(",")
        );
    }
    println!("  fragile_hubs (articulation points):");
    for h in &topo.fragile_hubs {
        println!("    {} deg={}", h.locator.path, h.degree);
    }
}

fn load_and_run_analyze_in_process(
    path: &std::path::Path,
    peel_top_k: usize,
    limit: usize,
) -> (
    tb_cognition::TopologyReport,
    tb_cognition::GapReport,
    f64,
    String,
) {
    let load_start = Instant::now();
    let (_, snap) = match tb_fs_git::load_snapshot(path) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace: {err}");
            std::process::exit(1);
        }
    };
    let load_ms = load_start.elapsed().as_secs_f64() * 1000.0;

    let topo_start = Instant::now();
    let topo = tb_cognition::analyze_topology(&snap.graph, peel_top_k, limit);
    let topo_ms = topo_start.elapsed().as_secs_f64() * 1000.0;

    let gap_start = Instant::now();
    let gaps = tb_cognition::detect_structural_gaps(
        &snap.graph,
        &snap.search,
        snap.files.iter().map(|(loc, f)| (loc, f.body())),
        &std::collections::HashSet::new(),
        limit,
    );
    let gap_ms = gap_start.elapsed().as_secs_f64() * 1000.0;
    let total_ms = load_ms + topo_ms + gap_ms;
    (
        topo,
        gaps,
        total_ms,
        format!("load={load_ms:.1} ms, topology={topo_ms:.1} ms, gaps={gap_ms:.1} ms"),
    )
}

fn run_audit_claims(
    path: &std::path::Path,
    as_of: Option<&str>,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    let validated_as_of = match as_of {
        None => None,
        Some(raw) => match tb_cognition::parse_iso_date_prefix(raw) {
            Some(valid) => Some(valid),
            None => {
                eprintln!("error: invalid --as-of date '{raw}' (expected ISO-8601 YYYY-MM-DD)");
                std::process::exit(2);
            }
        },
    };
    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("limit".into(), serde_json::json!(limit));
    if let Some(date) = validated_as_of {
        ipc_args.insert("as_of".into(), serde_json::json!(date));
    }
    let report: tb_cognition::ContradictionAuditReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "audit_contradictions", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("audit_contradictions"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| {
                    let (_, snap) = match tb_fs_git::load_snapshot(path) {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("error loading workspace: {err}");
                            std::process::exit(1);
                        }
                    };
                    let claims = tb_app::extract_claims(&snap);
                    tb_cognition::audit_contradictions(&claims, validated_as_of, limit)
                }),
            ipc_cli::IpcReadOutcome::Fallback => {
                let (_, snap) = match tb_fs_git::load_snapshot(path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("error loading workspace: {err}");
                        std::process::exit(1);
                    }
                };
                let claims = tb_app::extract_claims(&snap);
                tb_cognition::audit_contradictions(&claims, validated_as_of, limit)
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "contradiction_audit": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!("2brain audit-claims ({elapsed_ms:.1} ms)");
    println!(
        "  claims       total={} active={} expired={} not_yet_valid={} not_yet_known={} superseded={} unknown_window={} as_of={}",
        report.temporal_summary.total_claims,
        report.temporal_summary.active,
        report.temporal_summary.expired,
        report.temporal_summary.not_yet_valid,
        report.temporal_summary.not_yet_known,
        report.temporal_summary.superseded,
        report.temporal_summary.unknown_window,
        report.temporal_summary.as_of.as_deref().unwrap_or("none"),
    );
    println!("  conflicts    total={}", report.total_conflicts);
    for c in &report.conflicts {
        println!(
            "    [{}] ({}/{:?}) {}",
            c.conflict_id, c.severity, c.kind, c.explanation
        );
    }
}

fn run_fragility(path: &std::path::Path, limit: usize, json_out: bool, in_process: bool) {
    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("limit".into(), serde_json::json!(limit));
    let report: tb_cognition::FragilityReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "fragility_report", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("fragility_report"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| {
                    let (_, snap) = match tb_fs_git::load_snapshot(path) {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("error loading workspace: {err}");
                            std::process::exit(1);
                        }
                    };
                    let kinds: std::collections::BTreeMap<_, _> = snap
                        .files
                        .iter()
                        .map(|(loc, f)| (loc.clone(), f.declared_type.clone()))
                        .collect();
                    tb_cognition::analyze_fragility(&snap.graph, &kinds, limit)
                }),
            ipc_cli::IpcReadOutcome::Fallback => {
                let (_, snap) = match tb_fs_git::load_snapshot(path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("error loading workspace: {err}");
                        std::process::exit(1);
                    }
                };
                let kinds: std::collections::BTreeMap<_, _> = snap
                    .files
                    .iter()
                    .map(|(loc, f)| (loc.clone(), f.declared_type.clone()))
                    .collect();
                tb_cognition::analyze_fragility(&snap.graph, &kinds, limit)
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "fragility": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!("2brain fragility ({elapsed_ms:.1} ms)");
    println!(
        "  summary      nodes={} edges={} articulation_points={} bridges={} overloaded_hubs={}",
        report.total_nodes,
        report.total_edges,
        report.articulation_point_count,
        report.bridge_edge_count,
        report.overloaded_hub_count
    );
    for h in &report.fragile_hubs {
        let hints: Vec<&str> = h.satellite_hints.iter().map(|l| l.path.as_str()).collect();
        println!(
            "    {} deg={} fragments={} components_created={} bridges_severed={} detached={} largest_island={} action={} hints=[{}]",
            h.locator.path,
            h.degree,
            h.fragmentation_components,
            h.components_created,
            h.inter_community_bridges_severed,
            h.detached_nodes,
            h.largest_detached_island,
            h.recommended_action,
            hints.join(", ")
        );
    }
}

fn run_health(path: &std::path::Path, repo: Option<&str>, json_out: bool, in_process: bool) {
    reject_empty_repo_flag("--repo", repo);
    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    let report: tb_cognition::VaultHealthReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "health_grade", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("health_grade"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| {
                    let (_, snap) = match tb_fs_git::load_snapshot(path) {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("error loading workspace: {err}");
                            std::process::exit(1);
                        }
                    };
                    tb_app::compute_snapshot_health(&snap, repo)
                }),
            ipc_cli::IpcReadOutcome::Fallback => {
                let (_, snap) = match tb_fs_git::load_snapshot(path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("error loading workspace: {err}");
                        std::process::exit(1);
                    }
                };
                tb_app::compute_snapshot_health(&snap, repo)
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "health_grade": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain health: Grade {:?} ({:.1}/100) in {elapsed_ms:.1} ms",
        report.grade, report.score
    );
    println!(
        "  graph        nodes={} edges={} isolated={} broken_links={} ambiguous_links={} schema_errors={} gini={:.3} max_core={}",
        report.node_count,
        report.edge_count,
        report.isolated_count,
        report.broken_links,
        report.ambiguous_links,
        report.schema_errors,
        report.gini_degree,
        report.max_core,
    );
    for ax in &report.axes {
        println!(
            "  axis         {:<18} score={:.1}% weight={:.0}% ({})",
            ax.name,
            ax.score * 100.0,
            ax.effective_weight * 100.0,
            ax.detail
        );
    }
    if !report.omitted_axes.is_empty() {
        println!("  omitted      {}", report.omitted_axes.join(", "));
    }
    if !report.top_authorities.is_empty() {
        println!("  authorities  (HITS auth/(1+hub)):");
        for a in &report.top_authorities {
            println!(
                "    {}::{} ratio={:.3} auth={:.3} hub={:.3} in={} out={}",
                a.locator.repo,
                a.locator.path,
                a.authority_ratio,
                a.authority,
                a.hub,
                a.in_degree,
                a.out_degree
            );
        }
    }
}

fn run_surprising(
    path: &std::path::Path,
    repo: Option<&str>,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    let started = Instant::now();
    let clamped_limit = limit.clamp(1, 200);
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("limit".into(), serde_json::json!(clamped_limit));
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    let report: tb_cognition::SurprisingConnectionsReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "surprising_connections", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("surprising_connections"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| {
                    let (_, snap) = match tb_fs_git::load_snapshot(path) {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("error loading workspace: {err}");
                            std::process::exit(1);
                        }
                    };
                    let comms = tb_cognition::fast_community_map_scoped(&snap.graph, repo);
                    tb_cognition::find_surprising_connections_scoped(
                        &snap.graph,
                        &comms,
                        repo,
                        clamped_limit,
                    )
                }),
            ipc_cli::IpcReadOutcome::Fallback => {
                let (_, snap) = match tb_fs_git::load_snapshot(path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("error loading workspace: {err}");
                        std::process::exit(1);
                    }
                };
                let comms = tb_cognition::fast_community_map_scoped(&snap.graph, repo);
                tb_cognition::find_surprising_connections_scoped(
                    &snap.graph,
                    &comms,
                    repo,
                    clamped_limit,
                )
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "surprising_connections": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain surprising: {} connection(s) across {} communities ({} cross-community edges, {:.1} ms)",
        report.connections.len(),
        report.community_count,
        report.cross_community_edge_count,
        elapsed_ms
    );
    for (idx, conn) in report.connections.iter().enumerate() {
        match &conn.bridge {
            Some(bridge) => println!(
                "  {:>2}. [{:.3}] {}::{} --({}::{})--> {}::{}  ({})",
                idx + 1,
                conn.surprise_score,
                conn.from.repo,
                conn.from.path,
                bridge.repo,
                bridge.path,
                conn.to.repo,
                conn.to.path,
                conn.explanation,
            ),
            None => println!(
                "  {:>2}. [{:.3}] {}::{} <--> {}::{}  ({})",
                idx + 1,
                conn.surprise_score,
                conn.from.repo,
                conn.from.path,
                conn.to.repo,
                conn.to.path,
                conn.explanation,
            ),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI handler mirrors 2brain mentions flags directly"
)]
fn run_mentions(
    path: &std::path::Path,
    repo: Option<&str>,
    max_df: usize,
    min_distance: usize,
    exclude_prefix: &[String],
    include_defaults: bool,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    if max_df < 1 {
        eprintln!("error: --max-df must be >= 1");
        std::process::exit(2);
    }
    if min_distance < 1 {
        eprintln!("error: --min-distance must be >= 1");
        std::process::exit(2);
    }
    if limit < 1 {
        eprintln!("error: --limit must be >= 1");
        std::process::exit(2);
    }
    let mut excludes = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if !include_defaults {
        for &def in tb_cognition::DEFAULT_MENTION_EXCLUDE_PREFIXES {
            if let Some(norm) = tb_cognition::normalize_mention_exclude_prefix(def)
                && seen.insert(norm.clone())
            {
                excludes.push(norm);
            }
        }
    }
    for raw in exclude_prefix {
        let Some(norm) = tb_cognition::normalize_mention_exclude_prefix(raw) else {
            eprintln!(
                "error: invalid --exclude-prefix '{raw}': must contain at least one path segment"
            );
            std::process::exit(2);
        };
        if seen.insert(norm.clone()) {
            excludes.push(norm);
        }
    }

    let started = Instant::now();
    let clamped_limit = limit.clamp(1, 500);
    let mut ipc_args = serde_json::Map::new();
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    ipc_args.insert("max_df".into(), serde_json::json!(max_df));
    ipc_args.insert("min_distance".into(), serde_json::json!(min_distance));
    ipc_args.insert("exclude_prefixes".into(), serde_json::json!(&excludes));
    ipc_args.insert("limit".into(), serde_json::json!(clamped_limit));

    let load_in_process = || {
        let (store, snap) = match tb_fs_git::load_snapshot(path) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error loading workspace: {err}");
                std::process::exit(1);
            }
        };
        if let Some(r) = repo
            && !snap.members.contains_key(r)
        {
            eprintln!("error: unknown --repo '{r}'");
            std::process::exit(2);
        }
        let app = App::new(store, snap);
        let cfg = tb_cognition::UnlinkedMentionConfig {
            repo_filter: repo.map(str::to_owned),
            max_df,
            min_graph_distance: min_distance,
            limit: clamped_limit,
            exclude_prefixes: excludes.clone(),
        };
        match app.detect_unlinked_mentions_report(&cfg, &std::collections::HashSet::new()) {
            Ok((rep, _)) => rep,
            Err(err) => {
                eprintln!("error detecting unlinked mentions: {err}");
                std::process::exit(1);
            }
        }
    };

    let report: tb_cognition::UnlinkedMentionReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "unlinked_mentions", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("unlinked_mentions"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(load_in_process),
            ipc_cli::IpcReadOutcome::Fallback => load_in_process(),
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "unlinked_mentions": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain mentions: {} hypothesis mention(s) (scanned={} excluded={} phrases={} trie_nodes={} filtered_df={} filtered_dist={} suppressed={} reopened={} {:.1} ms)",
        report.mentions.len(),
        report.notes_scanned,
        report.notes_excluded,
        report.dictionary_phrases,
        report.trie_nodes,
        report.filtered_by_max_df,
        report.filtered_by_graph_distance,
        report.suppressed_by_negative_memory,
        report.reopened_questions,
        elapsed_ms
    );
    for (idx, m) in report.mentions.iter().enumerate() {
        let dist_label = m
            .graph_distance
            .map_or_else(|| "disconnected".to_owned(), |d| format!("d={d}"));
        let reopened_tag = if m.reopened { " [reopened]" } else { "" };
        println!(
            "  {:>2}. [{:.3}] {}::{} -> {}::{}  phrase='{}' (occ={} df={} {} q={}){}",
            idx + 1,
            m.score,
            m.from.repo,
            m.from.path,
            m.to.repo,
            m.to.path,
            m.matched_phrase,
            m.occurrence_count,
            m.phrase_df,
            dist_label,
            m.question_id,
            reopened_tag,
        );
    }
}

fn run_duplicates(
    path: &std::path::Path,
    repo: Option<&str>,
    min_jaccard: f64,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    if !min_jaccard.is_finite() || !(0.05..=1.0).contains(&min_jaccard) {
        eprintln!(
            "error: --min-jaccard must be a finite number in [0.05, 1.0] (got {min_jaccard})"
        );
        std::process::exit(2);
    }
    if limit == 0 || limit > tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT {
        eprintln!(
            "error: --limit must be in 1..={} (got {limit})",
            tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT
        );
        std::process::exit(2);
    }

    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    ipc_args.insert("min_jaccard".into(), serde_json::json!(min_jaccard));
    ipc_args.insert("limit".into(), serde_json::json!(limit));

    let load_in_process = || {
        let (store, snap) = match tb_fs_git::load_snapshot(path) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error loading workspace: {err}");
                std::process::exit(1);
            }
        };
        if let Some(r) = repo
            && !snap.members.contains_key(r)
        {
            eprintln!("error: unknown --repo '{r}'");
            std::process::exit(2);
        }
        let app = App::new(store, snap);
        match app.find_duplicates(repo, min_jaccard, limit) {
            Ok((rep, _)) => rep,
            Err(err) => {
                eprintln!("error finding duplicates: {err}");
                std::process::exit(1);
            }
        }
    };

    let report: tb_cognition::DuplicateAuditReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "find_duplicates", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("duplicates"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(load_in_process),
            ipc_cli::IpcReadOutcome::Fallback => load_in_process(),
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "duplicates": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain duplicates: {} pair(s) shown (total_above_threshold={} truncated={} notes_indexed={} min_jaccard={:.2} {:.1} ms)",
        report.pairs.len(),
        report.total_pairs_above_threshold,
        report.truncated,
        report.notes_indexed,
        report.min_jaccard,
        elapsed_ms
    );
    for (idx, p) in report.pairs.iter().enumerate() {
        println!(
            "  {:>2}. [{:.3}] {}::{} <-> {}::{}  (shingles={}/{})",
            idx + 1,
            p.jaccard,
            p.a.repo,
            p.a.path,
            p.b.repo,
            p.b.path,
            p.a_shingles,
            p.b_shingles,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI handler mirrors 2brain blast-radius flags directly"
)]
fn run_blast_radius(
    path: &std::path::Path,
    target_path: &str,
    repo: Option<&str>,
    scope_repo: Option<&str>,
    max_hops: usize,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    reject_empty_repo_flag("--scope-repo", scope_repo);
    let started = Instant::now();
    let clamped_limit = limit.clamp(1, 200);
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("path".into(), serde_json::json!(target_path));
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    if let Some(sr) = scope_repo {
        ipc_args.insert("scope_repo".into(), serde_json::json!(sr));
    }
    ipc_args.insert("max_hops".into(), serde_json::json!(max_hops));
    ipc_args.insert("limit".into(), serde_json::json!(clamped_limit));

    let load_in_process = || {
        let (_, snap) = match tb_fs_git::load_snapshot(path) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error loading workspace: {err}");
                std::process::exit(1);
            }
        };
        let resolved_repo = match repo {
            Some(r) => r.to_owned(),
            None => match snap.members.keys().next() {
                Some(r) => r.clone(),
                None => {
                    eprintln!("error: workspace has no members");
                    std::process::exit(1);
                }
            },
        };
        let target = match tb_contracts::Locator::new(&resolved_repo, target_path) {
            Ok(loc) => loc,
            Err(err) => {
                eprintln!("error: invalid target locator: {err}");
                std::process::exit(2);
            }
        };
        let (broken_refs, ambiguous_stems, _) =
            tb_app::snapshot_link_health_counts(&snap, scope_repo);
        tb_cognition::compute_blast_radius(
            &snap.graph,
            &target,
            max_hops,
            broken_refs,
            ambiguous_stems,
            scope_repo,
            clamped_limit,
        )
    };

    let report: tb_cognition::BlastRadiusReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "blast_radius", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("blast_radius"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(load_in_process),
            ipc_cli::IpcReadOutcome::Fallback => load_in_process(),
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "blast_radius": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    let presence_note = if report.target_present {
        ""
    } else {
        " (target not found)"
    };
    println!(
        "2brain blast-radius {}::{}{} ({elapsed_ms:.1} ms)",
        report.target.repo, report.target.path, presence_note
    );
    println!(
        "  risk         {:?} (lower_bound={}, requires_risk_ack={}, fan_in={}, transitive={}, total={})",
        report.risk_level,
        report.lower_bound,
        report.requires_risk_ack,
        report.fan_in,
        report.transitive_dependents,
        report.total_affected,
    );
    if !report.epistemic_caveats.is_empty() {
        println!("  caveats      {}", report.epistemic_caveats.join(", "));
    }
    for d in &report.dependents {
        println!(
            "    hop={} {:?} {}::{}",
            d.hop, d.edge_kind, d.locator.repo, d.locator.path
        );
    }
}

fn run_diff(
    path: &std::path::Path,
    from_ref: &str,
    to_ref: Option<&str>,
    limit: usize,
    json_out: bool,
) {
    let started = Instant::now();
    let before = match tb_fs_git::load_snapshot_at_git_ref(path, from_ref) {
        Ok(snap) => snap,
        Err(err) => {
            eprintln!("error loading baseline git ref '{from_ref}': {err}");
            std::process::exit(1);
        }
    };
    let after = match to_ref {
        Some(r) => match tb_fs_git::load_snapshot_at_git_ref(path, r) {
            Ok(snap) => snap,
            Err(err) => {
                eprintln!("error loading target git ref '{r}': {err}");
                std::process::exit(1);
            }
        },
        None => match tb_fs_git::load_snapshot(path) {
            Ok((_, snap)) => snap,
            Err(err) => {
                eprintln!("error loading working workspace: {err}");
                std::process::exit(1);
            }
        },
    };
    let before_meta = tb_app::snapshot_node_meta(&before);
    let after_meta = tb_app::snapshot_node_meta(&after);
    let diff = tb_cognition::diff_snapshots(
        &before.graph,
        &before_meta,
        &after.graph,
        &after_meta,
        limit,
    );
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "diff": diff,
                "from_ref": from_ref,
                "to_ref": to_ref.unwrap_or("WORKTREE"),
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain diff {} -> {} ({elapsed_ms:.1} ms)",
        from_ref,
        to_ref.unwrap_or("WORKING_TREE")
    );
    println!(
        "  nodes        +{} -{} ~{} (total {} -> {})",
        diff.added_nodes_count,
        diff.removed_nodes_count,
        diff.modified_nodes_count,
        diff.topology_delta.nodes_before,
        diff.topology_delta.nodes_after,
    );
    println!(
        "  edges        +{} -{} (total {} -> {}, delta_Q={:+.4}, delta_bridges={:+})",
        diff.added_edges_count,
        diff.removed_edges_count,
        diff.topology_delta.edges_before,
        diff.topology_delta.edges_after,
        diff.topology_delta.delta_modularity,
        diff.topology_delta.delta_bridges,
    );
    println!(
        "  decay        candidates={} durable_protected={}",
        diff.decay_candidates.len(),
        diff.durable_protected_count
    );
    for d in &diff.decay_candidates {
        println!(
            "    {} (durable={}): {}",
            d.locator.path, d.durable_kind, d.reason
        );
    }
    println!("  top_movers (betweenness):");
    for m in &diff.top_movers {
        println!(
            "    {} [{}] bc {:.4} -> {:.4} ({:+.4})",
            m.locator.path, m.role, m.bc_before, m.bc_after, m.delta_bc
        );
    }
}

fn run_check(path: &std::path::Path, audit_descriptions: bool, limit: usize, as_json: bool) {
    let started = Instant::now();
    let report_limit = if audit_descriptions { limit } else { 0 };
    let (summary, desc_report) =
        match tb_fs_git::check_workspace_with_descriptions(path, report_limit) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    if as_json {
        let payload = serde_json::json!({
            "repo": summary.repo_name,
            "elapsed_ms": elapsed_ms,
            "corpus": {
                "markdown_files": summary.markdown_files,
                "types_loaded": summary.types_loaded,
            },
            "diagnostics": {
                "schema": summary.schema_diagnostics,
                "broken_links": summary.broken_links,
                "ambiguous_links": summary.ambiguous_links,
                "unresolved_qualified_links": summary.unresolved_qualified_links,
                "utf8_errors": summary.utf8_errors,
                "symlink_refusals": summary.symlink_refusals,
            },
            "graph_shape": summary.shape,
            "graph_health": summary.health,
            "descriptions": desc_report,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }

    println!(
        "2brain check '{}' ({:.1} ms)",
        summary.repo_name, elapsed_ms
    );
    println!(
        "  corpus       {} markdown files, {} types loaded",
        summary.markdown_files, summary.types_loaded
    );
    println!(
        "  diagnostics  {} schema, {} unresolved local links, {} ambiguous links, {} unresolved qualified links, {} utf8 errors, {} symlink refusals",
        summary.schema_diagnostics,
        summary.broken_links,
        summary.ambiguous_links,
        summary.unresolved_qualified_links,
        summary.utf8_errors,
        summary.symlink_refusals
    );
    println!(
        "  graph_shape  nodes={} edges={} (structural={} navigational={}) components={} largest={} isolated={} density={:.2}",
        summary.shape.node_count,
        summary.shape.edge_count,
        summary.shape.edges_structural,
        summary.shape.edges_navigational,
        summary.shape.components,
        summary.shape.largest_component,
        summary.shape.isolated,
        summary.shape.density
    );
    println!(
        "  graph_health cycles={} dead_ends={} sources={} bridges={} articulation_points={} triangles={} transitivity={:.4}",
        summary.health.directed_cycles,
        summary.health.dead_ends,
        summary.health.sources,
        summary.health.bridges.len(),
        summary.health.articulation_points.len(),
        summary.health.triangles,
        summary.health.transitivity
    );
    println!(
        "  descriptions total={} ok={} missing={} weak={} stale={}",
        desc_report.summary.total,
        desc_report.summary.ok,
        desc_report.summary.missing,
        desc_report.summary.weak,
        desc_report.summary.stale
    );
    if audit_descriptions {
        for finding in &desc_report.findings {
            let kind = match finding.kind {
                tb_app::ingest::DescriptionIssueKind::Missing => "missing",
                tb_app::ingest::DescriptionIssueKind::Weak => "weak",
                tb_app::ingest::DescriptionIssueKind::Stale => "stale",
            };
            match &finding.description {
                Some(d) => println!("    [{kind}] {} ({d})", finding.locator.path),
                None => println!("    [{kind}] {}", finding.locator.path),
            }
        }
    }
}

type PublishedSnapshotCursor = (
    tb_contracts::Generation,
    std::collections::BTreeMap<tb_contracts::Locator, tb_contracts::RevisionDigest>,
);

fn snapshot_digest_cursor(snap: &tb_app::VaultSnapshot) -> PublishedSnapshotCursor {
    (
        snap.generation,
        snap.files
            .iter()
            .map(|(loc, f)| (loc.clone(), f.sha256))
            .collect(),
    )
}

fn publish_snapshot_delta(
    app: &App<tb_fs_git::FsWorkspaceStore>,
    last_published: &std::sync::Mutex<PublishedSnapshotCursor>,
    events: &tb_ipc::IpcEventHub,
) {
    let changed = {
        let Ok(mut guard) = last_published.lock() else {
            return;
        };
        let current = app.snapshot();
        if current.generation <= guard.0 {
            return;
        }
        let delta = diff_changed_locators_from_digests(&guard.1, &current);
        *guard = snapshot_digest_cursor(&current);
        delta
    };
    if !changed.is_empty() {
        events.publish_locators(&changed);
    }
}

struct EventNotifyingDispatcher {
    app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    last_published: Arc<std::sync::Mutex<PublishedSnapshotCursor>>,
    events: tb_ipc::IpcEventHub,
}

impl AppDispatcher for EventNotifyingDispatcher {
    fn call_read(
        &self,
        verb: &str,
        args: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, tb_app::AppError> {
        self.app.call_read(verb, args)
    }

    fn call_mutation(
        &self,
        verb: &str,
        args: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<tb_app::IdempotentOutcome, tb_app::AppError> {
        let res = self.app.call_mutation(verb, args);
        let may_have_mutated = match &res {
            Ok(outcome) => !outcome.replayed,
            Err(tb_app::AppError::OutcomeUnknown(_)) => true,
            Err(_) => false,
        };
        if may_have_mutated {
            publish_snapshot_delta(&self.app, &self.last_published, &self.events);
        }
        res
    }

    fn local_snapshot(&self) -> Option<Arc<tb_app::VaultSnapshot>> {
        self.app.local_snapshot()
    }
}

#[cfg(feature = "hybrid-rerank")]
struct PreparedHybridConfig {
    model: Arc<tb_search::hybrid::StaticEmbeddingModel>,
    config: tb_search::hybrid::HybridRerankConfig,
}

const MAX_HYBRID_MODEL_FILE_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB bounded file cap (Rule #16)

fn format_mcp_info_tools_line(catalog: &tb_mcp::CatalogSummary) -> String {
    let core_mut = catalog.mutations + catalog.composition + catalog.workspace_shape;
    format!(
        "{} core ({} read-only, {} mutating) + {} cognitive (--allow-cognitive) + {} ingest (--allow-ingest) + {} workflow (--allow-workflows); modes: full (default) | concise | facade",
        catalog.core_total,
        catalog.readonly,
        core_mut,
        catalog.cognitive,
        catalog.ingest,
        catalog.workflows,
    )
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HybridModelVectorsJson {
    dim: usize,
    vectors: std::collections::BTreeMap<String, Vec<f32>>,
    #[serde(default = "default_true_hybrid")]
    #[cfg_attr(not(feature = "hybrid-rerank"), allow(dead_code))]
    use_char_ngram_fallback: bool,
}

fn default_true_hybrid() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ValidatedSemanticRecallArgs {
    enabled: bool,
    top_k: usize,
    min_cosine: f64,
    rrf_k: f64,
}

fn validate_semantic_recall_args(
    enabled: bool,
    top_k: Option<usize>,
    min_cos: Option<f64>,
    rrf_k: Option<f64>,
) -> Result<ValidatedSemanticRecallArgs, String> {
    if !enabled && (top_k.is_some() || min_cos.is_some() || rrf_k.is_some()) {
        return Err(
            "--recall-top-k, --recall-min-cos, and --rrf-k require --semantic-recall".to_owned(),
        );
    }
    let resolved_top_k = top_k.unwrap_or(25);
    let resolved_min_cos = min_cos.unwrap_or(0.25);
    let resolved_rrf_k = rrf_k.unwrap_or(60.0);
    if resolved_top_k == 0 {
        return Err("invalid --recall-top-k '0' (must be >= 1)".to_owned());
    }
    if !resolved_min_cos.is_finite() || !(0.0..=1.0).contains(&resolved_min_cos) {
        return Err(format!(
            "invalid --recall-min-cos '{resolved_min_cos}' (must be finite in [0.0, 1.0])"
        ));
    }
    if !resolved_rrf_k.is_finite() || resolved_rrf_k <= 0.0 {
        return Err(format!(
            "invalid --rrf-k '{resolved_rrf_k}' (must be finite and > 0.0)"
        ));
    }
    #[cfg(feature = "hybrid-rerank")]
    {
        let cfg = tb_search::hybrid::SemanticRecallConfig {
            enabled,
            top_k: resolved_top_k,
            min_cosine: resolved_min_cos,
            rrf_k: resolved_rrf_k,
        };
        cfg.validate()?;
    }
    Ok(ValidatedSemanticRecallArgs {
        enabled,
        top_k: resolved_top_k,
        min_cosine: resolved_min_cos,
        rrf_k: resolved_rrf_k,
    })
}

#[allow(clippy::too_many_arguments)]
fn validate_hybrid_eval_args(
    alpha: Option<f64>,
    auto_alpha: bool,
    pool: usize,
    max_ram_mib: usize,
    semantic_recall: bool,
    recall_top_k: Option<usize>,
    recall_min_cos: Option<f64>,
    rrf_k: Option<f64>,
) -> Result<(f64, usize, ValidatedSemanticRecallArgs), String> {
    if alpha.is_some() && auto_alpha {
        return Err("--alpha and --auto-alpha cannot be combined".to_owned());
    }
    let resolved_alpha = alpha.unwrap_or(0.25);
    if !resolved_alpha.is_finite() || !(0.0..=1.0).contains(&resolved_alpha) {
        return Err(format!(
            "invalid --alpha '{resolved_alpha}' (must be finite in [0.0, 1.0])"
        ));
    }
    if pool == 0 {
        return Err("invalid --pool '0' (must be >= 1)".to_owned());
    }
    if max_ram_mib == 0 {
        return Err("invalid --max-ram-mib '0' (must be >= 1)".to_owned());
    }
    let max_ram_bytes = max_ram_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| format!("--max-ram-mib '{max_ram_mib}' overflows usize"))?;
    let recall =
        validate_semantic_recall_args(semantic_recall, recall_top_k, recall_min_cos, rrf_k)?;
    Ok((resolved_alpha, max_ram_bytes, recall))
}

pub(crate) const MAX_CLI_JSON_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const MAX_ENRICH_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Open a regular file strictly via single-FD `openat(O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)`
/// and `fstat` regular-file/size checks (Rule #16 / #36 / #39: zero path-to-FD TOCTOU, no symlink
/// traversal, and no FIFO blocking). Returns `Ok(None)` strictly on `ENOENT` (dangling symlinks
/// still fail closed with `ELOOP`).
fn open_regular_file_nofollow_bounded_optional(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<Option<(std::fs::File, u64)>, String> {
    use rustix::fs::{CWD, FileType, Mode, OFlags, fstat, openat};

    let fd = match openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(err) => {
            return Err(format!(
                "error opening {label} '{}' (symlinks are forbidden): {err}",
                path.display()
            ));
        }
    };
    let stat = fstat(&fd)
        .map_err(|err| format!("error inspecting {label} '{}': {err}", path.display()))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(format!(
            "{label} '{}' must be a regular file",
            path.display()
        ));
    }
    if stat.st_size < 0 || (stat.st_size as u64) > max_bytes {
        return Err(format!(
            "{label} '{}' ({} bytes) exceeds {} byte file size cap",
            path.display(),
            stat.st_size,
            max_bytes
        ));
    }
    Ok(Some((std::fs::File::from(fd), stat.st_size as u64)))
}

/// Open a regular file strictly via single-FD `openat(O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)`
/// and `fstat` regular-file/size checks (Rule #16 / #36: zero path-to-FD TOCTOU, no symlink traversal,
/// and no FIFO blocking).
fn open_regular_file_nofollow_bounded(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<(std::fs::File, u64), String> {
    match open_regular_file_nofollow_bounded_optional(path, max_bytes, label)? {
        Some(pair) => Ok(pair),
        None => Err(format!(
            "error opening {label} '{}' (symlinks are forbidden): {}",
            path.display(),
            rustix::io::Errno::NOENT
        )),
    }
}

struct BoundedReader<R> {
    inner: R,
    max_bytes: u64,
    bytes_read: u64,
    label: String,
}

impl<R> BoundedReader<R> {
    fn new(inner: R, max_bytes: u64, label: String) -> Self {
        Self {
            inner,
            max_bytes,
            bytes_read: 0,
            label,
        }
    }
}

impl<R: std::io::Read> std::io::Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        if self.bytes_read > self.max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{} exceeds {} byte file size cap",
                    self.label, self.max_bytes
                ),
            ));
        }
        Ok(n)
    }
}

pub(crate) fn read_regular_file_to_string_nofollow_optional(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<Option<String>, String> {
    use std::io::Read;

    let Some((file, size_hint)) =
        open_regular_file_nofollow_bounded_optional(path, max_bytes, label)?
    else {
        return Ok(None);
    };
    let mut reader = BoundedReader::new(
        file.take(max_bytes.saturating_add(1)),
        max_bytes,
        format!("{label} '{}'", path.display()),
    );
    let mut buf = Vec::with_capacity((size_hint as usize).min(max_bytes as usize));
    reader
        .read_to_end(&mut buf)
        .map_err(|err| format!("error reading {label} '{}': {err}", path.display()))?;
    String::from_utf8(buf).map(Some).map_err(|err| {
        format!(
            "error decoding {label} '{}' as UTF-8: {err}",
            path.display()
        )
    })
}

pub(crate) fn read_regular_file_to_string_nofollow(
    path: &std::path::Path,
    max_bytes: u64,
    label: &str,
) -> Result<String, String> {
    match read_regular_file_to_string_nofollow_optional(path, max_bytes, label)? {
        Some(raw) => Ok(raw),
        None => Err(format!(
            "error opening {label} '{}' (symlinks are forbidden): {}",
            path.display(),
            rustix::io::Errno::NOENT
        )),
    }
}

fn read_prefix_up_to<R: std::io::Read>(
    reader: &mut R,
    max_len: usize,
) -> Result<Vec<u8>, std::io::Error> {
    let mut prefix = vec![0u8; max_len];
    let mut filled = 0usize;
    while filled < max_len {
        match reader.read(&mut prefix[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    prefix.truncate(filled);
    Ok(prefix)
}

#[cfg(any(test, not(feature = "hybrid-rerank")))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "tested directly for legacy JSON path regressions")
)]
fn read_hybrid_model_file_json(
    model_path: &std::path::Path,
) -> Result<HybridModelVectorsJson, String> {
    read_hybrid_model_file_json_with_cap(model_path, MAX_HYBRID_MODEL_FILE_BYTES)
}

#[cfg(any(test, not(feature = "hybrid-rerank")))]
fn read_hybrid_model_file_json_with_cap(
    model_path: &std::path::Path,
    max_bytes: u64,
) -> Result<HybridModelVectorsJson, String> {
    let raw = read_regular_file_to_string_nofollow(model_path, max_bytes, "hybrid model")?;
    let mv: HybridModelVectorsJson = serde_json::from_str(&raw)
        .map_err(|err| format!("error parsing hybrid model JSON: {err}"))?;
    if mv.dim == 0 || mv.vectors.is_empty() {
        return Err("hybrid model JSON must declare dim >= 1 and non-empty vectors".to_owned());
    }
    Ok(mv)
}

/// Validate a hybrid model file (either streaming binary `TBVEC\x00\x01` or legacy JSON) via
/// single-FD `O_NOFOLLOW` open + bounded reader. Used both in `#[cfg(not(feature = "hybrid-rerank"))]`
/// preflight checks and unit tests.
#[cfg_attr(
    feature = "hybrid-rerank",
    cfg_attr(
        not(test),
        expect(dead_code, reason = "used by non-hybrid builds and unit tests")
    )
)]
fn validate_hybrid_model_file_with_cap(
    model_path: &std::path::Path,
    max_bytes: u64,
    max_ram_bytes: usize,
) -> Result<(), String> {
    use std::io::{BufReader, Cursor, Read};

    let (file, size_hint) =
        open_regular_file_nofollow_bounded(model_path, max_bytes, "hybrid model")?;
    let mut reader = BufReader::with_capacity(
        64 * 1024,
        BoundedReader::new(
            file.take(max_bytes.saturating_add(1)),
            max_bytes,
            format!("hybrid model '{}'", model_path.display()),
        ),
    );
    let prefix =
        read_prefix_up_to(&mut reader, tb_search::tbvec::TBVEC_MAGIC_V1.len()).map_err(|err| {
            format!(
                "error reading hybrid model '{}': {err}",
                model_path.display()
            )
        })?;

    if prefix.as_slice() == tb_search::tbvec::TBVEC_MAGIC_V1 {
        let chained = Cursor::new(prefix).chain(reader);
        tb_search::tbvec::validate_tbvec_header_and_stream(chained, max_ram_bytes)
            .map_err(|err| format!("hybrid model TBVEC validation error: {err}"))?;
        return Ok(());
    }
    if prefix.starts_with(b"TBVEC") {
        return Err("unsupported TBVEC format version".to_owned());
    }

    let mut buf = Vec::with_capacity((size_hint as usize).min(max_bytes as usize));
    Cursor::new(prefix)
        .chain(reader)
        .read_to_end(&mut buf)
        .map_err(|err| {
            format!(
                "error reading hybrid model '{}': {err}",
                model_path.display()
            )
        })?;
    let raw = String::from_utf8(buf).map_err(|err| {
        format!(
            "error decoding hybrid model '{}' as UTF-8: {err}",
            model_path.display()
        )
    })?;
    let mv: HybridModelVectorsJson = serde_json::from_str(&raw)
        .map_err(|err| format!("error parsing hybrid model JSON: {err}"))?;
    if mv.dim == 0 || mv.vectors.is_empty() {
        return Err("hybrid model JSON must declare dim >= 1 and non-empty vectors".to_owned());
    }
    Ok(())
}

#[cfg(feature = "hybrid-rerank")]
fn load_hybrid_model_file(
    model_path: &std::path::Path,
    max_ram_bytes: usize,
) -> Result<tb_search::hybrid::StaticEmbeddingModel, String> {
    load_hybrid_model_file_with_cap(model_path, MAX_HYBRID_MODEL_FILE_BYTES, max_ram_bytes)
}

#[cfg(feature = "hybrid-rerank")]
fn load_hybrid_model_file_with_cap(
    model_path: &std::path::Path,
    max_bytes: u64,
    max_ram_bytes: usize,
) -> Result<tb_search::hybrid::StaticEmbeddingModel, String> {
    use std::io::{BufReader, Cursor, Read};

    let (file, size_hint) =
        open_regular_file_nofollow_bounded(model_path, max_bytes, "hybrid model")?;
    let mut reader = BufReader::with_capacity(
        64 * 1024,
        BoundedReader::new(
            file.take(max_bytes.saturating_add(1)),
            max_bytes,
            format!("hybrid model '{}'", model_path.display()),
        ),
    );
    let prefix =
        read_prefix_up_to(&mut reader, tb_search::tbvec::TBVEC_MAGIC_V1.len()).map_err(|err| {
            format!(
                "error reading hybrid model '{}': {err}",
                model_path.display()
            )
        })?;

    if prefix.as_slice() == tb_search::tbvec::TBVEC_MAGIC_V1 {
        // Zero-copy streaming decode straight into the flat f16 slab (0 full-file JSON buffer).
        let chained = Cursor::new(prefix).chain(reader);
        return tb_search::hybrid::StaticEmbeddingModel::from_tbvec_reader(chained, max_ram_bytes)
            .map_err(|err| format!("hybrid model validation error: {err}"));
    }
    if prefix.starts_with(b"TBVEC") {
        return Err("unsupported TBVEC format version".to_owned());
    }

    let mut buf = Vec::with_capacity((size_hint as usize).min(max_bytes as usize));
    Cursor::new(prefix)
        .chain(reader)
        .read_to_end(&mut buf)
        .map_err(|err| {
            format!(
                "error reading hybrid model '{}': {err}",
                model_path.display()
            )
        })?;
    let raw = String::from_utf8(buf).map_err(|err| {
        format!(
            "error decoding hybrid model '{}' as UTF-8: {err}",
            model_path.display()
        )
    })?;
    let mv: HybridModelVectorsJson = serde_json::from_str(&raw)
        .map_err(|err| format!("error parsing hybrid model JSON: {err}"))?;
    if mv.dim == 0 || mv.vectors.is_empty() {
        return Err("hybrid model JSON must declare dim >= 1 and non-empty vectors".to_owned());
    }
    tb_search::hybrid::StaticEmbeddingModel::from_vectors(
        mv.dim,
        mv.vectors,
        mv.use_char_ngram_fallback,
        max_ram_bytes,
    )
    .map_err(|err| format!("hybrid model validation error: {err}"))
}

#[cfg(not(feature = "hybrid-rerank"))]
struct PreparedHybridConfig;

#[cfg(feature = "hybrid-rerank")]
fn prepare_hybrid_cli_config(
    hybrid: &HybridCliArgs,
) -> Result<Option<PreparedHybridConfig>, String> {
    use tb_search::hybrid::{
        DEFAULT_HYBRID_IDLE_TTL_SECS, HybridRerankConfig, SemanticRecallConfig,
    };

    if !hybrid.has_any_flag() {
        return Ok(None);
    }
    let Some(model_path) = hybrid.model.as_deref() else {
        return Err(
            "--hybrid-* / --semantic-recall flags require --hybrid-model <path>".to_owned(),
        );
    };
    if hybrid.alpha.is_some() && hybrid.auto_alpha {
        return Err("--hybrid-alpha and --hybrid-auto-alpha cannot be combined".to_owned());
    }
    let alpha = hybrid.alpha.unwrap_or(0.25);
    if !alpha.is_finite() || !(0.0..=1.0).contains(&alpha) {
        return Err(format!(
            "invalid --hybrid-alpha '{alpha}' (must be finite in [0.0, 1.0])"
        ));
    }
    let pool = hybrid.pool.unwrap_or(32);
    if pool == 0 {
        return Err("invalid --hybrid-pool '0' (must be >= 1)".to_owned());
    }
    let max_ram_mib = hybrid.max_ram_mib.unwrap_or(32);
    if max_ram_mib == 0 {
        return Err("invalid --hybrid-max-ram-mib '0' (must be >= 1)".to_owned());
    }
    let max_ram_bytes = max_ram_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| format!("--hybrid-max-ram-mib '{max_ram_mib}' overflows usize"))?;
    let recall = validate_semantic_recall_args(
        hybrid.semantic_recall,
        hybrid.recall_top_k,
        hybrid.recall_min_cos,
        hybrid.rrf_k,
    )?;
    let idle_ttl_secs = hybrid.idle_ttl_secs.unwrap_or(DEFAULT_HYBRID_IDLE_TTL_SECS);
    let model = load_hybrid_model_file(model_path, max_ram_bytes)?;

    Ok(Some(PreparedHybridConfig {
        model: Arc::new(model),
        config: HybridRerankConfig {
            alpha,
            candidate_pool: pool,
            negation_guard: !hybrid.no_negation_guard,
            auto_alpha: hybrid.auto_alpha,
            max_ram_bytes,
            idle_ttl_secs,
            semantic_recall: SemanticRecallConfig {
                enabled: recall.enabled,
                top_k: recall.top_k,
                min_cosine: recall.min_cosine,
                rrf_k: recall.rrf_k,
            },
        },
    }))
}

#[cfg(not(feature = "hybrid-rerank"))]
fn prepare_hybrid_cli_config(
    hybrid: &HybridCliArgs,
) -> Result<Option<PreparedHybridConfig>, String> {
    if hybrid.has_any_flag() {
        return Err(
            "--hybrid-model / --hybrid-* / --semantic-recall flags require building with `--features hybrid-rerank`"
                .to_owned(),
        );
    }
    Ok(None)
}

#[cfg(feature = "hybrid-rerank")]
fn apply_prepared_hybrid(
    app: &App<tb_fs_git::FsWorkspaceStore>,
    prepared: Option<PreparedHybridConfig>,
) -> Result<Option<u64>, String> {
    let Some(prep) = prepared else {
        return Ok(None);
    };
    let snap = app.snapshot();
    let est =
        tb_search::hybrid::HybridDocVectors::estimated_total_bytes(&prep.model, snap.files.len());
    if est > prep.config.max_ram_bytes {
        return Err(format!(
            "hybrid model + {} workspace notes estimate {est} bytes, exceeding --hybrid-max-ram-mib budget ({} bytes)",
            snap.files.len(),
            prep.config.max_ram_bytes
        ));
    }
    let ttl = prep.config.idle_ttl_secs;
    app.configure_hybrid_reranker(prep.model, prep.config);
    Ok((ttl > 0).then_some(ttl))
}

#[cfg(not(feature = "hybrid-rerank"))]
fn apply_prepared_hybrid(
    _app: &App<tb_fs_git::FsWorkspaceStore>,
    _prepared: Option<PreparedHybridConfig>,
) -> Result<Option<u64>, String> {
    Ok(None)
}

#[cfg(feature = "hybrid-rerank")]
fn spawn_hybrid_idle_sweeper(
    app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    idle_ttl_secs: u64,
) -> tokio::task::JoinHandle<()> {
    let interval_secs = (idle_ttl_secs / 4).clamp(1, 60);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let _ = app.evict_idle_hybrid_vectors();
        }
    })
}

#[cfg(not(feature = "hybrid-rerank"))]
fn spawn_hybrid_idle_sweeper(
    _app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    _idle_ttl_secs: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async {})
}

fn run_daemon_start(workspace: &std::path::Path, hybrid: &HybridCliArgs) {
    // Validate CLI flags & model JSON BEFORE any disk side effects or workspace load.
    let prepared_hybrid = match prepare_hybrid_cli_config(hybrid) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let canonical = match std::fs::canonicalize(workspace) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error resolving workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };
    // Run G4 crash-safe startup recovery (rebuilds usage.json if usage.dirty is present).
    if let Err(err) = tb_journal::recover_outcome_registry(&canonical) {
        eprintln!("error recovering outcome registry: {err}");
        std::process::exit(1);
    }

    let (store, snapshot) = match tb_fs_git::load_snapshot(&canonical) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", canonical.display());
            std::process::exit(1);
        }
    };
    let outcomes = Arc::new(FileOutcomeStore::for_workspace(&canonical));
    let task_store: Arc<dyn TaskStorePort> = Arc::new(FileTaskStore::for_workspace(&canonical));
    let run_receipt_store: Arc<dyn RunReceiptStorePort> =
        Arc::new(RunReceiptStore::for_workspace(&canonical));
    let app = Arc::new(
        App::with_outcomes(store, snapshot, outcomes)
            .with_task_store(task_store)
            .with_run_receipt_store(run_receipt_store),
    );
    let hybrid_sweep_ttl = match apply_prepared_hybrid(&app, prepared_hybrid) {
        Ok(ttl) => ttl,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let sock_path = tb_ipc::socket_path_for(&canonical);
    let event_hub = tb_ipc::IpcEventHub::new();
    let last_published = Arc::new(std::sync::Mutex::new(snapshot_digest_cursor(
        &app.snapshot(),
    )));

    let runtime = build_daemon_runtime();
    let watch_root = canonical.clone();
    let result = runtime.block_on(async move {
        let watch_app = Arc::clone(&app);
        let watch_last = Arc::clone(&last_published);
        let watch_hub = event_hub.clone();
        let (_watcher, refresh_task) = spawn_watcher(
            watch_root,
            Arc::clone(&app),
            Some(Arc::new(move |_loc: &tb_contracts::Locator| {
                publish_snapshot_delta(&watch_app, &watch_last, &watch_hub);
            })),
        );
        let hybrid_sweep_task =
            hybrid_sweep_ttl.map(|ttl| spawn_hybrid_idle_sweeper(Arc::clone(&app), ttl));
        let disp: Arc<dyn AppDispatcher> = Arc::new(EventNotifyingDispatcher {
            app,
            last_published,
            events: event_hub.clone(),
        });
        let res = tb_ipc::serve_unix_socket_with_events(&sock_path, disp, Some(event_hub)).await;
        if let Some(task) = hybrid_sweep_task {
            task.abort();
        }
        refresh_task.abort();
        res
    });
    if let Err(err) = result {
        eprintln!("daemon error: {err}");
        std::process::exit(1);
    }
}

fn run_daemon_status(workspace: &std::path::Path) {
    let canonical = match std::fs::canonicalize(workspace) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error resolving workspace: {err}");
            std::process::exit(1);
        }
    };
    let sock = tb_ipc::socket_path_for(&canonical);
    let client = IpcClient::new(sock.clone());
    match client.call_read("overview", &serde_json::Map::new()) {
        Ok(_) => println!("running: {}", sock.display()),
        Err(_) => {
            println!("stopped: {}", sock.display());
            std::process::exit(4);
        }
    }
}

fn resolve_http_token(token_file: Option<&std::path::Path>) -> Result<Option<String>, String> {
    if let Some(path) = token_file {
        let raw = read_regular_file_to_string_nofollow(path, 64 * 1024, "HTTP token file")?;
        let token = raw.trim_end_matches(['\r', '\n']).to_owned();
        if token.trim().is_empty() {
            return Err(format!("token file '{}' is empty", path.display()));
        }
        return Ok(Some(token));
    }
    match std::env::var("TWOBRAIN_HTTP_TOKEN") {
        Ok(raw) => {
            let token = raw.trim_end_matches(['\r', '\n']).to_owned();
            if token.trim().is_empty() {
                return Err("TWOBRAIN_HTTP_TOKEN is set but empty".to_owned());
            }
            Ok(Some(token))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("TWOBRAIN_HTTP_TOKEN is not valid UTF-8".to_owned())
        }
    }
}

struct FileAuditAdapter {
    log: tb_journal::FileAuditLog,
}

impl AuditRecorder for FileAuditAdapter {
    fn check_ready(&self) -> Result<(), String> {
        self.log
            .check_ready()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn record(
        &self,
        principal: &str,
        tool: &str,
        repo: &str,
        path: &str,
        outcome: &str,
        reason_code: &str,
    ) -> Result<(), String> {
        self.log
            .append(&tb_journal::AuditEntryInput {
                principal,
                tool,
                repo,
                path,
                outcome,
                reason_code,
            })
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

fn load_egress_policy(path: &std::path::Path) -> Result<EgressPolicy, String> {
    let raw = read_regular_file_to_string_nofollow(path, 1024 * 1024, "egress policy")?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

fn run_task_command(command: TaskCommand) {
    match command {
        TaskCommand::Create {
            workspace,
            id,
            title,
            scope_repos,
            obligations,
            max_actions,
            max_tokens,
            by,
            json,
        } => {
            let store = FileTaskStore::for_workspace(&workspace);
            let mut parsed_obs = Vec::with_capacity(obligations.len());
            for raw in &obligations {
                let Some((k, v)) = raw.split_once('=') else {
                    eprintln!("error: invalid --obligation '{raw}' (expected key=value)");
                    std::process::exit(2);
                };
                parsed_obs.push(TaskObligation {
                    key: k.trim().to_owned(),
                    value: v.trim().to_owned(),
                    critical: true,
                });
            }
            let pkt = TaskPacket {
                schema_version: TASK_PACKET_SCHEMA_VERSION.to_owned(),
                task_id: id,
                revision: 0,
                title,
                status: TaskStatus::Open,
                criterion_revision: "2brain.criterion/v1".to_owned(),
                scope_repos,
                obligations: parsed_obs,
                budget: TaskBudget {
                    max_actions,
                    spent_actions: 0,
                    max_tokens,
                    spent_tokens: 0,
                },
                completed_steps: Vec::new(),
                unchecked_steps: Vec::new(),
                rejected_routes: Vec::new(),
                pending_operations: Vec::new(),
                evidence_digests: std::collections::BTreeMap::new(),
                updated_by: by,
                updated_unix: 0,
            };
            match store.create_task(pkt) {
                Ok(saved) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&saved).expect("json serialization")
                        );
                    } else {
                        println!(
                            "created task '{}' rev={} status={:?} obligations={}",
                            saved.task_id,
                            saved.revision,
                            saved.status,
                            saved.obligations.len()
                        );
                    }
                }
                Err(err) => {
                    eprintln!("error creating task: {err}");
                    std::process::exit(1);
                }
            }
        }
        TaskCommand::Show {
            workspace,
            id,
            json,
        } => {
            let store = FileTaskStore::for_workspace(&workspace);
            match store.load_task(&id) {
                Ok(pkt) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&pkt).expect("json serialization")
                        );
                    } else {
                        println!(
                            "task '{}' rev={} status={:?} by={} spent={}/{} actions, {}/{} tokens",
                            pkt.task_id,
                            pkt.revision,
                            pkt.status,
                            pkt.updated_by,
                            pkt.budget.spent_actions,
                            pkt.budget.max_actions,
                            pkt.budget.spent_tokens,
                            pkt.budget.max_tokens
                        );
                    }
                }
                Err(err) => {
                    eprintln!("error loading task '{id}': {err}");
                    std::process::exit(1);
                }
            }
        }
        TaskCommand::List { workspace, json } => {
            let store = FileTaskStore::for_workspace(&workspace);
            match store.list_tasks() {
                Ok(tasks) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&tasks).expect("json serialization")
                        );
                    } else if tasks.is_empty() {
                        println!("no task packets in {}", workspace.display());
                    } else {
                        for pkt in tasks {
                            println!(
                                "{}  rev={}  status={:?}  by={}  title={}",
                                pkt.task_id, pkt.revision, pkt.status, pkt.updated_by, pkt.title
                            );
                        }
                    }
                }
                Err(err) => {
                    eprintln!("error listing tasks: {err}");
                    std::process::exit(1);
                }
            }
        }
        TaskCommand::Checkpoint {
            workspace,
            expected_revision,
            packet_file,
            allow_drop_critical,
            json,
        } => {
            let raw = match read_regular_file_to_string_nofollow(
                &packet_file,
                MAX_CLI_JSON_BYTES,
                "task packet",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let pkt: TaskPacket = match serde_json::from_str(&raw) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error parsing task packet JSON: {err}");
                    std::process::exit(2);
                }
            };
            let task_id = pkt.task_id.clone();
            let store = FileTaskStore::for_workspace(&workspace);
            match store.checkpoint_task(&task_id, expected_revision, pkt, allow_drop_critical, None)
            {
                Ok(saved) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&saved).expect("json serialization")
                        );
                    } else {
                        println!(
                            "checkpointed task '{}' rev={} status={:?}",
                            saved.task_id, saved.revision, saved.status
                        );
                    }
                }
                Err(err) => {
                    eprintln!("error checkpointing task '{task_id}': {err}");
                    std::process::exit(1);
                }
            }
        }
        TaskCommand::NextStep {
            workspace,
            id,
            candidates_file,
            source_generation,
            policy_digest,
            cancelled,
            json,
        } => {
            let store = FileTaskStore::for_workspace(&workspace);
            let pkt = match store.load_task(&id) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error loading task '{id}': {err}");
                    std::process::exit(1);
                }
            };
            const MAX_CANDIDATES_BYTES: u64 = 4 * 1024 * 1024;
            let raw_cands = match read_regular_file_to_string_nofollow(
                &candidates_file,
                MAX_CANDIDATES_BYTES,
                "candidates file",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let candidates: Vec<tb_cognition::CandidateRoute> =
                match serde_json::from_str(&raw_cands) {
                    Ok(c) => c,
                    Err(err) => {
                        eprintln!("error parsing candidates JSON: {err}");
                        std::process::exit(2);
                    }
                };
            let (_, snap) = match std::fs::canonicalize(&workspace)
                .map_err(|e| e.to_string())
                .and_then(|canonical| {
                    tb_fs_git::load_snapshot(&canonical).map_err(|e| e.to_string())
                }) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error loading workspace snapshot: {err}");
                    std::process::exit(1);
                }
            };
            let payload = match tb_app::evaluate_task_next_step(
                &snap,
                &pkt,
                &candidates,
                tb_app::TaskNextStepOptions {
                    source_generation,
                    policy_digest: &policy_digest,
                    cancelled,
                },
            ) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let resolved_gen = payload["source_generation"].as_u64().unwrap_or(0);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).expect("json serialization")
                );
            } else {
                println!(
                    "task '{}' gen={:#x} decision={}",
                    pkt.task_id,
                    resolved_gen,
                    payload["decision"].as_str().unwrap_or("unknown")
                );
            }
        }
    }
}

fn run_procedure_command(command: ProcedureCommand) {
    match command {
        ProcedureCommand::Run {
            workspace,
            spec: spec_path,
            dry_run,
            grants,
            json,
        } => {
            let raw = match read_regular_file_to_string_nofollow(
                &spec_path,
                MAX_CLI_JSON_BYTES,
                "procedure spec",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let mut spec: ProcedureSpec = match serde_json::from_str(&raw) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error parsing procedure spec JSON: {err}");
                    std::process::exit(2);
                }
            };
            if dry_run {
                spec.dry_run = true;
            }
            let canonical = match std::fs::canonicalize(&workspace) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("error resolving workspace '{}': {err}", workspace.display());
                    std::process::exit(1);
                }
            };
            if let Err(err) = tb_journal::recover_outcome_registry(&canonical) {
                eprintln!("error recovering outcome registry: {err}");
                std::process::exit(1);
            }
            let (store, snapshot) = match tb_fs_git::load_snapshot(&canonical) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error loading workspace '{}': {err}", canonical.display());
                    std::process::exit(1);
                }
            };
            let outcomes = Arc::new(FileOutcomeStore::for_workspace(&canonical));
            let run_receipt_store: Arc<dyn RunReceiptStorePort> =
                Arc::new(RunReceiptStore::for_workspace(&canonical));
            let app = App::with_outcomes(store, snapshot, outcomes)
                .with_run_receipt_store(run_receipt_store);
            let grant_refs: Vec<&str> = grants.iter().map(String::as_str).collect();
            match app.run_procedure(&spec, &grant_refs) {
                Ok(receipt) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&receipt).expect("json serialization")
                        );
                    } else {
                        println!(
                            "procedure '{}' dry_run={} operation={} postconditions={} verified_success={} persisted={} receipt={}",
                            receipt.procedure_id,
                            receipt.dry_run,
                            receipt.operation_outcome,
                            receipt.postcondition_outcome,
                            receipt.verified_success,
                            receipt.persisted,
                            &receipt.receipt_sha256[..16]
                        );
                    }
                    if !receipt.dry_run && !receipt.verified_success {
                        std::process::exit(1);
                    }
                }
                Err(err) => {
                    eprintln!("procedure error: {err}");
                    std::process::exit(1);
                }
            }
        }
        ProcedureCommand::History {
            workspace,
            limit,
            in_process,
            json,
        } => {
            if limit == 0 || limit > MAX_STORED_RUN_RECEIPTS {
                eprintln!(
                    "error: invalid --limit ({limit}): expected 1..={MAX_STORED_RUN_RECEIPTS}"
                );
                std::process::exit(2);
            }
            let mut ipc_args = serde_json::Map::new();
            ipc_args.insert("limit".to_owned(), serde_json::json!(limit));
            let history: RunReceiptHistory = match ipc_cli::call_read_over_ipc(
                &workspace,
                in_process,
                "procedure_history",
                &ipc_args,
            ) {
                ipc_cli::IpcReadOutcome::ClientError(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
                ipc_cli::IpcReadOutcome::Ok(val) => {
                    let Some(inner) = val.get("procedure_history") else {
                        eprintln!("error: malformed IPC response for procedure_history");
                        std::process::exit(1);
                    };
                    match serde_json::from_value(inner.clone()) {
                        Ok(h) => h,
                        Err(err) => {
                            eprintln!("error decoding procedure_history IPC payload: {err}");
                            std::process::exit(1);
                        }
                    }
                }
                ipc_cli::IpcReadOutcome::Fallback => {
                    let canonical = match std::fs::canonicalize(&workspace) {
                        Ok(c) => c,
                        Err(err) => {
                            eprintln!("error resolving workspace '{}': {err}", workspace.display());
                            std::process::exit(1);
                        }
                    };
                    let store = RunReceiptStore::for_workspace(&canonical);
                    match store.list_receipts(limit) {
                        Ok(h) => h,
                        Err(err @ tb_app::AppError::InvalidArguments(_)) => {
                            eprintln!("error: {err}");
                            std::process::exit(2);
                        }
                        Err(err) => {
                            eprintln!("procedure history error: {err}");
                            std::process::exit(1);
                        }
                    }
                }
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&history).expect("json serialization")
                );
            } else if history.receipts.is_empty() {
                println!("no persisted run receipts (total=0)");
            } else {
                println!(
                    "run receipts: showing {} of {} (truncated={})",
                    history.receipts.len(),
                    history.total,
                    history.truncated
                );
                for r in &history.receipts {
                    println!(
                        "  {} {} op={} post={} verified={} sha={}",
                        r.recorded_unix_ms.unwrap_or(0),
                        r.procedure_id,
                        r.operation_outcome,
                        r.postcondition_outcome,
                        r.verified_success,
                        &r.receipt_sha256[..16.min(r.receipt_sha256.len())]
                    );
                }
            }
        }
    }
}

fn run_experiment_command(command: ExperimentCommand) {
    match command {
        ExperimentCommand::EvaluateLesson {
            input,
            baseline_grants,
            allowed_scopes,
            json,
        } => {
            #[derive(serde::Deserialize)]
            struct LessonEvalInput {
                lesson: tb_cognition::LessonCandidate,
                observations: Vec<tb_cognition::EpisodeObservation>,
                #[serde(default)]
                policy: tb_cognition::PromotionPolicy,
            }
            let raw = match read_regular_file_to_string_nofollow(
                &input,
                MAX_CLI_JSON_BYTES,
                "lesson evaluation input",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let mut parsed: LessonEvalInput = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("error parsing lesson evaluation JSON: {err}");
                    std::process::exit(2);
                }
            };
            if !baseline_grants.is_empty() {
                parsed.policy.baseline_grants = baseline_grants;
            }
            if !allowed_scopes.is_empty() {
                parsed.policy.allowed_scopes = allowed_scopes;
            }
            let report = tb_cognition::evaluate_experience_promotion(
                &parsed.lesson,
                &parsed.observations,
                &parsed.policy,
            );
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("json serialization")
                );
            } else {
                println!(
                    "experience '{}' verdict={:?} holdout_tasks={} families={} excluded_training={}",
                    report.lesson_id,
                    report.verdict,
                    report.paired_holdout_tasks,
                    report.holdout_families.len(),
                    report.excluded_training_observations
                );
            }
        }
        ExperimentCommand::EvaluateArm { input, json } => {
            #[derive(serde::Deserialize)]
            struct ArmEvalInput {
                policy: tb_cognition::ExperimentPolicy,
                outcomes: Vec<tb_cognition::PairedTaskOutcome>,
                #[serde(default)]
                null_z_score: Option<f64>,
            }
            let raw = match read_regular_file_to_string_nofollow(
                &input,
                MAX_CLI_JSON_BYTES,
                "experiment evaluation input",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let parsed: ArmEvalInput = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(err) => {
                    eprintln!("error parsing experiment evaluation JSON: {err}");
                    std::process::exit(2);
                }
            };
            let report = tb_cognition::evaluate_paired_experiment(
                &parsed.policy,
                &parsed.outcomes,
                parsed.null_z_score,
            );
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("json serialization")
                );
            } else {
                println!(
                    "experiment '{}' arm='{}' verdict={:?} tasks={} families={}",
                    report.experiment_id,
                    report.arm_name,
                    report.verdict,
                    report.task_count,
                    report.families.len()
                );
            }
        }
        ExperimentCommand::Ppr {
            workspace,
            seeds,
            damping,
            max_iter,
            no_origin_dedup,
            limit,
            json,
        } => {
            let (_, snap) = match tb_fs_git::load_snapshot(&workspace) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error loading workspace '{}': {err}", workspace.display());
                    std::process::exit(1);
                }
            };
            let default_repo = snap
                .members
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "vault".to_owned());
            let mut seed_locs = Vec::with_capacity(seeds.len());
            for raw in &seeds {
                let (repo, path) = match raw.split_once("::") {
                    Some((r, p)) => (r, p),
                    None => (default_repo.as_str(), raw.as_str()),
                };
                match tb_contracts::Locator::new(repo, path) {
                    Ok(loc) => seed_locs.push(loc),
                    Err(err) => {
                        eprintln!("invalid seed locator '{raw}': {err}");
                        std::process::exit(2);
                    }
                }
            }
            let mut origins = std::collections::BTreeMap::new();
            for (loc, file) in &snap.files {
                let origin_id = if let Some(fm) = file.doc.frontmatter.as_ref()
                    && let Some(origin_val) = fm.get("origin").or_else(|| fm.get("source"))
                    && let tb_syntax::FrontmatterValue::String(s) = origin_val
                    && !s.trim().is_empty()
                {
                    format!("meta:{}", s.trim().to_ascii_lowercase())
                } else {
                    // Content-identity fallback: identical copies without explicit origin metadata
                    // collapse onto one normalized content SHA-256 origin so they cannot amplify rank.
                    let norm_body: String =
                        file.body().split_whitespace().collect::<Vec<_>>().join(" ");
                    let digest =
                        tb_contracts::RevisionDigest::of_bytes(norm_body.as_bytes()).to_hex();
                    format!("content_sha256:{digest}")
                };
                origins.insert(loc.clone(), origin_id);
            }
            let cfg = tb_cognition::PprConfig {
                damping,
                tolerance: 1e-6,
                max_iterations: max_iter,
                deduplicate_origins: !no_origin_dedup,
                top_k: limit.clamp(1, 200),
            };
            let report =
                tb_cognition::run_bounded_ppr_solver(&snap.graph, &seed_locs, &origins, &cfg);
            if matches!(
                report.stop_reason,
                tb_cognition::SolverStopReason::UnresolvedSeeds { .. }
                    | tb_cognition::SolverStopReason::InvalidConfig { .. }
            ) {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).expect("json serialization")
                    );
                } else {
                    eprintln!("ppr error: {:?}", report.stop_reason);
                }
                std::process::exit(2);
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("json serialization")
                );
            } else {
                println!(
                    "ppr (diagnostic_only={}) stop={:?} iters={} unique_origins={} top={}",
                    report.diagnostic_only,
                    report.stop_reason,
                    report.iterations_run,
                    report.unique_seed_origins,
                    report.ranked.len()
                );
                for row in &report.ranked {
                    println!(
                        "  {:.6}  {}/{}  [origin={}]",
                        row.score, row.locator.repo, row.locator.path, row.origin_id
                    );
                }
            }
        }
        ExperimentCommand::HybridEval {
            workspace,
            suite,
            model_vectors,
            alpha,
            auto_alpha,
            repo,
            pool,
            top_k,
            min_should_match,
            no_negation_guard,
            max_ram_mib,
            semantic_recall,
            recall_top_k,
            recall_min_cos,
            rrf_k,
            json,
        } => run_hybrid_eval(
            &workspace,
            &suite,
            model_vectors.as_deref(),
            alpha,
            auto_alpha,
            repo.as_deref(),
            pool,
            top_k,
            min_should_match,
            !no_negation_guard,
            max_ram_mib,
            semantic_recall,
            recall_top_k,
            recall_min_cos,
            rrf_k,
            json,
        ),
        ExperimentCommand::ContextEval {
            workspace,
            suite,
            max_notes,
            max_chars_per_note,
            max_tokens,
            baseline_strategy,
            candidate_strategy,
            skip_null_z,
            json,
        } => run_context_eval(
            &workspace,
            &suite,
            max_notes,
            max_chars_per_note,
            max_tokens,
            &baseline_strategy,
            &candidate_strategy,
            skip_null_z,
            json,
        ),
        ExperimentCommand::ReplayRanker {
            workspace,
            tasks,
            candidate_weights,
            candidate_freshness,
            candidate_synonyms,
            candidate_synonym_weight,
            candidate_stemming,
            repo,
            as_of,
            k,
            min_should_match,
            ratio12_threshold,
            json,
        } => run_replay_ranker(ReplayRankerArgs {
            workspace: &workspace,
            tasks_path: &tasks,
            candidate_weights_path: candidate_weights.as_deref(),
            candidate_freshness_path: candidate_freshness.as_deref(),
            candidate_synonyms_path: candidate_synonyms.as_deref(),
            candidate_synonym_weight,
            candidate_stemming,
            repo: repo.as_deref(),
            as_of: as_of.as_deref(),
            k,
            min_should_match,
            ratio12_threshold,
            as_json: json,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_context_eval(
    workspace: &std::path::Path,
    suite: &std::path::Path,
    max_notes: usize,
    max_chars_per_note: usize,
    max_tokens: Option<usize>,
    baseline_strategy_raw: &str,
    candidate_strategy_raw: &str,
    skip_null_z: bool,
    as_json: bool,
) {
    use crate::eval_common::{EvalSuite, matches_locator_spec};

    if max_notes == 0 {
        eprintln!("error: --max-notes must be >= 1");
        std::process::exit(2);
    }

    let base_strat = match tb_app::ContextStrategy::parse(baseline_strategy_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing --baseline-strategy: {err}");
            std::process::exit(2);
        }
    };
    let cand_strat = match tb_app::ContextStrategy::parse(candidate_strategy_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing --candidate-strategy: {err}");
            std::process::exit(2);
        }
    };

    let suite_raw =
        match read_regular_file_to_string_nofollow(suite, MAX_CLI_JSON_BYTES, "context suite") {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
    let parsed_suite: EvalSuite = match serde_json::from_str(&suite_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing context suite JSON: {err}");
            std::process::exit(2);
        }
    };

    let (store, snap) = match tb_fs_git::load_snapshot(workspace) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };

    let null_z_score = if skip_null_z {
        None
    } else {
        let topo = tb_cognition::analyze_topology(&snap.graph, 5, 5);
        Some(topo.communities.modularity_z_score)
    };

    let app = tb_app::App::new(store, snap);
    let mut outcomes = Vec::with_capacity(parsed_suite.tasks.len());
    let mut base_total_ms = 0.0f64;
    let mut cand_total_ms = 0.0f64;
    let mut bridges_total = 0usize;

    let eval_ctx_payload = |task: &crate::eval_common::EvalTask, payload: &serde_json::Value| {
        let frags = payload["context"]["fragments"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut best_rr = 0.0f64;
        let mut replay_items: Vec<tb_cognition::ReplayRankedItem> = Vec::with_capacity(frags.len());
        for (rank, f) in frags.iter().enumerate() {
            let repo = f["repo"].as_str().unwrap_or("");
            let path = f["path"].as_str().unwrap_or("");
            if let Ok(loc) = tb_contracts::Locator::new(repo, path) {
                if best_rr == 0.0
                    && task
                        .expected_paths
                        .iter()
                        .any(|p| matches_locator_spec(p, &loc))
                {
                    best_rr = 1.0 / ((rank + 1) as f64);
                }
                replay_items.push(tb_cognition::ReplayRankedItem {
                    locator: loc,
                    score: 1.0 / ((rank + 1) as f64),
                });
            }
        }
        let ndcg = tb_cognition::ndcg_at_k(&replay_items, &task.expected_paths, max_notes.max(1));
        let fulfilled = best_rr > 0.0;
        let critical = frags.first().is_some_and(|top| {
            let repo = top["repo"].as_str().unwrap_or("");
            let path = top["path"].as_str().unwrap_or("");
            tb_contracts::Locator::new(repo, path).is_ok_and(|loc| {
                task.forbidden_top1_paths
                    .iter()
                    .any(|f| matches_locator_spec(f, &loc))
            })
        });
        // Rule #20/#23: honest wire token accounting over returned fragments (0 when empty so
        // zero-baseline overhead checks fail closed rather than fabricating 1 token).
        let tokens = if frags.is_empty() {
            0
        } else {
            let wire_bytes = serde_json::to_string(&payload["context"]["fragments"])
                .map_or(0, |s| s.len())
                .saturating_add(task.query.len());
            wire_bytes.div_ceil(4) as u64
        };
        (fulfilled, critical, best_rr, ndcg, tokens)
    };

    for task in &parsed_suite.tasks {
        let t0 = Instant::now();
        // Rule #20: match `max_tokens` symmetrically across baseline and candidate arms.
        let base_val = match app.context_with_options(tb_app::ContextOptions {
            query: &task.query,
            repo: None,
            max_notes,
            max_chars_per_note,
            max_tokens,
            if_none_match: None,
            strategy: base_strat,
            criterion: None,
            as_of: None,
        }) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("baseline context error on '{}': {err}", task.task_id);
                std::process::exit(1);
            }
        };
        base_total_ms += t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let cand_val = match app.context_with_options(tb_app::ContextOptions {
            query: &task.query,
            repo: None,
            max_notes,
            max_chars_per_note,
            max_tokens,
            if_none_match: None,
            strategy: cand_strat,
            criterion: None,
            as_of: None,
        }) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("candidate context error on '{}': {err}", task.task_id);
                std::process::exit(1);
            }
        };
        cand_total_ms += t1.elapsed().as_secs_f64() * 1000.0;
        bridges_total += cand_val["context"]["ppr"]["bridges_added"]
            .as_u64()
            .unwrap_or(0) as usize;

        let (b_ok, b_crit, b_rr, b_ndcg, b_tok) = eval_ctx_payload(task, &base_val);
        let (c_ok, c_crit, c_rr, c_ndcg, c_tok) = eval_ctx_payload(task, &cand_val);
        outcomes.push(tb_cognition::PairedTaskOutcome {
            task_id: task.task_id.clone(),
            family: task.family.clone(),
            budget_cap_tokens: task.budget_cap_tokens,
            baseline_fulfilled: b_ok,
            candidate_fulfilled: c_ok,
            baseline_critical_violation: b_crit,
            candidate_critical_violation: c_crit,
            baseline_rank_score: b_rr,
            candidate_rank_score: c_rr,
            baseline_ndcg: Some(b_ndcg),
            candidate_ndcg: Some(c_ndcg),
            baseline_tokens: b_tok,
            candidate_tokens: c_tok,
        });
    }

    let policy = tb_cognition::ExperimentPolicy {
        experiment_id: parsed_suite.experiment_id,
        arm_name: format!(
            "tb_context_{}_vs_{}(max_notes={max_notes},max_tokens={:?})",
            cand_strat.as_str(),
            base_strat.as_str(),
            max_tokens
        ),
        rollback_ref: parsed_suite.rollback_ref,
        min_tasks: parsed_suite.min_tasks,
        min_families: parsed_suite.min_families,
        min_utility_gain: parsed_suite.min_utility_gain,
        max_token_overhead_ratio: parsed_suite.max_token_overhead_ratio,
        // Always require null-graph Z >= 2.0 for graph-based context evaluation so `--skip-null-z`
        // reports `Inconclusive` and non-finite Z reports `RetainBaseline` (Rule #20).
        min_null_z_score: Some(2.0),
        reject_rank_regression: parsed_suite.reject_rank_regression,
        require_positive_lift: parsed_suite.require_positive_lift,
    };
    let evaluation = tb_cognition::evaluate_paired_experiment(&policy, &outcomes, null_z_score);

    if as_json {
        let payload = serde_json::json!({
            "feature": "tb_context_v2",
            "max_notes": max_notes,
            "max_chars_per_note": max_chars_per_note,
            "max_tokens": max_tokens,
            "bridges_added_total": bridges_total,
            "baseline_mean_ms": base_total_ms / (parsed_suite.tasks.len().max(1) as f64),
            "candidate_mean_ms": cand_total_ms / (parsed_suite.tasks.len().max(1) as f64),
            "null_z_score": null_z_score,
            "policy": policy,
            "outcomes": outcomes,
            "evaluation": evaluation,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
    } else {
        println!(
            "context-eval arm='{}' verdict={:?} tasks={} bridges={} base_rate={:?} cand_rate={:?} base_mrr={:?} cand_mrr={:?} base_ndcg={:?} cand_ndcg={:?} overhead={:?} null_z={:?}",
            evaluation.arm_name,
            evaluation.verdict,
            evaluation.task_count,
            bridges_total,
            evaluation.baseline_fulfillment_rate,
            evaluation.candidate_fulfillment_rate,
            evaluation.baseline_mean_rank,
            evaluation.candidate_mean_rank,
            evaluation.baseline_mean_ndcg,
            evaluation.candidate_mean_ndcg,
            evaluation.token_overhead_ratio,
            evaluation.null_z_score,
        );
        for note in &evaluation.notes {
            println!("  note: {note}");
        }
    }
}

struct ReplayRankerArgs<'a> {
    workspace: &'a std::path::Path,
    tasks_path: &'a std::path::Path,
    candidate_weights_path: Option<&'a std::path::Path>,
    candidate_freshness_path: Option<&'a std::path::Path>,
    candidate_synonyms_path: Option<&'a std::path::Path>,
    candidate_synonym_weight: Option<f64>,
    candidate_stemming: Option<bool>,
    repo: Option<&'a str>,
    as_of: Option<&'a str>,
    k: usize,
    min_should_match: Option<usize>,
    ratio12_threshold: f64,
    as_json: bool,
}

fn parse_candidate_synonyms_yaml_or_json(
    raw: &str,
) -> Result<(Vec<Vec<String>>, Option<f64>), String> {
    use saphyr::{LoadableYamlNode, Scalar, Yaml};

    let docs = Yaml::load_from_str(raw)
        .map_err(|err| format!("failed to parse --candidate-synonyms YAML/JSON: {err}"))?;
    let first = docs
        .into_iter()
        .next()
        .ok_or_else(|| "empty --candidate-synonyms file".to_owned())?;

    let parse_f64 = |val: &Yaml<'_>| -> Result<f64, String> {
        let num = match val {
            Yaml::Value(Scalar::FloatingPoint(f)) => f.into_inner(),
            Yaml::Value(Scalar::Integer(i)) => *i as f64,
            Yaml::Value(Scalar::String(s)) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("invalid synonym_weight '{s}'"))?,
            _ => return Err("synonym_weight must be a finite number in (0.0, 1.0]".to_owned()),
        };
        if !num.is_finite() || num <= 0.0 || num > 1.0 {
            return Err(format!(
                "invalid synonym_weight '{num}' (must be finite in (0.0, 1.0])"
            ));
        }
        Ok(num)
    };

    let parse_groups = |val: &Yaml<'_>| -> Result<Vec<Vec<String>>, String> {
        let Yaml::Sequence(groups_seq) = val else {
            return Err("synonyms must be a list of string lists".to_owned());
        };
        let mut out = Vec::with_capacity(groups_seq.len());
        for (g_idx, g_val) in groups_seq.iter().enumerate() {
            let Yaml::Sequence(terms_seq) = g_val else {
                return Err(format!("synonym group #{g_idx} must be a list of strings"));
            };
            let mut terms = Vec::with_capacity(terms_seq.len());
            for t_val in terms_seq {
                let Yaml::Value(Scalar::String(s)) = t_val else {
                    return Err(format!(
                        "synonym group #{g_idx} contains a non-string entry"
                    ));
                };
                terms.push(s.to_string());
            }
            out.push(terms);
        }
        Ok(out)
    };

    match &first {
        Yaml::Sequence(_) => Ok((parse_groups(&first)?, None)),
        Yaml::Mapping(root) => {
            // Support either `{synonyms: [...], synonym_weight?: ...}` OR `{search: {synonyms: [...], synonym_weight?: ...}}`.
            let target_map = if let Some((_, search_node)) = root
                .iter()
                .find(|(k, _)| matches!(k, Yaml::Value(Scalar::String(s)) if s == "search"))
            {
                let Yaml::Mapping(sm) = search_node else {
                    return Err("search section in --candidate-synonyms must be a mapping".to_owned());
                };
                sm
            } else {
                root
            };

            let mut groups: Option<Vec<Vec<String>>> = None;
            let mut weight: Option<f64> = None;
            for (k, v) in target_map {
                let Yaml::Value(Scalar::String(key)) = k else {
                    return Err("non-string key in --candidate-synonyms mapping".to_owned());
                };
                match key.as_ref() {
                    "synonyms" => groups = Some(parse_groups(v)?),
                    "synonym_weight" => weight = Some(parse_f64(v)?),
                    "weights" | "freshness" | "stemming" => {
                        // Allow passing a full `search:` YAML snippet while ignoring non-synonym sections.
                    }
                    other => {
                        return Err(format!(
                            "unknown key '{other}' in --candidate-synonyms file (expected 'synonyms' or 'synonym_weight')"
                        ));
                    }
                }
            }
            let groups = groups
                .ok_or_else(|| "--candidate-synonyms mapping missing 'synonyms' list".to_owned())?;
            Ok((groups, weight))
        }
        _ => Err(
            "--candidate-synonyms must be a YAML/JSON list of synonym groups or mapping containing 'synonyms'"
                .to_owned(),
        ),
    }
}

fn run_replay_ranker(args: ReplayRankerArgs<'_>) {
    use crate::eval_common::{EvalSuite, evaluate_search_hits};

    let ReplayRankerArgs {
        workspace,
        tasks_path,
        candidate_weights_path,
        candidate_freshness_path,
        candidate_synonyms_path,
        candidate_synonym_weight,
        candidate_stemming,
        repo,
        as_of,
        k,
        min_should_match,
        ratio12_threshold,
        as_json,
    } = args;

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PartialSearchWeights {
        body: Option<f64>,
        description: Option<f64>,
        keywords: Option<f64>,
        search_questions: Option<f64>,
        title: Option<f64>,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PartialFreshnessPolicy {
        transient_half_life_days: Option<f64>,
        min_transient_time_factor: Option<f64>,
    }

    if k == 0 {
        eprintln!("error: --k must be >= 1");
        std::process::exit(2);
    }
    if !ratio12_threshold.is_finite() || ratio12_threshold <= 1.0 {
        eprintln!("error: --ratio12-threshold must be finite and > 1.0");
        std::process::exit(2);
    }
    if let Some(w) = candidate_synonym_weight
        && (!w.is_finite() || w <= 0.0 || w > 1.0)
    {
        eprintln!("error: --candidate-synonym-weight must be finite in (0.0, 1.0]");
        std::process::exit(2);
    }
    let ref_days = match as_of {
        Some(raw) => match tb_search::parse_iso_date_exact(raw) {
            Some(d) => Some(d),
            None => {
                eprintln!("error: invalid --as-of date '{raw}' (expected YYYY-MM-DD)");
                std::process::exit(2);
            }
        },
        None => None,
    };

    let suite_raw =
        match read_regular_file_to_string_nofollow(tasks_path, MAX_CLI_JSON_BYTES, "tasks suite") {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
    let parsed_suite: EvalSuite = match serde_json::from_str(&suite_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing tasks suite JSON: {err}");
            std::process::exit(2);
        }
    };

    let weights_patch: Option<PartialSearchWeights> = candidate_weights_path.map(|path| {
        let raw = match read_regular_file_to_string_nofollow(
            path,
            MAX_CLI_JSON_BYTES,
            "candidate weights",
        ) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
        let patch: PartialSearchWeights = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("error parsing --candidate-weights JSON: {err}");
                std::process::exit(2);
            }
        };
        for (name, val) in [
            ("body", patch.body),
            ("description", patch.description),
            ("keywords", patch.keywords),
            ("search_questions", patch.search_questions),
            ("title", patch.title),
        ] {
            if let Some(w) = val
                && (!w.is_finite() || w < 0.0)
            {
                eprintln!("error: candidate weight '{name}' must be finite and >= 0.0");
                std::process::exit(2);
            }
        }
        patch
    });

    let freshness_patch: Option<PartialFreshnessPolicy> = candidate_freshness_path.map(|path| {
        let raw = match read_regular_file_to_string_nofollow(
            path,
            MAX_CLI_JSON_BYTES,
            "candidate freshness",
        ) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
        let patch: PartialFreshnessPolicy = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("error parsing --candidate-freshness JSON: {err}");
                std::process::exit(2);
            }
        };
        if let Some(hl) = patch.transient_half_life_days
            && (!hl.is_finite() || hl <= 0.0)
        {
            eprintln!("error: transient_half_life_days must be finite and > 0.0");
            std::process::exit(2);
        }
        if let Some(floor) = patch.min_transient_time_factor
            && (!floor.is_finite() || !(0.01..=1.0).contains(&floor))
        {
            eprintln!("error: min_transient_time_factor must be finite in [0.01, 1.0]");
            std::process::exit(2);
        }
        patch
    });

    // Load and strictly validate `--candidate-synonyms` BEFORE loading workspace (fail-closed exit 2).
    let synonyms_patch: Option<(Vec<Vec<String>>, Option<f64>)> =
        candidate_synonyms_path.map(|path| {
            let raw = match read_regular_file_to_string_nofollow(
                path,
                MAX_CLI_JSON_BYTES,
                "candidate synonyms",
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let (groups, file_weight) = match parse_candidate_synonyms_yaml_or_json(&raw) {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!("error: {err}");
                    std::process::exit(2);
                }
            };
            let check_weight = candidate_synonym_weight
                .or(file_weight)
                .unwrap_or(tb_search::DEFAULT_SYNONYM_WEIGHT);
            if let Err(err) = tb_search::SynonymTable::from_groups(groups.clone(), check_weight) {
                eprintln!("error validating --candidate-synonyms: {err}");
                std::process::exit(2);
            }
            (groups, file_weight)
        });

    let (_, snap) = match tb_fs_git::load_snapshot(workspace) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };
    if let Some(r) = repo
        && !snap.members.contains_key(r)
    {
        eprintln!("error: unknown --repo '{r}' in workspace");
        std::process::exit(2);
    }

    let base_search_cfg = snap.search.config();
    let base_weights = base_search_cfg.weights;
    let base_freshness = base_search_cfg.freshness;
    let base_stemming = base_search_cfg.stemming;
    let base_synonym_weight = base_search_cfg.synonym_weight;
    let base_synonyms_raw = base_search_cfg.synonyms.raw_groups().to_vec();

    let mut cand_weights = base_weights;
    if let Some(patch) = weights_patch {
        if let Some(v) = patch.body {
            cand_weights.body = v;
        }
        if let Some(v) = patch.description {
            cand_weights.description = v;
        }
        if let Some(v) = patch.keywords {
            cand_weights.keywords = v;
        }
        if let Some(v) = patch.search_questions {
            cand_weights.search_questions = v;
        }
        if let Some(v) = patch.title {
            cand_weights.title = v;
        }
    }

    let mut cand_freshness = base_freshness;
    if let Some(patch) = freshness_patch {
        if let Some(hl) = patch.transient_half_life_days {
            cand_freshness.transient_half_life_days = hl;
        }
        if let Some(floor) = patch.min_transient_time_factor {
            cand_freshness.min_transient_time_factor = floor;
        }
    }

    let cand_stemming = candidate_stemming.unwrap_or(base_stemming);
    let (cand_synonyms_raw, cand_synonym_weight) = match synonyms_patch {
        Some((groups, file_weight)) => (
            groups,
            candidate_synonym_weight
                .or(file_weight)
                .unwrap_or(base_synonym_weight),
        ),
        None => (
            base_synonyms_raw.clone(),
            candidate_synonym_weight.unwrap_or(base_synonym_weight),
        ),
    };
    let cand_synonym_table =
        match tb_search::SynonymTable::from_groups(cand_synonyms_raw, cand_synonym_weight) {
            Ok(tbl) => tbl,
            Err(err) => {
                eprintln!("error building candidate synonym table: {err}");
                std::process::exit(2);
            }
        };
    let cand_synonyms_normalized = cand_synonym_table.raw_groups().to_vec();

    let effective_ref_days = ref_days.or_else(|| snap.search.default_reference_days());
    let enrich_buf: Vec<(&tb_contracts::Locator, &tb_app::IndexedFile, String, String)> = snap
        .files
        .iter()
        .map(|(loc, file)| {
            let (kw, sq) = tb_app::search_doc::extract_enrichment_fields(file);
            (loc, file.as_ref(), kw, sq)
        })
        .collect();
    let cand_search_cfg = tb_search::SearchConfig {
        weights: cand_weights,
        freshness: cand_freshness,
        stemming: cand_stemming,
        synonym_weight: cand_synonym_weight,
        synonyms: cand_synonym_table,
    };
    let cand_index = tb_search::SearchIndex::build_rich_with_config(
        enrich_buf
            .iter()
            .map(|(loc, file, kw, sq)| tb_search::SearchDocInput {
                locator: (*loc).clone(),
                body: file.body(),
                description: file.description.as_deref().unwrap_or(""),
                keywords: kw.as_str(),
                search_questions: sq.as_str(),
                freshness: tb_app::search_doc::extract_freshness_meta(file),
            }),
        effective_ref_days,
        cand_search_cfg,
    );

    let fetch_limit = k.max(2);
    let mut replay_tasks = Vec::with_capacity(parsed_suite.tasks.len());
    for task in &parsed_suite.tasks {
        let base_hits = snap.search.query_with_options(
            &task.query,
            false,
            min_should_match,
            repo,
            effective_ref_days,
            true,
            fetch_limit,
        );
        let cand_hits = cand_index.query_with_options(
            &task.query,
            false,
            min_should_match,
            repo,
            effective_ref_days,
            true,
            fetch_limit,
        );
        // Token accounting stays strictly bounded to top-k while passing fetch_limit (>= 2)
        // hits so Ratio12 remains accurate even when `--k 1`.
        let base_top_k = &base_hits[..base_hits.len().min(k)];
        let cand_top_k = &cand_hits[..cand_hits.len().min(k)];
        let (_, _, _, b_tok) = evaluate_search_hits(&snap, task, base_top_k);
        let (_, _, _, c_tok) = evaluate_search_hits(&snap, task, cand_top_k);

        replay_tasks.push(tb_cognition::ReplayTaskInput {
            task_id: task.task_id.clone(),
            family: task.family.clone(),
            query: task.query.clone(),
            expected_paths: task.expected_paths.clone(),
            forbidden_top1_paths: task.forbidden_top1_paths.clone(),
            budget_cap_tokens: task.budget_cap_tokens,
            baseline_hits: base_hits
                .into_iter()
                .map(|h| tb_cognition::ReplayRankedItem {
                    locator: h.locator,
                    score: h.score,
                })
                .collect(),
            candidate_hits: cand_hits
                .into_iter()
                .map(|h| tb_cognition::ReplayRankedItem {
                    locator: h.locator,
                    score: h.score,
                })
                .collect(),
            baseline_tokens: b_tok,
            candidate_tokens: c_tok,
        });
    }

    let cfg = tb_cognition::RankerReplayConfig {
        k,
        ratio12_low_confidence_threshold: ratio12_threshold,
        policy: tb_cognition::ExperimentPolicy {
            experiment_id: parsed_suite.experiment_id,
            arm_name: "replay-ranker".to_owned(),
            rollback_ref: parsed_suite.rollback_ref,
            min_tasks: parsed_suite.min_tasks,
            min_families: parsed_suite.min_families,
            min_utility_gain: parsed_suite.min_utility_gain,
            max_token_overhead_ratio: parsed_suite.max_token_overhead_ratio,
            min_null_z_score: None,
            reject_rank_regression: parsed_suite.reject_rank_regression,
            require_positive_lift: parsed_suite.require_positive_lift,
        },
        baseline_config: tb_cognition::RankerConfigSnapshot {
            weights: base_weights,
            freshness: base_freshness,
            stemming: base_stemming,
            synonym_weight: base_synonym_weight,
            synonyms: base_synonyms_raw,
        },
        candidate_config: tb_cognition::RankerConfigSnapshot {
            weights: cand_weights,
            freshness: cand_freshness,
            stemming: cand_stemming,
            synonym_weight: cand_synonym_weight,
            synonyms: cand_synonyms_normalized,
        },
    };
    let report = tb_cognition::evaluate_ranker_replay(&cfg, &replay_tasks);

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("json serialization")
        );
    } else {
        println!(
            "replay-ranker verdict={:?} action={:?} advisory_only={} auto_applied={} tasks={} k={}",
            report.g5_evaluation.verdict,
            report.recommendation.action,
            report.advisory_only,
            report.auto_applied,
            report.summary.task_count,
            report.summary.k,
        );
        println!(
            "  kendall_tau_b  mean={:.4} min={:.4}",
            report.summary.mean_kendall_tau_b, report.summary.min_kendall_tau_b
        );
        println!(
            "  ndcg@{:<2}        base={:.4} cand={:.4} delta={:+.4}",
            report.summary.k,
            report.summary.baseline_mean_ndcg,
            report.summary.candidate_mean_ndcg,
            report.summary.ndcg_delta
        );
        println!(
            "  mrr@{:<2}         base={:.4} cand={:.4} delta={:+.4}",
            report.summary.k,
            report.summary.baseline_mean_mrr,
            report.summary.candidate_mean_mrr,
            report.summary.mrr_delta
        );
        println!(
            "  low_conf(<{:.2}) base={:.1}% cand={:.1}% (mean_ratio12 base={:?} cand={:?})",
            report.summary.ratio12_threshold,
            report.summary.baseline_low_confidence_rate * 100.0,
            report.summary.candidate_low_confidence_rate * 100.0,
            report.summary.baseline_mean_ratio12,
            report.summary.candidate_mean_ratio12,
        );
        for line in &report.recommendation.rationale {
            println!("  rationale: {line}");
        }
        for note in &report.g5_evaluation.notes {
            println!("  g5_note: {note}");
        }
        if report.recommendation.action == tb_cognition::AdvisoryAction::RecommendManualUpdate {
            println!("\n{}", report.recommendation.proposed_yaml_snippet);
        }
    }
}

#[cfg(not(feature = "hybrid-rerank"))]
#[allow(clippy::too_many_arguments)]
fn run_hybrid_eval(
    _workspace: &std::path::Path,
    _suite: &std::path::Path,
    model_vectors: Option<&std::path::Path>,
    alpha: Option<f64>,
    auto_alpha: bool,
    _repo: Option<&str>,
    pool: usize,
    top_k: usize,
    _min_should_match: Option<usize>,
    _negation_guard: bool,
    max_ram_mib: usize,
    semantic_recall: bool,
    recall_top_k: Option<usize>,
    recall_min_cos: Option<f64>,
    rrf_k: Option<f64>,
    _json: bool,
) {
    if top_k == 0 {
        eprintln!("error: --top-k must be >= 1");
        std::process::exit(2);
    }
    let (_alpha, max_ram_bytes, _recall) = match validate_hybrid_eval_args(
        alpha,
        auto_alpha,
        pool,
        max_ram_mib,
        semantic_recall,
        recall_top_k,
        recall_min_cos,
        rrf_k,
    ) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    if let Some(path) = model_vectors
        && let Err(err) =
            validate_hybrid_model_file_with_cap(path, MAX_HYBRID_MODEL_FILE_BYTES, max_ram_bytes)
    {
        eprintln!("error: {err}");
        std::process::exit(2);
    }
    eprintln!(
        "error: '2brain experiment hybrid-eval' requires building with `--features hybrid-rerank` (U14 optional experiment arm is disabled in default serving builds)"
    );
    std::process::exit(2);
}

#[cfg(feature = "hybrid-rerank")]
#[allow(clippy::too_many_arguments)]
fn run_hybrid_eval(
    workspace: &std::path::Path,
    suite: &std::path::Path,
    model_vectors: Option<&std::path::Path>,
    alpha: Option<f64>,
    auto_alpha: bool,
    repo: Option<&str>,
    pool: usize,
    top_k: usize,
    min_should_match: Option<usize>,
    negation_guard: bool,
    max_ram_mib: usize,
    semantic_recall: bool,
    recall_top_k: Option<usize>,
    recall_min_cos: Option<f64>,
    rrf_k: Option<f64>,
    as_json: bool,
) {
    use crate::eval_common::{EvalSuite, evaluate_search_hits};
    use tb_search::hybrid::{
        HybridDocVectors, HybridRerankConfig, SemanticRecallConfig, StaticEmbeddingModel,
        fuse_lexical_and_semantic_rrf, rerank_hits,
    };

    if top_k == 0 {
        eprintln!("error: --top-k must be >= 1");
        std::process::exit(2);
    }

    let (alpha, max_ram_bytes, recall) = match validate_hybrid_eval_args(
        alpha,
        auto_alpha,
        pool,
        max_ram_mib,
        semantic_recall,
        recall_top_k,
        recall_min_cos,
        rrf_k,
    ) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };

    // Validate explicit model vectors file BEFORE loading workspace snapshot (Rule #33).
    let preloaded_model = match model_vectors {
        Some(vec_path) => match load_hybrid_model_file(vec_path, max_ram_bytes) {
            Ok(m) => Some(m),
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        },
        None => None,
    };

    let suite_raw =
        match read_regular_file_to_string_nofollow(suite, MAX_CLI_JSON_BYTES, "hybrid suite") {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        };
    let parsed_suite: EvalSuite = match serde_json::from_str(&suite_raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error parsing hybrid suite JSON: {err}");
            std::process::exit(2);
        }
    };

    let (_, snap) = match tb_fs_git::load_snapshot(workspace) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };

    let model = match preloaded_model {
        Some(m) => m,
        None => {
            let cluster_refs: Vec<Vec<&str>> = parsed_suite
                .synonym_clusters
                .iter()
                .map(|c| c.iter().map(String::as_str).collect())
                .collect();
            let slice_refs: Vec<&[&str]> = cluster_refs.iter().map(Vec::as_slice).collect();
            StaticEmbeddingModel::deterministic_subword(128, &slice_refs)
        }
    };

    let index_start = Instant::now();
    // Embed rich note text (stem/title + description + keywords/aliases + search_questions + body)
    // via shared `tb_app::search_doc::render_hybrid_doc_text`, respecting `--repo`.
    let rich_docs: Vec<(tb_contracts::Locator, String)> = snap
        .files
        .iter()
        .filter(|(loc, _)| repo.is_none_or(|r| loc.repo == r))
        .map(|(loc, f)| (loc.clone(), tb_app::search_doc::render_hybrid_doc_text(f)))
        .collect();
    let doc_vecs = match HybridDocVectors::build(
        &model,
        rich_docs
            .iter()
            .map(|(loc, text)| (loc.clone(), text.as_str())),
        max_ram_bytes,
    ) {
        Ok(dv) => dv,
        Err(err) => {
            eprintln!("hybrid RAM budget exceeded: {err}");
            std::process::exit(1);
        }
    };
    let vector_build_ms = index_start.elapsed().as_secs_f64() * 1000.0;
    let total_ram_bytes = model.estimated_ram_bytes() + doc_vecs.estimated_ram_bytes();

    let cfg = HybridRerankConfig {
        alpha,
        candidate_pool: pool,
        negation_guard,
        auto_alpha,
        max_ram_bytes,
        idle_ttl_secs: tb_search::hybrid::DEFAULT_HYBRID_IDLE_TTL_SECS,
        semantic_recall: SemanticRecallConfig {
            enabled: recall.enabled,
            top_k: recall.top_k,
            min_cosine: recall.min_cosine,
            rrf_k: recall.rrf_k,
        },
    };
    let k = top_k.max(1);
    let ref_days = snap.search.default_reference_days();

    let mut outcomes = Vec::with_capacity(parsed_suite.tasks.len());
    let mut base_total_us = 0.0f64;
    let mut cand_total_us = 0.0f64;
    let mut semantic_only_recalls = 0usize;

    for task in &parsed_suite.tasks {
        let t0 = Instant::now();
        let base_hits = snap
            .search
            .query(&task.query, false, min_should_match, repo, k);
        base_total_us += t0.elapsed().as_secs_f64() * 1_000_000.0;

        let t1 = Instant::now();
        // Rule #33 / Debt #1 parity with `App::search_with_options`: bypass both rerank and
        // first-stage semantic recall for `QueryClass::Locator` exact-path queries.
        let is_locator = tb_search::classify_query(&task.query) == tb_search::QueryClass::Locator;
        let cand_hits = if is_locator {
            base_hits.clone()
        } else {
            // Use the exact same `min_should_match` and `repo` as baseline so `alpha=0.0` is an
            // exact identity and paired G5 evaluation is unconfounded.
            let pool_hits = snap.search.query(
                &task.query,
                false,
                min_should_match,
                repo,
                cfg.candidate_pool.max(k),
            );
            if cfg.semantic_recall.enabled {
                let fused = fuse_lexical_and_semantic_rrf(
                    &task.query,
                    &pool_hits,
                    &model,
                    &doc_vecs,
                    &cfg,
                    repo,
                    |loc| snap.search.freshness_multiplier_for(loc, ref_days, true),
                    k,
                );
                semantic_only_recalls += fused.iter().filter(|h| h.matched_terms == 0).count();
                fused
            } else {
                rerank_hits(&task.query, &pool_hits, &model, &doc_vecs, &cfg, k)
            }
        };
        cand_total_us += t1.elapsed().as_secs_f64() * 1_000_000.0;

        let (b_ok, b_crit, b_rr, b_tok) = evaluate_search_hits(&snap, task, &base_hits);
        let (c_ok, c_crit, c_rr, c_tok) = evaluate_search_hits(&snap, task, &cand_hits);
        let b_replay: Vec<tb_cognition::ReplayRankedItem> = base_hits
            .iter()
            .map(|h| tb_cognition::ReplayRankedItem {
                locator: h.locator.clone(),
                score: h.score,
            })
            .collect();
        let c_replay: Vec<tb_cognition::ReplayRankedItem> = cand_hits
            .iter()
            .map(|h| tb_cognition::ReplayRankedItem {
                locator: h.locator.clone(),
                score: h.score,
            })
            .collect();
        let b_ndcg = tb_cognition::ndcg_at_k(&b_replay, &task.expected_paths, k);
        let c_ndcg = tb_cognition::ndcg_at_k(&c_replay, &task.expected_paths, k);
        outcomes.push(tb_cognition::PairedTaskOutcome {
            task_id: task.task_id.clone(),
            family: task.family.clone(),
            budget_cap_tokens: task.budget_cap_tokens,
            baseline_fulfilled: b_ok,
            candidate_fulfilled: c_ok,
            baseline_critical_violation: b_crit,
            candidate_critical_violation: c_crit,
            baseline_rank_score: b_rr,
            candidate_rank_score: c_rr,
            baseline_ndcg: Some(b_ndcg),
            candidate_ndcg: Some(c_ndcg),
            baseline_tokens: b_tok,
            candidate_tokens: c_tok,
        });
    }

    let alpha_tag = if auto_alpha {
        "auto_alpha=true".to_owned()
    } else {
        format!("alpha={alpha:.2}")
    };
    let arm_name = if cfg.semantic_recall.enabled {
        format!(
            "hybrid-recall(dim={},{alpha_tag},top_k={},min_cos={:.2},rrf_k={:.1},neg_guard={negation_guard})",
            model.dim(),
            cfg.semantic_recall.top_k,
            cfg.semantic_recall.min_cosine,
            cfg.semantic_recall.rrf_k,
        )
    } else {
        format!(
            "hybrid-rerank(dim={},{alpha_tag},neg_guard={negation_guard})",
            model.dim()
        )
    };
    let policy = tb_cognition::ExperimentPolicy {
        experiment_id: parsed_suite.experiment_id,
        arm_name,
        rollback_ref: parsed_suite.rollback_ref,
        min_tasks: parsed_suite.min_tasks,
        min_families: parsed_suite.min_families,
        min_utility_gain: parsed_suite.min_utility_gain,
        max_token_overhead_ratio: parsed_suite.max_token_overhead_ratio,
        min_null_z_score: None,
        reject_rank_regression: parsed_suite.reject_rank_regression,
        require_positive_lift: parsed_suite.require_positive_lift,
    };
    let evaluation = tb_cognition::evaluate_paired_experiment(&policy, &outcomes, None);

    if as_json {
        let payload = serde_json::json!({
            "feature": "hybrid-rerank",
            "dim": model.dim(),
            "auto_alpha": auto_alpha,
            "semantic_recall": cfg.semantic_recall.enabled,
            "recall_top_k": cfg.semantic_recall.top_k,
            "recall_min_cos": cfg.semantic_recall.min_cosine,
            "rrf_k": cfg.semantic_recall.rrf_k,
            "semantic_only_recalls": semantic_only_recalls,
            "vocab_len": model.vocab_len(),
            "docs_indexed": doc_vecs.len(),
            "vector_build_ms": vector_build_ms,
            "estimated_ram_bytes": total_ram_bytes,
            "max_ram_bytes": max_ram_bytes,
            "baseline_mean_query_us": base_total_us / (parsed_suite.tasks.len().max(1) as f64),
            "candidate_mean_query_us": cand_total_us / (parsed_suite.tasks.len().max(1) as f64),
            "policy": policy,
            "outcomes": outcomes,
            "evaluation": evaluation,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
    } else {
        println!(
            "hybrid-eval arm='{}' verdict={:?} tasks={} semantic_only_recalls={} ram_kb={:.1} build_ms={:.2} base_rate={:?} cand_rate={:?} base_mrr={:?} cand_mrr={:?} base_ndcg={:?} cand_ndcg={:?}",
            evaluation.arm_name,
            evaluation.verdict,
            evaluation.task_count,
            semantic_only_recalls,
            (total_ram_bytes as f64) / 1024.0,
            vector_build_ms,
            evaluation.baseline_fulfillment_rate,
            evaluation.candidate_fulfillment_rate,
            evaluation.baseline_mean_rank,
            evaluation.candidate_mean_rank,
            evaluation.baseline_mean_ndcg,
            evaluation.candidate_mean_ndcg,
        );
        for note in &evaluation.notes {
            println!("  note: {note}");
        }
    }
}

fn locator_allowed_by_egress(egress: Option<&EgressPolicy>, loc: &tb_contracts::Locator) -> bool {
    match egress {
        Some(pol) => !pol.is_egress_blocked() && !pol.is_repo_revoked(&loc.repo),
        None => true,
    }
}

fn run_mcp_over_socket(
    socket: &std::path::Path,
    policy: LaunchPolicy,
    http_cfg: Option<HttpServerConfig>,
    audit: Option<Arc<dyn AuditRecorder>>,
    task_store: Option<Arc<dyn TaskStorePort>>,
) {
    let client: Arc<dyn AppDispatcher> = Arc::new(IpcClient::new(socket.to_path_buf()));
    let egress_blocked = policy
        .egress
        .as_ref()
        .is_some_and(EgressPolicy::is_egress_blocked);
    let egress_for_bridge = policy.egress.clone();
    let mut server = match TwoBrainMcp::try_new_with_audit(client, policy, audit) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("mcp init error: {err}");
            std::process::exit(1);
        }
    };
    if let Some(ts) = task_store {
        server = server.with_task_store(ts);
    }
    let runtime = build_runtime();
    let sock_for_bridge = socket.to_path_buf();
    let result = runtime.block_on(async move {
        let bridge_cancel = tokio_util::sync::CancellationToken::new();
        // Probe & claim one live daemon event stream BEFORE advertising `resources.subscribe`
        // so older daemons, exhausted quotas, or blocked-egress policies stay honest fail-closed.
        let bridge_task = if egress_blocked {
            None
        } else if let Ok(initial_stream) =
            tb_ipc::connect_resource_event_stream(&sock_for_bridge).await
        {
            let resource_hub = ResourceUpdateHub::new();
            server = server.with_remote_resource_updates(resource_hub.clone());
            let hub_for_bridge = resource_hub.clone();
            Some(tb_ipc::spawn_resource_event_bridge_with_initial(
                sock_for_bridge,
                Some(initial_stream),
                bridge_cancel.clone(),
                move |loc| {
                    if locator_allowed_by_egress(egress_for_bridge.as_ref(), &loc) {
                        hub_for_bridge.notify_locator(&loc);
                    }
                },
            ))
        } else {
            None
        };
        let res = match http_cfg {
            Some(cfg) => server.serve_http(cfg).await,
            None => server.serve_stdio().await,
        };
        bridge_cancel.cancel();
        if let Some(task) = bridge_task {
            let _ = task.await;
        }
        res
    });
    if let Err(err) = result {
        eprintln!("mcp server error: {err}");
        std::process::exit(1);
    }
}

fn run_mcp_in_process(
    workspace: &std::path::Path,
    policy: LaunchPolicy,
    http_cfg: Option<HttpServerConfig>,
    audit: Option<Arc<dyn AuditRecorder>>,
    hybrid: &HybridCliArgs,
) {
    // Validate CLI flags & model JSON BEFORE any disk side effects or workspace load.
    let prepared_hybrid = match prepare_hybrid_cli_config(hybrid) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let canonical = match std::fs::canonicalize(workspace) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error resolving workspace '{}': {err}", workspace.display());
            std::process::exit(1);
        }
    };
    if let Err(err) = tb_journal::recover_outcome_registry(&canonical) {
        eprintln!("error recovering outcome registry: {err}");
        std::process::exit(1);
    }
    let (store, snapshot) = match tb_fs_git::load_snapshot(&canonical) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", canonical.display());
            std::process::exit(1);
        }
    };
    let outcomes = Arc::new(FileOutcomeStore::for_workspace(&canonical));
    let task_store: Arc<dyn TaskStorePort> = Arc::new(FileTaskStore::for_workspace(&canonical));
    let run_receipt_store: Arc<dyn RunReceiptStorePort> =
        Arc::new(RunReceiptStore::for_workspace(&canonical));
    let app = Arc::new(
        App::with_outcomes(store, snapshot, outcomes)
            .with_task_store(Arc::clone(&task_store))
            .with_run_receipt_store(run_receipt_store),
    );
    let hybrid_sweep_ttl = match apply_prepared_hybrid(&app, prepared_hybrid) {
        Ok(ttl) => ttl,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    };
    let disp: Arc<dyn AppDispatcher> = Arc::clone(&app) as Arc<dyn AppDispatcher>;
    let egress_blocked = policy
        .egress
        .as_ref()
        .is_some_and(EgressPolicy::is_egress_blocked);
    let resource_hub = if egress_blocked {
        None
    } else {
        Some(ResourceUpdateHub::new())
    };
    let mut server = match TwoBrainMcp::try_new_with_audit(disp, policy, audit) {
        Ok(s) => s.with_task_store(task_store),
        Err(err) => {
            eprintln!("mcp init error: {err}");
            std::process::exit(1);
        }
    };
    if let Some(ref hub) = resource_hub {
        server = server.with_resource_updates(hub.clone());
    }
    let runtime = build_runtime();
    let result = runtime.block_on(async move {
        let watcher_cb: Option<LocatorNotifyCallback> = resource_hub.map(|hub| {
            Arc::new(move |loc: &tb_contracts::Locator| {
                hub.notify_locator(loc);
            }) as LocatorNotifyCallback
        });
        let (_watcher, refresh_task) = spawn_watcher(canonical, Arc::clone(&app), watcher_cb);
        let hybrid_sweep_task =
            hybrid_sweep_ttl.map(|ttl| spawn_hybrid_idle_sweeper(Arc::clone(&app), ttl));
        let res = match http_cfg {
            Some(cfg) => server.serve_http(cfg).await,
            None => server.serve_stdio().await,
        };
        if let Some(task) = hybrid_sweep_task {
            task.abort();
        }
        refresh_task.abort();
        res
    });
    if let Err(err) = result {
        eprintln!("mcp server error: {err}");
        std::process::exit(1);
    }
}

fn build_runtime() -> tokio::runtime::Runtime {
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error starting runtime: {err}");
            std::process::exit(1);
        }
    }
}

/// Bounded Tokio runtime for `2brain daemon start` (`worker_threads = 2`,
/// `max_blocking_threads = 32`, `thread_keep_alive = 10s`) limiting idle glibc per-thread
/// arenas while preventing long-polling `tb_watch` clients from starving IPC requests (Rule #45).
fn build_daemon_runtime() -> tokio::runtime::Runtime {
    match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(32)
        .thread_keep_alive(Duration::from_secs(10))
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("error starting daemon runtime: {err}");
            std::process::exit(1);
        }
    }
}

fn is_mutating_fs_event(kind: &notify::EventKind) -> bool {
    use notify::EventKind;
    use notify::event::{AccessKind, AccessMode, ModifyKind};
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) => true,
        EventKind::Modify(ModifyKind::Metadata(_)) => false,
        EventKind::Modify(_) => true,
        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        EventKind::Access(_) | EventKind::Any | EventKind::Other => false,
    }
}

fn is_relevant_watch_path(path: &std::path::Path) -> bool {
    if path.components().any(|c| c.as_os_str() == ".git") {
        return false;
    }
    let lossy = path.to_string_lossy();
    if lossy.contains(".2brain/engine") || lossy.contains(".2brain\\engine") {
        return false;
    }
    let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    fname.ends_with(".md")
        || fname.ends_with(".type.yaml")
        || fname == "repo.yaml"
        || fname == "ignore"
        || fname == "workspace.yaml"
        || path.is_dir()
}

fn diff_changed_locators(
    prev: &tb_app::VaultSnapshot,
    fresh: &tb_app::VaultSnapshot,
) -> Vec<tb_contracts::Locator> {
    let mut changed = Vec::new();
    for (loc, f_new) in &fresh.files {
        match prev.files.get(loc) {
            Some(f_old) if Arc::ptr_eq(f_old, f_new) || f_old.sha256 == f_new.sha256 => {}
            _ => changed.push(loc.clone()),
        }
    }
    for loc in prev.files.keys() {
        if !fresh.files.contains_key(loc) {
            changed.push(loc.clone());
        }
    }
    changed.sort();
    changed
}

fn diff_changed_locators_from_digests(
    prev: &std::collections::BTreeMap<tb_contracts::Locator, tb_contracts::RevisionDigest>,
    fresh: &tb_app::VaultSnapshot,
) -> Vec<tb_contracts::Locator> {
    let mut changed = Vec::new();
    for (loc, f_new) in &fresh.files {
        match prev.get(loc) {
            Some(old_sha) if *old_sha == f_new.sha256 => {}
            _ => changed.push(loc.clone()),
        }
    }
    for loc in prev.keys() {
        if !fresh.files.contains_key(loc) {
            changed.push(loc.clone());
        }
    }
    changed.sort();
    changed
}

type LocatorNotifyCallback = Arc<dyn Fn(&tb_contracts::Locator) + Send + Sync>;

fn spawn_watcher(
    watch_root: PathBuf,
    app: Arc<App<tb_fs_git::FsWorkspaceStore>>,
    on_locator_changed: Option<LocatorNotifyCallback>,
) -> (
    Option<notify::RecommendedWatcher>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<PathBuf>>(64);
    let overflowed = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(tokio::sync::Notify::new());
    let overflowed_cb = Arc::clone(&overflowed);
    let wake_cb = Arc::clone(&wake);
    let mut watcher =
        match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                if !is_mutating_fs_event(&ev.kind) {
                    return;
                }
                let relevant: Vec<PathBuf> = ev
                    .paths
                    .into_iter()
                    .filter(|p| is_relevant_watch_path(p))
                    .collect();
                if !relevant.is_empty() {
                    match tx.try_send(relevant) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            // Record overflow and wake the consumer so a full reload is guaranteed
                            // even if a burst filled the channel mid-scan.
                            overflowed_cb.store(true, Ordering::SeqCst);
                            wake_cb.notify_one();
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
                    }
                }
            }
        }) {
            Ok(w) => Some(w),
            Err(err) => {
                eprintln!("warning: filesystem watcher disabled: {err}");
                None
            }
        };
    if let Some(ref mut w) = watcher
        && let Err(err) = w.watch(&watch_root, RecursiveMode::Recursive)
    {
        eprintln!(
            "warning: filesystem watcher disabled for '{}': {err}",
            watch_root.display()
        );
        watcher = None;
    }
    // Dedicated OS reload worker thread isolated from Tokio's blocking pool so concurrent
    // long-polling `tb_watch` calls can NEVER starve filesystem watcher reloads (Rule #2/#45).
    type ReloadJob = (bool, Vec<PathBuf>, tokio::sync::oneshot::Sender<()>);
    let (reload_tx, reload_rx) = std::sync::mpsc::channel::<ReloadJob>();
    let worker_root = watch_root.clone();
    let worker_app = Arc::clone(&app);
    let worker_cb = on_locator_changed;
    if let Err(err) = std::thread::Builder::new()
        .name("2brain-watcher".to_owned())
        .spawn(move || {
            while let Ok((force_full, changed, done_tx)) = reload_rx.recv() {
                let res = worker_app.refresh_snapshot_serialized(|prev, next_gen| {
                    if force_full {
                        tb_fs_git::load_snapshot_with_generation(&worker_root, next_gen)
                    } else {
                        tb_fs_git::refresh_snapshot_incremental(
                            &worker_root,
                            prev,
                            &changed,
                            next_gen,
                        )
                    }
                });
                if let Ok((prev, fresh)) = res
                    && let Some(ref notify_cb) = worker_cb
                {
                    for loc in &diff_changed_locators(&prev, &fresh) {
                        notify_cb(loc);
                    }
                }
                let _ = done_tx.send(());
            }
        })
    {
        eprintln!("warning: watcher reload worker failed to start: {err}");
    }

    let task = tokio::spawn(async move {
        loop {
            let mut changed: Vec<PathBuf> = tokio::select! {
                maybe = rx.recv() => match maybe {
                    Some(paths) => paths,
                    None => break,
                },
                () = wake.notified() => Vec::new(),
            };
            tokio::time::sleep(Duration::from_millis(60)).await;
            while let Ok(more) = rx.try_recv() {
                changed.extend(more);
            }
            // Clear overflow BEFORE scanning so any concurrent overflow arriving during the
            // scan sets the flag again and re-notifies `wake` for a follow-up full pass.
            let force_full = overflowed.swap(false, Ordering::SeqCst);
            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
            if reload_tx.send((force_full, changed, done_tx)).is_err() {
                break;
            }
            let _ = done_rx.await;
        }
    });
    (watcher, task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::EventKind;
    use notify::event::{
        AccessKind, AccessMode, CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind,
        RenameMode,
    };

    #[test]
    fn watcher_filter_ignores_read_access_and_atime_metadata_to_prevent_reload_storm() {
        assert!(!is_mutating_fs_event(&EventKind::Access(AccessKind::Open(
            AccessMode::Any
        ))));
        assert!(!is_mutating_fs_event(&EventKind::Access(
            AccessKind::Close(AccessMode::Read)
        )));
        assert!(!is_mutating_fs_event(&EventKind::Modify(
            ModifyKind::Metadata(MetadataKind::AccessTime)
        )));

        assert!(is_mutating_fs_event(&EventKind::Create(CreateKind::File)));
        assert!(is_mutating_fs_event(&EventKind::Remove(RemoveKind::File)));
        assert!(is_mutating_fs_event(&EventKind::Modify(ModifyKind::Data(
            DataChange::Content
        ))));
        assert!(is_mutating_fs_event(&EventKind::Modify(ModifyKind::Name(
            RenameMode::Both
        ))));
        assert!(is_mutating_fs_event(&EventKind::Access(AccessKind::Close(
            AccessMode::Write
        ))));
    }

    #[test]
    fn diff_changed_locators_detects_added_modified_and_removed_notes() {
        let make_indexed = |path: &str, body: &str| {
            let loc = tb_contracts::Locator::new("vault", path).unwrap();
            let doc = tb_syntax::parse_document(body.as_bytes()).unwrap();
            (
                loc.clone(),
                Arc::new(tb_app::IndexedFile {
                    locator: loc,
                    sha256: tb_contracts::RevisionDigest::of_bytes(body.as_bytes()),
                    short_hash: "1111222233334444".to_owned(),
                    size_bytes: body.len(),
                    raw_text: body.into(),
                    doc,
                    description: None,
                    declared_type: None,
                }),
            )
        };
        let mut prev = tb_app::VaultSnapshot::empty();
        let (la, fa) = make_indexed("a.md", "unchanged");
        let (lb, fb) = make_indexed("b.md", "v1");
        let (lc, fc) = make_indexed("c.md", "removed");
        prev.files.insert(la.clone(), fa.clone());
        prev.files.insert(lb.clone(), fb);
        prev.files.insert(lc.clone(), fc);

        let mut fresh = tb_app::VaultSnapshot::empty();
        let (_, fb2) = make_indexed("b.md", "v2");
        let (ld, fd) = make_indexed("d.md", "added");
        fresh.files.insert(la, fa);
        fresh.files.insert(lb.clone(), fb2);
        fresh.files.insert(ld.clone(), fd);

        let diff = diff_changed_locators(&prev, &fresh);
        assert_eq!(diff, vec![lb, lc, ld]);
    }

    #[tokio::test]
    async fn socket_bridge_enforces_egress_revocation_and_forwards_daemon_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".2brain")).unwrap();
        std::fs::write(ws.join(".2brain/repo.yaml"), "name: allowed\n").unwrap();
        std::fs::write(
            ws.join("note.md"),
            "---\ndescription: initial note\n---\n\nhello\n",
        )
        .unwrap();

        let (store, snap) = tb_fs_git::load_snapshot(&ws).unwrap();
        let app = Arc::new(App::new(store, snap));
        let event_hub = tb_ipc::IpcEventHub::new();
        let last_published = Arc::new(std::sync::Mutex::new(snapshot_digest_cursor(
            &app.snapshot(),
        )));
        let disp: Arc<dyn AppDispatcher> = Arc::new(EventNotifyingDispatcher {
            app: Arc::clone(&app),
            last_published,
            events: event_hub.clone(),
        });
        let sock = dir.path().join("daemon.sock");
        let sock_srv = sock.clone();
        let hub_srv = event_hub.clone();
        let srv = tokio::spawn(async move {
            let _ = tb_ipc::serve_unix_socket_with_events(&sock_srv, disp, Some(hub_srv)).await;
        });
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let egress = EgressPolicy {
            allowed_repos: vec!["allowed".to_owned()],
            revoked_repos: vec!["secret".to_owned()],
            egress_destination: "local".to_owned(),
            allow_external_egress: false,
            audit_log_path: None,
        };
        let mcp_hub = ResourceUpdateHub::new();
        let mut mcp_rx = mcp_hub.subscribe();
        let cancel = tokio_util::sync::CancellationToken::new();
        let hub_cb = mcp_hub.clone();
        let egress_cb = Some(egress.clone());
        let bridge =
            tb_ipc::spawn_resource_event_bridge(sock.clone(), cancel.clone(), move |loc| {
                if locator_allowed_by_egress(egress_cb.as_ref(), &loc) {
                    hub_cb.notify_locator(&loc);
                }
            });

        tokio::time::sleep(Duration::from_millis(120)).await;

        // 1. Revoked repo event published by daemon must NEVER cross the bridge filter.
        event_hub.publish_locator(tb_contracts::Locator::new("secret", "classified.md").unwrap());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            mcp_rx.try_recv().is_err(),
            "revoked repository event must be dropped fail-closed"
        );

        // 2. Real mutation over IpcClient triggers EventNotifyingDispatcher -> daemon push -> bridge -> ResourceUpdateHub.
        let ipc_client = IpcClient::new(sock.clone());
        let create_args = serde_json::json!({
            "repo": "allowed",
            "path": "pushed.md",
            "content": "---\ndescription: pushed over ipc\n---\n\nbody\n"
        })
        .as_object()
        .unwrap()
        .clone();
        tokio::task::spawn_blocking(move || ipc_client.call_mutation("create_file", &create_args))
            .await
            .expect("blocking task joined")
            .expect("create_file over IPC succeeds");

        let got_uri = tokio::time::timeout(Duration::from_secs(2), mcp_rx.recv())
            .await
            .expect("expected pushed resource notification")
            .expect("broadcast ok");
        assert_eq!(got_uri, "2brain://allowed/pushed.md");

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), bridge).await;
        srv.abort();
        let _ = srv.await;
    }

    #[test]
    fn hybrid_eval_args_and_model_json_fail_closed() {
        assert!(
            validate_hybrid_eval_args(Some(1.5), false, 32, 32, false, None, None, None).is_err()
        );
        assert!(
            validate_hybrid_eval_args(Some(-0.1), false, 32, 32, false, None, None, None).is_err()
        );
        assert!(
            validate_hybrid_eval_args(Some(f64::NAN), false, 32, 32, false, None, None, None)
                .is_err()
        );
        assert!(
            validate_hybrid_eval_args(Some(0.2), true, 32, 32, false, None, None, None).is_err()
        );
        assert!(
            validate_hybrid_eval_args(Some(0.25), false, 0, 32, false, None, None, None).is_err()
        );
        assert!(
            validate_hybrid_eval_args(Some(0.25), false, 32, 0, false, None, None, None).is_err()
        );
        assert!(validate_hybrid_eval_args(None, true, 32, 32, false, None, None, None).is_ok());
        assert!(
            validate_hybrid_eval_args(Some(0.25), false, 32, 32, false, None, None, None).is_ok()
        );

        // T7: Fail-closed semantic recall CLI argument validation.
        assert!(
            validate_semantic_recall_args(true, Some(0), None, None).is_err(),
            "top_k == 0 must fail closed"
        );
        for bad_cos in [f64::NAN, -0.1, 1.1, f64::INFINITY] {
            assert!(
                validate_semantic_recall_args(true, None, Some(bad_cos), None).is_err(),
                "min_cos={bad_cos} must fail closed"
            );
        }
        for bad_rrf in [0.0, -5.0, f64::INFINITY, f64::NAN] {
            assert!(
                validate_semantic_recall_args(true, None, None, Some(bad_rrf)).is_err(),
                "rrf_k={bad_rrf} must fail closed"
            );
        }
        assert!(
            validate_semantic_recall_args(false, Some(10), None, None).is_err(),
            "--recall-top-k without --semantic-recall must fail closed"
        );
        assert!(
            validate_semantic_recall_args(false, None, Some(0.3), None).is_err(),
            "--recall-min-cos without --semantic-recall must fail closed"
        );
        assert!(
            validate_semantic_recall_args(false, None, None, Some(30.0)).is_err(),
            "--rrf-k without --semantic-recall must fail closed"
        );
        assert!(validate_semantic_recall_args(true, Some(25), Some(0.25), Some(60.0)).is_ok());

        // Every recall flag sets HybridCliArgs::has_any_flag() so mcp --info, socket mode,
        // and missing --hybrid-model all fail closed before workspace load.
        let recall_only = HybridCliArgs {
            semantic_recall: true,
            ..HybridCliArgs::default()
        };
        assert!(recall_only.has_any_flag());
        assert!(prepare_hybrid_cli_config(&recall_only).is_err());
        assert!(
            HybridCliArgs {
                recall_top_k: Some(10),
                ..HybridCliArgs::default()
            }
            .has_any_flag()
        );
        assert!(
            HybridCliArgs {
                recall_min_cos: Some(0.2),
                ..HybridCliArgs::default()
            }
            .has_any_flag()
        );
        assert!(
            HybridCliArgs {
                rrf_k: Some(60.0),
                ..HybridCliArgs::default()
            }
            .has_any_flag()
        );

        let tmp = tempfile::tempdir().unwrap();
        // Directory is non-regular -> must fail closed.
        let dir_err = read_hybrid_model_file_json(tmp.path()).err().unwrap();
        assert!(dir_err.contains("regular file"), "got: {dir_err}");

        // Unknown JSON field must fail closed via #[serde(deny_unknown_fields)].
        let bad_json = tmp.path().join("bad_model.json");
        std::fs::write(
            &bad_json,
            r#"{"dim": 2, "vectors": {"a": [1.0, 0.0]}, "unexpected_field": true}"#,
        )
        .unwrap();
        let unk_err = read_hybrid_model_file_json(&bad_json).err().unwrap();
        assert!(unk_err.contains("unknown field"), "got: {unk_err}");

        // Debt #3: --http-token-file and --policy reject symlinks fail-closed via O_NOFOLLOW.
        let real_tok = tmp.path().join("token.txt");
        std::fs::write(&real_tok, "super-secret-token\n").unwrap();
        assert_eq!(
            resolve_http_token(Some(&real_tok)).unwrap(),
            Some("super-secret-token".to_owned())
        );
        let sym_tok = tmp.path().join("token-link.txt");
        std::os::unix::fs::symlink(&real_tok, &sym_tok).unwrap();
        assert!(resolve_http_token(Some(&sym_tok)).is_err());

        let real_pol = tmp.path().join("policy.json");
        std::fs::write(&real_pol, r#"{"allowed_repos":["public"]}"#).unwrap();
        assert!(load_egress_policy(&real_pol).is_ok());
        let sym_pol = tmp.path().join("policy-link.json");
        std::os::unix::fs::symlink(&real_pol, &sym_pol).unwrap();
        assert!(load_egress_policy(&sym_pol).is_err());
    }

    #[test]
    fn t10_clap_json_leaves_and_cli_schemas_are_in_strict_bijection() {
        fn collect_json_subcommands(
            cmd: &clap::Command,
            prefix: &mut Vec<String>,
            out: &mut std::collections::BTreeSet<String>,
        ) {
            let has_json = cmd
                .get_arguments()
                .any(|a| !a.is_hide_set() && a.get_long() == Some("json"));
            let has_subcommands = cmd
                .get_subcommands()
                .any(|s| !s.is_hide_set() && s.get_name() != "help");
            if has_json && !prefix.is_empty() && !has_subcommands {
                out.insert(prefix.join(" "));
            }
            for sub in cmd.get_subcommands() {
                if sub.is_hide_set() || sub.get_name() == "help" {
                    continue;
                }
                prefix.push(sub.get_name().to_owned());
                collect_json_subcommands(sub, prefix, out);
                prefix.pop();
            }
        }

        let mut root = Cli::command();
        root.build();
        let mut clap_json_cmds = std::collections::BTreeSet::new();
        let mut prefix = Vec::new();
        collect_json_subcommands(&root, &mut prefix, &mut clap_json_cmds);

        let mut schema_cmds = std::collections::BTreeSet::new();
        for spec in schema_cmd::CLI_SCHEMAS {
            assert!(
                schema_cmds.insert(spec.command.to_owned()),
                "duplicate CLI_SCHEMAS entry '{}'",
                spec.command
            );
            let resolved =
                schema_cmd::resolve_clap_subcommand(&root, spec.command).unwrap_or_else(|| {
                    panic!(
                        "CLI_SCHEMAS entry '{}' does not resolve in Cli::command()",
                        spec.command
                    )
                });
            let (flags, _positionals) = schema_cmd::extract_clap_args(resolved);
            assert!(
                flags.iter().any(|f| f.long.as_deref() == Some("--json")),
                "CLI_SCHEMAS entry '{}' resolved in clap but lacks --json flag",
                spec.command
            );
        }

        let missing_in_schemas: Vec<&String> = clap_json_cmds.difference(&schema_cmds).collect();
        let extra_in_schemas: Vec<&String> = schema_cmds.difference(&clap_json_cmds).collect();
        assert!(
            missing_in_schemas.is_empty(),
            "clap --json commands missing from CLI_SCHEMAS: {missing_in_schemas:?}"
        );
        assert!(
            extra_in_schemas.is_empty(),
            "CLI_SCHEMAS entries missing from clap --json leaves: {extra_in_schemas:?}"
        );
    }

    #[test]
    fn doc_tool_references_and_mcp_info_line_match_live_catalog() {
        let sum = tb_mcp::catalog_summary();
        let line = format_mcp_info_tools_line(&sum);
        assert!(line.contains("54 core (38 read-only, 16 mutating)"));
        assert!(line.contains("15 cognitive"));
        assert!(line.contains("5 workflow"));

        // Every `tb_*` identifier referenced across SKILL.md, docs/llms.txt, guide.rs, and
        // built-in tb-skills MUST exist in TOOL_CATALOG (or be a facade router).
        let valid_names: std::collections::HashSet<&str> = tb_mcp::TOOL_CATALOG
            .iter()
            .map(|s| s.name)
            .chain(["tb_query", "tb_mutate", "tb_analyze", "tb_help"])
            .collect();

        let extract_tb_tokens = |text: &str| -> Vec<String> {
            let bytes = text.as_bytes();
            let mut out = Vec::new();
            let mut i = 0usize;
            while i + 3 < bytes.len() {
                let boundary =
                    i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                if boundary && &bytes[i..i + 3] == b"tb_" {
                    let mut j = i + 3;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    if j > i + 3 {
                        out.push(text[i..j].to_owned());
                    }
                    i = j;
                } else {
                    i += 1;
                }
            }
            out
        };

        let mut corpus: Vec<(String, String)> = Vec::new();
        for &topic in guide::AVAILABLE_TOPICS {
            let (name, body) = guide::render_guide(Some(topic)).unwrap();
            corpus.push((format!("guide:{name}"), body.to_owned()));
        }
        let skill_cat = tb_skills::SkillCatalog::from_snapshot(&tb_app::VaultSnapshot::empty());
        for skill in skill_cat.list() {
            for f in &skill.files {
                corpus.push((format!("tb-skills:{}", f.uri), f.content.clone()));
            }
        }

        let mut total_checked = 0usize;
        for (source, body) in &corpus {
            for tok in extract_tb_tokens(body) {
                total_checked += 1;
                assert!(
                    valid_names.contains(tok.as_str()),
                    "stale/unknown MCP tool token '{tok}' found in {source}"
                );
            }
        }
        assert!(
            total_checked >= 40,
            "expected >= 40 tb_* doc references checked, got {total_checked}"
        );
    }

    #[test]
    fn read_hybrid_model_file_rejects_symlink_and_oversize() {
        let dir = tempfile::tempdir().expect("tempdir");
        let valid_path = dir.path().join("model.json");
        let payload = r#"{"dim":2,"vectors":{"hello":[1.0,0.0]}}"#;
        std::fs::write(&valid_path, payload).expect("write model");

        // Regular file within cap succeeds.
        let parsed = read_hybrid_model_file_json_with_cap(&valid_path, 1024)
            .expect("valid model within cap");
        assert_eq!(parsed.dim, 2);

        // Symlink MUST be rejected fail-closed via O_NOFOLLOW.
        let symlink_path = dir.path().join("model-link.json");
        std::os::unix::fs::symlink(&valid_path, &symlink_path).expect("symlink");
        let sym_err = read_hybrid_model_file_json_with_cap(&symlink_path, 1024)
            .expect_err("symlink must be rejected");
        assert!(
            sym_err.contains("symlink") || sym_err.contains("ELOOP") || sym_err.contains("levels"),
            "unexpected symlink error: {sym_err}"
        );

        // Oversize file (payload.len() > cap) MUST be rejected fail-closed.
        let tiny_cap = (payload.len() as u64).saturating_sub(1);
        let size_err = read_hybrid_model_file_json_with_cap(&valid_path, tiny_cap)
            .expect_err("oversize file must be rejected");
        assert!(
            size_err.contains("cap"),
            "unexpected oversize error: {size_err}"
        );

        // Non-regular file (directory) MUST be rejected fail-closed.
        let dir_err = read_hybrid_model_file_json_with_cap(dir.path(), 1024)
            .expect_err("directory must be rejected");
        assert!(
            dir_err.contains("regular file"),
            "unexpected directory error: {dir_err}"
        );
    }

    #[test]
    fn hybrid_loader_autodetects_tbvec_and_legacy_json_nofollow() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Legacy JSON
        let json_path = dir.path().join("legacy.json");
        std::fs::write(&json_path, r#"{"dim":2,"vectors":{"hello":[1.0,0.0]}}"#)
            .expect("write json");
        validate_hybrid_model_file_with_cap(&json_path, 4096, 64 * 1024)
            .expect("legacy JSON validates");

        // 2. Binary TBVEC v1
        let tbvec_path = dir.path().join("model.tbvec");
        let mut wire = Vec::new();
        wire.extend_from_slice(tb_search::tbvec::TBVEC_MAGIC_V1);
        wire.push(tb_search::tbvec::TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK);
        wire.extend_from_slice(&2u16.to_le_bytes());
        wire.extend_from_slice(&1u32.to_le_bytes());
        wire.extend_from_slice(&0u16.to_le_bytes());
        wire.extend_from_slice(&5u16.to_le_bytes());
        wire.extend_from_slice(b"hello");
        wire.extend_from_slice(&tb_search::tbvec::f32_to_f16(1.0).to_le_bytes());
        wire.extend_from_slice(&tb_search::tbvec::f32_to_f16(0.0).to_le_bytes());
        std::fs::write(&tbvec_path, &wire).expect("write tbvec");

        validate_hybrid_model_file_with_cap(&tbvec_path, 4096, 64 * 1024)
            .expect("binary TBVEC validates");

        // 3. Symlink to TBVEC rejected via O_NOFOLLOW
        let sym_tbvec = dir.path().join("link.tbvec");
        std::os::unix::fs::symlink(&tbvec_path, &sym_tbvec).expect("symlink");
        assert!(validate_hybrid_model_file_with_cap(&sym_tbvec, 4096, 64 * 1024).is_err());

        // 4. Unsupported TBVEC version rejected
        let bad_ver = dir.path().join("bad-ver.tbvec");
        let mut bad_wire = wire.clone();
        bad_wire[6] = 0x02;
        std::fs::write(&bad_ver, &bad_wire).expect("write bad ver");
        let err = validate_hybrid_model_file_with_cap(&bad_ver, 4096, 64 * 1024).unwrap_err();
        assert!(err.contains("unsupported TBVEC format version"));

        // 5. Hybrid-rerank streaming load succeeds for BOTH .tbvec and legacy .json
        #[cfg(feature = "hybrid-rerank")]
        {
            let m_bin =
                load_hybrid_model_file_with_cap(&tbvec_path, 4096, 64 * 1024).expect("load .tbvec");
            let m_json =
                load_hybrid_model_file_with_cap(&json_path, 4096, 64 * 1024).expect("load .json");
            assert_eq!(m_bin.dim(), 2);
            assert_eq!(m_bin.vocab_len(), 1);
            assert_eq!(m_bin.encode("hello"), m_json.encode("hello"));
            assert!(load_hybrid_model_file_with_cap(&sym_tbvec, 4096, 64 * 1024).is_err());
        }
    }

    #[test]
    fn read_regular_file_nofollow_optional_guards_missing_symlink_oversize_dir_and_fifo() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Missing file returns Ok(None).
        let missing = dir.path().join("does-not-exist.jsonl");
        assert_eq!(
            read_regular_file_to_string_nofollow_optional(&missing, 1024, "test file")
                .expect("missing optional file must return Ok(None)"),
            None
        );

        // 2. Regular file within cap returns Ok(Some(contents)).
        let valid = dir.path().join("ok.jsonl");
        std::fs::write(&valid, "{\"ok\":true}\n").expect("write regular");
        assert_eq!(
            read_regular_file_to_string_nofollow_optional(&valid, 1024, "test file")
                .expect("regular file within cap"),
            Some("{\"ok\":true}\n".to_owned())
        );

        // 3. Regular file > cap fails closed.
        let oversize_err = read_regular_file_to_string_nofollow_optional(&valid, 4, "test file")
            .expect_err("oversized file must fail closed");
        assert!(oversize_err.contains("cap"), "err={oversize_err}");

        // 4. Live symlink fails closed (ELOOP).
        let sym = dir.path().join("sym.jsonl");
        std::os::unix::fs::symlink(&valid, &sym).expect("symlink");
        assert!(read_regular_file_to_string_nofollow_optional(&sym, 1024, "test file").is_err());

        // 5. Dangling symlink MUST fail closed (ELOOP, NOT Ok(None)!).
        let dangling = dir.path().join("dangling.jsonl");
        std::os::unix::fs::symlink(dir.path().join("nonexistent-target.jsonl"), &dangling)
            .expect("dangling symlink");
        assert!(
            read_regular_file_to_string_nofollow_optional(&dangling, 1024, "test file").is_err(),
            "dangling symlink must fail closed rather than returning Ok(None)"
        );

        // 6. Directory fails closed (non-regular).
        let dir_err = read_regular_file_to_string_nofollow_optional(dir.path(), 1024, "test file")
            .expect_err("directory must fail closed");
        assert!(dir_err.contains("regular file"), "err={dir_err}");

        // 7. FIFO fails closed immediately without blocking (O_NONBLOCK + fstat regular check).
        let fifo = dir.path().join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo failed");
        let fifo_err = read_regular_file_to_string_nofollow_optional(&fifo, 1024, "test file")
            .expect_err("FIFO must fail closed immediately");
        assert!(fifo_err.contains("regular file"), "err={fifo_err}");
    }

    #[test]
    fn w38_t8_cli_debug_assert_and_in_process_flags_no_collision() {
        // Verifies zero Clap flag collisions between per-subcommand `--in-process` bool flags
        // and `mcp --in-process <PATH>`.
        let cmd = Cli::command();
        cmd.debug_assert();

        // Parse both `mcp --in-process <PATH>` and read-only `--in-process` flags cleanly.
        let parsed_mcp = Cli::try_parse_from(["2brain", "mcp", "--in-process", "/tmp/ws"])
            .expect("mcp --in-process <PATH> must parse");
        assert!(matches!(
            parsed_mcp.command,
            Command::Mcp {
                in_process: Some(_),
                ..
            }
        ));

        for sub in [
            "wakeup",
            "mentions",
            "analyze",
            "health",
            "fragility",
            "surprising",
            "audit-claims",
            "duplicates",
        ] {
            let parsed = Cli::try_parse_from(["2brain", sub, "/tmp/ws", "--in-process"])
                .unwrap_or_else(|e| panic!("subcommand '{sub} --in-process' failed to parse: {e}"));
            assert!(
                !matches!(parsed.command, Command::Mcp { .. }),
                "unexpected command variant"
            );
        }
        let parsed_br =
            Cli::try_parse_from(["2brain", "blast-radius", "/tmp/ws", "a.md", "--in-process"])
                .expect("blast-radius --in-process must parse");
        assert!(matches!(
            parsed_br.command,
            Command::BlastRadius {
                in_process: true,
                ..
            }
        ));
    }

    #[test]
    fn w38_b2_four_concurrent_tb_watch_never_starve_watcher_reload() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".2brain")).unwrap();
        std::fs::write(ws.join(".2brain/repo.yaml"), "name: vault\n").unwrap();
        std::fs::write(ws.join("note.md"), "# Note\nInitial body.\n").unwrap();
        let canonical = std::fs::canonicalize(&ws).unwrap();

        let (store, snap) = tb_fs_git::load_snapshot(&canonical).unwrap();
        let initial_gen = snap.generation.0;
        let app = Arc::new(App::new(store, snap));

        let rt = build_daemon_runtime();
        rt.block_on(async move {
            let (_watcher, refresh_task) = spawn_watcher(canonical.clone(), Arc::clone(&app), None);

            // Park 4 concurrent long-polling `tb_watch` calls on Tokio's blocking pool.
            let mut watch_handles = Vec::new();
            for _ in 0..4 {
                let app_w = Arc::clone(&app);
                watch_handles.push(tokio::task::spawn_blocking(move || {
                    app_w.watch(Some(initial_gen), 15_000)
                }));
            }

            tokio::time::sleep(Duration::from_millis(120)).await;
            std::fs::write(canonical.join("note.md"), "# Note\nExternal disk update.\n").unwrap();

            // Dedicated watcher OS thread must reload and unblock ALL 4 watchers promptly.
            let started = Instant::now();
            for h in watch_handles {
                let res = tokio::time::timeout(Duration::from_secs(5), h)
                    .await
                    .expect("tb_watch timed out waiting for watcher reload (starvation!)")
                    .expect("watch task panicked")
                    .expect("watch returned error");
                assert_eq!(res["watch"]["changed"], serde_json::json!(true));
                assert!(
                    res["watch"]["generation"].as_u64().unwrap() > initial_gen,
                    "expected generation > {initial_gen}, got {res}"
                );
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "watchers must unblock immediately, not wait for 15s timeout"
            );
            refresh_task.abort();
        });
    }
}
