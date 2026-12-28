//! The records REST API (`/api/collections/{collection}/records`), compatible with PocketBase.
//!
//! API rules: `null` means superusers only, `""` means anyone, anything else is a filter the
//! record must match. Superusers bypass rules. List requests apply the rule as an extra
//! filter; view/update/delete answer 404 for records the rule hides; create checks the rule
//! against the inserted row inside the transaction and rolls back on failure.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::extract::Query;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use deadpool_postgres::{GenericClient, Transaction};
use serde_json::{Map, Value, json};

use super::hook_state;
use tokio_postgres::types::ToSql;

use super::access::{
    drop_hidden_input, email_visible_sql, manage_rule_sql, output_record, output_select, rule_sql,
};
use super::expand;
use super::files::{self, RecordBody};
use super::marks;
use super::store::{ALIAS, all_fields, row_values, select_list, visible_fields};
use super::unit;
use super::values::{self, Changes, Values};
use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::constraints::Constraint;
use crate::collections::indexes::Index;
use crate::collections::model::{
    Collection, FIELD_EMAIL, FIELD_PASSWORD, FIELD_TOKEN_KEY, FIELD_VERIFIED, FieldKind, RuleAction,
};
use crate::collections::schema::table_ref;
use crate::collections::store::Registry;
use crate::core::Core;
use crate::db::TextQuery;
use crate::error::ApiError;
use crate::filter::{Expr, Params, RequestContext, RequestInfo, Scope, compile, quote_ident};
use crate::hooks::{Change, RecordRequestEvent, RecordsListEvent};
use crate::ledger::Ledger;
use crate::paging::Paging;
use crate::realtime::Action;
use crate::validation::Errors;

mod aggregate;
mod cascade;
mod history;
mod hooks;
mod read;
mod write;

pub use aggregate::{aggregate, aggregate_posted};
use cascade::*;
pub use history::history;
use hooks::*;
pub(crate) use hooks::{apply_hook_changes, request_record};
pub use read::*;
pub(crate) use write::*;

/// Records lists, history and aggregates share these (the logs and collections lists have
/// their own, from before they were shared).
const DEFAULT_PER_PAGE: i64 = 30;
const MAX_PER_PAGE: i64 = 1000;
const MAX_CASCADE_DEPTH: usize = 32;

pub(crate) fn find_collection(
    registry: &Registry,
    name: &str,
) -> Result<Arc<Collection>, ApiError> {
    registry
        .get(name)
        .cloned()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Missing collection context."))
}

pub(crate) fn request_info(
    method: &Method,
    query: &HashMap<String, String>,
    headers: &HeaderMap,
    body: Option<&Map<String, Value>>,
    auth: &RequestAuth,
    registry: &Arc<Registry>,
) -> RequestInfo {
    let mut info = RequestInfo::new(method.as_str());
    info.registry = Some(registry.clone());
    info.auth = auth.info();
    info.query = query.clone();
    info.headers = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str().ok().map(|v| {
                (
                    k.as_str().to_ascii_lowercase().replace('-', "_"),
                    v.to_string(),
                )
            })
        })
        .collect();
    if let Some(body) = body {
        info.body = body.clone();
    }
    info
}

/// Checks only that the action is allowed at all (non-null rule or superuser).
pub(crate) fn ensure_allowed(
    c: &Collection,
    action: RuleAction,
    auth: &RequestAuth,
) -> Result<(), ApiError> {
    if c.is_view() && !matches!(action, RuleAction::List | RuleAction::View) {
        return Err(ApiError::bad_request("View collections are read-only."));
    }
    if !auth.is_superuser() && c.rule(action).is_none() {
        return Err(ApiError::superusers_only());
    }
    Ok(())
}

fn bad_filter(e: impl std::fmt::Display) -> ApiError {
    ApiError::bad_request(format!("Invalid filter parameters: {e}."))
}

/// The rows of a collection a caller may list, and the page of them asked for.
struct Listing {
    paging: Paging,
    params: Params,
    /// The list rule and the `filter`, over the collection's rows as [`ALIAS`].
    where_sql: String,
    /// The `filter`, parsed (the sort reads its fts() calls for @rank).
    filter: Option<Expr>,
}

