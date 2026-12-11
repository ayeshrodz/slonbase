//! The database connections of one installation (the main one, or a project), split between
//! API requests and background jobs without opening more than `database.max_connections`.
//!
//! - **The API's pool** ([`Core::pool`](crate::core::Core::pool)) has `max_connections`
//!   less the reserve.
//! - **The reserve** (`database.job_connections`: 2 by default, 1 when `max_connections` is
//!   below 8) belongs to the job queue's workers while they work: while the jobs fit in it, a
//!   long job doesn't take a connection an API request needs, and a busy API doesn't make a
//!   job wait for one, beyond the requests that hold one of the reserve's when the workers
//!   start. (A job that needs more than the reserve: see [`JOB_WAIT`].)
//! - **While no worker works**, API requests use the reserve too, once their own pool is in
//!   use, so the API has every connection when there is nothing in the background.
//!
//! Both are ordinary pools of fixed size, so the two together can never open more than
//! `max_connections`, whatever the order of events. A job that finds the reserve held for
//! [`JOB_WAIT`] (another job's long statement, with fewer reserved connections than workers)
//! then takes whichever connection frees first, the reserve's or the API's, rather than fail.
//! A request whose own pool is in use waits likewise for either, while no worker works.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use deadpool_postgres::{Object, Pool, PoolError, Status, Timeouts};

/// How long a job waits for a connection of the reserve before it takes one of the API's.
pub const JOB_WAIT: Duration = Duration::from_secs(2);

pub struct Connections {
    /// The API's own connections (the same pool as `Core::pool`).
    api: Pool,
    /// The reserve, when there is one (set when the core is started).
    reserve: OnceLock<Pool>,
    /// Opens connections to PostgreSQL itself, past a pooler, when `database.listen_url` is set.
    direct: OnceLock<deadpool_postgres::Manager>,
    /// How many workers (and lease renewals) are working: while any is, the reserve is theirs.
    working: AtomicUsize,
    /// Told when the last worker stops, so requests waiting for a connection may take a
    /// reserved one again.
    idle: tokio::sync::Notify,
    /// Tests make ending the session of a killed transaction slow (milliseconds), to show that
    /// what waits for it does.
    #[doc(hidden)]
    pub slow_kill_ms: std::sync::atomic::AtomicU64,
    /// Tests make the connection of a killed transaction look like one a pooler gave to someone
    /// else (its recorded transaction start no longer matches), to show that it isn't ended.
    #[doc(hidden)]
    pub foreign_backend: std::sync::atomic::AtomicBool,
}

/// Held while a worker works: the reserve is the workers' until the last one is dropped.
pub struct Working<'a>(&'a Connections);

