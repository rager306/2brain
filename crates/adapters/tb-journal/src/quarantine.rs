//! Zero-TOCTOU dirfd-confined quarantine and lock helpers for corrupt JSON journal files
//! (`runs/` and `tasks/`), moving damaged regular files into sibling
//! `<engine_root>/quarantine/<subdir>/` without deleting data, re-walking OS ancestor symlinks
//! (e.g. macOS `/var -> private/var`), or following workspace symlinks.

use std::ffi::OsString;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs4::fs_std::FileExt;
use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, fstat, fsync, mkdirat, openat,
    renameat_with, statat,
};
use tb_app::AppError;

pub(crate) const DIR_OPEN_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

static QUARANTINE_NONCE: AtomicU64 = AtomicU64::new(1);

/// Receipt describing one corrupt JSON file safely moved to `<engine>/quarantine/<subdir>/`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuarantinedFile {
    pub file_name: String,
    pub quarantine_rel: String,
    pub reason: String,
}

/// Strip trailing `/` separators (preserving `"/"`) so POSIX `openat(..., O_NOFOLLOW)`
/// and `statat(..., AT_SYMLINK_NOFOLLOW)` never dereference a trailing-slash symlink.
pub(crate) fn strip_trailing_slashes(path: PathBuf) -> PathBuf {
    let mut bytes = path.into_os_string().into_vec();
    while bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    PathBuf::from(OsString::from_vec(bytes))
}

fn open_child_dir_ro(parent_fd: BorrowedFd<'_>, comp: &str) -> Result<Option<OwnedFd>, AppError> {
    match openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(AppError::Io(format!(
            "open store component '{comp}' (O_NOFOLLOW): {e}"
        ))),
    }
}

fn open_workspace_store_ro(
    ws_root: &Path,
    leaf: &str,
) -> Result<Option<(OwnedFd, OwnedFd)>, AppError> {
    let ws_fd = openat(CWD, ws_root, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
        AppError::Io(format!(
            "open workspace root '{}' (O_NOFOLLOW): {e}",
            ws_root.display()
        ))
    })?;
    let Some(dot2b) = open_child_dir_ro(ws_fd.as_fd(), ".2brain")? else {
        return Ok(None);
    };
    let Some(engine_fd) = open_child_dir_ro(dot2b.as_fd(), "engine")? else {
        return Ok(None);
    };
    let Some(store_fd) = open_child_dir_ro(engine_fd.as_fd(), leaf)? else {
        return Ok(None);
    };
    Ok(Some((engine_fd, store_fd)))
}

fn extract_dir_walk_plan(path: &Path) -> Result<(bool, Vec<&std::ffi::OsStr>), AppError> {
    if path.as_os_str().is_empty() {
        return Err(AppError::Io("store parent path must not be empty".into()));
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
                    "store parent '{}' contains disallowed path component",
                    path.display()
                )));
            }
        }
    }
    Ok((is_abs, segs))
}

fn walk_dir_components_ro(path: &Path) -> Result<Option<OwnedFd>, AppError> {
    let (is_abs, segs) = extract_dir_walk_plan(path)?;
    let anchor = if is_abs { "/" } else { "." };
    let mut cur = openat(CWD, anchor, DIR_OPEN_FLAGS, Mode::empty())
        .map_err(|e| AppError::Io(format!("open store anchor '{anchor}' (O_NOFOLLOW): {e}")))?;
    for seg in segs {
        match openat(cur.as_fd(), seg, DIR_OPEN_FLAGS, Mode::empty()) {
            Ok(next) => cur = next,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => {
                return Err(AppError::Io(format!(
                    "open store parent component '{}' (O_NOFOLLOW): {e}",
                    seg.to_string_lossy()
                )));
            }
        }
    }
    Ok(Some(cur))
}

fn open_standalone_store_ro(store_dir: &Path) -> Result<Option<(OwnedFd, OwnedFd)>, AppError> {
    let Some(file_name) = store_dir.file_name().and_then(|n| n.to_str()) else {
        return Err(AppError::Io(format!(
            "invalid store dir path '{}'",
            store_dir.display()
        )));
    };
    let parent = store_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(parent_fd) = walk_dir_components_ro(parent)? else {
        return Ok(None);
    };
    let Some(store_fd) = open_child_dir_ro(parent_fd.as_fd(), file_name)? else {
        return Ok(None);
    };
    Ok(Some((parent_fd, store_fd)))
}

/// Open `(parent_engine_fd, store_dir_fd)` read-only without creating any directory.
///
/// When `workspace_root` is `Some`, opens `workspace_root` directly (preserving macOS `/var`
/// ancestor symlinks) and walks `.2brain` -> `engine` -> `leaf` with `O_NOFOLLOW`.
/// Otherwise walks `store_dir.parent()` and `store_dir.file_name()` component-by-component
/// with `O_NOFOLLOW`. Returns `Ok(None)` strictly on `ENOENT`.
pub(crate) fn open_parent_and_leaf_ro(
    workspace_root: Option<&Path>,
    store_dir: &Path,
    leaf: &str,
) -> Result<Option<(OwnedFd, OwnedFd)>, AppError> {
    match workspace_root {
        Some(ws_root) => open_workspace_store_ro(ws_root, leaf),
        None => open_standalone_store_ro(store_dir),
    }
}

