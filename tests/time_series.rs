//! Time-series collections.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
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

async fn ok(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Value) -> Value {
    let (status, res) = call(app, token, method, uri, Some(body)).await;
    assert!(status.is_success(), "{method} {uri}: {res}");
    res
}

async fn refused(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Value) -> Value {
    let (status, res) = call(app, token, method, uri, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}: {res}");
    res
}

const RECORDS: &str = "/api/collections/readings/records";

fn readings() -> Value {
    json!({
        "name": "readings",
        "timeSeries": { "field": "at", "interval": "day" },
        "fields": [
            { "name": "at", "type": "date", "required": true },
            { "name": "value", "type": "number" },
        ],
    })
}

/// The partitions of the collection's table that hold records, as `name:count`.
async fn holding(app: &Arc<App>) -> Vec<String> {
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    client
        .query(
            "SELECT regexp_replace(tableoid::regclass::text, '.*_(\\d{8}|default)\"?$', '\\1'),
                    count(*)
             FROM slonbase.readings GROUP BY 1 ORDER BY 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| format!("{}:{}", r.get::<_, String>(0), r.get::<_, i64>(1)))
        .collect()
}

async fn now(app: &Arc<App>, days: i32) -> (String, String) {
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT to_char(t, 'YYYY-MM-DD HH24:MI:SS.MS\"Z\"'), to_char(t, 'YYYYMMDD')
             FROM (SELECT (now() + make_interval(days => $1)) AT TIME ZONE 'UTC' AS t) x",
            &[&days],
        )
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

