//! The collections REST API (`/api/collections`), superusers only.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::model::Collection;
use super::store::{self, Change, Registry, WriteError};
use super::validate;
use crate::app::App;
use crate::auth::RequestAuth;
use crate::core::Core;
use crate::db::TextQuery;
use crate::error::ApiError;
use crate::extract::JsonObject;
use crate::hooks::{self, DataEvent};

mod change_hooks;
mod import;
mod meta;
mod pipeline;
mod write;

use change_hooks::*;
pub use import::*;
pub use meta::*;
pub use write::*;

fn not_found() -> ApiError {
    ApiError::not_found()
}

fn write_error(err: WriteError, message: &str) -> ApiError {
    match err {
        WriteError::Conflict(detail) => ApiError::bad_request(format!("{message} {detail}.")),
        WriteError::Other(e) => ApiError::internal(e),
    }
}

/// With a console role set (`--sql-console-role`), a view query a superuser writes may read only
/// what that role may: it is run as the role (for no rows, read-only, with the console's time
/// limit, in a transaction that's rolled back on a connection that isn't reused). The view itself
/// is then saved and read as slonbase's role, as every view is.
async fn check_view_reads(
    core: &Core,
    query: &str,
    errors_prefix: &str,
    failed: &str,
) -> Result<(), ApiError> {
    if !crate::sql_console::confined(core) {
        return Ok(());
    }
    // (no role to switch to when the console has a login of its own)
    let set_role = crate::sql_console::console_role(core).unwrap_or_default();
    let mut client = crate::sql_console::console_client(core).await?;
    let checked = async {
        let tx = client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        tx.batch_execute(&format!(
            "{}; SET LOCAL statement_timeout = '15s'; {set_role}",
            super::view::SEARCH_PATH
        ))
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
        let read = super::view::check_reads(&tx, query).await;
        let _ = tx.rollback().await;
        Ok::<_, ApiError>(read)
    }
    .await;
    // the query may leave session state a rollback doesn't undo (see `dry_run_view`)
    let _ = deadpool_postgres::Object::take(client);
    checked?.map_err(|message| {
        let mut errors = crate::validation::Errors::new();
        errors.invalid(
            format!("{errors_prefix}viewQuery"),
            format!("The query reads what the SQL console's role may not: {message}"),
        );
        ApiError::invalid_data(failed, &errors)
    })
}

