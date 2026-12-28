//! End-to-end tests of realtime subscriptions against PostgreSQL.
//! See `setup_flow.rs` for how to point them at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::*;
use slonbase::app::{App, Mode};
use slonbase::server;

/// A connected SSE client.
struct Stream {
    body: Body,
    buffer: String,
    client_id: String,
    /// The `id` of the last event read.
    id: Option<String>,
}

impl Stream {
    async fn open(app: &Arc<App>) -> Self {
        let res = server::router(app.clone())
            .oneshot(Request::get("/api/realtime").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["x-accel-buffering"], "no");
        let mut stream = Self {
            body: res.into_body(),
            buffer: String::new(),
            client_id: String::new(),
            id: None,
        };
        let (event, data) = stream
            .next(Duration::from_secs(5))
            .await
            .expect("PB_CONNECT");
        assert_eq!(event, "PB_CONNECT");
        stream.client_id = data["clientId"].as_str().unwrap().to_string();
        stream
    }

    /// The next event within `timeout`, skipping keep-alive comments.
    async fn next(&mut self, timeout: Duration) -> Option<(String, Value)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                let mut event = String::new();
                let mut data = String::new();
                let mut id = None;
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        event = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push_str(v.trim());
                    } else if let Some(v) = line.strip_prefix("id:") {
                        id = Some(v.trim().to_string());
                    }
                }
                if event.is_empty() {
                    continue; // a comment / keep-alive
                }
                self.id = id;
                return Some((event, serde_json::from_str(&data).unwrap_or(Value::Null)));
            }
            let frame = tokio::time::timeout_at(deadline, self.body.frame())
                .await
                .ok()??
                .ok()?;
            if let Ok(bytes) = frame.into_data() {
                self.buffer.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
    }

    async fn expect(&mut self) -> (String, Value) {
        self.next(Duration::from_secs(5)).await.expect("an event")
    }

    async fn expect_none(&mut self) {
        if let Some(event) = self.next(Duration::from_millis(700)).await {
            panic!("unexpected event {event:?}");
        }
    }
}

async fn subscribe(
    app: &Arc<App>,
    token: Option<&str>,
    client_id: &str,
    topics: &[&str],
) -> StatusCode {
    let auth = token.map(|t| format!("Bearer {t}"));
    let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", a.as_str())).collect();
    let (status, body) = request(
        app,
        "POST",
        "/api/realtime",
        &headers,
        Some(json!({ "clientId": client_id, "subscriptions": topics })),
    )
    .await;
    assert!(
        status == StatusCode::NO_CONTENT || status.is_client_error(),
        "{status}: {body}"
    );
    status
}

async fn as_admin(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> Value {
    let auth = format!("Bearer {token}");
    let (status, res) = request(app, method, uri, &[("authorization", auth.as_str())], body).await;
    assert!(status.is_success(), "{method} {uri} -> {status}: {res}");
    res
}

fn topic_with_options(base: &str, options: Value) -> String {
    format!(
        "{base}?options={}",
        form_urlencoded::byte_serialize(options.to_string().as_bytes()).collect::<String>()
    )
}

#[tokio::test]
async fn delivers_changes_according_to_rules() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "public", "type": "bool" },
                { "name": "secret", "type": "text", "hidden": true }
            ],
            "listRule": "public = true",
            "viewRule": "public = true",
            "createRule": "public = true"
        })),
    )
    .await;

    let (status, _) = request(
        &app,
        "POST",
        "/api/realtime",
        &[],
        Some(json!({ "clientId": "nope", "subscriptions": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut all = Stream::open(&app).await;
    let mut filtered = Stream::open(&app).await;
    assert_ne!(all.client_id, filtered.client_id);
    subscribe(&app, None, &all.client_id, &["posts/*"]).await;
    let filtered_topic = topic_with_options(
        "posts/*",
        json!({ "query": { "filter": "title ~ 'news'", "fields": "id,title" } }),
    );
    subscribe(&app, None, &filtered.client_id, &[&filtered_topic]).await;

    // a public record reaches both (the filtered one only matching titles)
    let created = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "big news", "public": true, "secret": "s" })),
    )
    .await;
    let (event, data) = all.expect().await;
    assert_eq!(event, "posts/*");
    assert_eq!(data["action"], "create");
    assert_eq!(data["record"]["title"], "big news");
    assert_eq!(data["record"]["collectionName"], "posts");
    assert!(
        data["record"].get("secret").is_none(),
        "hidden fields aren't sent to guests"
    );
    let (event, data) = filtered.expect().await;
    assert_eq!(event, filtered_topic, "the event name is the subscription");
    assert_eq!(
        data["record"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["id", "title"]
    );

    // a private record reaches nobody, a non-matching one only the unfiltered client
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "private news" })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "other", "public": true })),
    )
    .await;
    let (_, data) = all.expect().await;
    assert_eq!(data["record"]["title"], "other");
    filtered.expect_none().await;

    // a rejected (rolled back) create is never announced
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections/posts/records",
        &[],
        Some(json!({ "title": "x", "public": false })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    all.expect_none().await;

    // update and delete, also to a single-record topic
    let id = created["id"].as_str().unwrap();
    let mut single = Stream::open(&app).await;
    subscribe(&app, None, &single.client_id, &[&format!("posts/{id}")]).await;
    let uri = format!("/api/collections/posts/records/{id}");
    as_admin(
        &app,
        &admin,
        "PATCH",
        &uri,
        Some(json!({ "title": "updated news" })),
    )
    .await;
    let (event, data) = single.expect().await;
    assert_eq!(event, format!("posts/{id}"));
    assert_eq!(
        (data["action"].as_str(), data["record"]["title"].as_str()),
        (Some("update"), Some("updated news"))
    );
    assert_eq!(all.expect().await.1["action"], "update");

    as_admin(&app, &admin, "DELETE", &uri, None).await;
    let (_, data) = single.expect().await;
    assert_eq!(data["action"], "delete");
    assert_eq!(
        data["record"]["id"], id,
        "deleted records are checked and delivered"
    );
    assert_eq!(all.expect().await.1["action"], "delete");

    // unsubscribing (an empty list) stops delivery
    subscribe(&app, None, &all.client_id, &[]).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "late", "public": true })),
    )
    .await;
    all.expect_none().await;

    // disconnected clients are removed
    let core = app.core().unwrap();
    let before = core.realtime.client_count();
    drop(single);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(core.realtime.client_count(), before - 1);

    drop((all, filtered, app));
    tdb.drop_db().await;
}

#[tokio::test]
async fn auth_subscriptions() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let users = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "users", "type": "auth", "createRule": "", "viewRule": "id = @request.auth.id" })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "notes",
            "fields": [
                { "name": "text", "type": "text" },
                { "name": "owner", "type": "relation", "collectionId": users["id"] }
            ],
            "listRule": "owner = @request.auth.id"
        })),
    )
    .await;

    let mut ids = Vec::new();
    let mut tokens = Vec::new();
    for email in ["a@example.com", "b@example.com"] {
        let (_, user) = request(
            &app,
            "POST",
            "/api/collections/users/records",
            &[],
            Some(json!({ "email": email, "password": "12345678", "passwordConfirm": "12345678" })),
        )
        .await;
        ids.push(user["id"].as_str().unwrap().to_string());
        let (_, auth) = request(
            &app,
            "POST",
            "/api/collections/users/auth-with-password",
            &[],
            Some(json!({ "identity": email, "password": "12345678" })),
        )
        .await;
        tokens.push(auth["token"].as_str().unwrap().to_string());
    }

    let mut a = Stream::open(&app).await;
    assert_eq!(
        subscribe(
            &app,
            Some(&tokens[0]),
            &a.client_id,
            &["notes/*", &format!("users/{}", ids[0])]
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // the auth of a client can't be switched to another user
    assert_eq!(
        subscribe(&app, Some(&tokens[1]), &a.client_id, &["notes/*"]).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        subscribe(&app, None, &a.client_id, &["notes/*"]).await,
        StatusCode::FORBIDDEN
    );

    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "text": "for b", "owner": ids[1] })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "text": "for a", "owner": ids[0] })),
    )
    .await;
    let (_, data) = a.expect().await;
    assert_eq!(data["record"]["text"], "for a", "only the user's own notes");

    // own auth record: email visible to itself, never the password or token key
    as_admin(
        &app,
        &admin,
        "PATCH",
        &format!("/api/collections/users/records/{}", ids[0]),
        Some(json!({ "verified": true })),
    )
    .await;
    let (event, data) = a.expect().await;
    assert_eq!(event, format!("users/{}", ids[0]));
    assert_eq!(data["record"]["email"], "a@example.com");
    assert!(data["record"].get("password").is_none() && data["record"].get("tokenKey").is_none());

    drop((a, app));
    tdb.drop_db().await;
}

#[tokio::test]
async fn instances_share_events_and_collections() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, admin, _dir1) = ready_app(&tdb).await;

    // a second instance on the same database
    let (_dir2, config2) = temp_config();
    let second = new_app(&config2, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    assert!(matches!(second.mode(), Mode::Ready { .. }));

    // a collection created through the first instance appears in the second
    as_admin(&first, &admin, "POST", "/api/collections", Some(json!({ "name": "items", "fields": [{ "name": "n", "type": "number" }], "listRule": "" }))).await;
    let core2 = second.core().unwrap();
    let mut found = false;
    for _ in 0..100 {
        if core2.registry().get("items").is_some() {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(found, "the second instance reloaded its collections");

    // a change made through the first instance reaches subscribers of the second
    let mut stream = Stream::open(&second).await;
    subscribe(&second, None, &stream.client_id, &["items/*"]).await;
    as_admin(
        &first,
        &admin,
        "POST",
        "/api/collections/items/records",
        Some(json!({ "n": 42 })),
    )
    .await;
    let (_, data) = stream.expect().await;
    assert_eq!(data["record"]["n"], 42);

    // settings too
    as_admin(
        &first,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Shared" } })),
    )
    .await;
    let mut synced = false;
    for _ in 0..100 {
        if core2.settings().meta.app_name == "Shared" {
            synced = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(synced, "the second instance reloaded its settings");

    drop((stream, first, second, core2));
    tdb.drop_db().await;
}

/// Changes made while the listener connection is down are delivered after it reconnects.
#[tokio::test]
async fn listener_catches_up_after_reconnecting() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(&app, &admin, "POST", "/api/collections", Some(json!({ "name": "items", "fields": [{ "name": "n", "type": "number" }], "listRule": "" }))).await;
    let mut stream = Stream::open(&app).await;
    subscribe(&app, None, &stream.client_id, &["items/*"]).await;

    // kill the listener's connection, then change data before it reconnects
    let killed: i64 = tdb
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
             WHERE datname = current_database() AND query = $1",
            &[&format!("LISTEN {}", slonbase::cluster::CHANNEL)],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(killed, 1, "one listener connection");
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/items/records",
        Some(json!({ "n": 1 })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/items/records",
        Some(json!({ "n": 2 })),
    )
    .await;

    let mut received = Vec::new();
    while received.len() < 2 {
        let (_, data) = stream
            .next(Duration::from_secs(10))
            .await
            .expect("caught up events");
        received.push(data["record"]["n"].as_i64().unwrap());
    }
    received.sort();
    assert_eq!(received, [1, 2]);
    stream.expect_none().await; // and nothing twice

    drop((stream, app));
    tdb.drop_db().await;
}

/// A bulk import sends events only when asked to.
#[tokio::test]
async fn bulk_imports_send_events_when_asked() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "notes", "listRule": "", "viewRule": "",
            "fields": [{ "name": "title", "type": "text" }],
        })),
    )
    .await;
    let mut stream = Stream::open(&app).await;
    subscribe(&app, None, &stream.client_id, &["notes/*"]).await;

    let auth = format!("Bearer {admin}");
    for (query, title) in [("", "quiet"), ("&realtime=true", "heard")] {
        let uri = format!("/api/collections/notes/import?format=ndjson{query}");
        let body = format!("{{\"title\":\"{title}\"}}\n").into_bytes();
        let headers = [("authorization", auth.as_str())];
        let (status, _, res) = raw_request(&app, "POST", &uri, &headers, body).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&res));
    }
    let (_, data) = stream.expect().await;
    assert_eq!(data["action"], "create");
    assert_eq!(data["record"]["title"], "heard");
    stream.expect_none().await;
    tdb.drop_db().await;
}

