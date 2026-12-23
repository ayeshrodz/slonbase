//! What the API answers for a database error: a concurrent change that PostgreSQL gave up on
//! can be retried, a statement cut short is not the server's fault, and any other error is a 500.

mod common;

use axum::http::StatusCode;
use common::*;
use deadpool_postgres::PoolError;
use slonbase::error::ApiError;
use tokio_postgres::error::SqlState;

const RETRY: &str =
    "The database could not complete this request because of a concurrent change; try again.";

async fn prepared() -> Option<(TestDb, deadpool_postgres::Pool)> {
    let tdb = TestDb::create().await?;
    let pool = tdb.pool();
    pool.get()
        .await
        .unwrap()
        .batch_execute(
            "CREATE TABLE t (id int PRIMARY KEY, n int NOT NULL);
             INSERT INTO t VALUES (1, 0), (2, 0)",
        )
        .await
        .unwrap();
    Some((tdb, pool))
}

fn code(err: &tokio_postgres::Error) -> &SqlState {
    err.code().expect("a database error")
}

#[tokio::test]
async fn a_serialization_failure_can_be_retried() {
    let Some((tdb, pool)) = prepared().await else {
        return;
    };
    let (a, b) = (pool.get().await.unwrap(), pool.get().await.unwrap());
    a.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT sum(n) FROM t")
        .await
        .unwrap();
    b.batch_execute("BEGIN ISOLATION LEVEL SERIALIZABLE; SELECT sum(n) FROM t; UPDATE t SET n = 1 WHERE id = 1; COMMIT")
        .await
        .unwrap();
    let err = a
        .batch_execute("UPDATE t SET n = 1 WHERE id = 1")
        .await
        .unwrap_err();
    assert_eq!(code(&err), &SqlState::T_R_SERIALIZATION_FAILURE);
    let api = ApiError::from(err);
    assert_eq!(api.status, StatusCode::CONFLICT);
    assert_eq!(api.message, RETRY);
    assert!(api.details.is_some());
    drop((a, b));
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_deadlock_can_be_retried() {
    let Some((tdb, pool)) = prepared().await else {
        return;
    };
    let (a, b) = (pool.get().await.unwrap(), pool.get().await.unwrap());
    a.batch_execute("BEGIN; UPDATE t SET n = 1 WHERE id = 1")
        .await
        .unwrap();
    b.batch_execute("BEGIN; UPDATE t SET n = 1 WHERE id = 2")
        .await
        .unwrap();
    // each waits for the row the other holds: PostgreSQL ends one of them
    let (ra, rb) = tokio::join!(
        a.batch_execute("UPDATE t SET n = 2 WHERE id = 2"),
        b.batch_execute("UPDATE t SET n = 2 WHERE id = 1"),
    );
    let err = ra.err().or(rb.err()).expect("one of them is the victim");
    assert_eq!(code(&err), &SqlState::T_R_DEADLOCK_DETECTED);
    let api = ApiError::from(err);
    assert_eq!(api.status, StatusCode::CONFLICT);
    assert_eq!(api.message, RETRY);
    drop((a, b));
    tdb.drop_db().await;
}

#[tokio::test]
async fn other_database_errors_keep_their_status() {
    let Some((tdb, pool)) = prepared().await else {
        return;
    };
    let client = pool.get().await.unwrap();
    client
        .batch_execute("SET statement_timeout = '50ms'")
        .await
        .unwrap();
    let timeout = client.batch_execute("SELECT pg_sleep(5)").await;
    client
        .batch_execute("SET statement_timeout = 0")
        .await
        .unwrap();
    let cases = [
        (
            timeout,
            SqlState::QUERY_CANCELED,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            client.batch_execute("INSERT INTO t VALUES (1, 0)").await,
            SqlState::UNIQUE_VIOLATION,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            client.batch_execute("SELECT * FROM missing").await,
            SqlState::UNDEFINED_TABLE,
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ];
    for (result, state, status) in cases {
        let err = result.unwrap_err();
        assert_eq!(code(&err), &state);
        let api = ApiError::from(err);
        assert_eq!(api.status, status, "{state:?}");
        assert_ne!(api.message, RETRY, "{state:?}");
    }
    drop(client);
    tdb.drop_db().await;
}

#[test]
fn a_pool_that_times_out_is_unavailable() {
    let err = ApiError::from(PoolError::Timeout(deadpool_postgres::TimeoutType::Wait));
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err.message, "The database is busy; try again.");
    assert!(err.details.is_some());
}

#[test]
fn a_pool_timeout_kept_in_an_error_chain_is_unavailable_and_retryable() {
    let chain = anyhow::Error::new(PoolError::Timeout(deadpool_postgres::TimeoutType::Wait));
    let err = ApiError::internal(chain);
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(err.retryable);
    // a connection that couldn't be made: the database is unavailable, not busy
    let create = anyhow::Error::new(PoolError::Timeout(deadpool_postgres::TimeoutType::Create));
    let err = ApiError::internal(create);
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(err.message, "The database is unavailable; try again.");
    assert!(err.retryable);
}

#[tokio::test]
async fn the_connections_a_burst_opened_are_left_idle_afterwards() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let pool = tdb.pool();
    let pid = async || {
        let client = pool.get().await.unwrap();
        let row = client.query_one("SELECT pg_backend_pid()", &[]).await;
        (row.unwrap().get::<_, i32>(0), client)
    };
    let burst = [pid().await, pid().await, pid().await];
    drop(burst);
    let (first, client) = pid().await;
    drop(client);
    // light traffic keeps one connection busy, not each in turn
    for _ in 0..6 {
        assert_eq!(pid().await.0, first);
    }
}
