//! Granted Procedures, Independent Postcondition Verification, and `RunReceipt`
//! (`D09`/`D10`, `U11`/`R15`/`AE15`, clean-room MIT).
//!
//! Core invariant (`SEMANTIC-ACCEPTANCE.md` AE15):
//! `OperationOutcome ≠ Postcondition`.
//! - Source-injected text NEVER confers grants: `required_grants` are checked strictly
//!   against caller-held launch grants (`held_grants`).
//! - `dry_run: true` executes ZERO mutations and returns `operation_outcome = "preview"`,
//!   `postcondition_outcome = "unverified"`, `verified_success = false`.
//! - After committed steps, every [`Postcondition`] is independently verified against disk
//!   (`store.read_exact`) and a reloaded snapshot (`ZeroDiagnostics` / `LinkResolves`).
//! - If all steps commit cleanly but any postcondition fails, `operation_outcome == "committed"`,
//!   `postcondition_outcome == "failed"`, and `verified_success == false`.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tb_cognition::{
    CandidateRoute, ControllerDecision, InvestigationBudget, InvestigationSession,
    TerminationReason,
};
use tb_contracts::{Locator, RevisionDigest, TaskPacket, TaskStatus};

use crate::{App, AppError, LinkResolution, VaultSnapshot, WorkspaceStore};

pub const PROCEDURE_SCHEMA_VERSION: &str = "2brain.procedure/v1";
pub const RUN_RECEIPT_SCHEMA_VERSION: &str = "2brain.run-receipt/v1";
pub const RUN_RECEIPT_HISTORY_SCHEMA_VERSION: &str = "2brain.run-receipt-history/v1";
pub const INVESTIGATION_STEP_SCHEMA_VERSION: &str = "2brain.investigation-step/v1";
/// Maximum number of persisted `RunReceipt` records retained per workspace (`D10`).
pub const MAX_STORED_RUN_RECEIPTS: usize = 1000;

/// Options for evaluating the next bounded investigation step over a persisted [`TaskPacket`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TaskNextStepOptions<'a> {
    pub source_generation: Option<u64>,
    pub policy_digest: &'a str,
    pub cancelled: bool,
}

/// Shared pure-application evaluator for `2brain task next-step` and MCP `tb_task_next_step` (`U8`/`R13`/`CV1`).
///
/// Enforces:
/// - non-empty `route_kind` on every candidate
/// - existence of every declared `scope_repos` member in `snap.members`
/// - content-bound `source_generation` scoped to `pkt.scope_repos` when omitted
/// - sorted `scope_repos` bound into `scope_policy_digest`
/// - unconditional `PendingReconciliation` blocking via `TaskPacket::has_unresolved_pending_operations`
pub fn evaluate_task_next_step(
    snap: &VaultSnapshot,
    pkt: &TaskPacket,
    candidates: &[CandidateRoute],
    opts: TaskNextStepOptions<'_>,
) -> Result<Value, AppError> {
    if let Some((idx, _)) = candidates
        .iter()
        .enumerate()
        .find(|(_, c)| c.route_kind.trim().is_empty())
    {
        return Err(AppError::InvalidArguments(format!(
            "candidates[{idx}].route_kind must be non-empty"
        )));
    }

    for repo in &pkt.scope_repos {
        if !snap.members.contains_key(repo) {
            return Err(AppError::InvalidArguments(format!(
                "task scope_repo '{repo}' does not exist in workspace"
            )));
        }
    }

    let resolved_gen = match opts.source_generation {
        Some(g) => g,
        None => {
            let mut buf = Vec::with_capacity(256);
            buf.extend_from_slice(b"2brain.task-scope-gen/v1\0");
            for (loc, file) in &snap.files {
                if !pkt.scope_repos.is_empty() && !pkt.scope_repos.iter().any(|r| r == &loc.repo) {
                    continue;
                }
                buf.extend_from_slice(&(loc.repo.len() as u64).to_le_bytes());
                buf.extend_from_slice(loc.repo.as_bytes());
                buf.extend_from_slice(&(loc.path.len() as u64).to_le_bytes());
                buf.extend_from_slice(loc.path.as_bytes());
                let hex = file.sha256.to_hex();
                buf.extend_from_slice(hex.as_bytes());
            }
            let digest = RevisionDigest::of_bytes(&buf).to_hex();
            u64::from_str_radix(&digest[..16], 16).unwrap_or(1)
        }
    };

    let base_policy = if opts.policy_digest.trim().is_empty() {
        "policy-local"
    } else {
        opts.policy_digest.trim()
    };

    // Bind sorted `pkt.scope_repos` into `scope_policy_digest` so scope changes always
    // invalidate `rejected_routes` even with explicit `source_generation` (Rule #34).
    let mut sorted_scope = pkt.scope_repos.clone();
    sorted_scope.sort();
    sorted_scope.dedup();
    let effective_policy_digest = if sorted_scope.is_empty() {
        base_policy.to_owned()
    } else {
        format!("{base_policy}|scope={}", sorted_scope.join(","))
    };

    let mut mandatory: Vec<String> = Vec::new();
    mandatory.extend(pkt.unchecked_steps.iter().cloned());
    mandatory.extend(pkt.completed_steps.iter().cloned());
    if mandatory.is_empty() {
        mandatory.extend(
            pkt.obligations
                .iter()
                .map(|o| format!("{}={}", o.key, o.value)),
        );
    }

    // TaskBudget tracks actions and tokens, not raw RPC call counts; keep calls unbounded
    // so `estimated_calls > remaining_actions` does not trigger false `BudgetExhausted` (Rule #34).
    let budget = InvestigationBudget {
        max_actions: pkt.budget.max_actions,
        max_calls: u32::MAX,
        max_tokens: pkt.budget.max_tokens,
        spent_actions: pkt.budget.spent_actions,
        spent_calls: 0,
        spent_tokens: pkt.budget.spent_tokens,
    };

    let mut session = InvestigationSession::new(
        pkt.task_id.clone(),
        pkt.criterion_revision.clone(),
        effective_policy_digest,
        resolved_gen,
        mandatory,
        budget,
    );
    let unchecked_set: HashSet<&str> = pkt.unchecked_steps.iter().map(String::as_str).collect();
    for step in &pkt.completed_steps {
        if !unchecked_set.contains(step.as_str()) {
            session.resolved_obligations.insert(step.clone());
        }
    }
    for fp in &pkt.rejected_routes {
        session.exhausted_routes.insert(fp.clone());
    }
    session.pending_reconciliation = pkt.has_unresolved_pending_operations();

    let effective_cancelled = opts.cancelled || pkt.status == TaskStatus::Cancelled;
    let decision = if session.pending_reconciliation {
        session.decide_next(candidates, effective_cancelled)
    } else if pkt.status == TaskStatus::Completed && !effective_cancelled {
        ControllerDecision::Stop(TerminationReason::CriterionMet)
    } else {
        session.decide_next(candidates, effective_cancelled)
    };

    let payload = match &decision {
        ControllerDecision::Execute { route, fingerprint } => json!({
            "schema_version": INVESTIGATION_STEP_SCHEMA_VERSION,
            "task_id": pkt.task_id,
            "task_revision": pkt.revision,
            "source_generation": resolved_gen,
            "decision": "execute",
            "route": route,
            "fingerprint": fingerprint,
            "active_obligations": pkt.obligations,
            "unmet_obligations": session.unmet_obligations(),
            "budget": session.budget,
        }),
        ControllerDecision::Stop(reason) => json!({
            "schema_version": INVESTIGATION_STEP_SCHEMA_VERSION,
            "task_id": pkt.task_id,
            "task_revision": pkt.revision,
            "source_generation": resolved_gen,
            "decision": "stop",
            "stop_reason": reason,
            "active_obligations": pkt.obligations,
            "unmet_obligations": session.unmet_obligations(),
            "budget": session.budget,
        }),
    };
    Ok(payload)
}

/// Repository access restrictions enforced atomically inside [`TaskStorePort::checkpoint_task`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TaskScopeGuard {
    pub allowed_repos: Vec<String>,
    pub revoked_repos: Vec<String>,
}

impl TaskScopeGuard {
    #[must_use]
    pub fn has_restrictions(&self) -> bool {
        !self.allowed_repos.is_empty() || !self.revoked_repos.is_empty()
    }

    #[must_use]
    pub fn is_repo_revoked(&self, repo: &str) -> bool {
        if self.revoked_repos.iter().any(|r| r == repo) {
            return true;
        }
        !self.allowed_repos.is_empty() && !self.allowed_repos.iter().any(|r| r == repo)
    }

    pub fn check_scope(&self, scope_repos: &[String], label: &str) -> Result<(), AppError> {
        if !self.has_restrictions() {
            return Ok(());
        }
        if scope_repos.is_empty() {
            return Err(AppError::InvalidArguments(format!(
                "policy/revoked: {label} task packet has empty scope_repos while repository restrictions are active"
            )));
        }
        for repo in scope_repos {
            if self.is_repo_revoked(repo) {
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: {label} task packet references revoked repository '{repo}'"
                )));
            }
        }
        Ok(())
    }
}

