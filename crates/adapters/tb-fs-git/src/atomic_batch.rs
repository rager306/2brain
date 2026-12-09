//! Atomic multi-file batch commits (`Create` / `WriteCas` / `DeleteCas`) under ONE
//! `write.lock`, ONE `O_DIRECTORY | O_NOFOLLOW` `note_root_fd`, and ONE Git commit, with
//! full compensating rollback and unborn-`HEAD` / `> 256`-path index cleanup (`ADR-0015` #3).

use std::collections::BTreeSet;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::process::Command;

use rustix::fs::{AtFlags, statat, unlinkat};
use tb_app::{AtomicWriteOp, MutationReceipt, StoreError};
use tb_contracts::{RevisionDigest, WriteGuardHash};

use crate::confinement::{
    acquire_workspace_write_lock, atomic_write_in_dirfd, open_confined_parent_dir_from_dirfd,
    reject_symlink_leaf, verify_live_cas_from_dirfd,
};
use crate::git_ops::{git_commit_paths, run_git_with_nul_pathspecs};
use crate::{FsWorkspaceStore, IngestWriteOp};

impl FsWorkspaceStore {
    /// Atomically commit a batch of ingest writes for a single repository under one `write.lock`
    /// and a single Git commit, with compensating rollback if any write or commit step fails.
    pub fn commit_ingest_batch(
        &self,
        repo: &str,
        items: &[IngestWriteOp],
        commit_message: &str,
    ) -> Result<Vec<MutationReceipt>, StoreError> {
        let ops: Vec<AtomicWriteOp> = items
            .iter()
            .map(|item| match &item.expected_hash {
                Some(expected) => AtomicWriteOp::WriteCas {
                    locator: item.locator.clone(),
                    expected_hash: expected.clone(),
                    content: item.content.clone(),
                },
                None => AtomicWriteOp::Create {
                    locator: item.locator.clone(),
                    content: item.content.clone(),
                },
            })
            .collect();
        self.commit_atomic_batch(repo, &ops, commit_message)
    }

    /// Atomically commit a heterogeneous multi-file batch (`Create` / `WriteCas` / `DeleteCas`)
    /// for a single repository under ONE `write.lock`, ONE `O_NOFOLLOW` `note_root_fd`, and
    /// ONE Git commit, with full compensating rollback on any failure (`ADR-0015` Amendment #3).
    pub fn commit_atomic_batch(
        &self,
        repo: &str,
        ops: &[AtomicWriteOp],
        commit_message: &str,
    ) -> Result<Vec<MutationReceipt>, StoreError> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        validate_atomic_batch_targets(repo, ops)?;
        let member_root = self.root_for(repo)?;
        let _lock = acquire_workspace_write_lock(&self.write_lock, &member_root)?;
        let (canonical_root, note_root, note_root_fd, mp) = self.note_root_for(repo)?;

        let preflight = preflight_atomic_batch(note_root_fd.as_fd(), &note_root, ops)?;
        let applied = apply_all_ops_or_rollback(note_root_fd.as_fd(), ops, preflight)?;

        let git_rels: Vec<String> = ops
            .iter()
            .map(|o| mp.note_rel_to_member_rel(&o.locator().path))
            .collect();
        let rel_paths: Vec<&str> = git_rels.iter().map(String::as_str).collect();
        let commit = match git_commit_paths(&canonical_root, &rel_paths, commit_message) {
            Ok(c) => c,
            Err(git_err) => {
                let unstage_res = unstage_git_paths(&canonical_root, &rel_paths);
                return Err(rollback_with_unstage_status(
                    note_root_fd.as_fd(),
                    applied,
                    git_err,
                    unstage_res.err(),
                ));
            }
        };

        Ok(ops
            .iter()
            .map(|op| receipt_for_atomic_op(op, commit.clone()))
            .collect())
    }
}

type AppliedBatch = Vec<(String, Option<Vec<u8>>)>;

fn apply_all_ops_or_rollback(
    note_root_fd: BorrowedFd<'_>,
    ops: &[AtomicWriteOp],
    preflight: Vec<Option<Vec<u8>>>,
) -> Result<AppliedBatch, StoreError> {
    let mut applied: AppliedBatch = Vec::with_capacity(ops.len());
    for (op, prior) in ops.iter().zip(preflight) {
        match apply_atomic_op(note_root_fd, op) {
            Ok(()) => applied.push((op.locator().path.clone(), prior)),
            Err(write_err) => {
                return Err(rollback_applied_batch(note_root_fd, applied, write_err));
            }
        }
    }
    Ok(applied)
}

