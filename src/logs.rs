//! Logs, in PocketBase's format: one entry per request (level 0, or 8 for errors) and the
//! app's warnings and errors, kept for the settings' `logs.maxDays`.
//!
//! Entries are queued in memory and written by a background task in batches (a single
//! `INSERT ... SELECT unnest(...)`), into an unlogged table, so logging adds no database
//! round trip to requests. When the queue is full (the database is down or slow), new
//! entries are dropped rather than slowing requests down.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::extract::Query;
use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use deadpool_postgres::Pool;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::model::Collection;
use crate::error::{ApiError, ErrorInfo};
use crate::filter::{Params, RequestInfo, Scope, SortKey, sort_keys, to_sql};
use crate::paging::Paging;
use crate::records::cursor::Keyset;

pub const LEVEL_DEBUG: i32 = -4;
pub const LEVEL_INFO: i32 = 0;
pub const LEVEL_WARN: i32 = 4;
pub const LEVEL_ERROR: i32 = 8;

const QUEUE: usize = 10_000;
/// Longest message kept, in bytes (as PocketBase).
const MAX_MESSAGE: usize = 8000;
/// The `data` limit when `logs.maxDataSize` is 0 (as PocketBase).
const DEFAULT_MAX_DATA: usize = 16 << 10;
/// Marks an entry whose `data` was cut (PocketBase's name, which its tools recognize).
pub const TRUNCATED: &str = "__pb_truncated__";
const BATCH: usize = 500;
const FLUSH_EVERY: Duration = Duration::from_millis(500);
const ALIAS: &str = "t";

#[derive(Debug, Clone)]
pub struct Entry {
    pub id: String,
    pub created: DateTime<Utc>,
    pub level: i32,
    pub message: String,
    pub data: Value,
}

impl Entry {
    pub fn new(level: i32, message: impl Into<String>, data: Value) -> Self {
        Self {
            id: crate::ids::random_id(crate::ids::DEFAULT_ID_LENGTH),
            created: Utc::now(),
            level,
            message: message.into(),
            data,
        }
    }
}

/// The queue of entries waiting to be written.
#[derive(Clone)]
pub struct Logger {
    sender: mpsc::Sender<Entry>,
    /// `logs.maxDataSize`
    max_data_size: Arc<AtomicI64>,
    /// Whether `logs.maxDays` keeps entries: with 0, none are stored.
    enabled: Arc<AtomicBool>,
    /// Entries dropped since the start because the queue was full.
    dropped: Arc<AtomicU64>,
}

