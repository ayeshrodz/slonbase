//! Upserts (`PUT /api/collections/{collection}/records`, on their own or in a batch) and what
//! they match on: the record's `id`, or with `?onConflict=` the fields of a unique index
//! (`sku`, `email`, `externalId`).
//!
//! The record found by them is updated, and one is created when there is none, as an update or
//! a create request would: their rules, hooks and events. An upsert by key holds a
//! transaction lock on the key, so two of the same key don't both create.

use std::collections::HashMap;
use std::sync::Arc;

use crate::extract::Query;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use serde_json::{Map, Value};

use super::batch::{Action, Done, SubRequest, transact};
use super::files::RecordBody;
use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::indexes::{Expression, Index, Pred};
use crate::collections::model::{Collection, FIELD_EMAIL, Field, Storage};
use crate::collections::schema::email_key;
use crate::error::ApiError;
use crate::filter::{Params, RequestContext, RequestInfo, quote_ident};
use crate::records::store::ALIAS;
use crate::records::values;
use crate::validation::Errors;

/// The first of the two numbers of an upsert's advisory lock ("upsr").
const LOCK_SPACE: i32 = 0x7570_7372;

/// The fields an upsert matches on, and whether each ignores case.
pub struct ConflictKey<'a> {
    fields: Vec<(&'a Field, bool)>,
}

/// The values of a [`ConflictKey`] in one request's body.
pub struct KeyValues {
    /// What the lock is on: the collection and the values.
    lock: String,
    condition: String,
    params: Params,
    /// Whether the key has an auth collection's email.
    email: bool,
}

/// `PUT /api/collections/{collection}/records`: a batch's upsert on its own.
pub async fn upsert(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    auth: RequestAuth,
    mut input: RecordBody,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let registry = core.registry();
    let c = super::api::find_collection(&registry, &collection)?;
    input.normalize_form_values(&c);
    let RecordBody {
        data,
        uploads,
        _budget,
        ..
    } = input;
    let request = SubRequest {
        method,
        collection: c,
        action: Action::Upsert,
        query,
        headers,
        body: data,
        uploads,
        context: RequestContext::Default,
        chosen_id: None,
    };
    let done = transact(&core, &registry, &auth, vec![request], false, None)
        .await
        .map_err(|failed| failed.1)?;
    let Some(Done { query, event, .. }) = done.into_iter().next() else {
        return Err(ApiError::internal(anyhow::anyhow!(
            "the upsert did nothing"
        )));
    };
    super::api::record_response(&core, event, &query, true).await
}

impl<'a> ConflictKey<'a> {
    /// `raw` is the `onConflict` parameter: field names separated by commas.
    pub fn parse(c: &'a Collection, raw: &str, superuser: bool) -> Result<Self, ApiError> {
        let mut fields: Vec<&Field> = Vec::new();
        for name in raw.split(',').map(str::trim) {
            let field = c
                .field(name)
                // (a generated field's value in the body is ignored, so a record it creates
                // wouldn't have the key it was looked up by)
                .filter(|f| !f.is_secret() && !f.is_generated() && (!f.hidden || superuser))
                .filter(|f| {
                    matches!(f.storage(), Storage::Text | Storage::Number) || f.storage().is_exact()
                })
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "onConflict: {name:?} isn't a field to match on."
                    ))
                })?;
            if !fields.iter().any(|f| f.name == field.name) {
                fields.push(field);
            }
        }
        if let [field] = fields.as_slice() {
            // an auth collection's email is unique, in any case, by an index of its own
            let email = c.is_auth() && field.system && field.name == FIELD_EMAIL;
            if field.is_primary_key() || email {
                return Ok(Self {
                    fields: vec![(field, email)],
                });
            }
        }
        c.indexes
            .iter()
            .filter_map(|raw| Index::parse(raw).ok())
            .find_map(|index| covered(&index, &fields))
            .map(|fields| Self { fields })
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "onConflict: {raw:?} needs a unique index on exactly those fields."
                ))
            })
    }

    /// The key's values in `body`, each of which must be there and not empty.
    pub fn values(&self, c: &Collection, body: &Map<String, Value>) -> Result<KeyValues, ApiError> {
        let mut params = Params::default();
        let mut conditions = Vec::new();
        let mut seen = vec![c.id.clone()];
        for (field, nocase) in &self.fields {
            // a case-insensitive field's own collation compares, but the lock is on one case
            let collated = field.is_case_insensitive();
            let nocase = *nocase || collated;
            let value = body.get(&field.name);
            // a number is written as its `f64`, so `12`, `12.0` and `"12 "` lock the same key
            // (and `-0` the key of `0`)
            let number = match value {
                Some(Value::Number(n)) => n.as_f64(),
                Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
                _ => None,
            };
            let value = match (field.storage(), value) {
                (Storage::Text, Some(Value::String(s))) if !s.is_empty() => Some(s.clone()),
                (Storage::Number, _) => number
                    .filter(|n| n.is_finite())
                    .map(|n| (n + 0.0).to_string()),
                // an exact number is read as a write reads it (and refused as a write refuses
                // it), so it is written with its scale's decimals, as the column holds it
                (storage, Some(value)) if storage.is_exact() && !is_blank(value) => {
                    match values::normalize(field, value) {
                        Ok(Value::String(text)) => Some(text),
                        Ok(value) => Some(value.to_string()),
                        Err(message) => {
                            let mut errors = Errors::new();
                            errors.add(&field.name, "validation_not_a_number", message);
                            return Err(ApiError::invalid_data(
                                "An error occurred while validating the submitted data.",
                                &errors,
                            ));
                        }
                    }
                }
                _ => None,
            }
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "onConflict: the body needs a value for {:?}.",
                    field.name
                ))
            })?;
            seen.push(if nocase {
                value.to_lowercase()
            } else {
                value.clone()
            });
            let column = format!("{ALIAS}.{}", quote_ident(&field.name));
            let param = params.push(value);
            conditions.push(match (field.storage(), nocase) {
                (Storage::Number, _) => format!("{column} = ({param})::double precision"),
                (Storage::Integer, _) => format!("{column} = ({param})::bigint"),
                (Storage::Decimal, _) => format!("{column} = ({param})::numeric"),
                _ if c.is_auth() && field.system && field.name == FIELD_EMAIL => {
                    format!("{} = {}", email_key(&column), email_key(&param))
                }
                _ if collated => format!("{column} = {param}"),
                (_, true) => format!("lower({column}) = lower({param})"),
                (_, false) => format!("{column} = {param}"),
            });
        }
        Ok(KeyValues {
            lock: Value::from(seen).to_string(),
            condition: conditions.join(" AND "),
            params,
            email: c.is_auth() && self.fields.iter().any(|(f, _)| f.name == FIELD_EMAIL),
        })
    }
}

