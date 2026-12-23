//! The job queue (`_slonbase.jobs`): work done in the background, outside any request.
//!
//! - **Durable.** A job is a row. It stays until a worker has run it, so it outlives the
//!   instance that queued it.
//! - **Shared.** Every instance runs workers; a job is claimed by one of them
//!   (`FOR UPDATE SKIP LOCKED`) and held with a lease that its instance renews while it runs
//!   (all its running jobs in one statement, on whichever pool has a connection free, so a
//!   busy worker pool can't let a lease run out). A lease that runs out (the instance stopped)
//!   frees the job: it is run again if it has attempts left, and marked failed otherwise.
//! - **Retried.** A handler that fails with a [`Failure`] worth retrying is run again later,
//!   up to the job's `max_attempts`, after the wait the failure names or a growing default.
//!   The waiting job is a row like any other: it survives a restart.
//! - **Once.** A job queued with a `dedupe` key exists once, whichever instance queues it
//!   first: that is how a scheduled job runs once a minute across instances.
//! - **Apart.** Workers take their connections from the ones reserved for jobs (see
//!   [`crate::connections`]), and so does what a job does through [`Core::db`]: while the jobs
//!   fit in the reserve, a long job doesn't take a connection an API request needs, and a busy
//!   API doesn't hold up a job (one that waits [`crate::connections::JOB_WAIT`] for the reserve
//!   takes whichever connection frees first). While a worker works, the reserve is the workers'
//!   alone; while none does, the API may use it.
//! - **Quiet.** A worker with nothing to do holds no connection and asks nothing of the
//!   database until a job is queued here or the next one is due; it looks once in a while for
//!   jobs left by instances that stopped.
//!
//! What a job *does* is registered by kind ([`Handlers`]); the queue knows nothing about the
//! features that use it.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use crate::core::Core;
use crate::services::Failure;

/// How long a claim holds without being renewed.
const LEASE_SECONDS: i64 = 90;
/// How often the leases of the running jobs are renewed.
const RENEW_EVERY: Duration = Duration::from_secs(20);
/// How often a worker with nothing to do looks for jobs left by instances that stopped.
const IDLE_LOOK: Duration = Duration::from_secs(600);
/// Finished jobs are kept this long.
const KEEP_DAYS: i64 = 7;

tokio::task_local! {
    /// Set while a worker runs a job: [`Core::db`] then answers with the workers' pool.
    static ON_WORKER: ();
    /// The queued job a worker is running, and its attempt: what it records in the history
    /// is only recorded while that attempt still holds the job.
    static HELD: (i64, i32);
}

/// The queued job and attempt the current task runs for, or `(-1, 0)` outside a worker (which
/// no history row is linked to).
pub(crate) fn held() -> (i64, i32) {
    HELD.try_with(|held| *held).unwrap_or((-1, 0))
}

/// Whether the current task is a queue worker running a job.
pub(crate) fn on_worker() -> bool {
    ON_WORKER.try_with(|_| ()).is_ok()
}

/// A claimed job, as its handler gets it.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    pub kind: String,
    /// What it belongs to (a job definition's id).
    pub reference: String,
    pub payload: Value,
    /// Which attempt this is, from 1.
    pub attempt: i32,
    pub max_attempts: i32,
    /// Set when this instance could no longer renew the job's lease and another instance
    /// has taken the job over.
    lease_lost: Arc<AtomicBool>,
}

impl Job {
    /// Whether the lease of this run is gone: the job was taken over by another attempt, and
    /// what this run does is no longer recorded. A long job may stop early when it is.
    pub fn lease_lost(&self) -> bool {
        self.lease_lost.load(Ordering::Relaxed)
    }
}

/// A job this instance is running: which attempt holds it, and how its run learns that the
/// lease is gone.
struct Held {
    attempt: i32,
    lease_lost: Arc<AtomicBool>,
}

type Run = Pin<Box<dyn Future<Output = Result<(), Failure>> + Send>>;
/// What runs jobs of one kind.
pub type Handler = Arc<dyn Fn(Arc<Core>, Job) -> Run + Send + Sync>;

