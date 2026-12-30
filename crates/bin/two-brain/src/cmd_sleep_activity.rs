//! Activity-window (`idleMs`) measurement and strict live grounding verification for `2brain sleep`.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
use rustix::io::Errno;
use tb_app::{PlannedSleepOp, VaultSnapshot};
use tb_gardener::{DeltaMergeResult, ERR_UNGROUNDED_CLAIMS, EvidenceKind, verify_claim_grounding};

use crate::cmd_sleep_store::{
    git_clean_cmd, open_dir_nofollow, open_member_root_fd, stat_rel_regular_nofollow,
    walk_existing_dir_opt,
};

fn stat_mtime_unix_ms(st: &rustix::fs::Stat) -> u64 {
    let secs = u64::try_from(st.st_mtime).unwrap_or(0);
    let nsec = u64::try_from(i128::from(st.st_mtime_nsec))
        .unwrap_or(0)
        .min(999_999_999);
    secs.saturating_mul(1_000).saturating_add(nsec / 1_000_000)
}

fn open_activity_parent_chain(
    path: &Path,
    is_abs: bool,
    parents: &[&str],
) -> Result<Option<OwnedFd>, String> {
    let mut cur: Option<OwnedFd> = if is_abs {
        Some(
            openat(
                rustix::fs::CWD,
                "/",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| format!("open root for activity path '{}': {e}", path.display()))?,
        )
    } else {
        None
    };
    for &seg in parents {
        let dir = cur.as_ref().map_or(rustix::fs::CWD, AsFd::as_fd);
        match open_dir_nofollow(dir, seg) {
            Ok(next) => cur = Some(next),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                return Err(format!(
                    "refusing symlink or non-directory intermediate component '{seg}' in activity path '{}'",
                    path.display()
                ));
            }
            Err(e) => {
                return Err(format!(
                    "open activity path '{}' (component '{seg}'): {e}",
                    path.display()
                ));
            }
        }
    }
    Ok(cur)
}

/// Stat an explicit path walking every component with `O_DIRECTORY | O_NOFOLLOW` so intermediate
/// symlink escapes are refused fail-closed (Rule #1 / Rule #48), and missing explicit activity
/// paths return an error rather than failing open.
fn stat_path_component_nofollow(path: &Path) -> Result<rustix::fs::Stat, String> {
    let raw = path.to_string_lossy();
    let is_abs = raw.starts_with('/');
    let segs: Vec<&str> = raw
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if segs.is_empty() {
        let base = if is_abs { "/" } else { "." };
        let fd = openat(
            rustix::fs::CWD,
            base,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| format!("open activity path '{}': {e}", path.display()))?;
        return fstat(&fd).map_err(|e| format!("fstat activity path '{}': {e}", path.display()));
    }
    if segs.contains(&"..") {
        return Err(format!(
            "refusing parent '..' segment in activity path '{}'",
            path.display()
        ));
    }
    let (&leaf, parents) = segs
        .split_last()
        .ok_or_else(|| format!("empty activity path '{}'", path.display()))?;
    let cur = open_activity_parent_chain(path, is_abs, parents)?;
    let parent_fd = cur.as_ref().map_or(rustix::fs::CWD, AsFd::as_fd);
    let st = statat(parent_fd, leaf, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| format!("stat activity path '{}': {e}", path.display()))?;
    if FileType::from_raw_mode(st.st_mode) == FileType::Symlink {
        return Err(format!(
            "refusing symlink activity path '{}'",
            path.display()
        ));
    }
    Ok(st)
}

fn observe_max(slot: &mut Option<u64>, ms: u64) {
    *slot = Some(slot.map_or(ms, |prev| prev.max(ms)));
}

fn observe_git_dir_files(git_fd: BorrowedFd<'_>, latest: &mut Option<u64>) {
    for name in ["index", "HEAD"] {
        if let Ok(st) = statat(git_fd, name, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
        {
            observe_max(latest, stat_mtime_unix_ms(&st));
        }
    }
}

fn observe_linked_git_index(member_root: &Path, latest: &mut Option<u64>) {
    let Ok(out) = git_clean_cmd(member_root)
        .args(["rev-parse", "--git-path", "index"])
        .output()
    else {
        return;
    };
    let idx_str = out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| !s.is_empty());
    let Some(raw) = idx_str else {
        return;
    };
    let p = Path::new(&raw);
    let resolved = if p.is_absolute() {
        p.to_path_buf()
    } else {
        member_root.join(p)
    };
    if let Ok(st) = stat_path_component_nofollow(&resolved) {
        observe_max(latest, stat_mtime_unix_ms(&st));
    }
}

