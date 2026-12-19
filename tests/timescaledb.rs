//! Time series kept by TimescaleDB (`"engine": "timescaledb"`). Skipped where the server has no
//! `timescaledb` extension; CI points `SLONBASE_TEST_TIMESCALEDB_DATABASE_URL` at one that has
//! it. Compression is tested where the build has it (the community edition), and refused where
//! it doesn't (the Apache-2 edition).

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
const COLLECTION: &str = "/api/collections/readings";

fn readings() -> Value {
    json!({
        "name": "readings",
        "listRule": "",
        "timeSeries": { "field": "at", "interval": "day", "engine": "timescaledb" },
        "fields": [
            { "name": "at", "type": "date", "required": true },
            { "name": "value", "type": "number" },
        ],
    })
}

/// A time `days` from now, as the API writes it.
async fn now(app: &Arc<App>, days: i32) -> String {
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    client
        .query_one(
            "SELECT to_char((now() + make_interval(days => $1)) AT TIME ZONE 'UTC',
                            'YYYY-MM-DD HH24:MI:SS.MS\"Z\"')",
            &[&days],
        )
        .await
        .unwrap()
        .get(0)
}

async fn query_i64(app: &Arc<App>, sql: &str) -> i64 {
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    client.query_one(sql, &[]).await.unwrap().get(0)
}

/// The chunks of the collection's hypertable, and how many of them are compressed.
async fn chunks(app: &Arc<App>, table: &str) -> (i64, i64) {
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    let row = client
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE is_compressed)
             FROM timescaledb_information.chunks
             WHERE hypertable_schema = 'slonbase' AND hypertable_name = $1",
            &[&table],
        )
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

async fn maintain(app: &Arc<App>, id: &str) {
    slonbase::collections::time_series::maintain(&app.core().unwrap(), id)
        .await
        .unwrap();
}

/// Whether the database has TimescaleDB installed.
async fn has_timescaledb(tdb: &TestDb) -> bool {
    tdb.pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'timescaledb')",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

/// Whether the build compresses (the community edition does, the Apache-2 one doesn't).
async fn compresses(app: &Arc<App>, token: &str) -> bool {
    let (status, res) = call(app, token, "GET", "/api/collections/meta/time-series", None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res["timescaledb"]["version"].is_string(), "{res}");
    assert_eq!(res["timescaledb"]["supported"], true, "{res}");
    res["timescaledb"]["compression"].as_bool().unwrap()
}

#[tokio::test]
async fn records_are_kept_in_a_hypertable() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let mut body = readings();
    body["history"] = json!({});
    let made = ok(&app, &token, "POST", "/api/collections", body).await;
    assert_eq!(made["timeSeries"]["engine"], "timescaledb", "{made}");
    let id = made["id"].as_str().unwrap().to_string();
    let hypertables = query_i64(
        &app,
        "SELECT count(*) FROM timescaledb_information.hypertables
         WHERE hypertable_schema = 'slonbase' AND hypertable_name = 'readings'",
    )
    .await;
    assert_eq!(hypertables, 1);

    let (today, old) = (now(&app, 0).await, now(&app, -40).await);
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
    // a chunk a day, made as the records came
    assert_eq!(chunks(&app, "readings").await, (2, 0));
    // the triggers of realtime and history work on its chunks
    let events = query_i64(
        &app,
        &format!("SELECT count(*) FROM _slonbase.events WHERE collection_id = '{id}'"),
    )
    .await;
    let entries = query_i64(
        &app,
        "SELECT count(*) FROM _slonbase.history WHERE record_id <> ''",
    )
    .await;
    assert_eq!((events, entries), (2, 2));

    // the same API: listed in the order made, updated, but never moved in time
    let (_, list) = call(&app, &token, "GET", RECORDS, None).await;
    assert_eq!(list["totalItems"], 2, "{list}");
    assert_eq!(list["items"][0]["value"], 1, "{list}");
    let uri = format!("{RECORDS}/{}", first["id"].as_str().unwrap());
    let changed = ok(&app, &token, "PATCH", &uri, json!({ "value": 3 })).await;
    assert_eq!(changed["value"], 3, "{changed}");
    let res = refused(&app, &token, "PATCH", &uri, json!({ "at": old })).await;
    assert!(res["data"]["at"].is_object(), "{res}");
    let chosen = json!({ "id": "abcdefghij12345", "at": today });
    let res = refused(&app, &token, "POST", RECORDS, chosen).await;
    assert!(res["data"]["id"].is_object(), "{res}");

    // retention drops whole chunks, with no events
    let mut options = made["timeSeries"].clone();
    options["retentionDays"] = json!(30);
    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "timeSeries": options }),
    )
    .await;
    maintain(&app, &id).await;
    assert_eq!(chunks(&app, "readings").await, (1, 0));
    let (_, list) = call(&app, &token, "GET", RECORDS, None).await;
    assert_eq!(list["totalItems"], 1, "{list}");
    let events = query_i64(
        &app,
        &format!("SELECT count(*) FROM _slonbase.events WHERE collection_id = '{id}'"),
    )
    .await;
    assert_eq!(events, 3);
    tdb.drop_db().await;
}