#[tokio::test]
async fn records_are_kept_in_partitions_by_time() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let mut body = readings();
    body["listRule"] = json!("");
    body["history"] = json!({});
    let made = ok(&app, &token, "POST", "/api/collections", body).await;
    assert_eq!(made["timeSeries"]["interval"], "day", "{made}");
    let id = made["id"].as_str().unwrap().to_string();
    let core = app.core().unwrap();

    let (today, today_name) = now(&app, 0).await;
    let (old, old_name) = now(&app, -40).await;
    let first = ok(
        &app,
        &token,
        "POST",
        RECORDS,
        json!({ "at": today, "value": 1 }),
    )
    .await;
    ok(
        &app,
        &token,
        "POST",
        RECORDS,
        json!({ "at": old, "value": 2 }),
    )
    .await;
    assert_eq!(
        holding(&app).await,
        [format!("{today_name}:1"), "default:1".to_string()]
    );
    // upkeep gives the old record a partition; nothing is told of the move
    slonbase::collections::time_series::maintain(&core, &id)
        .await
        .unwrap();
    assert_eq!(
        holding(&app).await,
        [format!("{old_name}:1"), format!("{today_name}:1")]
    );
    let client = core.db().get().await.unwrap();
    let events: i64 = client
        .query_one(
            "SELECT count(*) FROM _slonbase.events WHERE collection_id = $1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    let entries: i64 = client
        .query_one("SELECT count(*) FROM _slonbase.history", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!((events, entries), (2, 2));
    drop(client);

    // the same API: listed in the order made, updated, but never moved in time
    let (_, list) = call(&app, &token, "GET", RECORDS, None).await;
    assert_eq!(list["totalItems"], 2, "{list}");
    assert_eq!(list["items"][0]["value"], 1, "{list}");
    let uri = format!("{RECORDS}/{}", first["id"].as_str().unwrap());
    let changed = ok(
        &app,
        &token,
        "PATCH",
        &uri,
        json!({ "value": 3, "at": today }),
    )
    .await;
    assert_eq!(changed["value"], 3, "{changed}");
    let res = refused(&app, &token, "PATCH", &uri, json!({ "at": old })).await;
    assert!(res["data"]["at"].is_object(), "{res}");

    // ids are generated, in every way of creating
    let chosen = json!({ "id": "abcdefghij12345", "at": today });
    let res = refused(&app, &token, "POST", RECORDS, chosen.clone()).await;
    assert!(res["data"]["id"].is_object(), "{res}");
    for method in ["POST", "PUT"] {
        let batch = json!({ "requests": [{ "method": method, "url": RECORDS, "body": chosen }] });
        ok(
            &app,
            &token,
            "PATCH",
            "/api/settings",
            json!({ "batch": { "enabled": true } }),
        )
        .await;
        refused(&app, &token, "POST", "/api/batch", batch).await;
    }
    // (an upsert of one that exists is an update)
    let body = json!({ "id": first["id"], "value": 4 });
    let batch = json!({ "requests": [{ "method": "PUT", "url": RECORDS, "body": body }] });
    ok(&app, &token, "POST", "/api/batch", batch).await;

    // retention drops whole partitions
    let body = json!({ "timeSeries": { "field": "at", "interval": "day", "retentionDays": 30 } });
    ok(&app, &token, "PATCH", "/api/collections/readings", body).await;
    slonbase::collections::time_series::maintain(&core, &id)
        .await
        .unwrap();
    assert_eq!(holding(&app).await, [format!("{today_name}:1")]);
    // and what comes in already too old goes at the next run
    ok(&app, &token, "POST", RECORDS, json!({ "at": old })).await;
    slonbase::collections::time_series::maintain(&core, &id)
        .await
        .unwrap();
    assert_eq!(holding(&app).await, [format!("{today_name}:1")]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_time_series_is_backed_up_renamed_and_deleted() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    ok(&app, &token, "POST", "/api/collections", readings()).await;
    let (today, today_name) = now(&app, 0).await;
    let (old, old_name) = now(&app, -40).await;
    for at in [&old, &today] {
        ok(&app, &token, "POST", RECORDS, json!({ "at": at })).await;
    }
    let body = json!({ "name": "b.zip" });
    let (status, res) = call(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = call(&app, &token, "POST", "/api/backups/b.zip/restore", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        holding(&app).await,
        [format!("{old_name}:1"), format!("{today_name}:1")]
    );

    // fields and indexes go on every partition
    let (_, c) = call(&app, &token, "GET", "/api/collections/readings", None).await;
    let mut fields = c["fields"].clone();
    fields
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "note", "type": "text" }));
    let body = json!({ "fields": fields,
        "indexes": ["CREATE UNIQUE INDEX i_at ON readings (at, note)"] });
    ok(&app, &token, "PATCH", "/api/collections/readings", body).await;
    let body = json!({ "at": today, "note": "n" });
    ok(&app, &token, "POST", RECORDS, body.clone()).await;
    let res = refused(&app, &token, "POST", RECORDS, body).await;
    assert!(res["data"]["note"].is_object(), "{res}");

    let body = json!({ "name": "metrics" });
    ok(&app, &token, "PATCH", "/api/collections/readings", body).await;
    let uri = "/api/collections/metrics/records";
    ok(
        &app,
        &token,
        "POST",
        uri,
        json!({ "at": today, "note": "m" }),
    )
    .await;
    let (status, res) = call(&app, &token, "DELETE", "/api/collections/metrics", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    let left: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = 'slonbase' AND c.relname LIKE '\\_ts\\_%'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(left, 0);
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let create = "/api/collections";
    for (key, value) in [
        ("timeSeries", json!({ "field": "value" })),
        ("timeSeries", json!({ "field": "nope" })),
        (
            "timeSeries",
            json!({ "field": "at", "retentionDays": 100000 }),
        ),
        (
            "indexes",
            json!(["CREATE UNIQUE INDEX i_v ON readings (value)"]),
        ),
        ("type", json!("auth")),
    ] {
        let mut body = readings();
        body[key] = value;
        refused(&app, &token, "POST", create, body).await;
    }
    let mut body = readings();
    body["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "doc", "type": "file" }));
    refused(&app, &token, "POST", create, body).await;

    let made = ok(&app, &token, "POST", create, readings()).await;
    let relation = json!({ "name": "notes", "fields": [
        { "name": "of", "type": "relation", "collectionId": made["id"] } ] });
    refused(&app, &token, "POST", create, relation).await;
    let uri = "/api/collections/readings";
    for body in [
        json!({ "timeSeries": null }),
        json!({ "timeSeries": { "field": "at", "interval": "week" } }),
    ] {
        refused(&app, &token, "PATCH", uri, body).await;
    }
    let mut renamed = made["fields"].clone();
    renamed[1]["name"] = json!("when");
    refused(&app, &token, "PATCH", uri, json!({ "fields": renamed })).await;

    let plain =
        json!({ "name": "plain", "fields": [{ "name": "at", "type": "date", "required": true }] });
    ok(&app, &token, "POST", create, plain).await;
    let body = json!({ "timeSeries": { "field": "at" } });
    refused(&app, &token, "PATCH", "/api/collections/plain", body).await;
    tdb.drop_db().await;
}
