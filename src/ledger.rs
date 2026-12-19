//! What a write did that has to be acted on once its transaction ends: the files it stored, the
//! files it replaced or orphaned, the record changes the hooks are told of, the data changes the
//! cached totals and the other instances are told of, the collections and settings it changed.
//!
//! A transaction carries one [`Ledger`]; the writes in it record what they did, and
//! [`Ledger::apply`] acts on it for the transaction's outcome: what follows a commit once it
//! committed, what undoes the writes' files once it failed. A call that runs in a savepoint
//! takes a [`Ledger::mark`] first and, when its savepoint is rolled back,
//! [rewinds](Ledger::rewind) to it.

use std::sync::Arc;

use crate::collections::model::Collection;
use crate::collections::store::{Registry, RemovedFile};
use crate::core::Core;
use crate::error::ApiError;
use crate::hooks::{Change, Hooks};
use crate::records::files;
use crate::settings::Settings;

/// What the writes of a transaction did, to act on once it ends.
#[derive(Default)]
pub(crate) struct Ledger {
    /// Files stored for the writes: removed if the transaction fails.
    written: Vec<files::NewFile>,
    /// Files stored before the transaction took its connection (see
    /// [`crate::records::api::plan_staging`]) that no write has used yet: removed whatever the
    /// outcome.
    staged: Vec<files::NewFile>,
    /// The files records no longer name (collection id, record id, names): removed once the
    /// transaction commits.
    replaced: Vec<(String, String, Vec<String>)>,
    /// Collections (ids) written to in bulk, whose changes no [`Change`] reports: their cached
    /// totals are dropped once the transaction commits.
    written_to: Vec<String>,
    /// Records deleted (collection id, record id), cascades included: their files are removed
    /// once the transaction commits.
    deleted_records: Vec<(String, String)>,
    /// Record changes, for the after-success hooks.
    changes: Vec<Change>,
    /// Writes that failed, with their errors, for the after-error hooks.
    failed: Vec<(Change, ApiError)>,
    /// The transaction made record writes (through the record API, a batch, a Rust transaction
    /// or a JavaScript one) whose hooks may have run SQL in it (`$app.db()`) that wrote records
    /// without saying so: the realtime reader looks for their events as soon as it commits, not
    /// on its timer. (A record-by-record truncate runs hooks but doesn't set it: it never woke
    /// the reader.)
    hooks: bool,
    /// SQL ran whose writes name no collection (`$app.db()`): every cached total is dropped
    /// once the transaction commits, before the caller is answered. (A rewind to a mark keeps
    /// it: dropping them then only costs a count. A nested call's own ledger that is dropped
    /// when the call fails takes it along, as it takes the call's other writes.)
    unattributed: bool,
    /// Data changed in a way the realtime triggers don't see (a `TRUNCATE`): the cached totals
    /// are dropped here and on the other instances once the transaction commits.
    unreported: bool,
    /// The collections the transaction changed.
    schema: Option<SchemaChange>,
    /// The settings the transaction saved.
    settings: Option<SettingsChange>,
}

/// Collections a transaction changed: installed once it commits, and the files that went with
/// them removed.
struct SchemaChange {
    /// The registry's generation the transaction's collections started from.
    base_generation: u64,
    /// The collections as the transaction left them.
    registry: Arc<Registry>,
    /// Collections deleted, whose files go.
    deleted: Vec<Arc<Collection>>,
    /// The files of removed file fields.
    removed_files: Vec<RemovedFile>,
}

/// Settings a transaction saved: published once it commits.
#[derive(Clone)]
struct SettingsChange {
    settings: Settings,
    /// `backups.cron_max_keep` as stored before the transaction's first save: a lower number
    /// prunes the automatic backups at once.
    keep_before: Option<u32>,
    /// Who watches for record changes may have changed: the realtime dispatcher looks again.
    watchers: bool,
}

/// How much a [`Ledger`] held at some point (see [`Ledger::mark`]).
pub(crate) struct LedgerMark {
    written: usize,
    replaced: usize,
    written_to: usize,
    deleted_records: usize,
    changes: usize,
    unreported: bool,
    /// The registry, collections deleted and files removed of the schema change, if any.
    schema: Option<(Arc<Registry>, usize, usize)>,
    settings: Option<SettingsChange>,
}

impl Ledger {
    /// A ledger for writes that run hooks (see [`Ledger::hooks`]).
    pub(crate) fn with_hooks() -> Self {
        Self {
            hooks: true,
            ..Self::default()
        }
    }

