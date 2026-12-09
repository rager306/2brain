//! Confined zero-TOCTOU Code-Anchor verification adapter (`ADR-0015` / `spec/04` C2).
//!
//! Verifies `code_refs[]` declared on repository notes strictly inside the member's
//! `O_NOFOLLOW`-validated `code_root` directory descriptor (`<= 2 MiB` bounded UTF-8 symbol scans,
//! local-only pinned `git_dir_fd` commit-drift diffing). Zero `unsafe` code.

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
use rustix::io::Errno;
use tb_app::{StoreError, normalize_member_subpath};
use tb_cognition::{
    CodeAnchorCheck, CodeAnchorRef, CodeAnchorState, MAX_CODE_ANCHOR_BYTES,
    contains_symbol_identifier, validate_code_anchor_path, validate_commit_sha_hex,
};

use crate::confinement::open_confined_subdir_nofollow;
use crate::git_ops::{discover_pinned_git_dir, git_readonly_cmd_in_dirfd};
use crate::{FsError, FsWorkspaceStore};

struct CodeAnchorVerifier<'a> {
    store: &'a FsWorkspaceStore,
    member_root: &'a Path,
    member_fd: &'a OwnedFd,
    code_root_prefix: Option<String>,
    code_root_fd: Option<OwnedFd>,
    git_dir_cache: Option<Option<(OwnedFd, String)>>,
}

fn open_code_root_fd(
    member_fd: BorrowedFd<'_>,
    member_root: &Path,
    code_root_prefix: Option<&str>,
) -> Result<Option<OwnedFd>, StoreError> {
    let Some(rel) = code_root_prefix else {
        let dup = openat(
            member_fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| StoreError::Io(format!("dup member dirfd: {e}")))?;
        return Ok(Some(dup));
    };
    match open_confined_subdir_nofollow(member_fd, rel, member_root) {
        Ok(opt) => Ok(opt),
        Err(FsError::SymlinkEscape(p)) => Err(StoreError::SymlinkEscape(p.display().to_string())),
        Err(FsError::Io { path, source }) => {
            Err(StoreError::Io(format!("{}: {source}", path.display())))
        }
        Err(FsError::InvalidGitRef(msg)) => Err(StoreError::InvalidEdit(msg)),
    }
}

impl<'a> CodeAnchorVerifier<'a> {
    fn new(
        store: &'a FsWorkspaceStore,
        repo: &str,
        member_root: &'a Path,
        member_fd: &'a OwnedFd,
    ) -> Result<Self, StoreError> {
        let mp = store.member_paths_for(repo);
        let code_root_prefix = normalize_member_subpath(&mp.code_root_rel, "code_root")
            .map_err(StoreError::SymlinkEscape)?;
        let code_root_fd =
            open_code_root_fd(member_fd.as_fd(), member_root, code_root_prefix.as_deref())?;
        Ok(Self {
            store,
            member_root,
            member_fd,
            code_root_prefix,
            code_root_fd,
            git_dir_cache: None,
        })
    }

    fn verify_one(&mut self, anchor: &CodeAnchorRef) -> CodeAnchorCheck {
        let norm_path = match validate_code_anchor_path(&anchor.path) {
            Ok(p) => p,
            Err(err) => return make_check(anchor, CodeAnchorState::InvalidRef, err),
        };
        let Some(ref root_fd) = self.code_root_fd else {
            return make_check(
                anchor,
                CodeAnchorState::MissingFile,
                "configured code_root directory does not exist".to_owned(),
            );
        };
        let file = match open_regular_confined_nofollow(root_fd.as_fd(), &norm_path) {
            Ok(f) => f,
            Err((state, msg)) => return make_check(anchor, state, msg),
        };
        if let Some(ref sym) = anchor.symbol
            && let Err((state, msg)) = verify_symbol_in_file(file, sym)
        {
            return make_check(anchor, state, msg);
        }
        if let Some(ref raw_sha) = anchor.commit_sha {
            return self.verify_commit_drift(anchor, &norm_path, raw_sha);
        }
        verified_check(anchor)
    }

