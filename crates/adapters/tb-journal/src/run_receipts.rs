//! Crash-safe, dirfd-confined durable [`RunReceipt`] (`D10`) store (`U11`/`R15`/`G4`, MIT).
//!
//! Stored under `<workspace>/.2brain/engine/runs/<unix_ms>-<sha16>.json`.
//! Security & durability invariants (Rules #6, #7, #18, #19, #30, #41, #46):
//! - Zero `unsafe` code.
//! - Component-by-component dirfd confinement (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`)
//!   rejecting symlinked `.2brain`, `engine`, or `runs` directories (and stripping trailing slashes
//!   on `at_dir` so POSIX `O_NOFOLLOW` never follows a trailing-slash symlink).
//! - Read-only `check_ready()` pre-effect gate (never creates `runs/` or `runs.lock`): validates
//!   directory confinement, any existing `runs.lock`, AND all existing entries via
//!   `enumerate_entries_fd` under an optional read-only shared file lock.
//! - Exclusive inter-process file lock on `runs.lock` (writes) and optional read-only shared
//!   file lock on `runs.lock` (reads/readiness), each verified post-lock by `(st_dev, st_ino)`.
//! - Pre-lock `RunReceipt::validate_for_persistence()` so malformed inputs never touch disk.
//! - Strictly monotonic `unix_ms` filenames under lock, atomic `openat(O_CREAT|O_EXCL|O_NOFOLLOW)`
//!   + `sync_all` + `renameat` + `fsync(dir_fd)`, and bounded pruning at `max_receipts` (`1000`).
//! - Fail-closed reads on symlinks, non-regular files, unexpected `.json`, corrupt/oversized
//!   (`> 2 MiB`) JSON, tampered `receipt_sha256`, or filename/content mismatches; empty `Ok`
//!   strictly on `ENOENT`.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, fstat, fsync, mkdirat, openat, renameat, statat,
    unlinkat,
};
use tb_app::{
    AppError, MAX_STORED_RUN_RECEIPTS, RUN_RECEIPT_HISTORY_SCHEMA_VERSION, RunReceipt,
    RunReceiptHistory, RunReceiptStorePort,
};

/// Maximum accepted byte length for a single persisted `RunReceipt` JSON file (2 MiB).
pub const MAX_RUN_RECEIPT_FILE_BYTES: u64 = 2 * 1024 * 1024;
static TMP_NONCE: AtomicU64 = AtomicU64::new(1);

const DIR_OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

/// Concrete [`RunReceiptStorePort`] rooted at `<workspace>/.2brain/engine/runs`.
#[derive(Clone, Debug)]
pub struct RunReceiptStore {
    workspace_root: Option<PathBuf>,
    runs_dir: PathBuf,
    max_receipts: usize,
}

/// Default run receipt directory inside a workspace: `<workspace>/.2brain/engine/runs`.
#[must_use]
pub fn runs_dir_for_workspace(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".2brain").join("engine").join("runs")
}

/// Strip trailing `/` separators (preserving `"/"`) so POSIX `openat(..., O_NOFOLLOW)`
/// and `statat(..., AT_SYMLINK_NOFOLLOW)` never dereference a trailing-slash symlink.
fn strip_trailing_slashes(path: PathBuf) -> PathBuf {
    let mut bytes = path.into_os_string().into_vec();
    while bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    PathBuf::from(OsString::from_vec(bytes))
}

impl RunReceiptStore {
    #[must_use]
    pub fn for_workspace(workspace_root: &Path) -> Self {
        let ws_clean = strip_trailing_slashes(workspace_root.to_path_buf());
        Self {
            runs_dir: runs_dir_for_workspace(&ws_clean),
            workspace_root: Some(ws_clean),
            max_receipts: MAX_STORED_RUN_RECEIPTS,
        }
    }

    #[must_use]
    pub fn at_dir(runs_dir: PathBuf) -> Self {
        Self {
            workspace_root: None,
            runs_dir: strip_trailing_slashes(runs_dir),
            max_receipts: MAX_STORED_RUN_RECEIPTS,
        }
    }

    #[must_use]
    pub fn with_max_receipts(mut self, max: usize) -> Self {
        self.max_receipts = max.clamp(1, MAX_STORED_RUN_RECEIPTS);
        self
    }

    #[must_use]
    pub fn runs_dir(&self) -> &Path {
        &self.runs_dir
    }

