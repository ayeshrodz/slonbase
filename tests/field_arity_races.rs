//! Records read and written while a field changes between single and multiple values.
//! See `setup_flow.rs` for how to point the tests at a database.
//!
//! The change is made by a transaction of the test's own, so that a request is certain to
//! have been prepared for the field as it was.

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

const RECORDS: &str = "/api/collections/posts/records";

/// `posts` with a select field of one value (`one`) and one of two (`many`).
async fn setup(app: &Arc<App>, token: &str) {
    let body = json!({
        "name": "posts",
        "fields": [
            { "name": "one", "type": "select", "maxSelect": 1, "values": ["a", "b"] },
            { "name": "many", "type": "select", "maxSelect": 2, "values": ["a", "b"] },
        ],
    });
    let (status, res) = admin(app, token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let record = json!({ "id": "post00000000001", "one": "a", "many": ["a"] });
    let (status, res) = admin(app, token, "POST", RECORDS, Some(record)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// What the change of each field's `maxSelect` does to its column.
fn change(field: &str) -> String {
    let (kind, value) = match field {
        "one" => ("jsonb", "'[]'::jsonb"),
        _ => ("text", "''"),
    };
    format!(
        "ALTER TABLE slonbase.posts ALTER COLUMN {field} DROP DEFAULT, \
         ALTER COLUMN {field} TYPE {kind} USING {value}, \
         ALTER COLUMN {field} SET DEFAULT {value}; \
         UPDATE _slonbase.collections SET updated = now() WHERE name = 'posts'"
    )
}

/// The status of a request that is sent while `change` holds the table, and committed after.
async fn during(
    tdb: &TestDb,
    change: &str,
    send: impl Future<Output = (StatusCode, Value)> + Send + 'static,
) -> (StatusCode, Value) {
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    client
        .batch_execute("BEGIN; LOCK TABLE slonbase.posts IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let pid: i32 = client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let request = tokio::spawn(send);
    until_blocked_by(&tdb.url, pid).await;
    client.batch_execute(change).await.unwrap();
    client.batch_execute("COMMIT").await.unwrap();
    request
        .await
        .expect("the request is answered, not dropped by a panic")
}

/// The number of records, counted in the database.
async fn stored(tdb: &TestDb) -> i64 {
    let client = tdb.pool().get().await.unwrap();
    let row = client
        .query_one("SELECT count(*) FROM slonbase.posts", &[])
        .await
        .unwrap();
    row.get(0)
}

#[tokio::test]
async fn a_write_prepared_for_the_field_as_it_was_is_refused() {
    for (field, value) in [("many", json!(["a", "b"])), ("one", json!("b"))] {
        for method in ["POST", "PATCH", "IMPORT"] {
            let Some(tdb) = TestDb::create().await else {
                return;
            };
            let (app, token, _dir) = ready_app(&tdb).await;
            setup(&app, &token).await;
            let body = json!({ field: value });
            let (app2, token2) = (app.clone(), token.clone());
            let request = async move {
                let uri = match method {
                    "POST" => RECORDS.to_string(),
                    "PATCH" => format!("{RECORDS}/post00000000001"),
                    _ => {
                        let auth = format!("Bearer {token2}");
                        let (status, _, answer) = raw_request(
                            &app2,
                            "POST",
                            "/api/collections/posts/import?format=ndjson",
                            &[("authorization", auth.as_str())],
                            format!("{body}\n").into_bytes(),
                        )
                        .await;
                        let answer = serde_json::from_slice(&answer).unwrap_or(Value::Null);
                        return (status, answer);
                    }
                };
                admin(&app2, &token2, method, &uri, Some(body)).await
            };
            let (status, res) = during(&tdb, &change(field), request).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method} {field}: {res}");
            assert_eq!(stored(&tdb).await, 1, "{method} {field}");
            // nothing was written to the changed column
            let client = tdb.pool().get().await.unwrap();
            let row = client
                .query_one(&format!("SELECT {field}::text FROM slonbase.posts"), &[])
                .await
                .unwrap();
            let kept: String = row.get(0);
            assert!(kept.is_empty() || kept == "[]", "{method} {field}: {kept}");
            tdb.drop_db().await;
        }
    }
}

#[tokio::test]
async fn a_read_of_a_field_that_changed_is_refused() {
    for field in ["many", "one"] {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let (app, token, _dir) = ready_app(&tdb).await;
        setup(&app, &token).await;
        let client = tdb.pool().get().await.unwrap();
        client.batch_execute(&change(field)).await.unwrap();
        for uri in [
            RECORDS.to_string(),
            format!("{RECORDS}/post00000000001"),
            format!("{RECORDS}?fields=id"),
        ] {
            let (app, token) = (app.clone(), token.clone());
            let request = tokio::spawn(async move { admin(&app, &token, "GET", &uri, None).await });
            let (status, res) = request.await.expect("the request is answered, not a panic");
            assert_eq!(status, StatusCode::CONFLICT, "{field}: {res}");
        }
        tdb.drop_db().await;
    }
}
