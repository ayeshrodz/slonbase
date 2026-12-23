//! The jobs API (`/api/crons`): listing, creating, changing, deleting and previewing jobs,
//! with their secrets masked.

use super::*;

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
    let sees_settings = role >= Role::Admin
        && (!crate::automations::runs_sql(def) || crate::roles::may_run_sql(role));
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
pub(super) fn masked(def: &JobDef) -> Value {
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
pub(super) fn unmask(def: &mut JobDef, saved: &JobDef) -> Result<(), String> {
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

pub(super) fn read(body: &Map<String, Value>, base: JobDef) -> JobDef {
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
pub(super) fn make_secrets(
    def: &mut JobDef,
    saved: Option<&JobDef>,
    body: &Map<String, Value>,
) -> Value {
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
pub(super) fn saved_answer(core: &Core, def: &JobDef, role: Role, secrets: Value) -> Json<Value> {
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
pub(super) fn whole(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Jobs of type `sql` can read and change anything the console can: owners only.
pub(super) fn owner_only(core: &Core, auth: &RequestAuth) -> Result<(), ApiError> {
    crate::roles::require_sql(core, auth, "Only owners can make or change SQL jobs.")
}

pub(super) fn invalid(errors: &Errors) -> ApiError {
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
    if crate::automations::runs_sql(&def) {
        owner_only(&core, &auth)?;
    }
    // a copy keeps the secrets of the job it was made from (the form only has them masked)
    let kept = match body.get("copyOf").and_then(Value::as_str) {
        Some(from) => match snapshot.cron_jobs.iter().find(|j| j.id == from) {
            Some(source) => {
                // what a job of SQL hides from the others (its steps' secrets, its webhook) is
                // not copied to a job of another kind by them
                if crate::automations::runs_sql(source) {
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
pub(super) fn stored_trigger(core: &Core, def: &mut JobDef) {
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
pub(super) fn normalized(def: &JobDef) -> Value {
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
    if crate::automations::runs_sql(&saved) || crate::automations::runs_sql(&def) {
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
pub(super) fn replaced(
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
            .any(|j| j.id == id && crate::automations::runs_sql(j))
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
    if saved.is_some_and(crate::automations::runs_sql) {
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
            .count_records_for_job(text(&def.config, "collection"), &filter, &params)
            .await
            .map_err(|e| ApiError::bad_request(e.message))?;
        answer["matching"] = matching.into();
    }
    Ok(Json(answer))
}