/// Fills a view collection's fields from its query (keeping the options of fields with the
/// same names). Changing the query needs the SQL console to be enabled, since the query
/// runs with the database role's privileges.
async fn infer_view(
    core: &Core,
    c: &mut Collection,
    old: Option<&Collection>,
    errors_prefix: &str,
    failed: &str,
) -> Result<(), ApiError> {
    if !c.is_view() {
        return Ok(());
    }
    let query = c.view_query.clone().unwrap_or_default();
    let changed = old.is_none_or(|o| o.view_query.as_deref() != Some(query.as_str()));
    if changed && !core.sql_console {
        return Err(ApiError::forbidden(
            "View queries run SQL with the database role's privileges, so creating or changing \
             them needs the SQL console: start slonbase with --sql-console.",
        ));
    }
    if changed {
        check_view_reads(core, &query, errors_prefix, failed).await?;
    }
    let mut client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(crate::db::describe_pool_error(e)))?;
    // inspected in a transaction that's rolled back, with collections on the search path
    let tx = client
        .transaction()
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    tx.batch_execute(super::view::SEARCH_PATH)
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    let previous = if c.fields.is_empty() {
        old.map(|o| o.fields.clone()).unwrap_or_default()
    } else {
        c.fields.clone()
    };
    match super::view::infer_fields(&tx, &query, &previous).await {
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

/// Reloads the registry under the schema lock, so validation sees changes
/// made by other instances.
async fn fresh_registry(core: &Core) -> Result<Registry, ApiError> {
    let registry = store::load_from_pool_with(&core.pool, core.secrets_key())
        .await
        .map_err(ApiError::internal)?;
    core.set_registry(registry.clone());
    Ok(registry)
}

/// The collections again, when a hook changed some (a nested change, see
/// [`super::lock`]) since the lock's count of nested changes was `since`; else `registry`.
async fn reread(core: &Core, registry: Registry, since: u64) -> Result<Registry, ApiError> {
    if core.schema_lock.writes() == since {
        Ok(registry)
    } else {
        fresh_registry(core).await
    }
}

/// A hook changed collections in a way this change can't build on.
fn changed_by_hook(failed: &str) -> ApiError {
    ApiError::bad_request(format!(
        "{failed} A hook changed the collection while it was being saved."
    ))
}

/// Fails the change when a hook changed collections since `since` (before `e.next()` in an
/// execute hook) so that what it was checked against no longer `holds`. A nested change that
/// failed, or changed only collections this one doesn't build on, lets it through.
async fn still_holds(
    core: &Core,
    since: u64,
    failed: &str,
    holds: impl FnOnce(&Registry) -> bool,
) -> Result<(), ApiError> {
    if core.schema_lock.writes() == since {
        return Ok(());
    }
    let registry = fresh_registry(core).await?;
    if holds(&registry) {
        Ok(())
    } else {
        Err(changed_by_hook(failed))
    }
}

/// The registry to keep after a change saved as `applied`: a hook may have changed other
/// collections after it (after `e.next()` in an execute hook), which `applied` doesn't have.
async fn after_change(core: &Core, applied: Registry, since: u64) -> Result<Registry, ApiError> {
    if core.schema_lock.writes() == since {
        core.set_registry(applied.clone());
        Ok(applied)
    } else {
        fresh_registry(core).await
    }
}

/// A collection as returned by the API: OAuth2 client secrets are left out.
pub fn to_json(c: &Collection) -> Value {
    let mut value = serde_json::to_value(c).expect("serializes");
    if let Some(Value::Array(providers)) = value.pointer_mut("/oauth2/providers") {
        for provider in providers {
            provider["clientSecret"] = Value::String(String::new());
        }
    }
    value
}

fn parse(body: Map<String, Value>) -> Result<Collection, ApiError> {
    serde_json::from_value(Value::Object(body))
        .map_err(|e| ApiError::bad_request(format!("Invalid collection data: {e}.")))
}

/// `GET /api/collections`
pub async fn list(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;

    let registry = core.registry();
    let all = filtered(&core, registry.all(), &query, &auth).await?;
    let page = query
        .get("page")
        .and_then(|p| p.parse::<usize>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(1);
    let per_page = query
        .get("perPage")
        .and_then(|p| p.parse::<usize>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(30)
        .min(1000);
    let items: Vec<Value> = all
        .iter()
        .skip((page - 1).saturating_mul(per_page))
        .take(per_page)
        .map(|c| to_json(c))
        .collect();
    let result = json!({
        "page": page,
        "perPage": per_page,
        "totalItems": all.len(),
        "totalPages": all.len().div_ceil(per_page),
        "items": items,
    });
    let request = request_info(&core, &auth, &Method::GET, &query, &headers, None);
    request_hook(
        &core,
        |h| &h.on_collections_list_request,
        auth,
        request,
        hooks::data([("collections", result["items"].clone()), ("result", result)]),
        |mut e| async move {
            // like PocketBase, the response is `result` (whose items are the collections)
            e.response = Some(Json(e.data["result"].clone()).into_response());
            Ok(e)
        },
    )
    .await
}

/// The request as the collection request hooks see it.
fn request_info(
    core: &Core,
    auth: &RequestAuth,
    method: &Method,
    query: &HashMap<String, String>,
    headers: &HeaderMap,
    body: Option<&Map<String, Value>>,
) -> Arc<crate::filter::RequestInfo> {
    Arc::new(crate::records::api::request_info(
        method,
        query,
        headers,
        body,
        auth,
        &core.registry(),
    ))
}

/// Runs a collection request hook around `action`, which answers the request (sets
/// `response`). A handler that doesn't call `next` answers with its own response.
async fn request_hook<F, Fut>(
    core: &Arc<Core>,
    pick: fn(&hooks::Hooks) -> &hooks::Hook<DataEvent>,
    auth: RequestAuth,
    request: Arc<crate::filter::RequestInfo>,
    data: Map<String, Value>,
    action: F,
) -> Result<Response, ApiError>
where
    F: FnOnce(DataEvent) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<DataEvent, ApiError>> + Send + 'static,
{
    let e = DataEvent {
        core: core.clone(),
        collection: None,
        auth,
        request: Some(request),
        data,
        response: None,
    };
    let e = pick(&core.hooks).trigger(None, e, action).await?;
    Ok(e.response.unwrap_or_else(|| StatusCode::OK.into_response()))
}

/// A collection in an event's `data` (as the handlers left it).
fn object_of(value: &Value) -> Result<Map<String, Value>, ApiError> {
    match value {
        Value::Object(map) => Ok(map.clone()),
        _ => Err(ApiError::bad_request("The collection must be an object.")),
    }
}

/// The columns `filter` and `sort` can use on collections.
const META_COLUMNS: [(&str, &str, &str); 11] = [
    ("id", "text", "text"),
    ("name", "text", "text"),
    ("type", "text", "text"),
    ("system", "bool", "boolean"),
    ("listRule", "text", "text"),
    ("viewRule", "text", "text"),
    ("createRule", "text", "text"),
    ("updateRule", "text", "text"),
    ("deleteRule", "text", "text"),
    ("created", "date", "timestamptz"),
    ("updated", "date", "timestamptz"),
];

/// The collections matching the `filter` query parameter, in the `sort` order (by name
/// without one). The filter language runs in PostgreSQL over the collections' metadata.
async fn filtered(
    core: &Core,
    all: &[Arc<Collection>],
    query: &HashMap<String, String>,
    auth: &RequestAuth,
) -> Result<Vec<Arc<Collection>>, ApiError> {
    let filter = query.get("filter").map(|f| f.trim()).unwrap_or_default();
    let sort = query.get("sort").map(|s| s.trim()).unwrap_or_default();
    if filter.is_empty() && sort.is_empty() {
        return Ok(all.to_vec());
    }
    let fields: Vec<Value> = META_COLUMNS
        .iter()
        .map(|(name, kind, _)| json!({ "name": name, "type": kind }))
        .collect();
    let meta = parse(
        json!({ "name": "collections", "type": "base", "fields": fields })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    )?;
    let alias = "_c";
    let mut request = crate::filter::RequestInfo::new("GET");
    request.auth = auth.info();
    let scope = crate::filter::Scope {
        collection: &meta,
        alias,
        request: &request,
        allow_hidden: true,
    };
    let mut params = crate::filter::Params::default();
    let invalid = |e: crate::filter::CompileError| {
        ApiError::bad_request(format!("Invalid filter or sort: {}", e.0))
    };
    let where_sql = if filter.is_empty() {
        "TRUE".to_string()
    } else {
        crate::filter::to_sql(filter, &scope, &mut params).map_err(invalid)?
    };
    let (mut order, mut params) = if sort.is_empty() {
        (Vec::new(), params)
    } else {
        crate::filter::compile_sort(sort, &scope, &params, None).map_err(invalid)?
    };
    order.push(format!("{alias}.\"name\""));
    let rows: Vec<Value> = all
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let v = to_json(c);
            let mut row = Map::new();
            // the sort's tie-breaker, as in records tables
            row.insert("_seq".into(), json!(i));
            for (name, _, _) in META_COLUMNS {
                row.insert(
                    name.to_string(),
                    v.get(name).cloned().unwrap_or(Value::Null),
                );
            }
            Value::Object(row)
        })
        .collect();
    let data = params.push(Value::Array(rows).to_string());
    let columns: Vec<String> = META_COLUMNS
        .iter()
        .map(|(name, _, sql)| format!("{} {sql}", crate::filter::quote_ident(name)))
        .chain(std::iter::once("_seq bigint".to_string()))
        .collect();
    let sql = format!(
        "SELECT {alias}.id FROM jsonb_to_recordset(({data})::jsonb) AS {alias}({}) WHERE {where_sql} ORDER BY {}",
        columns.join(", "),
        order.join(", ")
    );
    let client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(crate::db::describe_pool_error(e)))?;
    let ids = client.query_text(&sql, &params).await.map_err(|e| {
        let detail = e
            .as_db_error()
            .map(|db| db.message().to_string())
            .unwrap_or_else(|| e.to_string());
        ApiError::bad_request(format!("Invalid filter or sort: {detail}"))
    })?;
    let by_id: HashMap<&str, &Arc<Collection>> = all.iter().map(|c| (c.id.as_str(), c)).collect();
    Ok(ids
        .iter()
        .filter_map(|row| {
            by_id
                .get(row.get::<_, String>(0).as_str())
                .map(|c| (*c).clone())
        })
        .collect())
}

