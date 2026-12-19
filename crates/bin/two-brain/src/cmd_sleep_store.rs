//! Zero-TOCTOU dirfd-confined persistence, policy loading, corpus accounting, and cycle-state store
//! for `2brain sleep` (`ADR-0015` / `spec/04` C5).

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, fstat, fsync, mkdirat, openat, renameat, statat, unlinkat,
};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use tb_app::{MemberPaths, PlannedSleepOp, SleepExecutionMode};
use tb_gardener::{
    ApplyTarget, DlpEngine, DlpPolicy, SLEEP_CYCLE_SCHEMA, SLEEP_DELTA_SCHEMA, SleepPolicy,
    parse_policy_yaml, parse_sleep_policy_yaml,
};

use crate::{MAX_CLI_JSON_BYTES, read_regular_file_to_string_nofollow};

/// Maximum permitted `.2brain/sleep-policy.yaml` size (`64 KiB`, `spec/04` §4).
pub(crate) const MAX_SLEEP_POLICY_BYTES: u64 = 64 * 1024;
/// Maximum permitted `--delta` JSONL stream size (`16 MiB`, `spec/04` §4).
pub(crate) const MAX_SLEEP_DELTA_BYTES: u64 = 16 * 1024 * 1024;

static CYCLE_SEQ: AtomicU64 = AtomicU64::new(1);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const GIT_OVERRIDE_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StagedItemStatus {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StagedSleepItem {
    pub(crate) planned: PlannedSleepOp,
    pub(crate) status: StagedItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) decision_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct StagedSleepBundle {
    pub(crate) schema_version: String,
    pub(crate) cycle_id: String,
    pub(crate) repo: String,
    pub(crate) created_unix_ms: u64,
    pub(crate) items: Vec<StagedSleepItem>,
}

impl StagedSleepBundle {
    pub(crate) fn new(
        cycle_id: String,
        repo: String,
        created_unix_ms: u64,
        ops: Vec<PlannedSleepOp>,
    ) -> Self {
        let items = ops
            .into_iter()
            .map(|planned| StagedSleepItem {
                planned,
                status: StagedItemStatus::Pending,
                decision_reason: None,
            })
            .collect();
        Self {
            schema_version: SLEEP_DELTA_SCHEMA.to_owned(),
            cycle_id,
            repo,
            created_unix_ms,
            items,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct PersistedSleepCycleReport {
    pub(crate) schema_version: String,
    pub(crate) cycle_id: String,
    pub(crate) repo: String,
    pub(crate) mode: SleepExecutionMode,
    pub(crate) apply_target: ApplyTarget,
    pub(crate) status: String,
    pub(crate) created_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) branch_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pre_cycle_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) run_receipt_sha256: Option<String>,
    pub(crate) applied_count: usize,
    pub(crate) staged_count: usize,
    pub(crate) deferred_count: usize,
    pub(crate) rejected_count: usize,
    pub(crate) tombstone_suppressed_count: usize,
    pub(crate) dlp_blocked_count: usize,
    pub(crate) churn_tripped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) wiki_to_corpus_warning: Option<String>,
    pub(crate) overlay_schema_errors_delta: i64,
    pub(crate) overlay_newly_broken_links: usize,
    #[serde(default)]
    pub(crate) rolled_back: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) grounding_warnings: Vec<tb_app::ClaimGroundingWarning>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) rejected_approaches: Vec<tb_app::RejectedApproachSummary>,
    #[serde(default)]
    pub(crate) rejected_approaches_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) idle_remaining_ms: Option<u64>,
    #[serde(default)]
    pub(crate) llm_triage_deferred: bool,
}

impl PersistedSleepCycleReport {
    pub(crate) fn schema_tag() -> String {
        SLEEP_CYCLE_SCHEMA.to_owned()
    }
}

/// Result of attempting to load a cycle artifact strictly distinguishing `ENOENT` from tampering.
pub(crate) enum CycleLoadError {
    NotFound,
    Invalid(String),
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn is_cycle_id_char(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
}

/// Validate cycle identifier `[a-z0-9][a-z0-9_-]*` (`1..=64` chars, zero path traversal).
pub(crate) fn validate_cycle_id(raw: &str) -> Result<(), String> {
    if raw.is_empty() || raw.len() > 64 {
        return Err("cycle_id must be 1..=64 characters".to_owned());
    }
    let bytes = raw.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(format!(
            "invalid cycle_id '{raw}': must start with [a-z0-9]"
        ));
    }
    if !bytes.iter().copied().all(is_cycle_id_char) {
        return Err(format!(
            "invalid cycle_id '{raw}': allowed characters are [a-z0-9_-]"
        ));
    }
    Ok(())
}