#[tokio::test]
async fn delivers_changes_made_outside_the_api() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "notes",
            "listRule": "",
            "viewRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "n", "type": "number" },
                { "name": "done", "type": "bool" },
                { "name": "due", "type": "date" },
                { "name": "tags", "type": "select", "values": ["a", "b"], "maxSelect": 2 },
                { "name": "meta", "type": "json" },
                { "name": "place", "type": "geoPoint" },
                { "name": "created", "type": "autodate", "onCreate": true },
            ],
        })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "people", "type": "auth", "createRule": "", "fields": [] })),
    )
    .await;
    let mut stream = Stream::open(&app).await;
    subscribe(&app, None, &stream.client_id, &["notes/*"]).await;

    // through the API: one event, the record as the API returns it
    let created = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/notes/records",
        Some(json!({
            "title": "api", "n": 1.5, "done": true, "due": "2026-01-02 03:04:05.678Z",
            "tags": ["a", "b"], "meta": { "k": [1, null] }, "place": { "lon": 1.25, "lat": 2 },
        })),
    )
    .await;
    let (_, data) = stream.expect().await;
    assert_eq!(data["action"], "create");
    assert_eq!(data["record"], created, "events carry the API's values");
    stream.expect_none().await;

    // with SQL, outside the API
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    client
        .batch_execute(
            "INSERT INTO slonbase.notes (id, title, n, due) \
             VALUES ('sqlnote0000001', 'from sql', 3, '2026-05-06 07:08:09.5+02')",
        )
        .await
        .unwrap();
    let (_, data) = stream.expect().await;
    assert_eq!(data["action"], "create");
    assert_eq!(data["record"]["title"], "from sql");
    assert_eq!(data["record"]["n"], 3);
    assert_eq!(data["record"]["due"], "2026-05-06 05:08:09.500Z");
    assert_eq!(
        data["record"]["created"], "",
        "an empty date is empty, as in the API"
    );
    let (_, fetched) = request(
        &app,
        "GET",
        "/api/collections/notes/records/sqlnote0000001",
        &[],
        None,
    )
    .await;
    assert_eq!(data["record"], fetched);

    client
        .batch_execute("UPDATE slonbase.notes SET title = 'changed' WHERE id = 'sqlnote0000001'")
        .await
        .unwrap();
    let (_, data) = stream.expect().await;
    assert_eq!(
        (data["action"].as_str(), data["record"]["title"].as_str()),
        (Some("update"), Some("changed"))
    );
    client
        .batch_execute("DELETE FROM slonbase.notes WHERE id = 'sqlnote0000001'")
        .await
        .unwrap();
    let (_, data) = stream.expect().await;
    assert_eq!(
        (data["action"].as_str(), data["record"]["id"].as_str()),
        (Some("delete"), Some("sqlnote0000001"))
    );

    // from another program's connection (which, unlike slonbase's pool, notifies)
    let (other, conn) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let notify: Option<String> = client
        .query_one("SELECT current_setting('slonbase.notify', true)", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(notify.as_deref(), Some("off"), "the pool doesn't notify");
    other
        .batch_execute("INSERT INTO slonbase.notes (id, title) VALUES ('sqlnote0000009', 'psql')")
        .await
        .unwrap();
    let (_, data) = stream.expect().await;
    assert_eq!(data["record"]["title"], "psql");
    other
        .batch_execute("DELETE FROM slonbase.notes WHERE id = 'sqlnote0000009'")
        .await
        .unwrap();
    let (_, data) = stream.expect().await;
    assert_eq!(data["action"], "delete");
    drop(other);

    // a rolled-back change, and a session that turned them off, send nothing
    client
        .batch_execute(
            "BEGIN; INSERT INTO slonbase.notes (id, title) VALUES ('sqlnote0000002', 'undone'); ROLLBACK",
        )
        .await
        .unwrap();
    client
        .batch_execute(
            "SET slonbase.realtime = off; \
             INSERT INTO slonbase.notes (id, title) VALUES ('sqlnote0000003', 'quiet'); \
             RESET slonbase.realtime",
        )
        .await
        .unwrap();
    stream.expect_none().await;

    // the trigger follows schema changes: a new date field, renamed fields, a renamed table
    let notes = as_admin(&app, &admin, "GET", "/api/collections/notes", None).await;
    let mut fields = notes["fields"].as_array().unwrap().clone();
    for f in fields.iter_mut() {
        if f["name"] == "due" {
            f["name"] = json!("deadline");
        }
    }
    fields.push(json!({ "name": "remind", "type": "date" }));
    as_admin(
        &app,
        &admin,
        "PATCH",
        "/api/collections/notes",
        Some(json!({ "name": "tasks", "fields": fields })),
    )
    .await;
    subscribe(&app, None, &stream.client_id, &["tasks/*"]).await;
    client
        .batch_execute(
            "INSERT INTO slonbase.tasks (id, title, deadline, remind) \
             VALUES ('sqlnote0000004', 'renamed', '2026-01-01 00:00:00Z', '2026-02-03 04:05:06.007Z')",
        )
        .await
        .unwrap();
    let (event, data) = stream.expect().await;
    assert_eq!(event, "tasks/*");
    assert_eq!(data["record"]["collectionName"], "tasks");
    assert_eq!(data["record"]["deadline"], "2026-01-01 00:00:00.000Z");
    assert_eq!(data["record"]["remind"], "2026-02-03 04:05:06.007Z");

    // secrets never reach the outbox
    request(
        &app,
        "POST",
        "/api/collections/people/records",
        &[],
        Some(json!({ "email": "p@example.com", "password": "password-123", "passwordConfirm": "password-123" })),
    )
    .await;
    let leaked: i64 = client
        .query_one(
            "SELECT count(*) FROM _slonbase.events WHERE record ? 'password' OR record ? 'tokenKey'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(leaked, 0);
    let people: i64 = client
        .query_one(
            "SELECT count(*) FROM _slonbase.events e JOIN _slonbase.collections c ON c.id = e.collection_id \
             WHERE c.name = 'people'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(people, 1);
}

/// Subscribe requests that reach another instance than the client's stream (no client
/// affinity at the load balancer) are forwarded to the stream's instance.
#[tokio::test]
async fn subscriptions_reach_the_streams_instance() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, admin, _dir1) = ready_app(&tdb).await;
    as_admin(
        &first,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "items", "fields": [{ "name": "n", "type": "number" }],
            "listRule": "@request.auth.id != ''",
        })),
    )
    .await;

    // alone, an unknown client is refused at once
    let started = std::time::Instant::now();
    assert_eq!(
        subscribe(&first, None, "nope", &["items/*"]).await,
        StatusCode::NOT_FOUND
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "no other instance to wait for"
    );

    let (_dir2, config2) = temp_config();
    let second = new_app(&config2, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    for _ in 0..200 {
        let live: i64 = client
            .query_one("SELECT count(*) FROM _slonbase.instances", &[])
            .await
            .unwrap()
            .get(0);
        if live == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // the stream is on the first instance, its subscriptions are set through the second, with
    // the request's auth (checked by the first)
    let mut stream = Stream::open(&first).await;
    assert_eq!(
        subscribe(&second, Some(&admin), &stream.client_id, &["items/*"]).await,
        StatusCode::NO_CONTENT
    );
    as_admin(
        &second,
        &admin,
        "POST",
        "/api/collections/items/records",
        Some(json!({ "n": 7 })),
    )
    .await;
    let (_, data) = stream.expect().await;
    assert_eq!(data["record"]["n"], 7);

    // the owner's answers come back as they are: another auth is refused there
    let (status, res) = request(
        &second,
        "POST",
        "/api/realtime",
        &[],
        Some(json!({ "clientId": stream.client_id, "subscriptions": ["items/*"] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");

    // an unknown client, with another instance live: refused once it said so
    let started = std::time::Instant::now();
    assert_eq!(
        subscribe(&second, None, "nope", &["items/*"]).await,
        StatusCode::NOT_FOUND
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the other instance answered"
    );
    let left: i64 = client
        .query_one("SELECT count(*) FROM _slonbase.realtime_forwards", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(left, 0, "forwarded requests are removed");

    drop((stream, first, second, client, pool));
    tdb.drop_db().await;
}

/// An OAuth2 redirect that reaches another instance than the popup's realtime client is passed
/// on to the client's instance.
#[tokio::test]
async fn oauth2_redirects_reach_the_streams_instance() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, _admin, _dir1) = ready_app(&tdb).await;
    let (_dir2, config2) = temp_config();
    let second = new_app(&config2, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    // (each instance reports in once its listener listens)
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    for _ in 0..200 {
        let live: i64 = client
            .query_one("SELECT count(*) FROM _slonbase.instances", &[])
            .await
            .unwrap()
            .get(0);
        if live == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let mut stream = Stream::open(&second).await;
    subscribe(&second, None, &stream.client_id, &["@oauth2"]).await;
    let (status, _) = request(
        &first,
        "GET",
        &format!(
            "/api/oauth2-redirect?state={}&code=the-code",
            stream.client_id
        ),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (event, data) = stream.expect().await;
    assert_eq!(event, "@oauth2");
    assert_eq!(
        data,
        json!({ "state": stream.client_id, "code": "the-code", "error": "" })
    );

    drop((stream, first, second, client, pool));
    tdb.drop_db().await;
}

/// Events are checked and rendered several at a time, but each client gets them in order.
#[tokio::test]
async fn keeps_events_in_order() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "items", "listRule": "", "viewRule": "", "createRule": "",
            "updateRule": "", "deleteRule": "",
            "fields": [{ "name": "n", "type": "number" }],
        })),
    )
    .await;
    let mut stream = Stream::open(&app).await;
    let client_id = stream.client_id.clone();
    assert_eq!(
        subscribe(&app, None, &client_id, &["items/*"]).await,
        StatusCode::NO_CONTENT
    );

    let mut expected = Vec::new();
    let mut ids = Vec::new();
    for n in 0..40 {
        let (_, record) = request(
            &app,
            "POST",
            "/api/collections/items/records",
            &[],
            Some(json!({ "n": n })),
        )
        .await;
        let id = record["id"].as_str().unwrap().to_string();
        expected.push(("create".to_string(), id.clone(), n));
        ids.push(id);
    }
    for (n, id) in ids.iter().enumerate() {
        request(
            &app,
            "PATCH",
            &format!("/api/collections/items/records/{id}"),
            &[],
            Some(json!({ "n": n + 100 })),
        )
        .await;
        expected.push(("update".to_string(), id.clone(), n as i64 + 100));
    }
    for (n, id) in ids.iter().enumerate() {
        request(
            &app,
            "DELETE",
            &format!("/api/collections/items/records/{id}"),
            &[],
            None,
        )
        .await;
        expected.push(("delete".to_string(), id.clone(), n as i64 + 100));
    }
    let mut got = Vec::new();
    while got.len() < expected.len() {
        let (event, data) = stream.expect().await;
        assert_eq!(event, "items/*");
        got.push((
            data["action"].as_str().unwrap().to_string(),
            data["record"]["id"].as_str().unwrap().to_string(),
            data["record"]["n"].as_i64().unwrap(),
        ));
    }
    assert_eq!(got, expected);
    stream.expect_none().await;
    drop(stream);
    tdb.drop_db().await;
}

#[tokio::test]
async fn fields_with_nested_paths_and_excerpts() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts", "listRule": "", "viewRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "body", "type": "editor" },
                { "name": "meta", "type": "json" },
            ],
        })),
    )
    .await;
    let mut stream = Stream::open(&app).await;
    let topic = topic_with_options(
        "posts/*",
        json!({ "query": { "fields": "id,body:excerpt(9,true),meta.a" } }),
    );
    subscribe(&app, None, &stream.client_id, &[&topic]).await;
    // a `fields` that can't be parsed sends the record whole, as PocketBase
    let mut whole = Stream::open(&app).await;
    let bad = topic_with_options(
        "posts/*",
        json!({ "query": { "fields": "body:excerpt(0)" } }),
    );
    subscribe(&app, None, &whole.client_id, &[&bad]).await;

    let created = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(
            json!({ "title": "T", "body": "<p>Hello <b>realtime</b> world</p>",
                     "meta": { "a": 1, "b": 2 } }),
        ),
    )
    .await;
    let (_, data) = stream.expect().await;
    assert_eq!(
        data["record"],
        json!({ "id": created["id"], "body": "Hello rea...", "meta": { "a": 1 } })
    );
    let (_, data) = whole.expect().await;
    assert_eq!(data["record"]["title"], "T");
    assert_eq!(data["record"]["body"], "<p>Hello <b>realtime</b> world</p>");
}

/// A transaction that wrote, stayed open while later writes were delivered and then committed
/// (so its event's id is below ids already read) is delivered once, when it commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivers_late_commits_once() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "notes", "listRule": "", "viewRule": "", "createRule": "",
            "fields": [{ "name": "title", "type": "text" }],
        })),
    )
    .await;
    let mut stream = Stream::open(&app).await;
    subscribe(&app, None, &stream.client_id, &["notes/*"]).await;

    let (mut slow, conn) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let tx = slow.transaction().await.unwrap();
    tx.batch_execute("INSERT INTO slonbase.notes (id, title) VALUES ('latecommit0001', 'late')")
        .await
        .unwrap();

    for title in ["one", "two"] {
        request(
            &app,
            "POST",
            "/api/collections/notes/records",
            &[],
            Some(json!({ "title": title })),
        )
        .await;
        let (_, data) = stream.expect().await;
        assert_eq!(data["record"]["title"], title);
    }
    stream.expect_none().await;

    tx.commit().await.unwrap();
    let (_, data) = stream.expect().await;
    assert_eq!(data["record"]["title"], "late");
    stream.expect_none().await;

    // and later writes still arrive (the cursor moved past all of them)
    request(
        &app,
        "POST",
        "/api/collections/notes/records",
        &[],
        Some(json!({ "title": "three" })),
    )
    .await;
    let (_, data) = stream.expect().await;
    assert_eq!(data["record"]["title"], "three");
    stream.expect_none().await;
    drop(slow);
    drop(app);
    tdb.drop_db().await;
}

/// A stream that is already open must follow later changes: a rule that is tightened, and an
/// account whose sessions are ended or that is deleted, stop receiving what they may no longer see.
#[tokio::test]
async fn open_streams_follow_rights_changes() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let users = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "users", "type": "auth", "createRule": "" })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "notes",
            "fields": [
                { "name": "text", "type": "text" },
                { "name": "owner", "type": "relation", "collectionId": users["id"] }
            ],
            "listRule": "owner = @request.auth.id",
            "viewRule": "owner = @request.auth.id"
        })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "open", "fields": [{ "name": "text", "type": "text" }],
            "listRule": "", "viewRule": ""
        })),
    )
    .await;
    let mut accounts = Vec::new();
    for email in ["one@example.com", "two@example.com", "three@example.com"] {
        let (_, user) = request(
            &app,
            "POST",
            "/api/collections/users/records",
            &[],
            Some(json!({ "email": email, "password": "12345678", "passwordConfirm": "12345678" })),
        )
        .await;
        let (_, login) = request(
            &app,
            "POST",
            "/api/collections/users/auth-with-password",
            &[],
            Some(json!({ "identity": email, "password": "12345678" })),
        )
        .await;
        accounts.push((
            user["id"].as_str().unwrap().to_string(),
            login["token"].as_str().unwrap().to_string(),
        ));
    }
    let note = |text: &str, owner: &str| json!({ "text": text, "owner": owner });

    // three signed-in streams on their own notes, and a guest on a public collection
    let mut streams = Vec::new();
    for (_, token) in &accounts {
        let mut stream = Stream::open(&app).await;
        let status = subscribe(&app, Some(token), &stream.client_id, &["notes/*"]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        streams.push(std::mem::replace(&mut stream, Stream::open(&app).await));
    }
    let mut guest = Stream::open(&app).await;
    subscribe(&app, None, &guest.client_id, &["open/*"]).await;
    for (n, (id, _)) in accounts.iter().enumerate() {
        as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/notes/records",
            Some(note(&format!("first {n}"), id)),
        )
        .await;
        let (event, data) = streams[n].expect().await;
        assert_eq!(event, "notes/*");
        assert_eq!(data["record"]["text"], format!("first {n}"));
    }

    // 1. the rule is tightened to superusers only: the open streams stop
    as_admin(
        &app,
        &admin,
        "PATCH",
        "/api/collections/open",
        Some(json!({ "listRule": null, "viewRule": null })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/open/records",
        Some(json!({ "text": "hidden now" })),
    )
    .await;
    guest.expect_none().await;

    // 2. an account's sessions are ended: its open stream stops
    as_admin(
        &app,
        &admin,
        "POST",
        &format!(
            "/api/collections/users/records/{}/revoke-tokens",
            accounts[0].0
        ),
        None,
    )
    .await;
    // 3. an account is deleted: its open stream stops
    as_admin(
        &app,
        &admin,
        "DELETE",
        &format!("/api/collections/users/records/{}", accounts[1].0),
        None,
    )
    .await;
    // 4. the notes rule is tightened for everyone
    for (n, (id, _)) in accounts.iter().enumerate() {
        if n == 1 {
            continue; // deleted: nobody to own a note
        }
        as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/notes/records",
            Some(note(&format!("second {n}"), id)),
        )
        .await;
    }
    streams[0].expect_none().await; // sessions ended
    streams[1].expect_none().await; // deleted
    let (_, data) = streams[2].expect().await; // still valid: still gets its note
    assert_eq!(data["record"]["text"], "second 2");
    as_admin(
        &app,
        &admin,
        "PATCH",
        "/api/collections/notes",
        Some(json!({ "listRule": null, "viewRule": null })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/notes/records",
        Some(note("third", &accounts[2].0)),
    )
    .await;
    streams[2].expect_none().await;

    tdb.drop_db().await;
}

