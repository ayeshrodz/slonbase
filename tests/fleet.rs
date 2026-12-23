//! Several instances on one database: tokens (stateless, and revoked everywhere at once), the
//! self-test of the notification path and what Health says about it, and `listen_url`. See
//! `scripts/fleet-test/` for the same questions asked of real processes behind a balancer.

mod common;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::*;
use slonbase::realtime::{SyncState, check_sync};
use slonbase::server;

async fn as_admin(
    app: &std::sync::Arc<slonbase::app::App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

/// A second instance on the same database, bootstrapped and aware of the first.
async fn second_instance(tdb: &TestDb) -> (std::sync::Arc<slonbase::app::App>, tempfile::TempDir) {
    let (dir, config) = temp_config();
    let app = new_app(&config, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    (app, dir)
}

async fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

/// Tokens carry no session: one instance's token works on the others, and a new token key
/// (a password change, or `revoke-tokens`) ends every token of the record on all of them.
#[tokio::test]
async fn tokens_work_on_every_instance_and_are_revoked_on_all_of_them() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, admin, _dir1) = ready_app(&tdb).await;
    let (second, _dir2) = second_instance(&tdb).await;

    // a superuser token from the first instance works on the second
    let (status, body) = as_admin(&second, &admin, "GET", "/api/collections", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = as_admin(
        &first,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "members", "type": "auth", "listRule": "", "viewRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        wait_for(|| second.core().unwrap().registry().get("members").is_some()).await,
        "the second instance has the collection"
    );
    let mut ids = Vec::new();
    for name in ["ann", "bob"] {
        let (status, body) = as_admin(
            &first,
            &admin,
            "POST",
            "/api/collections/members/records",
            Some(json!({
                "email": format!("{name}@example.com"),
                "password": "a-long-password-1",
                "passwordConfirm": "a-long-password-1",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        ids.push(body["id"].as_str().unwrap().to_string());
    }
    let sign_in = |email: &'static str| {
        let (first, second) = (first.clone(), second.clone());
        async move {
            let (status, body) = request(
                &first,
                "POST",
                "/api/collections/members/auth-with-password",
                &[],
                Some(json!({ "identity": email, "password": "a-long-password-1" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let token = body["token"].as_str().unwrap().to_string();
            // signed in on the first instance, refreshed on the second
            let (status, _) = request(
                &second,
                "POST",
                "/api/collections/members/auth-refresh",
                &[("authorization", token.as_str())],
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            token
        }
    };
    let ann = sign_in("ann@example.com").await;
    let bob = sign_in("bob@example.com").await;
    let revoke = |app: &std::sync::Arc<slonbase::app::App>, id: &str, token: &str| {
        let (app, uri, token) = (
            app.clone(),
            format!("/api/collections/members/records/{id}/revoke-tokens"),
            token.to_string(),
        );
        async move {
            request(
                &app,
                "POST",
                &uri,
                &[("authorization", token.as_str())],
                None,
            )
            .await
        }
    };

    // somebody else can't revoke ann's tokens; ann can, through the second instance
    let (status, _) = revoke(&second, &ids[0], &bob).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &second,
        "POST",
        &format!("/api/collections/members/records/{}/revoke-tokens", ids[0]),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = revoke(&second, &ids[0], &ann).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // her old token is refused by both instances, bob's still works on both
    for app in [&first, &second] {
        let (status, _) = request(
            app,
            "POST",
            "/api/collections/members/auth-refresh",
            &[("authorization", ann.as_str())],
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "ann's token after revoking"
        );
        let (status, _) = request(
            app,
            "POST",
            "/api/collections/members/auth-refresh",
            &[("authorization", bob.as_str())],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "bob's token is untouched");
    }
    // a superuser can revoke bob's, and a record that doesn't exist is a 404
    let (status, body) = as_admin(
        &first,
        &admin,
        "POST",
        &format!("/api/collections/members/records/{}/revoke-tokens", ids[1]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = request(
        &second,
        "POST",
        "/api/collections/members/auth-refresh",
        &[("authorization", bob.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = as_admin(
        &second,
        &admin,
        "POST",
        "/api/collections/members/records/doesnotexist001/revoke-tokens",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // a password change does the same, on every instance
    let carol = sign_in("ann@example.com").await;
    let (status, body) = as_admin(
        &second,
        &admin,
        "PATCH",
        &format!("/api/collections/members/records/{}", ids[0]),
        Some(json!({ "password": "another-password-2", "passwordConfirm": "another-password-2" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = request(
        &first,
        "POST",
        "/api/collections/members/auth-refresh",
        &[("authorization", carol.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    drop((first, second));
    tdb.drop_db().await;
}

/// Instances send themselves a notification through the database and expect it back; Health
/// says so when it doesn't arrive, which is what a pooler in transaction mode does.
#[tokio::test]
async fn health_says_whether_notifications_arrive() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    check_sync(&core).await;
    assert_eq!(core.realtime.sync_state(), SyncState::Working);
    let (_, body) = as_admin(&app, &admin, "GET", "/api/system/status", None).await;
    let ids: Vec<&str> = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] != "ok")
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert!(
        !ids.contains(&"sync"),
        "no complaint while it works: {ids:?}"
    );

    // a listener that listens somewhere else never hears the pings: the same as a pooler
    // dropping LISTEN. (Another database on the server: notifications don't cross databases.)
    let other = format!("slonbase_test_{}", slonbase::ids::random_id(10));
    admin_exec(&tdb.admin_url, &format!("CREATE DATABASE {other}")).await;
    let other_url = with_database(&tdb.admin_url, &other);
    let (dir2, config2) = temp_config();
    let deaf = new_app_configured(
        &config2,
        Some(tdb.url.clone()),
        slonbase::Extensions::default(),
        |o| o.database_listen_url = Some(other_url.clone()),
    );
    deaf.bootstrap().await.unwrap();
    let deaf_core = deaf.core().unwrap();
    check_sync(&deaf_core).await;
    assert_eq!(deaf_core.realtime.sync_state(), SyncState::Broken);
    // (after two pings in a row are lost the listener is replaced, and while the new connection
    // is being opened Health says that there is none)
    let started = std::time::Instant::now();
    let sync = loop {
        let (status, body) = as_admin(&deaf, &admin, "GET", "/api/system/status", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sync = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "sync")
            .expect("a sync check")
            .clone();
        let detail = sync["detail"].as_str().unwrap();
        if !detail.contains("isn't open") || started.elapsed() > std::time::Duration::from_secs(30)
        {
            break sync;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(sync["status"], "error");
    let detail = sync["detail"].as_str().unwrap();
    assert!(
        detail.contains("listen_url") && detail.contains("transaction mode"),
        "the check names the cause and the fix: {detail}"
    );

    // a listen_url that points at the same database works, and is what the docs recommend
    let (dir3, config3) = temp_config();
    let direct = new_app_configured(
        &config3,
        Some(tdb.url.clone()),
        slonbase::Extensions::default(),
        |o| o.database_listen_url = Some(tdb.url.clone()),
    );
    direct.bootstrap().await.unwrap();
    let direct_core = direct.core().unwrap();
    check_sync(&direct_core).await;
    assert_eq!(direct_core.realtime.sync_state(), SyncState::Working);

    drop((app, deaf, direct, core, deaf_core, direct_core, dir2, dir3));
    admin_exec(
        &tdb.admin_url,
        &format!("DROP DATABASE IF EXISTS {other} WITH (FORCE)"),
    )
    .await;
    tdb.drop_db().await;
}

/// Health counts the server's connections against its limit, whoever holds them.
#[tokio::test]
async fn health_reports_the_connection_budget_only_when_it_is_nearly_spent() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let (status, body) = as_admin(&app, &admin, "GET", "/api/system/status", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "connections"),
        "a mostly idle server isn't flagged"
    );
    drop(app);
    tdb.drop_db().await;
}

/// Health lists every instance that shares the database, with what each reports about itself;
/// one that went quiet stays in view (and isn't counted as live) for ten minutes, and an
/// instance that says it doesn't get the others' changes is named by the others' checks.
#[tokio::test]
async fn health_lists_the_instances_sharing_the_database() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, admin, _dir1) = ready_app(&tdb).await;
    let (_second, _dir2) = second_instance(&tdb).await;
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    // both report in, with their details (the heartbeat is the listener's, every 20 seconds)
    let mut reported = 0_i64;
    for _ in 0..400 {
        reported = client
            .query_one(
                "SELECT count(*) FROM _slonbase.instances WHERE info ? 'version'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        if reported == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(reported, 2, "both instances report their details");

    let (status, body) = as_admin(&first, &admin, "GET", "/api/system/status", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let instances = body["instances"].as_array().unwrap();
    assert_eq!(instances.len(), 2, "{body}");
    assert_eq!(instances.iter().filter(|i| i["current"] == true).count(), 1);
    for instance in instances {
        assert_eq!(instance["live"], true, "{instance}");
        assert_eq!(instance["version"], env!("CARGO_PKG_VERSION"));
        assert!(instance["ageSeconds"].as_i64().unwrap() >= 0);
        assert!(instance["uptimeSeconds"].as_u64().is_some(), "{instance}");
        assert!(instance["pool"]["max"].as_u64().unwrap() > 0, "{instance}");
        assert!(instance["sync"].is_string(), "{instance}");
    }

    // one that went quiet three minutes ago, one that left eleven minutes ago (it's not listed
    // any more) and one that is live and doesn't get the others' notifications
    client
        .batch_execute(
            "INSERT INTO _slonbase.instances (id, seen, info) VALUES
               ('quiet', now() - interval '3 minutes', '{\"host\": \"web-9\"}'),
               ('left', now() - interval '11 minutes', '{\"host\": \"web-7\"}'),
               ('stuck', now(), '{\"host\": \"web-8\", \"sync\": \"broken\"}')",
        )
        .await
        .unwrap();
    let (_, body) = as_admin(&first, &admin, "GET", "/api/system/status", None).await;
    let instances = body["instances"].as_array().unwrap();
    let find = |id: &str| instances.iter().find(|i| i["id"] == id);
    assert_eq!(instances.len(), 4, "{body}");
    assert!(find("left").is_none(), "{body}");
    let quiet = find("quiet").expect("a quiet instance stays listed");
    assert_eq!(quiet["live"], false);
    assert!(quiet["ageSeconds"].as_i64().unwrap() >= 180, "{quiet}");
    assert_eq!(quiet["host"], "web-9");
    assert_eq!(find("stuck").unwrap()["live"], true);

    let check = |id: &str| {
        body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
    };
    let other = check("sync-other").expect("the check about the other instance");
    assert_eq!(other["status"], "error");
    assert!(
        other["detail"].as_str().unwrap().contains("web-8"),
        "{other}"
    );
    // and "instances stay in step" isn't said while one of them doesn't
    assert!(check("sync").is_none(), "{body}");
    // the quiet one isn't counted: the live ones are this one, the second and the stuck one
    let storage = check("shared-storage").expect("local files with several instances");
    assert!(
        storage["detail"]
            .as_str()
            .unwrap()
            .starts_with("3 instances"),
        "{storage}"
    );

    tdb.drop_db().await;
}

/// Records imported with their realtime events off record no event, so the other instances
/// can't learn from the outbox that the collection changed: the instance that imported tells
/// them, and a total they cached counts the imported records at once, not when it expires.
#[tokio::test]
async fn an_import_without_events_drops_the_totals_of_the_other_instances() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, admin, _dir) = ready_app(&tdb).await;
    let (second, _dir2) = second_instance(&tdb).await;
    let (status, body) = as_admin(
        &first,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "items", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        wait_for(|| second.core().unwrap().registry().get("items").is_some()).await,
        "the second instance has the collection"
    );
    let total = async |app: &std::sync::Arc<slonbase::app::App>| {
        let uri = "/api/collections/items/records?perPage=1";
        let (status, body) = as_admin(app, &admin, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["totalItems"].as_i64().unwrap()
    };

    // only the notice may drop a cached total, not its age
    second
        .core()
        .unwrap()
        .set_count_cache_ttl_for_tests(Duration::from_secs(600));

    // a write with an event, read by the second instance: its reader drops the totals of the
    // collections an event is of before it delivers the event, so once a subscriber there has
    // it, no event is left to drop the total cached below
    let open = Request::get("/api/realtime").body(Body::empty()).unwrap();
    let response = server::router(second.clone()).oneshot(open).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body();
    let mut received = String::new();
    let next = async |stream: &mut Body, received: &mut String| {
        let frame = tokio::time::timeout(Duration::from_secs(5), stream.frame())
            .await
            .expect("an event in time")
            .expect("an open stream")
            .unwrap();
        if let Ok(data) = frame.into_data() {
            received.push_str(&String::from_utf8_lossy(&data));
        }
    };
    while !received.contains("\n\n") {
        next(&mut stream, &mut received).await;
    }
    let data = received.lines().find_map(|l| l.strip_prefix("data:"));
    let connected: Value = serde_json::from_str(data.unwrap()).unwrap();
    let body = json!({ "clientId": connected["clientId"], "subscriptions": ["items/*"] });
    let (status, res) = as_admin(&second, &admin, "POST", "/api/realtime", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, body) = as_admin(
        &first,
        &admin,
        "POST",
        "/api/collections/items/records",
        Some(json!({ "title": "one" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    received.clear();
    while !received.contains("\"one\"") {
        next(&mut stream, &mut received).await;
    }

    // cached there now; the import records no event
    assert_eq!(total(&second).await, 1);
    let auth = format!("Bearer {admin}");
    let (status, _, body) = raw_request(
        &first,
        "POST",
        "/api/collections/items/import?format=ndjson",
        &[("authorization", auth.as_str())],
        b"{\"title\":\"two\"}\n{\"title\":\"three\"}\n".to_vec(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(total(&first).await, 3);
    // (a total still at 1 is one the import left stale)
    let started = std::time::Instant::now();
    while total(&second).await != 3 && started.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        total(&second).await,
        3,
        "the second instance counts the imported records"
    );

    drop((stream, first, second));
    tdb.drop_db().await;
}

/// A TCP proxy to the database that can stop passing bytes on the connections open now, without
/// closing them (a host that vanished, a firewall that forgot them). Later ones work.
async fn stalling_proxy(to: String) -> (u16, std::sync::Arc<tokio::sync::watch::Sender<u32>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let generation = std::sync::Arc::new(tokio::sync::watch::Sender::new(0));
    let stalls = generation.clone();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let to = to.clone();
            let mut stall = stalls.subscribe();
            stall.borrow_and_update();
            tokio::spawn(async move {
                let mut server = tokio::net::TcpStream::connect(to).await.unwrap();
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut client, &mut server) => return,
                    _ = stall.changed() => {}
                }
                // held open, with nothing passing either way
                std::future::pending::<()>().await;
                drop((client, server));
            });
        }
    });
    (port, generation)
}

/// The URL of the same database through a proxy on `port`, and the address it stands for.
fn through_proxy(url: &str, port: u16) -> (String, String) {
    let config: tokio_postgres::Config = url.parse().unwrap();
    let tokio_postgres::config::Host::Tcp(host) = &config.get_hosts()[0] else {
        panic!("a TCP database URL");
    };
    let address = format!("{host}:{}", config.get_ports().first().unwrap_or(&5432));
    let proxied = url.replacen(&address, &format!("127.0.0.1:{port}"), 1);
    assert_ne!(proxied, url, "the URL names its host and port");
    (proxied, address)
}

/// Rules and the signing secret are compared with the database on their own, so a change whose
/// notice never arrived (here: made without one) is applied anyway.
#[tokio::test]
async fn a_change_nobody_announced_is_applied() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let (status, body) = as_admin(
        &app,
        &admin,
        "POST",
        "/api/collections",
        Some(json!({ "name": "notes", "type": "base", "listRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list = || request(&app, "GET", "/api/collections/notes/records", &[], None);
    assert_eq!(list().await.0, StatusCode::OK);

    let client = tdb.pool().get().await.unwrap();
    client
        .execute(
            "UPDATE _slonbase.collections SET data = data || '{\"listRule\": null}' \
             WHERE name = 'notes'",
            &[],
        )
        .await
        .unwrap();
    assert!(within_seconds(15, async || list().await.0 == StatusCode::FORBIDDEN).await);

    // another signing secret ends the tokens signed with the old one
    client
        .execute(
            "UPDATE _slonbase.params SET value = to_jsonb(repeat('s', 32)) WHERE key = 'auth_secret'",
            &[],
        )
        .await
        .unwrap();
    assert!(
        within_seconds(15, async || {
            as_admin(&app, &admin, "GET", "/api/collections", None)
                .await
                .0
                == StatusCode::UNAUTHORIZED
        })
        .await
    );

    // a secret this instance can't open (sealed with a key it wasn't given) doesn't keep the
    // rules from being compared
    client
        .batch_execute(
            "UPDATE _slonbase.params SET value = '{\"sealed\": \"x\"}' WHERE key = 'auth_secret';
             UPDATE _slonbase.collections SET data = data || '{\"listRule\": \"\"}' WHERE name = 'notes'",
        )
        .await
        .unwrap();
    assert!(within_seconds(15, async || list().await.0 == StatusCode::OK).await);

    drop(app);
    tdb.drop_db().await;
}

async fn within_seconds(seconds: u64, mut done: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..seconds * 10 {
        if done().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// A listener whose connection went silent is replaced, and hears the others again.
#[tokio::test]
async fn a_silent_listener_is_replaced() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, admin, _dir1) = ready_app(&tdb).await;
    let config: tokio_postgres::Config = tdb.url.parse().unwrap();
    let tokio_postgres::config::Host::Tcp(host) = &config.get_hosts()[0] else {
        return;
    };
    let address = format!("{host}:{}", config.get_ports().first().unwrap_or(&5432));
    let (port, stall) = stalling_proxy(address.clone()).await;
    let listen_url = through_proxy(&tdb.url, port).0;
    let (dir2, config2) = temp_config();
    let second = new_app_configured(
        &config2,
        Some(tdb.url.clone()),
        slonbase::Extensions::default(),
        |o| o.database_listen_url = Some(listen_url.clone()),
    );
    second.bootstrap().await.unwrap();
    let core = second.core().unwrap();
    assert!(
        within_seconds(15, async || {
            check_sync(&core).await;
            core.realtime.sync_state() == SyncState::Working
        })
        .await
    );

    stall.send_modify(|n| *n += 1);
    check_sync(&core).await;
    assert_eq!(core.realtime.sync_state(), SyncState::Broken);
    check_sync(&core).await;
    assert!(
        within_seconds(15, async || {
            check_sync(&core).await;
            core.realtime.sync_state() == SyncState::Working
        })
        .await,
        "a new connection hears the pings again"
    );
    // and what the others change arrives: settings are otherwise read once a minute
    let (status, body) = as_admin(
        &first,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Heard" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(within_seconds(10, async || core.settings().meta.app_name == "Heard").await);

    drop((first, second, core, dir2));
    tdb.drop_db().await;
}

/// The pool works and the address to listen on doesn't: a job due every minute runs all the
/// same, and Health says that the instance can't listen.
async fn runs_its_jobs_and_says_it_cannot_listen(listen_url: String) {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app_configured(&tdb, slonbase::Extensions::default(), |o| {
        o.database_listen_url = Some(listen_url)
    })
    .await;
    let events = json!({ "name": "events", "fields": [{ "name": "title", "type": "text" }] });
    let (status, res) = as_admin(&app, &token, "POST", "/api/collections", Some(events)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let job = json!({
        "name": "Every minute", "type": "cleanup", "expression": "* * * * *", "enabled": true,
        "config": { "collection": "events", "filter": "title = 'old'" },
    });
    let (status, job) = as_admin(&app, &token, "POST", "/api/crons", Some(job)).await;
    assert_eq!(status, StatusCode::OK, "{job}");
    let runs = format!(
        "/api/jobs/runs?kind=cron&job={}",
        job["id"].as_str().unwrap()
    );
    let mut ran = false;
    for _ in 0..450 {
        let (_, res) = as_admin(&app, &token, "GET", &runs, None).await;
        ran = res["total"].as_i64().unwrap_or(0) >= 1;
        if ran {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(ran, "the job didn't run without a listener");
    let (status, body) = as_admin(&app, &token, "GET", "/api/system/status", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sync = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "sync")
        .expect("a sync check");
    assert_eq!(sync["status"], "error", "{sync}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scheduled_jobs_run_and_health_tells_when_nothing_can_listen() {
    let refused = "postgres://nobody@127.0.0.1:1/nowhere".to_string();
    runs_its_jobs_and_says_it_cannot_listen(refused).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listening_connection_that_is_never_answered_does_not_stop_the_schedule() {
    // (accepts the connection and says nothing)
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            held.push(silent.accept().await.unwrap().0);
        }
    });
    let url = format!("postgres://nobody@127.0.0.1:{port}/nowhere");
    runs_its_jobs_and_says_it_cannot_listen(url).await;
}

/// An instance that can't listen reads the settings before it runs what is due, so a job
/// switched off through another one doesn't stay on until the once-a-minute refresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_listener_the_schedule_goes_by_the_stored_settings() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, admin, _dir1) = ready_app(&tdb).await;
    let events = json!({ "name": "events", "fields": [{ "name": "title", "type": "text" }] });
    let (status, res) = as_admin(&first, &admin, "POST", "/api/collections", Some(events)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let job = json!({
        "name": "Nightly", "type": "cleanup", "expression": "0 3 * * *", "enabled": true,
        "config": { "collection": "events", "filter": "title = 'old'" },
    });
    let (status, job) = as_admin(&first, &admin, "POST", "/api/crons", Some(job)).await;
    assert_eq!(status, StatusCode::OK, "{job}");

    let (dir2, config2) = temp_config();
    let second = new_app_configured(
        &config2,
        Some(tdb.url.clone()),
        slonbase::Extensions::default(),
        |o| o.database_listen_url = Some("postgres://nobody@127.0.0.1:1/nowhere".into()),
    );
    second.bootstrap().await.unwrap();
    let core = second.core().unwrap();
    assert!(core.settings().cron_jobs[0].enabled);

    let uri = format!("/api/crons/{}", job["id"].as_str().unwrap());
    let off = json!({ "enabled": false });
    let (status, res) = as_admin(&first, &admin, "PATCH", &uri, Some(off)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the schedule is looked at every 20 seconds, the periodic refresh comes after 60
    assert!(within_seconds(35, async || !core.settings().cron_jobs[0].enabled).await);

    drop((first, second, core, dir2));
    tdb.drop_db().await;
}