/// Driven port for durable [`TaskPacket`] persistence (`D08`/`U10`/`R17`).
pub trait TaskStorePort: Send + Sync {
    fn create_task(&self, packet: TaskPacket) -> Result<TaskPacket, AppError>;
    fn load_task(&self, task_id: &str) -> Result<TaskPacket, AppError>;
    fn list_tasks(&self) -> Result<Vec<TaskPacket>, AppError>;
    fn checkpoint_task(
        &self,
        task_id: &str,
        expected_revision: u64,
        next: TaskPacket,
        allow_drop_critical: bool,
        scope_guard: Option<&TaskScopeGuard>,
    ) -> Result<TaskPacket, AppError>;
}

/// Declarative granted procedure (`D09`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcedureSpec {
    pub schema_version: String,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub required_grants: Vec<String>,
    #[serde(default)]
    pub dry_run: bool,
    pub steps: Vec<ProcedureStep>,
    #[serde(default)]
    pub postconditions: Vec<Postcondition>,
}

/// Single step inside a [`ProcedureSpec`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ProcedureStep {
    CreateFile {
        repo: String,
        path: String,
        content: String,
        #[serde(default)]
        request_id: Option<String>,
    },
    WriteFile {
        repo: String,
        path: String,
        expected_hash: String,
        content: String,
        #[serde(default)]
        request_id: Option<String>,
    },
    EditFile {
        repo: String,
        path: String,
        expected_hash: String,
        old_str: String,
        new_str: String,
        #[serde(default)]
        request_id: Option<String>,
    },
}

/// Independent post-execution assertion verified directly against disk/snapshot (`R15`/`AE15`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Postcondition {
    FileExists {
        repo: String,
        path: String,
    },
    ContainsText {
        repo: String,
        path: String,
        needle: String,
    },
    NotContainsText {
        repo: String,
        path: String,
        needle: String,
    },
    Sha256Matches {
        repo: String,
        path: String,
        expected_sha256: String,
    },
    ZeroDiagnostics {
        repo: String,
        path: String,
    },
    LinkResolves {
        repo: String,
        path: String,
        target: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OperationStepResult {
    pub index: usize,
    pub op: String,
    pub target: String,
    pub status: String,
    pub commit: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PostconditionResult {
    pub index: usize,
    pub kind: String,
    pub target: String,
    pub status: String,
    pub detail: String,
}

/// Immutable receipt separating operation outcome from independent postcondition verification (`D10`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunReceipt {
    pub schema_version: String,
    pub procedure_id: String,
    pub dry_run: bool,
    /// `"committed" | "preview" | "failed" | "unknown"`
    pub operation_outcome: String,
    /// `"verified" | "failed" | "unverified"`
    pub postcondition_outcome: String,
    /// `true` iff `!dry_run && operation_outcome == "committed" && postcondition_outcome == "verified"`.
    pub verified_success: bool,
    pub steps: Vec<OperationStepResult>,
    pub postconditions: Vec<PostconditionResult>,
    pub receipt_sha256: String,
    /// Monotonic Unix millisecond timestamp assigned when durably persisted (`None` for dry-run/unpersisted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_unix_ms: Option<u64>,
    /// `true` iff this receipt was durably persisted to the workspace run receipt store.
    #[serde(default)]
    pub persisted: bool,
}

impl RunReceipt {
    /// Compute the deterministic SHA-256 content digest of this receipt independent of
    /// storage-assigned fields (`receipt_sha256`, `recorded_unix_ms`, `persisted`).
    #[must_use]
    pub fn compute_content_sha256(&self) -> String {
        let mut canonical = self.clone();
        canonical.receipt_sha256.clear();
        canonical.recorded_unix_ms = None;
        canonical.persisted = false;
        let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
        RevisionDigest::of_bytes(&bytes).to_hex()
    }

    /// Validate all structural, semantic, and content-digest invariants required BEFORE
    /// persisting a receipt (independent of storage-assigned `recorded_unix_ms` / `persisted`).
    pub fn validate_for_persistence(&self) -> Result<(), String> {
        if self.schema_version != RUN_RECEIPT_SCHEMA_VERSION {
            return Err(format!(
                "unsupported run receipt schema_version '{}' (expected '{RUN_RECEIPT_SCHEMA_VERSION}')",
                self.schema_version
            ));
        }
        if self.procedure_id.trim().is_empty() {
            return Err("run receipt 'procedure_id' must be non-empty".into());
        }
        if self.dry_run {
            return Err("dry_run receipts must not be persisted".into());
        }
        if !matches!(
            self.operation_outcome.as_str(),
            "committed" | "failed" | "unknown"
        ) {
            return Err(format!(
                "invalid persisted operation_outcome '{}'",
                self.operation_outcome
            ));
        }
        if !matches!(
            self.postcondition_outcome.as_str(),
            "verified" | "failed" | "unverified"
        ) {
            return Err(format!(
                "invalid persisted postcondition_outcome '{}'",
                self.postcondition_outcome
            ));
        }
        let expected_verified = !self.dry_run
            && self.operation_outcome == "committed"
            && self.postcondition_outcome == "verified";
        if self.verified_success != expected_verified {
            return Err(format!(
                "inconsistent verified_success={} (expected {expected_verified})",
                self.verified_success
            ));
        }
        if self.receipt_sha256.len() != 64
            || !self
                .receipt_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("receipt_sha256 must be 64 lowercase hex characters".into());
        }
        let expected_sha = self.compute_content_sha256();
        if self.receipt_sha256 != expected_sha {
            return Err(format!(
                "receipt_sha256 mismatch (tampered receipt): stored='{}' computed='{expected_sha}'",
                self.receipt_sha256
            ));
        }
        Ok(())
    }

    /// Validate all structural, semantic, and content-digest invariants for a persisted receipt.
    pub fn validate_persisted(&self) -> Result<(), String> {
        self.validate_for_persistence()?;
        if self.recorded_unix_ms.is_none() || !self.persisted {
            return Err("persisted receipt must have persisted=true and recorded_unix_ms".into());
        }
        Ok(())
    }
}

/// Paginated history envelope for persisted [`RunReceipt`]s (`2brain.run-receipt-history/v1`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RunReceiptHistory {
    pub schema_version: String,
    pub total: usize,
    pub limit: usize,
    pub truncated: bool,
    pub receipts: Vec<RunReceipt>,
}

/// Driven port for durable [`RunReceipt`] (`D10`) persistence and inspection (`U11`/`R15`/`G4`).
pub trait RunReceiptStorePort: Send + Sync {
    /// Pre-effect read-only readiness probe (must NEVER create directories or mutate disk).
    fn check_ready(&self) -> Result<(), AppError> {
        Ok(())
    }
    /// Atomically persist a non-`dry_run` [`RunReceipt`], returning the saved receipt with
    /// monotonic `recorded_unix_ms` and `persisted = true`.
    fn record_receipt(&self, receipt: RunReceipt) -> Result<RunReceipt, AppError>;
    /// List up to `limit` (`1..=MAX_STORED_RUN_RECEIPTS`) persisted receipts ordered newest-first.
    ///
    /// Implementations MUST validate directory confinement, regular-file types, and canonical
    /// filename format across all entries, while full JSON/size/SHA-256 content verification is
    /// bounded to the newest `limit` returned receipts so pagination remains O(`limit`).
    fn list_receipts(&self, limit: usize) -> Result<RunReceiptHistory, AppError>;
}

impl ProcedureSpec {
    pub fn validate(&self) -> Result<(), AppError> {
        if self.schema_version != PROCEDURE_SCHEMA_VERSION {
            return Err(AppError::InvalidArguments(format!(
                "unsupported procedure schema_version '{}' (expected '{PROCEDURE_SCHEMA_VERSION}')",
                self.schema_version
            )));
        }
        if self.id.trim().is_empty() {
            return Err(AppError::InvalidArguments(
                "procedure 'id' must be non-empty".into(),
            ));
        }
        if self.steps.is_empty() {
            return Err(AppError::InvalidArguments(
                "procedure must contain at least one step".into(),
            ));
        }
        Ok(())
    }
}

impl<W: WorkspaceStore> App<W> {
    /// Inspect persisted [`RunReceipt`] history ordered newest-first (`D10`/`U11`/`R15`).
    pub fn procedure_history(&self, limit: usize) -> Result<RunReceiptHistory, AppError> {
        if limit == 0 || limit > MAX_STORED_RUN_RECEIPTS {
            return Err(AppError::InvalidArguments(format!(
                "invalid 'limit' ({limit}): expected 1..={MAX_STORED_RUN_RECEIPTS}"
            )));
        }
        let store = self
            .run_receipt_store
            .as_ref()
            .ok_or_else(|| AppError::Unsupported("run receipt store not attached".into()))?;
        store.list_receipts(limit)
    }
}