    /// Walk to `runs/` read-only with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`.
    /// Returns `Ok(None)` strictly on `ENOENT`; fails closed on symlinks or other I/O errors.
    fn open_dir_confined_ro(&self) -> Result<Option<OwnedFd>, AppError> {
        if let Some(ref ws_root) = self.workspace_root {
            let mut cur = openat(CWD, ws_root, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
                AppError::Io(format!(
                    "open workspace root '{}' (O_NOFOLLOW): {e}",
                    ws_root.display()
                ))
            })?;
            for comp in [".2brain", "engine", "runs"] {
                match openat(cur.as_fd(), comp, DIR_OPEN_FLAGS, Mode::empty()) {
                    Ok(next) => cur = next,
                    Err(rustix::io::Errno::NOENT) => return Ok(None),
                    Err(e) => {
                        return Err(AppError::Io(format!(
                            "open run receipts component '{comp}' (O_NOFOLLOW): {e}"
                        )));
                    }
                }
            }
            Ok(Some(cur))
        } else {
            walk_path_confined_ro(&self.runs_dir)
        }
    }

    /// Walk to `runs/` creating missing components with `0o700` strictly via `mkdirat` +
    /// `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)` (zero `fs::create_dir_all`).
    fn open_dir_confined_create(&self) -> Result<OwnedFd, AppError> {
        if let Some(ref ws_root) = self.workspace_root {
            let mut cur = openat(CWD, ws_root, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
                AppError::Io(format!(
                    "open workspace root '{}' (O_NOFOLLOW): {e}",
                    ws_root.display()
                ))
            })?;
            for comp in [".2brain", "engine", "runs"] {
                cur = open_or_create_dir_component(cur.as_fd(), comp)?;
            }
            Ok(cur)
        } else {
            walk_path_confined_create(&self.runs_dir)
        }
    }

    fn acquire_lock(&self) -> Result<(OwnedFd, File), AppError> {
        let dir_fd = self.open_dir_confined_create()?;
        let lock_fd = openat(
            dir_fd.as_fd(),
            "runs.lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| AppError::Io(format!("open runs.lock: {e}")))?;
        let lock_file = File::from(lock_fd);
        let pre_st =
            fstat(&lock_file).map_err(|e| AppError::Io(format!("fstat runs.lock: {e}")))?;
        if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile {
            return Err(AppError::Io("runs.lock is not a regular file".into()));
        }
        lock_file
            .lock()
            .map_err(|e| AppError::Io(format!("lock runs.lock: {e}")))?;

        let fd_st = fstat(&lock_file).map_err(|e| AppError::Io(format!("fstat runs.lock: {e}")))?;
        let path_st = statat(dir_fd.as_fd(), "runs.lock", AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| AppError::Io(format!("statat runs.lock: {e}")))?;
        if FileType::from_raw_mode(path_st.st_mode) != FileType::RegularFile
            || fd_st.st_dev != path_st.st_dev
            || fd_st.st_ino != path_st.st_ino
        {
            return Err(AppError::Io(
                "runs.lock inode changed concurrently while acquiring lock".into(),
            ));
        }
        Ok((dir_fd, lock_file))
    }

    /// Read-only inspection returning `(file_name, reason)` for every corrupt or unexpectedly
    /// named regular `.json` file under `runs/`. Never creates files or directories.
    pub fn inspect_corrupt_files(&self) -> Result<Vec<(String, String)>, AppError> {
        let Some(dir_fd) = self.open_dir_confined_ro()? else {
            return Ok(Vec::new());
        };
        let _shared_lock = acquire_optional_shared_lock(dir_fd.as_fd())?;
        scan_corrupt_run_entries(dir_fd.as_fd())
    }

    /// Acquire exclusive `runs.lock` on an existing `runs/` directory (never creating `runs/`
    /// when absent) and move every corrupt or unexpectedly named regular `.json` file into
    /// sibling `<engine>/quarantine/runs/` (`O_NOFOLLOW`, `RenameFlags::NOREPLACE`).
    pub fn quarantine_corrupt_files(&self) -> Result<Vec<crate::QuarantinedFile>, AppError> {
        let Some((parent_fd, dir_fd)) = crate::quarantine::open_parent_and_leaf_ro(
            self.workspace_root.as_deref(),
            &self.runs_dir,
            "runs",
        )?
        else {
            return Ok(Vec::new());
        };
        let _lock = crate::quarantine::lock_existing_store(dir_fd.as_fd(), "runs.lock")?;
        let corrupt = scan_corrupt_run_entries(dir_fd.as_fd())?;
        if corrupt.is_empty() {
            return Ok(Vec::new());
        }
        let q_dir =
            crate::quarantine::open_quarantine_subdir_from_parent(parent_fd.as_fd(), "runs")?;
        let mut moved = Vec::with_capacity(corrupt.len());
        for (name, reason) in corrupt {
            moved.push(crate::quarantine::move_corrupt_regular_file(
                dir_fd.as_fd(),
                q_dir.as_fd(),
                (&name, "runs"),
                reason,
            )?);
        }
        Ok(moved)
    }

    fn read_receipt_fd(
        dir_fd: BorrowedFd<'_>,
        file_name: &str,
        expected_ts_ms: u64,
        expected_sha16: &str,
    ) -> Result<RunReceipt, AppError> {
        let fd = openat(
            dir_fd,
            file_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| AppError::Io(format!("open run receipt '{file_name}': {e}")))?;
        let file = File::from(fd);
        let st = fstat(&file)
            .map_err(|e| AppError::Io(format!("fstat run receipt '{file_name}': {e}")))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(AppError::Io(format!(
                "run receipt '{file_name}' is not a regular file"
            )));
        }
        let mut buf = Vec::new();
        file.take(MAX_RUN_RECEIPT_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| AppError::Io(format!("read run receipt '{file_name}': {e}")))?;
        if (buf.len() as u64) > MAX_RUN_RECEIPT_FILE_BYTES {
            return Err(AppError::Io(format!(
                "run receipt '{file_name}' exceeds {MAX_RUN_RECEIPT_FILE_BYTES}-byte limit"
            )));
        }
        let receipt: RunReceipt = serde_json::from_slice(&buf)
            .map_err(|e| AppError::Io(format!("corrupt run receipt JSON '{file_name}': {e}")))?;
        receipt
            .validate_persisted()
            .map_err(|e| AppError::Io(format!("invalid run receipt '{file_name}': {e}")))?;
        if receipt.recorded_unix_ms != Some(expected_ts_ms) {
            return Err(AppError::Io(format!(
                "run receipt '{file_name}' timestamp mismatch: filename={expected_ts_ms}, payload={:?}",
                receipt.recorded_unix_ms
            )));
        }
        if !receipt.receipt_sha256.starts_with(expected_sha16) {
            return Err(AppError::Io(format!(
                "run receipt '{file_name}' digest prefix mismatch: filename={expected_sha16}, payload={}",
                &receipt.receipt_sha256[..16]
            )));
        }
        Ok(receipt)
    }
}