/// Whether a value says nothing: a key needs one.
fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        _ => false,
    }
}

/// The index's fields (and whether each ignores case), if it is a unique index that says no
/// two records have the same values of exactly `fields`.
fn covered<'a>(index: &Index, fields: &[&'a Field]) -> Option<Vec<(&'a Field, bool)>> {
    if !index.unique || index.columns.len() != fields.len() {
        return None;
    }
    let found = index
        .columns
        .iter()
        .map(|column| {
            let lower = match column.expression {
                Expression::Column => column.nocase,
                Expression::Lower => true,
                _ => return None,
            };
            fields
                .iter()
                .find(|f| f.name.eq_ignore_ascii_case(&column.name))
                .map(|f| (*f, lower))
        })
        .collect::<Option<Vec<_>>>()?;
    // each field once: `(a, lower(a))` is no index on `a, b`
    if !fields
        .iter()
        .all(|f| found.iter().any(|(g, _)| g.name == f.name))
    {
        return None;
    }
    // a partial index only tells of the rows it covers: one that leaves out empty values of
    // the key is enough, as an upsert's values aren't empty
    let skips_empty = |predicate: &[Pred]| {
        matches!(predicate, [Pred::Column(c), Pred::Op("!=" | "<>"), Pred::Text(t)]
            if t.is_empty() && fields.iter().any(|f| f.name.eq_ignore_ascii_case(c)))
    };
    index
        .predicate
        .as_deref()
        .is_none_or(skips_empty)
        .then_some(found)
}

impl KeyValues {
    /// Leaves out the records whose email the caller may not see, when the key has one: they
    /// look like records that aren't there, as in a filter.
    pub fn visible_to(
        mut self,
        c: &Collection,
        auth: &RequestAuth,
        request: &RequestInfo,
    ) -> Result<Self, ApiError> {
        if self.email
            && let Some(visible) =
                crate::records::access::email_visible_sql(c, auth, request, &mut self.params)?
        {
            self.condition = format!("{} AND {visible}", self.condition);
        }
        Ok(self)
    }

