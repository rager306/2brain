//! Pure-domain `TaskPacket` contract (`D08`, `U10`/`R17`/`AE17`, 0 I/O, Miri-clean).
//!
//! Represents durable cross-client handoff state with monotonic optimistic
//! concurrency (`revision`), critical obligations (e.g. `publish=false`),
//! monotonic spent budget accounting, rejected route fingerprints, and
//! pending ADR-0009 operation references.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ContractError;

pub const TASK_PACKET_SCHEMA_VERSION: &str = "2brain.task-packet/v1";

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    #[default]
    Open,
    Paused,
    Blocked,
    Completed,
    Cancelled,
}

/// Carried constraint or obligation that MUST survive handoff (e.g. `publish=false`).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct TaskObligation {
    pub key: String,
    pub value: String,
    #[serde(default = "default_true")]
    pub critical: bool,
}

const fn default_true() -> bool {
    true
}

/// Carried whole-task budget counters (`R9`/`CV1`/`AE17`).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskBudget {
    pub max_actions: u32,
    pub spent_actions: u32,
    pub max_tokens: u64,
    pub spent_tokens: u64,
}

/// Link to an in-flight or unverified ADR-0009 operation that a resuming client must reconcile.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingOperationRef {
    pub request_id: String,
    pub verb: String,
    pub target: String,
    pub state: String,
}

/// Durable cross-client task handoff packet (`D08`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TaskPacket {
    pub schema_version: String,
    pub task_id: String,
    pub revision: u64,
    pub title: String,
    #[serde(default)]
    pub status: TaskStatus,
    #[serde(default)]
    pub criterion_revision: String,
    #[serde(default)]
    pub scope_repos: Vec<String>,
    #[serde(default)]
    pub obligations: Vec<TaskObligation>,
    #[serde(default)]
    pub budget: TaskBudget,
    #[serde(default)]
    pub completed_steps: Vec<String>,
    #[serde(default)]
    pub unchecked_steps: Vec<String>,
    #[serde(default)]
    pub rejected_routes: Vec<String>,
    #[serde(default)]
    pub pending_operations: Vec<PendingOperationRef>,
    #[serde(default)]
    pub evidence_digests: BTreeMap<String, String>,
    #[serde(default)]
    pub updated_by: String,
    #[serde(default)]
    pub updated_unix: u64,
}

