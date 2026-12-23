//! A transaction owned by a task of its own, which runs the jobs sent to it in order.

use std::sync::Arc;

use deadpool_postgres::Transaction;
use tokio::sync::{mpsc, oneshot};

use crate::core::Core;
use crate::db::describe_pool_error;
use crate::error::ApiError;
use crate::ledger::Ledger;

type TxJob =
    Box<dyn for<'a> FnOnce(&'a Transaction<'a>, &'a mut Ledger) -> BoxFuture<'a, ()> + Send>;
pub(crate) type BoxFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

enum TxMessage {
    Job(TxJob),
    Commit(oneshot::Sender<Result<(), ApiError>>),
}

/// A transaction owned by its own task, so that writes can run from code that can't hold
/// a borrow of the connection (request hooks of batches, JavaScript migrations).
#[derive(Clone)]
pub(crate) struct TxHandle {
    sender: mpsc::Sender<TxMessage>,
    /// Ends the transaction at once, and its connection with it (see [`TxHandle::kill`]).
    kill: Arc<tokio::sync::Notify>,
    /// Resolves when the task has ended, its connection settled (its sender is dropped then).
    ended: tokio::sync::watch::Receiver<()>,
    /// What the task knows of how it ended (see [`Progress`]).
    progress: Arc<Progress>,
}

/// What the transaction's task tells those who wait for it.
#[derive(Default)]
struct Progress {
    /// Set when the rollback is shown (see [`TxHandle::rollback_confirmed`]).
    confirmed: std::sync::atomic::AtomicBool,
    /// Set just before COMMIT is sent (see [`TxHandle::commit_sent`]).
    committing: std::sync::atomic::AtomicBool,
    /// Set when COMMIT was sent and the answer never came: the connection failed, or the
    /// transaction was killed while it waited (see [`TxHandle::commit_lost`]).
    commit_lost: std::sync::atomic::AtomicBool,
}

/// The jobs of a [`TxHandle`] to a transaction its owner keeps (see [`TxHandle::lent`]).
#[cfg(feature = "js")]
pub(crate) struct Lent(mpsc::Receiver<TxMessage>);

#[cfg(feature = "js")]
impl Lent {
    /// Runs `work`, and meanwhile the jobs sent to the handle, on `tx`.
    pub(crate) async fn serve<F: std::future::Future>(
        mut self,
        tx: &Transaction<'_>,
        work: F,
    ) -> F::Output {
        use futures_util::StreamExt;
        use futures_util::stream::FuturesUnordered;
        let mut running: FuturesUnordered<BoxFuture<'_, ()>> = FuturesUnordered::new();
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                biased;
                // (only the owner commits)
                Some(message) = self.0.recv() => {
                    if let TxMessage::Job(job) = message {
                        running.push(Box::pin(async move {
                            let mut effects = Ledger::default();
                            job(tx, &mut effects).await;
                        }));
                    }
                }
                Some(()) = running.next() => {}
                output = &mut work => return output,
            }
        }
    }
}

/// Whether a transaction's commit is left unknown, readable after its handles are gone.
#[derive(Clone)]
pub(crate) struct CommitWatch(Arc<Progress>);

impl CommitWatch {
    /// True when COMMIT was sent and no answer came (not a rejection by the server): the rows
    /// may have been committed, so what they refer to (files) is left alone.
    pub(crate) fn lost(&self) -> bool {
        self.0.commit_lost.load(std::sync::atomic::Ordering::SeqCst)
    }
}

fn transaction_gone() -> ApiError {
    ApiError::internal(anyhow::anyhow!("the transaction ended early"))
}

impl TxHandle {
    /// Starts the task owning a new transaction. Without a commit, the transaction rolls
    /// back when the handles are dropped (or the task is aborted).
    pub(crate) fn start(
        core: &Arc<Core>,
    ) -> (
        TxHandle,
        Arc<tokio::sync::Mutex<Ledger>>,
        tokio::task::JoinHandle<()>,
    ) {
        Self::start_holding(core, None)
    }

