//! Local-only Git operations: read-only `git` command helpers (with `fchdir` dirfd pinning),
//! historical Git-blob hydration (`read_exact_at_git_ref`, `load_snapshot_at_git_ref`),
//! bounded `cat-file --batch` readers, atomic `commit_ingest_batch` with rollback, and
//! Git rename / co-change history loaders.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use rustix::fs::{AtFlags, Mode, OFlags, open, statat, unlinkat};
use saphyr::{LoadableYamlNode, Scalar, Yaml};
use serde_json::{Value, json};
use tb_app::{IndexedFile, MemberMeta, MutationReceipt, StoreError, VaultSnapshot};
use tb_contracts::{EvidenceReceipt, Generation, Locator, RevisionDigest, WriteGuardHash};
use tb_graph::TypedLinkGraph;
use tb_schema::{Diagnostic, SchemaRegistry, Severity, parse_type_def};
use tb_syntax::{EdgeKind, FrontmatterValue, parse_document};

use crate::confinement::{
    acquire_workspace_write_lock, atomic_write_in_dirfd, open_confined_parent_dir_from_dirfd,
    reject_symlink_leaf, verify_live_cas_from_dirfd,
};
use crate::scanner::{
    build_rich_search_index, collect_note_edges, current_utc_epoch_days,
    parse_search_config_from_yaml,
};
use crate::{FsError, FsWorkspaceStore, IngestWriteOp, MAX_NOTE_BYTES};

impl FsWorkspaceStore {
    /// Atomically commit a batch of ingest writes for a single repository under one `write.lock`
    /// and a single Git commit, with compensating rollback if any write or commit step fails.
    pub fn commit_ingest_batch(
        &self,
        repo: &str,
        items: &[IngestWriteOp],
        commit_message: &str,
    ) -> Result<Vec<MutationReceipt>, StoreError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        for item in items {
            if item.locator.repo != repo {
                return Err(StoreError::InvalidEdit(format!(
                    "ingest batch mixes repositories ('{}' vs '{repo}')",
                    item.locator.repo
                )));
            }
        }
        let member_root = self.root_for(repo)?;
        let _lock = acquire_workspace_write_lock(&self.write_lock, &member_root)?;
        let (canonical_root, note_root, note_root_fd, mp) = self.note_root_for(repo)?;

        let preflight = preflight_ingest_batch(note_root_fd.as_fd(), &note_root, items)?;

        // Phase 2: Write all files via confined dirfd + O_NOFOLLOW; rollback on first error.
        let mut applied: Vec<(String, Option<Vec<u8>>)> = Vec::with_capacity(items.len());
        for (item, prior) in items.iter().zip(preflight) {
            match write_ingest_item(note_root_fd.as_fd(), item) {
                Ok(()) => applied.push((item.locator.path.clone(), prior)),
                Err(write_err) => {
                    return Err(rollback_applied_batch(
                        note_root_fd.as_fd(),
                        applied,
                        write_err,
                    ));
                }
            }
        }

        // Phase 3: Single atomic Git commit across all written paths.
        let git_rels: Vec<String> = items
            .iter()
            .map(|i| mp.note_rel_to_member_rel(&i.locator.path))
            .collect();
        let rel_paths: Vec<&str> = git_rels.iter().map(String::as_str).collect();
        let commit = match git_commit_paths(&canonical_root, &rel_paths, commit_message) {
            Ok(c) => c,
            Err(git_err) => {
                return Err(rollback_applied_batch(
                    note_root_fd.as_fd(),
                    applied,
                    git_err,
                ));
            }
        };

        Ok(items
            .iter()
            .map(|item| {
                let bytes = item.content.as_bytes();
                MutationReceipt {
                    repo: item.locator.repo.clone(),
                    path: item.locator.path.clone(),
                    sha256: RevisionDigest::of_bytes(bytes).to_hex(),
                    hash: WriteGuardHash::of_bytes(bytes).to_hex(),
                    commit: commit.clone(),
                }
            })
            .collect())
    }
}

fn preflight_ingest_batch(
    note_root_fd: BorrowedFd<'_>,
    note_root: &Path,
    items: &[IngestWriteOp],
) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
    let mut preflight = Vec::with_capacity(items.len());
    for item in items {
        if let Some(ref expected) = item.expected_hash {
            let prior =
                verify_live_cas_from_dirfd(note_root_fd, note_root, &item.locator, expected)?;
            preflight.push(Some(prior));
        } else {
            if let Ok((parent_fd, file_name)) =
                open_confined_parent_dir_from_dirfd(note_root_fd, &item.locator.path, false)
                && statat(&parent_fd, &file_name, AtFlags::SYMLINK_NOFOLLOW).is_ok()
            {
                return Err(StoreError::AlreadyExists(format!(
                    "{}/{}",
                    item.locator.repo, item.locator.path
                )));
            }
            preflight.push(None);
        }
    }
    Ok(preflight)
}

fn write_ingest_item(note_root_fd: BorrowedFd<'_>, item: &IngestWriteOp) -> Result<(), StoreError> {
    let create_parents = item.expected_hash.is_none();
    let (parent_fd, file_name) =
        open_confined_parent_dir_from_dirfd(note_root_fd, &item.locator.path, create_parents)?;
    if item.expected_hash.is_none() {
        if statat(&parent_fd, &file_name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            return Err(StoreError::AlreadyExists(format!(
                "{}/{}",
                item.locator.repo, item.locator.path
            )));
        }
    } else {
        reject_symlink_leaf(&parent_fd, &file_name)?;
    }
    atomic_write_in_dirfd(&parent_fd, &file_name, item.content.as_bytes())
}