impl<W: WorkspaceStore + 'static> App<W> {
    /// Execute a granted [`ProcedureSpec`], strictly separating operation outcome from
    /// independently observed [`Postcondition`]s (`D09`/`D10`/`R15`/`AE15`).
    pub fn run_procedure(
        &self,
        spec: &ProcedureSpec,
        held_grants: &[&str],
    ) -> Result<RunReceipt, AppError> {
        self.run_procedure_scoped(spec, held_grants, None)
    }

    /// Execute a granted [`ProcedureSpec`] with optional Rule #18 repository scope confinement.
    ///
    /// When `scope_repo` is `Some(allowed)`, every step, every postcondition target, and every
    /// `Postcondition::LinkResolves` wikilink resolution is strictly restricted to `allowed`.
    pub fn run_procedure_scoped(
        &self,
        spec: &ProcedureSpec,
        held_grants: &[&str],
        scope_repo: Option<&str>,
    ) -> Result<RunReceipt, AppError> {
        spec.validate()?;

        // 0. Fail-closed Rule #18 scope check across all steps and postconditions.
        if let Some(allowed) = scope_repo {
            for step in &spec.steps {
                let repo = match step {
                    ProcedureStep::CreateFile { repo, .. }
                    | ProcedureStep::WriteFile { repo, .. }
                    | ProcedureStep::EditFile { repo, .. } => repo.as_str(),
                };
                if repo != allowed {
                    return Err(AppError::InvalidArguments(format!(
                        "policy/revoked: procedure step targets repository '{repo}' outside scope '{allowed}'"
                    )));
                }
            }
            for pc in &spec.postconditions {
                let repo = match pc {
                    Postcondition::FileExists { repo, .. }
                    | Postcondition::ContainsText { repo, .. }
                    | Postcondition::NotContainsText { repo, .. }
                    | Postcondition::Sha256Matches { repo, .. }
                    | Postcondition::ZeroDiagnostics { repo, .. }
                    | Postcondition::LinkResolves { repo, .. } => repo.as_str(),
                };
                if repo != allowed {
                    return Err(AppError::InvalidArguments(format!(
                        "policy/revoked: procedure postcondition targets repository '{repo}' outside scope '{allowed}'"
                    )));
                }
                if let Postcondition::LinkResolves { target, .. } = pc
                    && let Some((_, explicit_repo)) = target.split_once("::")
                    && explicit_repo.trim() != allowed
                {
                    let trimmed = explicit_repo.trim();
                    return Err(AppError::InvalidArguments(format!(
                        "policy/revoked: LinkResolves target '{target}' references repository '{trimmed}' outside scope '{allowed}'"
                    )));
                }
            }
        }

        // 1. Fail-closed launch/authority grant check (never conferred by note content).
        for req in &spec.required_grants {
            if !held_grants.iter().any(|g| g.eq_ignore_ascii_case(req)) {
                return Err(AppError::InvalidArguments(format!(
                    "policy/launch_grant: procedure '{}' requires missing grant '{req}'",
                    spec.id
                )));
            }
        }

        // 2. Preview mode makes ZERO mutations and leaves postconditions explicitly unverified.
        if spec.dry_run {
            let step_results: Vec<OperationStepResult> = spec
                .steps
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let (op, target) = step_label(s);
                    OperationStepResult {
                        index: i,
                        op: op.to_owned(),
                        target,
                        status: "preview".to_owned(),
                        commit: None,
                        error: None,
                    }
                })
                .collect();
            let post_results: Vec<PostconditionResult> = spec
                .postconditions
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let (kind, target) = postcondition_label(p);
                    PostconditionResult {
                        index: i,
                        kind: kind.to_owned(),
                        target,
                        status: "unverified".to_owned(),
                        detail: "dry_run preview did not execute mutations".to_owned(),
                    }
                })
                .collect();
            return Ok(finalize_receipt(
                &spec.id,
                true,
                "preview",
                "unverified",
                step_results,
                post_results,
            ));
        }

        // 2b. Pre-effect readiness gate (Rule #18): fail closed before step 0 if `runs/` or
        //     `runs.lock` is symlinked or hostile, making zero workspace mutations.
        if let Some(ref rs) = self.run_receipt_store {
            rs.check_ready()?;
        }

        // 3. Execute steps in order; stop on first failure.
        let mut step_results = Vec::with_capacity(spec.steps.len());
        let mut op_outcome = "committed";
        for (idx, step) in spec.steps.iter().enumerate() {
            let (op, target) = step_label(step);
            let res = match step {
                ProcedureStep::CreateFile {
                    repo,
                    path,
                    content,
                    request_id,
                } => Locator::new(repo, path)
                    .map_err(|e| AppError::InvalidArguments(e.to_string()))
                    .and_then(|loc| {
                        self.create_file_scoped(&loc, content, request_id.as_deref(), scope_repo)
                    }),
                ProcedureStep::WriteFile {
                    repo,
                    path,
                    expected_hash,
                    content,
                    request_id,
                } => Locator::new(repo, path)
                    .map_err(|e| AppError::InvalidArguments(e.to_string()))
                    .and_then(|loc| {
                        self.write_file_scoped(
                            &loc,
                            expected_hash,
                            content,
                            request_id.as_deref(),
                            scope_repo,
                        )
                    }),
                ProcedureStep::EditFile {
                    repo,
                    path,
                    expected_hash,
                    old_str,
                    new_str,
                    request_id,
                } => Locator::new(repo, path)
                    .map_err(|e| AppError::InvalidArguments(e.to_string()))
                    .and_then(|loc| {
                        self.edit_file_scoped(
                            &loc,
                            expected_hash,
                            old_str,
                            new_str,
                            request_id.as_deref(),
                            scope_repo,
                        )
                    }),
            };
            match res {
                Ok(outcome) => {
                    let commit = outcome
                        .payload
                        .as_object()
                        .and_then(|m| m.get(op))
                        .and_then(|v| v.get("commit"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    step_results.push(OperationStepResult {
                        index: idx,
                        op: op.to_owned(),
                        target,
                        status: "committed".to_owned(),
                        commit,
                        error: None,
                    });
                }
                Err(err) => {
                    let is_unknown = err.is_post_effect();
                    op_outcome = if is_unknown { "unknown" } else { "failed" };
                    step_results.push(OperationStepResult {
                        index: idx,
                        op: op.to_owned(),
                        target,
                        status: if is_unknown {
                            "unknown".to_owned()
                        } else {
                            "failed".to_owned()
                        },
                        commit: None,
                        error: Some(err.to_string()),
                    });
                    break;
                }
            }
        }

        let receipt = if op_outcome != "committed" {
            let skip_reason = if op_outcome == "unknown" {
                "skipped: prior step returned outcome_unknown and requires reconciliation"
            } else {
                "skipped because an earlier step failed"
            };
            let post_results: Vec<PostconditionResult> = spec
                .postconditions
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let (kind, target) = postcondition_label(p);
                    PostconditionResult {
                        index: i,
                        kind: kind.to_owned(),
                        target,
                        status: "unverified".to_owned(),
                        detail: skip_reason.to_owned(),
                    }
                })
                .collect();
            finalize_receipt(
                &spec.id,
                false,
                op_outcome,
                "unverified",
                step_results,
                post_results,
            )
        } else if spec.postconditions.is_empty() {
            // 4. Independent Postcondition Verification (re-reads disk & requires fresh snapshot).
            finalize_receipt(
                &spec.id,
                false,
                "committed",
                "unverified",
                step_results,
                Vec::new(),
            )
        } else {
            let needs_snapshot = spec.postconditions.iter().any(|pc| {
                matches!(
                    pc,
                    Postcondition::ZeroDiagnostics { .. } | Postcondition::LinkResolves { .. }
                )
            });
            let refreshed_snap = if needs_snapshot {
                match self.reload_full_serialized() {
                    Ok(Some(fresh)) => Ok(fresh),
                    Ok(None) => Err("snapshot reload unsupported by store".to_owned()),
                    Err(e) => Err(format!("snapshot reload failed: {e}")),
                }
            } else {
                Ok(self.snapshot())
            };

            let mut post_results = Vec::with_capacity(spec.postconditions.len());
            let mut any_failed = false;
            let mut any_unverified = false;
            for (idx, pc) in spec.postconditions.iter().enumerate() {
                let (kind, target) = postcondition_label(pc);
                let (status, detail): (&str, String) = match pc {
                    Postcondition::FileExists { repo, path } => match Locator::new(repo, path) {
                        Ok(loc) => match self.store.read_exact(&loc) {
                            Ok((_, rec)) => (
                                "verified",
                                format!("exists (sha256={})", rec.sha256.to_hex()),
                            ),
                            Err(e) => ("failed", format!("missing or unreadable: {e}")),
                        },
                        Err(e) => ("failed", e.to_string()),
                    },
                    Postcondition::ContainsText { repo, path, needle } => {
                        match Locator::new(repo, path) {
                            Ok(loc) => match self.store.read_exact(&loc) {
                                Ok((bytes, _)) => match std::str::from_utf8(&bytes) {
                                    Ok(txt) if txt.contains(needle.as_str()) => (
                                        "verified",
                                        format!(
                                            "found required substring ({} chars)",
                                            needle.len()
                                        ),
                                    ),
                                    Ok(_) => (
                                        "failed",
                                        format!("required substring '{needle}' not found"),
                                    ),
                                    Err(_) => ("failed", "file is not valid UTF-8".to_owned()),
                                },
                                Err(e) => ("failed", format!("read failed: {e}")),
                            },
                            Err(e) => ("failed", e.to_string()),
                        }
                    }
                    Postcondition::NotContainsText { repo, path, needle } => {
                        match Locator::new(repo, path) {
                            Ok(loc) => match self.store.read_exact(&loc) {
                                Ok((bytes, _)) => match std::str::from_utf8(&bytes) {
                                    Ok(txt) if !txt.contains(needle.as_str()) => {
                                        ("verified", "forbidden substring absent".to_owned())
                                    }
                                    Ok(_) => (
                                        "failed",
                                        format!("forbidden substring '{needle}' still present"),
                                    ),
                                    Err(_) => ("failed", "file is not valid UTF-8".to_owned()),
                                },
                                Err(e) => ("failed", format!("read failed: {e}")),
                            },
                            Err(e) => ("failed", e.to_string()),
                        }
                    }
                    Postcondition::Sha256Matches {
                        repo,
                        path,
                        expected_sha256,
                    } => match Locator::new(repo, path) {
                        Ok(loc) => match self.store.read_exact(&loc) {
                            Ok((_, rec)) => {
                                let actual = rec.sha256.to_hex();
                                if actual.eq_ignore_ascii_case(expected_sha256) {
                                    ("verified", format!("sha256 matched {actual}"))
                                } else {
                                    (
                                        "failed",
                                        format!(
                                            "sha256 mismatch: expected={expected_sha256} actual={actual}"
                                        ),
                                    )
                                }
                            }
                            Err(e) => ("failed", format!("read failed: {e}")),
                        },
                        Err(e) => ("failed", e.to_string()),
                    },
                    Postcondition::ZeroDiagnostics { repo, path } => match &refreshed_snap {
                        Err(reason) => ("unverified", reason.clone()),
                        Ok(snap) => match Locator::new(repo, path) {
                            Err(e) => ("failed", e.to_string()),
                            Ok(loc) => {
                                if !snap.files.contains_key(&loc) {
                                    (
                                        "failed",
                                        format!(
                                            "file '{}/{}' does not exist in refreshed snapshot",
                                            loc.repo, loc.path
                                        ),
                                    )
                                } else {
                                    let count = snap
                                        .diagnostics
                                        .iter()
                                        .filter(|d| d.repo == *repo && d.path == *path)
                                        .count();
                                    if count == 0 {
                                        (
                                            "verified",
                                            "0 schema diagnostics on existing file".to_owned(),
                                        )
                                    } else {
                                        (
                                            "failed",
                                            format!("found {count} schema diagnostic(s) on file"),
                                        )
                                    }
                                }
                            }
                        },
                    },
                    Postcondition::LinkResolves { repo, path, target } => match &refreshed_snap {
                        Err(reason) => ("unverified", reason.clone()),
                        Ok(snap) => match Locator::new(repo, path) {
                            Err(e) => ("failed", e.to_string()),
                            Ok(loc) => match snap.files.get(&loc) {
                                None => (
                                    "failed",
                                    format!(
                                        "source file '{}/{}' does not exist in refreshed snapshot",
                                        loc.repo, loc.path
                                    ),
                                ),
                                Some(file) => {
                                    let matched_link = file.doc.wikilinks.iter().find(|w| {
                                        let qualified = match &w.repo {
                                            Some(r) => format!("{}::{r}", w.target),
                                            None => w.target.clone(),
                                        };
                                        w.target == *target || qualified == *target
                                    });
                                    match matched_link {
                                        None => (
                                            "failed",
                                            format!(
                                                "source file '{}/{}' does not contain wikilink to '{target}'",
                                                loc.repo, loc.path
                                            ),
                                        ),
                                        Some(wl) => {
                                            if let Some(allowed) = scope_repo
                                                && wl.repo.as_deref().is_some_and(|r| r != allowed)
                                            {
                                                (
                                                    "failed",
                                                    format!(
                                                        "policy/revoked: wikilink target '{target}' resolves outside scope '{allowed}'"
                                                    ),
                                                )
                                            } else {
                                                match snap.resolve_link(
                                                    &loc.repo,
                                                    &wl.target,
                                                    wl.repo.as_deref(),
                                                ) {
                                                    LinkResolution::Resolved(dest)
                                                        if scope_repo.is_none_or(|allowed| {
                                                            dest.repo == allowed
                                                        }) =>
                                                    {
                                                        (
                                                            "verified",
                                                            format!(
                                                                "resolved to {}/{}",
                                                                dest.repo, dest.path
                                                            ),
                                                        )
                                                    }
                                                    LinkResolution::Resolved(_) => (
                                                        "failed",
                                                        format!(
                                                            "unresolved link target '{target}'"
                                                        ),
                                                    ),
                                                    LinkResolution::Ambiguous(c) => {
                                                        let scoped: Vec<Locator> = c
                                                            .into_iter()
                                                            .filter(|cand| {
                                                                scope_repo.is_none_or(|allowed| {
                                                                    cand.repo == allowed
                                                                })
                                                            })
                                                            .collect();
                                                        match scoped.len() {
                                                            0 => (
                                                                "failed",
                                                                format!(
                                                                    "unresolved link target '{target}'"
                                                                ),
                                                            ),
                                                            1 => (
                                                                "verified",
                                                                format!(
                                                                    "resolved to {}/{}",
                                                                    scoped[0].repo, scoped[0].path
                                                                ),
                                                            ),
                                                            n => (
                                                                "failed",
                                                                format!(
                                                                    "ambiguous link ({n} candidates)"
                                                                ),
                                                            ),
                                                        }
                                                    }
                                                    LinkResolution::Unresolved => (
                                                        "failed",
                                                        format!(
                                                            "unresolved link target '{target}'"
                                                        ),
                                                    ),
                                                }
                                            }
                                        }
                                    }
                                }
                            },
                        },
                    },
                };
                match status {
                    "failed" => any_failed = true,
                    "unverified" => any_unverified = true,
                    _ => {}
                }
                post_results.push(PostconditionResult {
                    index: idx,
                    kind: kind.to_owned(),
                    target,
                    status: status.to_owned(),
                    detail,
                });
            }

            let post_outcome = if any_failed {
                "failed"
            } else if any_unverified {
                "unverified"
            } else {
                "verified"
            };
            finalize_receipt(
                &spec.id,
                false,
                "committed",
                post_outcome,
                step_results,
                post_results,
            )
        };

        // 5. Persist ALL non-dry-run RunReceipts (committed, failed, unknown).
        //    Rule #7 / #19: never emit a pre-effect error after disk mutation; escalate to
        //    OutcomeUnknown naming the receipt_sha256 if any step committed or went unknown.
        if let Some(ref rs) = self.run_receipt_store {
            let mutated = receipt
                .steps
                .iter()
                .any(|s| s.status == "committed" || s.status == "unknown");
            let op_out = receipt.operation_outcome.clone();
            let sha = receipt.receipt_sha256.clone();
            match rs.record_receipt(receipt) {
                Ok(saved) => return Ok(saved),
                Err(err) => {
                    if mutated {
                        return Err(AppError::OutcomeUnknown(format!(
                            "procedure '{}' mutated workspace (operation_outcome={op_out}, receipt={sha}) but persisting RunReceipt failed: {err}",
                            spec.id
                        )));
                    }
                    return Err(err);
                }
            }
        }
        Ok(receipt)
    }
}

