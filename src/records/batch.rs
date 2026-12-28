//! Batch requests (`POST /api/batch`), compatible with PocketBase: record creates,
//! updates, upserts and deletes run in one transaction, so either all of them apply or
//! none does.
//!
//! The body is `{"requests": [{"method", "url", "headers", "body"}]}`, as JSON or as
//! multipart form data with the JSON in `@jsonPayload` and files named
//! `requests.{index}.{field}`. Each request runs with the batch's auth (its own
//! `Authorization` header is ignored) and its response is `{"status", "body"}`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::extract::Query;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::txtask::TxHandle;
use super::unit::{HookWrites, lend, take_writes};

use super::api::{Staging, WriteContext, create_in, delete_in, plan_staging, update_in};
use super::files::{FilePlan, RecordBody, Upload};
use super::upsert::ConflictKey;
use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::model::{Collection, RuleAction};
use crate::collections::store::Registry;
use crate::core::Core;
use crate::error::ApiError;
use crate::filter::RequestContext;
use crate::hooks::{DataEvent, RecordRequestEvent};

/// The default and maximum body size (PocketBase's default).
pub(crate) const MAX_BODY: u64 = 128 << 20;

/// The most bytes a batch's body may have: `batch.max_body_size` (0: [`MAX_BODY`]), never more
/// than [`MAX_BODY`].
pub(crate) fn body_limit(settings: &crate::settings::Batch) -> u64 {
    match settings.max_body_size {
        0 => MAX_BODY,
        size => size.min(MAX_BODY),
    }
}

pub(super) enum Action {
    Create,
    Upsert,
    Update(String),
    Delete(String),
}

pub(super) struct SubRequest {
    pub(super) method: Method,
    pub(super) collection: Arc<Collection>,
    pub(super) action: Action,
    pub(super) query: HashMap<String, String>,
    pub(super) headers: HeaderMap,
    pub(super) body: Map<String, Value>,
    pub(super) uploads: Vec<Upload>,
    /// `batch` for a batch's requests, `default` for an upsert on its own.
    pub(super) context: RequestContext,
    /// Whether the time-series rules refuse the id the body chooses, when it was asked before
    /// the body's generated values were made (see [`plan_request`]).
    pub(super) chosen_id: Option<Result<(), ApiError>>,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message)
}

/// The error of the request at `index`, in PocketBase's shape.
fn failed_at(index: usize, error: ApiError) -> ApiError {
    // a busy server is no fault of a request: the batch is answered as any request is
    if error.status == StatusCode::SERVICE_UNAVAILABLE && error.retry_after.is_some() {
        return error;
    }
    let mut err = ApiError::bad_request("Batch transaction failed.");
    let response = json!({
        "status": error.status.as_u16(),
        "message": error.message,
        "data": error.data,
    });
    err.data.insert(
        "requests".into(),
        json!({ index.to_string(): {
            "code": "batch_request_failed",
            "message": "Batch request failed.",
            "response": response,
        } }),
    );
    err.details = error.details;
    err
}

