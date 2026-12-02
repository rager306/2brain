//! Application layer: hexagonal ports (traits), immutable `VaultSnapshot`,
//! `ArcSwap` lock-free serving, and complete read-core use cases (0 I/O).
//!
//! Depends ONLY on `crates/domain/*`. Concrete I/O adapters live in
//! `crates/adapters/*` and are wired once in `crates/bin/two-brain`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Condvar, Mutex};

pub mod context;
pub mod doctor;
pub mod enrich;
#[cfg(feature = "hybrid-rerank")]
pub mod hybrid;
pub mod ingest;
pub mod mutations;
pub mod overlay;
pub mod procedures;
pub mod search_doc;
pub use context::{ContextOptions, ContextStrategy};
pub use doctor::{
    DoctorApplyResult, DoctorFixEdit, DoctorFixPlan, DoctorOptions, DoctorRunOutput,
    HOST_CHECK_IDS, WORKSPACE_CHECK_IDS, apply_doctor_fix_plan, build_doctor_fix_plan,
    filter_governance_tasks, filter_matches, run_workspace_doctor, validate_only_filters,
};
pub use mutations::{
    BlockTarget, PromoteSource, WorkspaceMemberAction, validate_block_id, validate_member_role,
    validate_slug,
};
pub use overlay::{OverlayLinkChange, OverlaySpec, SpeculativeOverlayReport, evaluate_overlay};
pub use procedures::{
    INVESTIGATION_STEP_SCHEMA_VERSION, OperationStepResult, PROCEDURE_SCHEMA_VERSION,
    Postcondition, PostconditionResult, ProcedureSpec, ProcedureStep, RUN_RECEIPT_SCHEMA_VERSION,
    RunReceipt, TaskNextStepOptions, TaskScopeGuard, TaskStorePort, evaluate_task_next_step,
};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tb_cognition::{
    AmbiguousClaimRef, ClaimRecord, Modality, OrientHint, Polarity, SnapshotNodeMeta,
    TopologyReport, VaultHealthInput, analyze_fragility as run_fragility,
    analyze_topology as run_topology, audit_contradictions as run_contradictions,
    audit_response_bias as run_bias_audit, compute_blast_radius, compute_health_grade,
    diff_snapshots as run_diff, fast_top_communities_scoped, is_claim_relevant,
};
use tb_contracts::{
    CasVerified, EvidenceReceipt, Generation, Locator, NodeId, RevisionDigest, WriteIntent,
};
use tb_graph::{Direction, TypedLinkGraph};
use tb_schema::{Diagnostic, SchemaRegistry};
use tb_search::{
    EXCERPT_CHARS, FeedbackLedger, SearchIndex, distinct_terms, excerpt, grep_text,
    parse_iso_date_exact, query_channel_profile,
};
use tb_syntax::{Anchor, FrontmatterValue, ParsedDocument};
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
    fn record_executing(&mut self) -> Result<(), AppError>;
    fn finish_committed(self: Box<Self>, response_payload: &Value) -> Result<(), AppError>;
    fn finish_rejected(self: Box<Self>, reason: &str) -> Result<(), AppError>;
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
#[derive(Clone, Debug, Serialize, Deserialize)]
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
        }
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
        if let Some(loc) = self.path_index.get(&(repo.to_owned(), target.to_owned())) {
            return LinkResolution::Resolved(loc.clone());
        }
        if let Some(matches) = self.stem_index.get(&(repo.to_owned(), target.to_owned())) {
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
        Arc<Vec<tb_cognition::CochangeEdge>>,
    )>,
>;
type DedupCache = Mutex<
    Option<(
        Generation,
        BTreeMap<Option<String>, Arc<tb_cognition::MinHashDedupIndex>>,
    )>,
>;

/// Application composition shell parameterized over static-dispatch driven ports.
pub struct App<W: WorkspaceStore> {
    store: W,
    snapshot: ArcSwap<VaultSnapshot>,
    outcomes: Arc<dyn OutcomePort>,
    task_store: Option<Arc<dyn TaskStorePort>>,
    orient_cache: Mutex<Option<(Generation, OrientHint)>>,
    topology_cache: Mutex<Option<(Generation, usize, usize, TopologyReport)>>,
    community_cache: CommunityCache,
    ppr_cache: Mutex<tb_cognition::PprWalkCache>,
    cochange_cache: CochangeCache,
    dedup_cache: DedupCache,
    feedback: Mutex<FeedbackLedger>,
    #[cfg(feature = "hybrid-rerank")]
    hybrid_runtime: Mutex<Option<hybrid::HybridRerankRuntime>>,
    watch_notify: (Mutex<u64>, Condvar),
    /// Serializes snapshot reloads and swaps so concurrent mutations and filesystem watcher
    /// incremental refreshes chain monotonically without lost updates (Rule #2/#14/#22/#45).
    refresh_lock: Mutex<()>,
}

impl<W: WorkspaceStore> App<W> {
    #[must_use]
    pub fn new(store: W, initial: VaultSnapshot) -> Self {
        let gen0 = initial.generation.0;
        Self {
            store,
            snapshot: ArcSwap::from_pointee(initial),
            outcomes: Arc::new(DisabledOutcomePort),
            task_store: None,
            orient_cache: Mutex::new(None),
            topology_cache: Mutex::new(None),
            community_cache: Mutex::new(None),
            ppr_cache: Mutex::new(tb_cognition::PprWalkCache::default()),
            cochange_cache: Mutex::new(None),
            dedup_cache: Mutex::new(None),
            feedback: Mutex::new(FeedbackLedger::new()),
            #[cfg(feature = "hybrid-rerank")]
            hybrid_runtime: Mutex::new(None),
            watch_notify: (Mutex::new(gen0), Condvar::new()),
            refresh_lock: Mutex::new(()),
        }
    }

    #[must_use]
    pub fn with_outcomes(store: W, initial: VaultSnapshot, outcomes: Arc<dyn OutcomePort>) -> Self {
        let gen0 = initial.generation.0;
        Self {
            store,
            snapshot: ArcSwap::from_pointee(initial),
            outcomes,
            task_store: None,
            orient_cache: Mutex::new(None),
            topology_cache: Mutex::new(None),
            community_cache: Mutex::new(None),
            ppr_cache: Mutex::new(tb_cognition::PprWalkCache::default()),
            cochange_cache: Mutex::new(None),
            dedup_cache: Mutex::new(None),
            feedback: Mutex::new(FeedbackLedger::new()),
            #[cfg(feature = "hybrid-rerank")]
            hybrid_runtime: Mutex::new(None),
            watch_notify: (Mutex::new(gen0), Condvar::new()),
            refresh_lock: Mutex::new(()),
        }
    }

    /// Attach a durable [`TaskStorePort`] so daemon-backed `App::doctor` can inspect
    /// `governance/open-work` task packets even for raw `.sock` MCP clients (NB3).
    #[must_use]
    pub fn with_task_store(mut self, task_store: Arc<dyn TaskStorePort>) -> Self {
        self.task_store = Some(task_store);
        self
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
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = self.snapshot();
        let next_gen = prev.generation.next();
        let fresh = build(&prev, next_gen)?;
        let fresh_arc = Arc::new(fresh);
        self.swap_snapshot_arc(Arc::clone(&fresh_arc));
        Ok((prev, fresh_arc))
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

    fn swap_snapshot_arc(&self, next: Arc<VaultSnapshot>) {
        let next_gen = next.generation.0;
        self.snapshot.store(next);
        if let Ok(mut guard) = self.dedup_cache.lock() {
            *guard = None;
        }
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

    /// Run a deterministic near-duplicate audit over the live snapshot (reusing `dedup_cache`),
    /// enforcing Rule #18 repo scoping, Rule #27 threshold bounds `[0.05, 1.0]`, and Rule #9
    /// `Generation` release fence (`SnapshotStale`).
    pub fn find_duplicates(
        &self,
        repo: Option<&str>,
        min_jaccard: f64,
        limit: usize,
    ) -> Result<(tb_cognition::DuplicateAuditReport, Generation), AppError> {
        if !min_jaccard.is_finite() || !(0.05..=1.0).contains(&min_jaccard) {
            return Err(AppError::InvalidArguments(format!(
                "invalid 'min_jaccard' ({min_jaccard}): expected a finite value in [0.05, 1.0]"
            )));
        }
        if limit == 0 || limit > tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT {
            return Err(AppError::InvalidArguments(format!(
                "invalid 'limit' ({limit}): expected 1..={}",
                tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT
            )));
        }
        let snap = self.snapshot();
        let gen_before = snap.generation;
        if let Some(r) = repo
            && !snap.members.contains_key(r)
        {
            return Err(AppError::InvalidArguments(format!("unknown repo '{r}'")));
        }
        let idx = self.dedup_index_cached(&snap, repo);
        let (pairs, total) = idx.find_all_pairs_with_total(min_jaccard, limit);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        let report = tb_cognition::DuplicateAuditReport {
            schema_version: tb_cognition::DUPLICATES_SCHEMA_VERSION.to_owned(),
            repo_filter: repo.map(str::to_owned),
            notes_indexed: idx.len(),
            min_jaccard,
            total_pairs_above_threshold: total,
            truncated: total > pairs.len(),
            pairs,
        };
        Ok((report, gen_before))
    }

    #[must_use]
    pub fn generation(&self) -> Generation {
        self.snapshot.load().generation
    }

    #[must_use]
    pub fn store(&self) -> &W {
        &self.store
    }

    /// `tb_overview`
    pub fn overview(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let shape = snap.graph.shape();
        let diag_count = snap
            .diagnostics
            .iter()
            .filter(|d| repo.is_none_or(|r| d.repo == r))
            .count();
        let file_count = snap
            .files
            .keys()
            .filter(|loc| repo.is_none_or(|r| loc.repo == r))
            .count();
        let type_count = snap
            .registry
            .iter()
            .filter(|t| repo.is_none_or(|r| t.repo == r))
            .count();
        let member_names: Vec<&str> = snap.members.keys().map(String::as_str).collect();

        json!({
            "overview": {
                "generation": snap.generation.0,
                "members": member_names,
                "file_count": file_count,
                "type_count": type_count,
                "diagnostic_count": diag_count,
                "graph_shape": shape,
            }
        })
    }

    /// `tb_members`
    pub fn members(&self) -> Value {
        let snap = self.snapshot();
        let members: Vec<&MemberMeta> = snap.members.values().collect();
        json!({ "members": members })
    }

    /// `tb_resolve_member`
    pub fn resolve_member(&self, path: &str) -> Value {
        let snap = self.snapshot();
        let found = snap.members.values().find(|m| {
            let prefix = format!("{}/", m.root.trim_end_matches('/'));
            path == m.root || path.starts_with(&prefix)
        });
        match found {
            Some(m) => {
                let prefix = format!("{}/", m.root.trim_end_matches('/'));
                let relative = path.strip_prefix(&prefix).unwrap_or("");
                json!({
                    "resolve_member": {
                        "repo": m.repo,
                        "root": m.root,
                        "relative_path": relative,
                        "found": true,
                    }
                })
            }
            None => json!({ "resolve_member": { "found": false } }),
        }
    }

    /// `tb_top_level_dirs`
    pub fn top_level_dirs(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for loc in snap.files.keys() {
            if repo.is_some_and(|r| loc.repo != r) {
                continue;
            }
            let dir = loc
                .path
                .split_once('/')
                .map_or(".", |(head, _)| head)
                .to_owned();
            *counts.entry(dir).or_insert(0) += 1;
        }
        let dirs: Vec<Value> = counts
            .into_iter()
            .map(|(name, files)| json!({ "name": name, "files": files }))
            .collect();
        json!({ "top_level_dirs": dirs })
    }

    /// `tb_files`
    pub fn files(
        &self,
        repo: Option<&str>,
        prefix: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Value {
        let snap = self.snapshot();
        let matched: Vec<&IndexedFile> = snap
            .files
            .values()
            .map(Arc::as_ref)
            .filter(|f| repo.is_none_or(|r| f.locator.repo == r))
            .filter(|f| prefix.is_none_or(|p| f.locator.path.starts_with(p)))
            .collect();
        let total = matched.len();
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|f| {
                let root = snap
                    .members
                    .get(&f.locator.repo)
                    .map(|m| m.root.trim_end_matches('/'))
                    .unwrap_or("");
                let abs_path = if root.is_empty() {
                    f.locator.path.clone()
                } else {
                    format!("{root}/{}", f.locator.path)
                };
                let stem = file_stem(&f.locator.path);
                json!({
                    "repo": f.locator.repo,
                    "path": abs_path,
                    "relative_path": f.locator.path,
                    "stem": stem,
                    "type": f.declared_type,
                    "description": f.description,
                    "sha256": f.sha256.to_hex(),
                    "hash": f.short_hash,
                })
            })
            .collect();
        let next_offset = if offset + page.len() < total {
            Some(offset + page.len())
        } else {
            None
        };
        json!({
            "files": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        })
    }

    /// `tb_content`: exact disk read with SEM-04 (strict UTF-8), SEM-18 (symlink confinement),
    /// D02 exact SHA-256 + conditional `expected.sha256`, and `retention: { retained: false }`.
    pub fn content(&self, req: &ContentQuery) -> Result<ContentResult, AppError> {
        let (bytes, receipt) = self.store.read_exact(&req.locator)?;
        let sha256_hex = receipt.sha256.to_hex();
        let short_hash = receipt.write_guard.to_hex();

        // SEM-04: refuse invalid UTF-8 explicitly; never serve lossy text.
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            AppError::InvalidUtf8(format!("{}/{}", req.locator.repo, req.locator.path))
        })?;

        let total_chars = text.chars().count();
        if let Some(expected) = &req.expected_sha256 {
            let expected_norm = expected.strip_prefix("sha256:").unwrap_or(expected);
            if !expected_norm.eq_ignore_ascii_case(&sha256_hex) {
                let payload = json!({
                    "content": {
                        "repo": req.locator.repo,
                        "path": req.locator.path,
                        "sha256": sha256_hex,
                        "hash": short_hash,
                        "size_bytes": bytes.len(),
                        "total_chars": total_chars,
                        "offset_chars": req.offset_chars,
                        "truncated": true,
                        "text": Value::Null,
                        "revision": {
                            "status": "stale",
                            "expected_sha256": expected_norm,
                            "actual_sha256": sha256_hex,
                        },
                        "retention": { "retained": false },
                    }
                });
                return Ok(ContentResult {
                    sha256: sha256_hex,
                    hash: short_hash,
                    truncated: true,
                    payload,
                });
            }
        }

        let sliced: String = match req.max_chars {
            Some(max) => text.chars().skip(req.offset_chars).take(max).collect(),
            None => text.chars().skip(req.offset_chars).collect(),
        };
        let sliced_chars = sliced.chars().count();
        let truncated = req.offset_chars > 0 || (req.offset_chars + sliced_chars < total_chars);

        let mut content_obj = serde_json::Map::new();
        content_obj.insert("repo".into(), json!(req.locator.repo));
        content_obj.insert("path".into(), json!(req.locator.path));
        content_obj.insert("sha256".into(), json!(sha256_hex));
        content_obj.insert("hash".into(), json!(short_hash));
        content_obj.insert("size_bytes".into(), json!(bytes.len()));
        content_obj.insert("total_chars".into(), json!(total_chars));
        content_obj.insert("offset_chars".into(), json!(req.offset_chars));
        content_obj.insert("truncated".into(), json!(truncated));
        content_obj.insert("text".into(), json!(sliced));
        if req.expected_sha256.is_some() {
            content_obj.insert(
                "revision".into(),
                json!({ "status": "match", "actual_sha256": sha256_hex }),
            );
        }
        content_obj.insert("retention".into(), json!({ "retained": false }));

        Ok(ContentResult {
            sha256: sha256_hex,
            hash: short_hash,
            truncated,
            payload: json!({ "content": Value::Object(content_obj) }),
        })
    }

