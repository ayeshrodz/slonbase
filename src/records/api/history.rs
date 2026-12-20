//! `GET /api/collections/{collection}/records/{id}/history`: what a record held before and
//! after each of its changes, newest first, and who made them.
//!
//! The collection's `history.rule` says who may read it, applied to the record as it is now:
//! once a record is deleted, only superusers can read what it was, and others see only what came
//! after the latest delete of its id and after history was last turned on. They see the fields
//! a read of the record would show them.

use serde_json::json;

use super::*;
use crate::collections::model::FIELD_EMAIL;
use crate::filter::to_sql;

pub async fn history(
    State(app): State<Arc<App>>,
    Path((collection, id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = find_collection(&core.registry(), &collection)?;
    let Some(options) = &c.history else {
        return Err(ApiError::not_found());
    };
    let superuser = auth.is_superuser();
    let mut client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(describe_pool_error(e)))?;
    // the rule and the entries are read from one snapshot: a change committed between them
    // can't show what the rule no longer allows
    let client = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await
        .map_err(db_error)?;

    // whether the account's email is shown, decided on the record as it is now, as a read does
    let mut email_shown = superuser || !c.is_auth();
    if !superuser {
        let Some(rule) = options.rule.as_deref() else {
            return Err(ApiError::superusers_only());
        };
        // a hook that changes what a read shows can't be applied to what a record was
        if core.hooks.on_record_view_request.has_handlers(Some(&c))
            || core.hooks.on_record_enrich.has_handlers(Some(&c))
        {
            return Err(ApiError::superusers_only());
        }
        let request = request_info(&method, &query, &headers, None, &auth, &core.registry());
        let mut params = Params::default();
        let id_param = params.push(id.clone());
        let mut condition = format!("{ALIAS}.\"id\" = {id_param}");
        if !rule.trim().is_empty() {
            let scope = Scope {
                collection: &c,
                alias: ALIAS,
                request: &request,
                allow_hidden: true,
            };
            let rule = to_sql(rule, &scope, &mut params)
                .map_err(|e| ApiError::internal(anyhow::anyhow!("invalid stored rule: {e}")))?;
            condition = format!("{condition} AND ({rule})");
        }
        let email = email_visible_sql(&c, &auth, &request, &mut params)?;
        let sql = format!(
            "SELECT {} FROM {} {ALIAS} WHERE {condition} LIMIT 1",
            email.as_deref().unwrap_or("FALSE"),
            table_ref(&c.name)
        );
        let row = client
            .query_text_opt(&sql, &params)
            .await
            .map_err(db_error)?
            .ok_or_else(ApiError::not_found)?;
        email_shown = email_shown || row.get::<_, Option<bool>>(0).unwrap_or(false);
    }

    let paging = Paging::from_query(&query, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let Paging { page, per_page } = paging;
    let offset = paging.offset();
    // an id can be reused: what it was before its latest delete, or before history was last
    // turned on (a delete while it was off left no entry), is for superusers, and so is what
    // came before its latest create (a removal in SQL that left no entry, such as a TRUNCATE).
    // An id removed and inserted again with no entry for either (history set off in SQL) can't
    // be told apart from the record it was: the API docs say so.
    let since = if superuser {
        ""
    } else {
        " AND id > greatest(
             (SELECT max(id) FROM _slonbase.history
              WHERE collection_id = $1 AND record_id = $2 AND action = 'delete'),
             (SELECT max(id) FROM _slonbase.history
              WHERE collection_id = $1 AND record_id = '' AND action = 'start'), 0)
           AND id >= coalesce((SELECT max(id) FROM _slonbase.history
              WHERE collection_id = $1 AND record_id = $2 AND action = 'create'), 0)"
    };
    let total: i64 = client
        .query_one(
            &format!(
                "SELECT count(*) FROM _slonbase.history
                 WHERE collection_id = $1 AND record_id = $2{since}"
            ),
            &[&c.id, &id],
        )
        .await
        .map_err(db_error)?
        .get(0);
    let rows = client
        .query(
            &format!(
                "SELECT id, action, before, after, actor, created FROM _slonbase.history
                 WHERE collection_id = $1 AND record_id = $2{since}
                 ORDER BY id DESC LIMIT $3 OFFSET $4"
            ),
            &[&c.id, &id, &per_page, &offset],
        )
        .await
        .map_err(db_error)?;
    client.commit().await.map_err(db_error)?;

    let shown = visible_fields(&c, superuser);
    let seen = |snapshot: Option<Value>| -> Value {
        let Some(Value::Object(mut values)) = snapshot else {
            return Value::Null;
        };
        crate::records::values::parse_recorded(&c, &mut values);
        if !superuser {
            values.retain(|name, _| {
                shown.iter().any(|f| f.name == *name) && (email_shown || name != FIELD_EMAIL)
            });
        }
        Value::Object(values)
    };
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut actor: Option<Value> = row.get(4);
            // which superuser or key it was is for superusers
            if !superuser
                && let Some(actor) = actor.as_mut().and_then(Value::as_object_mut)
                && actor.get("type") != Some(&json!("record"))
            {
                actor.remove("id");
            }
            json!({
                "id": row.get::<_, i64>(0),
                "action": row.get::<_, String>(1),
                "before": seen(row.get(2)),
                "after": seen(row.get(3)),
                "actor": actor,
                "created": crate::datetime::format(&row.get(5)),
            })
        })
        .collect();
    Ok(Json(json!({
        "page": page,
        "perPage": per_page,
        "totalItems": total,
        "totalPages": (total + per_page - 1) / per_page,
        "items": items,
    }))
    .into_response())
}
