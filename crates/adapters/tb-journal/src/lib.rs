//! Driven adapter: crash-safe durable outcome registry (`ADR-0009`, G4).
//!
//! Implements `outcome_journal`, `outcome_digest`, and `outcome_registry` with
//! framed IEEE CRC-32 journals, write-ahead `usage.dirty`, atomic CRC-32
//! `usage.json`, `std::fs::File::lock` inter-process `registry.lock`, ground-truth
//! `prune_tombstones_to`, and exact-frame replay.

#![forbid(unsafe_code)]

pub mod audit_log;
pub mod feedback_store;
mod outcome_digest;
mod outcome_journal;
mod outcome_registry;
pub mod quarantine;
pub mod run_receipts;
pub mod sleep_tombstones;
pub mod task_packets;

pub use audit_log::{AuditEntryInput, AuditEvent, FileAuditLog, verify_audit_chain};
pub use feedback_store::FileFeedbackStore;
pub use quarantine::QuarantinedFile;
pub use run_receipts::{MAX_RUN_RECEIPT_FILE_BYTES, RunReceiptStore, runs_dir_for_workspace};
pub use sleep_tombstones::FileSleepTombstoneStore;
pub use task_packets::{FileTaskStore, tasks_dir_for_workspace};

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tb_app::{AppError, OutcomeBegin, OutcomeObservation, OutcomePort, OutcomeSession};

pub use outcome_journal::{OutcomeJournal, Record, RecordKind, RequestId};
pub use outcome_registry::{
    JournalState, OutcomeInspection, OutcomeRecovery, Quota, Registry, RegistryError, RegistryLock,
    Reservation,
};

/// Default engine state root inside a workspace: `<workspace>/.2brain/engine`.
#[must_use]
pub fn outcome_registry_root(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".2brain").join("engine")
}

/// Enable the opt-in outcome registry fence at `<state_root>/outcomes/registry.version`.
pub fn enable(state_root: &Path) -> io::Result<()> {
    outcome_registry::enable(state_root)
}

/// Write an explicit quota configuration at `<state_root>/outcomes/quota.json`.
pub fn configure_quota(state_root: &Path, max_records: usize, max_bytes: u64) -> io::Result<()> {
    outcome_registry::configure_quota(state_root, max_records, max_bytes)
}

/// Path to `<state_root>/outcomes/registry.version`.
#[must_use]
pub fn fence_path(state_root: &Path) -> PathBuf {
    outcome_registry::fence_path(state_root)
}

/// Compute rounded 2-decimal quota utilization percentage (`0.0..=100.0+`).
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "quota counters fit well within exact f64 precision"
)]
pub fn quota_pct(used: u64, limit: u64) -> f64 {
    if limit == 0 {
        return 0.0;
    }
    ((used as f64 / limit as f64) * 10_000.0).round() / 100.0
}

/// Open a workspace-scoped outcome registry handle at `<state_root>` (containing `outcomes/`).
#[must_use]
pub fn open_registry(state_root: &Path) -> Registry {
    Registry::at(state_root)
}

/// Startup recovery wrapper matching the G4 workspace contract.
pub fn recover_outcome_registry(workspace_root: &Path) -> Result<OutcomeRecovery, String> {
    let root = outcome_registry_root(workspace_root);
    let reg = Registry::at(&root);
    if !reg.is_enabled() {
        return Ok(OutcomeRecovery::default());
    }
    reg.recover_pre_effect().map_err(|e| e.to_string())
}

/// Background auto-compaction (7-day retention window) matching the G4 contract.
pub fn auto_compact_outcome_registry(workspace_root: &Path) -> Result<usize, String> {
    let root = outcome_registry_root(workspace_root);
    let reg = Registry::at(&root);
    if !reg.is_enabled() {
        return Ok(0);
    }
    reg.compact(Duration::from_secs(7 * 24 * 60 * 60))
        .map_err(|e| e.to_string())
}

/// Concrete [`OutcomePort`] backed by `<workspace>/.2brain/engine/outcomes`.
#[derive(Clone, Debug)]
pub struct FileOutcomeStore {
    state_root: PathBuf,
}

impl FileOutcomeStore {
    #[must_use]
    pub fn for_workspace(workspace_root: &Path) -> Self {
        Self {
            state_root: outcome_registry_root(workspace_root),
        }
    }

    #[must_use]
    pub fn at_state_root(state_root: PathBuf) -> Self {
        Self { state_root }
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        Registry::at(&self.state_root).is_enabled()
    }
}

struct FileOutcomeSession {
    registry: Registry,
    _lock: RegistryLock,
    usage_base: Option<(usize, u64)>,
    journal: OutcomeJournal,
    state: JournalState,
}