    /// `tb_frontmatter`
    pub fn frontmatter(&self, locator: &Locator) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let fields = file
            .doc
            .frontmatter
            .as_ref()
            .map(fm_map_to_json)
            .unwrap_or_else(|| json!({}));
        Ok(json!({
            "frontmatter": {
                "repo": locator.repo,
                "path": locator.path,
                "type": file.declared_type,
                "fields": fields,
                "error": file.doc.frontmatter_error,
            }
        }))
    }

    /// `tb_anchors`
    pub fn anchors(&self, locator: &Locator) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        Ok(json!({ "anchors": file.doc.anchors }))
    }

    /// `tb_block_ids`
    pub fn block_ids(&self, locator: &Locator) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let ids: Vec<Value> = file
            .doc
            .anchors
            .iter()
            .filter_map(|a| match a {
                Anchor::Block {
                    id,
                    line,
                    byte_start,
                    ..
                } => Some(json!({ "id": id, "line": line, "byte_start": byte_start })),
                Anchor::Heading { .. } => None,
            })
            .collect();
        Ok(json!({ "block_ids": ids }))
    }

    /// `tb_semantic_tokens`
    pub fn semantic_tokens(&self, locator: &Locator) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let tokens: Vec<Value> = file
            .doc
            .wikilinks
            .iter()
            .map(|w| {
                json!({
                    "kind": "wikilink",
                    "edge_kind": w.kind,
                    "target": w.target,
                    "repo": w.repo,
                    "anchor": w.anchor,
                    "byte_start": w.byte_start,
                    "byte_end": w.byte_end,
                })
            })
            .collect();
        Ok(json!({ "semantic_tokens": tokens }))
    }

    /// `tb_types`
    pub fn types(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let types: Vec<Value> = snap
            .registry
            .iter()
            .filter(|t| repo.is_none_or(|r| t.repo == r))
            .map(|t| {
                json!({
                    "repo": t.repo,
                    "name": t.name,
                    "abstract": t.is_abstract,
                    "sealed": t.sealed,
                    "meta": t.meta,
                    "extends": t.extends.as_ref().map(|(n, r)| match r {
                        Some(rr) => format!("{n}::{rr}"),
                        None => n.clone(),
                    }),
                    "field_count": t.fields.len(),
                })
            })
            .collect();
        json!({ "types": types })
    }

    /// Helper resolving a type definition under optional Rule #18 `scope_repo` confinement.
    fn resolve_type_scoped<'a>(
        snap: &'a VaultSnapshot,
        repo: &str,
        type_ref: &str,
        scope_repo: Option<&str>,
    ) -> Result<&'a tb_schema::TypeDef, AppError> {
        if let Some(allowed) = scope_repo {
            if repo != allowed {
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: access to repository '{repo}' is restricted to '{allowed}'"
                )));
            }
            if let Some((_, explicit_repo)) = type_ref.split_once("::")
                && explicit_repo.trim() != allowed
            {
                let qual = explicit_repo.trim();
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: type reference '{type_ref}' targets repository '{qual}' outside scope '{allowed}'"
                )));
            }
        }
        let def = snap
            .registry
            .resolve(repo, type_ref)
            .ok_or_else(|| AppError::NotFound(format!("type '{type_ref}' in '{repo}'")))?;
        if let Some(allowed) = scope_repo
            && def.repo != allowed
        {
            return Err(AppError::NotFound(format!("type '{type_ref}' in '{repo}'")));
        }
        Ok(def)
    }

    /// `tb_type`
    pub fn type_def(&self, repo: &str, name: &str) -> Result<Value, AppError> {
        self.type_def_scoped(repo, name, None)
    }

    /// `tb_type` with optional Rule #18 `scope_repo` confinement.
    pub fn type_def_scoped(
        &self,
        repo: &str,
        name: &str,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let def = Self::resolve_type_scoped(&snap, repo, name, scope_repo)?;
        let effective = snap
            .registry
            .effective_fields_scoped(&def.repo, &def.name, scope_repo)
            .unwrap_or_else(|_| def.fields.clone());
        Ok(json!({
            "type": {
                "repo": def.repo,
                "name": def.name,
                "abstract": def.is_abstract,
                "sealed": def.sealed,
                "meta": def.meta,
                "location": def.location,
                "body": def.body,
                "extends": def.extends,
                "fields": effective,
            }
        }))
    }

    /// `tb_type_tree`
    pub fn type_tree(&self, repo: Option<&str>) -> Value {
        self.type_tree_scoped(repo, None)
    }

    /// `tb_type_tree` with optional Rule #18 `scope_repo` confinement.
    pub fn type_tree_scoped(&self, repo: Option<&str>, scope_repo: Option<&str>) -> Value {
        if let (Some(r), Some(allowed)) = (repo, scope_repo)
            && r != allowed
        {
            return json!({ "type_tree": [] });
        }
        let effective_repo = scope_repo.or(repo);
        let snap = self.snapshot();
        let nodes: Vec<Value> = snap
            .registry
            .iter()
            .filter(|t| effective_repo.is_none_or(|r| t.repo == r))
            .map(|t| {
                let children: Vec<String> = snap
                    .registry
                    .subtypes_of(&t.repo, &t.name)
                    .into_iter()
                    .filter(|c| scope_repo.is_none_or(|allowed| c.repo == allowed))
                    .map(|c| c.name.clone())
                    .collect();
                json!({
                    "repo": t.repo,
                    "name": t.name,
                    "parent": t.extends.as_ref().map(|(n, _)| n),
                    "children": children,
                })
            })
            .collect();
        json!({ "type_tree": nodes })
    }

    /// `tb_subtypes`
    pub fn subtypes(&self, repo: &str, name: &str) -> Value {
        self.subtypes_scoped(repo, name, None)
            .unwrap_or_else(|_| json!({ "subtypes": [] }))
    }

    /// `tb_subtypes` with optional Rule #18 `scope_repo` confinement.
    pub fn subtypes_scoped(
        &self,
        repo: &str,
        name: &str,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let (base_name, explicit_repo) = match name.split_once("::") {
            Some((n, r)) => (n.trim(), Some(r.trim())),
            None => (name.trim(), None),
        };
        if let Some(allowed) = scope_repo {
            if repo != allowed {
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: access to repository '{repo}' is restricted to '{allowed}'"
                )));
            }
            if let Some(qual) = explicit_repo
                && qual != allowed
            {
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: type reference '{name}' targets repository '{qual}' outside scope '{allowed}'"
                )));
            }
        }
        let snap = self.snapshot();
        let target_repo = explicit_repo.unwrap_or(repo);
        let subs: Vec<Value> = snap
            .registry
            .subtypes_of(target_repo, base_name)
            .into_iter()
            .filter(|t| scope_repo.is_none_or(|allowed| t.repo == allowed))
            .map(|t| json!({ "repo": t.repo, "name": t.name }))
            .collect();
        Ok(json!({ "subtypes": subs }))
    }

    /// `tb_typed` / `tb_instances`
    pub fn instances(&self, repo: Option<&str>, limit: usize, offset: usize) -> Value {
        let snap = self.snapshot();
        let matched: Vec<&IndexedFile> = snap
            .files
            .values()
            .map(Arc::as_ref)
            .filter(|f| f.declared_type.is_some())
            .filter(|f| repo.is_none_or(|r| f.locator.repo == r))
            .collect();
        let total = matched.len();
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|f| {
                json!({
                    "repo": f.locator.repo,
                    "path": f.locator.path,
                    "type": f.declared_type,
                    "description": f.description,
                })
            })
            .collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        json!({
            "instances": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        })
    }

    /// `tb_instances_of`
    pub fn instances_of(
        &self,
        repo: Option<&str>,
        type_name: &str,
        limit: usize,
        offset: usize,
    ) -> Value {
        self.instances_of_scoped(repo, type_name, false, limit, offset, None)
    }

    /// `tb_instances_of` with normalized qualified type resolution (`finding.open::tb-govern`),
    /// optional subtype matching, and strict Rule #18 `scope_repo` isolation.
    pub fn instances_of_scoped(
        &self,
        repo: Option<&str>,
        type_name: &str,
        include_subtypes: bool,
        limit: usize,
        offset: usize,
        scope_repo: Option<&str>,
    ) -> Value {
        if let (Some(r), Some(allowed)) = (repo, scope_repo)
            && r != allowed
        {
            return json!({
                "instances_of": [],
                "total": 0,
                "offset": offset,
                "next_offset": Value::Null,
            });
        }
        let (q_name, q_explicit_repo) = match type_name.split_once("::") {
            Some((n, r)) => (n.trim(), Some(r.trim())),
            None => (type_name.trim(), None),
        };
        if let (Some(allowed), Some(qr)) = (scope_repo, q_explicit_repo)
            && qr != allowed
        {
            return json!({
                "instances_of": [],
                "total": 0,
                "offset": offset,
                "next_offset": Value::Null,
            });
        }

        let effective_repo = scope_repo.or(repo);
        let snap = self.snapshot();
        let matched: Vec<&IndexedFile> = snap
            .files
            .values()
            .map(Arc::as_ref)
            .filter(|f| effective_repo.is_none_or(|r| f.locator.repo == r))
            .filter(|f| {
                let Some(raw_decl) = f.declared_type.as_deref() else {
                    return false;
                };
                if raw_decl == type_name {
                    return true;
                }
                let f_def = snap
                    .registry
                    .resolve(&f.locator.repo, raw_decl)
                    .filter(|d| scope_repo.is_none_or(|allowed| d.repo == allowed));
                let q_def = snap
                    .registry
                    .resolve(&f.locator.repo, type_name)
                    .or_else(|| {
                        if scope_repo.is_none() {
                            q_explicit_repo.and_then(|qr| snap.registry.resolve(qr, q_name))
                        } else {
                            None
                        }
                    })
                    .filter(|d| scope_repo.is_none_or(|allowed| d.repo == allowed));

                if let (Some(fd), Some(qd)) = (f_def, q_def) {
                    if fd.repo == qd.repo && fd.name == qd.name {
                        return true;
                    }
                    if include_subtypes {
                        let mut visited = BTreeSet::new();
                        let mut cur = fd;
                        while visited.insert((cur.repo.clone(), cur.name.clone())) {
                            let Some((ref p_name, ref p_repo)) = cur.extends else {
                                break;
                            };
                            let parent_ref = match p_repo {
                                Some(r) => format!("{p_name}::{r}"),
                                None => p_name.clone(),
                            };
                            let Some(parent) = snap.registry.resolve(&cur.repo, &parent_ref) else {
                                break;
                            };
                            if let Some(allowed) = scope_repo
                                && parent.repo != allowed
                            {
                                break;
                            }
                            if parent.repo == qd.repo && parent.name == qd.name {
                                return true;
                            }
                            cur = parent;
                        }
                    }
                    return false;
                }

                // Fallback for unregistered types: normalize `name::repo` when repo matches.
                let (d_name, d_repo) = match raw_decl.split_once("::") {
                    Some((n, r)) => (n, Some(r)),
                    None => (raw_decl, None),
                };
                if d_name != q_name {
                    return false;
                }
                match (q_explicit_repo, d_repo) {
                    (Some(qr), Some(dr)) => qr == dr,
                    (Some(qr), None) => qr == f.locator.repo,
                    (None, Some(dr)) => scope_repo.is_none_or(|allowed| dr == allowed),
                    (None, None) => true,
                }
            })
            .collect();
        let total = matched.len();
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|f| {
                json!({
                    "repo": f.locator.repo,
                    "path": f.locator.path,
                    "type": f.declared_type,
                    "description": f.description,
                })
            })
            .collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        json!({
            "instances_of": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        })
    }

    /// `tb_candidates`: untyped notes whose frontmatter satisfies all required fields of `type_name`.
    pub fn candidates(
        &self,
        repo: &str,
        type_name: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Value, AppError> {
        self.candidates_scoped(repo, type_name, limit, offset, None)
    }

    /// `tb_candidates` with optional Rule #18 `scope_repo` confinement.
    pub fn candidates_scoped(
        &self,
        repo: &str,
        type_name: &str,
        limit: usize,
        offset: usize,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let def = Self::resolve_type_scoped(&snap, repo, type_name, scope_repo)?;
        let fields = snap
            .registry
            .effective_fields_scoped(&def.repo, &def.name, scope_repo)
            .map_err(AppError::InvalidArguments)?;

        let matched: Vec<&IndexedFile> = snap
            .files
            .values()
            .map(Arc::as_ref)
            .filter(|f| f.locator.repo == repo && f.declared_type.is_none())
            .filter(|f| {
                let Some(fm) = &f.doc.frontmatter else {
                    return fields.values().all(|spec| spec.optional);
                };
                fields.iter().all(|(k, spec)| match fm.get(k) {
                    None | Some(FrontmatterValue::Null) => spec.optional,
                    Some(v) => snap
                        .registry
                        .validate_field_value_scoped(&def.repo, &spec.expr, v, scope_repo)
                        .is_ok(),
                })
            })
            .collect();
        let total = matched.len();
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|f| json!({ "repo": f.locator.repo, "path": f.locator.path }))
            .collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        Ok(json!({
            "candidates": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        }))
    }

    /// `tb_validate_value`
    pub fn validate_value(
        &self,
        repo: &str,
        type_name: &str,
        field: &str,
        value: &Value,
    ) -> Result<Value, AppError> {
        self.validate_value_scoped(repo, type_name, field, value, None)
    }

    /// `tb_validate_value` with optional Rule #18 `scope_repo` confinement.
    pub fn validate_value_scoped(
        &self,
        repo: &str,
        type_name: &str,
        field: &str,
        value: &Value,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let def = Self::resolve_type_scoped(&snap, repo, type_name, scope_repo)?;
        let fields = snap
            .registry
            .effective_fields_scoped(&def.repo, &def.name, scope_repo)
            .map_err(AppError::InvalidArguments)?;
        let spec = fields
            .get(field)
            .ok_or_else(|| AppError::NotFound(format!("field '{field}' on type '{type_name}'")))?;
        let fm_val = json_to_fm_value(value);
        match snap
            .registry
            .validate_field_value_scoped(&def.repo, &spec.expr, &fm_val, scope_repo)
        {
            Ok(()) => Ok(json!({ "validate_value": { "valid": true, "error": Value::Null } })),
            Err(err) => Ok(json!({ "validate_value": { "valid": false, "error": err } })),
        }
    }

    /// `tb_diagnostics`
    pub fn diagnostics(
        &self,
        repo: Option<&str>,
        path: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Value {
        self.diagnostics_filtered(repo, path, None, limit, offset)
            .expect("unfiltered diagnostics cannot fail severity validation")
    }

    /// `tb_diagnostics` with optional `severity` filter (`error` | `warning` | `drift` | `info`,
    /// case-insensitive trim; fails closed with `AppError::InvalidArguments` on unknown values).
    pub fn diagnostics_filtered(
        &self,
        repo: Option<&str>,
        path: Option<&str>,
        severity: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Value, AppError> {
        let sev_filter = match severity {
            None => None,
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "error" => Some(tb_schema::Severity::Error),
                "warning" => Some(tb_schema::Severity::Warning),
                "drift" | "info" => Some(tb_schema::Severity::Drift),
                other => {
                    return Err(AppError::InvalidArguments(format!(
                        "invalid severity '{other}' (expected 'error', 'warning', 'drift', or 'info')"
                    )));
                }
            },
        };
        let snap = self.snapshot();
        let matched: Vec<&Diagnostic> = snap
            .diagnostics
            .iter()
            .filter(|d| repo.is_none_or(|r| d.repo == r))
            .filter(|d| path.is_none_or(|p| d.path == p))
            .filter(|d| sev_filter.is_none_or(|s| d.severity == s))
            .collect();
        let total = matched.len();
        let page: Vec<&Diagnostic> = matched.into_iter().skip(offset).take(limit).collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        Ok(json!({
            "diagnostics": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        }))
    }

    /// `tb_search` (BM25 + proximity + rare-IDF escape + type-aware freshness + enrichment + excerpts)
    pub fn search(
        &self,
        query: &str,
        repo: Option<&str>,
        exact: bool,
        min_should_match: Option<usize>,
        limit: usize,
        offset: usize,
    ) -> Value {
        self.search_with_options(
            query,
            repo,
            exact,
            min_should_match,
            None,
            false,
            limit,
            offset,
        )
        .expect("default search options without as_of cannot fail validation")
    }

    /// `tb_search` with explicit `as_of` (`YYYY-MM-DD`) and `ignore_freshness` controls.
    #[allow(clippy::too_many_arguments)]
    pub fn search_with_options(
        &self,
        query: &str,
        repo: Option<&str>,
        exact: bool,
        min_should_match: Option<usize>,
        as_of: Option<&str>,
        ignore_freshness: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Value, AppError> {
        let ref_days = match as_of {
            Some(raw) => Some(parse_iso_date_exact(raw).ok_or_else(|| {
                AppError::InvalidArguments(format!(
                    "invalid 'as_of' date '{raw}' (expected strict YYYY-MM-DD)"
                ))
            })?),
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| (d.as_secs() / 86_400) as i64),
        };
        let snap = self.snapshot();
        let profile = query_channel_profile(query, true);
        let all_hits = snap.search.query_with_options(
            query,
            exact,
            min_should_match,
            repo,
            ref_days,
            !ignore_freshness,
            usize::MAX,
        );
        // Optional hybrid static-embedding reranker & first-stage semantic recall (U14): strictly
        // bypassed for `exact = true` (SEM-09), `QueryClass::Locator` (Rule #26/#33 exact-path
        // priority), and when unconfigured (single-lock fast exit preserving bit-exact BM25 parity).
        #[cfg(feature = "hybrid-rerank")]
        let all_hits = if !exact && profile.class != tb_search::QueryClass::Locator {
            self.try_hybrid_rerank_hits_on_snapshot(
                &snap,
                query,
                &all_hits,
                repo,
                ref_days,
                !ignore_freshness,
            )
            .unwrap_or(all_hits)
        } else {
            all_hits
        };
        let total = all_hits.len();
        let mut terms = if !exact && min_should_match.is_none() {
            context::excerpt_terms_for_query(query, profile.class)
        } else {
            distinct_terms(query)
        };
        if !exact {
            for tok in snap.search.excerpt_terms_for(query, false, profile.class) {
                if !terms.contains(&tok) {
                    terms.push(tok);
                }
            }
        }
        let matches: Vec<Value> = all_hits
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|hit| {
                let file = snap.files.get(&hit.locator);
                let snip = file
                    .map(|f| {
                        let body_snip = excerpt(f.body(), &terms, EXCERPT_CHARS);
                        if body_snip.is_empty() {
                            f.description
                                .as_deref()
                                .map(|d| excerpt(d, &terms, EXCERPT_CHARS))
                                .unwrap_or_default()
                        } else {
                            body_snip
                        }
                    })
                    .unwrap_or_default();
                json!({
                    "repo": hit.locator.repo,
                    "path": hit.locator.path,
                    "score": hit.score,
                    "freshness_multiplier": hit.freshness_multiplier,
                    "matched_terms": hit.matched_terms,
                    "weak": hit.weak,
                    "description": file.and_then(|f| f.description.as_deref()),
                    "excerpt": snip,
                })
            })
            .collect();
        let next_offset = (offset + matches.len() < total).then_some(offset + matches.len());
        Ok(json!({
            "search": {
                "query": query,
                "query_class": profile.class,
                "alpha": profile.alpha,
                "exact": exact,
                "as_of": as_of,
                "ignore_freshness": ignore_freshness,
                "matches": matches,
            },
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        }))
    }

    /// `tb_grep` (SEM-09: strictly literal substring search, never BM25 conjunction)
    pub fn grep(
        &self,
        query: &str,
        repo: Option<&str>,
        case_sensitive: bool,
        limit: usize,
        offset: usize,
    ) -> Value {
        let snap = self.snapshot();
        let mut all_matches = Vec::new();
        for file in snap.files.values() {
            if repo.is_some_and(|r| file.locator.repo != r) {
                continue;
            }
            let lines = grep_text(&file.raw_text, query, case_sensitive);
            if !lines.is_empty() {
                all_matches.push(json!({
                    "repo": file.locator.repo,
                    "path": file.locator.path,
                    "line": lines[0].line,
                    "column": lines[0].column,
                    "snippet": lines[0].snippet,
                    "match_count": lines.len(),
                }));
            }
        }
        let total = all_matches.len();
        let page: Vec<Value> = all_matches.into_iter().skip(offset).take(limit).collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        json!({
            "grep": {
                "query": query,
                "matches": page,
            },
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        })
    }

    /// `tb_references` (optionally confined to `scope_repo` under Rule #18 repo restrictions).
    pub fn references(&self, locator: &Locator) -> Result<Value, AppError> {
        self.references_scoped(locator, None)
    }

    pub fn references_scoped(
        &self,
        locator: &Locator,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let id = snap
            .graph
            .node_id(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let (out_ids, out_kinds) = snap.graph.out_neighbors(id);
        let (in_ids, in_kinds) = snap.graph.in_neighbors(id);
        let outgoing: Vec<Value> = out_ids
            .iter()
            .zip(out_kinds.iter())
            .filter_map(|(&nid, &kind)| {
                let l = snap.graph.locator(nid)?;
                if scope_repo.is_some_and(|r| l.repo != r) {
                    return None;
                }
                Some(json!({ "repo": l.repo, "path": l.path, "kind": kind }))
            })
            .collect();
        let incoming: Vec<Value> = in_ids
            .iter()
            .zip(in_kinds.iter())
            .filter_map(|(&nid, &kind)| {
                let l = snap.graph.locator(nid)?;
                if scope_repo.is_some_and(|r| l.repo != r) {
                    return None;
                }
                Some(json!({ "repo": l.repo, "path": l.path, "kind": kind }))
            })
            .collect();
        Ok(json!({
            "references": {
                "repo": locator.repo,
                "path": locator.path,
                "incoming": incoming,
                "outgoing": outgoing,
            }
        }))
    }

    /// `tb_follow` (optionally confined to `scope_repo` under Rule #18 repo restrictions).
    pub fn follow(&self, from_repo: &str, target: &str) -> Value {
        self.follow_scoped(from_repo, target, None)
    }

    pub fn follow_scoped(&self, from_repo: &str, target: &str, scope_repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let (base, explicit_repo) = match target.split_once("::") {
            Some((t, r)) => (t.trim(), Some(r.trim())),
            None => (target, None),
        };
        let (base_target, anchor) = match base.split_once('#') {
            Some((t, a)) => (t, Some(a)),
            None => (base, None),
        };
        // Rule #18: never probe revoked/out-of-scope repos as an existence oracle.
        if let (Some(allowed), Some(target_repo)) = (scope_repo, explicit_repo)
            && target_repo != allowed
        {
            return json!({
                "follow": {
                    "status": "unresolved",
                    "target": target,
                }
            });
        }
        match snap.resolve_link(from_repo, base_target, explicit_repo) {
            LinkResolution::Resolved(loc) if scope_repo.is_none_or(|r| loc.repo == r) => json!({
                "follow": {
                    "status": "resolved",
                    "repo": loc.repo,
                    "path": loc.path,
                    "anchor": anchor,
                }
            }),
            LinkResolution::Ambiguous(candidates) => {
                let filtered: Vec<Locator> = candidates
                    .into_iter()
                    .filter(|c| scope_repo.is_none_or(|r| c.repo == r))
                    .collect();
                match filtered.len() {
                    0 => json!({ "follow": { "status": "unresolved", "target": target } }),
                    1 => json!({
                        "follow": {
                            "status": "resolved",
                            "repo": filtered[0].repo,
                            "path": filtered[0].path,
                            "anchor": anchor,
                        }
                    }),
                    _ => json!({
                        "follow": {
                            "status": "ambiguous",
                            "candidates": filtered,
                        }
                    }),
                }
            }
            _ => json!({
                "follow": {
                    "status": "unresolved",
                    "target": target,
                }
            }),
        }
    }

    /// `tb_resolved` (optionally confined to `scope_repo` under Rule #18 repo restrictions).
    pub fn resolved(&self, locator: &Locator) -> Result<Value, AppError> {
        self.resolved_scoped(locator, None)
    }

    pub fn resolved_scoped(
        &self,
        locator: &Locator,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let links: Vec<Value> = file
            .doc
            .wikilinks
            .iter()
            .map(|w| {
                if let (Some(allowed), Some(target_repo)) = (scope_repo, w.repo.as_deref())
                    && target_repo != allowed
                {
                    return json!({
                        "target": w.target,
                        "status": "unresolved",
                        "kind": w.kind,
                    });
                }
                let resolution = snap.resolve_link(&locator.repo, &w.target, w.repo.as_deref());
                match resolution {
                    LinkResolution::Resolved(t) if scope_repo.is_none_or(|r| t.repo == r) => {
                        json!({
                            "target": w.target,
                            "status": "resolved",
                            "resolved_repo": t.repo,
                            "resolved_path": t.path,
                            "kind": w.kind,
                        })
                    }
                    LinkResolution::Ambiguous(c) => {
                        let filtered: Vec<Locator> = c
                            .into_iter()
                            .filter(|loc| scope_repo.is_none_or(|r| loc.repo == r))
                            .collect();
                        match filtered.len() {
                            0 => json!({
                                "target": w.target,
                                "status": "unresolved",
                                "kind": w.kind,
                            }),
                            1 => json!({
                                "target": w.target,
                                "status": "resolved",
                                "resolved_repo": filtered[0].repo,
                                "resolved_path": filtered[0].path,
                                "kind": w.kind,
                            }),
                            _ => json!({
                                "target": w.target,
                                "status": "ambiguous",
                                "candidates": filtered,
                                "kind": w.kind,
                            }),
                        }
                    }
                    _ => json!({
                        "target": w.target,
                        "status": "unresolved",
                        "kind": w.kind,
                    }),
                }
            })
            .collect();
        Ok(json!({ "resolved": links }))
    }

    /// `tb_children` (optionally confined to `scope_repo` under Rule #18 repo restrictions).
    pub fn children(&self, locator: &Locator) -> Result<Value, AppError> {
        self.children_scoped(locator, None)
    }

    pub fn children_scoped(
        &self,
        locator: &Locator,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let id = snap
            .graph
            .node_id(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let (out_ids, out_kinds) = snap.graph.out_neighbors(id);
        let children: Vec<Value> = out_ids
            .iter()
            .zip(out_kinds.iter())
            .filter_map(|(&nid, &kind)| {
                let l = snap.graph.locator(nid)?;
                if scope_repo.is_some_and(|r| l.repo != r) {
                    return None;
                }
                Some(json!({ "repo": l.repo, "path": l.path, "kind": kind }))
            })
            .collect();
        Ok(json!({ "children": children }))
    }

    /// `tb_imports`
    pub fn imports(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let deps: BTreeMap<String, Vec<String>> = snap
            .members
            .keys()
            .filter(|r| repo.is_none_or(|wanted| r.as_str() == wanted))
            .map(|r| (r.clone(), snap.registry.deps_of(r)))
            .collect();
        json!({ "imports": deps })
    }

    /// `tb_hubs`
    pub fn hubs(&self, limit: usize) -> Value {
        let snap = self.snapshot();
        let rows = snap.graph.hubs(limit);
        json!({ "hubs": rows })
    }

    /// `tb_graph_health`
    pub fn graph_health(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let shape = snap.graph.shape();
        let health = snap.graph.health();
        let desc = ingest::audit_descriptions(&snap, repo, 0).summary;
        json!({
            "graph_health": {
                "repo": repo,
                "scope": "workspace",
                "shape": shape,
                "health": health,
                "descriptions": desc,
            }
        })
    }

    /// `tb_neighborhood` (optionally confined strictly to `scope_repo` without traversing
    /// revoked cross-repo bridges, Rule #18).
    pub fn neighborhood(
        &self,
        locator: &Locator,
        depth: u8,
        limit: usize,
    ) -> Result<Value, AppError> {
        self.neighborhood_scoped(locator, depth, limit, None)
    }

    pub fn neighborhood_scoped(
        &self,
        locator: &Locator,
        depth: u8,
        limit: usize,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let Some(allowed) = scope_repo else {
            let sub = snap
                .graph
                .neighborhood(locator, depth as usize, Direction::Both, limit)
                .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
            return Ok(json!({ "neighborhood": sub }));
        };
        if locator.repo != allowed {
            return Err(AppError::NotFound(format!(
                "{}/{}",
                locator.repo, locator.path
            )));
        }
        let start = snap
            .graph
            .node_id(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let max_depth = depth as usize;
        let max_nodes = limit.max(1);
        let mut visited: HashSet<tb_contracts::NodeId> = HashSet::new();
        let mut queue: std::collections::VecDeque<(tb_contracts::NodeId, usize)> =
            std::collections::VecDeque::new();
        let mut nodes: Vec<Locator> = Vec::new();
        visited.insert(start);
        queue.push_back((start, 0));
        while let Some((u, d)) = queue.pop_front() {
            if let Some(loc) = snap.graph.locator(u) {
                nodes.push(loc.clone());
            }
            if nodes.len() >= max_nodes || d >= max_depth {
                continue;
            }
            let (out_ids, _) = snap.graph.out_neighbors(u);
            let (in_ids, _) = snap.graph.in_neighbors(u);
            for &v in out_ids.iter().chain(in_ids.iter()) {
                if snap.graph.locator(v).is_some_and(|l| l.repo == allowed) && visited.insert(v) {
                    queue.push_back((v, d + 1));
                    if visited.len() >= max_nodes {
                        break;
                    }
                }
            }
        }
        let mut edges: Vec<Value> = Vec::new();
        let mut seen_edges: HashSet<(tb_contracts::NodeId, tb_contracts::NodeId)> = HashSet::new();
        for &u in &visited {
            let Some(from_loc) = snap.graph.locator(u) else {
                continue;
            };
            let (out_ids, out_kinds) = snap.graph.out_neighbors(u);
            for (&v, &kind) in out_ids.iter().zip(out_kinds.iter()) {
                if visited.contains(&v)
                    && seen_edges.insert((u, v))
                    && let Some(to_loc) = snap.graph.locator(v)
                {
                    edges.push(json!({ "from": from_loc, "to": to_loc, "kind": kind }));
                }
            }
        }
        Ok(json!({
            "neighborhood": {
                "center": locator,
                "depth": max_depth,
                "nodes": nodes,
                "edges": edges,
                "truncated": nodes.len() >= max_nodes,
            }
        }))
    }

    /// `tb_mutation_outcome`
    pub fn mutation_outcome(&self, request_id: &str) -> Result<Value, AppError> {
        let obs = self.outcomes.observe(request_id)?;
        Ok(json!({ "mutation_outcome": obs }))
    }

    /// Load latest persisted `question` review decisions mapped to `(decision, evidence_fingerprint)`.
    fn load_latest_question_decisions(
        &self,
    ) -> Result<BTreeMap<String, (String, Option<String>)>, AppError> {
        let mut latest: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
        for d in self.store.load_review_decisions()? {
            if d.target_kind == "question" {
                latest.insert(d.id, (d.decision, d.evidence_fingerprint));
            }
        }
        Ok(latest)
    }

    /// `tb_orient`: generation-fenced ~400-token Structural Contextual Hint with content-bound
    /// `evidence_fingerprint`s and `R12`/`AE12` reopening parity with `tb_detect_gaps`.
    pub fn orient(&self, suppressed_question_ids: &HashSet<String>) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let prior_decisions = self.load_latest_question_decisions()?;
        let can_cache = suppressed_question_ids.is_empty() && prior_decisions.is_empty();
        if can_cache
            && let Ok(guard) = self.orient_cache.lock()
            && let Some((cached_gen, hint)) = guard.as_ref()
            && *cached_gen == gen_before
        {
            if self.snapshot.load().generation != gen_before {
                return Err(AppError::SnapshotStale);
            }
            return Ok(json!({ "orient": hint, "generation": gen_before.0, "cached": true }));
        }
        let doc_digests: BTreeMap<Locator, String> = snap
            .files
            .iter()
            .map(|(loc, f)| (loc.clone(), f.sha256.to_hex()))
            .collect();
        let hint = tb_cognition::build_orient_hint_with_evidence(
            &snap.graph,
            &snap.search,
            snap.files.iter().map(|(loc, f)| (loc, f.body())),
            &doc_digests,
            suppressed_question_ids,
            &prior_decisions,
        );
        // Generation fence: refuse to cache or release analytics computed against a superseded snapshot.
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        if can_cache
            && let Ok(mut guard) = self.orient_cache.lock()
            && self.snapshot.load().generation == gen_before
        {
            *guard = Some((gen_before, hint.clone()));
        }
        Ok(json!({ "orient": hint, "generation": gen_before.0, "cached": false }))
    }

    /// Build a deterministic `~500`-token Markdown wakeup digest of the workspace
    /// (scale, active governance if non-empty, top communities, top hubs, and diagnostic hotspots)
    /// for cold-start orientation.
    pub fn wakeup(&self, max_tokens: usize) -> Result<Value, AppError> {
        self.wakeup_scoped(max_tokens, None)
    }

    /// Repo-scoped variant of [`App::wakeup`] enforcing Rule #18 isolation across all sections
    /// (members, notes, types, graph shape, hubs, compacted communities, diagnostics, governance,
    /// and review decisions).
    ///
    /// Zero-noise invariant: when no open `tb-govern` `correction.open` or `finding.open` notes
    /// exist in scope, neither `## Active Governance` nor JSON `"governance"` is emitted.
    pub fn wakeup_scoped(
        &self,
        max_tokens: usize,
        repo_filter: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;

        let (shape, hubs) = if let Some(allowed) = repo_filter {
            let scoped_nodes: Vec<Locator> = (0..snap.graph.node_count())
                .filter_map(|i| {
                    #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                    let loc = snap.graph.locator(NodeId(i as u32))?;
                    (loc.repo == allowed).then(|| loc.clone())
                })
                .collect();
            let mut scoped_edges = Vec::new();
            for i in 0..snap.graph.node_count() {
                #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                let id = NodeId(i as u32);
                let Some(from_loc) = snap.graph.locator(id) else {
                    continue;
                };
                if from_loc.repo != allowed {
                    continue;
                }
                let (targets, kinds) = snap.graph.out_neighbors(id);
                for (&t, &k) in targets.iter().zip(kinds.iter()) {
                    if let Some(to_loc) = snap.graph.locator(t)
                        && to_loc.repo == allowed
                    {
                        scoped_edges.push((from_loc.clone(), to_loc.clone(), k));
                    }
                }
            }
            let scoped_graph = TypedLinkGraph::build(scoped_nodes, &scoped_edges);
            (scoped_graph.shape(), scoped_graph.hubs(5))
        } else {
            (snap.graph.shape(), snap.graph.hubs(5))
        };

        let communities = fast_top_communities_scoped(&snap.graph, repo_filter, 4);
        let (open_findings, open_corrections) =
            doctor::collect_open_governance_notes(&snap, repo_filter);

        let scoped_diags: Vec<&Diagnostic> = snap
            .diagnostics
            .iter()
            .filter(|d| repo_filter.is_none_or(|r| d.repo == r))
            .collect();
        let error_diags = scoped_diags
            .iter()
            .filter(|d| d.severity == tb_schema::Severity::Error)
            .count();
        let warn_diags = scoped_diags
            .iter()
            .filter(|d| d.severity == tb_schema::Severity::Warning)
            .count();

        let members_list: Vec<&str> = snap
            .members
            .keys()
            .filter(|m| repo_filter.is_none_or(|r| m.as_str() == r))
            .map(String::as_str)
            .collect();
        let notes_count = snap
            .files
            .keys()
            .filter(|loc| repo_filter.is_none_or(|r| loc.repo == r))
            .count();
        let types_count = snap
            .registry
            .iter()
            .filter(|def| repo_filter.is_none_or(|r| def.repo == r))
            .count();

        let mut md = String::new();
        let _ = std::fmt::Write::write_fmt(
            &mut md,
            format_args!(
                "# 2brain Wakeup Digest (gen {})\n\n## Scale\n- members: {} ({})\n- notes: {} | types: {} | edges: {} (structural: {}, navigational: {})\n- components: {} (largest: {}, isolated: {}) | diagnostics: {} errors, {} warnings\n",
                gen_before.0,
                members_list.len(),
                members_list.join(", "),
                notes_count,
                types_count,
                shape.edge_count,
                shape.edges_structural,
                shape.edges_navigational,
                shape.components,
                shape.largest_component,
                shape.isolated,
                error_diags,
                warn_diags,
            ),
        );

        let has_governance = !open_findings.is_empty() || !open_corrections.is_empty();
        if has_governance {
            let _ = std::fmt::Write::write_fmt(
                &mut md,
                format_args!(
                    "\n## Active Governance\n- open findings: {} | open corrections: {}\n",
                    open_findings.len(),
                    open_corrections.len(),
                ),
            );
            for c in open_corrections.iter().take(3) {
                if let Some(raw_summary) = c.summary.as_deref() {
                    let collapsed: String =
                        raw_summary.split_whitespace().collect::<Vec<_>>().join(" ");
                    let truncated_summary: String = if collapsed.chars().count() > 100 {
                        let mut s: String = collapsed.chars().take(99).collect();
                        s.push('…');
                        s
                    } else {
                        collapsed
                    };
                    let _ = std::fmt::Write::write_fmt(
                        &mut md,
                        format_args!(
                            "- [recurs={}] `{}` — {}\n",
                            c.recurs_count, c.locator.path, truncated_summary
                        ),
                    );
                } else {
                    let _ = std::fmt::Write::write_fmt(
                        &mut md,
                        format_args!("- [recurs={}] `{}`\n", c.recurs_count, c.locator.path),
                    );
                }
            }
            if open_corrections.len() > 3 {
                let rem = open_corrections.len() - 3;
                let _ = std::fmt::Write::write_fmt(
                    &mut md,
                    format_args!(
                        "- _… +{rem} more open correction(s); run `2brain doctor --only governance`_\n"
                    ),
                );
            }
        }

        if !communities.is_empty() {
            md.push_str("\n## Top Communities\n");
            for (cid, size, anchor) in &communities {
                let rep = anchor.as_ref().map(|l| l.path.as_str()).unwrap_or("-");
                let _ = std::fmt::Write::write_fmt(
                    &mut md,
                    format_args!("- C{cid} ({size} notes) — anchor `{rep}`\n"),
                );
            }
        }

        if !hubs.is_empty() {
            md.push_str("\n## Top Hubs\n");
            for h in hubs.iter().take(5) {
                let _ = std::fmt::Write::write_fmt(
                    &mut md,
                    format_args!(
                        "- `{}` (in: {}, structural: {}, nav: {})\n",
                        h.locator.path,
                        h.inbound_total,
                        h.inbound_structural,
                        h.inbound_navigational
                    ),
                );
            }
        }

        if !scoped_diags.is_empty() {
            md.push_str("\n## Attention (Diagnostics)\n");
            for d in scoped_diags.iter().take(5) {
                let _ = std::fmt::Write::write_fmt(
                    &mut md,
                    format_args!("- [{}] `{}`: {}\n", d.code, d.path, d.message),
                );
            }
        }

        // Rule #18 / Rule #30: omit workspace-wide review-decisions.jsonl under repo_filter.
        if repo_filter.is_none()
            && let Ok(decisions) = self.store.load_review_decisions()
            && !decisions.is_empty()
        {
            let mut latest: BTreeMap<(String, String), ReviewDecision> = BTreeMap::new();
            for d in decisions {
                latest.insert((d.target_kind.clone(), d.id.clone()), d);
            }
            let _ = std::fmt::Write::write_fmt(
                &mut md,
                format_args!("\n## Review Decisions ({} active)\n", latest.len()),
            );
            for d in latest.values().take(3) {
                let brief: String = d.rationale.chars().take(80).collect();
                let _ = std::fmt::Write::write_fmt(
                    &mut md,
                    format_args!(
                        "- [{}] `{}` -> {}: {}\n",
                        d.target_kind, d.id, d.decision, brief
                    ),
                );
            }
        }

        const TRUNC_NOTICE: &str = "\n_… digest truncated to fit token budget …_\n";
        let max_chars = max_tokens.saturating_mul(4);
        let notice_chars = TRUNC_NOTICE.chars().count();
        let (digest, truncated) = if md.chars().count() > max_chars {
            if max_chars == 0 {
                (String::new(), true)
            } else if max_chars < notice_chars {
                (TRUNC_NOTICE.chars().take(max_chars).collect(), true)
            } else {
                let body_char_budget = max_chars - notice_chars;
                let cut_bound = md
                    .char_indices()
                    .nth(body_char_budget)
                    .map_or(md.len(), |(idx, _)| idx);
                let cut = md[..cut_bound]
                    .rfind('\n')
                    .filter(|&pos| pos >= cut_bound / 2)
                    .unwrap_or(cut_bound);
                let mut out = md[..cut].to_owned();
                out.push_str(TRUNC_NOTICE);
                (out, true)
            }
        } else {
            (md, false)
        };
        let estimated_tokens = digest.chars().count().div_ceil(4);

        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        let mut wakeup_obj = serde_json::Map::new();
        wakeup_obj.insert("generation".into(), json!(gen_before.0));
        wakeup_obj.insert("max_tokens".into(), json!(max_tokens));
        wakeup_obj.insert("estimated_tokens".into(), json!(estimated_tokens));
        wakeup_obj.insert("truncated".into(), json!(truncated));
        wakeup_obj.insert("digest".into(), json!(digest));
        if has_governance {
            let top_corrections: Vec<Value> = open_corrections
                .iter()
                .take(3)
                .map(|c| {
                    json!({
                        "repo": c.locator.repo,
                        "path": c.locator.path,
                        "recurs_count": c.recurs_count,
                        "summary": c.summary,
                    })
                })
                .collect();
            wakeup_obj.insert(
                "governance".into(),
                json!({
                    "open_findings_count": open_findings.len(),
                    "open_corrections_count": open_corrections.len(),
                    "top_corrections": top_corrections,
                }),
            );
        }
        Ok(json!({ "wakeup": Value::Object(wakeup_obj) }))
    }

    /// `tb_analyze_topology`: generation-fenced Brandes, Gateways, Leiden+NMI+Null, Callon, Peel.
    pub fn analyze_topology(&self, peel_top_k: usize, limit: usize) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let peel_k = peel_top_k.clamp(1, 20);
        let top_n = limit.clamp(1, 30);
        if let Ok(guard) = self.topology_cache.lock()
            && let Some((g, pk, lim, report)) = guard.as_ref()
            && *g == gen_before
            && *pk == peel_k
            && *lim == top_n
        {
            if self.snapshot.load().generation != gen_before {
                return Err(AppError::SnapshotStale);
            }
            return Ok(json!({
                "analyze_topology": report,
                "generation": gen_before.0,
                "cached": true,
            }));
        }
        let report = run_topology(&snap.graph, peel_k, top_n);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        if let Ok(mut guard) = self.topology_cache.lock() {
            *guard = Some((gen_before, peel_k, top_n, report.clone()));
        }
        Ok(json!({
            "analyze_topology": report,
            "generation": gen_before.0,
            "cached": false,
        }))
    }

    /// Atomic single-snapshot `2brain analyze` read verb combining `analyze_topology` (with
    /// exact unclamped CLI `peel_top_k`/`limit`) and `detect_structural_gaps` (without
    /// Negative Memory suppression) under one `Generation` fence (Rule #9 / Rule #31).
    pub fn cli_analyze(&self, peel_top_k: usize, limit: usize) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let cached_topo = if let Ok(guard) = self.topology_cache.lock()
            && let Some((g, pk, lim, report)) = guard.as_ref()
            && *g == gen_before
            && *pk == peel_top_k
            && *lim == limit
        {
            Some(report.clone())
        } else {
            None
        };
        let topo = match cached_topo {
            Some(report) => report,
            None => {
                let report = run_topology(&snap.graph, peel_top_k, limit);
                if let Ok(mut guard) = self.topology_cache.lock()
                    && self.snapshot.load().generation == gen_before
                    && !guard
                        .as_ref()
                        .is_some_and(|(cached_gen, _, _, _)| *cached_gen > gen_before)
                {
                    *guard = Some((gen_before, peel_top_k, limit, report.clone()));
                }
                report
            }
        };
        let gaps = tb_cognition::detect_structural_gaps(
            &snap.graph,
            &snap.search,
            snap.files.iter().map(|(loc, f)| (loc, f.body())),
            &HashSet::new(),
            limit,
        );
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "topology": topo,
            "gaps": gaps,
            "generation": gen_before.0,
        }))
    }

    /// `tb_detect_gaps`: Dual-Layer Link ⊕ Rare-IDF Discrepancy with Anti-Tautology, Negative Memory,
    /// `U7/R11` hypothesis cause envelopes, and `R12/AE12` evidence-fingerprint reopening.
    pub fn detect_gaps(
        &self,
        suppressed_question_ids: &HashSet<String>,
        limit: usize,
    ) -> Result<Value, AppError> {
        self.detect_gaps_with_options(
            suppressed_question_ids,
            limit,
            false,
            tb_cognition::DEFAULT_MAX_DF,
            tb_cognition::DEFAULT_MIN_GRAPH_DISTANCE,
        )
    }

    /// `tb_detect_gaps` with optional additive offline unlinked-mention detection (`ADR-0011`).
    ///
    /// When `include_mentions == false`, returns the exact legacy payload
    /// `{ "detect_gaps": report, "generation": gen }`.
    /// When `include_mentions == true`, attaches generation-fenced `"unlinked_mentions"` alongside
    /// `"detect_gaps"` using the same snapshot and Negative Memory decisions.
    pub fn detect_gaps_with_options(
        &self,
        suppressed_question_ids: &HashSet<String>,
        limit: usize,
        include_mentions: bool,
        mention_max_df: usize,
        mention_min_distance: usize,
    ) -> Result<Value, AppError> {
        let clamped_limit = limit.clamp(1, 30);
        let mention_cfg = if include_mentions {
            if !(1..=1000).contains(&mention_max_df) {
                return Err(AppError::InvalidArguments(format!(
                    "'mention_max_df' must be in 1..=1000 (got {mention_max_df})"
                )));
            }
            if !(1..=10).contains(&mention_min_distance) {
                return Err(AppError::InvalidArguments(format!(
                    "'mention_min_distance' must be in 1..=10 (got {mention_min_distance})"
                )));
            }
            Some(tb_cognition::UnlinkedMentionConfig {
                repo_filter: None,
                max_df: mention_max_df,
                min_graph_distance: mention_min_distance,
                limit: clamped_limit,
                exclude_prefixes: tb_cognition::DEFAULT_MENTION_EXCLUDE_PREFIXES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
            })
        } else {
            None
        };

        let snap = self.snapshot();
        let gen_before = snap.generation;
        let prior_decisions = self.load_latest_question_decisions()?;
        let doc_digests: BTreeMap<Locator, String> = snap
            .files
            .iter()
            .map(|(loc, f)| (loc.clone(), f.sha256.to_hex()))
            .collect();
        let report = tb_cognition::detect_structural_gaps_with_evidence(
            &snap.graph,
            &snap.search,
            snap.files.iter().map(|(loc, f)| (loc, f.body())),
            &doc_digests,
            suppressed_question_ids,
            &prior_decisions,
            clamped_limit,
        );
        let mentions_report = if let Some(ref cfg) = mention_cfg {
            Some(detect_unlinked_mentions_in_snapshot(
                &snap,
                cfg,
                suppressed_question_ids,
                &prior_decisions,
            )?)
        } else {
            None
        };
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        if let Some(unlinked_mentions) = mentions_report {
            Ok(json!({
                "detect_gaps": report,
                "unlinked_mentions": unlinked_mentions,
                "generation": gen_before.0,
            }))
        } else {
            Ok(json!({
                "detect_gaps": report,
                "generation": gen_before.0,
            }))
        }
    }

    /// Detect offline hypothesis-only unlinked prose mentions (`ADR-0011`, generation-fenced)
    /// returning the typed [`tb_cognition::UnlinkedMentionReport`].
    pub fn detect_unlinked_mentions_report(
        &self,
        config: &tb_cognition::UnlinkedMentionConfig,
        suppressed_question_ids: &HashSet<String>,
    ) -> Result<(tb_cognition::UnlinkedMentionReport, Generation), AppError> {
        config.validate().map_err(AppError::InvalidArguments)?;
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let prior_decisions = self.load_latest_question_decisions()?;
        let report = detect_unlinked_mentions_in_snapshot(
            &snap,
            config,
            suppressed_question_ids,
            &prior_decisions,
        )?;
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok((report, gen_before))
    }

    /// Detect offline hypothesis-only unlinked prose mentions (`ADR-0011`, generation-fenced).
    pub fn detect_unlinked_mentions(
        &self,
        config: &tb_cognition::UnlinkedMentionConfig,
        suppressed_question_ids: &HashSet<String>,
    ) -> Result<Value, AppError> {
        let (report, gen_before) =
            self.detect_unlinked_mentions_report(config, suppressed_question_ids)?;
        Ok(json!({
            "unlinked_mentions": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_audit_bias`: deterministic source-cluster coverage vs blind spots for a draft answer.
    pub fn audit_bias(&self, locators: &[Locator], response_text: &str) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let sources: Vec<(&Locator, &str)> = locators
            .iter()
            .filter_map(|loc| snap.files.get(loc).map(|f| (&f.locator, f.body())))
            .collect();
        let report = run_bias_audit(sources, response_text);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "audit_bias": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_audit_contradictions`: pure-domain D03 Claim Layer + R14 Temporal Validity +
    /// Polysingularity Contradiction Audit (preserves both poles).
    pub fn audit_contradictions(
        &self,
        as_of: Option<&str>,
        limit: usize,
    ) -> Result<Value, AppError> {
        // Fail closed on malformed `as_of` dates instead of silently disabling temporal checks (B4).
        let validated_as_of = match as_of {
            None => None,
            Some(raw) => match tb_cognition::parse_iso_date_prefix(raw) {
                Some(valid) => Some(valid),
                None => {
                    return Err(AppError::InvalidArguments(format!(
                        "invalid 'as_of' date '{raw}': expected ISO-8601 YYYY-MM-DD"
                    )));
                }
            },
        };
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let claims = extract_claims(&snap);
        let report = run_contradictions(&claims, validated_as_of, limit);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "audit_contradictions": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_fragility_report`: Hub Fragility & Overloaded MOC `map + satellite` Split Analysis.
    pub fn fragility_report(&self, limit: usize) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let kinds: BTreeMap<Locator, Option<String>> = snap
            .files
            .iter()
            .map(|(loc, f)| (loc.clone(), f.declared_type.clone()))
            .collect();
        let report = run_fragility(&snap.graph, &kinds, limit);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "fragility_report": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_blast_radius`: Epistemic Blast Radius (`LowerBound=true` forbids `RiskLevel::Low`),
    /// strictly scoped to `repo_filter` when provided (Rule #18).
    pub fn blast_radius(
        &self,
        target: &Locator,
        max_hops: usize,
        repo_filter: Option<&str>,
        limit: usize,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let (broken_refs, ambiguous_stems, _) = snapshot_link_health_counts(&snap, repo_filter);
        let report = compute_blast_radius(
            &snap.graph,
            target,
            max_hops,
            broken_refs,
            ambiguous_stems,
            repo_filter,
            limit.clamp(1, 200),
        );
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "blast_radius": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_health_grade`: Multi-axis Vault Health Grade (`A`–`F`, Gini degree inequality,
    /// K-Core depth, HITS canonical authorities, and missing-axis re-normalization),
    /// strictly scoped to `repo_filter` when provided (Rule #18).
    pub fn health_grade(&self, repo_filter: Option<&str>) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let report = compute_snapshot_health(&snap, repo_filter);
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "health_grade": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_surprising_connections`: surface unexpected rare cross-community bridges and
    /// low-degree 2-hop mediators (`2brain.surprising/v1`), strictly repo-scoped (Rule #18)
    /// and protected by the Generation release fence (Rule #9).
    pub fn surprising_connections(
        &self,
        repo_filter: Option<&str>,
        limit: usize,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let gen_before = snap.generation;
        let comms = self.community_map_cached(&snap, repo_filter);
        let report = tb_cognition::find_surprising_connections_scoped(
            &snap.graph,
            &comms,
            repo_filter,
            limit.clamp(1, 200),
        );
        if self.snapshot.load().generation != gen_before {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "surprising_connections": report,
            "generation": gen_before.0,
        }))
    }

    /// `tb_diff_graphs`: structural & topological Difference Graph (`G(T1) -> G(T2)`)
    /// plus Change-Driven Decay candidates (never decays durable types by age alone).
    pub fn diff_graphs(
        &self,
        from_ref: &str,
        to_ref: Option<&str>,
        repo: Option<&str>,
        limit: usize,
    ) -> Result<Value, AppError> {
        let repo_name = repo
            .map(str::to_owned)
            .or_else(|| self.snapshot().members.keys().next().cloned())
            .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
        let before_snap = self.store.load_snapshot_at_git_ref(&repo_name, from_ref)?;
        let before_meta = snapshot_node_meta(&before_snap);

        let (after_snap, gen_fence): (Arc<VaultSnapshot>, Option<Generation>) = match to_ref {
            Some(r) => (
                Arc::new(self.store.load_snapshot_at_git_ref(&repo_name, r)?),
                None,
            ),
            None => {
                let s = self.snapshot();
                let g = s.generation;
                (s, Some(g))
            }
        };
        let after_meta = snapshot_node_meta(&after_snap);
        let report = run_diff(
            &before_snap.graph,
            &before_meta,
            &after_snap.graph,
            &after_meta,
            limit,
        );
        if let Some(g) = gen_fence
            && self.snapshot.load().generation != g
        {
            return Err(AppError::SnapshotStale);
        }
        Ok(json!({
            "diff_graphs": report,
            "from_ref": from_ref,
            "to_ref": to_ref.unwrap_or("WORKING_TREE"),
            "generation": gen_fence.map(|g| g.0),
        }))
    }

    /// `tb_record_decision`: persist a `D07`/`D11` review decision (Negative Memory) and
    /// invalidate cached orient hints so dismissed questions disappear immediately.
    pub fn record_decision(
        &self,
        id: &str,
        target_kind: &str,
        decision: &str,
        rationale: &str,
        principal: Option<&str>,
    ) -> Result<Value, AppError> {
        self.record_decision_full(id, target_kind, decision, rationale, principal, None, None)
    }

    /// `tb_record_decision` carrying an optional content-bound `evidence_fingerprint` (`R12`/`AE12`).
    pub fn record_decision_with_evidence(
        &self,
        id: &str,
        target_kind: &str,
        decision: &str,
        rationale: &str,
        principal: Option<&str>,
        evidence_fingerprint: Option<&str>,
    ) -> Result<Value, AppError> {
        self.record_decision_full(
            id,
            target_kind,
            decision,
            rationale,
            principal,
            evidence_fingerprint,
            None,
        )
    }

    /// Full `tb_record_decision` supporting `accept | dismiss | defer | keep_separate`,
    /// optional `evidence_fingerprint`, and optional `wording_revision: Option<u32>` (`R12`).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors all explicit D11/R12 review decision fields cleanly"
    )]
    pub fn record_decision_full(
        &self,
        id: &str,
        target_kind: &str,
        decision: &str,
        rationale: &str,
        principal: Option<&str>,
        evidence_fingerprint: Option<&str>,
        wording_revision: Option<u32>,
    ) -> Result<Value, AppError> {
        let id = id.trim();
        if id.is_empty() || id.len() > 128 {
            return Err(AppError::InvalidArguments(
                "decision 'id' must be 1..=128 characters".into(),
            ));
        }
        // Fail closed on empty/non-hex `evidence_fingerprint` and normalize hex to lowercase (B3/Rule #29).
        let evidence_fp = match evidence_fingerprint {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.len() != 16 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(AppError::InvalidArguments(format!(
                        "decision 'evidence_fingerprint' must be a 16-hex digest (got '{raw}')"
                    )));
                }
                Some(trimmed.to_ascii_lowercase())
            }
        };
        let target_kind = match target_kind.trim().to_ascii_lowercase().as_str() {
            "question" => "question",
            "conflict" => "conflict",
            other => {
                return Err(AppError::InvalidArguments(format!(
                    "invalid target_kind '{other}': expected 'question' or 'conflict'"
                )));
            }
        };
        let decision = match decision.trim().to_ascii_lowercase().as_str() {
            "accept" => "accept",
            "dismiss" => "dismiss",
            "defer" => "defer",
            "keep_separate" => "keep_separate",
            other => {
                return Err(AppError::InvalidArguments(format!(
                    "invalid decision '{other}': expected 'accept', 'dismiss', 'defer', or 'keep_separate'"
                )));
            }
        };
        let unix_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let rec = ReviewDecision {
            id: id.to_owned(),
            target_kind: target_kind.to_owned(),
            decision: decision.to_owned(),
            rationale: rationale.trim().to_owned(),
            decided_at: format!("unix:{unix_secs}"),
            principal: principal.map(str::to_owned),
            evidence_fingerprint: evidence_fp,
            wording_revision,
        };
        let saved = self.store.record_review_decision(rec)?;
        if let Ok(mut guard) = self.orient_cache.lock() {
            *guard = None;
        }
        Ok(json!({ "record_decision": saved }))
    }

    /// `tb_list_decisions`: list persisted `D07`/`D11` review decisions (latest per id).
    pub fn list_decisions(&self, target_kind: Option<&str>) -> Result<Value, AppError> {
        let all = self.store.load_review_decisions()?;
        let mut latest: BTreeMap<(String, String), ReviewDecision> = BTreeMap::new();
        for d in all {
            if let Some(tk) = target_kind
                && !d.target_kind.eq_ignore_ascii_case(tk)
            {
                continue;
            }
            latest.insert((d.target_kind.clone(), d.id.clone()), d);
        }
        let items: Vec<ReviewDecision> = latest.into_values().collect();
        Ok(json!({
            "list_decisions": {
                "count": items.len(),
                "decisions": items,
            }
        }))
    }

    /// Refresh the snapshot synchronously after a committed mutation.
    ///
    /// Returns `Some(fresh)` only when the workspace store actually reloaded and swapped a
    /// new snapshot; returns `None` when reload is unsupported or fails (`KTD9` honesty).
    fn refresh_after_mutation(&self) -> Option<Arc<VaultSnapshot>> {
        self.reload_full_serialized().ok().flatten()
    }

    /// Incrementally refresh the snapshot synchronously after a bounded single-/two-file mutation.
    ///
    /// Delegates to [`WorkspaceStore::reload_snapshot_incremental`] under `self.refresh_lock` so
    /// untouched notes, schema registries, and posting blocks are shared via `Arc` without racing
    /// concurrent mutations or watcher reloads (Rule #2/#14/#22/#45).
    fn refresh_after_mutation_for(&self, changed: &[Locator]) -> Option<Arc<VaultSnapshot>> {
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = self.snapshot();
        let next_gen = prev.generation.next();
        if let Ok(Some(fresh)) = self
            .store
            .reload_snapshot_incremental(&prev, changed, next_gen)
        {
            let arc = Arc::new(fresh);
            self.swap_snapshot_arc(Arc::clone(&arc));
            return Some(arc);
        }
        None
    }

    /// `tb_create_file`
    pub fn create_file(
        &self,
        locator: &Locator,
        content: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        self.create_file_scoped(locator, content, request_id, None)
    }

    /// `tb_create_file` with optional Rule #18 `scope_repo` confinement for `post_write_diagnostics`.
    pub fn create_file_scoped(
        &self,
        locator: &Locator,
        content: &str,
        request_id: Option<&str>,
        scope_repo: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: create {}", locator.path);
        let run = || {
            let receipt = self.store.create_file(locator, content, &commit_msg)?;
            let mut payload = json!({ "create_file": receipt });
            attach_post_write_diagnostics(
                &mut payload,
                self.refresh_after_mutation_for(std::slice::from_ref(locator)),
                locator,
                scope_repo,
            );
            Ok(payload)
        };
        if let Some(req_id) = request_id {
            let args = json!({ "repo": locator.repo, "path": locator.path, "content": content });
            let pre = json!({});
            return self.execute_with_outcomes(
                req_id,
                "create_file",
                &locator.repo,
                &args,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    /// `tb_write_file`
    pub fn write_file(
        &self,
        locator: &Locator,
        expected_hash: &str,
        content: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        self.write_file_scoped(locator, expected_hash, content, request_id, None)
    }

    /// `tb_write_file` with optional Rule #18 `scope_repo` confinement for `post_write_diagnostics`.
    pub fn write_file_scoped(
        &self,
        locator: &Locator,
        expected_hash: &str,
        content: &str,
        request_id: Option<&str>,
        scope_repo: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: write {}", locator.path);
        let run = || {
            let receipt =
                self.store
                    .write_file_cas(locator, expected_hash, content, &commit_msg)?;
            let mut payload = json!({ "write_file": receipt });
            attach_post_write_diagnostics(
                &mut payload,
                self.refresh_after_mutation_for(std::slice::from_ref(locator)),
                locator,
                scope_repo,
            );
            Ok(payload)
        };
        if let Some(req_id) = request_id {
            let args = json!({ "repo": locator.repo, "path": locator.path, "content": content });
            let pre = json!({ "expected_hash": expected_hash });
            return self.execute_with_outcomes(
                req_id,
                "write_file",
                &locator.repo,
                &args,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    /// `tb_edit_file`
    pub fn edit_file(
        &self,
        locator: &Locator,
        expected_hash: &str,
        old_str: &str,
        new_str: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        self.edit_file_scoped(locator, expected_hash, old_str, new_str, request_id, None)
    }

    /// `tb_edit_file` with optional Rule #18 `scope_repo` confinement for `post_write_diagnostics`.
    pub fn edit_file_scoped(
        &self,
        locator: &Locator,
        expected_hash: &str,
        old_str: &str,
        new_str: &str,
        request_id: Option<&str>,
        scope_repo: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: edit {}", locator.path);
        let run = || {
            let receipt =
                self.store
                    .edit_file_cas(locator, expected_hash, old_str, new_str, &commit_msg)?;
            let mut payload = json!({ "edit_file": receipt });
            attach_post_write_diagnostics(
                &mut payload,
                self.refresh_after_mutation_for(std::slice::from_ref(locator)),
                locator,
                scope_repo,
            );
            Ok(payload)
        };
        if let Some(req_id) = request_id {
            let args = json!({
                "repo": locator.repo,
                "path": locator.path,
                "old_str": old_str,
                "new_str": new_str,
            });
            let pre = json!({ "expected_hash": expected_hash });
            return self.execute_with_outcomes(
                req_id,
                "edit_file",
                &locator.repo,
                &args,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    /// `tb_delete_file`
    pub fn delete_file(
        &self,
        locator: &Locator,
        expected_hash: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: delete {}", locator.path);
        let run = || {
            let commit = self
                .store
                .delete_file_cas(locator, expected_hash, &commit_msg)?;
            self.refresh_after_mutation_for(std::slice::from_ref(locator));
            Ok(json!({
                "delete_file": {
                    "repo": locator.repo,
                    "path": locator.path,
                    "deleted": true,
                    "commit": commit,
                }
            }))
        };
        if let Some(req_id) = request_id {
            let args = json!({ "repo": locator.repo, "path": locator.path });
            let pre = json!({ "expected_hash": expected_hash });
            return self.execute_with_outcomes(
                req_id,
                "delete_file",
                &locator.repo,
                &args,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    /// `tb_rename`
    pub fn rename_file(
        &self,
        from: &Locator,
        to: &Locator,
        expected_hash: &str,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let commit_msg = format!("2brain: rename {} -> {}", from.path, to.path);
        let run = || {
            let receipt = self
                .store
                .rename_file_cas(from, to, expected_hash, &commit_msg)?;
            self.refresh_after_mutation_for(&[from.clone(), to.clone()]);
            Ok(json!({ "rename": receipt }))
        };
        if let Some(req_id) = request_id {
            let args = json!({
                "repo": from.repo,
                "path": from.path,
                "new_path": to.path,
            });
            let pre = json!({ "expected_hash": expected_hash });
            return self.execute_with_outcomes(req_id, "rename", &from.repo, &args, &pre, run);
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }

    fn execute_with_outcomes<F>(
        &self,
        request_id: &str,
        verb: &str,
        workspace: &str,
        arguments: &Value,
        preconditions: &Value,
        action: F,
    ) -> Result<IdempotentOutcome, AppError>
    where
        F: FnOnce() -> Result<Value, AppError>,
    {
        match self
            .outcomes
            .begin_mutation(request_id, verb, workspace, arguments, preconditions)?
        {
            OutcomeBegin::Disabled => {
                let payload = action()?;
                Ok(IdempotentOutcome {
                    payload,
                    outcome_state: None,
                    replayed: false,
                })
            }
            OutcomeBegin::Replay {
                payload,
                outcome_state,
            } => Ok(IdempotentOutcome {
                payload,
                outcome_state: Some(outcome_state),
                replayed: true,
            }),
            OutcomeBegin::Reserved(mut session) => {
                session.record_executing()?;
                match action() {
                    Ok(payload) => {
                        session.finish_committed(&payload)?;
                        Ok(IdempotentOutcome {
                            payload,
                            outcome_state: Some("committed"),
                            replayed: false,
                        })
                    }
                    Err(err) => {
                        // Only record Rejected if failure happened BEFORE disk state changed;
                        // post-effect failures leave the journal in Executing (outcome_unknown)
                        // so callers must reconcile rather than trusting a false Rejected state.
                        if !err.is_post_effect() {
                            let _ = session.finish_rejected(&err.to_string());
                        }
                        Err(err)
                    }
                }
            }
        }
    }
}

/// Uniform command dispatcher shared by in-process [`App<W>`] and remote Unix-socket `tb-ipc` clients.
pub trait AppDispatcher: Send + Sync {
    fn call_read(
        &self,
        verb: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<Value, AppError>;

    fn call_mutation(
        &self,
        verb: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<IdempotentOutcome, AppError>;

    fn local_snapshot(&self) -> Option<Arc<VaultSnapshot>> {
        None
    }
}

impl<W: WorkspaceStore + 'static> App<W> {
    fn default_repo_name(&self) -> Option<String> {
        self.snapshot().members.keys().next().cloned()
    }

    fn parse_locator_arg(
        &self,
        args: &serde_json::Map<String, Value>,
    ) -> Result<Locator, AppError> {
        let repo = args
            .get("repo")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.default_repo_name())
            .ok_or_else(|| AppError::InvalidArguments("'repo' is required".into()))?;
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::InvalidArguments("'path' is required".into()))?;
        Locator::new(repo, path).map_err(|e| AppError::InvalidArguments(e.to_string()))
    }
}

impl<W: WorkspaceStore + 'static> AppDispatcher for App<W> {
    fn local_snapshot(&self) -> Option<Arc<VaultSnapshot>> {
        Some(self.snapshot())
    }

    fn call_read(
        &self,
        verb: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<Value, AppError> {
        let opt_str = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let req_str = |k: &str| {
            opt_str(k).ok_or_else(|| AppError::InvalidArguments(format!("'{k}' is required")))
        };
        let opt_usize = |k: &str, default: usize| {
            args.get(k)
                .and_then(Value::as_u64)
                .map_or(default, |v| v as usize)
        };

        match verb {
            "overview" => Ok(self.overview(opt_str("repo"))),
            "members" => Ok(self.members()),
            "resolve_member" => Ok(self.resolve_member(req_str("path")?)),
            "top_level_dirs" => Ok(self.top_level_dirs(opt_str("repo"))),
            "files" => Ok(self.files(
                opt_str("repo"),
                opt_str("prefix"),
                opt_usize("limit", 50).clamp(1, 500),
                opt_usize("offset", 0),
            )),
            "content" => {
                let loc = self.parse_locator_arg(args)?;
                let req = ContentQuery {
                    locator: loc,
                    offset_chars: opt_usize("offset_chars", 0),
                    max_chars: args
                        .get("max_chars")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize),
                    expected_sha256: args
                        .get("expected")
                        .and_then(Value::as_object)
                        .and_then(|o| o.get("sha256"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                };
                Ok(self.content(&req)?.payload)
            }
            "frontmatter" => self.frontmatter(&self.parse_locator_arg(args)?),
            "anchors" => self.anchors(&self.parse_locator_arg(args)?),
            "block_ids" => self.block_ids(&self.parse_locator_arg(args)?),
            "semantic_tokens" => self.semantic_tokens(&self.parse_locator_arg(args)?),
            "types" => Ok(self.types(opt_str("repo"))),
            "type" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                self.type_def_scoped(
                    &repo,
                    req_str("type").or_else(|_| req_str("name"))?,
                    opt_str("scope_repo"),
                )
            }
            "type_tree" => Ok(self.type_tree_scoped(opt_str("repo"), opt_str("scope_repo"))),
            "subtypes" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                self.subtypes_scoped(
                    &repo,
                    req_str("type").or_else(|_| req_str("name"))?,
                    opt_str("scope_repo"),
                )
            }
            "typed" | "instances" => Ok(self.instances(
                opt_str("repo"),
                opt_usize("limit", 50).clamp(1, 500),
                opt_usize("offset", 0),
            )),
            "instances_of" => Ok(self.instances_of_scoped(
                opt_str("repo"),
                req_str("type").or_else(|_| req_str("name"))?,
                args.get("include_subtypes")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                opt_usize("limit", 50).clamp(1, 500),
                opt_usize("offset", 0),
                opt_str("scope_repo"),
            )),
            "candidates" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                self.candidates_scoped(
                    &repo,
                    req_str("type").or_else(|_| req_str("name"))?,
                    opt_usize("limit", 50).clamp(1, 500),
                    opt_usize("offset", 0),
                    opt_str("scope_repo"),
                )
            }
            "validate_value" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                let val = args
                    .get("value")
                    .ok_or_else(|| AppError::InvalidArguments("'value' is required".into()))?;
                self.validate_value_scoped(
                    &repo,
                    req_str("type")?,
                    req_str("field")?,
                    val,
                    opt_str("scope_repo"),
                )
            }
            "diagnostics" => {
                let severity = match args.get("severity") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.as_str()),
                    Some(_) => {
                        return Err(AppError::InvalidArguments(
                            "'severity' must be a string (error|warning|drift|info)".into(),
                        ));
                    }
                };
                self.diagnostics_filtered(
                    opt_str("repo"),
                    opt_str("path"),
                    severity,
                    opt_usize("limit", 50).clamp(1, 500),
                    opt_usize("offset", 0),
                )
            }
            "search" => self.search_with_options(
                req_str("query")?,
                opt_str("repo"),
                args.get("exact").and_then(Value::as_bool).unwrap_or(false),
                args.get("min_should_match")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize),
                opt_str("as_of"),
                args.get("ignore_freshness")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                opt_usize("limit", 20).clamp(1, 200),
                opt_usize("offset", 0),
            ),
            "grep" => Ok(self.grep(
                req_str("pattern").or_else(|_| req_str("query"))?,
                opt_str("repo"),
                args.get("case_sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                opt_usize("limit", 20).clamp(1, 200),
                opt_usize("offset", 0),
            )),
            "references" => {
                self.references_scoped(&self.parse_locator_arg(args)?, opt_str("scope_repo"))
            }
            "follow" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                Ok(self.follow_scoped(&repo, req_str("target")?, opt_str("scope_repo")))
            }
            "resolved" => {
                self.resolved_scoped(&self.parse_locator_arg(args)?, opt_str("scope_repo"))
            }
            "children" => {
                self.children_scoped(&self.parse_locator_arg(args)?, opt_str("scope_repo"))
            }
            "imports" => Ok(self.imports(opt_str("repo"))),
            "hubs" => Ok(self.hubs(opt_usize("limit", 20).clamp(1, 200))),
            "graph_health" => Ok(self.graph_health(opt_str("repo"))),
            "neighborhood" => self.neighborhood_scoped(
                &self.parse_locator_arg(args)?,
                opt_usize("depth", 1).clamp(1, 4) as u8,
                opt_usize("limit", 30).clamp(1, 200),
                opt_str("scope_repo"),
            ),
            "context" => {
                let strategy = match opt_str("strategy") {
                    Some(raw) => ContextStrategy::parse(raw)?,
                    None => ContextStrategy::V2,
                };
                let parsed_criterion: Option<tb_cognition::CriterionSpec> =
                    match args.get("criterion") {
                        None | Some(Value::Null) => None,
                        Some(raw) => Some(serde_json::from_value(raw.clone()).map_err(|e| {
                            AppError::InvalidArguments(format!("invalid 'criterion' object: {e}"))
                        })?),
                    };
                self.context_with_options(ContextOptions {
                    query: req_str("query")?,
                    repo: opt_str("repo"),
                    max_notes: opt_usize("max_notes", 5),
                    max_chars_per_note: opt_usize("max_chars_per_note", 1200),
                    max_tokens: args
                        .get("max_tokens")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize),
                    if_none_match: opt_str("if_none_match"),
                    strategy,
                    criterion: parsed_criterion.as_ref(),
                    as_of: opt_str("as_of"),
                })
            }
            "mutation_outcome" => self.mutation_outcome(req_str("request_id")?),
            "orient" => {
                let suppressed = string_set_arg(args, "suppressed_question_ids");
                self.orient(&suppressed)
            }
            "analyze_topology" => {
                self.analyze_topology(opt_usize("peel_top_k", 5), opt_usize("limit", 10))
            }
            "detect_gaps" => {
                let suppressed = string_set_arg(args, "suppressed_question_ids");
                let include_mentions = args
                    .get("include_mentions")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mention_max_df = match args.get("mention_max_df") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MAX_DF,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments(
                            "'mention_max_df' must be an integer in 1..=1000".into(),
                        )
                    })?,
                };
                let mention_min_distance = match args.get("mention_min_distance") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MIN_GRAPH_DISTANCE,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments(
                            "'mention_min_distance' must be an integer in 1..=10".into(),
                        )
                    })?,
                };
                self.detect_gaps_with_options(
                    &suppressed,
                    opt_usize("limit", 15),
                    include_mentions,
                    mention_max_df,
                    mention_min_distance,
                )
            }
            "audit_bias" => {
                let response_text = req_str("response_text")?;
                let default_repo = self.default_repo_name().unwrap_or_default();
                let mut locs = Vec::new();
                if let Some(arr) = args.get("sources").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(obj) = item.as_object()
                            && let Some(path) = obj.get("path").and_then(Value::as_str)
                        {
                            let repo = obj
                                .get("repo")
                                .and_then(Value::as_str)
                                .unwrap_or(&default_repo);
                            if let Ok(loc) = Locator::new(repo, path) {
                                locs.push(loc);
                            }
                        }
                    }
                }
                self.audit_bias(&locs, response_text)
            }
            "audit_contradictions" => {
                self.audit_contradictions(opt_str("as_of"), opt_usize("limit", 50))
            }
            "fragility_report" => self.fragility_report(opt_usize("limit", 20)),
            "blast_radius" => {
                let loc = self.parse_locator_arg(args)?;
                let max_hops = opt_usize("max_hops", 3);
                let limit = opt_usize("limit", 50);
                let scope_repo = opt_str("scope_repo");
                self.blast_radius(&loc, max_hops, scope_repo, limit)
            }
            "health_grade" => self.health_grade(opt_str("repo")),
            "surprising_connections" => {
                self.surprising_connections(opt_str("repo"), opt_usize("limit", 20).clamp(1, 200))
            }
            "doctor" => {
                let only = match args.get("only") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::String(s)) => {
                        let t = s.trim();
                        if t.is_empty() {
                            return Err(AppError::InvalidArguments(
                                "'only' must not be empty or whitespace".into(),
                            ));
                        }
                        vec![t.to_owned()]
                    }
                    Some(Value::Array(arr)) => {
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return Err(AppError::InvalidArguments(
                                    "'only' entries must be strings".into(),
                                ));
                            };
                            let t = s.trim();
                            if t.is_empty() {
                                return Err(AppError::InvalidArguments(
                                    "'only' must not contain empty entries".into(),
                                ));
                            }
                            out.push(t.to_owned());
                        }
                        out
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments(
                            "'only' must be a string or array of strings".into(),
                        ));
                    }
                };
                let repo_filter = opt_str("repo");
                let has_explicit_tasks = args.contains_key("governance_tasks")
                    || args.contains_key("governance_task_error");
                let (governance_tasks, governance_task_error, governance_tasks_unavailable) =
                    if has_explicit_tasks {
                        let tasks: Vec<tb_cognition::GovernanceTaskItem> =
                            match args.get("governance_tasks") {
                                None | Some(Value::Null) => Vec::new(),
                                Some(raw) => serde_json::from_value(raw.clone()).map_err(|e| {
                                    AppError::InvalidArguments(format!(
                                        "invalid 'governance_tasks': {e}"
                                    ))
                                })?,
                            };
                        let err = opt_str("governance_task_error").map(str::to_owned);
                        (tasks, err, false)
                    } else if let Some(ref ts) = self.task_store {
                        match ts.list_tasks() {
                            Ok(tasks) => {
                                (filter_governance_tasks(&tasks, repo_filter), None, false)
                            }
                            Err(err) => (Vec::new(), Some(err.to_string()), false),
                        }
                    } else {
                        let unavail = args
                            .get("governance_tasks_unavailable")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        (Vec::new(), None, unavail)
                    };
                self.doctor(DoctorOptions {
                    repo_filter: repo_filter.map(str::to_owned),
                    only,
                    strict: args.get("strict").and_then(Value::as_bool).unwrap_or(false),
                    limit: opt_usize("limit", 50).clamp(1, 500),
                    include_git_renames: args
                        .get("include_git_renames")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    governance_tasks,
                    governance_task_error,
                    governance_tasks_unavailable,
                })
            }
            "task_next_step" => {
                let pkt_val = args.get("packet").ok_or_else(|| {
                    AppError::InvalidArguments("'packet' object is required".into())
                })?;
                let pkt: tb_contracts::TaskPacket = serde_json::from_value(pkt_val.clone())
                    .map_err(|e| AppError::InvalidArguments(format!("invalid 'packet': {e}")))?;
                pkt.validate()
                    .map_err(|e| AppError::InvalidArguments(e.to_string()))?;
                let candidates: Vec<tb_cognition::CandidateRoute> = match args.get("candidates") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(raw) => serde_json::from_value(raw.clone()).map_err(|e| {
                        AppError::InvalidArguments(format!("invalid 'candidates': {e}"))
                    })?,
                };
                let opts = TaskNextStepOptions {
                    source_generation: args.get("source_generation").and_then(Value::as_u64),
                    policy_digest: opt_str("policy_digest").unwrap_or("policy-local"),
                    cancelled: args
                        .get("cancelled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                evaluate_task_next_step(&self.snapshot(), &pkt, &candidates, opts)
            }
            "diff_graphs" => self.diff_graphs(
                req_str("from_ref")?,
                opt_str("to_ref"),
                opt_str("repo"),
                opt_usize("limit", 20),
            ),
            "list_decisions" => self.list_decisions(opt_str("target_kind")),
            "record_decision" => {
                let wording_revision = match args.get("wording_revision") {
                    None | Some(Value::Null) => None,
                    Some(v) => {
                        let Some(n) = v.as_u64() else {
                            return Err(AppError::InvalidArguments(
                                "'wording_revision' must be a non-negative u32 integer".into(),
                            ));
                        };
                        let rev = u32::try_from(n).map_err(|_| {
                            AppError::InvalidArguments(format!(
                                "'wording_revision' out of u32 range: {n}"
                            ))
                        })?;
                        Some(rev)
                    }
                };
                self.record_decision_full(
                    req_str("target_id").or_else(|_| req_str("id"))?,
                    req_str("target_kind")?,
                    req_str("decision")?,
                    opt_str("rationale").unwrap_or(""),
                    opt_str("principal"),
                    opt_str("evidence_fingerprint"),
                    wording_revision,
                )
            }
            "preview_mutation" => self.preview_mutation(args),
            "reconcile" => {
                let loc = self.parse_locator_arg(args)?;
                self.reconcile(&loc, opt_str("expected_hash"), opt_str("request_id"))
            }
            "rollback_preview" => self.rollback_preview(
                opt_str("repo"),
                opt_str("commit").unwrap_or("HEAD"),
                opt_usize("limit", 50),
            ),
            "watch" => {
                let since = args.get("since_generation").and_then(Value::as_u64);
                let timeout_ms = args
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(5_000);
                self.watch(since, timeout_ms)
            }
            "wakeup" => {
                let max_tokens = opt_usize("max_tokens", 500).clamp(128, 4_000);
                self.wakeup_scoped(max_tokens, opt_str("repo"))
            }
            "record_feedback" => {
                let query = req_str("query")?;
                let selected = self.parse_locator_arg(args)?;
                let mut skipped = Vec::new();
                if let Some(arr) = args.get("skipped_above").and_then(Value::as_array) {
                    for item in arr.iter().take(16) {
                        if let Some(obj) = item.as_object()
                            && let Some(p) = obj.get("path").and_then(Value::as_str)
                        {
                            // Rule #18: default omitted repo strictly to `selected.repo`, NEVER `default_repo_name()`.
                            let r = obj
                                .get("repo")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(&selected.repo);
                            if let Ok(loc) = Locator::new(r, p) {
                                skipped.push(loc);
                            }
                        } else if let Some(s) = item.as_str() {
                            let (r, p) = s.split_once("::").unwrap_or((&selected.repo, s));
                            if let Ok(loc) = Locator::new(r, p) {
                                skipped.push(loc);
                            }
                        }
                    }
                }
                self.record_feedback(query, &selected, &skipped)
            }
            "daemon_info" => {
                let snap = self.snapshot();
                let workspace_root = self
                    .store
                    .workspace_root()
                    .map(|p| p.to_string_lossy().into_owned());
                Ok(json!({
                    "daemon_info": {
                        "version": env!("CARGO_PKG_VERSION"),
                        "ipc_protocol": CLI_IPC_PROTOCOL_VERSION,
                        "workspace_root": workspace_root,
                        "generation": snap.generation.0,
                    }
                }))
            }
            "unlinked_mentions" => {
                let repo = match args.get("repo") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
                    Some(Value::String(_)) => {
                        return Err(AppError::InvalidArguments(
                            "'repo' must not be empty".into(),
                        ));
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments("'repo' must be a string".into()));
                    }
                };
                if let Some(r) = repo
                    && !self.snapshot().members.contains_key(r)
                {
                    return Err(AppError::InvalidArguments(format!("unknown repo '{r}'")));
                }
                let max_df = match args.get("max_df") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MAX_DF,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments("'max_df' must be an integer >= 1".into())
                    })?,
                };
                let min_distance = match args.get("min_distance") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MIN_GRAPH_DISTANCE,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments("'min_distance' must be an integer >= 1".into())
                    })?,
                };
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 20,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments("'limit' must be an integer >= 1".into())
                    })?,
                };
                if limit == 0 {
                    return Err(AppError::InvalidArguments("'limit' must be >= 1".into()));
                }
                let exclude_prefixes = match args.get("exclude_prefixes") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MENTION_EXCLUDE_PREFIXES
                        .iter()
                        .filter_map(|p| tb_cognition::normalize_mention_exclude_prefix(p))
                        .collect(),
                    Some(Value::Array(arr)) => {
                        let mut out = Vec::with_capacity(arr.len());
                        let mut seen = BTreeSet::new();
                        for item in arr {
                            let Some(raw) = item.as_str() else {
                                return Err(AppError::InvalidArguments(
                                    "'exclude_prefixes' entries must be strings".into(),
                                ));
                            };
                            let Some(norm) = tb_cognition::normalize_mention_exclude_prefix(raw)
                            else {
                                return Err(AppError::InvalidArguments(format!(
                                    "invalid exclude prefix '{raw}': must contain at least one path segment"
                                )));
                            };
                            if seen.insert(norm.clone()) {
                                out.push(norm);
                            }
                        }
                        out
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments(
                            "'exclude_prefixes' must be an array of strings".into(),
                        ));
                    }
                };
                let cfg = tb_cognition::UnlinkedMentionConfig {
                    repo_filter: repo.map(str::to_owned),
                    max_df,
                    min_graph_distance: min_distance,
                    limit: limit.clamp(1, 500),
                    exclude_prefixes,
                };
                self.detect_unlinked_mentions(&cfg, &HashSet::new())
            }
            "cli_analyze" => self.cli_analyze(opt_usize("peel_top_k", 5), opt_usize("limit", 5)),
            "find_duplicates" => {
                let repo = match args.get("repo") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
                    Some(Value::String(_)) => {
                        return Err(AppError::InvalidArguments(
                            "'repo' must not be empty".into(),
                        ));
                    }
                    Some(_) => {
                        return Err(AppError::InvalidArguments("'repo' must be a string".into()));
                    }
                };
                let min_jaccard = match args.get("min_jaccard") {
                    None | Some(Value::Null) => tb_cognition::DEFAULT_MIN_DUPLICATE_JACCARD,
                    Some(v) => v.as_f64().ok_or_else(|| {
                        AppError::InvalidArguments(
                            "'min_jaccard' must be a finite number in [0.05, 1.0]".into(),
                        )
                    })?,
                };
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 50,
                    Some(v) => v.as_u64().map(|n| n as usize).ok_or_else(|| {
                        AppError::InvalidArguments(format!(
                            "'limit' must be an integer in 1..={}",
                            tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT
                        ))
                    })?,
                };
                let (report, gen_before) = self.find_duplicates(repo, min_jaccard, limit)?;
                Ok(json!({
                    "duplicates": report,
                    "generation": gen_before.0,
                }))
            }
            other => Err(AppError::InvalidArguments(format!(
                "unknown read verb '{other}'"
            ))),
        }
    }

    fn call_mutation(
        &self,
        verb: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<IdempotentOutcome, AppError> {
        let opt_str = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let req_str = |k: &str| {
            opt_str(k).ok_or_else(|| AppError::InvalidArguments(format!("'{k}' is required")))
        };
        let request_id = opt_str("request_id");

        match verb {
            "create_file" => {
                let loc = self.parse_locator_arg(args)?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'content' is required".into()))?;
                self.create_file_scoped(&loc, content, request_id, opt_str("scope_repo"))
            }
            "write_file" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'content' is required".into()))?;
                self.write_file_scoped(
                    &loc,
                    expected_hash,
                    content,
                    request_id,
                    opt_str("scope_repo"),
                )
            }
            "edit_file" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let old_str = args
                    .get("old_str")
                    .or_else(|| args.get("old_string"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'old_str' is required".into()))?;
                let new_str = args
                    .get("new_str")
                    .or_else(|| args.get("new_string"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'new_str' is required".into()))?;
                self.edit_file_scoped(
                    &loc,
                    expected_hash,
                    old_str,
                    new_str,
                    request_id,
                    opt_str("scope_repo"),
                )
            }
            "delete_file" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                self.delete_file(&loc, expected_hash, request_id)
            }
            "rename" => {
                let from = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let new_path = req_str("new_path").or_else(|_| req_str("to"))?;
                let to = Locator::new(&from.repo, new_path)
                    .map_err(|e| AppError::InvalidArguments(e.to_string()))?;
                self.rename_file(&from, &to, expected_hash, request_id)
            }
            "assign_block_id" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let block_id = req_str("block_id")?;
                let target = if let Some(ln) = args.get("line").and_then(Value::as_u64) {
                    BlockTarget::Line(ln as usize)
                } else if let Some(m) = opt_str("match_text") {
                    BlockTarget::MatchText(m)
                } else if let Some(h) = opt_str("heading") {
                    BlockTarget::Heading(h)
                } else {
                    BlockTarget::LastLine
                };
                self.assign_block_id(&loc, expected_hash, block_id, target, request_id)
            }
            "rename_block_id" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let old_id = req_str("old_id")?;
                let new_id = req_str("new_id")?;
                self.rename_block_id(&loc, expected_hash, old_id, new_id, request_id)
            }
            "rename_type" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                let old_name = req_str("old_name")?;
                let new_name = req_str("new_name")?;
                self.rename_type(&repo, old_name, new_name, request_id)
            }
            "inline" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let target = req_str("target")?;
                self.inline_note(&loc, expected_hash, target, request_id)
            }
            "promote" => {
                let loc = self.parse_locator_arg(args)?;
                let expected_hash = req_str("expected_hash")?;
                let new_path = req_str("new_path")?;
                let source = if let Some(b) = opt_str("block_id") {
                    PromoteSource::BlockId(b)
                } else if let Some(h) = opt_str("heading") {
                    PromoteSource::Heading(h)
                } else {
                    return Err(AppError::InvalidArguments(
                        "promote requires either 'block_id' or 'heading'".into(),
                    ));
                };
                self.promote_block(
                    &loc,
                    expected_hash,
                    source,
                    new_path,
                    opt_str("new_type"),
                    request_id,
                )
            }
            "batch" => {
                let ops = args
                    .get("operations")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        AppError::InvalidArguments("'operations' array is required".into())
                    })?;
                let scope_to_op_repo = args
                    .get("scope_to_op_repo")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.batch_mutations_scoped(ops, request_id, scope_to_op_repo)
            }
            "add_dep" | "remove_dep" => {
                let repo = opt_str("repo")
                    .map(str::to_owned)
                    .or_else(|| self.default_repo_name())
                    .ok_or_else(|| AppError::NotFound("no workspace member".into()))?;
                let dep = req_str("dep").or_else(|_| req_str("name"))?;
                self.mutate_dep(&repo, dep, verb == "add_dep", request_id)
            }
            "add_workspace_member" => {
                let name = validate_slug("name", req_str("name")?)?;
                let path = req_str("path")?.to_owned();
                let role = validate_member_role(opt_str("role").unwrap_or("own"))?;
                self.mutate_workspace_member(
                    WorkspaceMemberAction::Add { name, path, role },
                    request_id,
                )
            }
            "remove_workspace_member" => {
                let name = validate_slug("name", req_str("name")?)?;
                self.mutate_workspace_member(WorkspaceMemberAction::Remove { name }, request_id)
            }
            "set_workspace_member_role" => {
                let name = validate_slug("name", req_str("name")?)?;
                let role = validate_member_role(req_str("role")?)?;
                self.mutate_workspace_member(
                    WorkspaceMemberAction::SetRole { name, role },
                    request_id,
                )
            }
            "ingest" => self.ingest_payload(args, request_id),
            "run_procedure" => {
                let spec_val = args.get("spec").ok_or_else(|| {
                    AppError::InvalidArguments("'spec' object is required".into())
                })?;
                let spec: ProcedureSpec =
                    serde_json::from_value(spec_val.clone()).map_err(|e| {
                        AppError::InvalidArguments(format!("invalid procedure spec: {e}"))
                    })?;
                let grant_strings: Vec<String> = args
                    .get("held_grants")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let grant_refs: Vec<&str> = grant_strings.iter().map(String::as_str).collect();
                let receipt =
                    self.run_procedure_scoped(&spec, &grant_refs, opt_str("scope_repo"))?;
                Ok(IdempotentOutcome {
                    payload: json!({ "run_receipt": receipt }),
                    outcome_state: Some(if receipt.dry_run {
                        "preview"
                    } else if receipt.operation_outcome == "committed" {
                        "committed"
                    } else if receipt.operation_outcome == "unknown" {
                        "unknown"
                    } else {
                        "failed"
                    }),
                    replayed: false,
                })
            }
            other => Err(AppError::Unsupported(format!(
                "unknown mutation verb '{other}'"
            ))),
        }
    }
}