fn parse(
    index: usize,
    raw: &Value,
    uploads: &mut Vec<Upload>,
    registry: &crate::collections::store::Registry,
    base_headers: &HeaderMap,
    reserved: &std::collections::HashSet<String>,
) -> Result<SubRequest, ApiError> {
    let str_of = |key: &str| raw.get(key).and_then(Value::as_str).unwrap_or_default();
    let method = Method::from_bytes(str_of("method").to_ascii_uppercase().as_bytes())
        .map_err(|_| invalid("Invalid batch request method."))?;
    let url = str_of("url");
    let (path, query_string) = url.split_once('?').unwrap_or((url, ""));
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (collection, action) = match (method.as_str(), segments.as_slice()) {
        ("POST", ["api", "collections", c, "records"]) => (*c, Action::Create),
        ("PUT", ["api", "collections", c, "records"]) => (*c, Action::Upsert),
        ("PATCH", ["api", "collections", c, "records", id]) => (*c, Action::Update(id.to_string())),
        ("DELETE", ["api", "collections", c, "records", id]) => {
            (*c, Action::Delete(id.to_string()))
        }
        _ => return Err(invalid("Unknown batch request action.")),
    };
    let collection = registry
        .get(collection)
        .cloned()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Missing collection context."))?;

    let query = crate::extract::first_values(query_string);
    // checked now rather than after the transaction ran (PocketBase would roll it back)
    if let Some(raw) = query.get("fields").filter(|f| !f.is_empty()) {
        crate::picker::Fields::parse(raw)
            .map_err(|_| invalid("Something went wrong while processing your request."))?;
    }
    let mut headers = base_headers.clone();
    if let Some(Value::Object(own)) = raw.get("headers") {
        for (name, value) in own {
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            if name == header::AUTHORIZATION {
                continue; // the batch's auth applies
            }
            // what a reverse proxy sets (or strips) on the request is the proxy's to say: a
            // request in the body can't replace it, or add what the proxy would have. Names are
            // compared as `@request.headers` reads them, where `x_user` and `X-User` are one key.
            let normal = normal_header(name.as_str());
            if base_headers
                .keys()
                .any(|k| normal_header(k.as_str()) == normal)
                || proxy_header(&normal)
                || reserved.contains(&normal)
            {
                continue;
            }
            if let Some(value) = value.as_str().and_then(|v| HeaderValue::from_str(v).ok()) {
                headers.insert(name, value);
            }
        }
    }
    let body = match raw.get("body") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(body)) => body.clone(),
        Some(_) => return Err(invalid("The batch request body must be an object.")),
    };
    // files of this request: `requests.{index}.{field}` (or `requests[{index}].{field}`)
    let prefixes = [format!("requests.{index}."), format!("requests[{index}].")];
    let mut own_uploads = Vec::new();
    let mut i = 0;
    while i < uploads.len() {
        let field = prefixes
            .iter()
            .find_map(|p| uploads[i].key.strip_prefix(p.as_str()))
            .map(str::to_string);
        match field {
            Some(field) => {
                let mut upload = uploads.remove(i);
                upload.key = field;
                own_uploads.push(upload);
            }
            None => i += 1,
        }
    }
    Ok(SubRequest {
        method,
        collection,
        action,
        query,
        headers,
        body,
        uploads: own_uploads,
        context: RequestContext::Batch,
        chosen_id: None,
    })
}

/// Gives the request that `key` (`requests.{index}.{field}`, or `requests[{index}].{field}`)
/// names an empty `field`, unless its body already has one.
fn set_empty(data: &mut Map<String, Value>, key: &str) {
    let Some(rest) = key.strip_prefix("requests") else {
        return;
    };
    let parts = rest
        .strip_prefix('.')
        .and_then(|rest| rest.split_once('.'))
        .or_else(|| rest.strip_prefix('[')?.split_once("]."));
    let Some((index, field)) = parts else {
        return;
    };
    let request = index.parse::<usize>().ok().and_then(|index| {
        let requests = data.get_mut("requests")?.as_array_mut()?;
        requests.get_mut(index)?.as_object_mut()
    });
    if let Some(request) = request {
        let body = request.entry("body").or_insert(Value::Null);
        // (a null body is read as an empty one)
        if body.is_null() {
            *body = Value::Object(Map::new());
        }
        if let Value::Object(body) = body {
            body.entry(field)
                .or_insert_with(|| Value::String(String::new()));
        }
    }
}

