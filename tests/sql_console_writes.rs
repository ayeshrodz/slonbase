//! The SQL console with writes on and off: a statement that writes runs whatever its first
//! word, and a large result isn't held whole. See `setup_flow.rs` for how to point the tests
//! at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn console(tdb: &TestDb, writes: bool) -> (Arc<App>, String, tempfile::TempDir) {
    ready_app_configured(tdb, Default::default(), move |o| {
        o.sql_console = Some(true);
        o.sql_console_writes = Some(writes);
    })
    .await
}

async fn sql(app: &Arc<App>, token: &str, query: &str) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    loop {
        let (status, res) = request(
            app,
            "POST",
            "/api/sql",
            &[("authorization", auth.as_str())],
            Some(json!({ "query": query, "maxRows": 10 })),
        )
        .await;
        // (the console runs two queries at a time in a process, and the tests are three)
        if status != StatusCode::TOO_MANY_REQUESTS {
            return (status, res);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Statements that write although they begin like a read.
const WRITES: &[&str] = &[
    "WITH a AS (SELECT 2 AS n) INSERT INTO public.t SELECT n FROM a",
    "SELECT public.add_row()",
    "EXPLAIN ANALYZE INSERT INTO public.t VALUES (3)",
    "SELECT nextval('public.s')",
    "SELECT * INTO public.copied FROM public.t",
    "SELECT * FROM public.t FOR UPDATE",
];

async fn rows(tdb: &TestDb) -> i64 {
    let client = tdb.pool().get().await.unwrap();
    client
        .query_one("SELECT count(*) FROM public.t", &[])
        .await
        .unwrap()
        .get(0)
}

async fn tables(tdb: &TestDb) {
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "CREATE TABLE public.t (n int); CREATE SEQUENCE public.s;
             INSERT INTO public.t VALUES (1);
             CREATE FUNCTION public.add_row() RETURNS int LANGUAGE sql AS
               'INSERT INTO public.t SELECT g FROM generate_series(1, 25) g RETURNING n'",
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn statements_that_write_run_with_writes_on() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = console(&tdb, true).await;
    tables(&tdb).await;
    for query in WRITES {
        let (status, res) = sql(&app, &token, query).await;
        assert_eq!(status, StatusCode::OK, "{query}: {res}");
        assert_eq!(res["readOnly"], false, "{query}");
    }
    // (the function ran once, and all of it, although ten rows are shown)
    assert_eq!(rows(&tdb).await, 28);
    let (status, res) = sql(&app, &token, "SELECT * FROM public.t").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["readOnly"], true, "a read stays one: {res}");

    let script = "SELECT 1; SELECT repeat('x', 1000) FROM generate_series(1, 100000)";
    let (status, res) = sql(&app, &token, script).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["rows"].as_array().unwrap().len(), 10);
    assert_eq!(res["truncated"], true);
    let (status, res) = sql(&app, &token, "SELECT 1/0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["data"]["code"], "22012", "{res}");
    tdb.drop_db().await;
}

/// With writes on a statement runs once and to the end: what a rollback doesn't undo happens
/// once, and a function writes for every row, also past the rows shown.
#[tokio::test]
async fn a_statement_that_writes_runs_once_and_completely() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = console(&tdb, true).await;
    tables(&tdb).await;
    // (a session's advisory lock outlives a rollback, also a read-only transaction's, so a
    // second run finds what the first one left)
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "CREATE FUNCTION public.which_run() RETURNS int LANGUAGE plpgsql AS $$
             DECLARE run int := 1;
             BEGIN
               IF pg_advisory_unlock(hashtext(current_database())) THEN run := 2; END IF;
               PERFORM pg_advisory_lock(hashtext(current_database()));
               INSERT INTO public.t VALUES (7);
               RETURN run;
             END $$;
             CREATE FUNCTION public.add(n int) RETURNS int LANGUAGE sql AS
               'INSERT INTO public.t VALUES (n) RETURNING n'",
        )
        .await
        .unwrap();
    let (status, res) = sql(&app, &token, "SELECT public.which_run() AS run").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(
        res["rows"][0].to_string().contains('1'),
        "it ran a second time: {res}"
    );

    let before = rows(&tdb).await;
    let query = "SELECT public.add(g) FROM generate_series(1, 40) g";
    let (status, res) = sql(&app, &token, query).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["rows"].as_array().unwrap().len(), 10);
    assert_eq!(res["readOnly"], false);
    assert_eq!(rows(&tdb).await, before + 40);
    // only rows past those shown write
    let query = "SELECT CASE WHEN g > 30 THEN public.add(g) END FROM generate_series(1, 40) g";
    let (status, res) = sql(&app, &token, query).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["readOnly"], false);
    assert_eq!(rows(&tdb).await, before + 50);
    let (_, res) = sql(&app, &token, "SELECT * FROM generate_series(1, 40)").await;
    assert_eq!(res["readOnly"], true, "{res}");
    assert_eq!(res["truncated"], true);
    tdb.drop_db().await;
}

/// With writes on, a statement that fails past the rows shown is an error: it ran that far.
#[tokio::test]
async fn a_statement_that_fails_past_the_rows_shown_fails() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = console(&tdb, true).await;
    tables(&tdb).await;
    // (advancing it assigns no transaction id, so nothing but the error tells that it ran)
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("CREATE UNLOGGED SEQUENCE public.quiet")
        .await
        .unwrap();
    let query = "SELECT CASE WHEN g < 20 THEN nextval('public.quiet') ELSE 1 / (g - g) END \
                 FROM generate_series(1, 30) g";
    let (status, res) = sql(&app, &token, query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res.to_string().contains("division by zero"), "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn statements_that_write_are_refused_with_writes_off() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = console(&tdb, false).await;
    tables(&tdb).await;
    for query in WRITES
        .iter()
        .chain(&["WITH d AS (DELETE FROM public.t RETURNING n) SELECT * FROM d"])
    {
        let (status, res) = sql(&app, &token, query).await;
        assert!(status.is_client_error(), "{query}: {status} {res}");
    }
    let (status, res) = sql(&app, &token, "SELECT 1; SELECT 2").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    let (status, res) = sql(
        &app,
        &token,
        "WITH d AS (DELETE FROM public.t RETURNING n) SELECT * FROM d",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    assert_eq!(rows(&tdb).await, 1);
    tdb.drop_db().await;
}
