//! `POST /api/collections/{collection}/import`.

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

async fn import(app: &Arc<App>, token: &str, query: &str, body: &str) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    let uri = format!("/api/collections/items/import?{query}");
    let headers = [("authorization", auth.as_str())];
    let (status, _, body) =
        raw_request(app, "POST", &uri, &headers, body.as_bytes().to_vec()).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn total(app: &Arc<App>, token: &str, filter: &str) -> Value {
    let uri = format!("/api/collections/items/records?filter={filter}");
    let (status, res) = admin(app, token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["totalItems"].clone()
}

/// `items` with a relation to `groups` (holding `group000000001`).
async fn setup(app: &Arc<App>, token: &str) {
    let post = async |uri: &str, body: Value| {
        let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res
    };
    let groups = post(
        "/api/collections",
        json!({ "name": "groups", "fields": [{ "name": "title", "type": "text" }] }),
    )
    .await;
    post(
        "/api/collections/groups/records",
        json!({ "id": "group0000000001", "title": "one" }),
    )
    .await;
    post(
        "/api/collections",
        json!({
            "name": "items",
            "fields": [
                { "name": "code", "type": "text", "required": true },
                { "name": "note", "type": "text" },
                { "name": "qty", "type": "number" },
                { "name": "ok", "type": "bool" },
                { "name": "tags", "type": "select", "maxSelect": 2, "values": ["a", "b"] },
                { "name": "meta", "type": "json" },
                { "name": "group", "type": "relation", "collectionId": groups["id"], "maxSelect": 1 },
                { "name": "double", "type": "number", "generated": "qty * 2" },
                { "name": "created", "type": "autodate", "onCreate": true },
            ],
            "indexes": ["CREATE UNIQUE INDEX i_code ON items (code)"],
        }),
    )
    .await;
}

#[tokio::test]
async fn csv_loads_the_good_rows() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;

    let csv = "\u{feff}code,note,qty,ok,tags,meta,group,created\r\n\
        x1,\"with, comma\nand \"\"quotes\"\"\tand a tab \\N\",2,true,\"[\"\"a\"\",\"\"b\"\"]\",\"{\"\"k\"\":1}\",group0000000001,2020-01-02 03:04:05.000Z\r\n\
        x2,,,,,,,\n\
        x3,,not a number,,,,,\n\
        ,no code,1,,,,,\n\
        x4,,1,,c,,,\n\
        x5,,1,,,,nogroup00000000,\n\
        x1,again,1,,,,,\n\
        too,few\n\
        x6,,3,,a,,,";
    let (status, res) = import(&app, &token, "format=csv", csv).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["imported"], 3, "{res}");
    assert_eq!(res["failed"], 6, "{res}");
    let failed: Vec<(u64, &str)> = res["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let field = e["data"].as_object().unwrap().keys().next().unwrap();
            (e["row"].as_u64().unwrap(), field.as_str())
        })
        .collect();
    assert_eq!(
        failed,
        [
            (3, "qty"),
            (4, "code"),
            (5, "tags"),
            (6, "group"),
            (7, "code"),
            (8, "row")
        ]
    );
    assert_eq!(
        res["errors"][4]["data"]["code"]["code"],
        "validation_not_unique"
    );

    let uri = "/api/collections/items/records?sort=code";
    let (_, list) = admin(&app, &token, "GET", uri, None).await;
    let first = &list["items"][0];
    assert_eq!(
        first["note"], "with, comma\nand \"quotes\"\tand a tab \\N",
        "{first}"
    );
    assert_eq!(first["tags"], json!(["a", "b"]));
    assert_eq!(first["meta"], json!({ "k": 1 }));
    assert_eq!(first["double"], 4);
    assert_eq!(first["ok"], true);
    assert_eq!(first["created"], "2020-01-02 03:04:05.000Z");
    assert_eq!(first["id"].as_str().unwrap().len(), 15);
    let second = &list["items"][1];
    assert_eq!(
        (&second["note"], &second["meta"]),
        (&json!(""), &Value::Null)
    );
    assert!(second["created"].as_str().unwrap() > "2025", "{second}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn ndjson_in_bulk_and_atomically() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;

    // several chunks, with rows only the database can refuse spread among them
    let lines: Vec<String> = (0..2500)
        .map(|i| {
            let code = if i % 700 == 699 { 0 } else { i };
            json!({ "code": format!("c{code}"), "qty": i }).to_string()
        })
        .collect();
    let body = lines.join("\n");
    let (status, res) = import(&app, &token, "format=ndjson&atomic=true", &body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(0), &json!(3)),
        "{res}"
    );
    assert_eq!(total(&app, &token, "").await, 0);

    let (status, res) = import(&app, &token, "format=ndjson", &body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(2497), &json!(3)),
        "{res}"
    );
    let rows: Vec<&Value> = res["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["row"])
        .collect();
    assert_eq!(rows, [&json!(700), &json!(1400), &json!(2100)]);
    assert_eq!(total(&app, &token, "").await, 2497);

    // an exported record can be loaded back into another, extra keys and all
    let body = "\n{\"collectionName\":\"items\",\"code\":\"z\",\"expand\":{}}\n\nnot json\n\
        {\"code\":\"y\",\"colour\":\"red\"}\n";
    let (status, res) = import(&app, &token, "format=ndjson", body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(1), &json!(2)),
        "{res}"
    );
    assert!(res["errors"][1]["data"]["colour"].is_object(), "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;

    for (query, body) in [
        ("format=csv", "code,colour\na,red\n"),
        ("format=csv", "code,code\na,b\n"),
        ("format=xml", "code\na\n"),
        ("", "code\na\n"),
    ] {
        let (status, res) = import(&app, &token, query, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {body}: {res}");
    }
    let (status, res) = import(&app, "nobody", "format=csv", "code\na\n").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{res}");
    assert_eq!(total(&app, &token, "").await, 0);

    let body = json!({ "name": "people", "type": "auth" });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for collection in ["people", "_superusers", "_externalAuths"] {
        let uri = format!("/api/collections/{collection}/import?format=csv");
        let (status, res) = admin(&app, &token, "POST", &uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{collection}: {res}");
    }
    tdb.drop_db().await;
}
