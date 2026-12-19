//! Writing records inside a transaction: create, update and delete with their checks, the
//! secret fields and the file changes they make.

use std::borrow::Cow;

use super::*;
use crate::collections::model::{Field, Storage};
use crate::collections::time_series;
use crate::records::oauth2_api::remove_links;

/// Checks `passwordConfirm` for auth collections.
pub(super) fn check_password_confirm(
    c: &Collection,
    body: &Map<String, Value>,
    errors: &mut Errors,
) {
    if !c.is_auth() {
        return;
    }
    let password = body
        .get(FIELD_PASSWORD)
        .and_then(Value::as_str)
        .unwrap_or_default();
    if password.is_empty() {
        return;
    }
    if body.get("passwordConfirm").and_then(Value::as_str) != Some(password) {
        errors.add(
            "passwordConfirm",
            "validation_values_mismatch",
            "Values don't match.",
        );
    }
}

/// Whether a write of `c` may hash a password: `body` sets one, or a hook that runs inside the
/// write may set one: the model hook (`on_record_create` or `on_record_update`), and the request
/// hook too when it runs inside the write's transaction (a batch, an upsert). It is known
/// before the write takes its connection, so a hook that may set a password counts as one that
/// does.
pub(crate) fn may_set_password(
    core: &Core,
    c: &Collection,
    body: &Map<String, Value>,
    is_create: bool,
    request_hook_inside: bool,
) -> bool {
    if values::sets_password(c, body) {
        return true;
    }
    if !c
        .fields
        .iter()
        .any(|f| matches!(f.kind, FieldKind::Password(_)))
    {
        return false;
    }
    let hooks = &core.hooks;
    let (model, request) = if is_create {
        (
            hooks.on_record_create.has_handlers(Some(c)),
            hooks.on_record_create_request.has_handlers(Some(c)),
        )
    } else {
        (
            hooks.on_record_update.has_handlers(Some(c)),
            hooks.on_record_update_request.has_handlers(Some(c)),
        )
    };
    model || (request_hook_inside && request)
}

/// A turn to write a password, when the write may hash one (see [`may_set_password`]): taken
/// before any connection, and kept until the write is committed (see `Core::password_writes`).
/// Writes made from inside another one (by a hook) don't ask for one, as they already hold a
/// connection.
pub(crate) async fn password_turn(
    core: &Core,
    may_set_password: bool,
) -> Option<tokio::sync::SemaphorePermit<'_>> {
    if !may_set_password {
        return None;
    }
    core.password_writes.acquire().await.ok()
}

/// Hashes the changed passwords into `values` and rotates the token key when needed.
pub(super) async fn apply_secrets(
    c: &Collection,
    values: &mut Values,
    changes: &Changes,
    rotate_token_key: bool,
) -> Result<(), ApiError> {
    for (name, plain) in &changes.passwords {
        let field = c.field(name).expect("password field exists");
        let hash = values::hash_password(field, plain.clone())
            .await
            .map_err(ApiError::internal)?;
        values.insert(name.clone(), Value::String(hash));
    }
    if c.is_auth() && (rotate_token_key || !changes.passwords.is_empty()) {
        values.insert(
            FIELD_TOKEN_KEY.into(),
            Value::String(
                crate::ids::generate_from_pattern("[a-zA-Z0-9]{50}").expect("valid pattern"),
            ),
        );
    }
    Ok(())
}

/// Where a write runs: the caller, its request and the collections.
pub(crate) struct WriteContext<'a> {
    pub core: &'a Arc<Core>,
    pub registry: &'a Arc<Registry>,
    pub auth: &'a RequestAuth,
    pub request: &'a RequestInfo,
}

/// File changes of writes in a transaction: new files are discarded if it fails, replaced
/// and deleted files are removed once it commits.
#[derive(Default)]
pub(crate) struct FileEffects {
    written: Vec<files::NewFile>,
    /// Files stored before the transaction took its connection (see [`plan_staging`]) that no
    /// write has used yet: removed whatever the outcome.
    staged: Vec<files::NewFile>,
    replaced: Vec<(String, String, Vec<String>)>,
    deleted_records: Vec<(String, String)>,
    /// Record changes, for the after-success hooks.
    pub(crate) changes: Vec<Change>,
    /// Writes that failed, with their errors, for the after-error hooks.
    failed: Vec<(Change, ApiError)>,
}

/// How much a [`FileEffects`] held at some point (see [`FileEffects::mark`]).
pub(crate) struct EffectsMark {
    written: usize,
    replaced: usize,
    deleted_records: usize,
    changes: usize,
}

impl FileEffects {
    /// What is held now, to go back to with [`FileEffects::rewind`].
    pub(crate) fn mark(&self) -> EffectsMark {
        EffectsMark {
            written: self.written.len(),
            replaced: self.replaced.len(),
            deleted_records: self.deleted_records.len(),
            changes: self.changes.len(),
        }
    }

    /// Forgets what a call added since `mark` whose writes were rolled back, and removes the
    /// files it stored. (The writes that failed stay: they are reported to the after-error
    /// hooks, as for any write that failed in a transaction that went on.)
    pub(crate) async fn rewind(&mut self, core: &Core, mark: &EffectsMark) {
        files::discard_from(&core.storage(), &mut self.written, mark.written).await;
        self.replaced.truncate(mark.replaced);
        self.deleted_records.truncate(mark.deleted_records);
        self.changes.truncate(mark.changes);
    }