/// What a list request may read: its page, its list rule and its `filter`. Lists and
/// aggregates both read through it, so neither can answer over rows the other hides.
fn listing(
    c: &Collection,
    query: &HashMap<String, String>,
    auth: &RequestAuth,
    request: &RequestInfo,
) -> Result<Listing, ApiError> {
    let paging = Paging::from_query(query, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let mut params = Params::default();
    let mut conditions = Vec::new();
    if let Some(rule) = rule_sql(c, RuleAction::List, auth, request, &mut params)? {
        conditions.push(rule);
    }
    let filter = query
        .get("filter")
        .filter(|f| !f.trim().is_empty())
        .map(|f| crate::filter::parse(f))
        .transpose()
        .map_err(bad_filter)?;
    if let Some(filter) = &filter {
        let scope = Scope {
            collection: c,
            alias: ALIAS,
            request,
            allow_hidden: auth.is_superuser(),
        };
        conditions.push(compile(filter, &scope, &mut params).map_err(bad_filter)?);
    }
    let where_sql = if conditions.is_empty() {
        "TRUE".to_string()
    } else {
        conditions.join(" AND ")
    };
    Ok(Listing {
        paging,
        params,
        where_sql,
        filter,
    })
}

/// Applies the `expand` query parameter to response records.
#[allow(clippy::too_many_arguments)]
async fn expand_records(
    core: &Arc<Core>,
    auth: &RequestAuth,
    request: &RequestInfo,
    c: &Arc<Collection>,
    records: &mut [Value],
    query: &HashMap<String, String>,
    budget: expand::Budget,
    spent: Option<Arc<std::sync::atomic::AtomicUsize>>,
) -> Result<(), ApiError> {
    let Some(raw) = query.get("expand") else {
        return Ok(());
    };
    let (tree, cut) = expand::Tree::parse_with(raw, budget.nodes);
    if cut && budget.refuse_overflow {
        return Err(expand::budget_error());
    }
    let ctx = expand::Context {
        core,
        auth,
        request,
        expanded: spent.unwrap_or_default(),
        own: Default::default(),
        limit: budget.copies,
    };
    expand::apply(&ctx, c.clone(), records, &tree).await
}

/// Runs the [`crate::hooks::Hooks::on_record_enrich`] handlers on records of `c` about to be
/// sent to a client, in place.
pub(crate) async fn enrich(
    core: &Arc<Core>,
    request: &RequestInfo,
    c: &Collection,
    records: &mut [Value],
) -> Result<(), ApiError> {
    let hook = &core.hooks.on_record_enrich;
    if records.is_empty() || !(hook.has_handlers(Some(c)) || marks::any(&c.id)) {
        return Ok(());
    }
    // superusers see every field, whatever the handlers hide (like PocketBase)
    let superuser = request.auth.as_ref().is_some_and(|a| {
        a.collection_name == crate::collections::model::SUPERUSERS_COLLECTION_NAME
    });
    let (collection, request) = (Arc::new(c.clone()), Arc::new(request.clone()));
    for record in records.iter_mut() {
        let Value::Object(values) = std::mem::take(record) else {
            continue;
        };
        let original = superuser.then(|| values.clone());
        let e = crate::hooks::RecordEnrichEvent {
            core: core.clone(),
            collection: collection.clone(),
            record: values,
            request: request.clone(),
        };
        let mut e = hook.trigger(Some(c), e, |e| async { Ok(e) }).await?;
        for (key, value) in original.into_iter().flatten() {
            if c.field(&key).is_some() {
                e.record.entry(key).or_insert(value);
            }
        }
        if !superuser {
            apply_marks(core, c, &mut e.record).await?;
        }
        *record = Value::Object(e.record);
    }
    Ok(())
}

/// Applies what the request's hooks hid and unhid to a record about to be sent.
async fn apply_marks(
    core: &Core,
    c: &Collection,
    record: &mut Map<String, Value>,
) -> Result<(), ApiError> {
    let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
    let marks = marks::of(&c.id, id);
    for name in &marks.hide {
        record.shift_remove(name);
    }
    add_values(core, c, record, &marks.unhide).await
}

/// Adds to a record the stored values of the named fields it was sent without (secrets
/// never).
pub(crate) async fn add_values<'a>(
    core: &Core,
    c: &Collection,
    record: &mut Map<String, Value>,
    names: impl IntoIterator<Item = &'a String>,
) -> Result<(), ApiError> {
    let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
    let seen = marks::stored(&c.id, id).unwrap_or_default();
    let mut missing: Vec<&str> = names
        .into_iter()
        .filter_map(|name| c.field(name))
        .filter(|f| !f.is_secret() && !record.contains_key(&f.name))
        .map(|f| f.name.as_str())
        .collect();
    let id = id.to_string();
    missing.retain(|name| match seen.get(*name) {
        Some(value) => {
            record.insert(name.to_string(), value.clone());
            false
        }
        None => true,
    });
    if missing.is_empty() || id.is_empty() {
        return Ok(());
    }
    let client = core.db().get().await?;
    if let Some(values) = crate::records::store::find_by_id(&client, c, &id)
        .await
        .map_err(|err| ApiError::internal(err.into()))?
    {
        for name in missing {
            if let Some(value) = values.get(name) {
                record.insert(name.to_string(), value.clone());
            }
        }
    }
    Ok(())
}