fn same_regular_inode(fd_st: &rustix::fs::Stat, path_st: &rustix::fs::Stat) -> bool {
    FileType::from_raw_mode(path_st.st_mode) == FileType::RegularFile
        && (fd_st.st_dev, fd_st.st_ino) == (path_st.st_dev, path_st.st_ino)
}

/// Acquire an exclusive `fs4` lock on `lock_name` inside an already-open `dir_fd`, verifying
/// `FileType::RegularFile` and post-lock `(st_dev, st_ino)` identity without creating parent dirs.
pub(crate) fn lock_existing_store(
    dir_fd: BorrowedFd<'_>,
    lock_name: &str,
) -> Result<File, AppError> {
    let lock_fd = openat(
        dir_fd,
        lock_name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| AppError::Io(format!("open {lock_name}: {e}")))?;
    let lock_file = File::from(lock_fd);
    let pre_st = fstat(&lock_file).map_err(|e| AppError::Io(format!("fstat {lock_name}: {e}")))?;
    if FileType::from_raw_mode(pre_st.st_mode) != FileType::RegularFile {
        return Err(AppError::Io(format!("{lock_name} is not a regular file")));
    }
    lock_file
        .lock_exclusive()
        .map_err(|e| AppError::Io(format!("lock {lock_name}: {e}")))?;
    let fd_st = fstat(&lock_file).map_err(|e| AppError::Io(format!("fstat {lock_name}: {e}")))?;
    let path_st = statat(dir_fd, lock_name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| AppError::Io(format!("statat {lock_name}: {e}")))?;
    if !same_regular_inode(&fd_st, &path_st) {
        return Err(AppError::Io(format!(
            "{lock_name} inode changed concurrently while acquiring lock"
        )));
    }
    Ok(lock_file)
}

fn open_or_create_dir_nofollow(parent_fd: BorrowedFd<'_>, comp: &str) -> Result<OwnedFd, AppError> {
    match openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty()) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::NOENT) => {
            match mkdirat(parent_fd, comp, Mode::from_raw_mode(0o700)) {
                Ok(()) => {
                    fsync(parent_fd).map_err(|e| {
                        AppError::Io(format!("fsync parent after mkdir '{comp}': {e}"))
                    })?;
                }
                Err(rustix::io::Errno::EXIST) => {}
                Err(e) => {
                    return Err(AppError::Io(format!(
                        "create quarantine dir component '{comp}': {e}"
                    )));
                }
            }
            openat(parent_fd, comp, DIR_OPEN_FLAGS, Mode::empty()).map_err(|e| {
                AppError::Io(format!(
                    "open quarantine dir component '{comp}' (O_NOFOLLOW): {e}"
                ))
            })
        }
        Err(e) => Err(AppError::Io(format!(
            "open quarantine dir component '{comp}' (O_NOFOLLOW): {e}"
        ))),
    }
}

/// Open/create `<parent_fd>/quarantine/<subdir>/` (`0700`, `O_NOFOLLOW`, parent `fsync`ed).
pub(crate) fn open_quarantine_subdir_from_parent(
    parent_fd: BorrowedFd<'_>,
    subdir: &str,
) -> Result<OwnedFd, AppError> {
    let q_root = open_or_create_dir_nofollow(parent_fd, "quarantine")?;
    open_or_create_dir_nofollow(q_root.as_fd(), subdir)
}

/// Atomically move one corrupt regular file from `src_dir_fd` into `dst_dir_fd` via
/// `renameat_with(RenameFlags::NOREPLACE)` and `fsync` both directories. Refuses symlinks.
pub(crate) fn move_corrupt_regular_file(
    src_dir_fd: BorrowedFd<'_>,
    dst_dir_fd: BorrowedFd<'_>,
    (file_name, subdir): (&str, &str),
    reason: String,
) -> Result<QuarantinedFile, AppError> {
    let st = statat(src_dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| AppError::Io(format!("statat corrupt '{file_name}': {e}")))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(AppError::Io(format!(
            "refusing to quarantine non-regular entry '{file_name}'"
        )));
    }
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let nonce = QUARANTINE_NONCE.fetch_add(1, Ordering::Relaxed);
    let dst_name = format!("{file_name}.corrupt.{ts_ms}.{nonce}");
    renameat_with(
        src_dir_fd,
        file_name,
        dst_dir_fd,
        dst_name.as_str(),
        RenameFlags::NOREPLACE,
    )
    .map_err(|e| {
        AppError::Io(format!(
            "quarantine rename '{file_name}' -> '{dst_name}': {e}"
        ))
    })?;
    fsync(dst_dir_fd).map_err(|e| AppError::Io(format!("fsync quarantine/{subdir}: {e}")))?;
    fsync(src_dir_fd).map_err(|e| AppError::Io(format!("fsync {subdir} after quarantine: {e}")))?;
    Ok(QuarantinedFile {
        file_name: file_name.to_owned(),
        quarantine_rel: format!("quarantine/{subdir}/{dst_name}"),
        reason,
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn standalone_store_rejects_symlinked_parent_component() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).expect("canonicalize tempdir");
        let real_parent = base.join("real_parent");
        std::fs::create_dir_all(real_parent.join("runs")).expect("create real runs");
        let link_parent = base.join("link_parent");
        symlink(&real_parent, &link_parent).expect("create parent symlink");

        let err = open_parent_and_leaf_ro(None, &link_parent.join("runs"), "runs")
            .expect_err("standalone at_dir path must refuse symlinked parent component");
        assert!(
            err.to_string().contains("O_NOFOLLOW"),
            "unexpected error: {err}"
        );
    }
}
