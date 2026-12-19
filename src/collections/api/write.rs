//! Creating, updating and deleting collections, each under the schema lock.

use super::*;

pub async fn create(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    // the collection as submitted, with its defaults (like PocketBase's); unmasked, as it's
    // what gets saved
    let submitted = serde_json::to_value(parse(body.clone())?).expect("serializes");
    if new_view_query(&submitted, None) {
        require_view_owner(&core, &auth)?;
    }
    let request = request_info(&core, &auth, &Method::POST, &query, &headers, Some(&body));
    request_hook(
        &core,
        |h| &h.on_collection_create_request,
        auth,
        request,
        hooks::data([("collection", submitted)]),
        |mut e| async move {
            let saved = create_collection(&e.core, object_of(&e.data["collection"])?).await?;
            let json = to_json(&saved);
            e.data.insert("collection".into(), json.clone());
            e.response = Some(Json(json).into_response());
            Ok(e)
        },
    )
    .await
}

/// Creates a collection from its JSON definition, through the collection hooks.
pub(super) async fn create_collection(
    core: &Arc<Core>,
    body: Map<String, Value>,
) -> Result<Arc<Collection>, ApiError> {
    let c = parse(body)?;
    let attempted = c.clone();
    let result = create_checked(core, c).await;
    if let Err(err) = &result {
        after_error(
            core,
            |h| &h.on_collection_after_create_error,
            Some(&attempted),
            err,
        );
    }
    result
}

pub(super) async fn create_checked(
    core: &Arc<Core>,
    c: Collection,
) -> Result<Arc<Collection>, ApiError> {
    pipeline::locked(core, create_locked(core, c)).await
}

/// [`create_checked`] with the lock held.
pub(super) async fn create_locked(
    core: &Arc<Core>,
    c: Collection,
) -> Result<Arc<Collection>, ApiError> {
    let failed = "Failed to create collection.";
    let before = Checkpoint::now(core, failed);
    let registry = fresh_registry(core).await?;

    let c = before_hook(core, &core.hooks.on_collection_create, c).await?;
    let mut planned = Planned::Create(c);
    let registry = before.reread(registry).await?;
    planned.check(core, &registry).await?;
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
        planned.check(core, &registry).await?;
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
        store::apply_with(&pool, change.change(), key.as_deref())
            .await
            .map(|applied| applied.registry)
            .map_err(|e| write_error(e, failed))
    })
    .await?;
    let registry = executing.install(applied).await?;
    let saved = registry
        .by_id(&planned.collection().id)
        .cloned()
        .ok_or_else(not_found)?;
    tracing::info!(collection = %saved.name, "created collection");
    after_hook(core, |h| &h.on_collection_after_create_success, &saved);
    #[cfg(feature = "js")]
    crate::js::migrate::automigrate(core, vec![crate::js::migrate::Change::Created(&saved)]).await;
    Ok(saved)
}

