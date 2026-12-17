//! What a write did that has to be acted on once its transaction ends: the files it stored, the
//! files it replaced or orphaned, the record changes the hooks are told of.
//!
//! A transaction carries one [`Ledger`]; the writes in it record what they did, and
//! [`Ledger::apply`] acts on it for the transaction's outcome: what follows a commit once it
//! committed, what undoes the writes' files once it failed. A call that runs in a savepoint
//! takes a [`Ledger::mark`] first and, when its savepoint is rolled back,
//! [rewinds](Ledger::rewind) to it.

use std::sync::Arc;

use crate::core::Core;
use crate::error::ApiError;
use crate::hooks::{Change, Hooks};
use crate::records::files;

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
}

/// How much a [`Ledger`] held at some point (see [`Ledger::mark`]).
pub(crate) struct LedgerMark {
    written: usize,
    replaced: usize,
    written_to: usize,
    deleted_records: usize,
    changes: usize,
}

impl Ledger {
    /// What is held now, to go back to with [`Ledger::rewind`].
    pub(crate) fn mark(&self) -> LedgerMark {
        LedgerMark {
            written: self.written.len(),
            replaced: self.replaced.len(),
            written_to: self.written_to.len(),
            deleted_records: self.deleted_records.len(),
            changes: self.changes.len(),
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
    /// own. A file of the plan that was named but not stored then, or stored in a storage the
    /// settings have replaced since, is stored by the write (in `storage`, the current one; the
    /// copy in the old one is left to be removed with the files no write used).
    pub(crate) fn claim_staged(
        &mut self,
        plan: &mut files::FilePlan,
        storage: &Arc<crate::storage::Storage>,
    ) {
        for file in plan.new.iter_mut().filter(|f| f.staged.is_some()) {
            let found = self.staged.iter().position(|s| {
                s.key == file.key && s.storage.as_ref().is_some_and(|s| Arc::ptr_eq(s, storage))
            });
            match found {
                Some(index) => {
                    let staged = self.staged.swap_remove(index);
                    file.storage = staged.storage.clone();
                    self.written.push(staged);
                }
                None => file.staged = None,
            }
        }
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
    }

    /// Acts on what was recorded for the transaction's outcome, and returns it.
    pub(crate) async fn apply<T>(
        self,
        core: &Arc<Core>,
        outcome: Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        match outcome {
            Err(err) => {
                files::discard(core, &self.written).await;
                files::discard(core, &self.staged).await;
                // the failed writes, and the ones the rollback undid
                let undone = self.changes.into_iter().map(|c| (c, err.clone()));
                Hooks::failed(core, self.failed.into_iter().chain(undone).collect());
                Err(err)
            }
            Ok(value) => {
                // (stored for a write that didn't use them: a hook changed the record's id)
                files::discard(core, &self.staged).await;
                if !self.deleted_records.is_empty() {
                    // (cascades deleted in bulk report no change)
                    deleted_from(core, self.deleted_records.iter().map(|(c, _)| c.as_str()));
                }
                if !self.written_to.is_empty() {
                    crate::realtime::written_to(core, self.written_to.iter().map(String::as_str));
                }
                for (collection_id, record_id, names) in &self.replaced {
                    files::remove_replaced(core, collection_id, record_id, names).await;
                }
                // the files of every deleted record (including cascades), except the ones a record
                // that is there after the commit names (made again, or put back by SQL that ran in
                // the call)
                files::remove_deleted(core, &self.deleted_records).await;
                // SQL run in the transaction may have written records too (`$app.db()` in a
                // hook): they're read and announced at once, not on the reader's timer
                core.realtime.maybe_written();
                Hooks::committed(core, self.changes);
                // writes that failed in a transaction that went on (an error caught in a
                // migration)
                Hooks::failed(core, self.failed);
                Ok(value)
            }
        }
    }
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
