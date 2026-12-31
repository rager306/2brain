//! Application layer: hexagonal ports (traits), immutable `VaultSnapshot`,
//! `ArcSwap` lock-free serving, and complete read/write/analytics use cases (0 I/O).
//!
//! Depends ONLY on `crates/domain/*`. Concrete I/O adapters live in
//! `crates/adapters/*` and are wired once in `crates/bin/two-brain`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Condvar, Mutex};

pub mod actualize;
mod analytics;
pub mod atomic_batch;
mod batch_atomic;
pub mod context;
mod dispatch;
mod dispatch_read;
pub mod doctor;
pub mod enrich;
pub mod fpa;
#[cfg(test)]
mod fpa_tests;
#[cfg(feature = "hybrid-rerank")]
pub mod hybrid;
pub mod ingest;
pub mod llm_port;
pub mod mutations;
pub mod overlay;
pub mod procedures;
mod read_core;
mod refresh;
pub mod research;
pub mod research_port;
pub mod search_doc;
pub mod sleep;
mod sleep_grounding;
pub mod sleep_tombstones;
mod write_core;

pub use actualize::{
    ActualizationOptions, HygieneProcedurePlan, build_hygiene_procedure_plan,
    extract_code_anchor_refs, extract_source_hash_drifts, verify_snapshot_code_anchors,
};
pub use analytics::{
    DetectGapsOptions, compute_snapshot_health, detect_unlinked_mentions_in_snapshot,
    snapshot_link_health_counts, snapshot_node_meta,
};
pub use atomic_batch::{
    AtomicBatchSpec, AtomicWriteOp, SupersedeNoteRequest, is_protected_sleep_target,
    splice_superseded_frontmatter,
};
pub use context::{ContextOptions, ContextStrategy};
pub use dispatch::AppDispatcher;
pub use doctor::{
    DoctorApplyResult, DoctorFixEdit, DoctorFixPlan, DoctorOptions, DoctorRunOutput,
    HOST_CHECK_IDS, WORKSPACE_CHECK_IDS, apply_doctor_fix_plan, build_doctor_fix_plan,
    filter_governance_tasks, filter_matches, run_workspace_doctor, validate_only_filters,
};
pub use fpa::{
    DEFAULT_AUDIT_ONLY_PATHS, DEFAULT_WAKEUP_RECALL_BYTES, DEFAULT_WAKEUP_RECALL_ITEMS, FpaOptions,
    MAX_WAKEUP_RECALL_BYTES, MAX_WAKEUP_RECALL_ITEMS, MemberPaths, NoteRecallMeta,
    REJECTED_APPROACHES_HEADING, RejectedApproachMatch, WakeupOptions, WakeupRecallMatch,
    collapse_family_hits, extract_note_recall_meta, fpa_authority_rank, is_fpa_excluded,
    is_rejected_approach_note, match_module_prefix, match_path_glob, normalize_member_subpath,
    validate_dirty_path,
};
pub use mutations::{
    BlockTarget, PromoteSource, WorkspaceMemberAction, validate_block_id, validate_member_role,
    validate_slug,
};
pub use overlay::{OverlayLinkChange, OverlaySpec, SpeculativeOverlayReport, evaluate_overlay};
pub use procedures::{
    INVESTIGATION_STEP_SCHEMA_VERSION, MAX_STORED_RUN_RECEIPTS, OperationStepResult,
    PROCEDURE_SCHEMA_VERSION, Postcondition, PostconditionResult, ProcedureSpec, ProcedureStep,
    RUN_RECEIPT_HISTORY_SCHEMA_VERSION, RUN_RECEIPT_SCHEMA_VERSION, RunReceipt, RunReceiptHistory,
    RunReceiptStorePort, TaskNextStepOptions, TaskScopeGuard, TaskStorePort,
    evaluate_task_next_step,
};
pub use refresh::{InFlightMutationGuard, SnapshotRefreshTiming};
pub use research::{
    ResearchWritebackOptions, ResearchWritebackPlan, build_research_episode_observation,
    build_research_writeback_plan, collect_local_recall_witness, resolve_registry_writeback_config,
    verify_research_postconditions,
};
pub use research_port::{
    FetchPortRequest, FetchPortResponse, ResearchFetchPort, ResearchPortError, ResearchSearchPort,
    SearchHit, SearchPortRequest, SearchPortResponse,
};
pub use search_doc::{extract_claims, extract_claims_scoped};
pub use sleep::{
    ClaimGroundingWarning, PlannedSleepOp, RejectedApproachSummary, SkippedSleepOp, SleepCyclePlan,
    SleepExecutionMode, SleepPlanInput, evaluate_sleep_ops_overlay, plan_sleep_cycle,
    planned_ops_to_atomic_batch, validate_sleep_op_scope_and_protection, validate_writable_repo,
};
pub use sleep_tombstones::{
    MAX_SLEEP_TOMBSTONES, SLEEP_TOMBSTONE_SCHEMA_VERSION, SleepR12DecisionInput, SleepTombstoneKey,
    SleepTombstoneRecord, SleepTombstoneStorePort, build_sleep_r12_review_decision,
};
pub use tb_contracts::trace_ctx;
pub(crate) use write_core::MAX_DURABLE_RESPONSE_BYTES;
pub use write_core::{MAX_POST_WRITE_DIAGNOSTICS, collect_post_write_diagnostics};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tb_cognition::{OrientHint, TopologyReport};
use tb_contracts::{
    CasVerified, EvidenceReceipt, Generation, Locator, RevisionDigest, WriteIntent,
};
pub use tb_graph::TypedLinkGraph;
use tb_schema::{Diagnostic, SchemaRegistry};
use tb_search::{FeedbackLedger, SearchIndex};
use tb_syntax::ParsedDocument;
use thiserror::Error;

