//! A write to records as one unit of work: a pooled connection, a transaction marked with the
//! origin of the work, the commit, and what follows it (see [`RecordWrite`]).

use std::sync::Arc;

use deadpool_postgres::{Client, Transaction};
use futures_util::future::BoxFuture;

use crate::core::Core;
use crate::db::NO_STATEMENT_TIMEOUT;
use crate::error::ApiError;
use crate::ledger::Ledger;
use crate::passwords::{Busy, MAX_WAIT};
use crate::records::api::password_turn;
use crate::records::files::HeldFiles;
use crate::records::txtask::commit_error;

/// What the database calls of model hooks keep for one transaction, from one write to the next
/// (see [`lend`]).
#[derive(Clone, Default)]
pub(crate) struct HookWrites {
    /// What they did, to be acted on once the transaction has ended.
    pub(crate) ledger: Arc<std::sync::Mutex<Ledger>>,
    /// What they see of the collections and settings the transaction changed.
    #[cfg(feature = "js")]
    pub(crate) state: crate::js::LentState,
}

/// Takes what [`lend`] left in `writes`.
pub(crate) fn take_writes(writes: &HookWrites) -> Ledger {
    std::mem::take(&mut *writes.ledger.lock().unwrap_or_else(|e| e.into_inner()))
}

#[cfg(feature = "js")]
pub(crate) use crate::js::lend;

/// Without the JavaScript engine there are no database calls to run in the transaction.
#[cfg(not(feature = "js"))]
pub(crate) async fn lend<F: std::future::Future>(
    _core: &Arc<Core>,
    _tx: &Transaction<'_>,
    _writes: &HookWrites,
    work: F,
) -> F::Output {
    work.await
}

tokio::task_local! {
    /// Set while a write runs: what it starts has a connection held for it already.
    static INSIDE_WRITE: ();
}

/// Whether the caller runs inside a write (a hook of one, say).
pub(crate) fn inside_write() -> bool {
    INSIDE_WRITE.try_with(|()| ()).is_ok()
}

/// Runs `work` as part of a write (see [`inside_write`]).
pub(crate) fn within_write<F: std::future::Future>(
    work: F,
) -> impl std::future::Future<Output = F::Output> {
    INSIDE_WRITE.scope((), work)
}

/// A connection from the pool.
pub(crate) async fn pooled(core: &Core) -> Result<Client, ApiError> {
    core.db().get().await.map_err(ApiError::from)
}

/// Begins the transaction of a write and marks it with the origin of the change (see
/// [`crate::origin`]). With `unbounded`, the statements of the transaction are not cut short
/// by the statement timeout.
pub(crate) async fn begin(
    client: &mut Client,
    unbounded: bool,
) -> Result<Transaction<'_>, ApiError> {
    begin_with(client, if unbounded { NO_STATEMENT_TIMEOUT } else { "" }).await
}

/// [`begin`], running `setup` (SQL for the transaction's settings) right after the mark, in one
/// round trip when it isn't empty.
pub(crate) async fn begin_with<'c>(
    client: &'c mut Client,
    setup: &str,
) -> Result<Transaction<'c>, ApiError> {
    let tx = client.transaction().await?;
    crate::origin::mark(&tx).await?;
    if !setup.is_empty() {
        tx.batch_execute(setup).await?;
    }
    Ok(tx)
}

/// What a body returns: its work in the transaction, noting in the ledger what it did.
type Body<'a, T> = BoxFuture<'a, Result<T, ApiError>>;

/// Given to a body to tell the compiler that what it borrows (`'b`) outlives the transaction
/// (`'a`): a bound a closure can't state itself.
pub(crate) type Outlives<'a, 'b> = &'a &'b ();

/// One write to records, from the connection to what follows the commit. It takes a
/// connection, begins a transaction (see [`begin`]), runs the body of the write in it and
/// commits; the connection goes back to the pool, and only then does the [`Ledger`] act on the
/// outcome: the files removed or kept, the hooks run, the totals dropped, the readers woken.
/// A COMMIT that gets no answer (the connection failed) has an outcome that is not known: the
/// files stay, no hook is told, and the caller is told that it is not known (see
/// [`Ledger::apply_unknown`]).
///
/// A body that borrows from its caller is given as a closure returning a boxed future, as
/// `Transaction` borrows the connection it runs on. The closure takes a third parameter, which
/// it ignores (`|tx, ledger, _|`): see [`Outlives`].
pub(crate) struct RecordWrite<'c> {
    core: &'c Arc<Core>,
    ledger: Ledger,
    /// Whether the write may hash a password: it takes a turn before its connection.
    password: bool,
    /// Whether it waits for that turn no longer than [`MAX_WAIT`].
    bounded: bool,
    /// Whether the transaction runs without a statement timeout.
    unbounded: bool,
    /// Files stored before the write took its connection.
    staged: Option<HeldFiles>,
}