pub(crate) fn rollback_applied_batch(
    root_fd: BorrowedFd<'_>,
    applied: Vec<(String, Option<Vec<u8>>)>,
    cause: StoreError,
) -> StoreError {
    let mut rollback_failures = Vec::new();
    for (rel_path, prior) in applied.into_iter().rev() {
        let res = (|| -> Result<(), StoreError> {
            let (parent_fd, file_name) =
                open_confined_parent_dir_from_dirfd(root_fd, &rel_path, false)?;
            // NB1 (Rule #6/#7): reject leaf symlink tampering before BOTH restore and unlink.
            reject_symlink_leaf(&parent_fd, &file_name)?;
            match prior {
                Some(bytes) => atomic_write_in_dirfd(&parent_fd, &file_name, &bytes),
                None => unlinkat(&parent_fd, &file_name, AtFlags::empty())
                    .map_err(|e| StoreError::Io(format!("rollback unlink '{rel_path}': {e}"))),
            }
        })();
        if let Err(err) = res {
            rollback_failures.push(format!("{rel_path}: {err}"));
        }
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

pub(crate) fn read_exact_at_git_ref_impl(
    store: &FsWorkspaceStore,
    locator: &Locator,
    git_ref: &str,
) -> Result<(Vec<u8>, EvidenceReceipt, String), StoreError> {
    let (canonical_root, member_dir_fd) = store.root_for_dirfd(&locator.repo)?;
    validate_git_ref(git_ref).map_err(|e| StoreError::InvalidEdit(e.to_string()))?;
    if locator.path == ".git"
        || locator.path.starts_with(".git/")
        || locator.path == ".2brain/engine"
        || locator.path.starts_with(".2brain/engine/")
    {
        return Err(StoreError::NotFound(format!(
            "{}/{}",
            locator.repo, locator.path
        )));
    }

    // Step 1 (B2): resolve enclosing Git dir + member-relative prefix strictly from the
    // `O_NOFOLLOW`-validated `member_dir_fd` with `GIT_CEILING_DIRECTORIES` stopping Git from
    // walking above `workspace_root`, then pin `git_dir_fd` once for Steps 2-4.
    let mut discover_cmd = git_readonly_cmd_in_dirfd(&member_dir_fd, false);
    if let Some(ceiling) = store.workspace_root.parent() {
        discover_cmd.env("GIT_CEILING_DIRECTORIES", ceiling);
    }
    let discover_out = discover_cmd
        .args(["rev-parse", "--absolute-git-dir", "--show-prefix"])
        .output()
        .map_err(|e| StoreError::Io(format!("{}: {e}", canonical_root.display())))?;
    if !discover_out.status.success() {
        let stderr = String::from_utf8_lossy(&discover_out.stderr)
            .trim()
            .to_owned();
        return Err(StoreError::InvalidEdit(format!(
            "cannot resolve git ref '{git_ref}': {stderr}"
        )));
    }
    let discover_stdout = std::str::from_utf8(&discover_out.stdout)
        .map_err(|e| StoreError::Io(format!("invalid UTF-8 from git rev-parse discovery: {e}")))?;
    let trimmed_tail = discover_stdout
        .strip_suffix('\n')
        .unwrap_or(discover_stdout);
    let (git_dir_raw, prefix_raw) = trimmed_tail.split_once('\n').ok_or_else(|| {
        StoreError::Io("malformed git rev-parse --absolute-git-dir --show-prefix output".into())
    })?;
    let git_dir = git_dir_raw.trim_end_matches('\r');
    let prefix = prefix_raw.trim_end_matches('\r');
    if git_dir.is_empty() {
        return Err(StoreError::Io("empty git_dir from git rev-parse".into()));
    }
    if prefix.starts_with('/')
        || (!prefix.is_empty() && !prefix.ends_with('/'))
        || prefix.split('/').any(|seg| seg == "..")
    {
        return Err(StoreError::SymlinkEscape(format!(
            "disallowed git member prefix '{prefix}'"
        )));
    }
    let git_dir_fd = open(
        git_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| StoreError::Io(format!("open git dir '{git_dir}': {e}")))?;

    let mp = store.member_paths_for(&locator.repo);
    let member_rel = mp.note_rel_to_member_rel(&locator.path);
    let expected_ignore_path = format!("{prefix}.2brain/ignore");
    let expected_target_path = format!("{prefix}{member_rel}");

    // Step 2: resolve `<git_ref>^{commit}` against the pinned `git_dir_fd` (`GIT_DIR=.`).
    let rev_spec = format!("{git_ref}^{{commit}}");
    let rev_out = git_readonly_cmd_in_dirfd(&git_dir_fd, true)
        .args(["rev-parse", "--verify", "--end-of-options", &rev_spec])
        .output()
        .map_err(|e| StoreError::Io(format!("{}: {e}", canonical_root.display())))?;
    if !rev_out.status.success() {
        let stderr = String::from_utf8_lossy(&rev_out.stderr).trim().to_owned();
        return Err(StoreError::InvalidEdit(format!(
            "cannot resolve git ref '{git_ref}': {stderr}"
        )));
    }
    let commit_sha = String::from_utf8_lossy(&rev_out.stdout)
        .trim()
        .to_ascii_lowercase();
    if commit_sha.len() < 40 || !commit_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StoreError::InvalidEdit(format!(
            "unexpected commit sha '{commit_sha}'"
        )));
    }

    // Step 3 (B1/NB1): inspect ONLY the member-prefixed `.2brain/ignore` and target entry
    // without `-r` (no directory subtree dumps) or `--full-tree` (strict member confinement).
    let ls_out = git_readonly_cmd_in_dirfd(&git_dir_fd, true)
        .args([
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            &commit_sha,
            "--",
            &expected_ignore_path,
            &expected_target_path,
        ])
        .output()
        .map_err(|e| StoreError::Io(format!("{}: {e}", canonical_root.display())))?;
    if !ls_out.status.success() {
        let stderr = String::from_utf8_lossy(&ls_out.stderr).trim().to_owned();
        return Err(StoreError::Io(format!("git ls-tree failed: {stderr}")));
    }
    if !ls_out.stdout.is_empty() && !ls_out.stdout.ends_with(&[0]) {
        return Err(StoreError::Io(
            "git ls-tree output was not NUL-terminated".into(),
        ));
    }

    let mut ignore_entry: Option<(String, String, String)> = None;
    let mut target_entry: Option<(String, String, String)> = None;
    let raw_entries = ls_out.stdout.strip_suffix(&[0]).unwrap_or(&ls_out.stdout);
    if !raw_entries.is_empty() {
        for entry in raw_entries.split(|&b| b == 0) {
            let Some(tab_pos) = entry.iter().position(|&b| b == b'\t') else {
                return Err(StoreError::Io(
                    "malformed git ls-tree record: missing tab delimiter".into(),
                ));
            };
            let header = std::str::from_utf8(&entry[..tab_pos])
                .map_err(|e| StoreError::Io(format!("invalid git ls-tree header: {e}")))?;
            let Ok(rel_path) = std::str::from_utf8(&entry[tab_pos + 1..]) else {
                continue;
            };
            let mut parts = header.split_ascii_whitespace();
            let (Some(mode), Some(kind), Some(oid), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(StoreError::Io(format!(
                    "malformed git ls-tree header: '{header}'"
                )));
            };
            if oid.len() < 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(StoreError::Io(format!(
                    "malformed git ls-tree oid: '{oid}'"
                )));
            }
            if rel_path == expected_ignore_path {
                ignore_entry = Some((mode.to_owned(), kind.to_owned(), oid.to_owned()));
            }
            if rel_path == expected_target_path {
                target_entry = Some((mode.to_owned(), kind.to_owned(), oid.to_owned()));
            }
        }
    }

    // Rule #10: honor member-scoped `.2brain/ignore` at `commit_sha` fail-closed.
    if let Some((mode, kind, oid)) = ignore_entry {
        if mode == "120000" {
            return Err(StoreError::SymlinkEscape(format!(
                "{}/.2brain/ignore@{commit_sha}",
                locator.repo
            )));
        }
        if kind != "blob" || mode == "160000" {
            return Err(StoreError::Io(format!(
                "unexpected git object for '.2brain/ignore': mode={mode} kind={kind}"
            )));
        }
        let ignore_blobs = read_git_blobs_batch_with_cmd(
            git_readonly_cmd_in_dirfd(&git_dir_fd, true),
            &canonical_root,
            &[(".2brain/ignore".to_owned(), oid)],
            Some(MAX_NOTE_BYTES),
        )
        .map_err(map_git_blob_err)?;
        let ignore_bytes = ignore_blobs
            .get(".2brain/ignore")
            .ok_or_else(|| StoreError::Io("git cat-file missing '.2brain/ignore' blob".into()))?;
        let ignore_text = std::str::from_utf8(ignore_bytes)
            .map_err(|_| StoreError::InvalidUtf8(format!("{}/.2brain/ignore", locator.repo)))?;
        let mut ignore_builder = GitignoreBuilder::new(&canonical_root);
        for line in ignore_text.lines() {
            ignore_builder
                .add_line(None, line)
                .map_err(|e| StoreError::Io(format!("invalid .2brain/ignore rule: {e}")))?;
        }
        let gitignore = ignore_builder
            .build()
            .map_err(|e| StoreError::Io(format!("failed building .2brain/ignore: {e}")))?;
        if gitignore
            .matched_path_or_any_parents(canonical_root.join(&member_rel), false)
            .is_ignore()
        {
            return Err(StoreError::NotFound(format!(
                "{}/{}",
                locator.repo, locator.path
            )));
        }
    }

    let Some((mode, kind, oid)) = target_entry else {
        return Err(StoreError::NotFound(format!(
            "{}/{}",
            locator.repo, locator.path
        )));
    };
    if mode == "120000" {
        return Err(StoreError::SymlinkEscape(format!(
            "{}/{}@{commit_sha}",
            locator.repo, locator.path
        )));
    }
    if kind != "blob" || mode == "160000" {
        return Err(StoreError::NotFound(format!(
            "{}/{}",
            locator.repo, locator.path
        )));
    }

    // Step 4: bounded blob fetch from the exact same pinned `git_dir_fd`.
    let mut blobs = read_git_blobs_batch_with_cmd(
        git_readonly_cmd_in_dirfd(&git_dir_fd, true),
        &canonical_root,
        &[(locator.path.clone(), oid)],
        Some(MAX_NOTE_BYTES),
    )
    .map_err(map_git_blob_err)?;
    let bytes = blobs
        .remove(&locator.path)
        .ok_or_else(|| StoreError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
    if std::str::from_utf8(&bytes).is_err() {
        return Err(StoreError::InvalidUtf8(format!(
            "{}/{}",
            locator.repo, locator.path
        )));
    }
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
    Ok((bytes, receipt, commit_sha))
}