/// Wire protocol version for transparent read-only CLI-over-IPC `daemon_info` handshake.
pub const CLI_IPC_PROTOCOL_VERSION: u32 = 1;

/// Error returned by driven `WorkspaceStore` implementations.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("expected_hash_mismatch: {0}")]
    CasMismatch(String),
    #[error("symlink escapes member root: {0}")]
    SymlinkEscape(String),
    #[error("invalid UTF-8 at {0}")]
    InvalidUtf8(String),
    #[error("invalid edit: {0}")]
    InvalidEdit(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("outcome_unknown (post-effect failure): {0}")]
    PostEffectFailure(String),
    #[error("unsupported in current mode: {0}")]
    Unsupported(String),
}

/// Application-layer error with explicit machine-readable stage/reason codes.
#[derive(Debug, Error)]
pub enum AppError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("already_exists: {0}")]
    AlreadyExists(String),
    #[error("expected_hash_mismatch: {0}")]
    CasMismatch(String),
    #[error("policy/path_scope: symlink escapes member root ({0})")]
    SymlinkEscape(String),
    #[error("invalid_utf8: file contains non-UTF-8 bytes ({0})")]
    InvalidUtf8(String),
    #[error("invalid_arguments: {0}")]
    InvalidArguments(String),
    #[error("snapshot_stale: generation advanced during release admission check")]
    SnapshotStale,
    #[error("outcome_quota: {0}")]
    OutcomeQuota(String),
    #[error("outcome_conflict: {0}")]
    OutcomeConflict(String),
    #[error("outcome_unknown: {0}")]
    OutcomeUnknown(String),
    #[error("io_error: {0}")]
    Io(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
}

impl AppError {
    #[must_use]
    pub fn outcome_state(&self) -> Option<&'static str> {
        match self {
            Self::OutcomeQuota(_) => Some("quota"),
            Self::OutcomeConflict(_) => Some("conflict"),
            Self::OutcomeUnknown(_) => Some("unknown"),
            Self::CasMismatch(_) => Some("rejected"),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_post_effect(&self) -> bool {
        matches!(self, Self::OutcomeUnknown(_))
    }
}

impl From<StoreError> for AppError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::NotFound(s) => Self::NotFound(s),
            StoreError::AlreadyExists(s) => Self::AlreadyExists(s),
            StoreError::CasMismatch(s) => Self::CasMismatch(s),
            StoreError::SymlinkEscape(s) => Self::SymlinkEscape(s),
            StoreError::InvalidUtf8(s) => Self::InvalidUtf8(s),
            StoreError::InvalidEdit(s) => Self::InvalidArguments(s),
            StoreError::Io(s) => Self::Io(s),
            StoreError::PostEffectFailure(s) => Self::OutcomeUnknown(s),
            StoreError::Unsupported(s) => Self::Unsupported(s),
        }
    }
}

/// Receipt returned after an atomic file mutation and optional git commit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MutationReceipt {
    pub repo: String,
    pub path: String,
    pub sha256: String,
    pub hash: String,
    pub commit: Option<String>,
}

/// Persistent Negative Memory record (`D07 ResearchQuestion` / `D11 ReviewDecision`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReviewDecision {
    pub id: String,
    pub target_kind: String,
    pub decision: String,
    pub rationale: String,
    pub decided_at: String,
    pub principal: Option<String>,
    /// Optional content-bound endpoint fingerprint captured at review time (`R12`/`AE12` reopening).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_fingerprint: Option<String>,
    /// Optional monotonically increasing wording revision of the reviewed question/conflict (`R12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wording_revision: Option<u32>,
}

/// Driven port for workspace filesystem and Git access.
pub trait WorkspaceStore: Send + Sync {
    fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError>;
    fn commit_verified(&self, intent: WriteIntent<CasVerified>) -> Result<String, StoreError>;

    /// Optional live snapshot reload when external edits or mutations advance disk state.
    fn reload_snapshot(
        &self,
        _next_generation: Generation,
    ) -> Result<Option<VaultSnapshot>, StoreError> {
        Ok(None)
    }

