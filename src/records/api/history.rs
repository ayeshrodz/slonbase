//! `GET /api/collections/{collection}/records/{id}/history`: what a record held before and
//! after each of its changes, newest first, and who made them.
//!
//! The collection's `history.rule` says who may read it, applied to the record as it is now:
//! once a record is deleted, only superusers can read what it was. Others see the fields a
//! read of the record would show them.

use serde_json::json;

use super::*;
use crate::collections::model::{FIELD_EMAIL, FIELD_EMAIL_VISIBILITY};

const DEFAULT_ENTRIES: i64 = 30;
const MAX_ENTRIES: i64 = 500;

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
    let client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(describe_pool_error(e)))?;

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
        let sql = format!(
            "SELECT 1 FROM {} {ALIAS} WHERE {condition} LIMIT 1",
            table_ref(&c.name)
        );
        client
            .query_text_opt(&sql, &params)
            .await
            .map_err(db_error)?
            .ok_or_else(ApiError::not_found)?;
    }

    let number = |name: &str| {
        query
            .get(name)
            .and_then(|p| p.parse::<i64>().ok())
            .filter(|p| *p >= 1)
    };
    let page = number("page").unwrap_or(1);
    let per_page = number("perPage")
        .unwrap_or(DEFAULT_ENTRIES)
        .min(MAX_ENTRIES);
    let offset = (page - 1).saturating_mul(per_page);
    let total: i64 = client
        .query_one(
            "SELECT count(*) FROM _slonbase.history WHERE collection_id = $1 AND record_id = $2",
            &[&c.id, &id],
        )
        .await
        .map_err(db_error)?
        .get(0);
    let rows = client
        .query(
            "SELECT id, action, before, after, actor, created FROM _slonbase.history
             WHERE collection_id = $1 AND record_id = $2 ORDER BY id DESC LIMIT $3 OFFSET $4",
            &[&c.id, &id, &per_page, &offset],
        )
        .await
        .map_err(db_error)?;

    // (an account's email is shown to others only if it chose so)
    let own = auth
        .record
        .as_ref()
        .is_some_and(|r| r.collection.id == c.id && r.str("id") == id);
    let shown = visible_fields(&c, superuser);
    let seen = |snapshot: Option<Value>| -> Value {
        let Some(Value::Object(mut values)) = snapshot else {
            return Value::Null;
        };
        crate::records::values::parse_recorded(&c, &mut values);
        if !superuser {
            let hidden_email = c.is_auth()
                && !own
                && values.get(FIELD_EMAIL_VISIBILITY) != Some(&Value::Bool(true));
            values.retain(|name, _| {
                shown.iter().any(|f| f.name == *name) && !(hidden_email && name == FIELD_EMAIL)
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