const MAX_REJECTION_REASON_BYTES: usize = 4096;

fn truncate_utf8_bytes(raw: &str, max_bytes: usize) -> &str {
    if raw.len() <= max_bytes {
        return raw;
    }
    let mut end = max_bytes;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    &raw[..end]
}

impl FileOutcomeSession {
    fn transition(
        &mut self,
        next_state: JournalState,
        kind: RecordKind,
        payload: &[u8],
    ) -> Result<(), AppError> {
        if !outcome_registry::is_allowed_transition(self.state, next_state) {
            return Err(AppError::OutcomeUnknown(format!(
                "refusing illegal outcome journal transition '{}' -> '{}'",
                self.state.as_str(),
                next_state.as_str()
            )));
        }
        self.journal
            .append(kind, payload)
            .map_err(|e| AppError::Io(e.to_string()))?;
        self.state = next_state;
        Ok(())
    }
}

impl OutcomeSession for FileOutcomeSession {
    fn record_prepared(&mut self) -> Result<(), AppError> {
        self.transition(JournalState::Prepared, RecordKind::Prepared, b"")
    }

    fn finish_committed(mut self: Box<Self>, response_payload: &Value) -> Result<(), AppError> {
        let bytes = serde_json::to_vec(response_payload)
            .map_err(|e| AppError::OutcomeUnknown(format!("serialize outcome response: {e}")))?;
        self.transition(JournalState::Committed, RecordKind::Committed, b"")
            .map_err(|e| AppError::OutcomeUnknown(format!("append committed record: {e}")))?;
        let resp_res = self
            .journal
            .append_response(&bytes)
            .map_err(|e| AppError::OutcomeUnknown(format!("persist replay response frame: {e}")));
        self.registry
            .commit_journal_append_locked(&self._lock, self.usage_base, &self.journal);
        resp_res
    }

    fn finish_rejected(mut self: Box<Self>, reason: &str) -> Result<(), AppError> {
        let bounded = truncate_utf8_bytes(reason, MAX_REJECTION_REASON_BYTES);
        let res = self.transition(
            JournalState::Rejected,
            RecordKind::Rejected,
            bounded.as_bytes(),
        );
        self.registry
            .commit_journal_append_locked(&self._lock, self.usage_base, &self.journal);
        res
    }

    fn finish_unknown(mut self: Box<Self>) -> Result<(), AppError> {
        let res = self.transition(JournalState::Executing, RecordKind::Executing, b"");
        self.registry
            .commit_journal_append_locked(&self._lock, self.usage_base, &self.journal);
        res
    }
}

fn map_registry_err(err: RegistryError) -> AppError {
    match err {
        RegistryError::NotEnabled => AppError::Unsupported("outcome registry not enabled".into()),
        RegistryError::Conflict { request_id } => AppError::OutcomeConflict(format!(
            "request_id '{request_id}' already bound to a different request"
        )),
        RegistryError::Quota {
            records,
            bytes,
            max_records,
            max_bytes,
        } => AppError::OutcomeQuota(format!(
            "outcome registry quota reached (records={records}/{max_records}, bytes={bytes}/{max_bytes})"
        )),
        RegistryError::Corrupt(msg) => AppError::InvalidArguments(msg),
        RegistryError::Io(err) => AppError::Io(err.to_string()),
    }
}

impl OutcomePort for FileOutcomeStore {
    fn observe(&self, request_id: &str) -> Result<OutcomeObservation, AppError> {
        let reg = Registry::at(&self.state_root);
        if !reg.is_enabled() {
            return Ok(OutcomeObservation {
                enabled: false,
                present: false,
                request_id: request_id.to_owned(),
                state: "unknown".to_owned(),
                replay: "absent".to_owned(),
            });
        }
        let id = RequestId::parse(request_id).map_err(AppError::InvalidArguments)?;
        let Some(state) = reg.observe(&id).map_err(map_registry_err)? else {
            return Ok(OutcomeObservation {
                enabled: true,
                present: false,
                request_id: request_id.to_owned(),
                state: "unknown".to_owned(),
                replay: "absent".to_owned(),
            });
        };
        let replay = if reg.saved_response(&id).map_err(map_registry_err)?.is_some() {
            "available"
        } else {
            "absent"
        };
        Ok(OutcomeObservation {
            enabled: true,
            present: true,
            request_id: request_id.to_owned(),
            state: state.as_str().to_owned(),
            replay: replay.to_owned(),
        })
    }

