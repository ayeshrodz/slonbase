//! Running jobs: an attempt of each type, retries, the queue and the scheduled runs.

use super::*;

pub(super) fn failure(err: crate::error::ApiError) -> String {
    err.details.as_deref().unwrap_or(&err.message).to_string()
}

/// One attempt at a job's work.
pub(super) async fn attempt(core: &Arc<Core>, def: &JobDef) -> Result<Value, Failure> {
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
pub(super) fn backoff(delay_seconds: i64, n: u32) -> Duration {
    let first = Duration::from_secs(delay_seconds.max(1) as u64);
    first
        .saturating_mul(1u32 << (n - 1).min(16))
        .min(MAX_RETRY_WAIT)
}

pub(super) async fn send_mail(core: &Arc<Core>, config: &Value) -> Result<Value, Failure> {
    let sent = mail::send_text(
        core,
        &mail::recipients(config.get("to")),
        text(config, "subject").trim(),
        text(config, "body"),
    )
    .await?;
    Ok(json!({ "sent": sent }))
}

/// One attempt of a mail job in a recorded run: every address is tried, and those reached or
/// refused for good are kept with the run, so an attempt that follows writes only to the rest.
async fn send_mail_recorded(
    core: &Arc<Core>,
    config: &Value,
    record: &crate::jobs::Run,
    kept: &Value,
) -> Result<Value, Failure> {
    let list = |key: &str| -> Vec<String> {
        serde_json::from_value(kept[key].clone()).unwrap_or_default()
    };
    let (mut reached, mut refused) = (list("reached"), list("refused"));
    let to = mail::recipients(config.get("to"));
    let subject = text(config, "subject").trim();
    let mut failed = None;
    let mut refusal = None;
    for address in &to {
        if reached.contains(address) || refused.contains(address) {
            continue;
        }
        match mail::send_text_to(core, address, subject, text(config, "body")).await {
            Ok(()) => reached.push(address.clone()),
            Err(fail) if !fail.retry => {
                refused.push(address.clone());
                refusal = Some(fail);
            }
            Err(fail) => {
                failed = Some(fail);
                continue;
            }
        }
        record
            .keep_patch(&json!({ "reached": reached, "refused": refused }))
            .await
            .map_err(|e| Failure::transient(format!("{e:#}")))?;
    }
    if let Some(fail) = failed {
        return Err(fail);
    }
    if !refused.is_empty() {
        // (refused on an earlier attempt: that attempt's note said why)
        return Err(refusal
            .unwrap_or_else(|| Failure::permanent(format!("Refused: {}.", refused.join(", ")))));
    }
    Ok(json!({ "sent": reached.len() }))
}

pub(super) async fn run_sql(core: &Arc<Core>, config: &Value) -> Result<Value, Failure> {
    // (a scheduled job: an owner set it up, the server runs it)
    let outcome = services::sql::run(core, Access::System, text(config, "statement"), 100).await?;
    // what it did, not what it read: rows may hold anything
    Ok(json!({
        "affectedRows": outcome.affected_rows,
        "rows": outcome.rows,
        "readOnly": outcome.read_only,
    }))
}

pub(super) async fn call_url(config: &Value) -> Result<Value, Failure> {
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
pub(super) fn http_result(reply: &outbound::Reply) -> Value {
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
            .find_records_for_job(collection, &filter, "", batch, 0, &params)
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
pub(super) const STALE_AFTER_MINUTES: i64 = 10;

/// What the history says of a run that was not made.
pub(crate) const STALE: &str =
    "Not run: it waited more than 10 minutes, while the workers were busy or no instance was up.";
pub(crate) const STILL_RUNNING: &str = "Not run: the previous run of this job was still going.";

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
pub(super) async fn run_queued(core: Arc<Core>, job: crate::queue::Job) -> Result<(), Failure> {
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
                crate::jobs::skipped(&core, crate::jobs::CRON, &def.id, trigger, job.id, STALE)
                    .await;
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
                    crate::jobs::skipped(
                        &core,
                        crate::jobs::CRON,
                        &def.id,
                        trigger,
                        job.id,
                        STILL_RUNNING,
                    )
                    .await;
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
            false if def.kind == "mail" => {
                send_mail_recorded(&core, &def.config, &record, &kept).await
            }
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
    if result.is_err() {
        // (viewers read the logs, and the error can quote the database or the job's settings:
        // the run history, which hides it from them, has it)
        tracing::error!(job = %def.id, "a cron job failed");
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
pub(super) async fn last_finished(core: &Core, id: &str, this: Option<i64>) -> Option<String> {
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
