//! A required relation keeps the record it points to, whatever the ids of the two records.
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
async fn a_required_relation_holds_when_both_records_share_an_id() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let make = |body: Value| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{res}");
        }
    };
    make(json!({ "id": "pbc_owners000001", "name": "owners", "listRule": "", "viewRule": "", "fields": [{ "name": "name", "type": "text" }] })).await;
    make(json!({ "name": "profiles", "listRule": "", "viewRule": "", "fields": [
        { "name": "owner", "type": "relation", "collectionId": "pbc_owners000001", "maxSelect": 1, "required": true },
    ] })).await;
    make(json!({ "name": "teams", "listRule": "", "viewRule": "", "fields": [
        { "name": "members", "type": "relation", "collectionId": "pbc_owners000001", "maxSelect": 5, "minSelect": 2 },
    ] })).await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/owners/records",
        Some(json!({ "id": "shared000000001", "name": "a" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, other) = call(
        &app,
        &token,
        "POST",
        "/api/collections/owners/records",
        Some(json!({ "name": "b" })),
    )
    .await;
    let other_id = other["id"].as_str().unwrap().to_string();

    // the profile has the same id as the owner it requires
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/profiles/records",
        Some(json!({ "id": "shared000000001", "owner": "shared000000001" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/owners/records/shared000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (_, profile) = call(
        &app,
        &token,
        "GET",
        "/api/collections/profiles/records/shared000000001",
        None,
    )
    .await;
    assert_eq!(profile["owner"], "shared000000001", "{profile}");

    // a relation that must keep two can't lose one of them
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/teams/records",
        Some(json!({ "members": ["shared000000001", other_id] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/owners/records/{other_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_optional_relation_may_end_up_empty() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for body in [
        json!({ "id": "pbc_owners000002", "name": "people", "listRule": "", "viewRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        json!({ "name": "groups", "listRule": "", "viewRule": "", "fields": [
            { "name": "members", "type": "relation", "collectionId": "pbc_owners000002", "maxSelect": 5, "minSelect": 1 },
        ] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let (_, person) = call(
        &app,
        &token,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "name": "a" })),
    )
    .await;
    let id = person["id"].as_str().unwrap().to_string();
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/groups/records",
        Some(json!({ "members": [id] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the only member goes: the list is empty, which an optional relation allows
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/people/records/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_cascade_removes_what_a_minimum_would_have_blocked_whatever_the_order() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for body in [
        json!({ "id": "pbc_owners000003", "name": "members", "listRule": "", "viewRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        // `list` comes first and needs two, `owner` (declared after it) deletes the team with it
        json!({ "name": "teams", "listRule": "", "viewRule": "", "fields": [
            { "name": "list", "type": "relation", "collectionId": "pbc_owners000003", "maxSelect": 5, "minSelect": 2 },
            { "name": "owner", "type": "relation", "collectionId": "pbc_owners000003", "maxSelect": 1, "cascadeDelete": true },
        ] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let make = |name: &'static str| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let (_, r) = call(
                &app,
                &token,
                "POST",
                "/api/collections/members/records",
                Some(json!({ "name": name })),
            )
            .await;
            r["id"].as_str().unwrap().to_string()
        }
    };
    let (a, b) = (make("a").await, make("b").await);
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/teams/records",
        Some(json!({ "list": [a, b], "owner": a })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the team goes with its owner, so its minimum isn't left short
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/members/records/{a}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, teams) = call(&app, &token, "GET", "/api/collections/teams/records", None).await;
    assert_eq!(teams["totalItems"], 0, "{teams}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_block_by_a_minimum_undoes_what_a_cascade_deleted() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for body in [
        json!({ "id": "pbc_owners000004", "name": "people", "listRule": "", "viewRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        json!({ "name": "cards", "listRule": "", "viewRule": "", "fields": [
            { "name": "owner", "type": "relation", "collectionId": "pbc_owners000004", "maxSelect": 1, "cascadeDelete": true },
        ] }),
        json!({ "name": "crews", "listRule": "", "viewRule": "", "fields": [
            { "name": "members", "type": "relation", "collectionId": "pbc_owners000004", "maxSelect": 5, "minSelect": 2 },
        ] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let mut ids = Vec::new();
    for name in ["a", "b"] {
        let (_, r) = call(
            &app,
            &token,
            "POST",
            "/api/collections/people/records",
            Some(json!({ "name": name })),
        )
        .await;
        ids.push(r["id"].as_str().unwrap().to_string());
    }
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/cards/records",
        Some(json!({ "owner": ids[0] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/crews/records",
        Some(json!({ "members": ids })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the crew keeps two members, so the delete is refused, and the card it removed comes back
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/people/records/{}", ids[0]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (_, cards) = call(&app, &token, "GET", "/api/collections/cards/records", None).await;
    assert_eq!(cards["totalItems"], 1, "{cards}");
    tdb.drop_db().await;
}
