//! Host-level `2brain doctor` check and explicit `--fix --unsafe-fixes` quarantine recovery for
//! corrupt regular `.json` files in `.2brain/engine/runs/` and `.2brain/engine/tasks/`, corrupt
//! lines in `.2brain/engine/review-decisions.jsonl`, and sleep cycle `report.json` drift (`Slice F`).

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, fstat, fsync, mkdirat, openat, renameat, statat, unlinkat,
};
use rustix::io::Errno;
use tb_cognition::{CheckCategory, CheckStatus, DoctorCheck, DoctorFinding, FixSafety};
use tb_journal::{FileTaskStore, RunReceiptStore};

const MAX_REVIEW_DECISIONS_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SLEEP_REPORT_BYTES: u64 = 16 * 1024 * 1024;
static QUARANTINE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Execution mode for [`check_json_stores`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct QuarantineCheckOpts<'a> {
    pub fix: bool,
    pub unsafe_fixes: bool,
    pub dry_run: bool,
    pub repo_filter: Option<&'a str>,
}

impl QuarantineCheckOpts<'_> {
    fn should_quarantine(self) -> bool {
        self.fix && self.unsafe_fixes && !self.dry_run
    }
}

/// Inspect `.2brain/engine/{runs,tasks,review-decisions.jsonl,sleep}` read-only, or quarantine
/// corrupt JSON/JSONL entries into `.2brain/engine/quarantine/` when the operator explicitly
/// passes `--fix --unsafe-fixes` (without `--dry-run`).
pub(crate) fn check_json_stores(
    canonical: &Path,
    opts: QuarantineCheckOpts<'_>,
    host_fixes_applied: &mut Vec<String>,
) -> DoctorCheck {
    if opts.repo_filter.is_some() {
        return make_skipped_check();
    }
    let run_store = RunReceiptStore::for_workspace(canonical);
    let task_store = FileTaskStore::for_workspace(canonical);
    if opts.should_quarantine()
        && let Err(err) = apply_quarantine(canonical, &run_store, &task_store, host_fixes_applied)
    {
        return make_io_error_check(err);
    }
    match collect_all_store_findings(canonical, &run_store, &task_store) {
        Ok(findings) => finalize_json_stores_check(findings),
        Err(err) => make_io_error_check(err),
    }
}

fn collect_all_store_findings(
    canonical: &Path,
    run_store: &RunReceiptStore,
    task_store: &FileTaskStore,
) -> Result<Vec<DoctorFinding>, String> {
    let mut findings = Vec::new();
    collect_store_findings("runs", run_store.inspect_corrupt_files(), &mut findings)?;
    collect_store_findings("tasks", task_store.inspect_corrupt_files(), &mut findings)?;
    collect_review_decisions_findings(canonical, &mut findings)?;
    collect_sleep_report_findings(canonical, &mut findings)?;
    Ok(findings)
}

fn finalize_json_stores_check(findings: Vec<DoctorFinding>) -> DoctorCheck {
    let count = findings.len();
    if count == 0 {
        return DoctorCheck {
            id: "journals/json-stores".to_owned(),
            category: CheckCategory::Journals,
            depends_on: Vec::new(),
            status: CheckStatus::Pass,
            summary: "JSON stores (runs/, tasks/, review-decisions.jsonl, sleep/) healthy"
                .to_owned(),
            fix_safety: FixSafety::Manual,
            issue_count: 0,
            safe_fix_count: 0,
            unsafe_fix_count: 0,
            manual_issue_count: 0,
            skip_reason: None,
            findings,
        };
    }
    let unsafe_fix_count = findings
        .iter()
        .filter(|f| f.fix_safety == FixSafety::Unsafe)
        .count();
    let fix_safety = if unsafe_fix_count > 0 {
        FixSafety::Unsafe
    } else {
        FixSafety::Manual
    };
    DoctorCheck {
        id: "journals/json-stores".to_owned(),
        category: CheckCategory::Journals,
        depends_on: Vec::new(),
        status: CheckStatus::Error,
        summary: format!(
            "{count} corrupt or unreconciled engine store issue(s) found (quarantine corrupt JSON/JSONL with --fix --unsafe-fixes)"
        ),
        fix_safety,
        issue_count: count,
        safe_fix_count: 0,
        unsafe_fix_count,
        manual_issue_count: count.saturating_sub(unsafe_fix_count),
        skip_reason: None,
        findings,
    }
}

