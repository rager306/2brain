//! CLI `2brain doctor`: host-level checks (daemon socket, legacy drift, outcome registry,
//! audit hash-chain) + workspace DAG checks + SpeculativeOverlay-verified `--fix` / `--unsafe-fixes`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustix::fs::{
    AtFlags, FileType, FlockOperation, Mode, OFlags, fchmod, flock, openat, statat, unlinkat,
};
use rustix::io::Errno;
use serde::Serialize;
use tb_app::{
    AppDispatcher, DoctorApplyResult, DoctorFixPlan, DoctorOptions, TaskStorePort,
    apply_doctor_fix_plan, build_doctor_fix_plan, filter_governance_tasks, filter_matches,
    run_workspace_doctor, validate_only_filters,
};
use tb_cognition::{
    CheckCategory, CheckStatus, DoctorCheck, DoctorFinding, DoctorReport, FixSafety,
    evaluate_stale_worktrees_check, parse_git_worktree_porcelain_z,
};
use tb_ipc::{DaemonLock, IpcClient, IpcError};

#[derive(Clone, Debug)]
pub struct DoctorCliArgs {
    pub path: PathBuf,
    pub repo: Option<String>,
    pub only: Vec<String>,
    pub fix: bool,
    pub unsafe_fixes: bool,
    pub dry_run: bool,
    pub strict: bool,
    pub limit: usize,
    pub audit_log: Option<PathBuf>,
    pub json: bool,
}

#[derive(Serialize)]
struct CliDoctorJson<'a> {
    #[serde(flatten)]
    report: &'a DoctorReport,
    elapsed_ms: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    host_fixes_applied: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix_plan: Option<&'a DoctorFixPlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    apply_result: Option<&'a DoctorApplyResult>,
}

/// Run `2brain doctor` and return the POSIX exit code (`0` healthy, `1` actionable issues, `2` fault).
pub fn run_doctor(args: &DoctorCliArgs) -> i32 {
    let started = Instant::now();

    if args.unsafe_fixes && !args.fix {
        eprintln!("error: --unsafe-fixes requires --fix");
        return 2;
    }
    if let Err(err) = validate_only_filters(&args.only, true) {
        eprintln!("error: {err}");
        return 2;
    }

    let canonical = match fs::canonicalize(&args.path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error resolving workspace '{}': {err}", args.path.display());
            return 2;
        }
    };
    if !canonical.is_dir() {
        eprintln!(
            "error: workspace path '{}' is not a directory",
            canonical.display()
        );
        return 2;
    }

    let mut host_fixes_applied: Vec<String> = Vec::new();
    let mut host_checks = run_host_checks(&canonical, args, &mut host_fixes_applied);

    let (store, snap) = match tb_fs_git::load_snapshot(&canonical) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", canonical.display());
            return 2;
        }
    };
    crate::doctor_tombstones::maybe_push_sleep_tombstones_check(
        &mut host_checks,
        &store,
        &snap,
        (&args.only, args.repo.as_deref()),
    );

    let (governance_tasks, governance_task_error) =
        load_governance_tasks(&canonical, args.repo.as_deref());
    let opts = DoctorOptions {
        repo_filter: args.repo.clone(),
        only: args.only.clone(),
        strict: args.strict,
        limit: args.limit.clamp(1, 500),
        include_git_renames: true,
        governance_tasks,
        governance_task_error,
        governance_tasks_unavailable: false,
    };

    let mut output = match run_workspace_doctor(&store, &snap, &opts, host_checks) {
        Ok(out) => out,
        Err(err) => {
            eprintln!("error running doctor: {err}");
            return 2;
        }
    };

    let (mut fix_plan, mut apply_result) = (None, None);

    if args.fix || args.dry_run {
        let plan = build_doctor_fix_plan(&snap, &output, args.repo.as_deref(), args.unsafe_fixes);
        if args.fix {
            match apply_doctor_fix_plan(&store, &snap, &plan, args.dry_run) {
                Ok(res) => {
                    if res.applied {
                        let mut dry = args.clone();
                        (dry.fix, dry.dry_run) = (false, true);
                        crate::doctor_tombstones::refresh_after_doctor_fix(
                            (&canonical, &args.only, args.repo.as_deref()),
                            &opts,
                            &mut output,
                            |root| run_host_checks(root, &dry, &mut Vec::new()),
                        );
                    }
                    apply_result = Some(res);
                }
                Err(err) => {
                    eprintln!("error applying doctor fix plan: {err}");
                    return 2;
                }
            }
        }
        fix_plan = Some(plan);
    }

    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if args.json {
        let payload = CliDoctorJson {
            report: &output.report,
            elapsed_ms,
            host_fixes_applied,
            fix_plan: fix_plan.as_ref(),
            apply_result: apply_result.as_ref(),
        };
        let rendered = serde_json::to_string_pretty(&payload).expect("json serialization");
        println!("{rendered}");
    } else {
        render_human_report(
            &canonical,
            &output.report,
            elapsed_ms,
            &host_fixes_applied,
            fix_plan.as_ref(),
            apply_result.as_ref(),
        );
    }

    if let Some(ref plan) = fix_plan
        && args.fix
        && !args.dry_run
        && !plan.monotonic
    {
        return 1;
    }

    output.report.summary.exit_code
}

fn load_governance_tasks(
    canonical: &Path,
    repo_filter: Option<&str>,
) -> (Vec<tb_cognition::GovernanceTaskItem>, Option<String>) {
    let store = tb_journal::FileTaskStore::for_workspace(canonical);
    match store.list_tasks() {
        Ok(tasks) => (filter_governance_tasks(&tasks, repo_filter), None),
        Err(err) => (Vec::new(), Some(err.to_string())),
    }
}

fn run_host_checks(
    canonical: &Path,
    args: &DoctorCliArgs,
    host_fixes_applied: &mut Vec<String>,
) -> Vec<DoctorCheck> {
    let mut host_checks = Vec::new();
    if filter_matches(&args.only, "env/daemon-socket", CheckCategory::Env) {
        host_checks.push(check_daemon_socket(
            canonical,
            args.fix,
            args.dry_run,
            host_fixes_applied,
        ));
    }
    if filter_matches(&args.only, "env/legacy-drift", CheckCategory::Env) {
        host_checks.push(check_legacy_drift(canonical));
    }
    if filter_matches(&args.only, "env/stale-worktrees", CheckCategory::Env) {
        host_checks.push(check_stale_worktrees(canonical, args.limit.clamp(1, 500)));
    }
    if filter_matches(
        &args.only,
        "journals/outcome-registry",
        CheckCategory::Journals,
    ) {
        host_checks.push(check_outcome_registry(
            canonical,
            args.fix,
            args.dry_run,
            host_fixes_applied,
        ));
    }
    if filter_matches(&args.only, "journals/audit-log", CheckCategory::Journals) {
        host_checks.push(check_audit_log(canonical, args.audit_log.as_deref()));
    }
    if filter_matches(&args.only, "journals/json-stores", CheckCategory::Journals) {
        host_checks.push(crate::doctor_quarantine::check_json_stores(
            canonical,
            crate::doctor_quarantine::QuarantineCheckOpts {
                fix: args.fix,
                unsafe_fixes: args.unsafe_fixes,
                dry_run: args.dry_run,
                repo_filter: args.repo.as_deref(),
            },
            host_fixes_applied,
        ));
    }
    host_checks
}

