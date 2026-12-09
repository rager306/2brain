//! Read-only `journals/sleep-tombstones` doctor check (`ADR-0015` / `spec/04` C4).

use tb_app::{SleepTombstoneStorePort, filter_matches};
use tb_cognition::{CheckCategory, CheckStatus, DoctorCheck, DoctorFinding, FixSafety};

fn check_one_member(
    repo: &str,
    member_root: &std::path::Path,
    redacted: bool,
) -> Result<usize, Box<DoctorFinding>> {
    let ts_store = tb_journal::FileSleepTombstoneStore::for_member(member_root);
    match ts_store.load_tombstones() {
        Ok(records) => Ok(records.len()),
        Err(err) => {
            let message = if redacted {
                format!("sleep-tombstones.jsonl failed CRC/integrity validation for '{repo}'")
            } else {
                format!("member '{repo}' sleep-tombstones.jsonl invalid: {err}")
            };
            Err(Box::new(DoctorFinding {
                check_id: "journals/sleep-tombstones".to_owned(),
                category: CheckCategory::Journals,
                severity: CheckStatus::Error,
                locator: None,
                line: None,
                cause: "corrupt-sleep-tombstones".to_owned(),
                message,
                fix_safety: FixSafety::Manual,
                suggestions: vec![
                    "Inspect or repair .2brain/engine/sleep-tombstones.jsonl (CRC-32 mismatch or symlink)".to_owned(),
                ],
                fix_command: None,
            }))
        }
    }
}

/// Append `journals/sleep-tombstones` to `host_checks` when selected by `only` filters.
pub(crate) fn maybe_push_sleep_tombstones_check(
    host_checks: &mut Vec<DoctorCheck>,
    store: &tb_fs_git::FsWorkspaceStore,
    snap: &tb_app::VaultSnapshot,
    (only, repo_filter): (&[String], Option<&str>),
) {
    if !filter_matches(only, "journals/sleep-tombstones", CheckCategory::Journals) {
        return;
    }
    let mut findings = Vec::new();
    let mut checked = 0usize;
    let mut total_records = 0usize;
    for repo in snap.members.keys() {
        if repo_filter.is_some_and(|allowed| repo.as_str() != allowed) {
            continue;
        }
        let Some(member_root) = store.member_root(repo) else {
            continue;
        };
        checked += 1;
        match check_one_member(repo, &member_root, repo_filter.is_some()) {
            Ok(n) => total_records += n,
            Err(finding) => findings.push(*finding),
        }
    }
    let issue_count = findings.len();
    let status = if issue_count > 0 {
        CheckStatus::Error
    } else {
        CheckStatus::Pass
    };
    let summary = if issue_count == 0 {
        format!(
            "sleep-tombstones.jsonl valid across {checked} member(s) ({total_records} record(s))"
        )
    } else {
        format!("sleep-tombstones.jsonl failed validation on {issue_count} member(s)")
    };
    host_checks.push(DoctorCheck {
        id: "journals/sleep-tombstones".to_owned(),
        category: CheckCategory::Journals,
        depends_on: Vec::new(),
        status,
        summary,
        fix_safety: FixSafety::Manual,
        issue_count,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: issue_count,
        skip_reason: None,
        findings,
    });
}

/// Reload snapshot and recompute honest post-fix doctor report after `2brain doctor --fix`.
pub(crate) fn refresh_after_doctor_fix<F>(
    (canonical, args): (&std::path::Path, &crate::doctor::DoctorCliArgs),
    opts: &tb_app::DoctorOptions,
    output: &mut tb_app::DoctorRunOutput,
    run_host: F,
) where
    F: Fn(&std::path::Path, &crate::doctor::DoctorCliArgs, &mut Vec<String>) -> Vec<DoctorCheck>,
{
    let Ok((fresh_store, fresh_snap)) = tb_fs_git::load_snapshot(canonical) else {
        return;
    };
    let mut noop = Vec::new();
    let dry_args = crate::doctor::DoctorCliArgs {
        fix: false,
        dry_run: true,
        ..args.clone()
    };
    let mut post_host = run_host(canonical, &dry_args, &mut noop);
    maybe_push_sleep_tombstones_check(
        &mut post_host,
        &fresh_store,
        &fresh_snap,
        (&args.only, args.repo.as_deref()),
    );
    if let Ok(fresh_out) = tb_app::run_workspace_doctor(&fresh_store, &fresh_snap, opts, post_host)
    {
        *output = fresh_out;
    }
}