fn open_or_create_dir_component(
    parent_fd: BorrowedFd<'_>,
    comp: &str,
) -> Result<OwnedFd, AppError> {
    match openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::NOENT) => {
            match mkdirat(parent_fd, comp, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => {
                    return Err(AppError::Io(format!(
                        "create run receipts component '{comp}': {e}"
                    )));
                }
            }
            openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
                AppError::Io(format!(
                    "open run receipts component '{comp}' (O_NOFOLLOW): {e}"
                ))
            })
        }
        Err(e) => Err(AppError::Io(format!(
            "open run receipts component '{comp}' (O_NOFOLLOW): {e}"
        ))),
    }
}

fn extract_dir_walk_plan(path: &Path) -> Result<(bool, Vec<&std::ffi::OsStr>), AppError> {
    if path.as_os_str().is_empty() {
        return Err(AppError::Io("runs dir path must not be empty".into()));
    }
    let mut is_abs = false;
    let mut segs = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => is_abs = true,
            Component::CurDir => {}
            Component::Normal(s) => segs.push(s),
            Component::ParentDir | Component::Prefix(_) => {
                return Err(AppError::Io(format!(
                    "runs dir '{}' contains disallowed path component",
                    path.display()
                )));
            }
        }
    }
    Ok((is_abs, segs))
}

fn walk_path_confined_ro(path: &Path) -> Result<Option<OwnedFd>, AppError> {
    let (is_abs, segs) = extract_dir_walk_plan(path)?;
    let anchor = if is_abs { "/" } else { "." };
    let mut cur = openat(CWD, anchor, DIR_OPEN_FLAGS, Mode::empty())
        .map_err(|e| AppError::Io(format!("open anchor '{anchor}' (O_NOFOLLOW): {e}")))?;
    for seg in segs {
        match openat(cur.as_fd(), seg, DIR_OPEN_FLAGS, Mode::empty()) {
            Ok(next) => cur = next,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => {
                return Err(AppError::Io(format!(
                    "open runs dir component '{}' (O_NOFOLLOW): {e}",
                    seg.to_string_lossy()
                )));
            }
        }
    }
    Ok(Some(cur))
}

fn walk_path_confined_create(path: &Path) -> Result<OwnedFd, AppError> {
    let (is_abs, segs) = extract_dir_walk_plan(path)?;
    let anchor = if is_abs { "/" } else { "." };
    let mut cur = openat(CWD, anchor, DIR_OPEN_FLAGS, Mode::empty())
        .map_err(|e| AppError::Io(format!("open anchor '{anchor}' (O_NOFOLLOW): {e}")))?;
    for seg in segs {
        let seg_str = seg
            .to_str()
            .ok_or_else(|| AppError::Io("non-UTF-8 runs dir path component".into()))?;
        cur = open_or_create_dir_component(cur.as_fd(), seg_str)?;
    }
    Ok(cur)
}

/// Acquire an optional read-only shared file lock on an existing `runs.lock` inside `dir_fd`.
/// Never creates `runs.lock` (returns `Ok(None)` strictly on `ENOENT`), refuses symlinks /
/// non-regular files, and verifies post-lock `(st_dev, st_ino)` identity (Rule #18/#46).
fn acquire_optional_shared_lock(dir_fd: BorrowedFd<'_>) -> Result<Option<File>, AppError> {
    let lock_fd = match openat(
        dir_fd,
        "runs.lock",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(AppError::Io(format!("open runs.lock (O_NOFOLLOW): {e}"))),
    };
    let lock_file = File::from(lock_fd);
    let pre_st = fstat(&lock_file).map_err(|e| AppError::Io(format!("fstat runs.lock: {e}")))?;
    if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile {
        return Err(AppError::Io(
            "runs.lock is not a regular file (symlink or special file refused)".into(),
        ));
    }
    lock_file
        .lock_shared()
        .map_err(|e| AppError::Io(format!("shared-lock runs.lock: {e}")))?;

    let fd_st = fstat(&lock_file).map_err(|e| AppError::Io(format!("fstat runs.lock: {e}")))?;
    let path_st = statat(dir_fd, "runs.lock", AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| AppError::Io(format!("statat runs.lock: {e}")))?;
    if FileType::from_raw_mode(path_st.st_mode) != FileType::RegularFile
        || fd_st.st_dev != path_st.st_dev
        || fd_st.st_ino != path_st.st_ino
    {
        return Err(AppError::Io(
            "runs.lock inode changed concurrently while acquiring shared lock".into(),
        ));
    }
    Ok(Some(lock_file))
}

