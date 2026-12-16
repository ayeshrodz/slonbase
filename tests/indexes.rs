//! Index methods, operator classes and expression indexes.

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
    body: Value,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(
        app,
        method,
        uri,
        &[("authorization", auth.as_str())],
        Some(body),
    )
    .await
}

fn things(indexes: &[&str]) -> Value {
    json!({
        "name": "things",
        "fields": [
            { "name": "title", "type": "text" },
            { "name": "meta", "type": "json" },
            { "name": "tags", "type": "select", "values": ["a", "b"], "maxSelect": 2 },
            { "name": "count", "type": "number" },
        ],
        "indexes": indexes,
    })
}

/// The definitions PostgreSQL holds for the collection's own indexes, by name.
async fn defined(tdb: &TestDb) -> std::collections::BTreeMap<String, String> {
    let db = tdb.pool().get().await.unwrap();
    db.query(
        "SELECT indexname, indexdef FROM pg_indexes
         WHERE schemaname = 'slonbase' AND tablename = 'things' AND indexname LIKE 'i\\_%'",
        &[],
    )
    .await
    .unwrap()
    .into_iter()
    .map(|row| (row.get(0), row.get(1)))
    .collect()
}

#[tokio::test]
async fn every_kind_of_index_is_built_and_kept() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let indexes = [
        "CREATE INDEX i_meta ON things USING gin (meta jsonb_path_ops)",
        "CREATE INDEX i_tags ON things USING gin (tags)",
        "CREATE INDEX i_lower ON things (lower(title))",
        "CREATE UNIQUE INDEX i_nocase ON things (title COLLATE NOCASE)",
        "CREATE INDEX i_sku ON things (meta->>'sku')",
        "CREATE INDEX i_covering ON things (count DESC) INCLUDE (title)",
        "CREATE INDEX i_brin ON things USING brin (count)",
        "CREATE INDEX i_hash ON things USING hash (title)",
    ];
    let (status, created) = admin(&app, &token, "POST", "/api/collections", things(&indexes)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let built = defined(&tdb).await;
    for (name, part) in [
        ("i_meta", "USING gin (meta jsonb_path_ops)"),
        ("i_tags", "USING gin (tags)"),
        ("i_lower", "(lower(title))"),
        ("i_nocase", "(lower(title))"),
        ("i_sku", "((meta #>> '{sku}'::text[]))"),
        ("i_covering", "(count DESC) INCLUDE (title)"),
        ("i_brin", "USING brin (count)"),
        ("i_hash", "USING hash (title)"),
    ] {
        assert!(built[name].contains(part), "{name}: {}", built[name]);
    }

    // saving the collection again changes nothing, and a removed index is dropped
    let (status, saved) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/things",
        json!({ "indexes": created["indexes"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["indexes"], created["indexes"]);
    assert_eq!(defined(&tdb).await, built);
    let (status, saved) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/things",
        json!({ "indexes": [created["indexes"][0]] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(defined(&tdb).await.len(), 1);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_nocase_unique_index_refuses_another_case() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let index = "CREATE UNIQUE INDEX i_nocase ON things (title COLLATE NOCASE)";
    let (status, res) = admin(&app, &token, "POST", "/api/collections", things(&[index])).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let records = "/api/collections/things/records";
    let (status, res) = admin(&app, &token, "POST", records, json!({ "title": "Abc" })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(&app, &token, "POST", records, json!({ "title": "aBC" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["title"]["code"], "validation_not_unique",
        "{res}"
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_cant_be_built_is_a_validation_error() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for index in [
        // no operator class for text
        "CREATE INDEX i_x ON things USING gin (title)",
        // the extension isn't there
        "CREATE INDEX i_x ON things USING gin (title gin_trgm_ops)",
        // an operator class for another type
        "CREATE INDEX i_x ON things USING gin (title jsonb_path_ops)",
        "CREATE INDEX i_x ON things USING hash (title, count)",
        "CREATE INDEX i_x ON things (meta)",
        "CREATE INDEX i_x ON things (title->>'a')",
        "CREATE INDEX i_x ON things (lower(count))",
        "CREATE INDEX i_x ON things (title) INCLUDE (nothing)",
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/collections", things(&[index])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{index}: {res}");
    }
    let trgm = "CREATE INDEX i_x ON things USING gin (title gin_trgm_ops)";
    let (_, res) = admin(&app, &token, "POST", "/api/collections", things(&[trgm])).await;
    assert!(
        res["message"]
            .as_str()
            .unwrap()
            .contains("CREATE EXTENSION pg_trgm"),
        "{res}"
    );

    let db = tdb.pool().get().await.unwrap();
    db.batch_execute("CREATE EXTENSION pg_trgm").await.unwrap();
    let (status, res) = admin(&app, &token, "POST", "/api/collections", things(&[trgm])).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_nocase_identity_signs_in_with_any_case() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for (name, collate, signs_in) in [("folded", " COLLATE NOCASE", true), ("exact", "", false)] {
        let (status, res) = admin(
            &app,
            &token,
            "POST",
            "/api/collections",
            json!({
                "name": name, "type": "auth",
                "fields": [{ "name": "username", "type": "text" }],
                "indexes": [format!("CREATE UNIQUE INDEX u_{name} ON {name} (username{collate})")],
                "passwordAuth": { "enabled": true, "identityFields": ["username"] },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let (status, res) = admin(
            &app,
            &token,
            "POST",
            &format!("/api/collections/{name}/records"),
            json!({
                "username": "Ada", "email": "ada@example.com",
                "password": "user-password-1", "passwordConfirm": "user-password-1",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let (status, res) = request(
            &app,
            "POST",
            &format!("/api/collections/{name}/auth-with-password"),
            &[],
            Some(json!({ "identity": "aDA", "password": "user-password-1" })),
        )
        .await;
        assert_eq!(status == StatusCode::OK, signs_in, "{name}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_json_key_named_null_is_indexed_and_filtered() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let index = "CREATE UNIQUE INDEX i_null ON things (meta->>'null')";
    let (status, res) = admin(&app, &token, "POST", "/api/collections", things(&[index])).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let records = "/api/collections/things/records";
    let meta = json!({ "meta": { "null": "x" } });
    let (status, res) = admin(&app, &token, "POST", records, meta.clone()).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(&app, &token, "POST", records, meta).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    let filter = format!("{records}?filter=meta.null%3D'x'");
    let auth = format!("Bearer {token}");
    let (status, res) = request(&app, "GET", &filter, &[("authorization", &auth)], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 1, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn only_an_index_over_every_identity_makes_sign_in_case_insensitive() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // (the users, whether "aDA" signs in as "Ada")
    for (name, indexes, signs_in) in [
        // folded only for verified accounts: "Ada" and "ada" can both exist
        (
            "partial",
            vec![
                "CREATE UNIQUE INDEX u_partial ON partial (username)",
                "CREATE UNIQUE INDEX f_partial ON partial (username COLLATE NOCASE) WHERE verified = TRUE",
            ],
            false,
        ),
        // empty usernames don't count
        (
            "nonempty",
            vec![
                "CREATE UNIQUE INDEX u_nonempty ON nonempty (username COLLATE NOCASE) WHERE username != ''",
            ],
            true,
        ),
    ] {
        let (status, res) = admin(
            &app,
            &token,
            "POST",
            "/api/collections",
            json!({
                "name": name, "type": "auth",
                "fields": [{ "name": "username", "type": "text" }],
                "indexes": indexes,
                "passwordAuth": { "enabled": true, "identityFields": ["username"] },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let users: &[&str] = if signs_in { &["Ada"] } else { &["Ada", "ada"] };
        for (i, username) in users.iter().enumerate() {
            let (status, res) = admin(
                &app,
                &token,
                "POST",
                &format!("/api/collections/{name}/records"),
                json!({
                    "username": username, "email": format!("u{i}@example.com"),
                    "password": format!("user-password-{i}"),
                    "passwordConfirm": format!("user-password-{i}"),
                }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{res}");
        }
        let uri = format!("/api/collections/{name}/auth-with-password");
        let sign_in = |identity: &str, password: &str| {
            let body = json!({ "identity": identity, "password": password });
            request(&app, "POST", &uri, &[], Some(body))
        };
        let (status, res) = sign_in("aDA", "user-password-0").await;
        assert_eq!(status == StatusCode::OK, signs_in, "{name}: {res}");
        if !signs_in {
            // each spelling is its own account
            for (identity, password) in [("Ada", "user-password-0"), ("ada", "user-password-1")] {
                let (status, res) = sign_in(identity, password).await;
                assert_eq!(status, StatusCode::OK, "{name} {identity}: {res}");
                assert_eq!(res["record"]["username"], identity, "{res}");
            }
        }
    }
    tdb.drop_db().await;
}
