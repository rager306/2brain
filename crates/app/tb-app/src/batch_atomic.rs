//! Atomic single-repo multi-file planning and commit for disjoint `tb_batch` sequences.
//!
//! Routes eligible batches through [`WorkspaceStore::commit_atomic_batch`] (ONE `write.lock`,
//! ONE `O_NOFOLLOW` `note_root_fd`, ONE Git commit, full compensating rollback) and ONE
//! incremental snapshot refresh (`App::refresh_after_mutation_for`), falling back to sequential
//! execution ONLY when the store does not support atomic batches (`!supports_atomic_batch()` or
//! `StoreError::Unsupported`), spans multiple repos, touches a path twice, or renames binary data.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tb_contracts::Locator;
use tb_syntax::{Anchor, parse_document};

use crate::write_core::attach_post_write_diagnostics;
use crate::{
    App, AppError, AtomicWriteOp, MutationReceipt, StoreError, VaultSnapshot, WorkspaceStore,
};

fn is_block_id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

/// Validate a `^block-id` slug (`1..=64` ASCII alphanumeric, `-`, `_`).
pub fn validate_block_id(raw: &str) -> Result<&str, AppError> {
    let trimmed = raw.trim().strip_prefix('^').unwrap_or(raw.trim());
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(AppError::InvalidArguments(
            "block_id must be 1..=64 characters".into(),
        ));
    }
    if !trimmed.bytes().all(is_block_id_byte) {
        return Err(AppError::InvalidArguments(format!(
            "invalid block_id '{trimmed}': only ASCII letters, digits, '-' and '_' are allowed"
        )));
    }
    Ok(trimmed)
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BlockLineSelector<'a> {
    pub(crate) line: Option<usize>,
    pub(crate) match_text: Option<&'a str>,
    pub(crate) heading: Option<&'a str>,
}

fn find_heading_target_line(lines: &[String], heading: &str) -> Result<usize, AppError> {
    let h_norm = heading.trim().trim_start_matches('#').trim();
    let heading_idx = lines
        .iter()
        .position(|l| {
            let t = l.trim_start();
            t.starts_with('#') && t.trim_start_matches('#').trim() == h_norm
        })
        .ok_or_else(|| AppError::NotFound(format!("heading '{heading}' not found")))?;
    Ok(((heading_idx + 1)..lines.len())
        .find(|&i| !lines[i].trim().is_empty())
        .unwrap_or(heading_idx))
}

fn resolve_block_target_idx(
    lines: &[String],
    selector: BlockLineSelector<'_>,
) -> Result<usize, AppError> {
    if let Some(ln) = selector.line {
        if ln == 0 || ln > lines.len() {
            return Err(AppError::InvalidArguments(format!(
                "line {ln} out of range (1..={})",
                lines.len()
            )));
        }
        return Ok(ln - 1);
    }
    if let Some(needle) = selector.match_text {
        return lines
            .iter()
            .position(|l| l.contains(needle))
            .ok_or_else(|| AppError::NotFound(format!("match_text '{needle}' not found")));
    }
    if let Some(h) = selector.heading {
        return find_heading_target_line(lines, h);
    }
    lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .ok_or_else(|| AppError::InvalidArguments("no non-empty line in file".into()))
}

pub(crate) fn insert_block_id_into_content(
    raw: &str,
    block_id: &str,
    selector: BlockLineSelector<'_>,
) -> Result<String, AppError> {
    let trailing_nl = raw.ends_with('\n');
    let mut lines: Vec<String> = raw.lines().map(str::to_owned).collect();
    if lines.is_empty() {
        return Err(AppError::InvalidArguments(
            "cannot assign block_id to empty file".into(),
        ));
    }

    let target_idx = resolve_block_target_idx(&lines, selector)?;
    let target = &mut lines[target_idx];
    let suffix = format!(" ^{block_id}");
    if target.ends_with(&suffix) {
        return Err(AppError::AlreadyExists(format!(
            "line already carries ^{block_id}"
        )));
    }
    target.push_str(&suffix);

    let mut out = lines.join("\n");
    if trailing_nl {
        out.push('\n');
    }
    Ok(out)
}

/// Compare a caller-supplied CAS guard (8-hex short guard or `sha256:`/64-hex digest) against
/// live disk hashes.
pub(crate) fn matches_live_cas(expected_hash: &str, live_guard: &str, live_sha: &str) -> bool {
    let norm = expected_hash
        .strip_prefix("sha256:")
        .unwrap_or(expected_hash);
    norm == live_guard || norm.eq_ignore_ascii_case(live_sha)
}

