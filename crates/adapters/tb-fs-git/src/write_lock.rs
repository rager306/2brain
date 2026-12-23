//! Zero-TOCTOU interprocess workspace write lock (`<root>/.2brain/engine/write.lock`).

use std::ffi::OsString;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Mutex;

use fs4::fs_std::FileExt;
use rustix::fs::{AtFlags, Mode, OFlags, fstat, fsync, openat, statat};
use rustix::io::Errno;
use tb_app::StoreError;

use crate::confinement::open_confined_parent_dir;

/// Guard holding both the in-process mutex and the interprocess `fs4` exclusive lock.
pub struct WorkspaceWriteLock<'a> {
    _in_proc: std::sync::MutexGuard<'a, ()>,
    _file_lock: fs::File,
}

fn open_lock_file_nofollow(
    engine_fd: &OwnedFd,
    lock_name: &OsString,
    lock_display: &Path,
) -> Result<fs::File, StoreError> {
    let existed = statat(engine_fd, lock_name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW).is_ok();
    let lock_fd = openat(
        engine_fd,
        lock_name.as_os_str(),
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| {
        if e == Errno::LOOP {
            StoreError::SymlinkEscape(lock_display.display().to_string())
        } else {
            StoreError::Io(format!("openat {}: {e}", lock_display.display()))
        }
    })?;
    let file = fs::File::from(lock_fd);
    let meta = file
        .metadata()
        .map_err(|e| StoreError::Io(format!("metadata {}: {e}", lock_display.display())))?;
    if !meta.file_type().is_file() {
        return Err(StoreError::SymlinkEscape(
            lock_display.display().to_string(),
        ));
    }
    if !existed {
        fsync(engine_fd)
            .map_err(|e| StoreError::Io(format!("fsync {}: {e}", lock_display.display())))?;
    }
    Ok(file)
}

fn verify_locked_inode(
    engine_fd: &OwnedFd,
    lock_name: &OsString,
    file: &fs::File,
    lock_display: &Path,
) -> Result<(), StoreError> {
    let fd_stat = fstat(file)
        .map_err(|e| StoreError::Io(format!("fstat {}: {e}", lock_display.display())))?;
    let path_stat =
        statat(engine_fd, lock_name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
            StoreError::Io(format!(
                "statat {} after locking: {e}",
                lock_display.display()
            ))
        })?;
    if (path_stat.st_dev, path_stat.st_ino) != (fd_stat.st_dev, fd_stat.st_ino) {
        return Err(StoreError::Io(format!(
            "write lock file replaced while acquiring lock: {}",
            lock_display.display()
        )));
    }
    Ok(())
}

/// Acquire BOTH the in-process mutex and the interprocess `fs4` lock on `<root>/.2brain/engine/write.lock`
/// via zero-TOCTOU `openat(O_DIRECTORY | O_NOFOLLOW)` traversal and post-lock `(st_dev, st_ino)` verification.
pub(crate) fn acquire_workspace_write_lock<'a>(
    in_proc_mutex: &'a Mutex<()>,
    canonical_root: &Path,
) -> Result<WorkspaceWriteLock<'a>, StoreError> {
    let in_proc = in_proc_mutex
        .lock()
        .map_err(|_| StoreError::Io("workspace write lock poisoned".into()))?;
    let lock_display = canonical_root
        .join(".2brain")
        .join("engine")
        .join("write.lock");
    let (engine_fd, lock_name) =
        open_confined_parent_dir(canonical_root, ".2brain/engine/write.lock", true)?;
    let file = open_lock_file_nofollow(&engine_fd, &lock_name, &lock_display)?;
    file.lock_exclusive()
        .map_err(|e| StoreError::Io(format!("lock_exclusive {}: {e}", lock_display.display())))?;
    verify_locked_inode(&engine_fd, &lock_name, &file, &lock_display)?;
    Ok(WorkspaceWriteLock {
        _in_proc: in_proc,
        _file_lock: file,
    })
}
