//! Crash-safe, dirfd-confined, CRC-32 framed delta-signature tombstone store
//! (`<member_root>/.2brain/engine/sleep-tombstones.jsonl`, `ADR-0015` / `spec/04` C4).

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::fs_std::FileExt;
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, fstat, fsync, mkdirat, openat, renameat, statat, unlinkat,
};
use serde::{Deserialize, Serialize};
use tb_app::{AppError, MAX_SLEEP_TOMBSTONES, SleepTombstoneRecord, SleepTombstoneStorePort};

use crate::outcome_journal::crc32;

const MAX_TOMBSTONE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const TOMBSTONE_FILE_NAME: &str = "sleep-tombstones.jsonl";
const TOMBSTONE_LOCK_NAME: &str = "sleep-tombstones.lock";
const DIR_OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FramedTombstoneLine {
    crc32: String,
    payload: String,
}

/// Concrete [`SleepTombstoneStorePort`] persisted at `<member_root>/.2brain/engine/sleep-tombstones.jsonl`.
#[derive(Clone, Debug)]
pub struct FileSleepTombstoneStore {
    member_root: PathBuf,
}

fn strip_trailing_slashes(path: PathBuf) -> PathBuf {
    let mut bytes = path.into_os_string().into_vec();
    while bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    PathBuf::from(OsString::from_vec(bytes))
}

impl FileSleepTombstoneStore {
    #[must_use]
    pub fn for_member(member_root: &Path) -> Self {
        Self {
            member_root: strip_trailing_slashes(member_root.to_path_buf()),
        }
    }

    fn open_root_nofollow(&self) -> Result<OwnedFd, AppError> {
        openat(CWD, &self.member_root, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
            AppError::Io(format!(
                "open member root '{}' (O_NOFOLLOW): {e}",
                self.member_root.display()
            ))
        })
    }

    fn open_engine_dir_ro(&self) -> Result<Option<OwnedFd>, AppError> {
        let mut cur = self.open_root_nofollow()?;
        for comp in [".2brain", "engine"] {
            match openat(cur.as_fd(), comp, DIR_OPEN_FLAGS, Mode::empty()) {
                Ok(next) => cur = next,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(e) => {
                    return Err(AppError::Io(format!(
                        "open sleep tombstone dir component '{comp}' (O_NOFOLLOW): {e}"
                    )));
                }
            }
        }
        Ok(Some(cur))
    }

    fn open_engine_dir_create(&self) -> Result<OwnedFd, AppError> {
        let mut cur = self.open_root_nofollow()?;
        for comp in [".2brain", "engine"] {
            cur = open_or_create_component(cur.as_fd(), comp)?;
        }
        Ok(cur)
    }

    fn acquire_lock(&self) -> Result<(OwnedFd, File), AppError> {
        let dir_fd = self.open_engine_dir_create()?;
        let lock_fd = openat(
            dir_fd.as_fd(),
            TOMBSTONE_LOCK_NAME,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| AppError::Io(format!("open {TOMBSTONE_LOCK_NAME}: {e}")))?;
        let lock_file = File::from(lock_fd);
        ensure_regular_file(&lock_file, TOMBSTONE_LOCK_NAME)?;
        lock_file
            .lock_exclusive()
            .map_err(|e| AppError::Io(format!("lock {TOMBSTONE_LOCK_NAME}: {e}")))?;
        verify_lock_inode(dir_fd.as_fd(), &lock_file)?;
        Ok((dir_fd, lock_file))
    }
}

fn ensure_regular_file(file: &File, label: &str) -> Result<(), AppError> {
    let st = fstat(file).map_err(|e| AppError::Io(format!("fstat {label}: {e}")))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(AppError::Io(format!("{label} is not a regular file")));
    }
    Ok(())
}

fn verify_lock_inode(dir_fd: BorrowedFd<'_>, lock_file: &File) -> Result<(), AppError> {
    let fd_st =
        fstat(lock_file).map_err(|e| AppError::Io(format!("fstat {TOMBSTONE_LOCK_NAME}: {e}")))?;
    let path_st = statat(dir_fd, TOMBSTONE_LOCK_NAME, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| AppError::Io(format!("statat {TOMBSTONE_LOCK_NAME}: {e}")))?;
    let is_regular = FileType::from_raw_mode(path_st.st_mode) == FileType::RegularFile;
    let same_inode = fd_st.st_dev == path_st.st_dev && fd_st.st_ino == path_st.st_ino;
    if !is_regular || !same_inode {
        return Err(AppError::Io(format!(
            "{TOMBSTONE_LOCK_NAME} inode changed concurrently while acquiring lock"
        )));
    }
    Ok(())
}