type CommittedBatch = (Vec<MutationReceipt>, Option<Arc<VaultSnapshot>>);

enum PlannedStepKind {
    DiagnosticWrite {
        verb_key: &'static str,
        locator: Locator,
        receipt_idx: usize,
    },
    Delete {
        locator: Locator,
        receipt_idx: usize,
    },
    Rename {
        receipt_idx: usize,
    },
    AssignBlockId {
        locator: Locator,
        block_id: String,
        receipt_idx: usize,
    },
}

enum AtomicStepPlan {
    Planned {
        step: PlannedStepKind,
        ops: Vec<AtomicWriteOp>,
    },
    FallbackSequential,
}

fn opt_nonempty_str<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn req_nonempty_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, AppError> {
    opt_nonempty_str(args, key)
        .ok_or_else(|| AppError::InvalidArguments(format!("'{key}' is required")))
}

impl<W: WorkspaceStore + 'static> App<W> {
    /// Attempt atomic single-repo execution for a disjoint-path `tb_batch` sequence.
    /// Returns `Ok(None)` when the batch spans multiple repositories, touches the same path more
    /// than once, renames a non-UTF-8 file, or runs on a store without `commit_atomic_batch`.
    pub(crate) fn try_execute_batch_atomic(
        &self,
        parsed_ops: &[(String, Map<String, Value>)],
        scope_to_op_repo: bool,
    ) -> Result<Option<Vec<Value>>, AppError> {
        if !self.store.supports_atomic_batch() || parsed_ops.is_empty() {
            return Ok(None);
        }
        let Some(single_repo) = self.check_single_repo_disjoint(parsed_ops)? else {
            return Ok(None);
        };

        let mut atomic_ops = Vec::with_capacity(parsed_ops.len());
        let mut planned_steps = Vec::with_capacity(parsed_ops.len());
        for (verb, op_args) in parsed_ops {
            match self.plan_atomic_batch_step(verb, op_args, atomic_ops.len())? {
                AtomicStepPlan::Planned { step, ops } => {
                    atomic_ops.extend(ops);
                    planned_steps.push(step);
                }
                AtomicStepPlan::FallbackSequential => return Ok(None),
            }
        }

        let commit_msg = format!("2brain: batch {} operation(s)", parsed_ops.len());
        let Some((receipts, fresh)) =
            self.commit_planned_batch(&single_repo, &atomic_ops, &commit_msg)?
        else {
            return Ok(None);
        };

        planned_steps
            .into_iter()
            .map(|step| materialize_batch_step_payload(step, &receipts, &fresh, scope_to_op_repo))
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    fn commit_planned_batch(
        &self,
        repo: &str,
        atomic_ops: &[AtomicWriteOp],
        commit_msg: &str,
    ) -> Result<Option<CommittedBatch>, AppError> {
        let _in_flight = self.begin_in_flight_mutation();
        let changed_locs: Vec<Locator> = atomic_ops.iter().map(|o| o.locator().clone()).collect();
        match self.store.commit_atomic_batch(repo, atomic_ops, commit_msg) {
            Ok(r) => {
                let fresh = self.refresh_after_mutation_for(&changed_locs);
                Ok(Some((r, fresh)))
            }
            Err(StoreError::Unsupported(_)) => Ok(None),
            Err(err) => {
                let app_err: AppError = err.into();
                if app_err.is_post_effect() {
                    let _ = self.refresh_after_mutation_for(&changed_locs);
                }
                Err(app_err)
            }
        }
    }

    fn step_touched_paths(
        &self,
        verb: &str,
        op_args: &Map<String, Value>,
    ) -> Result<(String, Vec<String>), AppError> {
        let loc = self.parse_locator_arg(op_args)?;
        let mut paths = vec![loc.path.clone()];
        if verb == "rename" {
            let new_path = req_nonempty_str(op_args, "new_path")
                .or_else(|_| req_nonempty_str(op_args, "to"))?;
            let to = Locator::new(&loc.repo, new_path)
                .map_err(|e| AppError::InvalidArguments(e.to_string()))?;
            paths.push(to.path);
        }
        Ok((loc.repo, paths))
    }

    fn check_single_repo_disjoint(
        &self,
        parsed_ops: &[(String, Map<String, Value>)],
    ) -> Result<Option<String>, AppError> {
        let mut single_repo: Option<String> = None;
        let mut touched_paths: BTreeSet<String> = BTreeSet::new();
        for (verb, op_args) in parsed_ops {
            let (repo, paths) = self.step_touched_paths(verb, op_args)?;
            let repo_matches = single_repo.get_or_insert_with(|| repo.clone()) == &repo;
            let all_disjoint = paths.into_iter().all(|p| touched_paths.insert(p));
            if !repo_matches || !all_disjoint {
                return Ok(None);
            }
        }
        Ok(single_repo)
    }

    fn plan_atomic_batch_step(
        &self,
        verb: &str,
        args: &Map<String, Value>,
        receipt_idx: usize,
    ) -> Result<AtomicStepPlan, AppError> {
        let loc = self.parse_locator_arg(args)?;
        match verb {
            "create_file" => {
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'content' is required".into()))?;
                Ok(AtomicStepPlan::Planned {
                    step: PlannedStepKind::DiagnosticWrite {
                        verb_key: "create_file",
                        locator: loc.clone(),
                        receipt_idx,
                    },
                    ops: vec![AtomicWriteOp::Create {
                        locator: loc,
                        content: content.to_owned(),
                    }],
                })
            }
            "write_file" => {
                let expected_hash = req_nonempty_str(args, "expected_hash")?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| AppError::InvalidArguments("'content' is required".into()))?;
                Ok(AtomicStepPlan::Planned {
                    step: PlannedStepKind::DiagnosticWrite {
                        verb_key: "write_file",
                        locator: loc.clone(),
                        receipt_idx,
                    },
                    ops: vec![AtomicWriteOp::WriteCas {
                        locator: loc,
                        expected_hash: expected_hash.to_owned(),
                        content: content.to_owned(),
                    }],
                })
            }
            "edit_file" => self.plan_atomic_edit_step(loc, args, receipt_idx),
            "delete_file" => {
                let expected_hash = req_nonempty_str(args, "expected_hash")?;
                Ok(AtomicStepPlan::Planned {
                    step: PlannedStepKind::Delete {
                        locator: loc.clone(),
                        receipt_idx,
                    },
                    ops: vec![AtomicWriteOp::DeleteCas {
                        locator: loc,
                        expected_hash: expected_hash.to_owned(),
                    }],
                })
            }
            "rename" => self.plan_atomic_rename_step(loc, args, receipt_idx),
            "assign_block_id" => self.plan_atomic_assign_block_step(loc, args, receipt_idx),
            other => Err(AppError::Unsupported(format!(
                "unsupported batch op '{other}'"
            ))),
        }
    }

    fn read_verified_utf8_for_batch(
        &self,
        loc: &Locator,
        expected_hash: &str,
    ) -> Result<String, AppError> {
        let (bytes, receipt) = self.store.read_exact(loc)?;
        let live_guard = receipt.write_guard.to_hex();
        let live_sha = receipt.sha256.to_hex();
        if !matches_live_cas(expected_hash, &live_guard, &live_sha) {
            return Err(AppError::CasMismatch(format!(
                "expected_hash '{expected_hash}' does not match live '{live_guard}'"
            )));
        }
        String::from_utf8(bytes)
            .map_err(|_| AppError::InvalidUtf8(format!("{}/{}", loc.repo, loc.path)))
    }

    fn plan_atomic_edit_step(
        &self,
        loc: Locator,
        args: &Map<String, Value>,
        receipt_idx: usize,
    ) -> Result<AtomicStepPlan, AppError> {
        let expected_hash = req_nonempty_str(args, "expected_hash")?;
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
        let live_text = self.read_verified_utf8_for_batch(&loc, expected_hash)?;
        if old_str.is_empty() || !live_text.contains(old_str) {
            return Err(AppError::InvalidArguments(
                "target text not found in current file".into(),
            ));
        }
        let updated = live_text.replacen(old_str, new_str, 1);
        Ok(AtomicStepPlan::Planned {
            step: PlannedStepKind::DiagnosticWrite {
                verb_key: "edit_file",
                locator: loc.clone(),
                receipt_idx,
            },
            ops: vec![AtomicWriteOp::WriteCas {
                locator: loc,
                expected_hash: expected_hash.to_owned(),
                content: updated,
            }],
        })
    }

    fn plan_atomic_rename_step(
        &self,
        from: Locator,
        args: &Map<String, Value>,
        receipt_idx: usize,
    ) -> Result<AtomicStepPlan, AppError> {
        let expected_hash = req_nonempty_str(args, "expected_hash")?;
        let new_path =
            req_nonempty_str(args, "new_path").or_else(|_| req_nonempty_str(args, "to"))?;
        let to = Locator::new(&from.repo, new_path)
            .map_err(|e| AppError::InvalidArguments(e.to_string()))?;
        let (bytes, receipt) = self.store.read_exact(&from)?;
        let live_guard = receipt.write_guard.to_hex();
        let live_sha = receipt.sha256.to_hex();
        if !matches_live_cas(expected_hash, &live_guard, &live_sha) {
            return Err(AppError::CasMismatch(format!(
                "expected_hash '{expected_hash}' does not match live '{live_guard}'"
            )));
        }
        let Ok(live_text) = String::from_utf8(bytes) else {
            return Ok(AtomicStepPlan::FallbackSequential);
        };
        Ok(AtomicStepPlan::Planned {
            step: PlannedStepKind::Rename { receipt_idx },
            ops: vec![
                AtomicWriteOp::Create {
                    locator: to,
                    content: live_text,
                },
                AtomicWriteOp::DeleteCas {
                    locator: from,
                    expected_hash: expected_hash.to_owned(),
                },
            ],
        })
    }

    fn plan_atomic_assign_block_step(
        &self,
        loc: Locator,
        args: &Map<String, Value>,
        receipt_idx: usize,
    ) -> Result<AtomicStepPlan, AppError> {
        let expected_hash = req_nonempty_str(args, "expected_hash")?;
        let block_id = validate_block_id(req_nonempty_str(args, "block_id")?)?.to_owned();
        let live_text = self.read_verified_utf8_for_batch(&loc, expected_hash)?;
        if let Ok(doc) = parse_document(live_text.as_bytes())
            && doc
                .anchors
                .iter()
                .any(|a| matches!(a, Anchor::Block { id, .. } if id == &block_id))
        {
            return Err(AppError::AlreadyExists(format!(
                "block id '^{block_id}' already exists in {}/{}",
                loc.repo, loc.path
            )));
        }
        let line = args
            .get("line")
            .and_then(Value::as_u64)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX));
        let match_text = opt_nonempty_str(args, "match_text");
        let heading = opt_nonempty_str(args, "heading");
        let updated = insert_block_id_into_content(
            &live_text,
            &block_id,
            BlockLineSelector {
                line,
                match_text,
                heading,
            },
        )?;
        Ok(AtomicStepPlan::Planned {
            step: PlannedStepKind::AssignBlockId {
                locator: loc.clone(),
                block_id,
                receipt_idx,
            },
            ops: vec![AtomicWriteOp::WriteCas {
                locator: loc,
                expected_hash: expected_hash.to_owned(),
                content: updated,
            }],
        })
    }
}

