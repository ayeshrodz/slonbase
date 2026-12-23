//! The record hooks around a write (model, validate and execute), run as PocketBase runs them.

use super::*;

/// Fields a model hook never sees or changes.
pub(super) const SECRET_FIELDS: [&str; 1] = [FIELD_TOKEN_KEY];

/// Runs a model hook (`on_record_create`, ...) on `record` and merges what its handlers
/// changed into `body`, so the change goes through the usual validation.
pub(super) async fn model_hook(
    ctx: &WriteContext<'_>,
    hook: &crate::hooks::Hook<crate::hooks::RecordEvent>,
    c: &Collection,
    mut record: Map<String, Value>,
    body: &mut Map<String, Value>,
) -> Result<(), ApiError> {
    if !hook.has_handlers(Some(c)) {
        return Ok(());
    }
    for key in SECRET_FIELDS {
        record.remove(key);
    }
    let e = crate::hooks::RecordEvent {
        core: ctx.core.clone(),
        collection: Arc::new(c.clone()),
        record: record.clone(),
    };
    let mut after = run_to_the_write(hook, c, e).await?.record;
    for key in SECRET_FIELDS {
        after.remove(key);
    }
    let password = after.get(FIELD_PASSWORD);
    if let Some(value) = password.filter(|v| record.get(FIELD_PASSWORD) != Some(*v)) {
        body.insert("passwordConfirm".into(), value.clone());
    }
    apply_hook_changes(body, &record, after);
    Ok(())
}

/// Runs the handlers of a model hook. One that doesn't call `next` cancels the write.
pub(super) async fn run_to_the_write(
    hook: &crate::hooks::Hook<crate::hooks::RecordEvent>,
    c: &Collection,
    e: crate::hooks::RecordEvent,
) -> Result<crate::hooks::RecordEvent, ApiError> {
    let (e, ran) = hook
        .trigger_through(Some(c), e, |e| async { Ok(e) })
        .await?;
    if !ran {
        return Err(cancelled());
    }
    Ok(e)
}

fn cancelled() -> ApiError {
    ApiError::bad_request("The write was cancelled by a hook.")
}

/// Puts into `body` what handlers changed between `before`, the record they were given, and
/// `after`. A field they left alone keeps what was sent, so a modifier (`n+`) stays one and is
/// applied to the record as the write finds it.
pub(crate) fn apply_hook_changes(
    body: &mut Map<String, Value>,
    before: &Map<String, Value>,
    after: Map<String, Value>,
) {
    let drop_field = |body: &mut Map<String, Value>, field: &str| {
        body.retain(|key, _| values::modified_field(key) != Some(field));
    };
    for key in before.keys() {
        if !after.contains_key(key) {
            drop_field(body, key);
            body.shift_remove(key);
        }
    }
    for (key, value) in after {
        if before.get(&key).is_some_and(|was| same(was, &value)) {
            continue;
        }
        drop_field(body, &key);
        body.insert(key, value);
    }
}

/// Whether two values are the same to a JavaScript handler, whose numbers are all doubles: an
/// integer past 2^53 that was only passed through isn't a change.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a == b || a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, a)| b.get(k).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

/// Runs the `on_record_validate` handlers on the validated values (changes are ignored).
pub(super) async fn validate_hook(
    ctx: &WriteContext<'_>,
    c: &Collection,
    values: &Values,
) -> Result<(), ApiError> {
    let hook = &ctx.core.hooks.on_record_validate;
    if !hook.has_handlers(Some(c)) {
        return Ok(());
    }
    let mut record = values.clone();
    record.remove(FIELD_PASSWORD);
    for key in SECRET_FIELDS {
        record.remove(key);
    }
    let e = crate::hooks::RecordEvent {
        core: ctx.core.clone(),
        collection: Arc::new(c.clone()),
        record,
    };
    hook.trigger(Some(c), e, |e| async { Ok(e) }).await?;
    Ok(())
}

/// The record as hooks see it: `base` with the body applied as the write applies it, casts
/// and modifiers included. A value the field can't take stays as it was sent, for the
/// validation to refuse.
pub(super) fn hook_record(
    c: &Collection,
    base: Values,
    body: &Map<String, Value>,
) -> Map<String, Value> {
    let mut record = base.clone();
    // (an update keeps the id it has)
    let has_id = base
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty());
    for field in &c.fields {
        if matches!(field.kind, FieldKind::File(_)) {
            if let Some(names) = file_names(field, &base, body) {
                record.insert(field.name.clone(), names);
            }
            continue;
        }
        // (the write sets these itself)
        if matches!(field.kind, FieldKind::Autodate(_))
            || field.is_generated()
            || (field.is_primary_key() && has_id)
        {
            continue;
        }
        if let Some(value) = body.get(&field.name) {
            record.insert(field.name.clone(), value.clone());
        }
    }
    let mut applied = base;
    let mut errors = Errors::new();
    let changes = values::apply_body(c, &mut applied, body, true, &mut errors);
    for name in changes
        .fields
        .iter()
        .filter(|name| !(has_id && *name == "id"))
    {
        // (a modifier of a field `base` doesn't have would read as applied to nothing)
        if record.contains_key(name) && !errors.contains(name) {
            if let Some(value) = applied.get(name) {
                record.insert(name.clone(), value.clone());
            }
        }
    }
    record.remove(FIELD_PASSWORD);
    if let Some(password) = body.get(FIELD_PASSWORD) {
        record.insert(FIELD_PASSWORD.into(), password.clone());
    }
    record
}

