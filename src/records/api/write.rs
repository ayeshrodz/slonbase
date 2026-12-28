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
/// connection. A client that leaves while its write waits takes the write with it: nothing has
/// begun, and the queue for turns isn't held to any length.
pub(crate) async fn password_turn(
    core: &Core,
    may_set_password: bool,
) -> Result<Option<tokio::sync::SemaphorePermit<'_>>, ApiError> {
    if !may_set_password {
        return Ok(None);
    }
    match crate::detach::while_client_waits(core.password_writes.acquire()).await {
        Some(turn) => Ok(turn.ok()),
        None => Err(ApiError::new(
            axum::http::StatusCode::REQUEST_TIMEOUT,
            "The client left before the write began.",
        )),
    }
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
/// It returns the files stored, to be handed over to the write's [`Ledger`], which removes
/// them if it fails or doesn't use them. When they can't be stored, none is: the write fails
/// with that error, as a write does, its after-error hooks told.
pub(crate) async fn stage_uploads(
    ctx: &WriteContext<'_>,
    c: &Collection,
    body: &Map<String, Value>,
    uploads: &mut [files::Upload],
    target: Staging<'_>,
) -> files::HeldFiles {
    let plan = plan_staging(ctx, c, body, uploads, target).await;
    store_or_mark(ctx.core, plan, uploads.iter_mut()).await
}

