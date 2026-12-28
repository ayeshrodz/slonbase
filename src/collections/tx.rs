//! Collection changes inside a caller's transaction, for JavaScript migrations: the same
//! validation as the collections API, without its hooks. The registry passed in is the one
//! the transaction sees, and the one returned includes the change.

use std::sync::Arc;

use deadpool_postgres::Transaction;
use serde_json::{Map, Value};

use super::model::Collection;
use super::store::{self, Change, Registry, WriteError};
use super::validate;
use crate::error::ApiError;

/// The answer to a change the store refused.
pub(super) fn write_error(err: WriteError, message: &str) -> ApiError {
    match err {
        WriteError::Conflict(detail) => ApiError::bad_request(format!("{message} {detail}.")),
        WriteError::Changed(detail) => ApiError::new(
            axum::http::StatusCode::CONFLICT,
            format!("{message} {detail}."),
        ),
        WriteError::Other(e) => ApiError::internal(e),
    }
}

fn parse(body: Map<String, Value>) -> Result<Collection, ApiError> {
    serde_json::from_value(Value::Object(body))
        .map_err(|e| ApiError::bad_request(format!("Invalid collection data: {e}.")))
}

/// Fills a view collection's fields from its query, inspected in a savepoint that's rolled
/// back (so it sees the collections created earlier in the transaction). With `reads_as` (a
/// `SET LOCAL ROLE`), a new or changed query is also run as that role, for no rows, in the same
/// savepoint: rolling it back restores slonbase's role (see [`super::view::check_reads`]).
async fn infer_view(
    tx: &Transaction<'_>,
    c: &mut Collection,
    old: Option<&Collection>,
    errors_prefix: &str,
    failed: &str,
    reads_as: Option<&str>,
) -> Result<(), ApiError> {
    if !c.is_view() {
        return Ok(());
    }
    let query = c.view_query.clone().unwrap_or_default();
    let previous = if c.fields.is_empty() {
        old.map(|o| o.fields.clone()).unwrap_or_default()
    } else {
        c.fields.clone()
    };
    tx.batch_execute("SAVEPOINT slonbase_view").await?;
    tx.batch_execute(super::view::SEARCH_PATH).await?;
    let mut inferred = super::view::infer_fields(tx, &query, &previous).await;
    let new_query = old.is_none_or(|o| o.view_query.as_deref() != Some(query.as_str()));
    if let (Ok(_), Some(set_role), true) = (&inferred, reads_as, new_query) {
        let checked = match tx
            .batch_execute(&format!("SET LOCAL statement_timeout = '15s'; {set_role}"))
            .await
        {
            Ok(()) => super::view::check_reads(tx, &query).await,
            Err(e) => Err(e.to_string()),
        };
        if let Err(message) = checked {
            inferred = Err(format!(
                "The query reads what the SQL console's role may not: {message}"
            ));
        }
    }
    tx.batch_execute("ROLLBACK TO SAVEPOINT slonbase_view")
        .await?;
    match inferred {
        Ok(fields) => {
            c.fields = fields;
            Ok(())
        }
        Err(message) => {
            let mut errors = crate::validation::Errors::new();
            errors.invalid(format!("{errors_prefix}viewQuery"), message);
            Err(ApiError::invalid_data(failed, &errors))
        }
    }
}

/// For PocketBase's system collections in imports (its exports and snapshots have them):
/// the ones slonbase has as collections take the settings (rules, auth options), not the
/// fields, and the others (`_mfas`, `_otps`, `_authOrigins`, tables of slonbase's own) are
/// skipped. Returns false to skip the definition.
pub fn importable_system(registry: &Registry, map: &mut Map<String, Value>) -> bool {
    if map.get("system").and_then(Value::as_bool) != Some(true) {
        return true;
    }
    let name = map.get("name").and_then(Value::as_str).unwrap_or_default();
    if registry.get(name).is_none_or(|c| !c.system) {
        return false;
    }
    for key in ["id", "fields", "indexes", "type", "system"] {
        map.remove(key);
    }
    true
}