/// Truncating a collection sends one delete event per record, and one for each record that went
/// with it by cascade, to the clients subscribed to them.
#[tokio::test]
async fn truncating_a_collection_sends_every_delete() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let rules = json!({
        "listRule": "", "viewRule": "", "createRule": "", "updateRule": "", "deleteRule": "",
    });
    let mut parents = rules.clone();
    parents["name"] = json!("parents");
    parents["fields"] = json!([{ "name": "n", "type": "number" }]);
    let parents = as_admin(&app, &admin, "POST", "/api/collections", Some(parents)).await;
    let mut children = rules;
    children["name"] = json!("children");
    children["fields"] = json!([{
        "name": "parent", "type": "relation", "collectionId": parents["id"], "cascadeDelete": true,
    }]);
    as_admin(&app, &admin, "POST", "/api/collections", Some(children)).await;

    let mut parent_ids = std::collections::BTreeSet::new();
    let mut child_ids = std::collections::BTreeSet::new();
    for n in 0..300 {
        let (status, parent) = request(
            &app,
            "POST",
            "/api/collections/parents/records",
            &[],
            Some(json!({ "n": n })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{parent}");
        let id = parent["id"].as_str().unwrap().to_string();
        if n % 3 == 0 {
            let (status, child) = request(
                &app,
                "POST",
                "/api/collections/children/records",
                &[],
                Some(json!({ "parent": id })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{child}");
            child_ids.insert(child["id"].as_str().unwrap().to_string());
        }
        parent_ids.insert(id);
    }

    let mut stream = Stream::open(&app).await;
    let client_id = stream.client_id.clone();
    assert_eq!(
        subscribe(&app, None, &client_id, &["parents/*", "children/*"]).await,
        StatusCode::NO_CONTENT
    );
    // (what was created a moment ago may still be on its way)
    while stream.next(Duration::from_millis(1500)).await.is_some() {}
    as_admin(
        &app,
        &admin,
        "DELETE",
        "/api/collections/parents/truncate",
        None,
    )
    .await;

    let mut deleted_parents = std::collections::BTreeSet::new();
    let mut deleted_children = std::collections::BTreeSet::new();
    while let Some((event, data)) = stream.next(Duration::from_secs(3)).await {
        let id = data["record"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert_eq!(data["action"], "delete", "{event}: {data}");
        match event.split('/').next() {
            Some("parents") => deleted_parents.insert(id),
            Some("children") => deleted_children.insert(id),
            other => panic!("an event for {other:?}"),
        };
    }
    assert_eq!(deleted_parents, parent_ids, "a delete event per record");
    assert_eq!(
        deleted_children, child_ids,
        "and one per record that went with them"
    );
    tdb.drop_db().await;
}

/// What a stream is held to is the session it opened with, as it is now: an API key that is
/// deleted stops its stream, two sessions of one account are each checked against their own
/// token key, and what a rule reads of the account (its role, say) is the account as it is now.
#[tokio::test]
async fn open_streams_end_with_their_credential() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let users = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "users", "type": "auth", "createRule": "",
            "fields": [{ "name": "level", "type": "text" }]
        })),
    )
    .await;
    assert!(users["id"].is_string(), "{users}");
    for (name, rule) in [
        ("signed", "@request.auth.id != ''"),
        ("levelled", "@request.auth.level = 'a'"),
    ] {
        as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections",
            Some(json!({
                "name": name, "fields": [{ "name": "text", "type": "text" }],
                "listRule": rule, "viewRule": rule
            })),
        )
        .await;
    }
    let (_, user) = request(
        &app,
        "POST",
        "/api/collections/users/records",
        &[],
        Some(json!({
            "email": "one@example.com", "password": "12345678", "passwordConfirm": "12345678"
        })),
    )
    .await;
    let user_id = user["id"].as_str().unwrap().to_string();
    let login = || async {
        let (_, login) = request(
            &app,
            "POST",
            "/api/collections/users/auth-with-password",
            &[],
            Some(json!({ "identity": "one@example.com", "password": "12345678" })),
        )
        .await;
        login["token"].as_str().unwrap().to_string()
    };
    let post = |collection: &'static str, text: &'static str| {
        let (app, admin) = (app.clone(), admin.clone());
        async move {
            as_admin(
                &app,
                &admin,
                "POST",
                &format!("/api/collections/{collection}/records"),
                Some(json!({ "text": text })),
            )
            .await;
        }
    };

    // an API key: its stream stops when the key is deleted
    let key = as_admin(
        &app,
        &admin,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "stream", "role": "owner" })),
    )
    .await;
    let secret = key["key"].as_str().unwrap().to_string();
    let mut by_key = Stream::open(&app).await;
    let status = subscribe(&app, Some(&secret), &by_key.client_id, &["signed/*"]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    post("signed", "with the key").await;
    assert_eq!(by_key.expect().await.1["record"]["text"], "with the key");
    as_admin(
        &app,
        &admin,
        "DELETE",
        &format!("/api/team/keys/{}", key["id"].as_str().unwrap()),
        None,
    )
    .await;
    post("signed", "after the key").await;
    by_key.expect_none().await;

    // two sessions of one account: ending the older leaves the newer
    let old_token = login().await;
    let mut old = Stream::open(&app).await;
    subscribe(&app, Some(&old_token), &old.client_id, &["signed/*"]).await;
    as_admin(
        &app,
        &admin,
        "POST",
        &format!("/api/collections/users/records/{user_id}/revoke-tokens"),
        None,
    )
    .await;
    let new_token = login().await;
    let mut new = Stream::open(&app).await;
    subscribe(&app, Some(&new_token), &new.client_id, &["signed/*"]).await;
    post("signed", "after the sessions ended").await;
    assert_eq!(
        new.expect().await.1["record"]["text"],
        "after the sessions ended"
    );
    old.expect_none().await;

    // what a rule reads of the account is the account as it is now
    as_admin(
        &app,
        &admin,
        "PATCH",
        &format!("/api/collections/users/records/{user_id}"),
        Some(json!({ "level": "a" })),
    )
    .await;
    let mut levelled = Stream::open(&app).await;
    subscribe(&app, Some(&new_token), &levelled.client_id, &["levelled/*"]).await;
    post("levelled", "level a").await;
    assert_eq!(levelled.expect().await.1["record"]["text"], "level a");
    as_admin(
        &app,
        &admin,
        "PATCH",
        &format!("/api/collections/users/records/{user_id}"),
        Some(json!({ "level": "b" })),
    )
    .await;
    post("levelled", "level b").await;
    levelled.expect_none().await;

    // a change of the account's collection while a stream is open (a field removed, here) doesn't
    // leave the stream unchecked: the session is read with the collection as it is now
    let fresh_token = login().await;
    let mut kept = Stream::open(&app).await;
    subscribe(&app, Some(&fresh_token), &kept.client_id, &["signed/*"]).await;
    let current = as_admin(&app, &admin, "GET", "/api/collections/users", None).await;
    let without_level: Vec<Value> = current["fields"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["name"] != "level")
        .cloned()
        .collect();
    let changed = as_admin(
        &app,
        &admin,
        "PATCH",
        "/api/collections/users",
        Some(json!({ "fields": without_level })),
    )
    .await;
    assert!(changed["id"].is_string(), "{changed}");
    post("signed", "collection changed").await;
    assert_eq!(
        kept.expect().await.1["record"]["text"],
        "collection changed"
    );
    as_admin(
        &app,
        &admin,
        "POST",
        &format!("/api/collections/users/records/{user_id}/revoke-tokens"),
        None,
    )
    .await;
    post("signed", "after the revoke").await;
    kept.expect_none().await;

    tdb.drop_db().await;
}

/// The connection cap and the default timeouts are off unless set (`server.realtime_*`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_limits_are_off_unless_set() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let open = |app: &Arc<App>| {
        let app = app.clone();
        async move {
            server::router(app)
                .oneshot(Request::get("/api/realtime").body(Body::empty()).unwrap())
                .await
                .unwrap()
        }
    };

    // nothing set: no limit
    let (app, _token, _dir) = ready_app(&tdb).await;
    let mut open_streams = Vec::new();
    for _ in 0..5 {
        let res = open(&app).await;
        assert_eq!(res.status(), StatusCode::OK);
        open_streams.push(res);
    }
    drop((open_streams, app));
    tdb.drop_db().await;

    // two at most: the third is refused, and a closed one makes room
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) =
        ready_app_with_file(&tdb, "[server]\nrealtime_max_connections = 2\n").await;
    let first = open(&app).await;
    let second = open(&app).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(second.status(), StatusCode::OK);
    let refused = open(&app).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    drop(first);
    let mut again = None;
    for _ in 0..50 {
        let res = open(&app).await;
        if res.status() == StatusCode::OK {
            again = Some(res);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(again.is_some(), "a closed stream should make room");
    drop((second, again, app));
    tdb.drop_db().await;

    // a default maximum duration ends the stream by itself
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) =
        ready_app_with_file(&tdb, "[server]\nrealtime_max_timeout_seconds = 1\n").await;
    let res = open(&app).await;
    assert_eq!(res.status(), StatusCode::OK);
    let mut stream = Stream {
        body: res.into_body(),
        buffer: String::new(),
        client_id: String::new(),
        id: None,
    };
    let (event, _) = stream
        .next(Duration::from_secs(5))
        .await
        .expect("PB_CONNECT");
    assert_eq!(event, "PB_CONNECT");
    assert!(
        stream.next(Duration::from_secs(10)).await.is_none(),
        "the stream should have ended after its maximum duration"
    );
    drop(app);
    tdb.drop_db().await;
}

/// `server.realtime_max_connections_per_ip` counts the client's address (behind a proxy, the one
/// it forwards), so one address can't fill the stream slots of the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connections_are_limited_per_address() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_with_file(&tdb, "[server]\nrealtime_max_connections_per_ip = 1\n").await;
    // (a request in these tests has no socket, so the address comes from the proxy header)
    as_admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "trustedProxy": { "headers": ["X-Forwarded-For"] } })),
    )
    .await;
    let open = |ip: &'static str| {
        let app = app.clone();
        async move {
            server::router(app)
                .oneshot(
                    Request::get("/api/realtime")
                        .header("x-forwarded-for", ip)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        }
    };
    let first = open("203.0.113.1").await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        open("203.0.113.1").await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    let other = open("203.0.113.2").await;
    assert_eq!(other.status(), StatusCode::OK);
    drop((first, other, app));
    tdb.drop_db().await;
}

/// What an event may have expanded is far below what a request may: a subscription that asks
/// for more is sent its events without `expand` (and is not charged for it again).
#[tokio::test]
async fn a_subscription_cannot_make_every_event_pay_for_a_huge_expand() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "id": "pbc_people000001", "name": "people", "listRule": "", "viewRule": "",
            "fields": [{ "name": "name", "type": "text" }],
        })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts", "listRule": "", "viewRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "author", "type": "relation", "collectionId": "pbc_people000001", "maxSelect": 1 },
            ],
        })),
    )
    .await;
    let person = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "name": "p" })),
    )
    .await;
    let author = person["id"].as_str().unwrap().to_string();
    for i in 0..60 {
        as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": format!("t{i}"), "author": author })),
        )
        .await;
    }
    let path = "author.posts_via_author.author.posts_via_author";
    let mut heavy = Stream::open(&app).await;
    let topic = topic_with_options("posts/*", json!({ "query": { "expand": path } }));
    subscribe(&app, None, &heavy.client_id, &[&topic]).await;
    let mut light = Stream::open(&app).await;
    let topic = topic_with_options("posts/*", json!({ "query": { "expand": "author" } }));
    subscribe(&app, None, &light.client_id, &[&topic]).await;
    // more relations than an event may name: no `expand`, not the first few of them
    let mut wide = Stream::open(&app).await;
    let names: Vec<String> = std::iter::once("author".to_string())
        .chain((0..8).map(|i| format!("r{i}")))
        .collect();
    let topic = topic_with_options("posts/*", json!({ "query": { "expand": names.join(",") } }));
    subscribe(&app, None, &wide.client_id, &[&topic]).await;

    // the same expand is fine for a request (it is far below its budget)
    let one = as_admin(
        &app,
        &admin,
        "GET",
        &format!("/api/collections/posts/records?perPage=1&expand={path}"),
        None,
    )
    .await;
    assert!(one["items"][0]["expand"]["author"].is_object(), "{one}");

    for i in 0..2 {
        let created = as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": format!("n{i}"), "author": author })),
        )
        .await;
        // the heavy subscription still gets every event, without what it asked for too much of
        let data = loop {
            // (events of the writes above may still be on their way)
            let (_, data) = heavy.expect().await;
            if data["record"]["id"] == created["id"] {
                break data;
            }
        };
        assert!(data["record"].get("expand").is_none(), "{data}");
        let data = loop {
            let (_, data) = wide.expect().await;
            if data["record"]["id"] == created["id"] {
                break data;
            }
        };
        assert!(data["record"].get("expand").is_none(), "wide: {data}");
        // and an ordinary expand is still done
        let data = loop {
            let (_, data) = light.expect().await;
            if data["record"]["id"] == created["id"] {
                break data;
            }
        };
        assert_eq!(data["record"]["expand"]["author"]["id"], json!(author));
    }
}

#[tokio::test]
async fn a_refused_expand_is_remembered_for_its_own_topic_only() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "id": "pbc_people000001", "name": "people", "listRule": "", "viewRule": "",
            "fields": [{ "name": "name", "type": "text" }],
        })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts", "listRule": "", "viewRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "author", "type": "relation", "collectionId": "pbc_people000001", "maxSelect": 1 },
            ],
        })),
    )
    .await;
    let person = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "name": "p" })),
    )
    .await;
    let author = person["id"].as_str().unwrap().to_string();
    for i in 0..60 {
        as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": format!("t{i}"), "author": author })),
        )
        .await;
    }
    let other = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "name": "q" })),
    )
    .await;
    let small = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "small", "author": other["id"] })),
    )
    .await;
    let big = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "big", "author": author })),
    )
    .await;
    let options =
        json!({ "query": { "expand": "author.posts_via_author.author.posts_via_author" } });
    let topics = [
        topic_with_options(
            &format!("posts/{}", big["id"].as_str().unwrap()),
            options.clone(),
        ),
        topic_with_options(&format!("posts/{}", small["id"].as_str().unwrap()), options),
    ];
    let mut client = Stream::open(&app).await;
    subscribe(&app, None, &client.client_id, &[&topics[0], &topics[1]]).await;
    for i in 0..3 {
        for (record, expanded) in [(&big, false), (&small, true)] {
            let id = record["id"].as_str().unwrap();
            as_admin(
                &app,
                &admin,
                "PATCH",
                &format!("/api/collections/posts/records/{id}"),
                Some(json!({ "title": format!("v{i}") })),
            )
            .await;
            let data = loop {
                let (_, data) = client.expect().await;
                if data["record"]["id"] == json!(id)
                    && data["record"]["title"] == json!(format!("v{i}"))
                {
                    break data;
                }
            };
            // the topic for the record with a huge `expand` is refused, the other is not
            assert_eq!(
                data["record"].get("expand").is_some(),
                expanded,
                "{i}: {data}"
            );
        }
    }
}

#[tokio::test]
async fn a_heavy_topic_is_refused_for_itself_whatever_the_client_has_other_topics() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "id": "pbc_people000001", "name": "people", "listRule": "", "viewRule": "",
            "fields": [{ "name": "name", "type": "text" }],
        })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts", "listRule": "", "viewRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "author", "type": "relation", "collectionId": "pbc_people000001", "maxSelect": 1 },
            ],
        })),
    )
    .await;
    let person = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "name": "p" })),
    )
    .await;
    let author = person["id"].as_str().unwrap().to_string();
    for i in 0..60 {
        as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": format!("t{i}"), "author": author })),
        )
        .await;
    }
    let heavy = topic_with_options(
        "posts/*",
        json!({ "query": {
            "expand": "author.posts_via_author.author.posts_via_author",
            "filter": "title != 'h'",
        } }),
    );
    let cheap = [
        topic_with_options(
            "posts/*",
            json!({ "query": { "expand": "author", "filter": "title != 'a'" } }),
        ),
        topic_with_options(
            "posts/*",
            json!({ "query": { "expand": "author", "filter": "title != 'b'" } }),
        ),
    ];
    let mut client = Stream::open(&app).await;
    subscribe(
        &app,
        None,
        &client.client_id,
        &[&cheap[0], &heavy, &cheap[1]],
    )
    .await;
    for i in 0..2 {
        let created = as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": format!("n{i}"), "author": author })),
        )
        .await;
        let mut seen = 0;
        while seen < 3 {
            let (event, data) = client.expect().await;
            if data["record"]["id"] != created["id"] {
                continue; // (an event of the writes above)
            }
            seen += 1;
            // the heavy one goes without: what it asks for is refused for itself. Until that
            // is remembered (the first event) it ends the client's expands for the event, so
            // the topics rendered after it go without too; from then on it is skipped at once
            // and the others keep theirs
            if event == heavy {
                assert!(data["record"].get("expand").is_none(), "{event}: {data}");
            } else if i > 0 {
                assert!(data["record"].get("expand").is_some(), "{event}: {data}");
            }
        }
    }
}

/// The bound on what an event expands is a client's, not a topic's: a client's topics share it,
/// and what was refused is remembered when it subscribes again.
#[tokio::test]
async fn a_client_cannot_get_around_the_expand_bound_with_more_topics() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "id": "pbc_people000001", "name": "people", "listRule": "", "viewRule": "",
            "fields": [{ "name": "name", "type": "text" }],
        })),
    )
    .await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts", "listRule": "", "viewRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "author", "type": "relation", "collectionId": "pbc_people000001", "maxSelect": 1 },
            ],
        })),
    )
    .await;
    let person = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "name": "p" })),
    )
    .await;
    let author = person["id"].as_str().unwrap().to_string();
    for i in 0..60 {
        as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": format!("t{i}"), "author": author })),
        )
        .await;
    }
    // each topic is cheap alone (about 120 records for an event) but 40 of them are not
    let topics: Vec<String> = (0..40)
        .map(|i| {
            topic_with_options(
                "posts/*",
                json!({ "query": {
                    "expand": "author.posts_via_author",
                    "filter": format!("title != 'none{i}'"),
                } }),
            )
        })
        .collect();
    let refs: Vec<&str> = topics.iter().map(String::as_str).collect();
    let mut many = Stream::open(&app).await;
    subscribe(&app, None, &many.client_id, &refs).await;
    // another client with one such topic is not affected by it
    let mut other = Stream::open(&app).await;
    subscribe(&app, None, &other.client_id, &[&topics[0]]).await;

    let created = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "n0", "author": author })),
    )
    .await;
    let (mut with, mut without) = (0, 0);
    while with + without < topics.len() {
        let (_, data) = many.expect().await;
        if data["record"]["id"] != created["id"] {
            continue; // (an event of the writes above)
        }
        if data["record"].get("expand").is_some() {
            with += 1;
        } else {
            without += 1;
        }
    }
    assert!(with > 0, "the first topics are expanded");
    assert!(without > 0, "the client's budget is used up: {with} with");
    let data = loop {
        let (_, data) = other.expect().await;
        if data["record"]["id"] == created["id"] {
            break data;
        }
    };
    assert!(data["record"]["expand"]["author"].is_object(), "{data}");

    // a heavy topic that is refused for itself stays refused when the client subscribes again
    let heavy = topic_with_options(
        "posts/*",
        json!({ "query": { "expand": "author.posts_via_author.author.posts_via_author" } }),
    );
    let mut heavy_stream = Stream::open(&app).await;
    for _ in 0..2 {
        subscribe(&app, None, &heavy_stream.client_id, &[&heavy]).await;
        let created = as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": "again", "author": author })),
        )
        .await;
        let data = loop {
            let (_, data) = heavy_stream.expect().await;
            if data["record"]["id"] == created["id"] {
                break data;
            }
        };
        assert!(data["record"].get("expand").is_none(), "{data}");
    }
}