fn apply_quarantine(
    canonical: &Path,
    run_store: &RunReceiptStore,
    task_store: &FileTaskStore,
    host_fixes_applied: &mut Vec<String>,
) -> Result<(), String> {
    for q in run_store
        .quarantine_corrupt_files()
        .map_err(|e| e.to_string())?
    {
        host_fixes_applied.push(format!(
            "quarantined corrupt runs/{} -> .2brain/engine/{}",
            q.file_name, q.quarantine_rel
        ));
    }
    for q in task_store
        .quarantine_corrupt_files()
        .map_err(|e| e.to_string())?
    {
        host_fixes_applied.push(format!(
            "quarantined corrupt tasks/{} -> .2brain/engine/{}",
            q.file_name, q.quarantine_rel
        ));
    }
    if let Some(msg) = quarantine_review_decisions_if_corrupt(canonical)? {
        host_fixes_applied.push(msg);
    }
    Ok(())
}

fn open_dir_chain_ro(canonical: &Path, segs: &[&str]) -> Result<Option<OwnedFd>, String> {
    let mut cur = openat(
        rustix::fs::CWD,
        canonical,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open workspace root '{}': {e}", canonical.display()))?;
    for &seg in segs {
        match openat(
            cur.as_fd(),
            seg,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => cur = fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                return Err(format!("refusing symlink or non-directory '{seg}'"));
            }
            Err(e) => return Err(format!("open directory '{seg}': {e}")),
        }
    }
    Ok(Some(cur))
}

fn acquire_engine_write_lock(engine_fd: &OwnedFd) -> Result<File, String> {
    let fd = openat(
        engine_fd.as_fd(),
        "write.lock",
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| format!("open write.lock: {e}"))?;
    let file = File::from(fd);
    file.lock().map_err(|e| format!("lock write.lock: {e}"))?;
    let locked_st = fstat(&file).map_err(|e| format!("fstat write.lock: {e}"))?;
    let path_st = statat(engine_fd.as_fd(), "write.lock", AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| format!("stat write.lock after lock: {e}"))?;
    if locked_st.st_dev != path_st.st_dev || locked_st.st_ino != path_st.st_ino {
        return Err("write.lock inode changed during lock acquisition".to_owned());
    }
    Ok(file)
}

fn read_regular_bytes_nofollow(
    dir: &OwnedFd,
    name: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    let fd = match openat(
        dir.as_fd(),
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(format!("refusing symlink '{name}'")),
        Err(e) => return Err(format!("open '{name}': {e}")),
    };
    let st = fstat(&fd).map_err(|e| format!("fstat '{name}': {e}"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(format!("refusing non-regular file '{name}'"));
    }
    let mut buf = Vec::new();
    let mut file = File::from(fd);
    std::io::Read::by_ref(&mut file)
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read '{name}': {e}"))?;
    if (buf.len() as u64) > max_bytes {
        return Err(format!("'{name}' exceeds {max_bytes}-byte limit"));
    }
    Ok(Some(buf))
}

fn partition_review_decisions(bytes: &[u8]) -> (Vec<String>, Vec<(usize, String)>) {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return (Vec::new(), vec![(1, "invalid UTF-8".to_owned())]);
    };
    let mut valid_lines = Vec::new();
    let mut bad_lines = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<tb_app::ReviewDecision>(trimmed) {
            Ok(_) => valid_lines.push(trimmed.to_owned()),
            Err(err) => bad_lines.push((idx + 1, err.to_string())),
        }
    }
    (valid_lines, bad_lines)
}

fn ensure_dir_0700(parent: &OwnedFd, name: &str) -> Result<OwnedFd, String> {
    match mkdirat(parent.as_fd(), name, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(format!("mkdir '{name}': {e}")),
    }
    openat(
        parent.as_fd(),
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open directory '{name}': {e}"))
}

fn write_exclusive_file_synced(dir: &OwnedFd, name: &str, data: &[u8]) -> Result<(), String> {
    let fd = openat(
        dir.as_fd(),
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| format!("create '{name}': {e}"))?;
    let mut file = File::from(fd);
    if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
        let _ = unlinkat(dir.as_fd(), name, AtFlags::empty());
        return Err(format!("write '{name}': {e}"));
    }
    Ok(())
}

fn write_atomic_replace_synced(dir: &OwnedFd, target: &str, data: &[u8]) -> Result<(), String> {
    let seq = QUARANTINE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = format!(".{target}.tmp.{}.{seq}", std::process::id());
    write_exclusive_file_synced(dir, &tmp, data)?;
    if let Err(e) = renameat(dir.as_fd(), &tmp, dir.as_fd(), target) {
        let _ = unlinkat(dir.as_fd(), &tmp, AtFlags::empty());
        return Err(format!("rename '{tmp}' -> '{target}': {e}"));
    }
    fsync(dir.as_fd()).map_err(|e| format!("fsync dir for '{target}': {e}"))
}