impl Logger {
    /// Starts the writer task.
    pub fn start(pool: Pool, max_data_size: i64) -> Self {
        let (sender, receiver) = mpsc::channel(QUEUE);
        tokio::spawn(write_loop(pool, receiver));
        Self {
            sender,
            max_data_size: Arc::new(AtomicI64::new(max_data_size)),
            enabled: Arc::new(AtomicBool::new(true)),
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// How many entries were dropped since the start because the queue was full: the figures
    /// counted from the logs (requests, errors) may be incomplete.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Applies a changed `logs.maxDataSize`.
    pub fn set_max_data_size(&self, max_data_size: i64) {
        self.max_data_size.store(max_data_size, Ordering::Relaxed);
    }

    /// Applies a changed `logs.maxDays`: with 0, nothing is stored (as in PocketBase).
    pub fn set_max_days(&self, max_days: u32) {
        self.enabled.store(max_days != 0, Ordering::Relaxed);
    }

    pub fn push(&self, mut entry: Entry) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let limit = match self.max_data_size.load(Ordering::Relaxed) {
            n if n <= 0 => DEFAULT_MAX_DATA,
            n => usize::try_from(n).unwrap_or(usize::MAX),
        };
        fit(&mut entry, limit);
        // full: dropped (see the module docs), and counted
        if self.sender.try_send(entry).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Keeps an entry within the limits, as PocketBase does: the message to [`MAX_MESSAGE`]
/// bytes, and `data` serialized to `max_data` bytes, by keeping the attributes that fit
/// whole, in order, and adding [`TRUNCATED`].
fn fit(entry: &mut Entry, max_data: usize) {
    if entry.message.len() > MAX_MESSAGE {
        let mut end = MAX_MESSAGE;
        while !entry.message.is_char_boundary(end) {
            end -= 1;
        }
        entry.message.truncate(end);
    }
    let size = serde_json::to_vec(&entry.data).map_or(0, |json| json.len());
    if size <= max_data {
        return;
    }
    let mut kept = Map::new();
    if let Value::Object(data) = std::mem::take(&mut entry.data) {
        // "{" and, between attributes, ","
        let mut size = 1;
        for (key, value) in data {
            let attribute = serde_json::to_vec(&key).map_or(0, |k| k.len())
                + 1
                + serde_json::to_vec(&value).map_or(0, |v| v.len())
                + usize::from(!kept.is_empty());
            if size + attribute > max_data {
                break;
            }
            size += attribute;
            kept.insert(key, value);
        }
    }
    kept.insert(TRUNCATED.into(), Value::Bool(true));
    entry.data = Value::Object(kept);
}

async fn write_loop(pool: Pool, mut receiver: mpsc::Receiver<Entry>) {
    while let Some(first) = receiver.recv().await {
        let mut batch = vec![first];
        let deadline = tokio::time::Instant::now() + FLUSH_EVERY;
        while batch.len() < BATCH {
            tokio::select! {
                entry = receiver.recv() => match entry {
                    Some(entry) => batch.push(entry),
                    None => break,
                },
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        if let Err(err) = write(&pool, &batch).await {
            // not through tracing at warn level, which would log it again
            eprintln!(
                "slonbase: failed to write {} log entries: {err:#}",
                batch.len()
            );
        }
    }
}

async fn write(pool: &Pool, batch: &[Entry]) -> anyhow::Result<()> {
    let client = pool.get().await.map_err(crate::db::describe_pool_error)?;
    let ids: Vec<&str> = batch.iter().map(|e| e.id.as_str()).collect();
    let created: Vec<DateTime<Utc>> = batch.iter().map(|e| e.created).collect();
    let levels: Vec<i32> = batch.iter().map(|e| e.level).collect();
    let messages: Vec<&str> = batch.iter().map(|e| e.message.as_str()).collect();
    let data: Vec<&Value> = batch.iter().map(|e| &e.data).collect();
    client
        .execute(
            "INSERT INTO _slonbase.logs (id, created, level, message, data)
             SELECT * FROM unnest($1::text[], $2::timestamptz[], $3::int4[], $4::text[], $5::jsonb[])
             ON CONFLICT (id) DO NOTHING",
            &[&ids, &created, &levels, &messages, &data],
        )
        .await?;
    Ok(())
}

/// The longest `logs.maxDays` keeps entries: a century. More is refused on save, and a larger
/// value stored by an earlier version counts as this.
pub(crate) const MAX_DAYS: u32 = 36_500;

/// Deletes entries older than `max_days`.
pub async fn cleanup(pool: &Pool, max_days: u32, max_rows: u32) -> anyhow::Result<()> {
    let mut client = pool.get().await.map_err(crate::db::describe_pool_error)?;
    let tx = client.transaction().await?;
    // the first cleanup after `max_days` is set may delete millions of entries
    tx.batch_execute(crate::db::NO_STATEMENT_TIMEOUT).await?;
    tx.execute(
        "DELETE FROM _slonbase.logs WHERE created < now() - $1::int * interval '1 day'",
        &[&(max_days.clamp(1, MAX_DAYS) as i32)],
    )
    .await?;
    if max_rows > 0 {
        // the newest `max_rows` stay
        tx.execute(
            "DELETE FROM _slonbase.logs WHERE created < (
                     SELECT created FROM _slonbase.logs ORDER BY created DESC OFFSET $1 LIMIT 1)",
            &[&(i64::from(max_rows) - 1)],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// request logs

/// The log entries the dashboard counts as requests (the Overview, Health and the command
/// center): the requests the server answered, not the calls the dashboard's own pages make to
/// show themselves (see `from_dashboard`). A SQL condition on the `data` column.
pub const COUNTED_REQUESTS: &str =
    "data->>'type' = 'request' AND (data->>'dashboard') IS DISTINCT FROM 'true'";

/// How many [`COUNTED_REQUESTS`] each of the last `n` periods of `seconds` had, oldest first,
/// the last one ending now (rolling, not on the clock: the sum of the 24 hourly buckets is the
/// last 24 hours exactly).
pub async fn counted_requests_by_period(
    client: &deadpool_postgres::Object,
    seconds: u32,
    n: u32,
) -> anyhow::Result<Vec<i64>> {
    let entries = format!(
        "(SELECT extract(epoch FROM now() - created)::float8 AS age,
                 coalesce({COUNTED_REQUESTS}, false) AS counted
          FROM _slonbase.logs WHERE created > now() - interval '{} seconds') entries",
        u64::from(seconds) * u64::from(n)
    );
    let row = client
        .query_one(
            &format!("SELECT {}", period_series_sql(&entries, seconds, n)),
            &[],
        )
        .await?;
    Ok(row.get(0))
}

/// SQL for [`counted_requests_by_period`]'s series (a `bigint[]`, oldest first) of the rows of
/// `entries`, a relation with `age` (seconds since the entry) and `counted`: the command
/// center's overview reads several from one pass over the logs.
pub fn period_series_sql(entries: &str, seconds: u32, n: u32) -> String {
    format!(
        "(SELECT array_agg(coalesce(b.n, 0) ORDER BY g DESC)
          FROM generate_series(0, {last}) g
          LEFT JOIN (SELECT floor(age / {seconds})::int AS ago, count(*) AS n FROM {entries}
                     WHERE counted AND age < {window} GROUP BY 1) b ON b.ago = g)",
        last = n.saturating_sub(1),
        window = u64::from(seconds) * u64::from(n),
    )
}

/// Whether a request was made by a page of the dashboard: its `Referer` is a page of the
/// dashboard (`/_/`, or `/p/{name}/_/` for a project) on the host the request was sent to.
/// The browser sends it with the dashboard's API calls and with the images and files its
/// pages show. It only sorts the figures (a request is logged either way), so a client that
/// sends or hides it changes nothing but where it is counted.
fn from_dashboard(referer: &str, host: &str) -> bool {
    let Some(rest) = referer
        .strip_prefix("https://")
        .or_else(|| referer.strip_prefix("http://"))
    else {
        return false;
    };
    // the browser writes the host as it sent it in `Host`, with the port when it isn't the scheme's
    let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    if authority.is_empty() || !authority.eq_ignore_ascii_case(host.trim()) {
        return false;
    }
    let path = tail.split(['?', '#']).next().unwrap_or_default();
    let path = match path.strip_prefix("/p/") {
        Some(rest) => rest.find('/').map_or("", |i| &rest[i..]),
        None => path,
    };
    path.starts_with("/_/")
}

/// Filled in while a request is handled (by the auth extractor).
#[derive(Debug, Clone, Default)]
pub struct LogContext(Arc<Mutex<Caller>>);

#[derive(Debug, Clone, Default)]
struct Caller {
    collection: String,
    id: String,
}

impl LogContext {
    pub fn set_auth(&self, auth: &RequestAuth) {
        if let Some(record) = auth.any_record() {
            let mut caller = self.0.lock().expect("log context lock");
            caller.collection = record.collection.name.clone();
            caller.id = record.id().to_string();
        }
    }
}

/// Query parameters whose values are secrets (file and download tokens, OAuth2 codes), kept
/// out of the request log.
const SECRET_PARAMS: &[&str] = &["token", "code", "state"];

/// The URL as logged: secret query values replaced. Keys are decoded before they are compared,
/// as the query extractor does: `%74oken` carries a token too.
fn redact_url(url: &str) -> String {
    let Some((path, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let query: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, value))
                if !value.is_empty()
                    && form_urlencoded::parse(key.as_bytes())
                        .any(|(name, _)| SECRET_PARAMS.contains(&name.as_ref())) =>
            {
                format!("{key}=REDACTED")
            }
            _ => pair.to_string(),
        })
        .collect();
    format!("{path}?{}", query.join("&"))
}

/// In development mode an error tells a superuser its details (what the logs hold): the
/// answer's JSON gets a `details` value. Anyone else gets the answer as it is.
async fn with_details(context: &LogContext, response: Response) -> Response {
    let details = response
        .extensions()
        .get::<ErrorInfo>()
        .and_then(|e| e.details.clone());
    let superuser = context.0.lock().expect("log context lock").collection == "_superusers";
    let (Some(details), true) = (details, superuser) else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
        return Response::from_parts(parts, axum::body::Body::empty());
    };
    let body = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(mut answer)) => {
            answer.insert("details".into(), details.into());
            parts.headers.remove(header::CONTENT_LENGTH);
            axum::body::Body::from(Value::Object(answer).to_string())
        }
        _ => axum::body::Body::from(bytes),
    };
    Response::from_parts(parts, body)
}

