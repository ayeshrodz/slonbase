//! Values PostgreSQL can't store (a NUL character, a date outside the years 1 to 9999) are
//! refused by the API, and don't stop an import from PocketBase.
//! See `setup_flow.rs` for how to point the tests at a database.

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

const RECORDS: &str = "/api/collections/notes/records";

#[tokio::test]
async fn the_api_refuses_them() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let body = json!({ "name": "notes", "fields": [
        { "name": "text", "type": "text" },
        { "name": "when", "type": "date" },
        { "name": "data", "type": "json" },
        { "name": "tags", "type": "select", "maxSelect": 2, "values": ["a", "b"] },
        { "name": "mail", "type": "email" },
        { "name": "body", "type": "editor" },
    ] });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let record = json!({ "id": "note00000000001", "text": "a" });
    let (status, res) = admin(&app, &token, "POST", RECORDS, Some(record)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    for (field, value) in [
        ("text", json!("a\u{0}b")),
        ("body", json!("\u{0}")),
        ("data", json!({ "k": ["\u{0}"] })),
        ("data", json!({ "a\u{0}": 1 })),
        ("when", json!("0000-12-31 00:00:00.000Z")),
        ("when", json!("+10000-01-01")),
        ("when", json!("9999-12-31T23:00:00-05:00")),
    ] {
        for (method, uri) in [
            ("POST", RECORDS.to_string()),
            ("PATCH", format!("{RECORDS}/note00000000001")),
        ] {
            let body = json!({ field: value });
            let (status, res) = admin(&app, &token, method, &uri, Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {value}: {res}");
            assert!(res["data"][field]["code"].is_string(), "{res}");
        }
    }
    for value in ["0001-01-01 00:00:00.000Z", "9999-12-31 23:59:59.999Z"] {
        let body = json!({ "when": value });
        let (status, res) = admin(&app, &token, "POST", RECORDS, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{value}: {res}");
    }

    // what no field check sees: a filter, a value a rule reads from the request, a path
    for uri in [
        format!("{RECORDS}?filter=text%3D%27%00%27"),
        format!("{RECORDS}?filter=text%3D%40request.query.x&x=%00"),
        format!("{RECORDS}?filter=when%3E%270000-01-01%27"),
        format!("{RECORDS}/%00"),
    ] {
        let (status, res) = admin(&app, &token, "GET", &uri, None).await;
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND,
            "{uri}: {status} {res}"
        );
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_import_from_pocketbase_reports_them_and_goes_on() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let pb_data = tempfile::tempdir().unwrap();
    let db = rusqlite::Connection::open(pb_data.path().join("data.db")).unwrap();
    let id = json!(
        { "id": "f_id", "name": "id", "type": "text", "system": true, "primaryKey": true,
          "required": true, "min": 15, "max": 15, "pattern": "^[a-z0-9]+$",
          "autogeneratePattern": "[a-z0-9]{15}" }
    );
    let first = json!([
        id,
        { "id": "f_text", "name": "text", "type": "text" },
        { "id": "f_when", "name": "when", "type": "date" },
        { "id": "f_data", "name": "data", "type": "json" },
    ]);
    let second = json!([id, { "id": "f_text", "name": "text", "type": "text" }]);
    db.execute_batch(
        "CREATE TABLE _collections (id TEXT, system BOOLEAN, type TEXT, name TEXT, fields TEXT, \
         indexes TEXT, listRule TEXT, viewRule TEXT, createRule TEXT, updateRule TEXT, \
         deleteRule TEXT, options TEXT, created TEXT); \
         CREATE TABLE first (id TEXT, text TEXT, \"when\" TEXT, data JSON); \
         CREATE TABLE second (id TEXT, text TEXT);",
    )
    .unwrap();
    for (name, fields) in [("first", &first), ("second", &second)] {
        db.execute(
            "INSERT INTO _collections VALUES (?1, 0, 'base', ?2, ?3, '[]', '', NULL, \
             NULL, NULL, NULL, '{}', '2024-01-01')",
            [&format!("c_{name}"), name, &fields.to_string()],
        )
        .unwrap();
    }
    let insert = "INSERT INTO first VALUES (?1, ?2, ?3, ?4)";
    for row in [
        ["aaaaaaaaaaaaaaa", "a\u{0}b", "", "null"],
        ["bbbbbbbbbbbbbbb", "b", "10000-01-01 00:00:00.000Z", "null"],
        ["ccccccccccccccc", "c", "", r#"{"k":"x\u0000y"}"#],
        ["eeeeeeeeeeeeeee", "e", "not-a-date\u{0}", "null"],
        ["ggggggggggggggg", "g", " \u{0} ", "null"],
    ] {
        db.execute(insert, row).unwrap();
    }
    // (`second` must have unique texts: leaving the NUL out of the first one makes two "d")
    db.execute_batch(
        "UPDATE _collections SET indexes = '[\"CREATE UNIQUE INDEX i_text ON second (text)\"]' \
         WHERE name = 'second'; \
         INSERT INTO second VALUES ('fffffffffffffff', 'd' || char(0)); \
         INSERT INTO second VALUES ('ddddddddddddddd', 'd');",
    )
    .unwrap();
    drop(db);

    let core = app.core().unwrap();
    let report = slonbase::import_pb::run(&core, pb_data.path(), false)
        .await
        .unwrap();
    for (record, field) in [
        ("aaaaaaaaaaaaaaa", "text"),
        ("bbbbbbbbbbbbbbb", "when"),
        ("ccccccccccccccc", "data"),
        ("eeeeeeeeeeeeeee", "when"),
        ("ggggggggggggggg", "when"),
    ] {
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("first") && w.contains(record) && w.contains(field)),
            "{record}: {:?}",
            report.warnings
        );
    }
    let mut stored = Vec::new();
    for name in ["first", "second"] {
        let uri = format!("/api/collections/{name}/records?sort=id");
        let (status, res) = admin(&app, &token, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        stored.push(res["items"].as_array().unwrap().clone());
    }
    assert_eq!((stored[0].len(), stored[1].len()), (5, 1));
    // the record left as it was is the one kept
    assert_eq!(stored[1][0]["id"], "ddddddddddddddd");
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("fffffffffffffff") && w.contains("not imported")),
        "{:?}",
        report.warnings
    );
    assert_eq!(stored[0][3]["when"], "");
    assert_eq!(stored[0][4]["when"], "");
    assert_eq!(stored[0][0]["text"], "ab");
    assert_eq!(stored[0][1]["when"], "");
    assert_eq!(stored[0][2]["data"], json!({ "k": "xy" }));
    tdb.drop_db().await;
}
