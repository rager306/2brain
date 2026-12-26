//! Crash-safe, dirfd-confined durable [`FeedbackEventRecord`] JSONL store
//! (`<workspace>/.2brain/engine/feedback-events.jsonl`).
//!
//! Security & durability invariants:
//! - Zero `unsafe` code.
//! - Read-only `load_events()` traverses existing directories via `O_NOFOLLOW` and returns
//!   `Ok(Vec::new())` strictly on `ENOENT` (zero disk writes).
//! - Fails closed on symlinks, non-regular files, oversized (`> 16 MiB`) logs, missing trailing
//!   newlines, or malformed JSONL lines (Rule #13).
//! - Writes acquire an exclusive file lock on `feedback.lock` verified by `(st_dev, st_ino)`.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, fstat, fsync, mkdirat, openat, statat};
use tb_app::{AppError, FeedbackEventRecord, FeedbackStorePort};

const MAX_FEEDBACK_FILE_BYTES: u64 = 16 * 1024 * 1024;
const DIR_OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

/// Concrete [`FeedbackStorePort`] persisted at `<workspace>/.2brain/engine/feedback-events.jsonl`.
#[derive(Clone, Debug)]
pub struct FileFeedbackStore {
    workspace_root: PathBuf,
}

fn strip_trailing_slashes(path: PathBuf) -> PathBuf {
    let mut bytes = path.into_os_string().into_vec();
    while bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    PathBuf::from(OsString::from_vec(bytes))
}

impl FileFeedbackStore {
    #[must_use]
    pub fn for_workspace(workspace_root: &Path) -> Self {
        Self {
            workspace_root: strip_trailing_slashes(workspace_root.to_path_buf()),
        }
    }

    fn open_engine_dir_ro(&self) -> Result<Option<OwnedFd>, AppError> {
        let mut cur =
            openat(CWD, &self.workspace_root, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
                AppError::Io(format!(
                    "open workspace root '{}' (O_NOFOLLOW): {e}",
                    self.workspace_root.display()
                ))
            })?;
        for comp in [".2brain", "engine"] {
            match openat(cur.as_fd(), comp, DIR_OPEN_FLAGS, Mode::empty()) {
                Ok(next) => cur = next,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(e) => {
                    return Err(AppError::Io(format!(
                        "open feedback store component '{comp}' (O_NOFOLLOW): {e}"
                    )));
                }
            }
        }
        Ok(Some(cur))
    }

    fn open_engine_dir_create(&self) -> Result<OwnedFd, AppError> {
        let mut cur =
            openat(CWD, &self.workspace_root, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
                AppError::Io(format!(
                    "open workspace root '{}' (O_NOFOLLOW): {e}",
                    self.workspace_root.display()
                ))
            })?;
        for comp in [".2brain", "engine"] {
            cur = open_or_create_component(cur.as_fd(), comp)?;
        }
        Ok(cur)
    }

    fn acquire_lock(&self) -> Result<(OwnedFd, File), AppError> {
        let dir_fd = self.open_engine_dir_create()?;
        let lock_fd = openat(
            dir_fd.as_fd(),
            "feedback.lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| AppError::Io(format!("open feedback.lock: {e}")))?;
        let lock_file = File::from(lock_fd);
        let pre_st =
            fstat(&lock_file).map_err(|e| AppError::Io(format!("fstat feedback.lock: {e}")))?;
        if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile {
            return Err(AppError::Io("feedback.lock is not a regular file".into()));
        }
        lock_file
            .lock()
            .map_err(|e| AppError::Io(format!("lock feedback.lock: {e}")))?;
        let fd_st =
            fstat(&lock_file).map_err(|e| AppError::Io(format!("fstat feedback.lock: {e}")))?;
        let path_st = statat(dir_fd.as_fd(), "feedback.lock", AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| AppError::Io(format!("statat feedback.lock: {e}")))?;
        let is_regular = FileType::from_raw_mode(path_st.st_mode) == FileType::RegularFile;
        let same_inode = fd_st.st_dev == path_st.st_dev && fd_st.st_ino == path_st.st_ino;
        if !is_regular || !same_inode {
            return Err(AppError::Io(
                "feedback.lock inode changed concurrently while acquiring lock".into(),
            ));
        }
        Ok((dir_fd, lock_file))
    }
}

fn open_or_create_component(parent_fd: BorrowedFd<'_>, comp: &str) -> Result<OwnedFd, AppError> {
    match openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::NOENT) => {
            match mkdirat(parent_fd, comp, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => {
                    return Err(AppError::Io(format!(
                        "create feedback dir component '{comp}': {e}"
                    )));
                }
            }
            openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty())
                .map_err(|e| AppError::Io(format!("open feedback dir component '{comp}': {e}")))
        }
        Err(e) => Err(AppError::Io(format!(
            "open feedback dir component '{comp}' (O_NOFOLLOW): {e}"
        ))),
    }
}

