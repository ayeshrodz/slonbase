//! What `@request.context` is wherever a rule is checked. See `setup_flow.rs` for how to point
//! the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn send(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", &auth)], body).await
}

async fn ok(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Option<Value>) -> Value {
    let (status, res) = send(app, token, method, uri, body).await;
    assert!(status.is_success(), "{method} {uri} -> {status}: {res}");
    res
}

#[tokio::test]
async fn expand_is_its_own_context() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let collection = "/api/collections";
    let hidden = ok(
        &app,
        &admin,
        "POST",
        collection,
        Some(json!({
            "name": "direct", "viewRule": "@request.context != \"expand\"",
            "fields": [{ "name": "title", "type": "text" }]
        })),
    )
    .await;
    let embedded = ok(
        &app,
        &admin,
        "POST",
        collection,
        Some(json!({
            "name": "embedded", "viewRule": "@request.context = \"expand\"",
            "fields": [{ "name": "title", "type": "text" }]
        })),
    )
    .await;
    ok(
        &app,
        &admin,
        "POST",
        collection,
        Some(json!({
            "name": "posts", "viewRule": "",
            "fields": [
                { "name": "direct", "type": "relation", "collectionId": hidden["id"] },
                { "name": "embedded", "type": "relation", "collectionId": embedded["id"] }
            ]
        })),
    )
    .await;
    let mut ids = Vec::new();
    for name in ["direct", "embedded"] {
        let uri = format!("/api/collections/{name}/records");
        let record = ok(&app, &admin, "POST", &uri, Some(json!({ "title": name }))).await;
        ids.push(record["id"].as_str().unwrap().to_string());
    }
    let post = ok(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "direct": ids[0], "embedded": ids[1] })),
    )
    .await;

    let uri = format!(
        "/api/collections/posts/records/{}?expand=direct,embedded",
        post["id"].as_str().unwrap()
    );
    let (status, res) = request(&app, "GET", &uri, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["expand"]["embedded"]["title"], "embedded", "{res}");
    assert!(res["expand"].get("direct").is_none(), "{res}");

    // asked for directly, it is the other way around
    for (name, id, found) in [("direct", &ids[0], true), ("embedded", &ids[1], false)] {
        let uri = format!("/api/collections/{name}/records/{id}");
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status == StatusCode::OK, found, "{uri}: {res}");
    }

    tdb.drop_db().await;
}

#[tokio::test]
async fn a_protected_file_is_its_own_context() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    ok(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "docs", "viewRule": "@request.context = \"protectedFile\"",
            "fields": [{ "name": "file", "type": "file", "protected": true }]
        })),
    )
    .await;
    let (content_type, body) = multipart(&[], &[("file", "a.txt", b"text")]);
    let auth = format!("Bearer {admin}");
    let headers = [
        ("content-type", content_type.as_str()),
        ("authorization", auth.as_str()),
    ];
    let uri = "/api/collections/docs/records";
    let (status, _, bytes) = raw_request(&app, "POST", uri, &headers, body).await;
    assert_eq!(status, StatusCode::OK);
    let record: Value = serde_json::from_slice(&bytes).unwrap();
    let id = record["id"].as_str().unwrap();
    let file = format!("/api/files/docs/{id}/{}", record["file"].as_str().unwrap());

    let (status, _, _) = raw_request(&app, "GET", &file, &[], Vec::new()).await;
    assert_eq!(status, StatusCode::OK, "{file}");
    let (status, res) = request(&app, "GET", &format!("{uri}/{id}"), &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");

    tdb.drop_db().await;
}

#[tokio::test]
async fn batches_and_password_sign_ins_are_their_own_contexts() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    ok(
        &app,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true, "maxRequests": 10 } })),
    )
    .await;
    ok(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "queued", "createRule": "@request.context = \"batch\"" })),
    )
    .await;
    let uri = "/api/collections/queued/records";
    let (status, res) = request(&app, "POST", uri, &[], Some(json!({}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let batch = json!({ "requests": [{ "method": "POST", "url": uri, "body": {} }] });
    let (status, res) = request(&app, "POST", "/api/batch", &[], Some(batch)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    for (name, rule, signs_in) in [
        ("with_password", "@request.context = \"password\"", true),
        (
            "without_password",
            "@request.context != \"password\"",
            false,
        ),
    ] {
        ok(
            &app,
            &admin,
            "POST",
            "/api/collections",
            Some(json!({ "name": name, "type": "auth", "authRule": rule })),
        )
        .await;
        ok(
            &app,
            &admin,
            "POST",
            &format!("/api/collections/{name}/records"),
            Some(json!({
                "email": "a@example.com",
                "password": "0123456789", "passwordConfirm": "0123456789"
            })),
        )
        .await;
        let (status, res) = request(
            &app,
            "POST",
            &format!("/api/collections/{name}/auth-with-password"),
            &[],
            Some(json!({ "identity": "a@example.com", "password": "0123456789" })),
        )
        .await;
        assert_eq!(status == StatusCode::OK, signs_in, "{name}: {res}");
        // a refresh is no password sign-in
        if signs_in {
            let token = res["token"].as_str().unwrap();
            let uri = format!("/api/collections/{name}/auth-refresh");
            let (status, res) = send(&app, token, "POST", &uri, None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
        }
    }

    tdb.drop_db().await;
}