    /// [`FileEffects::rewind`] without the removal of the files: forgets what a call added since
    /// `mark` and hands back the files it stored, to be removed by the caller (so that nothing
    /// shared has to be held while the storage is waited for).
    pub(crate) fn rewind_forgetting_files(&mut self, mark: &EffectsMark) -> Vec<files::NewFile> {
        self.replaced.truncate(mark.replaced);
        self.deleted_records.truncate(mark.deleted_records);
        self.changes.truncate(mark.changes);
        self.written.split_off(mark.written.min(self.written.len()))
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

    /// Puts files back among those held (a removal that was stopped before it finished).
    pub(crate) fn keep_files(&mut self, files: Vec<files::NewFile>) {
        self.written.extend(files);
    }

    /// Notes files stored before the transaction took its connection (see [`plan_staging`]).
    pub(crate) fn stage(&mut self, files: Vec<files::NewFile>) {
        self.staged.extend(files);
    }

    /// Takes the files stored before the transaction that `plan` saves: they become the write's
    /// own, kept through `storage` (the current one). A file of the plan that was named but not
    /// stored then, or stored somewhere else than `storage` keeps its files (the settings moved
    /// the files to another bucket or to the disk since), is stored by the write; the copy in
    /// the old place is left to be removed with the files no write used.
    fn claim_staged(&mut self, plan: &mut files::FilePlan, storage: &Arc<crate::storage::Storage>) {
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

    /// Adds what `other` holds (a call whose writes were kept).
    pub(crate) fn append(&mut self, other: FileEffects) {
        self.written.extend(other.written);
        self.staged.extend(other.staged);
        self.replaced.extend(other.replaced);
        self.deleted_records.extend(other.deleted_records);
        self.changes.extend(other.changes);
        self.failed.extend(other.failed);
    }

    /// Applies the file changes for the transaction's outcome and returns it.
    pub(crate) async fn settle<T>(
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
                // (stored for a write that didn't use them: a hook changed the record's id, or
                // the settings moved the files elsewhere meanwhile)
                for file in self.unused_staged() {
                    files::discard(core, std::slice::from_ref(file)).await;
                }
                if !self.deleted_records.is_empty() {
                    // (cascades deleted in bulk report no change)
                    deleted_from(core, self.deleted_records.iter().map(|(c, _)| c.as_str()));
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
pub(super) fn deleted_from<'a>(core: &Core, collections: impl IntoIterator<Item = &'a str>) {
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

pub(super) async fn transaction(
    client: &mut deadpool_postgres::Client,
) -> Result<Transaction<'_>, ApiError> {
    let tx = client.transaction().await.map_err(db_error)?;
    crate::origin::mark(&tx).await.map_err(db_error)?;
    Ok(tx)
}

pub(super) async fn pooled(core: &Core) -> Result<deadpool_postgres::Client, ApiError> {
    core.db()
        .get()
        .await
        .map_err(|e| ApiError::internal(describe_pool_error(e)))
}
/// The request as create and update rules see it: every field of `current` the body or an
/// upload sets stands in `@request.body` under its own name, in the form it will be stored in
/// (as PocketBase has it). A rule about `tags` so covers `tags+` and a file sent for it, and a
/// rule about a number sees one, not the string that was sent.
fn rule_request<'a>(
    c: &Collection,
    current: &Values,
    request: &'a RequestInfo,
    uploads: &[files::Upload],
    is_create: bool,
) -> Cow<'a, RequestInfo> {
    let touched: Vec<&str> = c
        .fields
        .iter()
        // (a password or token key is never set this way, and its hash is no input)
        .filter(|f| !f.is_secret())
        .map(|f| f.name.as_str())
        .filter(|name| {
            request
                .body
                .keys()
                .any(|key| key == name || values::modified_field(key) == Some(name))
                || uploads.iter().any(|upload| {
                    upload.key == *name || values::modified_field(&upload.key) == Some(name)
                })
        })
        .collect();
    if touched.is_empty() {
        return Cow::Borrowed(request);
    }
    // what is wrong with the input is reported by the write itself
    let mut errors = Errors::new();
    let mut after = current.clone();
    values::apply_body(c, &mut after, &request.body, is_create, &mut errors);
    files::apply(
        c,
        &mut after,
        current,
        &request.body,
        uploads.to_vec(),
        i64::MAX,
        &mut errors,
    );
    let mut seen = request.clone();
    seen.body
        .retain(|key, _| values::modified_field(key).is_none());
    for name in touched {
        if let Some(value) = after.remove(name) {
            seen.body.insert(name.to_string(), value);
        }
    }
    Cow::Owned(seen)
}

/// The write a request's files are stored for before it takes its connection (see
/// [`plan_staging`]).
pub(crate) enum Staging<'a> {
    Create,
    Update(&'a str),
    /// An upsert without `onConflict`: an update of the body's record if it is there and the
    /// caller may update it, a create otherwise.
    Upsert,
}

/// Stores the files sent with a write before the write takes a connection, so that no pooled
/// connection, transaction or lock is held while they are transferred (see [`plan_staging`]).
/// It returns the files stored, to be handed over to the write's [`FileEffects`], which removes
/// them if it fails or doesn't use them. When they can't be stored, none is: the write stores
/// them itself, and fails as a write does, its after-error hooks told.
pub(crate) async fn stage_uploads(
    ctx: &WriteContext<'_>,
    c: &Collection,
    body: &Map<String, Value>,
    uploads: &mut [files::Upload],
    target: Staging<'_>,
) -> files::HeldFiles {
    let plan = plan_staging(ctx, c, body, uploads, target).await;
    store_or_unmark(ctx.core, plan, uploads.iter_mut()).await
}

/// Stores the files of `plan` (see [`files::store_staged`]); when that fails, takes the marks off
/// `uploads`, so that their writes store them (and report the failure as theirs).
pub(crate) async fn store_or_unmark<'u>(
    core: &Core,
    plan: files::FilePlan,
    uploads: impl Iterator<Item = &'u mut files::Upload>,
) -> files::HeldFiles {
    match files::store_staged(&core.storage(), plan).await {
        Ok(held) => held,
        Err(err) => {
            tracing::warn!(error = ?err.details, "failed to store files before their write");
            for upload in uploads {
                upload.staged = None;
            }
            files::HeldFiles::default()
        }
    }
}

/// The files of a write to store before it takes a connection, with the uploads marked with the
/// names they are to be stored under (the write then only makes sure they are there: see
/// `files::write`).
///
/// Only when what can be told before the write says it would go through: the caller may write
/// to the collection, may update the record (read with a connection held for that read alone),
/// and the body and files are valid. Otherwise there are none: the write refuses the request
/// before it stores anything, or stores the files itself, under its lock, as when a hook changes
/// what the write stores.
pub(crate) async fn plan_staging(
    ctx: &WriteContext<'_>,
    c: &Collection,
    body: &Map<String, Value>,
    uploads: &mut [files::Upload],
    target: Staging<'_>,
) -> files::FilePlan {
    if uploads.is_empty() {
        return files::FilePlan::default();
    }
    let (core, auth, request) = (ctx.core, ctx.auth, ctx.request);
    let id = match target {
        Staging::Create => None,
        Staging::Update(id) => Some(id),
        Staging::Upsert => body
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty()),
    };
    let current = match id {
        Some(id) => stored_for_staging(core, c, id, auth, request, uploads).await,
        None => None,
    };
    let is_create = match (&target, &current) {
        (_, Some(_)) => false,
        (Staging::Update(_), None) => return files::FilePlan::default(),
        _ => true,
    };
    let may_write = if is_create {
        ensure_allowed(c, RuleAction::Create, auth).and(ensure_role_may_write(c, auth, None))
    } else {
        ensure_role_may_write(c, auth, id)
    };
    if may_write.is_err() {
        return files::FilePlan::default();
    }