fn observe_git_activity(member_root: &Path, root_fd: BorrowedFd<'_>, latest: &mut Option<u64>) {
    if let Ok(Some(git_fd)) = walk_existing_dir_opt(root_fd, &[".git"]) {
        observe_git_dir_files(git_fd.as_fd(), latest);
    } else {
        observe_linked_git_index(member_root, latest);
    }
}

pub(crate) fn check_idle_remaining_ms(
    member_root: &Path,
    activity_paths: &[PathBuf],
    effective_idle_ms: Option<u64>,
    now_ms: u64,
) -> Result<Option<u64>, String> {
    let Some(idle_ms) = effective_idle_ms else {
        return Ok(None);
    };
    let Some(last_ms) = latest_activity_unix_ms(member_root, activity_paths)? else {
        return Ok(None);
    };
    let elapsed = now_ms.saturating_sub(last_ms);
    Ok((elapsed < idle_ms).then_some(idle_ms - elapsed))
}

pub(crate) fn print_grounding_warnings_text(warnings: &[tb_app::ClaimGroundingWarning]) {
    if warnings.is_empty() {
        return;
    }
    println!("Grounding Warnings:");
    for w in warnings {
        let claims: Vec<&str> = w
            .ungrounded_claims
            .iter()
            .map(|c| c.canonical.as_str())
            .collect();
        println!("  - {} ({}): [{}]", w.op_id, w.target, claims.join(", "));
    }
}

pub(crate) fn print_rejected_approaches_text(items: &[tb_app::RejectedApproachSummary]) {
    if items.is_empty() {
        return;
    }
    println!("## {}", tb_app::REJECTED_APPROACHES_HEADING);
    for r in items {
        println!("  - {} [{}]: {}", r.target, r.source, r.rationale);
    }
}

pub(crate) fn build_deferred_active_report(
    repo: &str,
    mode: tb_app::SleepExecutionMode,
    apply_target: tb_gardener::ApplyTarget,
    (idle_remaining_ms, llm_triage_deferred): (u64, bool),
) -> crate::cmd_sleep_store::PersistedSleepCycleReport {
    let created_unix_ms = crate::cmd_sleep_store::now_unix_ms();
    let cycle_id = crate::cmd_sleep_store::generate_cycle_id(repo, created_unix_ms);
    crate::cmd_sleep_store::PersistedSleepCycleReport {
        schema_version: crate::cmd_sleep_store::PersistedSleepCycleReport::schema_tag(),
        cycle_id,
        repo: repo.to_owned(),
        mode,
        apply_target,
        status: "deferred_active_session".to_owned(),
        created_unix_ms,
        branch_name: None,
        pre_cycle_commit: None,
        commit_sha: None,
        run_receipt_sha256: None,
        applied_count: 0,
        staged_count: 0,
        deferred_count: 0,
        rejected_count: 0,
        tombstone_suppressed_count: 0,
        dlp_blocked_count: 0,
        churn_tripped: false,
        wiki_to_corpus_warning: None,
        overlay_schema_errors_delta: 0,
        overlay_newly_broken_links: 0,
        rolled_back: false,
        grounding_warnings: Vec::new(),
        rejected_approaches: Vec::new(),
        rejected_approaches_truncated: false,
        idle_remaining_ms: Some(idle_remaining_ms),
        llm_triage_deferred,
    }
}

fn observe_dirty_worktree_activity(
    member_root: &Path,
    root_fd: BorrowedFd<'_>,
    latest: &mut Option<u64>,
) {
    let Ok(out) = git_clean_cmd(member_root)
        .args(["status", "--porcelain", "-z"])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    for entry in out.stdout.split(|&b| b == 0).filter(|b| b.len() > 3) {
        if let Ok(rel) = std::str::from_utf8(&entry[3..])
            && let Some(st) = stat_rel_regular_nofollow(root_fd, rel)
        {
            observe_max(latest, stat_mtime_unix_ms(&st));
        }
    }
}

