//! Driven adapter: read-only workspace scanner with member confinement (SEM-18),
//! strict UTF-8 decode reporting (SEM-04), and `.2brain/ignore` filtering.

use std::collections::BTreeMap;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, open, openat, renameat, renameat_with, statat, unlinkat,
};
use rustix::io::Errno;
use saphyr::{LoadableYamlNode, Scalar, Yaml};
use serde_json::{Value, json};
use tb_app::{
    MemberPaths, MutationReceipt, ReviewDecision, StoreError, VaultSnapshot, WorkspaceMemberAction,
    WorkspaceStore,
};
use tb_contracts::{
    CasVerified, EvidenceReceipt, Generation, Locator, RevisionDigest, WriteGuardHash, WriteIntent,
};
use thiserror::Error;

mod atomic_batch;
mod code_anchors;
mod confinement;
mod git_ops;
mod scanner;
#[cfg(test)]
#[path = "fs_tests.rs"]
mod tests;
mod write_lock;

pub use git_ops::load_snapshot_at_git_ref;
pub use scanner::{
    CheckSummary, WatcherRefreshResult, check_workspace, check_workspace_with_descriptions,
    load_snapshot, load_snapshot_with_generation, refresh_snapshot_incremental,
};
pub use tb_app::ingest::IngestWriteOp;
pub use write_lock::WorkspaceWriteLock;

use confinement::{
    atomic_write_in_dirfd, confined_read_bytes, confined_read_bytes_from_dirfd,
    open_confined_parent_dir, open_confined_parent_dir_from_dirfd, open_confined_subdir_nofollow,
    reject_symlink_leaf, verify_live_cas_from_dirfd,
};
use git_ops::git_commit_paths;
use scanner::{
    WorkspaceManifestEntry, load_snapshot_inner, parse_workspace_yaml_entries,
    refresh_snapshot_incremental_with_flag, resolve_confined_member_path, splice_repo_yaml_deps,
    splice_yaml_top_level_section, validate_rendered_yaml_mapping, yaml_safe_scalar,
};
use write_lock::acquire_workspace_write_lock;

/// Maximum single-note blob size (8 MiB) hydrated from Git object storage (`tb_content(at_commit=...)`).
pub const MAX_NOTE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum FsError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("symlink escapes member root: {0}")]
    SymlinkEscape(PathBuf),
    #[error("invalid git ref: {0}")]
    InvalidGitRef(String),
}

/// Confined filesystem and Git workspace store (single-repo or multi-member `workspace.yaml`).
#[derive(Clone, Debug)]
pub struct FsWorkspaceStore {
    pub(crate) workspace_root: PathBuf,
    pub(crate) members: Arc<RwLock<BTreeMap<String, PathBuf>>>,
    pub(crate) member_paths: Arc<RwLock<BTreeMap<String, MemberPaths>>>,
    pub(crate) write_lock: Arc<Mutex<()>>,
}