/// A header name as rules see it (case and `_`/`-` don't matter), in its dashed form.
fn normal_header(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// Whether a header says who the client is or how it reached the server: forwarding headers,
/// a CDN's, and the ones that frame the HTTP message.
fn proxy_header(name: &str) -> bool {
    matches!(
        name,
        "forwarded"
            | "x-real-ip"
            | "true-client-ip"
            | "x-client-ip"
            | "x-original-forwarded-for"
            | "x-original-url"
            | "x-rewrite-url"
            | "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
    ) || name.starts_with("x-forwarded-")
        || name.starts_with("cf-")
        || name.starts_with("x-amzn-")
        || name.starts_with("x-azure-")
        // who an authenticating proxy says the user is
        || matches!(name, "remote-user" | "remote-email" | "remote-name" | "remote-groups")
        || name.starts_with("x-auth-request-")
        || name.starts_with("x-goog-authenticated-user-")
        || name.starts_with("x-ms-client-principal")
        || name.starts_with("tailscale-user-")
}

/// `POST /api/batch`
pub async fn batch(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    auth: RequestAuth,
    mut input: RecordBody,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let settings = core.settings().batch.clone();
    let timeout_secs = settings.timeout;
    if !settings.enabled || settings.max_requests == 0 {
        return Err(ApiError::forbidden("Batch requests are not allowed."));
    }
    let max_body = body_limit(&settings);
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if length > max_body {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request entity too large.",
        ));
    }

    // (a request's empty file inputs are its own, as its files are)
    for key in &input.empty_files {
        set_empty(&mut input.data, key);
    }
    let raw_requests = match input.data.get("requests") {
        Some(Value::Array(items)) if !items.is_empty() => items.clone(),
        _ => {
            let mut errors = crate::validation::Errors::new();
            errors.add("requests", "validation_required", "Cannot be blank.");
            return Err(ApiError::invalid_data(
                "Invalid batch request data.",
                &errors,
            ));
        }
    };
    if raw_requests.len() > settings.max_requests as usize {
        let mut errors = crate::validation::Errors::new();
        errors.invalid(
            "requests",
            format!(
                "The batch can have at most {} requests.",
                settings.max_requests
            ),
        );
        return Err(ApiError::invalid_data(
            "Invalid batch request data.",
            &errors,
        ));
    }
    let request = Arc::new(super::api::request_info(
        &Method::POST,
        &query,
        &headers,
        None,
        &auth,
        &core.registry(),
    ));
    let e = DataEvent {
        core: core.clone(),
        collection: None,
        auth: auth.clone(),
        request: Some(request),
        data: crate::hooks::data([("batch", Value::Array(raw_requests))]),
        response: None,
    };
    let uploads = std::mem::take(&mut input.uploads);
    let from_form = input.from_form;
    let e = core
        .hooks
        .clone()
        .on_batch_request
        .trigger(None, e, move |mut e| async move {
            let requests = match &e.data["batch"] {
                Value::Array(items) => items.clone(),
                _ => {
                    return Err(ApiError::bad_request(
                        "The batch must be a list of requests.",
                    ));
                }
            };
            let results = run_batch(
                &e.core,
                &headers,
                &e.auth,
                requests,
                uploads,
                from_form,
                timeout_secs,
            )
            .await?;
            e.response = Some(Json(results).into_response());
            Ok(e)
        })
        .await?;
    Ok(e.response.unwrap_or_else(|| StatusCode::OK.into_response()))
}

/// Runs the batch's requests in one transaction and returns their responses.
async fn run_batch(
    core: &Arc<Core>,
    headers: &HeaderMap,
    auth: &RequestAuth,
    raw_requests: Vec<Value>,
    mut uploads: Vec<Upload>,
    from_form: bool,
    timeout_secs: u64,
) -> Result<Value, ApiError> {
    let registry = core.registry();
    let mut base_headers = headers.clone();
    // the parts' own content type, not the batch's
    base_headers.remove(header::CONTENT_TYPE);
    base_headers.remove(header::CONTENT_LENGTH);
    // the headers the operator says a trusted proxy sets are the proxy's too
    let reserved: std::collections::HashSet<String> = core
        .settings()
        .trusted_proxy
        .headers
        .iter()
        .map(|h| normal_header(h))
        .collect();
    let mut requests = Vec::with_capacity(raw_requests.len());
    for (i, raw) in raw_requests.iter().enumerate() {
        let request = parse(i, raw, &mut uploads, &registry, &base_headers, &reserved)
            .map_err(|e| failed_at(i, e))?;
        // a restricted dashboard role may do in a batch only what it may do directly (the
        // guard saw the batch's own path, not these)
        if let Some(role) = auth.role {
            let path = match &request.action {
                Action::Create | Action::Upsert => {
                    format!("/api/collections/{}/records", request.collection.name)
                }
                Action::Update(id) | Action::Delete(id) => {
                    format!("/api/collections/{}/records/{id}", request.collection.name)
                }
            };
            if !crate::roles::allowed(role, &request.method, &path) {
                return Err(failed_at(
                    i,
                    ApiError::forbidden(format!(
                        "Your role ({}) doesn't allow this.",
                        role.as_str()
                    )),
                ));
            }
        }
        requests.push(request);
    }

    let done = transact(
        core,
        &registry,
        auth,
        requests,
        from_form,
        Some(Duration::from_secs(timeout_secs.max(1))),
    )
    .await
    .map_err(|failed| match *failed {
        (Some(index), e) => failed_at(index, e),
        (None, e) => e,
    })?;

    let mut results = Vec::with_capacity(done.len());
    for Done {
        query,
        event,
        deleted,
    } in done
    {
        if let Some(response) = event.response {
            results.push(response_json(response).await);
        } else if deleted {
            results.push(json!({ "status": 204, "body": null }));
        } else {
            let body = super::api::respond(
                core,
                &event.auth,
                &event.request,
                &event.collection,
                Value::Object(event.record),
                &query,
                true,
            )
            .await?;
            let mut body = body;
            if let Some(Ok(fields)) = query
                .get("fields")
                .filter(|f| !f.is_empty())
                .map(|raw| crate::picker::Fields::parse(raw))
            {
                fields.pick_response(&mut body);
            }
            results.push(json!({ "status": 200, "body": body }));
        }
    }
    Ok(Value::Array(results))
}