    /// The id of the record with these values, if there is one. Holds the key's lock until the
    /// transaction ends.
    pub async fn find(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
        c: &Collection,
    ) -> Result<Option<String>, ApiError> {
        let internal = |e: tokio_postgres::Error| ApiError::internal(e.into());
        tx.execute(
            "SELECT pg_advisory_xact_lock($1, hashtext($2))",
            &[&LOCK_SPACE, &self.lock],
        )
        .await
        .map_err(internal)?;
        let sql = format!(
            "SELECT {ALIAS}.\"id\" FROM {} {ALIAS} WHERE {} LIMIT 1",
            crate::collections::schema::table_ref(&c.name),
            self.condition
        );
        let row = tx
            .query_typed(&sql, &self.params.typed())
            .await
            .map_err(internal)?;
        Ok(row.first().map(|r| r.get(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn equal_numbers_take_one_lock() {
        let c: Collection = serde_json::from_value(json!({
            "id": "c1", "name": "items", "type": "base",
            "fields": [
                { "name": "id", "type": "text", "primaryKey": true },
                { "name": "n", "type": "number" },
            ],
            "indexes": ["CREATE UNIQUE INDEX i_n ON items (n)"],
        }))
        .unwrap();
        let key = ConflictKey::parse(&c, "n", false).unwrap();
        let lock = |n: Value| {
            let body = json!({ "n": n });
            key.values(&c, body.as_object().unwrap()).unwrap().lock
        };
        let twelve = lock(json!(12));
        for n in [json!(12.0), json!("12"), json!(" 12.0 ")] {
            assert_eq!(lock(n), twelve);
        }
        assert_ne!(lock(json!(12.5)), twelve);
        assert_eq!(lock(json!(-0.0)), lock(json!(0)));
    }

    #[test]
    fn equal_exact_numbers_take_one_lock() {
        let c: Collection = serde_json::from_value(json!({
            "id": "c1", "name": "items", "type": "base",
            "fields": [
                { "name": "id", "type": "text", "primaryKey": true },
                { "name": "n", "type": "number", "storage": "decimal", "precision": 10, "scale": 2 },
                { "name": "b", "type": "number", "storage": "bigint" },
            ],
            "indexes": [
                "CREATE UNIQUE INDEX i_n ON items (n)",
                "CREATE UNIQUE INDEX i_b ON items (b)",
            ],
        }))
        .unwrap();
        let key = ConflictKey::parse(&c, "n", false).unwrap();
        let values = |n: Value| {
            key.values(&c, json!({ "n": n }).as_object().unwrap())
                .unwrap()
        };
        let twelve = values(json!(12));
        assert!(
            twelve.condition.ends_with("::numeric"),
            "{}",
            twelve.condition
        );
        for n in [json!("12.0"), json!(" 12.00 "), json!(12.0)] {
            assert_eq!(values(n).lock, twelve.lock);
        }
        assert_ne!(values(json!("12.01")).lock, twelve.lock);
        assert!(
            key.values(&c, json!({ "n": "12.001" }).as_object().unwrap())
                .is_err()
        );

        // a bigint keeps every digit a float would round
        let key = ConflictKey::parse(&c, "b", false).unwrap();
        let lock = |b: Value| {
            key.values(&c, json!({ "b": b }).as_object().unwrap())
                .unwrap()
                .lock
        };
        assert_ne!(
            lock(json!(9007199254740993_u64)),
            lock(json!("9007199254740992"))
        );
        assert_eq!(
            lock(json!(9007199254740993_u64)),
            lock(json!("9007199254740993"))
        );
    }

    #[test]
    fn a_generated_field_is_no_key() {
        let c: Collection = serde_json::from_value(json!({
            "id": "c1", "name": "items", "type": "base",
            "fields": [
                { "name": "id", "type": "text", "primaryKey": true },
                { "name": "a", "type": "text" },
                { "name": "slug", "type": "text", "generated": "lower(a)" },
            ],
            "indexes": [
                "CREATE UNIQUE INDEX i_a ON items (a)",
                "CREATE UNIQUE INDEX i_slug ON items (slug)",
            ],
        }))
        .unwrap();
        assert!(ConflictKey::parse(&c, "a", false).is_ok());
        assert!(ConflictKey::parse(&c, "slug", false).is_err());
    }

    #[test]
    fn values_of_a_case_insensitive_field_take_one_lock() {
        let c: Collection = serde_json::from_value(json!({
            "id": "c1", "name": "items", "type": "base",
            "fields": [
                { "name": "id", "type": "text", "primaryKey": true },
                { "name": "a", "type": "text", "caseInsensitive": true },
            ],
            "indexes": ["CREATE UNIQUE INDEX i_a ON items (a)"],
        }))
        .unwrap();
        let key = ConflictKey::parse(&c, "a", false).unwrap();
        let lock = |a: &str| {
            let body = json!({ "a": a });
            key.values(&c, body.as_object().unwrap()).unwrap().lock
        };
        assert_eq!(lock("Ann"), lock("ANN"));
        assert_ne!(lock("Ann"), lock("Anne"));
    }

    #[test]
    fn an_index_covers_each_field_of_the_key() {
        let c: Collection = serde_json::from_value(json!({
            "id": "c1", "name": "items", "type": "base",
            "fields": [
                { "name": "id", "type": "text", "primaryKey": true },
                { "name": "a", "type": "text" },
                { "name": "b", "type": "text" },
            ],
            "indexes": ["CREATE UNIQUE INDEX i_a ON items (a, lower(a))"],
        }))
        .unwrap();
        assert!(ConflictKey::parse(&c, "a,b", true).is_err());
    }
}