const MAX_MCP_INGEST_BYTES: usize = 2 * 1024 * 1024; // 2 MiB inline MCP payload cap
const MAX_DURABLE_RESPONSE_BYTES: usize = 48 * 1024; // Stays safely under 64 KiB journal frame cap
/// Maximum number of per-file diagnostics attached to a self-verifying mutation receipt
/// (`post_write_diagnostics`), keeping serialized payloads well below ADR-0009's 64 KiB frame cap.
pub const MAX_POST_WRITE_DIAGNOSTICS: usize = 20;
const MAX_POST_WRITE_DIAG_MESSAGE_CHARS: usize = 256;

fn truncate_diag_message(msg: &str) -> String {
    if msg.chars().count() <= MAX_POST_WRITE_DIAG_MESSAGE_CHARS {
        return msg.to_owned();
    }
    let keep = MAX_POST_WRITE_DIAG_MESSAGE_CHARS.saturating_sub(3);
    let mut out: String = msg.chars().take(keep).collect();
    out.push_str("...");
    out
}

/// Collect bounded, deterministic post-write diagnostics for a single mutated note directly
/// from an already-reloaded in-memory [`VaultSnapshot`] (zero extra disk scans).
///
/// Combines schema/frontmatter/UTF-8 diagnostics from `snap.diagnostics` with in-memory
/// wikilink resolution (`unresolved-link`, `ambiguous-link`), enforces Rule #18 `scope_repo`
/// isolation (never probing out-of-scope `::repo` targets), sorts `Severity::Error` ahead of
/// warnings/drift (Rule #36), truncates messages on UTF-8 char boundaries to `<= 256` chars,
/// and caps the returned vector at [`MAX_POST_WRITE_DIAGNOSTICS`] (`20`).
#[must_use]
pub fn collect_post_write_diagnostics(
    snap: &VaultSnapshot,
    locator: &Locator,
    scope_repo: Option<&str>,
) -> (Vec<Diagnostic>, usize, bool) {
    let mut items: Vec<Diagnostic> = snap
        .diagnostics
        .iter()
        .filter(|d| d.repo == locator.repo && d.path == locator.path)
        .cloned()
        .collect();

    if let Some(file) = snap.files.get(locator)
        && scope_repo.is_none_or(|sr| locator.repo == sr)
    {
        for wl in &file.doc.wikilinks {
            let explicit_repo = wl.repo.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if let (Some(sr), Some(target_repo)) = (scope_repo, explicit_repo)
                && target_repo != sr
            {
                // Rule #18 / Rule #28: skip probing out-of-scope repos to prevent existence oracles.
                continue;
            }
            match snap.resolve_link(&locator.repo, &wl.target, explicit_repo) {
                LinkResolution::Resolved(_) => {}
                LinkResolution::Unresolved => {
                    items.push(Diagnostic {
                        repo: locator.repo.clone(),
                        path: locator.path.clone(),
                        byte_start: wl.byte_start,
                        code: "unresolved-link".to_owned(),
                        severity: tb_schema::Severity::Warning,
                        message: format!("unresolved wikilink '{}'", wl.raw),
                    });
                }
                LinkResolution::Ambiguous(matches) => {
                    let cands: Vec<String> = matches
                        .iter()
                        .filter(|m| scope_repo.is_none_or(|sr| m.repo == sr))
                        .map(|m| format!("{}::{}", m.repo, m.path))
                        .collect();
                    items.push(Diagnostic {
                        repo: locator.repo.clone(),
                        path: locator.path.clone(),
                        byte_start: wl.byte_start,
                        code: "ambiguous-link".to_owned(),
                        severity: tb_schema::Severity::Warning,
                        message: format!(
                            "ambiguous wikilink '{}' matches {}",
                            wl.raw,
                            cands.join(", ")
                        ),
                    });
                }
            }
        }
    }

    items.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.byte_start.cmp(&b.byte_start))
            .then_with(|| a.code.cmp(&b.code))
            .then_with(|| a.message.cmp(&b.message))
    });

    let total = items.len();
    let truncated = total > MAX_POST_WRITE_DIAGNOSTICS;
    items.truncate(MAX_POST_WRITE_DIAGNOSTICS);
    for d in &mut items {
        d.message = truncate_diag_message(&d.message);
    }
    (items, total, truncated)
}

