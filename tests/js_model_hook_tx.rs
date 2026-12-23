//! The database calls of model hooks run in the transaction of the write they belong to. See
//! `setup_flow.rs` for how to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::config::HooksConfig;

const HOOKS: &str = r#"
function log(app, message) {
  const r = new Record(app.findCollectionByNameOrId("audit"));
  r.set("message", message);
  app.save(r);
}

// every comment counts itself on its post
onRecordCreate((e) => {
  const post = e.app.findRecordById("posts", e.record.get("post"));
  post.set("comments", post.getInt("comments") + 1);
  e.app.save(post);
  log(e.app, "comment:" + e.record.get("text"));
  e.next();
}, "comments");

// a deleted comment is taken off the count of the post it goes with
onRecordDelete((e) => {
  const post = e.app.findRecordById("posts", e.record.get("post"));
  post.set("comments", post.getInt("comments") - 1);
  e.app.save(post);
  e.next();
}, "comments");

// the record is there to read once it is written
onRecordUpdateExecute((e) => {
  e.next();
  const stored = e.app.findRecordById("posts", e.record.id);
  if (stored.get("title") === "read me") log(e.app, "read:" + stored.get("title"));
}, "posts");

// one record makes a collection, the next of the same batch finds it
onRecordCreate((e) => {
  if (e.record.get("message") === "make") {
    e.app.save(new Collection({ type: "base", name: "made", fields: [{ name: "t", type: "text" }] }));
  }
  if (e.record.get("message") === "find") e.app.findCollectionByNameOrId("made");
  if (e.record.get("message") === "backup") e.app.createBackup("never.zip");
  e.next();
}, "audit");
"#;

async fn setup() -> Option<(TestDb, Arc<App>, String, Vec<tempfile::TempDir>)> {
    let tdb = TestDb::create().await?;
    let hooks_dir = tempfile::tempdir().unwrap();
    std::fs::write(hooks_dir.path().join("main.pb.js"), HOOKS).unwrap();
    let mut ext = slonbase::Extensions::default();
    slonbase::js::load(
        &HooksConfig {
            dir: hooks_dir.path().to_path_buf(),
            pool_size: 4,
            watch: false,
            ..Default::default()
        },
        &mut ext,
    )
    .await
    .unwrap();
    let (app, admin, dir) = ready_app_configured(&tdb, ext, |o| o.max_connections = Some(4)).await;
    let bearer = format!("Bearer {admin}");

    let posts = create_collection(
        &app,
        &bearer,
        json!({ "name": "posts", "fields": [
            { "name": "title", "type": "text" },
            { "name": "comments", "type": "number" },
        ] }),
    )
    .await;
    create_collection(
        &app,
        &bearer,
        json!({ "name": "comments", "fields": [
            { "name": "text", "type": "text", "required": true },
            { "name": "post", "type": "relation", "collectionId": posts, "maxSelect": 1,
              "cascadeDelete": true, "required": true },
        ] }),
    )
    .await;
    create_collection(
        &app,
        &bearer,
        json!({ "name": "audit", "fields": [{ "name": "message", "type": "text" }] }),
    )
    .await;
    Some((tdb, app, bearer, vec![hooks_dir, dir]))
}