impl<'c> RecordWrite<'c> {
    /// A write whose failures are reported to the after-error hooks.
    pub(crate) fn new(core: &'c Arc<Core>) -> Self {
        Self {
            core,
            ledger: Ledger::with_hooks(),
            password: false,
            bounded: false,
            unbounded: false,
            staged: None,
        }
    }

    /// A write whose failure is not reported to the after-error hooks, and whose changes don't
    /// wake the realtime reader (see [`RecordWrite::run_then`]). Its changes still reach the
    /// after-success hooks, as the ledger is told of them once the commit has gone through.
    pub(crate) fn without_failure_report(core: &'c Arc<Core>) -> Self {
        Self {
            ledger: Ledger::default(),
            ..Self::new(core)
        }
    }

    /// Lifts the statement timeout for the whole transaction (a write that touches every
    /// record of a collection).
    pub(crate) fn unbounded(mut self) -> Self {
        self.unbounded = true;
        self
    }

    /// Takes a turn to write a password before the connection, and keeps it until the commit
    /// (see [`password_turn`]), when `may` (see `may_set_password`).
    pub(crate) fn sets_password(mut self, may: bool) -> Self {
        self.password = may;
        self
    }

    /// [`RecordWrite::sets_password`] for a save made in code, which waits for the turn no
    /// longer than [`MAX_WAIT`], and is then refused as busy: it may be on a thread that the
    /// writes ahead need for their hooks, and they would wait for each other.
    pub(crate) fn sets_password_from_code(mut self, sets: bool) -> Self {
        self.bounded = true;
        self.sets_password(sets)
    }

    async fn turn(&self) -> Result<Option<tokio::sync::SemaphorePermit<'c>>, ApiError> {
        let turn = password_turn(self.core, self.password);
        if !self.bounded {
            return turn.await;
        }
        tokio::time::timeout(MAX_WAIT, turn)
            .await
            .unwrap_or_else(|_| Err(Busy.into()))
    }

    /// Hands the write the files stored for it before it took its connection: they are removed
    /// if it fails, as its own are. Until the transaction has begun they are removed if the
    /// write is dropped.
    pub(crate) fn holding(mut self, files: HeldFiles) -> Self {
        self.staged = Some(files);
        self
    }

    /// Runs `body` on the connection as it is, in autocommit: without BEGIN and COMMIT, which
    /// would only add round trips to a write of one statement (and without marking the
    /// origin, which needs a transaction). Otherwise as [`RecordWrite::run`].
    pub(crate) async fn run_autocommit<'b, T, F>(mut self, body: F) -> Result<T, ApiError>
    where
        F: for<'a> FnOnce(&'a Client, &'a mut Ledger, Outlives<'a, 'b>) -> Body<'a, T>,
    {
        let outcome = async {
            let _turn = self.turn().await?;
            let client = pooled(self.core).await?;
            if let Some(staged) = self.staged.take() {
                self.ledger.stage(staged.hand_over());
            }
            within_write(body(&client, &mut self.ledger, &&())).await
        }
        .await;
        self.ledger.apply(self.core, outcome).await
    }

    /// Runs `body` in the write's transaction, commits, and applies the ledger to the outcome.
    pub(crate) async fn run<'b, T, F>(self, body: F) -> Result<T, ApiError>
    where
        F: for<'a> FnOnce(&'a Transaction<'a>, &'a mut Ledger, Outlives<'a, 'b>) -> Body<'a, T>,
    {
        self.run_then(body, |value, _| value).await
    }

    /// [`RecordWrite::run`], then `note` records in the ledger what the body returned, once the
    /// commit has succeeded. For a write whose effects are known only as a whole (a truncate):
    /// one that fails tells the after-error hooks nothing.
    pub(crate) async fn run_then<'b, T, R, F>(
        mut self,
        body: F,
        note: impl FnOnce(T, &mut Ledger) -> R,
    ) -> Result<R, ApiError>
    where
        F: for<'a> FnOnce(&'a Transaction<'a>, &'a mut Ledger, Outlives<'a, 'b>) -> Body<'a, T>,
    {
        let mut unknown = false;
        let outcome = async {
            let _turn = self.turn().await?;
            let mut client = pooled(self.core).await?;
            let tx = begin(&mut client, self.unbounded).await?;
            if let Some(staged) = self.staged.take() {
                self.ledger.stage(staged.hand_over());
            }
            let writes = HookWrites::default();
            let work = within_write(body(&tx, &mut self.ledger, &&()));
            let value = lend(self.core, &tx, &writes, work).await;
            // (whatever the outcome: a rollback removes the files they stored)
            self.ledger.append(take_writes(&writes));
            let value = value?;
            tx.commit().await.map_err(|e| {
                let (err, lost) = commit_error(e);
                unknown = lost;
                err
            })?;
            Ok(note(value, &mut self.ledger))
        }
        .await;
        if unknown {
            // (COMMIT was sent and no answer came: the records may be committed, so the files
            // they refer to stay, and nothing is announced as failed)
            let err = outcome.err().expect("a lost commit is an error");
            self.ledger.apply_unknown(self.core).await;
            return Err(err);
        }
        self.ledger.apply(self.core, outcome).await
    }
}
