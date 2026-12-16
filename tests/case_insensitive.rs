//! Text fields with `caseInsensitive`.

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

fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn names(res: &Value) -> Vec<&str> {
    res["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{res}"))
        .iter()
        .map(|r| r["handle"].as_str().unwrap())
        .collect()
}

fn accounts(case_insensitive: bool) -> Value {
    json!({
        "name": "accounts",
        "listRule": "",
        "fields": [
            { "name": "handle", "type": "text", "caseInsensitive": case_insensitive },
            { "name": "code", "type": "text" },
        ],
        "indexes": ["CREATE UNIQUE INDEX i_handle ON accounts (handle) WHERE handle != ''"],
    })
}

async fn add(app: &Arc<App>, token: &str, handle: &str) -> (StatusCode, Value) {
    let body = json!({ "handle": handle, "code": handle });
    admin(
        app,
        token,
        "POST",
        "/api/collections/accounts/records",
        Some(body),
    )
    .await
}

async fn filtered(app: &Arc<App>, filter: &str) -> Value {
    let uri = format!(
        "/api/collections/accounts/records?sort=handle&filter={}",
        encode(filter)
    );
    let (status, res) = request(app, "GET", &uri, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{filter}: {res}");
    res
}

#[tokio::test]
async fn a_field_ignores_case() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(accounts(true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["fields"][1]["caseInsensitive"], true);
    assert!(res["fields"][2].get("caseInsensitive").is_none(), "{res}");
    for handle in ["bob", "Alice", "carol"] {
        let (status, res) = add(&app, &token, handle).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    // unique whatever the case
    let (status, res) = add(&app, &token, "ALICE").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["data"]["handle"]["code"], "validation_not_unique");

    for (filter, expected) in [
        ("handle = 'ALICE'", vec!["Alice"]),
        ("handle != 'BOB'", vec!["Alice", "carol"]),
        ("handle > 'B'", vec!["bob", "carol"]),
        ("handle ~ 'LIC'", vec!["Alice"]),
        ("handle !~ 'o'", vec!["Alice"]),
        ("handle:lower = 'alice'", vec!["Alice"]),
        ("code ~ handle", vec!["Alice", "bob", "carol"]),
        ("handle = code", vec!["Alice", "bob", "carol"]),
        // other fields are as they were
        ("code = 'alice'", vec![]),
        ("code ~ 'ALI'", vec!["Alice"]),
    ] {
        let res = filtered(&app, filter).await;
        assert_eq!(names(&res), expected, "{filter}");
    }

    // a view reads the field with its collation
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/accounts/records?sort=-handle",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(names(&res), ["carol", "bob", "Alice"]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn the_option_can_change() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, made) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(accounts(false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    for handle in ["Dan", "dan"] {
        let (status, res) = add(&app, &token, handle).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let set = |on: bool| {
        let mut fields = made["fields"].clone();
        fields[1]["caseInsensitive"] = json!(on);
        json!({ "fields": fields })
    };
    let collection = "/api/collections/accounts";
    // values that differ in case only would no longer be unique
    let (status, res) = admin(&app, &token, "PATCH", collection, Some(set(true))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let found = filtered(&app, "handle = 'dan'").await;
    assert_eq!(names(&found), ["dan"]);
    let uri = format!(
        "/api/collections/accounts/records/{}",
        found["items"][0]["id"].as_str().unwrap()
    );
    let (status, _) = admin(&app, &token, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, res) = admin(&app, &token, "PATCH", collection, Some(set(true))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(names(&filtered(&app, "handle = 'DAN'").await), ["Dan"]);
    let (status, res) = admin(&app, &token, "PATCH", collection, Some(set(false))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(names(&filtered(&app, "handle = 'DAN'").await).is_empty());

    // the id is compared as it is
    let mut fields = made["fields"].clone();
    fields[0]["caseInsensitive"] = json!(true);
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        collection,
        Some(json!({ "fields": fields })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn only_an_auth_token_key_is_compared_as_it_is() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, users) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "users", "type": "auth" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{users}");
    let mut fields = users["fields"].clone();
    for field in fields.as_array_mut().unwrap() {
        if field["name"] == "tokenKey" {
            field["caseInsensitive"] = json!(true);
        }
    }
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/users",
        Some(json!({ "fields": fields })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["data"]["fields"]
            .to_string()
            .contains("caseInsensitive"),
        "{res}"
    );

    // a base collection's own field of that name is an ordinary text field
    let base = json!({
        "name": "keys",
        "fields": [{ "name": "tokenKey", "type": "text", "caseInsensitive": true }],
    });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(base)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn search_works_through_views_and_relations() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let create = async |uri: &str, body: Value| {
        let (status, res) = admin(&app, &token, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res
    };
    let made = create("/api/collections", accounts(true)).await;
    create(
        "/api/collections",
        json!({
            "name": "notes",
            "fields": [
                { "name": "author", "type": "relation", "collectionId": made["id"], "maxSelect": 1 },
                { "name": "fans", "type": "relation", "collectionId": made["id"], "maxSelect": 3 },
            ],
        }),
    )
    .await;
    create(
        "/api/collections",
        json!({
            "name": "shown",
            "type": "view",
            "viewQuery": "SELECT id, handle, upper(code) AS shout FROM accounts",
        }),
    )
    .await;
    let (_, alice) = add(&app, &token, "Alice").await;
    create(
        "/api/collections/notes/records",
        json!({ "author": alice["id"], "fans": [alice["id"]] }),
    )
    .await;
    for (collection, filter) in [
        ("notes", "author.handle ~ 'LIC'"),
        ("notes", "author.handle = 'alice'"),
        ("notes", "fans.handle ?~ 'LIC'"),
        ("notes", "fans.handle ?= 'alice'"),
        // ordered by the field's collation, not byte order (where 'A' < 'a')
        ("notes", "author.handle > 'a'"),
        ("notes", "fans.handle ?> 'a'"),
        ("shown", "handle ~ 'LIC'"),
        ("shown", "handle = 'alice'"),
        ("shown", "shout ~ 'lic'"),
    ] {
        let uri = format!(
            "/api/collections/{collection}/records?filter={}",
            encode(filter)
        );
        let (status, res) = admin(&app, &token, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{filter}: {res}");
        assert_eq!(res["totalItems"], 1, "{filter}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn constraints_read_the_field_as_it_compares() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    tdb.pool()
        .get()
        .await
        .unwrap()
        .batch_execute("CREATE EXTENSION IF NOT EXISTS btree_gist")
        .await
        .unwrap();
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, made) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "bookings",
            "fields": [
                { "name": "room", "type": "text" },
                { "name": "start", "type": "date" },
                { "name": "end", "type": "date" },
            ],
            "constraints": [
                { "name": "a_room", "type": "check", "expression": "room ~ 'oo'" },
                {
                    "name": "one_booking", "type": "exclude", "equal": ["room"],
                    "overlap": ["start", "end"]
                },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let book = |room: &str, from: u32, to: u32| {
        let body = json!({
            "room": room,
            "start": format!("2026-01-{from:02} 12:00:00.000Z"),
            "end": format!("2026-01-{to:02} 12:00:00.000Z"),
        });
        admin(
            &app,
            &token,
            "POST",
            "/api/collections/bookings/records",
            Some(body),
        )
    };
    let (status, _) = book("room", 1, 3).await;
    assert_eq!(status, StatusCode::OK);
    let (status, later) = book("ROOM", 2, 4).await;
    assert_eq!(status, StatusCode::OK, "{later}");

    let set = |on: bool| {
        let mut fields = made["fields"].clone();
        fields[1]["caseInsensitive"] = json!(on);
        json!({ "fields": fields })
    };
    let collection = "/api/collections/bookings";
    // the two bookings would overlap
    let (status, res) = admin(&app, &token, "PATCH", collection, Some(set(true))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let uri = format!("{collection}/records/{}", later["id"].as_str().unwrap());
    let (status, _) = admin(&app, &token, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // (the check's `~` is rewritten for the field's collation, which ILIKE refuses)
    let (status, res) = admin(&app, &token, "PATCH", collection, Some(set(true))).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (status, res) = book("Room", 2, 4).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["room"]["code"], "validation_constraint",
        "{res}"
    );
    let (status, res) = book("rm", 5, 6).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, res) = book("Room", 5, 6).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (status, res) = admin(&app, &token, "PATCH", collection, Some(set(false))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = book("ROOM", 2, 4).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn upserts_match_a_key_whatever_its_case() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let mut collection = accounts(true);
    collection["createRule"] = json!("");
    collection["updateRule"] = json!("");
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(collection)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let put = async |handle: &str, code: &str| {
        let body = json!({ "handle": handle, "code": code });
        let uri = "/api/collections/accounts/records?onConflict=handle";
        request(&app, "PUT", uri, &[], Some(body)).await
    };
    let all = async || filtered(&app, "").await;

    let (status, first) = put("Ann", "a").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, res) = put("ANN", "b").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["id"], first["id"], "{res}");
    assert_eq!(res["code"], "b");
    // (updated, so it has the body's spelling)
    assert_eq!(names(&all().await), ["ANN"]);

    // at once, in different cases: one record
    let mut set = tokio::task::JoinSet::new();
    for (i, handle) in ["bob", "BOB", "Bob", "bOB"]
        .into_iter()
        .cycle()
        .take(8)
        .enumerate()
    {
        let app = app.clone();
        set.spawn(async move {
            let body = json!({ "handle": handle, "code": i.to_string() });
            let uri = "/api/collections/accounts/records?onConflict=handle";
            request(&app, "PUT", uri, &[], Some(body)).await
        });
    }
    while let Some(done) = set.join_next().await {
        let (status, res) = done.unwrap();
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    assert_eq!(all().await["totalItems"], 2);
    tdb.drop_db().await;
}
