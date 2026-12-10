//! Deleting a record together with what refers to it: cascade deletes, references dropped
//! from relation fields, and required relations that block the delete.

use std::collections::BTreeSet;

use super::*;
use crate::collections::model::{Field, RelationOptions};

pub(super) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a delete removes with its cascades, by collection id, and the references to it that a
/// minimum would have refused but were left for [`Closure::finish`], because the record holding
/// them goes too.
pub(super) struct Closure {
    ids: HashMap<String, HashSet<String>>,
    /// The ids dropped from a relation (collection id, field name) whose records the cascades
    /// remove: what is left of them when the walk is done gets the same treatment then.
    deferred: std::sync::Mutex<BTreeMap<(String, String), BTreeSet<String>>>,
}

/// The error of a delete that a required relation, or one that needs a minimum number of records,
/// refuses.
fn blocked_error() -> ApiError {
    ApiError::bad_request(
        "Failed to delete record. Make sure that the record is not part of a required relation reference or one that needs a minimum number of records.",
    )
}

/// How many records a relation field needs: its `minSelect` for a multiple relation (at least
/// one when it is required), one for a required single relation.
fn needed(field: &Field, options: &RelationOptions) -> i64 {
    if field.is_multi() {
        options.min_select.max(usize::from(options.required)) as i64
    } else {
        i64::from(options.required)
    }
}

/// An UPDATE that drops the ids in `$1` from `field` of the records of `other` that refer to one
/// of them (but not those in `$2`, with `except`), and returns each record it changed, followed by
/// whether the record is now below the field's minimum. An optional multiple relation may end up
/// empty; one that keeps some, but too few, is below it.
fn clearing_update(
    other: &Collection,
    field: &Field,
    options: &RelationOptions,
    except: bool,
) -> String {
    let table = table_ref(&other.name);
    let column = quote_ident(&field.name);
    let needed = needed(field, options);
    let (matches, set, short) = if field.is_multi() {
        let length = format!("jsonb_array_length({ALIAS}.{column})");
        let short = if needed == 0 {
            "false".to_string()
        } else if options.required {
            format!("COALESCE({length} < {needed}, false)")
        } else {
            format!("COALESCE({length} < {needed} AND {length} > 0, false)")
        };
        (
            format!("{ALIAS}.{column} ?| $1::text[]"),
            format!("{column} - $1::text[]"),
            short,
        )
    } else {
        (
            format!("{ALIAS}.{column} = ANY($1::text[])"),
            "''".to_string(),
            (needed > 0).to_string(),
        )
    };
    let except = if except {
        format!(" AND NOT ({ALIAS}.id = ANY($2::text[]))")
    } else {
        String::new()
    };
    let other_fields = all_fields(other);
    format!(
        "UPDATE {table} AS {ALIAS} SET {column} = {set} WHERE {matches}{except} RETURNING {}, {short}",
        select_list(&other_fields)
    )
}

/// Runs a [`clearing_update`]: each changed record goes into `changes`, and one left below its
/// minimum refuses the delete (the transaction, and so every change, is rolled back).
async fn clear_references(
    tx: &Transaction<'_>,
    other: &Arc<Collection>,
    field: &Field,
    options: &RelationOptions,
    gone_ids: &[String],
    except: &[String],
    changes: &mut Vec<Change>,
) -> Result<(), ApiError> {
    let update = clearing_update(other, field, options, !except.is_empty());
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&gone_ids];
    if !except.is_empty() {
        params.push(&except);
    }
    let other_fields = all_fields(other);
    let mut short = false;
    for row in tx.query(&update, &params).await.map_err(db_error)? {
        short |= row.get::<_, bool>(other_fields.len());
        changes.push(Change {
            collection: other.clone(),
            action: Action::Update,
            values: row_values(&other_fields, &row),
        });
    }
    if short {
        return Err(blocked_error());
    }
    Ok(())
}