/// A single record response, enriched and with `expand` applied.
///
/// After a write (`committed`) a refused `expand` must not turn a saved record into an
/// error: the client would retry and save it twice, so the record comes back without it.
pub(crate) async fn respond(
    core: &Arc<Core>,
    auth: &RequestAuth,
    request: &RequestInfo,
    c: &Arc<Collection>,
    record: Value,
    query: &HashMap<String, String>,
    committed: bool,
) -> Result<Value, ApiError> {
    respond_within(
        core,
        auth,
        request,
        c,
        record,
        query,
        committed,
        expand::Budget::REQUEST,
        None,
    )
    .await
}

/// [`respond`] with a given `expand` budget, which may be shared (`spent` counts what has been
/// used of it already, by this and other responses).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn respond_within(
    core: &Arc<Core>,
    auth: &RequestAuth,
    request: &RequestInfo,
    c: &Arc<Collection>,
    record: Value,
    query: &HashMap<String, String>,
    committed: bool,
    budget: expand::Budget,
    spent: Option<Arc<std::sync::atomic::AtomicUsize>>,
) -> Result<Value, ApiError> {
    let mut records = [record];
    enrich(core, request, c, &mut records).await?;
    // (only a write that is answered with `expand` needs the record as it was)
    let before = (committed && query.get("expand").is_some_and(|e| !e.trim().is_empty()))
        .then(|| records.clone());
    match expand_records(core, auth, request, c, &mut records, query, budget, spent).await {
        Err(e) if committed && expand::is_budget_error(&e) => {
            if let Some(before) = before {
                records = before;
            }
        }
        other => other?,
    }
    let [record] = records;
    Ok(record)
}

/// The response of a create, update or view request: the hook's response, or the record
/// with `expand` and `fields` applied.
pub(crate) async fn record_response(
    core: &Arc<Core>,
    e: RecordRequestEvent,
    query: &HashMap<String, String>,
    committed: bool,
) -> Result<Response, ApiError> {
    if let Some(response) = e.response {
        return Ok(response);
    }
    let record = respond(
        core,
        &e.auth,
        &e.request,
        &e.collection,
        Value::Object(e.record),
        query,
        committed,
    )
    .await?;
    // (`fields` is applied by `picker::layer`)
    Ok(Json(record).into_response())
}

/// `POST /api/collections/{collection}/records`
pub async fn create(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    auth: RequestAuth,
    mut input: RecordBody,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    if !auth.is_superuser() {
        if let Some(c) = core.registry().get(&collection) {
            drop_hidden_input(c, &mut input.data, &mut input.uploads);
        }
    }
    let context = RequestContext::Default;
    let e = create_request(
        &core,
        &collection,
        &query,
        &method,
        &headers,
        auth,
        context,
        input,
    )
    .await?;
    record_response(&core, e, &query, true).await
}