    /// Optional incremental live snapshot reload for a bounded set of mutated [`Locator`]s.
    /// Defaults to a full [`WorkspaceStore::reload_snapshot`] so mock/custom stores stay source-compatible.
    fn reload_snapshot_incremental(
        &self,
        _prev: &VaultSnapshot,
        _changed: &[Locator],
        next_generation: Generation,
    ) -> Result<Option<VaultSnapshot>, StoreError> {
        self.reload_snapshot(next_generation)
    }

    /// Optional canonical filesystem root of the workspace (used by daemon `daemon_info` handshake).
    fn workspace_root(&self) -> Option<&std::path::Path> {
        None
    }

    /// Optional read-only historical snapshot loaded at a Git commit/ref (`tb_diff_graphs`).
    fn load_snapshot_at_git_ref(
        &self,
        _repo: &str,
        _git_ref: &str,
    ) -> Result<VaultSnapshot, StoreError> {
        Err(StoreError::Unsupported(
            "load_snapshot_at_git_ref unsupported".into(),
        ))
    }

    /// Optional read-only historical file blob read directly from Git object storage at `git_ref`
    /// (`U3`/`R2` `tb_content(at_commit=...)`). Returns `(bytes, receipt, resolved_commit_sha)`.
    fn read_exact_at_git_ref(
        &self,
        _locator: &Locator,
        _git_ref: &str,
    ) -> Result<(Vec<u8>, EvidenceReceipt, String), StoreError> {
        Err(StoreError::Unsupported(
            "read_exact_at_git_ref unsupported".into(),
        ))
    }

    fn create_file(
        &self,
        _locator: &Locator,
        _content: &str,
        _commit_message: &str,
    ) -> Result<MutationReceipt, StoreError> {
        Err(StoreError::Unsupported("create_file unsupported".into()))
    }

    fn write_file_cas(
        &self,
        _locator: &Locator,
        _expected_hash: &str,
        _content: &str,
        _commit_message: &str,
    ) -> Result<MutationReceipt, StoreError> {
        Err(StoreError::Unsupported("write_file_cas unsupported".into()))
    }

    fn edit_file_cas(
        &self,
        _locator: &Locator,
        _expected_hash: &str,
        _old_str: &str,
        _new_str: &str,
        _commit_message: &str,
    ) -> Result<MutationReceipt, StoreError> {
        Err(StoreError::Unsupported("edit_file_cas unsupported".into()))
    }

    fn delete_file_cas(
        &self,
        _locator: &Locator,
        _expected_hash: &str,
        _commit_message: &str,
    ) -> Result<Option<String>, StoreError> {
        Err(StoreError::Unsupported(
            "delete_file_cas unsupported".into(),
        ))
    }

    fn rename_file_cas(
        &self,
        _from: &Locator,
        _to: &Locator,
        _expected_hash: &str,
        _commit_message: &str,
    ) -> Result<MutationReceipt, StoreError> {
        Err(StoreError::Unsupported(
            "rename_file_cas unsupported".into(),
        ))
    }

    /// Atomically commit a batch of ingest writes under one write lock and one Git commit.
    fn commit_ingest_batch(
        &self,
        _repo: &str,
        _items: &[ingest::IngestWriteOp],
        _commit_message: &str,
    ) -> Result<Vec<MutationReceipt>, StoreError> {
        Err(StoreError::Unsupported(
            "commit_ingest_batch unsupported".into(),
        ))
    }

    /// Whether this store natively implements [`WorkspaceStore::commit_atomic_batch`]
    /// (allowing single-repo multi-file mutations to plan and commit atomically under one lock).
    fn supports_atomic_batch(&self) -> bool {
        false
    }

    /// Atomically commit a heterogeneous multi-file batch (`Create` / `WriteCas` / `DeleteCas`)
    /// under ONE `write.lock` and ONE Git commit with compensating rollback (`ADR-0015` #3).
    fn commit_atomic_batch(
        &self,
        _repo: &str,
        _ops: &[AtomicWriteOp],
        _commit_message: &str,
    ) -> Result<Vec<MutationReceipt>, StoreError> {
        Err(StoreError::Unsupported(
            "commit_atomic_batch unsupported".into(),
        ))
    }

    /// Read-only preview of files affected by reverting a Git commit (`tb_rollback_preview`).
    fn git_commit_preview(
        &self,
        _repo: &str,
        _commit_ref: &str,
        _limit: usize,
    ) -> Result<Value, StoreError> {
        Err(StoreError::Unsupported(
            "git_commit_preview unsupported".into(),
        ))
    }

    /// Add or remove a repository dependency in `.2brain/repo.yaml` (`tb_add_dep`/`tb_remove_dep`).
    fn update_repo_deps(
        &self,
        _repo: &str,
        _dep_name: &str,
        _add: bool,
    ) -> Result<Value, StoreError> {
        Err(StoreError::Unsupported(
            "update_repo_deps unsupported".into(),
        ))
    }

