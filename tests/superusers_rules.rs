//! The `_superusers` collection keeps its API rules null (superusers only), for every caller.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use axum::http::StatusCode;
use serde_json::json;

use common::*;

#[tokio::test]
async fn the_superusers_rules_cannot_be_opened() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    for rule in [
        "createRule",
        "listRule",
        "viewRule",
        "updateRule",
        "deleteRule",
    ] {
        let (status, res) = request(
            &app,
            "PATCH",
            "/api/collections/_superusers",
            &[("authorization", auth.as_str())],
            Some(json!({ rule: "" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{rule}: {res}");
        assert!(res["data"][rule]["message"].is_string(), "{rule}: {res}");
    }
    // guests still can't create a superuser
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/_superusers/records",
        &[],
        Some(json!({ "email": "evil@example.com", "password": "a-long-password-1", "passwordConfirm": "a-long-password-1" })),
    )
    .await;
    assert!(!status.is_success(), "{status} {res}");
    // and the rules stay as they are
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/_superusers",
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res["createRule"].is_null(), "{res}");
    tdb.drop_db().await;
}
