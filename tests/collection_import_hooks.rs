//! The collection hooks an import runs, as a single create or update does. See `setup_flow.rs`
//! for how to point the tests at a database.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::error::ApiError;

async fn go(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

type Log = Arc<Mutex<Vec<String>>>;

fn name(e: &slonbase::hooks::CollectionEvent) -> String {
    e.collection["name"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// What the hooks logged, once the background ones had time to run (and to run twice).
async fn settled(log: &Log, expected: usize) -> Vec<String> {
    for _ in 0..100 {
        if log.lock().unwrap().len() >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut seen = log.lock().unwrap().clone();
    seen.sort();
    seen
}

fn error_hooks(ext: &mut slonbase::Extensions, log: &Log) {
    let hooks = &mut ext.hooks;
    for (kind, hook) in [
        ("create", &mut hooks.on_collection_after_create_error),
        ("update", &mut hooks.on_collection_after_update_error),
        ("delete", &mut hooks.on_collection_after_delete_error),
    ] {
        let log = log.clone();
        hook.add(&[], move |e, next| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(format!(
                    "{kind} {} {}",
                    e.collection["name"].as_str().unwrap_or_default(),
                    e.error.message
                ));
                next.run(e).await
            }
        });
    }
}

#[tokio::test]
async fn an_import_runs_the_validate_hook_of_each_collection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let order: Log = Arc::default();
    let errors: Log = Arc::default();
    let mut ext = slonbase::Extensions::default();
    error_hooks(&mut ext, &errors);
    for (kind, hook) in [
        ("create", &mut ext.hooks.on_collection_create),
        ("update", &mut ext.hooks.on_collection_update),
    ] {
        let order = order.clone();
        hook.add(&[], move |e, next| {
            let order = order.clone();
            async move {
                order.lock().unwrap().push(format!("{kind} {}", name(&e)));
                next.run(e).await
            }
        });
    }
    {
        let order = order.clone();
        ext.hooks
            .on_collection_validate
            .add(&[], move |mut e, next| {
                let order = order.clone();
                async move {
                    let name = name(&e);
                    order.lock().unwrap().push(format!("validate {name}"));
                    if name == "refused" || e.collection["listRule"] == "refuse" {
                        return Err(ApiError::bad_request("Not this collection."));
                    }
                    // what a handler changes in the collection isn't saved
                    e.collection.insert("listRule".into(), json!("1 = 1"));
                    next.run(e).await
                }
            });
    }
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;

    // a refused definition fails the import, and the others of it aren't applied
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [
            { "name": "fine", "type": "base", "fields": [{ "name": "x", "type": "text" }] },
            { "name": "refused", "type": "base" },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["message"], "Not this collection.");
    // each definition's before hook, then its validate hook
    assert_eq!(
        *order.lock().unwrap(),
        [
            "create fine",
            "validate fine",
            "create refused",
            "validate refused"
        ]
    );
    let (status, _) = go(&app, &token, "GET", "/api/collections/fine", None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a refused import left a collection"
    );
    // the handler's error reaches the after-error hooks of the collections reached
    assert_eq!(
        settled(&errors, 2).await,
        [
            "create fine Not this collection.",
            "create refused Not this collection."
        ]
    );
    errors.lock().unwrap().clear();

    // what the handler changed isn't saved
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [
            { "name": "fine", "type": "base", "fields": [{ "name": "x", "type": "text" }] },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, stored) = go(&app, &token, "GET", "/api/collections/fine", None).await;
    assert_eq!(stored["listRule"], Value::Null);

    // an update is validated too, and a refused one leaves the collection as it was
    order.lock().unwrap().clear();
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [{ "name": "fine", "viewRule": "", "listRule": "refuse" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(*order.lock().unwrap(), ["update fine", "validate fine"]);
    assert_eq!(
        settled(&errors, 1).await,
        ["update fine Not this collection."]
    );
    let (_, stored) = go(&app, &token, "GET", "/api/collections/fine", None).await;
    assert_eq!(stored["viewRule"], Value::Null);
    assert_eq!(stored["listRule"], Value::Null);
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [{ "name": "fine", "viewRule": "" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, stored) = go(&app, &token, "GET", "/api/collections/fine", None).await;
    assert_eq!(stored["viewRule"], "");
    assert_eq!(stored["listRule"], Value::Null);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_failed_import_reaches_the_after_error_hooks() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let log: Log = Arc::default();
    let mut ext = slonbase::Extensions::default();
    error_hooks(&mut ext, &log);
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    for name in ["kept", "doomed"] {
        let (status, res) = go(
            &app,
            &token,
            "POST",
            "/api/collections",
            Some(json!({ "name": name, "fields": [{ "name": "x", "type": "text" }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    // an import the database refuses, after its hooks ran: every collection it creates, updates
    // or deletes is reported, once, with the import's error
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "deleteMissing": true, "collections": [
            { "name": "fresh", "type": "base", "fields": [{ "name": "x", "type": "text" }] },
            { "name": "kept", "listRule": "((" },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap().to_string();
    let mut expected = vec![
        format!("create fresh {message}"),
        format!("delete doomed {message}"),
        format!("update kept {message}"),
    ];
    expected.sort();
    assert_eq!(settled(&log, 3).await, expected);
    log.lock().unwrap().clear();

    // one that fails before a definition is read reports nothing (a pin of that boundary: it
    // holds without the reporting too)
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": ["not an object"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(settled(&log, 1).await, Vec::<String>::new());
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_hook_answering_not_found_still_reports_the_import_to_the_error_hooks() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let log: Log = Arc::default();
    let mut ext = slonbase::Extensions::default();
    error_hooks(&mut ext, &log);
    ext.hooks
        .on_collection_validate
        .add(&[], |e, next| async move {
            if name(&e) == "missing" {
                return Err(ApiError::not_found());
            }
            next.run(e).await
        });
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [{ "name": "missing", "type": "base" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    let message = res["message"].as_str().unwrap().to_string();
    assert_eq!(
        settled(&log, 1).await,
        [format!("create missing {message}")]
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_a_validate_hook_does_to_the_collection_doesnt_fail_the_import() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_collection_validate
        .add(&[], |mut e, next| async move {
            e.collection.insert("fields".into(), json!("not a list"));
            next.run(e).await
        });
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [
            { "name": "kept", "type": "base", "fields": [{ "name": "x", "type": "text" }] },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, stored) = go(&app, &token, "GET", "/api/collections/kept", None).await;
    assert!(
        stored["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "x"),
        "{stored}"
    );
    tdb.drop_db().await;
}