/// Middleware logging each request once its response is ready.
pub async fn middleware(State(app): State<Arc<App>>, mut request: Request, next: Next) -> Response {
    let Ok(core) = app.core() else {
        return next.run(request).await;
    };
    let settings = core.settings();
    // (logging off: nothing is collected; in development the answers still get their details)
    let logging = settings.logs.max_days != 0;
    if !logging && !core.dev {
        return next.run(request).await;
    }

    let started = Instant::now();
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    let url = request
        .uri()
        .path_and_query()
        .map(|p| redact_url(p.as_str()))
        .unwrap_or_else(|| path.clone());
    let (user_agent, referer, host) = {
        // scoped: a reference to the request can't be held across the await below
        let header = |name: header::HeaderName| -> String {
            request
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string()
        };
        // (behind a proxy the host the browser used may be the one it forwards)
        let forwarded = header(header::HeaderName::from_static("x-forwarded-host"));
        let host = match forwarded.split(',').next().map(str::trim) {
            Some(first) if !first.is_empty() => first.to_string(),
            _ => header(header::HOST),
        };
        (header(header::USER_AGENT), header(header::REFERER), host)
    };
    let remote_ip = crate::ip::remote_ip(request.extensions());
    let user_ip = crate::ip::user_ip(request.headers(), remote_ip, &settings.trusted_proxy);
    let context = LogContext::default();
    request.extensions_mut().insert(context.clone());

    let response = next.run(request).await;
    let response = match core.dev {
        true => with_details(&context, response).await,
        false => response,
    };
    if !logging {
        return response;
    }

    let status = response.status();
    // The dashboard's files (answered 200, or 304 when the browser's copy is current), the
    // redirect from `/` to it and successful health checks would mostly be noise, and a
    // reload of the dashboard would count as dozens of requests. Failures are logged. A page
    // a hook serves at `/` is a request, so only the redirect is left out.
    let failed = status.as_u16() >= 400;
    if !failed
        && (path.starts_with("/_/")
            || (path == "/" && status.is_redirection())
            || (path == "/api/health" && status.is_success()))
    {
        return response;
    }
    // nor paths left out in the settings, unless they failed on the server
    if !status.is_server_error()
        && settings
            .logs
            .exclude_paths
            .iter()
            .any(|p| path.starts_with(p.as_str()))
    {
        return response;
    }
    let elapsed_ms = started.elapsed().as_millis();
    let slow = settings.logs.slow_request_ms > 0
        && elapsed_ms >= u128::from(settings.logs.slow_request_ms);
    let level = if status.as_u16() >= 400 {
        LEVEL_ERROR
    } else if slow {
        LEVEL_WARN
    } else {
        LEVEL_INFO
    };
    if level < settings.logs.min_level && !slow {
        return response;
    }

    let caller = context.0.lock().expect("log context lock").clone();
    let mut data = Map::new();
    data.insert("type".into(), "request".into());
    data.insert("method".into(), method.clone().into());
    data.insert("url".into(), url.clone().into());
    data.insert("status".into(), status.as_u16().into());
    data.insert(
        "execTime".into(),
        json!((started.elapsed().as_secs_f64() * 1e6).round() / 1e3),
    );
    data.insert("auth".into(), caller.collection.into());
    if slow {
        data.insert("slow".into(), true.into());
    }
    if settings.logs.log_auth_id {
        data.insert("authId".into(), caller.id.into());
    }
    let ip = |ip: Option<std::net::IpAddr>| ip.map(|ip| ip.to_string()).unwrap_or_default();
    if settings.logs.log_ip {
        data.insert("remoteIP".into(), ip(remote_ip).into());
        data.insert("userIP".into(), ip(user_ip).into());
    }
    // (only set when true, so other entries keep the format PocketBase's tools know)
    if from_dashboard(&referer, &host) {
        data.insert("dashboard".into(), true.into());
    }
    data.insert("userAgent".into(), user_agent.into());
    data.insert("referer".into(), referer.into());
    if let Some(error) = response.extensions().get::<ErrorInfo>() {
        data.insert("error".into(), error.message.clone().into());
        if let Some(details) = &error.details {
            data.insert("details".into(), details.clone().into());
        }
    }
    core.logs.push(Entry::new(
        level,
        format!("{method} {url}"),
        Value::Object(data),
    ));
    response
}