/// Stores the files of `plan` (see [`files::store_staged`]); when that fails, notes why on
/// `uploads`, so that their writes report the failure as theirs without storing anything.
pub(crate) async fn store_or_mark<'u>(
    core: &Core,
    plan: files::FilePlan,
    uploads: impl Iterator<Item = &'u mut files::Upload>,
) -> files::HeldFiles {
    match files::store_staged(&core.storage(), plan).await {
        Ok(held) => held,
        Err(err) => {
            tracing::warn!(error = ?err.details, "failed to store files before their write");
            for staged in uploads.filter_map(|u| u.staged.as_mut()) {
                staged.failed = Some(Box::new(err.clone()));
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
            failed: None,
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
    let client = crate::records::unit::pooled(core).await.ok()?;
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
        time_series::unpack(client, c, ALIAS, &where_sql, &params).await?;
        // (not FOR UPDATE: a record that refers to this one locks its key, and that change
        // needn't wait for this update)
        format!(" FOR NO KEY UPDATE OF {ALIAS}")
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
            .await?
            .ok_or_else(ApiError::not_found)?;
        let current = row_values(fields, &row)?;
        let seen = rule_request(c, &current, request, uploads, false);
        if let Some(rule) = rule_sql(c, action, auth, &seen, &mut params)? {
            let check = format!(
                "SELECT 1 FROM {} {ALIAS} WHERE {where_sql} AND {rule}",
                table_ref(&c.name)
            );
            client
                .query_text_opt(&check, &params)
                .await?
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
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok((row_values(fields, &row)?, seen))
}

/// Creates a record in `tx` and returns it as the caller sees it; a failure is reported to
/// the after-error hooks.
pub(crate) async fn create_in<C: TextQuery + GenericClient>(
    ctx: &WriteContext<'_>,
    tx: &C,
    c: &Collection,
    body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut Ledger,
) -> Result<Value, ApiError> {
    let attempted = ctx
        .core
        .hooks
        .on_record_after_create_error
        .has_handlers(Some(c))
        .then(|| hook_record(c, values::defaults(c), &body));
    // the role asked for a new superuser is read first, so a wrong one makes nothing
    let role = new_superuser_role(ctx, c)?;
    let mut result = create_checked(ctx, tx, c, body, uploads, effects).await;
    if let (Some(role), Ok(record)) = (role, &result) {
        let id = record["id"].as_str().unwrap_or_default();
        if let Err(err) = crate::settings::set_role_in(ctx.core, tx, effects, id, role).await {
            result = Err(err);
        }
    }
    if let (Err(err), Some(values)) = (&result, attempted) {
        if reported(err) {
            failed_change(effects, ctx.registry, c, Action::Create, values, None, err);
        }
    }
    result
}

/// The role other than owner that the `role` query parameter of a create asks for a new
/// superuser, if it does.
fn new_superuser_role(
    ctx: &WriteContext<'_>,
    c: &Collection,
) -> Result<Option<crate::roles::Role>, ApiError> {
    if !c.is_superusers() {
        return Ok(None);
    }
    let Some(asked) = ctx.request.query.get("role") else {
        return Ok(None);
    };
    crate::roles::require_role(ctx.core, ctx.auth, crate::roles::Role::Owner)?;
    let role = crate::roles::Role::parse(asked)
        .ok_or_else(|| ApiError::bad_request("role must be owner, admin, developer or viewer."))?;
    Ok((role != crate::roles::Role::Owner).then_some(role))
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
    effects: &mut Ledger,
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
    let (result, original) = update_checked(ctx, tx, c, id, body, uploads, effects).await;
    if let (Err(err), Some(values)) = (&result, attempted) {
        if reported(err) {
            failed_change(
                effects,
                ctx.registry,
                c,
                Action::Update,
                values,
                original,
                err,
            );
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
    effects: &mut Ledger,
) -> Result<(), ApiError> {
    // there's always an owner: the lock on the owners, the check that another remains and the
    // delete are on one transaction, so two owners deleting each other, here or on another
    // instance, can't both pass
    if c.is_superusers() {
        crate::roles::check_delete_in(ctx.core, tx, id).await?;
    }
    // (its own scope: a delete from a hook of a create is not part of that create)
    let delete = async {
        let result = delete_checked(ctx, tx, c, id, effects).await;
        (result, crate::records::hook_state::stored(c, id))
    };
    let (result, original) = crate::records::hook_state::updating(delete).await;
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
            failed_change(
                effects,
                ctx.registry,
                c,
                Action::Delete,
                values,
                original,
                err,
            );
        }
    }
    result
}

pub(super) fn failed_change(
    effects: &mut Ledger,
    registry: &Registry,
    c: &Collection,
    action: Action,
    mut values: Values,
    original: Option<Values>,
    err: &ApiError,
) {
    values.remove(FIELD_PASSWORD);
    if let Some(collection) = registry.by_id(&c.id) {
        let change = Change {
            collection: collection.clone(),
            action,
            values,
            original,
        };
        effects.write_failed(change, err.clone());
    }
}

/// Creates a record in `tx` and returns it as the caller sees it.
pub(super) async fn create_checked<C: TextQuery + GenericClient>(
    ctx: &WriteContext<'_>,
    tx: &C,
    c: &Collection,
    body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut Ledger,
) -> Result<Value, ApiError> {
    let write = create_checked_inner(ctx, tx, c, body, uploads, effects);
    crate::records::hook_state::creating(write).await
}

async fn create_checked_inner<C: TextQuery + GenericClient>(
    ctx: &WriteContext<'_>,
    tx: &C,
    c: &Collection,
    mut body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut Ledger,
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
    let mut record = hook_record(c, values::defaults(c), &body);
    // as in PocketBase, the create hooks have the id
    if core.hooks.on_record_create.has_handlers(Some(c)) && record_id(&record).is_empty() {
        // (the one files were already stored for, if any: see `plan_staging`)
        let staged = uploads.iter().filter_map(|u| u.staged.as_ref());
        let id = match staged
            .filter(|s| s.fresh_id)
            .map(|s| s.record_id.clone())
            .next()
        {
            Some(id) => Some(id),
            None => {
                let mut values = values::defaults(c);
                values::finalize(c, &mut values, true, &request.now, &mut Errors::new());
                Some(record_id(&values).to_string()).filter(|id| !id.is_empty())
            }
        };
        if let Some(id) = id {
            body.insert("id".into(), Value::String(id));
            record = hook_record(c, values::defaults(c), &body);
        }
    }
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
    check_relations(tx, ctx.registry, c, &values, None, &mut errors).await?;
    if !errors.is_empty() {
        let error = ApiError::invalid_data(failed, &errors);
        return Err(withhold_details(ctx, tx, c, &values, &seen, failed, error).await);
    }
    if let Err(error) = validate_hook(ctx, c, &values).await {
        return Err(withhold_details(ctx, tx, c, &values, &seen, failed, error).await);
    }
    apply_secrets(c, &mut values, &changes, false).await?;
    if !file_plan.new.is_empty() {
        let id = values.get("id").and_then(Value::as_str).unwrap_or_default();
        files::lock_record_files(tx, &c.id, id).await?;
    }
    let storage = core.storage();
    effects.claim_staged(&mut file_plan, &storage);
    files::write(&storage, &mut file_plan, effects.written_files()).await?;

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
    record_change(effects, ctx.registry, c, Action::Create, values, None);
    Ok(record)
}

/// Whether what is wrong with a new record's fields is only told to a caller for whom the
/// create rule holds: it says whether an address or another unique value is taken, and
/// whether a related record exists.
fn field_errors_need_the_rule(c: &Collection, auth: &RequestAuth) -> bool {
    !auth.is_superuser()
        && c.rule(RuleAction::Create)
            .is_some_and(|r| !r.trim().is_empty())
}

/// `error`, without its field errors when the create rule doesn't hold for the submitted
/// record (or can't be asked), as PocketBase answers.
async fn withhold_details<C: TextQuery>(
    ctx: &WriteContext<'_>,
    tx: &C,
    c: &Collection,
    values: &Values,
    seen: &RequestInfo,
    failed: &str,
    error: ApiError,
) -> ApiError {
    if error.data.is_empty()
        || !field_errors_need_the_rule(c, ctx.auth)
        || create_rule_holds(ctx, tx, c, values, seen)
            .await
            .unwrap_or(false)
    {
        return error;
    }
    ApiError::bad_request(failed)
}

/// Whether the create rule holds for `values`, which haven't been (or couldn't be) inserted:
/// it is asked of a row made of them.
async fn create_rule_holds<C: TextQuery>(
    ctx: &WriteContext<'_>,
    tx: &C,
    c: &Collection,
    values: &Values,
    seen: &RequestInfo,
) -> Result<bool, ApiError> {
    let mut params = Params::default();
    let mut columns = Vec::new();
    let mut generated = Vec::new();
    for field in &c.fields {
        let name = quote_ident(&field.name);
        if field.is_generated() {
            let compiled = crate::collections::generated::compile(c, field)
                .map_err(|e| ApiError::internal(anyhow::anyhow!("generated field: {e}")))?;
            generated.push(format!(", ({}) AS {name}", compiled.sql));
            continue;
        }
        let value = values
            .get(&field.name)
            .cloned()
            .unwrap_or_else(|| values::default_value(field));
        let placeholder = match values::to_param(field, &value) {
            Some(p) => params.push(p),
            None => params.push_null(),
        };
        let cast = match values::sql_cast(field) {
            "" => "::text",
            cast => cast,
        };
        let collation = match field.is_case_insensitive() {
            true => format!(" COLLATE {}", crate::collections::model::CASE_COLLATION),
            false => String::new(),
        };
        columns.push(format!("(({placeholder}){cast}){collation} AS {name}"));
    }
    let Some(rule) = rule_sql(c, RuleAction::Create, ctx.auth, seen, &mut params)? else {
        return Ok(true);
    };
    let sql = format!(
        "SELECT 1 FROM (SELECT submitted.*{} FROM (SELECT {}) AS submitted) AS {ALIAS} WHERE {rule}",
        generated.concat(),
        columns.join(", ")
    );
    Ok(tx.query_text_opt(&sql, &params).await?.is_some())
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
        let value = format!("({placeholder}){}", values::sql_cast(field));
        let stored = format!(
            "(NULL::{}).{}",
            table_ref(&c.name),
            quote_ident(&field.name)
        );
        placeholders.push(typed_as_column(field, value, &stored));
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
    // (a failed statement ends its transaction, unless it can go back to before it: the
    // create rule is still to be asked about who may see what went wrong)
    let guarded = field_errors_need_the_rule(c, auth);
    if guarded {
        tx.query_text_opt("SAVEPOINT slonbase_create", &Params::default())
            .await?;
    }
    let row = match tx.query_text_one(&sql, &params).await {
        Ok(row) => row,
        Err(e) => {
            let error = write_error(e, c, failed);
            if !guarded {
                return Err(error);
            }
            tx.query_text_opt("ROLLBACK TO SAVEPOINT slonbase_create", &Params::default())
                .await?;
            return Err(withhold_details(ctx, tx, c, values, request, failed, error).await);
        }
    };

    let id = values
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut record = output_record(c, &fields, &row, &email_visible)?;
    read_stored(tx, c, &id, values).await?;
    super::marks::remember(c, values);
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
                .await?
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
            .await?;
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
        if tx.query_text_opt(&check, &rule_params).await?.is_none() {
            // the caller's transaction is rolled back
            return Err(ApiError::bad_request(failed));
        }
    }
    Ok(record)
}

/// Updates a record in `tx` and returns it as the caller sees it, with the record as it was
/// before (`None` where the update failed before reading it).
pub(super) async fn update_checked(
    ctx: &WriteContext<'_>,
    tx: &Transaction<'_>,
    c: &Collection,
    id: &str,
    body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut Ledger,
) -> (Result<Value, ApiError>, Option<Map<String, Value>>) {
    let write = async {
        let result = update_checked_inner(ctx, tx, c, id, body, uploads, effects).await;
        (result, crate::records::hook_state::stored(c, id))
    };
    crate::records::hook_state::updating(write).await
}

async fn update_checked_inner(
    ctx: &WriteContext<'_>,
    tx: &Transaction<'_>,
    c: &Collection,
    id: &str,
    mut body: Map<String, Value>,
    uploads: Vec<files::Upload>,
    effects: &mut Ledger,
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
        crate::records::hook_state::set_original(c, &hook_view(c, &current));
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
    // for `original()` in the hooks of this update, and in those that follow it
    let before = hook_view(c, &original);
    crate::records::hook_state::set_original(c, &before);
    let read_after = core.hooks.after_hook(Action::Update).has_handlers(Some(c))
        || core.hooks.error_hook(Action::Update).has_handlers(Some(c));
    let before = read_after.then_some(before);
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
                    .await?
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
                } else if !values::verify_password(old, hash).await? {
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
    check_relations(tx, ctx.registry, c, &values, Some(&original), &mut errors).await?;
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(failed, &errors));
    }
    validate_hook(ctx, c, &values).await?;
    apply_secrets(c, &mut values, &changes, email_changed).await?;
    if !file_plan.new.is_empty() {
        files::lock_record_files(tx, &c.id, id).await?;
    }
    let storage = core.storage();
    effects.claim_staged(&mut file_plan, &storage);
    files::write(&storage, &mut file_plan, effects.written_files()).await?;
    effects
        .replaced_files(tx, &c.id, id, file_plan.removed)
        .await
        .map_err(ApiError::from)?;

    let given = hook_view(c, &values);
    let hook = &core.hooks.on_record_update_execute;
    let (record, values) = execute_hook(ctx.core, hook, c, given.clone(), |returned| async move {
        apply_execute_changes(c, &mut values, &given, returned, false, failed)?;
        // marked verified here: see `oauth2_api::before_verifying`
        let verified = |values: &Values| values.get(FIELD_VERIFIED) == Some(&Value::Bool(true));
        if c.is_auth()
            && !verified(&original)
            && verified(&values)
            && remove_links(tx, c, id, None).await?
            && values.get(FIELD_TOKEN_KEY) == original.get(FIELD_TOKEN_KEY)
        {
            apply_secrets(c, &mut values, &Changes::default(), true).await?;
        }
        let record = update_record(ctx, tx, c, id, &mut values, failed).await?;
        let written = hook_view(c, &values);
        Ok(((record, values), written))
    })
    .await?;
    record_change(effects, ctx.registry, c, Action::Update, values, before);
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
        let column = quote_ident(&field.name);
        let value = format!("({placeholder}){}", values::sql_cast(field));
        let value = typed_as_column(field, value, &format!("{ALIAS}.{column}"));
        sets.push(format!("{column} = {value}"));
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
    super::marks::remember(c, values);
    Ok(output_record(c, &fields, &row, &email_visible)?)
}

/// `value`, which PostgreSQL refuses to write when the column (`stored`) no longer holds what
/// the field did. A JSON list would otherwise be stored as text in a field that now takes one
/// value; `value` is never null for a list, so `stored` only gives the type.
fn typed_as_column(field: &Field, value: String, stored: &str) -> String {
    if field.storage() == Storage::Multi {
        format!("COALESCE({value}, {stored})")
    } else {
        value
    }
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
    let row = tx.query_text_one(&sql, &params).await?;
    values.extend(row_values(&fields, &row)?);
    Ok(())
}

pub(super) fn record_change(
    effects: &mut Ledger,
    registry: &Registry,
    c: &Collection,
    action: Action,
    values: Values,
    original: Option<Values>,
) {
    if let Some(collection) = registry.by_id(&c.id) {
        effects.changed(Change {
            collection: collection.clone(),
            action,
            values,
            original,
        });
    }
}

/// Deletes a record (with its cascades) in `tx`.
pub(super) async fn delete_checked(
    ctx: &WriteContext<'_>,
    tx: &Transaction<'_>,
    c: &Arc<Collection>,
    id: &str,
    effects: &mut Ledger,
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
        || hooks.on_record_after_delete_error.has_handlers(Some(c))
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
            .await?
            .ok_or_else(ApiError::not_found)?;
        let mut record = row_values(&stored, &row)?;
        record.remove(FIELD_PASSWORD);
        current = hook_view(c, &record);
        // for `original()`: what one handler changes in its record isn't stored
        crate::records::hook_state::set_original(c, &current);
        // changes are ignored: the record is deleted
        model_hook(ctx, &hooks.on_record_delete, c, record, &mut Map::new()).await?;
    }
    time_series::unpack(tx, c, ALIAS, &where_sql, &params).await?;
    tx.query_text_opt(
        &format!(
            "SELECT 1 FROM {} {ALIAS} WHERE {where_sql} FOR UPDATE OF {ALIAS}",
            table_ref(&c.name)
        ),
        &params,
    )
    .await?
    .ok_or_else(ApiError::not_found)?;

    if c.is_superusers() {
        // serializes concurrent deletes, so two can't remove the last two superusers
        tx.batch_execute(&format!(
            "LOCK TABLE {} IN SHARE ROW EXCLUSIVE MODE",
            table_ref(&c.name)
        ))
        .await?;
        let count: i64 = tx
            .query_one(&format!("SELECT count(*) FROM {}", table_ref(&c.name)), &[])
            .await?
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
        let mut walk = DeleteWalk::start(
            tx,
            ctx.registry,
            &c.id,
            &[id.to_string()],
            Kept::for_delete(ctx.core),
        )
        .await?;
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
            walk.finish(tx, ctx.registry).await?;
            // the records kept for the hooks are confirmed on disk before the commit, so a disk
            // that can't take them fails the delete, which is rolled back
            walk.changes.finish().await
        }
        .await;
        // also when the delete is refused: what it changed is rolled back, and the after-error
        // hooks are told (Ledger::apply); only a delete that went through removes files
        walk.changes.report(effects);
        walked?;
        effects
            .deleted_records(tx, ctx.registry, walk.visited)
            .await
            .map_err(ApiError::from)?;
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
    let client = crate::records::unit::pooled(core).await?;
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
/// The row lock that keeps a record from being deleted while a new reference to it is
/// written: none for a view (it has no rows of its own to lock) or a compressed time series
/// (TimescaleDB locks none of its compressed rows).
pub(crate) fn lock_of_targets(target: &Collection) -> &'static str {
    if target.is_view() || time_series::compressed(target) {
        ""
    } else {
        " ORDER BY id FOR KEY SHARE"
    }
}

/// Verifies that all referenced records exist. Those the record didn't name before (all of
/// them without `stored`) are locked, so that none is deleted before the write commits: a
/// delete that came first is waited for, and one that comes after finds this record. Records it
/// already named are left unlocked: their delete locks them first, then this record.
pub(super) async fn check_relations(
    client: &impl GenericClient,
    registry: &Registry,
    c: &Collection,
    values: &Values,
    stored: Option<&Values>,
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
        let target = if options.collection_id == c.id {
            c
        } else {
            match registry.by_id(&options.collection_id) {
                Some(t) => &**t,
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
        let before: HashSet<String> = stored
            .and_then(|s| s.get(&field.name))
            .map(values::as_strings)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let (kept, added): (Vec<&String>, Vec<&String>) =
            ids.iter().partition(|id| before.contains(*id));
        let lock = lock_of_targets(target);
        let mut found = 0;
        for (ids, lock) in [(&kept, ""), (&added, lock)] {
            if ids.is_empty() {
                continue;
            }
            found += client
                .query(
                    &format!(
                        "SELECT id FROM {} WHERE id = ANY($1::text[]){lock}",
                        table_ref(&target.name)
                    ),
                    &[ids],
                )
                .await?
                .len();
        }
        if found != ids.len() {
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