    /// What is held now, to go back to with [`Ledger::rewind`].
    pub(crate) fn mark(&self) -> LedgerMark {
        LedgerMark {
            written: self.written.len(),
            replaced: self.replaced.len(),
            written_to: self.written_to.len(),
            deleted_records: self.deleted_records.len(),
            changes: self.changes.len(),
            unreported: self.unreported,
            schema: self
                .schema
                .as_ref()
                .map(|s| (s.registry.clone(), s.deleted.len(), s.removed_files.len())),
            settings: self.settings.clone(),
        }
    }

    /// Forgets what a call added since `mark` whose writes were rolled back, and removes the
    /// files it stored. (The writes that failed stay: they are reported to the after-error
    /// hooks, as for any write that failed in a transaction that went on.)
    pub(crate) async fn rewind(&mut self, core: &Core, mark: &LedgerMark) {
        files::discard_from(&core.storage(), &mut self.written, mark.written).await;
        self.forget_since(mark);
    }

    /// [`Ledger::rewind`] without the removal of the files: forgets what a call added since
    /// `mark` and hands back the files it stored, to be removed by the caller (so that nothing
    /// shared has to be held while the storage is waited for).
    pub(crate) fn rewind_forgetting_files(&mut self, mark: &LedgerMark) -> Vec<files::NewFile> {
        self.forget_since(mark);
        self.written.split_off(mark.written.min(self.written.len()))
    }

    /// Forgets what was recorded since `mark`, but the files stored.
    fn forget_since(&mut self, mark: &LedgerMark) {
        self.replaced.truncate(mark.replaced);
        self.written_to.truncate(mark.written_to);
        self.deleted_records.truncate(mark.deleted_records);
        self.changes.truncate(mark.changes);
        self.unreported = mark.unreported;
        self.schema = match (self.schema.take(), &mark.schema) {
            (Some(mut schema), Some((registry, deleted, removed_files))) => {
                schema.registry = registry.clone();
                schema.deleted.truncate(*deleted);
                schema.removed_files.truncate(*removed_files);
                Some(schema)
            }
            _ => None,
        };
        self.settings = mark.settings.clone();
    }

    /// What this holds of record deletions (for tests).
    #[cfg(test)]
    pub(crate) fn deleted_records_for_tests(&self) -> usize {
        self.deleted_records.len()
    }

    /// Notes a record deletion (for tests).
    #[cfg(test)]
    pub(crate) fn delete_record_for_tests(&mut self, collection_id: &str, record_id: &str) {
        self.deleted_records
            .push((collection_id.into(), record_id.into()));
    }

    /// The files stored for the writes, which a write adds to.
    pub(crate) fn written_files(&mut self) -> &mut Vec<files::NewFile> {
        &mut self.written
    }

    /// Puts files back among those held (a removal that was stopped before it finished).
    pub(crate) fn keep_files(&mut self, files: Vec<files::NewFile>) {
        self.written.extend(files);
    }

    /// Notes files stored before the transaction took its connection (see
    /// [`crate::records::api::plan_staging`]).
    pub(crate) fn stage(&mut self, files: Vec<files::NewFile>) {
        self.staged.extend(files);
    }

    /// Takes the files stored before the transaction that `plan` saves: they become the write's
    /// own, kept through `storage` (the current one). A file of the plan that was named but not
    /// stored then, or stored somewhere else than `storage` keeps its files (the settings moved
    /// the files to another bucket or to the disk since), is stored by the write; the copy in
    /// the old place is left to be removed with the files no write used.
    pub(crate) fn claim_staged(
        &mut self,
        plan: &mut files::FilePlan,
        storage: &Arc<crate::storage::Storage>,
    ) {
        for file in plan.new.iter_mut().filter(|f| f.staged.is_some()) {
            // (the same place, also when the settings made a new storage for it: new
            // credentials, say)
            let found = self.staged.iter().position(|s| {
                s.key == file.key && s.storage.as_ref().is_some_and(|s| s.same_place(storage))
            });
            match found {
                Some(index) => {
                    let mut staged = self.staged.swap_remove(index);
                    staged.storage = Some(storage.clone());
                    file.storage = staged.storage.clone();
                    self.written.push(staged);
                }
                None => file.staged = None,
            }
        }
    }