    /// [`TxHandle::start`] for a transaction that may have to be [killed](TxHandle::kill) while a
    /// statement is running: its connection's process is known, to be ended on the server.
    pub(crate) fn start_killable(
        core: &Arc<Core>,
    ) -> (
        TxHandle,
        Arc<tokio::sync::Mutex<Ledger>>,
        tokio::task::JoinHandle<()>,
    ) {
        Self::start_inner(core, None, true)
    }

    /// [`TxHandle::start`], keeping `held` (a lock, say) until the transaction's task ends:
    /// it is released after the commit or the rollback, even when the caller is gone by then.
    pub(crate) fn start_holding(
        core: &Arc<Core>,
        held: Option<Box<dyn std::any::Any + Send>>,
    ) -> (
        TxHandle,
        Arc<tokio::sync::Mutex<Ledger>>,
        tokio::task::JoinHandle<()>,
    ) {
        Self::start_inner(core, held, false)
    }

    fn start_inner(
        core: &Arc<Core>,
        held: Option<Box<dyn std::any::Any + Send>>,
        killable: bool,
    ) -> (
        TxHandle,
        Arc<tokio::sync::Mutex<Ledger>>,
        tokio::task::JoinHandle<()>,
    ) {
        let effects = Arc::new(tokio::sync::Mutex::new(Ledger::with_hooks()));
        let (sender, receiver) = mpsc::channel(1);
        // (the transaction's task is the caller's work: it writes under the same chain)
        let kill = Arc::new(tokio::sync::Notify::new());
        let (ended_by, ended) = tokio::sync::watch::channel(());
        let progress = Arc::new(Progress::default());
        let work = run_transaction(
            core.clone(),
            receiver,
            effects.clone(),
            kill.clone(),
            killable,
            progress.clone(),
            ended_by,
        );
        let work = async move {
            work.await;
            drop(held);
        };
        // (and at the same depth of nested handlers, see [`crate::nest`])
        let work = crate::nest::scope(crate::nest::current(), work);
        let work = crate::origin::scope_actor(crate::origin::actor(), work);
        let work = crate::origin::carry(work);
        let worker = match crate::origin::current() {
            Some(chain) => tokio::spawn(crate::origin::scope(chain, work)),
            None => tokio::spawn(work),
        };
        (
            TxHandle {
                sender,
                kill,
                ended,
                progress,
            },
            effects,
            worker,
        )
    }

    /// A handle to a transaction that stays with its owner, who runs the jobs sent to it with
    /// [`Lent::serve`]. It can't be committed or killed through the handle.
    #[cfg(feature = "js")]
    pub(crate) fn lent() -> (TxHandle, Lent) {
        let (sender, receiver) = mpsc::channel(1);
        let (_, ended) = tokio::sync::watch::channel(());
        let handle = TxHandle {
            sender,
            kill: Arc::default(),
            ended,
            progress: Arc::default(),
        };
        (handle, Lent(receiver))
    }

    /// Runs `f` in the transaction and returns its result.
    pub(crate) async fn run<T, F>(&self, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a Transaction<'a>,
                &'a mut Ledger,
            ) -> BoxFuture<'a, Result<T, ApiError>>
            + Send
            + 'static,
    {
        let (reply, result) = oneshot::channel();
        let job: TxJob = Box::new(move |tx, effects| {
            Box::pin(async move {
                let _ = reply.send(f(tx, effects).await);
            })
        });
        self.sender
            .send(TxMessage::Job(job))
            .await
            .map_err(|_| transaction_gone())?;
        result.await.map_err(|_| transaction_gone())?
    }

