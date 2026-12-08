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

mod api;
mod notices;
mod run;
mod validate;

pub use api::*;
pub use notices::*;
pub use run::*;
pub use validate::*;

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
    /// The type of job (`cleanup`, `http`, `mail`, `sql` or `steps`).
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