/// Delivery lags the commit: a topic subscribed in between doesn't get the earlier write, and a
/// topic the client already had still does.
#[tokio::test]
async fn a_new_subscription_gets_nothing_written_before_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &headers,
        Some(json!({ "name": "posts", "listRule": "", "viewRule": "", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let mut stream = Stream::open(&app).await;
    let client_id = stream.client_id.clone();
    let subscribe = async |topics: Value| {
        let body = json!({ "clientId": client_id, "subscriptions": topics });
        let (status, res) = request(&app, "POST", "/api/realtime", &[], Some(body)).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    };
    subscribe(json!(["posts/*"])).await;

    let held = app.core().unwrap().realtime.hold_delivery().await;
    let (status, post) = request(
        &app,
        "POST",
        "/api/collections/posts/records",
        &headers,
        Some(json!({ "title": "before" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{post}");
    let id = post["id"].as_str().unwrap().to_string();
    subscribe(json!(["posts/*", format!("posts/{id}")])).await;
    drop(held);

    let (event, data) = stream.next(Duration::from_secs(5)).await.expect("an event");
    assert_eq!(
        (event.as_str(), &data["action"]),
        ("posts/*", &json!("create"))
    );
    assert!(
        stream.next(Duration::from_millis(700)).await.is_none(),
        "the new topic got the earlier write"
    );

    let (status, res) = request(
        &app,
        "PATCH",
        &format!("/api/collections/posts/records/{id}"),
        &headers,
        Some(json!({ "title": "after" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let mut events = Vec::new();
    for _ in 0..2 {
        let (event, data) = stream.next(Duration::from_secs(5)).await.expect("an event");
        assert_eq!(data["action"], "update");
        events.push(event);
    }
    events.sort();
    assert_eq!(events, ["posts/*".to_string(), format!("posts/{id}")]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn realtime_is_its_own_context() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    for (name, rule) in [
        ("listed", "@request.context != \"realtime\""),
        ("streamed", "@request.context = \"realtime\""),
    ] {
        let body = json!({ "name": name, "listRule": rule, "viewRule": rule });
        let (status, res) = request(&app, "POST", "/api/collections", &headers, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let mut stream = Stream::open(&app).await;
    let body = json!({
        "clientId": stream.client_id, "subscriptions": ["listed/*", "streamed/*"]
    });
    let (status, res) = request(&app, "POST", "/api/realtime", &[], Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    for name in ["listed", "streamed"] {
        let uri = format!("/api/collections/{name}/records");
        let (status, res) = request(&app, "POST", &uri, &headers, Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let (event, data) = stream.next(Duration::from_secs(5)).await.expect("an event");
    assert_eq!(event, "streamed/*", "{data}");
    assert!(stream.next(Duration::from_millis(700)).await.is_none());

    // a plain request is the other way around
    for (name, total) in [("listed", 1), ("streamed", 0)] {
        let uri = format!("/api/collections/{name}/records");
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["totalItems"], total, "{name}");
    }

    tdb.drop_db().await;
}

/// A new user of the `users` collection: its id and token.
async fn signed_up(app: &Arc<App>, admin: &str, email: &str) -> (String, String) {
    let body = json!({ "email": email, "password": "secret1234", "passwordConfirm": "secret1234" });
    let uri = "/api/collections/users/records";
    let made = as_admin(app, admin, "POST", uri, Some(body)).await;
    let body = json!({ "identity": email, "password": "secret1234" });
    let uri = "/api/collections/users/auth-with-password";
    let (status, res) = request(app, "POST", uri, &[], Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = made["id"].as_str().unwrap().to_string();
    (id, res["token"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn custom_topics_reach_those_their_rule_lets_in() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let topics = json!({ "realtime": { "topics": [
        { "name": "news", "rule": "" },
        { "name": "members", "rule": "@request.auth.id != \"\"" },
        { "name": "user-*", "rule": "@request.auth.id = @request.query.match" },
    ] } });
    as_admin(&app, &admin, "PATCH", "/api/settings", Some(topics)).await;
    let users = json!({ "name": "users", "type": "auth" });
    as_admin(&app, &admin, "POST", "/api/collections", Some(users)).await;
    let (ann, ann_token) = signed_up(&app, &admin, "ann@example.com").await;

    let mut guest = Stream::open(&app).await;
    let mut user = Stream::open(&app).await;
    let mut boss = Stream::open(&app).await;
    let own = format!("custom/user-{ann}");
    // an option of the client's can't stand in for what the rule reads
    let spoofed = topic_with_options(&own, json!({ "query": { "match": "", "topic": "news" } }));
    subscribe(
        &app,
        None,
        &guest.client_id,
        &["custom/news", "custom/members", &spoofed],
    )
    .await;
    let all = [
        "custom/news",
        "custom/members",
        "custom/unlisted",
        own.as_str(),
    ];
    subscribe(&app, Some(&ann_token), &user.client_id, &all).await;
    subscribe(&app, Some(&admin), &boss.client_id, &["custom/unlisted"]).await;

    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    let publish = async |topic: &str, data: Value| {
        client
            .execute("SELECT _slonbase.publish($1, $2)", &[&topic, &data])
            .await
            .unwrap();
    };
    publish("news", json!({ "n": 1 })).await;
    assert_eq!(
        guest.expect().await,
        ("custom/news".into(), json!({ "n": 1 }))
    );
    assert_eq!(
        user.expect().await,
        ("custom/news".into(), json!({ "n": 1 }))
    );
    publish("members", json!("hi")).await;
    assert_eq!(user.expect().await, ("custom/members".into(), json!("hi")));
    publish(&format!("user-{ann}"), json!(2)).await;
    assert_eq!(user.expect().await, (own.clone(), json!(2)));
    publish("unlisted", json!(3)).await;
    assert_eq!(boss.expect().await, ("custom/unlisted".into(), json!(3)));
    guest.expect_none().await;
    user.expect_none().await;

    // nothing is sent for what is rolled back, and a bad topic is refused
    client
        .batch_execute("BEGIN; SELECT _slonbase.publish('news', '1'); ROLLBACK")
        .await
        .unwrap();
    assert!(
        client
            .execute("SELECT _slonbase.publish('a/b')", &[])
            .await
            .is_err()
    );
    guest.expect_none().await;

    let auth = format!("Bearer {admin}");
    let headers = [("authorization", auth.as_str())];
    for topics in [
        json!([{ "name": "a/b" }]),
        json!([{ "name": "a" }, { "name": "a" }]),
        json!([{ "name": "a", "rule": "nope = 1" }]),
    ] {
        let body = json!({ "realtime": { "topics": topics } });
        let (status, res) = request(&app, "PATCH", "/api/settings", &headers, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    }
    drop(client);
    tdb.drop_db().await;
}

/// A subscription's filter is checked against the places as stored, and the event writes
/// their coordinates as a read does.
#[tokio::test]
async fn geographies_are_filtered_as_stored() {
    let Some(tdb) = TestDb::create_with_extension("postgis").await else {
        eprintln!("no PostGIS, skipping");
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let shapes = json!({
        "name": "shapes", "listRule": "",
        "fields": [ { "name": "name", "type": "text" }, { "name": "area", "type": "geography" } ],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(shapes)).await;
    let mut all = Stream::open(&app).await;
    let mut at_one = Stream::open(&app).await;
    subscribe(&app, None, &all.client_id, &["shapes/*"]).await;
    let filter = r#"geoDWithin(area, '{"type":"Point","coordinates":[1,0]}', 0) = true"#;
    let topic = topic_with_options("shapes/*", json!({ "query": { "filter": filter } }));
    subscribe(&app, None, &at_one.client_id, &[&topic]).await;

    let uri = "/api/collections/shapes/records";
    let point = |lon: f64, lat: f64| json!({ "type": "Point", "coordinates": [lon, lat] });
    // (a read writes 1.0000000004 as 1, but it isn't at 1)
    let body = json!({ "name": "beside", "area": point(1.0000000004, 0.0) });
    let beside = as_admin(&app, &admin, "POST", uri, Some(body)).await;
    let written = json!({ "type": "Point", "coordinates": [1, 0] });
    assert_eq!(beside["area"], written, "{beside}");
    let (_, data) = all.expect().await;
    assert_eq!(data["record"]["area"], beside["area"], "{data}");
    at_one.expect_none().await;

    let body = json!({ "name": "on", "area": point(1.0, 0.0) });
    as_admin(&app, &admin, "POST", uri, Some(body)).await;
    let (_, data) = at_one.expect().await;
    assert_eq!(data["record"]["name"], "on", "{data}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_collection_called_custom_keeps_its_record_topics() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let topics = json!({ "realtime": { "topics": [{ "name": "*", "rule": "" }] } });
    as_admin(&app, &admin, "PATCH", "/api/settings", Some(topics)).await;
    let custom = json!({
        "name": "custom", "listRule": "", "viewRule": "",
        "fields": [{ "name": "title", "type": "text" }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(custom)).await;
    let uri = "/api/collections/custom/records";
    let made = as_admin(&app, &admin, "POST", uri, Some(json!({ "title": "a" }))).await;
    let id = made["id"].as_str().unwrap().to_string();

    let mut stream = Stream::open(&app).await;
    let record_topic = format!("custom/{id}");
    subscribe(&app, None, &stream.client_id, &[&record_topic]).await;

    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    client
        .execute(
            "SELECT _slonbase.publish($1, '{\"not\": \"a record\"}')",
            &[&id],
        )
        .await
        .unwrap();
    stream.expect_none().await;

    // the record's own changes still arrive
    let uri = format!("/api/collections/custom/records/{id}");
    as_admin(&app, &admin, "PATCH", &uri, Some(json!({ "title": "b" }))).await;
    let (event, data) = stream.expect().await;
    assert_eq!(event, record_topic);
    assert_eq!(data["action"], "update", "{data}");
    assert_eq!(data["record"]["title"], "b", "{data}");
    drop(client);
    tdb.drop_db().await;
}

/// A TCP relay to the database that notes the statements its clients run: each is executed and
/// ends with a `Sync` (or is one simple `Query`), and the client waits for its answer. (Preparing
/// a statement, on its first use on a connection, isn't counted: how often that happens depends
/// on which pooled connections a task gets.)
struct CountingRelay {
    address: std::net::SocketAddr,
    /// The statements run.
    round_trips: Arc<std::sync::Mutex<Vec<String>>>,
}

impl CountingRelay {
    async fn start(url: &str) -> Self {
        let config: tokio_postgres::Config = url.parse().unwrap();
        let port = config.get_ports()[0];
        let host = match &config.get_hosts()[0] {
            tokio_postgres::config::Host::Tcp(host) => host.clone(),
            other => panic!("a TCP host is needed: {other:?}"),
        };
        let mut target = None;
        for address in tokio::net::lookup_host((host.as_str(), port))
            .await
            .unwrap()
        {
            if tokio::net::TcpStream::connect(address).await.is_ok() {
                target = Some(address);
                break;
            }
        }
        let target = target.expect("no address of the database host answers");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let round_trips = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = round_trips.clone();
        tokio::spawn(async move {
            while let Ok((from, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let Ok(onward) = tokio::net::TcpStream::connect(target).await else {
                        return;
                    };
                    let (mut from_read, mut from_write) = from.into_split();
                    let (mut onward_read, mut onward_write) = onward.into_split();
                    tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut onward_read, &mut from_write).await;
                    });
                    let mut messages = FrontendMessages::default();
                    let mut chunk = [0u8; 16 * 1024];
                    loop {
                        let n = match from_read.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        if onward_write.write_all(&chunk[..n]).await.is_err() {
                            return;
                        }
                        let done = messages.feed(&chunk[..n]);
                        log.lock().unwrap().extend(done);
                    }
                });
            }
        });
        Self {
            address,
            round_trips,
        }
    }

    /// The statements run since the last call.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.round_trips.lock().unwrap())
    }
}

/// Reads what a client sends PostgreSQL, for the statements it waits on.
#[derive(Default)]
struct FrontendMessages {
    pending: Vec<u8>,
    started: bool,
    /// The prepared statements, by name.
    prepared: std::collections::HashMap<String, String>,
    /// The statement of the round trip in progress.
    current: Option<String>,
    /// Whether the round trip in progress executes it (rather than only preparing it).
    executed: bool,
}

impl FrontendMessages {
    /// Takes in what was sent; returns the statements it ran.
    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        fn text(bytes: &[u8]) -> (String, &[u8]) {
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            let rest = bytes.get(end + 1..).unwrap_or_default();
            (String::from_utf8_lossy(&bytes[..end]).into_owned(), rest)
        }
        self.pending.extend_from_slice(bytes);
        let mut done = Vec::new();
        loop {
            // before the startup message: untyped messages (an SSL request, then the startup)
            let at = usize::from(self.started);
            if self.pending.len() < at + 4 {
                break;
            }
            let length = u32::from_be_bytes(self.pending[at..at + 4].try_into().unwrap()) as usize;
            if self.pending.len() < at + length {
                break;
            }
            let message: Vec<u8> = self.pending.drain(..at + length).collect();
            if !self.started {
                let code = u32::from_be_bytes(message[4..8].try_into().unwrap());
                self.started = !matches!(code, 80_877_103 | 80_877_104);
                continue;
            }
            let body = &message[5..];
            match message[0] {
                b'P' => {
                    let (name, rest) = text(body);
                    let (query, _) = text(rest);
                    self.prepared.insert(name, query.clone());
                    self.current = Some(query);
                }
                b'B' => {
                    let (_portal, rest) = text(body);
                    let (name, _) = text(rest);
                    let query = self.prepared.get(&name).cloned().unwrap_or(name);
                    self.current = Some(query);
                }
                b'E' => self.executed = true,
                b'Q' => done.push(text(body).0),
                b'S' => {
                    let current = self.current.take().unwrap_or_default();
                    if std::mem::take(&mut self.executed) {
                        done.push(current);
                    }
                }
                _ => {}
            }
        }
        done
    }
}

/// `url` with its host and port replaced by `address`, unencrypted (so that it can be read).
fn url_through(url: &str, address: std::net::SocketAddr) -> String {
    let (scheme, rest) = url.split_once("://").expect("a url with a scheme");
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let credentials = authority.rfind('@').map_or("", |at| &authority[..=at]);
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    let mut query: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && !p.starts_with("sslmode="))
        .collect();
    query.push("sslmode=disable");
    format!(
        "{scheme}://{credentials}{address}{path}?{}",
        query.join("&")
    )
}

/// What delivering an event costs the database doesn't grow with its subscribers: their
/// accounts are read together, and the guests' `expand` is rendered once for all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delivery_round_trips_dont_grow_with_subscribers() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let relay = CountingRelay::start(&tdb.url).await;
    let through = tdb.through(url_through(&tdb.url, relay.address));
    let (app, admin, _dir) = ready_app(&through).await;
    let users = json!({ "name": "users", "type": "auth", "listRule": "", "viewRule": "" });
    let users = as_admin(&app, &admin, "POST", "/api/collections", Some(users)).await;
    let messages = json!({
        "name": "messages", "listRule": "", "viewRule": "",
        "fields": [
            { "name": "text", "type": "text" },
            { "name": "author", "type": "relation", "collectionId": users["id"] },
        ],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(messages)).await;

    const SIGNED_IN: usize = 30;
    const GUESTS: usize = 20;
    const EVENTS: usize = 4;
    let mut author = String::new();
    let mut streams = Vec::new();
    for n in 0..SIGNED_IN {
        let body = json!({
            "email": format!("u{n}@example.com"),
            "password": "secret1234", "passwordConfirm": "secret1234",
        });
        let user = as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/users/records",
            Some(body),
        )
        .await;
        let id = user["id"].as_str().unwrap();
        let uri = format!("/api/collections/users/impersonate/{id}");
        let token = as_admin(&app, &admin, "POST", &uri, Some(json!({}))).await;
        let token = token["token"].as_str().unwrap();
        let stream = Stream::open(&app).await;
        let status = subscribe(&app, Some(token), &stream.client_id, &["messages/*"]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        streams.push((stream, false));
        author = id.to_string();
    }
    let expanded = topic_with_options("messages/*", json!({ "query": { "expand": "author" } }));
    for _ in 0..GUESTS {
        let stream = Stream::open(&app).await;
        subscribe(&app, None, &stream.client_id, &[&expanded]).await;
        streams.push((stream, true));
    }

    let core = app.core().unwrap();
    let held = core.realtime.hold_delivery().await;
    for n in 0..EVENTS {
        let body = json!({ "text": format!("m{n}"), "author": author });
        as_admin(
            &app,
            &admin,
            "POST",
            "/api/collections/messages/records",
            Some(body),
        )
        .await;
    }
    // (the poller has read them, and they wait for the delivery)
    tokio::time::sleep(Duration::from_millis(1500)).await;
    relay.take();
    drop(held);
    for (stream, guest) in &mut streams {
        for n in 0..EVENTS {
            let (_, data) = stream.expect().await;
            assert_eq!(data["record"]["text"], format!("m{n}"), "in order");
            if *guest {
                assert_eq!(data["record"]["expand"]["author"]["id"], author, "{data}");
            }
        }
    }
    // what delivery ran (the background tasks, which read the events, write logs and look for
    // automations, use the same connections): the subscribers' accounts and the guests' `expand`
    // read `users`, and the access checks select from the event's record
    let delivery: Vec<String> = relay
        .take()
        .into_iter()
        .filter(|s| s.contains("slonbase.\"users\"") || s.contains(" FROM (SELECT "))
        .collect();
    // each kind was seen (a relay that missed the statements would count none)
    let count = |what: &str| delivery.iter().filter(|s| s.contains(what)).count();
    let accounts = count("= ANY($1::text[])");
    let checks = count(" FROM (SELECT ");
    let expands = delivery.len() - accounts - checks;
    assert!(
        accounts >= EVENTS && checks >= EVENTS && expands >= EVENTS,
        "{accounts} account reads, {checks} access checks, {expands} expands: {delivery:#?}"
    );
    // per event: the accounts (one auth collection), the access checks (one chunk) and the
    // guests' shared `expand` (it was one per subscriber)
    let bound = EVENTS * 3 + 4;
    assert!(
        delivery.len() <= bound,
        "{} statements to deliver {EVENTS} events to {} subscribers (at most {bound}): {delivery:#?}",
        delivery.len(),
        SIGNED_IN + GUESTS
    );
    drop((streams, app));
    tdb.drop_db().await;
}

/// Subscribers checked in several queries each get what their own check says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_subscribers_each_get_what_their_own_check_lets_in() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let items = json!({
        "name": "items", "listRule": "", "viewRule": "",
        "fields": [{ "name": "n", "type": "number" }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(items)).await;
    const CLIENTS: usize = 130;
    let mut streams = Vec::new();
    for n in 0..CLIENTS {
        let filter = format!("n = {n} || n = -1");
        let topic = topic_with_options("items/*", json!({ "query": { "filter": filter } }));
        let stream = Stream::open(&app).await;
        subscribe(&app, None, &stream.client_id, &[&topic]).await;
        streams.push(stream);
    }
    let picked = [0, 49, 50, 77, 101, 129];
    let uri = "/api/collections/items/records";
    for n in picked {
        as_admin(&app, &admin, "POST", uri, Some(json!({ "n": n }))).await;
    }
    as_admin(&app, &admin, "POST", uri, Some(json!({ "n": -1 }))).await;
    for (n, stream) in streams.iter_mut().enumerate() {
        if picked.contains(&n) {
            assert_eq!(stream.expect().await.1["record"]["n"], n, "client {n}");
        }
        assert_eq!(stream.expect().await.1["record"]["n"], -1, "client {n}");
    }
    drop((streams, app));
    tdb.drop_db().await;
}

/// Subscribers of one topic see an event each as their own rules, rights and request allow: a
/// rendered event is shared only between the subscribers who see the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscribers_of_one_topic_each_see_what_they_may() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let users = json!({
        "name": "users", "type": "auth", "listRule": "", "viewRule": "id = @request.auth.id",
        "fields": [{ "name": "note", "type": "text", "hidden": true }],
    });
    let users = as_admin(&app, &admin, "POST", "/api/collections", Some(users)).await;
    let posts = json!({
        "name": "posts", "listRule": "", "viewRule": "",
        "fields": [
            { "name": "title", "type": "text" },
            { "name": "secret", "type": "text", "hidden": true },
            { "name": "author", "type": "relation", "collectionId": users["id"] },
        ],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(posts)).await;
    let gated = json!({
        "name": "gated", "listRule": "@request.headers.x_pass = 'yes'",
        "fields": [{ "name": "title", "type": "text" }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(gated)).await;
    let (ann, ann_token) = signed_up(&app, &admin, "ann@example.com").await;
    let (_bob, bob_token) = signed_up(&app, &admin, "bob@example.com").await;

    let posts_topic = topic_with_options("posts/*", json!({ "query": { "expand": "author" } }));
    let passed = topic_with_options("gated/*", json!({ "headers": { "X-Pass": "yes" } }));
    let open = async |token: Option<&str>, topics: &[&str]| {
        let stream = Stream::open(&app).await;
        let status = subscribe(&app, token, &stream.client_id, topics).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        stream
    };
    let mut guest = open(None, &[&posts_topic, &passed]).await;
    let mut other_guest = open(None, &[&posts_topic, "gated/*"]).await;
    let mut ann_one = open(Some(&ann_token), &[&posts_topic, "users/*"]).await;
    let mut ann_two = open(Some(&ann_token), &[&posts_topic, "users/*"]).await;
    let mut bob = open(Some(&bob_token), &[&posts_topic, "users/*"]).await;
    let mut boss = open(Some(&admin), &[&posts_topic, "users/*"]).await;

    let body = json!({ "title": "hello", "secret": "s", "author": ann });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(body),
    )
    .await;
    for stream in [&mut guest, &mut other_guest, &mut bob] {
        let (event, data) = stream.expect().await;
        assert_eq!(event, posts_topic);
        assert_eq!(data["record"]["title"], "hello");
        assert!(data["record"].get("secret").is_none(), "{data}");
        assert!(data["record"]["expand"]["author"].is_null(), "{data}");
    }
    for stream in [&mut ann_one, &mut ann_two] {
        let (_, data) = stream.expect().await;
        assert!(data["record"].get("secret").is_none(), "{data}");
        let author = &data["record"]["expand"]["author"];
        assert_eq!(author["email"], "ann@example.com", "{data}");
        assert!(author.get("note").is_none(), "{data}");
    }
    let (_, data) = boss.expect().await;
    assert_eq!(data["record"]["secret"], "s", "{data}");
    assert_eq!(data["record"]["expand"]["author"]["id"], ann, "{data}");

    // the email of an account goes to itself and to superusers only, a hidden field to
    // superusers only
    let uri = format!("/api/collections/users/records/{ann}");
    as_admin(&app, &admin, "PATCH", &uri, Some(json!({ "note": "n" }))).await;
    for stream in [&mut ann_one, &mut ann_two] {
        let (_, data) = stream.expect().await;
        assert_eq!(data["record"]["email"], "ann@example.com", "{data}");
        assert!(data["record"].get("note").is_none(), "{data}");
    }
    let (_, data) = bob.expect().await;
    assert_eq!(data["record"]["id"], ann);
    assert!(data["record"].get("email").is_none(), "{data}");
    let (_, data) = boss.expect().await;
    assert_eq!(data["record"]["email"], "ann@example.com", "{data}");
    assert_eq!(data["record"]["note"], "n", "{data}");

    // a rule reading the request is checked with each subscription's own
    let body = json!({ "title": "members only" });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/gated/records",
        Some(body),
    )
    .await;
    let (event, data) = guest.expect().await;
    assert_eq!(
        (event, &data["record"]["title"]),
        (passed.clone(), &json!("members only"))
    );
    for stream in [
        &mut guest,
        &mut other_guest,
        &mut ann_one,
        &mut ann_two,
        &mut bob,
        &mut boss,
    ] {
        stream.expect_none().await;
    }
    drop(app);
    tdb.drop_db().await;
}

/// Accounts of two auth collections with the same id are two viewers: what one may see isn't
/// sent to the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_id_in_two_auth_collections_is_two_viewers() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let users = json!({
        "name": "users", "type": "auth", "listRule": "",
        "viewRule": "@request.auth.collectionName = 'users'",
    });
    let users = as_admin(&app, &admin, "POST", "/api/collections", Some(users)).await;
    let staff = json!({ "name": "staff", "type": "auth" });
    as_admin(&app, &admin, "POST", "/api/collections", Some(staff)).await;
    let posts = json!({
        "name": "posts", "listRule": "", "viewRule": "",
        "fields": [{ "name": "author", "type": "relation", "collectionId": users["id"] }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(posts)).await;
    let id = "sameid000000001";
    let mut tokens = Vec::new();
    for collection in ["users", "staff"] {
        let body = json!({
            "id": id, "email": format!("{collection}@example.com"),
            "password": "secret1234", "passwordConfirm": "secret1234",
        });
        let uri = format!("/api/collections/{collection}/records");
        as_admin(&app, &admin, "POST", &uri, Some(body)).await;
        let uri = format!("/api/collections/{collection}/impersonate/{id}");
        let token = as_admin(&app, &admin, "POST", &uri, Some(json!({}))).await;
        tokens.push(token["token"].as_str().unwrap().to_string());
    }
    let topic = topic_with_options("posts/*", json!({ "query": { "expand": "author" } }));
    let mut streams = Vec::new();
    for token in &tokens {
        let stream = Stream::open(&app).await;
        let status = subscribe(&app, Some(token), &stream.client_id, &[&topic]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        streams.push(stream);
    }
    let body = json!({ "author": id });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(body),
    )
    .await;
    let (_, data) = streams[0].expect().await;
    assert_eq!(data["record"]["expand"]["author"]["id"], id, "{data}");
    let (_, data) = streams[1].expect().await;
    assert_eq!(data["record"]["author"], id, "{data}");
    assert!(data["record"]["expand"]["author"].is_null(), "{data}");
    drop((streams, app));
    tdb.drop_db().await;
}

/// While record enrich handlers run, each subscriber's event is enriched for it: the handlers may
/// give each something else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrich_handlers_run_for_each_subscriber() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    ext.hooks
        .on_record_enrich
        .add(&["posts"], move |mut e, next| {
            let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            e.record.insert("call".into(), json!(n));
            next.run(e)
        });
    let (app, admin, _dir) = ready_app_with(&tdb, ext).await;
    let posts = json!({
        "name": "posts", "listRule": "", "viewRule": "",
        "fields": [{ "name": "title", "type": "text" }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(posts)).await;
    let mut streams = Vec::new();
    for _ in 0..2 {
        let stream = Stream::open(&app).await;
        subscribe(&app, None, &stream.client_id, &["posts/*"]).await;
        streams.push(stream);
    }
    let before = calls.load(std::sync::atomic::Ordering::SeqCst);
    let body = json!({ "title": "a" });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(body),
    )
    .await;
    let (_, first) = streams[0].expect().await;
    let (_, second) = streams[1].expect().await;
    assert_ne!(
        first["record"]["call"], second["record"]["call"],
        "{first} {second}"
    );
    // (the write's own answer, and one for each subscriber)
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst) - before, 3);
    drop((streams, app));
    tdb.drop_db().await;
}

/// An event committed while a client changes its subscriptions, after the change took its
/// snapshot, reaches the new topics.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_event_committed_while_a_subscription_is_set_reaches_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let posts = json!({
        "name": "posts", "listRule": "", "viewRule": "",
        "fields": [{ "name": "title", "type": "text" }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(posts)).await;
    let core = app.core().unwrap();
    let mut stream = Stream::open(&app).await;
    let held = core.realtime.hold_subscribing().await;
    let subscribing = {
        let (app, id) = (app.clone(), stream.client_id.clone());
        tokio::spawn(async move { subscribe(&app, None, &id, &["posts/*"]).await })
    };
    // (the snapshot is taken; the topics wait to be set)
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let body = json!({ "title": "meanwhile" });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(body),
    )
    .await;
    // (its delivery looks for the subscribers now)
    tokio::time::sleep(Duration::from_millis(1500)).await;
    drop(held);
    assert_eq!(subscribing.await.unwrap(), StatusCode::NO_CONTENT);
    let (event, data) = stream.expect().await;
    assert_eq!(event, "posts/*");
    assert_eq!(data["record"]["title"], "meanwhile", "{data}");
    drop((stream, app));
    tdb.drop_db().await;
}

/// A token that expires while delivery waits for the database ends the stream: the event isn't
/// sent with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_that_expires_while_delivery_waits_gets_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let users = json!({ "name": "users", "type": "auth" });
    as_admin(&app, &admin, "POST", "/api/collections", Some(users)).await;
    let signed = json!({
        "name": "signed", "listRule": "@request.auth.id != ''",
        "fields": [{ "name": "title", "type": "text" }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(signed)).await;
    let body = json!({
        "email": "short@example.com", "password": "secret1234", "passwordConfirm": "secret1234",
    });
    let user = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/users/records",
        Some(body),
    )
    .await;
    let uri = format!(
        "/api/collections/users/impersonate/{}",
        user["id"].as_str().unwrap()
    );
    let token = as_admin(&app, &admin, "POST", &uri, Some(json!({ "duration": 3 }))).await;
    let token = token["token"].as_str().unwrap().to_string();
    let mut stream = Stream::open(&app).await;
    let status = subscribe(&app, Some(&token), &stream.client_id, &["signed/*"]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let core = app.core().unwrap();
    let held = core.realtime.hold_delivery_queries().await;
    let body = json!({ "title": "late" });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/signed/records",
        Some(body),
    )
    .await;
    // (delivery checked the token, still valid, and waits to read the account; it expires)
    tokio::time::sleep(Duration::from_millis(4000)).await;
    drop(held);
    stream.expect_none().await;
    drop((stream, app));
    tdb.drop_db().await;
}

/// The related records of an `expand` give their connection back before the enrich hooks run,
/// which may need one: with a pool of one, a realtime event is still expanded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrich_hooks_of_expanded_records_can_take_a_connection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_record_enrich
        .add(&["users"], |e, next| async move {
            let client = e.core.db().get().await.map_err(|err| {
                slonbase::error::ApiError::internal(anyhow::anyhow!("no connection: {err}"))
            })?;
            drop(client);
            next.run(e).await
        });
    let (app, admin, _dir) = ready_app_configured(&tdb, ext, |o| {
        // (one connection, and no reserve for background jobs)
        o.max_connections = Some(1);
    })
    .await;
    let users = json!({ "name": "users", "type": "auth", "listRule": "", "viewRule": "" });
    let users = as_admin(&app, &admin, "POST", "/api/collections", Some(users)).await;
    let posts = json!({
        "name": "posts", "listRule": "", "viewRule": "",
        "fields": [{ "name": "author", "type": "relation", "collectionId": users["id"] }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(posts)).await;
    let body = json!({
        "email": "author@example.com", "password": "secret1234", "passwordConfirm": "secret1234",
    });
    let author = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/users/records",
        Some(body),
    )
    .await;
    let topic = topic_with_options("posts/*", json!({ "query": { "expand": "author" } }));
    let mut stream = Stream::open(&app).await;
    subscribe(&app, None, &stream.client_id, &[&topic]).await;
    let body = json!({ "author": author["id"] });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/posts/records",
        Some(body),
    )
    .await;
    let (_, data) = stream
        .next(Duration::from_secs(20))
        .await
        .expect("an event");
    assert_eq!(
        data["record"]["expand"]["author"]["id"], author["id"],
        "{data}"
    );
    drop((stream, app));
    tdb.drop_db().await;
}

impl Stream {
    /// Whether the server ends the stream within `timeout` (events read meanwhile are dropped).
    async fn ends(&mut self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            while let Some(Ok(_)) = self.body.frame().await {}
        })
        .await
        .is_ok()
    }
}

/// An app whose statements time out after a second, with a `posts` collection that a member
/// reads by a rule over `members`, a stream subscribed to it, and a connection of the test's
/// own to lock tables with.
async fn delivery_setup() -> Option<Delivery> {
    delivery_setup_with(1).await
}

type Delivery = (
    TestDb,
    Arc<App>,
    String,
    Stream,
    tokio_postgres::Client,
    tempfile::TempDir,
);

async fn delivery_setup_with(statement_timeout: u64) -> Option<Delivery> {
    let tdb = TestDb::create().await?;
    let config =
        format!("[database]\nstatement_timeout = {statement_timeout}\nmax_connections = 6\n");
    let (app, admin, dir) = ready_app_with_file(&tdb, &config).await;
    for (name, rule) in [
        ("members", ""),
        ("posts", "@collection.members.name ?= 'ann'"),
    ] {
        let body = json!({ "name": name, "listRule": rule, "viewRule": rule,
            "fields": [{ "name": "name", "type": "text" }] });
        as_admin(&app, &admin, "POST", "/api/collections", Some(body)).await;
    }
    let body = json!({ "name": "ann" });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/members/records",
        Some(body),
    )
    .await;
    let stream = Stream::open(&app).await;
    subscribe(&app, None, &stream.client_id, &["posts/*"]).await;
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    Some((tdb, app, admin, stream, client, dir))
}

async fn post_named(app: &Arc<App>, admin: &str, name: &str) {
    let body = json!({ "name": name });
    as_admin(
        app,
        admin,
        "POST",
        "/api/collections/posts/records",
        Some(body),
    )
    .await;
}

/// Creates a post and has its delivery start while `table` is locked for `locked_for`.
async fn post_delivered_while_locked(
    app: &Arc<App>,
    admin: &str,
    locks: &tokio_postgres::Client,
    table: &str,
    name: &str,
    locked_for: Duration,
) {
    let held = app.core().unwrap().realtime.hold_delivery().await;
    post_named(app, admin, name).await;
    // (the poller has read it, and it waits for the delivery)
    tokio::time::sleep(Duration::from_millis(1500)).await;
    locks
        .batch_execute(&format!("BEGIN; LOCK TABLE {table}"))
        .await
        .unwrap();
    drop(held);
    tokio::time::sleep(locked_for).await;
    locks.batch_execute("COMMIT").await.unwrap();
}

#[tokio::test]
async fn events_survive_a_delivery_that_fails_for_a_while() {
    let Some((tdb, app, admin, mut stream, locks, _dir)) = delivery_setup().await else {
        return;
    };
    // the events can't be read for a while, then the subscriber can't be checked for a moment
    // (longer than one statement may take, not than two)
    for (name, table, held_for) in [
        ("read", "_slonbase.events", 2500),
        ("check", "slonbase.members", 1500),
    ] {
        let longer = Duration::from_millis(held_for);
        post_delivered_while_locked(&app, &admin, &locks, table, name, longer).await;
        let (_, data) = stream.next(Duration::from_secs(10)).await.expect(name);
        assert_eq!(data["record"]["name"], name);
    }

    // every connection is taken
    let held = app.core().unwrap().realtime.hold_delivery().await;
    post_named(&app, &admin, "busy").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let core = app.core().unwrap();
    let mut taken = Vec::new();
    while let Ok(Ok(connection)) =
        tokio::time::timeout(Duration::from_millis(500), core.db().get()).await
    {
        taken.push(connection);
    }
    drop(held);
    tokio::time::sleep(Duration::from_secs(11)).await;
    drop(taken);
    let (_, data) = stream.next(Duration::from_secs(10)).await.expect("busy");
    assert_eq!(data["record"]["name"], "busy");

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_stream_that_would_miss_an_event_is_ended() {
    let Some((tdb, app, admin, mut stream, locks, _dir)) = delivery_setup().await else {
        return;
    };
    app.core()
        .unwrap()
        .realtime
        .set_delivery_retry(Duration::from_secs(1));
    let longer = Duration::from_millis(3000);
    for table in ["_slonbase.events", "slonbase.members"] {
        post_delivered_while_locked(&app, &admin, &locks, table, "lost", longer).await;
        assert!(stream.ends(Duration::from_secs(10)).await, "{table}");
        stream = Stream::open(&app).await;
        subscribe(&app, None, &stream.client_id, &["posts/*"]).await;
    }

    // removed before it was delivered
    let held = app.core().unwrap().realtime.hold_delivery().await;
    post_named(&app, &admin, "pruned").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    locks
        .batch_execute("DELETE FROM _slonbase.events")
        .await
        .unwrap();
    drop(held);
    assert!(stream.ends(Duration::from_secs(10)).await);

    drop(app);
    tdb.drop_db().await;
}

/// A subscriber whose own check runs over the statement timeout loses its stream, and the
/// others are delivered the event.
#[tokio::test]
async fn a_slow_filter_ends_only_its_own_stream() {
    let Some((tdb, app, admin, mut stream, locks, _dir)) = delivery_setup().await else {
        return;
    };
    let body = json!({ "name": "slow", "listRule": "", "viewRule": "",
        "fields": [{ "name": "name", "type": "text" }] });
    as_admin(&app, &admin, "POST", "/api/collections", Some(body)).await;
    let mut slow = Stream::open(&app).await;
    let topic = "posts/*?options=%7B%22query%22%3A%7B%22filter%22%3A%22%40collection.slow.name%20%21%3D%20%27x%27%22%7D%7D";
    subscribe(&app, None, &slow.client_id, &[topic]).await;

    post_delivered_while_locked(
        &app,
        &admin,
        &locks,
        "slonbase.slow",
        "shared",
        Duration::from_millis(3500),
    )
    .await;
    let (_, data) = stream.next(Duration::from_secs(10)).await.expect("shared");
    assert_eq!(data["record"]["name"], "shared");
    assert!(slow.ends(Duration::from_secs(10)).await);

    drop(app);
    tdb.drop_db().await;
}

/// What a test's subscriber wrote.
#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Checks of one client that stay under the statement timeout still have a limit for an event.
#[tokio::test]
async fn checks_that_take_too_long_end_that_clients_stream() {
    let Some((tdb, app, admin, mut stream, locks, _dir)) = delivery_setup_with(30).await else {
        return;
    };
    app.core()
        .unwrap()
        .realtime
        .set_client_check_limit(Duration::from_secs(1));
    // (the options of a subscription may carry credentials)
    let topic = "posts/*?options=%7B%22headers%22%3A%7B%22x-token%22%3A%22hunter2%22%7D%7D";
    subscribe(&app, None, &stream.client_id, &[topic]).await;
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .finish();
    // (the test's runtime has one thread, the delivery's tasks run on it too)
    let _guard = tracing::subscriber::set_default(subscriber);
    let longer = Duration::from_millis(2500);
    post_delivered_while_locked(&app, &admin, &locks, "slonbase.members", "slow", longer).await;
    assert!(stream.ends(Duration::from_secs(10)).await);
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("took too long"), "{log}");
    assert!(!log.contains("hunter2"), "{log}");

    drop(app);
    tdb.drop_db().await;
}

/// A token that expires while its subscriber's check waits gets nothing.
#[tokio::test]
async fn a_token_that_expires_during_a_check_receives_nothing() {
    let Some((tdb, app, admin, stream, locks, _dir)) = delivery_setup_with(30).await else {
        return;
    };
    drop(stream);
    let users = json!({ "name": "people", "type": "auth", "authToken": { "duration": 10 } });
    as_admin(&app, &admin, "POST", "/api/collections", Some(users)).await;
    let body = json!({ "email": "a@example.com", "password": "secret-password",
        "passwordConfirm": "secret-password" });
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections/people/records",
        Some(body),
    )
    .await;
    let login = json!({ "identity": "a@example.com", "password": "secret-password" });
    let uri = "/api/collections/people/auth-with-password";
    let (status, body) = request(&app, "POST", uri, &[], Some(login)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["token"].as_str().unwrap().to_string();
    let mut stream = Stream::open(&app).await;
    let status = subscribe(&app, Some(&token), &stream.client_id, &["posts/*"]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // checked while the token is good, answered once it has expired (it lasts ten seconds)
    tokio::time::sleep(Duration::from_secs(7)).await;
    let longer = Duration::from_secs(4);
    post_delivered_while_locked(&app, &admin, &locks, "slonbase.members", "late", longer).await;
    // (the stream ends without the event having been sent on it)
    let received = tokio::time::timeout(Duration::from_secs(10), async {
        let mut seen = String::new();
        while let Some(Ok(frame)) = stream.body.frame().await {
            if let Some(data) = frame.data_ref() {
                seen.push_str(&String::from_utf8_lossy(data));
            }
        }
        seen
    })
    .await
    .expect("the stream ends");
    assert!(!received.contains("late"), "{received}");

    drop(app);
    tdb.drop_db().await;
}

/// Every subscriber is asked before it is disconnected: one client's costly subscriptions, ahead
/// of another's and as many as are checked at once, don't end that one's stream.
#[tokio::test]
async fn costly_subscriptions_ahead_of_a_healthy_one_dont_end_its_stream() {
    let Some((tdb, app, admin, first, locks, _dir)) = delivery_setup().await else {
        return;
    };
    drop(first);
    app.core()
        .unwrap()
        .realtime
        .set_delivery_retry(Duration::from_secs(1));
    let body = json!({ "name": "slow", "listRule": "", "viewRule": "",
        "fields": [{ "name": "name", "type": "text" }] });
    as_admin(&app, &admin, "POST", "/api/collections", Some(body)).await;
    let one = Stream::open(&app).await;
    let other = Stream::open(&app).await;
    // (subscribers are checked in the order of their ids)
    let (mut slow, mut healthy) = match one.client_id < other.client_id {
        true => (one, other),
        false => (other, one),
    };
    let topics: Vec<String> = (0..8)
        .map(|i| {
            format!(
                "posts/*?options=%7B%22query%22%3A%7B%22filter%22%3A%22%40collection.slow.name%20%21%3D%20%27x{i}%27%22%7D%7D"
            )
        })
        .collect();
    let topics: Vec<&str> = topics.iter().map(String::as_str).collect();
    subscribe(&app, None, &slow.client_id, &topics).await;
    subscribe(&app, None, &healthy.client_id, &["posts/*"]).await;

    post_delivered_while_locked(
        &app,
        &admin,
        &locks,
        "slonbase.slow",
        "shared",
        Duration::from_millis(5000),
    )
    .await;
    let (_, data) = healthy.next(Duration::from_secs(10)).await.expect("shared");
    assert_eq!(data["record"]["name"], "shared");
    assert!(slow.ends(Duration::from_secs(10)).await);

    drop(app);
    tdb.drop_db().await;
}

/// A client's own checks are made one at a time, and none after the one that ends its stream: a
/// great many costly subscriptions cost the others a timeout or two, not one for every eight.
#[tokio::test]
async fn many_costly_subscriptions_of_one_client_cost_the_others_little() {
    let Some((tdb, app, admin, first, locks, _dir)) = delivery_setup().await else {
        return;
    };
    drop(first);
    let body = json!({ "name": "slow", "listRule": "", "viewRule": "",
        "fields": [{ "name": "name", "type": "text" }] });
    as_admin(&app, &admin, "POST", "/api/collections", Some(body)).await;
    let one = Stream::open(&app).await;
    let other = Stream::open(&app).await;
    let (mut slow, mut healthy) = match one.client_id < other.client_id {
        true => (one, other),
        false => (other, one),
    };
    let topics: Vec<String> = (0..48)
        .map(|i| {
            format!(
                "posts/*?options=%7B%22query%22%3A%7B%22filter%22%3A%22%40collection.slow.name%20%21%3D%20%27x{i}%27%22%7D%7D"
            )
        })
        .collect();
    let topics: Vec<&str> = topics.iter().map(String::as_str).collect();
    subscribe(&app, None, &slow.client_id, &topics).await;
    subscribe(&app, None, &healthy.client_id, &["posts/*"]).await;

    locks
        .batch_execute("BEGIN; LOCK TABLE slonbase.slow")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    post_named(&app, &admin, "prompt").await;
    let (_, data) = healthy.next(Duration::from_secs(20)).await.expect("prompt");
    assert_eq!(data["record"]["name"], "prompt");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert!(slow.ends(Duration::from_secs(10)).await);
    locks.batch_execute("COMMIT").await.unwrap();

    drop(app);
    tdb.drop_db().await;
}

/// A request forwarded to the instance holding the stream resolves its credentials there as a
/// direct one does (API keys, those limited to addresses too), and is waited for while that
/// instance runs it, however many instances say the client isn't theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forwarded_subscriptions_keep_credentials_and_are_waited_for() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_realtime_subscribe_request
        .add(&[], |e, next| async move {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            next.run(e).await
        });
    let (first, admin, _dir1) = ready_app_with(&tdb, ext).await;
    as_admin(
        &first,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "trustedProxy": { "headers": ["X-Forwarded-For"] } })),
    )
    .await;
    as_admin(
        &first,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "items", "fields": [{ "name": "n", "type": "number" }] })),
    )
    .await;
    let key = as_admin(
        &first,
        &admin,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "office", "role": "admin", "allowedIPs": ["10.0.0.0/8"] })),
    )
    .await["key"]
        .as_str()
        .unwrap()
        .to_string();
    let mut others = Vec::new();
    for _ in 0..2 {
        let (dir, config) = temp_config();
        let app = new_app(&config, Some(tdb.url.clone()));
        app.bootstrap().await.unwrap();
        others.push((app, dir));
    }
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    for _ in 0..200 {
        let live: i64 = client
            .query_one("SELECT count(*) FROM _slonbase.instances", &[])
            .await
            .unwrap()
            .get(0);
        if live == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let mut stream = Stream::open(&first).await;
    let body = json!({ "clientId": stream.client_id, "subscriptions": ["items/*"] });
    let auth = format!("Bearer {key}");
    let (status, res) = request(
        &others[0].0,
        "POST",
        "/api/realtime",
        &[
            ("authorization", auth.as_str()),
            ("x-forwarded-for", "10.1.2.3"),
        ],
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    // the key is the client's auth: a superuser's, so it sees records of a locked collection
    as_admin(
        &first,
        &admin,
        "POST",
        "/api/collections/items/records",
        Some(json!({ "n": 3 })),
    )
    .await;
    let (_, data) = stream.expect().await;
    assert_eq!(data["record"]["n"], 3);

    // a line break would end the stream at the first event sent for the topic
    for topic in ["items/*\n", "items/*?x=\r"] {
        assert_eq!(
            subscribe(&first, Some(&admin), &stream.client_id, &[topic]).await,
            StatusCode::BAD_REQUEST,
            "{topic:?}"
        );
    }
    tdb.drop_db().await;
}

/// A client that doesn't read is dropped once too much waits for it, with what waited, and
/// counts towards the limits until its connection ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_does_not_read_counts_until_its_stream_ends() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_with_file(&tdb, "[server]\nrealtime_max_connections = 1\n").await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &headers,
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let mut stream = Stream::open(&app).await;
    let status = subscribe(&app, Some(&token), &stream.client_id, &["posts/*"]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let core = app.core().unwrap();
    // more events than are kept for one client
    for i in 0..600 {
        let (status, res) = request(
            &app,
            "POST",
            "/api/collections/posts/records",
            &headers,
            Some(json!({ "title": i.to_string() })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    for _ in 0..100 {
        if core.realtime.client_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(core.realtime.client_count(), 0);

    let open = async || {
        server::router(app.clone())
            .oneshot(Request::get("/api/realtime").body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    };
    assert_eq!(open().await, StatusCode::TOO_MANY_REQUESTS);
    // nothing of what waited is kept
    assert!(stream.next(Duration::from_secs(5)).await.is_none());
    drop(stream);
    assert_eq!(open().await, StatusCode::OK);
    drop(core);
    drop(app);
    tdb.drop_db().await;
}

/// Subscribes with `lastEventId` (empty to start), which is answered with what became of it.
async fn resume(
    app: &Arc<App>,
    token: Option<&str>,
    client_id: &str,
    topics: &[&str],
    last: &str,
) -> Value {
    let auth = token.map(|t| format!("Bearer {t}"));
    let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", a.as_str())).collect();
    let body = json!({ "clientId": client_id, "subscriptions": topics, "lastEventId": last });
    let (status, res) = request(app, "POST", "/api/realtime", &headers, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

/// A stream subscribed to `topics` that resumes from `last`, and the answer.
async fn reopened(
    app: &Arc<App>,
    token: Option<&str>,
    topics: &[&str],
    last: &str,
) -> (Stream, Value) {
    let stream = Stream::open(app).await;
    let res = resume(app, token, &stream.client_id, topics, last).await;
    (stream, res)
}

/// An app with a collection `posts` anyone may read the public records of.
async fn resume_setup() -> Option<(TestDb, Arc<App>, String, tempfile::TempDir)> {
    let tdb = TestDb::create().await?;
    let (app, admin, dir) = ready_app(&tdb).await;
    as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts",
            "fields": [{ "name": "title", "type": "text" }, { "name": "public", "type": "bool" }],
            "listRule": "public = true",
            "viewRule": "public = true"
        })),
    )
    .await;
    Some((tdb, app, admin, dir))
}

async fn post(app: &Arc<App>, admin: &str, title: &str, public: bool) {
    as_admin(
        app,
        admin,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": title, "public": public })),
    )
    .await;
}

async fn title_of_next(stream: &mut Stream) -> String {
    let (_, data) = stream.expect().await;
    data["record"]["title"].as_str().unwrap_or_default().into()
}

/// The position to go on from, after a first stream that got one post.
async fn position_after_one(app: &Arc<App>, admin: &str, token: Option<&str>) -> String {
    let (mut stream, res) = reopened(app, token, &["posts/*"], "").await;
    assert_eq!(res["resumed"], false, "{res}");
    post(app, admin, "seen", true).await;
    assert_eq!(title_of_next(&mut stream).await, "seen");
    let position = stream.id.clone().expect("an event id");
    assert_ne!(position, stream.client_id);
    position
}

#[tokio::test]
async fn a_resumed_stream_gets_what_it_missed_once() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    // without `lastEventId` nothing changes: the events have the client's id
    let mut plain = Stream::open(&app).await;
    let status = subscribe(&app, None, &plain.client_id, &["posts/*"]).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let position = position_after_one(&app, &admin, None).await;
    assert_eq!(title_of_next(&mut plain).await, "seen");
    assert_eq!(plain.id, Some(plain.client_id.clone()));

    post(&app, &admin, "missed 1", true).await;
    post(&app, &admin, "private", false).await;
    post(&app, &admin, "missed 2", true).await;
    let (mut stream, res) = reopened(&app, None, &["posts/*"], &position).await;
    assert_eq!(res, json!({ "resumed": true }));
    // in order, and only what the rules let through
    assert_eq!(title_of_next(&mut stream).await, "missed 1");
    let midway = stream.id.clone().expect("an event id");
    assert_eq!(title_of_next(&mut stream).await, "missed 2");
    let last = stream.id.clone().expect("an event id");
    post(&app, &admin, "live", true).await;
    assert_eq!(title_of_next(&mut stream).await, "live");
    stream.expect_none().await;

    // a stream that ended in the middle of what it missed goes on from there
    let (mut stream, res) = reopened(&app, None, &["posts/*"], &midway).await;
    assert_eq!(res["resumed"], true, "{res}");
    assert_eq!(title_of_next(&mut stream).await, "missed 2");
    assert_eq!(title_of_next(&mut stream).await, "live");
    stream.expect_none().await;

    // nothing missed: a position to go on from comes with the answer
    let (_stream, res) = reopened(&app, None, &["posts/*"], &last).await;
    assert_eq!(res["resumed"], true, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_position_is_only_taken_from_who_got_it() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let users = json!({ "name": "users", "type": "auth" });
    as_admin(&app, &admin, "POST", "/api/collections", Some(users)).await;
    let (_, ann) = signed_up(&app, &admin, "ann@example.com").await;
    let (_, bob) = signed_up(&app, &admin, "bob@example.com").await;
    let anns = position_after_one(&app, &admin, Some(&ann)).await;
    let position = position_after_one(&app, &admin, None).await;
    post(&app, &admin, "missed", true).await;
    for (token, last) in [
        (Some(bob.as_str()), anns.clone()),
        (None, anns),
        (None, "nonsense".to_string()),
        (None, position[..position.len() - 2].to_string()),
        (Some(admin.as_str()), position.clone()),
    ] {
        let (mut stream, res) = reopened(&app, token, &["posts/*"], &last).await;
        assert_eq!(res["resumed"], false, "{last}: {res}");
        assert!(res["lastEventId"].is_string(), "{res}");
        stream.expect_none().await;
    }
    // only the first subscription of a stream resumes
    let (mut stream, _) = reopened(&app, None, &["posts/*"], "").await;
    let res = resume(&app, None, &stream.client_id, &["posts/*"], &position).await;
    assert_eq!(res, json!({ "resumed": false }));
    stream.expect_none().await;
    // and it is a text
    let (status, res) = request(
        &app,
        "POST",
        "/api/realtime",
        &[],
        Some(json!({ "clientId": stream.client_id, "subscriptions": [], "lastEventId": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_stream_is_not_resumed_when_events_are_gone_or_too_many() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let position = position_after_one(&app, &admin, None).await;
    for n in 0..201 {
        post(&app, &admin, &format!("{n}"), true).await;
    }
    let (mut stream, res) = reopened(&app, None, &["posts/*"], &position).await;
    assert_eq!(res["resumed"], false, "{res}");
    stream.expect_none().await;

    let position = position_after_one_more(&app, &admin).await;
    post(&app, &admin, "gone", true).await;
    let db = tdb.pool().get().await.unwrap();
    db.batch_execute("UPDATE _slonbase.events SET created = now() - interval '2 days'")
        .await
        .unwrap();
    slonbase::scheduler::prune_expired(&app.core().unwrap())
        .await
        .unwrap();
    let (mut stream, res) = reopened(&app, None, &["posts/*"], &position).await;
    assert_eq!(res["resumed"], false, "{res}");
    stream.expect_none().await;
    tdb.drop_db().await;
}

/// The position after one more post.
async fn position_after_one_more(app: &Arc<App>, admin: &str) -> String {
    let (mut stream, _) = reopened(app, None, &["posts/*"], "").await;
    post(app, admin, "again", true).await;
    assert_eq!(title_of_next(&mut stream).await, "again");
    stream.id.clone().expect("an event id")
}

#[tokio::test]
async fn a_quiet_stream_is_told_where_it_is() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    app.core()
        .unwrap()
        .realtime
        .set_position_interval(Duration::from_millis(200));
    let (mut stream, res) = reopened(&app, None, &["posts/*"], "").await;
    assert!(res["lastEventId"].is_string(), "{res}");
    let (event, _) = stream
        .next(Duration::from_secs(10))
        .await
        .expect("position");
    assert_eq!(event, "PB_POSITION");
    let position = stream.id.clone().expect("an event id");
    drop(stream);
    post(&app, &admin, "missed", true).await;
    let (mut stream, res) = reopened(&app, None, &["posts/*"], &position).await;
    assert_eq!(res["resumed"], true, "{res}");
    assert_eq!(title_of_next(&mut stream).await, "missed");
    tdb.drop_db().await;
}

#[tokio::test]
async fn published_messages_are_resumed_too() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let db = tdb.pool().get().await.unwrap();
    let topics = json!({ "realtime": { "topics": [{ "name": "news", "rule": "" }] } });
    as_admin(&app, &admin, "PATCH", "/api/settings", Some(topics)).await;
    let publish = async |text: &str| {
        db.execute(
            "SELECT _slonbase.publish('news', to_jsonb($1::text))",
            &[&text],
        )
        .await
        .unwrap();
    };
    let (mut stream, _) = reopened(&app, None, &["custom/news"], "").await;
    publish("seen").await;
    assert_eq!(stream.expect().await.1, "seen");
    let position = stream.id.clone().expect("an event id");
    drop(stream);
    publish("missed").await;
    let (mut stream, res) = reopened(&app, None, &["custom/news"], &position).await;
    assert_eq!(res["resumed"], true, "{res}");
    assert_eq!(stream.expect().await.1, "missed");
    stream.expect_none().await;
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_stream_is_resumed_through_another_instance() {
    let Some((tdb, first, admin, _dir)) = resume_setup().await else {
        return;
    };
    let (_dir2, config2) = temp_config();
    let second = new_app(&config2, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    let (core1, core2) = (first.core().unwrap(), second.core().unwrap());
    for _ in 0..200 {
        if core1.realtime.other_instances() == 1 && core2.realtime.other_instances() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(core1.realtime.other_instances(), 1);
    let position = position_after_one(&first, &admin, None).await;
    post(&first, &admin, "missed", true).await;

    // the stream is on the second instance, and the request arrives at the first
    let mut stream = Stream::open(&second).await;
    let res = resume(&first, None, &stream.client_id, &["posts/*"], &position).await;
    assert_eq!(res, json!({ "resumed": true }));
    assert_eq!(title_of_next(&mut stream).await, "missed");
    stream.expect_none().await;
    tdb.drop_db().await;
}

/// An event id is not held back from those after it by the replay: what happens meanwhile comes
/// after what was missed.
#[tokio::test]
async fn live_events_wait_for_the_missed_ones() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let position = position_after_one(&app, &admin, None).await;
    post(&app, &admin, "missed", true).await;
    let core = app.core().unwrap();
    let held = core.realtime.hold_replaying().await;
    let (mut stream, client) = opened(&app).await;
    let request = tokio::spawn({
        let (app, position) = (app.clone(), position.clone());
        async move { resume(&app, None, &client, &["posts/*"], &position).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    post(&app, &admin, "live", true).await;
    stream.expect_none().await;
    drop(held);
    assert_eq!(request.await.unwrap(), json!({ "resumed": true }));
    assert_eq!(title_of_next(&mut stream).await, "missed");
    assert_eq!(title_of_next(&mut stream).await, "live");
    stream.expect_none().await;
    tdb.drop_db().await;
}

/// What happens to a stream while its missed events are on the way.
#[tokio::test]
async fn a_replay_overtaken_by_something_else_promises_nothing() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let position = position_after_one(&app, &admin, None).await;
    post(&app, &admin, "missed", true).await;
    let core = app.core().unwrap();
    let start = |client: String| {
        let (app, position) = (app.clone(), position.clone());
        tokio::spawn(async move { resume(&app, None, &client, &["posts/*"], &position).await })
    };
    let waited = Duration::from_millis(1500);

    // the client is dropped: no `resumed`, and no position past what it didn't get
    let held = core.realtime.hold_replaying().await;
    let (mut stream, client) = opened(&app).await;
    let request = start(client);
    tokio::time::sleep(waited).await;
    core.realtime.disconnect_all();
    drop(held);
    assert_eq!(request.await.unwrap(), json!({ "resumed": false }));
    assert!(stream.next(Duration::from_secs(5)).await.is_none());

    // the request is given up: the stream ends
    let held = core.realtime.hold_replaying().await;
    let (mut stream, client) = opened(&app).await;
    let request = start(client);
    tokio::time::sleep(waited).await;
    request.abort();
    assert!(request.await.is_err());
    drop(held);
    assert!(stream.ends(Duration::from_secs(5)).await);

    // unsubscribed and subscribed again meanwhile: the second is not another first
    let held = core.realtime.hold_replaying().await;
    let (mut stream, client) = opened(&app).await;
    let request = start(client.clone());
    tokio::time::sleep(waited).await;
    subscribe(&app, None, &client, &[]).await;
    let again = resume(&app, None, &client, &["posts/*"], &position).await;
    assert_eq!(again, json!({ "resumed": false }));
    drop(held);
    // and the first, which gave its subscription up, promises nothing
    assert_eq!(request.await.unwrap()["resumed"], false);
    post(&app, &admin, "live", true).await;
    assert_eq!(title_of_next(&mut stream).await, "live");
    tdb.drop_db().await;
}

/// A stream and its client id, for a request made elsewhere.
async fn opened(app: &Arc<App>) -> (Stream, String) {
    let stream = Stream::open(app).await;
    let id = stream.client_id.clone();
    (stream, id)
}

#[tokio::test]
async fn an_event_of_two_subscriptions_is_done_with_after_both() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let both = ["posts/*", "posts/*?options={}"];
    let (mut stream, res) = reopened(&app, None, &both, "").await;
    let start = res["lastEventId"].as_str().unwrap().to_string();
    post(&app, &admin, "one", true).await;
    assert_eq!(title_of_next(&mut stream).await, "one");
    // the first of the two has no id: a stream cut here goes on from before the event
    assert_eq!(stream.id, None);
    assert_eq!(title_of_next(&mut stream).await, "one");
    assert!(stream.id.is_some());
    let (mut stream, _) = reopened(&app, None, &both, &start).await;
    for last in [false, true] {
        assert_eq!(title_of_next(&mut stream).await, "one");
        assert_eq!(stream.id.is_some(), last);
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn how_much_is_sent_again_is_bounded() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let notes = json!({
        "name": "notes", "listRule": "", "viewRule": "",
        "fields": [{ "name": "title", "type": "text", "max": 2000000 }],
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(notes)).await;
    let add = async |title: String| {
        let body = Some(json!({ "title": title }));
        as_admin(&app, &admin, "POST", "/api/collections/notes/records", body).await;
    };
    let start = async |topics: &[&str]| {
        let (_stream, res) = reopened(&app, None, topics, "").await;
        res["lastEventId"].as_str().unwrap().to_string()
    };
    // as many events as may be
    let position = start(&["notes/*"]).await;
    for n in 0..200 {
        add(n.to_string()).await;
    }
    let (_stream, res) = reopened(&app, None, &["notes/*"], &position).await;
    assert_eq!(res["resumed"], true, "{res}");
    // too many messages: each event is two
    let two = ["notes/*", "notes/*?options={}"];
    let (_stream, res) = reopened(&app, None, &two, &position).await;
    assert_eq!(res["resumed"], false, "{res}");
    // too large
    let position = start(&["notes/*"]).await;
    for _ in 0..9 {
        add("x".repeat(1_000_000)).await;
    }
    let (mut stream, res) = reopened(&app, None, &["notes/*"], &position).await;
    assert_eq!(res["resumed"], false, "{res}");
    stream.expect_none().await;
    tdb.drop_db().await;
}

/// Whatever removes events moves what a stream can be resumed from: a restore empties the table.
#[tokio::test]
async fn removing_events_by_any_means_is_noticed() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let db = tdb.pool().get().await.unwrap();
    for removal in ["DELETE FROM _slonbase.events", "TRUNCATE _slonbase.events"] {
        let position = position_after_one(&app, &admin, None).await;
        post(&app, &admin, "gone", true).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        db.batch_execute(removal).await.unwrap();
        let (_stream, res) = reopened(&app, None, &["posts/*"], &position).await;
        assert_eq!(res["resumed"], false, "{removal}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn position_marks_pass_hooks_by_and_keep_no_stream_open() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let noted = seen.clone();
    ext.hooks.on_realtime_message_send.add(&[], move |e, next| {
        let name = e.data["message"]["name"].clone();
        noted.lock().unwrap().push(name);
        next.run(e)
    });
    let (app, _admin, _dir) = ready_app_with_file_and(&tdb, IDLE_TWO_SECONDS, ext).await;
    app.core()
        .unwrap()
        .realtime
        .set_position_interval(Duration::from_millis(200));
    let (mut stream, _) = reopened(&app, None, &["custom/news"], "").await;
    let (event, _) = stream.next(Duration::from_secs(10)).await.expect("a mark");
    assert_eq!(event, "PB_POSITION");
    assert!(
        stream.ends(Duration::from_secs(8)).await,
        "marks keep it open"
    );
    assert!(!seen.lock().unwrap().contains(&json!("PB_POSITION")));
    tdb.drop_db().await;
}

const IDLE_TWO_SECONDS: &str = "[server]\nrealtime_idle_timeout_seconds = 2\n";

/// A replay that takes too long is given up on without leaving its statement in the way of
/// whoever next gets the connection.
#[tokio::test]
async fn a_slow_replay_leaves_the_server_answering() {
    let Some((tdb, app, admin, stream, locks, _dir)) = delivery_setup_with(15).await else {
        return;
    };
    drop(stream);
    let (mut first, _) = reopened(&app, None, &["posts/*"], "").await;
    post_named(&app, &admin, "seen").await;
    first.expect().await;
    let position = first.id.clone().expect("an event id");
    drop(first);
    post_named(&app, &admin, "missed").await;

    // the rule reads `members`, so the check of what was missed waits for this
    locks
        .batch_execute("BEGIN; LOCK TABLE slonbase.members IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let (_stream, res) = reopened(&app, None, &["posts/*"], &position).await;
    assert_eq!(res["resumed"], false, "{res}");
    let started = tokio::time::Instant::now();
    for _ in 0..8 {
        as_admin(&app, &admin, "GET", "/api/collections", None).await;
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "{took:?}");
    locks.batch_execute("ROLLBACK").await.unwrap();
    tdb.drop_db().await;
}

/// A statement that fails while what was missed is read says so, and leaves the stream open.
#[tokio::test]
async fn a_replay_that_cant_be_read_leaves_the_stream_open() {
    let Some((tdb, app, admin, stream, locks, _dir)) = delivery_setup().await else {
        return;
    };
    drop(stream);
    let (mut first, _) = reopened(&app, None, &["posts/*"], "").await;
    post_named(&app, &admin, "seen").await;
    first.expect().await;
    let position = first.id.clone().expect("an event id");
    drop(first);

    locks
        .batch_execute("ALTER TABLE _slonbase.event_horizon RENAME TO horizon_away")
        .await
        .unwrap();
    let (mut stream, res) = reopened(&app, None, &["posts/*"], &position).await;
    assert_eq!(res["resumed"], false, "{res}");
    locks
        .batch_execute("ALTER TABLE _slonbase.horizon_away RENAME TO event_horizon")
        .await
        .unwrap();
    post_named(&app, &admin, "live").await;
    assert_eq!(stream.expect().await.0, "posts/*");
    tdb.drop_db().await;
}

/// What a replay that was given up still does says nothing of what the client has asked for since.
#[tokio::test]
async fn a_replay_given_up_leaves_the_next_subscription_alone() {
    // (longer than a replay may take, so that its check fails after it was given up)
    let Some((tdb, app, admin, stream, locks, _dir)) = delivery_setup_with(4).await else {
        return;
    };
    drop(stream);
    let (mut first, _) = reopened(&app, None, &["posts/*"], "").await;
    post_named(&app, &admin, "seen").await;
    first.expect().await;
    let position = first.id.clone().expect("an event id");
    drop(first);
    post_named(&app, &admin, "missed").await;

    locks
        .batch_execute("BEGIN; LOCK TABLE slonbase.members IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let (mut stream, client) = opened(&app).await;
    let res = resume(&app, None, &client, &["posts/*"], &position).await;
    assert_eq!(res["resumed"], false, "{res}");
    subscribe(&app, None, &client, &["members/*"]).await;
    // (the check of what was missed, and the one made again for the client alone, time out)
    tokio::time::sleep(Duration::from_secs(7)).await;
    locks.batch_execute("ROLLBACK").await.unwrap();
    let body = json!({ "name": "bob" });
    let uri = "/api/collections/members/records";
    as_admin(&app, &admin, "POST", uri, Some(body)).await;
    assert_eq!(stream.expect().await.0, "members/*");
    tdb.drop_db().await;
}

/// A subscription added while the missed events are being checked doesn't get the old ones.
#[tokio::test]
async fn a_topic_added_during_a_replay_gets_none_of_it() {
    let Some((tdb, app, admin, stream, locks, _dir)) = delivery_setup_with(15).await else {
        return;
    };
    drop(stream);
    let (mut first, _) = reopened(&app, None, &["posts/*"], "").await;
    post_named(&app, &admin, "seen").await;
    first.expect().await;
    let position = first.id.clone().expect("an event id");
    drop(first);
    post_named(&app, &admin, "missed 1").await;
    post_named(&app, &admin, "missed 2").await;

    locks
        .batch_execute("BEGIN; LOCK TABLE slonbase.members IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let (mut stream, client) = opened(&app).await;
    let request = tokio::spawn({
        let (app, client, position) = (app.clone(), client.clone(), position.clone());
        async move { resume(&app, None, &client, &["posts/*"], &position).await }
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    let both = ["posts/*", "posts/*?options={}"];
    subscribe(&app, None, &client, &both).await;
    locks.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(request.await.unwrap(), json!({ "resumed": true }));
    for _ in 0..2 {
        assert_eq!(stream.expect().await.0, "posts/*");
    }
    stream.expect_none().await;
    tdb.drop_db().await;
}

/// The position in an answer is the one to keep only while nothing else on its way has one.
#[tokio::test]
async fn the_answer_has_no_position_when_an_event_brings_one() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let position = position_after_one(&app, &admin, None).await;
    let core = app.core().unwrap();
    let held = core.realtime.hold_replaying().await;
    let (mut stream, client) = opened(&app).await;
    let request = tokio::spawn({
        let app = app.clone();
        async move { resume(&app, None, &client, &["posts/*"], &position).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    post(&app, &admin, "live", true).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    drop(held);
    assert_eq!(request.await.unwrap(), json!({ "resumed": true }));
    assert_eq!(title_of_next(&mut stream).await, "live");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_key_revoked_during_a_replay_gets_nothing_of_it() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let body = Some(json!({ "name": "reader", "role": "viewer" }));
    let key = as_admin(&app, &admin, "POST", "/api/team/keys", body).await;
    let token = key["key"].as_str().unwrap().to_string();
    let position = position_after_one(&app, &admin, Some(&token)).await;
    post(&app, &admin, "missed", true).await;

    let core = app.core().unwrap();
    let held = core.realtime.hold_replaying().await;
    let (mut stream, client) = opened(&app).await;
    let request = tokio::spawn({
        let app = app.clone();
        async move { resume(&app, Some(&token), &client, &["posts/*"], &position).await }
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let uri = format!("/api/team/keys/{}", key["id"].as_str().unwrap());
    as_admin(&app, &admin, "DELETE", &uri, None).await;
    drop(held);
    assert_eq!(request.await.unwrap(), json!({ "resumed": false }));
    assert!(stream.next(Duration::from_secs(5)).await.is_none());
    tdb.drop_db().await;
}

/// A dump loaded back into the database keeps its server and timeline, and takes events away.
#[tokio::test]
async fn a_position_is_not_taken_once_the_events_table_is_another() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let position = position_after_one(&app, &admin, None).await;
    another_events_table(&tdb).await;
    let (_stream, res) = reopened(&app, None, &["posts/*"], &position).await;
    assert_eq!(res["resumed"], false, "{res}");
    tdb.drop_db().await;
}

/// After a failover transaction ids may be used again, so what was read before says nothing of
/// what is new: the streams end, and the clients load their data again.
#[tokio::test]
async fn streams_end_when_the_database_is_another() {
    let Some((tdb, app, _admin, _dir)) = resume_setup().await else {
        return;
    };
    let (mut resumable, _) = reopened(&app, None, &["posts/*"], "").await;
    let mut plain = Stream::open(&app).await;
    subscribe(&app, None, &plain.client_id, &["posts/*"]).await;
    // (the poller has read at least once)
    tokio::time::sleep(Duration::from_secs(1)).await;
    another_events_table(&tdb).await;
    let wait = Duration::from_secs(10);
    let (first, second) = tokio::join!(resumable.ends(wait), plain.ends(wait));
    assert!(first && second, "{first} {second}");

    // what is subscribed to from then on is of the new one
    let (_stream, res) = reopened(&app, None, &["posts/*"], "").await;
    let position = res["lastEventId"].as_str().expect("a position").to_string();
    let (_stream, res) = reopened(&app, None, &["posts/*"], &position).await;
    assert_eq!(res["resumed"], true, "{res}");
    tdb.drop_db().await;
}

/// Puts a copy in the place of the events table, as a dump loaded back does.
async fn another_events_table(tdb: &TestDb) {
    let pool = tdb.pool();
    let database = pool.get().await.unwrap();
    database
        .batch_execute(
            "CREATE TABLE _slonbase.restored (LIKE _slonbase.events INCLUDING ALL);
             INSERT INTO _slonbase.restored OVERRIDING SYSTEM VALUE SELECT * FROM _slonbase.events;
             DROP TABLE _slonbase.events;
             ALTER TABLE _slonbase.restored RENAME TO events",
        )
        .await
        .unwrap();
}

/// More live events than can wait behind a replay: the replay is given up, not the stream.
#[tokio::test]
async fn a_replay_outrun_by_live_events_leaves_the_stream_open() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let position = position_after_one(&app, &admin, None).await;
    post(&app, &admin, "missed", true).await;
    let core = app.core().unwrap();
    let held = core.realtime.hold_replaying().await;
    let (mut stream, client) = opened(&app).await;
    let topics = [
        "posts/*",
        "posts/*?options={}",
        "posts/*?options= {}",
        "posts/*?options={ }",
    ];
    let request = tokio::spawn({
        let app = app.clone();
        async move { resume(&app, None, &client, &topics, &position).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    // (four messages each)
    for i in 0..80 {
        post(&app, &admin, &format!("live {i}"), true).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    drop(held);
    assert_eq!(request.await.unwrap()["resumed"], false);
    for i in 0..80 {
        for _ in 0..4 {
            assert_eq!(title_of_next(&mut stream).await, format!("live {i}"));
        }
    }
    stream.expect_none().await;
    tdb.drop_db().await;
}

/// Only a position that can be used waits its turn.
#[tokio::test]
async fn a_new_subscription_waits_for_no_replay() {
    let Some((tdb, app, _admin, _dir)) = resume_setup().await else {
        return;
    };
    let core = app.core().unwrap();
    let _turns = core.realtime.hold_replay_turns().await;
    for last in ["", "nonsense"] {
        let started = std::time::Instant::now();
        let (_stream, res) = reopened(&app, None, &["posts/*"], last).await;
        assert_eq!(res["resumed"], false, "{res}");
        assert!(started.elapsed() < Duration::from_secs(2), "{last:?}");
    }
    tdb.drop_db().await;
}

/// What happens in a collection the subscriber can never read doesn't show in the answer.
#[tokio::test]
async fn resumed_tells_nothing_of_a_collection_nobody_may_list() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let body = Some(json!({ "name": "secrets", "fields": [{ "name": "n", "type": "number" }] }));
    as_admin(&app, &admin, "POST", "/api/collections", body).await;
    let position = position_after_one(&app, &admin, None).await;
    for n in 0..201 {
        let uri = "/api/collections/secrets/records";
        as_admin(&app, &admin, "POST", uri, Some(json!({ "n": n }))).await;
    }
    let topics = ["posts/*", "secrets/*"];
    let (_stream, res) = reopened(&app, None, &topics, &position).await;
    assert_eq!(res["resumed"], true, "{res}");
    tdb.drop_db().await;
}

/// A hook that answers the subscription itself doesn't end the stream.
#[tokio::test]
async fn a_subscribe_hook_with_an_answer_of_its_own_keeps_the_stream() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_realtime_subscribe_request
        .add(&[], |e, next| async move {
            let mut e = next.run(e).await?;
            e.response = Some(axum::response::IntoResponse::into_response("mine"));
            Ok(e)
        });
    let (app, admin, _dir) = ready_app_with(&tdb, ext).await;
    let body = json!({
        "name": "posts",
        "fields": [{ "name": "title", "type": "text" }, { "name": "public", "type": "bool" }],
        "listRule": "public = true",
    });
    as_admin(&app, &admin, "POST", "/api/collections", Some(body)).await;
    let (mut stream, client) = opened(&app).await;
    let body = json!({ "clientId": client, "subscriptions": ["posts/*"], "lastEventId": "" });
    let (status, _) = request(&app, "POST", "/api/realtime", &[], Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    post(&app, &admin, "after", true).await;
    assert_eq!(title_of_next(&mut stream).await, "after");
    tdb.drop_db().await;
}

/// A client told nothing yet would take a newer position for proof of what it never got.
#[tokio::test]
async fn an_outrun_replay_gives_no_position_before_it_answers() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let position = position_after_one(&app, &admin, None).await;
    post(&app, &admin, "missed", true).await;
    let core = app.core().unwrap();
    let held = core.realtime.hold_replaying().await;
    let (mut stream, client) = opened(&app).await;
    let request = tokio::spawn({
        let (app, position) = (app.clone(), position.clone());
        async move { resume(&app, None, &client, &["posts/*"], &position).await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    for i in 0..260 {
        post(&app, &admin, &format!("live {i}"), true).await;
    }
    for i in 0..260 {
        assert_eq!(title_of_next(&mut stream).await, format!("live {i}"));
        assert_eq!(stream.id, None, "live {i}");
    }
    drop(held);
    let answer = request.await.unwrap();
    assert_eq!(answer["resumed"], false, "{answer}");
    // the answer's position is from before them all, and positions go on from here
    assert!(answer["lastEventId"].is_string(), "{answer}");
    post(&app, &admin, "after", true).await;
    assert_eq!(title_of_next(&mut stream).await, "after");
    assert!(stream.id.is_some());
    tdb.drop_db().await;
}

/// Messages of a topic the caller didn't ask for don't count against it.
#[tokio::test]
async fn resumed_tells_nothing_of_other_custom_topics() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    as_admin(
        &app,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "realtime": { "topics": [{ "name": "*", "rule": "" }] } })),
    )
    .await;
    let position = position_after_one(&app, &admin, None).await;
    let pool = tdb.pool();
    let database = pool.get().await.unwrap();
    database
        .batch_execute(
            "SELECT _slonbase.publish('other', to_jsonb(n)) FROM generate_series(1, 201) n",
        )
        .await
        .unwrap();
    let topics = ["posts/*", "custom/mine"];
    let (_stream, res) = reopened(&app, None, &topics, &position).await;
    assert_eq!(res["resumed"], true, "{res}");
    drop(database);
    tdb.drop_db().await;
}

/// Resuming again before the first answer is no fresh start: that one still holds the stream.
#[tokio::test]
async fn a_second_resume_waits_for_no_hold_of_the_first() {
    let Some((tdb, app, admin, _dir)) = resume_setup().await else {
        return;
    };
    let position = position_after_one(&app, &admin, None).await;
    post(&app, &admin, "missed", true).await;
    let core = app.core().unwrap();
    let turns = core.realtime.hold_replay_turns().await;
    let (mut stream, client) = opened(&app).await;
    let start = |client: String| {
        let (app, position) = (app.clone(), position.clone());
        tokio::spawn(async move { resume(&app, None, &client, &["posts/*"], &position).await })
    };
    let first = start(client.clone());
    tokio::time::sleep(Duration::from_millis(300)).await;
    // more than can wait: the first replay is given up, with no answer yet
    for n in 0..260 {
        post(&app, &admin, &format!("flood {n}"), true).await;
    }
    for n in 0..260 {
        assert_eq!(title_of_next(&mut stream).await, format!("flood {n}"));
    }
    assert!(!first.is_finished(), "posting took too long");
    subscribe(&app, None, &client, &[]).await;
    let second = start(client.clone());
    assert_eq!(second.await.unwrap(), json!({ "resumed": false }));
    assert!(!first.is_finished(), "the second waited for the first");
    post(&app, &admin, "live", true).await;
    assert_eq!(title_of_next(&mut stream).await, "live");
    assert_eq!(stream.id, None, "the first is still unanswered");
    assert_eq!(first.await.unwrap()["resumed"], false);
    drop(turns);
    tdb.drop_db().await;
}
