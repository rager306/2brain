//! Snapshot refresh timing and in-flight mutation coordination for [`App`].
//!
//! Keeps daemon-originated mutations and filesystem watcher wakeups synchronized without
//! racing `refresh_lock` on uncommitted disk state or double-bumping `Generation`.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tb_contracts::Generation;

use crate::{App, VaultSnapshot, WorkspaceStore};

/// RAII guard tracking an in-flight daemon/app mutation so the filesystem watcher defers
/// self-originated `inotify` wakeups until `git commit` and synchronous incremental refresh finish.
pub struct InFlightMutationGuard<'a> {
    state: &'a (Mutex<usize>, Condvar),
}

impl Drop for InFlightMutationGuard<'_> {
    fn drop(&mut self) {
        let (lock, cvar) = self.state;
        let mut count = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count = count.saturating_sub(1);
        if *count == 0 {
            cvar.notify_all();
        }
    }
}

/// Stage latency breakdown for serialized snapshot refreshes (`daemon.watcher.reload` telemetry).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SnapshotRefreshTiming {
    pub lock_wait_ms: u64,
    pub reload_ms: u64,
}

impl<W: WorkspaceStore> App<W> {
    /// Mark a mutation as in-flight for the lifetime of the returned RAII guard.
    /// Reentrant and never holds a lock across work.
    #[must_use]
    pub fn begin_in_flight_mutation(&self) -> InFlightMutationGuard<'_> {
        let (lock, _) = &self.in_flight_mutations;
        let mut count = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count = count.saturating_add(1);
        drop(count);
        InFlightMutationGuard {
            state: &self.in_flight_mutations,
        }
    }

    /// Wait up to `timeout` for all currently in-flight mutations to finish committing and
    /// refreshing the snapshot. Returns `true` when drained to `0`, or `false` on timeout.
    pub fn wait_for_in_flight_mutations(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &self.in_flight_mutations;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *guard == 0 {
            return true;
        }
        let deadline = Instant::now() + timeout;
        while *guard > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next_guard, wait_res) = cvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
            if *guard == 0 {
                return true;
            }
            if wait_res.timed_out() {
                return false;
            }
        }
        true
    }

    /// Execute a serialized snapshot rebuild returning `Ok(None)` when disk already matches `prev`
    /// (avoiding `VaultSnapshot::clone()` and full file scans), along with lock-wait and reload
    /// stage timings for `daemon.watcher.reload` observability.
    pub fn refresh_snapshot_if_changed_optional_timed<F, E>(
        &self,
        force_swap: bool,
        build: F,
    ) -> Result<
        (
            Arc<VaultSnapshot>,
            Arc<VaultSnapshot>,
            bool,
            SnapshotRefreshTiming,
        ),
        E,
    >
    where
        F: FnOnce(&VaultSnapshot, Generation) -> Result<Option<VaultSnapshot>, E>,
    {
        let lock_t0 = Instant::now();
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock_wait_ms = u64::try_from(lock_t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let reload_t0 = Instant::now();
        let prev = self.snapshot();
        let next_gen = prev.generation.next();
        let fresh_opt = build(&prev, next_gen)?;
        let reload_ms = u64::try_from(reload_t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let timing = SnapshotRefreshTiming {
            lock_wait_ms,
            reload_ms,
        };
        let Some(fresh) = fresh_opt else {
            return Ok((Arc::clone(&prev), prev, false, timing));
        };
        if !force_swap && crate::analytics::snapshot_content_unchanged(&prev, &fresh) {
            return Ok((Arc::clone(&prev), prev, false, timing));
        }
        let fresh_arc = Arc::new(fresh);
        self.swap_snapshot_arc(Arc::clone(&fresh_arc));
        Ok((prev, fresh_arc, true, timing))
    }
}