/// `GET /api/collections/{collection}`
pub async fn view(
    State(app): State<Arc<App>>,
    Path(id_or_name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let registry = core.registry();
    let c = registry.get(&id_or_name).ok_or_else(not_found)?;
    let request = request_info(&core, &auth, &Method::GET, &query, &headers, None);
    request_hook(
        &core,
        |h| &h.on_collection_view_request,
        auth,
        request,
        hooks::data([("collection", to_json(c))]),
        |mut e| async move {
            e.response = Some(Json(e.data["collection"].clone()).into_response());
            Ok(e)
        },
    )
    .await
}

/// `POST /api/collections`
/// A view's query runs SQL as slonbase's database role, which reads every table (password hashes
/// and the signing secret included), as the SQL console does: writing one, or trying one, is
/// an owner's, as the console is.
const VIEW_OWNER_ONLY: &str = "Only owners can write or try view queries: they run SQL as \
     slonbase's database role, as the SQL console does.";

fn require_view_owner(core: &Core, auth: &RequestAuth) -> Result<(), ApiError> {
    crate::roles::require_sql(core, auth, VIEW_OWNER_ONLY)
}

/// The stored collection an imported definition replaces: by its id, else by its name.
fn import_target(registry: &Registry, map: &Map<String, Value>) -> Option<Arc<Collection>> {
    let id = map.get("id").and_then(Value::as_str).unwrap_or_default();
    let name = map.get("name").and_then(Value::as_str).unwrap_or_default();
    registry
        .by_id(id)
        .or_else(|| {
            registry
                .get(name)
                .filter(|_| id.is_empty() || registry.by_id(id).is_none())
        })
        .cloned()
}

/// The stored collections an imported definition can change: the one it matches as sent, and
/// the one it matches once the import has applied it (a system definition loses its id first,
/// so it can end up on another collection than its id says).
fn import_targets(registry: &Registry, map: &Map<String, Value>) -> Vec<Arc<Collection>> {
    let mut targets: Vec<Arc<Collection>> = import_target(registry, map).into_iter().collect();
    let mut applied = map.clone();
    if crate::collections::tx::importable_system(registry, &mut applied)
        && let Some(target) = import_target(registry, &applied)
        && !targets.iter().any(|t| t.id == target.id)
    {
        targets.push(target);
    }
    targets
}

/// An imported definition over the stored collection it replaces (keys it lacks keep their
/// stored values).
fn merged_over(old: Option<&Collection>, map: Map<String, Value>) -> Map<String, Value> {
    let mut merged = match old {
        Some(old) => match serde_json::to_value(old).expect("serializes") {
            Value::Object(m) => m,
            _ => unreachable!(),
        },
        None => Map::new(),
    };
    merged.extend(map);
    merged
}

/// Whether a definition is a view whose query isn't `stored`'s.
fn new_view_query(definition: &Value, stored: Option<&Collection>) -> bool {
    definition.get("type").and_then(Value::as_str) == Some("view")
        && stored.is_none_or(|old| {
            old.view_query.as_deref() != definition.get("viewQuery").and_then(Value::as_str)
        })
}