/// Runs requests in one transaction: all of them apply, or none does. An error says which
/// request it is of, if it is of one.
pub(super) async fn transact(
    core: &Arc<Core>,
    registry: &Arc<Registry>,
    auth: &RequestAuth,
    mut requests: Vec<SubRequest>,
    from_form: bool,
    timeout: Option<Duration>,
) -> Result<Vec<Done>, Box<(Option<usize>, ApiError)>> {
    // the files are stored before the transaction takes its connection, all of them together,
    // under the batch's time limit: the time they take is taken from what the requests have
    let staging_started = tokio::time::Instant::now();
    let staging = async {
        let mut plan = FilePlan::default();
        for request in &mut requests {
            plan.new.extend(
                plan_request(core, registry, auth, request, from_form)
                    .await
                    .new,
            );
        }
        let uploads = requests.iter_mut().flat_map(|r| r.uploads.iter_mut());
        super::api::store_or_mark(core, plan, uploads).await
    };
    let staged = match timeout {
        None => staging.await,
        Some(timeout) => tokio::time::timeout(timeout, staging)
            .await
            .map_err(|_| Box::new((None, too_long())))?,
    };
    let timeout = timeout.map(|t| t.saturating_sub(staging_started.elapsed()));

    // (before the transaction takes its connection; the request hooks run inside it, for an
    // upsert on its own too)
    let may_set_password = requests.iter().any(|r| {
        let may =
            |is_create| super::api::may_set_password(core, &r.collection, &r.body, is_create, true);
        match r.action {
            Action::Create => may(true),
            Action::Update(_) => may(false),
            Action::Upsert => may(true) || may(false),
            Action::Delete(_) => false,
        }
    });
    let turn = super::api::password_turn(core, may_set_password)
        .await
        .map_err(|e| Box::new((None, e)))?;

    let (tx, effects, worker) = TxHandle::start(core);

    // a batch that deletes superusers takes the owners lock before anything else it does, so
    // it never holds a row another change to the owners waits for while it waits for the
    // lock, and the wait for it (up to 30 seconds, and then a conflict) is not under the
    // batch's own timeout
    let deletes_superusers = requests
        .iter()
        .any(|r| matches!(r.action, Action::Delete(_)) && r.collection.is_superusers());
    let locked = if deletes_superusers {
        tx.run(|tx, _| Box::pin(async move { crate::roles::lock_owners_in(tx).await }))
            .await
    } else {
        Ok(())
    };

    // (the staged files are the transaction's from here; until now, a batch that is dropped
    // removes them)
    effects.lock().await.stage(staged.hand_over());

    // (what the model hooks of the requests did in the transaction)
    let writes = HookWrites::default();
    let outcome = match locked {
        Err(e) => Err(Box::new((None, e))),
        Ok(()) => {
            let run = async {
                let mut done = Vec::with_capacity(requests.len());
                for (i, request) in requests.into_iter().enumerate() {
                    let item = run_request(core, registry, auth, &tx, &writes, request, from_form);
                    let item = super::marks::with_own_values(item)
                        .await
                        .map_err(|e| Box::new((Some(i), e)))?;
                    done.push(item);
                }
                Ok(done)
            };
            // the transaction is open while its passwords wait for their turns: they wait
            // once between them, and give up before the batch's own time is up
            let wait = timeout.map_or(crate::passwords::MAX_WAIT, |t| t * 2 / 3);
            let run = crate::passwords::sharing_one_wait(wait, super::unit::within_write(run));
            match timeout {
                None => run.await,
                Some(timeout) => tokio::time::timeout(timeout, run)
                    .await
                    .unwrap_or_else(|_| Err(Box::new((None, too_long())))),
            }
        }
    };
    // the commit isn't under the timeout: once it is sent, its outcome is awaited (a batch
    // that committed is never reported as timed out, and the lock above is held until then)
    let outcome = match outcome {
        Ok(done) => {
            async {
                tx.commit().await.map_err(|e| Box::new((None, e)))?;
                Ok(done)
            }
            .await
        }
        Err(e) => Err(e),
    };
    let commit = tx.commit_watch();
    // without a commit, the transaction rolls back when its task ends
    drop(tx);
    if outcome.is_err() {
        worker.abort();
    }
    let _ = worker.await;
    // (before the after-success hooks, which may write themselves)
    drop(turn);
    // (COMMIT was sent and no answer came: the records may be committed, so the files they
    // refer to stay, and nothing is announced as failed)
    let outcome = match outcome {
        Err(err) if commit.lost() => return Err(err),
        other => other,
    };
    // (which request failed is kept aside while the effects are settled)
    let mut failed = None;
    let outcome = outcome.map_err(|e| {
        let (index, e) = *e;
        failed = index;
        e
    });
    let mut effects = std::mem::take(&mut *effects.lock().await);
    effects.append(take_writes(&writes));
    effects
        .apply(core, outcome)
        .await
        .map_err(|e| Box::new((failed, e)))
}

