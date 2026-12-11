//! Worktree-isolated `branch` apply, index-safe `live` atomic apply, and path-scoped rollback
//! for `2brain sleep` (`ADR-0015` / `spec/04` C5 & Amendment #6).

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, fstat, fsync, mkdir, mkdirat, openat, renameat, statat,
    unlinkat,
};
use rustix::io::Errno;
use tb_app::doctor::{DoctorOptions, run_workspace_doctor};
use tb_app::{
    App, AtomicBatchSpec, AtomicWriteOp, MemberPaths, PlannedSleepOp, Postcondition, RunReceipt,
    VaultSnapshot, evaluate_sleep_ops_overlay, planned_ops_to_atomic_batch,
    validate_sleep_op_scope_and_protection, validate_writable_repo,
};
use tb_contracts::RevisionDigest;
use tb_fs_git::FsWorkspaceStore;
use tb_gardener::ApplyTarget;
use tb_journal::RunReceiptStore;

use crate::cmd_sleep_store::{PersistedSleepCycleReport, check_sleep_store_ready, git_clean_cmd};
use crate::rehearsal::resolve_git_toplevel_and_prefix;

static SLEEP_WT_SEQ: AtomicU64 = AtomicU64::new(1);
static WT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_WT_CAS_BYTES: u64 = 8 * 1024 * 1024;

fn is_bad_ref_byte(b: u8) -> bool {
    b.is_ascii_control()
        || b == b' '
        || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
}

fn has_bad_ref_edges(raw: &str) -> bool {
    raw.starts_with(['-', '/']) || raw.ends_with(['/', '.']) || raw.ends_with(".lock")
}

fn has_bad_ref_seq(raw: &str) -> bool {
    raw.contains("..") || raw.contains("//") || raw.contains("@{") || raw.contains("/.")
}

fn validate_sleep_branch_ref(raw: &str) -> Result<(), String> {
    if raw.is_empty() || raw.len() > 128 {
        return Err(format!("unsafe sleep branch ref '{raw}'"));
    }
    if raw == "@" || raw.eq_ignore_ascii_case("HEAD") {
        return Err(format!("unsafe sleep branch ref '{raw}'"));
    }
    if has_bad_ref_edges(raw) || has_bad_ref_seq(raw) {
        return Err(format!("unsafe sleep branch ref '{raw}'"));
    }
    if raw.bytes().any(is_bad_ref_byte) {
        return Err(format!("unsafe sleep branch ref '{raw}'"));
    }
    Ok(())
}

fn validate_commit_sha_strict(raw: &str) -> Result<(), String> {
    let valid_len = raw.len() == 40 || raw.len() == 64;
    if !valid_len || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("expected 40/64-char hex commit SHA, got '{raw}'"));
    }
    Ok(())
}

struct SleepTempDir(PathBuf);

impl SleepTempDir {
    fn create() -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = SLEEP_WT_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("2brain-sleep-wt-{pid}-{seq}"));
            match mkdir(&dir, Mode::from_raw_mode(0o700)) {
                Ok(()) => return Ok(Self(dir)),
                Err(Errno::EXIST) => continue,
                Err(e) => return Err(format!("mkdir {}: {e}", dir.display())),
            }
        }
        Err("exhausted unique sleep worktree temp directories".to_owned())
    }
}

impl Drop for SleepTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct WorktreeGuard {
    git_toplevel: PathBuf,
    wt_dir: PathBuf,
    active: bool,
}

impl WorktreeGuard {
    fn add(git_toplevel: &Path, wt_dir: PathBuf, branch: Option<&str>) -> Result<Self, String> {
        let mut cmd = git_clean_cmd(git_toplevel);
        cmd.args(["worktree", "add"]);
        match branch {
            Some(b) => {
                cmd.args(["-b", b]);
            }
            None => {
                cmd.arg("--detach");
            }
        }
        let out = cmd
            .arg("--")
            .arg(&wt_dir)
            .arg("HEAD")
            .output()
            .map_err(|e| format!("git worktree add failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(Self {
            git_toplevel: git_toplevel.to_path_buf(),
            wt_dir,
            active: true,
        })
    }

    fn cleanup(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let _ = git_clean_cmd(&self.git_toplevel)
            .args(["worktree", "remove", "--force", "--"])
            .arg(&self.wt_dir)
            .output();
        let _ = git_clean_cmd(&self.git_toplevel)
            .args(["worktree", "prune"])
            .output();
    }
}

impl Drop for WorktreeGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

