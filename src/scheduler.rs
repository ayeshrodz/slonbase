//! The periodic work of an instance: scheduled backups, cron jobs, materialized view refreshes
//! and time-series partitions, and the cleanups (expired rows, old logs and job runs, idle
//! connections).
//!
//! The cluster listener's task holds the clocks (see [`crate::realtime::spawn_listener`]) and
//! sends the heartbeat on the schedule's tick; they run whether or not it is connected.
//! Every instance looks at the schedule, and what is due runs once: it goes to the job queue
//! with a key for its minute (or hour), which the queue takes once whichever instance asks.

use std::sync::Arc;
use std::time::Duration;

use crate::core::Core;

/// How often the schedule is looked at: more often than once a minute, so no scheduled minute is
/// skipped.
const SCHEDULE_EVERY: Duration = Duration::from_secs(20);
/// How often the cleanups run.
const CLEAN_UP_EVERY: Duration = Duration::from_secs(60);
/// A pooled connection unused for this long is closed.
const IDLE_CONNECTION: Duration = Duration::from_secs(120);
/// Outbox rows are kept this long (for catching up after a listener reconnect).
pub(crate) const EVENT_RETENTION_SECS: i64 = 300;
/// OTPs and MFA sessions are removed this long after creation (their longest duration).
const AUTH_RETENTION_SECS: i64 = 86_400;

/// The clocks of an instance. Each ticks at once when started, then every
/// [`SCHEDULE_EVERY`] and [`CLEAN_UP_EVERY`].
pub(crate) struct Clocks {
    pub(crate) clean_up: tokio::time::Interval,
    pub(crate) schedule: tokio::time::Interval,
}

impl Clocks {
    pub(crate) fn start() -> Self {
        Self {
            clean_up: tokio::time::interval(CLEAN_UP_EVERY),
            schedule: tokio::time::interval(SCHEDULE_EVERY),
        }
    }
}

impl Clocks {
    /// The next tick of either clock.
    pub(crate) async fn tick(&mut self) -> Tick {
        tokio::select! {
            _ = self.schedule.tick() => Tick::Schedule,
            _ = self.clean_up.tick() => Tick::CleanUp,
        }
    }
}

/// Which clock ticked.
pub(crate) enum Tick {
    Schedule,
    CleanUp,
}

/// Runs what is due: scheduled backups, cron jobs, materialized view refreshes and time-series
/// partitions.
pub(crate) async fn run_due(core: &Arc<Core>) {
    crate::backups::run_scheduled(core).await;
    crate::hooks::run_scheduled_crons(core).await;
    crate::matviews::run_scheduled(core).await;
    crate::collections::time_series::run_scheduled(core).await;
}

/// The cleanups of one instance, one at a time.
#[derive(Default)]
pub(crate) struct Cleaner {
    /// Held by the cleanup that runs, so the next one is skipped until it ends.
    running: Arc<tokio::sync::Mutex<()>>,
}

impl Cleaner {
    /// Forgets old rate limit windows, lets idle connections go and starts a cleanup of the
    /// database, unless the last one is still running.
    pub(crate) fn run(&self, core: &Arc<Core>) {
        core.rate_limiter.prune();
        // idle connections are let go (many projects, many instances: each pool would otherwise
        // keep what it once needed)
        core.db().release_idle(IDLE_CONNECTION);
        // (in a task of its own: a cleanup has no time limit, and one that waits for a lock must
        // not hold up the listener's notifications and the schedule)
        if let Ok(turn) = self.running.clone().try_lock_owned() {
            let cleaner = Arc::downgrade(core);
            tokio::spawn(async move {
                let _turn = turn;
                if let Some(core) = cleaner.upgrade() {
                    clean_up(&core).await;
                }
            });
        }
    }
}

/// The periodic cleanups: old job runs, old logs (with `logs.max_days`) and expired rows.
async fn clean_up(core: &Core) {
    crate::jobs::prune_hourly(core).await;
    let logs = core.settings().logs.clone();
    if logs.max_days > 0 {
        if let Err(err) = crate::logs::cleanup(&core.pool, logs.max_days, logs.max_rows).await {
            tracing::debug!(error = %format!("{err:#}"), "failed to delete old logs");
        }
    }
    if let Err(err) = prune_expired(core).await {
        tracing::debug!(error = %format!("{err:#}"), "failed to delete expired rows");
    }
    crate::records::files::remove_pending(core).await;
}

/// Deletes what has expired: the rows of instances that stopped, realtime forwards, rate limits,
/// sent-mail marks, one-time passwords, MFA sessions and realtime events.
pub async fn prune_expired(core: &Core) -> anyhow::Result<()> {
    let mut client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    // (a sent email is remembered for as long as another of its kind is held back)
    let mail_retention = core.settings().security.auth_email_interval.max(3600);
    // (a backlog of a day of events may take a while)
    let tx = client.transaction().await?;
    tx.batch_execute(&format!(
            "{};
             {}
             DELETE FROM _slonbase.instances WHERE seen < now() - interval '10 minutes';
             DELETE FROM _slonbase.realtime_forwards WHERE created < now() - interval '1 minute';
             DELETE FROM _slonbase.rate_limits WHERE expires < now();
             DELETE FROM _slonbase.mail_sent WHERE sent_at < now() - interval '{mail_retention} seconds';
             DELETE FROM _slonbase.otps WHERE created < now() - interval '{AUTH_RETENTION_SECS} seconds';
             DELETE FROM _slonbase.mfas WHERE created < now() - interval '{AUTH_RETENTION_SECS} seconds';
             DELETE FROM _slonbase.history h USING _slonbase.collections c
             WHERE h.collection_id = c.id AND (c.data->'history'->>'retentionDays')::int > 0
               AND h.created < now() - make_interval(days => (c.data->'history'->>'retentionDays')::int);",
            crate::db::NO_STATEMENT_TIMEOUT,
            crate::events::prune_sql(EVENT_RETENTION_SECS)
        ))
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Clocks;
    use std::time::Duration;
    use tokio::time::MissedTickBehavior;

    /// The clocks tick when they start (a reconnected listener catches up at once), then the
    /// schedule every 20 seconds and the cleanups every minute, catching up on ticks a long
    /// run held up.
    #[tokio::test]
    async fn the_clocks_keep_their_times() {
        let mut clocks = Clocks::start();
        for (clock, every) in [(&mut clocks.schedule, 20), (&mut clocks.clean_up, 60)] {
            assert_eq!(clock.period(), Duration::from_secs(every));
            assert_eq!(clock.missed_tick_behavior(), MissedTickBehavior::Burst);
            tokio::time::timeout(Duration::from_secs(1), clock.tick())
                .await
                .expect("the first tick comes at once");
        }
    }
}