/// The files of a request of the batch to store before the transaction takes its connection
/// (see `api::plan_staging`), with its body as the write will have it (see [`run_request`]). An
/// upsert matched on `onConflict` fields stores its files in the transaction.
async fn plan_request(
    core: &Arc<Core>,
    registry: &Arc<Registry>,
    auth: &RequestAuth,
    request: &mut SubRequest,
    from_form: bool,
) -> FilePlan {
    if request.uploads.is_empty() {
        return FilePlan::default();
    }
    // (a create the time-series rules refuse for its chosen id fails in the transaction: see
    // `run_request`)
    let refused_id = super::api::refuse_chosen_id(&request.collection, &request.body).is_err();
    let target = match &request.action {
        Action::Create | Action::Upsert if refused_id => return FilePlan::default(),
        Action::Create => Staging::Create,
        Action::Update(id) => Staging::Update(id),
        Action::Upsert if !request.query.contains_key("onConflict") => Staging::Upsert,
        _ => return FilePlan::default(),
    };
    let c = &request.collection;
    // the generated values (`id:autogenerate`, say) are made here, for the write too, so that
    // the id the files are stored for is the one it writes; whether the chosen id is refused is
    // asked of the body as it was sent, as `run_request` does
    request.chosen_id = Some(super::api::refuse_chosen_id(c, &request.body));
    crate::records::values::resolve_autogenerate(c, &mut request.body);
    let mut body = request.body.clone();
    if !auth.is_superuser() {
        // (the request's own uploads: run_request leaves the others as they are)
        crate::records::access::drop_hidden_input(c, &mut body, &mut request.uploads);
    }
    // (an upsert's was decoded with its request)
    if request.context == RequestContext::Batch {
        super::files::decode_json_strings(c, &mut body, from_form);
    }
    let mut info = super::api::request_info(
        &request.method,
        &request.query,
        &request.headers,
        Some(&body),
        auth,
        registry,
    );
    info.context = request.context;
    let ctx = WriteContext {
        core,
        registry,
        auth,
        request: &info,
    };
    plan_staging(&ctx, c, &body, &mut request.uploads, target).await
}

/// The error of a batch that ran out of its time.
fn too_long() -> ApiError {
    ApiError::bad_request("Batch transaction failed: the batch took too long.")
}

/// A request of the batch that went through.
pub(super) struct Done {
    pub(super) query: HashMap<String, String>,
    pub(super) event: RecordRequestEvent,
    pub(super) deleted: bool,
}