#[tokio::test]
async fn old_chunks_are_compressed() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let mut body = readings();
    body["timeSeries"]["compressAfterDays"] = json!(7);
    if !compresses(&app, &token).await {
        // the Apache-2 edition has no compression: refused when saved, saying why
        let res = refused(&app, &token, "POST", "/api/collections", body).await;
        assert!(
            res["message"]
                .as_str()
                .unwrap()
                .contains("Timescale License"),
            "{res}"
        );
        tdb.drop_db().await;
        return;
    }
    let made = ok(&app, &token, "POST", "/api/collections", body).await;
    let id = made["id"].as_str().unwrap().to_string();
    let (today, old) = (now(&app, 0).await, now(&app, -10).await);
    let mut ids = Vec::new();
    for (at, value) in [(&old, 1), (&old, 2), (&today, 3)] {
        let record = ok(
            &app,
            &token,
            "POST",
            RECORDS,
            json!({ "at": at, "value": value }),
        )
        .await;
        ids.push(record["id"].as_str().unwrap().to_string());
    }
    maintain(&app, &id).await;
    assert_eq!(chunks(&app, "readings").await, (2, 1));

    // compressed records are read, changed and deleted as any others
    let uri = format!("{RECORDS}/{}", ids[0]);
    let changed = ok(&app, &token, "PATCH", &uri, json!({ "value": 10 })).await;
    assert_eq!(changed["value"], 10, "{changed}");
    let (status, _) = call(
        &app,
        &token,
        "DELETE",
        &format!("{RECORDS}/{}", ids[1]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, list) = call(&app, &token, "GET", &format!("{RECORDS}?sort=value"), None).await;
    let values: Vec<&Value> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["value"])
        .collect();
    assert_eq!(values, [&json!(3), &json!(10)], "{list}");
    // (compressed again) an upsert, and a change
    maintain(&app, &id).await;
    assert_eq!(chunks(&app, "readings").await, (2, 1));
    ok(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        json!({ "batch": { "enabled": true } }),
    )
    .await;
    let body = json!({ "id": ids[0], "value": 11 });
    let batch = json!({ "requests": [{ "method": "PUT", "url": RECORDS, "body": body }] });
    ok(&app, &token, "POST", "/api/batch", batch).await;
    maintain(&app, &id).await;
    let changed = ok(&app, &token, "PATCH", &uri, json!({ "value": 12 })).await;
    assert_eq!(changed["value"], 12, "{changed}");
    let events = query_i64(
        &app,
        &format!("SELECT count(*) FROM _slonbase.events WHERE collection_id = '{id}'"),
    )
    .await;
    // (three creates, three changes and a delete: taking rows out of their batches tells of none)
    assert_eq!(events, 7);

    // fields are added, renamed and removed
    let (_, c) = call(&app, &token, "GET", COLLECTION, None).await;
    let mut fields = c["fields"].clone();
    fields
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "note", "type": "text" }));
    let body = json!({ "fields": fields, "indexes": ["CREATE INDEX i_note ON readings (note)"] });
    let c = ok(&app, &token, "PATCH", COLLECTION, body).await;
    let mut fields = c["fields"].clone();
    fields[3]["name"] = json!("remark");
    let body = json!({ "fields": fields, "indexes": ["CREATE INDEX i_note ON readings (remark)"] });
    let c = ok(&app, &token, "PATCH", COLLECTION, body).await;
    ok(&app, &token, "PATCH", &uri, json!({ "remark": "kept" })).await;

    // but no new type for a field, nor a new computed field, while compressed
    let mut retyped = c["fields"].clone();
    retyped[3]["type"] = json!("number");
    let res = refused(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": retyped }),
    )
    .await;
    assert!(res["data"]["fields"]["3"].is_object(), "{res}");
    let mut computed = c["fields"].clone();
    computed
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "double", "type": "number", "generated": "value * 2" }));
    let res = refused(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": computed.clone() }),
    )
    .await;
    assert!(res["data"]["fields"]["4"].is_object(), "{res}");
    // turning compression off decompresses first, in the same change
    let mut options = c["timeSeries"].clone();
    options["compressAfterDays"] = json!(0);
    let c = ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "fields": computed, "timeSeries": options }),
    )
    .await;
    assert_eq!(chunks(&app, "readings").await, (2, 0));
    let (_, record) = call(&app, &token, "GET", &uri, None).await;
    assert_eq!(record["double"], 24, "{record}");

    // and on again: the next upkeep compresses
    let mut options = c["timeSeries"].clone();
    options["compressAfterDays"] = json!(7);
    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "timeSeries": options }),
    )
    .await;
    maintain(&app, &id).await;
    assert_eq!(chunks(&app, "readings").await, (2, 1));
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_hypertable_is_restored_on_a_fresh_database() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let mut body = readings();
    if compresses(&app, &token).await {
        body["timeSeries"]["compressAfterDays"] = json!(7);
    }
    let made = ok(&app, &token, "POST", "/api/collections", body).await;
    let id = made["id"].as_str().unwrap().to_string();
    for days in [-40, -10, 0] {
        let at = now(&app, days).await;
        ok(
            &app,
            &token,
            "POST",
            RECORDS,
            json!({ "at": at, "value": days }),
        )
        .await;
    }
    maintain(&app, &id).await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "b.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, file_token) = call(&app, &token, "POST", "/api/files/token", None).await;
    let uri = format!(
        "/api/backups/b.zip?token={}",
        file_token["token"].as_str().unwrap()
    );
    let (status, _, archive) = raw_request(&app, "GET", &uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK);

    let upload = async |app: &Arc<App>, token: &str| {
        let (content_type, body) = multipart(&[], &[("file", "b.zip", &archive)]);
        let auth = format!("Bearer {token}");
        let (status, _, res) = raw_request(
            app,
            "POST",
            "/api/backups/upload",
            &[
                ("content-type", content_type.as_str()),
                ("authorization", auth.as_str()),
            ],
            body,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{res:?}");
        call(app, token, "POST", "/api/backups/b.zip/restore", None).await
    };

    // a database without TimescaleDB says what it needs, and is left as it was
    // (a server whose template1 has TimescaleDB gives every new database it: nothing to refuse)
    let plain = match TestDb::create().await {
        Some(plain) if !has_timescaledb(&plain).await => Some(plain),
        Some(plain) => {
            plain.drop_db().await;
            None
        }
        None => None,
    };
    if let Some(plain) = plain {
        let (other, other_token, _other_dir) = ready_app(&plain).await;
        let (status, res) = upload(&other, &other_token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        assert!(
            res["message"]
                .as_str()
                .unwrap()
                .contains("CREATE EXTENSION timescaledb"),
            "{res}"
        );
        let (status, _) = call(&other, &other_token, "GET", COLLECTION, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        plain.drop_db().await;
    }

    // one with it gets the hypertable and every record back
    let fresh = TestDb::create_with_timescaledb().await.unwrap();
    let (other, other_token, _other_dir) = ready_app(&fresh).await;
    let (status, res) = upload(&other, &other_token).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    // (signed in again: the restore replaced the superusers)
    let (status, signed_in) = request(
        &other,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{signed_in}");
    let other_token = signed_in["token"].as_str().unwrap();
    let (_, list) = call(
        &other,
        other_token,
        "GET",
        &format!("{RECORDS}?sort=value"),
        None,
    )
    .await;
    let values: Vec<&Value> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["value"])
        .collect();
    assert_eq!(values, [&json!(-40), &json!(-10), &json!(0)], "{list}");
    assert_eq!(chunks(&other, "readings").await.0, 3);
    // (compressed again by the next upkeep, and the retention applied by it)
    let (_, c) = call(&other, other_token, "GET", COLLECTION, None).await;
    let mut options = c["timeSeries"].clone();
    options["retentionDays"] = json!(30);
    ok(
        &other,
        other_token,
        "PATCH",
        COLLECTION,
        json!({ "timeSeries": options }),
    )
    .await;
    maintain(&other, &id).await;
    let (_, list) = call(&other, other_token, "GET", RECORDS, None).await;
    assert_eq!(list["totalItems"], 2, "{list}");
    // and a restore over it, on the same database, drops the hypertable it replaces
    let (status, res) = call(
        &other,
        other_token,
        "POST",
        "/api/backups/b.zip/restore",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, list) = call(&other, other_token, "GET", RECORDS, None).await;
    assert_eq!(list["totalItems"], 3, "{list}");
    fresh.drop_db().await;
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_hypertable_is_renamed_truncated_and_deleted() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    ok(&app, &token, "POST", "/api/collections", readings()).await;
    let today = now(&app, 0).await;
    ok(&app, &token, "POST", RECORDS, json!({ "at": today })).await;

    // a unique index includes the time
    let (_, c) = call(&app, &token, "GET", COLLECTION, None).await;
    let mut fields = c["fields"].clone();
    fields
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "note", "type": "text" }));
    let body = json!({ "fields": fields,
        "indexes": ["CREATE UNIQUE INDEX i_at ON readings (at, note)"] });
    ok(&app, &token, "PATCH", COLLECTION, body).await;
    let body = json!({ "at": today, "note": "n" });
    ok(&app, &token, "POST", RECORDS, body.clone()).await;
    let res = refused(&app, &token, "POST", RECORDS, body).await;
    assert!(res["data"]["note"].is_object(), "{res}");

    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "name": "metrics" }),
    )
    .await;
    assert_eq!(chunks(&app, "metrics").await.0, 1);
    let uri = "/api/collections/metrics/records";
    ok(
        &app,
        &token,
        "POST",
        uri,
        json!({ "at": today, "note": "m" }),
    )
    .await;
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/metrics/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, list) = call(&app, &token, "GET", uri, None).await;
    assert_eq!(list["totalItems"], 0, "{list}");
    ok(&app, &token, "POST", uri, json!({ "at": today })).await;

    let (status, res) = call(&app, &token, "DELETE", "/api/collections/metrics", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let left = query_i64(
        &app,
        "SELECT (SELECT count(*) FROM timescaledb_information.hypertables)
              + (SELECT count(*) FROM timescaledb_information.chunks)",
    )
    .await;
    assert_eq!(left, 0);
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_is_refused() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let create = "/api/collections";
    // TimescaleDB changes no field of a unique index in a compressed chunk: a compressed series
    // takes none, partial and expression ones included
    for index in [
        "CREATE UNIQUE INDEX u ON uniq (at, note) WHERE value > 0",
        "CREATE UNIQUE INDEX u ON uniq (at, lower(note))",
        "CREATE UNIQUE INDEX u ON uniq (at, note)",
    ] {
        let mut body = readings();
        body["name"] = json!("uniq");
        body["timeSeries"]["compressAfterDays"] = json!(7);
        body["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "note", "type": "text" }));
        body["indexes"] = json!([index]);
        let res = refused(&app, &token, "POST", create, body.clone()).await;
        assert!(res["data"]["indexes"]["0"].is_object(), "{index}: {res}");
        // nor is one with such an index made compressed
        body["timeSeries"]["compressAfterDays"] = json!(0);
        let made = ok(&app, &token, "POST", create, body).await;
        let mut options = made["timeSeries"].clone();
        options["compressAfterDays"] = json!(7);
        let res = refused(
            &app,
            &token,
            "PATCH",
            "/api/collections/uniq",
            json!({ "timeSeries": options }),
        )
        .await;
        assert!(res["data"]["indexes"]["0"].is_object(), "{index}: {res}");
        let (status, _) = call(&app, &token, "DELETE", "/api/collections/uniq", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    // compression is TimescaleDB's
    let mut body = readings();
    body["timeSeries"]["engine"] = json!("native");
    body["timeSeries"]["compressAfterDays"] = json!(7);
    let res = refused(&app, &token, "POST", create, body).await;
    assert!(
        res["data"]["timeSeries"]["compressAfterDays"].is_object(),
        "{res}"
    );
    let mut body = readings();
    body["timeSeries"]["engine"] = json!("nope");
    refused(&app, &token, "POST", create, body).await;

    // the engine is chosen when the collection is made
    let made = ok(&app, &token, "POST", create, readings()).await;
    let mut options = made["timeSeries"].clone();
    options["engine"] = json!("native");
    refused(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "timeSeries": options }),
    )
    .await;
    let mut native = readings();
    native["name"] = json!("native");
    native["timeSeries"]["engine"] = json!("native");
    let made = ok(&app, &token, "POST", create, native).await;
    assert!(made["timeSeries"].get("engine").is_none(), "{made}");
    let mut options = made["timeSeries"].clone();
    options["engine"] = json!("timescaledb");
    refused(
        &app,
        &token,
        "PATCH",
        "/api/collections/native",
        json!({ "timeSeries": options }),
    )
    .await;
    tdb.drop_db().await;
}

#[tokio::test]
async fn without_timescaledb_the_engine_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = call(
        &app,
        &token,
        "GET",
        "/api/collections/meta/time-series",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // (the usual test server may have it: then there is nothing to refuse)
    if !res["timescaledb"].is_null() {
        tdb.drop_db().await;
        return;
    }
    let res = refused(&app, &token, "POST", "/api/collections", readings()).await;
    assert!(
        res["message"]
            .as_str()
            .unwrap()
            .contains("CREATE EXTENSION timescaledb"),
        "{res}"
    );
    tdb.drop_db().await;
}

/// A compressed series with records of each of the last `days` days, written in SQL.
async fn compressed_days(app: &Arc<App>, token: &str, days: i32) -> Option<String> {
    let mut body = readings();
    body["timeSeries"]["compressAfterDays"] = json!(1);
    if !compresses(app, token).await {
        return None;
    }
    let made = ok(app, token, "POST", "/api/collections", body).await;
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    client
        .execute(
            "INSERT INTO slonbase.readings (id, at, value)
             SELECT 'r' || lpad(g::text, 14, '0'), now() - make_interval(days => g), g
             FROM generate_series(1, $1) g",
            &[&days],
        )
        .await
        .unwrap();
    Some(made["id"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn compression_goes_a_few_chunks_a_run() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let Some(id) = compressed_days(&app, &token, 30).await else {
        tdb.drop_db().await;
        return;
    };
    // the chunks whose records are all more than a day old
    let due = query_i64(
        &app,
        "SELECT count(*) FROM timescaledb_information.chunks
         WHERE hypertable_name = 'readings' AND range_end <= now() - interval '1 day'",
    )
    .await;
    assert!(due > 20, "{due}");
    let per_run = slonbase::collections::time_series::COMPRESSED_PER_RUN as i64;
    let mut compressed = Vec::new();
    for _ in 0..4 {
        maintain(&app, &id).await;
        compressed.push(chunks(&app, "readings").await.1);
    }
    assert_eq!(
        compressed,
        [
            per_run,
            2 * per_run,
            due.min(3 * per_run),
            due.min(4 * per_run)
        ]
    );
    let (_, list) = call(&app, &token, "GET", RECORDS, None).await;
    assert_eq!(list["totalItems"], 30, "{list}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn retention_holds_when_compression_fails() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let Some(id) = compressed_days(&app, &token, 40).await else {
        tdb.drop_db().await;
        return;
    };
    let (_, c) = call(&app, &token, "GET", COLLECTION, None).await;
    let mut options = c["timeSeries"].clone();
    options["retentionDays"] = json!(30);
    ok(
        &app,
        &token,
        "PATCH",
        COLLECTION,
        json!({ "timeSeries": options }),
    )
    .await;
    // compression turned off behind slonbase's back: compressing fails
    let core = app.core().unwrap();
    core.db()
        .get()
        .await
        .unwrap()
        .batch_execute("ALTER TABLE slonbase.readings SET (timescaledb.compress = false)")
        .await
        .unwrap();
    let failed = slonbase::collections::time_series::maintain(&core, &id).await;
    assert!(failed.is_err());
    let (_, list) = call(&app, &token, "GET", RECORDS, None).await;
    let left = list["totalItems"].as_i64().unwrap();
    assert!((29..=31).contains(&left), "{list}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn only_compressed_records_are_written_twice() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let Some(id) = compressed_days(&app, &token, 10).await else {
        tdb.drop_db().await;
        return;
    };
    maintain(&app, &id).await;
    let core = app.core().unwrap();
    // a trigger of one's own, counting the updates it sees
    core.db()
        .get()
        .await
        .unwrap()
        .batch_execute(
            "CREATE TABLE public.seen (n int);
             CREATE FUNCTION public.count_update() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN INSERT INTO public.seen VALUES (1); RETURN NULL; END $$;
             CREATE TRIGGER counted AFTER UPDATE ON slonbase.readings
                 FOR EACH ROW EXECUTE FUNCTION public.count_update();",
        )
        .await
        .unwrap();
    let recent = ok(
        &app,
        &token,
        "POST",
        RECORDS,
        json!({ "at": now(&app, 0).await }),
    )
    .await;
    let uri = format!("{RECORDS}/{}", recent["id"].as_str().unwrap());
    ok(&app, &token, "PATCH", &uri, json!({ "value": 1 })).await;
    assert_eq!(query_i64(&app, "SELECT count(*) FROM public.seen").await, 1);
    // (a record of 9 days ago, in a compressed chunk)
    let uri = format!("{RECORDS}/r00000000000009");
    let changed = ok(&app, &token, "PATCH", &uri, json!({ "value": 90 })).await;
    assert_eq!(changed["value"], 90, "{changed}");
    assert_eq!(query_i64(&app, "SELECT count(*) FROM public.seen").await, 3);

    // the changed record was taken out of its batch: the next run compresses its chunk again
    let core = app.core().unwrap();
    let chunk: String = core
        .db()
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT tableoid::regclass::text FROM slonbase.readings WHERE id = 'r00000000000009'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let uncompressed = format!("SELECT count(*) FROM ONLY {chunk}");
    assert_eq!(query_i64(&app, &uncompressed).await, 1);
    maintain(&app, &id).await;
    assert_eq!(query_i64(&app, &uncompressed).await, 0);
    let (_, record) = call(&app, &token, "GET", &uri, None).await;
    assert_eq!(record["value"], 90, "{record}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_chunk_that_fails_to_compress_holds_up_no_other() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    // (a locked chunk then fails to compress rather than waits)
    tdb.pool()
        .get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "ALTER DATABASE {} SET lock_timeout = '500ms'",
            tdb.name
        ))
        .await
        .unwrap();
    let (app, token, _dir) = ready_app(&tdb).await;
    let Some(id) = compressed_days(&app, &token, 6).await else {
        tdb.drop_db().await;
        return;
    };
    let due = query_i64(
        &app,
        "SELECT count(*) FROM timescaledb_information.chunks
         WHERE hypertable_name = 'readings' AND range_end <= now() - interval '1 day'",
    )
    .await;
    assert!(due >= 4, "{due}");
    // the oldest chunk, which is compressed first, is held by another transaction
    let holder = tdb.pool().get().await.unwrap();
    let oldest: String = holder
        .query_one(
            "SELECT format('%I.%I', chunk_schema, chunk_name) FROM timescaledb_information.chunks
             WHERE hypertable_name = 'readings' ORDER BY range_start LIMIT 1",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    holder
        .batch_execute(&format!(
            "BEGIN; LOCK TABLE {oldest} IN ACCESS EXCLUSIVE MODE"
        ))
        .await
        .unwrap();
    let core = app.core().unwrap();
    let err = slonbase::collections::time_series::maintain(&core, &id)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains(&oldest), "{err:#}");
    assert_eq!(chunks(&app, "readings").await.1, due - 1);

    // and the next run compresses it
    holder.batch_execute("ROLLBACK").await.unwrap();
    maintain(&app, &id).await;
    assert_eq!(chunks(&app, "readings").await.1, due);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_truncate_takes_any_number_of_compressed_records() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    // TimescaleDB decompresses at most 100,000 rows a transaction by default: here 10, so that
    // a few records go over it
    tdb.pool()
        .get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "ALTER DATABASE {} SET timescaledb.max_tuples_decompressed_per_dml_transaction = 10",
            tdb.name
        ))
        .await
        .unwrap();
    let (app, token, _dir) = ready_app(&tdb).await;
    let Some(id) = compressed_days(&app, &token, 5).await else {
        tdb.drop_db().await;
        return;
    };
    let core = app.core().unwrap();
    let fill = async || {
        core.db()
            .get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO slonbase.readings (id, at)
                 SELECT 'f' || lpad(g::text, 14, '0'), now() - interval '3 days' + g * interval '1 second'
                 FROM generate_series(1, 30) g",
                &[],
            )
            .await
            .unwrap();
        maintain(&app, &id).await;
        assert!(chunks(&app, "readings").await.1 > 0);
        let rows = query_i64(&app, "SELECT count(*) FROM slonbase.readings").await;
        assert!(rows > 10, "{rows}");
    };
    // in one statement
    fill().await;
    let truncate = "/api/collections/readings/truncate";
    let (status, res) = call(&app, &token, "DELETE", truncate, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        query_i64(&app, "SELECT count(*) FROM slonbase.readings").await,
        0
    );

    // and record by record, which a delete hook asks for (another instance, with the hook)
    fill().await;
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_record_delete
        .add(&["readings"], |e, next| async move { next.run(e).await });
    let (_dir2, config2) = temp_config();
    let hooked = new_app_with(&config2, Some(tdb.url.clone()), ext);
    hooked.bootstrap().await.unwrap();
    let (status, res) = call(&hooked, &token, "DELETE", truncate, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        query_i64(&app, "SELECT count(*) FROM slonbase.readings").await,
        0
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_truncate_takes_any_number_of_compressed_records_by_cascade() {
    let Some(tdb) = TestDb::create_with_timescaledb().await else {
        eprintln!("no TimescaleDB, skipping");
        return;
    };
    // (TimescaleDB's limit lowered to 10 again)
    tdb.pool()
        .get()
        .await
        .unwrap()
        .batch_execute(&format!(
            "ALTER DATABASE {} SET timescaledb.max_tuples_decompressed_per_dml_transaction = 10",
            tdb.name
        ))
        .await
        .unwrap();
    let (app, token, _dir) = ready_app(&tdb).await;
    if !compresses(&app, &token).await {
        tdb.drop_db().await;
        return;
    }
    // an ordinary collection, and a compressed series whose records go with theirs
    let parents = ok(
        &app,
        &token,
        "POST",
        "/api/collections",
        json!({ "name": "sites", "fields": [{ "name": "name", "type": "text" }] }),
    )
    .await;
    let mut body = readings();
    body["timeSeries"]["compressAfterDays"] = json!(1);
    body["fields"].as_array_mut().unwrap().push(json!({
        "name": "site", "type": "relation", "collectionId": parents["id"],
        "maxSelect": 1, "cascadeDelete": true,
    }));
    let made = ok(&app, &token, "POST", "/api/collections", body).await;
    let site = ok(
        &app,
        &token,
        "POST",
        "/api/collections/sites/records",
        json!({ "name": "north" }),
    )
    .await;
    let core = app.core().unwrap();
    core.db()
        .get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO slonbase.readings (id, at, site)
             SELECT 'r' || lpad(g::text, 14, '0'), date_trunc('day', now(), 'UTC') - interval '5 days' + g * interval '1 second', $1
             FROM generate_series(1, 30) g",
            &[&site["id"].as_str().unwrap()],
        )
        .await
        .unwrap();
    maintain(&app, made["id"].as_str().unwrap()).await;
    assert_eq!(chunks(&app, "readings").await, (1, 1));

    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/sites/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        query_i64(&app, "SELECT count(*) FROM slonbase.readings").await,
        0
    );
    tdb.drop_db().await;
}