    fn git_dir(&mut self) -> Result<Option<&(OwnedFd, String)>, StoreError> {
        if self.git_dir_cache.is_none() {
            let discovered = discover_pinned_git_dir(
                &self.store.workspace_root,
                self.member_root,
                self.member_fd,
            )?;
            self.git_dir_cache = Some(discovered);
        }
        Ok(self.git_dir_cache.as_ref().and_then(Option::as_ref))
    }

    fn verify_commit_drift(
        &mut self,
        anchor: &CodeAnchorRef,
        norm_path: &str,
        raw_sha: &str,
    ) -> CodeAnchorCheck {
        let sha = match validate_commit_sha_hex(raw_sha) {
            Ok(s) => s,
            Err(err) => return make_check(anchor, CodeAnchorState::InvalidRef, err),
        };
        let member_rel = match self.code_root_prefix.as_deref() {
            Some(pfx) => format!("{pfx}/{norm_path}"),
            None => norm_path.to_owned(),
        };
        let (git_dir_fd, prefix) = match self.git_dir() {
            Ok(Some(pair)) => pair,
            Ok(None) => {
                return make_check(
                    anchor,
                    CodeAnchorState::UnreachableCommit,
                    "repository is not a Git repository".to_owned(),
                );
            }
            Err(_) => {
                // Rule #18: never embed host filesystem paths from Git discovery errors.
                return make_check(
                    anchor,
                    CodeAnchorState::InvalidRef,
                    "git repository metadata unavailable or confined".to_owned(),
                );
            }
        };
        let git_path = format!("{prefix}{member_rel}");
        run_git_commit_diff_check(git_dir_fd, anchor, (&sha, norm_path, &git_path))
    }
}

fn run_git_commit_diff_check(
    git_dir_fd: &OwnedFd,
    anchor: &CodeAnchorRef,
    (sha, norm_path, git_path): (&str, &str, &str),
) -> CodeAnchorCheck {
    let rev_spec = format!("{sha}^{{commit}}");
    let exists_ok = git_readonly_cmd_in_dirfd(git_dir_fd, true)
        .args(["cat-file", "-e", "--end-of-options", &rev_spec])
        .output()
        .is_ok_and(|out| out.status.success());
    if !exists_ok {
        return make_check(
            anchor,
            CodeAnchorState::UnreachableCommit,
            format!("commit '{sha}' is unreachable in local Git history"),
        );
    }
    let range = format!("{sha}..HEAD");
    let code = git_readonly_cmd_in_dirfd(git_dir_fd, true)
        .args([
            "--literal-pathspecs",
            "diff",
            "--quiet",
            "--end-of-options",
            &range,
            "--",
            git_path,
        ])
        .output()
        .ok()
        .and_then(|out| out.status.code());
    match code {
        Some(0) => verified_check(anchor),
        Some(1) => make_check(
            anchor,
            CodeAnchorState::CommitChanged,
            format!("file changed in Git between {sha} and HEAD"),
        ),
        _ => make_check(
            anchor,
            CodeAnchorState::UnreachableCommit,
            format!("git diff failed for '{sha}..HEAD' on '{norm_path}'"),
        ),
    }
}

fn verified_check(anchor: &CodeAnchorRef) -> CodeAnchorCheck {
    CodeAnchorCheck {
        anchor: anchor.clone(),
        state: CodeAnchorState::Verified,
        detail: None,
    }
}

fn make_check(anchor: &CodeAnchorRef, state: CodeAnchorState, detail: String) -> CodeAnchorCheck {
    CodeAnchorCheck {
        anchor: anchor.clone(),
        state,
        detail: Some(detail),
    }
}

fn step_confined_code_dir(
    cur_fd: BorrowedFd<'_>,
    dir: &str,
) -> Result<OwnedFd, (CodeAnchorState, String)> {
    match openat(
        cur_fd,
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(next) => Ok(next),
        Err(Errno::NOENT) => Err((
            CodeAnchorState::MissingFile,
            format!("directory '{dir}' not found"),
        )),
        Err(Errno::LOOP | Errno::NOTDIR) => Err((
            CodeAnchorState::InvalidRef,
            format!("refusing symlink or non-directory component '{dir}'"),
        )),
        Err(e) => Err((
            CodeAnchorState::InvalidRef,
            format!("open directory '{dir}': {e}"),
        )),
    }
}