fn open_or_create_component(parent_fd: BorrowedFd<'_>, comp: &str) -> Result<OwnedFd, AppError> {
    match openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::NOENT) => {
            match mkdirat(parent_fd, comp, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => {
                    return Err(AppError::Io(format!(
                        "create sleep tombstone dir component '{comp}': {e}"
                    )));
                }
            }
            openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
                AppError::Io(format!("open sleep tombstone dir component '{comp}': {e}"))
            })
        }
        Err(e) => Err(AppError::Io(format!(
            "open sleep tombstone dir component '{comp}' (O_NOFOLLOW): {e}"
        ))),
    }
}

fn check_regular_if_present(dir_fd: BorrowedFd<'_>, name: &str) -> Result<(), AppError> {
    match statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => Ok(()),
        Ok(_) => Err(AppError::Io(format!("{name} is not a regular file"))),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(e) => Err(AppError::Io(format!("statat {name}: {e}"))),
    }
}

fn is_lower_hex_8(s: &str) -> bool {
    s.len() == 8
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_framed_line(line: &str, line_num: usize) -> Result<SleepTombstoneRecord, AppError> {
    let framed: FramedTombstoneLine = serde_json::from_str(line).map_err(|e| {
        AppError::Io(format!(
            "corrupt {TOMBSTONE_FILE_NAME} line {line_num}: {e}"
        ))
    })?;
    if !is_lower_hex_8(&framed.crc32) {
        return Err(AppError::Io(format!(
            "corrupt {TOMBSTONE_FILE_NAME} line {line_num}: malformed crc32 field"
        )));
    }
    let expected = format!("{:08x}", crc32(framed.payload.as_bytes()));
    if framed.crc32 != expected {
        return Err(AppError::Io(format!(
            "corrupt {TOMBSTONE_FILE_NAME} line {line_num}: CRC-32 mismatch (got {}, expected {expected})",
            framed.crc32
        )));
    }
    let record: SleepTombstoneRecord = serde_json::from_str(&framed.payload).map_err(|e| {
        AppError::Io(format!(
            "corrupt {TOMBSTONE_FILE_NAME} line {line_num} payload: {e}"
        ))
    })?;
    record.validate().map_err(|e| {
        AppError::Io(format!(
            "invalid {TOMBSTONE_FILE_NAME} line {line_num} record: {e}"
        ))
    })?;
    Ok(record)
}

fn encode_framed_line(record: &SleepTombstoneRecord) -> Result<String, AppError> {
    let payload = serde_json::to_string(record)
        .map_err(|e| AppError::Io(format!("serialize sleep tombstone payload: {e}")))?;
    let framed = FramedTombstoneLine {
        crc32: format!("{:08x}", crc32(payload.as_bytes())),
        payload,
    };
    let mut line = serde_json::to_string(&framed)
        .map_err(|e| AppError::Io(format!("serialize sleep tombstone frame: {e}")))?;
    line.push('\n');
    Ok(line)
}

fn read_bounded_tombstone_bytes(dir_fd: BorrowedFd<'_>) -> Result<Option<Vec<u8>>, AppError> {
    let fd = match openat(
        dir_fd,
        TOMBSTONE_FILE_NAME,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => {
            return Err(AppError::Io(format!(
                "open {TOMBSTONE_FILE_NAME} (O_NOFOLLOW): {e}"
            )));
        }
    };
    let file = File::from(fd);
    ensure_regular_file(&file, TOMBSTONE_FILE_NAME)?;
    let mut bytes = Vec::new();
    file.take(MAX_TOMBSTONE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| AppError::Io(format!("read {TOMBSTONE_FILE_NAME}: {e}")))?;
    if (bytes.len() as u64) > MAX_TOMBSTONE_FILE_BYTES {
        return Err(AppError::Io(format!(
            "{TOMBSTONE_FILE_NAME} exceeds {MAX_TOMBSTONE_FILE_BYTES}-byte limit"
        )));
    }
    Ok(Some(bytes))
}

fn parse_verified_tombstone_bytes(bytes: &[u8]) -> Result<Vec<SleepTombstoneRecord>, AppError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.ends_with(b"\n") {
        return Err(AppError::Io(format!(
            "{TOMBSTONE_FILE_NAME} is missing trailing newline"
        )));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|e| AppError::Io(format!("{TOMBSTONE_FILE_NAME} invalid UTF-8: {e}")))?;
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(decode_framed_line(trimmed, idx + 1)?);
        if out.len() > MAX_SLEEP_TOMBSTONES {
            return Err(AppError::Io(format!(
                "{TOMBSTONE_FILE_NAME} exceeds {MAX_SLEEP_TOMBSTONES}-record cap"
            )));
        }
    }
    Ok(out)
}