fn make_error_check(id: &str, cat: CheckCategory, cause: &str, msg: String) -> DoctorCheck {
    DoctorCheck {
        id: id.to_owned(),
        category: cat,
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
            check_id: id.to_owned(),
            category: cat,
            severity: CheckStatus::Error,
            locator: None,
            line: None,
            cause: cause.to_owned(),
            message: msg,
            fix_safety: FixSafety::Manual,
            suggestions: Vec::new(),
            fix_command: None,
        }],
    }
}

/// Probe whether `lock_path` is held by a live daemon strictly READ-ONLY without creating files.
/// Returns `Ok(true)` if locked by another process, `Ok(false)` if unlocked or absent.
fn is_daemon_lock_held_readonly(
    dir_fd: &rustix::fd::OwnedFd,
    lock_name: &str,
) -> Result<bool, String> {
    match openat(
        dir_fd,
        lock_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => match flock(&fd, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                // Immediately release on drop; no live process held the lock.
                Ok(false)
            }
            Err(Errno::WOULDBLOCK) => Ok(true),
            Err(err) => Err(format!("flock probe failed: {err}")),
        },
        Err(Errno::NOENT) => Ok(false),
        Err(Errno::LOOP) => Err(format!("refusing symlink lock '{lock_name}'")),
        Err(err) => Err(format!("open lock '{lock_name}' failed: {err}")),
    }
}