    // the write's own steps, without its hooks and reads
    let current = current.unwrap_or_default();
    let mut values = if is_create {
        values::defaults(c)
    } else {
        current.clone()
    };
    let mut errors = Errors::new();
    let changes = values::apply_body(c, &mut values, body, is_create, &mut errors);
    let fresh_id = is_create && record_id(&values).is_empty();
    values::finalize(c, &mut values, is_create, &request.now, &mut errors);
    let record_id = record_id(&values).to_string();
    if record_id.is_empty() {
        return files::FilePlan::default();
    }
    let mut marked = uploads.to_vec();
    for upload in &mut marked {
        upload.staged = Some(files::Staged {
            record_id: record_id.clone(),
            name: files::normalize_name(&upload.original_name, &upload.data),
            fresh_id,
        });
    }
    let plan = files::apply(
        c,
        &mut values,
        &current,
        body,
        marked.clone(),
        core.settings().files.default_max_size,
        &mut errors,
    );
    values::validate(c, &values, &changes, is_create, &mut errors);
    check_password_confirm(c, body, &mut errors);
    if !errors.is_empty() {
        return files::FilePlan::default();
    }
    for (upload, marked) in uploads.iter_mut().zip(marked) {
        upload.staged = marked.staged;
    }
    plan
}

/// The id in a record's values (empty when there is none yet).
fn record_id(values: &Values) -> &str {
    values.get("id").and_then(Value::as_str).unwrap_or_default()
}

/// The record an update stores files for before it takes its connection, if the caller's update
/// rule allows it (read with a connection held for that read alone).
async fn stored_for_staging(
    core: &Core,
    c: &Collection,
    id: &str,
    auth: &RequestAuth,
    request: &RequestInfo,
    uploads: &[files::Upload],
) -> Option<Values> {
    ensure_allowed(c, RuleAction::Update, auth).ok()?;
    let client = pooled(core).await.ok()?;
    let stored = all_fields(c);
    allowed_record(
        &client,
        c,
        &stored,
        id,
        RuleAction::Update,
        auth,
        request,
        uploads,
        false,
    )
    .await
    .ok()
    .map(|(values, _)| values)
}

