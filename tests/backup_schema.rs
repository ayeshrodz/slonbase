//! Whole-path tests for collection changes made while a backup runs: they wait until the backup
//! has copied the database, so the archive holds every row in the right column. See
//! `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn admin(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let bearer = format!("Bearer {token}");
    tokio::time::timeout(
        // (longer than any wait below for what a request does)
        Duration::from_secs(90),
        request(
            app,
            method,
            uri,
            &[("authorization", bearer.as_str())],
            body,
        ),
    )
    .await
    .expect("the request ends")
}

fn spawn_admin(
    app: &Arc<App>,
    token: &str,
    method: &'static str,
    uri: &'static str,
    body: Option<Value>,
) -> tokio::task::JoinHandle<(StatusCode, Value)> {
    let (app, token) = (app.clone(), token.to_string());
    tokio::spawn(async move { admin(&app, &token, method, uri, body).await })
}

/// Waits until a statement with `text` is held up by a lock.
async fn until_blocked(tdb: &TestDb, text: &str) {
    let client = tdb.pool().get().await.unwrap();
    for _ in 0..500 {
        let blocked: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                   AND strpos(query, $1) > 0",
                &[&text],
            )
            .await
            .unwrap()
            .get(0);
        if blocked > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("nothing with {text:?} waits for a lock");
}

/// "first" (which the tests lock, to hold a backup up) and "people", which the backup copies
/// after it.
async fn collections(app: &Arc<App>, token: &str) -> Value {
    for body in [
        json!({ "name": "first", "fields": [] }),
        json!({
            "name": "people",
            "fields": [
                { "name": "given", "type": "text" },
                { "name": "family", "type": "text" },
                { "name": "role", "type": "select", "values": ["a", "b"] }
            ]
        }),
    ] {
        let (status, c) = admin(app, token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{c}");
    }
    let (status, record) = admin(
        app,
        token,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "given": "Ada", "family": "Lovelace", "role": "a" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    admin(app, token, "GET", "/api/collections/people", None)
        .await
        .1
}

async fn restore_and_read(app: &Arc<App>, token: &str) -> Value {
    let (status, body) = admin(app, token, "POST", "/api/backups/held.zip/restore", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (_, list) = admin(app, token, "GET", "/api/collections/people/records", None).await;
    list["items"][0].clone()
}

/// A change that rewrites the table and exchanges two names, started while the backup copies.
#[tokio::test(flavor = "multi_thread")]
async fn a_collection_change_waits_for_the_copy_of_a_backup() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let people = collections(&app, &token).await;

    let mut holder = tdb.pool().get().await.unwrap();
    let held = holder.transaction().await.unwrap();
    held.batch_execute("LOCK TABLE slonbase.first IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let backup = spawn_admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "held.zip" })),
    );
    until_blocked(&tdb, "COPY (SELECT").await;

    let mut changed = people.clone();
    for field in changed["fields"].as_array_mut().unwrap() {
        match field["name"].as_str().unwrap() {
            "given" => field["name"] = "family".into(),
            "family" => field["name"] = "given".into(),
            "role" => field["maxSelect"] = 2.into(),
            _ => {}
        }
    }
    let change = spawn_admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/people",
        Some(json!({ "fields": changed["fields"] })),
    );
    until_blocked(&tdb, "pg_advisory_xact_lock").await;
    // the records go on being read and written meanwhile
    let (status, list) = admin(&app, &token, "GET", "/api/collections/people/records", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let (status, record) = admin(
        &app,
        &token,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "given": "Grace" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert!(!change.is_finished());

    held.commit().await.unwrap();
    let (status, body) = backup.await.unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = change.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");

    let ada = restore_and_read(&app, &token).await;
    assert_eq!(
        (&ada["given"], &ada["family"], &ada["role"]),
        (&json!("Ada"), &json!("Lovelace"), &json!("a")),
        "{ada}"
    );
    tdb.drop_db().await;
}

/// A change that isn't committed yet when the backup starts: the backup reads the database as it
/// is after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_waits_for_a_collection_change_before_it_reads() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    collections(&app, &token).await;

    // what a change from another instance holds while it rewrites a table
    let mut holder = tdb.pool().get().await.unwrap();
    let held = holder.transaction().await.unwrap();
    held.execute(
        "SELECT pg_advisory_xact_lock($1)",
        &[&slonbase::migrations::SCHEMA_LOCK_KEY],
    )
    .await
    .unwrap();
    held.batch_execute(
        "ALTER TABLE slonbase.people ALTER COLUMN given TYPE TEXT USING upper(given)",
    )
    .await
    .unwrap();
    let backup = spawn_admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "held.zip" })),
    );
    until_blocked(&tdb, "pg_advisory_xact_lock").await;
    held.commit().await.unwrap();
    let (status, body) = backup.await.unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let ada = restore_and_read(&app, &token).await;
    assert_eq!(ada["given"], "ADA", "{ada}");
    tdb.drop_db().await;
}

