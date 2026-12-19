//! List totals served from the count cache stay exact: after writes through the API, writes by
//! other programs (the realtime triggers' notifications), truncates through the SQL console,
//! and for rules that depend on the caller or on the time. Needs PostgreSQL.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::*;
use slonbase::app::App;
use slonbase::server;

async fn call(
    app: &Arc<App>,
    token: Option<&str>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = token.map(|t| format!("Bearer {t}"));
    let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", a.as_str())).collect();
    request(app, method, uri, &headers, body).await
}

async fn total(app: &Arc<App>, token: Option<&str>, query: &str) -> i64 {
    let (status, res) = call(
        app,
        token,
        "GET",
        &format!("/api/collections/notes/records?perPage=1{query}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["totalItems"].as_i64().unwrap()
}

/// Polls until the total is `want` (a write by another program arrives by notification).
async fn eventually(app: &Arc<App>, token: Option<&str>, query: &str, want: i64) {
    for _ in 0..100 {
        if total(app, token, query).await == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(total(app, token, query).await, want);
}

#[tokio::test]
async fn cached_totals_stay_exact() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app_configured(&tdb, Default::default(), |o| {
        o.sql_console = Some(true);
        o.sql_console_writes = Some(true);
    })
    .await;
    let admin = Some(admin.as_str());

    let (_, users_collection) = call(
        &app,
        admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "users", "type": "auth", "createRule": "", "listRule": "", "viewRule": "",
        })),
    )
    .await;
    let (status, res) = call(
        &app,
        admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "notes",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "owner", "type": "relation", "collectionId": users_collection["id"], "maxSelect": 1 },
                { "name": "due", "type": "date" }
            ],
            "listRule": "owner = '' || owner = @request.auth.id",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let mut users = Vec::new();
    for i in 0..2 {
        let email = format!("u{i}@example.com");
        let (status, user) = call(
            &app,
            None,
            "POST",
            "/api/collections/users/records",
            Some(json!({
                "email": email, "password": "password123", "passwordConfirm": "password123",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{user}");
        let (_, login) = call(
            &app,
            None,
            "POST",
            "/api/collections/users/auth-with-password",
            Some(json!({
                "identity": email, "password": "password123",
            })),
        )
        .await;
        users.push((
            user["id"].as_str().unwrap().to_string(),
            login["token"].as_str().unwrap().to_string(),
        ));
    }
    let (u0, t0) = (&users[0].0, Some(users[0].1.as_str()));
    let t1 = Some(users[1].1.as_str());

    // through the API: exact at once, again and again
    assert_eq!(total(&app, None, "").await, 0);
    for i in 1..=3 {
        call(
            &app,
            admin,
            "POST",
            "/api/collections/notes/records",
            Some(json!({ "title": format!("n{i}") })),
        )
        .await;
        assert_eq!(total(&app, None, "").await, i);
        assert_eq!(total(&app, None, "").await, i, "served from the cache");
    }

    // per caller: the rule's parameters are part of the key
    call(
        &app,
        admin,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "title": "mine", "owner": u0 })),
    )
    .await;
    assert_eq!(total(&app, None, "").await, 3);
    assert_eq!(total(&app, t0, "").await, 4);
    assert_eq!(total(&app, t1, "").await, 3);
    assert_eq!(total(&app, t0, "").await, 4);

    // written by another program: the trigger's notification makes it stale
    let client = tdb.pool().get().await.unwrap();
    client
        .execute(
            "INSERT INTO slonbase.notes (id, title) VALUES ('external0000001', 'x')",
            &[],
        )
        .await
        .unwrap();
    eventually(&app, None, "", 4).await;
    client
        .execute(
            "DELETE FROM slonbase.notes WHERE id = 'external0000001'",
            &[],
        )
        .await
        .unwrap();
    eventually(&app, None, "", 3).await;

    // a TRUNCATE through the SQL console, which no trigger sees
    let (status, res) = call(
        &app,
        admin,
        "POST",
        "/api/sql",
        Some(json!({ "query": "TRUNCATE slonbase.notes" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(total(&app, None, "").await, 0);
    assert_eq!(total(&app, t0, "").await, 0);

    // time-dependent filters are never cached (they change without writes)
    let soon = (chrono::Utc::now() + chrono::Duration::seconds(2))
        .format("%Y-%m-%d %H:%M:%S%.3fZ")
        .to_string();
    call(
        &app,
        admin,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "title": "due", "due": soon })),
    )
    .await;
    let filter = "&filter=due%20%3E%20%40now";
    assert_eq!(total(&app, None, filter).await, 1);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        total(&app, None, filter).await,
        0,
        "no write, but the time moved on"
    );

    drop(client);
    drop(app);
    tdb.drop_db().await;
}