// ---------------------------------------------------------------------------
// app logs (warnings and errors from tracing)

static APP_LOGGER: OnceLock<Mutex<Option<Logger>>> = OnceLock::new();

/// Sends the app's warnings and errors to `logger` (from now on).
pub fn capture_app_logs(logger: &Logger) {
    *APP_LOGGER
        .get_or_init(Default::default)
        .lock()
        .expect("app logger lock") = Some(logger.clone());
}

/// A `tracing` layer forwarding warnings and errors to the logs (installed by `main`).
pub struct AppLogsLayer;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AppLogsLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let level = match *event.metadata().level() {
            tracing::Level::ERROR => LEVEL_ERROR,
            tracing::Level::WARN => LEVEL_WARN,
            _ => return,
        };
        let Some(logger) = APP_LOGGER
            .get()
            .and_then(|l| l.lock().ok().and_then(|l| l.clone()))
        else {
            return;
        };
        let mut visitor = Fields::default();
        event.record(&mut visitor);
        visitor
            .data
            .insert("target".into(), event.metadata().target().into());
        logger.push(Entry::new(
            level,
            visitor.message,
            Value::Object(visitor.data),
        ));
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    data: Map<String, Value>,
}

impl tracing::field::Visit for Fields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.data.insert(field.name().into(), value.into());
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let value = format!("{value:?}");
        if field.name() == "message" {
            self.message = value;
        } else {
            self.data.insert(field.name().into(), value.into());
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.data.insert(field.name().into(), value.into());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.data.insert(field.name().into(), value.into());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.data.insert(field.name().into(), value.into());
    }
}

