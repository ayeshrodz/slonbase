//! Importing collection definitions (`PUT /api/collections/import`).

use super::*;

/// `PUT /api/collections/import` (`{"collections": [...], "deleteMissing": bool}`): creates
/// and updates collections (matched by id, then name) in one transaction, and with
/// `deleteMissing` deletes the non-system collections that aren't in the list.
pub async fn import(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    // the collections as this request reads them, before the schema lock: one snapshot, for
    // the owner check and for what is left as it was (so a change between them can't pass)
    let read = core.registry();
    // whether this request may write view queries, checked again under the schema lock against
    // the collections as they are then (a view can appear between the two)
    let importer = Importer::Request {
        owner: require_view_owner(&core, &auth).is_ok(),
    };
    let failed = "Failed to import collections.";
    let delete_missing = body
        .get("deleteMissing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let items = match body.get("collections") {
        Some(Value::Array(items)) if !items.is_empty() => items.clone(),
        _ => {
            let mut errors = crate::validation::Errors::new();
            errors.add("collections", "validation_required", "Cannot be blank.");
            return Err(ApiError::invalid_data(failed, &errors));
        }
    };
    // an import is a way of changing collections: a restricted dashboard role can't change with
    // it a collection its role doesn't let it change directly (the superusers, the OAuth2 links),
    // whatever the definition calls it. The guard saw only /collections/import, so each
    // definition is checked as `PATCH /api/collections/{name}` of the collection it replaces,
    // found as the import finds it (by id, else by name in any case).
    // (an API key of any role, an owner's too, may not change the definition of the superusers
    // or the OAuth2 links either: that is the way to an account the key's limits don't follow)
    if auth.credential.api_key.is_some() {
        let denied = items.iter().find_map(|item| {
            let Value::Object(map) = item else {
                return None;
            };
            import_targets(&read, map).into_iter().find_map(|target| {
                let path = format!("/api/collections/{}", target.name);
                crate::roles::key_may_not(&Method::PATCH, &path).then(|| target.name.clone())
            })
        });
        if let Some(name) = denied {
            return Err(ApiError::forbidden(format!(
                "An API key can't change the {name} collection."
            )));
        }
    }
    if let Some(role) = auth.role {
        let denied = items.iter().find_map(|item| {
            let Value::Object(map) = item else {
                return None;
            };
            import_targets(&read, map).into_iter().find_map(|target| {
                let path = format!("/api/collections/{}", target.name);
                (!crate::roles::allowed(role, &Method::PATCH, &path)).then(|| target.name.clone())
            })
        });
        if let Some(name) = denied {
            return Err(ApiError::forbidden(format!(
                "Your role doesn't allow changing the {name} collection."
            )));
        }
        // nor a view's query, by import any more than directly: each definition as the import
        // applies it, over the collection it replaces
        let changes_a_view = items.iter().any(|item| {
            let Value::Object(map) = item else {
                return false;
            };
            let stored = import_target(&read, map);
            let merged = Value::Object(merged_over(stored.as_deref(), map.clone()));
            new_view_query(&merged, stored.as_deref())
        });
        if changes_a_view {
            require_view_owner(&core, &auth)?;
        }
    }
    let request = request_info(&core, &auth, &Method::PUT, &query, &headers, Some(&body));
    request_hook(
        &core,
        |h| &h.on_collections_import_request,
        auth,
        request,
        hooks::data([
            ("collectionsData", Value::Array(items)),
            ("deleteMissing", delete_missing.into()),
        ]),
        move |mut e| async move {
            let mut items = match &e.data["collectionsData"] {
                Value::Array(items) => items.clone(),
                _ => return Err(ApiError::bad_request("collectionsData must be a list.")),
            };
            // a view's query that the import leaves as it was read isn't sent on: the import
            // keeps the query stored when it takes the schema lock, which an owner may have
            // changed since (as for a PATCH, see `update`)
            for item in &mut items {
                if let Value::Object(map) = item
                    && let Some(stored) = import_target(&read, map)
                    && stored.is_view()
                    && map.get("viewQuery").and_then(Value::as_str) == stored.view_query.as_deref()
                {
                    map.remove("viewQuery");
                }
            }
            let delete_missing = e.data["deleteMissing"].as_bool().unwrap_or(false);
            import_with_migrations(&e.core, items, delete_missing, importer).await?;
            e.response = Some(StatusCode::NO_CONTENT.into_response());
            Ok(e)
        },
    )
    .await
}

