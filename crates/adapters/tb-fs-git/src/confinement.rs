//! Zero-TOCTOU dirfd/`O_NOFOLLOW` confinement, confined byte reads,
//! atomic temp-file writes, symlink checks, and interprocess `write.lock`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use fs4::fs_std::FileExt;
use rustix::fs::{
    AtFlags, Mode, OFlags, fsync, mkdirat, open, openat, readlinkat, renameat, statat, unlinkat,
};
use rustix::io::Errno;
use tb_app::StoreError;
use tb_contracts::{Locator, RevisionDigest, WriteGuardHash};

use crate::FsError;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct WorkspaceWriteLock<'a> {
    _in_proc: std::sync::MutexGuard<'a, ()>,
    _file_lock: fs::File,
}

/// Acquire BOTH the in-process mutex and the interprocess `fs4` lock on `<root>/.2brain/engine/write.lock`.
pub(crate) fn acquire_workspace_write_lock<'a>(
    in_proc_mutex: &'a Mutex<()>,
    canonical_root: &Path,
) -> Result<WorkspaceWriteLock<'a>, StoreError> {
    let in_proc = in_proc_mutex
        .lock()
        .map_err(|_| StoreError::Io("workspace write lock poisoned".into()))?;
    let engine_dir = canonical_root.join(".2brain").join("engine");
    fs::create_dir_all(&engine_dir)
        .map_err(|e| StoreError::Io(format!("{}: {e}", engine_dir.display())))?;
    let lock_path = engine_dir.join("write.lock");
    if let Ok(meta) = fs::symlink_metadata(&lock_path)
        && meta.file_type().is_symlink()
    {
        return Err(StoreError::SymlinkEscape(lock_path.display().to_string()));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| StoreError::Io(format!("{}: {e}", lock_path.display())))?;
    file.lock_exclusive()
        .map_err(|e| StoreError::Io(format!("lock_exclusive {}: {e}", lock_path.display())))?;
    Ok(WorkspaceWriteLock {
        _in_proc: in_proc,
        _file_lock: file,
    })
}

pub(crate) fn verify_live_cas(
    canonical_root: &Path,
    target: &Path,
    locator: &Locator,
    expected_hash: &str,
) -> Result<Vec<u8>, StoreError> {
    let bytes = match confined_read_bytes(canonical_root, target) {
        Ok(Some(b)) => b,
        Ok(None) => {
            return Err(StoreError::NotFound(format!(
                "{}/{}",
                locator.repo, locator.path
            )));
        }
        Err(FsError::SymlinkEscape(p)) => {
            return Err(StoreError::SymlinkEscape(p.display().to_string()));
        }
        Err(FsError::Io { path, source }) => {
            return Err(StoreError::Io(format!("{}: {source}", path.display())));
        }
        Err(FsError::InvalidGitRef(msg)) => {
            return Err(StoreError::InvalidEdit(msg));
        }
    };
    let live_guard = WriteGuardHash::of_bytes(&bytes).to_hex();
    let live_sha = RevisionDigest::of_bytes(&bytes).to_hex();
    let expected_norm = expected_hash
        .strip_prefix("sha256:")
        .unwrap_or(expected_hash);
    if expected_norm != live_guard && !expected_norm.eq_ignore_ascii_case(&live_sha) {
        return Err(StoreError::CasMismatch(format!(
            "expected_hash '{expected_hash}' does not match current file guard '{live_guard}'"
        )));
    }
    Ok(bytes)
}

/// Open the parent directory of `rel_path` strictly via `openat(..., O_NOFOLLOW | O_DIRECTORY)`
/// starting from `canonical_root`, optionally creating missing subdirectories via `mkdirat`.
pub(crate) fn open_confined_parent_dir(
    canonical_root: &Path,
    rel_path: &str,
    create_parents: bool,
) -> Result<(OwnedFd, OsString), StoreError> {
    let mut comps: Vec<OsString> = Vec::new();
    for comp in Path::new(rel_path).components() {
        match comp {
            Component::Normal(seg) => comps.push(seg.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(StoreError::SymlinkEscape(rel_path.to_owned()));
            }
        }
    }
    let Some(file_name) = comps.pop() else {
        return Err(StoreError::InvalidEdit("empty target path".to_owned()));
    };
    let mut cur_fd: OwnedFd = open(
        canonical_root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| StoreError::Io(format!("open root {}: {e}", canonical_root.display())))?;

    for dir_seg in comps {
        match openat(
            &cur_fd,
            dir_seg.as_os_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(next_fd) => cur_fd = next_fd,
            Err(Errno::NOENT) if create_parents => {
                match mkdirat(
                    &cur_fd,
                    dir_seg.as_os_str(),
                    Mode::from_bits_truncate(0o755),
                ) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => {
                        return Err(StoreError::Io(format!(
                            "mkdirat {}: {e}",
                            dir_seg.to_string_lossy()
                        )));
                    }
                }
                cur_fd = openat(
                    &cur_fd,
                    dir_seg.as_os_str(),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|errno| {
                    if matches!(errno, Errno::LOOP | Errno::NOTDIR) {
                        StoreError::SymlinkEscape(rel_path.to_owned())
                    } else {
                        StoreError::Io(format!(
                            "openat created dir {}: {errno}",
                            dir_seg.to_string_lossy()
                        ))
                    }
                })?;
            }
            Err(Errno::LOOP | Errno::NOTDIR) => {
                return Err(StoreError::SymlinkEscape(rel_path.to_owned()));
            }
            Err(Errno::NOENT) => return Err(StoreError::NotFound(rel_path.to_owned())),
            Err(errno) => {
                return Err(StoreError::Io(format!(
                    "openat dir {}: {errno}",
                    dir_seg.to_string_lossy()
                )));
            }
        }
    }
    Ok((cur_fd, file_name))
}

