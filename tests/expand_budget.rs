//! `expand` is bounded in the relations it names and in the records it returns.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn call(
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
async fn a_cycle_of_relations_cannot_multiply_records_without_end() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "id": "pbc_writers00001", "name": "writers", "listRule": "", "viewRule": "",
            "fields": [{ "name": "name", "type": "text" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(&app, &token, "POST", "/api/collections", Some(json!({
        "name": "articles", "listRule": "", "viewRule": "",
        "fields": [
            { "name": "title", "type": "text" },
            { "name": "writer", "type": "relation", "collectionId": "pbc_writers00001", "maxSelect": 1 },
        ],
    }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, writer) = call(
        &app,
        &token,
        "POST",
        "/api/collections/writers/records",
        Some(json!({ "name": "w" })),
    )
    .await;
    let writer_id = writer["id"].as_str().unwrap().to_string();
    let batch: Vec<Value> = (0..60)
        .map(|i| {
            json!({
                "method": "POST", "url": "/api/collections/articles/records",
                "body": { "title": format!("a{i}"), "writer": writer_id },
            })
        })
        .collect();
    call(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true, "maxRequests": 100 } })),
    )
    .await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/batch",
        Some(json!({ "requests": batch })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // an ordinary expand works
    let (status, res) = call(
        &app,
        &token,
        "GET",
        "/api/collections/articles/records?perPage=60&expand=writer",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["items"][0]["expand"]["writer"]["name"], "w");

    // going back and forth multiplies the copies at every step: refused, not built
    let path = "writer.articles_via_writer.writer.articles_via_writer.writer.articles_via_writer";
    let (status, res) = call(
        &app,
        &token,
        "GET",
        &format!("/api/collections/articles/records?perPage=60&expand={path}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    // a long list of relations is cut at a limit rather than followed
    let many: Vec<String> = (0..100).map(|i| format!("r{i}")).collect();
    let (status, _) = call(
        &app,
        &token,
        "GET",
        &format!(
            "/api/collections/articles/records?expand={}",
            many.join(",")
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    tdb.drop_db().await;
}
