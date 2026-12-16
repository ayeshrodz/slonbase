//! Generated fields.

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

async fn ok(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Value) -> Value {
    let (status, res) = admin(app, token, method, uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

const RECORDS: &str = "/api/collections/lines/records";
const COLLECTION: &str = "/api/collections/lines";

fn text(name: &str, expression: &str) -> Value {
    json!({ "name": name, "type": "text", "generated": expression })
}

fn lines() -> Value {
    json!({
        "name": "lines",
        "listRule": "",
        "createRule": "total < 1000",
        "fields": [
            { "name": "first", "type": "text" },
            { "name": "last", "type": "text" },
            { "name": "price", "type": "number", "storage": "decimal", "precision": 12, "scale": 2 },
            { "name": "qty", "type": "number" },
            { "name": "due", "type": "date" },
            text("name", "trim(concat(first, ' ', last))"),
            text("handle", "slug(concat(first, ' ', last))"),
            { "name": "total", "type": "number", "storage": "decimal", "precision": 20,
              "scale": 2, "generated": "price * qty" },
            { "name": "each", "type": "number", "generated": "round(price / qty, 3)" },
            { "name": "big", "type": "bool", "generated": "price * qty > 100 || qty >= 50" },
            { "name": "year", "type": "number", "generated": "year(due)" },
            text("kind", "if(length(first) > 3, upper(first), lower(first))"),
        ],
        "indexes": ["CREATE UNIQUE INDEX i_handle ON lines (handle) WHERE handle != ''"],
    })
}

#[tokio::test]
async fn values_follow_the_record() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    ok(&app, &token, "POST", "/api/collections", lines()).await;

    let body = json!({
        "first": "Ada", "last": "King-Noel", "price": "19.99", "qty": 3,
        "due": "2031-03-05 10:00:00.000Z",
        // what is computed can't be set
        "name": "someone else", "total": "1.00",
    });
    let line = ok(&app, &token, "POST", RECORDS, body).await;
    for (field, expected) in [
        ("name", json!("Ada King-Noel")),
        ("handle", json!("ada-king-noel")),
        ("total", json!("59.97")),
        ("each", json!(6.663)),
        ("big", json!(false)),
        ("year", json!(2031)),
        ("kind", json!("ada")),
    ] {
        assert_eq!(line[field], expected, "{field}: {line}");
    }
    let uri = format!("{RECORDS}/{}", line["id"].as_str().unwrap());
    let changed = ok(&app, &token, "PATCH", &uri, json!({ "qty": 60, "due": "" })).await;
    assert_eq!(changed["total"], "1199.40", "{changed}");
    assert_eq!(changed["big"], true, "{changed}");
    assert_eq!(changed["year"], 0, "{changed}");
    // empty and zero values
    let empty = ok(&app, &token, "POST", RECORDS, json!({})).await;
    assert_eq!(empty["name"], "", "{empty}");
    assert_eq!(empty["each"], 0, "{empty}");

    // filtered, sorted and unique like any column
    let query = "sort=-total&filter=total%3E100";
    let (status, res) = request(&app, "GET", &format!("{RECORDS}?{query}"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 1, "{res}");
    let body = json!({ "first": "ada", "last": "king noel" });
    let (status, res) = admin(&app, &token, "POST", RECORDS, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["handle"]["code"], "validation_not_unique",
        "{res}"
    );

    // the create rule sees the computed value
    let body = json!({ "price": "500.00", "qty": 2 });
    let (status, res) = request(&app, "POST", RECORDS, &[], Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let body = json!({ "price": "500.00", "qty": 1, "first": "Bo" });
    let (status, res) = request(&app, "POST", RECORDS, &[], Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // a value the column can't take is the caller's mistake
    let body = json!({ "price": "9999999999.00", "qty": 1e30 });
    let (status, res) = admin(&app, &token, "POST", RECORDS, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["data"]["total"]["code"], "validation_invalid", "{res}");
    // and what isn't the expression's isn't blamed on it
    let body = json!({ "first": "a\u{0}b" });
    let (_, res) = admin(&app, &token, "POST", RECORDS, Some(body)).await;
    assert!(res["data"].get("name").is_none(), "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn fields_and_expressions_can_change() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let made = ok(&app, &token, "POST", "/api/collections", lines()).await;
    let body = json!({ "first": "Ada", "last": "King", "price": "2.50", "qty": 4 });
    let line = ok(&app, &token, "POST", RECORDS, body).await;
    let uri = format!("{RECORDS}/{}", line["id"].as_str().unwrap());
    let read = async || admin(&app, &token, "GET", &uri, None).await.1;

    let position = |name: &str| {
        made["fields"]
            .as_array()
            .unwrap()
            .iter()
            .position(|f| f["name"] == name)
            .unwrap()
    };
    let mut fields = made["fields"].clone();
    // a new expression; more digits for a column that is read
    fields[position("name")]["generated"] = json!("concat(last, ', ', first)");
    fields[position("price")]["precision"] = json!(14);
    let res = ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": fields }),
    )
    .await;
    assert_eq!(
        res["fields"].as_array().unwrap().len(),
        made["fields"].as_array().unwrap().len()
    );
    let now = read().await;
    assert_eq!(now["name"], "King, Ada", "{now}");
    assert_eq!(now["total"], "10.00", "{now}");

    // the column type of a generated field itself changes
    fields[position("total")]["precision"] = json!(22);
    fields[position("kind")]["caseInsensitive"] = json!(true);
    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": fields }),
    )
    .await;
    let now = read().await;
    assert_eq!(now["total"], "10.00", "{now}");
    assert_eq!(now["kind"], "ada", "{now}");
    let query = "filter=kind%3D%22ADA%22";
    let (status, res) = request(&app, "GET", &format!("{RECORDS}?{query}"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 1, "{res}");

    // the index survives its column being made again
    fields[position("handle")]["generated"] = json!("slug(last)");
    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": fields }),
    )
    .await;
    assert_eq!(read().await["handle"], "king");
    let body = json!({ "last": "King" });
    let (status, res) = admin(&app, &token, "POST", RECORDS, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["handle"]["code"], "validation_not_unique",
        "{res}"
    );

    // a source field renamed along with what reads it
    fields[position("first")]["name"] = json!("given");
    fields[position("name")]["generated"] = json!("concat(last, ', ', given)");
    fields[position("kind")]["generated"] = json!("lower(given)");
    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": fields }),
    )
    .await;
    assert_eq!(read().await["name"], "King, Ada");

    // no longer generated: the values stay, and can be written
    fields[position("name")]["generated"] = json!("");
    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": fields }),
    )
    .await;
    assert_eq!(read().await["name"], "King, Ada");
    let res = ok(&app, &token, "PATCH", &uri, json!({ "name": "Countess" })).await;
    assert_eq!(res["name"], "Countess", "{res}");

    // removed together with what it read
    let kept: Vec<Value> = fields
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| !["due", "year"].contains(&f["name"].as_str().unwrap()))
        .cloned()
        .collect();
    ok(&app, &token, "PATCH", COLLECTION, json!({ "fields": kept })).await;
    assert!(read().await.get("year").is_none());
    tdb.drop_db().await;
}