/// Creates a record as a create request does, request hooks included.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_request(
    core: &Arc<Core>,
    collection: &str,
    query: &HashMap<String, String>,
    method: &Method,
    headers: &HeaderMap,
    auth: RequestAuth,
    context: RequestContext,
    mut input: RecordBody,
) -> Result<RecordRequestEvent, ApiError> {
    let registry = core.registry();
    let c = find_collection(&registry, collection)?;
    ensure_allowed(&c, RuleAction::Create, &auth)?;
    input.normalize_form_values(&c);
    refuse_chosen_id(&c, &input.data)?;
    values::resolve_autogenerate(&c, &mut input.data);
    let mut request = request_info(method, query, headers, Some(&input.data), &auth, &registry);
    request.context = context;
    let request = Arc::new(request);
    let hook = &core.hooks.on_record_create_request;
    // hooks see the record as it would be written
    let (record, sent) = if hook.has_handlers(Some(&c)) {
        let record = request_record(&c, values::defaults(&c), &input.data);
        (record.clone(), Some((input.data, record)))
    } else {
        (input.data, None)
    };
    let e = RecordRequestEvent {
        core: core.clone(),
        collection: c.clone(),
        record,
        auth,
        request,
        response: None,
    };
    let uploads = input.uploads;
    let (mut e, ran) = hook
        .trigger_through(Some(&c), e, move |mut e| async move {
            let mut body = std::mem::take(&mut e.record);
            if let Some((mut sent, before)) = sent {
                // what was sent, with what the hooks changed
                apply_hook_changes(&mut sent, &before, body);
                body = sent;
            }
            let ctx = WriteContext {
                core: &e.core,
                registry: &registry,
                auth: &e.auth,
                request: &e.request,
            };
            let mut uploads = uploads;
            // (the files are stored before the write takes its connection, and removed if the
            // request is dropped before its transaction has begun)
            let staged =
                stage_uploads(&ctx, &e.collection, &body, &mut uploads, Staging::Create).await;
            let turn = may_set_password(ctx.core, &e.collection, &body, true, false);
            let write = unit::RecordWrite::new(ctx.core)
                .sets_password(turn)
                .holding(staged);
            let (ctx, c) = (&ctx, &e.collection);
            // (a create that stores files holds its record's file lock until it commits: see
            // `files::lock_record_files`)
            let record =
                if uploads.is_empty() && creates_without_transaction(ctx.core, c, &e.auth, &body) {
                    // one statement (after any reads): BEGIN and COMMIT would only add round trips
                    write
                        .run_autocommit(move |client, effects, _| {
                            Box::pin(create_in(ctx, client, c, body, uploads, effects))
                        })
                        .await?
                } else {
                    write
                        .run(move |tx, effects, _| {
                            Box::pin(create_in(ctx, tx, c, body, uploads, effects))
                        })
                        .await?
                };
            hook_state::committed();
            e.record = into_map(record);
            Ok(e)
        })
        .await?;
    answer_nothing_without_next(&mut e, ran);
    Ok(e)
}

/// A request whose hooks didn't call `next` sends no record: an empty 200, unless a handler
/// answered.
pub(crate) fn answer_nothing_without_next(e: &mut RecordRequestEvent, ran: bool) {
    if !ran && e.response.is_none() {
        e.response = Some(StatusCode::OK.into_response());
    }
}

/// Whether a create writes with one statement and nothing after it that could undo it, so
/// it can run outside a transaction (autocommit is the same as BEGIN, the statement, COMMIT,
/// minus two round trips). Not when the record names related ones (they stay locked until the
/// INSERT commits), when a model hook runs (its database calls are part of the
/// write), an execute hook runs around the INSERT (it can fail after it) or the create rule is checked against the inserted record (a failed check rolls
/// the INSERT back).
fn creates_without_transaction(
    core: &Core,
    c: &Collection,
    auth: &RequestAuth,
    body: &Map<String, Value>,
) -> bool {
    let related = c.fields.iter().any(|field| {
        matches!(field.kind, FieldKind::Relation(_))
            && body.keys().any(|key| {
                *key == field.name
                    || values::modified_field(key).is_some_and(|name| name == field.name)
            })
    });
    let rule_checked = !auth.is_superuser()
        && c.rule(RuleAction::Create)
            .is_some_and(|r| !r.trim().is_empty());
    // (a record created verified may be left unverified after its insert, by the manage rule:
    // both are written together)
    let manager_checked = c.is_auth()
        && !auth.is_superuser()
        && c.auth_options()
            .and_then(|a| a.manage_rule.as_deref())
            .is_some_and(|r| !r.trim().is_empty());
    // (who made a change is told to the database for the transaction: history needs one)
    let recorded = c.history.is_some() && crate::origin::actor().is_some();
    // (a superuser's role is written with the account: see `write::create_in`)
    !related
        && !c.is_superusers()
        && !rule_checked
        && !manager_checked
        && !recorded
        && !core.hooks.on_record_create.has_handlers(Some(c))
        && !core.hooks.on_record_validate.has_handlers(Some(c))
        && !core.hooks.on_record_create_execute.has_handlers(Some(c))
}