fn check_daemon_socket(
    canonical: &Path,
    fix: bool,
    dry_run: bool,
    host_fixes_applied: &mut Vec<String>,
) -> DoctorCheck {
    let sock_path = tb_ipc::socket_path_for(canonical);
    let lock_path = sock_path.with_extension("lock");
    let Some(run_dir) = sock_path.parent() else {
        return make_error_check(
            "env/daemon-socket",
            CheckCategory::Env,
            "invalid-run-dir",
            format!("invalid daemon socket path '{}'", sock_path.display()),
        );
    };
    let Some(sock_name) = sock_path.file_name().and_then(|s| s.to_str()) else {
        return make_error_check(
            "env/daemon-socket",
            CheckCategory::Env,
            "invalid-socket-name",
            format!("invalid daemon socket filename '{}'", sock_path.display()),
        );
    };
    let Some(lock_name) = lock_path.file_name().and_then(|s| s.to_str()) else {
        return make_error_check(
            "env/daemon-socket",
            CheckCategory::Env,
            "invalid-lock-name",
            format!("invalid daemon lock filename '{}'", lock_path.display()),
        );
    };

    // B7 / Rule #8: open run_dir strictly with O_DIRECTORY | O_NOFOLLOW; abort immediately on symlink.
    let dir_fd = match openat(
        rustix::fs::CWD,
        run_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => {
            return DoctorCheck {
                id: "env/daemon-socket".to_owned(),
                category: CheckCategory::Env,
                depends_on: Vec::new(),
                status: CheckStatus::Pass,
                summary: "no active daemon socket (in-process mode)".to_owned(),
                fix_safety: FixSafety::Manual,
                issue_count: 0,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 0,
                skip_reason: None,
                findings: Vec::new(),
            };
        }
        Err(Errno::LOOP | Errno::NOTDIR) => {
            return make_error_check(
                "env/daemon-socket",
                CheckCategory::Env,
                "symlink-run-dir",
                format!(
                    "daemon run dir '{}' is a symlink or non-directory (refusing further probes)",
                    run_dir.display()
                ),
            );
        }
        Err(err) => {
            return make_error_check(
                "env/daemon-socket",
                CheckCategory::Env,
                "run-dir-open-error",
                format!("cannot open daemon run dir '{}': {err}", run_dir.display()),
            );
        }
    };

    // Check symlink refusal on socket & lock via dirfd-relative `statat(..., SYMLINK_NOFOLLOW)`.
    for (label, name, full) in [
        ("socket", sock_name, &sock_path),
        ("lock", lock_name, &lock_path),
    ] {
        if let Ok(st) = statat(&dir_fd, name, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
        {
            return make_error_check(
                "env/daemon-socket",
                CheckCategory::Env,
                "symlink-daemon-file",
                format!(
                    "daemon {label} path '{}' is a symlink (refusing further probes)",
                    full.display()
                ),
            );
        }
    }

    let mut findings = Vec::new();
    let mut errors = 0usize;
    let mut warns = 0usize;
    let mut safe_fix_count = 0usize;
    let mut manual_issue_count = 0usize;

    // Check & optionally fix run_dir permissions strictly via descriptor-based `fchmod` (0 TOCTOU).
    if let Ok(st) = rustix::fs::fstat(&dir_fd) {
        let mode = st.st_mode & 0o777;
        if (mode & 0o077) != 0 {
            if fix && !dry_run && fchmod(&dir_fd, Mode::from_raw_mode(0o700)).is_ok() {
                host_fixes_applied.push(format!("fchmod 0700 {}", run_dir.display()));
            } else {
                warns += 1;
                safe_fix_count += 1;
                findings.push(DoctorFinding {
                    check_id: "env/daemon-socket".to_owned(),
                    category: CheckCategory::Env,
                    severity: CheckStatus::Warn,
                    locator: None,
                    line: None,
                    cause: "permissive-run-dir".to_owned(),
                    message: format!(
                        "daemon run dir '{}' has mode {:04o} (expected 0700)",
                        run_dir.display(),
                        mode
                    ),
                    fix_safety: FixSafety::Safe,
                    suggestions: vec![format!("chmod 0700 {}", run_dir.display())],
                    fix_command: Some("2brain doctor --fix".to_owned()),
                });
            }
        }
    }

    let mut daemon_state = "no active daemon socket (in-process mode)".to_owned();
    if let Ok(st) = statat(&dir_fd, sock_name, AtFlags::SYMLINK_NOFOLLOW) {
        let ftype = FileType::from_raw_mode(st.st_mode);
        if ftype != FileType::Socket {
            errors += 1;
            manual_issue_count += 1;
            daemon_state = format!("non-socket file at {}", sock_path.display());
            findings.push(DoctorFinding {
                check_id: "env/daemon-socket".to_owned(),
                category: CheckCategory::Env,
                severity: CheckStatus::Error,
                locator: None,
                line: None,
                cause: "unexpected-socket-file-type".to_owned(),
                message: format!(
                    "expected Unix socket at '{}' but found non-socket entry",
                    sock_path.display()
                ),
                fix_safety: FixSafety::Manual,
                suggestions: Vec::new(),
                fix_command: None,
            });
        } else {
            let mode = st.st_mode & 0o777;
            let client = IpcClient::new(sock_path.clone());
            match client.call_read("overview", &serde_json::Map::new()) {
                Ok(_) => {
                    daemon_state = format!("daemon active at {}", sock_path.display());
                    if (mode & 0o077) != 0 {
                        // Avoid pathname chmod TOCTOU on a live socket; instruct safe restart.
                        warns += 1;
                        manual_issue_count += 1;
                        findings.push(DoctorFinding {
                            check_id: "env/daemon-socket".to_owned(),
                            category: CheckCategory::Env,
                            severity: CheckStatus::Warn,
                            locator: None,
                            line: None,
                            cause: "permissive-socket".to_owned(),
                            message: format!(
                                "daemon socket '{}' has mode {:04o} (expected 0600)",
                                sock_path.display(),
                                mode
                            ),
                            fix_safety: FixSafety::Manual,
                            suggestions: vec![
                                "restart 2brain daemon to rebind socket with 0600 permissions"
                                    .to_owned(),
                            ],
                            fix_command: None,
                        });
                    }
                }
                Err(_) if !fix || dry_run => {
                    // B7: strict read-only probe — never create .lock files during read-only / --dry-run.
                    match is_daemon_lock_held_readonly(&dir_fd, lock_name) {
                        Ok(false) => {
                            warns += 1;
                            safe_fix_count += 1;
                            daemon_state = format!("stale socket at {}", sock_path.display());
                            findings.push(DoctorFinding {
                                check_id: "env/daemon-socket".to_owned(),
                                category: CheckCategory::Env,
                                severity: CheckStatus::Warn,
                                locator: None,
                                line: None,
                                cause: "stale-daemon-socket".to_owned(),
                                message: format!(
                                    "stale daemon socket '{}' (no live process holds lock)",
                                    sock_path.display()
                                ),
                                fix_safety: FixSafety::Safe,
                                suggestions: vec![format!("rm {}", sock_path.display())],
                                fix_command: Some("2brain doctor --fix".to_owned()),
                            });
                        }
                        Ok(true) => {
                            errors += 1;
                            manual_issue_count += 1;
                            daemon_state =
                                format!("unresponsive locked daemon at {}", sock_path.display());
                            findings.push(DoctorFinding {
                                check_id: "env/daemon-socket".to_owned(),
                                category: CheckCategory::Env,
                                severity: CheckStatus::Error,
                                locator: None,
                                line: None,
                                cause: "unresponsive-daemon".to_owned(),
                                message: format!(
                                    "daemon lock is held for '{}' but overview RPC failed",
                                    sock_path.display()
                                ),
                                fix_safety: FixSafety::Manual,
                                suggestions: vec!["inspect 2brain-engine.service logs".to_owned()],
                                fix_command: None,
                            });
                        }
                        Err(msg) => {
                            errors += 1;
                            manual_issue_count += 1;
                            findings.push(DoctorFinding {
                                check_id: "env/daemon-socket".to_owned(),
                                category: CheckCategory::Env,
                                severity: CheckStatus::Error,
                                locator: None,
                                line: None,
                                cause: "daemon-lock-error".to_owned(),
                                message: msg,
                                fix_safety: FixSafety::Manual,
                                suggestions: Vec::new(),
                                fix_command: None,
                            });
                        }
                    }
                }
                Err(_) => {
                    // `--fix` (non-dry-run): acquire exclusive DaemonLock, re-verify socket type
                    // via dirfd-relative `statat`, and `unlinkat` strictly inside dir_fd.
                    match DaemonLock::try_acquire(&sock_path) {
                        Ok(_lock) => {
                            let still_socket =
                                statat(&dir_fd, sock_name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
                                    |s| FileType::from_raw_mode(s.st_mode) == FileType::Socket,
                                );
                            if still_socket
                                && unlinkat(&dir_fd, sock_name, AtFlags::empty()).is_ok()
                            {
                                host_fixes_applied
                                    .push(format!("removed stale socket {}", sock_path.display()));
                                daemon_state = "stale daemon socket cleaned".to_owned();
                            } else {
                                errors += 1;
                                manual_issue_count += 1;
                                findings.push(DoctorFinding {
                                    check_id: "env/daemon-socket".to_owned(),
                                    category: CheckCategory::Env,
                                    severity: CheckStatus::Error,
                                    locator: None,
                                    line: None,
                                    cause: "stale-socket-unlink-failed".to_owned(),
                                    message: format!(
                                        "failed to safely unlink stale socket '{}'",
                                        sock_path.display()
                                    ),
                                    fix_safety: FixSafety::Manual,
                                    suggestions: Vec::new(),
                                    fix_command: None,
                                });
                            }
                        }
                        Err(IpcError::AlreadyRunning(_)) => {
                            errors += 1;
                            manual_issue_count += 1;
                            daemon_state =
                                format!("unresponsive locked daemon at {}", sock_path.display());
                            findings.push(DoctorFinding {
                                check_id: "env/daemon-socket".to_owned(),
                                category: CheckCategory::Env,
                                severity: CheckStatus::Error,
                                locator: None,
                                line: None,
                                cause: "unresponsive-daemon".to_owned(),
                                message: format!(
                                    "daemon lock is held for '{}' but overview RPC failed",
                                    sock_path.display()
                                ),
                                fix_safety: FixSafety::Manual,
                                suggestions: vec!["inspect 2brain-engine.service logs".to_owned()],
                                fix_command: None,
                            });
                        }
                        Err(err) => {
                            errors += 1;
                            manual_issue_count += 1;
                            findings.push(DoctorFinding {
                                check_id: "env/daemon-socket".to_owned(),
                                category: CheckCategory::Env,
                                severity: CheckStatus::Error,
                                locator: None,
                                line: None,
                                cause: "daemon-lock-error".to_owned(),
                                message: format!("failed to acquire daemon lock: {err}"),
                                fix_safety: FixSafety::Manual,
                                suggestions: Vec::new(),
                                fix_command: None,
                            });
                        }
                    }
                }
            }
        }
    }

    let status = if errors > 0 {
        CheckStatus::Error
    } else if warns > 0 {
        CheckStatus::Warn
    } else {
        CheckStatus::Pass
    };
    let fix_safety = if safe_fix_count > 0 {
        FixSafety::Safe
    } else {
        FixSafety::Manual
    };
    DoctorCheck {
        id: "env/daemon-socket".to_owned(),
        category: CheckCategory::Env,
        depends_on: Vec::new(),
        status,
        summary: daemon_state,
        fix_safety,
        issue_count: errors + warns,
        safe_fix_count,
        unsafe_fix_count: 0,
        manual_issue_count,
        skip_reason: None,
        findings,
    }
}

fn two_brain_home_dir() -> Option<PathBuf> {
    crate::env_config::two_brain_home_dir()
}

fn check_legacy_drift(canonical: &Path) -> DoctorCheck {
    let mut findings = Vec::new();
    let legacy_db = canonical.join(".2brain").join("diagnostics.db");
    if let Ok(meta) = fs::symlink_metadata(&legacy_db) {
        findings.push(DoctorFinding {
            check_id: "env/legacy-drift".to_owned(),
            category: CheckCategory::Env,
            severity: CheckStatus::Warn,
            locator: None,
            line: None,
            cause: "legacy-diagnostics-db".to_owned(),
            message: format!(
                "legacy SQLite artifact '{}' ({} bytes) is unused by 2brain v2",
                legacy_db.display(),
                meta.len()
            ),
            fix_safety: FixSafety::Manual,
            suggestions: vec![format!("remove unused {}", legacy_db.display())],
            fix_command: None,
        });
    }

    // NB6: respect `$2BRAIN_HOME` with fallback to `$HOME/.2brain`.
    // Debt #2 (Rule #1 / #16 / #30): read strictly via single-FD `O_NOFOLLOW` + bounded cap.
    if let Some(tb_home) = two_brain_home_dir() {
        let health_script = tb_home.join("bin").join("tb-engine-health.sh");
        if let Ok(text) = crate::read_regular_file_to_string_nofollow(
            &health_script,
            128 * 1024,
            "host health script",
        ) && text.contains("tb-mcp-rs/scripts/install.sh")
        {
            findings.push(DoctorFinding {
                check_id: "env/legacy-drift".to_owned(),
                category: CheckCategory::Env,
                severity: CheckStatus::Warn,
                locator: None,
                line: None,
                cause: "legacy-health-script-fallback".to_owned(),
                message: format!(
                    "host health script '{}' still references legacy 'tb-mcp-rs/scripts/install.sh' fallback",
                    health_script.display()
                ),
                fix_safety: FixSafety::Manual,
                suggestions: vec![
                    "update fallback in tb-engine-health.sh to build/install 2brain v2".to_owned(),
                ],
                fix_command: None,
            });
        }
    }

    let status = if findings.is_empty() {
        CheckStatus::Pass
    } else {
        CheckStatus::Warn
    };
    let summary = if findings.is_empty() {
        "No legacy host/workspace drift detected".to_owned()
    } else {
        format!("{} legacy drift item(s) detected", findings.len())
    };
    let count = findings.len();
    DoctorCheck {
        id: "env/legacy-drift".to_owned(),
        category: CheckCategory::Env,
        depends_on: Vec::new(),
        status,
        summary,
        fix_safety: FixSafety::Manual,
        issue_count: count,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: count,
        skip_reason: None,
        findings,
    }
}

fn check_stale_worktrees(canonical: &Path, limit: usize) -> DoctorCheck {
    let output = match std::process::Command::new("git")
        .arg("-C")
        .arg(canonical)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            return DoctorCheck {
                id: "env/stale-worktrees".to_owned(),
                category: CheckCategory::Env,
                depends_on: Vec::new(),
                status: CheckStatus::Skip,
                summary: format!("Skipped (git unavailable: {err})"),
                fix_safety: FixSafety::Manual,
                issue_count: 0,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 0,
                skip_reason: Some(format!("git unavailable: {err}")),
                findings: Vec::new(),
            };
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("not a git repository") {
            return DoctorCheck {
                id: "env/stale-worktrees".to_owned(),
                category: CheckCategory::Env,
                depends_on: Vec::new(),
                status: CheckStatus::Skip,
                summary: "Skipped (workspace is not a Git repository)".to_owned(),
                fix_safety: FixSafety::Manual,
                issue_count: 0,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 0,
                skip_reason: Some("workspace is not a Git repository".to_owned()),
                findings: Vec::new(),
            };
        }
        let msg = format!("git worktree list --porcelain -z failed: {}", stderr.trim());
        return DoctorCheck {
            id: "env/stale-worktrees".to_owned(),
            category: CheckCategory::Env,
            depends_on: Vec::new(),
            status: CheckStatus::Warn,
            summary: msg.clone(),
            fix_safety: FixSafety::Manual,
            issue_count: 1,
            safe_fix_count: 0,
            unsafe_fix_count: 0,
            manual_issue_count: 1,
            skip_reason: None,
            findings: vec![DoctorFinding {
                check_id: "env/stale-worktrees".to_owned(),
                category: CheckCategory::Env,
                severity: CheckStatus::Warn,
                locator: None,
                line: None,
                cause: "git-worktree-probe-failed".to_owned(),
                message: msg,
                fix_safety: FixSafety::Manual,
                suggestions: vec![format!(
                    "run `git -C {} worktree list --porcelain` to inspect worktrees",
                    canonical.display()
                )],
                fix_command: None,
            }],
        };
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = parse_git_worktree_porcelain_z(&stdout);
    for entry in &mut entries {
        // NB2: require an actual directory (reject dangling symlinks or regular files),
        // and exempt an entry whose canonical target matches `canonical`.
        let meta = fs::symlink_metadata(&entry.path);
        entry.path_exists = meta.as_ref().is_ok_and(|m| m.is_dir());
        if !entry.is_main
            && entry.path_exists
            && fs::canonicalize(&entry.path).ok().as_deref() == Some(canonical)
        {
            entry.is_main = true;
        }
    }
    evaluate_stale_worktrees_check(&entries, &canonical.to_string_lossy(), limit)
}

fn check_outcome_registry(
    canonical: &Path,
    fix: bool,
    dry_run: bool,
    host_fixes_applied: &mut Vec<String>,
) -> DoctorCheck {
    let root = tb_journal::outcome_registry_root(canonical);
    let reg = tb_journal::open_registry(&root);
    if !reg.is_enabled() {
        return DoctorCheck {
            id: "journals/outcome-registry".to_owned(),
            category: CheckCategory::Journals,
            depends_on: Vec::new(),
            status: CheckStatus::Pass,
            summary: "Outcome registry disabled (opt-in)".to_owned(),
            fix_safety: FixSafety::Manual,
            issue_count: 0,
            safe_fix_count: 0,
            unsafe_fix_count: 0,
            manual_issue_count: 0,
            skip_reason: None,
            findings: Vec::new(),
        };
    }

    if fix && !dry_run {
        match tb_journal::recover_outcome_registry(canonical) {
            Ok(rec) => {
                if rec.rejected > 0 {
                    host_fixes_applied.push(format!(
                        "recovered {} pre-effect outcome journal(s)",
                        rec.rejected
                    ));
                }
                let mut findings = Vec::new();
                if rec.unresolved > 0 || rec.corrupt > 0 {
                    findings.push(DoctorFinding {
                        check_id: "journals/outcome-registry".to_owned(),
                        category: CheckCategory::Journals,
                        severity: CheckStatus::Error,
                        locator: None,
                        line: None,
                        cause: "outcome-registry-unresolved".to_owned(),
                        message: format!(
                            "outcome registry has {} unresolved executing and {} corrupt journal(s)",
                            rec.unresolved, rec.corrupt
                        ),
                        fix_safety: FixSafety::Manual,
                        suggestions: vec![
                            "reconcile executing mutations via tb_reconcile before retrying"
                                .to_owned(),
                        ],
                        fix_command: None,
                    });
                }
                let status = if findings.is_empty() {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Error
                };
                let count = findings.len();
                return DoctorCheck {
                    id: "journals/outcome-registry".to_owned(),
                    category: CheckCategory::Journals,
                    depends_on: Vec::new(),
                    status,
                    summary: format!(
                        "Outcome registry enabled: recovered={} executing={} corrupt={}",
                        rec.rejected, rec.unresolved, rec.corrupt
                    ),
                    fix_safety: FixSafety::Manual,
                    issue_count: count,
                    safe_fix_count: 0,
                    unsafe_fix_count: 0,
                    manual_issue_count: count,
                    skip_reason: None,
                    findings,
                };
            }
            Err(err) => {
                return make_error_check(
                    "journals/outcome-registry",
                    CheckCategory::Journals,
                    "outcome-registry-error",
                    format!("outcome registry recovery failed: {err}"),
                );
            }
        }
    }

    // B7: strict read-only inspection without mutating `usage.json` or acquiring locks.
    match reg.inspect_readonly() {
        Ok(insp) => {
            let mut findings = Vec::new();
            let mut safe_fix_count = 0usize;
            let mut manual_issue_count = 0usize;
            if insp.reserved_recoverable > 0 {
                safe_fix_count += insp.reserved_recoverable;
                findings.push(DoctorFinding {
                    check_id: "journals/outcome-registry".to_owned(),
                    category: CheckCategory::Journals,
                    severity: CheckStatus::Warn,
                    locator: None,
                    line: None,
                    cause: "outcome-registry-recoverable".to_owned(),
                    message: format!(
                        "{} pre-effect reserved outcome journal(s) can be safely recovered",
                        insp.reserved_recoverable
                    ),
                    fix_safety: FixSafety::Safe,
                    suggestions: vec![
                        "run `2brain doctor --fix` or `2brain outcomes recover`".to_owned(),
                    ],
                    fix_command: Some("2brain doctor --fix".to_owned()),
                });
            }
            if insp.unresolved > 0 || insp.corrupt > 0 {
                manual_issue_count += insp.unresolved + insp.corrupt;
                findings.push(DoctorFinding {
                    check_id: "journals/outcome-registry".to_owned(),
                    category: CheckCategory::Journals,
                    severity: CheckStatus::Error,
                    locator: None,
                    line: None,
                    cause: "outcome-registry-unresolved".to_owned(),
                    message: format!(
                        "outcome registry has {} unresolved executing and {} corrupt journal(s)",
                        insp.unresolved, insp.corrupt
                    ),
                    fix_safety: FixSafety::Manual,
                    suggestions: vec![
                        "reconcile executing mutations via tb_reconcile before retrying".to_owned(),
                    ],
                    fix_command: None,
                });
            }
            let status = if insp.unresolved > 0 || insp.corrupt > 0 {
                CheckStatus::Error
            } else if insp.reserved_recoverable > 0 {
                CheckStatus::Warn
            } else {
                CheckStatus::Pass
            };
            let fix_safety = if safe_fix_count > 0 && manual_issue_count == 0 {
                FixSafety::Safe
            } else {
                FixSafety::Manual
            };
            DoctorCheck {
                id: "journals/outcome-registry".to_owned(),
                category: CheckCategory::Journals,
                depends_on: Vec::new(),
                status,
                summary: format!(
                    "Outcome registry enabled (live_records={}, bytes={}, recoverable={}, executing={}, corrupt={})",
                    insp.live_records,
                    insp.total_bytes,
                    insp.reserved_recoverable,
                    insp.unresolved,
                    insp.corrupt
                ),
                fix_safety,
                issue_count: safe_fix_count + manual_issue_count,
                safe_fix_count,
                unsafe_fix_count: 0,
                manual_issue_count,
                skip_reason: None,
                findings,
            }
        }
        Err(err) => make_error_check(
            "journals/outcome-registry",
            CheckCategory::Journals,
            "outcome-registry-error",
            format!("outcome registry read-only inspection failed: {err}"),
        ),
    }
}

fn check_audit_outcome_drift(canonical: &Path, target: &Path, events: u64) -> Option<DoctorCheck> {
    if events > 0 {
        return None;
    }
    let reg = tb_journal::open_registry(&tb_journal::outcome_registry_root(canonical));
    if !reg.is_enabled() {
        return None;
    }
    let live_records = reg.usage().ok()?.0;
    if live_records == 0 {
        return None;
    }
    Some(DoctorCheck {
        id: "journals/audit-log".to_owned(),
        category: CheckCategory::Journals,
        depends_on: Vec::new(),
        status: CheckStatus::Warn,
        summary: format!(
            "Audit log {} has 0 verified events while outcome registry records {live_records} live journal(s)",
            target.display()
        ),
        fix_safety: FixSafety::Manual,
        issue_count: 1,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: 1,
        skip_reason: None,
        findings: vec![DoctorFinding {
            check_id: "journals/audit-log".to_owned(),
            category: CheckCategory::Journals,
            severity: CheckStatus::Warn,
            locator: None,
            line: None,
            cause: "audit-outcome-drift".to_owned(),
            message: format!(
                "audit.jsonl has 0 events while outcome registry holds {live_records} live record(s); verify --audit-log wiring"
            ),
            fix_safety: FixSafety::Manual,
            suggestions: vec![
                "pass --audit-log consistently to every mutating 2brain mcp instance".to_owned(),
            ],
            fix_command: None,
        }],
    })
}

fn audit_chain_pass_check(target: &Path, events: u64) -> DoctorCheck {
    DoctorCheck {
        id: "journals/audit-log".to_owned(),
        category: CheckCategory::Journals,
        depends_on: Vec::new(),
        status: CheckStatus::Pass,
        summary: format!(
            "Audit hash chain valid ({events} verified event(s) in {})",
            target.display()
        ),
        fix_safety: FixSafety::Manual,
        issue_count: 0,
        safe_fix_count: 0,
        unsafe_fix_count: 0,
        manual_issue_count: 0,
        skip_reason: None,
        findings: Vec::new(),
    }
}

fn check_audit_log(canonical: &Path, explicit_path: Option<&Path>) -> DoctorCheck {
    let default_path = canonical.join(".2brain").join("engine").join("audit.jsonl");
    let target = match explicit_path {
        Some(p) => p.to_path_buf(),
        None if fs::symlink_metadata(&default_path).is_ok() => default_path,
        None => {
            return DoctorCheck {
                id: "journals/audit-log".to_owned(),
                category: CheckCategory::Journals,
                depends_on: Vec::new(),
                status: CheckStatus::Pass,
                summary: "No audit.jsonl configured".to_owned(),
                fix_safety: FixSafety::Manual,
                issue_count: 0,
                safe_fix_count: 0,
                unsafe_fix_count: 0,
                manual_issue_count: 0,
                skip_reason: None,
                findings: Vec::new(),
            };
        }
    };

    match tb_journal::verify_audit_chain(&target) {
        Ok(events) => check_audit_outcome_drift(canonical, &target, events)
            .unwrap_or_else(|| audit_chain_pass_check(&target, events)),
        Err(err) => make_error_check(
            "journals/audit-log",
            CheckCategory::Journals,
            "corrupt-audit-chain",
            format!("{}: {err}", target.display()),
        ),
    }
}

fn render_human_report(
    canonical: &Path,
    report: &DoctorReport,
    elapsed_ms: f64,
    host_fixes_applied: &[String],
    fix_plan: Option<&DoctorFixPlan>,
    apply_result: Option<&DoctorApplyResult>,
) {
    let status_banner = if report.healthy {
        "HEALTHY"
    } else {
        "ACTION REQUIRED"
    };
    println!(
        "2brain doctor [{}] '{}' ({:.1} ms)",
        status_banner,
        canonical.display(),
        elapsed_ms
    );
    println!(
        "  summary      checks={} pass={} warn={} error={} skip={} (safe_fixes={} unsafe_fixes={} manual={})",
        report.summary.total_checks,
        report.summary.passed,
        report.summary.warned,
        report.summary.errored,
        report.summary.skipped,
        report.summary.safe_fixes_available,
        report.summary.unsafe_fixes_available,
        report.summary.manual_issues,
    );

    for check in &report.checks {
        let badge = match check.status {
            CheckStatus::Pass => "PASS ",
            CheckStatus::Warn => "WARN ",
            CheckStatus::Error => "ERROR",
            CheckStatus::Skip => "SKIP ",
        };
        println!("  [{badge}] {:<34} {}", check.id, check.summary);
        for f in &check.findings {
            let loc = match (&f.locator, f.line) {
                (Some(l), Some(line)) => format!(" {}:{line}", l.path),
                (Some(l), None) => format!(" {}", l.path),
                (None, _) => String::new(),
            };
            println!(
                "           - [{}|{}]{loc} {}",
                f.cause,
                f.fix_safety.as_str(),
                f.message
            );
            if !f.suggestions.is_empty() {
                println!("             suggestions: {}", f.suggestions.join(" | "));
            }
        }
    }

    if !report.broken_link_breakdown.is_empty() {
        let parts: Vec<String> = report
            .broken_link_breakdown
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        println!("  links_causes {}", parts.join(", "));
    }
    if !report.placeholder_directories.is_empty() {
        println!(
            "  ignore_hints add to .2brain/ignore: {}",
            report.placeholder_directories.join(", ")
        );
    }
    if !report.high_demand_stubs.is_empty() {
        let stubs: Vec<String> = report
            .high_demand_stubs
            .iter()
            .take(10)
            .map(|(t, c)| format!("[[{t}]] ({c}x)"))
            .collect();
        println!("  stub_demand  {}", stubs.join(", "));
    }
    if !host_fixes_applied.is_empty() {
        println!("  host_fixes   {}", host_fixes_applied.join("; "));
    }
    if let Some(plan) = fix_plan {
        println!(
            "  fix_plan     edits={} files={} monotonic={} overlay_resolved={} overlay_newly_broken={} schema_delta={:+}",
            plan.edits.len(),
            plan.files_touched,
            plan.monotonic,
            plan.overlay.resolved_broken_links_total,
            plan.overlay.newly_broken_links_total,
            plan.overlay.net_schema_errors_delta,
        );
        if let Some(ref reason) = plan.blocked_reason {
            println!("  fix_blocked  {reason}");
        }
        for e in plan.edits.iter().take(25) {
            println!(
                "    [{}] {} :: {} -> {} ({})",
                e.fix_safety.as_str(),
                e.locator.path,
                e.old_snippet,
                e.new_snippet,
                e.reason
            );
        }
    }
    if let Some(res) = apply_result {
        println!(
            "  fix_applied  applied={} dry_run={} files={} edits={} commits={}",
            res.applied,
            res.dry_run,
            res.files_modified,
            res.edits_applied,
            if res.commits.is_empty() {
                "none".to_owned()
            } else {
                res.commits.join(",")
            }
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("spawn git");
        assert!(st.success(), "git {args:?} failed");
    }

    #[test]
    fn cli_doctor_detects_git_mv_applies_verified_safe_fix_and_exits_zero_post_fix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test User"]);

        fs::create_dir_all(root.join("notes")).unwrap();
        fs::write(
            root.join("notes/alpha-old.md"),
            "---\ndescription: Alpha note\n---\n# Heading One\nContent here.\n",
        )
        .unwrap();
        fs::write(
            root.join("notes/ref.md"),
            "---\ndescription: Referencing note\n---\nPoints to [[alpha-old#Heading One]].\n",
        )
        .unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "initial"]);

        git(root, &["mv", "notes/alpha-old.md", "notes/alpha-new.md"]);
        git(root, &["commit", "-q", "-m", "rename alpha"]);

        // 1. Validation guard: --unsafe-fixes without --fix returns exit code 2.
        let bad = run_doctor(&DoctorCliArgs {
            path: root.to_path_buf(),
            repo: None,
            only: Vec::new(),
            fix: false,
            unsafe_fixes: true,
            dry_run: false,
            strict: false,
            limit: 50,
            audit_log: None,
            json: true,
        });
        assert_eq!(bad, 2);

        // 2. Read-only doctor reports actionable broken link (exit code 1).
        let before = run_doctor(&DoctorCliArgs {
            path: root.to_path_buf(),
            repo: None,
            only: vec!["links/broken".to_owned()],
            fix: false,
            unsafe_fixes: false,
            dry_run: false,
            strict: false,
            limit: 50,
            audit_log: None,
            json: true,
        });
        assert_eq!(before, 1);

        // 3. Apply Tier 1 Safe fix (--fix) rewrites [[alpha-old#Heading One]] -> [[alpha-new#Heading One]]
        //    and rescans to return honest post-fix exit code 0 (NB4).
        let fix_exit = run_doctor(&DoctorCliArgs {
            path: root.to_path_buf(),
            repo: None,
            only: vec!["links/broken".to_owned()],
            fix: true,
            unsafe_fixes: false,
            dry_run: false,
            strict: false,
            limit: 50,
            audit_log: None,
            json: true,
        });
        assert_eq!(fix_exit, 0);
        let updated = fs::read_to_string(root.join("notes/ref.md")).unwrap();
        assert!(updated.contains("[[alpha-new#Heading One]]"));
    }

    #[test]
    fn b7_outcome_registry_readonly_check_catches_corrupt_journal_without_writing_usage_index() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let state_root = tb_journal::outcome_registry_root(root);
        tb_journal::enable(&state_root).expect("enable");
        let shard = state_root.join("outcomes").join("01");
        fs::create_dir_all(&shard).unwrap();
        let bad_journal = shard.join("0123456789abcdef0123456789abcdef.journal");
        fs::write(&bad_journal, b"corrupt-non-framed-bytes").unwrap();

        let mut host_fixes = Vec::new();
        let check = check_outcome_registry(root, false, false, &mut host_fixes);
        assert_eq!(check.status, CheckStatus::Error);
        assert!(check.summary.contains("corrupt=1"));
        // Zero writes on read-only inspection: usage.json must NOT be created.
        assert!(!state_root.join("outcomes").join("usage.json").exists());
    }

    #[test]
    fn doctor_governance_check_passes_clean_and_flags_open_findings_and_pending_tasks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        fs::create_dir_all(root.join("public/.2brain")).unwrap();
        fs::create_dir_all(root.join("secret/.2brain")).unwrap();
        fs::write(
            root.join("workspace.yaml"),
            "members:\n  - name: public\n    path: public\n    role: own\n  - name: secret\n    path: secret\n    role: own\n",
        )
        .unwrap();
        fs::write(root.join("public/.2brain/repo.yaml"), "name: public\n").unwrap();
        fs::write(root.join("secret/.2brain/repo.yaml"), "name: secret\n").unwrap();
        fs::write(
            root.join("public/clean-a.md"),
            "---\ndescription: Clean public architecture note linking to clean-b\n---\n# Clean Public Architecture\nHealthy public architecture note linking to [[clean-b]].\n",
        )
        .unwrap();
        fs::write(
            root.join("public/clean-b.md"),
            "---\ndescription: Clean public companion note linking back to clean-a\n---\n# Clean Public Companion\nHealthy public companion note linking back to [[clean-a]].\n",
        )
        .unwrap();
        fs::write(
            root.join("secret/secret-a.md"),
            "---\ndescription: Clean secret architecture note linking to secret-b\n---\n# Clean Secret Architecture\nHealthy secret architecture note linking to [[secret-b]].\n",
        )
        .unwrap();
        fs::write(
            root.join("secret/secret-b.md"),
            "---\ndescription: Clean secret companion note linking back to secret-a\n---\n# Clean Secret Companion\nHealthy secret companion note linking back to [[secret-a]].\n",
        )
        .unwrap();

        // 1. Clean workspace -> all 12 checks PASS (0 WARN, 0 ERROR).
        let (store, snap) = tb_fs_git::load_snapshot(root).unwrap();
        let mut host_fixes = Vec::new();
        let cli_args = DoctorCliArgs {
            path: root.to_path_buf(),
            repo: None,
            only: Vec::new(),
            fix: false,
            unsafe_fixes: false,
            dry_run: false,
            strict: true,
            limit: 50,
            audit_log: None,
            json: true,
        };
        let host_checks = run_host_checks(root, &cli_args, &mut host_fixes);
        let (gov_tasks, gov_err) = load_governance_tasks(root, None);
        let clean_out = run_workspace_doctor(
            &store,
            &snap,
            &DoctorOptions {
                strict: true,
                governance_tasks: gov_tasks,
                governance_task_error: gov_err,
                ..DoctorOptions::default()
            },
            host_checks,
        )
        .unwrap();
        assert_eq!(clean_out.report.summary.total_checks, 14);
        assert_eq!(clean_out.report.summary.passed, 13);
        assert_eq!(clean_out.report.summary.skipped, 1);
        assert_eq!(clean_out.report.summary.warned, 0);
        assert_eq!(clean_out.report.summary.errored, 0);
        assert_eq!(clean_out.report.summary.exit_code, 0);

        // 2. Add finding.open + correction.open in `secret` repo -> WARN unscoped, PASS for `--repo public`!
        fs::write(
            root.join("secret/f1.md"),
            "---\ntype: finding.open\ntldr: Unresolved secret defect\ndescription: Secret defect\n---\nDetails.\n",
        )
        .unwrap();
        fs::write(
            root.join("secret/c1.md"),
            "---\ntype: correction.open\ntldr: Recurring friction\ndescription: Friction\nrecurs:\n  - \"[[c0]]\"\n---\nBody.\n",
        )
        .unwrap();
        let (store2, snap2) = tb_fs_git::load_snapshot(root).unwrap();
        let unscoped = run_workspace_doctor(
            &store2,
            &snap2,
            &DoctorOptions {
                only: vec!["governance".to_owned()],
                ..DoctorOptions::default()
            },
            Vec::new(),
        )
        .unwrap();
        assert_eq!(unscoped.report.checks.len(), 1);
        assert_eq!(unscoped.report.checks[0].status, CheckStatus::Warn);
        assert!(unscoped.report.checks[0].summary.contains("recurs=1"));

        let scoped_pub = run_workspace_doctor(
            &store2,
            &snap2,
            &DoctorOptions {
                repo_filter: Some("public".to_owned()),
                only: vec!["governance".to_owned()],
                ..DoctorOptions::default()
            },
            Vec::new(),
        )
        .unwrap();
        assert_eq!(scoped_pub.report.checks[0].status, CheckStatus::Pass);

        // 3. Add TaskPacket with unresolved pending_operations scoped to `secret` -> ERROR unscoped, PASS for `--repo public`.
        let tstore = tb_journal::FileTaskStore::for_workspace(root);
        tstore
            .create_task(tb_contracts::TaskPacket {
                schema_version: tb_contracts::TASK_PACKET_SCHEMA_VERSION.to_owned(),
                task_id: "t-pending-sec".to_owned(),
                revision: 0,
                title: "Pending secret op".to_owned(),
                status: tb_contracts::TaskStatus::Open,
                criterion_revision: "2brain.criterion/v1".to_owned(),
                scope_repos: vec!["secret".to_owned()],
                obligations: Vec::new(),
                budget: tb_contracts::TaskBudget::default(),
                completed_steps: Vec::new(),
                unchecked_steps: vec!["verify".to_owned()],
                rejected_routes: Vec::new(),
                pending_operations: vec![tb_contracts::PendingOperationRef {
                    request_id: "req-1".to_owned(),
                    verb: "edit".to_owned(),
                    target: "secret/clean.md".to_owned(),
                    state: "unknown".to_owned(),
                }],
                evidence_digests: std::collections::BTreeMap::new(),
                updated_by: "test".to_owned(),
                updated_unix: 0,
            })
            .unwrap();

        let (tasks_all, err_all) = load_governance_tasks(root, None);
        let err_out = run_workspace_doctor(
            &store2,
            &snap2,
            &DoctorOptions {
                only: vec!["governance".to_owned()],
                governance_tasks: tasks_all,
                governance_task_error: err_all,
                ..DoctorOptions::default()
            },
            Vec::new(),
        )
        .unwrap();
        assert_eq!(err_out.report.checks[0].status, CheckStatus::Error);
        assert_eq!(err_out.report.summary.exit_code, 1);

        let (tasks_pub, err_pub) = load_governance_tasks(root, Some("public"));
        let pub_out = run_workspace_doctor(
            &store2,
            &snap2,
            &DoctorOptions {
                repo_filter: Some("public".to_owned()),
                only: vec!["governance".to_owned()],
                governance_tasks: tasks_pub,
                governance_task_error: err_pub,
                ..DoctorOptions::default()
            },
            Vec::new(),
        )
        .unwrap();
        assert_eq!(pub_out.report.checks[0].status, CheckStatus::Pass);
        assert_eq!(pub_out.report.summary.exit_code, 0);
    }

    #[test]
    fn t9_live_stale_worktrees_host_check_skips_non_git_passes_clean_and_warns_temp_and_prunable() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        fs::create_dir_all(ws.join(".2brain")).unwrap();
        fs::write(ws.join(".2brain/repo.yaml"), "name: primary\n").unwrap();
        fs::write(
            ws.join("a.md"),
            "---\ndescription: Clean primary note linking to b\n---\n\n# A\n\nSee [[b]].\n",
        )
        .unwrap();
        fs::write(
            ws.join("b.md"),
            "---\ndescription: Clean companion note linking to a\n---\n\n# B\n\nSee [[a]].\n",
        )
        .unwrap();

        // 1. Non-git tempdir -> env/stale-worktrees SKIP (exit 0 even --strict).
        let non_git_check = check_stale_worktrees(&ws, 50);
        assert_eq!(non_git_check.id, "env/stale-worktrees");
        assert_eq!(non_git_check.status, CheckStatus::Skip);
        assert!(
            non_git_check
                .skip_reason
                .as_deref()
                .unwrap_or("")
                .contains("not a Git repository")
        );

        // 2. Initialize clean Git repo -> 13/13 PASS (main worktree in /tmp is NEVER flagged).
        for git_args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@2brain.local"],
            vec!["config", "user.name", "Test"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "initial"],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&ws)
                .args(&git_args)
                .status()
                .expect("git");
            assert!(st.success(), "git {git_args:?} failed");
        }
        let clean_git = check_stale_worktrees(&ws, 50);
        assert_eq!(clean_git.status, CheckStatus::Pass);

        let (store, snap) = tb_fs_git::load_snapshot(&ws).unwrap();
        let mut host_fixes = Vec::new();
        let cli_args = DoctorCliArgs {
            path: ws.clone(),
            repo: None,
            only: Vec::new(),
            fix: false,
            unsafe_fixes: false,
            dry_run: false,
            strict: true,
            limit: 50,
            audit_log: None,
            json: true,
        };
        let host_checks = run_host_checks(&ws, &cli_args, &mut host_fixes);
        let (gov_tasks, gov_err) = load_governance_tasks(&ws, None);
        let full_clean = run_workspace_doctor(
            &store,
            &snap,
            &DoctorOptions {
                strict: true,
                governance_tasks: gov_tasks,
                governance_task_error: gov_err,
                ..DoctorOptions::default()
            },
            host_checks,
        )
        .unwrap();
        assert_eq!(full_clean.report.summary.total_checks, 14);
        assert_eq!(full_clean.report.summary.passed, 14);
        assert_eq!(full_clean.report.summary.skipped, 0);
        assert_eq!(full_clean.report.summary.exit_code, 0);

        // 3. Add a linked worktree explicitly under `/tmp` -> WARN `temp-linked-worktree`
        //    (exit 0 normal, exit 1 --strict, 0 writes). Use `tempdir_in("/tmp")` so the path
        //    is guaranteed under `/tmp/*` even when `$TMPDIR` points elsewhere, and auto-cleans.
        let tmp_parent = tempfile::tempdir_in("/tmp").unwrap();
        let linked_wt = tmp_parent.path().join("linked-temp-wt");
        let add_st = std::process::Command::new("git")
            .current_dir(&ws)
            .args([
                "worktree",
                "add",
                "-q",
                "-b",
                "tmp-branch",
                linked_wt.to_str().unwrap(),
            ])
            .status()
            .expect("git worktree add");
        assert!(add_st.success());
        assert!(linked_wt.exists());

        let normal_code = run_doctor(&DoctorCliArgs {
            only: vec!["env/stale-worktrees".to_owned()],
            strict: false,
            ..cli_args.clone()
        });
        assert_eq!(normal_code, 0);
        let strict_code = run_doctor(&DoctorCliArgs {
            only: vec!["env/stale-worktrees".to_owned()],
            strict: true,
            ..cli_args.clone()
        });
        assert_eq!(strict_code, 1);
        let temp_check = check_stale_worktrees(&ws, 50);
        assert_eq!(temp_check.status, CheckStatus::Warn);
        assert_eq!(temp_check.findings[0].cause, "temp-linked-worktree");
        assert!(
            linked_wt.exists(),
            "doctor probe must be strictly read-only"
        );

        // 4. Delete the linked worktree directory without pruning -> WARN `prunable-worktree`.
        fs::remove_dir_all(&linked_wt).unwrap();
        let prunable_check = check_stale_worktrees(&ws, 50);
        assert_eq!(prunable_check.status, CheckStatus::Warn);
        assert_eq!(prunable_check.findings[0].cause, "prunable-worktree");
    }
}