    pub(crate) async fn commit(&self) -> Result<(), ApiError> {
        let (reply, result) = oneshot::channel();
        self.sender
            .send(TxMessage::Commit(reply))
            .await
            .map_err(|_| transaction_gone())?;
        result.await.map_err(|_| transaction_gone())?
    }

    /// Ends the transaction now, without waiting for the statement it runs: the task drops it
    /// (a rollback), has the server end the connection's process, and doesn't give the
    /// connection back to the pool. The task has ended when its join handle does.
    pub(crate) fn kill(&self) {
        self.kill.notify_one();
    }

    /// True once the task showed that the transaction is rolled back: its session is gone from
    /// the server, or it never had one. False until then, and after a kill whose termination
    /// couldn't be confirmed (the server rolls it back when the running statement returns).
    /// True once COMMIT was (about to be) sent: what a kill after that leaves is not known.
    pub(crate) fn commit_sent(&self) -> bool {
        self.progress
            .committing
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A way to know, once the handle is dropped (a handle kept alive would keep the transaction
    /// open), whether the commit is left unknown.
    pub(crate) fn commit_watch(&self) -> CommitWatch {
        CommitWatch(self.progress.clone())
    }

    pub(crate) fn rollback_confirmed(&self) -> bool {
        self.progress
            .confirmed
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Waits, for `limit` at most, until the task has ended (after a [kill](TxHandle::kill): the
    /// server has been told to end the session and the connection is out of the pool).
    pub(crate) async fn ended(&self, limit: std::time::Duration) -> bool {
        let mut ended = self.ended.clone();
        // (the sender is dropped when the task ends, which is an error here)
        tokio::time::timeout(limit, ended.changed()).await.is_ok()
    }
}

/// Owns the connection and transaction and runs the jobs sent to it, in order.
/// Ends with a commit, or rolls back when the handles are dropped without one.
async fn run_transaction(
    core: Arc<Core>,
    mut jobs: mpsc::Receiver<TxMessage>,
    effects: Arc<tokio::sync::Mutex<Ledger>>,
    kill: Arc<tokio::sync::Notify>,
    killable: bool,
    progress: Arc<Progress>,
    _ended_by: tokio::sync::watch::Sender<()>,
) {
    use std::sync::atomic::Ordering::SeqCst;
    // (every step answers to a kill, from the first: the connection may not come at all)
    let mut client = tokio::select! {
        biased;
        _ = kill.notified() => {
            // (no connection, so no transaction to roll back)
            progress.confirmed.store(true, SeqCst);
            return;
        }
        client = core.db().get() => match client {
            Ok(client) => client,
            Err(e) => {
                progress.confirmed.store(true, SeqCst);
                return fail_all(jobs, ApiError::internal(describe_pool_error(e)), &kill).await;
            }
        },
    };
    let (killed, pid) = 'run: {
        let started = tokio::select! {
            biased;
            _ = kill.notified() => None,
            started = async {
                let tx = super::unit::begin(&mut client, false).await?;
                // (the process and when this transaction started on it: behind a pooler in
                // transaction mode the process may serve another client by the time it is ended)
                let pid: Option<(i32, String)> = if killable {
                    tx.query_one(
                        "SELECT pg_backend_pid(), extract(epoch from transaction_timestamp())::text",
                        &[],
                    )
                    .await
                    .ok()
                    .map(|row| (row.get(0), row.get(1)))
                } else {
                    None
                };
                Ok::<_, ApiError>((tx, pid))
            } => Some(started),
        };
        let (tx, pid) = match started {
            Some(Ok(started)) => started,
            Some(Err(error)) => {
                progress.confirmed.store(true, SeqCst);
                return fail_all(jobs, error, &kill).await;
            }
            // (killed while starting: the connection goes, with whatever it was doing)
            None => break 'run (true, None),
        };
        // (held, not dropped, when the transaction is killed: dropping it would queue a ROLLBACK,
        // which could end the transaction before the process is ended, and a pooler in
        // transaction mode could then give the process to another client. Kept open, the process
        // stays this transaction's until it is ended or the connection is closed)
        let mut tx = Some(tx);
        let killed = loop {
            let message = tokio::select! {
                biased;
                _ = kill.notified() => break true,
                message = jobs.recv() => message,
            };
            match message {
                Some(TxMessage::Job(job)) => {
                    let mut effects = effects.lock().await;
                    let ran = tokio::select! {
                        biased;
                        _ = kill.notified() => break true,
                        ran = run_job(tx.as_ref().expect("transaction"), job, &mut effects, &mut jobs) => ran,
                    };
                    if let Some(reply) = ran {
                        match commit(tx.take().expect("transaction"), &kill, &progress).await {
                            Some(done) => {
                                let _ = reply.send(done);
                                return;
                            }
                            None => break true,
                        }
                    }
                }
                Some(TxMessage::Commit(reply)) => {
                    match commit(tx.take().expect("transaction"), &kill, &progress).await {
                        Some(done) => {
                            let _ = reply.send(done);
                            return;
                        }
                        None => break true,
                    }
                }
                None => break false,
            }
        };
        if killed {
            // (no ROLLBACK is sent for it: the process is ended, or the connection closed)
            std::mem::forget(tx);
        }
        (killed, pid)
    };
    if killed {
        // (a connection whose statement may still be running isn't for the next request: it is
        // out of the pool before the server is asked to end it, which takes a while)
        let detached = deadpool_postgres::Object::take(client);
        // (never once COMMIT was sent: it may be finished by now, and a pooler may have given the
        // process to someone else between looking at it and ending it. The connection is just
        // dropped, the outcome is not known, and the server finishes or rolls back on its own)
        if !progress.committing.load(SeqCst) {
            progress
                .confirmed
                .store(end_process(&core, pid).await, SeqCst);
        }
        drop(detached);
    }
}

/// COMMIT, which answers to a kill like every other step: `None` when the transaction was
/// killed while it waited (a deferred trigger waiting for a lock, say), whose connection is then
/// dropped (its session is not ended), and whose outcome is not known.
async fn commit(
    tx: Transaction<'_>,
    kill: &tokio::sync::Notify,
    progress: &Progress,
) -> Option<Result<(), ApiError>> {
    use std::sync::atomic::Ordering::SeqCst;
    progress.committing.store(true, SeqCst);
    let done = tokio::select! {
        biased;
        _ = kill.notified() => {
            progress.commit_lost.store(true, SeqCst);
            return None;
        }
        done = tx.commit() => done,
    };
    Some(done.map_err(|e| {
        let (err, lost) = commit_error(e);
        if lost {
            progress.commit_lost.store(true, SeqCst);
        }
        err
    }))
}

/// Whether a failed COMMIT may have committed (see [`commit_error`]).
pub(crate) fn commit_outcome_unknown(e: &tokio_postgres::Error) -> bool {
    !e.as_db_error()
        .is_some_and(|db| !session_ended(db.code(), db.severity(), db.parsed_severity()))
}

/// The error of a COMMIT that failed, and whether its outcome is not known: the server refused
/// it (and rolled back) when it answered with an ordinary error; otherwise the connection failed
/// after COMMIT may have been sent, or the answer says that the session or the server went away
/// (see [`session_ended`]), and the transaction may have committed.
pub(crate) fn commit_error(e: tokio_postgres::Error) -> (ApiError, bool) {
    if !commit_outcome_unknown(&e) {
        return (ApiError::internal(e.into()), false);
    }
    // (said as it is: the caller is told that the outcome is not known)
    let err = ApiError::new(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        format!(
            "The connection failed while the transaction was being committed, and whether \
             it was committed is not known ({e})."
        ),
    );
    (err, true)
}

/// Whether an error the server (or a pooler in front of it) sent says that the session ended,
/// which is not an answer to COMMIT: the transaction may have committed before it. That is a
/// connection exception (class 08, such as the 08P01 a pooler sends when it loses its backend),
/// the shutdown of the server (57P01 admin shutdown, 57P02 crash shutdown, 57P03 not accepting
/// connections), or any error of severity FATAL or PANIC, which end the session. An error the
/// server answers COMMIT with while the session goes on (a deferred constraint, a failed
/// serialization) is a refusal, and the transaction was rolled back.
/// The severity is taken from the nonlocalized field (`parsed`) when the server sent it, as the
/// text in `severity` is translated (`lc_messages`); the text is read only when it is missing
/// (before PostgreSQL 9.6).
fn session_ended(
    code: &tokio_postgres::error::SqlState,
    severity: &str,
    parsed: Option<tokio_postgres::error::Severity>,
) -> bool {
    use tokio_postgres::error::Severity;
    let fatal = match parsed {
        Some(parsed) => matches!(parsed, Severity::Fatal | Severity::Panic),
        None => matches!(severity, "FATAL" | "PANIC"),
    };
    let code = code.code();
    code.starts_with("08") || matches!(code, "57P01" | "57P02" | "57P03") || fatal
}

/// Has the server end the process of a connection whose transaction was killed, from another
/// connection that isn't one of the pools', and waits until `pg_stat_activity` no longer shows
/// the transaction: true then, so the transaction is rolled back. Only a process that still runs
/// this very transaction (`pid` and the time it started) is ended: behind a pooler in transaction
/// mode it may serve someone else by now, and is left alone. False when that couldn't be shown
/// in 2 s (no connection could be made, the process isn't running the transaction any more, the
/// terminate refused, the session still there): the server then ends the session when its
/// statement is done, and rolls the transaction back.
async fn end_process(core: &Core, pid: Option<(i32, String)>) -> bool {
    let Some((pid, mut started)) = pid else {
        return false;
    };
    if core
        .db()
        .foreign_backend
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        started = "0".into();
    }
    let slow = core
        .db()
        .slow_kill_ms
        .load(std::sync::atomic::Ordering::Relaxed);
    if slow > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(slow)).await;
    }
    const THIS_TRANSACTION: &str = "pid = $1 AND extract(epoch from xact_start)::text = $2";
    // (how many processes run the transaction, and whether the terminate was sent to them)
    let terminate = async |client: &deadpool_postgres::ClientWrapper| {
        let row = client
            .query_one(
                &format!(
                    "SELECT count(*), coalesce(bool_or(pg_terminate_backend(pid)), false)
                     FROM pg_stat_activity WHERE {THIS_TRANSACTION}"
                ),
                &[&pid, &started],
            )
            .await
            .ok()?;
        Some((row.get::<_, i64>(0), row.get::<_, bool>(1)))
    };
    let gone = async {
        // (a connection of its own: the pools may be in use, by the very requests that wait)
        // (a direct connection that can't be opened is tried through the pool's address too)
        let direct = core.db().standalone().await;
        let mut ended = match &direct {
            Some(client) => terminate(client).await,
            None => None,
        };
        let mut client = direct;
        // the direct connection's role may not see the pooled one's session (another role's
        // transaction start is hidden from it) or end it: through the pool's address then, as
        // without one
        if core.db().has_direct() && !matches!(ended, Some((running, true)) if running > 0) {
            client = core.db().standalone_pooled().await;
            ended = match &client {
                Some(client) => terminate(client).await,
                None => None,
            };
        }
        let client = client?;
        let (running, _) = ended?;
        // (none: the process runs something else now, or the transaction is over; not shown)
        if running == 0 {
            return None;
        }
        loop {
            let there = client
                .query_opt(
                    &format!("SELECT 1 FROM pg_stat_activity WHERE {THIS_TRANSACTION}"),
                    &[&pid, &started],
                )
                .await
                .ok()?;
            if there.is_none() {
                return Some(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    };
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), gone).await,
        Ok(Some(()))
    )
}

