//! How a collection change runs: under the schema lock, with the hooks around it.
//!
//! The lock and its count of nested changes (see [`super::super::lock`]) are only used here.

use super::*;

/// Runs `work` as one collection change: takes the schema lock (nested when called from a hook
/// of a change that holds it) and runs `work` in its scope.
pub(super) async fn locked<T>(core: &Core, work: impl Future<Output = T>) -> T {
    let guard = core.schema_lock.acquire().await;
    guard.scope(work).await
}