pub(crate) fn git_head_sha(repo_root: &Path) -> Result<String, String> {
    let out = git_clean_cmd(repo_root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .map_err(|e| format!("git rev-parse HEAD failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "repository has no HEAD commit: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn memory_git_scope(member_prefix: &str, mp: &MemberPaths) -> String {
    let mem = mp.note_root_prefix().unwrap_or("");
    let combined = format!("{member_prefix}{mem}");
    let trimmed = combined.trim_end_matches('/');
    if trimmed.is_empty() {
        ".".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn ensure_live_memory_and_index_clean(
    git_toplevel: &Path,
    member_prefix: &str,
    mp: &MemberPaths,
) -> Result<(), String> {
    let scope = memory_git_scope(member_prefix, mp);
    let eng_excl = format!(":!{member_prefix}.2brain/engine");
    let g_excl = format!(":!{member_prefix}.2brain/gardener-stage");
    let r_excl = format!(":!{member_prefix}.2brain/research-stage");
    let mem_out = git_clean_cmd(git_toplevel)
        .args([
            "status",
            "--porcelain",
            "--",
            &scope,
            &eng_excl,
            &g_excl,
            &r_excl,
        ])
        .output()
        .map_err(|e| format!("git status failed: {e}"))?;
    if !mem_out.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&mem_out.stderr).trim()
        ));
    }
    let dirty_mem = String::from_utf8_lossy(&mem_out.stdout);
    if !dirty_mem.trim().is_empty() {
        return Err(format!(
            "refusing --apply-target live: memory scope '{scope}' has uncommitted changes:\n{}",
            dirty_mem.trim()
        ));
    }
    let idx_out = git_clean_cmd(git_toplevel)
        .args(["diff", "--cached", "--name-only"])
        .output()
        .map_err(|e| format!("git diff --cached failed: {e}"))?;
    if !idx_out.status.success() {
        return Err(format!(
            "git diff --cached failed: {}",
            String::from_utf8_lossy(&idx_out.stderr).trim()
        ));
    }
    if !String::from_utf8_lossy(&idx_out.stdout).trim().is_empty() {
        return Err(
            "refusing --apply-target live: .git/index has staged entries (use --apply-target branch or commit/unstage first)"
                .to_owned(),
        );
    }
    Ok(())
}

/// Shared fail-closed validator invoked before BOTH `Branch` and `Live` applies (`Rule #18`/`#55`).
pub(crate) fn validate_ops_before_apply(
    snap: &VaultSnapshot,
    repo: &str,
    ops: &[PlannedSleepOp],
) -> Result<(), String> {
    validate_writable_repo(snap, repo).map_err(|e| e.to_string())?;
    let mut seen_ids = BTreeSet::new();
    let mut seen_paths = BTreeSet::new();
    for item in ops {
        validate_sleep_op_scope_and_protection(snap, repo, &item.op).map_err(|e| e.to_string())?;
        if !seen_ids.insert(item.op.op_id.as_str()) {
            return Err(format!(
                "duplicate op_id '{}' in sleep apply batch",
                item.op.op_id
            ));
        }
        if !seen_paths.insert(item.op.target.path.as_str()) {
            return Err(format!(
                "duplicate target path '{}' in sleep apply batch",
                item.op.target.path
            ));
        }
        if let tb_gardener::SleepDeltaOpKind::SupersedeNote {
            replacement_locator,
            ..
        } = &item.op.kind
            && !seen_paths.insert(replacement_locator.path.as_str())
        {
            return Err(format!(
                "duplicate replacement target '{}' in sleep apply batch",
                replacement_locator.path
            ));
        }
    }
    let (schema_delta, broken_links) = evaluate_sleep_ops_overlay(snap, repo, ops);
    if schema_delta > 0 || broken_links > 0 {
        return Err(format!(
            "SpeculativeOverlay gate failed (schema_delta={schema_delta}, newly_broken_links={broken_links})"
        ));
    }
    Ok(())
}

fn is_safe_wt_segments(segs: &[&str]) -> bool {
    !segs.is_empty() && !segs.contains(&"..") && !segs.contains(&".")
}

fn open_wt_parent_confined(
    root_fd: BorrowedFd<'_>,
    rel_path: &str,
    create_parents: bool,
) -> Result<(OwnedFd, String), String> {
    let segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
    if !is_safe_wt_segments(&segs) {
        return Err(format!("unsafe relative worktree path '{rel_path}'"));
    }
    let (&leaf, parents) = segs.split_last().ok_or_else(|| "empty path".to_owned())?;
    let mut cur: Option<OwnedFd> = None;
    for &seg in parents {
        let dir = cur.as_ref().map_or(root_fd, AsFd::as_fd);
        if create_parents {
            match mkdirat(dir, seg, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(format!("mkdirat worktree '{seg}': {e}")),
            }
        }
        cur = Some(
            openat(
                dir,
                seg,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| format!("open worktree dir '{seg}': {e}"))?,
        );
    }
    let parent_fd = match cur {
        Some(fd) => fd,
        None => openat(
            root_fd,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| format!("dup worktree root fd: {e}"))?,
    };
    Ok((parent_fd, leaf.to_owned()))
}

fn verify_wt_cas_hash(
    parent_fd: BorrowedFd<'_>,
    leaf: &str,
    expected_hash: &str,
) -> Result<(), String> {
    let fd = openat(
        parent_fd,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| format!("worktree CAS open '{leaf}': {e}"))?;
    let st = fstat(&fd).map_err(|e| format!("worktree CAS fstat '{leaf}': {e}"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(format!("worktree CAS refuses non-regular '{leaf}'"));
    }
    let mut bytes = Vec::new();
    File::from(fd)
        .take(MAX_WT_CAS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("worktree CAS read '{leaf}': {e}"))?;
    let actual = RevisionDigest::of_bytes(&bytes).to_hex();
    let norm = expected_hash
        .strip_prefix("sha256:")
        .unwrap_or(expected_hash)
        .trim();
    if !actual.eq_ignore_ascii_case(norm) && &actual[..16] != norm {
        return Err(format!(
            "worktree HEAD CAS mismatch on '{leaf}': expected '{expected_hash}', HEAD has '{actual}' (uncommitted edits?)"
        ));
    }
    Ok(())
}

fn atomic_write_wt_leaf(parent_fd: BorrowedFd<'_>, leaf: &str, data: &[u8]) -> Result<(), String> {
    if let Ok(st) = statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW)
        && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
    {
        return Err(format!("refusing symlink worktree leaf '{leaf}'"));
    }
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = WT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = format!(".{leaf}.wt.{pid}.{seq}");
        let fd = match openat(
            parent_fd,
            &tmp,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        ) {
            Ok(fd) => fd,
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(format!("create worktree tmp '{tmp}': {e}")),
        };
        let mut f = File::from(fd);
        if let Err(e) = f.write_all(data).and_then(|()| f.sync_all()) {
            let _ = unlinkat(parent_fd, &tmp, AtFlags::empty());
            return Err(format!("write worktree tmp '{tmp}': {e}"));
        }
        drop(f);
        renameat(parent_fd, &tmp, parent_fd, leaf)
            .map_err(|e| format!("rename worktree '{tmp}' -> '{leaf}': {e}"))?;
        let _ = fsync(parent_fd);
        return Ok(());
    }
    Err(format!("exhausted worktree temp names for '{leaf}'"))
}

fn write_ops_to_worktree(
    wt_member_dir: &Path,
    mp: &MemberPaths,
    ops: &[AtomicWriteOp],
) -> Result<Vec<String>, String> {
    let root_fd = openat(
        rustix::fs::CWD,
        wt_member_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open worktree member root: {e}"))?;
    let mut member_rels = Vec::with_capacity(ops.len());
    for op in ops {
        let member_rel = mp.note_rel_to_member_rel(&op.locator().path);
        match op {
            AtomicWriteOp::Create { content, .. } => {
                let (pfd, leaf) = open_wt_parent_confined(root_fd.as_fd(), &member_rel, true)?;
                if statat(&pfd, &leaf, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
                    return Err(format!(
                        "worktree Create target '{member_rel}' already exists"
                    ));
                }
                atomic_write_wt_leaf(pfd.as_fd(), &leaf, content.as_bytes())?;
            }
            AtomicWriteOp::WriteCas {
                expected_hash,
                content,
                ..
            } => {
                let (pfd, leaf) = open_wt_parent_confined(root_fd.as_fd(), &member_rel, false)?;
                verify_wt_cas_hash(pfd.as_fd(), &leaf, expected_hash)?;
                atomic_write_wt_leaf(pfd.as_fd(), &leaf, content.as_bytes())?;
            }
            AtomicWriteOp::DeleteCas { expected_hash, .. } => {
                let (pfd, leaf) = open_wt_parent_confined(root_fd.as_fd(), &member_rel, false)?;
                verify_wt_cas_hash(pfd.as_fd(), &leaf, expected_hash)?;
                unlinkat(&pfd, &leaf, AtFlags::empty())
                    .map_err(|e| format!("unlink worktree '{member_rel}': {e}"))?;
            }
        }
        member_rels.push(member_rel);
    }
    Ok(member_rels)
}

struct RehearsalLayout<'a> {
    wt_dir: &'a Path,
    wt_member_dir: &'a Path,
    git_toplevel: &'a Path,
    member_prefix: &'a str,
    tmp_root: &'a Path,
}

fn write_rehearsal_manifest(
    req: &SleepApplyRequest<'_>,
    layout: &RehearsalLayout<'_>,
) -> Result<PathBuf, String> {
    let target_rel = if layout.member_prefix.is_empty() {
        "wt".to_owned()
    } else {
        format!("wt/{}", layout.member_prefix.trim_end_matches('/'))
    };
    let mut yaml = String::from("members:\n");
    for (name, meta) in req.snap.members.as_ref() {
        let path_val = if name == req.repo {
            target_rel.clone()
        } else if let Some(mroot) = req.store.member_root(name) {
            mroot.display().to_string()
        } else {
            continue;
        };
        yaml.push_str(&format!(
            "  - name: \"{name}\"\n    path: \"{path_val}\"\n    role: \"{}\"\n",
            meta.role
        ));
    }
    fs::write(layout.tmp_root.join("workspace.yaml"), yaml)
        .map_err(|e| format!("write rehearsal workspace.yaml: {e}"))?;
    Ok(layout.tmp_root.to_path_buf())
}

fn stage_sleep_rehearsal_ws(
    req: &SleepApplyRequest<'_>,
    layout: &RehearsalLayout<'_>,
) -> Result<PathBuf, String> {
    if !req.canonical_ws.join("workspace.yaml").exists() {
        return Ok(layout.wt_member_dir.to_path_buf());
    }
    let all_in_git = req.snap.members.keys().all(|m| {
        req.store
            .member_root(m)
            .and_then(|p| fs::canonicalize(p).ok())
            .is_some_and(|p| p.starts_with(layout.git_toplevel))
    });
    if all_in_git {
        let ws_rel = req
            .canonical_ws
            .strip_prefix(layout.git_toplevel)
            .unwrap_or_else(|_| Path::new(""));
        return Ok(if ws_rel.as_os_str().is_empty() {
            layout.wt_dir.to_path_buf()
        } else {
            layout.wt_dir.join(ws_rel)
        });
    }
    write_rehearsal_manifest(req, layout)
}

fn verify_worktree_doctor(rehearsal_ws: &Path, repo: &str) -> Result<(), String> {
    let (r_store, r_snap) = tb_fs_git::load_snapshot(rehearsal_ws)
        .map_err(|e| format!("loading rehearsal worktree snapshot: {e}"))?;
    let opts = DoctorOptions {
        repo_filter: Some(repo.to_owned()),
        strict: true,
        include_git_renames: false,
        ..DoctorOptions::default()
    };
    let doc = run_workspace_doctor(&r_store, &r_snap, &opts, Vec::new())
        .map_err(|e| format!("rehearsal doctor error: {e}"))?;
    if doc.report.summary.errored > 0 {
        return Err(format!(
            "rehearsal doctor gate failed (errored={})",
            doc.report.summary.errored
        ));
    }
    Ok(())
}

pub(crate) struct SleepApplyOutcome {
    pub(crate) branch_name: Option<String>,
    pub(crate) pre_cycle_commit: String,
    pub(crate) commit_sha: String,
    pub(crate) run_receipt_sha256: String,
}

pub(crate) struct SleepApplyRequest<'a> {
    pub(crate) canonical_ws: &'a Path,
    pub(crate) member_root: &'a Path,
    pub(crate) store: &'a FsWorkspaceStore,
    pub(crate) snap: &'a VaultSnapshot,
    pub(crate) mp: &'a MemberPaths,
    pub(crate) repo: &'a str,
    pub(crate) cycle_id: &'a str,
    pub(crate) target: ApplyTarget,
    pub(crate) branch_override: Option<&'a str>,
    pub(crate) ops: &'a [PlannedSleepOp],
}

