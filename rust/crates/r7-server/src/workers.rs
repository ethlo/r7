//! The gateway runs one single-threaded Tokio runtime per core, each accepting on its own
//! listener, so a request is read, proxied and answered on one thread: no hand-off between
//! threads, no wakeup across them, and each thread keeps its own idle upstream connections.
//! Which worker the current thread is, for the state kept per worker.

use std::cell::Cell;
use std::sync::OnceLock;

static COUNT: OnceLock<usize> = OnceLock::new();

thread_local! {
    static INDEX: Cell<usize> = const { Cell::new(0) };
}

/// How many workers there are: set once, before routes are built (they size per-worker state
/// by it). Without it there is one, as in tests and the compat runners.
pub fn configure(count: usize) {
    let _ = COUNT.set(count.max(1));
}

pub fn count() -> usize {
    COUNT.get().copied().unwrap_or(1)
}

/// Marks the current thread as worker `index`.
pub fn enter(index: usize) {
    INDEX.with(|i| i.set(index));
}

/// The current thread's worker: 0 for a thread that is none (health checks, reloads).
pub fn current() -> usize {
    INDEX.with(Cell::get) % count()
}
