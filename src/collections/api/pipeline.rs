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

/// The lock's count of nested changes (see [`super::super::lock`]) at one point of a change,
/// taken before each stage that runs hooks: a hook of the stage may change collections, which
/// the change then can't build on as it read them. Owned, so that the closure around an execute
/// hook can carry it.
#[derive(Clone)]
pub(super) struct Checkpoint {
    core: Arc<Core>,
    since: u64,
    failed: &'static str,
}

impl Checkpoint {
    /// The count now. `failed` starts the message of a change a hook made impossible.
    pub(super) fn now(core: &Arc<Core>, failed: &'static str) -> Self {
        Self {
            core: core.clone(),
            since: core.schema_lock.writes(),
            failed,
        }
    }

    /// Whether a hook changed collections since this point.
    pub(super) fn hooks_wrote(&self) -> bool {
        self.core.schema_lock.writes() != self.since
    }

    /// The collections again, when a hook changed some since this point; else `registry`.
    pub(super) async fn reread(&self, registry: Registry) -> Result<Registry, ApiError> {
        Ok(self.refresh().await?.unwrap_or(registry))
    }

    /// The collections as they are now, when a hook changed some since this point.
    pub(super) async fn refresh(&self) -> Result<Option<Registry>, ApiError> {
        if self.hooks_wrote() {
            fresh_registry(&self.core).await.map(Some)
        } else {
            Ok(None)
        }
    }

    /// Fails the change when a hook changed collections since this point (before `e.next()` in
    /// an execute hook) so that what it was checked against no longer `holds`. A nested change
    /// that failed, or changed only collections this one doesn't build on, lets it through.
    pub(super) async fn still_holds(
        &self,
        holds: impl FnOnce(&Registry) -> bool,
    ) -> Result<(), ApiError> {
        match self.refresh().await? {
            Some(registry) if !holds(&registry) => Err(changed_by_hook(self.failed)),
            _ => Ok(()),
        }
    }

    /// The registry to keep after a change saved as `applied`: a hook may have changed other
    /// collections after it (after `e.next()` in an execute hook), which `applied` doesn't have.
    pub(super) async fn install(&self, applied: Registry) -> Result<Registry, ApiError> {
        match self.refresh().await? {
            Some(registry) => Ok(registry),
            None => {
                self.core.set_registry(applied.clone());
                Ok(applied)
            }
        }
    }
}