/// The handlers by kind, filled in when the core is loaded.
#[derive(Default, Clone)]
pub struct Handlers(HashMap<&'static str, Handler>);

impl Handlers {
    /// Registers what runs jobs of `kind`.
    pub fn register<F, Fut>(&mut self, kind: &'static str, handler: F)
    where
        F: Fn(Arc<Core>, Job) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), Failure>> + Send + 'static,
    {
        self.0.insert(
            kind,
            Arc::new(move |core, job| Box::pin(handler(core, job))),
        );
    }
}

/// The queue's state on one core: its handlers and what wakes its workers.
pub struct Queue {
    pub(crate) handlers: Handlers,
    wake: Arc<tokio::sync::Notify>,
    /// The jobs this instance is running now: their leases are renewed, and they are never
    /// taken a second time here, whatever their lease says.
    running: Mutex<HashMap<i64, Held>>,
    /// The workers that may be running a cron job of the code at once: one fewer than there
    /// are, so slow ones can't hold up all other background work.
    code_slots: Arc<tokio::sync::Semaphore>,
    /// Set when a worker looked without a slot while another held it to look.
    code_denied: AtomicBool,
    /// Set when the instance stops: the workers take no further job.
    stopping: AtomicBool,
    /// How many workers are between asking for a job and holding it.
    claiming: AtomicUsize,
    /// What [`stats`] read last, and when: scrapes share it.
    stats: tokio::sync::Mutex<Option<(Instant, Vec<JobStats>)>>,
}

/// The jobs of one kind in one state, as the metrics report them.
#[derive(Debug, Clone)]
pub(crate) struct JobStats {
    pub kind: String,
    pub state: String,
    pub count: i64,
    /// How long the oldest of them that is due has waited (queued jobs only).
    pub oldest_due_seconds: f64,
}

/// The kind of job that runs a function of the code, with no time limit but
/// [`crate::hooks::CRON_RUN_LIMIT`].
const CODE_KIND: &str = crate::hooks::CRON_QUEUE_KIND;

/// How long [`stats`] answers from what it read.
const STATS_CACHE: Duration = Duration::from_secs(10);

impl Default for Queue {
    fn default() -> Self {
        Self::new(Handlers::default())
    }
}

impl Queue {
    pub(crate) fn new(handlers: Handlers) -> Self {
        Self {
            handlers,
            wake: Default::default(),
            running: Default::default(),
            code_slots: Arc::new(tokio::sync::Semaphore::new(0)),
            code_denied: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            claiming: AtomicUsize::new(0),
            stats: Default::default(),
        }
    }

    /// The kinds of jobs that have a handler, sorted.
    pub(crate) fn kinds(&self) -> Vec<&'static str> {
        let mut kinds: Vec<_> = self.handlers.0.keys().copied().collect();
        kinds.sort_unstable();
        kinds
    }

    /// A job's kind as a metrics label: the kind when something runs it, `other` otherwise (the
    /// kind of a row is whatever was queued, and a label for each would be unbounded).
    fn kind_label(&self, kind: &str) -> String {
        match self.handlers.0.contains_key(kind) {
            true => kind.to_string(),
            false => "other".to_string(),
        }
    }

    /// Tells the workers a job was queued by other means than [`enqueue`] (in a transaction
    /// of the caller's).
    pub(crate) fn wake(&self) {
        self.wake.notify_waiters();
    }

    fn running(&self) -> Vec<i64> {
        self.running
            .lock()
            .expect("running jobs lock")
            .keys()
            .copied()
            .collect()
    }
}

/// A job to queue.
#[derive(Debug, Clone, Default)]
pub struct NewJob<'a> {
    pub kind: &'a str,
    pub reference: &'a str,
    pub payload: Value,
    /// When set, the job is only queued if none with this key exists.
    pub dedupe: Option<&'a str>,
    /// How many times it may be tried (at least 1).
    pub max_attempts: i32,
}