pub(crate) fn git_commit_preview_impl(
    store: &FsWorkspaceStore,
    repo: &str,
    commit_ref: &str,
    limit: usize,
) -> Result<Value, StoreError> {
    validate_git_ref(commit_ref).map_err(|e| StoreError::InvalidEdit(e.to_string()))?;
    let canonical_root = store.root_for(repo)?;
    let rev_spec = format!("{commit_ref}^{{commit}}");
    let show = Command::new("git")
        .arg("-C")
        .arg(&canonical_root)
        .args([
            "show",
            "--name-status",
            "--format=%H%x00%s%x00%ci",
            "--end-of-options",
            &rev_spec,
        ])
        .output()
        .map_err(|e| StoreError::Io(format!("git show failed: {e}")))?;
    if !show.status.success() {
        let stderr = String::from_utf8_lossy(&show.stderr).trim().to_owned();
        return Err(StoreError::InvalidEdit(format!(
            "cannot inspect git commit '{commit_ref}': {stderr}"
        )));
    }
    let stdout = String::from_utf8_lossy(&show.stdout);
    let mut lines = stdout.lines();
    let meta_line = lines.next().unwrap_or("");
    let mut meta_parts = meta_line.split('\0');
    let commit_sha = meta_parts.next().unwrap_or("").to_owned();
    let subject = meta_parts.next().unwrap_or("").to_owned();
    let date = meta_parts.next().unwrap_or("").to_owned();

    let mut affected = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((status, path)) = trimmed.split_once('\t') {
            affected.push(json!({ "status": status, "path": path }));
            if affected.len() >= limit {
                break;
            }
        }
    }

    let status_out = Command::new("git")
        .arg("-C")
        .arg(&canonical_root)
        .args(["status", "--porcelain"])
        .output()
        .ok();
    let dirty_files: Vec<String> = status_out
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.get(3..).map(str::to_owned))
                .take(limit)
                .collect()
        })
        .unwrap_or_default();

    Ok(json!({
        "repo": repo,
        "commit": commit_sha,
        "subject": subject,
        "date": date,
        "affected_files": affected,
        "dirty_working_tree_files": dirty_files,
    }))
}