fn duplicate_target_error(op: &AtomicWriteOp) -> StoreError {
    let loc = op.locator();
    match op {
        AtomicWriteOp::Create { .. } => {
            StoreError::AlreadyExists(format!("{}/{}", loc.repo, loc.path))
        }
        _ => StoreError::InvalidEdit(format!(
            "duplicate target path '{}' in atomic batch",
            loc.path
        )),
    }
}

fn validate_atomic_batch_targets(repo: &str, ops: &[AtomicWriteOp]) -> Result<(), StoreError> {
    let mut seen = BTreeSet::new();
    for op in ops {
        let loc = op.locator();
        if loc.repo != repo {
            return Err(StoreError::InvalidEdit(format!(
                "atomic batch mixes repositories ('{}' vs '{repo}')",
                loc.repo
            )));
        }
        if !seen.insert(loc.path.as_str()) {
            return Err(duplicate_target_error(op));
        }
    }
    Ok(())
}

fn receipt_for_atomic_op(op: &AtomicWriteOp, commit: Option<String>) -> MutationReceipt {
    let loc = op.locator();
    let bytes = match op {
        AtomicWriteOp::Create { content, .. } | AtomicWriteOp::WriteCas { content, .. } => {
            content.as_bytes()
        }
        AtomicWriteOp::DeleteCas { .. } => b"",
    };
    MutationReceipt {
        repo: loc.repo.clone(),
        path: loc.path.clone(),
        sha256: RevisionDigest::of_bytes(bytes).to_hex(),
        hash: WriteGuardHash::of_bytes(bytes).to_hex(),
        commit,
    }
}

fn preflight_create_absent(
    note_root_fd: BorrowedFd<'_>,
    locator: &tb_contracts::Locator,
) -> Result<(), StoreError> {
    match open_confined_parent_dir_from_dirfd(note_root_fd, &locator.path, false) {
        Ok((parent_fd, file_name)) => {
            if statat(&parent_fd, &file_name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
                return Err(StoreError::AlreadyExists(format!(
                    "{}/{}",
                    locator.repo, locator.path
                )));
            }
            Ok(())
        }
        Err(StoreError::NotFound(_)) => Ok(()),
        Err(err) => Err(err),
    }
}

fn preflight_atomic_batch(
    note_root_fd: BorrowedFd<'_>,
    note_root: &Path,
    ops: &[AtomicWriteOp],
) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
    let mut preflight = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            AtomicWriteOp::Create { locator, .. } => {
                preflight_create_absent(note_root_fd, locator)?;
                preflight.push(None);
            }
            AtomicWriteOp::WriteCas {
                locator,
                expected_hash,
                ..
            }
            | AtomicWriteOp::DeleteCas {
                locator,
                expected_hash,
            } => {
                let prior =
                    verify_live_cas_from_dirfd(note_root_fd, note_root, locator, expected_hash)?;
                preflight.push(Some(prior));
            }
        }
    }
    Ok(preflight)
}

fn apply_atomic_op(note_root_fd: BorrowedFd<'_>, op: &AtomicWriteOp) -> Result<(), StoreError> {
    match op {
        AtomicWriteOp::Create { locator, content } => {
            let (parent_fd, file_name) =
                open_confined_parent_dir_from_dirfd(note_root_fd, &locator.path, true)?;
            if statat(&parent_fd, &file_name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
                return Err(StoreError::AlreadyExists(format!(
                    "{}/{}",
                    locator.repo, locator.path
                )));
            }
            atomic_write_in_dirfd(&parent_fd, &file_name, content.as_bytes())
        }
        AtomicWriteOp::WriteCas {
            locator, content, ..
        } => {
            let (parent_fd, file_name) =
                open_confined_parent_dir_from_dirfd(note_root_fd, &locator.path, false)?;
            reject_symlink_leaf(&parent_fd, &file_name)?;
            atomic_write_in_dirfd(&parent_fd, &file_name, content.as_bytes())
        }
        AtomicWriteOp::DeleteCas { locator, .. } => {
            let (parent_fd, file_name) =
                open_confined_parent_dir_from_dirfd(note_root_fd, &locator.path, false)?;
            reject_symlink_leaf(&parent_fd, &file_name)?;
            unlinkat(&parent_fd, &file_name, AtFlags::empty())
                .map_err(|e| StoreError::Io(format!("unlinkat {}: {e}", locator.path)))
        }
    }
}

