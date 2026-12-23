//! Host-level `2brain doctor` check and explicit `--fix --unsafe-fixes` quarantine recovery for
//! corrupt regular `.json` files in `.2brain/engine/runs/` and `.2brain/engine/tasks/` (`Slice F`).

use std::path::Path;

use tb_cognition::{CheckCategory, CheckStatus, DoctorCheck, DoctorFinding, FixSafety};
use tb_journal::{FileTaskStore, RunReceiptStore};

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

/// Inspect `.2brain/engine/runs/` and `.2brain/engine/tasks/` read-only, or quarantine corrupt
/// regular `.json` files into sibling `.2brain/engine/quarantine/{runs,tasks}/` when the operator
/// explicitly passes `--fix --unsafe-fixes` (without `--dry-run`).
///
/// Under Rule #18 `--repo` isolation, skips workspace-global engine stores without inspecting
/// or mutating global `runs/` / `tasks/`.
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
        && let Err(err) = apply_quarantine(&run_store, &task_store, host_fixes_applied)
    {
        return make_io_error_check(err);
    }

    let mut findings = Vec::new();
    if let Err(err) =
        collect_store_findings("runs", run_store.inspect_corrupt_files(), &mut findings)
    {
        return make_io_error_check(err);
    }
    if let Err(err) =
        collect_store_findings("tasks", task_store.inspect_corrupt_files(), &mut findings)
    {
        return make_io_error_check(err);
    }

    let count = findings.len();
    if count == 0 {
        return DoctorCheck {
            id: "journals/json-stores".to_owned(),
            category: CheckCategory::Journals,
            depends_on: Vec::new(),
            status: CheckStatus::Pass,
            summary: "JSON stores (runs/ and tasks/) healthy".to_owned(),
            fix_safety: FixSafety::Manual,
            issue_count: 0,
            safe_fix_count: 0,
            unsafe_fix_count: 0,
            manual_issue_count: 0,
            skip_reason: None,
            findings,
        };
    }

    DoctorCheck {
        id: "journals/json-stores".to_owned(),
        category: CheckCategory::Journals,
        depends_on: Vec::new(),
        status: CheckStatus::Error,
        summary: format!(
            "{count} corrupt JSON file(s) found in runs/ or tasks/ (quarantine with --fix --unsafe-fixes)"
        ),
        fix_safety: FixSafety::Unsafe,
        issue_count: count,
        safe_fix_count: 0,
        unsafe_fix_count: count,
        manual_issue_count: 0,
        skip_reason: None,
        findings,
    }
}

fn apply_quarantine(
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
    Ok(())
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
        assert_eq!(
            (scoped.status, fixes.len()),
            (CheckStatus::Skip, 0),
            "--repo isolation must skip workspace-global JSON stores"
        );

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
}
