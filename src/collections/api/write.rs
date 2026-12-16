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
    let guard = core.schema_lock.acquire().await;
    guard.scope(create_locked(core, c)).await
}

/// [`create_checked`] with the lock held.
pub(super) async fn create_locked(
    core: &Arc<Core>,
    c: Collection,
) -> Result<Arc<Collection>, ApiError> {
    let failed = "Failed to create collection.";
    let since = core.schema_lock.writes();
    let registry = fresh_registry(core).await?;

    let mut c = before_hook(core, &core.hooks.on_collection_create, c).await?;
    let registry = reread(core, registry, since).await?;
    infer_view(core, &mut c, None, "", failed).await?;
    let errors = validate::prepare(&mut c, None, &registry);
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(failed, &errors));
    }
    // changes are ignored: the collection is validated
    let since = core.schema_lock.writes();
    before_hook(core, &core.hooks.on_collection_validate, c.clone()).await?;
    if core.schema_lock.writes() != since {
        // inferred and validated again against what the hook changed (a view's fields take
        // their visibility from the fields they read)
        let registry = fresh_registry(core).await?;
        infer_view(core, &mut c, None, "", failed).await?;
        let errors = validate::prepare(&mut c, None, &registry);
        if !errors.is_empty() {
            return Err(ApiError::invalid_data(failed, &errors));
        }
    }
    let since = core.schema_lock.writes();
    let hook = &core.hooks.on_collection_create_execute;
    let (pool, new, key) = (core.pool.clone(), c.clone(), core.secrets_key_owned());
    let lock_core = core.clone();
    let applied = execute_hook(core, hook, &c, move || async move {
        let mut new = new;
        if lock_core.schema_lock.writes() != since {
            infer_view(&lock_core, &mut new, None, "", failed).await?;
        }
        // a free id, and validation as before (the name is free, relations' collections exist)
        still_holds(&lock_core, since, failed, |r| {
            r.by_id(&new.id).is_none() && validate::prepare(&mut new.clone(), None, r).is_empty()
        })
        .await?;
        store::apply_with(&pool, Change::Create(&new), key.as_deref())
            .await
            .map(|applied| applied.registry)
            .map_err(|e| write_error(e, failed))
    })
    .await?;
    let registry = after_change(core, applied, since).await?;
    let saved = registry.by_id(&c.id).cloned().ok_or_else(not_found)?;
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
    let guard = core.schema_lock.acquire().await;
    guard
        .scope(update_locked(core, id, definition, attempted))
        .await
}

/// [`update_checked`] with the lock held.
pub(super) async fn update_locked(
    core: &Arc<Core>,
    id: &str,
    definition: Map<String, Value>,
    attempted: &mut Option<Collection>,
) -> Result<Arc<Collection>, ApiError> {
    let failed = "Failed to update collection.";
    let since = core.schema_lock.writes();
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
    let mut new = before_hook(core, &core.hooks.on_collection_update, new).await?;
    *attempted = Some(new.clone());
    let registry = reread(core, registry, since).await?;
    // a hook that changed this collection itself: what's stored isn't what was merged over
    if registry.by_id(id) != Some(&old) {
        return Err(changed_by_hook(failed));
    }

    infer_view(core, &mut new, Some(&old), "", failed).await?;
    let errors = validate::prepare(&mut new, Some(&old), &registry);
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(failed, &errors));
    }
    let since = core.schema_lock.writes();
    before_hook(core, &core.hooks.on_collection_validate, new.clone()).await?;
    if core.schema_lock.writes() != since {
        let registry = fresh_registry(core).await?;
        if registry.by_id(id) != Some(&old) {
            return Err(changed_by_hook(failed));
        }
        infer_view(core, &mut new, Some(&old), "", failed).await?;
        let errors = validate::prepare(&mut new, Some(&old), &registry);
        if !errors.is_empty() {
            return Err(ApiError::invalid_data(failed, &errors));
        }
    }
    let since = core.schema_lock.writes();
    let hook = &core.hooks.on_collection_update_execute;
    let (pool, stored, changed, key) = (
        core.pool.clone(),
        old.clone(),
        new.clone(),
        core.secrets_key_owned(),
    );
    let lock_core = core.clone();
    let applied = execute_hook(core, hook, &new, move || async move {
        let mut changed = changed;
        if lock_core.schema_lock.writes() != since {
            infer_view(&lock_core, &mut changed, Some(&stored), "", failed).await?;
        }
        still_holds(&lock_core, since, failed, |r| {
            r.by_id(&stored.id) == Some(&stored)
                && validate::prepare(&mut changed.clone(), Some(&stored), r).is_empty()
        })
        .await?;
        let change = Change::Update {
            old: &stored,
            new: &changed,
        };
        store::apply_with(&pool, change, key.as_deref())
            .await
            .map_err(|e| write_error(e, failed))
    })
    .await?;
    let registry = after_change(core, applied.registry, since).await?;
    let saved = registry.by_id(&new.id).cloned().ok_or_else(not_found)?;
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
    let guard = core.schema_lock.acquire().await;
    guard.scope(delete_locked(core, id_or_name)).await
}