pub(crate) fn reject_symlink_leaf(
    parent_fd: &OwnedFd,
    file_name: &OsString,
) -> Result<(), StoreError> {
    if let Ok(st) = statat(parent_fd, file_name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)
        && (st.st_mode & 0o170000) == 0o120000
    {
        return Err(StoreError::SymlinkEscape(
            file_name.to_string_lossy().into_owned(),
        ));
    }
    Ok(())
}

/// Zero-TOCTOU atomic write strictly inside an already-opened confined parent directory FD.
pub(crate) fn atomic_write_in_dirfd(
    parent_fd: &OwnedFd,
    file_name: &OsString,
    bytes: &[u8],
) -> Result<(), StoreError> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = OsString::from(format!(".2brain-write-{}-{seq}.tmp", std::process::id()));
    let fd = openat(
        parent_fd,
        tmp_name.as_os_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_bits_truncate(0o644),
    )
    .map_err(|e| StoreError::Io(format!("openat temp file: {e}")))?;
    let mut file = fs::File::from(fd);
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = unlinkat(parent_fd, tmp_name.as_os_str(), AtFlags::empty());
        return Err(StoreError::Io(format!("write/sync temp file: {err}")));
    }
    drop(file);
    if let Err(err) = renameat(
        parent_fd,
        tmp_name.as_os_str(),
        parent_fd,
        file_name.as_os_str(),
    ) {
        let _ = unlinkat(parent_fd, tmp_name.as_os_str(), AtFlags::empty());
        return Err(StoreError::Io(format!("renameat temp file: {err}")));
    }
    let _ = fsync(parent_fd);
    Ok(())
}