fn attach_post_write_diagnostics(
    payload: &mut Value,
    fresh: Option<Arc<VaultSnapshot>>,
    locator: &Locator,
    scope_repo: Option<&str>,
) {
    if let Some(snap) = fresh
        && let Some(obj) = payload.as_object_mut()
    {
        let (diags, total, truncated) = collect_post_write_diagnostics(&snap, locator, scope_repo);
        obj.insert("post_write_diagnostics".to_owned(), json!(diags));
        obj.insert("post_write_diagnostics_total".to_owned(), json!(total));
        obj.insert(
            "post_write_diagnostics_truncated".to_owned(),
            json!(truncated),
        );
    }
}

fn extract_note_title_for_mentions(file: &IndexedFile) -> Option<String> {
    if let Some(ref fm) = file.doc.frontmatter
        && let Some(t) = fm.get("title").and_then(FrontmatterValue::as_str)
    {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let body = file.body();
    for (s, e) in tb_syntax::extract_prose_spans(body) {
        let Some(slice) = body.get(s..e) else {
            continue;
        };
        for line in slice.lines() {
            let t = line.trim();
            if let Some(h) = t.strip_prefix("# ") {
                let trimmed = h.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

fn extract_note_aliases_for_mentions(file: &IndexedFile) -> Vec<String> {
    let Some(ref fm) = file.doc.frontmatter else {
        return Vec::new();
    };
    match fm.get("aliases") {
        Some(FrontmatterValue::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Vec::new()
            } else {
                vec![t.to_owned()]
            }
        }
        Some(FrontmatterValue::Seq(seq)) => seq
            .iter()
            .filter_map(FrontmatterValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Run the pure-domain offline unlinked-mention detector (`ADR-0011`) over a [`VaultSnapshot`].
pub fn detect_unlinked_mentions_in_snapshot(
    snap: &VaultSnapshot,
    config: &tb_cognition::UnlinkedMentionConfig,
    caller_suppressed_ids: &HashSet<String>,
    prior_decisions: &BTreeMap<String, (String, Option<String>)>,
) -> Result<tb_cognition::UnlinkedMentionReport, AppError> {
    struct OwnedMentionRow<'a> {
        locator: &'a Locator,
        title: Option<String>,
        aliases: Vec<String>,
        body: &'a str,
        digest: String,
    }
    let rows: Vec<OwnedMentionRow<'_>> = snap
        .files
        .iter()
        .map(|(loc, file)| OwnedMentionRow {
            locator: loc,
            title: extract_note_title_for_mentions(file),
            aliases: extract_note_aliases_for_mentions(file),
            body: file.body(),
            digest: file.sha256.to_hex(),
        })
        .collect();
    let borrowed: Vec<tb_cognition::MentionNote<'_>> = rows
        .iter()
        .map(|r| tb_cognition::MentionNote {
            locator: r.locator,
            title: r.title.as_deref(),
            aliases: &r.aliases,
            body: r.body,
            content_digest: &r.digest,
        })
        .collect();
    tb_cognition::detect_unlinked_mentions(
        &snap.graph,
        borrowed,
        config,
        caller_suppressed_ids,
        prior_decisions,
    )
    .map_err(AppError::InvalidArguments)
}

impl<W: WorkspaceStore> App<W> {
    /// Fail-closed inline ingest (`tb_ingest`) converting text/md/html/csv/json/jsonl payloads,
    /// enforcing schema/link/duplicate/description gates, requiring explicit CAS `expected_hash`
    /// for every refresh target, and committing atomically via `WorkspaceStore::commit_ingest_batch`.
    pub fn ingest_payload(
        &self,
        args: &serde_json::Map<String, Value>,
        request_id: Option<&str>,
    ) -> Result<IdempotentOutcome, AppError> {
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::InvalidArguments("'content' string is required".into()))?;
        if content.len() > MAX_MCP_INGEST_BYTES {
            return Err(AppError::InvalidArguments(format!(
                "ingest content exceeds max inline size ({} > {MAX_MCP_INGEST_BYTES} bytes)",
                content.len()
            )));
        }
        let format_str = args.get("format").and_then(Value::as_str).unwrap_or("md");
        let format = ingest::IngestFormat::parse_flag(format_str)
            .map_err(|e| AppError::InvalidArguments(e.to_string()))?
            .unwrap_or(ingest::IngestFormat::Markdown);
        let stem = args
            .get("stem")
            .or_else(|| args.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::InvalidArguments("'stem' (or 'title') is required".into()))?;
        let dest = args.get("dest").and_then(Value::as_str).unwrap_or("inbox");
        let initial_snap = self.snapshot();
        let target_repo = match args.get("repo").and_then(Value::as_str) {
            Some(r) => {
                let Some(meta) = initial_snap.members.get(r) else {
                    return Err(AppError::NotFound(format!("unknown repo '{r}'")));
                };
                if meta.role.eq_ignore_ascii_case("dependency") {
                    return Err(AppError::InvalidArguments(format!(
                        "policy/read_only_member: refusing to ingest into read-only dependency repo '{r}'"
                    )));
                }
                r.to_owned()
            }
            None => ingest::resolve_default_writable_repo(&initial_snap)
                .map_err(AppError::InvalidArguments)?,
        };
        let default_type = args
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let captured_date = args
            .get("date")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source_label = args
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(stem)
            .to_owned();
        let dry_run = args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let refresh = args
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_unresolved_links = args
            .get("allow_unresolved_links")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_ambiguous_links = args
            .get("allow_ambiguous_links")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let parse_opt_f64 = |key: &str| -> Result<Option<f64>, AppError> {
            match args.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => v.as_f64().map(Some).ok_or_else(|| {
                    AppError::InvalidArguments(format!("'{key}' must be a finite number"))
                }),
            }
        };
        let dedup_score_threshold = parse_opt_f64("dedup_threshold")?;
        let minhash_threshold = parse_opt_f64("minhash_threshold")?;

        let conv_opts = ingest::ConvertOptions {
            repo: target_repo.clone(),
            dest_dir: dest.to_owned(),
            default_type,
            captured_date,
            source_label,
        };
        let drafts = ingest::convert_source(stem, format, content.as_bytes(), &conv_opts)
            .map_err(|e| AppError::InvalidArguments(e.to_string()))?;

        let mut batch_locators = BTreeSet::new();
        let mut duplicate_targets = BTreeSet::new();
        for d in &drafts {
            if !batch_locators.insert(d.locator.clone()) {
                duplicate_targets.insert(d.locator.clone());
            }
        }

        let gate_opts = ingest::IngestGateOptions {
            allow_unresolved_links,
            allow_ambiguous_links,
            refresh_existing: refresh,
            dedup_score_threshold,
            minhash_threshold,
        };

        if dry_run {
            let dedup_idx = self.dedup_index_cached(&initial_snap, Some(&target_repo));
            let mut reports = Vec::with_capacity(drafts.len());
            for d in &drafts {
                let mut rep = ingest::evaluate_ingest_draft_with_dedup(
                    &initial_snap,
                    d,
                    &batch_locators,
                    &gate_opts,
                    Some(dedup_idx.as_ref()),
                );
                if duplicate_targets.contains(&d.locator) {
                    rep.admitted = false;
                    rep.errors.push(format!(
                        "batch_collision: multiple records map to target '{}'",
                        d.locator.path
                    ));
                }
                reports.push(rep);
            }
            let all_admitted = reports.iter().all(|r| r.admitted);
            return Ok(IdempotentOutcome {
                payload: json!({
                    "ingest": {
                        "ok": all_admitted,
                        "dry_run": true,
                        "repo": target_repo,
                        "written": 0,
                        "reports": reports,
                    }
                }),
                outcome_state: None,
                replayed: false,
            });
        }

        // Collect explicit caller CAS hashes before entering outcome replay so preconditions are
        // stably bound to the request digest.
        let mut expected_hashes: BTreeMap<String, String> = BTreeMap::new();
        if let Some(map) = args.get("expected_hashes").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(h) = v.as_str() {
                    expected_hashes.insert(k.clone(), h.to_owned());
                }
            }
        }
        if let Some(single_hash) = args.get("expected_hash").and_then(Value::as_str)
            && drafts.len() == 1
        {
            expected_hashes
                .entry(drafts[0].locator.path.clone())
                .or_insert_with(|| single_hash.to_owned());
        }

        let repo_for_commit = target_repo.clone();
        let durable_bound = request_id.is_some();
        // Run snapshot-dependent gating, CAS checks, and commit INSIDE `run` so outcome-registry
        // retries with the same `request_id` replay cleanly instead of failing on post-commit state.
        let run = || {
            let snap = self.snapshot();
            let dedup_idx = self.dedup_index_cached(&snap, Some(&repo_for_commit));
            let mut reports = Vec::with_capacity(drafts.len());
            for d in &drafts {
                let mut rep = ingest::evaluate_ingest_draft_with_dedup(
                    &snap,
                    d,
                    &batch_locators,
                    &gate_opts,
                    Some(dedup_idx.as_ref()),
                );
                if duplicate_targets.contains(&d.locator) {
                    rep.admitted = false;
                    rep.errors.push(format!(
                        "batch_collision: multiple records map to target '{}'",
                        d.locator.path
                    ));
                }
                reports.push(rep);
            }

            if !reports.iter().all(|r| r.admitted) {
                let summary: Vec<String> = reports
                    .iter()
                    .filter(|r| !r.admitted)
                    .map(|r| format!("{}: {}", r.locator.path, r.errors.join("; ")))
                    .collect();
                return Err(AppError::InvalidArguments(format!(
                    "ingest gate rejected batch: {}",
                    summary.join(" | ")
                )));
            }

            let mut ops = Vec::with_capacity(drafts.len());
            for (d, rep) in drafts.iter().zip(reports.iter()) {
                let expected_hash = if rep.action == ingest::IngestAction::Refresh {
                    let caller_hash = expected_hashes.get(&d.locator.path).ok_or_else(|| {
                        AppError::InvalidArguments(format!(
                            "policy/freshness: refresh target '{}' requires expected_hash (or expected_hashes[\"{}\"])",
                            d.locator.path, d.locator.path
                        ))
                    })?;
                    if let Some(existing) = snap.files.get(&d.locator)
                        && caller_hash != &existing.short_hash
                        && !caller_hash.eq_ignore_ascii_case(&existing.sha256.to_hex())
                    {
                        return Err(AppError::CasMismatch(format!(
                            "expected_hash_mismatch on '{}': expected '{}', actual '{}'",
                            d.locator.path, caller_hash, existing.short_hash
                        )));
                    }
                    Some(caller_hash.clone())
                } else {
                    None
                };
                ops.push(ingest::IngestWriteOp {
                    locator: d.locator.clone(),
                    content: d.content.clone(),
                    expected_hash,
                });
            }

            let commit_msg = format!("2brain: ingest {} note(s)", ops.len());
            let receipts = self
                .store
                .commit_ingest_batch(&repo_for_commit, &ops, &commit_msg)?;
            self.refresh_after_mutation();

            let commit_sha = receipts.first().and_then(|r| r.commit.clone());
            let full_payload = json!({
                "ingest": {
                    "ok": true,
                    "dry_run": false,
                    "repo": repo_for_commit,
                    "written": receipts.len(),
                    "receipts": receipts,
                    "reports": reports,
                }
            });
            // Keep durable outcome-registry replay responses safely under the 64 KiB journal frame limit.
            if durable_bound && serde_json::to_vec(&full_payload).is_err_and(|_| true)
                || (durable_bound
                    && serde_json::to_vec(&full_payload)
                        .is_ok_and(|b| b.len() > MAX_DURABLE_RESPONSE_BYTES))
            {
                return Ok(json!({
                    "ingest": {
                        "ok": true,
                        "dry_run": false,
                        "repo": repo_for_commit,
                        "written": ops.len(),
                        "commit": commit_sha,
                        "summary_only": true,
                    }
                }));
            }
            Ok(full_payload)
        };
        if let Some(req_id) = request_id {
            let args_val = Value::Object(args.clone());
            let pre = json!({ "expected_hashes": expected_hashes });
            return self.execute_with_outcomes(
                req_id,
                "ingest",
                &target_repo,
                &args_val,
                &pre,
                run,
            );
        }
        Ok(IdempotentOutcome {
            payload: run()?,
            outcome_state: None,
            replayed: false,
        })
    }
}

fn string_set_arg(args: &serde_json::Map<String, Value>, key: &str) -> HashSet<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Extract per-node metadata + SHA-256 revision for Difference Graph & Change-Driven Decay.
#[must_use]
pub fn snapshot_node_meta(snap: &VaultSnapshot) -> Vec<SnapshotNodeMeta> {
    snap.files
        .values()
        .map(|f| SnapshotNodeMeta {
            locator: f.locator.clone(),
            sha256: f.sha256.to_hex(),
            kind: f.declared_type.clone(),
            status: f
                .doc
                .frontmatter
                .as_ref()
                .and_then(|fm| fm.get("status"))
                .and_then(fm_as_str)
                .map(str::to_owned),
        })
        .collect()
}

/// Extract normalized `D03`/`R14` [`ClaimRecord`]s from a [`VaultSnapshot`].
#[must_use]
pub fn extract_claims(snap: &VaultSnapshot) -> Vec<ClaimRecord> {
    extract_claims_scoped(snap, None)
}

/// Extract normalized claims from `snap`, strictly confined to `repo_filter` BEFORE
/// resolving `supersedes`/`conflicts_with` and evaluating `is_claim_relevant` (Rule #18).
pub fn extract_claims_scoped(snap: &VaultSnapshot, repo_filter: Option<&str>) -> Vec<ClaimRecord> {
    let mut claims = Vec::new();
    for f in snap.files.values() {
        if let Some(allowed) = repo_filter
            && f.locator.repo != allowed
        {
            continue;
        }
        let fm = f.doc.frontmatter.as_ref();
        let kind = f.declared_type.clone().or_else(|| {
            fm.and_then(|m| m.get("kind"))
                .and_then(fm_as_str)
                .map(str::to_owned)
        });
        let status = fm
            .and_then(|m| m.get("status"))
            .and_then(fm_as_str)
            .map(str::to_owned);
        let raw_polarity = fm.and_then(|m| m.get("polarity")).and_then(fm_as_str);
        let raw_modality = fm
            .and_then(|m| m.get("modality"))
            .and_then(fm_as_str)
            .or(kind.as_deref());
        let claim_key = fm
            .and_then(|m| m.get("claim_key").or_else(|| m.get("subject")))
            .and_then(fm_as_str)
            .map(str::to_owned);
        let valid_from = fm
            .and_then(|m| {
                m.get("valid_from").and_then(fm_as_str).or_else(|| {
                    if let Some(FrontmatterValue::Map(vt)) = m.get("valid_time") {
                        vt.get("from").and_then(fm_as_str)
                    } else {
                        None
                    }
                })
            })
            .map(str::to_owned);
        let valid_to = fm
            .and_then(|m| {
                m.get("valid_to").and_then(fm_as_str).or_else(|| {
                    if let Some(FrontmatterValue::Map(vt)) = m.get("valid_time") {
                        vt.get("to").and_then(fm_as_str)
                    } else {
                        None
                    }
                })
            })
            .map(str::to_owned);
        let observed_at = fm
            .and_then(|m| {
                m.get("observed_at")
                    .or_else(|| m.get("observed_time"))
                    .or_else(|| m.get("known_time"))
            })
            .and_then(fm_as_str)
            .map(str::to_owned);
        let origin = fm
            .and_then(|m| {
                m.get("origin")
                    .or_else(|| m.get("source_origin"))
                    .or_else(|| m.get("source_family"))
                    .or_else(|| m.get("source"))
            })
            .and_then(fm_as_str)
            .map(str::to_owned);

        let mut ambiguous_references = Vec::new();
        let mut supersedes = fm
            .and_then(|m| m.get("supersedes"))
            .map(|v| {
                resolve_fm_targets(
                    snap,
                    &f.locator.repo,
                    "supersedes",
                    v,
                    &mut ambiguous_references,
                )
            })
            .unwrap_or_default();
        let mut conflicts_with = fm
            .and_then(|m| m.get("conflicts_with"))
            .map(|v| {
                resolve_fm_targets(
                    snap,
                    &f.locator.repo,
                    "conflicts_with",
                    v,
                    &mut ambiguous_references,
                )
            })
            .unwrap_or_default();
        if let Some(allowed) = repo_filter {
            supersedes.retain(|l| l.repo == allowed);
            conflicts_with.retain(|l| l.repo == allowed);
            for amb in &mut ambiguous_references {
                amb.candidates.retain(|l| l.repo == allowed);
            }
            ambiguous_references.retain(|amb| !amb.candidates.is_empty());
        }

        let relevant = is_claim_relevant(
            kind.as_deref(),
            raw_polarity.is_some(),
            valid_from.is_some() || valid_to.is_some() || observed_at.is_some(),
            !supersedes.is_empty()
                || !conflicts_with.is_empty()
                || !ambiguous_references.is_empty(),
        );
        if !relevant {
            continue;
        }

        let polarity = Polarity::parse(raw_polarity);
        let modality = Modality::parse(raw_modality);

        claims.push(ClaimRecord {
            locator: f.locator.clone(),
            sha256: f.sha256.to_hex(),
            kind,
            status,
            claim_key,
            polarity,
            modality,
            valid_from,
            valid_to,
            observed_at,
            origin,
            supersedes,
            conflicts_with,
            ambiguous_references,
            summary: f.description.clone(),
        });
    }
    claims
}

fn fm_as_str(v: &FrontmatterValue) -> Option<&str> {
    match v {
        FrontmatterValue::String(s) => Some(s.as_str()),
        _ => None,
    }
}

fn resolve_fm_targets(
    snap: &VaultSnapshot,
    default_repo: &str,
    field: &str,
    val: &FrontmatterValue,
    ambiguous_out: &mut Vec<AmbiguousClaimRef>,
) -> Vec<Locator> {
    let mut raw_strings = Vec::new();
    match val {
        FrontmatterValue::String(s) => raw_strings.push(s.as_str()),
        FrontmatterValue::Seq(items) => {
            for item in items {
                if let FrontmatterValue::String(s) = item {
                    raw_strings.push(s.as_str());
                }
            }
        }
        _ => {}
    }
    let mut out = Vec::new();
    for raw in raw_strings {
        let cleaned = raw
            .trim()
            .trim_start_matches("[[")
            .trim_end_matches("]]")
            .split('|')
            .next()
            .unwrap_or("")
            .split('#')
            .next()
            .unwrap_or("")
            .trim();
        if cleaned.is_empty() {
            continue;
        }
        let (target_repo, target_path) = if let Some((t, r)) = cleaned.split_once("::") {
            (r.trim(), t.trim())
        } else {
            (default_repo, cleaned)
        };
        if let Some(loc) = snap
            .path_index
            .get(&(target_repo.to_owned(), target_path.to_owned()))
        {
            out.push(loc.clone());
        } else if let Some(matches) = snap
            .stem_index
            .get(&(target_repo.to_owned(), target_path.to_owned()))
        {
            if matches.len() == 1 {
                out.push(matches[0].clone());
            } else if matches.len() > 1 {
                ambiguous_out.push(AmbiguousClaimRef {
                    field: field.to_owned(),
                    raw_target: cleaned.to_owned(),
                    candidates: matches.clone(),
                });
            }
        } else if let Ok(loc) = Locator::new(target_repo, target_path) {
            out.push(loc);
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Count `(broken_links, ambiguous_links, total_resolved_links)` strictly within `repo_filter`.
///
/// Uses [`VaultSnapshot::resolve_link`] directly (never relying on diagnostic presence) and
/// skips cross-repo links targeting repositories outside `repo_filter` so revoked repositories
/// can never be probed as an existence oracle (Rule #18).
#[must_use]
pub fn snapshot_link_health_counts(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> (usize, usize, usize) {
    let mut resolved = 0usize;
    let mut ambiguous = 0usize;
    let mut broken = 0usize;
    for (loc, file) in &snap.files {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        for link in &file.doc.wikilinks {
            let target_repo = link.repo.as_deref().unwrap_or(loc.repo.as_str());
            if let Some(allowed) = repo_filter
                && target_repo != allowed
            {
                // Rule #18: never probe out-of-scope or revoked repositories.
                continue;
            }
            match snap.resolve_link(&loc.repo, &link.target, link.repo.as_deref()) {
                LinkResolution::Resolved(_) => resolved = resolved.saturating_add(1),
                LinkResolution::Ambiguous(_) => ambiguous = ambiguous.saturating_add(1),
                LinkResolution::Unresolved => broken = broken.saturating_add(1),
            }
        }
    }
    (broken, ambiguous, resolved)
}

fn is_degraded_freshness_label(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "stale" | "superseded" | "deprecated" | "archived" | "rejected"
    )
}

/// Compute a transparent multi-axis [`tb_cognition::VaultHealthReport`] over `snap`,
/// strictly confined to `repo_filter` when provided.
#[must_use]
pub fn compute_snapshot_health(
    snap: &VaultSnapshot,
    repo_filter: Option<&str>,
) -> tb_cognition::VaultHealthReport {
    let (broken_links, ambiguous_links, total_resolved_links) =
        snapshot_link_health_counts(snap, repo_filter);
    let schema_errors = snap
        .diagnostics
        .iter()
        .filter(|d| {
            repo_filter.is_none_or(|allowed| d.repo == allowed)
                && d.severity == tb_schema::Severity::Error
                && !matches!(
                    d.code.as_str(),
                    "unresolved-link" | "ambiguous-link" | "unresolved-qualified-link"
                )
        })
        .count();

    let mut notes_with_freshness = 0usize;
    let mut stale_or_superseded_notes = 0usize;
    for (loc, file) in &snap.files {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        if let Some(fm) = file.doc.frontmatter.as_ref() {
            let status = search_doc::frontmatter_str(fm, &["status"]);
            let freshness = search_doc::frontmatter_str(fm, &["freshness"]);
            if status.is_some() || freshness.is_some() {
                notes_with_freshness += 1;
                if status.is_some_and(is_degraded_freshness_label)
                    || freshness.is_some_and(is_degraded_freshness_label)
                {
                    stale_or_superseded_notes += 1;
                }
            }
        }
    }

    let input = VaultHealthInput {
        broken_links,
        ambiguous_links,
        total_resolved_links,
        schema_errors,
        notes_with_freshness,
        stale_or_superseded_notes,
    };
    compute_health_grade(&snap.graph, &input, repo_filter)
}

fn file_stem(rel_path: &str) -> &str {
    let file = rel_path.rsplit('/').next().unwrap_or(rel_path);
    file.strip_suffix(".md").unwrap_or(file)
}

fn fm_map_to_json(map: &BTreeMap<String, FrontmatterValue>) -> Value {
    let mut obj = serde_json::Map::new();
    for (k, v) in map {
        obj.insert(k.clone(), fm_val_to_json(v));
    }
    Value::Object(obj)
}

fn fm_val_to_json(v: &FrontmatterValue) -> Value {
    match v {
        FrontmatterValue::Null => Value::Null,
        FrontmatterValue::Bool(b) => json!(b),
        FrontmatterValue::Int(i) => json!(i),
        FrontmatterValue::Float(f) => json!(f),
        FrontmatterValue::String(s) => json!(s),
        FrontmatterValue::Seq(items) => Value::Array(items.iter().map(fm_val_to_json).collect()),
        FrontmatterValue::Map(m) => fm_map_to_json(m),
    }
}

fn json_to_fm_value(v: &Value) -> FrontmatterValue {
    match v {
        Value::Null => FrontmatterValue::Null,
        Value::Bool(b) => FrontmatterValue::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                FrontmatterValue::Int(i)
            } else {
                FrontmatterValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => FrontmatterValue::String(s.clone()),
        Value::Array(arr) => FrontmatterValue::Seq(arr.iter().map(json_to_fm_value).collect()),
        Value::Object(obj) => {
            let mut m = BTreeMap::new();
            for (k, val) in obj {
                m.insert(k.clone(), json_to_fm_value(val));
            }
            FrontmatterValue::Map(m)
        }
    }
}

#[cfg(test)]
mod wave12_tests {
    use super::*;

    struct NoopStore;
    impl WorkspaceStore for NoopStore {
        fn read_exact(&self, _locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::NotFound("noop".into()))
        }
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("noop".into()))
        }
    }

    #[test]
    fn app_blast_radius_health_grade_and_preview_mutation_enforce_repo_scope() {
        let mut snap = VaultSnapshot::empty();
        for repo in ["own", "secret"] {
            Arc::make_mut(&mut snap.members).insert(
                repo.to_owned(),
                MemberMeta {
                    repo: repo.to_owned(),
                    root: format!("/{repo}"),
                    role: "own".into(),
                    deps: Vec::new(),
                },
            );
        }
        let own_core = Locator::new("own", "core.md").unwrap();
        let own_dep = Locator::new("own", "dep.md").unwrap();
        let rev_dep = Locator::new("secret", "leak.md").unwrap();
        for (loc, raw) in [
            (own_core.clone(), "---\nstatus: current\n---\n# Core\n"),
            // Includes a cross-repo link `[[classified::secret]]` targeting a revoked repo:
            // under `repo_filter = Some("own")`, this MUST NOT act as an existence oracle!
            (
                own_dep.clone(),
                "---\nstatus: deprecated\n---\nSee [[core]] and [[classified::secret]].\n",
            ),
            (
                rev_dep.clone(),
                "See [[core::own]] and [[broken-secret]].\n",
            ),
        ] {
            let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
            let stem = file_stem(&loc.path).to_owned();
            snap.path_index
                .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
            snap.stem_index
                .entry((loc.repo.clone(), stem))
                .or_default()
                .push(loc.clone());
            snap.files.insert(
                loc.clone(),
                Arc::new(IndexedFile {
                    locator: loc,
                    sha256: RevisionDigest::of_bytes(raw.as_bytes()),
                    short_hash: "abcd1234".into(),
                    size_bytes: raw.len(),
                    raw_text: raw.into(),
                    doc,
                    description: None,
                    declared_type: None,
                }),
            );
        }
        snap.graph = Arc::new(TypedLinkGraph::build(
            vec![own_core.clone(), own_dep.clone(), rev_dep.clone()],
            &[
                (
                    own_dep.clone(),
                    own_core.clone(),
                    tb_syntax::EdgeKind::Navigational,
                ),
                (
                    rev_dep.clone(),
                    own_core.clone(),
                    tb_syntax::EdgeKind::Navigational,
                ),
            ],
        ));

        let app = App::new(NoopStore, snap);

        // Scoped to `own`: sees only own/dep.md (fan_in=1), 0 broken links (revoked cross-repo target
        // `classified::secret` is NOT probed as an existence oracle!).
        let br = app
            .blast_radius(&own_core, 3, Some("own"), 50)
            .expect("scoped blast_radius");
        assert_eq!(br["blast_radius"]["fan_in"], json!(1));
        assert_eq!(br["blast_radius"]["lower_bound"], json!(false));
        assert_eq!(br["blast_radius"]["risk_level"], json!("low"));

        // Unscoped workspace-wide blast radius sees both dependents AND unresolved links -> lower_bound=true -> medium.
        let br_all = app
            .blast_radius(&own_core, 3, None, 50)
            .expect("unscoped blast_radius");
        assert_eq!(br_all["blast_radius"]["fan_in"], json!(2));
        assert_eq!(br_all["blast_radius"]["lower_bound"], json!(true));
        assert_eq!(br_all["blast_radius"]["risk_level"], json!("medium"));

        // Scoped health grade counts only 2 nodes in `own`, 0 broken links, 1/2 degraded (`deprecated`) freshness.
        let hg = app.health_grade(Some("own")).expect("scoped health_grade");
        assert_eq!(hg["health_grade"]["node_count"], json!(2));
        assert_eq!(hg["health_grade"]["broken_links"], json!(0));
        let fresh_axis = hg["health_grade"]["axes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "freshness_hygiene")
            .unwrap();
        assert_eq!(fresh_axis["score"], json!(0.5));

        // preview_mutation includes blast_radius payload both on existing and missing targets.
        let mut p_args = serde_json::Map::new();
        p_args.insert("op".into(), json!("delete_file"));
        p_args.insert("repo".into(), json!("own"));
        p_args.insert("path".into(), json!("core.md"));
        let prev = app.preview_mutation(&p_args).expect("preview_mutation");
        assert_eq!(prev["preview_mutation"]["blast_radius"]["fan_in"], json!(2));

        let mut missing_w = serde_json::Map::new();
        missing_w.insert("op".into(), json!("write_file"));
        missing_w.insert("repo".into(), json!("own"));
        missing_w.insert("path".into(), json!("missing.md"));
        missing_w.insert("content".into(), json!("hi"));
        let prev_missing = app
            .preview_mutation(&missing_w)
            .expect("missing write_file");
        assert_eq!(
            prev_missing["preview_mutation"]["would_succeed"],
            json!(false)
        );
        assert_eq!(
            prev_missing["preview_mutation"]["blast_radius"]["target_present"],
            json!(false)
        );
    }

    #[test]
    fn wave13_speculative_overlay_rationale_projection_and_cochange_context() {
        struct Wave13Store {
            files: BTreeMap<Locator, Vec<u8>>,
            decisions: Vec<ReviewDecision>,
            commits: Vec<Vec<Locator>>,
        }
        impl WorkspaceStore for Wave13Store {
            fn read_exact(
                &self,
                locator: &Locator,
            ) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                let bytes = self
                    .files
                    .get(locator)
                    .cloned()
                    .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?;
                let sha256 = RevisionDigest::of_bytes(&bytes);
                let write_guard = tb_contracts::WriteGuardHash::of_bytes(&bytes);
                let len = bytes.len();
                Ok((
                    bytes,
                    EvidenceReceipt {
                        locator: locator.clone(),
                        sha256,
                        write_guard,
                        total_bytes: len,
                        byte_start: 0,
                        byte_end: len,
                        truncated: false,
                        generation: Generation(1),
                    },
                ))
            }
            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Err(StoreError::Unsupported("noop".into()))
            }
            fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
                Ok(self.decisions.clone())
            }
            fn load_cochange_commits(
                &self,
                _repo_filter: Option<&str>,
                _max_commits: usize,
            ) -> Result<Vec<Vec<Locator>>, StoreError> {
                Ok(self.commits.clone())
            }
        }

        let mut snap = VaultSnapshot::empty();
        snap.generation = Generation(1);
        Arc::make_mut(&mut snap.members).insert(
            "own".into(),
            MemberMeta {
                repo: "own".into(),
                root: "/tmp/own".into(),
                role: "primary".into(),
                deps: vec![],
            },
        );
        Arc::make_mut(&mut snap.members).insert(
            "secret".into(),
            MemberMeta {
                repo: "secret".into(),
                root: "/tmp/secret".into(),
                role: "dependency".into(),
                deps: vec![],
            },
        );

        let loc_core = Locator::new("own", "core.md").unwrap();
        let loc_dep = Locator::new("own", "dep.md").unwrap();
        let loc_fix = Locator::new("own", "error-fix-lock.md").unwrap();
        let loc_co = Locator::new("own", "cochanged.md").unwrap();
        let loc_sec = Locator::new("secret", "secret-ref.md").unwrap();

        let entries = [
            (
                loc_core.clone(),
                "---\ndescription: Core locking protocol\n---\nCore locking specification and invariants.\n",
                None,
            ),
            (
                loc_dep.clone(),
                "---\ndescription: Consumer referencing core\n---\nLinks [[core]] and [[missing-target]].\n",
                None,
            ),
            (
                loc_fix.clone(),
                "---\ntype: error-fix\ndescription: Deadlock fix for core locking\n---\nSee [[core]]. Always acquire write.lock first.\n",
                Some("error-fix"),
            ),
            (
                loc_co.clone(),
                "---\ndescription: Companion runtime note\n---\nUnlinked companion edited in the same commits.\n",
                None,
            ),
            (
                loc_sec.clone(),
                "---\ndescription: Secret consumer\n---\nLinks [[core::own]].\n",
                None,
            ),
        ];

        let mut raw_map = BTreeMap::new();
        for (loc, raw, dtype) in &entries {
            let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
            let stem = file_stem(&loc.path).to_owned();
            snap.path_index
                .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
            if let Some(no_ext) = loc.path.strip_suffix(".md") {
                snap.path_index
                    .insert((loc.repo.clone(), no_ext.to_owned()), loc.clone());
            }
            snap.stem_index
                .entry((loc.repo.clone(), stem))
                .or_default()
                .push(loc.clone());
            let description = doc
                .frontmatter
                .as_ref()
                .and_then(|fm| match fm.get("description") {
                    Some(FrontmatterValue::String(s)) => Some(s.clone()),
                    _ => None,
                });
            raw_map.insert(loc.clone(), raw.as_bytes().to_vec());
            snap.files.insert(
                loc.clone(),
                Arc::new(IndexedFile {
                    locator: loc.clone(),
                    sha256: RevisionDigest::of_bytes(raw.as_bytes()),
                    short_hash: tb_contracts::WriteGuardHash::of_bytes(raw.as_bytes()).to_hex(),
                    size_bytes: raw.len(),
                    raw_text: (*raw).into(),
                    doc,
                    description,
                    declared_type: dtype.map(str::to_owned),
                }),
            );
        }

        snap.graph = Arc::new(TypedLinkGraph::build(
            vec![
                loc_core.clone(),
                loc_dep.clone(),
                loc_fix.clone(),
                loc_co.clone(),
                loc_sec.clone(),
            ],
            &[
                (
                    loc_dep.clone(),
                    loc_core.clone(),
                    tb_syntax::EdgeKind::Navigational,
                ),
                (
                    loc_fix.clone(),
                    loc_core.clone(),
                    tb_syntax::EdgeKind::Navigational,
                ),
                (
                    loc_sec.clone(),
                    loc_core.clone(),
                    tb_syntax::EdgeKind::Navigational,
                ),
            ],
        ));
        snap.search =
            Arc::new(SearchIndex::build(snap.files.iter().map(|(l, f)| {
                (l.clone(), f.body(), f.description.as_deref().unwrap_or(""))
            })));

        let store = Wave13Store {
            files: raw_map,
            decisions: vec![ReviewDecision {
                id: "c_core_lock".into(),
                target_kind: "conflict".into(),
                decision: "accept".into(),
                rationale: "Keep core.md write.lock ordering as canonical.".into(),
                decided_at: "unix:1700000000".into(),
                principal: Some("architect".into()),
                evidence_fingerprint: None,
                wording_revision: None,
            }],
            commits: vec![
                vec![loc_core.clone(), loc_co.clone()],
                vec![loc_core.clone(), loc_co.clone()],
                vec![loc_core.clone(), loc_co.clone()],
            ],
        };
        let app = App::new(store, snap);

        // 1. Speculative overlay on `delete_file(own/core.md)` scoped to `own`:
        //    breaks own/dep.md + own/error-fix-lock.md (2 newly broken), never leaks secret/secret-ref.md!
        let mut del_args = serde_json::Map::new();
        del_args.insert("op".into(), json!("delete_file"));
        del_args.insert("repo".into(), json!("own"));
        del_args.insert("path".into(), json!("core.md"));
        del_args.insert("scope_repo".into(), json!("own"));
        let prev_del = app
            .preview_mutation(&del_args)
            .expect("scoped delete preview");
        let ov = &prev_del["preview_mutation"]["speculative_overlay"];
        assert_eq!(ov["zero_clone"], json!(true));
        assert_eq!(ov["newly_broken_links_total"], json!(2));
        assert_eq!(ov["net_broken_links_delta"], json!(2));
        assert!(
            ov["newly_broken_links"]
                .as_array()
                .unwrap()
                .iter()
                .all(|e| e["source_repo"] == "own")
        );

        // 2. Speculative overlay on `create_file(own/sub/core.md)` detects newly ambiguous stem `own::core`
        //    and `create_file(own/missing-target.md)` resolves previously broken link!
        let mut amb_args = serde_json::Map::new();
        amb_args.insert("op".into(), json!("create_file"));
        amb_args.insert("repo".into(), json!("own"));
        amb_args.insert("path".into(), json!("sub/core.md"));
        amb_args.insert("content".into(), json!("# Duplicate stem\n"));
        let prev_amb = app
            .preview_mutation(&amb_args)
            .expect("ambiguous stem preview");
        assert!(
            prev_amb["preview_mutation"]["speculative_overlay"]["newly_ambiguous_stems"]
                .as_array()
                .unwrap()
                .contains(&json!("own::core"))
        );

        let mut fix_args = serde_json::Map::new();
        fix_args.insert("op".into(), json!("create_file"));
        fix_args.insert("repo".into(), json!("own"));
        fix_args.insert("path".into(), json!("missing-target.md"));
        fix_args.insert("content".into(), json!("# Now exists\n"));
        let prev_fix = app
            .preview_mutation(&fix_args)
            .expect("resolve broken preview");
        assert_eq!(
            prev_fix["preview_mutation"]["speculative_overlay"]["resolved_broken_links_total"],
            json!(1)
        );
        assert_eq!(
            prev_fix["preview_mutation"]["speculative_overlay"]["net_broken_links_delta"],
            json!(-1)
        );

        // B6 + NB3: renaming `dep.md` (which already contains `[[missing-target]]`) to `archive/dep.md`
        // must NOT flag pre-existing `[[missing-target]]` as newly broken, and must report new_path & bytes_after.
        let mut ren_args = serde_json::Map::new();
        ren_args.insert("op".into(), json!("rename"));
        ren_args.insert("repo".into(), json!("own"));
        ren_args.insert("path".into(), json!("dep.md"));
        ren_args.insert("new_path".into(), json!("archive/dep.md"));
        let prev_ren = app.preview_mutation(&ren_args).expect("rename preview");
        assert_eq!(
            prev_ren["preview_mutation"]["new_path"],
            json!("archive/dep.md")
        );
        assert!(
            prev_ren["preview_mutation"]["bytes_after"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert!(prev_ren["preview_mutation"]["next_hash"].is_string());
        assert_eq!(
            prev_ren["preview_mutation"]["speculative_overlay"]["newly_broken_links_total"],
            json!(0)
        );
        assert_eq!(
            prev_ren["preview_mutation"]["speculative_overlay"]["net_broken_links_delta"],
            json!(0)
        );

        // B6: adding a second duplicate `[[missing-target]]` must agree between newly_broken_links_total (+1)
        // and net_broken_links_delta (+1).
        let mut dup_args = serde_json::Map::new();
        dup_args.insert("op".into(), json!("write_file"));
        dup_args.insert("repo".into(), json!("own"));
        dup_args.insert("path".into(), json!("dep.md"));
        dup_args.insert(
            "content".into(),
            json!("Links [[core]], [[missing-target]], and [[missing-target]].\n"),
        );
        let prev_dup = app
            .preview_mutation(&dup_args)
            .expect("dup broken link preview");
        assert_eq!(
            prev_dup["preview_mutation"]["speculative_overlay"]["newly_broken_links_total"],
            json!(1)
        );
        assert_eq!(
            prev_dup["preview_mutation"]["speculative_overlay"]["net_broken_links_delta"],
            json!(1)
        );

        // 3. Rationale projection + v2_cochange vs v2 ablation in `tb_context`
        //    (unrestricted sees BOTH error-fix note AND review-decision; repo-scoped sees ONLY
        //    same-repo error-fix note per Rule #18; v2_cochange pulls in unlinked cochanged.md
        //    while v2 without cochange does not).
        let ctx_v2_only = app
            .context_with_options(ContextOptions {
                query: "core locking protocol",
                repo: None,
                max_notes: 5,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("v2 context");
        assert!(
            !ctx_v2_only["context"]["fragments"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "cochanged.md"),
            "plain v2 without cochange should not reach unlinked cochanged.md"
        );

        let ctx_all = app
            .context_with_options(ContextOptions {
                query: "core locking protocol",
                repo: None,
                max_notes: 5,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2Cochange,
                criterion: None,
                as_of: None,
            })
            .expect("v2_cochange context");
        assert_eq!(ctx_all["context"]["ppr"]["cochange_edges_used"], json!(1));
        let hints_all = ctx_all["context"]["rationale_hints"].as_array().unwrap();
        assert!(
            hints_all
                .iter()
                .any(|h| h["source"] == "review_decision" && h["id"] == "c_core_lock"),
            "expected review decision rationale hint in unrestricted context"
        );
        let frags = ctx_all["context"]["fragments"].as_array().unwrap();
        assert!(
            frags.iter().any(|f| f["path"] == "cochanged.md"),
            "v2_cochange PPR should pull in unlinked cochanged.md companion"
        );

        let ctx_scoped = app
            .context_with_options(ContextOptions {
                query: "core locking protocol",
                repo: Some("own"),
                max_notes: 2,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            })
            .expect("scoped v2 context");
        let hints_scoped = ctx_scoped["context"]["rationale_hints"].as_array().unwrap();
        assert!(
            hints_scoped
                .iter()
                .all(|h| h["source"] != "review_decision"),
            "Rule #18: repo-scoped context must not project unscoped workspace review decisions"
        );

        // 4. Wave 19: AppDispatcher schema-key parity (`pattern` for grep, `type` for type/subtypes)
        //    and Rule #18 repo-scoped graph/link reads never leak `secret` repo!
        let grep_pat = app
            .call_read(
                "grep",
                json!({ "repo": "own", "pattern": "core" })
                    .as_object()
                    .unwrap(),
            )
            .expect("grep with schema key 'pattern'");
        assert!(grep_pat["grep"]["matches"].is_array());

        let refs_scoped = app
            .call_read(
                "references",
                json!({ "repo": "own", "path": "core.md", "scope_repo": "own" })
                    .as_object()
                    .unwrap(),
            )
            .expect("scoped references");
        assert!(
            !serde_json::to_string(&refs_scoped)
                .unwrap()
                .contains("secret"),
            "Rule #18: scoped references leaked secret repo: {refs_scoped}"
        );

        let nb_scoped = app
            .call_read(
                "neighborhood",
                json!({ "repo": "own", "path": "core.md", "depth": 2, "scope_repo": "own" })
                    .as_object()
                    .unwrap(),
            )
            .expect("scoped neighborhood");
        assert!(
            !serde_json::to_string(&nb_scoped)
                .unwrap()
                .contains("secret"),
            "Rule #18: scoped neighborhood leaked secret repo: {nb_scoped}"
        );

        let flw_revoked = app
            .call_read(
                "follow",
                json!({ "repo": "own", "target": "secret-ref::secret", "scope_repo": "own" })
                    .as_object()
                    .unwrap(),
            )
            .expect("scoped follow");
        assert_eq!(flw_revoked["follow"]["status"], json!("unresolved"));
    }

    #[test]
    fn instances_of_resolves_qualified_govern_types_and_scoped_schema_reads() {
        let mut registry = SchemaRegistry::new();
        registry.add_dep("vault", "tb-govern");
        registry.add_dep("public", "revoked");
        let insert_type = |reg: &mut SchemaRegistry, repo: &str, name: &str, ext: Option<&str>| {
            let yaml = match ext {
                Some(parent) => format!("extends: {parent}\nfields:\n  tldr: String\n"),
                None => "fields:\n  tldr: String\n".to_owned(),
            };
            let def = tb_schema::parse_type_def(repo, name, &yaml).unwrap();
            reg.insert(def);
        };
        insert_type(&mut registry, "tb-govern", "finding", None);
        insert_type(&mut registry, "tb-govern", "finding.open", Some("finding"));
        insert_type(&mut registry, "public", "base", None);
        insert_type(&mut registry, "public", "pub_child", Some("base"));
        insert_type(&mut registry, "revoked", "secret_type", None);
        insert_type(&mut registry, "revoked", "rev_child", Some("base::public"));

        let mut files = BTreeMap::new();
        let loc_f = Locator::new("vault", "gov/f1.md").unwrap();
        let raw_f = "---\ntype: finding.open\ntldr: Drift\n---\nBody\n";
        files.insert(
            loc_f.clone(),
            Arc::new(IndexedFile {
                locator: loc_f,
                size_bytes: raw_f.len(),
                raw_text: raw_f.into(),
                sha256: RevisionDigest::of_bytes(raw_f.as_bytes()),
                short_hash: tb_contracts::WriteGuardHash::of_bytes(raw_f.as_bytes()).to_hex(),
                declared_type: Some("finding.open".to_owned()),
                description: Some("Drift".to_owned()),
                doc: tb_syntax::parse_document(raw_f.as_bytes()).unwrap(),
            }),
        );
        let snap = VaultSnapshot {
            generation: Generation(1),
            members: Arc::new(BTreeMap::from([
                (
                    "vault".to_owned(),
                    MemberMeta {
                        repo: "vault".to_owned(),
                        root: "/tmp/vault".to_owned(),
                        role: "own".to_owned(),
                        deps: vec!["tb-govern".to_owned()],
                    },
                ),
                (
                    "tb-govern".to_owned(),
                    MemberMeta {
                        repo: "tb-govern".to_owned(),
                        root: "/tmp/tb-govern".to_owned(),
                        role: "dependency".to_owned(),
                        deps: Vec::new(),
                    },
                ),
                (
                    "public".to_owned(),
                    MemberMeta {
                        repo: "public".to_owned(),
                        root: "/tmp/public".to_owned(),
                        role: "own".to_owned(),
                        deps: vec!["revoked".to_owned()],
                    },
                ),
                (
                    "revoked".to_owned(),
                    MemberMeta {
                        repo: "revoked".to_owned(),
                        root: "/tmp/revoked".to_owned(),
                        role: "own".to_owned(),
                        deps: Vec::new(),
                    },
                ),
            ])),
            files,
            registry: Arc::new(registry),
            ..VaultSnapshot::empty()
        };
        let app = App::new(NoopStore, snap);

        // 1. Qualified `finding.open::tb-govern` resolves notes declaring `type: finding.open`!
        let qual = app.instances_of(None, "finding.open::tb-govern", 50, 0);
        assert_eq!(qual["total"], 1);
        assert_eq!(qual["instances_of"][0]["path"], "gov/f1.md");

        // Subtype lookup works when `include_subtypes = true`.
        let parent_sub = app.instances_of_scoped(None, "finding::tb-govern", true, 50, 0, None);
        assert_eq!(parent_sub["total"], 1);

        // 2. Scoped schema reads reject `::revoked` and hide subtypes declared in `revoked`.
        let err_type = app
            .type_def_scoped("public", "secret_type::revoked", Some("public"))
            .unwrap_err();
        assert!(err_type.to_string().contains("policy/revoked"));

        let err_sub = app
            .subtypes_scoped("public", "secret_type::revoked", Some("public"))
            .unwrap_err();
        assert!(err_sub.to_string().contains("policy/revoked"));

        let subs = app
            .subtypes_scoped("public", "base", Some("public"))
            .expect("scoped subtypes");
        let subs_str = serde_json::to_string(&subs).unwrap();
        assert!(subs_str.contains("pub_child"));
        assert!(
            !subs_str.contains("rev_child") && !subs_str.contains("revoked"),
            "Rule #18: scoped subtypes leaked revoked subtype: {subs_str}"
        );

        let tree = app.type_tree_scoped(Some("public"), Some("public"));
        let tree_str = serde_json::to_string(&tree).unwrap();
        assert!(
            !tree_str.contains("rev_child") && !tree_str.contains("revoked"),
            "Rule #18: scoped type_tree leaked revoked subtype: {tree_str}"
        );

        let val_err = app
            .validate_value_scoped(
                "public",
                "secret_type::revoked",
                "tldr",
                &json!("x"),
                Some("public"),
            )
            .unwrap_err();
        assert!(val_err.to_string().contains("policy/revoked"));

        // B2: cross-repo extends + embedded TypeRef cannot leak revoked schema fields/enums.
        let mut reg_b2 = SchemaRegistry::new();
        reg_b2.add_dep("public", "revoked");
        reg_b2.insert(
            tb_schema::parse_type_def(
                "revoked",
                "secret_parent",
                "fields:\n  secret_enum: [classified_alpha, classified_beta]\n",
            )
            .unwrap(),
        );
        reg_b2.insert(
            tb_schema::parse_type_def(
                "revoked",
                "secret_embed",
                "fields:\n  secret_key: [tok_x, tok_y]\n",
            )
            .unwrap(),
        );
        reg_b2.insert(
            tb_schema::parse_type_def(
                "public",
                "pub_ext",
                "extends: secret_parent::revoked\nfields:\n  title: String\n  nested: secret_embed::revoked\n",
            )
            .unwrap(),
        );
        let app_b2 = App::new(
            NoopStore,
            VaultSnapshot {
                registry: Arc::new(reg_b2),
                ..VaultSnapshot::empty()
            },
        );
        let td_b2 = app_b2
            .type_def_scoped("public", "pub_ext", Some("public"))
            .unwrap();
        let td_str = serde_json::to_string(&td_b2).unwrap();
        assert!(td_str.contains("\"title\""));
        assert!(!td_str.contains("secret_enum") && !td_str.contains("classified_alpha"));

        let vv_b2 = app_b2
            .validate_value_scoped("public", "pub_ext", "nested", &json!({}), Some("public"))
            .unwrap();
        assert_eq!(vv_b2["validate_value"]["valid"], false);
        let err_s = vv_b2["validate_value"]["error"].as_str().unwrap();
        assert!(err_s.contains("policy/revoked"));
        assert!(!err_s.contains("secret_key") && !err_s.contains("tok_x"));
    }

    #[test]
    fn wakeup_scoped_injects_top3_corrections_obeys_budget_and_repo_isolation() {
        struct ReviewDecisionStore;
        impl WorkspaceStore for ReviewDecisionStore {
            fn read_exact(
                &self,
                _locator: &Locator,
            ) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                Err(StoreError::NotFound("noop".into()))
            }
            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Err(StoreError::Unsupported("noop".into()))
            }
            fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
                Ok(vec![ReviewDecision {
                    id: "secret-review-id".into(),
                    target_kind: "question".into(),
                    decision: "dismiss".into(),
                    rationale: "SECRET_DECISION_RATIONALE".into(),
                    decided_at: "2026-11-29T00:00:00Z".into(),
                    principal: Some("tester".into()),
                    evidence_fingerprint: None,
                    wording_revision: None,
                }])
            }
        }

        let insert_note = |snap: &mut VaultSnapshot,
                           repo: &str,
                           path: &str,
                           raw: &str,
                           decl_type: Option<&str>| {
            let loc = Locator::new(repo, path).unwrap();
            let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
            let stem = file_stem(&loc.path).to_owned();
            snap.path_index
                .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
            snap.stem_index
                .entry((loc.repo.clone(), stem))
                .or_default()
                .push(loc.clone());
            snap.files.insert(
                loc.clone(),
                Arc::new(IndexedFile {
                    locator: loc.clone(),
                    sha256: RevisionDigest::of_bytes(raw.as_bytes()),
                    short_hash: "abcd1234".into(),
                    size_bytes: raw.len(),
                    raw_text: raw.into(),
                    doc,
                    description: None,
                    declared_type: decl_type.map(str::to_owned),
                }),
            );
            loc
        };

        // (a) Clean vault: zero governance lines or JSON keys.
        let mut clean = VaultSnapshot::empty();
        Arc::make_mut(&mut clean.members).insert(
            "public".into(),
            MemberMeta {
                repo: "public".into(),
                root: "/public".into(),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
        let p_base = insert_note(&mut clean, "public", "index.md", "# Index\n", None);
        clean.graph = Arc::new(TypedLinkGraph::build(vec![p_base.clone()], &[]));
        let clean_app = App::new(NoopStore, clean);
        let clean_res = clean_app.wakeup(500).unwrap();
        let clean_wk = &clean_res["wakeup"];
        assert!(clean_wk.get("governance").is_none());
        assert!(
            !clean_wk["digest"]
                .as_str()
                .unwrap()
                .contains("Active Governance")
        );

        // (b) 5 correction.open + 2 finding.open in `public` plus secret governance/hubs/diags in `secret`.
        let mut snap = VaultSnapshot::empty();
        for repo in ["public", "secret"] {
            Arc::make_mut(&mut snap.members).insert(
                repo.into(),
                MemberMeta {
                    repo: repo.into(),
                    root: format!("/{repo}"),
                    role: "own".into(),
                    deps: Vec::new(),
                },
            );
        }
        let pub_hub = insert_note(&mut snap, "public", "pub-hub.md", "# Pub Hub\n", None);
        let sec_hub = insert_note(&mut snap, "secret", "sec-hub.md", "# Secret Hub\n", None);
        let sec_leaf = insert_note(
            &mut snap,
            "secret",
            "sec-leaf.md",
            "See [[sec-hub]]\n",
            None,
        );

        // 5 open corrections with distinct recurs chains (including trimmed ` :: tb-govern` Debt #5).
        let c1 = insert_note(
            &mut snap,
            "public",
            "gov/c1.md",
            "---\ntype: correction.open :: tb-govern\ntldr: Re-read files after cargo fmt before edit_file\n---\n",
            Some("correction.open :: tb-govern"),
        );
        let c2 = insert_note(
            &mut snap,
            "public",
            "gov/c2.md",
            "---\ntype: correction.open::tb-govern\ntldr: Chain level 1\nrecurs:\n  - \"[[c1]]\"\n---\n",
            Some("correction.open::tb-govern"),
        );
        let c3 = insert_note(
            &mut snap,
            "public",
            "gov/c3.md",
            "---\ntype: correction.open::tb-govern\ntldr: Chain level 2\nrecurs:\n  - \"[[c2]]\"\n---\n",
            Some("correction.open::tb-govern"),
        );
        let c4 = insert_note(
            &mut snap,
            "public",
            "gov/c4.md",
            "---\ntype: correction.open::tb-govern\ntldr: Standalone correction alpha\n---\n",
            Some("correction.open::tb-govern"),
        );
        let c5 = insert_note(
            &mut snap,
            "public",
            "gov/c5.md",
            "---\ntype: correction.open::tb-govern\ntldr: Standalone correction beta\n---\n",
            Some("correction.open::tb-govern"),
        );
        let f1 = insert_note(
            &mut snap,
            "public",
            "gov/f1.md",
            "---\ntype: finding.open::tb-govern\ntldr: Finding one\n---\n",
            Some("finding.open::tb-govern"),
        );
        let f2 = insert_note(
            &mut snap,
            "public",
            "gov/f2.md",
            "---\ntype: finding.open::tb-govern\ntldr: Finding two\n---\n",
            Some("finding.open::tb-govern"),
        );
        let sec_corr = insert_note(
            &mut snap,
            "secret",
            "gov/secret-corr.md",
            "---\ntype: correction.open::tb-govern\ntldr: CLASSIFIED_SECRET_CORRECTION\n---\n",
            Some("correction.open::tb-govern"),
        );
        let sec_find = insert_note(
            &mut snap,
            "secret",
            "gov/secret-find.md",
            "---\ntype: finding.open::tb-govern\ntldr: CLASSIFIED_SECRET_FINDING\n---\n",
            Some("finding.open::tb-govern"),
        );

        Arc::make_mut(&mut snap.diagnostics).push(Diagnostic {
            repo: "secret".into(),
            path: "secret-diag.md".into(),
            byte_start: 0,
            code: "SEC_DIAG".into(),
            severity: tb_schema::Severity::Error,
            message: "CLASSIFIED_SECRET_DIAG".into(),
        });

        snap.graph = Arc::new(TypedLinkGraph::build(
            vec![
                pub_hub.clone(),
                sec_hub.clone(),
                sec_leaf.clone(),
                c1.clone(),
                c2.clone(),
                c3.clone(),
                c4.clone(),
                c5.clone(),
                f1,
                f2,
                sec_corr,
                sec_find,
            ],
            &[
                (c1, pub_hub.clone(), tb_syntax::EdgeKind::Navigational),
                (c2, pub_hub.clone(), tb_syntax::EdgeKind::Navigational),
                (sec_leaf, sec_hub, tb_syntax::EdgeKind::Navigational),
            ],
        ));

        let app = App::new(ReviewDecisionStore, snap);

        // (d) Rule #18 multi-repo scoped wakeup on `public` excludes all `secret` data & global review decisions.
        let scoped = app.wakeup_scoped(500, Some("public")).unwrap();
        let sw = &scoped["wakeup"];
        let sdigest = sw["digest"].as_str().unwrap();
        assert!(sdigest.contains("## Active Governance"));
        assert!(sdigest.contains("- open findings: 2 | open corrections: 5"));
        assert!(sdigest.contains("+2 more open correction(s)"));
        assert!(!sdigest.contains("secret"));
        assert!(!sdigest.contains("CLASSIFIED_SECRET"));
        assert!(!sdigest.contains("SECRET_DECISION_RATIONALE"));

        let gov = &sw["governance"];
        assert_eq!(gov["open_findings_count"], 2);
        assert_eq!(gov["open_corrections_count"], 5);
        let top = gov["top_corrections"].as_array().unwrap();
        assert_eq!(top.len(), 3);
        // Sorted by recurs_count DESC (c3=2, c2=1, c1=0), then locator ASC.
        assert_eq!(top[0]["path"], "gov/c3.md");
        assert_eq!(top[0]["recurs_count"], 2);
        assert_eq!(top[1]["path"], "gov/c2.md");
        assert_eq!(top[1]["recurs_count"], 1);
        assert_eq!(top[2]["path"], "gov/c1.md");
        assert_eq!(top[2]["recurs_count"], 0);

        // (c) Tight max_tokens=128 strictly respects budget and sets truncated=true.
        let tight = app.wakeup_scoped(128, Some("public")).unwrap();
        let tw = &tight["wakeup"];
        assert_eq!(tw["truncated"], true);
        assert!(tw["estimated_tokens"].as_u64().unwrap() <= 128);
        assert!(
            tw["digest"]
                .as_str()
                .unwrap()
                .contains("## Active Governance"),
            "Active Governance must sit right after Scale so it survives tight budgets"
        );

        // B3 regression: extreme small budgets (max_tokens = 0 and 10) must strictly satisfy
        // `estimated_tokens <= max_tokens` without overflowing via TRUNC_NOTICE.
        for tiny_budget in [0usize, 10] {
            let res = app.wakeup_scoped(tiny_budget, Some("public")).unwrap();
            let w = &res["wakeup"];
            assert_eq!(w["truncated"], true);
            assert!(
                w["estimated_tokens"].as_u64().unwrap() <= tiny_budget as u64,
                "estimated_tokens {} exceeded max_tokens {tiny_budget}",
                w["estimated_tokens"]
            );
            if tiny_budget == 0 {
                assert_eq!(w["digest"].as_str().unwrap(), "");
            }
        }
    }

    #[test]
    fn t1_t2_post_write_diagnostics_bounded_sorted_scoped_and_adr0009_replay_identical() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct MemMutStore {
            files: Mutex<BTreeMap<Locator, String>>,
            extra_diags: Mutex<Vec<Diagnostic>>,
            allow_reload: AtomicBool,
            members: BTreeMap<String, MemberMeta>,
        }

        impl MemMutStore {
            fn build_snapshot(&self, generation: Generation) -> VaultSnapshot {
                let mut snap = VaultSnapshot::empty();
                snap.generation = generation;
                snap.members = Arc::new(self.members.clone());
                let files = self.files.lock().unwrap();
                let mut locs = Vec::new();
                for (loc, raw) in files.iter() {
                    let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
                    let stem = file_stem(&loc.path).to_owned();
                    snap.path_index
                        .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
                    snap.stem_index
                        .entry((loc.repo.clone(), stem))
                        .or_default()
                        .push(loc.clone());
                    let digest = RevisionDigest::of_bytes(raw.as_bytes());
                    snap.files.insert(
                        loc.clone(),
                        Arc::new(IndexedFile {
                            locator: loc.clone(),
                            sha256: digest,
                            short_hash: digest.to_hex()[..8].to_owned(),
                            size_bytes: raw.len(),
                            raw_text: raw.as_str().into(),
                            doc,
                            description: None,
                            declared_type: None,
                        }),
                    );
                    locs.push(loc.clone());
                }
                snap.graph = Arc::new(TypedLinkGraph::build(locs, &[]));
                snap.diagnostics = Arc::new(self.extra_diags.lock().unwrap().clone());
                snap
            }
        }

        impl WorkspaceStore for MemMutStore {
            fn read_exact(
                &self,
                locator: &Locator,
            ) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                let files = self.files.lock().unwrap();
                let raw = files
                    .get(locator)
                    .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?;
                let bytes = raw.as_bytes().to_vec();
                let sha256 = RevisionDigest::of_bytes(&bytes);
                let total_bytes = bytes.len();
                Ok((
                    bytes,
                    EvidenceReceipt {
                        locator: locator.clone(),
                        sha256,
                        write_guard: tb_contracts::WriteGuardHash::of_bytes(raw.as_bytes()),
                        total_bytes,
                        byte_start: 0,
                        byte_end: total_bytes,
                        truncated: false,
                        generation: Generation(1),
                    },
                ))
            }

            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Ok("deadbeef".into())
            }

            fn reload_snapshot(
                &self,
                next_generation: Generation,
            ) -> Result<Option<VaultSnapshot>, StoreError> {
                if !self.allow_reload.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                Ok(Some(self.build_snapshot(next_generation)))
            }

            fn create_file(
                &self,
                locator: &Locator,
                content: &str,
                _commit_message: &str,
            ) -> Result<MutationReceipt, StoreError> {
                let mut files = self.files.lock().unwrap();
                files.insert(locator.clone(), content.to_owned());
                let digest = RevisionDigest::of_bytes(content.as_bytes()).to_hex();
                Ok(MutationReceipt {
                    repo: locator.repo.clone(),
                    path: locator.path.clone(),
                    hash: digest[..8].to_owned(),
                    sha256: digest,
                    commit: Some("c1".into()),
                })
            }

            fn write_file_cas(
                &self,
                locator: &Locator,
                _expected_hash: &str,
                content: &str,
                _commit_message: &str,
            ) -> Result<MutationReceipt, StoreError> {
                let mut files = self.files.lock().unwrap();
                files.insert(locator.clone(), content.to_owned());
                let digest = RevisionDigest::of_bytes(content.as_bytes()).to_hex();
                Ok(MutationReceipt {
                    repo: locator.repo.clone(),
                    path: locator.path.clone(),
                    hash: digest[..8].to_owned(),
                    sha256: digest,
                    commit: Some("c2".into()),
                })
            }

            fn edit_file_cas(
                &self,
                locator: &Locator,
                _expected_hash: &str,
                old_str: &str,
                new_str: &str,
                _commit_message: &str,
            ) -> Result<MutationReceipt, StoreError> {
                let mut files = self.files.lock().unwrap();
                let cur = files
                    .get(locator)
                    .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?
                    .clone();
                if !cur.contains(old_str) {
                    return Err(StoreError::InvalidEdit(
                        "target text not found in current file".into(),
                    ));
                }
                let updated = cur.replacen(old_str, new_str, 1);
                files.insert(locator.clone(), updated.clone());
                let digest = RevisionDigest::of_bytes(updated.as_bytes()).to_hex();
                Ok(MutationReceipt {
                    repo: locator.repo.clone(),
                    path: locator.path.clone(),
                    hash: digest[..8].to_owned(),
                    sha256: digest,
                    commit: Some("c3".into()),
                })
            }
        }

        // In-memory OutcomePort verifying ADR-0009 bit-identical replay including post_write_diagnostics.
        struct MemSession {
            req_id: String,
            saved: Arc<Mutex<BTreeMap<String, Value>>>,
        }
        impl OutcomeSession for MemSession {
            fn record_executing(&mut self) -> Result<(), AppError> {
                Ok(())
            }
            fn finish_committed(self: Box<Self>, response: &Value) -> Result<(), AppError> {
                self.saved
                    .lock()
                    .unwrap()
                    .insert(self.req_id.clone(), response.clone());
                Ok(())
            }
            fn finish_rejected(self: Box<Self>, _reason: &str) -> Result<(), AppError> {
                Ok(())
            }
        }
        struct ArcMemOutcomePort(Arc<Mutex<BTreeMap<String, Value>>>);
        impl OutcomePort for ArcMemOutcomePort {
            fn observe(&self, request_id: &str) -> Result<OutcomeObservation, AppError> {
                let present = self.0.lock().unwrap().contains_key(request_id);
                Ok(OutcomeObservation {
                    enabled: true,
                    present,
                    request_id: request_id.to_owned(),
                    state: if present { "committed" } else { "absent" }.to_owned(),
                    replay: if present { "available" } else { "absent" }.to_owned(),
                })
            }
            fn begin_mutation(
                &self,
                request_id: &str,
                _verb: &str,
                _workspace: &str,
                _arguments: &Value,
                _preconditions: &Value,
            ) -> Result<OutcomeBegin, AppError> {
                if let Some(payload) = self.0.lock().unwrap().get(request_id).cloned() {
                    return Ok(OutcomeBegin::Replay {
                        payload,
                        outcome_state: "committed",
                    });
                }
                Ok(OutcomeBegin::Reserved(Box::new(MemSession {
                    req_id: request_id.to_owned(),
                    saved: Arc::clone(&self.0),
                })))
            }
        }

        let mut members = BTreeMap::new();
        for r in ["public", "revoked"] {
            members.insert(
                r.to_owned(),
                MemberMeta {
                    repo: r.to_owned(),
                    root: format!("/{r}"),
                    role: "own".to_owned(),
                    deps: Vec::new(),
                },
            );
        }
        let mut init_files = BTreeMap::new();
        init_files.insert(
            Locator::new("public", "a/dup.md").unwrap(),
            "# Dup A\n".to_owned(),
        );
        init_files.insert(
            Locator::new("public", "b/dup.md").unwrap(),
            "# Dup B\n".to_owned(),
        );
        init_files.insert(
            Locator::new("revoked", "secret.md").unwrap(),
            "# Secret\n".to_owned(),
        );

        let store = MemMutStore {
            files: Mutex::new(init_files),
            extra_diags: Mutex::new(Vec::new()),
            allow_reload: AtomicBool::new(true),
            members,
        };
        let initial_snap = store.build_snapshot(Generation(0));
        let outcomes = Arc::new(ArcMemOutcomePort(Arc::new(Mutex::new(BTreeMap::new()))));
        let app = App::with_outcomes(store, initial_snap, outcomes);

        // 1. Clean note -> post_write_diagnostics: [], total: 0, truncated: false.
        let clean_loc = Locator::new("public", "clean.md").unwrap();
        let clean_res = app
            .create_file(&clean_loc, "# Clean\n\nValid body.\n", None)
            .unwrap();
        assert_eq!(clean_res.payload["post_write_diagnostics"], json!([]));
        assert_eq!(clean_res.payload["post_write_diagnostics_total"], json!(0));
        assert_eq!(
            clean_res.payload["post_write_diagnostics_truncated"],
            json!(false)
        );

        // 2. Broken note with >20 warnings + 1 Error with >256-char UTF-8 message + ambiguous link:
        //    Error MUST sort first, capped at 20, message <= 256 chars, serialized < 8 KiB.
        let broken_loc = Locator::new("public", "broken.md").unwrap();
        let long_err_msg = format!("Ошибка схемы: {}", "я".repeat(320));
        app.store().extra_diags.lock().unwrap().push(Diagnostic {
            repo: "public".into(),
            path: "broken.md".into(),
            byte_start: 999,
            code: "missing-required-field".into(),
            severity: tb_schema::Severity::Error,
            message: long_err_msg,
        });
        let mut body = String::from("# Broken\n\nSee [[dup]] ");
        for i in 0..25 {
            body.push_str(&format!("[[missing-{i}]] "));
        }
        let req_id = "0123456789abcdef0123456789abcdef";
        let m1 = app
            .create_file_scoped(&broken_loc, &body, Some(req_id), Some("public"))
            .unwrap();
        let diags = m1.payload["post_write_diagnostics"].as_array().unwrap();
        assert_eq!(diags.len(), MAX_POST_WRITE_DIAGNOSTICS);
        assert_eq!(m1.payload["post_write_diagnostics_total"], json!(27)); // 1 err + 1 ambig + 25 unresolved
        assert_eq!(m1.payload["post_write_diagnostics_truncated"], json!(true));
        // Error sorted FIRST ahead of warnings despite byte_start=999!
        assert_eq!(diags[0]["severity"], "error");
        assert_eq!(diags[0]["code"], "missing-required-field");
        let capped_msg = diags[0]["message"].as_str().unwrap();
        assert!(capped_msg.chars().count() <= 256);
        assert!(capped_msg.ends_with("..."));
        // Contains ambiguous-link and unresolved-link warnings.
        assert!(diags.iter().any(|d| d["code"] == "ambiguous-link"));
        assert!(diags.iter().any(|d| d["code"] == "unresolved-link"));
        // Well under ADR-0009 64 KiB frame limit.
        assert!(serde_json::to_vec(&m1.payload).unwrap().len() < 8 * 1024);

        // ADR-0009 replay returns bit-for-bit identical payload including post_write_diagnostics!
        let m_replay = app
            .create_file_scoped(&broken_loc, &body, Some(req_id), Some("public"))
            .unwrap();
        assert!(m_replay.replayed);
        assert_eq!(m1.payload, m_replay.payload);

        // 3. Rule #18 isolation: writing a note with `[[secret::revoked]]` under scope_repo="public"
        //    must NEVER probe or emit a diagnostic revealing whether `revoked` exists or not.
        let iso_loc = Locator::new("public", "iso.md").unwrap();
        let iso_res = app
            .create_file_scoped(
                &iso_loc,
                "# Iso\n\nSee [[secret::revoked]] and [[nonexistent::revoked]].\n",
                None,
                Some("public"),
            )
            .unwrap();
        assert_eq!(iso_res.payload["post_write_diagnostics"], json!([]));

        // 4. KTD9 honesty: when reload_snapshot returns None, omit post_write_diagnostics* keys!
        app.store().allow_reload.store(false, Ordering::SeqCst);
        let edit_res = app
            .edit_file(&clean_loc, "abcd1234", "Valid body.", "Edited body.", None)
            .unwrap();
        let edit_obj = edit_res.payload.as_object().unwrap();
        assert!(edit_obj.contains_key("edit_file"));
        assert!(!edit_obj.contains_key("post_write_diagnostics"));
        assert!(!edit_obj.contains_key("post_write_diagnostics_total"));
        assert!(!edit_obj.contains_key("post_write_diagnostics_truncated"));

        // 5. B2: Unrestricted `batch_mutations` ignores caller-spoofed per-op `scope_repo`
        //    (so `[[missing::revoked]]` IS reported as unresolved when unrestricted).
        app.store().allow_reload.store(true, Ordering::SeqCst);
        let spoof_batch = app
            .batch_mutations(
                &[json!({
                    "op": "create_file",
                    "repo": "public",
                    "path": "batch-spoof.md",
                    "content": "# Batch Spoof\n\nSee [[missing::revoked]].\n",
                    "scope_repo": "public"
                })],
                None,
            )
            .unwrap();
        let step0_diags = spoof_batch.payload["batch"]["results"][0]["post_write_diagnostics"]
            .as_array()
            .unwrap();
        assert!(
            step0_diags.iter().any(|d| d["code"] == "unresolved-link"),
            "unrestricted batch must ignore caller-spoofed per-op scope_repo: {step0_diags:?}"
        );

        // 6. B3: Large `batch_mutations` with ADR-0009 `request_id` trims per-step
        //    `post_write_diagnostics` arrays to stay <= MAX_DURABLE_RESPONSE_BYTES (48 KiB)
        //    while preserving counts + `post_write_diagnostics_truncated: true` and replay identity.
        let mut big_ops = Vec::new();
        let mut noisy_body = String::from("# Noisy\n\n");
        for j in 0..20 {
            noisy_body.push_str(&format!("[[very-long-missing-link-target-name-{j:02}]] "));
        }
        for i in 0..24 {
            big_ops.push(json!({
                "op": "create_file",
                "repo": "public",
                "path": format!("batch-big-{i:02}.md"),
                "content": noisy_body,
            }));
        }
        let batch_req_id = "fedcba9876543210fedcba9876543210";
        let b1 = app
            .batch_mutations(&big_ops, Some(batch_req_id))
            .expect("durable batch must cap payload under 48 KiB");
        let b1_bytes = serde_json::to_vec(&b1.payload).unwrap().len();
        assert!(
            b1_bytes <= MAX_DURABLE_RESPONSE_BYTES,
            "durable batch payload {b1_bytes} exceeded {MAX_DURABLE_RESPONSE_BYTES}"
        );
        let b1_results = b1.payload["batch"]["results"].as_array().unwrap();
        assert_eq!(b1_results.len(), 24);
        assert!(b1_results[0].get("post_write_diagnostics").is_none());
        assert_eq!(b1_results[0]["post_write_diagnostics_total"], json!(20));
        assert_eq!(
            b1_results[0]["post_write_diagnostics_truncated"],
            json!(true)
        );
        let b_replay = app.batch_mutations(&big_ops, Some(batch_req_id)).unwrap();
        assert!(b_replay.replayed);
        assert_eq!(b1.payload, b_replay.payload);
    }

    #[test]
    fn t9_detect_gaps_include_mentions_opt_in_and_default_bit_identical() {
        let mut snap = VaultSnapshot::empty();
        Arc::make_mut(&mut snap.members).insert(
            "v".into(),
            MemberMeta {
                repo: "v".into(),
                root: "/v".into(),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
        let insert_note = |snap: &mut VaultSnapshot, path: &str, raw: &str| {
            let loc = Locator::new("v", path).unwrap();
            let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
            let digest = RevisionDigest::of_bytes(raw.as_bytes());
            snap.files.insert(
                loc.clone(),
                Arc::new(IndexedFile {
                    locator: loc.clone(),
                    sha256: digest,
                    short_hash: digest.to_hex()[..8].to_owned(),
                    size_bytes: raw.len(),
                    raw_text: raw.into(),
                    doc,
                    description: None,
                    declared_type: None,
                }),
            );
            loc
        };
        let l1 = insert_note(
            &mut snap,
            "a/photon-router.md",
            "# Photon Router\n\nRouting.\n",
        );
        // NB2: note with `# Python Comment` ONLY inside a fenced code block (and single-token stem)
        // must NOT extract the code comment as a title phrase!
        let l_code = insert_note(
            &mut snap,
            "a/snippet.md",
            "```python\n# Secret Code Comment\nprint(1)\n```\n\nBody text.\n",
        );
        let l2 = insert_note(
            &mut snap,
            "b/notes.md",
            "# Field Notes\n\nWe inspected the photon router latency and secret code comment carefully.\n",
        );
        snap.graph = Arc::new(TypedLinkGraph::build(
            vec![l1.clone(), l_code.clone(), l2.clone()],
            &[],
        ));
        let app = App::new(NoopStore, snap);

        // Default `detect_gaps` (include_mentions=false) has exact legacy keys only.
        let def = app.detect_gaps(&HashSet::new(), 15).unwrap();
        let def_obj = def.as_object().unwrap();
        assert!(def_obj.contains_key("detect_gaps"));
        assert!(def_obj.contains_key("generation"));
        assert!(!def_obj.contains_key("unlinked_mentions"));

        // Opt-in `include_mentions=true` returns generation-fenced `unlinked_mentions`.
        let with_m = app
            .detect_gaps_with_options(&HashSet::new(), 15, true, 10, 3)
            .unwrap();
        assert_eq!(with_m["detect_gaps"], def["detect_gaps"]);
        assert_eq!(with_m["generation"], def["generation"]);
        let mentions = with_m["unlinked_mentions"]["mentions"].as_array().unwrap();
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0]["matched_phrase"], "photon router");
        assert_eq!(mentions[0]["finding"]["validity"], "hypothesis");
        assert_eq!(mentions[0]["finding"]["cause_label"], "unlinked_mention");
        assert!(
            !mentions
                .iter()
                .any(|m| m["matched_phrase"] == "secret code comment"),
            "fenced code `# ` comment must never leak as a note title phrase"
        );
    }

    #[test]
    fn t4_record_decision_keep_separate_and_wording_revision_strict_validation() {
        struct RecStore(Mutex<Vec<ReviewDecision>>);
        impl WorkspaceStore for RecStore {
            fn read_exact(
                &self,
                _locator: &Locator,
            ) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                Err(StoreError::NotFound("noop".into()))
            }
            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Err(StoreError::Unsupported("noop".into()))
            }
            fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
                Ok(self.0.lock().unwrap().clone())
            }
            fn record_review_decision(
                &self,
                decision: ReviewDecision,
            ) -> Result<ReviewDecision, StoreError> {
                self.0.lock().unwrap().push(decision.clone());
                Ok(decision)
            }
        }

        let snap = VaultSnapshot {
            generation: Generation(1),
            members: Arc::new(BTreeMap::new()),
            files: BTreeMap::new(),
            registry: Arc::new(SchemaRegistry::default()),
            graph: Arc::new(TypedLinkGraph::build(Vec::new(), &[])),
            search: Arc::new(SearchIndex::build(
                std::iter::empty::<(Locator, &str, &str)>(),
            )),
            diagnostics: Arc::new(Vec::new()),
            path_index: BTreeMap::new(),
            stem_index: BTreeMap::new(),
            indexed_symlinks: BTreeSet::new(),
        };
        let app = App::new(RecStore(Mutex::new(Vec::new())), snap);

        // 1. `keep_separate` with `wording_revision: 3` persists cleanly.
        let mut args = serde_json::Map::new();
        args.insert("target_id".into(), json!("q_1234567890abcdef"));
        args.insert("target_kind".into(), json!("question"));
        args.insert("decision".into(), json!("keep_separate"));
        args.insert("rationale".into(), json!("Distinct domain concepts"));
        args.insert("wording_revision".into(), json!(3));
        let res = app
            .call_read("record_decision", &args)
            .expect("record keep_separate");
        assert_eq!(res["record_decision"]["decision"], json!("keep_separate"));
        assert_eq!(res["record_decision"]["wording_revision"], json!(3));

        // 2. Omitted `wording_revision` is omitted from serialized JSON (`skip_serializing_if`).
        let mut args_none = serde_json::Map::new();
        args_none.insert("target_id".into(), json!("q_0000000000000002"));
        args_none.insert("target_kind".into(), json!("question"));
        args_none.insert("decision".into(), json!("keep_separate"));
        let res_none = app
            .call_read("record_decision", &args_none)
            .expect("record without wording_revision");
        assert!(
            res_none["record_decision"]
                .as_object()
                .unwrap()
                .get("wording_revision")
                .is_none(),
            "wording_revision: None must be omitted on serialization"
        );

        // 3. Invalid `wording_revision` values fail closed (`InvalidArguments`).
        for bad in [
            json!(-1),
            json!(1.5),
            json!("3"),
            json!(true),
            json!(u64::from(u32::MAX) + 1),
        ] {
            let mut bad_args = args_none.clone();
            bad_args.insert("wording_revision".into(), bad.clone());
            let err = app.call_read("record_decision", &bad_args);
            assert!(
                matches!(err, Err(AppError::InvalidArguments(_))),
                "expected InvalidArguments for wording_revision={bad}, got {err:?}"
            );
        }

        // 4. Legacy JSONL line without `wording_revision` deserializes cleanly.
        let legacy: ReviewDecision = serde_json::from_str(
            r#"{"id":"q_old","target_kind":"question","decision":"keep_separate","rationale":"old","decided_at":"unix:1","principal":null}"#,
        )
        .expect("legacy JSONL without wording_revision must deserialize");
        assert_eq!(legacy.wording_revision, None);
        assert_eq!(legacy.decision, "keep_separate");
    }

    #[test]
    fn t6_dedup_cache_generation_fence_repo_isolation_ingest_reuse_and_find_duplicates() {
        struct DedupStore;
        impl WorkspaceStore for DedupStore {
            fn read_exact(
                &self,
                _locator: &Locator,
            ) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                Err(StoreError::NotFound("noop".into()))
            }
            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Err(StoreError::Unsupported("noop".into()))
            }
        }

        let make_snap = |generation: Generation, extra_secret: bool| {
            let mut members = BTreeMap::new();
            members.insert(
                "own".into(),
                MemberMeta {
                    repo: "own".into(),
                    root: "/mem/own".into(),
                    role: "own".into(),
                    deps: Vec::new(),
                },
            );
            members.insert(
                "secret".into(),
                MemberMeta {
                    repo: "secret".into(),
                    root: "/mem/secret".into(),
                    role: "own".into(),
                    deps: Vec::new(),
                },
            );
            let mut snap = VaultSnapshot {
                generation,
                members: Arc::new(members),
                files: BTreeMap::new(),
                registry: Arc::new(SchemaRegistry::default()),
                graph: Arc::new(TypedLinkGraph::build(Vec::new(), &[])),
                search: Arc::new(SearchIndex::build(
                    std::iter::empty::<(Locator, &str, &str)>(),
                )),
                diagnostics: Arc::new(Vec::new()),
                path_index: BTreeMap::new(),
                stem_index: BTreeMap::new(),
                indexed_symlinks: BTreeSet::new(),
            };
            let dup_a = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent startups never clobber a live listener.\n";
            let dup_b = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent daemon startups never clobber a live listener.\n";
            let distinct = "Quantum phase estimation uses inverse Fourier transforms over ancilla qubits to estimate eigenvalues of unitary operators.\n";
            let mut add = |repo: &str, path: &str, body: &str| {
                let loc = Locator::new(repo, path).unwrap();
                let raw = format!("---\ntype: note\ndescription: \"desc\"\n---\n{body}");
                let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
                let sha256 = RevisionDigest::of_bytes(raw.as_bytes());
                let short_hash = tb_contracts::WriteGuardHash::of_bytes(raw.as_bytes()).to_hex();
                snap.path_index
                    .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
                snap.files.insert(
                    loc.clone(),
                    Arc::new(IndexedFile {
                        locator: loc,
                        sha256,
                        short_hash,
                        size_bytes: raw.len(),
                        raw_text: raw.into_boxed_str(),
                        doc,
                        description: Some("desc".into()),
                        declared_type: Some("note".into()),
                    }),
                );
            };
            add("own", "socket-a.md", dup_a);
            add("own", "socket-b.md", dup_b);
            add("own", "quantum.md", distinct);
            add("secret", "secret-socket.md", dup_a);
            if extra_secret {
                add("secret", "secret-socket-2.md", dup_b);
            }
            snap.search =
                Arc::new(SearchIndex::build(snap.files.iter().map(|(l, f)| {
                    (l.clone(), f.body(), f.description.as_deref().unwrap_or(""))
                })));
            snap
        };

        let snap1 = make_snap(Generation(1), false);
        let app = App::new(DedupStore, snap1.clone());

        // 1. Arc::ptr_eq cache hit within the same Generation AND Rule #18 repo isolation.
        let s1 = app.snapshot();
        let idx_own_1 = app.dedup_index_cached(&s1, Some("own"));
        let idx_own_2 = app.dedup_index_cached(&s1, Some("own"));
        assert!(
            Arc::ptr_eq(&idx_own_1, &idx_own_2),
            "dedup_index_cached must return cached Arc within same generation"
        );
        assert_eq!(idx_own_1.len(), 3, "own scope must only index own notes");

        let idx_all = app.dedup_index_cached(&s1, None);
        assert_eq!(idx_all.len(), 4, "unscoped indexes own + secret");
        assert!(!Arc::ptr_eq(&idx_own_1, &idx_all));

        // 2. `find_duplicates` repo-scoped never leaks `secret` repo.
        let (rep_own, gen_own) = app.find_duplicates(Some("own"), 0.65, 50).unwrap();
        assert_eq!(gen_own, Generation(1));
        assert_eq!(
            rep_own.schema_version,
            tb_cognition::DUPLICATES_SCHEMA_VERSION
        );
        assert_eq!(rep_own.repo_filter.as_deref(), Some("own"));
        assert_eq!(rep_own.notes_indexed, 3);
        assert_eq!(rep_own.pairs.len(), 1);
        assert_eq!(rep_own.pairs[0].a.repo, "own");
        assert_eq!(rep_own.pairs[0].b.repo, "own");

        // 3. `ingest_payload` dry-run reuses the exact cached `Arc<MinHashDedupIndex>` for `own`.
        let mut ingest_args = serde_json::Map::new();
        ingest_args.insert("format".into(), json!("md"));
        ingest_args.insert("repo".into(), json!("own"));
        ingest_args.insert("dest".into(), json!("inbox"));
        ingest_args.insert("stem".into(), json!("incoming-socket"));
        ingest_args.insert("dry_run".into(), json!(true));
        ingest_args.insert(
            "content".into(),
            json!(
                "---\ntype: note\ndescription: \"Incoming\"\n---\nAcquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent startups never clobber a live listener.\n"
            ),
        );
        let dry = app
            .ingest_payload(&ingest_args, None)
            .expect("ingest dry_run");
        assert_eq!(dry.payload["ingest"]["dry_run"], json!(true));
        let idx_own_after_ingest = app.dedup_index_cached(&s1, Some("own"));
        assert!(
            Arc::ptr_eq(&idx_own_1, &idx_own_after_ingest),
            "ingest dry-run must reuse cached MinHashDedupIndex"
        );

        // 4. `swap_snapshot` clears cache AND Rule #31 rejects installing stale `s1` into Generation(2).
        let snap2 = make_snap(Generation(2), true);
        app.swap_snapshot(snap2);
        assert!(
            app.dedup_cache.lock().unwrap().is_none(),
            "swap_snapshot must clear dedup_cache immediately"
        );
        let stale_built = app.dedup_index_cached(&s1, Some("own"));
        assert!(
            app.dedup_cache.lock().unwrap().is_none(),
            "Rule #31: stale Generation(1) build must NOT be installed when snapshot is Generation(2)"
        );
        let s2 = app.snapshot();
        let idx_gen2 = app.dedup_index_cached(&s2, Some("own"));
        assert!(!Arc::ptr_eq(&stale_built, &idx_gen2));

        // 5. Fail-closed bounds & unknown repo on `find_duplicates`.
        assert!(matches!(
            app.find_duplicates(None, 0.04, 10),
            Err(AppError::InvalidArguments(_))
        ));
        assert!(matches!(
            app.find_duplicates(None, 1.01, 10),
            Err(AppError::InvalidArguments(_))
        ));
        assert!(matches!(
            app.find_duplicates(None, f64::NAN, 10),
            Err(AppError::InvalidArguments(_))
        ));
        assert!(matches!(
            app.find_duplicates(None, 0.65, 0),
            Err(AppError::InvalidArguments(_))
        ));
        assert!(matches!(
            app.find_duplicates(None, 0.65, 501),
            Err(AppError::InvalidArguments(_))
        ));
        assert!(matches!(
            app.find_duplicates(Some("nonexistent"), 0.65, 10),
            Err(AppError::InvalidArguments(_))
        ));
    }
}