/// [`import_definitions`], plus the automigrate files of what changed.
pub(super) async fn import_with_migrations(
    core: &Arc<Core>,
    items: Vec<Value>,
    delete_missing: bool,
    importer: Importer,
) -> Result<(), ApiError> {
    let before = fresh_registry(core).await?;
    let saved = import_definitions_as(core, items, delete_missing, importer).await?;
    #[cfg(feature = "js")]
    {
        use crate::js::migrate::Change as Written;
        let after = core.registry();
        let mut changes: Vec<Written> = Vec::new();
        for c in &saved {
            match before.by_id(&c.id) {
                Some(old) if old.as_ref() == c.as_ref() => {}
                Some(old) => changes.push(Written::Updated { old, new: c }),
                None => changes.push(Written::Created(c)),
            }
        }
        for c in before.all() {
            if !c.system && after.by_id(&c.id).is_none() {
                changes.push(Written::Deleted(c));
            }
        }
        crate::js::migrate::automigrate(core, changes).await;
    }
    #[cfg(not(feature = "js"))]
    let _ = (before, saved);
    Ok(())
}

/// Creates or updates collections from their PocketBase JSON definitions (and deletes the
/// other non-system collections with `delete_missing`), all in one transaction: the
/// collection hooks run around [`super::super::tx::import`].
pub(crate) async fn import_definitions(
    core: &Arc<Core>,
    items: Vec<Value>,
    delete_missing: bool,
) -> Result<Vec<Arc<Collection>>, ApiError> {
    import_definitions_as(core, items, delete_missing, Importer::Server).await
}

/// Who an import writes view queries for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Importer {
    /// The server itself: hooks, `import-pocketbase`, a definition saved by code.
    Server,
    /// The server saving the one definition that code gave it (`$app.save(collection)`).
    Save,
    /// A request: an owner's (`owner`) may write view queries, as the console's role when one is
    /// set; a restricted role's may not.
    Request { owner: bool },
}

/// [`import_definitions`] for `importer`.
pub(super) async fn import_definitions_as(
    core: &Arc<Core>,
    items: Vec<Value>,
    delete_missing: bool,
    importer: Importer,
) -> Result<Vec<Arc<Collection>>, ApiError> {
    // the collections the import got to, for the after-error hooks of a failed one
    let mut attempted = Vec::new();
    let result = pipeline::locked(
        core,
        import_locked(core, items, delete_missing, importer, &mut attempted),
    )
    .await;
    if let Err(err) = &result {
        for planned in &attempted {
            report_error(core, planned.after_error(), planned.collection(), err);
        }
    }
    result
}

