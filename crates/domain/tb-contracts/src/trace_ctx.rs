//! Lightweight thread-local request trace correlation (`HTTP -> MCP -> IPC -> daemon`)
//! preserving strict hexagonal boundaries with zero I/O and zero new dependencies.

use std::cell::RefCell;

thread_local! {
    static ACTIVE_TRACE_ID: RefCell<Option<String>> = const { RefCell::new(None) };
}

struct TraceRestoreGuard(Option<String>);

impl Drop for TraceRestoreGuard {
    fn drop(&mut self) {
        let prev = self.0.take();
        ACTIVE_TRACE_ID.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// Execute `f` with `trace_id` bound to the current thread, restoring any prior value on return or unwind.
pub fn with_trace_id<R>(trace_id: Option<String>, f: impl FnOnce() -> R) -> R {
    let prev = ACTIVE_TRACE_ID.with(|cell| cell.replace(trace_id));
    let _guard = TraceRestoreGuard(prev);
    f()
}

/// Return the active request `trace_id` on the current thread, if any.
#[must_use]
pub fn current_trace_id() -> Option<String> {
    ACTIVE_TRACE_ID.with(|cell| cell.borrow().clone())
}
