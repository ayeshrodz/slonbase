//! Checking a job's definition before it is saved: its schedule, trigger, notices and the
//! settings of its type.

use super::*;

/// The filter a cleanup run deletes by, with its parameters: the user's filter and/or "older
/// than N days" on `created` or `updated`.
pub(super) fn cleanup_filter(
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
pub(super) fn validate_trigger(core: &Arc<Core>, def: &JobDef, errors: &mut Errors) {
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
pub(super) const MIN_MAIL_GAP_MINUTES: i64 = 5;

/// The shortest time between two of the next runs of a schedule, in minutes.
pub(super) fn min_gap_minutes(expression: &str, tz: chrono_tz::Tz) -> Option<i64> {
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

pub(super) async fn validate_notify(core: &Arc<Core>, notify: &Notify, errors: &mut Errors) {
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
pub(super) fn headers_of(config: &Value) -> Vec<(String, String)> {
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
pub(super) fn credential_header(name: &str) -> bool {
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
    if let Err(err) = core.count_records_for_job(name, &filter, &params).await {
        errors.invalid("config.filter", err.message);
    }
}
