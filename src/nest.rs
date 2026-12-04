//! How deeply hook runs are nested, so the runtime pool can't deadlock itself.
//!
//! A handler waits in `e.next()` (or in a native call such as `$app.save`) for work that may run
//! another handler: a `routerUse` handler waits for the route's handler, which saves a record,
//! which runs a model hook, which saves another record... Each handler in the chain holds a
//! runtime while it waits, so with enough chains at once every runtime can be waiting for a
//! runtime that doesn't exist.
//!
//! The way out is to count the depth and keep room for the deeper levels: a handler at depth
//! `d` starts only while fewer than `limit(d)` runtimes are busy, the limit rising by one with
//! each level, so the last slots are only ever taken by the deepest handlers (which wait for
//! nothing). Some chain can then always finish. A chain deeper than [`MAX_DEPTH`] is refused
//! (an error to the handler that started it, not a hang).
//!
//! The depth travels with the work as [`crate::origin`]'s chain does: a value of the task that
//! sends the job, handed to the thread of the runtime that runs it.

use std::cell::Cell;
use std::future::Future;

/// Most levels of handlers waiting on handlers.
pub const MAX_DEPTH: usize = 16;

tokio::task_local! {
    static DEPTH: usize;
}

thread_local! {
    static THREAD_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// The depth of the work running here: 0 for a request, an automation or a timer, one more for
/// what a running handler starts.
pub fn current() -> usize {
    DEPTH
        .try_with(|d| *d)
        .unwrap_or_else(|_| THREAD_DEPTH.with(Cell::get))
}

/// Runs `work` at `depth`.
pub async fn scope<F: Future>(depth: usize, work: F) -> F::Output {
    DEPTH.scope(depth, work).await
}

/// Sets the depth of what this thread runs (a runtime's thread, for the handler it was given).
pub fn set_thread(depth: usize) {
    THREAD_DEPTH.with(|d| d.set(depth));
}

/// How many runtimes may be busy for a handler at `depth` to start, out of `total`.
pub fn limit(depth: usize, total: usize) -> usize {
    total
        .saturating_sub(MAX_DEPTH - 1 - depth.min(MAX_DEPTH - 1))
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_slots_are_for_the_deepest() {
        assert_eq!(limit(0, 256), 241);
        assert_eq!(limit(1, 256), 242);
        assert_eq!(limit(MAX_DEPTH - 1, 256), 256);
        // deeper than the most is treated as the deepest (such a job is refused before it asks)
        assert_eq!(limit(MAX_DEPTH + 5, 256), 256);
        // a pool smaller than the depths never reaches zero
        assert_eq!(limit(0, 4), 1);
        assert_eq!(limit(0, 0), 1);
    }
}