// ---------------------------------------------------------------------------
// the API (superusers)

/// The logs table described as a collection, so filters and sorts compile like records'.
static LOGS: LazyLock<Collection> = LazyLock::new(|| {
    serde_json::from_value(json!({
        "id": "_logs",
        "name": "_logs",
        "type": "base",
        "fields": [
            { "name": "id", "type": "text" },
            { "name": "created", "type": "date" },
            { "name": "level", "type": "number" },
            { "name": "message", "type": "text" },
            { "name": "data", "type": "json" },
        ],
    }))
    .expect("valid logs collection")
});

fn bad_filter(e: impl std::fmt::Display) -> ApiError {
    ApiError::bad_request(format!("Invalid filter parameters: {e}."))
}

const COLUMNS: &str = "id, to_char(created AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.MS\"Z\"'), level, message, data";

fn row_json(row: &tokio_postgres::Row) -> Value {
    json!({
        "id": row.get::<_, String>(0),
        "created": row.get::<_, String>(1),
        "level": row.get::<_, i32>(2),
        "message": row.get::<_, String>(3),
        "data": row.get::<_, Value>(4),
    })
}

/// The WHERE clause of a `filter` query parameter.
fn filter_sql(query: &HashMap<String, String>, params: &mut Params) -> Result<String, ApiError> {
    let Some(filter) = query.get("filter").filter(|f| !f.trim().is_empty()) else {
        return Ok("TRUE".into());
    };
    let request = RequestInfo::new("GET");
    let scope = Scope {
        collection: &LOGS,
        alias: ALIAS,
        request: &request,
        allow_hidden: true,
    };
    to_sql(filter, &scope, params).map_err(bad_filter)
}

