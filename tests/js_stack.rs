//! A handler or migration that goes too deep gets an error, not the end of the process. See
//! `setup_flow.rs` for how to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use axum::http::StatusCode;
use common::*;
use slonbase::config::HooksConfig;

const HOOKS: &str = r#"
const deep = "[".repeat(200000) + "]".repeat(200000);
function recurse(n) { return recurse(n + 1) + 1; }
function walk(v) { return Array.isArray(v) && v.length ? 1 + walk(v[0]) : 0; }

routerAdd("GET", "/api/js/recurse", (e) => {
  try { recurse(0); } catch (err) { return e.json(200, { name: err.name }); }
});
routerAdd("GET", "/api/js/parse", (e) => {
  try { JSON.parse(deep); } catch (err) { return e.json(200, { name: err.name }); }
});
routerAdd("GET", "/api/js/walk", (e) => {
  try { walk(JSON.parse(deep)); } catch (err) { return e.json(200, { name: err.name }); }
});
routerAdd("GET", "/api/js/uncaught", () => recurse(0));
// well within the engine's limit
routerAdd("GET", "/api/js/finite", (e) => {
  const count = (n) => (n === 0 ? 0 : 1 + count(n - 1));
  e.json(200, { depth: count(1000) });
});
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_that_goes_too_deep_gets_an_error() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.pb.js"), HOOKS).unwrap();
    let mut ext = slonbase::Extensions::default();
    slonbase::js::load(
        &HooksConfig {
            dir: dir.path().to_path_buf(),
            pool_size: 1,
            watch: false,
            ..Default::default()
        },
        &mut ext,
    )
    .await
    .unwrap();
    let (app, _token, _config) = ready_app_with(&tdb, ext).await;

    for path in ["/api/js/recurse", "/api/js/parse", "/api/js/walk"] {
        let (status, body) = request(&app, "GET", path, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["name"], "RangeError", "{path}: {body}");
    }
    let (status, _) = request(&app, "GET", "/api/js/uncaught", &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = request(&app, "GET", "/api/js/finite", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["depth"], 1000);

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_that_goes_too_deep_fails() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _config) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    let migrations = tempfile::tempdir().unwrap();
    let hooks = tempfile::tempdir().unwrap();
    std::fs::write(
        migrations.path().join("1_deep.js"),
        "function recurse(n) { return recurse(n + 1) + 1; }\nmigrate(() => recurse(0));",
    )
    .unwrap();
    let err = slonbase::js::migrate::up(&core, migrations.path(), hooks.path())
        .await
        .unwrap_err();
    let message = format!("{err:#}");
    assert!(message.contains("1_deep.js"), "{message}");
    assert!(message.contains("RangeError"), "{message}");

    drop(app);
    tdb.drop_db().await;
}
