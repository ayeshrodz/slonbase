//! The request policy in front of the API (`http_policy`) and who may use the projects and the
//! fleet: maintenance takes the credentials and paths the handlers take, refusals are logged
//! with their error, a batch is held to its own limit, and missing credentials answer 401.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn as_(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

fn encode(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn settings(app: &Arc<App>, token: &str, patch: Value) {
    let (status, res) = as_(app, token, "PATCH", "/api/settings", Some(patch)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// A superuser with a role, and its sign-in token.
async fn member(app: &Arc<App>, owner: &str, email: &str, role: &str) -> String {
    let password = "member-password-1";
    let (status, res) = as_(
        app,
        owner,
        "POST",
        "/api/collections/_superusers/records",
        Some(json!({ "email": email, "password": password, "passwordConfirm": password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["id"].as_str().unwrap();
    let (status, res) = as_(
        app,
        owner,
        "PATCH",
        &format!("/api/team/members/{id}"),
        Some(json!({ "role": role })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, login) = request(
        app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": email, "password": password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{login}");
    login["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn maintenance_lets_a_superusers_api_key_through() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, key) = as_(
        &app,
        &token,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "deploys", "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let key = key["key"].as_str().unwrap().to_string();
    settings(&app, &token, json!({ "security": { "maintenance": true } })).await;
    // a key acts for a superuser, as a sign-in token does
    let (status, res) = as_(&app, &key, "GET", "/api/collections", None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, _) = request(&app, "GET", "/api/collections", &[], None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    tdb.drop_db().await;
}

#[tokio::test]
async fn maintenance_reads_the_path_as_the_handlers_do() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    settings(&app, &token, json!({ "security": { "maintenance": true } })).await;
    // a percent-encoded name is the superusers collection to the handler, so the sign-in screen
    // gets it during maintenance too
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/%5Fsuperusers/auth-methods",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn refusals_are_logged_with_their_error() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    settings(
        &app,
        &token,
        json!({ "security": { "maintenance": true, "maintenanceMessage": "Back at 14:00 UTC." } }),
    )
    .await;
    let (status, _) = request(&app, "GET", "/api/collections", &[], None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    settings(
        &app,
        &token,
        json!({ "security": { "maintenance": false, "maxUploadMb": 1 } }),
    )
    .await;
    let (status, _, _) = raw_request(
        &app,
        "POST",
        "/api/collections/_superusers/records",
        &[("content-type", "application/json")],
        vec![b' '; 1_100_000],
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    for (code, error) in [
        (503, "Back at 14:00 UTC."),
        (413, "The request is larger than 1 MB."),
    ] {
        let mut logged = Value::Null;
        for _ in 0..150 {
            let filter = encode(&format!("data.status = {code}"));
            let (status, res) = as_(
                &app,
                &token,
                "GET",
                &format!("/api/logs?perPage=1&filter={filter}"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{res}");
            logged = res["items"][0]["data"].clone();
            if !logged.is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(logged["error"], error, "{code}: {logged}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_batch_is_held_to_its_own_limit_not_the_upload_limit() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    settings(
        &app,
        &token,
        json!({
            "security": { "maxUploadMb": 1 },
            // (the time limit is not under test, and hashing the password in a debug build on a
            // loaded machine can take longer than the default 3 seconds)
            "batch": {
                "enabled": true,
                "maxRequests": 5,
                "maxBodySize": 4 * 1024 * 1024,
                "timeout": 60,
            },
        }),
    )
    .await;
    // 1.5 MB: over the upload limit, within the batch's
    let mut body = br#"{"requests":[{"method":"POST","url":"/api/collections/_superusers/records","body":{"email":"batch@example.com","password":"batch-password-1","passwordConfirm":"batch-password-1"}}]}"#.to_vec();
    body.extend(std::iter::repeat_n(b' ', 1_500_000));
    let auth = format!("Bearer {token}");
    let (status, _, res) = raw_request(
        &app,
        "POST",
        "/api/batch",
        &[
            ("content-type", "application/json"),
            ("authorization", auth.as_str()),
        ],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&res));
    tdb.drop_db().await;
}

#[tokio::test]
async fn projects_and_the_fleet_ask_for_credentials() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app(&tdb).await;
    // without credentials: 401, as everywhere else a superuser is needed
    for uri in ["/api/projects", "/api/projects/overview"] {
        let (status, res) = request(&app, "GET", uri, &[], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_viewer_is_one_without_the_guards_role_too() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let viewer = member(&app, &token, "viewer@example.com", "viewer").await;
    let core = app.core().unwrap();
    // authenticated as a handler outside the guard would be: the role isn't resolved yet
    let auth = slonbase::auth::authenticate(&core, &viewer).await;
    assert!(auth.role.is_none());
    assert!(slonbase::roles::is_viewer(&core, &auth));
    let owner = slonbase::auth::authenticate(&core, &token).await;
    assert!(!slonbase::roles::is_viewer(&core, &owner));
    tdb.drop_db().await;
}