/// `PATCH /api/collections/{collection}`. Top-level keys in the body replace the stored ones.
pub async fn update(
    State(app): State<Arc<App>>,
    Path(id_or_name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let old = core
        .registry()
        .get(&id_or_name)
        .cloned()
        .ok_or_else(not_found)?;
    let mut merged = match serde_json::to_value(old.as_ref()).expect("serializes") {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    merged.extend(body.clone());
    // the collection with the request applied (like PocketBase's), unmasked
    let submitted = serde_json::to_value(parse(merged)?).expect("serializes");
    if new_view_query(&submitted, Some(&old)) {
        require_view_owner(&core, &auth)?;
    }
    let request = request_info(&core, &auth, &Method::PATCH, &query, &headers, Some(&body));
    let id = old.id.clone();
    // a view's query that the request leaves as it read it (absent, or sent back as it was, as
    // the dashboard sends the whole collection) isn't sent on: the save keeps the query stored
    // when it takes the schema lock, which an owner may have changed since (a change of the
    // rules doesn't put back the query it read, and needs no owner)
    // `history` is left out when off, which the save would take for "keep what is stored"
    let history_off = old.history.is_some() && submitted.get("history").is_none();
    // (the same for `timeSeries`, so that asking to drop it is refused rather than ignored)
    let time_series_off = old.time_series.is_some() && submitted.get("timeSeries").is_none();
    let query_kept = old.is_view();
    let read_query = old.view_query.clone();
    request_hook(
        &core,
        |h| &h.on_collection_update_request,
        auth,
        request,
        hooks::data([("collection", submitted)]),
        move |mut e| async move {
            let mut definition = object_of(&e.data["collection"])?;
            if query_kept
                && definition.get("viewQuery").and_then(Value::as_str) == read_query.as_deref()
            {
                definition.remove("viewQuery");
            }
            if history_off && !definition.contains_key("history") {
                definition.insert("history".into(), Value::Null);
            }
            if time_series_off && !definition.contains_key("timeSeries") {
                definition.insert("timeSeries".into(), Value::Null);
            }
            let saved = update_collection(&e.core, &id, definition).await?;
            let json = to_json(&saved);
            e.data.insert("collection".into(), json.clone());
            e.response = Some(Json(json).into_response());
            Ok(e)
        },
    )
    .await
}

/// Replaces the collection `id` with a definition (keys missing from it keep their stored
/// values), through the collection hooks.
pub(super) async fn update_collection(
    core: &Arc<Core>,
    id: &str,
    definition: Map<String, Value>,
) -> Result<Arc<Collection>, ApiError> {
    let mut attempted = core.registry().by_id(id).map(|c| c.as_ref().clone());
    let result = update_checked(core, id, definition, &mut attempted).await;
    if let Err(err) = &result {
        after_error(
            core,
            |h| &h.on_collection_after_update_error,
            attempted.as_ref(),
            err,
        );
    }
    result
}

/// [`update_collection`]; `attempted` becomes the collection as it would be saved.
pub(super) async fn update_checked(
    core: &Arc<Core>,
    id: &str,
    definition: Map<String, Value>,
    attempted: &mut Option<Collection>,
) -> Result<Arc<Collection>, ApiError> {
    pipeline::locked(core, update_locked(core, id, definition, attempted)).await
}

/// [`update_checked`] with the lock held.
pub(super) async fn update_locked(
    core: &Arc<Core>,
    id: &str,
    definition: Map<String, Value>,
    attempted: &mut Option<Collection>,
) -> Result<Arc<Collection>, ApiError> {
    let failed = "Failed to update collection.";
    let before = Checkpoint::now(core, failed);
    let registry = fresh_registry(core).await?;
    let old = registry.by_id(id).cloned().ok_or_else(not_found)?;

    let mut merged = match serde_json::to_value(old.as_ref()).expect("serializes") {
        Value::Object(map) => map,
        _ => unreachable!(),
    };
    merged.extend(definition);
    // the identity stays
    merged.insert("id".into(), Value::String(old.id.clone()));
    let new = parse(merged)?;
    *attempted = Some(new.clone());
    let new = before_hook(core, &core.hooks.on_collection_update, new).await?;
    *attempted = Some(new.clone());
    let mut planned = Planned::Update {
        old: old.clone(),
        new,
    };
    let registry = before.reread(registry).await?;
    // a hook that changed this collection itself: what's stored isn't what was merged over
    if !planned.identity_holds(&registry) {
        return Err(changed_by_hook(failed));
    }
    planned.check(core, &registry).await?;
    let validating = Checkpoint::now(core, failed);
    before_hook(
        core,
        &core.hooks.on_collection_validate,
        planned.collection().clone(),
    )
    .await?;
    if let Some(registry) = validating.refresh().await? {
        if !planned.identity_holds(&registry) {
            return Err(changed_by_hook(failed));
        }
        planned.check(core, &registry).await?;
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
        store::apply_with(&pool, change.change(), key.as_deref())
            .await
            .map_err(|e| write_error(e, failed))
    })
    .await?;
    let registry = executing.install(applied.registry).await?;
    let saved = registry
        .by_id(&planned.collection().id)
        .cloned()
        .ok_or_else(not_found)?;
    tracing::info!(collection = %saved.name, "updated collection");
    after_hook(core, |h| &h.on_collection_after_update_success, &saved);
    crate::records::files::remove_field_files(core, &applied.removed_files).await;
    #[cfg(feature = "js")]
    if saved.as_ref() != old.as_ref() {
        crate::js::migrate::automigrate(
            core,
            vec![crate::js::migrate::Change::Updated {
                old: &old,
                new: &saved,
            }],
        )
        .await;
    }
    Ok(saved)
}

/// `DELETE /api/collections/{collection}`
pub async fn delete(
    State(app): State<Arc<App>>,
    Path(id_or_name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let c = core
        .registry()
        .get(&id_or_name)
        .cloned()
        .ok_or_else(not_found)?;
    let request = request_info(&core, &auth, &Method::DELETE, &query, &headers, None);
    request_hook(
        &core,
        |h| &h.on_collection_delete_request,
        auth,
        request,
        hooks::data([("collection", to_json(&c))]),
        |mut e| async move {
            delete_collection(&e.core, &c.id).await?;
            #[cfg(feature = "js")]
            crate::js::migrate::automigrate(&e.core, vec![crate::js::migrate::Change::Deleted(&c)])
                .await;
            e.response = Some(StatusCode::NO_CONTENT.into_response());
            Ok(e)
        },
    )
    .await
}

/// Deletes a collection with its records and files (not system collections, nor ones
/// other collections refer to).
pub(crate) async fn delete_collection(core: &Arc<Core>, id_or_name: &str) -> Result<(), ApiError> {
    let result = delete_checked(core, id_or_name).await;
    if let Err(err) = &result {
        let stored = core.registry().get(id_or_name).cloned();
        after_error(
            core,
            |h| &h.on_collection_after_delete_error,
            stored.as_deref(),
            err,
        );
    }
    result
}

pub(super) async fn delete_checked(core: &Arc<Core>, id_or_name: &str) -> Result<(), ApiError> {
    pipeline::locked(core, delete_locked(core, id_or_name)).await
}

/// [`delete_checked`] with the lock held.
pub(super) async fn delete_locked(core: &Arc<Core>, id_or_name: &str) -> Result<(), ApiError> {
    let failed = "Failed to delete collection.";
    let registry = fresh_registry(core).await?;
    let c = registry.get(id_or_name).cloned().ok_or_else(not_found)?;
    let mut planned = Planned::Delete(c.clone());
    planned.check(core, &registry).await?;

    // changes are ignored: the collection is deleted
    let before = Checkpoint::now(core, failed);
    before_hook(core, planned.before_hook(&core.hooks), c.as_ref().clone()).await?;
    if let Some(registry) = before.refresh().await? {
        // checked again against what the hook changed
        if !planned.identity_holds(&registry) {
            return Err(changed_by_hook(failed));
        }
        planned.check(core, &registry).await?;
    }
    let executing = Checkpoint::now(core, failed);
    let hook = planned.execute_hook(&core.hooks);
    let (pool, key) = (core.pool.clone(), core.secrets_key_owned());
    let (lock_core, at, change) = (core.clone(), executing.clone(), planned.clone());
    let applied = execute_hook(core, hook, &c, move || async move {
        at.still_holds(|r| change.holds(r)).await?;
        let applied = store::apply_with(&pool, change.change(), key.as_deref())
            .await
            .map(|applied| applied.registry)
            .map_err(|e| write_error(e, failed))?;
        // its files go now, before the handler goes on after `e.next()`: a collection it
        // creates with the same id keeps the files it is given
        if let Err(err) = lock_core
            .storage()
            .delete_prefix(&change.collection().id)
            .await
        {
            tracing::warn!(error = %format!("{err:#}"), "failed to delete the collection's files");
        }
        Ok(applied)
    })
    .await?;
    executing.install(applied).await?;
    after_hook(core, |h| &h.on_collection_after_delete_success, &c);
    tracing::info!(collection = %c.name, "deleted collection");
    Ok(())
}

/// Creates or updates one collection from its JSON definition (see
/// [`import_definitions`]) and returns it as saved.
#[cfg(feature = "js")]
pub(crate) async fn save_definition(
    core: &Arc<Core>,
    definition: Value,
) -> Result<Arc<Collection>, ApiError> {
    let saved = import_definitions(core, vec![definition], false).await?;
    saved.into_iter().next().ok_or_else(not_found)
}