/// The stored record `id`, if the caller's rule for `action` allows it (404 otherwise), and
/// the request as the rules see it. `lock` is the row lock of the write to come.
#[allow(clippy::too_many_arguments)]
async fn allowed_record<'a>(
    client: &impl TextQuery,
    c: &Collection,
    fields: &[&Field],
    id: &str,
    action: RuleAction,
    auth: &RequestAuth,
    request: &'a RequestInfo,
    uploads: &[files::Upload],
    lock: bool,
) -> Result<(Values, Cow<'a, RequestInfo>), ApiError> {
    let mut params = Params::default();
    let id_param = params.push(id.to_string());
    let mut where_sql = format!("{ALIAS}.\"id\" = {id_param}");
    let lock = if lock {
        time_series::unpack(client, c, ALIAS, &where_sql, &params)
            .await
            .map_err(db_error)?;
        format!(" FOR UPDATE OF {ALIAS}")
    } else {
        String::new()
    };
    let select = |where_sql: &str| {
        format!(
            "SELECT {} FROM {} {ALIAS} WHERE {where_sql}{lock}",
            select_list(fields),
            table_ref(&c.name)
        )
    };

    // what a modifier, an upload or a list of file names comes to depends on the stored record:
    // read it first
    let by_record = action == RuleAction::Update
        && (!uploads.is_empty()
            || request.body.keys().any(|key| {
                values::modified_field(key).is_some()
                    || c.fields
                        .iter()
                        .any(|f| f.name == *key && matches!(f.kind, FieldKind::File(_)))
            }));
    if by_record {
        let row = client
            .query_text_opt(&select(&where_sql), &params)
            .await
            .map_err(db_error)?
            .ok_or_else(ApiError::not_found)?;
        let current = row_values(fields, &row);
        let seen = rule_request(c, &current, request, uploads, false);
        if let Some(rule) = rule_sql(c, action, auth, &seen, &mut params)? {
            let check = format!(
                "SELECT 1 FROM {} {ALIAS} WHERE {where_sql} AND {rule}",
                table_ref(&c.name)
            );
            client
                .query_text_opt(&check, &params)
                .await
                .map_err(db_error)?
                .ok_or_else(ApiError::not_found)?;
        }
        return Ok((current, seen));
    }

    // plain values come to the same whatever is stored
    let seen = match action {
        RuleAction::Update => rule_request(c, &Values::new(), request, &[], false),
        _ => Cow::Borrowed(request),
    };
    if let Some(rule) = rule_sql(c, action, auth, &seen, &mut params)? {
        where_sql = format!("{where_sql} AND {rule}");
    }
    let row = client
        .query_text_opt(&select(&where_sql), &params)
        .await
        .map_err(db_error)?
        .ok_or_else(ApiError::not_found)?;
    Ok((row_values(fields, &row), seen))
}

/// Creates a record in `tx` and returns it as the caller sees it; a failure is reported to
/// the after-error hooks.
pub(crate) async fn create_in<C: TextQuery + GenericClient>(
    ctx: &WriteContext<'_>,
    tx: &C,
    c: &Collection,
    body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut FileEffects,
) -> Result<Value, ApiError> {
    let attempted = ctx
        .core
        .hooks
        .on_record_after_create_error
        .has_handlers(Some(c))
        .then(|| hook_record(c, values::defaults(c), &body));
    let result = create_checked(ctx, tx, c, body, uploads, effects).await;
    if let (Err(err), Some(values)) = (&result, attempted) {
        if reported(err) {
            failed_change(effects, ctx.registry, c, Action::Create, values, err);
        }
    }
    result
}

/// Updates a record in `tx` and returns it as the caller sees it; a failure is reported to
/// the after-error hooks.
pub(crate) async fn update_in(
    ctx: &WriteContext<'_>,
    tx: &Transaction<'_>,
    c: &Collection,
    id: &str,
    body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut FileEffects,
) -> Result<Value, ApiError> {
    let attempted = ctx
        .core
        .hooks
        .on_record_after_update_error
        .has_handlers(Some(c))
        .then(|| {
            let mut base = Values::new();
            base.insert("id".into(), json!(id));
            hook_record(c, base, &body)
        });
    let result = update_checked(ctx, tx, c, id, body, uploads, effects).await;
    if let (Err(err), Some(values)) = (&result, attempted) {
        if reported(err) {
            failed_change(effects, ctx.registry, c, Action::Update, values, err);
        }
    }
    result
}

/// Deletes a record (with its cascades) in `tx`; a failure is reported to the after-error
/// hooks.
pub(crate) async fn delete_in(
    ctx: &WriteContext<'_>,
    tx: &Transaction<'_>,
    c: &Arc<Collection>,
    id: &str,
    effects: &mut FileEffects,
) -> Result<(), ApiError> {
    // there's always an owner: the lock on the owners, the check that another remains and the
    // delete are on one transaction, so two owners deleting each other, here or on another
    // instance, can't both pass
    if c.is_superusers() {
        crate::roles::check_delete_in(ctx.core, tx, id).await?;
    }
    let result = delete_checked(ctx, tx, c, id, effects).await;
    if let Err(err) = &result {
        if reported(err)
            && ctx
                .core
                .hooks
                .on_record_after_delete_error
                .has_handlers(Some(c))
        {
            let mut values = Values::new();
            values.insert("id".into(), json!(id));
            failed_change(effects, ctx.registry, c, Action::Delete, values, err);
        }
    }
    result
}

pub(super) fn failed_change(
    effects: &mut FileEffects,
    registry: &Registry,
    c: &Collection,
    action: Action,
    mut values: Values,
    err: &ApiError,
) {
    values.remove(FIELD_PASSWORD);
    if let Some(collection) = registry.by_id(&c.id) {
        let change = Change {
            collection: collection.clone(),
            action,
            values,
        };
        effects.failed.push((change, err.clone()));
    }
}

