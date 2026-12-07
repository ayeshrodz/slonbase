//! A transaction owned by a task of its own, which runs the jobs sent to it in order.

use std::sync::Arc;

use deadpool_postgres::Transaction;
use tokio::sync::{mpsc, oneshot};

use super::api::FileEffects;
use crate::core::Core;
use crate::db::describe_pool_error;
use crate::error::ApiError;

type TxJob =
    Box<dyn for<'a> FnOnce(&'a Transaction<'a>, &'a mut FileEffects) -> BoxFuture<'a, ()> + Send>;
pub(crate) type BoxFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

enum TxMessage {
    Job(TxJob),
    Commit(oneshot::Sender<Result<(), ApiError>>),
}

/// A transaction owned by its own task, so that writes can run from code that can't hold
/// a borrow of the connection (request hooks of batches, JavaScript migrations).
#[derive(Clone)]
pub(crate) struct TxHandle(mpsc::Sender<TxMessage>);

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
        Arc<tokio::sync::Mutex<FileEffects>>,
        tokio::task::JoinHandle<()>,
    ) {
        Self::start_holding(core, None)
    }

    /// [`TxHandle::start`], keeping `held` (a lock, say) until the transaction's task ends:
    /// it is released after the commit or the rollback, even when the caller is gone by then.
    pub(crate) fn start_holding(
        core: &Arc<Core>,
        held: Option<Box<dyn std::any::Any + Send>>,
    ) -> (
        TxHandle,
        Arc<tokio::sync::Mutex<FileEffects>>,
        tokio::task::JoinHandle<()>,
    ) {
        let effects = Arc::new(tokio::sync::Mutex::new(FileEffects::default()));
        let (sender, receiver) = mpsc::channel(1);
        // (the transaction's task is the caller's work: it writes under the same chain)
        let work = run_transaction(core.clone(), receiver, effects.clone());
        let work = async move {
            work.await;
            drop(held);
        };
        // (and at the same depth of nested handlers, see [`crate::nest`])
        let work = crate::nest::scope(crate::nest::current(), work);
        let worker = match crate::origin::current() {
            Some(chain) => tokio::spawn(crate::origin::scope(chain, work)),
            None => tokio::spawn(work),
        };
        (TxHandle(sender), effects, worker)
    }

    /// Runs `f` in the transaction and returns its result.
    pub(crate) async fn run<T, F>(&self, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a Transaction<'a>,
                &'a mut FileEffects,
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
        self.0
            .send(TxMessage::Job(job))
            .await
            .map_err(|_| transaction_gone())?;
        result.await.map_err(|_| transaction_gone())?
    }

    pub(crate) async fn commit(&self) -> Result<(), ApiError> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(TxMessage::Commit(reply))
            .await
            .map_err(|_| transaction_gone())?;
        result.await.map_err(|_| transaction_gone())?
    }
}

/// Owns the connection and transaction and runs the jobs sent to it, in order.
/// Ends with a commit, or rolls back when the handles are dropped without one.
async fn run_transaction(
    core: Arc<Core>,
    mut jobs: mpsc::Receiver<TxMessage>,
    effects: Arc<tokio::sync::Mutex<FileEffects>>,
) {
    let mut client = match core.db().get().await {
        Ok(client) => client,
        Err(e) => return fail_all(jobs, ApiError::internal(describe_pool_error(e))).await,
    };
    let tx = match client.transaction().await {
        Ok(tx) => tx,
        Err(e) => return fail_all(jobs, ApiError::internal(e.into())).await,
    };
    if let Err(e) = crate::origin::mark(&tx).await {
        return fail_all(jobs, ApiError::internal(e.into())).await;
    }
    while let Some(message) = jobs.recv().await {
        match message {
            TxMessage::Job(job) => {
                let mut effects = effects.lock().await;
                if let Some(reply) = run_job(&tx, job, &mut effects, &mut jobs).await {
                    let _ = reply.send(tx.commit().await.map_err(|e| ApiError::internal(e.into())));
                    return;
                }
            }
            TxMessage::Commit(reply) => {
                let _ = reply.send(tx.commit().await.map_err(|e| ApiError::internal(e.into())));
                return;
            }
        }
    }
}

/// Runs `job`. While it runs, jobs that arrive are run too, on the same transaction, each with
/// effects of its own: the job may be waiting for a handler (a model hook of a record it saves)
/// whose database calls are part of this transaction, and would otherwise wait for it in turn.
/// A commit that arrives meanwhile is handed back, to run once the jobs are done.
async fn run_job(
    tx: &Transaction<'_>,
    job: TxJob,
    effects: &mut FileEffects,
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
                    let mut effects = FileEffects::default();
                    nested(tx, &mut effects).await;
                })),
                TxMessage::Commit(reply) => commit = Some(reply),
            },
        }
    }
    commit
}

/// Answers every message with `error` (the transaction couldn't start).
async fn fail_all(mut jobs: mpsc::Receiver<TxMessage>, error: ApiError) {
    tracing::warn!("transaction: {}", error.message);
    while let Some(message) = jobs.recv().await {
        // a job's reply sender is dropped with it, which reports the failure
        if let TxMessage::Commit(reply) = message {
            let _ = reply.send(Err(ApiError::internal(anyhow::anyhow!(
                "the transaction couldn't start"
            ))));
        }
    }
}