fn open_leaf_regular_nofollow(
    parent_fd: BorrowedFd<'_>,
    leaf: &str,
    norm_path: &str,
) -> Result<File, (CodeAnchorState, String)> {
    let fd = match openat(
        parent_fd,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => {
            return Err((
                CodeAnchorState::MissingFile,
                format!("file '{norm_path}' not found"),
            ));
        }
        Err(Errno::LOOP) => {
            return Err((
                CodeAnchorState::InvalidRef,
                format!("refusing symlink file '{norm_path}'"),
            ));
        }
        Err(e) => {
            return Err((
                CodeAnchorState::InvalidRef,
                format!("open file '{norm_path}': {e}"),
            ));
        }
    };
    let file = File::from(fd);
    let st = fstat(&file).map_err(|e| {
        (
            CodeAnchorState::InvalidRef,
            format!("fstat '{norm_path}': {e}"),
        )
    })?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err((
            CodeAnchorState::InvalidRef,
            format!("'{norm_path}' is not a regular file"),
        ));
    }
    Ok(file)
}

fn open_regular_confined_nofollow(
    root_fd: BorrowedFd<'_>,
    norm_path: &str,
) -> Result<File, (CodeAnchorState, String)> {
    let segs: Vec<&str> = norm_path.split('/').collect();
    let Some((leaf, dirs)) = segs.split_last() else {
        return Err((CodeAnchorState::InvalidRef, "empty path".to_owned()));
    };
    let mut cur_fd = openat(
        root_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        (
            CodeAnchorState::InvalidRef,
            format!("dup code_root fd: {e}"),
        )
    })?;

    for dir in dirs {
        cur_fd = step_confined_code_dir(cur_fd.as_fd(), dir)?;
    }
    open_leaf_regular_nofollow(cur_fd.as_fd(), leaf, norm_path)
}

fn verify_symbol_in_file(file: File, symbol: &str) -> Result<(), (CodeAnchorState, String)> {
    let mut bytes = Vec::new();
    file.take((MAX_CODE_ANCHOR_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| (CodeAnchorState::InvalidRef, format!("read file: {e}")))?;
    if bytes.len() > MAX_CODE_ANCHOR_BYTES {
        return Err((
            CodeAnchorState::InvalidRef,
            format!("file exceeds {MAX_CODE_ANCHOR_BYTES}-byte code-anchor read cap"),
        ));
    }
    if bytes.contains(&0) {
        return Err((
            CodeAnchorState::InvalidRef,
            "refusing binary file for symbol check".to_owned(),
        ));
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        (
            CodeAnchorState::InvalidRef,
            "refusing non-UTF-8 file for symbol check".to_owned(),
        )
    })?;
    if contains_symbol_identifier(text, symbol) {
        Ok(())
    } else {
        Err((
            CodeAnchorState::MissingSymbol,
            format!("symbol '{symbol}' not found at token boundary"),
        ))
    }
}

