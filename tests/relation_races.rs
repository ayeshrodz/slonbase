//! Relations stay whole while the records they join change at the same time.
//! See `setup_flow.rs` for how to point the tests at a database.
//!
//! Each test holds a row in a transaction of its own, so that a request is certain to meet it.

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

async fn ok(app: &Arc<App>, token: &str, uri: &str, body: Value) -> Value {
    let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

fn relation(name: &str, target: &Value, cascade: bool) -> Value {
    json!({
        "name": name, "type": "relation", "collectionId": target["id"], "maxSelect": 1,
        "cascadeDelete": cascade,
    })
}

/// A collection with the given fields.
async fn collection(app: &Arc<App>, token: &str, name: &str, fields: Value) -> Value {
    let body = json!({ "name": name, "fields": fields });
    ok(app, token, "/api/collections", body).await
}

async fn record(app: &Arc<App>, token: &str, collection: &str, body: Value) {
    let uri = format!("/api/collections/{collection}/records");
    ok(app, token, &uri, body).await;
}

/// The ids of a collection's records.
async fn ids(app: &Arc<App>, token: &str, collection: &str) -> Vec<String> {
    let uri = format!("/api/collections/{collection}/records?sort=id&perPage=100");
    let (status, res) = admin(app, token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

/// Sends a request while `held` is still open in another transaction, waits until it waits
/// for that one, then runs `then` there and commits it.
async fn while_held(
    tdb: &TestDb,
    held: &str,
    then: &str,
    send: impl Future<Output = (StatusCode, Value)> + Send + 'static,
) -> (StatusCode, Value) {
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    client.batch_execute("BEGIN").await.unwrap();
    client.batch_execute(held).await.unwrap();
    let pid: i32 = client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let request = tokio::spawn(send);
    until_blocked_by(&tdb.url, pid).await;
    client.batch_execute(then).await.unwrap();
    client.batch_execute("COMMIT").await.unwrap();
    request.await.unwrap()
}

/// A request a test can hand to another task.
fn send(
    app: &Arc<App>,
    token: &str,
    method: &'static str,
    uri: &str,
    body: Option<Value>,
) -> impl Future<Output = (StatusCode, Value)> + Send + 'static {
    let (app, token, uri) = (app.clone(), token.to_string(), uri.to_string());
    async move { admin(&app, &token, method, &uri, body).await }
}

const TAG: &str = "tag000000000001";

/// `tags` (holding one) and `notes`, each of which may name a tag.
async fn tags_and_notes(app: &Arc<App>, token: &str) {
    let tags = collection(app, token, "tags", json!([])).await;
    let fields = json!([relation("tag", &tags, false), { "name": "title", "type": "text" }]);
    collection(app, token, "notes", fields).await;
    record(app, token, "tags", json!({ "id": TAG })).await;
}

#[tokio::test]
async fn a_new_relation_waits_for_the_delete_of_its_target() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    tags_and_notes(&app, &token).await;
    record(&app, &token, "notes", json!({ "id": "note00000000001" })).await;
    let delete = format!("DELETE FROM slonbase.tags WHERE id = '{TAG}'");
    let records = "/api/collections/notes/records";

    for (method, uri, body) in [
        ("POST", records.to_string(), json!({ "tag": TAG })),
        (
            "PATCH",
            format!("{records}/note00000000001"),
            json!({ "tag": TAG }),
        ),
    ] {
        let request = send(&app, &token, method, &uri, Some(body));
        let (status, res) = while_held(&tdb, &delete, "SELECT 1", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method}: {res}");
        assert_eq!(
            res["data"]["tag"]["code"], "validation_missing_rel_records",
            "{res}"
        );
        record(&app, &token, "tags", json!({ "id": TAG })).await;
    }

    // a bulk import checks its relations the same way
    let (app2, token2) = (app.clone(), token.clone());
    let import = async move {
        let auth = format!("Bearer {token2}");
        let body = format!("{{\"tag\":\"{TAG}\"}}\n").into_bytes();
        let (status, _, answer) = raw_request(
            &app2,
            "POST",
            "/api/collections/notes/import?format=ndjson",
            &[("authorization", auth.as_str())],
            body,
        )
        .await;
        (
            status,
            serde_json::from_slice(&answer).unwrap_or(Value::Null),
        )
    };
    let (status, res) = while_held(&tdb, &delete, "SELECT 1", import).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["imported"], 0, "{res}");
    assert_eq!(ids(&app, &token, "notes").await, ["note00000000001"]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_record_moved_away_is_not_cascaded() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let parents = collection(&app, &token, "parents", json!([])).await;
    let children = collection(
        &app,
        &token,
        "children",
        json!([relation("parent", &parents, true)]),
    )
    .await;
    // (a relation to the children has them deleted one by one)
    collection(
        &app,
        &token,
        "toys",
        json!([relation("child", &children, true)]),
    )
    .await;
    for id in ["parent000000001", "parent000000002"] {
        record(&app, &token, "parents", json!({ "id": id })).await;
    }
    let child = json!({ "id": "child0000000001", "parent": "parent000000001" });
    record(&app, &token, "children", child).await;
    record(&app, &token, "toys", json!({ "child": "child0000000001" })).await;

    let moved = "UPDATE slonbase.children SET parent = 'parent000000002'";
    let delete = send(
        &app,
        &token,
        "DELETE",
        "/api/collections/parents/records/parent000000001",
        None,
    );
    let (status, res) = while_held(&tdb, moved, "SELECT 1", delete).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(ids(&app, &token, "children").await, ["child0000000001"]);
    assert_eq!(ids(&app, &token, "toys").await.len(), 1);
    tdb.drop_db().await;
}

/// A delete takes the rows it changes in the order of their ids, so that another writer doing
/// the same is never deadlocked with it.
#[tokio::test]
async fn a_delete_locks_referring_records_in_order() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let tags = collection(&app, &token, "tags", json!([])).await;
    for (name, cascade) in [("owned", true), ("loose", false)] {
        let fields = json!([relation("tag", &tags, cascade), { "name": "n", "type": "number" }]);
        collection(&app, &token, name, fields).await;
    }
    for name in ["owned", "loose"] {
        record(&app, &token, "tags", json!({ "id": TAG })).await;
        // (stored in the reverse of the order of their ids)
        for id in ["bbbbbbbbbbbbbbb", "aaaaaaaaaaaaaaa"] {
            record(&app, &token, name, json!({ "id": id, "tag": TAG })).await;
        }
        let touch = |id| format!("UPDATE slonbase.{name} SET n = 1 WHERE id = '{id}'");
        let uri = format!("/api/collections/tags/records/{TAG}");
        let delete = send(&app, &token, "DELETE", &uri, None);
        let (status, res) = while_held(
            &tdb,
            &touch("aaaaaaaaaaaaaaa"),
            &touch("bbbbbbbbbbbbbbb"),
            delete,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{name}: {res}");
    }
    tdb.drop_db().await;
}

/// The wait for a record that refers to the deleted one is bounded, as the change that follows is.
#[tokio::test]
async fn a_delete_does_not_wait_past_the_statement_limit() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app_with_file(&tdb, "[database]\nstatement_timeout = 1\n").await;
    tags_and_notes(&app, &token).await;
    let note = json!({ "id": "note00000000001", "tag": TAG });
    record(&app, &token, "notes", note).await;
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("BEGIN; UPDATE slonbase.notes SET title = 'held'")
        .await
        .unwrap();
    let uri = format!("/api/collections/tags/records/{TAG}");
    let delete = send(&app, &token, "DELETE", &uri, None);
    let answered = tokio::time::timeout(std::time::Duration::from_secs(8), delete).await;
    client.batch_execute("ROLLBACK").await.unwrap();
    let (status, res) = answered.expect("answered while the record was held");
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{res}");
    tdb.drop_db().await;
}

