//! What follows a change of the settings, whichever path brings it to an instance (the API, a
//! transaction of a JS hook, a restore, a notice from another instance, the periodic read):
//! `onSettingsReload` runs once for each change on every instance, and once when an instance
//! starts. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
#[cfg(feature = "js")]
use slonbase::config::HooksConfig;

async fn admin(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

/// `ext` with a handler of `onSettingsReload` that counts its runs.
fn counting(mut ext: slonbase::Extensions) -> (slonbase::Extensions, Arc<AtomicUsize>) {
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    ext.hooks.on_settings_reload.add(&[], move |e, next| {
        counted.fetch_add(1, Ordering::SeqCst);
        next.run(e)
    });
    (ext, runs)
}

/// How often `onSettingsReload` ran, once it ran `expected` times (or ten seconds passed) and
/// the runs started in the background since have had time to finish: a run too many is counted.
async fn runs_after(runs: &AtomicUsize, expected: usize) -> usize {
    for _ in 0..200 {
        if runs.load(Ordering::SeqCst) >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    runs.load(Ordering::SeqCst)
}

/// A second instance on the same database, its `onSettingsReload` runs counted.
async fn second_instance(tdb: &TestDb) -> (Arc<App>, Arc<AtomicUsize>, tempfile::TempDir) {
    let (ext, runs) = counting(slonbase::Extensions::default());
    let (dir, config) = temp_config();
    let app = new_app_with(&config, Some(tdb.url.clone()), ext);
    app.bootstrap().await.unwrap();
    (app, runs, dir)
}

async fn db(tdb: &TestDb) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    client
}

fn app_name(app: &Arc<App>) -> String {
    app.core().unwrap().settings().meta.app_name.clone()
}

#[tokio::test]
async fn each_instance_runs_the_hooks_once_when_it_starts() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (ext, first_runs) = counting(slonbase::Extensions::default());
    let (_first, _token, _dir1) = ready_app_with(&tdb, ext).await;
    assert_eq!(runs_after(&first_runs, 1).await, 1);
    let (_second, second_runs, _dir2) = second_instance(&tdb).await;
    assert_eq!(runs_after(&second_runs, 1).await, 1);
    assert_eq!(
        first_runs.load(Ordering::SeqCst),
        1,
        "another start isn't a change"
    );
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_through_the_api_runs_the_hooks_once_on_every_instance() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (ext, first_runs) = counting(slonbase::Extensions::default());
    let (first, token, _dir1) = ready_app_with(&tdb, ext).await;
    let (second, second_runs, _dir2) = second_instance(&tdb).await;
    let first_start = runs_after(&first_runs, 1).await;
    let second_start = runs_after(&second_runs, 1).await;

    let rename = json!({ "meta": { "appName": "Renamed" } });
    let (status, res) = admin(
        &first,
        &token,
        "PATCH",
        "/api/settings",
        Some(rename.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        runs_after(&first_runs, first_start + 1).await,
        first_start + 1
    );
    assert_eq!(
        runs_after(&second_runs, second_start + 1).await,
        second_start + 1
    );
    assert_eq!(app_name(&second), "Renamed");

    // a save that changes nothing runs them where it was made (as in PocketBase), and nowhere
    // else: nothing changed there
    let (status, res) = admin(&first, &token, "PATCH", "/api/settings", Some(rename)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        runs_after(&first_runs, first_start + 2).await,
        first_start + 2
    );
    assert_eq!(second_runs.load(Ordering::SeqCst), second_start + 1);
    tdb.drop_db().await;
}

#[cfg(feature = "js")]
const JS_HOOKS: &str = r#"
routerAdd("POST", "/api/js/rename", (e) => {
  $app.runInTransaction((txApp) => {
    const s = txApp.settings();
    s.meta.appName = "From a transaction";
    txApp.save(s);
  });
  e.json(200, { ok: true });
});

routerAdd("POST", "/api/js/settings-same", (e) => {
  $app.runInTransaction((txApp) => {
    txApp.save(txApp.settings());
  });
  e.json(200, { ok: true });
});
"#;

#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_in_a_js_transaction_runs_the_hooks_once_on_every_instance() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks_dir = tempfile::tempdir().unwrap();
    std::fs::write(hooks_dir.path().join("main.pb.js"), JS_HOOKS).unwrap();
    let mut ext = slonbase::Extensions::default();
    slonbase::js::load(
        &HooksConfig {
            dir: hooks_dir.path().to_path_buf(),
            pool_size: 2,
            watch: false,
            ..Default::default()
        },
        &mut ext,
    )
    .await
    .unwrap();
    let (ext, first_runs) = counting(ext);
    let (first, _token, _dir1) = ready_app_with(&tdb, ext).await;
    let (second, second_runs, _dir2) = second_instance(&tdb).await;
    let first_start = runs_after(&first_runs, 1).await;
    let second_start = runs_after(&second_runs, 1).await;

    let (status, res) = request(&first, "POST", "/api/js/rename", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        runs_after(&first_runs, first_start + 1).await,
        first_start + 1
    );
    assert_eq!(
        runs_after(&second_runs, second_start + 1).await,
        second_start + 1
    );
    assert_eq!(app_name(&first), "From a transaction");
    assert_eq!(app_name(&second), "From a transaction");

    // a transaction that saves them unchanged writes nothing, and runs them nowhere
    let (status, res) = request(&first, "POST", "/api/js/settings-same", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        runs_after(&first_runs, first_start + 2).await,
        first_start + 1
    );
    assert_eq!(second_runs.load(Ordering::SeqCst), second_start + 1);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_runs_the_hooks_once_on_every_instance() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (ext, first_runs) = counting(slonbase::Extensions::default());
    let (first, token, _dir1) = ready_app_with(&tdb, ext).await;
    let (second, second_runs, _dir2) = second_instance(&tdb).await;
    let (status, res) = admin(
        &first,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "before.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = admin(
        &first,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "After the backup" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let first_start = runs_after(&first_runs, 2).await;
    let second_start = runs_after(&second_runs, 2).await;
    assert_eq!(app_name(&second), "After the backup");

    let (status, res) = admin(
        &first,
        &token,
        "POST",
        "/api/backups/before.zip/restore",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        runs_after(&first_runs, first_start + 1).await,
        first_start + 1
    );
    assert_eq!(
        runs_after(&second_runs, second_start + 1).await,
        second_start + 1
    );
    assert_ne!(app_name(&first), "After the backup");
    assert_ne!(app_name(&second), "After the backup");
    tdb.drop_db().await;
}

/// Settings changed in the database by someone else: read from the notice that says so, or by
/// the periodic read when there was none, and only once whatever reads them again.
#[tokio::test]
async fn a_change_read_from_the_database_runs_the_hooks_once() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (ext, runs) = counting(slonbase::Extensions::default());
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    let core = app.core().unwrap();
    // (so that the section has a row of its own)
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Saved" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let start = runs_after(&runs, 2).await;
    let client = db(&tdb).await;
    let rename = |name: &'static str| {
        format!(
            "UPDATE _slonbase.params SET value = jsonb_set(value, '{{appName}}', '\"{name}\"')
             WHERE key = 'settings:meta';
             UPDATE _slonbase.params SET value = to_jsonb(value::text::bigint + 1)
             WHERE key = 'settingsRevision';"
        )
    };

    // no notice: the periodic read finds it, and the next one finds nothing new
    client.batch_execute(&rename("Unannounced")).await.unwrap();
    assert!(core.refresh_settings().await);
    assert!(core.refresh_settings().await);
    assert_eq!(runs_after(&runs, start + 1).await, start + 1);
    assert_eq!(app_name(&app), "Unannounced");

    // a notice (heard twice), then the periodic read
    client
        .batch_execute(&format!(
            "{} SELECT pg_notify('slonbase', 'settings'); SELECT pg_notify('slonbase', 'settings');",
            rename("Announced")
        ))
        .await
        .unwrap();
    assert_eq!(runs_after(&runs, start + 2).await, start + 2);
    assert!(core.refresh_settings().await);
    assert_eq!(runs_after(&runs, start + 2).await, start + 2);
    assert_eq!(app_name(&app), "Announced");

    // a database that went back to an earlier state: taken from it, once
    client
        .batch_execute(
            "UPDATE _slonbase.params SET value = jsonb_set(value, '{appName}', '\"Earlier\"')
             WHERE key = 'settings:meta';
             UPDATE _slonbase.params SET value = to_jsonb(0::bigint) WHERE key = 'settingsRevision';",
        )
        .await
        .unwrap();
    assert!(core.refresh_settings().await);
    assert!(core.refresh_settings().await);
    assert_eq!(runs_after(&runs, start + 3).await, start + 3);
    assert_eq!(app_name(&app), "Earlier");
    tdb.drop_db().await;
}