pub(crate) fn load_cochange_commits_impl(
    store: &FsWorkspaceStore,
    repo_filter: Option<&str>,
    max_commits: usize,
) -> Result<Vec<Vec<Locator>>, StoreError> {
    let cap = max_commits.clamp(1, 2000);
    let limit_arg = cap.to_string();
    let mut all_commits: Vec<Vec<Locator>> = Vec::new();
    let repo_names: Vec<String> = store
        .members
        .read()
        .map(|guard| {
            guard
                .keys()
                .filter(|r| repo_filter.is_none_or(|allowed| r.as_str() == allowed))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for repo in &repo_names {
        let Ok(canonical_root) = store.root_for(repo) else {
            continue;
        };
        let mp = store.member_paths_for(repo);
        let pathspec = mp.note_root_prefix().unwrap_or(".");
        // `--relative` + `-- <pathspec>` confines paths and commit history strictly to this member
        // directory even when the member lives inside a larger parent Git repository (Rule #18).
        let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(&canonical_root)
            .args([
                "--literal-pathspecs",
                "-c",
                "core.quotepath=false",
                "log",
                "--no-merges",
                "--name-only",
                "--relative",
                "--pretty=format:__2BRAIN_COMMIT__",
                "-n",
                &limit_arg,
                "--",
                pathspec,
            ])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut current: Vec<Locator> = Vec::new();
        for raw_line in stdout.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line == "__2BRAIN_COMMIT__" {
                if !current.is_empty() {
                    all_commits.push(std::mem::take(&mut current));
                }
                continue;
            }
            if line.is_empty() || !line.ends_with(".md") {
                continue;
            }
            if let Some(note_rel) = mp.member_rel_to_note_rel(line)
                && let Ok(loc) = Locator::new(repo, note_rel)
            {
                current.push(loc);
            }
        }
        if !current.is_empty() {
            all_commits.push(current);
        }
    }
    Ok(all_commits)
}

pub(crate) fn load_git_renames_impl(
    store: &FsWorkspaceStore,
    repo_filter: Option<&str>,
    max_commits: usize,
) -> Result<Vec<Vec<(Locator, Locator)>>, StoreError> {
    let cap = max_commits.clamp(1, 2000);
    let limit_arg = cap.to_string();
    let mut commits: Vec<Vec<(Locator, Locator)>> = Vec::new();
    let repo_names: Vec<String> = store
        .members
        .read()
        .map(|guard| {
            guard
                .keys()
                .filter(|r| repo_filter.is_none_or(|allowed| r.as_str() == allowed))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for repo in &repo_names {
        let Ok(canonical_root) = store.root_for(repo) else {
            continue;
        };
        let mp = store.member_paths_for(repo);
        let pathspec = mp.note_root_prefix().unwrap_or(".");
        // NUL-delimited `--name-status -z` with `--pretty=format:__2BRAIN_COMMIT__` preserves
        // exact per-commit boundaries so simultaneous same-commit shifts/swaps never collapse
        // into false transitive chains, while `--relative -- <pathspec>` confines history to this repo.
        let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(&canonical_root)
            .args([
                "--literal-pathspecs",
                "-c",
                "core.quotepath=false",
                "log",
                "--no-merges",
                "--diff-filter=R",
                "-M",
                "--name-status",
                "-z",
                "--relative",
                "--pretty=format:__2BRAIN_COMMIT__",
                "-n",
                &limit_arg,
                "--",
                pathspec,
            ])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let mut current: Vec<(Locator, Locator)> = Vec::new();
        let mut iter = out.stdout.split(|&b| b == 0);
        while let Some(raw_token) = iter.next() {
            let token = String::from_utf8_lossy(raw_token);
            let mut trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            // `--pretty=format:__2BRAIN_COMMIT__` followed by `-z` prefixes the first status
            // of a commit as `__2BRAIN_COMMIT__\nR100` (with no NUL between marker and status).
            while let Some(rest) = trimmed.strip_prefix("__2BRAIN_COMMIT__") {
                if !current.is_empty() {
                    commits.push(std::mem::take(&mut current));
                }
                trimmed = rest.trim_start();
            }
            if trimmed.starts_with('R') {
                let Some(raw_old) = iter.next() else {
                    break;
                };
                let Some(raw_new) = iter.next() else {
                    break;
                };
                let Ok(old_path) = std::str::from_utf8(raw_old) else {
                    continue;
                };
                let Ok(new_path) = std::str::from_utf8(raw_new) else {
                    continue;
                };
                if !old_path.ends_with(".md") || !new_path.ends_with(".md") {
                    continue;
                }
                if let (Some(old_note), Some(new_note)) = (
                    mp.member_rel_to_note_rel(old_path),
                    mp.member_rel_to_note_rel(new_path),
                ) && let (Ok(old_loc), Ok(new_loc)) =
                    (Locator::new(repo, old_note), Locator::new(repo, new_note))
                {
                    current.push((old_loc, new_loc));
                }
            }
        }
        if !current.is_empty() {
            commits.push(current);
        }
    }
    Ok(commits)
}

fn run_git_with_nul_pathspecs(
    canonical_root: &Path,
    args: &[&str],
    rel_paths: &[&str],
    verb: &str,
) -> Result<std::process::Output, StoreError> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(canonical_root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| StoreError::Io(format!("git {verb} failed to spawn: {e}")))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| StoreError::Io(format!("git {verb} stdin unavailable")))?;

    let mut payload = Vec::new();
    for p in rel_paths {
        payload.extend_from_slice(p.as_bytes());
        payload.push(0);
    }

    // B2 (Rule #38): stream stdin on a scoped writer thread concurrently with
    // `child.wait_with_output()` so >64 KiB pathspec buffers never deadlock, the child is always
    // reaped (zero zombies), and git's real stderr is preserved on early BrokenPipe.
    let (write_res, output_res) = std::thread::scope(|s| {
        let writer = s.spawn(move || -> std::io::Result<()> {
            stdin.write_all(&payload)?;
            stdin.flush()?;
            drop(stdin);
            Ok(())
        });
        let out = child.wait_with_output();
        let w = writer.join().unwrap_or_else(|_| {
            Err(std::io::Error::other(format!(
                "git {verb} stdin writer thread panicked"
            )))
        });
        (w, out)
    });

    let output = output_res.map_err(|e| StoreError::Io(format!("git {verb} wait failed: {e}")))?;

    if let Err(err) = write_res
        && (output.status.success() || err.kind() != std::io::ErrorKind::BrokenPipe)
    {
        return Err(StoreError::Io(format!(
            "git {verb} pathspec write failed: {err}"
        )));
    }
    Ok(output)
}

pub(crate) fn git_commit_paths(
    canonical_root: &Path,
    rel_paths: &[&str],
    message: &str,
) -> Result<Option<String>, StoreError> {
    if !canonical_root.join(".git").exists() {
        return Ok(None);
    }
    let use_pathspec_stdin = rel_paths.len() > 256;
    let add_out = run_git_add_paths(canonical_root, rel_paths, use_pathspec_stdin)?;
    if !add_out.status.success() {
        return Err(StoreError::Io(format!(
            "git add failed: {}",
            String::from_utf8_lossy(&add_out.stderr)
        )));
    }
    let commit_out = run_git_commit_staged(canonical_root, rel_paths, message, use_pathspec_stdin)?;
    if !commit_out.status.success() {
        let stderr = String::from_utf8_lossy(&commit_out.stderr);
        let stdout = String::from_utf8_lossy(&commit_out.stdout);
        if !stderr.contains("nothing to commit") && !stdout.contains("nothing to commit") {
            return Err(StoreError::Io(format!("git commit failed: {stderr}")));
        }
    }
    let rev = Command::new("git")
        .arg("-C")
        .arg(canonical_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| StoreError::Io(format!("git rev-parse failed: {e}")))?;
    if rev.status.success() {
        Ok(Some(String::from_utf8_lossy(&rev.stdout).trim().to_owned()))
    } else {
        Ok(None)
    }
}

fn run_git_add_paths(
    canonical_root: &Path,
    rel_paths: &[&str],
    use_pathspec_stdin: bool,
) -> Result<std::process::Output, StoreError> {
    if use_pathspec_stdin {
        return run_git_with_nul_pathspecs(
            canonical_root,
            &[
                "--literal-pathspecs",
                "add",
                "-A",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            rel_paths,
            "add",
        );
    }
    let mut add = Command::new("git");
    add.arg("-C")
        .arg(canonical_root)
        .args(["--literal-pathspecs", "add", "-A", "--"]);
    for p in rel_paths {
        add.arg(p);
    }
    add.output()
        .map_err(|e| StoreError::Io(format!("git add failed to spawn: {e}")))
}

fn run_git_commit_staged(
    canonical_root: &Path,
    rel_paths: &[&str],
    message: &str,
    use_pathspec_stdin: bool,
) -> Result<std::process::Output, StoreError> {
    if use_pathspec_stdin {
        return run_git_with_nul_pathspecs(
            canonical_root,
            &[
                "--literal-pathspecs",
                "-c",
                "user.name=2brain",
                "-c",
                "user.email=2brain@local",
                "commit",
                "-q",
                "-m",
                message,
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            rel_paths,
            "commit",
        );
    }
    let mut commit = Command::new("git");
    commit.arg("-C").arg(canonical_root).args([
        "--literal-pathspecs",
        "-c",
        "user.name=2brain",
        "-c",
        "user.email=2brain@local",
        "commit",
        "-q",
        "-m",
        message,
        "--",
    ]);
    for p in rel_paths {
        commit.arg(p);
    }
    commit
        .output()
        .map_err(|e| StoreError::Io(format!("git commit failed to spawn: {e}")))
}

pub(crate) fn validate_git_ref(git_ref: &str) -> Result<(), FsError> {
    if git_ref.is_empty() || git_ref.len() > 256 {
        return Err(FsError::InvalidGitRef(
            "git ref must be 1..=256 characters".into(),
        ));
    }
    if git_ref.starts_with('-') {
        return Err(FsError::InvalidGitRef(
            "git ref cannot start with '-'".into(),
        ));
    }
    if git_ref.contains("..") || git_ref.contains("@{") {
        return Err(FsError::InvalidGitRef(
            "git ref cannot contain range or reflog operators".into(),
        ));
    }
    if git_ref.bytes().any(|b| {
        b <= 0x20
            || b == 0x7f
            || matches!(
                b,
                b'\\' | b':' | b'?' | b'*' | b'[' | b';' | b'|' | b'&' | b'\0'
            )
    }) {
        return Err(FsError::InvalidGitRef(
            "git ref contains forbidden characters".into(),
        ));
    }
    Ok(())
}

/// Load a read-only [`VaultSnapshot`] purely from Git object storage at `git_ref`
/// (`HEAD~1`, commit SHA, tag, or branch) without mutating the working tree.
pub fn load_snapshot_at_git_ref(root: &Path, git_ref: &str) -> Result<VaultSnapshot, FsError> {
    validate_git_ref(git_ref)?;
    let canonical_root = fs::canonicalize(root).map_err(|source| FsError::Io {
        path: root.to_path_buf(),
        source,
    })?;

    let rev_spec = format!("{git_ref}^{{commit}}");
    let rev_out = git_readonly_cmd()
        .arg("-C")
        .arg(&canonical_root)
        .args(["rev-parse", "--verify", "--end-of-options", &rev_spec])
        .output()
        .map_err(|source| FsError::Io {
            path: canonical_root.clone(),
            source,
        })?;
    if !rev_out.status.success() {
        let stderr = String::from_utf8_lossy(&rev_out.stderr).trim().to_owned();
        return Err(FsError::InvalidGitRef(format!(
            "cannot resolve git ref '{git_ref}': {stderr}"
        )));
    }
    let commit_sha = String::from_utf8_lossy(&rev_out.stdout).trim().to_owned();
    if commit_sha.len() < 40 || !commit_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(FsError::InvalidGitRef(format!(
            "unexpected commit sha '{commit_sha}'"
        )));
    }

    let ls_out = git_readonly_cmd()
        .arg("-C")
        .arg(&canonical_root)
        .args(["ls-tree", "-r", "-z", "--full-tree", &commit_sha])
        .output()
        .map_err(|source| FsError::Io {
            path: canonical_root.clone(),
            source,
        })?;
    if !ls_out.status.success() {
        let stderr = String::from_utf8_lossy(&ls_out.stderr).trim().to_owned();
        return Err(FsError::InvalidGitRef(format!(
            "git ls-tree failed: {stderr}"
        )));
    }

    // Parse NUL-terminated `ls-tree` records: `<mode> <type> <oid>\t<path>`.
    // Fail closed on malformed or unterminated records so a corrupted stream can never
    // silently produce a partial historical snapshot.
    if !ls_out.stdout.is_empty() && !ls_out.stdout.ends_with(&[0]) {
        return Err(FsError::Io {
            path: canonical_root.clone(),
            source: std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "git ls-tree output was not NUL-terminated",
            ),
        });
    }
    let mut selected: Vec<(String, String)> = Vec::new(); // (rel_posix_path, oid)
    let raw_entries = ls_out.stdout.strip_suffix(&[0]).unwrap_or(&ls_out.stdout);
    if !raw_entries.is_empty() {
        for entry in raw_entries.split(|&b| b == 0) {
            let Some(tab_pos) = entry.iter().position(|&b| b == b'\t') else {
                return Err(FsError::Io {
                    path: canonical_root.clone(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "malformed git ls-tree record: missing tab delimiter",
                    ),
                });
            };
            let header = std::str::from_utf8(&entry[..tab_pos]).map_err(|e| FsError::Io {
                path: canonical_root.clone(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
            })?;
            let Ok(rel_path) = std::str::from_utf8(&entry[tab_pos + 1..]) else {
                continue;
            };
            let mut parts = header.split_ascii_whitespace();
            let (Some(mode), Some(kind), Some(oid), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(FsError::Io {
                    path: canonical_root.clone(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("malformed git ls-tree header: '{header}'"),
                    ),
                });
            };
            if oid.len() < 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(FsError::Io {
                    path: canonical_root.clone(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("malformed git ls-tree oid: '{oid}'"),
                    ),
                });
            }
            // Skip symlinks (120000), gitlinks/submodules (160000), and non-blobs.
            if kind != "blob" || mode == "120000" || mode == "160000" {
                continue;
            }
            if rel_path.starts_with(".git/") || rel_path.starts_with(".2brain/engine/") {
                continue;
            }
            let wanted = rel_path == "workspace.yaml"
                || rel_path == ".2brain/repo.yaml"
                || rel_path == ".2brain/ignore"
                || rel_path.ends_with(".type.yaml")
                || rel_path.ends_with(".md");
            if wanted {
                selected.push((rel_path.to_owned(), oid.to_owned()));
            }
        }
    }
    selected.sort_by(|a, b| a.0.cmp(&b.0));

    // Fetch all selected blobs in a single `git cat-file --batch` pass (fail closed on any truncation).
    let blobs = read_git_blobs_batch(&canonical_root, &selected)?;

    let mut repo_name = canonical_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace")
        .to_owned();
    if let Some(repo_yaml_bytes) = blobs.get(".2brain/repo.yaml")
        && let Ok(text) = std::str::from_utf8(repo_yaml_bytes)
        && let Ok(docs) = Yaml::load_from_str(text)
        && let Some(Yaml::Mapping(map)) = docs.first()
    {
        for (k, v) in map {
            if let (Yaml::Value(Scalar::String(ks)), Yaml::Value(Scalar::String(vs))) = (k, v)
                && ks.as_ref() == "name"
                && !vs.is_empty()
            {
                repo_name = vs.to_string();
            }
        }
    }

    // Apply `.2brain/ignore` from the selected commit with identical path+parent rules to live scans.
    let mut all_diags: Vec<Diagnostic> = Vec::new();
    let parsed_paths = blobs
        .get(".2brain/repo.yaml")
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(|raw| {
            crate::scanner::parse_repo_manifest_paths_from_str(&repo_name, raw, &mut all_diags)
        })
        .unwrap_or_default();
    let mp = parsed_paths.paths;
    let blobs = if parsed_paths.memory_root_valid {
        blobs
    } else {
        BTreeMap::new()
    };
    let mut ignore_builder = GitignoreBuilder::new(&canonical_root);
    if let Some(ignore_bytes) = blobs.get(".2brain/ignore") {
        match std::str::from_utf8(ignore_bytes) {
            Ok(text) => {
                for line in text.lines() {
                    if let Err(err) = ignore_builder.add_line(None, line) {
                        all_diags.push(Diagnostic {
                            repo: repo_name.clone(),
                            path: ".2brain/ignore".to_owned(),
                            byte_start: 0,
                            code: "invalid-ignore".to_owned(),
                            severity: Severity::Error,
                            message: err.to_string(),
                        });
                    }
                }
            }
            Err(_) => {
                all_diags.push(Diagnostic {
                    repo: repo_name.clone(),
                    path: ".2brain/ignore".to_owned(),
                    byte_start: 0,
                    code: "invalid-utf8".to_owned(),
                    severity: Severity::Error,
                    message: "ignore file contains invalid UTF-8 bytes".to_owned(),
                });
            }
        }
    }
    let gitignore = ignore_builder
        .build()
        .unwrap_or_else(|_| Gitignore::empty());
    let is_ignored = |rel_path: &str| {
        gitignore
            .matched_path_or_any_parents(canonical_root.join(rel_path), false)
            .is_ignore()
    };

    let mut registry = SchemaRegistry::new();
    for (rel_path, bytes) in &blobs {
        if is_ignored(rel_path) {
            continue;
        }
        let Some(note_rel) = mp.member_rel_to_note_rel(rel_path) else {
            continue;
        };
        if let Some(stem) = note_rel
            .strip_prefix("type/")
            .and_then(|rest| rest.strip_suffix(".type.yaml"))
            && !stem.contains('/')
            && let Ok(raw) = std::str::from_utf8(bytes)
            && let Ok(def) = parse_type_def(&repo_name, stem, raw)
        {
            registry.insert(def);
        }
    }

    let mut files: BTreeMap<Locator, Arc<IndexedFile>> = BTreeMap::new();
    let mut recall_index: BTreeMap<Locator, tb_app::NoteRecallMeta> = BTreeMap::new();
    let mut path_index: BTreeMap<(String, String), Locator> = BTreeMap::new();
    let mut stem_index: BTreeMap<(String, String), Vec<Locator>> = BTreeMap::new();

    for (raw_rel, bytes) in &blobs {
        if !raw_rel.ends_with(".md")
            || is_ignored(raw_rel)
            || bytes.iter().take(8192).any(|&b| b == 0)
        {
            continue;
        }
        let Some(rel_posix) = mp.member_rel_to_note_rel(raw_rel) else {
            continue;
        };
        let Ok(loc) = Locator::new(&repo_name, rel_posix) else {
            continue;
        };
        let sha256 = RevisionDigest::of_bytes(bytes);
        let short_hash = WriteGuardHash::of_bytes(bytes).to_hex();
        match parse_document(bytes) {
            Ok(doc) => {
                all_diags.extend(registry.validate_document(&repo_name, rel_posix, &doc));
                let raw_text = String::from_utf8(bytes.clone())
                    .unwrap_or_default()
                    .into_boxed_str();
                let description =
                    doc.frontmatter
                        .as_ref()
                        .and_then(|fm| match fm.get("description") {
                            Some(FrontmatterValue::String(s)) => Some(s.clone()),
                            _ => None,
                        });
                let declared_type = doc
                    .frontmatter
                    .as_ref()
                    .and_then(|fm| match fm.get("type") {
                        Some(FrontmatterValue::String(s)) => Some(s.clone()),
                        _ => None,
                    });
                let file_name = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
                if let Some(stem) = file_name.strip_suffix(".md") {
                    stem_index
                        .entry((repo_name.clone(), stem.to_owned()))
                        .or_default()
                        .push(loc.clone());
                }
                path_index.insert((repo_name.clone(), rel_posix.to_owned()), loc.clone());
                if let Some(no_ext) = rel_posix.strip_suffix(".md") {
                    path_index.insert((repo_name.clone(), no_ext.to_owned()), loc.clone());
                }
                recall_index.insert(loc.clone(), tb_app::extract_note_recall_meta(&doc));
                files.insert(
                    loc.clone(),
                    Arc::new(IndexedFile {
                        locator: loc,
                        sha256,
                        short_hash,
                        size_bytes: raw_text.len(),
                        raw_text,
                        doc,
                        description,
                        declared_type,
                    }),
                );
            }
            Err(_) => {
                all_diags.push(Diagnostic {
                    repo: repo_name.clone(),
                    path: rel_posix.to_owned(),
                    byte_start: 0,
                    code: "invalid-utf8".to_owned(),
                    severity: Severity::Error,
                    message: "file contains invalid UTF-8 bytes".to_owned(),
                });
            }
        }
    }

    for matches in stem_index.values_mut() {
        matches.sort();
    }

    let mut locators = Vec::with_capacity(files.len());
    let mut edges: Vec<(Locator, Locator, EdgeKind)> = Vec::new();
    for (loc, file) in &files {
        locators.push(loc.clone());
        collect_note_edges(
            loc,
            &file.doc,
            |repo| repo == repo_name,
            |repo, target| path_index.get(&(repo.to_owned(), target.to_owned())),
            |repo, target| {
                stem_index
                    .get(&(repo.to_owned(), target.to_owned()))
                    .map(Vec::as_slice)
            },
            &mut edges,
            None,
        );
    }

    let graph = TypedLinkGraph::build(locators, &edges);
    let ws_search = match blobs.get("workspace.yaml") {
        Some(bytes) => match std::str::from_utf8(bytes) {
            Ok(raw) => {
                parse_search_config_from_yaml(&repo_name, "workspace.yaml", raw, &mut all_diags)
            }
            Err(_) => {
                all_diags.push(Diagnostic {
                    repo: repo_name.clone(),
                    path: "workspace.yaml".to_owned(),
                    byte_start: 0,
                    code: "invalid-utf8".to_owned(),
                    severity: Severity::Error,
                    message: "workspace.yaml contains invalid UTF-8 bytes".to_owned(),
                });
                None
            }
        },
        None => None,
    };
    let repo_search = match blobs.get(".2brain/repo.yaml") {
        Some(bytes) => match std::str::from_utf8(bytes) {
            Ok(raw) => {
                parse_search_config_from_yaml(&repo_name, ".2brain/repo.yaml", raw, &mut all_diags)
            }
            Err(_) => {
                all_diags.push(Diagnostic {
                    repo: repo_name.clone(),
                    path: ".2brain/repo.yaml".to_owned(),
                    byte_start: 0,
                    code: "invalid-utf8".to_owned(),
                    severity: Severity::Error,
                    message: "repo manifest contains invalid UTF-8 bytes".to_owned(),
                });
                None
            }
        },
        None => None,
    };
    let search_config = ws_search.or(repo_search).unwrap_or_default();
    let search = build_rich_search_index(&files, current_utc_epoch_days(), search_config);

    let mut members = BTreeMap::new();
    members.insert(
        repo_name.clone(),
        MemberMeta {
            repo: repo_name.clone(),
            root: canonical_root.display().to_string(),
            role: "primary".to_owned(),
            deps: registry.deps_of(&repo_name),
        },
    );

    let mut member_paths = BTreeMap::new();
    member_paths.insert(repo_name.clone(), mp);

    Ok(VaultSnapshot {
        generation: Generation(0),
        members: Arc::new(members),
        files,
        registry: Arc::new(registry),
        graph: Arc::new(graph),
        search: Arc::new(search),
        diagnostics: Arc::new(all_diags),
        path_index,
        stem_index,
        indexed_symlinks: std::collections::BTreeSet::new(),
        member_paths: Arc::new(member_paths),
        recall_index: Arc::new(recall_index),
    })
}

fn map_git_blob_err(err: FsError) -> StoreError {
    match err {
        FsError::InvalidGitRef(msg) => StoreError::InvalidEdit(msg),
        FsError::SymlinkEscape(p) => StoreError::SymlinkEscape(p.display().to_string()),
        FsError::Io { path, source } => {
            if source.kind() == std::io::ErrorKind::InvalidInput {
                StoreError::InvalidEdit(source.to_string())
            } else {
                StoreError::Io(format!("{}: {source}", path.display()))
            }
        }
    }
}

/// Local-only, strictly read-only `git` command helper (B3: disables promisor lazy fetches,
/// remote protocols, interactive prompts, and background auto-gc/maintenance).
fn git_readonly_cmd() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"]);
    cmd
}