/// Waits until the instance has handled the notices sent so far. Creating a collection makes it
/// send itself one, and reloading on it drops every cached total, so one still on its way would
/// drop what a test just cached. Notices are handled in order, and an `oauth2:` one is passed on
/// to the realtime client it names, touching no total: when it arrives, the earlier ones are
/// behind.
async fn notices_handled(app: &Arc<App>, database: &tokio_postgres::Client) {
    let open = Request::get("/api/realtime").body(Body::empty()).unwrap();
    let response = server::router(app.clone()).oneshot(open).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body();
    let mut received = String::new();
    while !received.contains("\n\n") {
        let frame = stream.frame().await.expect("PB_CONNECT").unwrap();
        received.push_str(&String::from_utf8_lossy(frame.data_ref().unwrap()));
    }
    let data = received.lines().find_map(|l| l.strip_prefix("data:"));
    let connected: Value = serde_json::from_str(data.unwrap()).unwrap();
    let id = connected["clientId"].as_str().unwrap();
    let body = json!({ "clientId": id, "subscriptions": ["@oauth2"] });
    let (status, res) = call(app, None, "POST", "/api/realtime", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    let notice = format!("oauth2:{}", json!({ "state": id }));
    // (sent again until it arrives: one sent before the instance listens is lost)
    for _ in 0..100 {
        database
            .execute("SELECT pg_notify('slonbase', $1)", &[&notice])
            .await
            .unwrap();
        let next = tokio::time::timeout(Duration::from_millis(100), stream.frame()).await;
        if let Ok(Some(Ok(frame))) = next {
            if String::from_utf8_lossy(frame.data_ref().unwrap()).contains("@oauth2") {
                return;
            }
        }
    }
    panic!("the instance handled no notice");
}

/// A write to one collection keeps the cached totals of the others, and drops those of the
/// lists whose rule reads it. (Rows inserted with the realtime triggers off are changes nothing
/// reports, so a total that doesn't count them is one served from the cache.)
#[tokio::test]
async fn a_write_drops_only_the_totals_that_read_its_collection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let admin = Some(admin.as_str());
    let create = |body: Value| call(&app, admin, "POST", "/api/collections", Some(body));
    let (status, res) = create(json!({
        "name": "notes", "fields": [{ "name": "title", "type": "text" }],
        "listRule": "", "createRule": "",
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, others) = create(json!({
        "name": "others", "fields": [{ "name": "title", "type": "text" }],
        "listRule": "", "createRule": "", "updateRule": "",
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{others}");
    let (status, res) = create(json!({
        "name": "linked",
        "fields": [{ "name": "rel", "type": "relation", "collectionId": others["id"], "maxSelect": 1 }],
        "listRule": "rel.title = 'x'",
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let list_total = |name: &'static str| {
        let app = app.clone();
        async move {
            let (status, res) = call(
                &app,
                None,
                "GET",
                &format!("/api/collections/{name}/records?perPage=1"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{res}");
            res["totalItems"].as_i64().unwrap()
        }
    };
    let client = tdb.pool().get().await.unwrap();
    let silently = |sql: String| {
        let client = &client;
        async move {
            client
                .batch_execute(&format!(
                    "BEGIN; SET LOCAL slonbase.realtime = off; {sql}; COMMIT"
                ))
                .await
                .unwrap();
        }
    };

    // (no event for this record: the poller would drop the totals that read `others` when it
    // got to it, which may be late)
    silently("INSERT INTO slonbase.others (id, title) VALUES ('silent000000003', 'x')".into())
        .await;
    notices_handled(&app, &client).await;

    assert_eq!(list_total("notes").await, 0);
    assert_eq!(list_total("linked").await, 0);
    silently("INSERT INTO slonbase.notes (id, title) VALUES ('silent000000001', 'n')".into()).await;
    silently(
        "INSERT INTO slonbase.linked (id, rel) VALUES ('silent000000002', 'silent000000003')"
            .into(),
    )
    .await;
    assert_eq!(list_total("notes").await, 0, "served from the cache");
    assert_eq!(list_total("linked").await, 0, "served from the cache");

    // a write to `others`: the notes' total stays cached, the one whose rule reads `others` goes
    let (status, res) = call(
        &app,
        None,
        "POST",
        "/api/collections/others/records",
        Some(json!({ "title": "y" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(list_total("linked").await, 1, "the rule reads `others`");
    assert_eq!(list_total("notes").await, 0, "`notes` didn't change");

    // and a write to `notes` drops its own
    let (status, res) = call(
        &app,
        None,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "title": "m" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(list_total("notes").await, 2);
    tdb.drop_db().await;
}

/// Deleting an auth record drops the cached totals of its OAuth2 links, which go with it, before
/// the delete answers.
#[tokio::test]
async fn deleting_an_account_drops_the_total_of_its_links() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let admin = Some(admin.as_str());
    let (status, users) = call(
        &app,
        admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "users", "type": "auth", "createRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{users}");
    let client = tdb.pool().get().await.unwrap();
    let links = || async {
        let (status, res) = call(
            &app,
            admin,
            "GET",
            "/api/collections/_externalAuths/records?perPage=1",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res["totalItems"].as_i64().unwrap()
    };
    for round in 0..20 {
        let email = format!("u{round}@example.com");
        let (status, user) = call(
            &app,
            None,
            "POST",
            "/api/collections/users/records",
            Some(json!({
                "email": email, "password": "password123", "passwordConfirm": "password123",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{user}");
        let id = user["id"].as_str().unwrap();
        client
            .execute(
                r#"INSERT INTO slonbase."_externalAuths"
                       (id, "collectionRef", "recordRef", provider, "providerId", created, updated)
                   VALUES ($1, $2, $3, 'github', $1, now(), now())"#,
                &[
                    &format!("link{round:011}"),
                    &users["id"].as_str().unwrap(),
                    &id,
                ],
            )
            .await
            .unwrap();
        // (the link's insert is counted once the poller reads it)
        eventually_links(&links, 1).await;
        let (status, res) = call(
            &app,
            admin,
            "DELETE",
            &format!("/api/collections/users/records/{id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
        assert_eq!(links().await, 0, "round {round}");
    }
    tdb.drop_db().await;
}

async fn eventually_links<F, Fut>(links: &F, want: i64)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = i64>,
{
    for _ in 0..100 {
        if links().await == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(links().await, want);
}

/// Truncates drop the cached totals of what they deleted before they answer, also when no event
/// reports the deletes (the realtime trigger of the collections is off here, so a total that
/// stays is one served from the cache): in one statement, and record by record (a relation
/// refers to `notes`).
#[tokio::test]
async fn a_truncate_drops_the_totals_of_what_it_deleted() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let admin = Some(admin.as_str());
    let create = |body: Value| call(&app, admin, "POST", "/api/collections", Some(body));
    for name in ["notes", "others"] {
        let (status, res) = create(json!({
            "name": name, "fields": [{ "name": "title", "type": "text" }], "listRule": "",
        }))
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let (status, notes) = call(&app, admin, "GET", "/api/collections/notes", None).await;
    assert_eq!(status, StatusCode::OK, "{notes}");
    let (status, res) = create(json!({
        "name": "pins",
        "fields": [{ "name": "note", "type": "relation", "collectionId": notes["id"], "maxSelect": 1 }],
    }))
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let list_total = |name: &'static str| {
        let app = app.clone();
        async move {
            let (status, res) = call(
                &app,
                None,
                "GET",
                &format!("/api/collections/{name}/records?perPage=1"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{res}");
            res["totalItems"].as_i64().unwrap()
        }
    };
    let client = tdb.pool().get().await.unwrap();
    for name in ["notes", "others"] {
        client
            .batch_execute(&format!(
                "ALTER TABLE slonbase.{name} DISABLE TRIGGER _slonbase_realtime;
                 INSERT INTO slonbase.{name} (id, title)
                 SELECT '{name}' || lpad(g::text, 15 - length('{name}'), '0'), 'x'
                 FROM generate_series(1, 3) g"
            ))
            .await
            .unwrap();
    }
    notices_handled(&app, &client).await;

    for name in ["notes", "others"] {
        assert_eq!(list_total(name).await, 3, "{name}");
        let (status, res) = call(
            &app,
            admin,
            "DELETE",
            &format!("/api/collections/{name}/truncate"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
        assert_eq!(list_total(name).await, 0, "{name}");
    }
    tdb.drop_db().await;
}

/// An import drops the cached total of its collection before it answers (it records no
/// realtime events, unless asked to).
#[tokio::test]
async fn an_import_drops_the_total_of_its_collection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let (status, res) = call(
        &app,
        Some(admin.as_str()),
        "POST",
        "/api/collections",
        Some(json!({
            "name": "notes", "fields": [{ "name": "title", "type": "text" }], "listRule": "",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    notices_handled(&app, &client).await;

    assert_eq!(total_of(&app, "notes").await, 0);
    let auth = format!("Bearer {admin}");
    let (status, _, body) = raw_request(
        &app,
        "POST",
        "/api/collections/notes/import?format=ndjson",
        &[("authorization", auth.as_str())],
        b"{\"title\":\"a\"}\n{\"title\":\"b\"}\n".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(total_of(&app, "notes").await, 2);
    tdb.drop_db().await;
}

/// The total of a collection's list, as anyone sees it.
async fn total_of(app: &Arc<App>, collection: &str) -> i64 {
    let (status, res) = call(
        app,
        None,
        "GET",
        &format!("/api/collections/{collection}/records?perPage=1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["totalItems"].as_i64().unwrap()
}

/// A write through the SQL console, which may be one the realtime triggers don't see (a
/// `TRUNCATE`), is told to the other instances once it commits: their cached totals go.
#[tokio::test]
async fn a_write_through_the_sql_console_is_told_to_the_other_instances() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app_configured(&tdb, Default::default(), |o| {
        o.sql_console = Some(true);
        o.sql_console_writes = Some(true);
    })
    .await;
    let (listening, mut connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    let (sender, mut said) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(message)) = std::future::poll_fn(|cx| connection.poll_message(cx)).await {
            if let tokio_postgres::AsyncMessage::Notification(notice) = message {
                let _ = sender.send(notice.payload().to_string());
            }
        }
    });
    listening.batch_execute("LISTEN slonbase").await.unwrap();

    let (status, res) = call(
        &app,
        Some(admin.as_str()),
        "POST",
        "/api/sql",
        Some(json!({ "query": "CREATE TABLE public.scratch (n int); TRUNCATE public.scratch" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let told = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(payload) = said.recv().await {
            if payload == "counts" {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(told, "the other instances are told");
    tdb.drop_db().await;
}

/// The notices that reach an instance from the others, as instances of any version send them:
/// `counts` drops every cached total, `changed` (and `event:{id}`, which instances before 1.7
/// sent) only wakes the reader of new events, and one this instance doesn't know is ignored
/// without stopping it from handling the next.
#[tokio::test]
async fn notices_from_other_instances() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let (status, res) = call(
        &app,
        Some(&admin),
        "POST",
        "/api/collections",
        Some(json!({ "name": "notes", "fields": [{ "name": "title", "type": "text" }], "listRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    notices_handled(&app, &client).await;
    let notify = |payload: &'static str| {
        let client = &client;
        async move {
            client
                .execute("SELECT pg_notify('slonbase', $1)", &[&payload])
                .await
                .unwrap();
        }
    };

    assert_eq!(total(&app, None, "").await, 0);
    // (no event for this record: nothing but a notice says the total is stale)
    client
        .batch_execute(
            "BEGIN; SET LOCAL slonbase.realtime = off;
             INSERT INTO slonbase.notes (id, title) VALUES ('silent000000001', 'n'); COMMIT",
        )
        .await
        .unwrap();
    for payload in [
        "changed",
        "event:1",
        "",
        "unknown",
        "collections:extra",
        "settingsx",
        "forward:x",
        "forward:not-a-number:instance:client",
        "forwarded:x:1",
        "ping:x",
        "ping:someone:not-a-number",
        "oauth2:not json",
        "oauth2:{}",
    ] {
        notify(payload).await;
    }
    notices_handled(&app, &client).await;
    assert_eq!(total(&app, None, "").await, 0, "served from the cache");

    notify("counts").await;
    notices_handled(&app, &client).await;
    assert_eq!(total(&app, None, "").await, 1, "every total dropped");

    drop(client);
    drop(app);
    tdb.drop_db().await;
}