    /// The staged files no write used, less any whose key a write stored again in the same place
    /// (removing those would remove the file the record names).
    fn unused_staged(&self) -> Vec<&files::NewFile> {
        let same_place = |a: &files::NewFile, b: &files::NewFile| match (&a.storage, &b.storage) {
            (Some(a), Some(b)) => a.same_place(b),
            _ => false,
        };
        self.staged
            .iter()
            .filter(|s| {
                !self
                    .written
                    .iter()
                    .any(|w| w.key == s.key && same_place(w, s))
            })
            .collect()
    }

    /// Notes the files of a record that it no longer names: removed once the transaction
    /// commits.
    pub(crate) fn replaced_files(
        &mut self,
        collection_id: &str,
        record_id: &str,
        names: Vec<String>,
    ) {
        self.replaced
            .push((collection_id.into(), record_id.into(), names));
    }

    /// Notes a collection (id) written to in bulk, with no change of its own for the hooks.
    pub(crate) fn wrote_to(&mut self, collection_id: &str) {
        self.written_to.push(collection_id.into());
    }

    /// Notes SQL that ran whose writes name no collection (see [`Ledger::unattributed`]).
    pub(crate) fn wrote_unattributed(&mut self) {
        self.unattributed = true;
    }

    /// Notes a change of data the realtime triggers don't see (see [`Ledger::unreported`]).
    pub(crate) fn changed_unreported(&mut self) {
        self.unreported = true;
    }

    /// Notes collections the transaction changed: `registry` is what they are now, from the
    /// registry of generation `base_generation`; `deleted` and `removed_files` the collections
    /// and the files of file fields that went.
    pub(crate) fn changed_collections(
        &mut self,
        base_generation: u64,
        registry: Arc<Registry>,
        deleted: Vec<Arc<Collection>>,
        removed_files: Vec<RemovedFile>,
    ) {
        let schema = self.schema.get_or_insert_with(|| SchemaChange {
            base_generation,
            registry: registry.clone(),
            deleted: Vec::new(),
            removed_files: Vec::new(),
        });
        schema.registry = registry;
        schema.deleted.extend(deleted);
        schema.removed_files.extend(removed_files);
    }

    /// Notes settings the transaction saved. `keep_before` is `backups.cron_max_keep` as the save
    /// read it, `watchers` whether who watches for record changes may have changed.
    pub(crate) fn saved_settings(
        &mut self,
        settings: Settings,
        keep_before: Option<u32>,
        watchers: bool,
    ) {
        let before = self.settings.take();
        self.settings = Some(SettingsChange {
            settings,
            // (what the first save of the transaction read)
            keep_before: before.as_ref().and_then(|b| b.keep_before).or(keep_before),
            watchers: watchers || before.is_some_and(|b| b.watchers),
        });
    }

    /// Notes deleted records (collection id, record id), cascades included.
    pub(crate) fn deleted_records(&mut self, records: impl IntoIterator<Item = (String, String)>) {
        self.deleted_records.extend(records);
    }

    /// Notes a record change, for the after-success hooks.
    pub(crate) fn changed(&mut self, change: Change) {
        self.changes.push(change);
    }

    /// Notes record changes, for the after-success hooks.
    pub(crate) fn changed_all(&mut self, changes: &mut Vec<Change>) {
        self.changes.append(changes);
    }

    /// Notes a write that failed, for the after-error hooks.
    pub(crate) fn write_failed(&mut self, change: Change, err: ApiError) {
        self.failed.push((change, err));
    }

    /// Adds what `other` holds (a call whose writes were kept).
    pub(crate) fn append(&mut self, other: Ledger) {
        self.written.extend(other.written);
        self.staged.extend(other.staged);
        self.replaced.extend(other.replaced);
        self.written_to.extend(other.written_to);
        self.deleted_records.extend(other.deleted_records);
        self.changes.extend(other.changes);
        self.failed.extend(other.failed);
        self.hooks |= other.hooks;
        self.unattributed |= other.unattributed;
        self.unreported |= other.unreported;
        if let Some(other) = other.schema {
            self.changed_collections(
                other.base_generation,
                other.registry,
                other.deleted,
                other.removed_files,
            );
        }
        if let Some(other) = other.settings {
            self.saved_settings(other.settings, other.keep_before, other.watchers);
        }
    }

    /// Acts on what was recorded for a transaction whose COMMIT was sent and never answered:
    /// it may have committed, so no file is removed, new or old, no write is reported as
    /// failed, and the collections and settings it changed are read again from the database.
    pub(crate) async fn apply_unknown(self, core: &Arc<Core>) {
        if self.schema.is_some() {
            reload_registry(core).await;
        }
        if self.settings.is_some() {
            crate::realtime::keep_reloading_settings(core);
        }
    }