    /// Update `workspace.yaml` membership (`tb_add/remove/set_workspace_member*`).
    fn update_workspace_member(&self, _action: WorkspaceMemberAction) -> Result<Value, StoreError> {
        Err(StoreError::Unsupported(
            "update_workspace_member unsupported".into(),
        ))
    }

    /// Load persistent `D07`/`D11` review decisions (Negative Memory).
    fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
        Ok(Vec::new())
    }

    /// Append one persistent `D07`/`D11` review decision to the workspace decision log.
    fn record_review_decision(
        &self,
        _decision: ReviewDecision,
    ) -> Result<ReviewDecision, StoreError> {
        Err(StoreError::Unsupported(
            "record_review_decision unsupported".into(),
        ))
    }

    /// Extract bounded offline Git co-change commit file lists (each entry is the list of
    /// `.md` note locators modified together in one non-merge commit). When `repo_filter` is
    /// `Some(repo)`, ONLY that repository is inspected (Rule #18). Non-Git workspaces return
    /// `Ok(Vec::new())`.
    fn load_cochange_commits(
        &self,
        _repo_filter: Option<&str>,
        _max_commits: usize,
    ) -> Result<Vec<Vec<Locator>>, StoreError> {
        Ok(Vec::new())
    }

    /// Extract bounded offline Git rename pairs grouped per commit (ordered newest-first)
    /// via `git log --diff-filter=R -M --name-status -z --relative -- .` (Rule #18 repo-scoped).
    /// Non-Git workspaces return `Ok(Vec::new())`.
    fn load_git_renames(
        &self,
        _repo_filter: Option<&str>,
        _max_commits: usize,
    ) -> Result<Vec<Vec<(Locator, Locator)>>, StoreError> {
        Ok(Vec::new())
    }

    /// Verify repository-confined `code_refs` anchors against `code_root` (`ADR-0015` / `spec/04` C2).
    /// Implementations must enforce zero-TOCTOU `O_NOFOLLOW` confinement inside `code_root` and
    /// bounded `<= 2 MiB` UTF-8 symbol scans.
    fn verify_code_anchors(
        &self,
        _repo: &str,
        _refs: &[tb_cognition::CodeAnchorRef],
    ) -> Result<Vec<tb_cognition::CodeAnchorCheck>, StoreError> {
        Ok(Vec::new())
    }
}

/// Durable outcome observation returned by [`OutcomePort::observe`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutcomeObservation {
    pub enabled: bool,
    pub present: bool,
    pub request_id: String,
    pub state: String,
    pub replay: String,
}

/// Result of running a mutation through [`OutcomePort`].
#[derive(Clone, Debug)]
pub struct IdempotentOutcome {
    pub payload: Value,
    pub outcome_state: Option<&'static str>,
    pub replayed: bool,
}

/// Active reservation session holding the workspace outcome lock until terminal record is flushed.
pub trait OutcomeSession: Send {
    /// Advance `Reserved -> Prepared` before running the mutation closure (ADR-0009 D4).
    fn record_prepared(&mut self) -> Result<(), AppError>;
    /// Advance `Prepared -> Committed` and persist the replayable terminal response frame.
    fn finish_committed(self: Box<Self>, response_payload: &Value) -> Result<(), AppError>;
    /// Advance `Prepared -> Rejected` on definite pre-effect failure (zero disk changes).
    fn finish_rejected(self: Box<Self>, reason: &str) -> Result<(), AppError>;
    /// Advance `Prepared -> Executing` on post-effect failure (`OutcomeUnknown`).
    fn finish_unknown(self: Box<Self>) -> Result<(), AppError>;
}

/// Outcome of beginning a request-id-tracked mutation.
pub enum OutcomeBegin {
    /// Registry fence is disabled; run mutation normally without journaling.
    Disabled,
    /// Terminal response already recorded for this exact `(request_id, digest)`; return verbatim.
    Replay {
        payload: Value,
        outcome_state: &'static str,
    },
    /// Fresh reservation acquired; caller executes mutation and finalizes via session.
    Reserved(Box<dyn OutcomeSession>),
}

/// Driven port for the ADR-0009 durable outcome registry (implemented in `tb-journal`).
pub trait OutcomePort: Send + Sync {
    fn observe(&self, request_id: &str) -> Result<OutcomeObservation, AppError>;

    fn begin_mutation(
        &self,
        request_id: &str,
        verb: &str,
        workspace: &str,
        arguments: &Value,
        preconditions: &Value,
    ) -> Result<OutcomeBegin, AppError>;
}

/// Default no-op outcome port (fence disabled).
#[derive(Clone, Copy, Debug, Default)]
pub struct DisabledOutcomePort;