/// A relation an execute hook sets is written after the relations were checked, so it doesn't
/// wait for the delete of its target. The delete still finds such a record when it is committed
/// while the delete waits.
#[tokio::test]
async fn a_delete_finds_a_relation_that_an_execute_hook_set_meanwhile() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_record_create_execute
        .add(&["owned", "loose"], |mut e, next| async move {
            if e.record["id"] == "bbbbbbbbbbbbbbb" {
                e.record.insert("tag".to_string(), json!(TAG));
            }
            next.run(e).await
        });
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    let tags = collection(&app, &token, "tags", json!([])).await;
    for (name, cascade) in [("owned", true), ("loose", false)] {
        let fields = json!([relation("tag", &tags, cascade), { "name": "n", "type": "number" }]);
        collection(&app, &token, name, fields).await;
    }
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    for name in ["owned", "loose"] {
        record(&app, &token, "tags", json!({ "id": TAG })).await;
        let first = json!({ "id": "aaaaaaaaaaaaaaa", "tag": TAG });
        record(&app, &token, name, first).await;
        client
            .batch_execute(&format!("BEGIN; UPDATE slonbase.{name} SET n = 1"))
            .await
            .unwrap();
        let pid: i32 = client
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .unwrap()
            .get(0);
        let uri = format!("/api/collections/tags/records/{TAG}");
        let delete = tokio::spawn(send(&app, &token, "DELETE", &uri, None));
        until_blocked_by(&tdb.url, pid).await;
        record(&app, &token, name, json!({ "id": "bbbbbbbbbbbbbbb" })).await;
        client.batch_execute("COMMIT").await.unwrap();
        let (status, res) = delete.await.unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT, "{name}: {res}");
        let pointing: i64 = client
            .query_one(
                &format!("SELECT count(*) FROM slonbase.{name} WHERE tag = $1::text"),
                &[&TAG],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(pointing, 0, "{name}");
    }
    drop(client);
    tdb.drop_db().await;
}