/// Enumerate all persisted receipt entries strictly from `dir_fd` via `Dir::read_from`.
/// Skips `.`, `..`, `runs.lock`, and `.tmp.*` temp files; fails closed on symlinked/non-regular
/// `.json` files or any unexpected `.json` filename.
fn enumerate_entries_fd(dir_fd: BorrowedFd<'_>) -> Result<Vec<(u64, String, String)>, AppError> {
    let mut dir =
        Dir::read_from(dir_fd).map_err(|e| AppError::Io(format!("read runs dir: {e}")))?;
    let mut entries = Vec::new();
    while let Some(entry_res) = dir.read() {
        let entry = entry_res.map_err(|e| AppError::Io(format!("read runs dir entry: {e}")))?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| AppError::Io("non-UTF-8 filename in runs dir".into()))?;
        if name == "." || name == ".." || name == "runs.lock" || name.starts_with(".tmp.") {
            continue;
        }
        if !name.ends_with(".json") {
            continue;
        }
        let st = statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| AppError::Io(format!("statat run receipt '{name}': {e}")))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(AppError::Io(format!(
                "run receipt '{name}' is not a regular file (symlink or special file refused)"
            )));
        }
        let Some((ts_ms, sha16)) = parse_receipt_filename(name) else {
            return Err(AppError::Io(format!(
                "unexpected run receipt filename '{name}' (expected '<unix_ms>-<sha16>.json')"
            )));
        };
        entries.push((ts_ms, sha16.to_owned(), name.to_owned()));
    }
    Ok(entries)
}

fn is_skipped_run_entry(name: &str) -> bool {
    matches!(name, "." | ".." | "runs.lock") || name.starts_with(".tmp.")
}

fn list_run_json_names(dir_fd: BorrowedFd<'_>) -> Result<Vec<String>, AppError> {
    let mut dir =
        Dir::read_from(dir_fd).map_err(|e| AppError::Io(format!("read runs dir: {e}")))?;
    let mut names = Vec::new();
    while let Some(entry_res) = dir.read() {
        let entry = entry_res.map_err(|e| AppError::Io(format!("read runs dir entry: {e}")))?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| AppError::Io("non-UTF-8 filename in runs dir".into()))?;
        if !is_skipped_run_entry(name) && name.ends_with(".json") {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn inspect_run_json_entry(dir_fd: BorrowedFd<'_>, name: &str) -> Result<Option<String>, AppError> {
    let st = statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| AppError::Io(format!("statat run receipt '{name}': {e}")))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(AppError::Io(format!(
            "run receipt '{name}' is not a regular file (symlink or special file refused)"
        )));
    }
    let Some((ts_ms, sha16)) = parse_receipt_filename(name) else {
        return Ok(Some(
            "unexpected run receipt filename (expected '<unix_ms>-<sha16>.json')".to_owned(),
        ));
    };
    Ok(RunReceiptStore::read_receipt_fd(dir_fd, name, ts_ms, sha16)
        .err()
        .map(|e| e.to_string()))
}

fn scan_corrupt_run_entries(dir_fd: BorrowedFd<'_>) -> Result<Vec<(String, String)>, AppError> {
    let mut corrupt = Vec::new();
    for name in list_run_json_names(dir_fd)? {
        if let Some(reason) = inspect_run_json_entry(dir_fd, &name)? {
            corrupt.push((name, reason));
        }
    }
    Ok(corrupt)
}