/// Creates a record in `tx` and returns it as the caller sees it.
pub(super) async fn create_checked<C: TextQuery + GenericClient>(
    ctx: &WriteContext<'_>,
    tx: &C,
    c: &Collection,
    mut body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut FileEffects,
) -> Result<Value, ApiError> {
    let (core, auth, request) = (ctx.core, ctx.auth, ctx.request);
    ensure_allowed(c, RuleAction::Create, auth)?;
    ensure_role_may_write(c, auth, None)?;
    let failed = "Failed to create record.";

    // only superusers and managers can create verified records: with a manage rule that is a
    // condition, it is checked against the inserted record (in `insert_record`), and the record
    // is left unverified when it doesn't hold
    let manage_rule = c
        .auth_options()
        .and_then(|a| a.manage_rule.as_deref())
        .map(str::trim);
    let check_manager = c.is_auth()
        && !auth.is_superuser()
        // (whatever its form: `1` and `"true"` become true as well)
        && body.contains_key(FIELD_VERIFIED)
        && manage_rule.is_some_and(|r| !r.is_empty());
    if c.is_auth() && !auth.is_superuser() && manage_rule.is_none() {
        body.remove(FIELD_VERIFIED);
    }
    let seen = rule_request(c, &values::defaults(c), request, &uploads, true);
    let record = hook_record(c, values::defaults(c), &body);
    model_hook(ctx, &core.hooks.on_record_create, c, record, &mut body).await?;

    let mut values = values::defaults(c);
    let mut errors = Errors::new();
    let changes = values::apply_body(c, &mut values, &body, true, &mut errors);
    // (an id made before the write, when its files were stored for it: see `plan_staging`)
    if record_id(&values).is_empty() {
        if let Some(id) = uploads
            .iter()
            .filter_map(|u| u.staged.as_ref())
            .find(|s| s.fresh_id)
        {
            values.insert("id".into(), Value::String(id.record_id.clone()));
        }
    }
    values::finalize(c, &mut values, true, &request.now, &mut errors);
    let mut file_plan = files::apply(
        c,
        &mut values,
        &Values::new(),
        &body,
        uploads,
        core.settings().files.default_max_size,
        &mut errors,
    );
    values::validate(c, &values, &changes, true, &mut errors);
    check_password_confirm(c, &body, &mut errors);
    // reported with the other errors, as PocketBase does
    check_relations(tx, ctx.registry, c, &values, &mut errors).await?;
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(failed, &errors));
    }
    validate_hook(ctx, c, &values).await?;
    apply_secrets(c, &mut values, &changes, false).await?;
    if !file_plan.new.is_empty() {
        let id = values.get("id").and_then(Value::as_str).unwrap_or_default();
        files::lock_record_files(tx, &c.id, id)
            .await
            .map_err(db_error)?;
    }
    let storage = core.storage();
    effects.claim_staged(&mut file_plan, &storage);
    files::write(&storage, &mut file_plan, &mut effects.written).await?;

    let ctx = &WriteContext {
        request: &seen,
        ..*ctx
    };
    let given = hook_view(c, &values);
    let hook = &core.hooks.on_record_create_execute;
    let (record, values) = execute_hook(ctx.core, hook, c, given.clone(), |returned| async move {
        apply_execute_changes(c, &mut values, &given, returned, true, failed)?;
        let record = insert_record(ctx, tx, c, &mut values, failed, check_manager).await?;
        let written = hook_view(c, &values);
        Ok(((record, values), written))
    })
    .await?;
    record_change(effects, ctx.registry, c, Action::Create, values);
    Ok(record)
}

/// The write of a create: inserts the record, checks the create rule against it and queues
/// its realtime event.
pub(super) async fn insert_record<C: TextQuery>(
    ctx: &WriteContext<'_>,
    tx: &C,
    c: &Collection,
    values: &mut Values,
    failed: &str,
    check_manager: bool,
) -> Result<Value, ApiError> {
    let (auth, request) = (ctx.auth, ctx.request);
    let mut params = Params::default();
    let mut columns = Vec::new();
    let mut placeholders = Vec::new();
    for field in c.fields.iter().filter(|f| !f.is_generated()) {
        let value = values
            .get(&field.name)
            .cloned()
            .unwrap_or_else(|| values::default_value(field));
        let placeholder = match values::to_param(field, &value) {
            Some(p) => params.push(p),
            None => params.push_null(),
        };
        columns.push(quote_ident(&field.name));
        placeholders.push(format!("({placeholder}){}", values::sql_cast(field)));
    }
    let email_visible = email_visible_sql(c, auth, request, &mut params)?;
    let fields = visible_fields(c, auth.is_superuser());
    let sql = format!(
        "INSERT INTO {} AS {ALIAS} ({}) VALUES ({}) RETURNING {}",
        table_ref(&c.name),
        columns.join(", "),
        placeholders.join(", "),
        output_select(&fields, &email_visible)
    );
    let row = tx
        .query_text_one(&sql, &params)
        .await
        .map_err(|e| write_error(e, c, failed))?;

    let id = values
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut record = output_record(c, &fields, &row, &email_visible);
    read_stored(tx, c, &id, values).await?;
    // a record created verified by someone the manage rule doesn't let manage it is left
    // unverified, as when there is no manage rule (before the create rule is checked, so that
    // it is checked against the record as it is kept; in the create's transaction, so that
    // the record is never seen verified)
    if check_manager {
        let mut manage_params = Params::default();
        let id_param = manage_params.push(id.clone());
        let manages = match manage_rule_sql(c, request, &mut manage_params)? {
            Some(rule) => tx
                .query_text_opt(
                    &format!(
                        "SELECT 1 FROM {} {ALIAS} WHERE {ALIAS}.\"id\" = {id_param} AND {rule}",
                        table_ref(&c.name)
                    ),
                    &manage_params,
                )
                .await
                .map_err(db_error)?
                .is_some(),
            None => false,
        };
        if !manages {
            let mut unverify = Params::default();
            let id_param = unverify.push(id.clone());
            tx.query_text_opt(
                &format!(
                    "UPDATE {} SET {} = FALSE WHERE \"id\" = {id_param} RETURNING 1",
                    table_ref(&c.name),
                    quote_ident(FIELD_VERIFIED)
                ),
                &unverify,
            )
            .await
            .map_err(db_error)?;
            values.insert(FIELD_VERIFIED.into(), Value::Bool(false));
            if let Some(verified) = record.get_mut(FIELD_VERIFIED) {
                *verified = Value::Bool(false);
            }
        }
    }

    // the create rule is checked against the inserted record
    let mut rule_params = Params::default();
    let id_param = rule_params.push(id);
    if let Some(rule) = rule_sql(c, RuleAction::Create, auth, request, &mut rule_params)? {
        let check = format!(
            "SELECT 1 FROM {} {ALIAS} WHERE {ALIAS}.\"id\" = {id_param} AND {rule}",
            table_ref(&c.name)
        );
        if tx
            .query_text_opt(&check, &rule_params)
            .await
            .map_err(db_error)?
            .is_none()
        {
            // the caller's transaction is rolled back
            return Err(ApiError::bad_request(failed));
        }
    }
    Ok(record)
}