/// What an import changed.
pub struct Imported {
    pub registry: Registry,
    /// The saved collections, in the order given.
    pub saved: Vec<Arc<Collection>>,
    /// The collections deleted (with `delete_missing`), whose files can go once it commits.
    pub deleted: Vec<Arc<Collection>>,
    /// The files of removed file fields, to delete once it commits.
    pub removed_files: Vec<store::RemovedFile>,
}

/// Creates or updates collections from their JSON definitions (merged over the stored ones
/// they match by id, or by name without an id), and with `delete_missing` deletes the
/// other non-system collections. Tables change first, then views, whose queries can read
/// the tables created by the same import. `single` is for saving one collection (errors
/// aren't under `collections.<i>`).
#[allow(clippy::too_many_arguments)]
pub async fn import(
    tx: &Transaction<'_>,
    registry: &Registry,
    items: Vec<Value>,
    delete_missing: bool,
    single: bool,
    key: Option<&crate::secrets::SecretsKey>,
    reads_as: Option<&str>,
    replay: bool,
) -> Result<Imported, ApiError> {
    let failed = if single {
        "Failed to save collection."
    } else {
        "Failed to import collections."
    };
    let prefix = |i: usize| {
        if single {
            String::new()
        } else {
            format!("collections.{i}.")
        }
    };
    let mut pairs: Vec<(Option<Arc<Collection>>, Collection)> = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        let Value::Object(mut map) = item else {
            return Err(ApiError::bad_request(format!(
                "{failed} Collection {i} must be an object."
            )));
        };
        if !importable_system(registry, &mut map) {
            continue;
        }
        let id = map.get("id").and_then(Value::as_str).unwrap_or_default();
        let name = map.get("name").and_then(Value::as_str).unwrap_or_default();
        let old = registry
            .by_id(id)
            .or_else(|| {
                registry
                    .get(name)
                    .filter(|_| id.is_empty() || registry.by_id(id).is_none())
            })
            .cloned();
        let mut merged = match &old {
            Some(old) => match serde_json::to_value(old.as_ref()).expect("serializes") {
                Value::Object(m) => m,
                _ => unreachable!(),
            },
            None => Map::new(),
        };
        merged.extend(map);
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
        pairs.push((old, c));
    }

    let imported_ids: Vec<String> = pairs.iter().map(|(_, c)| c.id.clone()).collect();
    let deleted: Vec<Arc<Collection>> = if delete_missing {
        registry
            .all()
            .iter()
            .filter(|c| !c.system && !imported_ids.contains(&c.id))
            .cloned()
            .collect()
    } else {
        vec![]
    };
    // each collection is validated against all the others as they'll be
    let validate_all = |pairs: &mut [(Option<Arc<Collection>>, Collection)],
                        current: &Registry,
                        which: &dyn Fn(&Collection) -> bool|
     -> crate::validation::Errors {
        let mut target: Vec<Collection> = current
            .all()
            .iter()
            .filter(|c| !deleted.iter().any(|d| d.id == c.id))
            .filter(|c| !imported_ids.contains(&c.id))
            .map(|c| c.as_ref().clone())
            .collect();
        target.extend(pairs.iter().map(|(_, c)| c.clone()));
        let mut errors = crate::validation::Errors::new();
        for (i, (old, c)) in pairs.iter_mut().enumerate() {
            if !which(c) {
                continue;
            }
            let others = Registry::new(target.iter().filter(|o| o.id != c.id).cloned().collect());
            let mut found = if single {
                validate::prepare(c, old.as_deref(), &others)
            } else {
                validate::prepare_import(c, old.as_deref(), &others)
            };
            if replay {
                validate::keep_back_relations(&mut found, &c.name);
            }
            if single {
                errors.extend(found);
            } else {
                errors.extend_prefixed(&format!("collections.{i}"), found);
            }
        }
        errors
    };
    let changes_of = |pairs: &[(Option<Arc<Collection>>, Collection)], views: bool| {
        pairs
            .iter()
            .filter(|(_, c)| c.is_view() == views)
            .filter_map(|(old, new)| match old {
                Some(old) if old.as_ref() == new => None,
                Some(old) => Some((Some(old.clone()), new.clone())),
                None => Some((None, new.clone())),
            })
            .collect::<Vec<_>>()
    };
    let removed_files = std::sync::Mutex::new(Vec::new());
    let unbuilt_views = std::sync::Mutex::new(Vec::<String>::new());
    // the views of the import that exist already: the second pass applies them, so the first
    // only rebuilds them from their stored queries when those still work
    let imported_views: Vec<String> = pairs
        .iter()
        .filter(|(old, c)| c.is_view() && old.is_some())
        .map(|(_, c)| c.id.clone())
        .collect();
    let apply =
        async |changes: Vec<Change<'_>>, pending: &[String]| -> Result<Registry, ApiError> {
            if changes.is_empty() {
                store::load_with(tx, key).await.map_err(ApiError::internal)
            } else {
                let applied = store::apply_checked_with_views_pending(tx, changes, key, pending)
                    .await
                    .map_err(|e| write_error(e, failed))?;
                removed_files
                    .lock()
                    .expect("removed files lock")
                    .extend(applied.removed_files);
                unbuilt_views
                    .lock()
                    .expect("unbuilt views lock")
                    .extend(applied.unbuilt_views);
                Ok(applied.registry)
            }
        };

    // the tables (and the deletions)
    let errors = validate_all(&mut pairs, registry, &|c| !c.is_view());
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(failed, &errors));
    }
    let tables = changes_of(&pairs, false);
    let mut changes: Vec<Change> = deleted.iter().map(|c| Change::Delete(c)).collect();
    changes.extend(tables.iter().map(|(old, new)| match old {
        Some(old) => Change::Update { old, new },
        None => Change::Create(new),
    }));
    // (when the tables change, the views are dropped meanwhile: those of the import are made
    // again below, from their new queries)
    let touches_tables = changes.iter().any(|change| match change {
        Change::Create(_) => false,
        Change::Delete(c) => !c.is_view(),
        Change::Update { old, new } => !new.is_view() && store::changes_columns(old, new),
    });
    // (the views that exist may wait for the import's own views: one the import doesn't mention
    // can read a view it changes, and is made again after it)
    let pending = if touches_tables && pairs.iter().any(|(_, c)| c.is_view()) {
        registry
            .all()
            .iter()
            .filter(|c| c.is_view())
            .map(|c| c.id.clone())
            .collect()
    } else if touches_tables {
        imported_views.clone()
    } else {
        vec![]
    };
    // what the import was checked against must be what is stored: checked once, here, because
    // its passes rewrite the views they rebuild
    let read: Vec<&Collection> = pairs
        .iter()
        .filter_map(|(old, _)| old.as_deref())
        .chain(deleted.iter().map(|c| c.as_ref()))
        .collect();
    store::lock_and_check_unchanged(tx, &read)
        .await
        .map_err(|e| write_error(e, failed))?;
    let mut current = apply(changes, &pending).await?;

    // then the views, inferred from their queries. Each is made as soon as it is inferred, so a
    // view that reads another one of the import finds it; one that can't be inferred yet (it
    // reads a view that isn't made yet) waits for the others, and is refused with its error
    // when none can be made
    if pairs.iter().any(|(_, c)| c.is_view()) {
        // (those the first pass couldn't rebuild are made even if their definition is the same)
        // (read each time: applying a view can leave others that read it unbuilt)
        let is_unbuilt = |id: &str| {
            unbuilt_views
                .lock()
                .expect("unbuilt views lock")
                .iter()
                .any(|u| u == id)
        };
        let mut waiting: Vec<usize> = pairs
            .iter()
            .enumerate()
            .filter(|(_, (_, c))| c.is_view())
            .map(|(i, _)| i)
            .collect();
        // the views that exist come first: a new view that reads one of them is made after it
        // is replaced (a view can't be replaced while another reads it)
        waiting.sort_by_key(|&i| pairs[i].0.is_none());
        // the views the import leaves out: made again after the import's own (they may read
        // views it changes, and are still refused then if what they read is wrong)
        let left_out: Vec<String> = registry
            .all()
            .iter()
            .filter(|c| c.is_view() && !pairs.iter().any(|(_, p)| p.id == c.id))
            .map(|c| c.id.clone())
            .collect();
        // (after a round with no progress in which some views only waited, they are all tried)
        let mut force = false;
        while !waiting.is_empty() {
            let before = waiting.len();
            let mut still = Vec::new();
            let mut first_error = None;
            // a view whose query names another view that is still to be made waits for it: a
            // new view that reads one that exists is made after that one is replaced, which
            // PostgreSQL refuses while it is read (the names are looked for in the text, so a
            // false match only delays a view; when every view waits, they are all tried)
            let mut remaining: std::collections::HashSet<usize> = waiting.iter().copied().collect();
            let names: Vec<(usize, String, String)> = waiting
                .iter()
                .map(|&i| {
                    (
                        i,
                        pairs[i].1.name.to_lowercase(),
                        pairs[i]
                            .1
                            .view_query
                            .clone()
                            .unwrap_or_default()
                            .to_lowercase(),
                    )
                })
                .collect();
            let blocked = |i: usize, remaining: &std::collections::HashSet<usize>| {
                let query = names
                    .iter()
                    .find(|(j, _, _)| *j == i)
                    .map(|(_, _, q)| q.as_str())
                    .unwrap_or_default();
                names
                    .iter()
                    .any(|(j, name, _)| *j != i && remaining.contains(j) && mentions(query, name))
            };
            let all_blocked = force || waiting.iter().all(|&i| blocked(i, &remaining));
            let mut waited = false;
            for i in waiting {
                if !all_blocked && blocked(i, &remaining) {
                    waited = true;
                    still.push(i);
                    continue;
                }
                let (old, c) = &mut pairs[i];
                if let Err(e) =
                    infer_view(tx, c, old.as_deref(), &prefix(i), failed, reads_as).await
                {
                    first_error.get_or_insert(e);
                    still.push(i);
                    continue;
                }
                let id = c.id.clone();
                let errors = validate_all(&mut pairs, &current, &|v| v.id == id);
                if !errors.is_empty() {
                    return Err(ApiError::invalid_data(failed, &errors));
                }
                let (old, new) = &pairs[i];
                let change = match old {
                    Some(old) if old.as_ref() == new && !is_unbuilt(&new.id) => None,
                    Some(old) => Some(Change::Update { old, new }),
                    None => Some(Change::Create(new)),
                };
                if let Some(change) = change {
                    // the views of the import that are still to come may read this one: they
                    // are dropped meanwhile and made from their own new queries when their turn
                    // comes (one the import leaves out must be made again from its query now)
                    let coming: Vec<String> = remaining
                        .iter()
                        .filter(|j| **j != i)
                        .map(|j| pairs[*j].1.id.clone())
                        .chain(left_out.iter().cloned())
                        .collect();
                    current = apply(vec![change], &coming).await?;
                }
                remaining.remove(&i);
            }
            if still.len() == before && waited && !force {
                // none was made, but some only waited for another: try them all once
                force = true;
                waiting = still;
                continue;
            }
            force = false;
            if still.len() == before {
                return Err(first_error.unwrap_or_else(|| {
                    ApiError::bad_request(format!(
                        "{failed} The views of the import read each other in a circle."
                    ))
                }));
            }
            waiting = still;
        }
        // the views the import doesn't mention that could not be made again before (they read a
        // view of the import): made now, from the queries they have, one that reads another
        // waiting for it
        let unbuilt: Vec<String> = unbuilt_views.lock().expect("unbuilt views lock").clone();
        let mut omitted: Vec<Arc<Collection>> = unbuilt
            .iter()
            .filter(|id| !pairs.iter().any(|(_, c)| &c.id == *id))
            // (as the transaction has them, under the lock: another instance may have changed
            // one since the request read the collections)
            .filter_map(|id| current.by_id(id).cloned())
            .collect();
        while !omitted.is_empty() {
            let before = omitted.len();
            let mut left = Vec::new();
            let mut first_error = None;
            for view in omitted {
                // (one that is there already was made again as a side effect of an earlier one)
                let present: bool = tx
                    .query_one(
                        "SELECT to_regclass($1) IS NOT NULL",
                        &[&super::schema::table_ref(&view.name)],
                    )
                    .await?
                    .get(0);
                if present {
                    continue;
                }
                tx.batch_execute("SAVEPOINT omitted_view").await?;
                match apply(
                    vec![Change::Update {
                        old: &view,
                        new: &view,
                    }],
                    &[],
                )
                .await
                {
                    Ok(next) => {
                        current = next;
                        tx.batch_execute("RELEASE SAVEPOINT omitted_view").await?;
                    }
                    Err(e) => {
                        tx.batch_execute("ROLLBACK TO SAVEPOINT omitted_view")
                            .await?;
                        tx.batch_execute("RELEASE SAVEPOINT omitted_view").await?;
                        first_error.get_or_insert(e);
                        left.push(view);
                    }
                }
            }
            if left.len() == before {
                let why = first_error.map(|e| e.message).unwrap_or_default();
                return Err(ApiError::bad_request(format!(
                    "{failed} The view {:?}, which the import leaves out, can't be made again with the changes: {why}",
                    left[0].name
                )));
            }
            omitted = left;
        }
    }

    // the passes are checked together: one pass's relations may point at what a later one makes
    let written: Vec<(Option<&Collection>, &Collection)> = pairs
        .iter()
        .filter(|(_, c)| !c.is_view())
        .map(|(old, c)| (old.as_deref(), c))
        .collect();
    let gone: Vec<&Collection> = deleted.iter().map(|c| c.as_ref()).collect();
    store::check_relation_targets(&current, &written, &gone).map_err(|e| write_error(e, failed))?;

    let saved = pairs
        .iter()
        .filter_map(|(_, c)| current.by_id(&c.id).cloned())
        .collect();
    Ok(Imported {
        registry: current,
        saved,
        deleted,
        removed_files: removed_files.into_inner().expect("removed files lock"),
    })
}

/// Whether `query` (lower case) names `name` (lower case) as an identifier: not as part of a
/// longer word.
pub(crate) fn mentions(query: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_';
    query.match_indices(name).any(|(at, _)| {
        let before = query[..at].chars().next_back();
        let after = query[at + name.len()..].chars().next();
        !before.is_some_and(word) && !after.is_some_and(word)
    })
}

/// Deletes a collection, unless it's a system collection or other collections refer to it.
pub async fn delete(
    tx: &Transaction<'_>,
    registry: &Registry,
    id_or_name: &str,
    key: Option<&crate::secrets::SecretsKey>,
) -> Result<(Registry, Arc<Collection>), ApiError> {
    let failed = "Failed to delete collection.";
    let c = registry.get(id_or_name).cloned().ok_or_else(|| {
        ApiError::new(
            axum::http::StatusCode::NOT_FOUND,
            format!("Collection {id_or_name:?} not found."),
        )
    })?;
    validate::deletable(registry, &c)?;
    let registry = store::apply_in_with(tx, vec![Change::Delete(&c)], key)
        .await
        .map_err(|e| write_error(e, failed))?
        .registry;
    Ok((registry, c))
}