    /// Acts on what was recorded for the transaction's outcome, and returns it.
    pub(crate) async fn apply<T>(
        self,
        core: &Arc<Core>,
        outcome: Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        self.apply_on(core, None::<&deadpool_postgres::Client>, outcome)
            .await
    }

    /// [`Ledger::apply`], telling the other instances of a change the realtime triggers don't
    /// see through `client` rather than a connection of the pool.
    pub(crate) async fn apply_on<T>(
        mut self,
        core: &Arc<Core>,
        client: Option<&impl deadpool_postgres::GenericClient>,
        outcome: Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let value = match outcome {
            Err(err) => {
                files::discard(core, &self.written).await;
                files::discard(core, &self.staged).await;
                // the failed writes, and the ones the rollback undid
                let undone = self.changes.into_iter().map(|c| (c, err.clone()));
                Hooks::failed(core, self.failed.into_iter().chain(undone).collect());
                return Err(err);
            }
            Ok(value) => value,
        };
        // The committed collections are installed before the files are removed: what is removed
        // reads them (which files a record that was deleted and made again names, in a
        // collection or a file field the transaction made).
        if let Some(schema) = &self.schema {
            // (the registry the transaction started from, with its changes: unless another one
            // was installed since, which the committed collections are read again for)
            if !core.set_registry_if(schema.base_generation, schema.registry.as_ref().clone()) {
                reload_registry(core).await;
            }
        }
        if self.unattributed {
            // (before the caller is answered: what it wrote is counted by the next list)
            crate::realtime::written(core);
        }
        if !self.deleted_records.is_empty() {
            // (cascades deleted in bulk report no change)
            deleted_from(core, self.deleted_records.iter().map(|(c, _)| c.as_str()));
        }
        if !self.written_to.is_empty() {
            crate::realtime::written_to(core, self.written_to.iter().map(String::as_str));
        }
        if self.hooks {
            // SQL run in the transaction may have written records too (`$app.db()` in a
            // hook): they're read and announced at once, not on the reader's timer
            core.realtime.maybe_written();
        }
        // The hooks are started before anything below waits (on the storage, say): a caller
        // that is stopped meanwhile (a request whose client hung up during the removal of many
        // files) has committed, and its after-success hooks run all the same.
        Hooks::committed(core, std::mem::take(&mut self.changes));
        // writes that failed in a transaction that went on (an error caught in a migration)
        Hooks::failed(core, std::mem::take(&mut self.failed));
        // (stored for a write that didn't use them: a hook changed the record's id, or the
        // settings moved the files elsewhere meanwhile)
        for file in self.unused_staged() {
            files::discard(core, std::slice::from_ref(file)).await;
        }
        for (collection_id, record_id, names) in &self.replaced {
            files::remove_replaced(core, collection_id, record_id, names).await;
        }
        // the files of every deleted record (including cascades), except the ones a record
        // that is there after the commit names (made again, or put back by SQL that ran in
        // the call)
        files::remove_deleted(core, &self.deleted_records).await;
        if let Some(change) = self.settings {
            publish_settings(core, change);
        }
        if self.unreported {
            // row changes reach the realtime triggers, a TRUNCATE doesn't: the cached totals go
            // here, and the other instances are told (if the pool gives a connection)
            match client {
                Some(client) => core.data_changed_everywhere(client).await,
                None => match core.db().get().await {
                    Ok(client) => core.data_changed_everywhere(&client).await,
                    Err(err) => tracing::warn!(
                        error = %err,
                        "failed to tell the other instances that a TRUNCATE changed data"
                    ),
                },
            }
        }
        if let Some(schema) = self.schema {
            for c in schema.deleted {
                // (a collection deleted and made again with the same id in the transaction: its
                // files are the replacement's too, and the ones of the old records stay as
                // orphans rather than a file a committed row names being removed)
                if schema.registry.by_id(&c.id).is_some() {
                    continue;
                }
                if let Err(err) = core.storage().delete_prefix(&c.id).await {
                    tracing::warn!(error = %format!("{err:#}"), "failed to delete the collection's files");
                }
            }
            files::remove_field_files(core, &schema.removed_files).await;
        }
        Ok(value)
    }
}