/// What a `sort` of the log orders by.
fn log_sort(sort: &str, params: &Params) -> Result<(Vec<SortKey>, Params), ApiError> {
    let request = RequestInfo::new("GET");
    let scope = Scope {
        collection: &LOGS,
        alias: ALIAS,
        request: &request,
        allow_hidden: true,
    };
    let (mut keys, params) = sort_keys(sort, &scope, params, None).map_err(bad_filter)?;
    // (a date field may be empty, the log's `created` may not: see `logs_created_idx`)
    let created = format!(r#"{ALIAS}."created""#);
    for key in keys.iter_mut().filter(|key| key.sql == created) {
        key.never_null();
    }
    Ok((keys, params))
}

/// `GET /api/logs` (`page`, `perPage`, `sort`, `filter`, `skipTotal`, `cursor`)
pub async fn list(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    // a page of logs is capped at 500, lower than a records list's 1000 (kept as it was)
    let paging = Paging::from_query(&query, 30, 500);
    let Paging { page, per_page } = paging;
    let skip_total = query
        .get("skipTotal")
        .is_some_and(|v| crate::picker::go_parse_bool(v));

    let mut params = Params::default();
    let condition = filter_sql(&query, &mut params)?;
    let sort = query
        .get("sort")
        .cloned()
        .unwrap_or_else(|| "-@rowid".into());
    let (order, mut sort_params) = log_sort(&sort, &params)?;
    // with `cursor`, a page starts after the entry the last one ended with (see `Keyset`)
    let keyset = match query.get("cursor") {
        Some(raw) => Some(Keyset::new(
            &core.auth_secret(),
            &LOGS,
            &auth,
            &sort,
            &order,
            raw,
        )?),
        None => None,
    };
    let order: Vec<String> = order.iter().map(SortKey::order_by).collect();
    let mut columns = COLUMNS.to_string();
    let mut wanted = condition.clone();
    // the entries a second query takes when the first one's run out (see `After::nulls`)
    let mut tail = None;
    if let Some(keyset) = &keyset {
        columns = format!("{columns}, {}", keyset.select());
        (wanted, tail) = keyset.page(&condition, &mut sort_params);
    }
    let entries = |wanted: &str, limit: i64, offset: i64| {
        format!(
            "SELECT {columns} FROM _slonbase.logs {ALIAS} WHERE {wanted} ORDER BY {} LIMIT {limit} OFFSET {offset}",
            order.join(", ")
        )
    };
    // (one more than a cursor's page holds says whether there is another; its pages have no
    // number)
    let (page, limit, offset) = match keyset {
        Some(_) => (1, per_page + 1, 0),
        None => (page, per_page, paging.offset()),
    };

    let client = core.db().get().await?;
    let mut rows = client
        // (typed: a filter can bind a value that its SQL doesn't use)
        .query_typed(&entries(&wanted, limit, offset), &sort_params.typed())
        .await?;
    if let Some((nulls, tail_params)) = tail {
        let missing = limit - rows.len() as i64;
        if missing > 0 {
            let sql = entries(&nulls, missing, 0);
            rows.extend(client.query_typed(&sql, &tail_params.typed()).await?);
        }
    }
    let cursor = match &keyset {
        Some(keyset) => Some(
            keyset
                .cut(&mut rows, per_page)
                .map_err(ApiError::internal)?,
        ),
        None => None,
    };
    let items: Vec<Value> = rows.iter().map(row_json).collect();

    let (total_items, total_pages) = if skip_total {
        (-1, -1)
    } else {
        let total: i64 = client
            .query_typed(
                &format!("SELECT count(*) FROM _slonbase.logs {ALIAS} WHERE {condition}"),
                &params.typed(),
            )
            .await?[0]
            .get(0);
        (total, (total + per_page - 1) / per_page)
    };
    let mut answer = json!({
        "page": page,
        "perPage": per_page,
        "totalItems": total_items,
        "totalPages": total_pages,
        "items": items,
    });
    if let Some(cursor) = cursor {
        answer["cursor"] = cursor.into();
    }
    Ok(Json(answer))
}

/// `GET /api/logs/{id}`
pub async fn view(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let client = core.db().get().await?;
    let row = client
        .query_opt(
            &format!("SELECT {COLUMNS} FROM _slonbase.logs WHERE id = $1"),
            &[&id],
        )
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(Json(row_json(&row)))
}

/// `GET /api/logs/stats` (`filter`): entries per hour.
pub async fn stats(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let mut params = Params::default();
    let condition = filter_sql(&query, &mut params)?;
    let client = core.db().get().await?;
    let rows = client
        .query_typed(
            &format!(
                // truncated in UTC, whatever the session's time zone
                "SELECT to_char(date_trunc('hour', {ALIAS}.created AT TIME ZONE 'UTC'),
                                'YYYY-MM-DD HH24:00:00.000\"Z\"'),
                        count(*)
                 FROM _slonbase.logs {ALIAS} WHERE {condition} GROUP BY 1 ORDER BY 1"
            ),
            &params.typed(),
        )
        .await?;
    Ok(Json(Value::Array(
        rows.iter()
            .map(|row| json!({ "date": row.get::<_, String>(0), "total": row.get::<_, i64>(1) }))
            .collect(),
    )))
}