fn run_git_paths(wt_dir: &Path, base_args: &[&str], paths: &[String]) -> Result<(), String> {
    if paths.len() > 256 {
        let mut child = git_clean_cmd(wt_dir)
            .args(base_args)
            .args(["--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn git {:?}: {e}", base_args))?;
        if let Some(mut stdin) = child.stdin.take() {
            for p in paths {
                stdin
                    .write_all(p.as_bytes())
                    .and_then(|()| stdin.write_all(&[0]))
                    .map_err(|e| format!("write git pathspec: {e}"))?;
            }
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("wait git {:?}: {e}", base_args))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        return Ok(());
    }
    let mut cmd = git_clean_cmd(wt_dir);
    cmd.args(base_args).arg("--");
    for p in paths {
        cmd.arg(p);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("git {:?} failed: {e}", base_args))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    Ok(())
}

fn commit_in_worktree(wt_dir: &Path, git_rels: &[String], msg: &str) -> Result<String, String> {
    run_git_paths(wt_dir, &["--literal-pathspecs", "add"], git_rels)
        .map_err(|e| format!("git add in sleep worktree failed: {e}"))?;
    run_git_paths(
        wt_dir,
        &[
            "-c",
            "user.name=2brain",
            "-c",
            "user.email=2brain@local",
            "--literal-pathspecs",
            "commit",
            "-m",
            msg,
        ],
        git_rels,
    )
    .map_err(|e| format!("git commit in sleep worktree failed: {e}"))?;
    git_head_sha(wt_dir)
}