impl FsWorkspaceStore {
    #[must_use]
    pub fn single(repo_name: impl Into<String>, canonical_root: PathBuf) -> Self {
        let mut members = BTreeMap::new();
        members.insert(repo_name.into(), canonical_root.clone());
        Self {
            workspace_root: canonical_root,
            members: Arc::new(RwLock::new(members)),
            member_paths: Arc::new(RwLock::new(BTreeMap::new())),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    #[must_use]
    pub fn multi(workspace_root: PathBuf, members: BTreeMap<String, PathBuf>) -> Self {
        Self::multi_with_paths(workspace_root, members, BTreeMap::new())
    }

    #[must_use]
    pub fn multi_with_paths(
        workspace_root: PathBuf,
        members: BTreeMap<String, PathBuf>,
        member_paths: BTreeMap<String, MemberPaths>,
    ) -> Self {
        Self {
            workspace_root,
            members: Arc::new(RwLock::new(members)),
            member_paths: Arc::new(RwLock::new(member_paths)),
            write_lock: Arc::new(Mutex::new(())),
        }
    }
}

impl FsWorkspaceStore {
    /// Acquire the in-process mutex + interprocess `write.lock` for `repo`.
    ///
    /// # Errors
    /// Returns [`StoreError`] if `repo` escapes workspace bounds or `write.lock` cannot be locked.
    pub fn acquire_repo_write_lock(
        &self,
        repo: &str,
    ) -> Result<WorkspaceWriteLock<'_>, StoreError> {
        let canonical_root = self.root_for(repo)?;
        acquire_workspace_write_lock(&self.write_lock, &canonical_root)
    }

    #[must_use]
    pub fn member_root(&self, repo: &str) -> Option<PathBuf> {
        self.members
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(repo)
            .cloned()
    }

    #[must_use]
    pub fn member_paths_for(&self, repo: &str) -> MemberPaths {
        self.member_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(repo)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn root_for(&self, repo: &str) -> Result<PathBuf, StoreError> {
        self.root_for_dirfd(repo).map(|(p, _)| p)
    }

    /// Revalidate `workspace_root -> member_root -> note_root` component-by-component with
    /// `O_DIRECTORY | O_NOFOLLOW` and return `(member_root, note_root_display, note_root_fd, MemberPaths)`.
    pub(crate) fn note_root_for(
        &self,
        repo: &str,
    ) -> Result<(PathBuf, PathBuf, OwnedFd, MemberPaths), StoreError> {
        let (member_root, member_fd) = self.root_for_dirfd(repo)?;
        let mp = self.member_paths_for(repo);
        let Some(rel) = mp.note_root_prefix() else {
            return Ok((member_root.clone(), member_root, member_fd, mp));
        };
        let note_fd = match open_confined_subdir_nofollow(member_fd.as_fd(), rel, &member_root) {
            Ok(Some(fd)) => fd,
            Ok(None) => {
                return Err(StoreError::NotFound(format!(
                    "member '{repo}' memory_root '{rel}' not found"
                )));
            }
            Err(FsError::SymlinkEscape(p)) => {
                return Err(StoreError::SymlinkEscape(p.display().to_string()));
            }
            Err(FsError::Io { path, source }) => {
                return Err(StoreError::Io(format!("{}: {source}", path.display())));
            }
            Err(FsError::InvalidGitRef(msg)) => return Err(StoreError::InvalidEdit(msg)),
        };
        let note_root = member_root.join(rel);
        Ok((member_root, note_root, note_fd, mp))
    }

    fn sync_members_from(&self, fresh_store: &FsWorkspaceStore) {
        let fresh_members = fresh_store
            .members
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let fresh_paths = fresh_store
            .member_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        *self
            .members
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fresh_members;
        *self
            .member_paths
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fresh_paths;
    }

    /// Watcher reload entry point: keeps `FsWorkspaceStore.members` and `member_paths`
    /// synchronized whenever a full reload executes (explicitly or via incremental fallback).
    pub fn refresh_for_watcher(
        &self,
        prev: &VaultSnapshot,
        changed_paths: &[PathBuf],
        force_full: bool,
        next_generation: Generation,
    ) -> Result<VaultSnapshot, FsError> {
        let res =
            self.refresh_for_watcher_detailed(prev, changed_paths, force_full, next_generation)?;
        Ok(res.snapshot.unwrap_or_else(|| {
            let mut unchanged = prev.clone();
            unchanged.generation = next_generation;
            unchanged
        }))
    }

    /// Detailed watcher reload entry point returning `snapshot: None` (zero `VaultSnapshot` clone)
    /// when disk state already matches `prev`, plus `did_full` and `search_compacted` telemetry flags.
    pub fn refresh_for_watcher_detailed(
        &self,
        prev: &VaultSnapshot,
        changed_paths: &[PathBuf],
        force_full: bool,
        next_generation: Generation,
    ) -> Result<WatcherRefreshResult, FsError> {
        if force_full {
            let (fresh_store, snap) = load_snapshot_inner(&self.workspace_root, next_generation)?;
            self.sync_members_from(&fresh_store);
            return Ok(WatcherRefreshResult {
                snapshot: Some(snap),
                did_full: true,
                search_compacted: false,
            });
        }
        let outcome = refresh_snapshot_incremental_with_flag(
            &self.workspace_root,
            prev,
            changed_paths,
            next_generation,
        )?;
        if outcome.did_full
            && let Some(ref snap) = outcome.snapshot
        {
            let mut next_members = BTreeMap::new();
            for (repo, meta) in snap.members.iter() {
                next_members.insert(repo.clone(), PathBuf::from(&meta.root));
            }
            *self
                .members
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = next_members;
            *self
                .member_paths
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = (*snap.member_paths).clone();
        }
        Ok(WatcherRefreshResult {
            snapshot: outcome.snapshot,
            did_full: outcome.did_full,
            search_compacted: outcome.search_compacted,
        })
    }

    pub(crate) fn root_for_dirfd(&self, repo: &str) -> Result<(PathBuf, OwnedFd), StoreError> {
        let stored = self
            .member_root(repo)
            .ok_or_else(|| StoreError::NotFound(format!("unknown member '{repo}'")))?;
        // Revalidate every component from `workspace_root` to `stored` with `O_NOFOLLOW`
        // so a post-load member-dir symlink swap can never redirect reads/writes outside the workspace.
        let rel = stored.strip_prefix(&self.workspace_root).map_err(|_| {
            StoreError::SymlinkEscape(format!("member '{repo}' root escapes workspace boundary"))
        })?;
        let mut dir_fd = open(
            &self.workspace_root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| StoreError::Io(format!("open workspace root: {e}")))?;
        for comp in rel.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(seg) => {
                    dir_fd = openat(
                        &dir_fd,
                        seg,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(|errno| {
                        if errno == Errno::LOOP || errno == Errno::NOTDIR {
                            StoreError::SymlinkEscape(format!(
                                "member '{repo}' path component '{}' is a symlink or non-directory",
                                seg.to_string_lossy()
                            ))
                        } else {
                            StoreError::Io(format!(
                                "openat member '{repo}' segment '{}': {errno}",
                                seg.to_string_lossy()
                            ))
                        }
                    })?;
                }
                _ => {
                    return Err(StoreError::SymlinkEscape(format!(
                        "member '{repo}' contains disallowed path component"
                    )));
                }
            }
        }
        Ok((stored, dir_fd))
    }
}

impl WorkspaceStore for FsWorkspaceStore {
    fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
        let (_member_root, note_root, note_root_fd, _mp) = self.note_root_for(&locator.repo)?;
        let candidate = note_root.join(&locator.path);
        let bytes = match confined_read_bytes_from_dirfd(
            note_root_fd.as_fd(),
            &note_root,
            Path::new(&locator.path),
            &candidate,
        ) {
            Ok(Some(b)) => b,
            Ok(None) => {
                return Err(StoreError::NotFound(format!(
                    "{}/{}",
                    locator.repo, locator.path
                )));
            }
            Err(FsError::SymlinkEscape(p)) => {
                return Err(StoreError::SymlinkEscape(p.display().to_string()));
            }
            Err(FsError::Io { path, source }) => {
                return Err(StoreError::Io(format!("{}: {source}", path.display())));
            }
            Err(FsError::InvalidGitRef(msg)) => {
                return Err(StoreError::InvalidEdit(msg));
            }
        };
        let sha256 = RevisionDigest::of_bytes(&bytes);
        let write_guard = WriteGuardHash::of_bytes(&bytes);
        let total_bytes = bytes.len();
        let receipt = EvidenceReceipt {
            locator: locator.clone(),
            sha256,
            write_guard,
            total_bytes,
            byte_start: 0,
            byte_end: total_bytes,
            truncated: false,
            generation: Generation(0),
        };
        Ok((bytes, receipt))
    }