/// Pin a read-only `git` invocation strictly to an already-opened directory descriptor via
/// async-signal-safe `fchdir` in `pre_exec` (zero `-C <path>` TOCTOU re-resolution).
fn git_readonly_cmd_in_dirfd(dir_fd: &OwnedFd, git_dir_dot: bool) -> Command {
    let mut cmd = git_readonly_cmd();
    if git_dir_dot {
        cmd.env("GIT_DIR", ".");
    }
    let raw_fd = dir_fd.as_raw_fd();
    let pre_exec_cb = move || {
        // SAFETY: `raw_fd` is an open directory descriptor owned by the parent across
        // `Command::spawn`/`output` and still valid in the forked child prior to `execve`
        // (`O_CLOEXEC` closes it automatically on `execve`).
        let borrowed = unsafe { BorrowedFd::borrow_raw(raw_fd) };
        rustix::process::fchdir(borrowed).map_err(std::io::Error::from)
    };
    // SAFETY: `pre_exec_cb` performs only async-signal-safe `fchdir` before `execve`.
    unsafe {
        cmd.pre_exec(pre_exec_cb);
    }
    cmd
}

fn read_git_blobs_batch(
    canonical_root: &Path,
    selected: &[(String, String)],
) -> Result<BTreeMap<String, Vec<u8>>, FsError> {
    let mut cmd = git_readonly_cmd();
    cmd.arg("-C").arg(canonical_root);
    read_git_blobs_batch_with_cmd(cmd, canonical_root, selected, None)
}