fn quarantine_review_decisions_if_corrupt(canonical: &Path) -> Result<Option<String>, String> {
    let Some(engine_fd) = open_dir_chain_ro(canonical, &[".2brain", "engine"])? else {
        return Ok(None);
    };
    let _write_lock = acquire_engine_write_lock(&engine_fd)?;
    let Some(raw) = read_regular_bytes_nofollow(
        &engine_fd,
        "review-decisions.jsonl",
        MAX_REVIEW_DECISIONS_BYTES,
    )?
    else {
        return Ok(None);
    };
    let (valid_lines, bad_lines) = partition_review_decisions(&raw);
    if bad_lines.is_empty() {
        return Ok(None);
    }
    let q_root = ensure_dir_0700(&engine_fd, "quarantine")?;
    let q_dir = ensure_dir_0700(&q_root, "review-decisions")?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let seq = QUARANTINE_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup_name = format!("review-decisions-{ts}-{}-{seq}.jsonl", std::process::id());
    write_exclusive_file_synced(&q_dir, &backup_name, &raw)?;
    fsync(q_dir.as_fd()).map_err(|e| format!("fsync quarantine/review-decisions: {e}"))?;

    let mut clean = valid_lines.join("\n");
    if !clean.is_empty() {
        clean.push('\n');
    }
    write_atomic_replace_synced(&engine_fd, "review-decisions.jsonl", clean.as_bytes())?;
    Ok(Some(format!(
        "quarantined {} corrupt line(s) from review-decisions.jsonl -> .2brain/engine/quarantine/review-decisions/{backup_name} (preserved {} valid line(s))",
        bad_lines.len(),
        valid_lines.len()
    )))
}

fn collect_review_decisions_findings(
    canonical: &Path,
    findings: &mut Vec<DoctorFinding>,
) -> Result<(), String> {
    let Some(engine_fd) = open_dir_chain_ro(canonical, &[".2brain", "engine"])? else {
        return Ok(());
    };
    let Some(raw) = read_regular_bytes_nofollow(
        &engine_fd,
        "review-decisions.jsonl",
        MAX_REVIEW_DECISIONS_BYTES,
    )?
    else {
        return Ok(());
    };
    let (_, bad_lines) = partition_review_decisions(&raw);
    for (line_no, reason) in bad_lines {
        findings.push(DoctorFinding {
            check_id: "journals/json-stores".to_owned(),
            category: CheckCategory::Journals,
            severity: CheckStatus::Error,
            locator: None,
            line: Some(line_no),
            cause: "corrupt-review-decisions-jsonl".to_owned(),
            message: format!(
                "corrupt JSONL entry in .2brain/engine/review-decisions.jsonl line {line_no}: {reason}"
            ),
            fix_safety: FixSafety::Unsafe,
            suggestions: vec![
                "run `2brain doctor --fix --unsafe-fixes` to quarantine corrupt review-decisions.jsonl lines while preserving valid entries".to_owned(),
            ],
            fix_command: Some("2brain doctor --fix --unsafe-fixes".to_owned()),
        });
    }
    Ok(())
}

fn inspect_sleep_cycle_dir(sleep_fd: &OwnedFd, cycle_id: &str) -> Option<DoctorFinding> {
    let cycle_fd = match openat(
        sleep_fd.as_fd(),
        cycle_id,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOTDIR) => return None,
        Err(e) => {
            return Some(make_sleep_finding(
                "corrupt-sleep-report",
                format!("unreadable sleep cycle directory '{cycle_id}': {e}"),
            ));
        }
    };
    let raw = match read_regular_bytes_nofollow(&cycle_fd, "report.json", MAX_SLEEP_REPORT_BYTES) {
        Ok(Some(b)) => b,
        Ok(None) => {
            return Some(make_sleep_finding(
                "sleep-report-drift",
                format!(
                    "sleep cycle '{cycle_id}' is missing report.json (possible crash before finalization)"
                ),
            ));
        }
        Err(err) => {
            return Some(make_sleep_finding(
                "corrupt-sleep-report",
                format!("sleep cycle '{cycle_id}' report.json unreadable: {err}"),
            ));
        }
    };
    match serde_json::from_slice::<serde_json::Value>(&raw) {
        Ok(val) if val.get("status").and_then(serde_json::Value::as_str) == Some("in_progress") => {
            Some(make_sleep_finding(
                "sleep-report-drift",
                format!(
                    "sleep cycle '{cycle_id}' is stuck in status=in_progress (check `git log` / `2brain sleep status` to verify or roll back)"
                ),
            ))
        }
        Ok(_) => None,
        Err(err) => Some(make_sleep_finding(
            "corrupt-sleep-report",
            format!("corrupt JSON in .2brain/engine/sleep/{cycle_id}/report.json: {err}"),
        )),
    }
}