impl OutcomePort for DisabledOutcomePort {
    fn observe(&self, request_id: &str) -> Result<OutcomeObservation, AppError> {
        Ok(OutcomeObservation {
            enabled: false,
            present: false,
            request_id: request_id.to_owned(),
            state: "unknown".to_owned(),
            replay: "absent".to_owned(),
        })
    }

    fn begin_mutation(
        &self,
        _request_id: &str,
        _verb: &str,
        _workspace: &str,
        _arguments: &Value,
        _preconditions: &Value,
    ) -> Result<OutcomeBegin, AppError> {
        Ok(OutcomeBegin::Disabled)
    }
}

/// Metadata for a workspace member repository.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberMeta {
    pub repo: String,
    pub root: String,
    pub role: String,
    pub deps: Vec<String>,
}

/// One indexed markdown file inside an immutable [`VaultSnapshot`].
#[derive(Clone, Debug)]
pub struct IndexedFile {
    pub locator: Locator,
    pub sha256: RevisionDigest,
    pub short_hash: String,
    pub size_bytes: usize,
    pub raw_text: Box<str>,
    pub doc: ParsedDocument,
    pub description: Option<String>,
    pub declared_type: Option<String>,
}

impl IndexedFile {
    #[must_use]
    pub fn body(&self) -> &str {
        self.raw_text.get(self.doc.body_offset..).unwrap_or("")
    }
}

/// Immutable, lock-free-shareable read snapshot of the workspace with structural sharing
/// across incremental reloads (`Arc<IndexedFile>`, `Arc<SchemaRegistry>`, `Arc<SearchIndex>`).
#[derive(Clone, Debug)]
pub struct VaultSnapshot {
    pub generation: Generation,
    pub members: Arc<BTreeMap<String, MemberMeta>>,
    pub files: BTreeMap<Locator, Arc<IndexedFile>>,
    pub registry: Arc<SchemaRegistry>,
    pub graph: Arc<TypedLinkGraph>,
    pub search: Arc<SearchIndex>,
    pub diagnostics: Arc<Vec<Diagnostic>>,
    pub path_index: BTreeMap<(String, String), Locator>,
    pub stem_index: BTreeMap<(String, String), Vec<Locator>>,
    pub indexed_symlinks: BTreeSet<Locator>,
    pub member_paths: Arc<BTreeMap<String, MemberPaths>>,
    pub recall_index: Arc<BTreeMap<Locator, NoteRecallMeta>>,
}

impl VaultSnapshot {
    #[must_use]
    pub fn empty() -> Self {
        Self {
            generation: Generation(0),
            members: Arc::new(BTreeMap::new()),
            files: BTreeMap::new(),
            registry: Arc::new(SchemaRegistry::new()),
            graph: Arc::new(TypedLinkGraph::build(Vec::new(), &[])),
            search: Arc::new(SearchIndex::build(std::iter::empty())),
            diagnostics: Arc::new(Vec::new()),
            path_index: BTreeMap::new(),
            stem_index: BTreeMap::new(),
            indexed_symlinks: BTreeSet::new(),
            member_paths: Arc::new(BTreeMap::new()),
            recall_index: Arc::new(BTreeMap::new()),
        }
    }

    /// Return the configured [`MemberPaths`] for `repo`, falling back to legacy repo-root defaults.
    #[must_use]
    pub fn member_paths_for(&self, repo: &str) -> MemberPaths {
        self.member_paths.get(repo).cloned().unwrap_or_default()
    }

    /// Return pre-extracted [`NoteRecallMeta`] for `loc` in O(log N), falling back to on-demand
    /// frontmatter extraction for hand-constructed snapshots without a populated `recall_index`.
    #[must_use]
    pub fn recall_meta_for(&self, loc: &Locator) -> NoteRecallMeta {
        if let Some(meta) = self.recall_index.get(loc) {
            return meta.clone();
        }
        self.files
            .get(loc)
            .map(|f| extract_note_recall_meta(&f.doc))
            .unwrap_or_default()
    }