fn parse_receipt_filename(name: &str) -> Option<(u64, &str)> {
    let stem = name.strip_suffix(".json")?;
    let (ts_str, sha16) = stem.split_once('-')?;
    if ts_str.is_empty() || !ts_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ts_ms = ts_str.parse::<u64>().ok()?;
    if ts_str != ts_ms.to_string() {
        return None;
    }
    if sha16.len() != 16
        || !sha16
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some((ts_ms, sha16))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

impl RunReceiptStorePort for RunReceiptStore {
    fn check_ready(&self) -> Result<(), AppError> {
        let Some(dir_fd) = self.open_dir_confined_ro()? else {
            return Ok(());
        };
        let _shared_lock = acquire_optional_shared_lock(dir_fd.as_fd())?;
        // B1 (Rule #18/#46): validate all existing `.json` entries read-only BEFORE step 0
        // so pre-existing symlinked/non-regular/rogue `.json` files block live mutations.
        let _ = enumerate_entries_fd(dir_fd.as_fd())?;
        Ok(())
    }

    fn record_receipt(&self, mut receipt: RunReceipt) -> Result<RunReceipt, AppError> {
        // NB5: validate ALL structural, semantic, and content-digest invariants BEFORE
        // creating directories or acquiring `runs.lock` (zero disk side effects on bad input).
        receipt
            .validate_for_persistence()
            .map_err(AppError::InvalidArguments)?;

        let (dir_fd, _lock) = self.acquire_lock()?;
        let mut entries = enumerate_entries_fd(dir_fd.as_fd())?;
        let max_existing = entries.iter().map(|(ts, _, _)| *ts).max();
        let ts_ms = match max_existing {
            Some(prev) => {
                let next_min = prev
                    .checked_add(1)
                    .ok_or_else(|| AppError::Io("run receipt timestamp overflow".into()))?;
                now_unix_ms().max(next_min)
            }
            None => now_unix_ms().max(1),
        };

        receipt.recorded_unix_ms = Some(ts_ms);
        receipt.persisted = true;
        receipt
            .validate_persisted()
            .map_err(AppError::InvalidArguments)?;

        let sha16 = &receipt.receipt_sha256[..16];
        let final_name = format!("{ts_ms}-{sha16}.json");
        let bytes = serde_json::to_vec_pretty(&receipt)
            .map_err(|e| AppError::Io(format!("serialize run receipt: {e}")))?;
        if (bytes.len() as u64).saturating_add(1) > MAX_RUN_RECEIPT_FILE_BYTES {
            return Err(AppError::Io(format!(
                "serialized run receipt exceeds {MAX_RUN_RECEIPT_FILE_BYTES}-byte limit"
            )));
        }

        let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_name = format!(".tmp.{}.{}.{}.json", std::process::id(), nanos, nonce);

        // Strictly descriptor-relative O_CREAT|O_EXCL|O_NOFOLLOW (Rule #19).
        let fd = openat(
            dir_fd.as_fd(),
            tmp_name.as_str(),
            OFlags::WRONLY
                | OFlags::CREATE
                | OFlags::EXCL
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| AppError::Io(format!("create temp run receipt '{tmp_name}': {e}")))?;
        let mut f = File::from(fd);
        let write_res = (|| -> Result<(), AppError> {
            f.write_all(&bytes)
                .map_err(|e| AppError::Io(format!("write temp run receipt: {e}")))?;
            f.write_all(b"\n")
                .map_err(|e| AppError::Io(format!("write temp run receipt newline: {e}")))?;
            f.sync_all()
                .map_err(|e| AppError::Io(format!("sync temp run receipt: {e}")))?;
            Ok(())
        })();
        if let Err(err) = write_res {
            drop(f);
            let _ = unlinkat(dir_fd.as_fd(), tmp_name.as_str(), AtFlags::empty());
            return Err(err);
        }
        drop(f);

        if let Err(e) = renameat(
            dir_fd.as_fd(),
            tmp_name.as_str(),
            dir_fd.as_fd(),
            final_name.as_str(),
        ) {
            let _ = unlinkat(dir_fd.as_fd(), tmp_name.as_str(), AtFlags::empty());
            return Err(AppError::Io(format!(
                "publish run receipt '{final_name}': {e}"
            )));
        }
        fsync(dir_fd.as_fd()).map_err(|e| AppError::Io(format!("fsync runs dir: {e}")))?;

        entries.push((ts_ms, sha16.to_owned(), final_name));
        if entries.len() > self.max_receipts {
            entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
            let to_prune = entries.len() - self.max_receipts;
            for (_, _, old_name) in &entries[..to_prune] {
                unlinkat(dir_fd.as_fd(), old_name.as_str(), AtFlags::empty()).map_err(|e| {
                    AppError::Io(format!("prune old run receipt '{old_name}': {e}"))
                })?;
            }
            fsync(dir_fd.as_fd())
                .map_err(|e| AppError::Io(format!("fsync runs dir after prune: {e}")))?;
        }

        Ok(receipt)
    }

    /// List up to `limit` newest receipts. Holds an optional read-only shared `std::fs::File::lock_shared` lock on
    /// `runs.lock` (preventing reader-vs-pruner `ENOENT` races at `max_receipts`), verifies
    /// directory structure across all entries, and performs full JSON/size/SHA-256 verification
    /// on the newest `limit` returned receipts in O(`limit`).
    fn list_receipts(&self, limit: usize) -> Result<RunReceiptHistory, AppError> {
        if limit == 0 || limit > MAX_STORED_RUN_RECEIPTS {
            return Err(AppError::InvalidArguments(format!(
                "invalid 'limit' ({limit}): expected 1..={MAX_STORED_RUN_RECEIPTS}"
            )));
        }
        let Some(dir_fd) = self.open_dir_confined_ro()? else {
            return Ok(RunReceiptHistory {
                schema_version: RUN_RECEIPT_HISTORY_SCHEMA_VERSION.to_owned(),
                total: 0,
                limit,
                truncated: false,
                receipts: Vec::new(),
            });
        };
        let _shared_lock = acquire_optional_shared_lock(dir_fd.as_fd())?;
        let mut entries = enumerate_entries_fd(dir_fd.as_fd())?;
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.2.cmp(&a.2)));
        let total = entries.len();
        let truncated = total > limit;
        let mut receipts = Vec::with_capacity(limit.min(total));
        for (ts_ms, sha16, name) in entries.into_iter().take(limit) {
            receipts.push(Self::read_receipt_fd(dir_fd.as_fd(), &name, ts_ms, &sha16)?);
        }
        Ok(RunReceiptHistory {
            schema_version: RUN_RECEIPT_HISTORY_SCHEMA_VERSION.to_owned(),
            total,
            limit,
            truncated,
            receipts,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::{Arc, Mutex};

    use tb_app::{
        App, MutationReceipt, OperationStepResult, PROCEDURE_SCHEMA_VERSION, PostconditionResult,
        ProcedureSpec, ProcedureStep, RUN_RECEIPT_SCHEMA_VERSION, StoreError, VaultSnapshot,
        WorkspaceStore,
    };
    use tb_contracts::{
        CasVerified, EvidenceReceipt, Locator, RevisionDigest, WriteGuardHash, WriteIntent,
    };

    use super::*;

    fn sample_receipt(id: &str, op_outcome: &str, post_outcome: &str) -> RunReceipt {
        let verified_success = op_outcome == "committed" && post_outcome == "verified";
        let mut r = RunReceipt {
            schema_version: RUN_RECEIPT_SCHEMA_VERSION.to_owned(),
            procedure_id: id.to_owned(),
            dry_run: false,
            operation_outcome: op_outcome.to_owned(),
            postcondition_outcome: post_outcome.to_owned(),
            verified_success,
            steps: vec![OperationStepResult {
                index: 0,
                op: "create_file".to_owned(),
                target: format!("vault/notes/{id}.md"),
                status: op_outcome.to_owned(),
                commit: if op_outcome == "committed" {
                    Some("abc1234".to_owned())
                } else {
                    None
                },
                error: if op_outcome == "committed" {
                    None
                } else {
                    Some("step failure".to_owned())
                },
            }],
            postconditions: vec![PostconditionResult {
                index: 0,
                kind: "file_exists".to_owned(),
                target: format!("vault/notes/{id}.md"),
                status: post_outcome.to_owned(),
                detail: "checked".to_owned(),
            }],
            receipt_sha256: String::new(),
            recorded_unix_ms: None,
            persisted: false,
        };
        r.receipt_sha256 = r.compute_content_sha256();
        r
    }

    #[test]
    fn t1_run_receipt_store_monotonic_ordering_pagination_pruning_and_missing_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunReceiptStore::for_workspace(tmp.path()).with_max_receipts(3);

        // Missing runs/ returns empty Ok without creating directory.
        store.check_ready().unwrap();
        let empty = store.list_receipts(20).unwrap();
        assert_eq!(empty.schema_version, RUN_RECEIPT_HISTORY_SCHEMA_VERSION);
        assert_eq!(empty.total, 0);
        assert_eq!(empty.limit, 20);
        assert!(!empty.truncated);
        assert!(empty.receipts.is_empty());
        assert!(!store.runs_dir().exists());

        // Bounds check on limit.
        assert!(matches!(
            store.list_receipts(0),
            Err(AppError::InvalidArguments(_))
        ));
        assert!(matches!(
            store.list_receipts(MAX_STORED_RUN_RECEIPTS + 1),
            Err(AppError::InvalidArguments(_))
        ));

        // Back-to-back sub-ms writes produce strictly monotonic timestamps & <unix_ms>-<sha16>.json.
        let mut timestamps = Vec::new();
        for i in 1..=5 {
            let saved = store
                .record_receipt(sample_receipt(
                    &format!("proc-{i}"),
                    "committed",
                    "verified",
                ))
                .unwrap();
            assert!(saved.persisted);
            let ts = saved.recorded_unix_ms.unwrap();
            if let Some(&prev) = timestamps.last() {
                assert!(ts > prev, "expected strictly monotonic ts: {ts} > {prev}");
            }
            timestamps.push(ts);
            let expected_path = store
                .runs_dir()
                .join(format!("{ts}-{}.json", &saved.receipt_sha256[..16]));
            assert!(
                expected_path.is_file(),
                "missing {}",
                expected_path.display()
            );
        }

        // Bounded pruning kept newest 3 (proc-5, proc-4, proc-3) and pruned proc-1, proc-2.
        let all = store.list_receipts(10).unwrap();
        assert_eq!(all.total, 3);
        assert!(!all.truncated);
        let ids: Vec<&str> = all
            .receipts
            .iter()
            .map(|r| r.procedure_id.as_str())
            .collect();
        assert_eq!(ids, vec!["proc-5", "proc-4", "proc-3"]);

        // Pagination limit=2 sets truncated=true and total=3.
        let page = store.list_receipts(2).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.limit, 2);
        assert!(page.truncated);
        assert_eq!(page.receipts.len(), 2);
        assert_eq!(page.receipts[0].procedure_id, "proc-5");
        assert_eq!(page.receipts[1].procedure_id, "proc-4");
    }

    #[test]
    fn t2_run_receipt_store_fails_closed_on_symlinks_corruption_tampering_rename_and_oversize() {
        // (a) Symlinked runs/ dir -> check_ready, record_receipt, list_receipts ALL error.
        {
            let tmp = tempfile::tempdir().unwrap();
            let decoy = tempfile::tempdir().unwrap();
            let engine_dir = tmp.path().join(".2brain").join("engine");
            fs::create_dir_all(&engine_dir).unwrap();
            symlink(decoy.path(), engine_dir.join("runs")).unwrap();
            let store = RunReceiptStore::for_workspace(tmp.path());
            assert!(store.check_ready().is_err());
            assert!(
                store
                    .record_receipt(sample_receipt("sym-dir", "committed", "verified"))
                    .is_err()
            );
            assert!(store.list_receipts(10).is_err());
        }

        // (b) Symlinked .json inside runs/ -> check_ready, list_receipts, and record_receipt fail closed.
        {
            let tmp = tempfile::tempdir().unwrap();
            let outside = tmp.path().join("outside.json");
            let store = RunReceiptStore::for_workspace(tmp.path());
            let saved = store
                .record_receipt(sample_receipt("real-1", "committed", "verified"))
                .unwrap();
            fs::write(&outside, serde_json::to_string(&saved).unwrap()).unwrap();
            let sym_name = format!(
                "{}-{}.json",
                saved.recorded_unix_ms.unwrap() + 10,
                &saved.receipt_sha256[..16]
            );
            symlink(&outside, store.runs_dir().join(&sym_name)).unwrap();
            assert!(store.check_ready().is_err());
            assert!(store.list_receipts(10).is_err());
            assert!(
                store
                    .record_receipt(sample_receipt("real-2", "committed", "verified"))
                    .is_err()
            );
        }

        // (c) Corrupt/truncated JSON -> list_receipts fails closed.
        {
            let tmp = tempfile::tempdir().unwrap();
            let store = RunReceiptStore::for_workspace(tmp.path());
            let saved = store
                .record_receipt(sample_receipt("corrupt-1", "committed", "verified"))
                .unwrap();
            let file_path = store.runs_dir().join(format!(
                "{}-{}.json",
                saved.recorded_unix_ms.unwrap(),
                &saved.receipt_sha256[..16]
            ));
            fs::write(&file_path, "{truncated json").unwrap();
            assert!(store.list_receipts(10).is_err());
        }

        // (d) Tampered receipt (verified_success flipped OR receipt_sha256 mismatch) -> fails closed.
        {
            let tmp = tempfile::tempdir().unwrap();
            let store = RunReceiptStore::for_workspace(tmp.path());
            let mut saved = store
                .record_receipt(sample_receipt("tamper-1", "committed", "failed"))
                .unwrap();
            let file_path = store.runs_dir().join(format!(
                "{}-{}.json",
                saved.recorded_unix_ms.unwrap(),
                &saved.receipt_sha256[..16]
            ));
            saved.verified_success = true;
            fs::write(&file_path, serde_json::to_string_pretty(&saved).unwrap()).unwrap();
            assert!(store.list_receipts(10).is_err());
        }

        // (e) Unexpected / renamed <ts>-<wrong_sha>.json -> fails closed.
        {
            let tmp = tempfile::tempdir().unwrap();
            let store = RunReceiptStore::for_workspace(tmp.path());
            let saved = store
                .record_receipt(sample_receipt("rename-1", "committed", "verified"))
                .unwrap();
            let orig_path = store.runs_dir().join(format!(
                "{}-{}.json",
                saved.recorded_unix_ms.unwrap(),
                &saved.receipt_sha256[..16]
            ));
            let wrong_sha = if saved.receipt_sha256.starts_with('0') {
                "1111111111111111"
            } else {
                "0000000000000000"
            };
            let renamed = store.runs_dir().join(format!(
                "{}-{wrong_sha}.json",
                saved.recorded_unix_ms.unwrap()
            ));
            fs::rename(&orig_path, &renamed).unwrap();
            assert!(store.list_receipts(10).is_err());

            // Also test completely unexpected filename like `rogue.json`.
            fs::remove_file(&renamed).unwrap();
            fs::write(store.runs_dir().join("rogue.json"), "{}").unwrap();
            assert!(store.check_ready().is_err());
            assert!(store.list_receipts(10).is_err());
        }

        // (f) Oversized receipt > 2 MiB -> fails closed.
        {
            let tmp = tempfile::tempdir().unwrap();
            let store = RunReceiptStore::for_workspace(tmp.path());
            let saved = store
                .record_receipt(sample_receipt("big-1", "committed", "verified"))
                .unwrap();
            let file_path = store.runs_dir().join(format!(
                "{}-{}.json",
                saved.recorded_unix_ms.unwrap(),
                &saved.receipt_sha256[..16]
            ));
            let oversized =
                vec![b' '; usize::try_from(MAX_RUN_RECEIPT_FILE_BYTES).expect("u") + 64];
            fs::write(&file_path, oversized).unwrap();
            assert!(store.list_receipts(10).is_err());
        }
    }

    #[test]
    fn b1_nb1_nb5_pre_effect_check_ready_trailing_slash_at_dir_and_pre_lock_validation() {
        struct CountingMemStore {
            writes: Arc<Mutex<Vec<Locator>>>,
        }
        impl WorkspaceStore for CountingMemStore {
            fn commit_verified(
                &self,
                _intent: WriteIntent<CasVerified>,
            ) -> Result<String, StoreError> {
                Err(StoreError::Unsupported("mock".into()))
            }
            fn read_exact(&self, loc: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
                Err(StoreError::NotFound(loc.path.clone()))
            }
            fn create_file(
                &self,
                loc: &Locator,
                content: &str,
                _commit_msg: &str,
            ) -> Result<MutationReceipt, StoreError> {
                self.writes.lock().unwrap().push(loc.clone());
                let bytes = content.as_bytes();
                Ok(MutationReceipt {
                    repo: loc.repo.clone(),
                    path: loc.path.clone(),
                    sha256: RevisionDigest::of_bytes(bytes).to_hex(),
                    hash: WriteGuardHash::of_bytes(bytes).to_hex(),
                    commit: Some("abc".into()),
                })
            }
        }

        // B1: Pre-existing rogue `.json` AND symlinked `.json` inside `runs/` MUST fail
        // `check_ready()` BEFORE step 0 -> zero mutations in `App::run_procedure`.
        for mode in ["rogue", "symlink"] {
            let tmp = tempfile::tempdir().unwrap();
            let store = RunReceiptStore::for_workspace(tmp.path());
            let saved = store
                .record_receipt(sample_receipt("seed", "committed", "verified"))
                .unwrap();
            if mode == "rogue" {
                fs::write(store.runs_dir().join("rogue.json"), "{}").unwrap();
            } else {
                let outside = tmp.path().join("ext.json");
                fs::write(&outside, serde_json::to_string(&saved).unwrap()).unwrap();
                let sym = format!(
                    "{}-{}.json",
                    saved.recorded_unix_ms.unwrap() + 10,
                    &saved.receipt_sha256[..16]
                );
                symlink(&outside, store.runs_dir().join(sym)).unwrap();
            }

            let writes = Arc::new(Mutex::new(Vec::new()));
            let app = App::new(
                CountingMemStore {
                    writes: Arc::clone(&writes),
                },
                VaultSnapshot::empty(),
            )
            .with_run_receipt_store(Arc::new(store));

            let spec = ProcedureSpec {
                schema_version: PROCEDURE_SCHEMA_VERSION.to_owned(),
                id: format!("proc-b1-{mode}"),
                title: "Must fail before step 0".to_owned(),
                required_grants: vec!["mutations".to_owned()],
                dry_run: false,
                steps: vec![ProcedureStep::CreateFile {
                    repo: "vault".to_owned(),
                    path: "notes/must_not_exist.md".to_owned(),
                    content: "should never be written".to_owned(),
                    request_id: None,
                }],
                postconditions: Vec::new(),
            };
            let err = app.run_procedure(&spec, &["mutations"]).unwrap_err();
            assert!(
                !err.is_post_effect(),
                "mode={mode}: B1 must fail pre-effect (not OutcomeUnknown), got: {err}"
            );
            assert!(
                writes.lock().unwrap().is_empty(),
                "mode={mode}: B1 must execute ZERO writes when runs/ has hostile .json"
            );
        }

        // NB1: `RunReceiptStore::at_dir` with trailing `/` on a symlinked directory MUST fail
        // closed across check_ready, record_receipt, and list_receipts (POSIX O_NOFOLLOW guard).
        {
            let tmp = tempfile::tempdir().unwrap();
            let decoy = tempfile::tempdir().unwrap();
            let sym_runs = tmp.path().join("sym_runs");
            symlink(decoy.path(), &sym_runs).unwrap();
            let trailing = PathBuf::from(format!("{}/", sym_runs.display()));
            let store = RunReceiptStore::at_dir(trailing);
            assert!(store.check_ready().is_err());
            assert!(
                store
                    .record_receipt(sample_receipt("nb1-sym", "committed", "verified"))
                    .is_err()
            );
            assert!(store.list_receipts(10).is_err());
        }

        // NB5: Malformed `operation_outcome` or inconsistent `verified_success` (even with
        // recomputed matching `receipt_sha256`) MUST fail BEFORE creating `runs/` or `runs.lock`.
        {
            let tmp = tempfile::tempdir().unwrap();
            let store = RunReceiptStore::for_workspace(tmp.path());

            let mut bad_op = sample_receipt("nb5-bad-op", "committed", "verified");
            bad_op.operation_outcome = "bogus".to_owned();
            bad_op.receipt_sha256 = bad_op.compute_content_sha256();
            assert!(matches!(
                store.record_receipt(bad_op),
                Err(AppError::InvalidArguments(_))
            ));
            assert!(
                !store.runs_dir().exists(),
                "malformed operation_outcome must not create runs/"
            );

            let mut bad_vs = sample_receipt("nb5-bad-vs", "committed", "failed");
            bad_vs.verified_success = true;
            bad_vs.receipt_sha256 = bad_vs.compute_content_sha256();
            assert!(matches!(
                store.record_receipt(bad_vs),
                Err(AppError::InvalidArguments(_))
            ));
            assert!(
                !store.runs_dir().exists(),
                "inconsistent verified_success must not create runs/"
            );
        }
    }

    #[test]
    fn wave52c_run_receipts_inspect_and_quarantine_restores_readiness() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RunReceiptStore::for_workspace(tmp.path());
        let saved = store
            .record_receipt(sample_receipt("good", "committed", "verified"))
            .unwrap();
        fs::write(store.runs_dir().join("rogue.json"), "{bad").unwrap();
        fs::write(
            store.runs_dir().join("1700000000000-0123456789abcdef.json"),
            "{corrupt",
        )
        .unwrap();

        assert!(store.check_ready().is_err());
        let corrupt = store.inspect_corrupt_files().unwrap();
        let moved = store.quarantine_corrupt_files().unwrap();
        store.check_ready().expect("check_ready restored");
        let hist = store.list_receipts(10).unwrap();
        assert_eq!(
            (
                corrupt.len(),
                moved.len(),
                hist.total,
                hist.receipts[0].receipt_sha256 == saved.receipt_sha256,
            ),
            (2, 2, 1, true)
        );
    }
}