/// Measure latest modification timestamp (`unix_ms`) across `member_root`, Git index/HEAD
/// (including linked worktrees), dirty worktree files (`git status --porcelain -z`), and any
/// explicit `--activity-path` targets strictly via component-by-component `O_NOFOLLOW` traversal.
///
/// Fails closed if any explicit `--activity-path` traverses or targets a symlink or is missing.
pub(crate) fn latest_activity_unix_ms(
    member_root: &Path,
    activity_paths: &[PathBuf],
) -> Result<Option<u64>, String> {
    let mut latest: Option<u64> = None;
    let root_fd = open_member_root_fd(member_root)?;
    if let Ok(st) = fstat(&root_fd) {
        observe_max(&mut latest, stat_mtime_unix_ms(&st));
    }
    observe_git_activity(member_root, root_fd.as_fd(), &mut latest);
    observe_dirty_worktree_activity(member_root, root_fd.as_fd(), &mut latest);
    for path in activity_paths {
        let st = stat_path_component_nofollow(path)?;
        observe_max(&mut latest, stat_mtime_unix_ms(&st));
    }
    Ok(latest)
}

/// Live-verify claim grounding on a re-merged staged op before `2brain sleep accept --strict-grounding`.
pub(crate) fn verify_strict_grounding_live(
    snap: &VaultSnapshot,
    repo: &str,
    planned: &PlannedSleepOp,
    (existing, remerged): (Option<&str>, &DeltaMergeResult),
) -> Result<(), String> {
    if !planned.grounding_checked {
        return Err(format!(
            "{ERR_UNGROUNDED_CLAIMS}: refusing legacy/unchecked op '{}' ({}) under --strict-grounding; re-run `2brain sleep run`",
            planned.op.op_id, planned.op.target.path
        ));
    }
    let mut live_witnesses: Vec<&str> = Vec::new();
    if let Some(old) = existing {
        live_witnesses.push(old);
    }
    for w in &planned.grounding_witnesses {
        live_witnesses.push(w.as_str());
    }
    for ev in &planned.op.evidence {
        if ev.kind != EvidenceKind::VaultNote {
            continue;
        }
        let loc = tb_contracts::Locator::new(repo, ev.ref_id.trim())
            .map_err(|e| format!("invalid cited vault note '{}': {e}", ev.ref_id))?;
        let note = snap.files.get(&loc).ok_or_else(|| {
            format!(
                "{ERR_UNGROUNDED_CLAIMS}: cited vault note '{}' disappeared before accept of '{}'",
                ev.ref_id, planned.op.op_id
            )
        })?;
        live_witnesses.push(note.raw_text.as_ref());
    }
    let mut ungrounded =
        verify_claim_grounding(&remerged.merged_content, &live_witnesses).ungrounded;
    if let Some(rep) = remerged.replacement_content.as_deref() {
        ungrounded.extend(verify_claim_grounding(rep, &live_witnesses).ungrounded);
    }
    if ungrounded.is_empty() {
        return Ok(());
    }
    let claims: Vec<&str> = ungrounded.iter().map(|c| c.canonical.as_str()).collect();
    Err(format!(
        "{ERR_UNGROUNDED_CLAIMS}: refusing to accept op '{}' ({}) with ungrounded numeric claims after live re-verification: [{}]",
        planned.op.op_id,
        planned.op.target.path,
        claims.join(", ")
    ))
}

/// Persist an atomic `"in_progress"` or `"failed"` sleep cycle status marker on disk.
pub(crate) fn write_sleep_status_marker(
    member_root: &Path,
    report: &crate::cmd_sleep_store::PersistedSleepCycleReport,
    staged_ops: Vec<PlannedSleepOp>,
) -> Result<(), String> {
    if report.status == "in_progress" {
        let bundle = crate::cmd_sleep_store::StagedSleepBundle::new(
            report.cycle_id.clone(),
            report.repo.clone(),
            report.created_unix_ms,
            staged_ops,
        );
        crate::cmd_sleep_store::write_cycle_artifacts(member_root, report, &bundle)
    } else {
        crate::cmd_sleep_store::save_cycle_report(member_root, report)
    }
}