fn read_git_blobs_batch_with_cmd(
    mut cmd: Command,
    canonical_root: &Path,
    selected: &[(String, String)],
    max_blob_bytes: Option<usize>,
) -> Result<BTreeMap<String, Vec<u8>>, FsError> {
    let mut out = BTreeMap::new();
    if selected.is_empty() {
        return Ok(out);
    }

    let mut child = cmd
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|source| FsError::Io {
            path: canonical_root.to_path_buf(),
            source,
        })?;

    let mut stdin = child.stdin.take().ok_or_else(|| FsError::Io {
        path: canonical_root.to_path_buf(),
        source: std::io::Error::other("git cat-file stdin unavailable"),
    })?;
    let stdout = child.stdout.take().ok_or_else(|| FsError::Io {
        path: canonical_root.to_path_buf(),
        source: std::io::Error::other("git cat-file stdout unavailable"),
    })?;

    let read_res: Result<BTreeMap<String, Vec<u8>>, std::io::Error> = std::thread::scope(|s| {
        let writer = s.spawn(move || -> std::io::Result<()> {
            for (_, oid) in selected {
                stdin.write_all(oid.as_bytes())?;
                stdin.write_all(b"\n")?;
            }
            stdin.flush()?;
            drop(stdin);
            Ok(())
        });

        let mut reader = BufReader::new(stdout);
        let mut header = String::new();
        for (rel_path, expected_oid) in selected {
            header.clear();
            let n = reader.read_line(&mut header)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("git cat-file --batch ended prematurely before reading '{rel_path}'"),
                ));
            }
            if !header.ends_with('\n') {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("git cat-file --batch header missing newline for '{rel_path}'"),
                ));
            }
            let trimmed = header.trim_end_matches(['\r', '\n']);
            let mut parts = trimmed.split_ascii_whitespace();
            let (Some(got_oid), Some(kind), Some(size_str), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("malformed git cat-file --batch header for '{rel_path}': '{trimmed}'"),
                ));
            };
            if got_oid != expected_oid || kind != "blob" {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "unexpected git object for '{rel_path}': expected {expected_oid} blob, got {got_oid} {kind}"
                    ),
                ));
            }
            let size: usize = size_str
                .parse()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            if let Some(cap) = max_blob_bytes
                && size > cap
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("git blob '{rel_path}' exceeds max size ({size} > {cap} bytes)"),
                ));
            }
            let mut buf = vec![0u8; size];
            reader.read_exact(&mut buf)?;
            // Consume exact trailing LF emitted by `git cat-file --batch`.
            let mut nl = [0u8; 1];
            reader.read_exact(&mut nl)?;
            if nl[0] != b'\n' {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("missing trailing LF delimiter after git blob '{rel_path}'"),
                ));
            }
            out.insert(rel_path.clone(), buf);
        }

        let writer_res = writer
            .join()
            .map_err(|_| std::io::Error::other("git cat-file writer thread panicked"))?;
        writer_res?;
        if out.len() != selected.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "git cat-file returned {} of {} requested blobs",
                    out.len(),
                    selected.len()
                ),
            ));
        }
        Ok(out)
    });

    if read_res.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|source| FsError::Io {
        path: canonical_root.to_path_buf(),
        source,
    })?;
    let blobs = read_res.map_err(|source| FsError::Io {
        path: canonical_root.to_path_buf(),
        source,
    })?;
    if !status.success() {
        return Err(FsError::Io {
            path: canonical_root.to_path_buf(),
            source: std::io::Error::other(format!("git cat-file --batch exited with {status}")),
        });
    }
    Ok(blobs)
}