    /// Resolve a wikilink target from `from_repo`.
    #[must_use]
    pub fn resolve_link(
        &self,
        from_repo: &str,
        target: &str,
        explicit_repo: Option<&str>,
    ) -> LinkResolution {
        let repo = explicit_repo.unwrap_or(from_repo);
        if !self.members.contains_key(repo) {
            return LinkResolution::Unresolved;
        }
        let key = (repo.to_owned(), target.to_owned());
        if let Some(loc) = self.path_index.get(&key) {
            return LinkResolution::Resolved(loc.clone());
        }
        if let Some(matches) = self.stem_index.get(&key) {
            return match matches.len() {
                1 => LinkResolution::Resolved(matches[0].clone()),
                n if n > 1 => LinkResolution::Ambiguous(matches.clone()),
                _ => LinkResolution::Unresolved,
            };
        }
        LinkResolution::Unresolved
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkResolution {
    Resolved(Locator),
    Ambiguous(Vec<Locator>),
    Unresolved,
}

/// Parameters for `tb_content`.
#[derive(Clone, Debug)]
pub struct ContentQuery {
    pub locator: Locator,
    pub offset_chars: usize,
    pub max_chars: Option<usize>,
    pub expected_sha256: Option<String>,
    /// Optional Git commit SHA / ref for read-only historical blob hydration (`U3`/`R2`).
    pub at_commit: Option<String>,
}

/// Result of `tb_content`, carrying exact SHA-256 and truncation flag for SEM-02.
#[derive(Clone, Debug)]
pub struct ContentResult {
    pub sha256: String,
    pub hash: String,
    pub truncated: bool,
    pub payload: Value,
}

type CommunityCache = Mutex<
    Option<(
        Generation,
        Option<String>,
        tb_cognition::IncrementalCommunityState,
        Arc<BTreeMap<Locator, usize>>,
    )>,
>;
type CochangeCache = Mutex<
    Option<(
        Generation,
        Option<String>,
        Arc<[tb_cognition::CochangeEdge]>,
    )>,
>;
type DedupCache = Mutex<
    Option<(
        Generation,
        BTreeMap<Option<String>, Arc<tb_cognition::MinHashDedupIndex>>,
    )>,
>;

/// Persisted retrieval feedback observation (`<workspace>/.2brain/engine/feedback-events.jsonl`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FeedbackEventRecord {
    pub query: String,
    pub selected: Locator,
    #[serde(default)]
    pub skipped_above: Vec<Locator>,
    pub recorded_unix_ms: u64,
}

/// Driven port for durable retrieval feedback event persistence.
pub trait FeedbackStorePort: Send + Sync {
    fn load_events(&self) -> Result<Vec<FeedbackEventRecord>, AppError>;
    fn append_event(&self, event: &FeedbackEventRecord) -> Result<(), AppError>;
}

type GenerationListener = Arc<dyn Fn(u64) + Send + Sync>;

/// Application composition shell parameterized over static-dispatch driven ports.
pub struct App<W: WorkspaceStore> {
    pub(crate) store: W,
    pub(crate) snapshot: ArcSwap<VaultSnapshot>,
    pub(crate) outcomes: Arc<dyn OutcomePort>,
    pub(crate) task_store: Option<Arc<dyn TaskStorePort>>,
    pub(crate) run_receipt_store: Option<Arc<dyn RunReceiptStorePort>>,
    pub(crate) feedback_store: Option<Arc<dyn FeedbackStorePort>>,
    pub(crate) orient_cache: Mutex<Option<(Generation, OrientHint)>>,
    pub(crate) topology_cache: Mutex<Option<(Generation, usize, usize, TopologyReport)>>,
    pub(crate) community_cache: CommunityCache,
    pub(crate) ppr_cache: Mutex<tb_cognition::PprWalkCache>,
    pub(crate) cochange_cache: CochangeCache,
    pub(crate) dedup_cache: DedupCache,
    pub(crate) read_caches: search_doc::ReadCaches,
    pub(crate) feedback: Mutex<FeedbackLedger>,
    #[cfg(feature = "hybrid-rerank")]
    pub(crate) hybrid_runtime: Mutex<Option<hybrid::HybridRerankRuntime>>,
    pub(crate) watch_notify: (Mutex<u64>, Condvar),
    pub(crate) on_generation_change: Mutex<Vec<GenerationListener>>,
    /// Serializes snapshot reloads and swaps so concurrent mutations and filesystem watcher
    /// incremental refreshes chain monotonically without lost updates (Rule #2/#14/#22/#45).
    pub(crate) refresh_lock: Mutex<()>,
    /// Tracks active in-process mutations so filesystem watcher wakeups wait for the mutation's
    /// own commit + incremental refresh instead of racing `refresh_lock` on uncommitted disk state.
    pub(crate) in_flight_mutations: (Mutex<usize>, Condvar),
}

impl<W: WorkspaceStore> App<W> {
    #[must_use]
    pub fn new(store: W, initial: VaultSnapshot) -> Self {
        Self::with_outcomes(store, initial, Arc::new(DisabledOutcomePort))
    }

    #[must_use]
    pub fn with_outcomes(store: W, initial: VaultSnapshot, outcomes: Arc<dyn OutcomePort>) -> Self {
        let gen0 = initial.generation.0;
        Self {
            store,
            snapshot: ArcSwap::from_pointee(initial),
            outcomes,
            task_store: None,
            run_receipt_store: None,
            feedback_store: None,
            orient_cache: Mutex::new(None),
            topology_cache: Mutex::new(None),
            community_cache: Mutex::new(None),
            ppr_cache: Mutex::new(tb_cognition::PprWalkCache::default()),
            cochange_cache: Mutex::new(None),
            dedup_cache: Mutex::new(None),
            read_caches: search_doc::ReadCaches::new(),
            feedback: Mutex::new(FeedbackLedger::new()),
            #[cfg(feature = "hybrid-rerank")]
            hybrid_runtime: Mutex::new(None),
            watch_notify: (Mutex::new(gen0), Condvar::new()),
            on_generation_change: Mutex::new(Vec::new()),
            refresh_lock: Mutex::new(()),
            in_flight_mutations: (Mutex::new(0), Condvar::new()),
        }
    }

