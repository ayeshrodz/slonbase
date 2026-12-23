//! The collection hooks around a change, run as PocketBase runs them.

use super::*;

/// Runs a collection hook on `c` before its change; returns the collection the handlers
/// left (or `c` itself without handlers).
pub(super) async fn before_hook(
    core: &Arc<Core>,
    hook: &crate::hooks::Hook<crate::hooks::CollectionEvent>,
    c: Collection,
) -> Result<Collection, ApiError> {
    if !hook.has_handlers(Some(&c)) {
        return Ok(c);
    }
    let collection = match serde_json::to_value(&c).expect("serializes") {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    let e = crate::hooks::CollectionEvent {
        core: core.clone(),
        collection,
    };
    let (e, ran) = hook
        .trigger_through(Some(&c), e, |e| async { Ok(e) })
        .await?;
    if !ran {
        return Err(cancelled());
    }
    let mut changed = parse(e.collection)?;
    // the identity stays
    changed.id = c.id.clone();
    Ok(changed)
}

fn cancelled() -> ApiError {
    ApiError::bad_request("The change was cancelled by a hook.")
}

/// Runs a collection validate hook on `c`: a handler's error fails the change, and what the
/// handlers do to the collection is ignored (it isn't read back).
pub(super) async fn validate_hook(
    core: &Arc<Core>,
    hook: &crate::hooks::Hook<crate::hooks::CollectionEvent>,
    c: &Collection,
) -> Result<(), ApiError> {
    if !hook.has_handlers(Some(c)) {
        return Ok(());
    }
    let collection = match serde_json::to_value(c).expect("serializes") {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    let e = crate::hooks::CollectionEvent {
        core: core.clone(),
        collection,
    };
    hook.trigger(Some(c), e, |e| async { Ok(e) }).await?;
    Ok(())
}

/// Runs a collection execute hook (`on_collection_create_execute`, ...) around `apply`, the
/// schema change: handlers' `next` applies it. A handler that doesn't call `next` cancels it.
pub(super) async fn execute_hook<T, F, Fut>(
    core: &Arc<Core>,
    hook: &crate::hooks::Hook<crate::hooks::CollectionEvent>,
    c: &Collection,
    apply: F,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, ApiError>> + Send + 'static,
{
    if !hook.has_handlers(Some(c)) {
        return apply().await;
    }
    let collection = match serde_json::to_value(c).expect("serializes") {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    let e = crate::hooks::CollectionEvent {
        core: core.clone(),
        collection,
    };
    let outcome = Arc::new(std::sync::Mutex::new(None));
    let slot = outcome.clone();
    let hooked = hook
        .trigger(Some(c), e, move |e| async move {
            let result = apply().await;
            let failed = result.as_ref().err().cloned();
            *slot.lock().expect("outcome lock") = Some(result);
            match failed {
                Some(err) => Err(err),
                None => Ok(e),
            }
        })
        .await;
    match outcome.lock().expect("outcome lock").take() {
        // a failed change fails, whatever the handlers did with the error
        Some(Err(err)) => Err(err),
        Some(Ok(value)) => hooked.map(|_| value),
        None => {
            hooked?;
            Err(cancelled())
        }
    }
}

/// Reports a failed collection change to its after-error hook, in the background (not when
/// the collection isn't there).
pub(super) fn after_error(
    core: &Arc<Core>,
    pick: fn(&crate::hooks::Hooks) -> &crate::hooks::Hook<crate::hooks::CollectionErrorEvent>,
    c: Option<&Collection>,
    err: &ApiError,
) {
    let Some(c) = c else {
        return;
    };
    if err.status == StatusCode::NOT_FOUND {
        return;
    }
    report_error(core, pick, c, err);
}

/// Reports a failed change of `c` to its after-error hook, in the background, whatever the error
/// (an import's: a hook of it may answer 404 for a collection that is there).
pub(super) fn report_error(
    core: &Arc<Core>,
    pick: fn(&crate::hooks::Hooks) -> &crate::hooks::Hook<crate::hooks::CollectionErrorEvent>,
    c: &Collection,
    err: &ApiError,
) {
    if !pick(&core.hooks).has_handlers(Some(c)) {
        return;
    }
    let (core, c, error) = (core.clone(), c.clone(), err.clone());
    tokio::spawn(async move {
        let collection = match to_json(&c) {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let e = crate::hooks::CollectionErrorEvent {
            core: core.clone(),
            collection,
            error,
        };
        if let Err(err) = pick(&core.hooks)
            .trigger(Some(&c), e, |e| async { Ok(e) })
            .await
        {
            tracing::error!(collection = %c.name, error = %err.message, "a collection hook failed");
        }
    });
}

/// Runs a collection hook after a change, in the background.
pub(super) fn after_hook(
    core: &Arc<Core>,
    pick: fn(&crate::hooks::Hooks) -> &crate::hooks::Hook<crate::hooks::CollectionEvent>,
    c: &Collection,
) {
    if !pick(&core.hooks).has_handlers(Some(c)) {
        return;
    }
    let (core, c) = (core.clone(), c.clone());
    tokio::spawn(async move {
        let collection = match to_json(&c) {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let e = crate::hooks::CollectionEvent {
            core: core.clone(),
            collection,
        };
        if let Err(err) = pick(&core.hooks)
            .trigger(Some(&c), e, |e| async { Ok(e) })
            .await
        {
            tracing::error!(collection = %c.name, error = %err.message, "a collection hook failed");
        }
    });
}
