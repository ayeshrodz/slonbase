//! Jobs made in the dashboard (Automations; Settings → Cron jobs before 2.7), as opposed to the ones code registers
//! with `cronAdd()` or `Hooks::cron`. A job is a schedule and a *type* with its settings; the
//! types are small, safe building blocks, so making one needs no hook file and no restart.
//!
//! - They live in the settings' private `cronJobs` section (like API keys): `/api/settings` never
//!   shows them, and changing one goes through `/api/crons` and notifies every instance.
//! - Each minute one instance runs a due job (the same claim as hook jobs), never two runs of the
//!   same job at once, with a time limit; the run and its result are in the jobs' history.
//! - Their ids start with `user:`, which hook jobs can't use, so the two can't be confused.
//! - Creating, changing and deleting are for admins and owners (the roles guard); running one
//!   now is for developers too, as for every job.
//!
//! Types today: `cleanup` (delete the records of a collection that match a filter and/or are
//! older than some days) and `http` (call a URL: a webhook, a health ping; through the guarded
//! request of `http.rs`, so never to this server or a private network). Header values are
//! secrets: the API shows them masked and keeps the saved value when the mask comes back.
//! `mail` sends an email (through the mail settings) and `sql` runs a statement under exactly
//! the SQL console's policy (console on, writes only when allowed, its role and limits); a job of
//! type `sql` can only be made or changed by an owner, since it can read and change anything.
//! `steps` is a list of steps that pass data on: an automation (see [`crate::automations`]).

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::model::CollectionKind;
use crate::core::Core;
use crate::error::ApiError;
use crate::extract::JsonObject;
use crate::roles::Role;
use crate::services::access::{self, Access};
use crate::services::{self, Failure, mail, outbound};
use crate::validation::Errors;

/// The prefix of every dashboard job's id.
pub const ID_PREFIX: &str = "user:";
const MAX_JOBS: usize = 50;
const TYPES: &[&str] = &["cleanup", "http", "mail", "sql", crate::automations::KIND];
/// What the API shows instead of a saved header value.
pub const MASK: &str = "••••••••";
const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE"];
/// A run that takes longer is stopped and recorded as failed.
const RUN_LIMIT: Duration = Duration::from_secs(300);
const DEFAULT_MAX_ROWS: i64 = 10_000;
const MAX_RETRIES: i64 = 5;
const DEFAULT_RETRY_DELAY: i64 = 30;
const MAX_RETRY_WAIT: Duration = Duration::from_secs(300);

/// Who hears about a job's failures (and when it works again).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Notify {
    /// Up to 10 addresses, mailed through the mail settings.
    pub emails: Vec<String>,
    /// A public URL that gets a JSON `POST` (a secret, like a header value: shown masked).
    pub webhook: String,
    /// What the `POST` is signed with (see [`services::webhook`]): made when the webhook is
    /// saved, shown once. None for a webhook saved before 2.7, which is sent unsigned.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub secret: String,
    /// The secret that was replaced, which keeps signing until `previous_until`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub previous_secret: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub previous_until: String,
}

impl Notify {
    fn is_empty(&self) -> bool {
        self.emails.is_empty() && self.webhook.is_empty()
    }
}

/// What starts a job other than its schedule: a change of a record (see [`crate::events`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Trigger {
    /// `record`, or empty for a job that runs on its schedule.
    #[serde(rename = "type")]
    pub kind: String,
    /// The id of the collection whose changes start the job.
    pub collection: String,
    /// Which changes: `create`, `update`, `delete`.
    pub actions: Vec<String>,
    /// An expression over `trigger` (`trigger.record.status == "paid"`): the job only starts
    /// for a change it holds for. Empty: every change.
    pub condition: String,
}

impl Trigger {
    pub fn is_record(&self) -> bool {
        self.kind == "record"
    }

    fn is_schedule(&self) -> bool {
        !self.is_record()
    }
}

const TRIGGER_ACTIONS: &[&str] = &["create", "update", "delete"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct JobDef {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub expression: String,
    /// The type of job (`cleanup`).
    #[serde(rename = "type")]
    pub kind: String,
    pub config: Value,
    /// How many times a failed run is tried again (0 to 5).
    pub retries: i64,
    /// The wait before the first retry; each next one waits twice as long (at most 5 minutes).
    pub retry_delay_seconds: i64,
    pub notify: Notify,
    /// What starts it instead of the schedule (then `expression` is empty).
    #[serde(skip_serializing_if = "Trigger::is_schedule")]
    pub trigger: Trigger,
    pub created: String,
    pub updated: String,
    /// Counts the saves of the job: a change is made to the save it read, or refused.
    #[serde(skip_serializing_if = "is_zero")]
    pub revision: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn text<'a>(config: &'a Value, key: &str) -> &'a str {
    config.get(key).and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn number(config: &Value, key: &str) -> Option<i64> {
    config.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    })
}