    /// Register a synchronous listener invoked whenever `App` advances its `VaultSnapshot`
    /// generation (e.g., to drive an async `tokio::sync::watch::Sender<u64>` without adding
    /// `tokio` to `tb-app`).
    pub fn register_generation_listener(&self, listener: Arc<dyn Fn(u64) + Send + Sync>) {
        let mut listeners = self
            .on_generation_change
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        listeners.push(listener);
    }

    /// Attach a durable [`TaskStorePort`] so daemon-backed `App::doctor` can inspect
    /// `governance/open-work` task packets even for raw `.sock` MCP clients (NB3).
    #[must_use]
    pub fn with_task_store(mut self, task_store: Arc<dyn TaskStorePort>) -> Self {
        self.task_store = Some(task_store);
        self
    }

    /// Attach a durable [`RunReceiptStorePort`] so non-`dry_run` `run_procedure` executions
    /// persist [`RunReceipt`]s atomically and `procedure_history` can inspect them (`D10`/`U11`).
    #[must_use]
    pub fn with_run_receipt_store(mut self, store: Arc<dyn RunReceiptStorePort>) -> Self {
        self.run_receipt_store = Some(store);
        self
    }

    /// Attach a durable [`FeedbackStorePort`] and hydrate any persisted retrieval feedback events
    /// into the resident [`FeedbackLedger`], failing closed on corrupt storage.
    pub fn with_feedback_store(
        mut self,
        store: Arc<dyn FeedbackStorePort>,
    ) -> Result<Self, AppError> {
        let events = store.load_events()?;
        if let Ok(mut fb) = self.feedback.lock() {
            for ev in &events {
                fb.record(&ev.query, &ev.selected, &ev.skipped_above);
            }
        } else {
            return Err(AppError::Io("feedback lock poisoned".into()));
        }
        self.feedback_store = Some(store);
        Ok(self)
    }

    /// Return aggregated positive selection counts per locator from [`FeedbackLedger`].
    #[must_use]
    pub fn feedback_selection_counts(&self) -> BTreeMap<Locator, u32> {
        self.feedback
            .lock()
            .map(|fb| fb.selection_counts())
            .unwrap_or_default()
    }

    /// Record bounded, non-poisonable scoped retrieval feedback (`Combo` + `Keyword` + `skip-above`).
    pub fn record_feedback(
        &self,
        query: &str,
        selected: &Locator,
        skipped_above: &[Locator],
    ) -> Result<Value, AppError> {
        if query.trim().is_empty() {
            return Err(AppError::InvalidArguments(
                "'query' must be non-empty".into(),
            ));
        }
        let snap = self.snapshot();
        if !snap.files.contains_key(selected) {
            return Err(AppError::NotFound(format!(
                "{}/{}",
                selected.repo, selected.path
            )));
        }
        if let Some(ref store) = self.feedback_store {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
            store.append_event(&FeedbackEventRecord {
                query: query.to_owned(),
                selected: selected.clone(),
                skipped_above: skipped_above.to_vec(),
                recorded_unix_ms: now_ms,
            })?;
        }
        let stats = if let Ok(mut fb) = self.feedback.lock() {
            fb.record(query, selected, skipped_above);
            fb.stats()
        } else {
            return Err(AppError::Io("feedback lock poisoned".into()));
        };
        Ok(json!({
            "record_feedback": {
                "recorded": true,
                "query": query,
                "selected": { "repo": selected.repo, "path": selected.path },
                "skipped_count": skipped_above.len(),
                "stats": stats,
            }
        }))
    }

    #[must_use]
    pub fn outcomes(&self) -> &dyn OutcomePort {
        self.outcomes.as_ref()
    }

    #[must_use]
    pub fn snapshot(&self) -> Arc<VaultSnapshot> {
        self.snapshot.load_full()
    }

    pub fn swap_snapshot(&self, next: VaultSnapshot) {
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.swap_snapshot_arc(Arc::new(next));
    }

    /// Execute a snapshot rebuild and atomic swap under `self.refresh_lock` so concurrent
    /// mutations and filesystem watcher incremental reloads always chain monotonically without
    /// clobbering each other's updates or colliding on `Generation` (Rule #2/#14/#22/#45).
    pub fn refresh_snapshot_serialized<F, E>(
        &self,
        build: F,
    ) -> Result<(Arc<VaultSnapshot>, Arc<VaultSnapshot>), E>
    where
        F: FnOnce(&VaultSnapshot, Generation) -> Result<VaultSnapshot, E>,
    {
        self.refresh_snapshot_if_changed(true, build)
            .map(|(prev, fresh, _)| (prev, fresh))
    }