/// Queues a job and wakes the workers of this instance. Returns whether it was queued (false:
/// one with the same `dedupe` key exists already).
pub async fn enqueue(core: &Core, job: NewJob<'_>) -> Result<bool> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let rows = client
        .execute(
            "INSERT INTO _slonbase.jobs (kind, ref, payload, dedupe, max_attempts)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (dedupe) DO NOTHING",
            &[
                &job.kind,
                &job.reference,
                &job.payload,
                &job.dedupe,
                &job.max_attempts.max(1),
            ],
        )
        .await?;
    if rows == 1 {
        core.queue.wake.notify_waiters();
        // the other instances too: one of them may be idle while this one is busy
        if let Err(err) = crate::cluster::send(&client, &crate::cluster::Message::Queued).await {
            tracing::debug!(error = %err, "failed to tell the other instances of a queued job");
        }
    }
    drop(client);
    Ok(rows == 1)
}

/// Starts `count` workers for `core`. They stop when the core is dropped.
pub(crate) fn spawn_workers(core: &Arc<Core>, count: usize) {
    let instance = crate::ids::random_id(12);
    core.queue
        .code_slots
        .add_permits(count.saturating_sub(1).max(1));
    tokio::spawn(renew_leases(Arc::downgrade(core), instance.clone()));
    for _ in 0..count {
        tokio::spawn(worker(
            Arc::downgrade(core),
            core.queue.wake.clone(),
            instance.clone(),
        ));
    }
}