/// Whether `c` may be deleted from `registry`: not a system collection, nor one other
/// collections refer to.
pub(super) fn deletable(registry: &Registry, c: &Collection) -> Result<(), ApiError> {
    if c.system {
        return Err(ApiError::bad_request(
            "System collections can't be deleted.",
        ));
    }
    let referencing: Vec<String> = registry
        .references_to(&c.id)
        .into_iter()
        .filter(|(other, _)| other.id != c.id)
        .map(|(other, field)| format!("{}.{field}", other.name))
        .collect();
    if !referencing.is_empty() {
        return Err(ApiError::bad_request(format!(
            "The collection is referenced by other collections ({}); remove those relation fields first.",
            referencing.join(", ")
        )));
    }
    Ok(())
}

/// [`delete_checked`] with the lock held.
pub(super) async fn delete_locked(core: &Arc<Core>, id_or_name: &str) -> Result<(), ApiError> {
    let failed = "Failed to delete collection.";
    let registry = fresh_registry(core).await?;
    let c = registry.get(id_or_name).cloned().ok_or_else(not_found)?;
    deletable(&registry, &c)?;

    // changes are ignored: the collection is deleted
    let since = core.schema_lock.writes();
    before_hook(core, &core.hooks.on_collection_delete, c.as_ref().clone()).await?;
    if core.schema_lock.writes() != since {
        // checked again against what the hook changed
        let registry = fresh_registry(core).await?;
        if registry.by_id(&c.id) != Some(&c) {
            return Err(changed_by_hook(failed));
        }
        deletable(&registry, &c)?;
    }
    let since = core.schema_lock.writes();
    let hook = &core.hooks.on_collection_delete_execute;
    let (pool, deleted, key) = (core.pool.clone(), c.clone(), core.secrets_key_owned());
    let lock_core = core.clone();
    let applied = execute_hook(core, hook, &c, move || async move {
        still_holds(&lock_core, since, failed, |r| {
            r.by_id(&deleted.id) == Some(&deleted) && deletable(r, &deleted).is_ok()
        })
        .await?;
        let applied = store::apply_with(&pool, Change::Delete(&deleted), key.as_deref())
            .await
            .map(|applied| applied.registry)
            .map_err(|e| write_error(e, failed))?;
        // its files go now, before the handler goes on after `e.next()`: a collection it
        // creates with the same id keeps the files it is given
        if let Err(err) = lock_core.storage().delete_prefix(&deleted.id).await {
            tracing::warn!(error = %format!("{err:#}"), "failed to delete the collection's files");
        }
        Ok(applied)
    })
    .await?;
    after_change(core, applied, since).await?;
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
