//! How long a query may run: slonbase's connections end a statement after
//! `database.statement_timeout` (30 seconds unless set), so a client's heavy filter can't hold a
//! pooled connection for good, while the work that takes as long as the data is large is not
//! bounded. See `setup_flow.rs` for how to point the tests at a database.
//!
//! A lock wait counts toward the timeout, so a table locked for longer than it stands in for a
//! statement that runs that long.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::*;
use serde_json::json;

/// A configuration that ends a statement after one second.
const ONE_SECOND: &str = "[database]\nstatement_timeout = 1\n";

/// Locks `table` from a connection of its own until `held` has passed.
async fn lock_for(tdb: &TestDb, table: &str, held: Duration) -> tokio::task::JoinHandle<()> {
    let (mut client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let (locked, is_locked) = tokio::sync::oneshot::channel();
    let table = table.to_string();
    let holder = tokio::spawn(async move {
        let tx = client.transaction().await.unwrap();
        tx.batch_execute(&format!("LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"))
            .await
            .unwrap();
        locked.send(()).unwrap();
        tokio::time::sleep(held).await;
        tx.commit().await.unwrap();
    });
    is_locked.await.unwrap();
    holder
}

#[tokio::test]
async fn a_statement_is_bounded_by_default() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    let row = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "30s");
    tdb.drop_db().await;
}

#[tokio::test]
async fn the_timeout_dropped_on_the_way_is_found() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    assert_eq!(
        slonbase::db::statement_timeout_dropped(&core.pool, 30)
            .await
            .unwrap(),
        None
    );
    // a pooler that ignores the `options` startup parameter: no timeout reaches the server
    let cfg = slonbase::config::DatabaseConfig {
        statement_timeout: 0,
        ..Default::default()
    };
    let pooled = slonbase::db::connect(&tdb.url, &cfg).unwrap();
    assert_eq!(
        slonbase::db::statement_timeout_dropped(&pooled, 30)
            .await
            .unwrap(),
        Some(0)
    );
    tdb.drop_db().await;
}

/// A statement the timeout ends is answered as such, not as an error of the server's.
#[tokio::test]
async fn a_statement_that_runs_too_long_is_answered_503() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_with_file(&tdb, &format!("[server]\nsql_console = true\n{ONE_SECOND}")).await;
    let auth = format!("Bearer {token}");
    let (status, view) = request(
        &app,
        "POST",
        "/api/collections",
        &[("authorization", auth.as_str())],
        Some(json!({
            "name": "slow", "type": "view",
            "viewQuery": "SELECT 'a' AS id, pg_sleep(5)::text AS c",
            "listRule": ""
        })),
    )
    .await;
    assert!(status.is_success(), "{status} {view}");
    let (status, res) = request(&app, "GET", "/api/collections/slow/records", &[], None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{res}");
    assert_eq!(
        res["message"],
        "The database took too long to answer this request."
    );
    tdb.drop_db().await;
}

/// The hourly cleanups delete whatever has piled up, however long that takes.
#[tokio::test]
async fn the_cleanups_are_not_bounded() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app_with_file(&tdb, ONE_SECOND).await;
    let core = app.core().unwrap();
    let held = lock_for(&tdb, "_slonbase.logs", Duration::from_millis(2500)).await;
    slonbase::logs::cleanup(&core.pool, 1, 10).await.unwrap();
    held.await.unwrap();
    let held = lock_for(&tdb, "_slonbase.otps", Duration::from_millis(2500)).await;
    slonbase::scheduler::prune_expired(&core).await.unwrap();
    held.await.unwrap();
    tdb.drop_db().await;
}

