//! Deleting a record together with what refers to it: cascade deletes, references dropped
//! from relation fields, and required relations that block the delete.

use super::*;

pub(super) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a delete removes with its cascades: the ids by collection id.
pub(super) type Closure = HashMap<String, Vec<String>>;

/// Everything deleting the record `id` of `collection_id` (or, for a truncate, all of `ids`)
/// removes by following the cascade relations alone, the records themselves included. The
/// minimums of the other relations are judged against what is left after that, not against rows
/// the walk below just hasn't reached yet. Stops at the cascade depth limit: the walk is the one
/// that reports it.
pub(super) async fn cascade_closure(
    tx: &Transaction<'_>,
    registry: &Registry,
    collection_id: &str,
    ids: &[String],
) -> Result<Closure, ApiError> {
    let mut seen: HashMap<String, HashSet<String>> = HashMap::new();
    seen.entry(collection_id.to_string())
        .or_default()
        .extend(ids.iter().cloned());
    let mut frontier: HashMap<String, Vec<String>> =
        HashMap::from([(collection_id.to_string(), ids.to_vec())]);
    for _ in 0..=MAX_CASCADE_DEPTH {
        let mut next: HashMap<String, Vec<String>> = HashMap::new();
        for (from, from_ids) in &frontier {
            for (other, field_name) in registry.references_to(from) {
                let Some(field) = other.field(&field_name) else {
                    continue;
                };
                let FieldKind::Relation(options) = &field.kind else {
                    continue;
                };
                if !options.cascade_delete {
                    continue;
                }
                let column = quote_ident(&field.name);
                let matches = if field.is_multi() {
                    format!("{column} ?| $1::text[]")
                } else {
                    format!("{column} = ANY($1::text[])")
                };
                let rows = tx
                    .query(
                        &format!("SELECT id FROM {} WHERE {matches}", table_ref(&other.name)),
                        &[from_ids],
                    )
                    .await
                    .map_err(db_error)?;
                let known = seen.entry(other.id.clone()).or_default();
                for row in rows {
                    let found: String = row.get(0);
                    if known.insert(found.clone()) {
                        next.entry(other.id.clone()).or_default().push(found);
                    }
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    Ok(seen
        .into_iter()
        .map(|(collection, ids)| (collection, ids.into_iter().collect()))
        .collect())
}

/// Deletes a record after handling the relation fields pointing to it:
/// cascade-delete fields delete the referencing records, other fields drop the id,
/// and required fields that would become empty block the delete.
#[allow(clippy::too_many_arguments)]
pub(super) fn delete_with_references<'b>(
    core: &'b Arc<Core>,
    tx: &'b Transaction<'_>,
    registry: &'b Registry,
    c: Arc<Collection>,
    id: String,
    depth: usize,
    gone: &'b Closure,
    visited: &'b mut HashSet<(String, String)>,
    changes: &'b mut Vec<Change>,
) -> BoxFuture<'b, Result<(), ApiError>> {
    Box::pin(async move {
        if !visited.insert((c.id.clone(), id.clone())) {
            return Ok(());
        }
        if depth > MAX_CASCADE_DEPTH {
            return Err(ApiError::bad_request(
                "Failed to delete record: too many cascading deletes.",
            ));
        }
        let blocked = || {
            ApiError::bad_request(
                "Failed to delete record. Make sure that the record is not part of a required relation reference or one that needs a minimum number of records.",
            )
        };

        // The relations to this record that delete their records go first, so a record one of
        // them removes no longer counts against a minimum of another relation to it (a required
        // relation between two records the cascade removes can still depend on their order).
        let mut references = registry.references_to(&c.id);
        references.sort_by_key(|(other, name)| {
            !matches!(
                other.field(name).map(|f| &f.kind),
                Some(FieldKind::Relation(o)) if o.cascade_delete
            )
        });
        for (other, field_name) in references {
            let Some(field) = other.field(&field_name) else {
                continue;
            };
            let FieldKind::Relation(options) = &field.kind else {
                continue;
            };
            let table = table_ref(&other.name);
            let column = quote_ident(&field.name);
            // a multiple relation is blocked when removing this id leaves fewer than it needs
            // (its `min_select`, or one when it is required)
            let needed = if field.is_multi() {
                options.min_select.max(usize::from(options.required)) as i64
            } else {
                i64::from(options.required)
            };
            let (matches, single_left) = if field.is_multi() {
                // (an optional relation may end up empty, so it is only blocked when some,
                // but too few, would be left)
                let floor = if options.required {
                    String::new()
                } else {
                    format!(" AND jsonb_array_length({column}) > 1")
                };
                (
                    format!("{column} ? $1::text"),
                    format!(
                        "{column} ? $1::text AND jsonb_array_length({column}) <= {needed}{floor}"
                    ),
                )
            } else {
                (
                    format!("{column} = $1::text"),
                    format!("{column} = $1::text"),
                )
            };

            if options.cascade_delete {
                let rows = tx
                    .query(&format!("SELECT id FROM {table} WHERE {matches}"), &[&id])
                    .await
                    .map_err(db_error)?;
                for row in rows {
                    let ref_id: String = row.get(0);
                    // a cascaded delete runs the model hooks too (an error cancels it all)
                    let hooks = &core.hooks;
                    let mut current = Map::new();
                    if hooks.on_record_delete.has_handlers(Some(&other))
                        || hooks.on_record_delete_execute.has_handlers(Some(&other))
                    {
                        let stored = all_fields(&other);
                        let found = tx
                            .query_opt(
                                &format!(
                                    "SELECT {} FROM {table} {ALIAS} WHERE {ALIAS}.id = $1::text",
                                    select_list(&stored)
                                ),
                                &[&ref_id],
                            )
                            .await
                            .map_err(db_error)?;
                        if let Some(found) = found {
                            let mut record = row_values(&stored, &found);
                            record.remove(FIELD_PASSWORD);
                            for key in SECRET_FIELDS {
                                record.remove(key);
                            }
                            current = record.clone();
                            let e = crate::hooks::RecordEvent {
                                core: core.clone(),
                                collection: other.clone(),
                                record,
                            };
                            core.hooks
                                .on_record_delete
                                .trigger(Some(&other), e, |e| async { Ok(e) })
                                .await?;
                        }
                    }
                    let hook = &hooks.on_record_delete_execute;
                    let cascade = other.clone();
                    let (visited, changes) = (&mut *visited, &mut *changes);
                    execute_hook(core, hook, &other, current.clone(), |_| async move {
                        delete_with_references(
                            core,
                            tx,
                            registry,
                            cascade,
                            ref_id,
                            depth + 1,
                            gone,
                            visited,
                            changes,
                        )
                        .await?;
                        Ok(((), current))
                    })
                    .await?;
                }
                continue;
            }

            if needed > 0 {
                // (a record that refers to itself goes with it, and so does any record that
                // the cascades remove, whichever of them the walk reaches first)
                let own = if other.id == c.id {
                    " AND id <> $1::text"
                } else {
                    ""
                };
                let leaving = gone.get(&other.id).map(Vec::as_slice).unwrap_or(&[]);
                let blocked_rows = tx
                    .query_opt(
                        &format!(
                            "SELECT 1 FROM {table} WHERE {single_left}{own} \
                             AND id <> ALL($2::text[]) LIMIT 1"
                        ),
                        &[&id, &leaving],
                    )
                    .await
                    .map_err(db_error)?;
                if blocked_rows.is_some() {
                    return Err(blocked());
                }
            }
            let other_fields = all_fields(&other);
            let returning = select_list(&other_fields);
            let update = if field.is_multi() {
                format!(
                    "UPDATE {table} AS {ALIAS} SET {column} = {column} - $1::text WHERE {matches} RETURNING {returning}"
                )
            } else {
                format!(
                    "UPDATE {table} AS {ALIAS} SET {column} = '' WHERE {matches} RETURNING {returning}"
                )
            };
            for row in tx.query(&update, &[&id]).await.map_err(db_error)? {
                let values = row_values(&other_fields, &row);
                changes.push(Change {
                    collection: other.clone(),
                    action: Action::Update,
                    values,
                });
            }
        }

        let fields = all_fields(&c);
        let deleted = tx
            .query_opt(
                &format!(
                    "DELETE FROM {} AS {ALIAS} WHERE {ALIAS}.\"id\" = $1::text RETURNING {}",
                    table_ref(&c.name),
                    select_list(&fields)
                ),
                &[&id],
            )
            .await
            .map_err(db_error)?;
        if let Some(row) = deleted {
            let values = row_values(&fields, &row);
            changes.push(Change {
                collection: c.clone(),
                action: Action::Delete,
                values,
            });
            if c.is_auth() {
                tx.execute(
                    &format!(
                        r#"DELETE FROM {} WHERE "collectionRef" = $1 AND "recordRef" = $2"#,
                        crate::collections::system::EXTERNAL_AUTHS_TABLE
                    ),
                    &[&c.id, &id],
                )
                .await
                .map_err(db_error)?;
                tx.execute(
                    "DELETE FROM _slonbase.otps WHERE collection_id = $1 AND record_id = $2",
                    &[&c.id, &id],
                )
                .await
                .map_err(db_error)?;
                tx.execute(
                    "DELETE FROM _slonbase.mfas WHERE collection_id = $1 AND record_id = $2",
                    &[&c.id, &id],
                )
                .await
                .map_err(db_error)?;
                tx.execute(
                    "DELETE FROM _slonbase.auth_origins WHERE collection_id = $1 AND record_id = $2",
                    &[&c.id, &id],
                )
                .await
                .map_err(db_error)?;
            }
        }
        Ok(())
    })
}