/// The names a file field is left with when the body keeps or removes some: like the write
/// (see `files::apply`), which takes new files from uploads only. `None` when the body says
/// nothing about the field.
fn file_names(
    field: &crate::collections::model::Field,
    base: &Values,
    body: &Map<String, Value>,
) -> Option<Value> {
    let keep = body.get(&field.name);
    let removed = body.get(&format!("{}-", field.name));
    if keep.is_none() && removed.is_none() {
        return None;
    }
    let mut names = values::as_strings(base.get(&field.name).unwrap_or(&Value::Null));
    if let Some(keep) = keep.map(values::as_strings) {
        names.retain(|name| keep.contains(name));
    }
    if let Some(removed) = removed.map(values::as_strings) {
        names.retain(|name| !removed.contains(name));
    }
    Some(if field.is_multi() {
        Value::Array(names.into_iter().map(Value::String).collect())
    } else {
        Value::String(names.pop().unwrap_or_default())
    })
}

/// The record of a create or update request hook: [`hook_record`] with what else was sent
/// (`passwordConfirm`, keys that aren't fields).
pub(crate) fn request_record(
    c: &Collection,
    base: Values,
    body: &Map<String, Value>,
) -> Map<String, Value> {
    let mut record = hook_record(c, base, body);
    for field in c.fields.iter().filter(|f| f.is_secret()) {
        if !body.contains_key(&field.name) {
            record.remove(&field.name);
        }
    }
    for (key, value) in body {
        let field = values::modified_field(key).unwrap_or(key);
        if c.field(field).is_none() {
            record.insert(key.clone(), value.clone());
        }
    }
    record
}

/// The record as execute hooks see it: the values without secrets and passwords.
pub(super) fn hook_view(c: &Collection, values: &Values) -> Map<String, Value> {
    let mut record = values.clone();
    for field in c.fields.iter().filter(|f| f.is_secret()) {
        record.remove(&field.name);
    }
    record
}

/// Applies what execute handlers changed in the record to `values`, checked like the
/// request's values (files, passwords and the id can't change there).
pub(super) fn apply_execute_changes(
    c: &Collection,
    values: &mut Values,
    given: &Map<String, Value>,
    returned: Map<String, Value>,
    create: bool,
    failed: &str,
) -> Result<(), ApiError> {
    let mut body = Map::new();
    for (key, value) in returned {
        let Some(field) = c.field(&key) else {
            continue;
        };
        let fixed =
            field.is_secret() || field.is_primary_key() || matches!(field.kind, FieldKind::File(_));
        if !fixed && given.get(&key) != Some(&value) {
            body.insert(key, value);
        }
    }
    if body.is_empty() {
        return Ok(());
    }
    let mut errors = Errors::new();
    let changes = values::apply_body(c, values, &body, create, &mut errors);
    values::validate(c, values, &changes, create, &mut errors);
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(failed, &errors));
    }
    Ok(())
}

/// Runs an execute hook (`on_record_create_execute`, ...) around `write`, the write itself.
/// Handlers' `next` runs it, so code after `next` runs after the write, in the transaction,
/// and sees what `write` returns as written. `write` gets the record as the handlers left
/// it. A handler that doesn't call `next` cancels the write.
pub(super) async fn execute_hook<T, F, Fut>(
    core: &Arc<Core>,
    hook: &crate::hooks::Hook<crate::hooks::RecordEvent>,
    c: &Collection,
    record: Map<String, Value>,
    write: F,
) -> Result<T, ApiError>
where
    F: FnOnce(Map<String, Value>) -> Fut,
    Fut: Future<Output = Result<(T, Map<String, Value>), ApiError>>,
{
    if !hook.has_handlers(Some(c)) {
        return write(record).await.map(|(out, _)| out);
    }
    // the handlers run as their own future ('static, so it can't hold the transaction):
    // `next` hands the record over to the write here and waits for it
    let (start, started) = tokio::sync::oneshot::channel::<Map<String, Value>>();
    let (finish, finished) =
        tokio::sync::oneshot::channel::<Result<Map<String, Value>, ApiError>>();
    let e = crate::hooks::RecordEvent {
        core: core.clone(),
        collection: Arc::new(c.clone()),
        record,
    };
    let hooked = hook.trigger(Some(c), e, move |mut e| async move {
        let _ = start.send(std::mem::take(&mut e.record));
        e.record = finished
            .await
            .map_err(|_| ApiError::internal(anyhow::anyhow!("the write was dropped")))??;
        Ok(e)
    });
    let writing = async {
        let record = started.await.ok()?;
        let result = write(record).await;
        let _ = finish.send(match &result {
            Ok((_, written)) => Ok(written.clone()),
            Err(err) => Err(err.clone()),
        });
        Some(result)
    };
    let (hooked, written) = tokio::join!(hooked, writing);
    match written {
        // a failed statement fails the transaction, whatever the handlers did with the error
        Some(Err(err)) => Err(err),
        Some(Ok((out, _))) => hooked.map(|_| out),
        None => {
            hooked?;
            Err(cancelled())
        }
    }
}

/// Whether a failed write is reported to the after-error hooks: not when the caller may not
/// write the record at all (as in PocketBase, where these fail before the save).
pub(super) fn reported(err: &ApiError) -> bool {
    !matches!(err.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
}