/// Updates a record in `tx` and returns it as the caller sees it.
pub(super) async fn update_checked(
    ctx: &WriteContext<'_>,
    tx: &Transaction<'_>,
    c: &Collection,
    id: &str,
    mut body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut FileEffects,
) -> Result<Value, ApiError> {
    let (core, auth, request) = (ctx.core, ctx.auth, ctx.request);
    ensure_allowed(c, RuleAction::Update, auth)?;
    ensure_role_may_write(c, auth, Some(id))?;
    let failed = "Failed to update record.";

    // the rule is checked against the current record (with @request.body available)
    let stored = all_fields(c);
    if core.hooks.on_record_update.has_handlers(Some(c)) {
        // read without the row lock, so a handler writing through the record service
        // can't wait on this transaction
        let (current, _) = allowed_record(
            tx,
            c,
            &stored,
            id,
            RuleAction::Update,
            auth,
            request,
            &uploads,
            false,
        )
        .await?;
        let record = hook_record(c, current, &body);
        model_hook(ctx, &core.hooks.on_record_update, c, record, &mut body).await?;
    }
    let (mut values, seen) = allowed_record(
        tx,
        c,
        &stored,
        id,
        RuleAction::Update,
        auth,
        request,
        &uploads,
        true,
    )
    .await?;
    let original = values.clone();
    let mut errors = Errors::new();

    // auth records: email, verified and passwords need the right to manage the record
    let mut email_changed = false;
    if c.is_auth() {
        let can_manage =
            auth.is_superuser() || {
                let mut manage_params = Params::default();
                let id_param = manage_params.push(id.to_string());
                match manage_rule_sql(c, &seen, &mut manage_params)? {
                None => false,
                Some(rule) => tx
                    .query_text_opt(&format!(
                            "SELECT 1 FROM {} {ALIAS} WHERE {ALIAS}.\"id\" = {id_param} AND {rule}",
                            table_ref(&c.name)
                        ), &manage_params)
                    .await
                    .map_err(db_error)?
                    .is_some(),
            }
            };

        let current_email = values
            .get(FIELD_EMAIL)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // (a null is an empty email, which an optional email accepts, and anything that isn't
        // a string is a change: neither may skip the check)
        let sent_email = match body.get(FIELD_EMAIL) {
            None => None,
            Some(Value::String(email)) => Some(email.clone()),
            Some(Value::Null) => Some(String::new()),
            Some(other) => Some(other.to_string()),
        };
        if let Some(new_email) = sent_email.as_deref() {
            email_changed = !new_email.eq_ignore_ascii_case(&current_email);
            if email_changed && !can_manage {
                // (PocketBase's code)
                errors.add(
                    FIELD_EMAIL,
                    "validation_values_mismatch",
                    "The email can only be changed with an email change request.",
                );
            }
        }
        if !can_manage {
            body.remove(FIELD_VERIFIED);
            let changing_password = body
                .get(FIELD_PASSWORD)
                .and_then(Value::as_str)
                .is_some_and(|p| !p.is_empty());
            if changing_password {
                let old = body
                    .get("oldPassword")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let hash = values
                    .get(FIELD_PASSWORD)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if old.is_empty() {
                    errors.add("oldPassword", "validation_required", "Cannot be blank.");
                } else if !values::verify_password(old, hash).await {
                    errors.add(
                        "oldPassword",
                        "validation_invalid_old_password",
                        "Missing or invalid old password.",
                    );
                }
            }
        }
    }

    let changes = values::apply_body(c, &mut values, &body, false, &mut errors);
    values::finalize(c, &mut values, false, &request.now, &mut errors);
    let mut file_plan = files::apply(
        c,
        &mut values,
        &original,
        &body,
        uploads,
        core.settings().files.default_max_size,
        &mut errors,
    );
    values::validate(c, &values, &changes, false, &mut errors);
    check_password_confirm(c, &body, &mut errors);
    // reported with the other errors, as PocketBase does
    check_relations(tx, ctx.registry, c, &values, &mut errors).await?;
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(failed, &errors));
    }
    validate_hook(ctx, c, &values).await?;
    apply_secrets(c, &mut values, &changes, email_changed).await?;
    if !file_plan.new.is_empty() {
        files::lock_record_files(tx, &c.id, id)
            .await
            .map_err(db_error)?;
    }
    let storage = core.storage();
    effects.claim_staged(&mut file_plan, &storage);
    files::write(&storage, &mut file_plan, &mut effects.written).await?;
    effects
        .replaced
        .push((c.id.clone(), id.to_string(), file_plan.removed));

    let given = hook_view(c, &values);
    let hook = &core.hooks.on_record_update_execute;
    let (record, values) = execute_hook(ctx.core, hook, c, given.clone(), |returned| async move {
        apply_execute_changes(c, &mut values, &given, returned, false, failed)?;
        // marked verified here: see `oauth2_api::before_verifying`
        let verified = |values: &Values| values.get(FIELD_VERIFIED) == Some(&Value::Bool(true));
        if c.is_auth()
            && !verified(&original)
            && verified(&values)
            && remove_links(tx, c, id, None).await.map_err(db_error)?
            && values.get(FIELD_TOKEN_KEY) == original.get(FIELD_TOKEN_KEY)
        {
            apply_secrets(c, &mut values, &Changes::default(), true).await?;
        }
        let record = update_record(ctx, tx, c, id, &mut values, failed).await?;
        let written = hook_view(c, &values);
        Ok(((record, values), written))
    })
    .await?;
    record_change(effects, ctx.registry, c, Action::Update, values);
    Ok(record)
}

