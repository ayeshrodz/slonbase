//! What a request is answered while the database can't be reached: 503, never a guest's view.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

/// A request with `token` as its `Authorization`.
async fn send(
    app: &Arc<App>,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let headers: Vec<(&str, &str)> = token.iter().map(|t| ("authorization", *t)).collect();
    request(app, method, uri, &headers, body).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outage_is_answered_503_and_never_as_a_guest() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let (status, res) = send(
        &app,
        "POST",
        "/api/collections",
        Some(&admin),
        Some(json!({ "name": "posts", "type": "base", "listRule": "",
                     "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, key) = send(
        &app,
        "POST",
        "/api/team/keys",
        Some(&admin),
        Some(json!({ "name": "CI", "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let key = key["key"].as_str().unwrap().to_string();

    // the database refuses connections, and those that exist are ended
    admin_exec(
        &tdb.admin_url,
        &format!("ALTER DATABASE {} ALLOW_CONNECTIONS false", tdb.name),
    )
    .await;
    admin_exec(
        &tdb.admin_url,
        &format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{}'",
            tdb.name
        ),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let posts = "/api/collections/posts/records";
    for (who, token) in [
        ("session", Some(&admin)),
        ("key", Some(&key)),
        ("guest", None),
    ] {
        let (status, res) = send(&app, "GET", posts, token.map(String::as_str), None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{who}: {res}");
        assert_eq!(
            res["message"], "The database is unavailable; try again.",
            "{who}"
        );
    }
    let (status, res) = send(&app, "GET", "/api/health", None, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{res}");

    admin_exec(
        &tdb.admin_url,
        &format!("ALTER DATABASE {} ALLOW_CONNECTIONS true", tdb.name),
    )
    .await;
    let (status, res) = send(&app, "GET", posts, Some(&key), None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

/// The health check takes its connection as requests do, the jobs' reserve included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn health_is_well_while_requests_can_still_be_served() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _admin, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    let mut held = Vec::new();
    for _ in 0..core.pool.status().max_size {
        held.push(core.pool.get().await.unwrap());
    }
    let (status, res) = send(&app, "GET", "/api/health", None, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    drop(held);
    tdb.drop_db().await;
}
