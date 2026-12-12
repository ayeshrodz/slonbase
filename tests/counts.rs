//! List totals served from the count cache stay exact: after writes through the API, writes by
//! other programs (the realtime triggers' notifications), truncates through the SQL console,
//! and for rules that depend on the caller or on the time. Needs PostgreSQL.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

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

    // (no event for this one: the poller would drop the totals that read `others` when it got
    // to it, which may be late)
    silently("INSERT INTO slonbase.others (id, title) VALUES ('silent000000003', 'x')".into())
        .await;

    // Creating the collections made the instance send itself notices, and one handled late drops
    // every total. Notices are handled in order: once the total that this one drops is counted
    // again, the earlier ones are behind.
    assert_eq!(list_total("notes").await, 0);
    silently("INSERT INTO slonbase.notes (id, title) VALUES ('silent000000004', 'n')".into()).await;
    client
        .batch_execute("SELECT pg_notify('slonbase', 'counts')")
        .await
        .unwrap();
    for _ in 0..500 {
        if list_total("notes").await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(list_total("notes").await, 1);
    assert_eq!(list_total("linked").await, 0);
    silently("INSERT INTO slonbase.notes (id, title) VALUES ('silent000000001', 'n')".into()).await;
    silently(
        "INSERT INTO slonbase.linked (id, rel) VALUES ('silent000000002', 'silent000000003')"
            .into(),
    )
    .await;
    assert_eq!(list_total("notes").await, 1, "served from the cache");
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
    assert_eq!(list_total("notes").await, 1, "`notes` didn't change");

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
    assert_eq!(list_total("notes").await, 3);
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