fn read_verified_tombstones_from_dir(
    dir_fd: BorrowedFd<'_>,
) -> Result<Vec<SleepTombstoneRecord>, AppError> {
    let Some(bytes) = read_bounded_tombstone_bytes(dir_fd)? else {
        return Ok(Vec::new());
    };
    parse_verified_tombstone_bytes(&bytes)
}

fn unique_temp_tombstone_name() -> String {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(".sleep-tombstones-{}-{nanos}-{seq}.tmp", std::process::id())
}

fn atomic_publish_tombstones(
    dir_fd: BorrowedFd<'_>,
    records: &[SleepTombstoneRecord],
) -> Result<(), AppError> {
    let mut out = String::new();
    for rec in records {
        out.push_str(&encode_framed_line(rec)?);
    }
    if (out.len() as u64) > MAX_TOMBSTONE_FILE_BYTES {
        return Err(AppError::Io(format!(
            "{TOMBSTONE_FILE_NAME} would exceed {MAX_TOMBSTONE_FILE_BYTES}-byte limit"
        )));
    }
    check_regular_if_present(dir_fd, TOMBSTONE_FILE_NAME)?;

    let tmp_name = unique_temp_tombstone_name();
    let fd = openat(
        dir_fd,
        tmp_name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| AppError::Io(format!("create temp tombstone file '{tmp_name}': {e}")))?;
    let mut file = File::from(fd);
    if let Err(err) = file
        .write_all(out.as_bytes())
        .and_then(|()| file.sync_all())
    {
        let _ = unlinkat(dir_fd, tmp_name.as_str(), AtFlags::empty());
        return Err(AppError::Io(format!("write temp tombstone file: {err}")));
    }
    drop(file);
    if let Err(err) = renameat(dir_fd, tmp_name.as_str(), dir_fd, TOMBSTONE_FILE_NAME) {
        let _ = unlinkat(dir_fd, tmp_name.as_str(), AtFlags::empty());
        return Err(AppError::Io(format!("rename temp tombstone file: {err}")));
    }
    fsync(dir_fd).map_err(|e| AppError::Io(format!("fsync sleep tombstone dir: {e}")))
}

impl SleepTombstoneStorePort for FileSleepTombstoneStore {
    fn check_ready(&self) -> Result<(), AppError> {
        let Some(dir_fd) = self.open_engine_dir_ro()? else {
            return Ok(());
        };
        check_regular_if_present(dir_fd.as_fd(), TOMBSTONE_LOCK_NAME)?;
        let _ = read_verified_tombstones_from_dir(dir_fd.as_fd())?;
        Ok(())
    }

    fn load_tombstones(&self) -> Result<Vec<SleepTombstoneRecord>, AppError> {
        let Some(dir_fd) = self.open_engine_dir_ro()? else {
            return Ok(Vec::new());
        };
        check_regular_if_present(dir_fd.as_fd(), TOMBSTONE_LOCK_NAME)?;
        read_verified_tombstones_from_dir(dir_fd.as_fd())
    }