async fn create_collection(app: &Arc<App>, bearer: &str, definition: Value) -> String {
    let (status, body) = send(app, bearer, "POST", "/api/collections", Some(definition)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn send(
    app: &Arc<App>,
    bearer: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    tokio::time::timeout(
        Duration::from_secs(20),
        request(app, method, uri, &[("authorization", bearer)], body),
    )
    .await
    .unwrap_or_else(|_| panic!("{method} {uri} is stuck"))
}

async fn post(app: &Arc<App>, bearer: &str) -> String {
    let (status, body) = send(
        app,
        bearer,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "p" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["id"].as_str().unwrap().to_string()
}

async fn count(app: &Arc<App>, bearer: &str, collection: &str) -> i64 {
    let uri = format!("/api/collections/{collection}/records?perPage=1");
    let (status, body) = send(app, bearer, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["totalItems"].as_i64().unwrap()
}

async fn comments_of(app: &Arc<App>, bearer: &str, id: &str) -> i64 {
    let uri = format!("/api/collections/posts/records/{id}");
    let (status, body) = send(app, bearer, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["comments"].as_i64().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn more_writes_at_once_than_connections_all_succeed() {
    let Some((tdb, app, admin, _dirs)) = setup().await else {
        return;
    };
    let mut posts = Vec::new();
    for _ in 0..8 {
        posts.push(post(&app, &admin).await);
    }
    let creates = posts.iter().map(|id| {
        send(
            &app,
            &admin,
            "POST",
            "/api/collections/comments/records",
            Some(json!({ "text": "x", "post": id })),
        )
    });
    for (status, body) in futures_util::future::join_all(creates).await {
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    for id in &posts {
        assert_eq!(comments_of(&app, &admin, id).await, 1);
    }
    drop(app);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_and_its_hooks_succeed_or_fail_together() {
    let Some((tdb, app, admin, _dirs)) = setup().await else {
        return;
    };
    let id = post(&app, &admin).await;
    let comment = |text: &str| json!({ "text": text, "post": id });

    // refused after the model hook ran: nothing the hook wrote is kept
    let (status, body) = send(
        &app,
        &admin,
        "POST",
        "/api/collections/comments/records",
        Some(comment("")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(comments_of(&app, &admin, &id).await, 0);
    assert_eq!(count(&app, &admin, "audit").await, 0);

    // a refused batch leaves nothing either
    let create = |text: &str| json!({ "method": "POST", "url": "/api/collections/comments/records", "body": comment(text) });
    let (status, body) = send(
        &app,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true, "maxRequests": 10, "timeout": 10 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        &app,
        &admin,
        "POST",
        "/api/batch",
        Some(json!({ "requests": [create("one"), create("")] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(count(&app, &admin, "comments").await, 0);
    assert_eq!(comments_of(&app, &admin, &id).await, 0);
    assert_eq!(count(&app, &admin, "audit").await, 0);

    // a batch sees what it wrote: the post it changes, and its comments
    let (status, body) = send(
        &app,
        &admin,
        "POST",
        "/api/batch",
        Some(json!({ "requests": [
            { "method": "PATCH", "url": format!("/api/collections/posts/records/{id}"),
              "body": { "title": "batched" } },
            create("one"),
            create("two"),
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(comments_of(&app, &admin, &id).await, 2);
    assert_eq!(count(&app, &admin, "audit").await, 2);

    // a hook reads the record the write stored
    let (status, body) = send(
        &app,
        &admin,
        "PATCH",
        &format!("/api/collections/posts/records/{id}"),
        Some(json!({ "title": "read me" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count(&app, &admin, "audit").await, 3);

    // a cascade whose hook saves the record being deleted doesn't wait for itself
    let started = std::time::Instant::now();
    let (status, body) = send(
        &app,
        &admin,
        "DELETE",
        &format!("/api/collections/posts/records/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(count(&app, &admin, "comments").await, 0);
    drop(app);
    tdb.drop_db().await;
}

/// The writes of a batch share what their hooks see of the transaction: a collection one saved
/// is there for the next, and what one locked stays locked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hooks_of_a_batch_share_its_transaction() {
    let Some((tdb, app, admin, _dirs)) = setup().await else {
        return;
    };
    let settings = json!({ "batch": { "enabled": true, "maxRequests": 10, "timeout": 10 } });
    let (status, body) = send(&app, &admin, "PATCH", "/api/settings", Some(settings)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let batch = |messages: [&str; 2]| {
        let requests = messages.map(|message| {
            json!({ "method": "POST", "url": "/api/collections/audit/records",
                    "body": { "message": message } })
        });
        json!({ "requests": requests })
    };

    let (status, body) = send(
        &app,
        &admin,
        "POST",
        "/api/batch",
        Some(batch(["make", "backup"])),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string().contains("changed collections"),
        "the backup is refused: {body}"
    );

    let (status, body) = send(
        &app,
        &admin,
        "POST",
        "/api/batch",
        Some(batch(["make", "find"])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count(&app, &admin, "made").await, 0);

    drop(app);
    tdb.drop_db().await;
}