/// Publishes settings a transaction committed, as after a change made through the API.
fn publish_settings(core: &Arc<Core>, change: SettingsChange) {
    let SettingsChange {
        settings,
        keep_before,
        watchers,
    } = change;
    // (against what the transaction read, not the cache, which a reload may have updated)
    let prune = keep_before.is_some_and(|before| before != settings.backups.cron_max_keep);
    // (published only if the cache doesn't already hold a newer revision: a reload that got
    // there first has read this change or a later one; when the cache holds a newer one than
    // a change just committed has, the settings are read again, which also notices a database
    // that went back to an earlier state)
    if !core.publish_and_reload(settings) {
        crate::realtime::keep_reloading_settings(core);
    }
    if prune {
        // a lower limit of automatic backups applies at once, not at the next backup (and only
        // then: listing the backups, maybe in S3, isn't for every change of the settings)
        let core = core.clone();
        tokio::spawn(async move {
            if let Err(err) = crate::backups::prune_automatic(&core).await {
                tracing::warn!(error = %err, "failed to delete the automatic backups beyond the new limit");
            }
        });
    }
    if watchers {
        core.realtime.dispatch.notify_one();
    }
}

/// Installs the collections as they are stored, once, unless another change gets there first
/// (a few tries).
async fn reload_registry(core: &Arc<Core>) {
    for _ in 0..3 {
        let generation = core.registry_generation();
        let loaded = async {
            let client = core.db().get().await.ok()?;
            crate::collections::store::load_with(&client, core.secrets_key())
                .await
                .ok()
        }
        .await;
        let Some(registry) = loaded else { break };
        if core.set_registry_if(generation, registry) {
            return;
        }
    }
    tracing::warn!("the collections changed by a transaction couldn't be read again");
}

/// Drops the cached totals of the collections (ids) records were deleted from, and of the
/// OAuth2 links, which go with the accounts.
fn deleted_from<'a>(core: &Core, collections: impl IntoIterator<Item = &'a str>) {
    let registry = core.registry();
    let collections: std::collections::BTreeSet<&str> = collections.into_iter().collect();
    let links = collections
        .iter()
        .any(|id| registry.get(id).is_some_and(|c| c.is_auth()));
    crate::realtime::written_to(
        core,
        collections
            .into_iter()
            .chain(links.then_some(crate::collections::system::EXTERNAL_AUTHS_COLLECTION_ID)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keeping(n: u32) -> Settings {
        let mut settings = Settings::default();
        settings.backups.cron_max_keep = n;
        settings
    }

    /// A call whose savepoint is rolled back forgets the settings it saved and the change the
    /// triggers don't see, but not that SQL ran (dropping every total then only costs a count).
    #[test]
    fn a_rewind_forgets_what_the_call_recorded_but_that_sql_ran() {
        let mut ledger = Ledger::default();
        ledger.saved_settings(keeping(5), Some(9), false);
        let mark = ledger.mark();
        ledger.saved_settings(keeping(3), Some(5), true);
        ledger.wrote_unattributed();
        ledger.changed_unreported();
        ledger.wrote_to("c");
        assert!(ledger.rewind_forgetting_files(&mark).is_empty());
        let settings = ledger.settings.as_ref().unwrap();
        assert_eq!(settings.settings.backups.cron_max_keep, 5);
        assert_eq!(settings.keep_before, Some(9));
        assert!(!settings.watchers);
        assert!(!ledger.unreported);
        assert!(ledger.written_to.is_empty());
        assert!(ledger.unattributed);
    }

    /// Only the writes that may run hooks wake the realtime reader at their commit.
    #[test]
    fn only_a_ledger_for_writes_with_hooks_wakes_the_reader() {
        assert!(Ledger::with_hooks().hooks);
        assert!(!Ledger::default().hooks);
        let mut ledger = Ledger::default();
        ledger.append(Ledger::default());
        assert!(!ledger.hooks);
        ledger.append(Ledger::with_hooks());
        assert!(ledger.hooks);
    }

    /// Settings saved twice are published as the last save left them, compared with what the
    /// first save read; what a nested call kept is added the same way.
    #[test]
    fn the_last_settings_saved_are_published_against_what_the_first_save_read() {
        let mut ledger = Ledger::default();
        ledger.saved_settings(keeping(1), Some(4), true);
        let mut nested = Ledger::with_hooks();
        nested.saved_settings(keeping(2), Some(1), false);
        ledger.append(nested);
        let settings = ledger.settings.as_ref().unwrap();
        assert_eq!(settings.settings.backups.cron_max_keep, 2);
        assert_eq!(settings.keep_before, Some(4));
        assert!(settings.watchers);
        assert!(ledger.hooks);
    }
}