pub(crate) fn generate_cycle_id(repo: &str, unix_ms: u64) -> String {
    let mut slug = String::new();
    for ch in repo.chars().take(16) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('-');
        }
    }
    let clean = slug.trim_matches('-');
    let prefix = if clean.is_empty() { "repo" } else { clean };
    let seq = CYCLE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("sleep-{prefix}-{unix_ms}-{seq}")
}

pub(crate) fn open_dir_nofollow(dir: BorrowedFd<'_>, seg: &str) -> Result<OwnedFd, Errno> {
    openat(
        dir,
        seg,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

pub(crate) fn open_member_root_fd(member_root: &Path) -> Result<OwnedFd, String> {
    let stripped = member_root.to_string_lossy();
    let trimmed = stripped.trim_end_matches('/');
    let target = if trimmed.is_empty() { "/" } else { trimmed };
    openat(
        rustix::fs::CWD,
        target,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("open member_root '{}': {e}", member_root.display()))
}

pub(crate) fn walk_existing_dir_opt(
    root: BorrowedFd<'_>,
    segments: &[&str],
) -> Result<Option<OwnedFd>, String> {
    let mut cur: Option<OwnedFd> = None;
    for &seg in segments {
        let parent = cur.as_ref().map_or(root, AsFd::as_fd);
        match open_dir_nofollow(parent, seg) {
            Ok(fd) => cur = Some(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => {
                return Err(format!(
                    "refusing symlink or non-directory component '{seg}'"
                ));
            }
            Err(e) => return Err(format!("open directory component '{seg}': {e}")),
        }
    }
    Ok(cur)
}

fn ensure_dir_chain_0700(root: BorrowedFd<'_>, segments: &[&str]) -> Result<OwnedFd, String> {
    let mut cur: Option<OwnedFd> = None;
    for &seg in segments {
        let parent = cur.as_ref().map_or(root, AsFd::as_fd);
        match mkdirat(parent, seg, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(format!("mkdirat '{seg}': {e}")),
        }
        let next = open_dir_nofollow(parent, seg)
            .map_err(|e| format!("refusing unsafe directory '{seg}': {e}"))?;
        cur = Some(next);
    }
    cur.ok_or_else(|| "empty directory segment chain".to_owned())
}

fn read_regular_in_dirfd(
    dir: BorrowedFd<'_>,
    name: &str,
    max_bytes: u64,
    label: &str,
) -> Result<Option<String>, String> {
    let fd = match openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err(format!("refusing symlink {label} '{name}'")),
        Err(e) => return Err(format!("open {label} '{name}': {e}")),
    };
    let st = fstat(&fd).map_err(|e| format!("fstat {label} '{name}': {e}"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(format!("refusing non-regular {label} '{name}'"));
    }
    if u64::try_from(st.st_size).unwrap_or(u64::MAX) > max_bytes {
        return Err(format!("{label} '{name}' exceeds {max_bytes}-byte limit"));
    }
    let mut buf = Vec::new();
    let mut file = File::from(fd);
    std::io::Read::by_ref(&mut file)
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {label} '{name}': {e}"))?;
    if (buf.len() as u64) > max_bytes {
        return Err(format!("{label} '{name}' exceeds {max_bytes}-byte limit"));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| format!("{label} '{name}' is not valid UTF-8: {e}"))
}

fn write_atomic_in_dirfd(dir: BorrowedFd<'_>, name: &str, data: &[u8]) -> Result<(), String> {
    if let Ok(st) = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        && FileType::from_raw_mode(st.st_mode) == FileType::Symlink
    {
        return Err(format!("refusing to overwrite symlink '{name}'"));
    }
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{name}.tmp.{pid}.{seq}");
        let fd = match openat(
            dir,
            &tmp_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => fd,
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(format!("create temp '{tmp_name}': {e}")),
        };
        let mut file = File::from(fd);
        if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
            let _ = unlinkat(dir, &tmp_name, AtFlags::empty());
            return Err(format!("write temp '{tmp_name}': {e}"));
        }
        drop(file);
        if let Err(e) = renameat(dir, &tmp_name, dir, name) {
            let _ = unlinkat(dir, &tmp_name, AtFlags::empty());
            return Err(format!("rename '{tmp_name}' -> '{name}': {e}"));
        }
        let _ = fsync(dir);
        return Ok(());
    }
    Err(format!("exhausted temp names for '{name}'"))
}

/// Read-only Rule #46 readiness check verifying `.2brain/engine/sleep` has no symlinks.
pub(crate) fn check_sleep_store_ready(member_root: &Path) -> Result<(), String> {
    let root_fd = open_member_root_fd(member_root)?;
    let _ = walk_existing_dir_opt(root_fd.as_fd(), &[".2brain", "engine", "sleep"])?;
    Ok(())
}

/// Validate serialized `report.json` + `staged.json` fit `MAX_CLI_JSON_BYTES` BEFORE applying mutations.
pub(crate) fn validate_cycle_artifact_sizes(
    report: &PersistedSleepCycleReport,
    staged: &StagedSleepBundle,
) -> Result<(), String> {
    let r_len = serde_json::to_vec(report)
        .map_err(|e| format!("serialize report preflight: {e}"))?
        .len() as u64;
    if r_len > MAX_CLI_JSON_BYTES {
        return Err(format!(
            "sleep report size ({r_len} B) exceeds MAX_CLI_JSON_BYTES ({MAX_CLI_JSON_BYTES} B)"
        ));
    }
    let s_len = serde_json::to_vec(staged)
        .map_err(|e| format!("serialize staged preflight: {e}"))?
        .len() as u64;
    if s_len > MAX_CLI_JSON_BYTES {
        return Err(format!(
            "sleep staged bundle size ({s_len} B) exceeds MAX_CLI_JSON_BYTES ({MAX_CLI_JSON_BYTES} B)"
        ));
    }
    Ok(())
}

pub(crate) fn write_cycle_artifacts(
    member_root: &Path,
    report: &PersistedSleepCycleReport,
    staged: &StagedSleepBundle,
) -> Result<(), String> {
    validate_cycle_id(&report.cycle_id)?;
    let root_fd = open_member_root_fd(member_root)?;
    let dir_fd = ensure_dir_chain_0700(
        root_fd.as_fd(),
        &[".2brain", "engine", "sleep", &report.cycle_id],
    )?;
    let report_json =
        serde_json::to_string_pretty(report).map_err(|e| format!("serialize report: {e}"))?;
    let staged_json =
        serde_json::to_string_pretty(staged).map_err(|e| format!("serialize staged: {e}"))?;
    write_atomic_in_dirfd(dir_fd.as_fd(), "report.json", report_json.as_bytes())?;
    write_atomic_in_dirfd(dir_fd.as_fd(), "staged.json", staged_json.as_bytes())
}

fn save_cycle_json<T: Serialize>(
    member_root: &Path,
    cycle_id: &str,
    file_name: &str,
    value: &T,
) -> Result<(), String> {
    validate_cycle_id(cycle_id)?;
    let root_fd = open_member_root_fd(member_root)?;
    let dir_fd = ensure_dir_chain_0700(root_fd.as_fd(), &[".2brain", "engine", "sleep", cycle_id])?;
    let json =
        serde_json::to_string_pretty(value).map_err(|e| format!("serialize {file_name}: {e}"))?;
    write_atomic_in_dirfd(dir_fd.as_fd(), file_name, json.as_bytes())
}

pub(crate) fn save_cycle_report(
    member_root: &Path,
    report: &PersistedSleepCycleReport,
) -> Result<(), String> {
    save_cycle_json(member_root, &report.cycle_id, "report.json", report)
}

pub(crate) fn save_staged_bundle(
    member_root: &Path,
    staged: &StagedSleepBundle,
) -> Result<(), String> {
    save_cycle_json(member_root, &staged.cycle_id, "staged.json", staged)
}

pub(crate) fn load_cycle_report_checked(
    member_root: &Path,
    cycle_id: &str,
    expected_repo: Option<&str>,
) -> Result<PersistedSleepCycleReport, CycleLoadError> {
    validate_cycle_id(cycle_id).map_err(CycleLoadError::Invalid)?;
    let root_fd = open_member_root_fd(member_root).map_err(CycleLoadError::Invalid)?;
    let Some(dir_fd) =
        walk_existing_dir_opt(root_fd.as_fd(), &[".2brain", "engine", "sleep", cycle_id])
            .map_err(CycleLoadError::Invalid)?
    else {
        return Err(CycleLoadError::NotFound);
    };
    let Some(raw) = read_regular_in_dirfd(
        dir_fd.as_fd(),
        "report.json",
        MAX_CLI_JSON_BYTES,
        "sleep report",
    )
    .map_err(CycleLoadError::Invalid)?
    else {
        return Err(CycleLoadError::NotFound);
    };
    let report: PersistedSleepCycleReport = serde_json::from_str(&raw).map_err(|e| {
        CycleLoadError::Invalid(format!("malformed sleep report '{cycle_id}': {e}"))
    })?;
    if report.cycle_id != cycle_id {
        return Err(CycleLoadError::Invalid(format!(
            "tampered sleep report: cycle_id '{}' != directory '{cycle_id}'",
            report.cycle_id
        )));
    }
    if let Some(repo) = expected_repo
        && report.repo != repo
    {
        return Err(CycleLoadError::Invalid(format!(
            "tampered sleep report '{cycle_id}': repo '{}' != '{repo}'",
            report.repo
        )));
    }
    Ok(report)
}

pub(crate) fn load_staged_bundle_checked(
    member_root: &Path,
    cycle_id: &str,
    expected_repo: &str,
) -> Result<StagedSleepBundle, String> {
    validate_cycle_id(cycle_id)?;
    let root_fd = open_member_root_fd(member_root)?;
    let Some(dir_fd) =
        walk_existing_dir_opt(root_fd.as_fd(), &[".2brain", "engine", "sleep", cycle_id])?
    else {
        return Err(format!("sleep cycle '{cycle_id}' directory not found"));
    };
    let Some(raw) = read_regular_in_dirfd(
        dir_fd.as_fd(),
        "staged.json",
        MAX_CLI_JSON_BYTES,
        "sleep staged",
    )?
    else {
        return Err(format!("sleep staged.json missing for cycle '{cycle_id}'"));
    };
    let staged: StagedSleepBundle = serde_json::from_str(&raw)
        .map_err(|e| format!("malformed sleep staged '{cycle_id}': {e}"))?;
    if staged.cycle_id != cycle_id || staged.repo != expected_repo {
        return Err(format!(
            "tampered sleep staged bundle: expected ({cycle_id}, {expected_repo}), got ({}, {})",
            staged.cycle_id, staged.repo
        ));
    }
    Ok(staged)
}

fn load_report_from_sleep_entry(
    sleep_fd: BorrowedFd<'_>,
    name: &str,
    expected_repo: &str,
) -> Result<Option<PersistedSleepCycleReport>, String> {
    if name == "." || name == ".." {
        return Ok(None);
    }
    validate_cycle_id(name).map_err(|e| format!("unexpected entry '{name}' in sleep dir: {e}"))?;
    let cdir = open_dir_nofollow(sleep_fd, name)
        .map_err(|e| format!("refusing symlink or non-directory cycle '{name}': {e}"))?;
    let Some(raw) = read_regular_in_dirfd(
        cdir.as_fd(),
        "report.json",
        MAX_CLI_JSON_BYTES,
        "sleep report",
    )?
    else {
        return Ok(None);
    };
    let report: PersistedSleepCycleReport =
        serde_json::from_str(&raw).map_err(|e| format!("malformed sleep report '{name}': {e}"))?;
    if report.cycle_id != name || report.repo != expected_repo {
        return Err(format!("tampered sleep report '{name}'"));
    }
    Ok(Some(report))
}

pub(crate) fn list_cycle_reports(
    member_root: &Path,
    expected_repo: &str,
) -> Result<Vec<PersistedSleepCycleReport>, String> {
    let root_fd = open_member_root_fd(member_root)?;
    let Some(sleep_fd) = walk_existing_dir_opt(root_fd.as_fd(), &[".2brain", "engine", "sleep"])?
    else {
        return Ok(Vec::new());
    };
    let dir = Dir::read_from(&sleep_fd)
        .map_err(|e| format!("read .2brain/engine/sleep directory: {e}"))?;
    let mut reports = Vec::new();
    for entry_res in dir {
        let entry = entry_res.map_err(|e| format!("iterate sleep directory: {e}"))?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| "non-UTF-8 entry in .2brain/engine/sleep".to_owned())?;
        if let Some(report) = load_report_from_sleep_entry(sleep_fd.as_fd(), name, expected_repo)? {
            reports.push(report);
        }
    }
    reports.sort_by(|a, b| {
        b.created_unix_ms
            .cmp(&a.created_unix_ms)
            .then_with(|| b.cycle_id.cmp(&a.cycle_id))
    });
    Ok(reports)
}

