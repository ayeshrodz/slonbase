//! How a write to records starts: a pooled connection, and a transaction marked with the
//! origin of the work.

use deadpool_postgres::{Client, Transaction};

use crate::core::Core;
use crate::db::{NO_STATEMENT_TIMEOUT, describe_pool_error};
use crate::error::ApiError;

fn db_error(err: tokio_postgres::Error) -> ApiError {
    ApiError::internal(err.into())
}

/// A connection from the pool.
pub(crate) async fn pooled(core: &Core) -> Result<Client, ApiError> {
    core.db()
        .get()
        .await
        .map_err(|e| ApiError::internal(describe_pool_error(e)))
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
    let tx = client.transaction().await.map_err(db_error)?;
    crate::origin::mark(&tx).await.map_err(db_error)?;
    if !setup.is_empty() {
        tx.batch_execute(setup).await.map_err(db_error)?;
    }
    Ok(tx)
}