fn collect_sleep_report_findings(
    canonical: &Path,
    findings: &mut Vec<DoctorFinding>,
) -> Result<(), String> {
    let Some(sleep_fd) = open_dir_chain_ro(canonical, &[".2brain", "engine", "sleep"])? else {
        return Ok(());
    };
    let dir = Dir::read_from(&sleep_fd).map_err(|e| format!("read sleep/ dir: {e}"))?;
    let mut cycle_names = Vec::new();
    for entry in dir {
        let entry = entry.map_err(|e| format!("iterate sleep/ dir: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !matches!(name.as_str(), "." | "..") && !name.starts_with('.') {
            cycle_names.push(name);
        }
    }
    cycle_names.sort();
    findings.extend(
        cycle_names
            .iter()
            .filter_map(|cycle_id| inspect_sleep_cycle_dir(&sleep_fd, cycle_id)),
    );
    Ok(())
}

fn make_sleep_finding(cause: &str, message: String) -> DoctorFinding {
    DoctorFinding {
        check_id: "journals/json-stores".to_owned(),
        category: CheckCategory::Journals,
        severity: CheckStatus::Error,
        locator: None,
        line: None,
        cause: cause.to_owned(),
        message,
        fix_safety: FixSafety::Manual,
        suggestions: vec![
            "inspect `2brain sleep status` and `git log` before rolling back or removing incomplete sleep cycle metadata".to_owned(),
        ],
        fix_command: None,
    }
}

fn collect_store_findings(
    store_name: &str,
    res: Result<Vec<(String, String)>, tb_app::AppError>,
    findings: &mut Vec<DoctorFinding>,
) -> Result<(), String> {
    let corrupt = res.map_err(|e| format!("{store_name}/ inspection failed: {e}"))?;
    for (file_name, reason) in corrupt {
        findings.push(DoctorFinding {
            check_id: "journals/json-stores".to_owned(),
            category: CheckCategory::Journals,
            severity: CheckStatus::Error,
            locator: None,
            line: None,
            cause: format!("corrupt-{store_name}-json"),
            message: format!("corrupt JSON in .2brain/engine/{store_name}/{file_name}: {reason}"),
            fix_safety: FixSafety::Unsafe,
            suggestions: vec![
                "run `2brain doctor --fix --unsafe-fixes` to move corrupt files to .2brain/engine/quarantine/".to_owned(),
            ],
            fix_command: Some("2brain doctor --fix --unsafe-fixes".to_owned()),
        });
    }
    Ok(())
}

fn make_skipped_check() -> DoctorCheck {
    DoctorCheck {
        id: "journals/json-stores".to_owned(),
        category: CheckCategory::Journals,
        depends_on: Vec::new(),
        status: CheckStatus::Skip,
        summary: "Skipped under --repo isolation (workspace-global engine stores)".to_owned(),
        fix_safety: FixSafety::Manual,
        issue_count: 0,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: 0,
        skip_reason: Some("workspace-global engine stores skipped under --repo".to_owned()),
        findings: Vec::new(),
    }
}

fn make_io_error_check(msg: String) -> DoctorCheck {
    DoctorCheck {
        id: "journals/json-stores".to_owned(),
        category: CheckCategory::Journals,
        depends_on: Vec::new(),
        status: CheckStatus::Error,
        summary: msg.clone(),
        fix_safety: FixSafety::Manual,
        issue_count: 1,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: 1,
        skip_reason: None,
        findings: vec![DoctorFinding {
            check_id: "journals/json-stores".to_owned(),
            category: CheckCategory::Journals,
            severity: CheckStatus::Error,
            locator: None,
            line: None,
            cause: "json-stores-io-error".to_owned(),
            message: msg,
            fix_safety: FixSafety::Manual,
            suggestions: Vec::new(),
            fix_command: None,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave52c_doctor_quarantines_corrupt_runs_and_tasks_only_with_unsafe_fixes() {
        let tmp = tempfile::tempdir().unwrap();
        let runs_dir = tmp.path().join(".2brain/engine/runs");
        let tasks_dir = tmp.path().join(".2brain/engine/tasks");
        std::fs::create_dir_all(&runs_dir).unwrap();
        std::fs::create_dir_all(&tasks_dir).unwrap();
        std::fs::write(
            runs_dir.join("1700000000000-0123456789abcdef.json"),
            "{broken",
        )
        .unwrap();
        std::fs::write(tasks_dir.join("t-corrupt.json"), "{not-valid-task").unwrap();

        let mut fixes = Vec::new();
        let scoped = check_json_stores(
            tmp.path(),
            QuarantineCheckOpts {
                fix: true,
                unsafe_fixes: true,
                dry_run: false,
                repo_filter: Some("public"),
            },
            &mut fixes,
        );
        assert_eq!((scoped.status, fixes.len()), (CheckStatus::Skip, 0));

        let ro = check_json_stores(
            tmp.path(),
            QuarantineCheckOpts {
                fix: true,
                unsafe_fixes: false,
                dry_run: false,
                repo_filter: None,
            },
            &mut fixes,
        );
        assert_eq!(
            (ro.status, ro.issue_count, ro.unsafe_fix_count, fixes.len()),
            (CheckStatus::Error, 2, 2, 0)
        );

        let after = check_json_stores(
            tmp.path(),
            QuarantineCheckOpts {
                fix: true,
                unsafe_fixes: true,
                dry_run: false,
                repo_filter: None,
            },
            &mut fixes,
        );
        assert_eq!(
            (
                after.status,
                after.issue_count,
                fixes.len(),
                runs_dir
                    .join("1700000000000-0123456789abcdef.json")
                    .exists(),
                tasks_dir.join("t-corrupt.json").exists(),
                tmp.path().join(".2brain/engine/quarantine/runs").is_dir(),
                tmp.path().join(".2brain/engine/quarantine/tasks").is_dir(),
            ),
            (CheckStatus::Pass, 0, 2, false, false, true, true)
        );
    }

    fn sample_review_decision_line() -> String {
        serde_json::to_string(&tb_app::ReviewDecision {
            id: "q1".to_owned(),
            target_kind: "gap".to_owned(),
            decision: "dismiss".to_owned(),
            rationale: "intentional separation".to_owned(),
            decided_at: "2026-12-30".to_owned(),
            principal: None,
            evidence_fingerprint: None,
            wording_revision: None,
        })
        .unwrap()
    }

    #[test]
    fn wave53_doctor_quarantines_corrupt_review_decisions_preserving_valid_and_flags_sleep_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let eng = tmp.path().join(".2brain/engine");
        let sleep_dir = eng.join("sleep/sleep-vault-1700000000000-1");
        std::fs::create_dir_all(&sleep_dir).unwrap();
        let valid_rec = sample_review_decision_line();
        std::fs::write(
            eng.join("review-decisions.jsonl"),
            format!("{valid_rec}\n{{broken-json\n"),
        )
        .unwrap();
        std::fs::write(
            sleep_dir.join("report.json"),
            r#"{"cycle_id":"sleep-vault-1700000000000-1","status":"in_progress"}"#,
        )
        .unwrap();

        let mut fixes = Vec::new();
        let before = check_json_stores(
            tmp.path(),
            QuarantineCheckOpts {
                fix: false,
                unsafe_fixes: false,
                dry_run: false,
                repo_filter: None,
            },
            &mut fixes,
        );
        assert_eq!((before.status, before.issue_count), (CheckStatus::Error, 2));
        assert!(
            before
                .findings
                .iter()
                .any(|f| f.cause == "corrupt-review-decisions-jsonl")
        );
        assert!(
            before
                .findings
                .iter()
                .any(|f| f.cause == "sleep-report-drift")
        );

        let after = check_json_stores(
            tmp.path(),
            QuarantineCheckOpts {
                fix: true,
                unsafe_fixes: true,
                dry_run: false,
                repo_filter: None,
            },
            &mut fixes,
        );
        assert_eq!((fixes.len(), after.issue_count), (1, 1));
        let rewritten = std::fs::read_to_string(eng.join("review-decisions.jsonl")).unwrap();
        assert_eq!(rewritten.lines().count(), 1);
        assert!(rewritten.contains("\"id\":\"q1\""));
        assert!(eng.join("quarantine/review-decisions").is_dir());
        assert!(
            !eng.join("review-decisions").exists(),
            "must not create stray .2brain/engine/review-decisions/ directory"
        );
    }
}