impl Drop for Working<'_> {
    fn drop(&mut self) {
        if self.0.working.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

impl Connections {
    pub(crate) fn new(api: Pool) -> Self {
        Self {
            api,
            reserve: OnceLock::new(),
            direct: OnceLock::new(),
            working: AtomicUsize::new(0),
            idle: tokio::sync::Notify::new(),
            slow_kill_ms: AtomicU64::new(0),
            foreign_backend: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Makes [`Connections::standalone`] connect here, to PostgreSQL itself (once).
    pub(crate) fn set_direct(&self, direct: deadpool_postgres::Manager) {
        let _ = self.direct.set(direct);
    }

    /// Gives the job queue a reserve of its own (once).
    pub(crate) fn set_reserve(&self, reserve: Pool) {
        let _ = self.reserve.set(reserve);
    }

    /// How many connections are reserved for background jobs (0: they use the API's).
    pub fn reserved(&self) -> usize {
        self.reserve.get().map_or(0, |r| r.status().max_size)
    }

    /// A connection: the job queue's way (see [`Connections::for_jobs`]) on a worker running
    /// a job, the API's otherwise.
    pub async fn get(&self) -> Result<Object, PoolError> {
        if crate::queue::on_worker() {
            return self.for_jobs().await;
        }
        let Some(reserve) = self.reserve.get() else {
            return self.api.get().await;
        };
        // the API's own first, then the reserve, without waiting for either
        match self.api.timeout_get(&now(&self.api)).await {
            Err(PoolError::Timeout(deadpool_postgres::TimeoutType::Wait)) => {}
            answer => return answer,
        }
        if !self.workers_busy()
            && let Ok(object) = reserve.timeout_get(&now(reserve)).await
            // (a worker that began meanwhile has it: it goes back to the reserve)
            && !self.workers_busy()
        {
            return Ok(object);
        }
        // both in use: whichever frees one first, the reserve's only while no worker works
        // (and when the last worker stops, the reserve is eligible again)
        let api = self.api.get();
        tokio::pin!(api);
        loop {
            let idle = self.idle.notified();
            tokio::pin!(idle);
            // (registered before looking, so a worker stopping meanwhile isn't missed)
            idle.as_mut().enable();
            if self.workers_busy() {
                tokio::select! {
                    biased;
                    answer = &mut api => return answer,
                    _ = &mut idle => {}
                }
            } else {
                tokio::select! {
                    biased;
                    answer = &mut api => return answer,
                    Ok(object) = reserve.get() => {
                        if !self.workers_busy() {
                            return Ok(object);
                        }
                    }
                }
            }
        }
    }

    /// A connection for the job queue: one of the reserve, or after [`JOB_WAIT`] without one,
    /// one of the API's. Public for tests.
    #[doc(hidden)]
    pub async fn for_jobs(&self) -> Result<Object, PoolError> {
        let Some(reserve) = self.reserve.get() else {
            return self.api.get().await;
        };
        let reserved = reserve.get();
        tokio::pin!(reserved);
        tokio::select! {
            answer = &mut reserved => return answer,
            _ = tokio::time::sleep(JOB_WAIT) => {}
        }
        // still none: whichever frees one first, the reserve or the API's pool
        tracing::debug!("every reserved connection is in use: a job may take one of the API's");
        tokio::select! {
            biased;
            answer = &mut reserved => answer,
            answer = self.api.get() => answer,
        }
    }

    /// Marks a worker as working until the returned guard is dropped. Public for tests.
    #[doc(hidden)]
    pub fn working(&self) -> Working<'_> {
        self.working.fetch_add(1, Ordering::SeqCst);
        Working(self)
    }

    fn workers_busy(&self) -> bool {
        self.working.load(Ordering::SeqCst) > 0
    }

    /// The API's pool and the reserve together, as one pool's status.
    pub fn status(&self) -> Status {
        let mut status = self.api.status();
        if let Some(reserve) = self.reserve.get() {
            let more = reserve.status();
            status.max_size += more.max_size;
            status.size += more.size;
            status.available += more.available;
            status.waiting += more.waiting;
        }
        status
    }

    /// Closes the connections that have been idle for `idle` or longer.
    pub(crate) fn release_idle(&self, idle: Duration) {
        self.api.retain(|_, metrics| metrics.last_used() < idle);
        if let Some(reserve) = self.reserve.get() {
            reserve.retain(|_, metrics| metrics.last_used() < idle);
        }
    }

    /// Closes the reserved connections nobody is using (the queue is empty).
    pub(crate) fn release_idle_reserve(&self) {
        if let Some(reserve) = self.reserve.get() {
            reserve.retain(|_, _| false);
        }
    }

    /// A new connection with the pool's settings that belongs to neither pool: for ending a
    /// session when both are full. It goes to the direct address when there is one: a pooler in
    /// front may be full too, by the very requests that wait. The caller bounds the time it
    /// takes, and drops it when done.
    pub(crate) async fn standalone(&self) -> Option<deadpool_postgres::ClientWrapper> {
        use deadpool::managed::Manager as _;
        match self.direct.get() {
            Some(direct) => direct.create().await.ok(),
            None => self.standalone_pooled().await,
        }
    }

    /// [`Connections::standalone`] through the pool's address, also when there is a direct one:
    /// for what the direct one's role may not do (end another role's session).
    pub(crate) async fn standalone_pooled(&self) -> Option<deadpool_postgres::ClientWrapper> {
        use deadpool::managed::Manager as _;
        self.api.manager().create().await.ok()
    }

    /// Whether [`Connections::standalone`] goes past the pooler.
    pub(crate) fn has_direct(&self) -> bool {
        self.direct.get().is_some()
    }

    /// Forgets the prepared statements of both pools' connections (a table or a type changed).
    pub(crate) fn clear_statements(&self) {
        self.api.manager().statement_caches.clear();
        if let Some(reserve) = self.reserve.get() {
            reserve.manager().statement_caches.clear();
        }
    }

    /// Closes both pools (a project that is stopped).
    pub(crate) fn close(&self) {
        self.api.close();
        if let Some(reserve) = self.reserve.get() {
            reserve.close();
        }
    }
}

/// The pool's own timeouts, without waiting for a connection to be free.
fn now(pool: &Pool) -> Timeouts {
    let mut timeouts = pool.timeouts();
    timeouts.wait = Some(Duration::ZERO);
    timeouts
}