fn materialize_batch_step_payload(
    step: PlannedStepKind,
    receipts: &[MutationReceipt],
    fresh: &Option<Arc<VaultSnapshot>>,
    scope_to_op_repo: bool,
) -> Result<Value, AppError> {
    let get = |idx: usize| -> Result<&MutationReceipt, AppError> {
        receipts.get(idx).ok_or_else(|| {
            AppError::OutcomeUnknown(format!(
                "atomic batch receipt index {idx} out of bounds (len={})",
                receipts.len()
            ))
        })
    };
    match step {
        PlannedStepKind::DiagnosticWrite {
            verb_key,
            locator,
            receipt_idx,
        } => {
            let mut payload = json!({ verb_key: get(receipt_idx)? });
            let scope = scope_to_op_repo.then_some(locator.repo.as_str());
            attach_post_write_diagnostics(&mut payload, fresh.clone(), &locator, scope);
            Ok(payload)
        }
        PlannedStepKind::Delete {
            locator,
            receipt_idx,
        } => Ok(json!({
            "delete_file": {
                "repo": locator.repo,
                "path": locator.path,
                "deleted": true,
                "commit": get(receipt_idx)?.commit,
            }
        })),
        PlannedStepKind::Rename { receipt_idx } => Ok(json!({ "rename": get(receipt_idx)? })),
        PlannedStepKind::AssignBlockId {
            locator,
            block_id,
            receipt_idx,
        } => Ok(json!({
            "assign_block_id": {
                "repo": locator.repo,
                "path": locator.path,
                "block_id": block_id,
                "receipt": get(receipt_idx)?,
            }
        })),
    }
}
