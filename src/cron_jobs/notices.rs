//! The notices a job sends when its runs start failing and when they recover.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Notice {
    Failed,
    Recovered,
}

/// When to tell: the first failure after a success (or the first run ever), and the first
/// success after a failure; a job that keeps failing doesn't send a message a minute.
pub(super) fn notice(before: Option<&str>, ok: bool) -> Option<Notice> {
    match (before, ok) {
        (Some("error"), true) => Some(Notice::Recovered),
        (Some("error"), false) => None,
        (_, false) => Some(Notice::Failed),
        (_, true) => None,
    }
}

/// The subject and the text of the email.
pub(super) fn notice_text(
    def: &JobDef,
    event: Notice,
    error: &str,
    tries: u32,
    at: &str,
) -> (String, String) {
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
pub(super) fn notice_json(def: &JobDef, event: Notice, error: &str, tries: u32, at: &str) -> Value {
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
pub(super) const NOTICE_ATTEMPTS: i32 = 3;

/// Queues a notice for each of the job's people: each is delivered on its own (one that fails
/// is tried again without the others being sent twice) and never changes how the run ended.
pub(super) async fn queue_notices(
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
pub(super) const NOTICE_QUEUE_WAITS: &[Duration] = &[
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];

/// Runs `attempt`, and again after each of `waits` while it fails; the last error when it still
/// fails after them.
pub(super) async fn with_retries<T, F, Fut>(waits: &[Duration], mut attempt: F) -> anyhow::Result<T>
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
pub(super) async fn deliver_notice(core: Arc<Core>, job: crate::queue::Job) -> Result<(), Failure> {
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