/// Runs one request of the batch: its request hooks, with the write (their `next`) in the
/// batch's transaction.
async fn run_request(
    core: &Arc<Core>,
    registry: &Arc<Registry>,
    auth: &RequestAuth,
    tx: &TxHandle,
    writes: &HookWrites,
    request: SubRequest,
    from_form: bool,
) -> Result<Done, ApiError> {
    let SubRequest {
        method,
        collection: c,
        action,
        query,
        headers,
        mut body,
        mut uploads,
        context,
        chosen_id,
    } = request;
    if !auth.is_superuser() {
        crate::records::access::drop_hidden_input(&c, &mut body, &mut uploads);
    }
    // (an upsert's was decoded with its request)
    if context == RequestContext::Batch {
        super::files::decode_json_strings(&c, &mut body, from_form);
    }
    // (asked before an id is generated; an upsert may still turn out to update that record)
    let chosen_id = chosen_id.unwrap_or_else(|| super::api::refuse_chosen_id(&c, &body));
    crate::records::values::resolve_autogenerate(&c, &mut body);
    // the record an upsert's `onConflict` fields match keeps its id: the body's `id` is set
    // aside, so the update's rules and hooks don't see it, and put back for a create
    let request_info = |body: &Map<String, Value>| {
        let mut request =
            super::api::request_info(&method, &query, &headers, Some(body), auth, registry);
        request.context = context;
        Arc::new(request)
    };
    let mut found = None;
    let mut body_id = None;
    if let (Action::Upsert, Some(raw)) = (&action, query.get("onConflict")) {
        let key = ConflictKey::parse(&c, raw, auth.is_superuser())?
            .values(&c, &body)?
            .visible_to(&c, auth, &request_info(&body))?;
        let c = c.clone();
        let id = tx
            .run(move |tx, _| Box::pin(async move { key.find(tx, &c).await }))
            .await?;
        if id.is_some() {
            body_id = body.remove("id");
        }
        found = Some(id.unwrap_or_default());
    } else if let Action::Upsert = action
        && let Some(id) = body.get("id").and_then(Value::as_str)
        && !id.is_empty()
    {
        // upserts of one id wait for each other, so that all but the first find the record
        let key = ConflictKey::parse(&c, "id", true)?.values(&c, &body)?;
        let c = c.clone();
        tx.run(move |tx, _| Box::pin(async move { key.find(tx, &c).await }))
            .await?;
    }
    let mut request = request_info(&body);
    // an upsert updates the record with the body's id (or `onConflict` fields), if it exists
    // and the caller may update it: a record they may not update looks like one that isn't
    // there (a create, with its own rule), so the upsert isn't a way to ask what is there
    let action = match action {
        Action::Upsert => {
            let id = found.unwrap_or_else(|| {
                body.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            });
            let exists = !id.is_empty()
                && super::api::ensure_allowed(&c, RuleAction::Update, auth).is_ok()
                && {
                    let (c, id, auth, request) =
                        (c.clone(), id.clone(), auth.clone(), request.clone());
                    let uploads = uploads.clone();
                    tx.run(move |tx, _| {
                        Box::pin(async move {
                            // only a record that isn't there, or that the rule hides, is a
                            // create; a failing query is the request's error
                            match super::api::current_in(
                                tx,
                                &c,
                                &id,
                                RuleAction::Update,
                                &auth,
                                &request,
                                &uploads,
                            )
                            .await
                            {
                                Ok(_) => Ok(true),
                                Err(e) if e.status == StatusCode::NOT_FOUND => Ok(false),
                                Err(e) => Err(e),
                            }
                        })
                    })
                    .await?
                };
            if exists {
                Action::Update(id)
            } else {
                if let Some(id) = body_id {
                    body.insert("id".into(), id);
                    request = request_info(&body);
                }
                Action::Create
            }
        }
        other => other,
    };
    if matches!(action, Action::Create) {
        chosen_id?;
    }
    let hooks = &core.hooks;
    let (hook, rule) = match &action {
        Action::Create => (&hooks.on_record_create_request, RuleAction::Create),
        Action::Update(_) => (&hooks.on_record_update_request, RuleAction::Update),
        Action::Delete(_) => (&hooks.on_record_delete_request, RuleAction::Delete),
        Action::Upsert => unreachable!("resolved above"),
    };
    let target = match &action {
        Action::Update(id) | Action::Delete(id) => Some(id.clone()),
        _ => None,
    };
    // as in single requests, hooks see the current record (with an update's data applied)
    let mut current = None;
    let mut sent = None;
    let record = match &target {
        Some(id) if hook.has_handlers(Some(&c)) => {
            super::api::ensure_allowed(&c, rule, auth)?;
            let found = {
                let (c, id, auth, request) = (c.clone(), id.clone(), auth.clone(), request.clone());
                let uploads = uploads.clone();
                tx.run(move |tx, _| {
                    Box::pin(async move {
                        super::api::current_in(tx, &c, &id, rule, &auth, &request, &uploads).await
                    })
                })
                .await?
            };
            current = Some(found.clone());
            match rule {
                RuleAction::Update => {
                    let record = super::api::request_record(&c, found, &body);
                    sent = Some((body, record.clone()));
                    record
                }
                _ => found,
            }
        }
        None if hook.has_handlers(Some(&c)) && matches!(action, Action::Create) => {
            let record = super::api::request_record(&c, super::values::defaults(&c), &body);
            sent = Some((body, record.clone()));
            record
        }
        _ => body,
    };
    let event = RecordRequestEvent {
        core: core.clone(),
        collection: c.clone(),
        record,
        auth: auth.clone(),
        request,
        response: None,
    };
    let (registry, tx, writes) = (registry.clone(), tx.clone(), writes.clone());
    let deleted = matches!(action, Action::Delete(_));
    // (what an update or a delete changes, for `original()` in its hooks)
    let original = current.as_ref().map(|current| {
        let mut stored = current.clone();
        for field in c.fields.iter().filter(|f| f.is_secret()) {
            stored.remove(&field.name);
        }
        stored
    });
    let hooked = hook.trigger_through(Some(&c), event, move |mut e| async move {
        let mut body = std::mem::take(&mut e.record);
        if let Some((mut sent, before)) = sent {
            // what was sent, with what the hooks changed
            super::api::apply_hook_changes(&mut sent, &before, body);
            body = sent;
        }
        let (core, auth, request, c) = (
            e.core.clone(),
            e.auth.clone(),
            e.request.clone(),
            e.collection.clone(),
        );
        // (the transaction's task writes: what holds for this one holds there)
        let wait = crate::passwords::shared_wait();
        let record = tx
            .run(move |tx, effects| {
                Box::pin(async move {
                    let ctx = WriteContext {
                        core: &core,
                        registry: &registry,
                        auth: &auth,
                        request: &request,
                    };
                    let write = async {
                        match action {
                            Action::Create => create_in(&ctx, tx, &c, body, uploads, effects)
                                .await
                                .map(Some),
                            Action::Update(id) => {
                                update_in(&ctx, tx, &c, &id, body, uploads, effects)
                                    .await
                                    .map(Some)
                            }
                            Action::Delete(id) => {
                                delete_in(&ctx, tx, &c, &id, effects).await.map(|_| None)
                            }
                            Action::Upsert => unreachable!("resolved above"),
                        }
                    };
                    let write = super::unit::within_write(lend(&core, tx, &writes, write));
                    crate::passwords::waiting_with(wait, write).await
                })
            })
            .await?;
        e.record = match record {
            Some(record) => super::api::into_map(record),
            None => current.unwrap_or_default(),
        };
        Ok(e)
    });
    let (mut event, ran) = super::hook_state::updating(async {
        if let Some(original) = &original {
            super::hook_state::set_original(&c, original);
        }
        hooked.await
    })
    .await?;
    if !deleted {
        super::api::answer_nothing_without_next(&mut event, ran);
    }
    Ok(Done {
        query,
        event,
        deleted,
    })
}

/// A hook's own response as a batch result.
async fn response_json(response: axum::response::Response) -> Value {
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), MAX_BODY as usize)
        .await
        .unwrap_or_default();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    json!({ "status": status, "body": body })
}

#[cfg(test)]
mod header_tests {
    use super::*;

    #[test]
    fn what_proxies_say_is_not_for_a_request_to_say() {
        for name in [
            "X-Forwarded-User",
            "x_forwarded_user",
            "Remote-User",
            "REMOTE_EMAIL",
            "X-Auth-Request-User",
            "X-Goog-Authenticated-User-Email",
            "X-MS-Client-Principal-Name",
            "Tailscale-User-Login",
            "CF-Connecting-IP",
        ] {
            assert!(proxy_header(&normal_header(name)), "{name}");
        }
        for name in ["X-Note", "Accept-Language", "x_custom"] {
            assert!(!proxy_header(&normal_header(name)), "{name}");
        }
        assert_eq!(normal_header("X_Forwarded-User"), "x-forwarded-user");
    }
}