/// The write of an update: updates the row and queues its realtime event.
pub(super) async fn update_record(
    ctx: &WriteContext<'_>,
    tx: &Transaction<'_>,
    c: &Collection,
    id: &str,
    values: &mut Values,
    failed: &str,
) -> Result<Value, ApiError> {
    let (auth, request) = (ctx.auth, ctx.request);
    let mut params = Params::default();
    let mut sets = Vec::new();
    for field in c
        .fields
        .iter()
        .filter(|f| !f.is_primary_key() && !f.is_generated())
    {
        let value = values
            .get(&field.name)
            .cloned()
            .unwrap_or_else(|| values::default_value(field));
        let placeholder = match values::to_param(field, &value) {
            Some(p) => params.push(p),
            None => params.push_null(),
        };
        sets.push(format!(
            "{} = ({placeholder}){}",
            quote_ident(&field.name),
            values::sql_cast(field)
        ));
    }
    let id_param = params.push(id.to_string());
    let email_visible = email_visible_sql(c, auth, request, &mut params)?;
    let fields = visible_fields(c, auth.is_superuser());
    let sql = format!(
        "UPDATE {} AS {ALIAS} SET {} WHERE {ALIAS}.\"id\" = {id_param} RETURNING {}",
        table_ref(&c.name),
        sets.join(", "),
        output_select(&fields, &email_visible)
    );
    let row = tx
        .query_text_one(&sql, &params)
        .await
        .map_err(|e| write_error(e, c, failed))?;
    read_stored(tx, c, id, values).await?;
    Ok(output_record(c, &fields, &row, &email_visible))
}

/// Puts what PostgreSQL computed or rounded (generated fields, and vectors, which pgvector keeps
/// in single precision) into the values just written, which the realtime event and the hooks
/// after the write are given.
async fn read_stored(
    tx: &impl TextQuery,
    c: &Collection,
    id: &str,
    values: &mut Values,
) -> Result<(), ApiError> {
    let fields: Vec<&Field> = c
        .fields
        .iter()
        .filter(|f| f.is_generated() || f.storage() == Storage::Vector)
        .collect();
    if fields.is_empty() {
        return Ok(());
    }
    let mut params = Params::default();
    let sql = format!(
        "SELECT {} FROM {} {ALIAS} WHERE {ALIAS}.\"id\" = {}",
        select_list(&fields),
        table_ref(&c.name),
        params.push(id.to_string())
    );
    let row = tx.query_text_one(&sql, &params).await.map_err(db_error)?;
    values.extend(row_values(&fields, &row));
    Ok(())
}

pub(super) fn record_change(
    effects: &mut FileEffects,
    registry: &Registry,
    c: &Collection,
    action: Action,
    values: Values,
) {
    if let Some(collection) = registry.by_id(&c.id) {
        effects.changes.push(Change {
            collection: collection.clone(),
            action,
            values,
        });
    }
}