fn persist_branch_run_receipt(
    canonical_ws: &Path,
    cycle_id: &str,
    ops: &[AtomicWriteOp],
    commit_sha: &str,
) -> Result<RunReceipt, String> {
    let store = RunReceiptStore::for_workspace(canonical_ws);
    let steps: Vec<tb_app::OperationStepResult> = ops
        .iter()
        .enumerate()
        .map(|(index, op)| tb_app::OperationStepResult {
            index,
            op: op.op_label().to_owned(),
            target: format!("{}/{}", op.locator().repo, op.locator().path),
            status: "committed".to_owned(),
            commit: Some(commit_sha.to_owned()),
            error: None,
        })
        .collect();
    let receipt = tb_app::procedures::finalize_receipt(
        &format!("sleep-{cycle_id}"),
        false,
        "committed",
        "verified",
        steps,
        Vec::new(),
    );
    tb_app::RunReceiptStorePort::record_receipt(&store, receipt)
        .map_err(|e| format!("persisting sleep RunReceipt failed: {e}"))
}

fn delete_branch_checked(git_toplevel: &Path, branch: &str) -> Result<(), String> {
    let out = git_clean_cmd(git_toplevel)
        .args(["branch", "-D", "--", branch])
        .output()
        .map_err(|e| format!("git branch -D failed: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    Ok(())
}

fn wt_member_subdir(wt_dir: &Path, member_prefix: &str) -> PathBuf {
    if member_prefix.is_empty() {
        wt_dir.to_path_buf()
    } else {
        wt_dir.join(member_prefix.trim_end_matches('/'))
    }
}

fn rehearse_ops_in_worktree(
    req: &SleepApplyRequest<'_>,
    atomic_ops: &[AtomicWriteOp],
    layout: &RehearsalLayout<'_>,
) -> Result<Vec<String>, String> {
    let member_rels = write_ops_to_worktree(layout.wt_member_dir, req.mp, atomic_ops)?;
    let rehearsal_ws = stage_sleep_rehearsal_ws(req, layout)?;
    verify_worktree_doctor(&rehearsal_ws, req.repo)?;
    Ok(member_rels)
}

fn apply_branch_target(
    req: &SleepApplyRequest<'_>,
    atomic_ops: &[AtomicWriteOp],
    (git_toplevel, member_prefix): (&Path, &str),
    (pre_cycle_commit, commit_msg): (String, &str),
) -> Result<SleepApplyOutcome, String> {
    let branch = match req.branch_override {
        Some(b) => b.to_owned(),
        None => format!("2brain/sleep/{}/{}", req.repo, req.cycle_id),
    };
    validate_sleep_branch_ref(&branch)?;
    let tmp = SleepTempDir::create()?;
    let wt_dir = tmp.0.join("wt");
    let wt_member_dir = wt_member_subdir(&wt_dir, member_prefix);
    let mut guard = WorktreeGuard::add(git_toplevel, wt_dir.clone(), Some(&branch))?;
    let layout = RehearsalLayout {
        wt_dir: &wt_dir,
        wt_member_dir: &wt_member_dir,
        git_toplevel,
        member_prefix,
        tmp_root: &tmp.0,
    };
    let member_rels = match rehearse_ops_in_worktree(req, atomic_ops, &layout) {
        Ok(rels) => rels,
        Err(e) => {
            guard.cleanup();
            let _ = delete_branch_checked(git_toplevel, &branch);
            return Err(e);
        }
    };
    let git_rels: Vec<String> = member_rels
        .iter()
        .map(|r| format!("{member_prefix}{r}"))
        .collect();
    let sha = match commit_in_worktree(&wt_dir, &git_rels, commit_msg) {
        Ok(s) => s,
        Err(e) => {
            guard.cleanup();
            return match delete_branch_checked(git_toplevel, &branch) {
                Ok(()) => Err(e),
                Err(del_err) => Err(format!(
                    "outcome_unknown: branch '{branch}' commit/rev-parse failed ({e}) and branch cleanup failed ({del_err})"
                )),
            };
        }
    };
    guard.cleanup();
    let receipt = persist_branch_run_receipt(req.canonical_ws, req.cycle_id, atomic_ops, &sha)
        .map_err(|e| {
            format!(
                "outcome_unknown: sleep branch '{branch}' committed at {sha} but RunReceipt persistence failed ({e})"
            )
        })?;
    Ok(SleepApplyOutcome {
        branch_name: Some(branch),
        pre_cycle_commit,
        commit_sha: sha,
        run_receipt_sha256: receipt.receipt_sha256,
    })
}

fn build_sleep_batch_postconditions(ops: &[AtomicWriteOp]) -> Vec<Postcondition> {
    ops.iter()
        .filter_map(|op| match op {
            AtomicWriteOp::Create { locator, content }
            | AtomicWriteOp::WriteCas {
                locator, content, ..
            } => Some(Postcondition::Sha256Matches {
                repo: locator.repo.clone(),
                path: locator.path.clone(),
                expected_sha256: RevisionDigest::of_bytes(content.as_bytes()).to_hex(),
            }),
            AtomicWriteOp::DeleteCas { .. } => None,
        })
        .collect()
}

fn verify_live_receipt_commit(receipt: &RunReceipt) -> Result<String, String> {
    if receipt.operation_outcome == "unknown" {
        return Err(format!(
            "outcome_unknown: atomic live batch returned unknown outcome (run_receipt_sha256={})",
            receipt.receipt_sha256
        ));
    }
    if receipt.operation_outcome != "committed" {
        let first_err = receipt
            .steps
            .iter()
            .find_map(|s| s.error.as_deref())
            .unwrap_or("batch commit rejected");
        return Err(format!(
            "atomic sleep live apply failed ({first_err}; outcome={}, receipt={})",
            receipt.operation_outcome, receipt.receipt_sha256
        ));
    }
    if !receipt.verified_success {
        return Err(format!(
            "outcome_unknown: atomic live batch committed but postconditions failed (postcondition_outcome={}, receipt={})",
            receipt.postcondition_outcome, receipt.receipt_sha256
        ));
    }
    receipt
        .steps
        .iter()
        .find_map(|s| s.commit.clone())
        .ok_or_else(|| {
            format!(
                "outcome_unknown: live batch reported committed without Git commit SHA (receipt={})",
                receipt.receipt_sha256
            )
        })
}

struct LiveApplyCtx<'a> {
    req: &'a SleepApplyRequest<'a>,
    app: &'a App<FsWorkspaceStore>,
    atomic_ops: &'a [AtomicWriteOp],
    git_toplevel: &'a Path,
    member_prefix: &'a str,
}

fn apply_live_target(
    ctx: &LiveApplyCtx<'_>,
    pre_cycle_commit: String,
    commit_msg: &str,
) -> Result<SleepApplyOutcome, String> {
    ensure_live_memory_and_index_clean(ctx.git_toplevel, ctx.member_prefix, ctx.req.mp)?;
    let tmp = SleepTempDir::create()?;
    let wt_dir = tmp.0.join("wt");
    let wt_member_dir = wt_member_subdir(&wt_dir, ctx.member_prefix);
    let mut guard = WorktreeGuard::add(ctx.git_toplevel, wt_dir.clone(), None)?;
    let layout = RehearsalLayout {
        wt_dir: &wt_dir,
        wt_member_dir: &wt_member_dir,
        git_toplevel: ctx.git_toplevel,
        member_prefix: ctx.member_prefix,
        tmp_root: &tmp.0,
    };
    rehearse_ops_in_worktree(ctx.req, ctx.atomic_ops, &layout)?;
    guard.cleanup();

    let postconditions = build_sleep_batch_postconditions(ctx.atomic_ops);
    let spec = AtomicBatchSpec {
        procedure_id: &format!("sleep-{}", ctx.req.cycle_id),
        repo: ctx.req.repo,
        ops: ctx.atomic_ops,
        postconditions: &postconditions,
        commit_message: commit_msg,
        enforce_overlay: true,
    };
    let receipt = ctx
        .app
        .execute_atomic_batch_scoped(&spec, Some(ctx.req.repo))
        .map_err(|e| format!("atomic sleep live apply failed: {e}"))?;
    let commit_sha = verify_live_receipt_commit(&receipt)?;
    Ok(SleepApplyOutcome {
        branch_name: None,
        pre_cycle_commit,
        commit_sha,
        run_receipt_sha256: receipt.receipt_sha256,
    })
}

/// Rehearse and apply validated [`PlannedSleepOp`]s to either an isolated branch or live tree.
pub(crate) fn apply_sleep_ops(
    req: &SleepApplyRequest<'_>,
    app: &App<FsWorkspaceStore>,
) -> Result<SleepApplyOutcome, String> {
    validate_ops_before_apply(req.snap, req.repo, req.ops)?;
    let atomic_ops = planned_ops_to_atomic_batch(req.ops);
    if atomic_ops.is_empty() {
        return Err("no sleep operations to apply".to_owned());
    }
    tb_app::RunReceiptStorePort::check_ready(&RunReceiptStore::for_workspace(req.canonical_ws))
        .map_err(|e| format!("run-receipt readiness check failed: {e}"))?;
    check_sleep_store_ready(req.member_root)?;

    let (git_toplevel, member_prefix) = resolve_git_toplevel_and_prefix(req.member_root)?;
    let pre_cycle_commit = git_head_sha(&git_toplevel)?;
    let commit_msg = format!(
        "2brain: sleep cycle {} ({} op(s))",
        req.cycle_id,
        req.ops.len()
    );
    match req.target {
        ApplyTarget::Branch => apply_branch_target(
            req,
            &atomic_ops,
            (&git_toplevel, &member_prefix),
            (pre_cycle_commit, &commit_msg),
        ),
        ApplyTarget::Live => apply_live_target(
            &LiveApplyCtx {
                req,
                app,
                atomic_ops: &atomic_ops,
                git_toplevel: &git_toplevel,
                member_prefix: &member_prefix,
            },
            pre_cycle_commit,
            &commit_msg,
        ),
    }
}

pub(crate) struct SleepRollbackOutcome {
    pub(crate) method: String,
    pub(crate) branch_deleted: Option<String>,
    pub(crate) restoring_commit_sha: Option<String>,
}

fn current_branch_name(git_toplevel: &Path) -> Option<String> {
    let out = git_clean_cmd(git_toplevel)
        .args(["symbolic-ref", "--short", "-q", "HEAD"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn resolve_branch_tip(git_toplevel: &Path, branch: &str) -> Result<String, String> {
    let ref_spec = format!("refs/heads/{branch}^{{commit}}");
    let out = git_clean_cmd(git_toplevel)
        .args(["rev-parse", "--verify", "--end-of-options", &ref_spec])
        .output()
        .map_err(|e| format!("git rev-parse branch failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("sleep branch '{branch}' does not exist"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn git_tree_sha_for_scope(git_toplevel: &Path, commit_sha: &str, scope: &str) -> Option<String> {
    let spec = format!("{commit_sha}:{scope}");
    let out = git_clean_cmd(git_toplevel)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn compensate_live_rollback(git_toplevel: &Path, scope: &str, err: &str) -> String {
    let reset_ok = git_clean_cmd(git_toplevel)
        .args(["--literal-pathspecs", "reset", "-q", "HEAD", "--", scope])
        .output()
        .is_ok_and(|o| o.status.success());
    let co_ok = git_clean_cmd(git_toplevel)
        .args(["--literal-pathspecs", "checkout", "HEAD", "--", scope])
        .output()
        .is_ok_and(|o| o.status.success());
    if reset_ok && co_ok {
        format!("live rollback failed (compensated cleanly): {err}")
    } else {
        format!(
            "outcome_unknown: live rollback failed ({err}) and restoring scope '{scope}' failed (reset_ok={reset_ok}, checkout_ok={co_ok})"
        )
    }
}

fn rollback_branch(
    git_toplevel: &Path,
    report: &PersistedSleepCycleReport,
    expected_sha: &str,
) -> Result<SleepRollbackOutcome, String> {
    let branch = report
        .branch_name
        .as_deref()
        .ok_or_else(|| format!("cycle '{}' has no recorded sleep branch", report.cycle_id))?;
    validate_sleep_branch_ref(branch)?;
    if current_branch_name(git_toplevel).as_deref() == Some(branch) {
        return Err(format!(
            "refusing rollback: sleep branch '{branch}' is currently checked out"
        ));
    }
    let tip = resolve_branch_tip(git_toplevel, branch)?;
    if !tip.eq_ignore_ascii_case(expected_sha) {
        return Err(format!(
            "refusing rollback: sleep branch '{branch}' diverged (tip={tip}, recorded={expected_sha})"
        ));
    }
    delete_branch_checked(git_toplevel, branch)?;
    Ok(SleepRollbackOutcome {
        method: "delete_branch".to_owned(),
        branch_deleted: Some(branch.to_owned()),
        restoring_commit_sha: None,
    })
}

fn run_live_rollback_steps(
    git_toplevel: &Path,
    scope: &str,
    pre_sha: &str,
    cycle_id: &str,
) -> Result<String, String> {
    let pre_has_scope = git_tree_sha_for_scope(git_toplevel, pre_sha, scope).is_some();
    let rm_out = git_clean_cmd(git_toplevel)
        .args([
            "--literal-pathspecs",
            "rm",
            "-rf",
            "--ignore-unmatch",
            "--",
            scope,
        ])
        .output()
        .map_err(|e| format!("git rm scope failed: {e}"))?;
    if !rm_out.status.success() {
        return Err(compensate_live_rollback(
            git_toplevel,
            scope,
            String::from_utf8_lossy(&rm_out.stderr).trim(),
        ));
    }
    if pre_has_scope {
        let co_out = git_clean_cmd(git_toplevel)
            .args(["--literal-pathspecs", "checkout", pre_sha, "--", scope])
            .output()
            .map_err(|e| compensate_live_rollback(git_toplevel, scope, &e.to_string()))?;
        if !co_out.status.success() {
            return Err(compensate_live_rollback(
                git_toplevel,
                scope,
                String::from_utf8_lossy(&co_out.stderr).trim(),
            ));
        }
    }
    let msg = format!("2brain: rollback sleep cycle {cycle_id} (memory scope)");
    let commit_out = git_clean_cmd(git_toplevel)
        .args([
            "-c",
            "user.name=2brain",
            "-c",
            "user.email=2brain@local",
            "--literal-pathspecs",
            "commit",
            "-m",
            &msg,
            "--",
            scope,
        ])
        .output()
        .map_err(|e| compensate_live_rollback(git_toplevel, scope, &e.to_string()))?;
    if !commit_out.status.success() {
        return Err(compensate_live_rollback(
            git_toplevel,
            scope,
            String::from_utf8_lossy(&commit_out.stderr).trim(),
        ));
    }
    git_head_sha(git_toplevel)
}

fn rollback_live(
    store: &FsWorkspaceStore,
    (git_toplevel, member_prefix): (&Path, &str),
    mp: &MemberPaths,
    (report, expected_sha): (&PersistedSleepCycleReport, &str),
) -> Result<SleepRollbackOutcome, String> {
    let _lock = store
        .acquire_repo_write_lock(&report.repo)
        .map_err(|e| format!("acquire write.lock for rollback: {e}"))?;
    let pre_sha = report.pre_cycle_commit.as_deref().ok_or_else(|| {
        format!(
            "cycle '{}' has no pre_cycle_commit recorded",
            report.cycle_id
        )
    })?;
    validate_commit_sha_strict(pre_sha)?;
    let scope = memory_git_scope(member_prefix, mp);
    if scope == "." {
        return Err(
            "refusing whole-repository live rollback (memory_root is '.'; use git revert manually)"
                .to_owned(),
        );
    }
    let pre_exists = git_clean_cmd(git_toplevel)
        .args([
            "cat-file",
            "-e",
            "--end-of-options",
            &format!("{pre_sha}^{{commit}}"),
        ])
        .output()
        .is_ok_and(|o| o.status.success());
    if !pre_exists {
        return Err(format!(
            "pre_cycle_commit '{pre_sha}' not found in Git object store"
        ));
    }
    ensure_live_memory_and_index_clean(git_toplevel, member_prefix, mp)?;
    if git_tree_sha_for_scope(git_toplevel, "HEAD", &scope)
        != git_tree_sha_for_scope(git_toplevel, expected_sha, &scope)
    {
        return Err(format!(
            "refusing live rollback: memory scope '{scope}' changed since cycle commit '{expected_sha}'"
        ));
    }
    let restoring_sha = run_live_rollback_steps(git_toplevel, &scope, pre_sha, &report.cycle_id)?;
    Ok(SleepRollbackOutcome {
        method: "path_scoped_restoring_commit".to_owned(),
        branch_deleted: None,
        restoring_commit_sha: Some(restoring_sha),
    })
}

/// Roll back an applied sleep cycle without `git reset --hard` (`spec/04` §5.2).
pub(crate) fn rollback_sleep_cycle(
    store: &FsWorkspaceStore,
    member_root: &Path,
    mp: &MemberPaths,
    report: &PersistedSleepCycleReport,
) -> Result<SleepRollbackOutcome, String> {
    if report.rolled_back {
        return Err(format!(
            "cycle '{}' was already rolled back",
            report.cycle_id
        ));
    }
    if report.applied_count == 0 {
        return Err(format!(
            "cycle '{}' has no applied mutations to roll back",
            report.cycle_id
        ));
    }
    let expected_sha = report
        .commit_sha
        .as_deref()
        .ok_or_else(|| format!("cycle '{}' has no recorded commit_sha", report.cycle_id))?;
    validate_commit_sha_strict(expected_sha)?;
    let (git_toplevel, member_prefix) = resolve_git_toplevel_and_prefix(member_root)?;
    match report.apply_target {
        ApplyTarget::Branch => rollback_branch(&git_toplevel, report, expected_sha),
        ApplyTarget::Live => rollback_live(
            store,
            (&git_toplevel, &member_prefix),
            mp,
            (report, expected_sha),
        ),
    }
}