/// The filter a cleanup run deletes by, with its parameters: the user's filter and/or "older
/// than N days" on `created` or `updated`.
fn cleanup_filter(
    config: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> (String, Map<String, Value>) {
    let mut parts = Vec::new();
    let mut params = Map::new();
    let filter = text(config, "filter").trim();
    if !filter.is_empty() {
        parts.push(format!("({filter})"));
    }
    if let Some(days) = number(config, "olderThanDays") {
        let field = match text(config, "field") {
            "updated" => "updated",
            _ => "created",
        };
        let cutoff = now - chrono::Duration::days(days);
        params.insert(
            "cutoff".into(),
            Value::String(crate::datetime::format(&cutoff)),
        );
        parts.push(format!("{field} < {{:cutoff}}"));
    }
    (parts.join(" && "), params)
}

/// Checks a job as the dashboard sends it; `others` are the other jobs (names are unique).
pub async fn validate(core: &Arc<Core>, def: &JobDef, others: &[JobDef]) -> Errors {
    let mut errors = Errors::new();
    let name = def.name.trim();
    if name.is_empty() || name.chars().count() > 60 {
        errors.invalid("name", "Must be 1 to 60 characters.");
    } else if others
        .iter()
        .any(|o| o.id != def.id && o.name.trim().eq_ignore_ascii_case(name))
    {
        errors.invalid("name", "Another job has this name.");
    }
    // a name ends up in the subject of notification emails: one plain line
    if name.chars().any(char::is_control) {
        errors.invalid(
            "name",
            "Must not contain line breaks or other control characters.",
        );
    }
    if def.trigger.is_record() {
        validate_trigger(core, def, &mut errors);
    } else if crate::cron::Schedule::parse(&def.expression).is_none() {
        errors.invalid(
            "expression",
            "Not a cron expression: minute hour day month weekday, e.g. 0 3 * * *.",
        );
    } else if crate::automations::does(def, &["mail", "email"])
        && min_gap_minutes(&def.expression, core.settings().timezone())
            .is_some_and(|gap| gap < MIN_MAIL_GAP_MINUTES)
    {
        errors.invalid(
            "expression",
            format!("What sends email can run at most every {MIN_MAIL_GAP_MINUTES} minutes."),
        );
    }
    if !(0..=MAX_RETRIES).contains(&def.retries) {
        errors.invalid("retries", "Between 0 and 5 retries.");
    }
    if def.retries > 0 && !(1..=300).contains(&def.retry_delay_seconds) {
        errors.invalid("retryDelaySeconds", "Between 1 and 300 seconds.");
    }
    validate_notify(core, &def.notify, &mut errors).await;
    if !TYPES.contains(&def.kind.as_str()) {
        errors.invalid("type", "Choose a type of job.");
        return errors;
    }
    if def.kind == "cleanup" {
        validate_cleanup(core, &def.config, &mut errors).await;
    } else if def.kind == "http" {
        validate_http(&def.config, &mut errors).await;
    } else if def.kind == "mail" {
        validate_mail(core, &def.config, &mut errors);
    } else if def.kind == "sql" {
        validate_sql(core, &def.config, &mut errors);
    } else if def.kind == crate::automations::KIND {
        crate::automations::validate(core, &def.config, &mut errors).await;
    }
    errors
}

/// Checks what starts a job when that is a record's change.
fn validate_trigger(core: &Arc<Core>, def: &JobDef, errors: &mut Errors) {
    let trigger = &def.trigger;
    if def.kind != crate::automations::KIND {
        errors.invalid(
            "trigger.type",
            "Only an automation of steps can be started by a record's change.",
        );
    }
    if !def.expression.is_empty() {
        errors.invalid(
            "expression",
            "A job has a schedule or is started by a record's change, not both.",
        );
    }
    match core.collection(&trigger.collection) {
        Ok(c) if c.system || c.name.starts_with('_') => errors.invalid(
            "trigger.collection",
            "System collections can't start an automation.",
        ),
        Ok(c) if c.kind == CollectionKind::View => {
            errors.invalid("trigger.collection", "A view has no changes of its own.")
        }
        Ok(_) => {}
        Err(_) => errors.invalid("trigger.collection", "Choose a collection."),
    }
    if trigger.actions.is_empty()
        || trigger
            .actions
            .iter()
            .any(|a| !TRIGGER_ACTIONS.contains(&a.as_str()))
    {
        errors.invalid(
            "trigger.actions",
            "Choose create, update or delete (one or more).",
        );
    }
    let condition = trigger.condition.trim();
    if condition.chars().count() > 500 {
        errors.invalid("trigger.condition", "At most 500 characters.");
    } else if !condition.is_empty()
        && let Err(message) = crate::templating::check_expression(condition)
    {
        errors.invalid("trigger.condition", message);
    }
}

/// An email job runs at most this often: a schedule typed wrongly mustn't mail people every
/// minute, and the mail settings' sender reputation is shared by everything that sends.
const MIN_MAIL_GAP_MINUTES: i64 = 5;

/// The shortest time between two of the next runs of a schedule, in minutes.
fn min_gap_minutes(expression: &str, tz: chrono_tz::Tz) -> Option<i64> {
    let schedule = crate::cron::Schedule::parse(expression)?;
    let mut after = chrono::Utc::now();
    let mut previous: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut shortest: Option<i64> = None;
    for _ in 0..24 {
        let next = schedule.next_after(&after, tz)?;
        if let Some(p) = previous {
            let gap = (next - p).num_minutes();
            shortest = Some(shortest.map_or(gap, |s| s.min(gap)));
        }
        previous = Some(next);
        after = next;
    }
    shortest
}

async fn validate_notify(core: &Arc<Core>, notify: &Notify, errors: &mut Errors) {
    if !notify.emails.is_empty() {
        if let Err(message) = mail::check_addresses(&notify.emails) {
            errors.invalid("notify.emails", message);
        } else if !mail::enabled(core) {
            errors.invalid("notify.emails", mail::DISABLED);
        }
    }
    if !notify.webhook.is_empty() {
        // (http as before; an https one is signed, see `make_secrets`)
        if let Err(message) = outbound::check(&notify.webhook).await {
            errors.invalid("notify.webhook", message);
        }
    }
}

pub(crate) fn validate_mail(core: &Arc<Core>, config: &Value, errors: &mut Errors) {
    if let Err(message) = mail::check_addresses(&mail::recipients(config.get("to"))) {
        errors.invalid("config.to", message);
    }
    let subject = text(config, "subject").trim();
    if subject.is_empty() || subject.chars().count() > 200 || !mail::plain_line(subject) {
        errors.invalid("config.subject", "1 to 200 characters, on one line.");
    }
    if text(config, "body").chars().count() > 20_000 {
        errors.invalid("config.body", "At most 20 000 characters.");
    }
    if !mail::enabled(core) {
        errors.invalid("config.to", mail::DISABLED);
    }
}

pub(crate) fn validate_sql(core: &Arc<Core>, config: &Value, errors: &mut Errors) {
    if let Err(message) = services::sql::check(core, text(config, "statement")) {
        errors.invalid("config.statement", message);
    }
}

/// The headers of an `http` job as (name, value) pairs.
fn headers_of(config: &Value) -> Vec<(String, String)> {
    config
        .get("headers")
        .and_then(Value::as_object)
        .map(|h| {
            h.iter()
                .map(|(k, v)| {
                    (
                        k.trim().to_string(),
                        v.as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a header's name says it carries a credential (`Authorization`, `Cookie`,
/// `X-Api-Key`, `X-Auth-Token`, ...).
fn credential_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "auth",
        "cookie",
        "token",
        "api-key",
        "apikey",
        "access-key",
        "secret",
        "password",
        "passwd",
        "session",
        "signature",
        "credential",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

pub(crate) async fn validate_http(config: &Value, errors: &mut Errors) {
    match outbound::check(text(config, "url").trim()).await {
        Ok(()) => {}
        Err(message) => errors.invalid("config.url", &message),
    }
    let method = match text(config, "method") {
        "" => "GET",
        m => m,
    };
    if !METHODS.contains(&method) {
        errors.invalid("config.method", "Use GET, POST, PUT, PATCH or DELETE.");
    }
    if let Some(h) = config.get("headers")
        && !h.is_object()
    {
        errors.invalid("config.headers", "Headers are name and value pairs.");
    }
    let headers = headers_of(config);
    if headers.len() > 20 {
        errors.invalid("config.headers", "At most 20 headers.");
    }
    for (name, value) in &headers {
        let lower = name.to_ascii_lowercase();
        if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
            || reqwest::header::HeaderValue::from_str(value).is_err()
            || value.len() > 2000
        {
            errors.invalid("config.headers", format!("{name:?} is not a valid header."));
        } else if ["host", "content-length", "transfer-encoding", "connection"]
            .contains(&lower.as_str())
        {
            errors.invalid("config.headers", format!("{name} is set by the server."));
        }
    }
    // a credential is never sent in the clear: on a plain http address the first hop carries
    // it unencrypted (the scheme as the request will see it, so `http:host` counts too)
    if reqwest::Url::parse(text(config, "url").trim()).is_ok_and(|u| u.scheme() != "https")
        && let Some((name, _)) = headers.iter().find(|(name, _)| credential_header(name))
    {
        errors.invalid(
            "config.headers",
            format!("{name} looks like a credential: it is only sent to an https:// address."),
        );
    }
    if text(config, "body").len() > 20_000 {
        errors.invalid("config.body", "At most 20 000 characters.");
    }
    if let Some(t) = number(config, "timeoutSeconds")
        && !(1..=60).contains(&t)
    {
        errors.invalid("config.timeoutSeconds", "Between 1 and 60 seconds.");
    }
    if let Some(s) = number(config, "expectStatus")
        && !(100..=599).contains(&s)
    {
        errors.invalid("config.expectStatus", "A status code such as 200.");
    }
}

pub(crate) async fn validate_cleanup(core: &Arc<Core>, config: &Value, errors: &mut Errors) {
    let name = text(config, "collection");
    let Ok(collection) = core.collection(name) else {
        errors.invalid("config.collection", "Choose a collection.");
        return;
    };
    if collection.system || collection.name.starts_with('_') {
        errors.invalid(
            "config.collection",
            "System collections can't be cleaned up.",
        );
        return;
    }
    if collection.kind == CollectionKind::View {
        errors.invalid("config.collection", "A view is read-only.");
        return;
    }
    let has_age = config.get("olderThanDays").is_some_and(|v| !v.is_null());
    let field = match text(config, "field") {
        "" => "created",
        f => f,
    };
    // the age is read from a date field the collection must have (created and updated are
    // fields to add, as in PocketBase 0.23 and later)
    if !["created", "updated"].contains(&field) {
        errors.invalid("config.field", "Use created or updated.");
    } else if has_age && !collection.fields.iter().any(|f| f.name == field) {
        errors.invalid(
            "config.field",
            format!("The collection has no \"{field}\" field to read the age from."),
        );
    }
    if config.get("olderThanDays").is_some_and(|v| !v.is_null())
        && !matches!(number(config, "olderThanDays"), Some(1..=36_500))
    {
        errors.invalid("config.olderThanDays", "Must be between 1 and 36500 days.");
    }
    if text(config, "filter").chars().count() > 2000 {
        errors.invalid("config.filter", "At most 2000 characters.");
    }
    if config.get("maxRows").is_some_and(|v| !v.is_null())
        && !matches!(number(config, "maxRows"), Some(1..=100_000))
    {
        errors.invalid("config.maxRows", "Must be between 1 and 100000.");
    }
    if text(config, "filter").trim().is_empty() && !has_age {
        errors.invalid(
            "config.filter",
            "Give a filter or an age, so a run can't delete every record.",
        );
    }
    if !errors.is_empty() {
        return;
    }
    // the filter must compile against the collection
    let (filter, params) = cleanup_filter(config, chrono::Utc::now());
    if let Err(err) = core.count_records(name, &filter, &params).await {
        errors.invalid("config.filter", err.message);
    }
}

fn failure(err: crate::error::ApiError) -> String {
    err.details.as_deref().unwrap_or(&err.message).to_string()
}

/// One attempt at a job's work.
async fn attempt(core: &Arc<Core>, def: &JobDef) -> Result<Value, Failure> {
    match def.kind.as_str() {
        "cleanup" => cleanup(core, &def.config).await.map_err(Failure::transient),
        "http" => call_url(&def.config).await,
        "mail" => send_mail(core, &def.config).await,
        "sql" => run_sql(core, &def.config).await,
        other => Err(Failure::permanent(format!("Unknown type of job: {other}."))),
    }
}

/// Runs a job's work once and returns what to record about it.
pub async fn execute(core: &Arc<Core>, def: &JobDef) -> Result<Value, String> {
    attempt(core, def).await.map_err(|f| f.message)
}

/// The wait before retry number `n` (1 is the first): the job's delay, doubled each time.
fn backoff(delay_seconds: i64, n: u32) -> Duration {
    let first = Duration::from_secs(delay_seconds.max(1) as u64);
    first
        .saturating_mul(1u32 << (n - 1).min(16))
        .min(MAX_RETRY_WAIT)
}

async fn send_mail(core: &Arc<Core>, config: &Value) -> Result<Value, Failure> {
    let sent = mail::send_text(
        core,
        &mail::recipients(config.get("to")),
        text(config, "subject").trim(),
        text(config, "body"),
    )
    .await?;
    Ok(json!({ "sent": sent }))
}

async fn run_sql(core: &Arc<Core>, config: &Value) -> Result<Value, Failure> {
    // (a scheduled job: an owner set it up, the server runs it)
    let outcome = services::sql::run(core, Access::System, text(config, "statement"), 100).await?;
    // what it did, not what it read: rows may hold anything
    Ok(json!({
        "affectedRows": outcome.affected_rows,
        "rows": outcome.rows,
        "readOnly": outcome.read_only,
    }))
}

async fn call_url(config: &Value) -> Result<Value, Failure> {
    let method = match text(config, "method") {
        "" => "GET",
        m => m,
    };
    let timeout =
        Duration::from_secs(number(config, "timeoutSeconds").unwrap_or(30).clamp(1, 60) as u64);
    let reply = outbound::send(outbound::Request {
        method,
        url: text(config, "url").trim(),
        headers: &headers_of(config),
        body: Some(text(config, "body")).filter(|b| !b.is_empty()),
        timeout,
    })
    .await?;
    let ok = match number(config, "expectStatus") {
        Some(want) => i64::from(reply.status) == want,
        None => (200..300).contains(&reply.status),
    };
    if !ok {
        return Err(Failure::transient(format!(
            "The server answered {}.",
            reply.status
        )));
    }
    // what happened, not what was answered: a response can hold anything the called service
    // returns, and the history is readable by more people than can see the job's settings
    Ok(http_result(&reply))
}

/// What the history keeps of a call: the status and the size of the answer, never its content.
fn http_result(reply: &outbound::Reply) -> Value {
    json!({ "status": reply.status, "bytes": reply.bytes })
}

pub(crate) async fn cleanup(core: &Arc<Core>, config: &Value) -> Result<Value, String> {
    let collection = text(config, "collection");
    let (filter, params) = cleanup_filter(config, chrono::Utc::now());
    let max = number(config, "maxRows").unwrap_or(DEFAULT_MAX_ROWS).max(1);
    let mut deleted = 0i64;
    while deleted < max {
        let batch = (max - deleted).min(200);
        let records = core
            .find_records_by_filter(collection, &filter, "", batch, 0, &params)
            .await
            .map_err(failure)?;
        if records.is_empty() {
            break;
        }
        let before = deleted;
        for record in records {
            let Some(id) = record.get("id").and_then(Value::as_str) else {
                continue;
            };
            core.delete_record(collection, id).await.map_err(failure)?;
            deleted += 1;
        }
        if deleted == before {
            break;
        }
    }
    Ok(json!({ "collection": collection, "deleted": deleted, "limit": max }))
}

/// A scheduled run that waited this long in the queue (the workers were busy, or no instance
/// was up) is dropped: the schedule has moved on, and running the minutes that were missed one
/// after the other helps nobody.
const STALE_AFTER_MINUTES: i64 = 10;

pub(crate) fn stale(scheduled_for: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::NaiveDateTime::parse_from_str(scheduled_for, "%Y-%m-%dT%H:%M")
        .is_ok_and(|at| (now.naive_utc() - at).num_minutes() >= STALE_AFTER_MINUTES)
}

/// One attempt of a queued run, recorded in the jobs' history.
///
/// A run is one row of the history however many attempts it takes: the first attempt starts
/// it, a failed attempt that can be retried leaves it running and hands the wait to the queue
/// (so the retry survives a restart and may happen on another instance), and the last attempt
/// closes it and tells the job's people.
async fn run_queued(core: Arc<Core>, job: crate::queue::Job) -> Result<(), Failure> {
    let manual = job.payload["trigger"] == "manual";
    // started by a record's change (see `events`): each change has a run of its own
    let by_record = job.payload["trigger"] == "record";
    let trigger = match (manual, by_record) {
        (true, _) => "manual",
        (_, true) => "record",
        _ => "schedule",
    };
    // (a history that can't be read is not a history that isn't there: tried again later)
    let resumed = crate::jobs::resume(&core, job.id)
        .await
        .map_err(|e| Failure::transient(format!("{e:#}")))?;
    let settings = core.settings();
    let def = settings.cron_jobs.iter().find(|d| d.id == job.reference);
    // deleted, switched off or paused since it was queued: not run on its schedule
    let def = match def {
        Some(def)
            if manual
                || (def.enabled
                    && !settings.schedule.pause_jobs
                    && def.trigger.is_record() == by_record) =>
        {
            def.clone()
        }
        _ => {
            if let Some(record) = resumed {
                let why = "The job was removed or switched off before it could be tried again.";
                record.finish(Err(why.to_string())).await;
            }
            return Ok(());
        }
    };
    let record = match resumed {
        Some(record) => record,
        None => {
            let scheduled_for = job.payload["minute"].as_str().unwrap_or_default();
            if !manual && !by_record && stale(scheduled_for, chrono::Utc::now()) {
                tracing::warn!(job = %def.id, scheduled_for, "a cron job's run waited too long: dropped");
                return Ok(());
            }
            // (a run whose instance stopped doesn't count as going)
            let _ = crate::jobs::close_orphans(&core, crate::jobs::CRON, Some(&def.id)).await;
            let started = match by_record {
                true => {
                    crate::jobs::start_once(&core, crate::jobs::CRON, &def.id, trigger, job.id)
                        .await
                }
                false => {
                    crate::jobs::start_exclusive(&core, crate::jobs::CRON, &def.id, trigger, job.id)
                        .await
                }
            }
            .map_err(|e| Failure::transient(format!("{e:#}")))?;
            match started {
                Some(record) => record,
                None => {
                    tracing::warn!(job = %def.id, "a cron job is still running, or this run was already recorded: not started");
                    return Ok(());
                }
            }
        }
    };
    let tries = job.attempt.max(1) as u32;
    let work = async {
        // (a job changed while a retry waited is not run as what it has become)
        let kept = record
            .kept()
            .await
            .map_err(|e| Failure::transient(format!("{e:#}")))?;
        let kept = kept.unwrap_or_default();
        crate::automations::unchanged(&def, &kept)?;
        // (a job of one type keeps its version too, so a retry doesn't run what it has become)
        if def.kind != crate::automations::KIND && kept.get("of").is_none() {
            record
                .keep(&json!({ "of": def.updated }))
                .await
                .map_err(|e| Failure::transient(format!("{e:#}")))?;
        }
        let started_by = match by_record {
            true => job.payload["event"].clone(),
            false => json!({ "type": trigger }),
        };
        match def.kind == crate::automations::KIND {
            true => crate::automations::run(&core, &def, &record, &started_by).await,
            false => attempt(&core, &def).await,
        }
    };
    // what the run writes carries the chain of automations it came through, so the changes
    // it makes can't start it again
    let chain = crate::origin::extended(job.payload["origin"].as_str(), &def.id);
    let work = crate::origin::scope(chain, work);
    let result = match tokio::time::timeout(RUN_LIMIT, work).await {
        Ok(result) => result,
        Err(_) => Err(Failure::transient(format!(
            "Stopped after {} minutes.",
            RUN_LIMIT.as_secs() / 60
        ))),
    };
    let result = match result {
        Ok(mut meta) => {
            if tries > 1 {
                meta["attempts"] = tries.into();
            }
            Ok(meta)
        }
        Err(fail) if fail.retry && job.attempt < job.max_attempts => {
            let delay = match def.retry_delay_seconds {
                0 => DEFAULT_RETRY_DELAY,
                d => d,
            };
            record
                .note(&format!(
                    "Attempt {tries} failed: {} It will be tried again.",
                    fail.message
                ))
                .await;
            return Err(fail.after(backoff(delay, tries)));
        }
        Err(fail) if tries > 1 => Err(format!("{} (after {tries} attempts)", fail.message)),
        Err(fail) => Err(fail.message),
    };
    if let Err(detail) = &result {
        tracing::error!(job = %def.id, error = %detail, "a cron job failed");
    }
    let error = result.as_ref().err().cloned().unwrap_or_default();
    // how the run before this one ended, to tell the first failure of a streak from the rest
    let event = match manual || def.notify.is_empty() {
        true => None,
        false => {
            let before = last_finished(&core, &def.id, record.id()).await;
            notice(before.as_deref(), result.is_ok())
        }
    };
    record.finish(result).await;
    if let Some(event) = event {
        queue_notices(&core, &def, job.id, event, &error, tries).await;
    }
    match error.is_empty() {
        true => Ok(()),
        false => Err(Failure::permanent(error)),
    }
}

/// What the job's finished run before `this` one came to: `ok`, `error` or nothing yet.
async fn last_finished(core: &Core, id: &str, this: Option<i64>) -> Option<String> {
    let found = async {
        let client = core
            .db()
            .get()
            .await
            .map_err(crate::db::describe_pool_error)?;
        let row = client
            .query_opt(
                "SELECT status FROM _slonbase.job_runs
                 WHERE kind = $1 AND job = $2 AND status IN ('ok', 'error')
                   AND ($3::int8 IS NULL OR id <> $3::int8)
                 ORDER BY started DESC, id DESC LIMIT 1",
                &[&crate::jobs::CRON, &id, &this],
            )
            .await?;
        anyhow::Ok(row.map(|row| row.get::<_, String>(0)))
    };
    match found.await {
        Ok(status) => status,
        Err(err) => {
            tracing::warn!(job = %id, error = %format!("{err:#}"), "failed to read a cron job's last run");
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Notice {
    Failed,
    Recovered,
}

/// When to tell: the first failure after a success (or the first run ever), and the first
/// success after a failure; a job that keeps failing doesn't send a message a minute.
fn notice(before: Option<&str>, ok: bool) -> Option<Notice> {
    match (before, ok) {
        (Some("error"), true) => Some(Notice::Recovered),
        (Some("error"), false) => None,
        (_, false) => Some(Notice::Failed),
        (_, true) => None,
    }
}

/// The subject and the text of the email.
fn notice_text(def: &JobDef, event: Notice, error: &str, tries: u32, at: &str) -> (String, String) {
    let (subject, line) = match event {
        Notice::Failed => (
            format!("Cron job failed: {}", def.name),
            format!("The job \"{}\" failed.", def.name),
        ),
        Notice::Recovered => (
            format!("Cron job recovered: {}", def.name),
            format!(
                "The job \"{}\" ran successfully again after failing.",
                def.name
            ),
        ),
    };
    let mut body = format!("{line}\nWhen: {at}\n");
    if event == Notice::Failed {
        body.push_str(&format!("Tries: {tries}\nError: {error}\n"));
    }
    (subject, body)
}

/// The JSON the webhook gets.
fn notice_json(def: &JobDef, event: Notice, error: &str, tries: u32, at: &str) -> Value {
    json!({
        "event": match event { Notice::Failed => "cron.failed", Notice::Recovered => "cron.recovered" },
        "job": { "id": def.id, "name": def.name },
        "error": if event == Notice::Failed { error } else { "" },
        "attempts": tries,
        "at": at,
    })
}

impl Notice {
    fn name(self) -> &'static str {
        match self {
            Notice::Failed => "failed",
            Notice::Recovered => "recovered",
        }
    }
}

/// The queue's kind for one notice to one address.
pub const NOTICE_KIND: &str = "cron.notice";
/// How many times a notice is tried.
const NOTICE_ATTEMPTS: i32 = 3;

/// Queues a notice for each of the job's people: each is delivered on its own (one that fails
/// is tried again without the others being sent twice) and never changes how the run ended.
async fn queue_notices(
    core: &Arc<Core>,
    def: &JobDef,
    run: i64,
    event: Notice,
    error: &str,
    tries: u32,
) {
    let at = crate::datetime::format(&chrono::Utc::now());
    let mut targets: Vec<Value> = Vec::new();
    if !def.notify.emails.is_empty() {
        if mail::enabled(core) {
            targets.extend(def.notify.emails.iter().map(|a| json!({ "email": a })));
        } else {
            tracing::warn!(job = %def.id, "email is off: a cron job's notice was not sent");
        }
    }
    if !def.notify.webhook.is_empty() {
        // (the address stays in the job's settings: it may carry a token)
        targets.push(json!({ "webhook": true }));
    }
    for (n, target) in targets.into_iter().enumerate() {
        let dedupe = format!("notice:{run}:{n}");
        // (the same notice is never queued twice, so a try that did reach the database and was
        // not told so is safe to repeat)
        let queued = with_retries(NOTICE_QUEUE_WAITS, || {
            crate::queue::enqueue(
                core,
                crate::queue::NewJob {
                    kind: NOTICE_KIND,
                    reference: &def.id,
                    payload: json!({
                        "event": event.name(), "error": error, "tries": tries, "at": at,
                        "target": target,
                    }),
                    dedupe: Some(&dedupe),
                    max_attempts: NOTICE_ATTEMPTS,
                },
            )
        })
        .await;
        if let Err(err) = queued {
            tracing::error!(job = %def.id, error = %format!("{err:#}"), "failed to queue a cron job's notice, after trying again");
        }
    }
}

/// The waits before each new try of queueing a notice (the database may refuse writes for a
/// moment).
const NOTICE_QUEUE_WAITS: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];

/// Runs `attempt`, and again after each of `waits` while it fails; the last error when it still
/// fails after them.
async fn with_retries<T, F, Fut>(waits: &[Duration], mut attempt: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let mut waits = waits.iter();
    loop {
        match attempt().await {
            Ok(done) => return Ok(done),
            Err(err) => match waits.next() {
                Some(wait) => tokio::time::sleep(*wait).await,
                None => return Err(err),
            },
        }
    }
}

/// Delivers one queued notice.
async fn deliver_notice(core: Arc<Core>, job: crate::queue::Job) -> Result<(), Failure> {
    let settings = core.settings();
    // (a job deleted meanwhile has nobody to tell)
    let Some(def) = settings.cron_jobs.iter().find(|d| d.id == job.reference) else {
        return Ok(());
    };
    let event = match job.payload["event"].as_str() {
        Some("recovered") => Notice::Recovered,
        _ => Notice::Failed,
    };
    let error = job.payload["error"].as_str().unwrap_or_default();
    let tries = job.payload["tries"].as_u64().unwrap_or(1) as u32;
    let at = job.payload["at"].as_str().unwrap_or_default();
    let target = &job.payload["target"];
    let sent = if let Some(address) = target["email"].as_str() {
        // (still one of the job's addresses)
        if !def.notify.emails.iter().any(|a| a == address) {
            return Ok(());
        }
        let (subject, body) = notice_text(def, event, error, tries, at);
        mail::send_text_to(&core, address, &subject, &body).await
    } else if def.notify.webhook.is_empty() {
        return Ok(());
    } else {
        let body = notice_json(def, event, error, tries, at).to_string();
        let notify = &def.notify;
        let reply = match services::webhook::valid_secret(&notify.secret) {
            // signed; the queued job is the delivery, so its retries carry the same id
            true => {
                let mut secrets = vec![notify.secret.as_str()];
                let now = crate::datetime::format(&chrono::Utc::now());
                if notify.previous_until > now {
                    secrets.push(&notify.previous_secret);
                }
                services::webhook::deliver(
                    &notify.webhook,
                    &secrets,
                    &format!("msg_notice_{}", job.id),
                    &body,
                    Duration::from_secs(10),
                )
                .await
            }
            // a webhook saved before 2.7 has no secret: sent as it was then
            false => {
                outbound::send(outbound::Request {
                    method: "POST",
                    url: &notify.webhook,
                    headers: &[("content-type".to_string(), "application/json".to_string())],
                    body: Some(&body),
                    timeout: Duration::from_secs(10),
                })
                .await
            }
        };
        match reply {
            Ok(reply) if !(200..300).contains(&reply.status) => Err(Failure::transient(format!(
                "The server answered {}.",
                reply.status
            ))),
            Ok(_) => Ok(()),
            Err(fail) => Err(fail),
        }
    };
    if let Err(fail) = &sent {
        tracing::warn!(job = %def.id, error = %fail, "a cron job's notice could not be delivered");
    }
    sent
}

/// Runs the dashboard jobs due this minute; one instance runs each (claimed like hook jobs).
pub(crate) async fn run_scheduled(
    core: &Arc<Core>,
    now: chrono::DateTime<chrono::Utc>,
    minute: &str,
    tz: chrono_tz::Tz,
) {
    let settings = core.settings();
    // paused: nothing is claimed either, so resuming within the minute still runs what is due
    if settings.schedule.pause_jobs {
        return;
    }
    for def in settings.cron_jobs.iter().filter(|d| d.enabled) {
        let due =
            crate::cron::Schedule::parse(&def.expression).is_some_and(|s| s.matches(&now, tz));
        if !due {
            continue;
        }
        // queued once for this minute, whichever instance notices first; a worker runs it
        let dedupe = format!("cron:{}:{minute}", def.id);
        if let Err(err) = enqueue(core, def, "schedule", minute, Some(&dedupe)).await {
            tracing::warn!(job = %def.id, error = %format!("{err:#}"), "failed to schedule a cron job");
        }
    }
}

/// The queue's kind for a run of a dashboard job.
pub const QUEUE_KIND: &str = "cron.user";

/// Queues a run of a job (`trigger`: `schedule` or `manual`), to be tried as many times as
/// the job says.
#[doc(hidden)]
pub async fn enqueue(
    core: &Core,
    def: &JobDef,
    trigger: &str,
    minute: &str,
    dedupe: Option<&str>,
) -> anyhow::Result<bool> {
    crate::queue::enqueue(
        core,
        crate::queue::NewJob {
            kind: QUEUE_KIND,
            reference: &def.id,
            payload: json!({ "trigger": trigger, "minute": minute }),
            dedupe,
            max_attempts: attempts(def),
        },
    )
    .await
}

/// How many times a run of the job is tried.
pub(crate) fn attempts(def: &JobDef) -> i32 {
    1 + def.retries.clamp(0, MAX_RETRIES) as i32
}

/// Tells the queue what runs a dashboard job and what delivers its notices. A run uses the job
/// as it is defined when the worker picks it up.
pub(crate) fn register(handlers: &mut crate::queue::Handlers) {
    handlers.register(QUEUE_KIND, run_queued);
    handlers.register(NOTICE_KIND, deliver_notice);
}

/// How the jobs list shows a dashboard job (the fields of a hook job, and its settings).
///
/// What a job does is shown by role: everyone who can open the page sees that a job exists, when
/// it runs and how it went; its settings (a query, an email's text and addresses, a filter, a
/// URL) only to those who can change it (admins and owners), and an SQL statement only to owners.
pub(crate) fn listed(
    def: &JobDef,
    tz: chrono_tz::Tz,
    now: chrono::DateTime<chrono::Utc>,
    last: Option<Value>,
    role: Role,
) -> Value {
    let sees_settings =
        role >= Role::Admin && (!crate::automations::does(def, &["sql"]) || role >= Role::Owner);
    let (config, emails, webhook) = if sees_settings {
        (
            masked(def),
            def.notify.emails.clone(),
            !def.notify.webhook.is_empty(),
        )
    } else {
        (json!({}), Vec::new(), false)
    };
    let next = crate::cron::Schedule::parse(&def.expression)
        .filter(|_| def.enabled)
        .and_then(|s| s.next_after(&now, tz))
        .map(|t| crate::datetime::format(&t));
    json!({
        "id": def.id,
        "name": def.name,
        "enabled": def.enabled,
        "expression": def.expression,
        "description": match def.trigger.is_record() {
            true => Some("When a record changes".to_string()),
            false => crate::cron::Schedule::describe(&def.expression),
        },
        "trigger": match (def.trigger.is_record(), sees_settings) {
            (true, true) => json!(def.trigger),
            (true, false) => json!({ "type": "record" }),
            (false, _) => json!({ "type": "schedule" }),
        },
        "timezone": tz.name(),
        "next": next,
        "kind": "user",
        "type": def.kind,
        "config": config,
        "notify": {
            "emails": emails,
            "webhook": if webhook { MASK } else { "" },
        },
        "retries": def.retries,
        "retryDelaySeconds": if def.retries > 0 { def.retry_delay_seconds.max(1) } else { DEFAULT_RETRY_DELAY },
        "lastRun": last,
    })
}

/// The config as the API shows it: header values hidden.
fn masked(def: &JobDef) -> Value {
    masked_config(&def.kind, &def.config)
}

/// [`masked`] for the settings of one type (a job's, or a step's).
pub(crate) fn masked_config(kind: &str, config: &Value) -> Value {
    if kind == crate::automations::KIND {
        return crate::automations::masked(config);
    }
    let mut config = config.clone();
    if kind == "http"
        && let Some(h) = config.get_mut("headers").and_then(Value::as_object_mut)
    {
        for v in h.values_mut() {
            *v = json!(MASK);
        }
    }
    config
}

/// A header (or the webhook) sent back as the mask keeps its saved value. A saved header never
/// travels to another address: when the URL changes, the values have to be typed again.
fn unmask(def: &mut JobDef, saved: &JobDef) -> Result<(), String> {
    if def.notify.webhook == MASK {
        def.notify.webhook = saved.notify.webhook.clone();
    }
    if def.kind == crate::automations::KIND {
        return crate::automations::unmask(&mut def.config, saved);
    }
    unmask_config(&def.kind, &mut def.config, &saved.kind, &saved.config)
}

/// [`unmask`] for the settings of one type (a job's, or a step's): `was_kind` and `was` are
/// what was saved in its place.
pub(crate) fn unmask_config(
    kind: &str,
    config: &mut Value,
    was_kind: &str,
    was: &Value,
) -> Result<(), String> {
    if kind != "http" {
        return Ok(());
    }
    let saved = match was_kind == "http" {
        true => headers_of(was),
        false => Vec::new(),
    };
    let mut kept = false;
    let mut missing = false;
    if let Some(h) = config.get_mut("headers").and_then(Value::as_object_mut) {
        for (name, value) in h.iter_mut() {
            if value.as_str() == Some(MASK) {
                kept = true;
                match saved.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
                    Some((_, v)) => *value = json!(v),
                    None => missing = true,
                }
            }
        }
    }
    // a hidden value is the saved one or nothing: never saved empty in its place
    if missing {
        return Err(
            "A header was sent hidden but there is no saved value for it: type its value.".into(),
        );
    }
    if kept && was_kind == "http" && text(config, "url").trim() != text(was, "url") {
        return Err("The URL changed: type the header values again, saved ones only go to the address they were saved with.".into());
    }
    Ok(())
}

fn read(body: &Map<String, Value>, base: JobDef) -> JobDef {
    let mut def = base;
    if let Some(v) = body.get("name").and_then(Value::as_str) {
        def.name = v.trim().to_string();
    }
    if let Some(v) = body.get("expression").and_then(Value::as_str) {
        def.expression = v.trim().to_string();
    }
    if let Some(v) = body.get("type").and_then(Value::as_str) {
        def.kind = v.to_string();
    }
    if let Some(v) = body.get("enabled").and_then(Value::as_bool) {
        def.enabled = v;
    }
    if let Some(v) = body.get("config").filter(|v| v.is_object()) {
        def.config = v.clone();
    }
    if let Some(v) = body.get("retries").and_then(whole) {
        def.retries = v;
    }
    if let Some(v) = body.get("retryDelaySeconds").and_then(whole) {
        def.retry_delay_seconds = v;
    }
    if let Some(t) = body.get("trigger") {
        let mut actions: Vec<String> = t
            .get("actions")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        actions.sort();
        actions.dedup();
        def.trigger = match text(t, "type") {
            "record" => Trigger {
                kind: "record".into(),
                collection: text(t, "collection").trim().to_string(),
                actions,
                condition: text(t, "condition").trim().to_string(),
            },
            _ => Trigger::default(),
        };
        if def.trigger.is_record() && body.get("expression").is_none() {
            def.expression.clear();
        }
    }
    if let Some(n) = body.get("notify").and_then(Value::as_object) {
        def.notify = Notify {
            emails: mail::recipients(n.get("emails")),
            webhook: n
                .get("webhook")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string(),
            // (the signing secret is the server's: never read from a request)
            ..def.notify
        };
    }
    def
}

/// Makes the signing secrets a job needs when it is saved (see
/// [`crate::automations::make_secrets`] for its steps): one for a notice webhook that has none
/// or whose address changed, and a new one when the request asks to `rotateSecret`, whose old
/// one keeps signing for a day. Returns what was made, to be shown this once.
fn make_secrets(def: &mut JobDef, saved: Option<&JobDef>, body: &Map<String, Value>) -> Value {
    let mut made = Map::new();
    if def.kind == crate::automations::KIND {
        let steps: Map<String, Value> = crate::automations::make_secrets(&mut def.config)
            .into_iter()
            .map(|(name, secret)| (name, json!(secret)))
            .collect();
        if !steps.is_empty() {
            made.insert("steps".into(), Value::Object(steps));
        }
    }
    let notify = &mut def.notify;
    let same_address = saved.is_some_and(|s| s.notify.webhook == notify.webhook);
    let rotate = body
        .get("notify")
        .and_then(|n| n.get("rotateSecret"))
        .is_some_and(|r| r == true);
    // (a secret only for an https address: an http one is sent unsigned, as it always was,
    // since a signature there would only prove what anyone on the way can read)
    let https = reqwest::Url::parse(&notify.webhook).is_ok_and(|u| u.scheme() == "https");
    if notify.webhook.is_empty() || !https {
        notify.secret.clear();
        notify.previous_secret.clear();
        notify.previous_until.clear();
    } else if same_address && rotate && services::webhook::valid_secret(&notify.secret) {
        let until = chrono::Utc::now() + chrono::Duration::hours(services::webhook::ROTATION_HOURS);
        notify.previous_secret =
            std::mem::replace(&mut notify.secret, services::webhook::new_secret());
        notify.previous_until = crate::datetime::format(&until);
        made.insert("notify".into(), json!(notify.secret));
    } else if !same_address || !services::webhook::valid_secret(&notify.secret) {
        notify.secret = services::webhook::new_secret();
        notify.previous_secret.clear();
        notify.previous_until.clear();
        made.insert("notify".into(), json!(notify.secret));
    }
    Value::Object(made)
}

/// A saved job as the API answers, with the secrets that were made for it (this once).
fn saved_answer(core: &Core, def: &JobDef, role: Role, secrets: Value) -> Json<Value> {
    let mut answer = listed(
        def,
        core.settings().timezone(),
        chrono::Utc::now(),
        None,
        role,
    );
    if secrets.as_object().is_some_and(|s| !s.is_empty()) {
        answer["secrets"] = secrets;
    }
    Json(answer)
}

/// A whole number sent as a number or as text.
fn whole(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Jobs of type `sql` can read and change anything the console can: owners only.
fn owner_only(core: &Core, auth: &RequestAuth) -> Result<(), ApiError> {
    access::require(
        core,
        auth,
        Role::Owner,
        "Only owners can make or change SQL jobs.",
    )
    .map(|_| ())
}

fn invalid(errors: &Errors) -> ApiError {
    ApiError::invalid_data(
        "An error occurred while validating the submitted data.",
        errors,
    )
}

/// `POST /api/crons`: makes a job.
pub async fn create(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let role = access::role(&core, &auth)?;
    let snapshot = core.settings();
    let now = crate::datetime::format(&chrono::Utc::now());
    let mut def = read(
        &body,
        JobDef {
            id: format!("{ID_PREFIX}{}", crate::ids::random_id(10)),
            enabled: true,
            config: json!({}),
            created: now.clone(),
            updated: now,
            ..Default::default()
        },
    );
    if crate::automations::does(&def, &["sql"]) {
        owner_only(&core, &auth)?;
    }
    // a copy keeps the secrets of the job it was made from (the form only has them masked)
    let kept = match body.get("copyOf").and_then(Value::as_str) {
        Some(from) => match snapshot.cron_jobs.iter().find(|j| j.id == from) {
            Some(source) => {
                // what a job of SQL hides from the others (its steps' secrets, its webhook) is
                // not copied to a job of another kind by them
                if crate::automations::does(source, &["sql"]) {
                    owner_only(&core, &auth)?;
                }
                unmask(&mut def, source)
            }
            None => return Err(ApiError::not_found()),
        },
        None => Ok(()),
    };
    let mut errors = validate(&core, &def, &snapshot.cron_jobs).await;
    if let Err(message) = kept {
        errors.invalid("config.headers", message);
    }
    if !errors.is_empty() {
        return Err(invalid(&errors));
    }
    let secrets = make_secrets(&mut def, None, &body);
    def.config = normalized(&def);
    stored_trigger(&core, &mut def);
    // added to the jobs as stored: the limits are checked again there, so jobs made at the same
    // time all stay, and no more than the limit can be made
    let added = def.clone();
    crate::settings::modify(&core, move |current| {
        let mut settings = current.clone();
        let mut errors = Errors::new();
        if settings.cron_jobs.len() >= MAX_JOBS {
            errors.invalid("name", "An installation has at most 50 jobs made here.");
        } else if settings
            .cron_jobs
            .iter()
            .any(|o| o.name.trim().eq_ignore_ascii_case(added.name.trim()))
        {
            errors.invalid("name", "Another job has this name.");
        }
        if !errors.is_empty() {
            return Err(invalid(&errors));
        }
        settings.cron_jobs.push(added);
        Ok(settings)
    })
    .await?;
    Ok(saved_answer(&core, &def, role, secrets))
}

/// The trigger as stored: the collection by its id (a name can change), and nothing of a
/// trigger for a job on a schedule.
fn stored_trigger(core: &Core, def: &mut JobDef) {
    match def.trigger.is_record() {
        true => {
            if let Ok(collection) = core.collection(&def.trigger.collection) {
                def.trigger.collection = collection.id.clone();
            }
        }
        false => def.trigger = Trigger::default(),
    }
}

/// The config as stored: only the keys the type uses, with defaults filled in.
fn normalized(def: &JobDef) -> Value {
    normalized_config(&def.kind, &def.config)
}

/// [`normalized`] for the settings of one type (a job's, or a step's).
pub(crate) fn normalized_config(kind: &str, c: &Value) -> Value {
    match kind {
        crate::automations::KIND => crate::automations::normalized(c),
        "cleanup" => {
            let mut out = json!({
                "collection": text(c, "collection"),
                "field": match text(c, "field") { "" => "created", f => f },
                "filter": text(c, "filter").trim(),
                "maxRows": number(c, "maxRows").unwrap_or(DEFAULT_MAX_ROWS),
            });
            if let Some(days) = number(c, "olderThanDays") {
                out["olderThanDays"] = days.into();
            }
            out
        }
        "http" => {
            let mut out = json!({
                "url": text(c, "url").trim(),
                "method": match text(c, "method") { "" => "GET", m => m },
                "headers": headers_of(c).into_iter().map(|(k, v)| (k, json!(v))).collect::<Map<_, _>>(),
                "body": text(c, "body"),
                "timeoutSeconds": number(c, "timeoutSeconds").unwrap_or(30),
            });
            if let Some(s) = number(c, "expectStatus") {
                out["expectStatus"] = s.into();
            }
            out
        }
        "mail" => json!({
            "to": mail::recipients(c.get("to")),
            "subject": text(c, "subject").trim(),
            "body": text(c, "body"),
        }),
        "sql" => json!({ "statement": text(c, "statement").trim() }),
        _ => c.clone(),
    }
}

/// `PATCH /api/crons/{id}`: changes a job.
pub async fn update(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let role = access::role(&core, &auth)?;
    let snapshot = core.settings();
    let Some(saved) = snapshot.cron_jobs.iter().find(|j| j.id == id).cloned() else {
        return Err(ApiError::not_found());
    };
    let mut def = read(&body, saved.clone());
    let kept = unmask(&mut def, &saved);
    if crate::automations::does(&saved, &["sql"]) || crate::automations::does(&def, &["sql"]) {
        owner_only(&core, &auth)?;
    }
    def.id = id.clone();
    // switching a job off must always work, whatever else about it has gone stale
    let only_off = body.len() == 1 && body.get("enabled") == Some(&json!(false));
    let mut errors = if only_off {
        Errors::new()
    } else {
        validate(&core, &def, &snapshot.cron_jobs).await
    };
    if let Err(message) = kept {
        errors.invalid("config.headers", message);
    }
    if !errors.is_empty() {
        return Err(invalid(&errors));
    }
    let secrets = match only_off {
        true => json!({}),
        false => make_secrets(&mut def, Some(&saved), &body),
    };
    def.config = normalized(&def);
    stored_trigger(&core, &mut def);
    def.updated = crate::datetime::format(&chrono::Utc::now());
    let replacement = def.clone();
    let read = saved.revision;
    let stored = crate::settings::modify(&core, move |current| {
        replaced(current, &id, read, replacement, only_off)
    })
    .await?;
    // the job as it was stored (its revision is the new one, and a job only switched off shows
    // everything else as it is)
    let shown = stored
        .cron_jobs
        .iter()
        .find(|j| j.id == def.id)
        .unwrap_or(&def);
    Ok(saved_answer(&core, shown, role, secrets))
}

/// The settings with job `id` replaced by `replacement`, made from the job's save `read`.
/// Refused when the job was saved since (a secret replaced, say): what a request didn't see is
/// not undone by it. Saves are counted, not timed, so two in the same millisecond still differ.
/// Switching a job off (`only_off`) changes that and nothing else, whatever was saved meanwhile.
fn replaced(
    current: &crate::settings::Settings,
    id: &str,
    read: u64,
    replacement: JobDef,
    only_off: bool,
) -> Result<crate::settings::Settings, ApiError> {
    let mut settings = current.clone();
    let Some(pos) = settings.cron_jobs.iter().position(|j| j.id == id) else {
        return Err(ApiError::not_found());
    };
    let job = &mut settings.cron_jobs[pos];
    if only_off {
        job.enabled = false;
        job.updated = replacement.updated;
        job.revision += 1;
        return Ok(settings);
    }
    if job.revision != read {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "It was changed meanwhile: load it again and repeat the change.",
        ));
    }
    // a new name is checked here, where the jobs are, and not before: two jobs renamed at
    // the same time to one name can't both be saved
    let renamed = !job
        .name
        .trim()
        .eq_ignore_ascii_case(replacement.name.trim());
    if renamed
        && settings
            .cron_jobs
            .iter()
            .enumerate()
            .any(|(i, o)| i != pos && o.name.trim().eq_ignore_ascii_case(replacement.name.trim()))
    {
        let mut errors = Errors::new();
        errors.invalid("name", "Another job has this name.");
        return Err(invalid(&errors));
    }
    let job = &mut settings.cron_jobs[pos];
    *job = JobDef {
        revision: read + 1,
        ..replacement
    };
    Ok(settings)
}

/// `DELETE /api/crons/{id}`: deletes a job (its history stays until it ages out).
pub async fn delete(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    auth: RequestAuth,
) -> Result<StatusCode, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    // a job that runs SQL is an owner's to make, change and run, so also to delete
    let runs_sql = |jobs: &[JobDef]| {
        jobs.iter()
            .any(|j| j.id == id && crate::automations::does(j, &["sql"]))
    };
    let owner = owner_only(&core, &auth).is_ok();
    crate::settings::modify(&core, |current| {
        // (on the settings being changed, which another instance may have just changed)
        if !owner && runs_sql(&current.cron_jobs) {
            return Err(ApiError::forbidden(
                "Only owners can make or change SQL jobs.".to_string(),
            ));
        }
        let mut settings = current.clone();
        let before = settings.cron_jobs.len();
        settings.cron_jobs.retain(|j| j.id != id);
        if settings.cron_jobs.len() == before {
            return Err(ApiError::not_found());
        }
        Ok(settings)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/cron-preview`: checks a job as it is being made (nothing is saved or run): its
/// schedule in words and the next runs, and for a cleanup how many records match now.
pub async fn preview(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let mut def = read(
        &body,
        JobDef {
            id: body
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            enabled: true,
            config: json!({}),
            ..Default::default()
        },
    );
    let others = core.settings().cron_jobs.clone();
    let from = match body.get("copyOf").and_then(Value::as_str) {
        Some(from) => from,
        None => def.id.as_str(),
    };
    let saved = others.iter().find(|j| j.id == from);
    // previewing from a saved SQL job reads its configuration: an owner's, as is the job
    if saved.is_some_and(|saved| crate::automations::does(saved, &["sql"])) {
        owner_only(&core, &auth)?;
    }
    let kept = match saved {
        Some(saved) => unmask(&mut def, saved),
        None => Ok(()),
    };
    let mut errors = validate(&core, &def, &others).await;
    if let Err(message) = kept {
        errors.invalid("config.headers", message);
    }
    if !errors.is_empty() {
        return Err(invalid(&errors));
    }
    let tz = core.settings().timezone();
    let mut next = Vec::new();
    // (started by a record's change: there is no schedule to tell of)
    if let Some(schedule) = crate::cron::Schedule::parse(&def.expression) {
        let mut after = chrono::Utc::now();
        while next.len() < 5 {
            let Some(t) = schedule.next_after(&after, tz) else {
                break;
            };
            next.push(crate::datetime::format(&t));
            after = t;
        }
    }
    let mut answer = json!({
        "description": match def.trigger.is_record() {
            true => Some("When a record changes".to_string()),
            false => crate::cron::Schedule::describe(&def.expression),
        },
        "timezone": tz.name(),
        "next": next,
    });
    if def.kind == "cleanup" {
        let (filter, params) = cleanup_filter(&def.config, chrono::Utc::now());
        let matching = core
            .count_records(text(&def.config, "collection"), &filter, &params)
            .await
            .map_err(|e| ApiError::bad_request(e.message))?;
        answer["matching"] = matching.into();
    }
    Ok(Json(answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queueing_that_fails_once_is_tried_again() {
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let waits = [Duration::ZERO, Duration::ZERO];
        // fails once, then works
        let done = with_retries(&waits, || async {
            match tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Err(anyhow::anyhow!("the database refused the write")),
                _ => Ok(7),
            }
        })
        .await;
        assert_eq!(done.unwrap(), 7);
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 2);
        // fails every time: tried once and once after each wait, then the last error
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let failed = with_retries(&waits, || async {
            tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err::<(), _>(anyhow::anyhow!("still refused"))
        })
        .await;
        assert!(failed.is_err());
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn a_rename_to_a_name_taken_meanwhile_is_refused() {
        let job = |id: &str, name: &str| JobDef {
            id: id.into(),
            name: name.into(),
            enabled: true,
            ..Default::default()
        };
        let mut settings = crate::settings::Settings::default();
        settings.cron_jobs.push(job("user:a", "A"));
        settings.cron_jobs.push(job("user:b", "B"));
        // `B` is renamed to `a`, which `A` has (the case doesn't matter)
        let err = replaced(&settings, "user:b", 0, job("user:b", " a "), false).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        // a job saved without being renamed is saved, whatever the others are called
        let mut twins = settings.clone();
        twins.cron_jobs[1].name = "A".into();
        let saved = replaced(&twins, "user:b", 0, job("user:b", "A"), false).unwrap();
        assert_eq!(saved.cron_jobs[1].revision, 1);
        // a new name nobody has is fine
        assert!(replaced(&settings, "user:b", 0, job("user:b", "C"), false).is_ok());
    }

    #[test]
    fn a_save_does_not_undo_one_it_did_not_see() {
        // two requests read the same save, in the same millisecond: one replaces the notices'
        // secret, the other renames the job
        let same = "2026-01-01 00:00:00.000Z".to_string();
        let job = JobDef {
            id: "user:a".into(),
            name: "A".into(),
            enabled: true,
            notify: Notify {
                webhook: "https://example.com/h".into(),
                secret: "whsec_old".into(),
                ..Default::default()
            },
            updated: same.clone(),
            revision: 3,
            ..Default::default()
        };
        let mut settings = crate::settings::Settings::default();
        settings.cron_jobs.push(job.clone());
        let mut rotated = job.clone();
        rotated.notify.secret = "whsec_new".into();
        let settings = replaced(&settings, "user:a", 3, rotated, false).unwrap();
        assert_eq!(settings.cron_jobs[0].revision, 4);
        // the rename, made from the same save at the same time, is refused
        let renamed = JobDef {
            name: "B".into(),
            ..job.clone()
        };
        let err = replaced(&settings, "user:a", 3, renamed, false).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(settings.cron_jobs[0].notify.secret, "whsec_new");
        assert_eq!(settings.cron_jobs[0].updated, same);
        // switching off works whatever was saved meanwhile, and keeps the rest
        let off = replaced(&settings, "user:a", 3, job.clone(), true).unwrap();
        assert!(!off.cron_jobs[0].enabled);
        assert_eq!(off.cron_jobs[0].notify.secret, "whsec_new");
        assert_eq!(off.cron_jobs[0].revision, 5);
        // a job that is gone
        let err = replaced(&settings, "user:b", 0, job, false).unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn the_history_of_a_call_has_no_response_content() {
        let reply = outbound::Reply {
            status: 200,
            excerpt: "{\"token\":\"s3cret\"}".into(),
            body: "{\"token\":\"s3cret\"}".into(),
            bytes: 17,
            url: "https://example.com/".into(),
        };
        let meta = http_result(&reply);
        assert_eq!(meta, json!({ "status": 200, "bytes": 17 }));
        assert!(!meta.to_string().contains("s3cret"));
    }

    #[test]
    fn only_the_first_failure_of_a_streak_and_the_recovery_are_told() {
        assert_eq!(
            notice(None, false),
            Some(Notice::Failed),
            "the first run ever"
        );
        assert_eq!(notice(Some("ok"), false), Some(Notice::Failed));
        assert_eq!(notice(Some("error"), false), None, "still failing: quiet");
        assert_eq!(notice(Some("error"), true), Some(Notice::Recovered));
        assert_eq!(notice(Some("ok"), true), None);
        assert_eq!(notice(None, true), None);
    }

    #[test]
    fn the_notices_say_what_happened() {
        let def = JobDef {
            id: "user:abc".into(),
            name: "Nightly sync".into(),
            ..Default::default()
        };
        let (subject, body) = notice_text(
            &def,
            Notice::Failed,
            "The server answered 500.",
            3,
            "2026-11-09 03:00:00.000Z",
        );
        assert_eq!(subject, "Cron job failed: Nightly sync");
        assert!(body.contains("The server answered 500.") && body.contains("Tries: 3"));
        let (subject, body) = notice_text(&def, Notice::Recovered, "", 1, "x");
        assert_eq!(subject, "Cron job recovered: Nightly sync");
        assert!(!body.contains("Error"));

        let json = notice_json(&def, Notice::Failed, "boom", 2, "t");
        assert_eq!(json["event"], "cron.failed");
        assert_eq!(json["job"]["id"], "user:abc");
        assert_eq!(
            (json["error"].as_str(), json["attempts"].as_i64()),
            (Some("boom"), Some(2))
        );
        assert_eq!(
            notice_json(&def, Notice::Recovered, "old", 1, "t")["event"],
            "cron.recovered"
        );
    }

    #[test]
    fn a_scheduled_run_that_waited_too_long_is_stale() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-10T12:30:20Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(!stale("2026-11-10T12:30", now));
        assert!(!stale("2026-11-10T12:21", now));
        assert!(stale("2026-11-10T12:20", now));
        assert!(stale("2026-11-09T12:30", now));
        // a run with no minute (started by hand) never is
        assert!(!stale("", now));
    }

    #[test]
    fn the_wait_doubles_and_stops_at_five_minutes() {
        let secs = |n| backoff(30, n).as_secs();
        assert_eq!([secs(1), secs(2), secs(3), secs(4)], [30, 60, 120, 240]);
        assert_eq!([secs(5), secs(6), secs(40)], [300, 300, 300]);
        assert_eq!(backoff(0, 1).as_secs(), 1);
    }

    #[test]
    fn the_cleanup_filter_combines_the_filter_and_the_age() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-10T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let (f, p) = cleanup_filter(&json!({ "filter": "done = true" }), now);
        assert_eq!(f, "(done = true)");
        assert!(p.is_empty());
        let (f, p) = cleanup_filter(&json!({ "olderThanDays": 30 }), now);
        assert_eq!(f, "created < {:cutoff}");
        assert_eq!(p["cutoff"], "2026-10-11 12:00:00.000Z");
        let (f, _) = cleanup_filter(
            &json!({ "filter": "a = 1", "olderThanDays": "7", "field": "updated" }),
            now,
        );
        assert_eq!(f, "(a = 1) && updated < {:cutoff}");
        // nothing to go by: nothing is deleted by a filter that matches everything (it is
        // refused when the job is saved)
        assert_eq!(cleanup_filter(&json!({}), now).0, "");
    }

    #[test]
    fn numbers_come_as_numbers_or_text() {
        assert_eq!(number(&json!({ "n": 5 }), "n"), Some(5));
        assert_eq!(number(&json!({ "n": " 7 " }), "n"), Some(7));
        assert_eq!(number(&json!({ "n": "x" }), "n"), None);
        assert_eq!(number(&json!({}), "n"), None);
    }
}