#[tokio::test]
async fn expressions_are_checked() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let made = ok(&app, &token, "POST", "/api/collections", lines()).await;
    for expression in [
        "nothing",
        "handle",
        "price + first",
        "price",
        "pg_sleep(1)",
        "first); DROP TABLE lines; --",
        "(SELECT 1)",
        "first::text",
        "now()",
        "lower(",
        "'open",
        &"(".repeat(100),
    ] {
        let mut fields = made["fields"].clone();
        fields
            .as_array_mut()
            .unwrap()
            .push(text("other", expression));
        let body = json!({ "fields": fields });
        let (status, res) = admin(&app, &token, "PATCH", COLLECTION, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{expression}: {res}");
        assert!(res["data"]["fields"].is_object(), "{expression}: {res}");
    }
    // a literal stays a literal
    let mut fields = made["fields"].clone();
    fields
        .as_array_mut()
        .unwrap()
        .push(text("other", r#"concat('it''s', "); --")"#));
    let body = json!({ "fields": fields });
    let (status, res) = admin(&app, &token, "PATCH", COLLECTION, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let mut fields = made["fields"].clone();
    fields
        .as_array_mut()
        .unwrap()
        .push(text("other", r#"concat('it\'s', "); --")"#));
    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": fields }),
    )
    .await;
    let line = ok(&app, &token, "POST", RECORDS, json!({})).await;
    assert_eq!(line["other"], "it's); --", "{line}");

    // an existing field's values aren't replaced by a computed one
    let mut fields = made["fields"].clone();
    fields[1]["generated"] = json!("last");
    let body = json!({ "fields": fields });
    let (status, res) = admin(&app, &token, "PATCH", COLLECTION, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    // what not everyone is shown can't be copied into what they are
    let users = |hidden: bool| {
        json!({
            "name": "people",
            "type": "auth",
            "fields": [
                { "name": "pin", "type": "text", "hidden": true },
                { "name": "shown", "type": "text", "hidden": hidden, "generated": "pin" },
                { "name": "mail", "type": "text", "hidden": hidden, "generated": "email" },
                { "name": "secret", "type": "text", "hidden": true, "generated": "tokenKey" },
            ],
        })
    };
    for hidden in [false, true] {
        let body = users(hidden);
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    }
    let mut body = users(true);
    body["fields"].as_array_mut().unwrap().pop();
    ok(&app, &token, "POST", "/api/collections", body).await;
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_backup_restores_them() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    ok(&app, &token, "POST", "/api/collections", lines()).await;
    let body = json!({ "first": "Ada", "price": "2.50", "qty": 4 });
    let line = ok(&app, &token, "POST", RECORDS, body).await;
    let body = json!({ "name": "b.zip" });
    let (status, res) = admin(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let uri = "/api/backups/b.zip/restore";
    let (status, res) = admin(&app, &token, "POST", uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let uri = format!("{RECORDS}/{}", line["id"].as_str().unwrap());
    let (status, res) = admin(&app, &token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res, line);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_pocketbase_import_computes_them() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let pb_data = tempfile::tempdir().unwrap();
    let db = rusqlite::Connection::open(pb_data.path().join("data.db")).unwrap();
    let fields = json!([
        { "id": "f_id", "name": "id", "type": "text", "system": true, "primaryKey": true,
          "required": true, "min": 15, "max": 15, "pattern": "^[a-z0-9]+$",
          "autogeneratePattern": "[a-z0-9]{15}" },
        { "id": "f_qty", "name": "qty", "type": "number" },
        { "id": "f_double", "name": "double", "type": "number", "generated": "qty * 2" },
    ]);
    db.execute_batch(
        "CREATE TABLE _collections (id TEXT, system BOOLEAN, type TEXT, name TEXT, fields TEXT, \
         indexes TEXT, listRule TEXT, viewRule TEXT, createRule TEXT, updateRule TEXT, \
         deleteRule TEXT, options TEXT, created TEXT); \
         CREATE TABLE lines (id TEXT, qty NUMERIC, double NUMERIC); \
         INSERT INTO lines VALUES ('aaaaaaaaaaaaaaa', 21, 1);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO _collections VALUES ('c_lines', 0, 'base', 'lines', ?1, '[]', '', NULL, \
         NULL, NULL, NULL, '{}', '2024-01-01')",
        [fields.to_string()],
    )
    .unwrap();
    drop(db);

    let core = app.core().unwrap();
    slonbase::import_pb::run(&core, pb_data.path(), false)
        .await
        .unwrap();
    let uri = format!("{RECORDS}/aaaaaaaaaaaaaaa");
    let (status, res) = admin(&app, &token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["double"], 42, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn case_insensitive_fields_mix_with_others() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let body = json!({
        "name": "lines",
        "fields": [
            { "name": "first", "type": "text", "caseInsensitive": true },
            { "name": "last", "type": "text" },
            text("joined", "lower(concat(first, last))"),
            { "name": "same", "type": "bool", "generated": "first = last" },
        ],
    });
    ok(&app, &token, "POST", "/api/collections", body).await;
    let body = json!({ "first": "Ada", "last": "ADA" });
    let line = ok(&app, &token, "POST", RECORDS, body).await;
    assert_eq!(line["joined"], "adaada", "{line}");
    // (the default collation gives way, so this compares ignoring case)
    assert_eq!(line["same"], true, "{line}");
    tdb.drop_db().await;
}