async fn worker(core: Weak<Core>, wake: Arc<tokio::sync::Notify>, instance: String) {
    loop {
        // (registered before looking, so a job queued meanwhile isn't missed)
        let woken = wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        let Some(strong) = core.upgrade() else { return };
        if strong.queue.stopping.load(Ordering::SeqCst) {
            return;
        }
        // the reserved connections are the workers' from now until this worker sleeps
        let working = strong.db().working();
        // (counted from before the claim to after the job is held, so a stop that looks
        // between the two doesn't miss it)
        let claiming = Claiming::new(&strong.queue.claiming);
        let mut code_slot = strong.queue.code_slots.clone().try_acquire_owned().ok();
        let may_run_code = code_slot.is_some();
        if !may_run_code {
            strong.queue.code_denied.store(true, Ordering::SeqCst);
        }
        let claimed = if strong.queue.stopping.load(Ordering::SeqCst) {
            Ok(None)
        } else {
            claim(&strong, &instance, may_run_code).await
        };
        drop(claiming);
        // the slot is kept only for a job that needs it. A worker that goes on with another
        // kind has one refused meanwhile look again (only then: one that found nothing would
        // wake itself too, without end)
        if let Ok(Some(job)) = &claimed
            && job.kind != CODE_KIND
            && code_slot.take().is_some()
            && strong.queue.code_denied.swap(false, Ordering::SeqCst)
        {
            wake.notify_waiters();
        }
        if !matches!(claimed, Ok(Some(_))) {
            drop(code_slot.take());
        }
        let wait = match claimed {
            Ok(Some(job)) => {
                run(&strong, job, &instance).await;
                continue;
            }
            Ok(None) => next_wake(&strong, may_run_code).await,
            Err(err) => {
                tracing::debug!(error = %format!("{err:#}"), "the job queue couldn't be read");
                Duration::from_secs(30)
            }
        };
        drop(working);
        drop(strong);
        tokio::select! {
            _ = &mut woken => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

/// Counts a worker as claiming while it lives, also when the claim panics or is dropped.
struct Claiming<'a>(&'a AtomicUsize);

impl<'a> Claiming<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Claiming<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Has the workers of `core` take no further job.
pub(crate) fn stop_claiming(core: &Core) {
    core.queue.stopping.store(true, Ordering::SeqCst);
}

/// Stops the queue of `core`: its workers take no further job, and the jobs running now are
/// waited for, for at most `grace`. Returns whether they all ended. A job still running at the
/// limit is left as it is. This instance renews its lease until the process ends, so the job
/// can be taken over by another instance after up to `LEASE_SECONDS` more; if it has no
/// attempt left it is marked failed instead. (A restore is not a job: it runs for its request,
/// as do the writes a stop waits for here, see [`crate::detach`].)
pub async fn drain(core: &Core, grace: Duration) -> bool {
    let queue = &core.queue;
    stop_claiming(core);
    let started = tokio::time::Instant::now();
    let mut told = None;
    loop {
        let jobs = queue.running();
        // (a backup or a restore runs for the request that made it, not as a job)
        let backup = core.backup_lock.try_lock().is_err();
        // (writes whose clients may be gone, and the after-success and after-error hooks and
        // emails of those already answered)
        let writes = core.detached.count();
        if jobs.is_empty() && !backup && writes == 0 && queue.claiming.load(Ordering::SeqCst) == 0 {
            return true;
        }
        if started.elapsed() >= grace {
            tracing::warn!(
                jobs = ?jobs,
                backup,
                writes,
                "stopping with work still running: a job that has attempts left is run again by an instance that is still up once its lease runs out (up to 90 seconds), otherwise it is marked failed"
            );
            return false;
        }
        if told != Some((jobs.len(), backup, writes)) {
            told = Some((jobs.len(), backup, writes));
            tracing::info!(
                jobs = jobs.len(),
                backup,
                writes,
                grace = ?grace,
                "stopping: waiting for running jobs to finish"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Takes the next job that is due, or one whose lease ran out and that has attempts left.
async fn claim(core: &Core, instance: &str, may_run_code: bool) -> Result<Option<Job>> {
    let client = core
        .db()
        .for_jobs()
        .await
        .map_err(crate::db::describe_pool_error)?;
    // left by an instance that stopped, with no attempt left
    client
        .execute(
            "UPDATE _slonbase.jobs SET state = 'failed', finished = now(),
                    error = 'Interrupted: the instance running it stopped.'
             WHERE state = 'running' AND locked_until < now() AND attempt >= max_attempts
               AND id <> ALL($1)",
            &[&core.queue.running()],
        )
        .await?;
    let row = client
        .query_opt(
            &format!(
                "UPDATE _slonbase.jobs
                 SET state = 'running', locked_by = $1, attempt = attempt + 1,
                     locked_until = now() + interval '{LEASE_SECONDS} seconds',
                     started = COALESCE(started, now())
                 WHERE id = (
                     SELECT id FROM _slonbase.jobs
                     WHERE ($3 OR kind <> $4)
                       AND ((state = 'queued' AND run_after <= now() AND id <> ALL($2))
                         OR (state = 'running' AND locked_until < now() AND id <> ALL($2)
                             AND attempt < max_attempts))
                     ORDER BY run_after, id
                     FOR UPDATE SKIP LOCKED LIMIT 1
                 )
                 RETURNING id, kind, ref, payload, attempt, max_attempts"
            ),
            &[&instance, &core.queue.running(), &may_run_code, &CODE_KIND],
        )
        .await?;
    Ok(row.map(|r| {
        let lease_lost = Arc::new(AtomicBool::new(false));
        let job = Job {
            id: r.get(0),
            kind: r.get(1),
            reference: r.get(2),
            payload: r.get(3),
            attempt: r.get(4),
            max_attempts: r.get(5),
            lease_lost: lease_lost.clone(),
        };
        core.queue
            .running
            .lock()
            .expect("running jobs lock")
            .insert(
                job.id,
                Held {
                    attempt: job.attempt,
                    lease_lost,
                },
            );
        job
    }))
}

/// How long a worker that found nothing waits: until the next job is due or the next lease
/// runs out, or a long while when the queue is empty. With an empty queue the reserved
/// connections nobody uses are closed, so an instance with nothing to do holds none for jobs.
async fn next_wake(core: &Core, may_run_code: bool) -> Duration {
    let next = async {
        let client = core
            .db()
            .for_jobs()
            .await
            .map_err(crate::db::describe_pool_error)?;
        let row = client
            .query_one(
                "SELECT extract(epoch FROM min(
                     CASE WHEN state = 'queued' THEN run_after ELSE locked_until END
                 ) - now())::float8
                 FROM _slonbase.jobs WHERE state IN ('queued', 'running') AND id <> ALL($1)
                   AND ($2 OR kind <> $3)",
                // (a job this instance is running renews its own lease: it's nothing to wake for)
                &[&core.queue.running(), &may_run_code, &CODE_KIND],
            )
            .await?;
        anyhow::Ok(row.get::<_, Option<f64>>(0))
    };
    match next.await {
        Ok(Some(seconds)) => Duration::from_secs_f64(seconds.clamp(0.5, IDLE_LOOK.as_secs_f64())),
        Ok(None) => {
            core.db().release_idle_reserve();
            IDLE_LOOK
        }
        Err(_) => Duration::from_secs(30),
    }
}

/// Runs a claimed job and records how it ended.
async fn run(core: &Arc<Core>, job: Job, instance: &str) {
    let result = match core.queue.handlers.0.get(job.kind.as_str()).cloned() {
        // in a task of its own, so a handler that panics fails its job and not the worker
        Some(handler) => {
            let work = tokio::spawn(ON_WORKER.scope(
                (),
                HELD.scope((job.id, job.attempt), handler(core.clone(), job.clone())),
            ));
            match work.await {
                Ok(result) => result,
                Err(_) => {
                    let why = "The job stopped unexpectedly.";
                    // its run in the history ends now, not as "interrupted" when the next run
                    // of the job looks; tried until it is recorded, like the job's own end
                    // below, which keeps the lease until then
                    let mut wait = Duration::from_secs(1);
                    while let Err(err) = HELD
                        .scope(
                            (job.id, job.attempt),
                            crate::jobs::close_for_queue_job(core, job.id, why),
                        )
                        .await
                    {
                        tracing::warn!(error = %format!("{err:#}"), "failed to record a job's end");
                        tokio::time::sleep(wait).await;
                        wait = (wait * 2).min(Duration::from_secs(30));
                    }
                    Err(Failure::permanent(why))
                }
            }
        }
        None => Err(Failure::permanent(format!(
            "Nothing runs jobs of kind {}.",
            job.kind
        ))),
    };
    // the lease keeps being renewed until the end is recorded: a job that ended and was still
    // let go would be claimed again when the lease runs out, and run twice
    // (with a wait that grows to half a minute, for as long as it takes: this instance can't
    // claim anything either while the database is out of reach)
    let mut wait = Duration::from_secs(1);
    let recorded = loop {
        if let Some(recorded) = finish(core, &job, instance, &result).await {
            break recorded;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(Duration::from_secs(30));
    };
    // (a run whose lease was taken over didn't end the job: the attempt that has it counts)
    if recorded {
        crate::metrics::METRICS
            .queue_run(&core.queue.kind_label(&job.kind), outcome(&job, &result));
    }
    core.queue
        .running
        .lock()
        .expect("running jobs lock")
        .remove(&job.id);
}

/// How a run ended, for the metrics: `ok`, `retried` (the job waits for another attempt) or
/// `failed` (it won't be tried again).
fn outcome(job: &Job, result: &Result<(), Failure>) -> &'static str {
    match result {
        Ok(()) => "ok",
        Err(failure) if retries(job, failure) => "retried",
        Err(_) => "failed",
    }
}

/// Whether a failed run is tried again: the failure allows it and the job has an attempt left.
fn retries(job: &Job, failure: &Failure) -> bool {
    failure.retry && job.attempt < job.max_attempts
}

/// What the metrics say of the queue: per kind (the kinds with a handler, and `other`) and
/// state, how many jobs there are, and the age of the oldest queued job that is due.
///
/// Only the states the metrics report are read: the queued and running jobs (the partial index
/// `jobs_pending` covers them) and the failed ones, which have no index and are kept a week,
/// but are few next to the finished ones, which are not read. The answer is kept for
/// [`STATS_CACHE`] and shared by concurrent calls, so an instance reads at most once in that
/// time whatever the scrape rate.
pub(crate) async fn stats(core: &Core) -> Result<Vec<JobStats>> {
    let mut cached = core.queue.stats.lock().await;
    if let Some((at, jobs)) = cached.as_ref()
        && at.elapsed() < STATS_CACHE
    {
        return Ok(jobs.clone());
    }
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let rows = client
        .query(
            "SELECT kind, state, count(*)::bigint,
                    COALESCE(max(extract(epoch FROM now() - run_after)::float8)
                             FILTER (WHERE state = 'queued' AND run_after <= now()), 0)
             FROM _slonbase.jobs WHERE state IN ('queued', 'running', 'failed')
             GROUP BY kind, state",
            &[],
        )
        .await?;
    let jobs: Vec<JobStats> = rows
        .iter()
        .map(|r| JobStats {
            kind: core.queue.kind_label(&r.get::<_, String>(0)),
            state: r.get(1),
            count: r.get(2),
            oldest_due_seconds: r.get(3),
        })
        .collect();
    *cached = Some((Instant::now(), jobs.clone()));
    Ok(jobs)
}

/// Drops what [`stats`] kept, so the next call reads again (for tests that change the queue
/// between scrapes).
#[doc(hidden)]
pub async fn forget_stats(core: &Core) {
    *core.queue.stats.lock().await = None;
}

/// Renews the leases of the jobs this instance is running, all in one statement. It takes a
/// reserved connection or, when the running jobs hold them all, one of the API's: a lease
/// must not run out because the work it protects is busy.
async fn renew_leases(core: Weak<Core>, instance: String) {
    const WAIT: Duration = Duration::from_secs(10);
    loop {
        tokio::time::sleep(RENEW_EVERY).await;
        let Some(core) = core.upgrade() else { return };
        // (each job with the attempt that holds it: a lease is renewed for that attempt only)
        let held: Vec<(i64, i32)> = core
            .queue
            .running
            .lock()
            .expect("running jobs lock")
            .iter()
            .map(|(id, held)| (*id, held.attempt))
            .collect();
        if held.is_empty() {
            continue;
        }
        let (ids, attempts): (Vec<i64>, Vec<i32>) = held.iter().copied().unzip();
        let _working = core.db().working();
        let renewed = async {
            // (a reserved connection, or the API's when the running jobs hold them all)
            let client = tokio::time::timeout(WAIT, core.db().for_jobs())
                .await
                .map_err(|_| anyhow::anyhow!("no connection was free"))?
                .map_err(crate::db::describe_pool_error)?;
            let rows = client
                .query(
                    &format!(
                        "UPDATE _slonbase.jobs AS j
                         SET locked_until = now() + interval '{LEASE_SECONDS} seconds'
                         FROM unnest($1::bigint[], $2::int[]) AS held(id, attempt)
                         WHERE j.id = held.id AND j.attempt = held.attempt
                           AND j.locked_by = $3 AND j.state = 'running'
                         RETURNING j.id"
                    ),
                    &[&ids, &attempts, &instance],
                )
                .await?;
            anyhow::Ok(rows.iter().map(|r| r.get::<_, i64>(0)).collect::<Vec<_>>())
        };
        match renewed.await {
            // a job that wasn't renewed was taken over (or ended elsewhere): this run no longer
            // holds it
            Ok(renewed) => {
                let running = core.queue.running.lock().expect("running jobs lock");
                for (id, h) in running.iter() {
                    if held.contains(&(*id, h.attempt))
                        && !renewed.contains(id)
                        && !h.lease_lost.swap(true, Ordering::Relaxed)
                    {
                        tracing::warn!(job = id, "a job's lease was taken over by another attempt");
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %format!("{err:#}"), "failed to renew the leases of the running jobs");
            }
        }
    }
}

/// Records how a run ended. `None` when it couldn't be recorded (to be tried again), otherwise
/// whether the job was updated: `false` when its lease was taken over by another attempt.
async fn finish(
    core: &Core,
    job: &Job,
    instance: &str,
    result: &Result<(), Failure>,
) -> Option<bool> {
    let done = async {
        let client = core
            .db()
            .for_jobs()
            .await
            .map_err(crate::db::describe_pool_error)?;
        let rows =
            match result {
                Ok(()) => {
                    client
                        .execute(
                            "UPDATE _slonbase.jobs SET state = 'done', finished = now(), error = ''
                         WHERE id = $1 AND locked_by = $2 AND attempt = $3
                           AND state = 'running'",
                            &[&job.id, &instance, &job.attempt],
                        )
                        .await?
                }
                // tried again later, waiting longer each time
                Err(failure) if retries(job, failure) => {
                    let wait = match failure.retry_in {
                        Some(wait) => wait.as_secs().clamp(1, 3600) as i64,
                        None => 30i64
                            .saturating_mul(1 << (job.attempt - 1).clamp(0, 10))
                            .min(300),
                    };
                    client
                        .execute(
                            &format!(
                                "UPDATE _slonbase.jobs
                             SET state = 'queued', locked_by = NULL, locked_until = NULL,
                                 error = $3, run_after = now() + interval '{wait} seconds'
                             WHERE id = $1 AND locked_by = $2 AND attempt = $4
                               AND state = 'running'"
                            ),
                            &[&job.id, &instance, &short(&failure.message), &job.attempt],
                        )
                        .await?
                }
                Err(failure) => client
                    .execute(
                        "UPDATE _slonbase.jobs SET state = 'failed', finished = now(), error = $3
                         WHERE id = $1 AND locked_by = $2 AND attempt = $4
                           AND state = 'running'",
                        &[&job.id, &instance, &short(&failure.message), &job.attempt],
                    )
                    .await?,
            };
        if rows == 0 {
            tracing::warn!(
                job = job.id,
                attempt = job.attempt,
                "a job's end was not recorded: its lease was taken over"
            );
        }
        anyhow::Ok(rows == 1)
    };
    match done.await {
        Ok(updated) => Some(updated),
        Err(err) => {
            tracing::warn!(job = job.id, error = %format!("{err:#}"), "failed to record a job's end");
            None
        }
    }
}

/// A failure's message as stored: at most 4000 characters, and without NUL (PostgreSQL refuses
/// it in text, so a message with one could never be recorded).
pub(crate) fn short(message: &str) -> String {
    message.chars().filter(|c| *c != '\0').take(4000).collect()
}

/// Deletes the jobs that finished more than a week ago.
pub(crate) async fn prune(core: &Core) -> Result<()> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    client
        .execute(
            &format!(
                "DELETE FROM _slonbase.jobs
                 WHERE state IN ('done', 'failed') AND finished < now() - interval '{KEEP_DAYS} days'"
            ),
            &[],
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Job, outcome, short};
    use crate::services::Failure;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn job(attempt: i32, max_attempts: i32) -> Job {
        Job {
            id: 1,
            kind: "x".into(),
            reference: String::new(),
            payload: serde_json::json!({}),
            attempt,
            max_attempts,
            lease_lost: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn a_run_ends_ok_retried_or_failed() {
        assert_eq!(outcome(&job(1, 3), &Ok(())), "ok");
        let retry = Err(Failure::transient("later"));
        assert_eq!(outcome(&job(1, 3), &retry), "retried");
        assert_eq!(outcome(&job(3, 3), &retry), "failed", "no attempt left");
        assert_eq!(
            outcome(&job(1, 3), &Err(Failure::permanent("no"))),
            "failed"
        );
    }

    #[test]
    fn a_claim_that_panics_is_no_longer_counted() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let count = AtomicUsize::new(0);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _claiming = super::Claiming::new(&count);
            assert_eq!(count.load(Ordering::SeqCst), 1);
            panic!("the claim failed");
        }));
        assert!(panicked.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_stored_message_has_no_nul_and_is_at_most_4000_characters() {
        assert_eq!(short("it failed"), "it failed");
        assert_eq!(short("bad\0 byte\0"), "bad byte");
        let long = format!("{}\0{}", "a".repeat(3999), "b".repeat(10));
        assert_eq!(short(&long).chars().count(), 4000);
        assert!(!short(&long).contains('\0'));
    }
}

#[cfg(test)]
mod short_tests {
    #[test]
    fn a_recorded_message_has_no_nul_and_is_cut() {
        assert_eq!(super::short("a\0b"), "ab");
        assert_eq!(super::short(&"x".repeat(5000)).len(), 4000);
    }
}