/// A JavaScript migration may build an index on a large table.
#[cfg(feature = "js")]
#[tokio::test]
async fn a_javascript_migration_is_not_bounded() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app_with_file(&tdb, ONE_SECOND).await;
    let core = app.core().unwrap();
    let migrations = tempfile::tempdir().unwrap();
    let hooks = tempfile::tempdir().unwrap();
    std::fs::write(
        migrations.path().join("1_slow.js"),
        r#"migrate((app) => { app.db().newQuery("SELECT pg_sleep(2)").execute(); })"#,
    )
    .unwrap();
    slonbase::js::migrate::up(&core, migrations.path(), hooks.path())
        .await
        .unwrap();
    assert_eq!(
        slonbase::js::migrate::applied(&core).await.unwrap(),
        ["1_slow.js"]
    );
    tdb.drop_db().await;
}

/// A collection saved in a hook's transaction may wait for the schema lock behind a long change,
/// and build its indexes, however long that takes; the transaction's other statements stay
/// bounded.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_change_in_a_hook_transaction_is_not_bounded() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks = tempfile::tempdir().unwrap();
    std::fs::write(
        hooks.path().join("main.pb.js"),
        r#"routerAdd("POST", "/api/js/schema-then-sleep", (e) => {
  let slept = "";
  $app.runInTransaction((txApp) => {
    txApp.save(new Collection({ name: "made_in_tx" }));
    try {
      txApp.db().newQuery("SELECT pg_sleep(2)").execute();
      slept = "ran";
    } catch (err) {
      slept = String(err);
    }
  });
  e.json(200, { slept });
});"#,
    )
    .unwrap();
    let mut ext = slonbase::Extensions::default();
    slonbase::js::load(
        &slonbase::config::HooksConfig {
            dir: hooks.path().to_path_buf(),
            pool_size: 2,
            watch: false,
            ..Default::default()
        },
        &mut ext,
    )
    .await
    .unwrap();
    let (app, token, _dir) = ready_app_with_file_and(&tdb, ONE_SECOND, ext).await;
    // another change holds the schema lock for longer than the timeout
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .execute(
            "SELECT pg_advisory_lock($1)",
            &[&slonbase::migrations::SCHEMA_LOCK_KEY],
        )
        .await
        .unwrap();
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        client
            .execute(
                "SELECT pg_advisory_unlock($1)",
                &[&slonbase::migrations::SCHEMA_LOCK_KEY],
            )
            .await
            .unwrap();
    });
    let (status, res) = request(&app, "POST", "/api/js/schema-then-sleep", &[], None).await;
    release.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(
        res["slept"]
            .as_str()
            .unwrap_or_default()
            .contains("statement timeout"),
        "{res}"
    );
    let bearer = format!("Bearer {token}");
    let (status, made) = request(
        &app,
        "GET",
        "/api/collections/made_in_tx",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    tdb.drop_db().await;
}

/// A pool whose connections carry no startup options, as behind a pooler that drops them.
fn pool_without_options(url: &str) -> deadpool_postgres::Pool {
    let pg: tokio_postgres::Config = url.parse().unwrap();
    let manager = deadpool_postgres::Manager::from_config(
        pg,
        tokio_postgres::NoTls,
        deadpool_postgres::ManagerConfig {
            recycling_method: deadpool_postgres::RecyclingMethod::Fast,
        },
    );
    deadpool_postgres::Pool::builder(manager)
        .max_size(2)
        .build()
        .unwrap()
}

#[tokio::test]
async fn the_notify_option_dropped_on_the_way_is_found() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    assert!(
        !slonbase::db::notify_option_dropped(&core.pool)
            .await
            .unwrap()
    );
    let pooled = pool_without_options(&tdb.url);
    assert!(slonbase::db::notify_option_dropped(&pooled).await.unwrap());
    // the setting made for the database reaches the connections whatever the pooler drops
    admin_exec(
        &tdb.admin_url,
        &format!("ALTER DATABASE {} SET slonbase.notify = 'off'", tdb.name),
    )
    .await;
    let pooled = pool_without_options(&tdb.url);
    assert!(!slonbase::db::notify_option_dropped(&pooled).await.unwrap());
    tdb.drop_db().await;
}