fn git_head_exists(canonical_root: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(canonical_root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run_unstage_with_argv(
    canonical_root: &Path,
    base_args: &[&str],
    rel_paths: &[&str],
) -> Result<std::process::Output, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(canonical_root).args(base_args).arg("--");
    for p in rel_paths {
        cmd.arg(p);
    }
    cmd.output()
        .map_err(|e| format!("git unstage spawn failed: {e}"))
}

fn run_unstage_command(
    canonical_root: &Path,
    has_head: bool,
    rel_paths: &[&str],
) -> Result<std::process::Output, String> {
    let (argv_args, nul_args, verb): (&[&str], &[&str], &str) = if has_head {
        (
            &["--literal-pathspecs", "reset", "-q", "HEAD"],
            &[
                "--literal-pathspecs",
                "reset",
                "-q",
                "HEAD",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            "reset",
        )
    } else {
        (
            &[
                "--literal-pathspecs",
                "rm",
                "--cached",
                "--ignore-unmatch",
                "-q",
            ],
            &[
                "--literal-pathspecs",
                "rm",
                "--cached",
                "--ignore-unmatch",
                "-q",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            "rm --cached",
        )
    };
    if rel_paths.len() > 256 {
        return run_git_with_nul_pathspecs(canonical_root, nul_args, rel_paths, verb)
            .map_err(|e| e.to_string());
    }
    run_unstage_with_argv(canonical_root, argv_args, rel_paths)
}

fn unstage_git_paths(canonical_root: &Path, rel_paths: &[&str]) -> Result<(), String> {
    if rel_paths.is_empty() || !canonical_root.join(".git").exists() {
        return Ok(());
    }
    if canonical_root.join(".git/index.lock").exists() {
        // `git add` itself failed on index.lock; index was never modified by our batch.
        return Ok(());
    }
    let out = run_unstage_command(canonical_root, git_head_exists(canonical_root), rel_paths)?;
    if !out.status.success() {
        return Err(format!(
            "git unstage failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn rollback_single_path(
    root_fd: BorrowedFd<'_>,
    rel_path: &str,
    prior: Option<Vec<u8>>,
) -> Result<(), StoreError> {
    let create_parents = prior.is_some();
    let (parent_fd, file_name) =
        open_confined_parent_dir_from_dirfd(root_fd, rel_path, create_parents)?;
    reject_symlink_leaf(&parent_fd, &file_name)?;
    match prior {
        Some(bytes) => atomic_write_in_dirfd(&parent_fd, &file_name, &bytes),
        None => unlinkat(&parent_fd, &file_name, AtFlags::empty())
            .map_err(|e| StoreError::Io(format!("rollback unlink '{rel_path}': {e}"))),
    }
}

fn rollback_with_unstage_status(
    root_fd: BorrowedFd<'_>,
    applied: Vec<(String, Option<Vec<u8>>)>,
    cause: StoreError,
    unstage_err: Option<String>,
) -> StoreError {
    let mut rollback_failures = Vec::new();
    for (rel_path, prior) in applied.into_iter().rev() {
        if let Err(err) = rollback_single_path(root_fd, &rel_path, prior) {
            rollback_failures.push(format!("{rel_path}: {err}"));
        }
    }
    if let Some(u_err) = unstage_err {
        rollback_failures.push(format!("git index unstage: {u_err}"));
    }
    if rollback_failures.is_empty() {
        cause
    } else {
        StoreError::PostEffectFailure(format!(
            "batch failed ({cause}) and rollback had {} failure(s): {}",
            rollback_failures.len(),
            rollback_failures.join("; ")
        ))
    }
}

pub(crate) fn rollback_applied_batch(
    root_fd: BorrowedFd<'_>,
    applied: Vec<(String, Option<Vec<u8>>)>,
    cause: StoreError,
) -> StoreError {
    rollback_with_unstage_status(root_fd, applied, cause, None)
}
