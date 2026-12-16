//! `PUT` upserts, by id and by the fields of a unique index (`?onConflict=`).

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

async fn admin(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

async fn put(app: &Arc<App>, query: &str, body: Value) -> (StatusCode, Value) {
    let uri = format!("/api/collections/products/records{query}");
    request(app, "PUT", &uri, &[], Some(body)).await
}

async fn count(app: &Arc<App>, token: &str) -> i64 {
    let (_, res) = admin(app, token, "GET", "/api/collections/products/records", None).await;
    res["totalItems"]
        .as_i64()
        .unwrap_or_else(|| panic!("{res}"))
}

/// Products anyone may create, and update while they aren't locked.
async fn seed(app: &Arc<App>, token: &str) {
    let (status, res) = admin(
        app,
        token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "products",
            "listRule": "",
            "createRule": "",
            "updateRule": "locked = false",
            "fields": [
                { "name": "sku", "type": "text" },
                { "name": "code", "type": "text" },
                { "name": "shop", "type": "number" },
                { "name": "price", "type": "number" },
                { "name": "locked", "type": "bool" },
                { "name": "secret", "type": "text", "hidden": true },
            ],
            "indexes": [
                "CREATE UNIQUE INDEX i_sku ON products (sku) WHERE sku != ''",
                "CREATE UNIQUE INDEX i_code ON products (code COLLATE NOCASE, shop) WHERE code != ''",
                "CREATE UNIQUE INDEX i_secret ON products (secret) WHERE secret != ''",
                "CREATE INDEX i_price ON products (price)",
                "CREATE UNIQUE INDEX i_part ON products (price) WHERE locked = true",
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

#[tokio::test]
async fn upserts_match_on_the_fields_of_a_unique_index() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;

    let (status, first) = put(&app, "?onConflict=sku", json!({ "sku": "a1", "price": 5 })).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["price"], 5);
    // the same key updates that record, whose id stays
    let (status, second) = put(
        &app,
        "?onConflict=sku",
        json!({ "sku": "a1", "price": 6, "id": "otheridotheridx" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["id"], first["id"]);
    assert_eq!(second["price"], 6);
    assert_eq!(count(&app, &token).await, 1);

    // two fields, one of them ignoring case
    let (_, made) = put(
        &app,
        "?onConflict=code,shop",
        json!({ "code": "Ab", "shop": 1, "price": 1 }),
    )
    .await;
    let (status, updated) = put(
        &app,
        "?onConflict=shop,code",
        json!({ "code": "aB", "shop": "1", "price": 2 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["id"], made["id"]);
    let (_, other) = put(
        &app,
        "?onConflict=code,shop",
        json!({ "code": "ab", "shop": 2 }),
    )
    .await;
    assert_ne!(other["id"], made["id"]);

    // by id, as in a batch
    let (status, res) = put(&app, "", json!({ "id": first["id"], "price": 7 })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (res["sku"].as_str(), res["price"].as_i64()),
        (Some("a1"), Some(7))
    );
    let before = count(&app, &token).await;
    let (status, res) = put(&app, "", json!({ "price": 8 })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(count(&app, &token).await, before + 1);

    // the update rule holds: a locked record looks absent, and its key is taken
    let uri = format!(
        "/api/collections/products/records/{}",
        first["id"].as_str().unwrap()
    );
    let (status, _) = admin(&app, &token, "PATCH", &uri, Some(json!({ "locked": true }))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, res) = put(&app, "?onConflict=sku", json!({ "sku": "a1", "price": 9 })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (_, res) = admin(&app, &token, "GET", &uri, None).await;
    assert_eq!(res["price"], 7);
    tdb.drop_db().await;
}

#[tokio::test]
async fn upsert_keys_that_cannot_match_are_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    for (query, body) in [
        // not unique, not all the fields, only part of the rows
        ("?onConflict=price", json!({ "price": 1 })),
        ("?onConflict=code", json!({ "code": "x" })),
        ("?onConflict=sku,code", json!({ "sku": "a", "code": "x" })),
        ("?onConflict=locked", json!({ "locked": true })),
        ("?onConflict=nope", json!({ "nope": 1 })),
        // a hidden field
        ("?onConflict=secret", json!({ "secret": "x" })),
        // no value to match
        ("?onConflict=sku", json!({ "price": 1 })),
        ("?onConflict=sku", json!({ "sku": "" })),
        ("?onConflict=sku", json!({ "sku": ["a"] })),
        ("?onConflict=code,shop", json!({ "code": "x", "shop": "x" })),
    ] {
        let (status, res) = put(&app, query, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {body}: {res}");
    }
    assert_eq!(count(&app, &token).await, 0);
    let (status, res) = admin(
        &app,
        &token,
        "PUT",
        "/api/collections/products/records?onConflict=secret",
        Some(json!({ "secret": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn upserts_of_one_key_at_once_make_one_record() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    let mut set = tokio::task::JoinSet::new();
    for price in 0..8 {
        let app = app.clone();
        set.spawn(async move {
            put(
                &app,
                "?onConflict=sku",
                json!({ "sku": "same", "price": price }),
            )
            .await
        });
    }
    while let Some(done) = set.join_next().await {
        let (status, res) = done.unwrap();
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    assert_eq!(count(&app, &token).await, 1);
    tdb.drop_db().await;
}

#[tokio::test]
async fn batches_upsert_by_key() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true, "maxRequests": 10, "timeout": 30 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let upsert = |price: i64| {
        json!({
            "method": "PUT",
            "url": "/api/collections/products/records?onConflict=sku",
            "body": { "sku": "b1", "price": price },
        })
    };
    let (status, res) = request(
        &app,
        "POST",
        "/api/batch",
        &[],
        Some(json!({ "requests": [upsert(1), upsert(2)] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res[0]["body"]["id"], res[1]["body"]["id"], "{res}");
    assert_eq!(res[1]["body"]["price"], 2);
    assert_eq!(count(&app, &token).await, 1);
    tdb.drop_db().await;
}

#[tokio::test]
async fn rules_of_an_upsert_by_key_see_no_body_id_when_it_updates() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "products",
            "listRule": "",
            "createRule": "",
            "updateRule": "@request.body.id:isset = false",
            "fields": [
                { "name": "sku", "type": "text" },
                { "name": "price", "type": "number" },
            ],
            "indexes": ["CREATE UNIQUE INDEX i_sku ON products (sku) WHERE sku != ''"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, first) = put(&app, "?onConflict=sku", json!({ "sku": "a1", "price": 1 })).await;
    // the body's id isn't the record's, so the update rule doesn't see it
    let (status, res) = put(
        &app,
        "?onConflict=sku",
        json!({ "sku": "a1", "price": 2, "id": "otheridotheridx" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["id"], first["id"]);
    assert_eq!(res["price"], 2);
    // a create still takes it
    let (status, res) = put(
        &app,
        "?onConflict=sku",
        json!({ "sku": "a2", "id": "otheridotheridx" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["id"], "otheridotheridx");
    tdb.drop_db().await;
}