/// `DELETE /api/logs`: deletes all entries.
pub async fn truncate(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let client = core.db().get().await?;
    client.batch_execute("TRUNCATE _slonbase.logs").await?;
    // (given back first: a read of the figures, which this waits for, may need a connection)
    drop(client);
    core.log_figures.clear().await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {

    #[test]
    fn secrets_kept_out_of_logged_urls() {
        assert_eq!(
            super::redact_url("/api/files/c/r/a.png?thumb=100x100&token=eyJhbGci.x.y"),
            "/api/files/c/r/a.png?thumb=100x100&token=REDACTED"
        );
        assert_eq!(
            super::redact_url("/api/oauth2-redirect?code=abc&state=xyz"),
            "/api/oauth2-redirect?code=REDACTED&state=REDACTED"
        );
        // keys are compared as the query extractor reads them
        assert_eq!(
            super::redact_url("/api/files/c/r/a.png?%74oken=eyJhbGci.x.y&to%6Ben=z"),
            "/api/files/c/r/a.png?%74oken=REDACTED&to%6Ben=REDACTED"
        );
        assert_eq!(super::redact_url("/x?+token=a&t=%74"), "/x?+token=a&t=%74");
        assert_eq!(super::redact_url("/api/health"), "/api/health");
        assert_eq!(super::redact_url("/x?token="), "/x?token=");
    }

    use super::*;

    /// `created` is never empty: its sort is written as `logs_created_idx` is ordered, so a
    /// page doesn't sort the whole log.
    #[test]
    fn sorting_the_log_by_time_matches_its_index() {
        for (sort, direction) in [("created", "ASC"), ("-created", "DESC")] {
            let (keys, _) = log_sort(sort, &Params::default()).unwrap();
            assert_eq!(keys[0].order_by(), format!(r#"t."created" {direction}"#));
            assert!(!keys[0].nullable);
        }
    }

    #[test]
    fn the_dashboards_pages_are_told_from_other_referers() {
        let ours = |referer: &str| from_dashboard(referer, "dash.example.com");
        // its pages, with a fragment or a query, and a project's
        assert!(ours("https://dash.example.com/_/"));
        assert!(ours("https://dash.example.com/_/#/data/posts"));
        assert!(ours("https://dash.example.com/_/?x=1#/logs"));
        assert!(ours("https://DASH.example.com/p/demo/_/#/"));
        assert!(from_dashboard("http://localhost:8090/_/", "localhost:8090"));
        // another host, port, path or look-alike
        assert!(!ours("https://other.example.com/_/"));
        assert!(!ours("https://dash.example.com.evil.example/_/"));
        assert!(!ours("https://dash.example.com:8443/_/"));
        assert!(!ours("https://dash.example.com/_x/"));
        assert!(!ours("https://dash.example.com/api/docs"));
        assert!(!ours("https://dash.example.com/p/demo/"));
        assert!(!ours("https://dash.example.com/?next=/_/"));
        assert!(!ours("https://dash.example.com"));
        assert!(!ours("/_/"));
        assert!(!ours(""));
        assert!(!from_dashboard("https://dash.example.com/_/", ""));
    }

    #[test]
    fn entries_fit_the_limits() {
        let mut entry = Entry::new(
            0,
            "é".repeat(5000),
            json!({ "a": 1, "b": "x".repeat(50), "c": 3 }),
        );
        fit(&mut entry, 1000);
        assert_eq!(entry.message.len(), 8000, "cut on a character boundary");
        assert_eq!(
            entry.data,
            json!({ "a": 1, "b": "x".repeat(50), "c": 3 }),
            "within the limit"
        );

        // the attributes that fit whole, in order: `{"a":1` and `,"b":"x..."`
        let both = r#"{"a":1,"b":""#.len() + 50 + 1;
        for (limit, expected) in [
            (
                both,
                json!({ "a": 1, "b": "x".repeat(50), TRUNCATED: true }),
            ),
            (both - 1, json!({ "a": 1, TRUNCATED: true })),
        ] {
            let mut entry = Entry::new(0, "m", json!({ "a": 1, "b": "x".repeat(50), "c": 3 }));
            fit(&mut entry, limit);
            assert_eq!(entry.data, expected, "{limit}");
        }
        let mut entry = Entry::new(0, "m", json!({ "big": "x".repeat(100) }));
        fit(&mut entry, 10);
        assert_eq!(entry.data, json!({ TRUNCATED: true }));
    }
}
