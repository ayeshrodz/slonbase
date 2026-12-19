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