    fn record_tombstone(&self, record: SleepTombstoneRecord) -> Result<(), AppError> {
        record.validate().map_err(AppError::InvalidArguments)?;
        let (dir_fd, _lock) = self.acquire_lock()?;
        let mut records = read_verified_tombstones_from_dir(dir_fd.as_fd())?;
        records.retain(|r| r.key != record.key);
        records.push(record);
        if records.len() > MAX_SLEEP_TOMBSTONES {
            let excess = records.len() - MAX_SLEEP_TOMBSTONES;
            records.drain(0..excess);
        }
        atomic_publish_tombstones(dir_fd.as_fd(), &records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tb_app::{SLEEP_TOMBSTONE_SCHEMA_VERSION, SleepTombstoneKey};

    fn sample_rec(sig: &str, ts: u64) -> SleepTombstoneRecord {
        SleepTombstoneRecord {
            schema_version: SLEEP_TOMBSTONE_SCHEMA_VERSION.to_owned(),
            key: SleepTombstoneKey::ErrorSignature {
                error_signature: sig.to_owned(),
            },
            reason: "noise error".to_owned(),
            cycle_id: Some("cycle-01".to_owned()),
            recorded_unix_ms: ts,
        }
    }

    #[test]
    fn sleep_tombstone_store_roundtrips_detects_crc_tampering_and_refuses_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        // Trailing slash on member_root must be stripped cleanly.
        let with_slash = PathBuf::from(format!("{}/", tmp.path().display()));
        let store = FileSleepTombstoneStore::for_member(&with_slash);

        assert!(store.check_ready().is_ok());
        assert!(store.load_tombstones().unwrap().is_empty());
        assert!(!tmp.path().join(".2brain").exists());

        let r1 = sample_rec("ECONNREFUSED:8080", 1_700_000_000_001);
        store.record_tombstone(r1.clone()).unwrap();
        assert!(store.contains_key(&r1.key).unwrap());

        // Missing trailing newline fails closed.
        let path = tmp.path().join(".2brain/engine/sleep-tombstones.jsonl");
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, raw.trim_end_matches('\n')).unwrap();
        assert!(store.load_tombstones().is_err());

        // Extra unauthenticated outer JSON field fails closed.
        let extra = raw.replacen("}", ",\"extra\":1}", 1);
        std::fs::write(&path, extra).unwrap();
        assert!(store.load_tombstones().is_err());

        // Bit-flip in payload fails CRC-32 closed.
        let tampered = raw.replacen("noise error", "noise errox", 1);
        std::fs::write(&path, tampered).unwrap();
        assert!(store.check_ready().is_err());

        // Symlinked file & symlinked lock both fail closed.
        std::fs::remove_file(&path).unwrap();
        symlink(tmp.path().join("outside.jsonl"), &path).unwrap();
        assert!(store.check_ready().is_err());
        assert!(store.record_tombstone(sample_rec("EPIPE", 2)).is_err());
        std::fs::remove_file(&path).unwrap();

        let lock_path = tmp.path().join(".2brain/engine/sleep-tombstones.lock");
        std::fs::remove_file(&lock_path).unwrap();
        symlink(tmp.path().join("outside.lock"), &lock_path).unwrap();
        assert!(store.check_ready().is_err());
    }

    #[test]
    fn sleep_tombstone_store_enforces_2000_fifo_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileSleepTombstoneStore::for_member(tmp.path());
        let dir_fd = store.open_engine_dir_create().unwrap();
        let seed: Vec<SleepTombstoneRecord> = (0..MAX_SLEEP_TOMBSTONES)
            .map(|i| sample_rec(&format!("ERR-{i:04}"), i as u64))
            .collect();
        atomic_publish_tombstones(dir_fd.as_fd(), &seed).unwrap();
        assert_eq!(store.load_tombstones().unwrap().len(), MAX_SLEEP_TOMBSTONES);

        // Recording #2001 evicts oldest (`ERR-0000`) and retains newest `MAX_SLEEP_TOMBSTONES`.
        store
            .record_tombstone(sample_rec("ERR-NEW", 99_999))
            .unwrap();
        let after = store.load_tombstones().unwrap();
        assert_eq!(after.len(), MAX_SLEEP_TOMBSTONES);
        assert!(!after.iter().any(|r| r.key == sample_rec("ERR-0000", 0).key));
        assert!(after.iter().any(|r| r.key == sample_rec("ERR-NEW", 0).key));
    }
}
