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
    let e = hook.trigger(Some(c), e, |e| async { Ok(e) }).await?;
    for (key, value) in e.record {
        if SECRET_FIELDS.contains(&key.as_str()) || record.get(&key) == Some(&value) {
            continue;
        }
        if key == FIELD_PASSWORD {
            body.insert("passwordConfirm".into(), value.clone());
        }
        body.insert(key, value);
    }
    Ok(())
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

/// The record as a model hook sees it: `base` with the body's field values applied.
pub(super) fn hook_record(
    c: &Collection,
    base: Values,
    body: &Map<String, Value>,
) -> Map<String, Value> {
    let mut record = base;
    for field in &c.fields {
        if let Some(value) = body.get(&field.name) {
            record.insert(field.name.clone(), value.clone());
        }
    }
    record.remove(FIELD_PASSWORD);
    if let Some(password) = body.get(FIELD_PASSWORD) {
        record.insert(FIELD_PASSWORD.into(), password.clone());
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
            Err(ApiError::bad_request("The write was cancelled by a hook."))
        }
    }
}

/// Whether a failed write is reported to the after-error hooks: not when the caller may not
/// write the record at all (as in PocketBase, where these fail before the save).
pub(super) fn reported(err: &ApiError) -> bool {
    !matches!(err.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
}