impl TaskPacket {
    pub fn validate_id(task_id: &str) -> Result<(), ContractError> {
        if task_id.is_empty()
            || task_id.len() > 64
            || !task_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(ContractError::InvalidLocator(format!(
                "invalid task_id '{task_id}' (expected 1..=64 ASCII [a-zA-Z0-9_-])"
            )));
        }
        Ok(())
    }

    /// Returns `true` when any recorded pending operation has not yet reached a terminal
    /// resolved state (`committed`, `rejected`, `compensated`, or `reconciled`).
    #[must_use]
    pub fn has_unresolved_pending_operations(&self) -> bool {
        self.pending_operations.iter().any(|op| {
            !matches!(
                op.state.trim().to_ascii_lowercase().as_str(),
                "committed" | "rejected" | "compensated" | "reconciled"
            )
        })
    }

    /// Structural read validity (ID, schema_version, non-empty title).
    ///
    /// Intentionally does NOT reject legacy pre-v0.6.3 persisted packets whose `status` is
    /// `Completed` with remaining `unchecked_steps` or unresolved `pending_operations`, so those
    /// packets remain readable, listable, inspectable by `doctor`, and repairable via checkpoint.
    /// Write paths MUST call [`Self::validate_for_write`] (and [`Self::validate_transition_from`]).
    pub fn validate(&self) -> Result<(), ContractError> {
        Self::validate_id(&self.task_id)?;
        if self.schema_version != TASK_PACKET_SCHEMA_VERSION {
            return Err(ContractError::InvalidLocator(format!(
                "unsupported task packet schema_version '{}'",
                self.schema_version
            )));
        }
        if self.title.trim().is_empty() {
            return Err(ContractError::InvalidLocator(
                "task packet title must be non-empty".into(),
            ));
        }
        Ok(())
    }

    /// Strict write-time validation enforced on task creation and checkpoint updates.
    ///
    /// Rejects `TaskStatus::Completed` while `unchecked_steps` is non-empty or any
    /// `pending_operations` remain unresolved.
    pub fn validate_for_write(&self) -> Result<(), ContractError> {
        self.validate()?;
        if self.status == TaskStatus::Completed {
            if !self.unchecked_steps.is_empty() {
                return Err(ContractError::InvalidLocator(format!(
                    "cannot mark task '{}' completed while {} unchecked step(s) remain",
                    self.task_id,
                    self.unchecked_steps.len()
                )));
            }
            if self.has_unresolved_pending_operations() {
                return Err(ContractError::InvalidLocator(format!(
                    "cannot mark task '{}' completed while unresolved pending_operations remain",
                    self.task_id
                )));
            }
        }
        Ok(())
    }

    /// Verify that a candidate checkpoint update preserves all critical obligations,
    /// never decreases spent budget (`AE17`/`CV1`), and never marks a task `Completed`
    /// while unchecked steps or unresolved pending operations remain.
    pub fn validate_transition_from(
        &self,
        previous: &Self,
        allow_drop_critical: bool,
    ) -> Result<(), String> {
        if self.task_id != previous.task_id {
            return Err(format!(
                "task_id mismatch: expected '{}', got '{}'",
                previous.task_id, self.task_id
            ));
        }
        if self.budget.spent_actions < previous.budget.spent_actions {
            return Err(format!(
                "spent_actions cannot decrease across checkpoint ({} -> {})",
                previous.budget.spent_actions, self.budget.spent_actions
            ));
        }
        if self.budget.spent_tokens < previous.budget.spent_tokens {
            return Err(format!(
                "spent_tokens cannot decrease across checkpoint ({} -> {})",
                previous.budget.spent_tokens, self.budget.spent_tokens
            ));
        }
        if !allow_drop_critical {
            for prev_ob in previous.obligations.iter().filter(|o| o.critical) {
                let preserved = self.obligations.iter().any(|cur| {
                    cur.critical && cur.key == prev_ob.key && cur.value == prev_ob.value
                });
                if !preserved {
                    return Err(format!(
                        "critical obligation '{}={}' cannot be dropped silently on checkpoint",
                        prev_ob.key, prev_ob.value
                    ));
                }
            }
        }
        if self.status == TaskStatus::Completed {
            if !self.unchecked_steps.is_empty() {
                return Err(format!(
                    "cannot transition task '{}' to completed while {} unchecked step(s) remain",
                    self.task_id,
                    self.unchecked_steps.len()
                ));
            }
            if self.has_unresolved_pending_operations() {
                return Err(format!(
                    "cannot transition task '{}' to completed while unresolved pending_operations remain",
                    self.task_id
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_packet() -> TaskPacket {
        TaskPacket {
            schema_version: TASK_PACKET_SCHEMA_VERSION.to_owned(),
            task_id: "release-prep_01".to_owned(),
            revision: 1,
            title: "Prepare release checklist".to_owned(),
            status: TaskStatus::Open,
            criterion_revision: "2brain.criterion/v1".to_owned(),
            scope_repos: vec!["vault".to_owned()],
            obligations: vec![TaskObligation {
                key: "publish".to_owned(),
                value: "false".to_owned(),
                critical: true,
            }],
            budget: TaskBudget {
                max_actions: 10,
                spent_actions: 2,
                max_tokens: 10_000,
                spent_tokens: 1_200,
            },
            completed_steps: vec!["read_changelog".to_owned()],
            unchecked_steps: vec!["verify_backup".to_owned()],
            rejected_routes: vec![],
            pending_operations: vec![],
            evidence_digests: BTreeMap::new(),
            updated_by: "client-a".to_owned(),
            updated_unix: 1_700_000_000,
        }
    }

    #[test]
    fn task_packet_enforces_critical_obligations_and_monotonic_budget() {
        let prev = sample_packet();
        assert!(prev.validate().is_ok());

        let mut drop_critical = prev.clone();
        drop_critical.obligations.clear();
        assert!(
            drop_critical
                .validate_transition_from(&prev, false)
                .unwrap_err()
                .contains("publish=false")
        );
        assert!(drop_critical.validate_transition_from(&prev, true).is_ok());

        let mut shrink_budget = prev.clone();
        shrink_budget.budget.spent_actions = 1;
        assert!(
            shrink_budget
                .validate_transition_from(&prev, false)
                .unwrap_err()
                .contains("spent_actions")
        );

        assert!(TaskPacket::validate_id("../escape").is_err());
    }

    #[test]
    fn task_packet_rejects_completed_with_unchecked_steps_or_pending_ops() {
        let prev = sample_packet();
        assert!(!prev.has_unresolved_pending_operations());

        // Cannot write Completed while unchecked_steps is non-empty,
        // while structural read `validate()` preserves readability of legacy pre-v0.6.3 packets (B5).
        let mut with_unchecked = prev.clone();
        with_unchecked.status = TaskStatus::Completed;
        assert!(with_unchecked.validate().is_ok());
        assert!(with_unchecked.validate_for_write().is_err());
        assert!(
            with_unchecked
                .validate_transition_from(&prev, false)
                .unwrap_err()
                .contains("unchecked step")
        );

        // Cannot write Completed while pending_operations has executing or unknown state.
        for state in ["executing", "unknown", "reserved"] {
            let mut with_pending = prev.clone();
            with_pending.unchecked_steps.clear();
            with_pending.status = TaskStatus::Completed;
            with_pending.pending_operations.push(PendingOperationRef {
                request_id: "req-1".to_owned(),
                verb: "edit".to_owned(),
                target: "notes/a.md".to_owned(),
                state: state.to_owned(),
            });
            assert!(with_pending.has_unresolved_pending_operations());
            assert!(with_pending.validate().is_ok());
            assert!(with_pending.validate_for_write().is_err());
            assert!(
                with_pending
                    .validate_transition_from(&prev, false)
                    .unwrap_err()
                    .contains("pending_operations")
            );
        }

        // Allowed once unchecked_steps are empty and all pending_operations are resolved.
        let mut clean_completed = prev.clone();
        clean_completed.unchecked_steps.clear();
        clean_completed.status = TaskStatus::Completed;
        clean_completed
            .pending_operations
            .push(PendingOperationRef {
                request_id: "req-1".to_owned(),
                verb: "edit".to_owned(),
                target: "notes/a.md".to_owned(),
                state: "committed".to_owned(),
            });
        assert!(!clean_completed.has_unresolved_pending_operations());
        assert!(clean_completed.validate().is_ok());
        assert!(clean_completed.validate_for_write().is_ok());
        assert!(
            clean_completed
                .validate_transition_from(&prev, false)
                .is_ok()
        );
    }
}