/// Load `.2brain/sleep-policy.yaml` (or explicit `--policy`), returning defaults strictly on `ENOENT`.
pub(crate) fn load_sleep_policy(
    member_root: &Path,
    explicit: Option<&Path>,
) -> Result<SleepPolicy, String> {
    if let Some(p) = explicit {
        let raw = read_regular_file_to_string_nofollow(p, MAX_SLEEP_POLICY_BYTES, "sleep policy")?;
        return parse_sleep_policy_yaml(&raw).map_err(|e| format!("invalid sleep policy: {e}"));
    }
    let root_fd = open_member_root_fd(member_root)?;
    let Some(dot2b) = walk_existing_dir_opt(root_fd.as_fd(), &[".2brain"])? else {
        return Ok(SleepPolicy::default());
    };
    let Some(raw) = read_regular_in_dirfd(
        dot2b.as_fd(),
        "sleep-policy.yaml",
        MAX_SLEEP_POLICY_BYTES,
        "sleep policy",
    )?
    else {
        return Ok(SleepPolicy::default());
    };
    parse_sleep_policy_yaml(&raw).map_err(|e| format!("invalid .2brain/sleep-policy.yaml: {e}"))
}

/// Compile member-scoped DLP engine, falling back to default policy strictly on `ENOENT`.
pub(crate) fn load_sleep_dlp_engine(member_root: &Path) -> Result<DlpEngine, String> {
    let root_fd = open_member_root_fd(member_root)?;
    if let Some(dot2b) = walk_existing_dir_opt(root_fd.as_fd(), &[".2brain"])?
        && let Some(raw) = read_regular_in_dirfd(
            dot2b.as_fd(),
            "gardener-policy.yaml",
            MAX_SLEEP_POLICY_BYTES,
            "gardener policy",
        )?
    {
        let parsed =
            parse_policy_yaml(&raw).map_err(|e| format!("invalid gardener policy: {e}"))?;
        return DlpEngine::compile(&parsed.dlp).map_err(|e| format!("compile DLP policy: {e}"));
    }
    DlpEngine::compile(&DlpPolicy::default()).map_err(|e| format!("compile default DLP: {e}"))
}