impl Closure {
    /// Once the walk is done, and so once every hook of the records that go has run: the
    /// references that were left because the record holding them goes are dropped from what is
    /// still there, with the minimums checked as anywhere else. Usually nothing is left. A record
    /// that another request moved out of the cascade meanwhile is: if it still needs a record
    /// the delete removed, the delete is refused; if it no longer refers to one, it is left alone.
    /// Nothing is locked ahead of the walk, so the hooks of the records that go (which may save
    /// the record they are about to delete) run as they always did.
    pub(super) async fn finish(
        &self,
        tx: &Transaction<'_>,
        registry: &Registry,
        changes: &mut Vec<Change>,
    ) -> Result<(), ApiError> {
        let deferred =
            std::mem::take(&mut *self.deferred.lock().unwrap_or_else(|e| e.into_inner()));
        for ((collection_id, field_name), removed) in deferred {
            let Some(other) = registry.by_id(&collection_id) else {
                continue;
            };
            let Some(field) = other.field(&field_name) else {
                continue;
            };
            let FieldKind::Relation(options) = &field.kind else {
                continue;
            };
            let removed: Vec<String> = removed.into_iter().collect();
            clear_references(tx, other, field, options, &removed, &[], changes).await?;
        }
        Ok(())
    }

    fn contains(&self, collection_id: &str, id: &str) -> bool {
        self.ids
            .get(collection_id)
            .is_some_and(|ids| ids.contains(id))
    }

    fn has_any(&self, collection_id: &str) -> bool {
        self.ids
            .get(collection_id)
            .is_some_and(|ids| !ids.is_empty())
    }
}

/// Everything deleting the record `id` of `collection_id` (or, for a truncate, all of `ids`)
/// removes by following the cascade relations alone, the records themselves included. The
/// minimums of the other relations are judged against what is left after that, not against rows
/// the walk below just hasn't reached yet. Stops at the cascade depth limit: the walk is the one
/// that reports it. Nothing is read when no relation has a minimum. Nothing is locked: a record
/// that another request moves out of the cascade meanwhile is handled by [`Closure::finish`].
pub(super) async fn cascade_closure(
    tx: &Transaction<'_>,
    registry: &Registry,
    collection_id: &str,
    ids: &[String],
) -> Result<Closure, ApiError> {
    let closure = |ids| Closure {
        ids,
        deferred: Default::default(),
    };
    let any_minimum = registry.all().iter().any(|c| {
        c.fields.iter().any(|f| match &f.kind {
            FieldKind::Relation(o) => !o.cascade_delete && needed(f, o) > 0,
            _ => false,
        })
    });
    if !any_minimum {
        return Ok(closure(HashMap::new()));
    }
    let mut seen: HashMap<String, HashSet<String>> = HashMap::new();
    seen.entry(collection_id.to_string())
        .or_default()
        .extend(ids.iter().cloned());
    let mut frontier: BTreeMap<String, Vec<String>> =
        BTreeMap::from([(collection_id.to_string(), ids.to_vec())]);
    for _ in 0..=MAX_CASCADE_DEPTH {
        let mut next: BTreeMap<String, Vec<String>> = BTreeMap::new();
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
    Ok(closure(seen))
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
            let matches = if field.is_multi() {
                format!("{column} ? $1::text")
            } else {
                format!("{column} = $1::text")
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

            // A record that goes too (it refers to itself, or the cascades remove it, whichever
            // of them the walk reaches first) doesn't count against a minimum, and it is not
            // touched here: its delete hook may still save it, from a transaction of its own.
            // What is left of it when the walk is done is handled then (Closure::finish).
            let mut going = Vec::new();
            if needed(field, options) > 0 && (other.id == c.id || gone.has_any(&other.id)) {
                for row in tx
                    .query(&format!("SELECT id FROM {table} WHERE {matches}"), &[&id])
                    .await
                    .map_err(db_error)?
                {
                    let ref_id: String = row.get(0);
                    if (other.id == c.id && ref_id == id) || gone.contains(&other.id, &ref_id) {
                        going.push(ref_id);
                    }
                }
            }
            // the minimum is judged on what the update writes, so a record that starts referring
            // to this one after the read above is checked too
            let ids = [id.clone()];
            clear_references(tx, &other, field, options, &ids, &going, changes).await?;
            if !going.is_empty() {
                gone.deferred
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry((other.id.clone(), field.name.clone()))
                    .or_default()
                    .insert(id.clone());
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