fn step_label(step: &ProcedureStep) -> (&'static str, String) {
    match step {
        ProcedureStep::CreateFile { repo, path, .. } => ("create_file", format!("{repo}/{path}")),
        ProcedureStep::WriteFile { repo, path, .. } => ("write_file", format!("{repo}/{path}")),
        ProcedureStep::EditFile { repo, path, .. } => ("edit_file", format!("{repo}/{path}")),
    }
}

fn postcondition_label(pc: &Postcondition) -> (&'static str, String) {
    match pc {
        Postcondition::FileExists { repo, path } => ("file_exists", format!("{repo}/{path}")),
        Postcondition::ContainsText { repo, path, .. } => {
            ("contains_text", format!("{repo}/{path}"))
        }
        Postcondition::NotContainsText { repo, path, .. } => {
            ("not_contains_text", format!("{repo}/{path}"))
        }
        Postcondition::Sha256Matches { repo, path, .. } => {
            ("sha256_matches", format!("{repo}/{path}"))
        }
        Postcondition::ZeroDiagnostics { repo, path } => {
            ("zero_diagnostics", format!("{repo}/{path}"))
        }
        Postcondition::LinkResolves { repo, path, target } => {
            ("link_resolves", format!("{repo}/{path} -> {target}"))
        }
    }
}