    fn begin_mutation(
        &self,
        request_id: &str,
        verb: &str,
        workspace: &str,
        arguments: &Value,
        preconditions: &Value,
    ) -> Result<OutcomeBegin, AppError> {
        let reg = Registry::at(&self.state_root);
        if !reg.is_enabled() {
            return Ok(OutcomeBegin::Disabled);
        }
        let id = RequestId::parse(request_id).map_err(AppError::InvalidArguments)?;
        let lock = reg.acquire_lock().map_err(map_registry_err)?;
        match reg
            .reserve_locked(&lock, &id, verb, workspace, arguments, preconditions)
            .map_err(map_registry_err)?
        {
            Reservation::Created => {
                let usage_base = reg.snapshot_clean_usage_locked(&lock);
                let journal = OutcomeJournal::open(&self.state_root, &id)
                    .map_err(|e| AppError::Io(e.to_string()))?;
                Ok(OutcomeBegin::Reserved(Box::new(FileOutcomeSession {
                    registry: reg,
                    _lock: lock,
                    usage_base,
                    journal,
                    state: JournalState::Reserved,
                })))
            }
            Reservation::Existing { state } => {
                if state == JournalState::Committed
                    && let Some(saved) = reg.saved_response(&id).map_err(map_registry_err)?
                {
                    return Ok(OutcomeBegin::Replay {
                        payload: saved,
                        outcome_state: state.as_str(),
                    });
                }
                Err(AppError::OutcomeConflict(format!(
                    "request_id '{request_id}' already exists in state '{}' without replayable frame",
                    state.as_str()
                )))
            }
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use serde_json::json;

    fn reserve_session(
        store: &FileOutcomeStore,
        id: &str,
        op: &str,
        path: &str,
    ) -> Box<dyn OutcomeSession> {
        let OutcomeBegin::Reserved(sess) = store
            .begin_mutation(id, op, "vault", &json!({"path": path}), &json!({}))
            .expect("begin mutation")
        else {
            panic!("expected fresh reservation");
        };
        sess
    }

    #[test]
    fn outcome_session_pre_effect_rejection_preserves_d4_validity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = outcome_registry_root(dir.path());
        enable(&state_root).expect("enable outcome registry");
        let store = FileOutcomeStore::for_workspace(dir.path());
        let reg = open_registry(&state_root);

        let rej_id = "202612170200deadbeefcafebabe0130";
        let mut sess = reserve_session(&store, rej_id, "create_file", "inbox/dup.md");
        sess.record_prepared().expect("record_prepared");
        let long_reason = format!("already_exists: {}", "я".repeat(3000));
        sess.finish_rejected(&long_reason)
            .expect("finish_rejected must follow D4 Prepared -> Rejected");

        let obs = store.observe(rej_id).expect("observe rejected");
        assert_eq!(obs.state, "rejected");
        assert_eq!(obs.replay, "absent");

        let insp = reg.inspect_readonly().expect("inspect_readonly");
        assert_eq!(insp.live_records, 1);
        assert_eq!(insp.corrupt, 0, "rejected journal must remain valid");
        assert_eq!(insp.unresolved, 0);
    }

    #[test]
    fn outcome_session_unknown_and_committed_preserve_d4_and_replay() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_root = outcome_registry_root(dir.path());
        enable(&state_root).expect("enable outcome registry");
        let store = FileOutcomeStore::for_workspace(dir.path());
        let reg = open_registry(&state_root);

        let unk_id = "202612170200deadbeefcafebabe0131";
        let mut unk_sess = reserve_session(&store, unk_id, "write_file", "inbox/a.md");
        unk_sess.record_prepared().expect("record_prepared");
        unk_sess.finish_unknown().expect("finish_unknown");
        assert_eq!(store.observe(unk_id).expect("observe").state, "executing");

        let ok_id = "202612170200deadbeefcafebabe0132";
        let mut ok_sess = reserve_session(&store, ok_id, "create_file", "inbox/ok.md");
        ok_sess.record_prepared().expect("record_prepared");
        ok_sess
            .finish_committed(&json!({"create_file": {"ok": true}}))
            .expect("finish_committed");

        let insp = reg.inspect_readonly().expect("inspect_readonly");
        assert_eq!(insp.live_records, 2);
        assert_eq!(insp.corrupt, 0);
        assert_eq!(insp.unresolved, 1);
        assert_eq!(insp.reserved_recoverable, 0);

        let replay = store
            .begin_mutation(
                ok_id,
                "create_file",
                "vault",
                &json!({"path": "inbox/ok.md"}),
                &json!({}),
            )
            .expect("replay committed");
        assert!(matches!(
            replay,
            OutcomeBegin::Replay {
                outcome_state: "committed",
                ..
            }
        ));
    }
}