/// A transaction of a hook that changed a collection holds what a backup waits for: the backup
/// is refused rather than waiting for ever.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_in_a_transaction_that_changed_a_collection_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks = tempfile::tempdir().unwrap();
    std::fs::write(
        hooks.path().join("main.pb.js"),
        r#"
routerAdd("POST", "/change-and-back-up", (e) => {
    $app.runInTransaction((tx) => {
        const c = tx.findCollectionByNameOrId("people");
        c.fields.add(new TextField({ name: "added" }));
        tx.save(c);
        $app.createBackup("inside.zip");
    });
    return e.string(200, "done");
});
"#,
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
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    collections(&app, &token).await;
    let (status, body) = admin(&app, &token, "POST", "/change-and-back-up", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("backup"), "{body}");
    tdb.drop_db().await;
}

/// A transaction whose collection change was refused, because the collections changed while it
/// ran, still holds what a backup waits for.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread")]
async fn a_backup_after_a_refused_collection_change_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks = tempfile::tempdir().unwrap();
    std::fs::write(
        hooks.path().join("main.pb.js"),
        r#"
routerAdd("POST", "/refused-then-back-up", (e) => {
    let refused = "";
    $app.runInTransaction((tx) => {
        const c = tx.findCollectionByNameOrId("people");
        // until the test has changed the collections
        while (tx.countRecords("first") == 0) sleep(50);
        c.fields.add(new TextField({ name: "added" }));
        try {
            tx.save(c);
        } catch (err) {
            refused = String(err);
        }
        try {
            $app.createBackup("inside.zip");
        } catch (err) {
            refused += "\n" + String(err);
        }
    });
    return e.json(200, { said: refused });
});
"#,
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
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    collections(&app, &token).await;
    let route = spawn_admin(&app, &token, "POST", "/refused-then-back-up", None);
    // until the hook's transaction has read the collections and is waiting
    let client = tdb.pool().get().await.unwrap();
    let waiting = "SELECT count(*) FROM pg_stat_activity
                   WHERE datname = current_database() AND pid <> pg_backend_pid()
                     AND xact_start IS NOT NULL AND query LIKE '%\"first\"%'";
    let started = std::time::Instant::now();
    while client
        .query_one(waiting, &[])
        .await
        .unwrap()
        .get::<_, i64>(0)
        == 0
    {
        assert!(
            // (generous: the whole suite shares the machine)
            started.elapsed() < Duration::from_secs(60),
            "the hook didn't start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for (uri, body) in [
        ("/api/collections", json!({ "name": "another" })),
        ("/api/collections/first/records", json!({})),
    ] {
        let (status, body) = admin(&app, &token, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = route.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let said = body.to_string();
    assert!(said.contains("collections were changed"), "{said}");
    assert!(said.contains("A backup can't be made"), "{said}");
}