/// [`import_definitions_as`] with the lock held.
pub(super) async fn import_locked(
    core: &Arc<Core>,
    items: Vec<Value>,
    delete_missing: bool,
    importer: Importer,
    attempted: &mut Vec<Planned>,
) -> Result<Vec<Arc<Collection>>, ApiError> {
    let failed = "Failed to import collections.";
    let before = Checkpoint::now(core, failed);
    let registry = fresh_registry(core).await?;

    // the collection hooks see each definition merged over the stored one it matches
    let mut definitions = Vec::with_capacity(items.len());
    let mut olds: Vec<Option<Arc<Collection>>> = Vec::with_capacity(items.len());
    for (i, item) in items.into_iter().enumerate() {
        let Value::Object(mut map) = item else {
            return Err(ApiError::bad_request(format!(
                "{failed} Collection {i} must be an object."
            )));
        };
        if !super::super::tx::importable_system(&registry, &mut map) {
            continue;
        }
        let old = import_target(&registry, &map);
        let merged = merged_over(old.as_deref(), map);
        let mut c = parse(merged).map_err(|e| {
            ApiError::bad_request(format!("{failed} Collection {i}: {}", e.message))
        })?;
        match &old {
            Some(old) => c.id = old.id.clone(),
            None if c.id.is_empty() => {
                c.id = format!("pbc_{}", crate::ids::random_id(10));
            }
            None => {}
        }
        // the definition as merged over what is stored now: a view query a request writes needs
        // an owner, even where the collection became a view after the request's own check (and
        // reads only what the console's role may: checked by the import, below, once the tables
        // it imports exist)
        let new_query = c.is_view() && old.as_ref().is_none_or(|o| o.view_query != c.view_query);
        if new_query && importer == (Importer::Request { owner: false }) {
            return Err(ApiError::forbidden(VIEW_OWNER_ONLY));
        }
        let planned = match &old {
            Some(old) => Planned::Update {
                old: old.clone(),
                new: c,
            },
            None => Planned::Create(c),
        };
        // reported as submitted if its hook fails, and as the hook left it once that ran
        attempted.push(planned.clone());
        let planned = planned.before(core).await?;
        *attempted.last_mut().expect("just pushed") = planned.clone();
        // as for a single change, a hook validates the collection, and what it returns is ignored
        validate_hook(
            core,
            &core.hooks.on_collection_validate,
            planned.collection(),
        )
        .await?;
        let c = planned.into_collection();
        if c.is_view()
            && !core.sql_console
            && old.as_ref().is_none_or(|o| o.view_query != c.view_query)
        {
            return Err(ApiError::forbidden(
                "View queries run SQL with the database role's privileges, so creating or changing \
                 them needs the SQL console: start slonbase with --sql-console.",
            ));
        }
        definitions.push(serde_json::to_value(&c).expect("serializes"));
        olds.push(old);
    }
    let missing = |registry: &Registry| -> Vec<Arc<Collection>> {
        if !delete_missing {
            return Vec::new();
        }
        let ids: Vec<&str> = definitions
            .iter()
            .filter_map(|d| d.get("id").and_then(Value::as_str))
            .collect();
        registry
            .all()
            .iter()
            .filter(|c| !c.system && !ids.contains(&c.id.as_str()))
            .cloned()
            .collect()
    };
    let deleted = missing(&registry);
    for c in &deleted {
        let planned = Planned::Delete(c.clone());
        attempted.push(planned.clone());
        planned.before(core).await?;
    }
    // A hook changed collections: the import builds on them as they are now, as long as what
    // it matched and what it deletes are still as the hooks saw them.
    let registry = before.reread(registry).await?;
    for (definition, old) in definitions.iter().zip(&olds) {
        let id = definition
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = definition
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let unchanged = match old {
            Some(old) => registry.by_id(&old.id) == Some(old),
            None => registry.by_id(id).is_none() && registry.get(name).is_none(),
        };
        if !unchanged {
            return Err(ApiError::bad_request(format!(
                "{failed} A hook changed collection {name:?} while it was being imported."
            )));
        }
    }
    // (whole collections: one a hook changed isn't the one its delete hook was shown)
    if missing(&registry) != deleted {
        return Err(ApiError::bad_request(format!(
            "{failed} A hook changed the collections the import deletes."
        )));
    }

    let mut client = core.db().get().await?;
    let tx = client
        .transaction()
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    // the import's schema changes may build indexes on large tables
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT)
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    // a request's new view queries run as the console's role, when one is set, in the import's
    // transaction once the tables it imports exist
    let reads_as = match importer {
        Importer::Request { .. } => crate::sql_console::role_switch(core),
        Importer::Server | Importer::Save => None,
    };
    let imported = super::super::tx::import(
        &tx,
        &registry,
        definitions,
        delete_missing,
        // (one collection saved by code is a save of it, not an import)
        importer == Importer::Save,
        core.secrets_key(),
        reads_as.as_deref(),
        false,
    )
    .await?;
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    // (no hook runs between reading the collections again and the transaction)

    for (old, saved) in olds.iter().zip(&imported.saved) {
        match old {
            Some(old) if old.as_ref() == saved.as_ref() => {}
            Some(_) => after_hook(core, |h| &h.on_collection_after_update_success, saved),
            None => after_hook(core, |h| &h.on_collection_after_create_success, saved),
        }
    }
    for c in &imported.deleted {
        after_hook(core, |h| &h.on_collection_after_delete_success, c);
    }
    core.set_registry(imported.registry);
    let mut ledger = crate::ledger::Ledger::default();
    ledger.dropped_collections(imported.deleted.clone());
    ledger.dropped_files(imported.removed_files);
    let _ = ledger.apply(core, Ok(())).await;
    tracing::info!(
        imported = imported.saved.len(),
        deleted = imported.deleted.len(),
        "imported collections"
    );
    Ok(imported.saved)
}