    fn commit_verified(&self, intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
        let receipt = self.write_file_cas(
            intent.locator(),
            &intent.expected_guard().to_hex(),
            intent.new_content(),
            &format!("2brain: write {}", intent.locator().path),
        )?;
        Ok(receipt.commit.unwrap_or(receipt.hash))
    }

    fn reload_snapshot(
        &self,
        next_generation: Generation,
    ) -> Result<Option<VaultSnapshot>, StoreError> {
        let (fresh_store, snap) = load_snapshot_inner(&self.workspace_root, next_generation)
            .map_err(|e| StoreError::Io(e.to_string()))?;
        self.sync_members_from(&fresh_store);
        Ok(Some(snap))
    }

    fn reload_snapshot_incremental(
        &self,
        prev: &VaultSnapshot,
        changed: &[Locator],
        next_generation: Generation,
    ) -> Result<Option<VaultSnapshot>, StoreError> {
        if changed.is_empty() || changed.len() > 16 {
            return self.reload_snapshot(next_generation);
        }
        let mut paths = Vec::with_capacity(changed.len());
        for loc in changed {
            let fname = Path::new(&loc.path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if fname == "workspace.yaml"
                || fname == "repo.yaml"
                || fname == "ignore"
                || fname.ends_with(".type.yaml")
            {
                return self.reload_snapshot(next_generation);
            }
            let Ok((_mroot, note_root, _fd, _mp)) = self.note_root_for(&loc.repo) else {
                return self.reload_snapshot(next_generation);
            };
            paths.push(note_root.join(&loc.path));
        }
        let snap = self
            .refresh_for_watcher(prev, &paths, false, next_generation)
            .map_err(|e| StoreError::Io(e.to_string()))?;
        Ok(Some(snap))
    }

    fn workspace_root(&self) -> Option<&Path> {
        Some(&self.workspace_root)
    }

    fn load_snapshot_at_git_ref(
        &self,
        repo: &str,
        git_ref: &str,
    ) -> Result<VaultSnapshot, StoreError> {
        let canonical_root = self.root_for(repo)?;
        load_snapshot_at_git_ref(&canonical_root, git_ref).map_err(|e| match e {
            FsError::InvalidGitRef(msg) => StoreError::InvalidEdit(msg),
            FsError::SymlinkEscape(p) => StoreError::SymlinkEscape(p.display().to_string()),
            FsError::Io { path, source } => StoreError::Io(format!("{}: {source}", path.display())),
        })
    }

    fn read_exact_at_git_ref(
        &self,
        locator: &Locator,
        git_ref: &str,
    ) -> Result<(Vec<u8>, EvidenceReceipt, String), StoreError> {
        git_ops::read_exact_at_git_ref_impl(self, locator, git_ref)
    }

    fn create_file(
        &self,
        locator: &Locator,
        content: &str,
        commit_message: &str,
    ) -> Result<MutationReceipt, StoreError> {
        let member_root = self.root_for(&locator.repo)?;
        let _lock = acquire_workspace_write_lock(&self.write_lock, &member_root)?;
        let (canonical_root, _note_root, note_root_fd, mp) = self.note_root_for(&locator.repo)?;
        let (parent_fd, file_name) =
            open_confined_parent_dir_from_dirfd(note_root_fd.as_fd(), &locator.path, true)?;
        if statat(&parent_fd, &file_name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            return Err(StoreError::AlreadyExists(format!(
                "{}/{}",
                locator.repo, locator.path
            )));
        }
        atomic_write_in_dirfd(&parent_fd, &file_name, content.as_bytes())?;
        let git_rel = mp.note_rel_to_member_rel(&locator.path);
        let commit = match git_commit_paths(&canonical_root, &[git_rel.as_str()], commit_message) {
            Ok(c) => c,
            Err(git_err) => {
                return match unlinkat(&parent_fd, &file_name, AtFlags::empty()) {
                    Ok(()) => Err(git_err),
                    Err(unlink_err) => Err(StoreError::PostEffectFailure(format!(
                        "git commit failed ({git_err}) and rollback unlink failed ({unlink_err})"
                    ))),
                };
            }
        };
        let bytes = content.as_bytes();
        Ok(MutationReceipt {
            repo: locator.repo.clone(),
            path: locator.path.clone(),
            sha256: RevisionDigest::of_bytes(bytes).to_hex(),
            hash: WriteGuardHash::of_bytes(bytes).to_hex(),
            commit,
        })
    }

    fn write_file_cas(
        &self,
        locator: &Locator,
        expected_hash: &str,
        content: &str,
        commit_message: &str,
    ) -> Result<MutationReceipt, StoreError> {
        let member_root = self.root_for(&locator.repo)?;
        let _lock = acquire_workspace_write_lock(&self.write_lock, &member_root)?;
        let (canonical_root, note_root, note_root_fd, mp) = self.note_root_for(&locator.repo)?;
        let prior_bytes =
            verify_live_cas_from_dirfd(note_root_fd.as_fd(), &note_root, locator, expected_hash)?;
        let (parent_fd, file_name) =
            open_confined_parent_dir_from_dirfd(note_root_fd.as_fd(), &locator.path, false)?;
        reject_symlink_leaf(&parent_fd, &file_name)?;
        atomic_write_in_dirfd(&parent_fd, &file_name, content.as_bytes())?;
        let git_rel = mp.note_rel_to_member_rel(&locator.path);
        let commit = match git_commit_paths(&canonical_root, &[git_rel.as_str()], commit_message) {
            Ok(c) => c,
            Err(git_err) => {
                return match atomic_write_in_dirfd(&parent_fd, &file_name, &prior_bytes) {
                    Ok(()) => Err(git_err),
                    Err(restore_err) => Err(StoreError::PostEffectFailure(format!(
                        "git commit failed ({git_err}) and rollback restore failed ({restore_err})"
                    ))),
                };
            }
        };
        let bytes = content.as_bytes();
        Ok(MutationReceipt {
            repo: locator.repo.clone(),
            path: locator.path.clone(),
            sha256: RevisionDigest::of_bytes(bytes).to_hex(),
            hash: WriteGuardHash::of_bytes(bytes).to_hex(),
            commit,
        })
    }

    fn edit_file_cas(
        &self,
        locator: &Locator,
        expected_hash: &str,
        old_str: &str,
        new_str: &str,
        commit_message: &str,
    ) -> Result<MutationReceipt, StoreError> {
        let member_root = self.root_for(&locator.repo)?;
        let _lock = acquire_workspace_write_lock(&self.write_lock, &member_root)?;
        let (canonical_root, note_root, note_root_fd, mp) = self.note_root_for(&locator.repo)?;
        let live_bytes =
            verify_live_cas_from_dirfd(note_root_fd.as_fd(), &note_root, locator, expected_hash)?;
        let live_text = std::str::from_utf8(&live_bytes)
            .map_err(|_| StoreError::InvalidUtf8(format!("{}/{}", locator.repo, locator.path)))?;
        if old_str.is_empty() || !live_text.contains(old_str) {
            return Err(StoreError::InvalidEdit(
                "target text not found in current file".to_owned(),
            ));
        }
        let updated = live_text.replacen(old_str, new_str, 1);
        let (parent_fd, file_name) =
            open_confined_parent_dir_from_dirfd(note_root_fd.as_fd(), &locator.path, false)?;
        reject_symlink_leaf(&parent_fd, &file_name)?;
        atomic_write_in_dirfd(&parent_fd, &file_name, updated.as_bytes())?;
        let git_rel = mp.note_rel_to_member_rel(&locator.path);
        let commit = match git_commit_paths(&canonical_root, &[git_rel.as_str()], commit_message) {
            Ok(c) => c,
            Err(git_err) => {
                return match atomic_write_in_dirfd(&parent_fd, &file_name, &live_bytes) {
                    Ok(()) => Err(git_err),
                    Err(restore_err) => Err(StoreError::PostEffectFailure(format!(
                        "git commit failed ({git_err}) and rollback restore failed ({restore_err})"
                    ))),
                };
            }
        };
        let bytes = updated.as_bytes();
        Ok(MutationReceipt {
            repo: locator.repo.clone(),
            path: locator.path.clone(),
            sha256: RevisionDigest::of_bytes(bytes).to_hex(),
            hash: WriteGuardHash::of_bytes(bytes).to_hex(),
            commit,
        })
    }

    fn delete_file_cas(
        &self,
        locator: &Locator,
        expected_hash: &str,
        commit_message: &str,
    ) -> Result<Option<String>, StoreError> {
        let member_root = self.root_for(&locator.repo)?;
        let _lock = acquire_workspace_write_lock(&self.write_lock, &member_root)?;
        let (canonical_root, note_root, note_root_fd, mp) = self.note_root_for(&locator.repo)?;
        let prior_bytes =
            verify_live_cas_from_dirfd(note_root_fd.as_fd(), &note_root, locator, expected_hash)?;
        let (parent_fd, file_name) =
            open_confined_parent_dir_from_dirfd(note_root_fd.as_fd(), &locator.path, false)?;
        reject_symlink_leaf(&parent_fd, &file_name)?;
        unlinkat(&parent_fd, &file_name, AtFlags::empty())
            .map_err(|e| StoreError::Io(format!("unlinkat {}: {e}", locator.path)))?;
        let git_rel = mp.note_rel_to_member_rel(&locator.path);
        match git_commit_paths(&canonical_root, &[git_rel.as_str()], commit_message) {
            Ok(c) => Ok(c),
            Err(git_err) => match atomic_write_in_dirfd(&parent_fd, &file_name, &prior_bytes) {
                Ok(()) => Err(git_err),
                Err(restore_err) => Err(StoreError::PostEffectFailure(format!(
                    "git commit failed ({git_err}) and rollback restore failed ({restore_err})"
                ))),
            },
        }
    }

    fn commit_ingest_batch(
        &self,
        repo: &str,
        items: &[IngestWriteOp],
        commit_message: &str,
    ) -> Result<Vec<MutationReceipt>, StoreError> {
        FsWorkspaceStore::commit_ingest_batch(self, repo, items, commit_message)
    }

    fn supports_atomic_batch(&self) -> bool {
        true
    }

    fn commit_atomic_batch(
        &self,
        repo: &str,
        ops: &[tb_app::AtomicWriteOp],
        commit_message: &str,
    ) -> Result<Vec<MutationReceipt>, StoreError> {
        FsWorkspaceStore::commit_atomic_batch(self, repo, ops, commit_message)
    }

    fn rename_file_cas(
        &self,
        from: &Locator,
        to: &Locator,
        expected_hash: &str,
        commit_message: &str,
    ) -> Result<MutationReceipt, StoreError> {
        if from.repo != to.repo {
            return Err(StoreError::InvalidEdit(
                "rename must stay within the same repository".to_owned(),
            ));
        }
        let member_root = self.root_for(&from.repo)?;
        let _lock = acquire_workspace_write_lock(&self.write_lock, &member_root)?;
        let (canonical_root, note_root, note_root_fd, mp) = self.note_root_for(&from.repo)?;
        let live_bytes =
            verify_live_cas_from_dirfd(note_root_fd.as_fd(), &note_root, from, expected_hash)?;
        let (src_parent_fd, src_name) =
            open_confined_parent_dir_from_dirfd(note_root_fd.as_fd(), &from.path, false)?;
        reject_symlink_leaf(&src_parent_fd, &src_name)?;
        let (dst_parent_fd, dst_name) =
            open_confined_parent_dir_from_dirfd(note_root_fd.as_fd(), &to.path, true)?;
        if statat(&dst_parent_fd, &dst_name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            return Err(StoreError::AlreadyExists(format!(
                "{}/{}",
                to.repo, to.path
            )));
        }
        renameat_with(
            &src_parent_fd,
            &src_name,
            &dst_parent_fd,
            &dst_name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|errno| {
            if errno == Errno::EXIST {
                StoreError::AlreadyExists(format!("{}/{}", to.repo, to.path))
            } else {
                StoreError::Io(format!("renameat {} -> {}: {errno}", from.path, to.path))
            }
        })?;
        let from_git = mp.note_rel_to_member_rel(&from.path);
        let to_git = mp.note_rel_to_member_rel(&to.path);
        let commit = match git_commit_paths(
            &canonical_root,
            &[from_git.as_str(), to_git.as_str()],
            commit_message,
        ) {
            Ok(c) => c,
            Err(git_err) => {
                return match renameat(&dst_parent_fd, &dst_name, &src_parent_fd, &src_name) {
                    Ok(()) => Err(git_err),
                    Err(rb_err) => Err(StoreError::PostEffectFailure(format!(
                        "git commit failed ({git_err}) and rollback rename failed ({rb_err})"
                    ))),
                };
            }
        };
        Ok(MutationReceipt {
            repo: to.repo.clone(),
            path: to.path.clone(),
            sha256: RevisionDigest::of_bytes(&live_bytes).to_hex(),
            hash: WriteGuardHash::of_bytes(&live_bytes).to_hex(),
            commit,
        })
    }

    fn git_commit_preview(
        &self,
        repo: &str,
        rel_path: &str,
        limit: usize,
    ) -> Result<Value, StoreError> {
        git_ops::git_commit_preview_impl(self, repo, rel_path, limit)
    }

    fn update_repo_deps(&self, repo: &str, dep_name: &str, add: bool) -> Result<Value, StoreError> {
        let canonical_root = self.root_for(repo)?;
        let _lock = acquire_workspace_write_lock(&self.write_lock, &canonical_root)?;
        let rel = ".2brain/repo.yaml";
        let manifest_path = canonical_root.join(rel);
        let existing_bytes = match confined_read_bytes(&canonical_root, &manifest_path) {
            Ok(Some(b)) => Some(b),
            Ok(None) => None,
            Err(FsError::SymlinkEscape(p)) => {
                return Err(StoreError::SymlinkEscape(p.display().to_string()));
            }
            Err(FsError::Io { path, source }) => {
                return Err(StoreError::Io(format!("{}: {source}", path.display())));
            }
            Err(FsError::InvalidGitRef(msg)) => return Err(StoreError::InvalidEdit(msg)),
        };

        let existing_text: Option<String> = match existing_bytes {
            Some(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| StoreError::InvalidUtf8(".2brain/repo.yaml".into()))?;
                Some(text)
            }
            None => None,
        };

        let mut deps: Vec<String> = Vec::new();
        if let Some(ref text) = existing_text {
            let docs = Yaml::load_from_str(text).map_err(|err| {
                StoreError::InvalidEdit(format!("malformed .2brain/repo.yaml: {err}"))
            })?;
            if let Some(first) = docs.first() {
                let Yaml::Mapping(map) = first else {
                    return Err(StoreError::InvalidEdit(
                        ".2brain/repo.yaml root must be a YAML mapping".into(),
                    ));
                };
                if text.trim_start().starts_with('{') {
                    return Err(StoreError::InvalidEdit(
                        "flow-style root YAML mapping in .2brain/repo.yaml is not supported for in-place edits"
                            .into(),
                    ));
                }
                for (k, v) in map {
                    let Yaml::Value(Scalar::String(ks)) = k else {
                        continue;
                    };
                    if ks.as_ref() == "deps"
                        && let Yaml::Sequence(seq) = v
                    {
                        for item in seq {
                            match item {
                                Yaml::Value(Scalar::String(s)) => deps.push(s.to_string()),
                                Yaml::Mapping(m) => {
                                    for (mk, mv) in m {
                                        if let (
                                            Yaml::Value(Scalar::String(mks)),
                                            Yaml::Value(Scalar::String(mvs)),
                                        ) = (mk, mv)
                                            && mks.as_ref() == "name"
                                        {
                                            deps.push(mvs.to_string());
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        let changed = if add {
            if deps.iter().any(|d| d == dep_name) {
                false
            } else {
                deps.push(dep_name.to_owned());
                deps.sort();
                deps.dedup();
                true
            }
        } else {
            let before = deps.len();
            deps.retain(|d| d != dep_name);
            deps.len() != before
        };

        let rendered = splice_repo_yaml_deps(existing_text.as_deref(), repo, &deps);
        validate_rendered_yaml_mapping(".2brain/repo.yaml", &rendered)?;

        let (parent_fd, file_name) = open_confined_parent_dir(&canonical_root, rel, true)?;
        reject_symlink_leaf(&parent_fd, &file_name)?;
        atomic_write_in_dirfd(&parent_fd, &file_name, rendered.as_bytes())?;
        let action_word = if add { "add" } else { "remove" };
        let commit = git_commit_paths(
            &canonical_root,
            &[rel],
            &format!("2brain: {action_word} dep {dep_name}"),
        )?;

        Ok(json!({
            "repo": repo,
            "dep": dep_name,
            "changed": changed,
            "deps": deps,
            "commit": commit,
        }))
    }

    fn update_workspace_member(&self, action: WorkspaceMemberAction) -> Result<Value, StoreError> {
        let _lock = acquire_workspace_write_lock(&self.write_lock, &self.workspace_root)?;
        let ws_path = self.workspace_root.join("workspace.yaml");
        let existing_text: Option<String> = match confined_read_bytes(
            &self.workspace_root,
            &ws_path,
        ) {
            Ok(Some(bytes)) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| StoreError::InvalidUtf8("workspace.yaml".into()))?;
                let docs = Yaml::load_from_str(&text).map_err(|err| {
                    StoreError::InvalidEdit(format!("malformed workspace.yaml: {err}"))
                })?;
                if let Some(first) = docs.first()
                    && !matches!(first, Yaml::Mapping(_))
                {
                    return Err(StoreError::InvalidEdit(
                        "workspace.yaml root must be a YAML mapping".into(),
                    ));
                }
                if text.trim_start().starts_with('{') {
                    return Err(StoreError::InvalidEdit(
                            "flow-style root YAML mapping in workspace.yaml is not supported for in-place edits"
                                .into(),
                        ));
                }
                Some(text)
            }
            Ok(None) => None,
            Err(FsError::SymlinkEscape(p)) => {
                return Err(StoreError::SymlinkEscape(p.display().to_string()));
            }
            Err(FsError::Io { path, source }) => {
                return Err(StoreError::Io(format!("{}: {source}", path.display())));
            }
            Err(FsError::InvalidGitRef(msg)) => return Err(StoreError::InvalidEdit(msg)),
        };

        let mut entries: Vec<WorkspaceManifestEntry> = match existing_text.as_deref() {
            Some(text) => parse_workspace_yaml_entries(text),
            None => {
                // Bootstrap workspace.yaml from current single primary member.
                let cur = self
                    .members
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cur.iter()
                    .map(|(name, path)| {
                        let rel = path
                            .strip_prefix(&self.workspace_root)
                            .ok()
                            .map(|p| {
                                let s = p.to_string_lossy().replace('\\', "/");
                                if s.is_empty() { ".".to_owned() } else { s }
                            })
                            .unwrap_or_else(|| ".".to_owned());
                        WorkspaceManifestEntry {
                            name: name.clone(),
                            path: rel,
                            role: "own".to_owned(),
                        }
                    })
                    .collect()
            }
        };

        match &action {
            WorkspaceMemberAction::Add { name, path, role } => {
                if entries.iter().any(|e| e.name == *name) {
                    return Err(StoreError::AlreadyExists(format!(
                        "workspace member '{name}' already exists"
                    )));
                }
                let candidate = resolve_confined_member_path(&self.workspace_root, path)?;
                if !candidate.is_dir() {
                    return Err(StoreError::NotFound(format!(
                        "member path '{}' is not an existing directory",
                        path
                    )));
                }
                entries.push(WorkspaceManifestEntry {
                    name: name.clone(),
                    path: path.clone(),
                    role: role.clone(),
                });
            }
            WorkspaceMemberAction::Remove { name } => {
                let before = entries.len();
                entries.retain(|e| e.name != *name);
                if entries.len() == before {
                    return Err(StoreError::NotFound(format!(
                        "workspace member '{name}' not found"
                    )));
                }
                if entries.is_empty() {
                    return Err(StoreError::InvalidEdit(
                        "cannot remove the last workspace member".into(),
                    ));
                }
            }
            WorkspaceMemberAction::SetRole { name, role } => {
                let Some(entry) = entries.iter_mut().find(|e| e.name == *name) else {
                    return Err(StoreError::NotFound(format!(
                        "workspace member '{name}' not found"
                    )));
                };
                entry.role = role.clone();
            }
        }

        let mut members_block = String::from("members:\n");
        for e in &entries {
            members_block.push_str(&format!(
                "  - name: {}\n    path: {}\n    role: {}\n",
                yaml_safe_scalar(&e.name),
                yaml_safe_scalar(&e.path),
                yaml_safe_scalar(&e.role)
            ));
        }
        let rendered = match existing_text.as_deref() {
            Some(text) if !text.trim().is_empty() => {
                splice_yaml_top_level_section(text, "members", &members_block)
            }
            _ => members_block,
        };
        validate_rendered_yaml_mapping("workspace.yaml", &rendered)?;
        let (parent_fd, file_name) =
            open_confined_parent_dir(&self.workspace_root, "workspace.yaml", false)?;
        reject_symlink_leaf(&parent_fd, &file_name)?;
        atomic_write_in_dirfd(&parent_fd, &file_name, rendered.as_bytes())?;

        Ok(json!({
            "members": entries
                .iter()
                .map(|e| json!({ "name": e.name, "path": e.path, "role": e.role }))
                .collect::<Vec<_>>()
        }))
    }

    fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
        let rel = ".2brain/engine/review-decisions.jsonl";
        let path = self.workspace_root.join(rel);
        let bytes = match confined_read_bytes(&self.workspace_root, &path) {
            Ok(Some(b)) => b,
            Ok(None) => return Ok(Vec::new()),
            Err(FsError::SymlinkEscape(p)) => {
                return Err(StoreError::SymlinkEscape(p.display().to_string()));
            }
            Err(FsError::Io { path, source }) => {
                return Err(StoreError::Io(format!("{}: {source}", path.display())));
            }
            Err(FsError::InvalidGitRef(msg)) => return Err(StoreError::InvalidEdit(msg)),
        };
        parse_review_decisions_strict(rel, &bytes)
    }

    fn record_review_decision(
        &self,
        decision: ReviewDecision,
    ) -> Result<ReviewDecision, StoreError> {
        let _lock = acquire_workspace_write_lock(&self.write_lock, &self.workspace_root)?;
        let rel = ".2brain/engine/review-decisions.jsonl";
        let (parent_fd, file_name) = open_confined_parent_dir(&self.workspace_root, rel, true)?;
        reject_symlink_leaf(&parent_fd, &file_name)?;
        let mut existing =
            match confined_read_bytes(&self.workspace_root, &self.workspace_root.join(rel)) {
                Ok(Some(b)) => b,
                Ok(None) => Vec::new(),
                Err(FsError::SymlinkEscape(p)) => {
                    return Err(StoreError::SymlinkEscape(p.display().to_string()));
                }
                Err(FsError::Io { path, source }) => {
                    return Err(StoreError::Io(format!("{}: {source}", path.display())));
                }
                Err(FsError::InvalidGitRef(msg)) => return Err(StoreError::InvalidEdit(msg)),
            };
        if !existing.is_empty() {
            let _ = parse_review_decisions_strict(rel, &existing)?;
        }
        let line = serde_json::to_string(&decision)
            .map_err(|e| StoreError::Io(format!("serialize review decision: {e}")))?;
        if !existing.is_empty() && !existing.ends_with(b"\n") {
            existing.push(b'\n');
        }
        existing.extend_from_slice(line.as_bytes());
        existing.push(b'\n');
        atomic_write_in_dirfd(&parent_fd, &file_name, &existing)?;
        Ok(decision)
    }

    fn load_cochange_commits(
        &self,
        repo_filter: Option<&str>,
        max_commits: usize,
    ) -> Result<Vec<Vec<Locator>>, StoreError> {
        git_ops::load_cochange_commits_impl(self, repo_filter, max_commits)
    }

    fn load_git_renames(
        &self,
        repo_filter: Option<&str>,
        max_commits: usize,
    ) -> Result<Vec<Vec<(Locator, Locator)>>, StoreError> {
        git_ops::load_git_renames_impl(self, repo_filter, max_commits)
    }

    fn verify_code_anchors(
        &self,
        repo: &str,
        refs: &[tb_cognition::CodeAnchorRef],
    ) -> Result<Vec<tb_cognition::CodeAnchorCheck>, StoreError> {
        code_anchors::verify_code_anchors_impl(self, repo, refs)
    }
}

fn parse_review_decisions_strict(
    rel: &str,
    bytes: &[u8],
) -> Result<Vec<ReviewDecision>, StoreError> {
    let text = std::str::from_utf8(bytes).map_err(|_| StoreError::InvalidUtf8(rel.to_owned()))?;
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec = serde_json::from_str::<ReviewDecision>(trimmed).map_err(|e| {
            StoreError::Io(format!(
                "malformed review decision in {rel} at line {}: {e}",
                idx + 1
            ))
        })?;
        out.push(rec);
    }
    Ok(out)
}