pub(crate) fn rel_posix_path(canonical_root: &Path, path: &Path) -> String {
    path.strip_prefix(canonical_root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub(crate) fn is_confined(canonical_root: &Path, path: &Path) -> Result<bool, FsError> {
    match fs::canonicalize(path) {
        Ok(real) => Ok(real.starts_with(canonical_root)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(FsError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

pub(crate) fn confined_dir(canonical_root: &Path, path: &Path) -> Result<Option<PathBuf>, FsError> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(FsError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
        Ok(_) => {}
    }
    match fs::canonicalize(path) {
        Ok(real) if real.starts_with(canonical_root) && real.is_dir() => Ok(Some(real)),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(FsError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Read a file via dirfd-relative `openat(..., O_NOFOLLOW)` starting from `canonical_root`,
/// eliminating TOCTOU path-replacement windows between confinement validation and reading.
pub(crate) fn confined_read_bytes(
    canonical_root: &Path,
    path: &Path,
) -> Result<Option<Vec<u8>>, FsError> {
    Ok(confined_read_bytes_with_symlink(canonical_root, path)?.map(|(bytes, _)| bytes))
}

/// Same as [`confined_read_bytes`], also returning `true` iff any symlink hop was traversed during
/// the confined dirfd walk (zero extra pathname `lstat` syscall or TOCTOU window, Rule #1).
pub(crate) fn confined_read_bytes_with_symlink(
    canonical_root: &Path,
    path: &Path,
) -> Result<Option<(Vec<u8>, bool)>, FsError> {
    const MAX_SYMLINK_HOPS: usize = 16;

    let Ok(rel) = path.strip_prefix(canonical_root) else {
        return Err(FsError::SymlinkEscape(path.to_path_buf()));
    };
    let root_fd: OwnedFd = open(
        canonical_root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| FsError::Io {
        path: canonical_root.to_path_buf(),
        source: std::io::Error::from_raw_os_error(errno.raw_os_error()),
    })?;

    let mut queue: VecDeque<OsString> = VecDeque::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => queue.push_back(seg.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(FsError::SymlinkEscape(path.to_path_buf()));
            }
        }
    }
    if queue.is_empty() {
        return Ok(None);
    }

    let mut dir_stack: Vec<OwnedFd> = Vec::new();
    let mut hops = 0usize;

    while let Some(seg) = queue.pop_front() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            if dir_stack.pop().is_none() {
                return Err(FsError::SymlinkEscape(path.to_path_buf()));
            }
            continue;
        }
        let cur_fd = dir_stack.last().map_or(root_fd.as_fd(), OwnedFd::as_fd);
        let is_last = queue.is_empty();

        if !is_last {
            match openat(
                cur_fd,
                seg.as_os_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(child_fd) => dir_stack.push(child_fd),
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    match readlinkat(cur_fd, seg.as_os_str(), Vec::new()) {
                        Ok(target_cstr) => {
                            hops += 1;
                            if hops > MAX_SYMLINK_HOPS {
                                return Err(FsError::SymlinkEscape(path.to_path_buf()));
                            }
                            let target_os = std::ffi::OsStr::from_bytes(target_cstr.as_bytes());
                            expand_confined_symlink(
                                canonical_root,
                                Path::new(target_os),
                                path,
                                &mut dir_stack,
                                &mut queue,
                            )?;
                        }
                        Err(Errno::INVAL) => return Ok(None),
                        Err(Errno::NOENT) => return Ok(None),
                        Err(errno) => {
                            return Err(FsError::Io {
                                path: path.to_path_buf(),
                                source: std::io::Error::from_raw_os_error(errno.raw_os_error()),
                            });
                        }
                    }
                }
                Err(errno) => {
                    return Err(FsError::Io {
                        path: path.to_path_buf(),
                        source: std::io::Error::from_raw_os_error(errno.raw_os_error()),
                    });
                }
            }
        } else {
            match openat(
                cur_fd,
                seg.as_os_str(),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            ) {
                Ok(fd) => {
                    let mut file = fs::File::from(fd);
                    let meta = file.metadata().map_err(|source| FsError::Io {
                        path: path.to_path_buf(),
                        source,
                    })?;
                    if !meta.is_file() {
                        return Ok(None);
                    }
                    let mut buf = Vec::with_capacity(meta.len() as usize);
                    file.read_to_end(&mut buf).map_err(|source| FsError::Io {
                        path: path.to_path_buf(),
                        source,
                    })?;
                    return Ok(Some((buf, hops > 0)));
                }
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::LOOP) => {
                    let target_cstr =
                        readlinkat(cur_fd, seg.as_os_str(), Vec::new()).map_err(|errno| {
                            FsError::Io {
                                path: path.to_path_buf(),
                                source: std::io::Error::from_raw_os_error(errno.raw_os_error()),
                            }
                        })?;
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return Err(FsError::SymlinkEscape(path.to_path_buf()));
                    }
                    let target_os = std::ffi::OsStr::from_bytes(target_cstr.as_bytes());
                    expand_confined_symlink(
                        canonical_root,
                        Path::new(target_os),
                        path,
                        &mut dir_stack,
                        &mut queue,
                    )?;
                }
                Err(errno) => {
                    return Err(FsError::Io {
                        path: path.to_path_buf(),
                        source: std::io::Error::from_raw_os_error(errno.raw_os_error()),
                    });
                }
            }
        }
    }
    Ok(None)
}

fn expand_confined_symlink(
    canonical_root: &Path,
    target: &Path,
    orig_path: &Path,
    dir_stack: &mut Vec<OwnedFd>,
    queue: &mut VecDeque<OsString>,
) -> Result<(), FsError> {
    let mut prefix: Vec<OsString> = Vec::new();
    if target.is_absolute() {
        let Ok(stripped) = target.strip_prefix(canonical_root) else {
            return Err(FsError::SymlinkEscape(orig_path.to_path_buf()));
        };
        dir_stack.clear();
        for comp in stripped.components() {
            match comp {
                Component::Normal(s) => prefix.push(s.to_os_string()),
                Component::ParentDir => prefix.push(OsString::from("..")),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => {
                    return Err(FsError::SymlinkEscape(orig_path.to_path_buf()));
                }
            }
        }
    } else {
        for comp in target.components() {
            match comp {
                Component::Normal(s) => prefix.push(s.to_os_string()),
                Component::ParentDir => prefix.push(OsString::from("..")),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => {
                    return Err(FsError::SymlinkEscape(orig_path.to_path_buf()));
                }
            }
        }
    }
    for seg in prefix.into_iter().rev() {
        queue.push_front(seg);
    }
    Ok(())
}