pub(crate) fn verify_code_anchors_impl(
    store: &FsWorkspaceStore,
    repo: &str,
    refs: &[CodeAnchorRef],
) -> Result<Vec<CodeAnchorCheck>, StoreError> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let (member_root, member_fd) = store.root_for_dirfd(repo)?;
    let mut verifier = CodeAnchorVerifier::new(store, repo, &member_root, &member_fd)?;
    let mut out = Vec::with_capacity(refs.len());
    for anchor in refs {
        if anchor.locator.repo != repo {
            out.push(make_check(
                anchor,
                CodeAnchorState::InvalidRef,
                format!(
                    "cross-repo code_ref ('{}' != '{repo}') refused",
                    anchor.locator.repo
                ),
            ));
            continue;
        }
        out.push(verifier.verify_one(anchor));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use tb_app::{MemberPaths, WorkspaceStore};
    use tb_contracts::Locator;

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn anchor(loc: &Locator, path: &str, sym: Option<&str>, sha: Option<&str>) -> CodeAnchorRef {
        CodeAnchorRef {
            locator: loc.clone(),
            path: path.to_owned(),
            symbol: sym.map(str::to_owned),
            commit_sha: sha.map(str::to_owned),
            line_hint: None,
        }
    }

    #[test]
    fn verify_code_anchors_checks_files_symbols_commits_symlinks_and_caps() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.name", "test"]);
        run_git(root, &["config", "user.email", "test@local"]);

        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/auth.rs"),
            "pub fn verify_jwt() -> bool { true }\n",
        )
        .unwrap();
        fs::write(root.join("src/bin.dat"), b"abc\x00def").unwrap();
        fs::write(
            root.join("src/huge.txt"),
            vec![b'a'; MAX_CODE_ANCHOR_BYTES + 10],
        )
        .unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        fs::write(outside_dir.path().join("secret.rs"), "pub fn secret() {}\n").unwrap();
        symlink(
            outside_dir.path().join("secret.rs"),
            root.join("src/escape.rs"),
        )
        .unwrap();
        symlink(outside_dir.path(), root.join("src/linkdir")).unwrap();

        run_git(root, &["add", "src/auth.rs"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let sha1 = run_git(root, &["rev-parse", "HEAD"]);

        let store = FsWorkspaceStore::single("svc", fs::canonicalize(root).unwrap());
        let note_loc = Locator::new("svc", "facts/auth.md").unwrap();
        let refs = vec![
            anchor(&note_loc, "src/auth.rs", Some("verify_jwt"), Some(&sha1)),
            anchor(&note_loc, "src/auth.rs", Some("verify"), None),
            anchor(&note_loc, "src/missing.rs", None, None),
            anchor(&note_loc, "src/escape.rs", Some("secret"), None),
            anchor(&note_loc, "src/linkdir/secret.rs", Some("secret"), None),
            anchor(&note_loc, "src/bin.dat", Some("abc"), None),
            anchor(&note_loc, "src/huge.txt", Some("a"), None),
            anchor(&note_loc, "src/auth.rs", None, Some("deadbeef1234")),
        ];
        let checks = store.verify_code_anchors("svc", &refs).unwrap();
        assert_eq!(checks[0].state, CodeAnchorState::Verified);
        assert_eq!(checks[1].state, CodeAnchorState::MissingSymbol);
        assert_eq!(checks[2].state, CodeAnchorState::MissingFile);
        assert_eq!(checks[3].state, CodeAnchorState::InvalidRef);
        assert_eq!(checks[4].state, CodeAnchorState::InvalidRef);
        assert_eq!(checks[5].state, CodeAnchorState::InvalidRef);
        assert_eq!(checks[6].state, CodeAnchorState::InvalidRef);
        assert_eq!(checks[7].state, CodeAnchorState::UnreachableCommit);

        fs::write(
            root.join("src/auth.rs"),
            "pub fn verify_jwt() -> bool { false }\n",
        )
        .unwrap();
        run_git(root, &["add", "src/auth.rs"]);
        run_git(root, &["commit", "-q", "-m", "modify auth"]);
        let drifted = store.verify_code_anchors("svc", &refs[..1]).unwrap();
        assert_eq!(drifted[0].state, CodeAnchorState::CommitChanged);
    }

    #[test]
    fn verify_code_anchors_rejects_symlinked_code_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("x.rs"), "fn x() {}\n").unwrap();
        symlink(outside.path(), tmp.path().join("linked_src")).unwrap();

        let canon = fs::canonicalize(tmp.path()).unwrap();
        let mut members = BTreeMap::new();
        members.insert("svc".to_owned(), canon.clone());
        let mut paths = BTreeMap::new();
        paths.insert(
            "svc".to_owned(),
            MemberPaths {
                note_root_rel: None,
                code_root_rel: "linked_src".to_owned(),
                audit_only_paths: Vec::new(),
            },
        );
        let store = FsWorkspaceStore::multi_with_paths(canon, members, paths);
        let loc = Locator::new("svc", "facts/a.md").unwrap();
        let err = store
            .verify_code_anchors("svc", &[anchor(&loc, "x.rs", None, None)])
            .unwrap_err();
        assert!(matches!(err, StoreError::SymlinkEscape(_)), "got: {err:?}");
    }
}
