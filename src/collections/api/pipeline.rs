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
type CollectionErrorHook = crate::hooks::Hook<crate::hooks::CollectionErrorEvent>;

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

    /// Whether the collection is validated by a hook of its own, after the before hook.
    fn validated_by_hook(&self) -> bool {
        !matches!(self, Self::Delete(_))
    }

    /// The hook that follows the change once it is saved.
    fn after_success(&self) -> fn(&crate::hooks::Hooks) -> &CollectionHook {
        match self {
            Self::Create(_) => |h| &h.on_collection_after_create_success,
            Self::Update { .. } => |h| &h.on_collection_after_update_success,
            Self::Delete(_) => |h| &h.on_collection_after_delete_success,
        }
    }

    /// The hook that follows the change when it fails.
    pub(super) fn after_error(&self) -> fn(&crate::hooks::Hooks) -> &CollectionErrorHook {
        match self {
            Self::Create(_) => |h| &h.on_collection_after_create_error,
            Self::Update { .. } => |h| &h.on_collection_after_update_error,
            Self::Delete(_) => |h| &h.on_collection_after_delete_error,
        }
    }

    /// What the log says of the change once it is made.
    fn made(&self) -> &'static str {
        match self {
            Self::Create(_) => "created collection",
            Self::Update { .. } => "updated collection",
            Self::Delete(_) => "deleted collection",
        }
    }

    /// The collection the change would save, for the after-error hook (a new one is reported
    /// as it was submitted, by the caller).
    fn attempted(&self) -> Option<&Collection> {
        match self {
            Self::Update { new, .. } => Some(new),
            Self::Create(_) | Self::Delete(_) => None,
        }
    }

    /// Runs the before hook, which may replace the collection that is saved (a delete's can't).
    pub(super) async fn before(self, core: &Arc<Core>) -> Result<Self, ApiError> {
        let hook = self.before_hook(&core.hooks);
        Ok(match self {
            Self::Create(c) => Self::Create(before_hook(core, hook, c).await?),
            Self::Update { old, new } => Self::Update {
                old,
                new: before_hook(core, hook, new).await?,
            },
            Self::Delete(c) => {
                before_hook(core, hook, c.as_ref().clone()).await?;
                Self::Delete(c)
            }
        })
    }

    /// The collection the change would save.
    pub(super) fn into_collection(self) -> Collection {
        match self {
            Self::Create(c) | Self::Update { new: c, .. } => c,
            Self::Delete(c) => c.as_ref().clone(),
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

/// Runs a planned change under the schema lock, which the caller holds (see [`locked`]), through
/// the hooks and checks around it; returns the collection as it was saved (as it was, for a
/// delete). `plan` builds the change from the collections as they are now. `attempted` becomes
/// what an update would save, for the after-error hook.
pub(super) async fn run(
    core: &Arc<Core>,
    plan: impl FnOnce(&Registry) -> Result<Planned, ApiError>,
    attempted: &mut Option<Collection>,
) -> Result<Arc<Collection>, ApiError> {
    let registry = fresh_registry(core).await?;
    let mut planned = plan(&registry)?;
    let failed = planned.failed();
    let before = Checkpoint::now(core, failed);
    if let Some(c) = planned.attempted() {
        *attempted = Some(c.clone());
    }

    // (a delete's changes are ignored: the collection is deleted)
    planned = planned.before(core).await?;
    if let Some(c) = planned.attempted() {
        *attempted = Some(c.clone());
    }
    let registry = before.reread(registry).await?;
    // a hook that changed this collection itself: what's stored isn't what was read
    if !planned.identity_holds(&registry) {
        return Err(changed_by_hook(failed));
    }
    planned.check(core, &registry).await?;

    if planned.validated_by_hook() {
        // changes are ignored: the collection is validated
        let validating = Checkpoint::now(core, failed);
        before_hook(
            core,
            &core.hooks.on_collection_validate,
            planned.collection().clone(),
        )
        .await?;
        if let Some(registry) = validating.refresh().await? {
            // inferred and validated again against what the hook changed (a view's fields take
            // their visibility from the fields they read)
            if !planned.identity_holds(&registry) {
                return Err(changed_by_hook(failed));
            }
            planned.check(core, &registry).await?;
        }
    }

    let executing = Checkpoint::now(core, failed);
    let hook = planned.execute_hook(&core.hooks);
    let (pool, key) = (core.pool.clone(), core.secrets_key_owned());
    let (lock_core, at, mut change) = (core.clone(), executing.clone(), planned.clone());
    let applied = execute_hook(core, hook, planned.collection(), move || async move {
        if at.hooks_wrote() {
            change.infer(&lock_core).await?;
        }
        at.still_holds(|r| change.holds(r)).await?;
        let applied = store::apply_with(&pool, change.change(), key.as_deref())
            .await
            .map_err(|e| write_error(e, failed))?;
        if let Planned::Delete(deleted) = &change {
            // its files go now, before the handler goes on after `e.next()`: a collection it
            // creates with the same id keeps the files it is given
            if let Err(err) = lock_core.storage().delete_prefix(&deleted.id).await {
                tracing::warn!(error = %format!("{err:#}"), "failed to delete the collection's files");
            }
        }
        Ok(applied)
    })
    .await?;
    let registry = executing.install(applied.registry).await?;
    let saved = match &planned {
        Planned::Delete(deleted) => deleted.clone(),
        _ => registry
            .by_id(&planned.collection().id)
            .cloned()
            .ok_or_else(not_found)?,
    };
    tracing::info!(collection = %saved.name, "{}", planned.made());
    after_hook(core, planned.after_success(), &saved);
    let mut ledger = crate::ledger::Ledger::default();
    ledger.dropped_files(applied.removed_files);
    // (a delete's files went inside the execute hook)
    let _ = ledger.apply(core, Ok(())).await;
    #[cfg(feature = "js")]
    {
        use crate::js::migrate::{Change as Written, automigrate};
        match &planned {
            Planned::Create(_) => automigrate(core, vec![Written::Created(&saved)]).await,
            Planned::Update { old, .. } if saved.as_ref() != old.as_ref() => {
                automigrate(core, vec![Written::Updated { old, new: &saved }]).await
            }
            // (a delete writes its migration where the request is answered)
            Planned::Update { .. } | Planned::Delete(_) => {}
        }
    }
    Ok(saved)
}
