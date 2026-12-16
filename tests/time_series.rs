//! Time-series collections.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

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
    // (the records' entries: turning history on also marks when it started)
    let entries: i64 = client
        .query_one(
            "SELECT count(*) FROM _slonbase.history WHERE record_id <> ''",
            &[],
        )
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
async fn a_time_series_takes_check_constraints_only() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    tdb.pool()
        .get()
        .await
        .unwrap()
        .batch_execute("CREATE EXTENSION IF NOT EXISTS btree_gist")
        .await
        .unwrap();
    let mut body = readings();
    body["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "until", "type": "date" }));
    body["constraints"] = json!([{
        "name": "once", "type": "exclude", "equal": ["value"], "overlap": ["at", "until"]
    }]);
    let res = refused(&app, &token, "POST", "/api/collections", body.clone()).await;
    assert!(res["data"]["constraints"]["0"].is_object(), "{res}");

    // a check holds in every partition
    body["constraints"] =
        json!([{ "name": "positive", "type": "check", "expression": "value > 0" }]);
    ok(&app, &token, "POST", "/api/collections", body).await;
    let (today, _) = now(&app, 0).await;
    let (old, _) = now(&app, -40).await;
    for at in [today, old] {
        let res = refused(
            &app,
            &token,
            "POST",
            RECORDS,
            json!({ "at": at, "value": -1 }),
        )
        .await;
        assert_eq!(
            res["data"]["value"]["code"], "validation_constraint",
            "{res}"
        );
        ok(
            &app,
            &token,
            "POST",
            RECORDS,
            json!({ "at": at, "value": 1 }),
        )
        .await;
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn ids_are_generated_in_every_way_of_creating() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    ok(&app, &token, "POST", "/api/collections", readings()).await;
    let (today, _) = now(&app, 0).await;
    let core = app.core().unwrap();

    // a prefix for the generated id chooses it too
    let chosen = json!({ "id:autogenerate": "abcdefghij12345", "at": today });
    let res = refused(&app, &token, "POST", RECORDS, chosen.clone()).await;
    assert!(res["data"]["id"].is_object(), "{res}");
    let body = json!({ "batch": { "enabled": true } });
    ok(&app, &token, "PATCH", "/api/settings", body).await;
    let batch = json!({ "requests": [{ "method": "POST", "url": RECORDS, "body": chosen }] });
    refused(&app, &token, "POST", "/api/batch", batch).await;
    let body = json!({ "id:autogenerate": "", "at": today });
    ok(&app, &token, "POST", RECORDS, body).await;

    // from code: a new record's id is generated, one that exists is updated
    let data = |value: Value| value.as_object().unwrap().clone();
    let err = core
        .save_record(
            "readings",
            data(json!({ "id": "abcdefghij12345", "at": today })),
        )
        .await
        .unwrap_err();
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    let saved = core
        .save_record("readings", data(json!({ "at": today })))
        .await
        .unwrap();
    let changed = core
        .save_record("readings", data(json!({ "id": saved["id"], "value": 2 })))
        .await
        .unwrap();
    assert_eq!(changed["value"], 2, "{changed:?}");

    // an import takes a null id as none
    let rows = format!(
        "{}\n{}\n",
        json!({ "id": null, "at": today }),
        json!({ "id": "abcdefghij12345", "at": today })
    );
    let auth = format!("Bearer {token}");
    let (status, _, res) = raw_request(
        &app,
        "POST",
        "/api/collections/readings/import?format=ndjson",
        &[("authorization", auth.as_str())],
        rows.into_bytes(),
    )
    .await;
    let res: Value = serde_json::from_slice(&res).unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(1), &json!(1)),
        "{res}"
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restore_keeps_what_the_retention_still_keeps() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let made = ok(&app, &token, "POST", "/api/collections", readings()).await;
    let id = made["id"].as_str().unwrap().to_string();
    let core = app.core().unwrap();
    // the start of the day 30 days ago: past the retention's cutoff, but the day isn't
    let client = core.db().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT to_char(t, 'YYYY-MM-DD HH24:MI:SS.MS\"Z\"'), to_char(t, 'YYYYMMDD')
             FROM (SELECT date_trunc('day', (now() - interval '30 days') AT TIME ZONE 'UTC') AS t) x",
            &[],
        )
        .await
        .unwrap();
    drop(client);
    let (at, name): (String, String) = (row.get(0), row.get(1));
    ok(&app, &token, "POST", RECORDS, json!({ "at": at })).await;
    // (given a partition of its own first, which the retention keeps until the day is past)
    slonbase::collections::time_series::maintain(&core, &id)
        .await
        .unwrap();
    let body = json!({ "timeSeries": { "field": "at", "interval": "day", "retentionDays": 30 } });
    ok(&app, &token, "PATCH", "/api/collections/readings", body).await;
    slonbase::collections::time_series::maintain(&core, &id)
        .await
        .unwrap();
    assert_eq!(holding(&app).await, [format!("{name}:1")]);

    let body = json!({ "name": "b.zip" });
    let (status, res) = call(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = call(&app, &token, "POST", "/api/backups/b.zip/restore", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(holding(&app).await, [format!("{name}:1")]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn the_other_instances_count_what_the_retention_left() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // (both started before the collection is made: no scheduled upkeep runs during the test)
    let (_dir2, config2) = temp_config();
    let second = new_app(&config2, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    // its totals don't expire during the test: only being told can make them stale
    second
        .core()
        .unwrap()
        .set_count_cache_ttl_for_tests(Duration::from_secs(3600));
    let mut body = readings();
    body["listRule"] = json!("");
    body["timeSeries"]["retentionDays"] = json!(30);
    let made = ok(&app, &token, "POST", "/api/collections", body).await;
    let id = made["id"].as_str().unwrap().to_string();
    let core = app.core().unwrap();
    // written with no events, so that nothing but the upkeep's notice reaches the second
    // instance's totals (the old record goes at the next upkeep)
    let client = core.db().get().await.unwrap();
    client
        .batch_execute(
            "BEGIN; SET LOCAL slonbase.realtime = off;
             INSERT INTO slonbase.readings (id, at) VALUES
                 ('old000000000001', now() - interval '40 days'),
                 ('new000000000001', now());
             COMMIT",
        )
        .await
        .unwrap();
    drop(client);

    let total = async || {
        let (status, res) = request(&second, "GET", RECORDS, &[], None).await;
        (status == StatusCode::OK).then(|| res["totalItems"].clone())
    };
    // (once the second instance knows of the collection)
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = None;
    while seen.is_none() && Instant::now() < deadline {
        seen = total().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        seen,
        Some(json!(2)),
        "the second instance counted the records"
    );
    // (kept, if the first count was made while the collection was being loaded)
    assert_eq!(total().await, Some(json!(2)));
    // another old record no one is told of: a count still at 2 is the kept one
    let client = core.db().get().await.unwrap();
    client
        .batch_execute(
            "BEGIN; SET LOCAL slonbase.realtime = off;
             INSERT INTO slonbase.readings (id, at) VALUES ('old000000000002', now() - interval '40 days');
             COMMIT",
        )
        .await
        .unwrap();
    drop(client);
    assert_eq!(total().await, Some(json!(2)));

    slonbase::collections::time_series::maintain(&core, &id)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while seen == Some(json!(2)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        seen = total().await;
    }
    assert_eq!(seen, Some(json!(1)), "the second instance was told");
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

    // ids that could repeat
    for id in [
        json!({ "name": "id", "type": "text", "primaryKey": true, "required": true,
                "autogeneratePattern": "[a]{15}" }),
        json!({ "name": "id", "type": "text", "primaryKey": true, "required": true,
                "autogeneratePattern": "[0-9]{6}" }),
    ] {
        let mut body = readings();
        body["fields"].as_array_mut().unwrap().insert(0, id);
        let res = refused(&app, &token, "POST", create, body).await;
        assert!(
            res["data"]["fields"]["0"]["autogeneratePattern"].is_object(),
            "{res}"
        );
    }

    let made = ok(&app, &token, "POST", create, readings()).await;
    let relation = json!({ "name": "notes", "fields": [
        { "name": "of", "type": "relation", "collectionId": made["id"] } ] });
    refused(&app, &token, "POST", create, relation.clone()).await;
    // (nor from another time series)
    let mut other = readings();
    other["name"] = json!("other");
    other["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "of", "type": "relation", "collectionId": made["id"] }));
    refused(&app, &token, "POST", create, other).await;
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