    /// Execute a snapshot rebuild under `self.refresh_lock` and swap ONLY when observable
    /// workspace state changed (file digests, members, diagnostics, or schemas).
    ///
    /// Prevents self-originated `inotify` watcher echoes after daemon mutations from causing
    /// spurious `gen += 2` bumps and redundant cache invalidations.
    pub fn refresh_snapshot_if_changed<F, E>(
        &self,
        force_swap: bool,
        build: F,
    ) -> Result<(Arc<VaultSnapshot>, Arc<VaultSnapshot>, bool), E>
    where
        F: FnOnce(&VaultSnapshot, Generation) -> Result<VaultSnapshot, E>,
    {
        self.refresh_snapshot_if_changed_optional_timed(force_swap, |prev, next_gen| {
            build(prev, next_gen).map(Some)
        })
        .map(|(prev, fresh, swapped, _)| (prev, fresh, swapped))
    }

    /// Run a full `WorkspaceStore::reload_snapshot` under `self.refresh_lock`.
    pub(crate) fn reload_full_serialized(&self) -> Result<Option<Arc<VaultSnapshot>>, StoreError> {
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_gen = self.snapshot().generation.next();
        match self.store.reload_snapshot(next_gen)? {
            Some(fresh) => {
                let arc = Arc::new(fresh);
                self.swap_snapshot_arc(Arc::clone(&arc));
                Ok(Some(arc))
            }
            None => Ok(None),
        }
    }

    pub(crate) fn swap_snapshot_arc(&self, next: Arc<VaultSnapshot>) {
        let next_gen = next.generation.0;
        self.snapshot.store(next);
        if let Ok(mut guard) = self.dedup_cache.lock() {
            *guard = None;
        }
        self.read_caches.clear();
        #[cfg(feature = "hybrid-rerank")]
        if let Ok(mut guard) = self.hybrid_runtime.lock()
            && let Some(rt) = guard.as_mut()
        {
            rt.clear_for_generation(next_gen);
        }
        let (lock, cvar) = &self.watch_notify;
        if let Ok(mut guard) = lock.lock() {
            *guard = next_gen;
            cvar.notify_all();
        }
        let listeners: Vec<GenerationListener> = self
            .on_generation_change
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        for cb in listeners {
            cb(next_gen);
        }
    }

    /// Return a `Generation`-fenced, repo-scoped [`tb_cognition::MinHashDedupIndex`] cached per
    /// `(Generation, Option<repo>)`. Enforces Rule #18 (filters `snap.files` by `repo` BEFORE
    /// `MinHashDedupIndex::build`) and Rule #31 (monotonic lock-inside generation fence).
    pub(crate) fn dedup_index_cached(
        &self,
        snap: &VaultSnapshot,
        repo: Option<&str>,
    ) -> Arc<tb_cognition::MinHashDedupIndex> {
        let gen_before = snap.generation;
        let repo_key = repo.map(str::to_owned);
        if let Ok(guard) = self.dedup_cache.lock()
            && let Some((cached_gen, map)) = guard.as_ref()
            && *cached_gen == gen_before
            && let Some(idx) = map.get(&repo_key)
        {
            return Arc::clone(idx);
        }

        let built = Arc::new(tb_cognition::MinHashDedupIndex::build(
            snap.files
                .iter()
                .filter(|(loc, _)| repo.is_none_or(|r| loc.repo == r))
                .map(|(loc, f)| (loc.clone(), f.body())),
        ));

        // Rule #31: acquire cache mutex FIRST, verify snapshot generation and monotonic watermark
        // INSIDE the lock so stale in-flight builds can never regress or poison a newer generation.
        if let Ok(mut guard) = self.dedup_cache.lock()
            && self.snapshot.load().generation == gen_before
        {
            match guard.as_mut() {
                Some((cached_gen, map)) if *cached_gen == gen_before => {
                    map.insert(repo_key, Arc::clone(&built));
                }
                Some((cached_gen, _)) if *cached_gen > gen_before => {}
                _ => {
                    let mut map = BTreeMap::new();
                    map.insert(repo_key, Arc::clone(&built));
                    *guard = Some((gen_before, map));
                }
            }
        }
        built
    }

    #[must_use]
    pub fn generation(&self) -> Generation {
        self.snapshot.load().generation
    }

    #[must_use]
    pub fn store(&self) -> &W {
        &self.store
    }
}

pub(crate) fn file_stem(rel_path: &str) -> &str {
    let file = rel_path.rsplit('/').next().unwrap_or(rel_path);
    file.strip_suffix(".md").unwrap_or(file)
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod wave12_tests;

#[cfg(test)]
#[path = "completeness_tests.rs"]
mod completeness_tests;
