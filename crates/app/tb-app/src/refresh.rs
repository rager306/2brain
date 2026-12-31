//! Snapshot refresh timing and in-flight mutation coordination for [`App`].
//!
//! Keeps daemon-originated mutations and filesystem watcher wakeups synchronized without
//! racing `refresh_lock` on uncommitted disk state or double-bumping `Generation`.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tb_contracts::{Generation, Locator};

use crate::{App, MutationReceipt, StoreError, VaultSnapshot, WorkspaceStore, ingest};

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

/// Parameters for a single-file CAS write executed under [`InFlightMutationGuard`].
pub(crate) struct CasWriteRequest<'a> {
    pub(crate) locator: &'a Locator,
    pub(crate) expected_hash: &'a str,
    pub(crate) content: &'a str,
    pub(crate) commit_msg: &'a str,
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

    /// Refresh the snapshot synchronously after a committed mutation.
    ///
    /// Returns `Some(fresh)` only when the workspace store actually reloaded and swapped a
    /// new snapshot; returns `None` when reload is unsupported or fails (`KTD9` honesty).
    pub(crate) fn refresh_after_mutation(&self) -> Option<Arc<VaultSnapshot>> {
        self.reload_full_serialized().ok().flatten()
    }

    /// Incrementally refresh the snapshot synchronously after a bounded single-/two-file mutation.
    ///
    /// Delegates to [`WorkspaceStore::reload_snapshot_incremental`] under `self.refresh_lock` so
    /// untouched notes, schema registries, and posting blocks are shared via `Arc` without racing
    /// concurrent mutations or watcher reloads (Rule #2/#14/#22/#45). Coalesces unchanged
    /// snapshots (e.g. if a watcher reload already indexed the exact disk bytes) without bumping
    /// `Generation` or invalidating derived caches a second time.
    pub(crate) fn refresh_after_mutation_for(
        &self,
        changed: &[Locator],
    ) -> Option<Arc<VaultSnapshot>> {
        let _guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = self.snapshot();
        let next_gen = prev.generation.next();
        if let Ok(Some(fresh)) = self
            .store
            .reload_snapshot_incremental(&prev, changed, next_gen)
        {
            if crate::analytics::snapshot_content_unchanged(&prev, &fresh) {
                return Some(prev);
            }
            let arc = Arc::new(fresh);
            self.swap_snapshot_arc(Arc::clone(&arc));
            return Some(arc);
        }
        None
    }

    /// Execute a single-file CAS write + incremental snapshot refresh under `InFlightMutationGuard`.
    pub(crate) fn write_cas_guarded_and_refresh(
        &self,
        req: CasWriteRequest<'_>,
    ) -> Result<MutationReceipt, StoreError> {
        let _in_flight = self.begin_in_flight_mutation();
        let receipt = self.store.write_file_cas(
            req.locator,
            req.expected_hash,
            req.content,
            req.commit_msg,
        )?;
        self.refresh_after_mutation_for(std::slice::from_ref(req.locator));
        Ok(receipt)
    }

    /// Execute an atomic ingest batch commit + incremental snapshot refresh under `InFlightMutationGuard`.
    pub(crate) fn commit_ingest_and_refresh(
        &self,
        repo: &str,
        ops: &[ingest::IngestWriteOp],
        commit_msg: &str,
    ) -> Result<Vec<MutationReceipt>, StoreError> {
        let changed_locs: Vec<Locator> = ops.iter().map(|o| o.locator.clone()).collect();
        let _in_flight = self.begin_in_flight_mutation();
        let receipts = self.store.commit_ingest_batch(repo, ops, commit_msg)?;
        self.refresh_after_mutation_for(&changed_locs);
        Ok(receipts)
    }
}