/// Deletes a record (with its cascades) in `tx`.
pub(super) async fn delete_checked(
    ctx: &WriteContext<'_>,
    tx: &Transaction<'_>,
    c: &Arc<Collection>,
    id: &str,
    effects: &mut FileEffects,
) -> Result<(), ApiError> {
    let (auth, request) = (ctx.auth, ctx.request);
    ensure_allowed(c, RuleAction::Delete, auth)?;
    ensure_role_may_write(c, auth, None)?;
    let mut params = Params::default();
    let id_param = params.push(id.to_string());
    let mut where_sql = format!("{ALIAS}.\"id\" = {id_param}");
    if let Some(rule) = rule_sql(c, RuleAction::Delete, auth, request, &mut params)? {
        where_sql = format!("{where_sql} AND {rule}");
    }
    let hooks = &ctx.core.hooks;
    let mut current = Map::new();
    if hooks.on_record_delete.has_handlers(Some(c))
        || hooks.on_record_delete_execute.has_handlers(Some(c))
    {
        let stored = all_fields(c);
        let row = tx
            .query_text_opt(
                &format!(
                    "SELECT {} FROM {} {ALIAS} WHERE {where_sql}",
                    select_list(&stored),
                    table_ref(&c.name)
                ),
                &params,
            )
            .await
            .map_err(db_error)?
            .ok_or_else(ApiError::not_found)?;
        let mut record = row_values(&stored, &row);
        record.remove(FIELD_PASSWORD);
        current = hook_view(c, &record);
        // changes are ignored: the record is deleted
        model_hook(ctx, &hooks.on_record_delete, c, record, &mut Map::new()).await?;
    }
    time_series::unpack(tx, c, ALIAS, &where_sql, &params)
        .await
        .map_err(db_error)?;
    tx.query_text_opt(
        &format!(
            "SELECT 1 FROM {} {ALIAS} WHERE {where_sql} FOR UPDATE OF {ALIAS}",
            table_ref(&c.name)
        ),
        &params,
    )
    .await
    .map_err(db_error)?
    .ok_or_else(ApiError::not_found)?;

    if c.is_superusers() {
        // serializes concurrent deletes, so two can't remove the last two superusers
        tx.batch_execute(&format!(
            "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
            table_ref(&c.name)
        ))
        .await
        .map_err(db_error)?;
        let count: i64 = tx
            .query_one(&format!("SELECT count(*) FROM {}", table_ref(&c.name)), &[])
            .await
            .map_err(db_error)?
            .get(0);
        if count <= 1 {
            return Err(ApiError::bad_request(
                "You can't delete the only existing superuser.",
            ));
        }
    }

    // the write; changes to the record are ignored
    let hook = &hooks.on_record_delete_execute;
    execute_hook(ctx.core, hook, c, current.clone(), |_| async move {
        let mut walk = DeleteWalk::start(tx, ctx.registry, &c.id, &[id.to_string()]).await?;
        let walked = async {
            delete_with_references(
                ctx.core,
                tx,
                ctx.registry,
                c.clone(),
                id.to_string(),
                0,
                &mut walk,
            )
            .await?;
            walk.finish(tx, ctx.registry).await
        }
        .await;
        // also when the delete is refused: what it changed is rolled back, and the after-error
        // hooks are told (FileEffects::settle); only a delete that went through removes files
        effects.changes.append(&mut walk.changes);
        walked?;
        effects.deleted_records.extend(walk.visited);
        Ok(((), current))
    })
    .await
}

/// The record a request hook sees for an update or delete: the current record, if the
/// caller's rule for the action allows it (404 otherwise).
pub(super) async fn current_for_hook(
    core: &Core,
    c: &Collection,
    id: &str,
    action: RuleAction,
    auth: &RequestAuth,
    request: &RequestInfo,
    uploads: &[files::Upload],
) -> Result<Values, ApiError> {
    let client = pooled(core).await?;
    current_in(&client, c, id, action, auth, request, uploads).await
}

/// The record a hook sees for an update or delete request, read with `client` (a batch's
/// transaction sees the batch's earlier writes): 404 when the rule doesn't allow it.
pub(crate) async fn current_in(
    client: &impl TextQuery,
    c: &Collection,
    id: &str,
    action: RuleAction,
    auth: &RequestAuth,
    request: &RequestInfo,
    uploads: &[files::Upload],
) -> Result<Values, ApiError> {
    let fields = visible_fields(c, true);
    let (record, _) = allowed_record(
        client, c, &fields, id, action, auth, request, uploads, false,
    )
    .await?;
    Ok(record)
}

pub(crate) fn into_map(record: Value) -> Map<String, Value> {
    match record {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}
/// Verifies that all referenced records exist.
pub(super) async fn check_relations(
    client: &impl GenericClient,
    registry: &Registry,
    c: &Collection,
    values: &Values,
    errors: &mut Errors,
) -> Result<(), ApiError> {
    for field in &c.fields {
        let FieldKind::Relation(options) = &field.kind else {
            continue;
        };
        if errors.contains(&field.name) {
            continue;
        }
        let ids = values::as_strings(values.get(&field.name).unwrap_or(&Value::Null));
        if ids.is_empty() {
            continue;
        }
        let target_name = if options.collection_id == c.id {
            c.name.clone()
        } else {
            match registry.by_id(&options.collection_id) {
                Some(t) => t.name.clone(),
                None => {
                    errors.add(
                        &field.name,
                        "validation_missing_rel_collection",
                        "Relation connection is missing or cannot be accessed.",
                    );
                    continue;
                }
            }
        };
        let json_ids = Value::Array(ids.iter().cloned().map(Value::String).collect()).to_string();
        let found: i64 = client
            .query_one(
                &format!(
                    "SELECT count(*) FROM {} WHERE id IN (SELECT jsonb_array_elements_text($1::text::jsonb))",
                    table_ref(&target_name)
                ),
                &[&json_ids],
            )
            .await
            .map_err(db_error)?
            .get(0);
        if found != ids.len() as i64 {
            errors.add(
                &field.name,
                "validation_missing_rel_records",
                "Failed to find all relation records with the provided ids.",
            );
        }
    }
    Ok(())
}

/// A dashboard role's limit on writing the superusers and their OAuth2 links, where the write
/// happens (see [`crate::roles::may_write_record`]).
fn ensure_role_may_write(
    c: &Collection,
    auth: &RequestAuth,
    own_update: Option<&str>,
) -> Result<(), ApiError> {
    if crate::roles::may_write_record(c, auth, own_update) {
        return Ok(());
    }
    let role = auth.role.map(|r| r.as_str()).unwrap_or_default();
    Err(ApiError::forbidden(format!(
        "Your role ({role}) doesn't allow this."
    )))
}