fn read_verified_events(file: File) -> Result<Vec<FeedbackEventRecord>, AppError> {
    let st = fstat(&file).map_err(|e| AppError::Io(format!("fstat feedback-events.jsonl: {e}")))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(AppError::Io(
            "feedback-events.jsonl is not a regular file".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_FEEDBACK_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| AppError::Io(format!("read feedback-events.jsonl: {e}")))?;
    if (bytes.len() as u64) > MAX_FEEDBACK_FILE_BYTES {
        return Err(AppError::Io(format!(
            "feedback-events.jsonl exceeds {MAX_FEEDBACK_FILE_BYTES}-byte limit"
        )));
    }
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.ends_with(b"\n") {
        return Err(AppError::Io(
            "feedback-events.jsonl is missing trailing newline".into(),
        ));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|e| AppError::Io(format!("feedback-events.jsonl invalid UTF-8: {e}")))?;
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: FeedbackEventRecord = serde_json::from_str(trimmed).map_err(|e| {
            AppError::Io(format!(
                "corrupt feedback-events.jsonl line {}: {e}",
                idx + 1
            ))
        })?;
        out.push(rec);
    }
    Ok(out)
}

impl FeedbackStorePort for FileFeedbackStore {
    fn load_events(&self) -> Result<Vec<FeedbackEventRecord>, AppError> {
        let Some(dir_fd) = self.open_engine_dir_ro()? else {
            return Ok(Vec::new());
        };
        let fd = match openat(
            dir_fd.as_fd(),
            "feedback-events.jsonl",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(Vec::new()),
            Err(e) => {
                return Err(AppError::Io(format!(
                    "open feedback-events.jsonl (O_NOFOLLOW): {e}"
                )));
            }
        };
        read_verified_events(File::from(fd))
    }

    fn append_event(&self, event: &FeedbackEventRecord) -> Result<(), AppError> {
        let (dir_fd, _lock) = self.acquire_lock()?;
        let fd = openat(
            dir_fd.as_fd(),
            "feedback-events.jsonl",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o644),
        )
        .map_err(|e| AppError::Io(format!("open feedback-events.jsonl for append: {e}")))?;
        let mut file = File::from(fd);
        let st =
            fstat(&file).map_err(|e| AppError::Io(format!("fstat feedback-events.jsonl: {e}")))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(AppError::Io(
                "feedback-events.jsonl is not a regular file".into(),
            ));
        }
        if st.st_size > 0 {
            file.seek(SeekFrom::End(-1))
                .map_err(|e| AppError::Io(format!("seek feedback-events.jsonl tail: {e}")))?;
            let mut last = [0u8; 1];
            file.read_exact(&mut last)
                .map_err(|e| AppError::Io(format!("read feedback-events.jsonl tail: {e}")))?;
            if last[0] != b'\n' {
                return Err(AppError::Io(
                    "feedback-events.jsonl is missing trailing newline before append".into(),
                ));
            }
        }
        file.seek(SeekFrom::End(0))
            .map_err(|e| AppError::Io(format!("seek feedback-events.jsonl EOF: {e}")))?;
        let mut line = serde_json::to_string(event)
            .map_err(|e| AppError::Io(format!("serialize feedback event: {e}")))?;
        line.push('\n');
        let next_size = st
            .st_size
            .max(0)
            .cast_unsigned()
            .saturating_add(line.len() as u64);
        if next_size > MAX_FEEDBACK_FILE_BYTES {
            return Err(AppError::Io(format!(
                "feedback-events.jsonl would exceed {MAX_FEEDBACK_FILE_BYTES}-byte limit"
            )));
        }
        file.write_all(line.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| AppError::Io(format!("write feedback-events.jsonl: {e}")))?;
        let _ = fsync(dir_fd.as_fd());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tb_contracts::Locator;

    #[test]
    fn feedback_store_roundtrips_is_ro_on_enoent_and_fails_closed_on_corrupt_or_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileFeedbackStore::for_workspace(tmp.path());

        assert!(store.load_events().unwrap().is_empty());
        assert!(!tmp.path().join(".2brain").exists());

        let ev = FeedbackEventRecord {
            query: "backoff jitter".into(),
            selected: Locator::new("vault", "patterns/backoff.md").unwrap(),
            skipped_above: vec![Locator::new("vault", "daily/old.md").unwrap()],
            recorded_unix_ms: 1_700_000_000_000,
        };
        store.append_event(&ev).unwrap();
        let loaded = store.load_events().unwrap();
        assert_eq!(loaded, vec![ev]);

        // Corrupt line must fail closed.
        let path = tmp.path().join(".2brain/engine/feedback-events.jsonl");
        let mut raw = std::fs::read_to_string(&path).unwrap();
        raw.push_str("{corrupt\n");
        std::fs::write(&path, raw).unwrap();
        assert!(store.load_events().is_err());

        // Symlinked file must fail closed on both load and append.
        std::fs::remove_file(&path).unwrap();
        symlink(tmp.path().join("outside.jsonl"), &path).unwrap();
        assert!(store.load_events().is_err());
        let ev2 = FeedbackEventRecord {
            query: "other".into(),
            selected: Locator::new("vault", "a.md").unwrap(),
            skipped_above: Vec::new(),
            recorded_unix_ms: 2,
        };
        assert!(store.append_event(&ev2).is_err());
    }
}