/// `PATCH /api/collections/{collection}/records/{id}`
#[allow(clippy::too_many_arguments)]
pub async fn update(
    State(app): State<Arc<App>>,
    Path((collection, id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    auth: RequestAuth,
    mut input: RecordBody,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let registry = core.registry();
    let c = find_collection(&registry, &collection)?;
    if !auth.is_superuser() {
        drop_hidden_input(&c, &mut input.data, &mut input.uploads);
    }
    input.normalize_form_values(&c);
    values::resolve_autogenerate(&c, &mut input.data);
    let request = Arc::new(request_info(
        &method,
        &query,
        &headers,
        Some(&input.data),
        &auth,
        &registry,
    ));
    let hook = &core.hooks.on_record_update_request;
    // hooks see the current record with the submitted data applied
    let mut original = None;
    let (record, current) = if hook.has_handlers(Some(&c)) {
        ensure_allowed(&c, RuleAction::Update, &auth)?;
        let current = current_for_hook(
            &core,
            &c,
            &id,
            RuleAction::Update,
            &auth,
            &request,
            &input.uploads,
        )
        .await?;
        original = Some(hook_view(&c, &current));
        let record = request_record(&c, current, &input.data);
        (record.clone(), Some((input.data, record)))
    } else {
        (input.data, None)
    };
    let e = RecordRequestEvent {
        core: core.clone(),
        collection: c.clone(),
        record,
        auth,
        request,
        response: None,
    };
    let uploads = input.uploads;
    let hooked = hook.trigger_through(Some(&c), e, move |mut e| async move {
        let mut body = std::mem::take(&mut e.record);
        if let Some((mut sent, before)) = current {
            // what was sent, with what the hooks changed
            apply_hook_changes(&mut sent, &before, body);
            body = sent;
        }
        let ctx = WriteContext {
            core: &e.core,
            registry: &registry,
            auth: &e.auth,
            request: &e.request,
        };
        let mut uploads = uploads;
        // (the files are stored before the write takes its connection, and removed if the
        // request is dropped before its transaction has begun)
        let staged = stage_uploads(
            &ctx,
            &e.collection,
            &body,
            &mut uploads,
            Staging::Update(&id),
        )
        .await;
        let turn = may_set_password(ctx.core, &e.collection, &body, false, false);
        let (ctx, c, id) = (&ctx, &e.collection, &id);
        let record = unit::RecordWrite::new(ctx.core)
            .sets_password(turn)
            .holding(staged)
            .run(move |tx, effects, _| Box::pin(update_in(ctx, tx, c, id, body, uploads, effects)))
            .await?;
        hook_state::committed();
        e.record = into_map(record);
        Ok(e)
    });
    let (mut e, ran) = hook_state::updating(async {
        if let Some(original) = &original {
            hook_state::set_original(&c, original);
        }
        hooked.await
    })
    .await?;
    answer_nothing_without_next(&mut e, ran);
    record_response(&core, e, &query, true).await
}

/// `DELETE /api/collections/{collection}/records/{id}`
pub async fn delete(
    State(app): State<Arc<App>>,
    Path((collection, id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let registry = core.registry();
    let c = find_collection(&registry, &collection)?;
    let request = Arc::new(request_info(
        &method, &query, &headers, None, &auth, &registry,
    ));
    let hook = &core.hooks.on_record_delete_request;
    let record = if hook.has_handlers(Some(&c)) {
        ensure_allowed(&c, RuleAction::Delete, &auth)?;
        current_for_hook(&core, &c, &id, RuleAction::Delete, &auth, &request, &[]).await?
    } else {
        Map::new()
    };
    let e = RecordRequestEvent {
        core: core.clone(),
        collection: c.clone(),
        record,
        auth,
        request,
        response: None,
    };
    // (what is deleted, for `original()` in the hooks)
    let original = (!e.record.is_empty()).then(|| hook_view(&c, &e.record));
    let hooked = hook.trigger(Some(&c), e, move |e| async move {
        let ctx = WriteContext {
            core: &e.core,
            registry: &registry,
            auth: &e.auth,
            request: &e.request,
        };
        let (ctx, c, id) = (&ctx, &e.collection, &id);
        unit::RecordWrite::new(ctx.core)
            .run(move |tx, effects, _| Box::pin(delete_in(ctx, tx, c, id, effects)))
            .await?;
        hook_state::committed();
        Ok(e)
    });
    let e = hook_state::updating(async {
        if let Some(original) = &original {
            hook_state::set_original(&c, original);
        }
        hooked.await
    })
    .await?;
    Ok(e.response
        .unwrap_or_else(|| StatusCode::NO_CONTENT.into_response()))
}

/// Whether `value`, given for an id (or its `id:autogenerate` prefix), chooses one: null and
/// `""` leave it to be generated.
pub(crate) fn chooses_id(value: &Value) -> bool {
    !matches!(value, Value::Null) && value.as_str() != Some("")
}

/// A time series makes its records' ids itself: a key over several partitions can't keep the
/// ids a client chooses apart.
pub(crate) fn refuse_chosen_id(c: &Collection, data: &Map<String, Value>) -> Result<(), ApiError> {
    let chosen = ["id", "id:autogenerate"]
        .iter()
        .any(|key| data.get(*key).is_some_and(chooses_id));
    if c.time_series.is_none() || !chosen {
        return Ok(());
    }
    let mut errors = Errors::new();
    errors.invalid(
        "id",
        "The ids of a time series are generated: leave it out.",
    );
    Err(ApiError::invalid_data("Failed to create record.", &errors))
}

/// Maps unique violations to field errors (like PocketBase's "Value must be unique."), and
/// what a generated expression raises to errors on the generated fields.
pub(crate) fn write_error(err: tokio_postgres::Error, c: &Collection, message: &str) -> ApiError {
    use tokio_postgres::error::SqlState;
    let Some(db) = err.as_db_error() else {
        return ApiError::from(err);
    };
    // a column that isn't what the field was: the collection changed since the write began
    if [SqlState::DATATYPE_MISMATCH, SqlState::UNDEFINED_COLUMN].contains(db.code()) {
        tracing::warn!(error = %db, "the collection changed during a write");
        return ApiError::concurrent_change(db.to_string());
    }
    // a generated expression that can't take these values (written values are checked before)
    if [
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        SqlState::DIVISION_BY_ZERO,
    ]
    .contains(db.code())
        && c.fields.iter().any(|f| f.is_generated())
    {
        let mut errors = Errors::new();
        for field in c.fields.iter().filter(|f| f.is_generated()) {
            errors.invalid(&field.name, format!("Can't be computed: {}.", db.message()));
        }
        return ApiError::invalid_data(message, &errors);
    }
    if let Some(errors) = Constraint::errors(db, c) {
        return ApiError::invalid_data(message, &errors);
    }
    if *db.code() != SqlState::UNIQUE_VIOLATION
        && db.constraint() != Some(crate::collections::time_series::FIXED_TIME)
    {
        return ApiError::from(err);
    }
    let constraint = db.constraint().unwrap_or_default();
    let mut errors = Errors::new();
    if constraint == crate::collections::time_series::FIXED_TIME
        && let Some(options) = &c.time_series
    {
        errors.invalid(
            &options.field,
            "The time of a time-series record can't change.",
        );
    } else if constraint.ends_with("_pkey") {
        errors.add("id", "validation_not_unique", "Value must be unique.");
    } else if constraint == crate::collections::schema::email_index_name(&c.id) {
        errors.add("email", "validation_not_unique", "Value must be unique.");
    } else if constraint == crate::collections::schema::token_key_index_name(&c.id) {
        errors.add("tokenKey", "validation_not_unique", "Value must be unique.");
    } else {
        // (each partition of a time series has indexes of its own names: the key that was
        // taken, as PostgreSQL lists it, says which was declared)
        let key: Option<Vec<&str>> = db
            .detail()
            .filter(|_| c.time_series.is_some())
            .and_then(|detail| detail.split_once('(')?.1.split_once(")=("))
            .map(|(columns, _)| columns.split(", ").map(|c| c.trim_matches('"')).collect());
        for raw in &c.indexes {
            if let Ok(index) = Index::parse(raw) {
                let taken = key.as_ref().is_some_and(|key| {
                    index.unique
                        && key.len() == index.columns.len()
                        && index.columns.iter().zip(key).all(|(c, k)| c.name == *k)
                });
                if index.name == constraint || taken {
                    for column in &index.columns {
                        errors.add(
                            column.name.clone(),
                            "validation_not_unique",
                            "Value must be unique.",
                        );
                    }
                }
            }
        }
    }
    if errors.is_empty() {
        errors.add("id", "validation_not_unique", "Value must be unique.");
    }
    ApiError::invalid_data(message, &errors)
}

/// `DELETE /api/collections/{collection}/truncate` (superusers): deletes every record,
/// with the same cascades, realtime events and file cleanup as deleting them one by one.
pub async fn truncate(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let registry = core.registry();
    let c = find_collection(&registry, &collection)?;
    if c.is_superusers() {
        return Err(ApiError::bad_request(
            "The superusers collection can't be truncated.",
        ));
    }
    // the system collections hold the accounts' sign-in data (the OAuth2 links): their records
    // come and go with the accounts and their sign-ins, never all at once
    if c.system {
        return Err(ApiError::bad_request(format!(
            "The {} collection can't be truncated.",
            c.name
        )));
    }
    if c.is_view() {
        return Err(ApiError::bad_request("View collections are read-only."));
    }

    let (core, registry, c) = (&core, &registry, &c);
    // (unlike a failed record delete, a truncate that fails tells the after-error hooks nothing;
    // and, as before, it doesn't wake the realtime reader. Every row of the collection is
    // locked and deleted, however many there are: no statement timeout)
    unit::RecordWrite::without_failure_report(core)
        .unbounded()
        .run_then(
            move |tx, ledger, _| {
                Box::pin(async move {
                    let (records, changes) = truncate_in(core, registry, tx, c).await?;
                    // (recorded in the transaction, for the files to be removed even if the
                    // request is stopped after the commit)
                    ledger
                        .deleted_records(tx, registry, records)
                        .await
                        .map_err(ApiError::from)?;
                    Ok(changes)
                })
            },
            |changes, ledger| changes.report(ledger),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The records a truncate deleted (collection id, record id), cascades included, and the changes
/// made, for the hooks (kept in memory or spooled to a file, already confirmed on disk).
type Truncated = (Vec<(String, String)>, Kept);

/// Deletes every record of `c` in `tx`.
async fn truncate_in(
    core: &Arc<Core>,
    registry: &Arc<Registry>,
    tx: &Transaction<'_>,
    c: &Arc<Collection>,
) -> Result<Truncated, ApiError> {
    // (every compressed row is decompressed to be deleted, however many there are, the
    // collection's own or those a cascade reaches)
    crate::collections::time_series::lift_decompression_limit(tx, registry.all()).await?;
    // nothing to do record by record (no hook, no relation to the collection): one statement,
    // then the deleted records' files (only theirs: a record written meanwhile, to a file field
    // added on another instance, keeps its own)
    if cascade::deleted_in_bulk(core, registry, c) {
        let ids = cascade::delete_in_bulk(tx, c, "true", &[]).await?;
        return Ok((
            ids.into_iter().map(|id| (c.id.clone(), id)).collect(),
            Kept::new(core, false),
        ));
    }
    crate::collections::time_series::unpack(tx, c, "t", "TRUE", &Params::default()).await?;
    let ids: Vec<String> = tx
        .query(
            &format!("SELECT id FROM {} FOR UPDATE", table_ref(&c.name)),
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let mut walk = DeleteWalk::start(tx, registry, &c.id, &ids, Kept::spooled(core)).await?;
    for id in ids {
        delete_with_references(core, tx, registry, c.clone(), id, 0, &mut walk).await?;
    }
    walk.finish(tx, registry).await?;
    // the records kept for the hooks are confirmed on disk before the commit (which `run_then`
    // makes once this returns), so a disk that can't take them fails the truncate
    walk.changes.finish().await?;
    Ok((walk.visited.into_iter().collect(), walk.changes))
}
