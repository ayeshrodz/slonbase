//! Names that a route or PostgreSQL has a use for: each is either usable or refused.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn a_collection_named_import_and_fields_named_like_system_columns() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let send = async |method: &str, uri: &str, body: Option<Value>| {
        request(&app, method, uri, &headers, body).await
    };

    let body = json!({ "name": "import", "fields": [] });
    let (status, res) = send("POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let uri = "/api/collections/import";
    let (status, res) = send("GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["name"], "import", "{res}");
    let (status, res) = send("PATCH", uri, Some(json!({ "listRule": "" }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the import is still there
    let collections = json!({ "collections": [{ "name": "imported", "fields": [] }] });
    let (status, res) = send("PUT", uri, Some(collections)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = send("DELETE", uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    for name in ["xmin", "xmax", "cmin", "cmax", "ctid", "tableoid"] {
        let body = json!({ "name": "columns", "fields": [{ "name": name, "type": "text" }] });
        let (status, res) = send("POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {res}");
        assert_eq!(
            res["data"]["fields"]["1"]["name"]["message"], "The name is reserved.",
            "{res}"
        );
    }
    // PostgreSQL tells these apart, so such fields can still be saved
    let body = json!({ "name": "columns", "fields": [{ "name": "XMIN", "type": "text" }] });
    let (status, res) = send("POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}