fn finalize_receipt(
    procedure_id: &str,
    dry_run: bool,
    operation_outcome: &str,
    postcondition_outcome: &str,
    steps: Vec<OperationStepResult>,
    postconditions: Vec<PostconditionResult>,
) -> RunReceipt {
    let verified_success =
        !dry_run && operation_outcome == "committed" && postcondition_outcome == "verified";
    let mut receipt = RunReceipt {
        schema_version: RUN_RECEIPT_SCHEMA_VERSION.to_owned(),
        procedure_id: procedure_id.to_owned(),
        dry_run,
        operation_outcome: operation_outcome.to_owned(),
        postcondition_outcome: postcondition_outcome.to_owned(),
        verified_success,
        steps,
        postconditions,
        receipt_sha256: String::new(),
        recorded_unix_ms: None,
        persisted: false,
    };
    receipt.receipt_sha256 = receipt.compute_content_sha256();
    receipt
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use tb_contracts::{CasVerified, EvidenceReceipt, Generation, WriteGuardHash, WriteIntent};

    use super::*;
    use crate::{MutationReceipt, StoreError, VaultSnapshot};

    struct MemStore {
        files: Mutex<BTreeMap<Locator, Vec<u8>>>,
    }

    impl MemStore {
        fn new() -> Self {
            Self {
                files: Mutex::new(BTreeMap::new()),
            }
        }
    }

    impl WorkspaceStore for MemStore {
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("memstore".into()))
        }
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            let guard = self.files.lock().unwrap();
            let bytes = guard
                .get(locator)
                .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?
                .clone();
            let rec = EvidenceReceipt {
                locator: locator.clone(),
                sha256: RevisionDigest::of_bytes(&bytes),
                write_guard: WriteGuardHash::of_bytes(&bytes),
                total_bytes: bytes.len(),
                byte_start: 0,
                byte_end: bytes.len(),
                truncated: false,
                generation: Generation(1),
            };
            Ok((bytes, rec))
        }

        fn create_file(
            &self,
            locator: &Locator,
            content: &str,
            _commit_msg: &str,
        ) -> Result<MutationReceipt, StoreError> {
            let mut guard = self.files.lock().unwrap();
            if guard.contains_key(locator) {
                return Err(StoreError::AlreadyExists(locator.path.clone()));
            }
            let bytes = content.as_bytes().to_vec();
            let sha = RevisionDigest::of_bytes(&bytes).to_hex();
            let hash = WriteGuardHash::of_bytes(&bytes).to_hex();
            guard.insert(locator.clone(), bytes);
            Ok(MutationReceipt {
                repo: locator.repo.clone(),
                path: locator.path.clone(),
                sha256: sha,
                hash,
                commit: Some("deadbeef".to_owned()),
            })
        }
    }

    #[test]
    fn procedure_enforces_grants_preview_and_separates_commit_from_postcondition() {
        let app = App::new(MemStore::new(), VaultSnapshot::empty());

        // 1. Missing required grant fails closed.
        let spec = ProcedureSpec {
            schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
            id: "proc-1".to_owned(),
            title: "Create checklist".to_owned(),
            required_grants: vec!["mutations".to_owned(), "procedures".to_owned()],
            dry_run: false,
            steps: vec![ProcedureStep::CreateFile {
                repo: "vault".to_owned(),
                path: "notes/out.md".to_owned(),
                content: "---\ndescription: Out\n---\nActual body.\n".to_owned(),
                request_id: None,
            }],
            postconditions: vec![Postcondition::ContainsText {
                repo: "vault".to_owned(),
                path: "notes/out.md".to_owned(),
                needle: "EXPECTED_ARTIFACT_TOKEN".to_owned(),
            }],
        };
        let err = app.run_procedure(&spec, &["mutations"]).unwrap_err();
        assert!(err.to_string().contains("launch_grant"));

        // 2. Preview makes ZERO mutations and leaves postconditions unverified.
        let mut preview_spec = spec.clone();
        preview_spec.dry_run = true;
        let preview = app
            .run_procedure(&preview_spec, &["mutations", "procedures"])
            .unwrap();
        assert_eq!(preview.operation_outcome, "preview");
        assert_eq!(preview.postcondition_outcome, "unverified");
        assert!(!preview.verified_success);
        assert!(
            app.store
                .read_exact(&Locator::new("vault", "notes/out.md").unwrap())
                .is_err()
        );

        // 3. Committed step with WRONG artifact -> operation_outcome="committed"
        //    but postcondition_outcome="failed" and verified_success=false (AE15!).
        let failed_post = app
            .run_procedure(&spec, &["mutations", "procedures"])
            .unwrap();
        assert_eq!(failed_post.operation_outcome, "committed");
        assert_eq!(failed_post.postcondition_outcome, "failed");
        assert!(!failed_post.verified_success);
        assert_eq!(failed_post.receipt_sha256.len(), 64);

        // 4. Matching postcondition -> verified_success=true!
        let mut good_spec = spec;
        good_spec.steps = vec![ProcedureStep::CreateFile {
            repo: "vault".to_owned(),
            path: "notes/good.md".to_owned(),
            content: "---\ndescription: Good\n---\nContains EXPECTED_ARTIFACT_TOKEN.\n".to_owned(),
            request_id: None,
        }];
        good_spec.postconditions = vec![
            Postcondition::FileExists {
                repo: "vault".to_owned(),
                path: "notes/good.md".to_owned(),
            },
            Postcondition::ContainsText {
                repo: "vault".to_owned(),
                path: "notes/good.md".to_owned(),
                needle: "EXPECTED_ARTIFACT_TOKEN".to_owned(),
            },
        ];
        let verified = app
            .run_procedure(&good_spec, &["mutations", "procedures"])
            .unwrap();
        assert_eq!(verified.operation_outcome, "committed");
        assert_eq!(verified.postcondition_outcome, "verified");
        assert!(verified.verified_success);
    }

    #[test]
    fn evaluate_task_next_step_matches_cli_and_reopens_on_content_change() {
        use crate::{IndexedFile, MemberMeta, VaultSnapshot};
        use tb_contracts::{
            PendingOperationRef, TASK_PACKET_SCHEMA_VERSION, TaskBudget, TaskObligation,
        };

        let make_snap = |body: &str| {
            let loc = Locator::new("vault", "notes/a.md").unwrap();
            let doc = tb_syntax::parse_document(body.as_bytes()).unwrap();
            let sha = RevisionDigest::of_bytes(body.as_bytes());
            let mut files = BTreeMap::new();
            files.insert(
                loc.clone(),
                Arc::new(IndexedFile {
                    locator: loc,
                    size_bytes: body.len(),
                    raw_text: body.into(),
                    sha256: sha,
                    short_hash: WriteGuardHash::of_bytes(body.as_bytes()).to_hex(),
                    declared_type: None,
                    description: None,
                    doc,
                }),
            );
            let mut members = BTreeMap::new();
            members.insert(
                "vault".to_owned(),
                MemberMeta {
                    repo: "vault".to_owned(),
                    root: "/tmp/vault".to_owned(),
                    role: "own".to_owned(),
                    deps: Vec::new(),
                },
            );
            VaultSnapshot {
                generation: Generation(1),
                members: Arc::new(members),
                files,
                ..VaultSnapshot::empty()
            }
        };

        let snap1 = make_snap("# Note A\nVersion 1\n");
        let snap2 = make_snap("# Note A\nVersion 2\n");

        let mut pkt = TaskPacket {
            schema_version: TASK_PACKET_SCHEMA_VERSION.to_owned(),
            task_id: "inv-app-1".to_owned(),
            revision: 1,
            title: "Verify note".to_owned(),
            status: TaskStatus::Open,
            criterion_revision: "2brain.criterion/v1".to_owned(),
            scope_repos: vec!["vault".to_owned()],
            obligations: vec![TaskObligation {
                key: "publish".to_owned(),
                value: "false".to_owned(),
                critical: true,
            }],
            budget: TaskBudget {
                max_actions: 5,
                spent_actions: 0,
                max_tokens: 2000,
                spent_tokens: 0,
            },
            completed_steps: Vec::new(),
            unchecked_steps: vec!["verify_claim".to_owned()],
            rejected_routes: Vec::new(),
            pending_operations: Vec::new(),
            evidence_digests: BTreeMap::new(),
            updated_by: "tester".to_owned(),
            updated_unix: 0,
        };
        let cands = vec![CandidateRoute {
            route_kind: "tb_search".to_owned(),
            route_params: "q=version".to_owned(),
            estimated_calls: 1,
            estimated_tokens: 100,
            permitted: true,
            missing_capability: None,
            targets: vec!["verify_claim".to_owned()],
        }];

        // 1. Unknown scope_repo fails closed.
        let mut bad_scope = pkt.clone();
        bad_scope.scope_repos = vec!["nonexistent".to_owned()];
        assert!(
            evaluate_task_next_step(&snap1, &bad_scope, &cands, TaskNextStepOptions::default())
                .is_err()
        );

        // 2. First evaluation picks execute + fingerprint.
        let r1 =
            evaluate_task_next_step(&snap1, &pkt, &cands, TaskNextStepOptions::default()).unwrap();
        assert_eq!(r1["decision"], "execute");
        let fp1 = r1["fingerprint"].as_str().unwrap().to_owned();
        let gen1 = r1["source_generation"].as_u64().unwrap();

        // 3. Marking fingerprint rejected stops with RouteExhausted on unchanged content.
        pkt.rejected_routes.push(fp1);
        let r2 =
            evaluate_task_next_step(&snap1, &pkt, &cands, TaskNextStepOptions::default()).unwrap();
        assert_eq!(r2["decision"], "stop");
        assert_eq!(r2["stop_reason"]["reason"], "route_exhausted");

        // 4. Editing file content changes source_generation and reopens the route!
        let r3 =
            evaluate_task_next_step(&snap2, &pkt, &cands, TaskNextStepOptions::default()).unwrap();
        assert_eq!(r3["decision"], "execute");
        assert_ne!(r3["source_generation"].as_u64().unwrap(), gen1);

        // 5. Unresolved pending_operations forces PendingReconciliation.
        pkt.pending_operations.push(PendingOperationRef {
            request_id: "req-u".to_owned(),
            verb: "edit".to_owned(),
            target: "notes/a.md".to_owned(),
            state: "unknown".to_owned(),
        });
        let r4 =
            evaluate_task_next_step(&snap2, &pkt, &cands, TaskNextStepOptions::default()).unwrap();
        assert_eq!(r4["decision"], "stop");
        assert_eq!(r4["stop_reason"]["reason"], "pending_reconciliation");
    }

    #[test]
    fn run_procedure_preserves_unknown_outcome_state_and_scopes_link_resolves() {
        use crate::{AppDispatcher, IndexedFile, MemberMeta};

        struct UnknownStore {
            snap_files: Mutex<BTreeMap<Locator, Vec<u8>>>,
            fail_post_effect: bool,
        }
        impl WorkspaceStore for UnknownStore {
            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Err(StoreError::Unsupported("mock".into()))
            }
            fn read_exact(&self, loc: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                let guard = self.snap_files.lock().unwrap();
                let bytes = guard
                    .get(loc)
                    .ok_or_else(|| StoreError::NotFound(loc.path.clone()))?
                    .clone();
                let rec = EvidenceReceipt {
                    locator: loc.clone(),
                    sha256: RevisionDigest::of_bytes(&bytes),
                    write_guard: WriteGuardHash::of_bytes(&bytes),
                    total_bytes: bytes.len(),
                    byte_start: 0,
                    byte_end: bytes.len(),
                    truncated: false,
                    generation: Generation(1),
                };
                Ok((bytes, rec))
            }
            fn create_file(
                &self,
                loc: &Locator,
                content: &str,
                _commit_msg: &str,
            ) -> Result<MutationReceipt, StoreError> {
                if self.fail_post_effect {
                    return Err(StoreError::PostEffectFailure(
                        "disk written, git commit lost".into(),
                    ));
                }
                let mut guard = self.snap_files.lock().unwrap();
                guard.insert(loc.clone(), content.as_bytes().to_vec());
                Ok(MutationReceipt {
                    repo: loc.repo.clone(),
                    path: loc.path.clone(),
                    sha256: RevisionDigest::of_bytes(content.as_bytes()).to_hex(),
                    hash: WriteGuardHash::of_bytes(content.as_bytes()).to_hex(),
                    commit: Some("abc1234".into()),
                })
            }
            fn reload_snapshot(
                &self,
                next_gen: Generation,
            ) -> Result<Option<VaultSnapshot>, StoreError> {
                let guard = self.snap_files.lock().unwrap();
                let mut files = BTreeMap::new();
                let mut path_index = BTreeMap::new();
                let mut stem_index: BTreeMap<(String, String), Vec<Locator>> = BTreeMap::new();
                for (loc, bytes) in guard.iter() {
                    let raw = String::from_utf8_lossy(bytes).into_owned();
                    let doc = tb_syntax::parse_document(bytes).unwrap();
                    path_index.insert((loc.repo.clone(), loc.path.clone()), loc.clone());
                    let stem = crate::file_stem(&loc.path).to_owned();
                    stem_index
                        .entry((loc.repo.clone(), stem))
                        .or_default()
                        .push(loc.clone());
                    files.insert(
                        loc.clone(),
                        Arc::new(IndexedFile {
                            locator: loc.clone(),
                            size_bytes: bytes.len(),
                            raw_text: raw.into_boxed_str(),
                            sha256: RevisionDigest::of_bytes(bytes),
                            short_hash: WriteGuardHash::of_bytes(bytes).to_hex(),
                            declared_type: None,
                            description: None,
                            doc,
                        }),
                    );
                }
                Ok(Some(VaultSnapshot {
                    generation: next_gen,
                    members: Arc::new(BTreeMap::from([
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
                    path_index,
                    stem_index,
                    ..VaultSnapshot::empty()
                }))
            }
        }

        // 1. Post-effect OutcomeUnknown preserves outcome_state == Some("unknown") via AppDispatcher.
        let app_unk = App::new(
            UnknownStore {
                snap_files: Mutex::new(BTreeMap::new()),
                fail_post_effect: true,
            },
            VaultSnapshot::empty(),
        );
        let spec_unk = ProcedureSpec {
            schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
            id: "proc-unk".to_owned(),
            title: "Unknown outcome".to_owned(),
            required_grants: vec!["mutations".to_owned()],
            dry_run: false,
            steps: vec![ProcedureStep::CreateFile {
                repo: "public".to_owned(),
                path: "notes/x.md".to_owned(),
                content: "hello".to_owned(),
                request_id: None,
            }],
            postconditions: Vec::new(),
        };
        let args = json!({
            "spec": spec_unk,
            "held_grants": ["mutations"],
        });
        let outcome = app_unk
            .call_mutation("run_procedure", args.as_object().unwrap())
            .expect("procedure returns receipt with unknown state");
        assert_eq!(outcome.outcome_state, Some("unknown"));
        assert_eq!(
            outcome.payload["run_receipt"]["operation_outcome"],
            "unknown"
        );

        // 2. LinkResolves with scope_repo="public" refuses "secret::revoked" (Rule #18).
        let mut init_files = BTreeMap::new();
        init_files.insert(
            Locator::new("revoked", "secret.md").unwrap(),
            b"# Top Secret\n".to_vec(),
        );
        let app_scoped = App::new(
            UnknownStore {
                snap_files: Mutex::new(init_files),
                fail_post_effect: false,
            },
            VaultSnapshot::empty(),
        );
        let spec_cross = ProcedureSpec {
            schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
            id: "proc-cross".to_owned(),
            title: "Probe revoked".to_owned(),
            required_grants: vec!["mutations".to_owned()],
            dry_run: false,
            steps: vec![ProcedureStep::CreateFile {
                repo: "public".to_owned(),
                path: "notes/probe.md".to_owned(),
                content: "See [[secret::revoked]].\n".to_owned(),
                request_id: None,
            }],
            postconditions: vec![Postcondition::LinkResolves {
                repo: "public".to_owned(),
                path: "notes/probe.md".to_owned(),
                target: "secret::revoked".to_owned(),
            }],
        };
        let err = app_scoped
            .run_procedure_scoped(&spec_cross, &["mutations"], Some("public"))
            .unwrap_err();
        assert!(
            err.to_string().contains("policy/revoked"),
            "expected policy/revoked, got: {err}"
        );

        // B3: Unqualified target matching a note in `revoked` via dependency resolution MUST be
        // byte-for-byte indistinguishable from a truly non-existent stem (zero existence oracle!).
        let spec_probe_exists = ProcedureSpec {
            schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
            id: "proc-probe-exists".to_owned(),
            title: "Probe existing stem in revoked".to_owned(),
            required_grants: vec!["mutations".to_owned()],
            dry_run: false,
            steps: vec![ProcedureStep::CreateFile {
                repo: "public".to_owned(),
                path: "notes/probe-exists.md".to_owned(),
                content: "See [[secret]] and [[truly-missing]].\n".to_owned(),
                request_id: None,
            }],
            postconditions: vec![
                Postcondition::LinkResolves {
                    repo: "public".to_owned(),
                    path: "notes/probe-exists.md".to_owned(),
                    target: "secret".to_owned(),
                },
                Postcondition::LinkResolves {
                    repo: "public".to_owned(),
                    path: "notes/probe-exists.md".to_owned(),
                    target: "truly-missing".to_owned(),
                },
            ],
        };
        let rec_oracle = app_scoped
            .run_procedure_scoped(&spec_probe_exists, &["mutations"], Some("public"))
            .unwrap();
        assert_eq!(rec_oracle.postcondition_outcome, "failed");
        assert!(!rec_oracle.verified_success);
        assert_eq!(
            rec_oracle.postconditions[0].detail,
            "unresolved link target 'secret'"
        );
        assert_eq!(
            rec_oracle.postconditions[1].detail,
            "unresolved link target 'truly-missing'"
        );
    }

    #[test]
    fn b1_procedure_write_file_preserves_commit_with_reload_and_honors_scope_repo() {
        use std::sync::Arc;
        struct ReloadWriteStore {
            files: Mutex<BTreeMap<Locator, Vec<u8>>>,
        }
        impl WorkspaceStore for ReloadWriteStore {
            fn read_exact(
                &self,
                locator: &Locator,
            ) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                let map = self.files.lock().unwrap();
                let bytes = map
                    .get(locator)
                    .cloned()
                    .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?;
                let rec = EvidenceReceipt {
                    locator: locator.clone(),
                    sha256: RevisionDigest::of_bytes(&bytes),
                    write_guard: WriteGuardHash::of_bytes(&bytes),
                    total_bytes: bytes.len(),
                    byte_start: 0,
                    byte_end: bytes.len(),
                    truncated: false,
                    generation: Generation(1),
                };
                Ok((bytes, rec))
            }
            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Ok("c-verified".into())
            }
            fn reload_snapshot(
                &self,
                next_generation: Generation,
            ) -> Result<Option<VaultSnapshot>, StoreError> {
                let mut snap = VaultSnapshot::empty();
                snap.generation = next_generation;
                for repo in ["public", "revoked"] {
                    Arc::make_mut(&mut snap.members).insert(
                        repo.to_owned(),
                        crate::MemberMeta {
                            repo: repo.to_owned(),
                            root: format!("/{repo}"),
                            role: "own".to_owned(),
                            deps: Vec::new(),
                        },
                    );
                }
                let map = self.files.lock().unwrap();
                for (loc, bytes) in map.iter() {
                    let raw = String::from_utf8_lossy(bytes).into_owned();
                    let doc = tb_syntax::parse_document(bytes).unwrap();
                    let stem = crate::file_stem(&loc.path).to_owned();
                    snap.path_index
                        .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
                    snap.stem_index
                        .entry((loc.repo.clone(), stem))
                        .or_default()
                        .push(loc.clone());
                    let sha = RevisionDigest::of_bytes(bytes);
                    snap.files.insert(
                        loc.clone(),
                        Arc::new(crate::IndexedFile {
                            locator: loc.clone(),
                            sha256: sha,
                            short_hash: sha.to_hex()[..8].to_owned(),
                            size_bytes: bytes.len(),
                            raw_text: raw.into_boxed_str(),
                            doc,
                            description: None,
                            declared_type: None,
                        }),
                    );
                }
                Ok(Some(snap))
            }
            fn write_file_cas(
                &self,
                locator: &Locator,
                _expected_hash: &str,
                content: &str,
                _commit_message: &str,
            ) -> Result<MutationReceipt, StoreError> {
                self.files
                    .lock()
                    .unwrap()
                    .insert(locator.clone(), content.as_bytes().to_vec());
                let sha = RevisionDigest::of_bytes(content.as_bytes()).to_hex();
                Ok(MutationReceipt {
                    repo: locator.repo.clone(),
                    path: locator.path.clone(),
                    hash: sha[..8].to_owned(),
                    sha256: sha,
                    commit: Some("commit-write-file-123".to_owned()),
                })
            }
        }

        struct CaptureSession {
            captured: Arc<Mutex<Option<serde_json::Value>>>,
        }
        impl crate::OutcomeSession for CaptureSession {
            fn record_executing(&mut self) -> Result<(), AppError> {
                Ok(())
            }
            fn finish_committed(
                self: Box<Self>,
                response_payload: &serde_json::Value,
            ) -> Result<(), AppError> {
                *self.captured.lock().unwrap() = Some(response_payload.clone());
                Ok(())
            }
            fn finish_rejected(self: Box<Self>, _reason: &str) -> Result<(), AppError> {
                Ok(())
            }
        }
        struct CaptureOutcomePort(Arc<Mutex<Option<serde_json::Value>>>);
        impl crate::OutcomePort for CaptureOutcomePort {
            fn observe(&self, request_id: &str) -> Result<crate::OutcomeObservation, AppError> {
                Ok(crate::OutcomeObservation {
                    enabled: true,
                    present: false,
                    request_id: request_id.to_owned(),
                    state: "absent".to_owned(),
                    replay: "absent".to_owned(),
                })
            }
            fn begin_mutation(
                &self,
                _request_id: &str,
                _verb: &str,
                _workspace: &str,
                _arguments: &serde_json::Value,
                _preconditions: &serde_json::Value,
            ) -> Result<crate::OutcomeBegin, AppError> {
                Ok(crate::OutcomeBegin::Reserved(Box::new(CaptureSession {
                    captured: Arc::clone(&self.0),
                })))
            }
        }

        let mut init_files = BTreeMap::new();
        let target_loc = Locator::new("public", "notes/target.md").unwrap();
        init_files.insert(target_loc.clone(), b"# Target\n\nOld.\n".to_vec());
        init_files.insert(
            Locator::new("revoked", "secret.md").unwrap(),
            b"# Secret\n".to_vec(),
        );
        let store = ReloadWriteStore {
            files: Mutex::new(init_files),
        };
        let snap0 = store.reload_snapshot(Generation(0)).unwrap().unwrap();
        let captured = Arc::new(Mutex::new(None));
        let app = App::with_outcomes(
            store,
            snap0,
            Arc::new(CaptureOutcomePort(Arc::clone(&captured))),
        );

        let spec = ProcedureSpec {
            schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
            id: "proc-write-commit".to_owned(),
            title: "WriteFile preserves commit with post_write_diagnostics".to_owned(),
            required_grants: vec!["mutations".to_owned()],
            dry_run: false,
            steps: vec![ProcedureStep::WriteFile {
                repo: "public".to_owned(),
                path: "notes/target.md".to_owned(),
                expected_hash: "00000000".to_owned(),
                content: "# Target\n\nUpdated with [[missing::revoked]].\n".to_owned(),
                request_id: Some("11111111111111111111111111111111".to_owned()),
            }],
            postconditions: vec![Postcondition::FileExists {
                repo: "public".to_owned(),
                path: "notes/target.md".to_owned(),
            }],
        };

        let receipt = app
            .run_procedure_scoped(&spec, &["mutations"], Some("public"))
            .unwrap();
        assert_eq!(receipt.operation_outcome, "committed");
        assert!(receipt.verified_success);
        // B1: `"post_write_diagnostics" < "write_file"` in BTreeMap order, so `.values().next()`
        // previously returned `None` for commit! Explicit `m.get(op)` MUST preserve `commit`.
        assert_eq!(
            receipt.steps[0].commit.as_deref(),
            Some("commit-write-file-123")
        );
        // B1: `write_file_scoped(..., Some("public"))` skipped probing `[[missing::revoked]]`.
        let payload = captured
            .lock()
            .unwrap()
            .clone()
            .expect("outcome payload captured");
        assert_eq!(payload["post_write_diagnostics"], serde_json::json!([]));
        assert_eq!(
            payload["post_write_diagnostics_total"],
            serde_json::json!(0)
        );
    }

    #[test]
    fn t3_run_procedure_persists_all_live_outcomes_and_honors_readiness_and_dry_run() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        struct MockReceiptStore {
            ready_err: Mutex<Option<String>>,
            record_err: Mutex<Option<String>>,
            record_calls: AtomicUsize,
            clock_ms: AtomicU64,
            saved: Mutex<Vec<RunReceipt>>,
        }

        impl MockReceiptStore {
            fn new() -> Self {
                Self {
                    ready_err: Mutex::new(None),
                    record_err: Mutex::new(None),
                    record_calls: AtomicUsize::new(0),
                    clock_ms: AtomicU64::new(1_700_000_000_000),
                    saved: Mutex::new(Vec::new()),
                }
            }
        }

        impl RunReceiptStorePort for MockReceiptStore {
            fn check_ready(&self) -> Result<(), AppError> {
                if let Some(msg) = self.ready_err.lock().unwrap().as_ref() {
                    return Err(AppError::Io(msg.clone()));
                }
                Ok(())
            }

            fn record_receipt(&self, mut receipt: RunReceipt) -> Result<RunReceipt, AppError> {
                self.record_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(msg) = self.record_err.lock().unwrap().as_ref() {
                    return Err(AppError::Io(msg.clone()));
                }
                let ts = self.clock_ms.fetch_add(1, Ordering::SeqCst);
                receipt.recorded_unix_ms = Some(ts);
                receipt.persisted = true;
                receipt
                    .validate_persisted()
                    .map_err(AppError::InvalidArguments)?;
                self.saved.lock().unwrap().push(receipt.clone());
                Ok(receipt)
            }

            fn list_receipts(&self, limit: usize) -> Result<RunReceiptHistory, AppError> {
                let all = self.saved.lock().unwrap();
                let mut rev: Vec<RunReceipt> = all.iter().rev().cloned().collect();
                let total = rev.len();
                let truncated = total > limit;
                rev.truncate(limit);
                Ok(RunReceiptHistory {
                    schema_version: RUN_RECEIPT_HISTORY_SCHEMA_VERSION.to_owned(),
                    total,
                    limit,
                    truncated,
                    receipts: rev,
                })
            }
        }

        struct ToggleUnknownStore {
            files: Mutex<BTreeMap<Locator, Vec<u8>>>,
            fail_post_effect: Mutex<bool>,
        }

        impl WorkspaceStore for ToggleUnknownStore {
            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Err(StoreError::Unsupported("mock".into()))
            }
            fn read_exact(&self, loc: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                let guard = self.files.lock().unwrap();
                let bytes = guard
                    .get(loc)
                    .ok_or_else(|| StoreError::NotFound(loc.path.clone()))?
                    .clone();
                let rec = EvidenceReceipt {
                    locator: loc.clone(),
                    sha256: RevisionDigest::of_bytes(&bytes),
                    write_guard: WriteGuardHash::of_bytes(&bytes),
                    total_bytes: bytes.len(),
                    byte_start: 0,
                    byte_end: bytes.len(),
                    truncated: false,
                    generation: Generation(1),
                };
                Ok((bytes, rec))
            }
            fn create_file(
                &self,
                loc: &Locator,
                content: &str,
                _commit_msg: &str,
            ) -> Result<MutationReceipt, StoreError> {
                if *self.fail_post_effect.lock().unwrap() {
                    return Err(StoreError::PostEffectFailure(
                        "disk written, git commit lost".into(),
                    ));
                }
                let mut guard = self.files.lock().unwrap();
                if guard.contains_key(loc) {
                    return Err(StoreError::AlreadyExists(loc.path.clone()));
                }
                let bytes = content.as_bytes().to_vec();
                let sha = RevisionDigest::of_bytes(&bytes).to_hex();
                let hash = WriteGuardHash::of_bytes(&bytes).to_hex();
                guard.insert(loc.clone(), bytes);
                Ok(MutationReceipt {
                    repo: loc.repo.clone(),
                    path: loc.path.clone(),
                    sha256: sha,
                    hash,
                    commit: Some("c0ffee".to_owned()),
                })
            }
        }

        let receipt_store = Arc::new(MockReceiptStore::new());
        let app = App::new(
            ToggleUnknownStore {
                files: Mutex::new(BTreeMap::new()),
                fail_post_effect: Mutex::new(false),
            },
            VaultSnapshot::empty(),
        )
        .with_run_receipt_store(Arc::clone(&receipt_store) as Arc<dyn RunReceiptStorePort>);

        // (a) dry_run: true NEVER calls record_receipt and returns persisted=false, recorded_unix_ms=None.
        let dry_spec = ProcedureSpec {
            schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
            id: "proc-dry".to_owned(),
            title: "Dry run".to_owned(),
            required_grants: vec!["mutations".to_owned()],
            dry_run: true,
            steps: vec![ProcedureStep::CreateFile {
                repo: "vault".to_owned(),
                path: "notes/dry.md".to_owned(),
                content: "dry".to_owned(),
                request_id: None,
            }],
            postconditions: vec![Postcondition::FileExists {
                repo: "vault".to_owned(),
                path: "notes/dry.md".to_owned(),
            }],
        };
        let dry_rec = app.run_procedure(&dry_spec, &["mutations"]).unwrap();
        assert!(!dry_rec.persisted);
        assert!(dry_rec.recorded_unix_ms.is_none());
        assert_eq!(receipt_store.record_calls.load(Ordering::SeqCst), 0);

        // (c) check_ready() failure blocks step 0 (zero disk writes).
        *receipt_store.ready_err.lock().unwrap() = Some("runs/ is a symlink".into());
        let mut live_spec = dry_spec.clone();
        live_spec.id = "proc-blocked".to_owned();
        live_spec.dry_run = false;
        let ready_err = app.run_procedure(&live_spec, &["mutations"]).unwrap_err();
        assert!(ready_err.to_string().contains("runs/ is a symlink"));
        assert!(app.store.files.lock().unwrap().is_empty());
        assert_eq!(receipt_store.record_calls.load(Ordering::SeqCst), 0);
        *receipt_store.ready_err.lock().unwrap() = None;

        // (b1) non-dry-run committed + verified postconditions persists automatically.
        let mut verified_spec = live_spec.clone();
        verified_spec.id = "proc-verified".to_owned();
        verified_spec.steps = vec![ProcedureStep::CreateFile {
            repo: "vault".to_owned(),
            path: "notes/ok.md".to_owned(),
            content: "TOKEN_OK".to_owned(),
            request_id: None,
        }];
        verified_spec.postconditions = vec![Postcondition::ContainsText {
            repo: "vault".to_owned(),
            path: "notes/ok.md".to_owned(),
            needle: "TOKEN_OK".to_owned(),
        }];
        let r_ok = app.run_procedure(&verified_spec, &["mutations"]).unwrap();
        assert!(r_ok.persisted);
        assert!(r_ok.recorded_unix_ms.is_some());
        assert_eq!(r_ok.operation_outcome, "committed");
        assert_eq!(r_ok.postcondition_outcome, "verified");
        assert!(r_ok.verified_success);
        assert!(r_ok.validate_persisted().is_ok());

        // (b2) non-dry-run committed + failed postconditions persists automatically.
        let mut fail_post_spec = verified_spec.clone();
        fail_post_spec.id = "proc-post-fail".to_owned();
        fail_post_spec.steps = vec![ProcedureStep::CreateFile {
            repo: "vault".to_owned(),
            path: "notes/bad_post.md".to_owned(),
            content: "WRONG".to_owned(),
            request_id: None,
        }];
        fail_post_spec.postconditions = vec![Postcondition::ContainsText {
            repo: "vault".to_owned(),
            path: "notes/bad_post.md".to_owned(),
            needle: "MISSING_TOKEN".to_owned(),
        }];
        let r_post_fail = app.run_procedure(&fail_post_spec, &["mutations"]).unwrap();
        assert!(r_post_fail.persisted);
        assert!(r_post_fail.recorded_unix_ms.is_some());
        assert_eq!(r_post_fail.operation_outcome, "committed");
        assert_eq!(r_post_fail.postcondition_outcome, "failed");
        assert!(!r_post_fail.verified_success);

        // (b3) non-dry-run failed (step 0 AlreadyExists failure) persists automatically.
        let mut fail_step_spec = verified_spec.clone();
        fail_step_spec.id = "proc-step-fail".to_owned();
        let r_step_fail = app.run_procedure(&fail_step_spec, &["mutations"]).unwrap();
        assert!(r_step_fail.persisted);
        assert!(r_step_fail.recorded_unix_ms.is_some());
        assert_eq!(r_step_fail.operation_outcome, "failed");
        assert_eq!(r_step_fail.postcondition_outcome, "unverified");
        assert!(!r_step_fail.verified_success);

        // (b4) non-dry-run unknown (PostEffectFailure) persists automatically.
        *app.store.fail_post_effect.lock().unwrap() = true;
        let mut unk_spec = verified_spec.clone();
        unk_spec.id = "proc-unknown".to_owned();
        unk_spec.steps = vec![ProcedureStep::CreateFile {
            repo: "vault".to_owned(),
            path: "notes/unk.md".to_owned(),
            content: "unknown".to_owned(),
            request_id: None,
        }];
        let r_unk = app.run_procedure(&unk_spec, &["mutations"]).unwrap();
        assert!(r_unk.persisted);
        assert!(r_unk.recorded_unix_ms.is_some());
        assert_eq!(r_unk.operation_outcome, "unknown");
        assert_eq!(r_unk.postcondition_outcome, "unverified");
        *app.store.fail_post_effect.lock().unwrap() = false;

        // Verify procedure_history returns all 4 persisted receipts newest-first and enforces bounds.
        assert!(matches!(
            app.procedure_history(0),
            Err(AppError::InvalidArguments(_))
        ));
        assert!(matches!(
            app.procedure_history(MAX_STORED_RUN_RECEIPTS + 1),
            Err(AppError::InvalidArguments(_))
        ));
        let hist = app.procedure_history(10).unwrap();
        assert_eq!(hist.schema_version, RUN_RECEIPT_HISTORY_SCHEMA_VERSION);
        assert_eq!(hist.total, 4);
        assert!(!hist.truncated);
        assert_eq!(hist.receipts[0].procedure_id, "proc-unknown");
        assert_eq!(hist.receipts[1].procedure_id, "proc-step-fail");
        assert_eq!(hist.receipts[2].procedure_id, "proc-post-fail");
        assert_eq!(hist.receipts[3].procedure_id, "proc-verified");

        // (d) record_receipt failure AFTER a committed step MUST return AppError::OutcomeUnknown
        //     naming the receipt_sha256 (Rule #7 / #19).
        *receipt_store.record_err.lock().unwrap() = Some("ENOSPC disk full".into());
        let mut persist_fail_spec = verified_spec.clone();
        persist_fail_spec.id = "proc-persist-fail".to_owned();
        persist_fail_spec.steps = vec![ProcedureStep::CreateFile {
            repo: "vault".to_owned(),
            path: "notes/persist_fail.md".to_owned(),
            content: "TOKEN_OK".to_owned(),
            request_id: None,
        }];
        persist_fail_spec.postconditions = vec![Postcondition::FileExists {
            repo: "vault".to_owned(),
            path: "notes/persist_fail.md".to_owned(),
        }];
        let err_unk = app
            .run_procedure(&persist_fail_spec, &["mutations"])
            .unwrap_err();
        match &err_unk {
            AppError::OutcomeUnknown(msg) => {
                assert!(msg.contains("proc-persist-fail"), "msg={msg}");
                assert!(msg.contains("receipt="), "msg={msg}");
                assert!(msg.contains("ENOSPC disk full"), "msg={msg}");
                // Verify 64-hex sha256 is embedded after `receipt=`.
                let after = msg.split("receipt=").nth(1).unwrap();
                let sha_part = after.split(')').next().unwrap();
                assert_eq!(sha_part.len(), 64, "sha={sha_part}");
            }
            other => panic!("expected AppError::OutcomeUnknown, got: {other:?}"),
        }
    }
}
