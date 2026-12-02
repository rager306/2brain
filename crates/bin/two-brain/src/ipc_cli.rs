//! Fail-closed transparent read-only CLI-over-IPC client helper (`2brain v0.7.2`, Slice 38B).
//!
//! When a matching `2brain daemon` is already running for the target workspace, read-only CLI
//! commands reuse its hot in-memory `VaultSnapshot` over the local Unix socket (~5–40 ms)
//! instead of paying a 1.5 s / 54 MiB cold load. Any mismatch (binary version, IPC protocol
//! version, canonical `workspace_root`), symlinked/unowned/world-writable `run_dir`, symlinked
//! or unowned socket, missing daemon, or transport error falls back silently to `--in-process`.

use std::path::Path;
use std::time::Duration;

use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, fstat, openat, statat};
use rustix::process::geteuid;
use serde_json::{Map, Value};
use tb_app::{AppDispatcher, AppError};
use tb_ipc::{CLI_IPC_PROTOCOL_VERSION, IpcClient};

/// Bounded probe timeout for `daemon_info` handshake so unresponsive sockets fall back quickly.
const DAEMON_INFO_PROBE_TIMEOUT: Duration = Duration::from_millis(250);

/// Result of attempting a read-only CLI command over the workspace daemon IPC socket.
pub enum IpcReadOutcome {
    /// Verified daemon returned a successful response payload.
    Ok(Value),
    /// Verified daemon rejected caller arguments or target (exit code `2`, zero wasted cold load).
    ClientError(AppError),
    /// Daemon unavailable, bypassed, version/workspace-mismatched, or transport failed; fall back.
    Fallback,
}

/// Verify `sock` and its parent `run_dir` strictly without following symlinks on either component:
/// - `openat(CWD, run_dir, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` refuses symlinked `run_dir`.
/// - `fstat(&dir_fd)` verifies `st_uid == geteuid()` and `(st_mode & 0o002) == 0` (not world-writable).
/// - `statat(&dir_fd, sock_name, AT_SYMLINK_NOFOLLOW)` verifies `FileType::Socket` and `st_uid == geteuid()`.
///
/// Matches `doctor.rs::check_daemon_socket` (Rule #6/#8/#19/#30/#45).
pub(crate) fn verify_socket_path_confined(sock: &Path) -> bool {
    let (Some(run_dir), Some(sock_name)) = (sock.parent(), sock.file_name()) else {
        return false;
    };
    let dir_fd = match openat(
        CWD,
        run_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(_) => return false,
    };
    let Ok(dir_stat) = fstat(&dir_fd) else {
        return false;
    };
    let euid = geteuid().as_raw();
    if dir_stat.st_uid != euid || (dir_stat.st_mode & 0o002) != 0 {
        return false;
    }
    let Ok(sock_stat) = statat(&dir_fd, sock_name, AtFlags::SYMLINK_NOFOLLOW) else {
        return false;
    };
    FileType::from_raw_mode(sock_stat.st_mode) == FileType::Socket && sock_stat.st_uid == euid
}

/// Probe and verify a running `2brain daemon` for `workspace`.
///
/// Enforces:
/// 1. Explicit bypass via `--in-process` or `TWOBRAIN_IN_PROCESS=1`.
/// 2. Symlink-safe `run_dir` (`O_DIRECTORY | O_NOFOLLOW`, `st_uid == geteuid()`, non-world-writable)
///    and dirfd-relative socket `statat(..., SYMLINK_NOFOLLOW)` (`Socket`, `st_uid == geteuid()`).
/// 3. Exact 3-way `"daemon_info"` match (`version`, `ipc_protocol`, canonical `workspace_root`)
///    within `250 ms`.
#[must_use]
pub fn try_verified_ipc_client(workspace: &Path, in_process: bool) -> Option<IpcClient> {
    if in_process
        || std::env::var_os("TWOBRAIN_IN_PROCESS")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return None;
    }
    let canonical = std::fs::canonicalize(workspace).ok()?;
    let sock = tb_ipc::socket_path_for(&canonical);

    // Rule #6/#8/#19/#30/#45: verify run_dir + socket confinement & UID BEFORE connect().
    if !verify_socket_path_confined(&sock) {
        return None;
    }

    let probe = IpcClient::with_timeout(sock.clone(), DAEMON_INFO_PROBE_TIMEOUT);
    let info_resp = probe.call_read("daemon_info", &Map::new()).ok()?;
    let info = info_resp.get("daemon_info")?.as_object()?;
    let version = info.get("version").and_then(Value::as_str)?;
    let proto = info.get("ipc_protocol").and_then(Value::as_u64)?;
    let ws_root = info.get("workspace_root").and_then(Value::as_str)?;

    if version != env!("CARGO_PKG_VERSION")
        || proto != u64::from(CLI_IPC_PROTOCOL_VERSION)
        || ws_root != canonical.to_string_lossy().as_ref()
    {
        return None;
    }

    Some(IpcClient::new(sock))
}

/// Dispatch a read-only verb over a verified workspace daemon with 1 retry on `SnapshotStale`.
///
/// Propagates `AppError::InvalidArguments` and `AppError::NotFound` immediately as
/// [`IpcReadOutcome::ClientError`] so bad CLI flags exit `2` without a wasted cold reload, while
/// any transport/I/O/handshake issue degrades transparently to [`IpcReadOutcome::Fallback`].
pub fn call_read_over_ipc(
    workspace: &Path,
    in_process: bool,
    verb: &str,
    args: &Map<String, Value>,
) -> IpcReadOutcome {
    let Some(client) = try_verified_ipc_client(workspace, in_process) else {
        return IpcReadOutcome::Fallback;
    };
    for attempt in 0..2 {
        match client.call_read(verb, args) {
            Ok(val) => return IpcReadOutcome::Ok(val),
            Err(AppError::SnapshotStale) if attempt == 0 => continue,
            Err(err @ (AppError::InvalidArguments(_) | AppError::NotFound(_))) => {
                return IpcReadOutcome::ClientError(err);
            }
            Err(_) => return IpcReadOutcome::Fallback,
        }
    }
    IpcReadOutcome::Fallback
}