/// Runs `job`. While it runs, jobs that arrive are run too, on the same transaction, each with
/// effects of its own: the job may be waiting for a handler (a model hook of a record it saves)
/// whose database calls are part of this transaction, and would otherwise wait for it in turn.
/// A commit that arrives meanwhile is handed back, to run once the jobs are done.
async fn run_job(
    tx: &Transaction<'_>,
    job: TxJob,
    effects: &mut Ledger,
    jobs: &mut mpsc::Receiver<TxMessage>,
) -> Option<oneshot::Sender<Result<(), ApiError>>> {
    use futures_util::StreamExt;
    use futures_util::stream::FuturesUnordered;
    let mut running: FuturesUnordered<BoxFuture<'_, ()>> = FuturesUnordered::new();
    running.push(job(tx, effects));
    let mut commit = None;
    while !running.is_empty() {
        tokio::select! {
            Some(()) = running.next() => {}
            Some(message) = jobs.recv() => match message {
                TxMessage::Job(nested) => running.push(Box::pin(async move {
                    let mut effects = Ledger::default();
                    nested(tx, &mut effects).await;
                })),
                TxMessage::Commit(reply) => commit = Some(reply),
            },
        }
    }
    commit
}

/// Answers every message with `error` (the transaction couldn't start).
async fn fail_all(
    mut jobs: mpsc::Receiver<TxMessage>,
    error: ApiError,
    kill: &tokio::sync::Notify,
) {
    tracing::warn!("transaction: {}", error.message);
    loop {
        // (a kill ends it: whoever waits for the task isn't kept by senders that stay open)
        let message = tokio::select! {
            biased;
            _ = kill.notified() => return,
            message = jobs.recv() => message,
        };
        let Some(message) = message else { return };
        // a job's reply sender is dropped with it, which reports the failure
        if let TxMessage::Commit(reply) = message {
            let _ = reply.send(Err(ApiError::internal(anyhow::anyhow!(
                "the transaction couldn't start"
            ))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::session_ended;
    use tokio_postgres::error::{Severity, SqlState};

    #[test]
    fn an_error_that_ends_the_session_leaves_the_outcome_of_a_commit_unknown() {
        for (code, severity) in [
            // (a pooler that lost its backend)
            ("08P01", "FATAL"),
            ("08006", "ERROR"),
            ("08003", "ERROR"),
            ("57P01", "FATAL"),
            ("57P02", "FATAL"),
            ("57P03", "FATAL"),
            // (any fatal error ends the session; the text is read when the server sent no
            // nonlocalized severity)
            ("XX000", "FATAL"),
            ("XX000", "PANIC"),
        ] {
            assert!(
                session_ended(&SqlState::from_code(code), severity, None),
                "{code} {severity}"
            );
        }
    }

    #[test]
    fn the_nonlocalized_severity_decides_when_the_text_is_translated() {
        let code = SqlState::from_code("XX000");
        // (a message in another language: the text names no severity this knows)
        assert!(session_ended(&code, "FATALE", Some(Severity::Fatal)));
        assert!(session_ended(&code, "PÂNICO", Some(Severity::Panic)));
        assert!(!session_ended(&code, "FEHLER", Some(Severity::Error)));
        // (it is what the server says that counts, not the text)
        assert!(!session_ended(&code, "FATAL", Some(Severity::Error)));
    }

    #[test]
    fn a_refusal_of_a_commit_is_a_known_failure() {
        for code in [
            "23505", "23503", "40001", "40P01", "57014", "53100", "P0001",
        ] {
            assert!(
                !session_ended(&SqlState::from_code(code), "ERROR", Some(Severity::Error)),
                "{code}"
            );
            assert!(
                !session_ended(&SqlState::from_code(code), "ERROR", None),
                "{code}"
            );
        }
    }
}
