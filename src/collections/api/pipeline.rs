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

type CollectionHook = crate::hooks::Hook<crate::hooks::CollectionEvent>;

/// What one change does, as its caller describes it. The collections in it are the ones the
/// change would save: the before hooks may replace them.
#[derive(Clone)]
pub(super) enum Planned {
    Create(Collection),
    Update {
        /// The collection as stored, which the change builds on.
        old: Arc<Collection>,
        new: Collection,
    },
    Delete(Arc<Collection>),
}

impl Planned {
    /// The start of the message of a failure.
    pub(super) fn failed(&self) -> &'static str {
        match self {
            Self::Create(_) => "Failed to create collection.",
            Self::Update { .. } => "Failed to update collection.",
            Self::Delete(_) => "Failed to delete collection.",
        }
    }

    /// The collection the hooks are shown.
    pub(super) fn collection(&self) -> &Collection {
        match self {
            Self::Create(c) => c,
            Self::Update { new, .. } => new,
            Self::Delete(c) => c,
        }
    }

    /// The hook that runs before the change, which may change what is saved.
    pub(super) fn before_hook<'a>(&self, hooks: &'a crate::hooks::Hooks) -> &'a CollectionHook {
        match self {
            Self::Create(_) => &hooks.on_collection_create,
            Self::Update { .. } => &hooks.on_collection_update,
            Self::Delete(_) => &hooks.on_collection_delete,
        }
    }

    /// The hook around the change itself.
    pub(super) fn execute_hook<'a>(&self, hooks: &'a crate::hooks::Hooks) -> &'a CollectionHook {
        match self {
            Self::Create(_) => &hooks.on_collection_create_execute,
            Self::Update { .. } => &hooks.on_collection_update_execute,
            Self::Delete(_) => &hooks.on_collection_delete_execute,
        }
    }

    /// Whether the collections `r` still have what the change builds on: the collection it
    /// replaces or deletes, as it was read. (A new collection builds on nothing but the
    /// collections its checks read.)
    pub(super) fn identity_holds(&self, r: &Registry) -> bool {
        match self {
            Self::Create(_) => true,
            Self::Update { old, .. } => r.by_id(&old.id) == Some(old),
            Self::Delete(c) => r.by_id(&c.id) == Some(c),
        }
    }

    /// Fills a view's fields from its query, as the change would save it.
    pub(super) async fn infer(&mut self, core: &Core) -> Result<(), ApiError> {
        let failed = self.failed();
        match self {
            Self::Create(c) => infer_view(core, c, None, "", failed).await,
            Self::Update { old, new } => infer_view(core, new, Some(old), "", failed).await,
            Self::Delete(_) => Ok(()),
        }
    }

    /// Checks the change against `r`: the collection is inferred (a view) and validated, or
    /// may be deleted.
    pub(super) async fn check(&mut self, core: &Core, r: &Registry) -> Result<(), ApiError> {
        self.infer(core).await?;
        let failed = self.failed();
        let errors = match self {
            Self::Create(c) => validate::prepare(c, None, r),
            Self::Update { old, new } => validate::prepare(new, Some(old), r),
            Self::Delete(c) => return validate::deletable(r, c),
        };
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ApiError::invalid_data(failed, &errors))
        }
    }

    /// Whether the change, checked before, still stands against `r` (for a change the hooks
    /// around it may have moved on from).
    pub(super) fn holds(&self, r: &Registry) -> bool {
        match self {
            // a free id, and validation as before (the name is free, relations' collections
            // exist)
            Self::Create(c) => {
                r.by_id(&c.id).is_none() && validate::prepare(&mut c.clone(), None, r).is_empty()
            }
            Self::Update { old, new } => {
                self.identity_holds(r)
                    && validate::prepare(&mut new.clone(), Some(old), r).is_empty()
            }
            Self::Delete(c) => self.identity_holds(r) && validate::deletable(r, c).is_ok(),
        }
    }

    /// The change for the store.
    pub(super) fn change(&self) -> Change<'_> {
        match self {
            Self::Create(c) => Change::Create(c),
            Self::Update { old, new } => Change::Update { old, new },
            Self::Delete(c) => Change::Delete(c),
        }
    }
}