pub(crate) fn git_clean_cmd(repo_root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo_root)
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    for var in GIT_OVERRIDE_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd
}

pub(crate) fn stat_rel_regular_nofollow(
    root_fd: BorrowedFd<'_>,
    rel: &str,
) -> Option<rustix::fs::Stat> {
    let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    let (&leaf, parents) = parts.split_last()?;
    if parts.contains(&"..") || parts.contains(&".") {
        return None;
    }
    let mut cur: Option<OwnedFd> = None;
    for &seg in parents {
        let dir = cur.as_ref().map_or(root_fd, AsFd::as_fd);
        cur = Some(open_dir_nofollow(dir, seg).ok()?);
    }
    let parent = cur.as_ref().map_or(root_fd, AsFd::as_fd);
    let st = statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    (FileType::from_raw_mode(st.st_mode) == FileType::RegularFile).then_some(st)
}

fn is_non_memory_source(rel: &str, mem_prefix: &str) -> bool {
    !rel.starts_with(".2brain/") && (mem_prefix.is_empty() || !rel.starts_with(mem_prefix))
}

fn corpus_entry_size(root_fd: BorrowedFd<'_>, mem_prefix: &str, raw: &[u8]) -> Option<u64> {
    let rel = std::str::from_utf8(raw).ok()?;
    let st = is_non_memory_source(rel, mem_prefix)
        .then(|| stat_rel_regular_nofollow(root_fd, rel))
        .flatten()?;
    Some(u64::try_from(st.st_size).unwrap_or(0))
}

/// Measure tracked non-memory source bytes under `code_root` for `max_wiki_to_corpus_ratio`.
pub(crate) fn measure_tracked_corpus_bytes(member_root: &Path, mp: &MemberPaths) -> Option<u64> {
    let root_fd = open_member_root_fd(member_root).ok()?;
    let out = git_clean_cmd(member_root)
        .args(["ls-files", "-z"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mem_prefix = mp.note_root_prefix().unwrap_or("");
    let total = out
        .stdout
        .split(|&b| b == 0)
        .filter(|b| !b.is_empty())
        .filter_map(|raw| corpus_entry_size(root_fd.as_fd(), mem_prefix, raw))
        .fold(0u64, u64::saturating_add);
    Some(total)
}
