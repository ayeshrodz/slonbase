//! The collection hooks an import runs, as a single create or update does. See `setup_flow.rs`
//! for how to point the tests at a database.

mod common;

use std::sync::{Arc, Mutex};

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

#[tokio::test]
async fn an_import_runs_the_validate_hook_of_each_collection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut ext = slonbase::Extensions::default();
    {
        let seen = seen.clone();
        ext.hooks.on_collection_validate.add(&[], move |e, next| {
            let seen = seen.clone();
            async move {
                let name = e.collection["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                seen.lock().unwrap().push(name.clone());
                if name == "refused" {
                    return Err(ApiError::bad_request("Not this collection."));
                }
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
    assert_eq!(*seen.lock().unwrap(), ["fine", "refused"]);
    let (status, _) = go(&app, &token, "GET", "/api/collections/fine", None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a refused import left a collection"
    );

    // an update is validated too
    let (status, res) = go(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "fine", "fields": [{ "name": "x", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    seen.lock().unwrap().clear();
    let (status, res) = go(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [{ "name": "fine", "listRule": "" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(*seen.lock().unwrap(), ["fine"]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_failed_import_reaches_the_after_error_hooks() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut ext = slonbase::Extensions::default();
    {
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

    // an import the database refuses: a new collection and a changed one, and one it deletes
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
    let expected = [
        format!("create fresh {message}"),
        format!("update kept {message}"),
        format!("delete doomed {message}"),
    ];
    for _ in 0..100 {
        if log.lock().unwrap().len() >= expected.len() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let mut seen = log.lock().unwrap().clone();
    seen.sort();
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(seen, expected);
    tdb.drop_db().await;
}
