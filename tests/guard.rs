//! Rate limits and the superuser IP allowlist. Client IPs come from a trusted
//! `X-Forwarded-For` header (tests don't go through a socket). See `setup_flow.rs` for how
//! to point the tests at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn call(
    app: &Arc<App>,
    ip: &str,
    token: Option<&str>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = token.map(|t| format!("Bearer {t}"));
    let mut headers = vec![("x-forwarded-for", ip)];
    if let Some(auth) = &auth {
        headers.push(("authorization", auth.as_str()));
    }
    request(app, method, uri, &headers, body).await
}

#[tokio::test]
async fn rate_limits() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let admin = |method: &'static str, uri: &'static str, body: Option<Value>| {
        let (app, token) = (app.clone(), token.clone());
        async move { call(&app, "10.0.0.1", Some(&token), method, uri, body).await }
    };
    // a new installation starts with the default rules on
    let (_, settings) = admin("GET", "/api/settings", None).await;
    assert_eq!(settings["rateLimits"]["enabled"], true, "{settings}");
    assert_eq!(settings["rateLimits"]["rules"][0]["label"], "*:auth");
    let (status, res) = admin(
        "POST",
        "/api/collections",
        Some(json!({ "name": "users", "type": "auth", "createRule": "", "listRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(
        "PATCH",
        "/api/settings",
        Some(json!({
            "trustedProxy": { "headers": ["X-Forwarded-For"] },
            "rateLimits": {
                "enabled": true,
                "excludedIPs": ["192.168.0.0/16"],
                "rules": [
                    { "label": "*:auth", "duration": 60, "maxRequests": 2 },
                    { "label": "users:list", "audience": "@guest", "duration": 60, "maxRequests": 1 },
                    { "label": "/api/", "duration": 60, "maxRequests": 100 },
                ],
            },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let login = json!({ "identity": "nobody@example.com", "password": "wrong-password" });
    let sign_in = |ip: &'static str| {
        let (app, login) = (app.clone(), login.clone());
        async move {
            call(
                &app,
                ip,
                None,
                "POST",
                "/api/collections/users/auth-with-password",
                Some(login),
            )
            .await
            .0
        }
    };
    assert_eq!(sign_in("203.0.113.1").await, StatusCode::BAD_REQUEST);
    assert_eq!(sign_in("203.0.113.1").await, StatusCode::BAD_REQUEST);
    assert_eq!(sign_in("203.0.113.1").await, StatusCode::TOO_MANY_REQUESTS);
    let (_, body) = call(
        &app,
        "203.0.113.1",
        None,
        "POST",
        "/api/collections/users/auth-with-password",
        Some(login.clone()),
    )
    .await;
    assert_eq!(body["message"], "Too Many Requests.");
    assert_eq!(body["status"], 429);
    // the same collection written another way counts against the same rule
    for target in ["%75sers", "u%73ers"] {
        let (status, _) = call(
            &app,
            "203.0.113.1",
            None,
            "POST",
            &format!("/api/collections/{target}/auth-with-password"),
            Some(login.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{target}");
    }
    // per client, and excluded IPs aren't limited
    assert_eq!(sign_in("203.0.113.2").await, StatusCode::BAD_REQUEST);
    for _ in 0..4 {
        assert_eq!(sign_in("192.168.1.10").await, StatusCode::BAD_REQUEST);
    }
    // superusers aren't limited either
    for _ in 0..4 {
        let (status, _) = call(
            &app,
            "203.0.113.1",
            Some(&token),
            "POST",
            "/api/collections/users/auth-with-password",
            Some(login.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // audiences: the guest rule doesn't apply to signed-in records
    call(&app, "10.0.0.2", None, "POST", "/api/collections/users/records", Some(json!({
        "email": "member@example.com", "password": "member-password", "passwordConfirm": "member-password"
    }))).await;
    let (_, member) = call(
        &app,
        "10.0.0.2",
        None,
        "POST",
        "/api/collections/users/auth-with-password",
        Some(json!({
            "identity": "member@example.com", "password": "member-password"
        })),
    )
    .await;
    let member_token = member["token"].as_str().unwrap().to_string();
    let list = |ip: &'static str, token: Option<String>| {
        let app = app.clone();
        async move {
            call(
                &app,
                ip,
                token.as_deref(),
                "GET",
                "/api/collections/users/records",
                None,
            )
            .await
            .0
        }
    };
    assert_eq!(list("198.51.100.1", None).await, StatusCode::OK);
    assert_eq!(
        list("198.51.100.1", None).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        list("198.51.100.1", Some(member_token.clone())).await,
        StatusCode::OK
    );
    assert_eq!(
        list("198.51.100.1", Some(member_token)).await,
        StatusCode::OK
    );

    // changing the rules resets the counters; disabling turns limits off
    let (status, _) = admin(
        "PATCH",
        "/api/settings",
        Some(json!({ "rateLimits": { "rules": [
        { "label": "*:auth", "duration": 60, "maxRequests": 3 },
    ] } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sign_in("203.0.113.1").await, StatusCode::BAD_REQUEST);
    admin(
        "PATCH",
        "/api/settings",
        Some(json!({ "rateLimits": { "enabled": false } })),
    )
    .await;
    for _ in 0..5 {
        assert_eq!(sign_in("203.0.113.9").await, StatusCode::BAD_REQUEST);
    }

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test]
async fn superuser_ips() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, _) = call(
        &app,
        "10.0.0.1",
        Some(&token),
        "PATCH",
        "/api/settings",
        Some(json!({ "trustedProxy": { "headers": ["X-Forwarded-For"] }, "superuserIPs": ["10.0.0.0/8"] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // superuser requests and superuser sign-in only from the allowed IPs
    let (status, _) = call(
        &app,
        "10.9.9.9",
        Some(&token),
        "GET",
        "/api/collections",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &app,
        "8.8.8.8",
        Some(&token),
        "GET",
        "/api/collections",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let login = json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD });
    let (status, _) = call(
        &app,
        "8.8.8.8",
        None,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        Some(login.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // however the collection is written
    for target in ["%5Fsuperusers", "_super%75sers", "pbc_3142635823"] {
        let (status, _) = call(
            &app,
            "8.8.8.8",
            None,
            "POST",
            &format!("/api/collections/{target}/auth-with-password"),
            Some(login.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{target}");
    }
    let (status, _) = call(
        &app,
        "10.1.2.3",
        None,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        Some(login),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // everyone else is unaffected
    let (status, _) = call(&app, "8.8.8.8", None, "GET", "/api/health", None).await;
    assert_eq!(status, StatusCode::OK);

    // a superuser's file token from outside counts as a guest's
    let (status, _) = call(
        &app,
        "10.0.0.1",
        Some(&token),
        "POST",
        "/api/collections",
        Some(json!({
            "name": "docs", "fields": [{ "name": "file", "type": "file", "protected": true }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (content_type, body) = multipart(&[], &[("file", "a.txt", b"secret")]);
    let auth = format!("Bearer {token}");
    let (status, _, created) = raw_request(
        &app,
        "POST",
        "/api/collections/docs/records",
        &[
            ("content-type", content_type.as_str()),
            ("authorization", auth.as_str()),
            ("x-forwarded-for", "10.0.0.1"),
        ],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let record: Value = serde_json::from_slice(&created).unwrap();
    let (_, file_token) = call(
        &app,
        "10.0.0.1",
        Some(&token),
        "POST",
        "/api/files/token",
        None,
    )
    .await;
    let uri = format!(
        "/api/files/docs/{}/{}?token={}",
        record["id"].as_str().unwrap(),
        record["file"].as_str().unwrap(),
        file_token["token"].as_str().unwrap()
    );
    let (status, _, _) = raw_request(
        &app,
        "GET",
        &uri,
        &[("x-forwarded-for", "10.0.0.1")],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) =
        raw_request(&app, "GET", &uri, &[("x-forwarded-for", "8.8.8.8")], vec![]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    drop(app);
    tdb.drop_db().await;
}

/// A `HEAD` runs the handler of a `GET`: it counts against the same limits, those of the
/// collection actions and a rule written for the `GET`.
#[tokio::test]
async fn head_requests_count_against_the_limits_of_get() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let admin = |method: &'static str, uri: &'static str, body: Option<Value>| {
        let (app, token) = (app.clone(), token.clone());
        async move { call(&app, "10.0.0.1", Some(&token), method, uri, body).await }
    };
    let (status, res) = admin(
        "POST",
        "/api/collections",
        Some(json!({ "name": "users", "type": "auth", "listRule": "", "viewRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(
        "PATCH",
        "/api/settings",
        Some(json!({
            "trustedProxy": { "headers": ["X-Forwarded-For"] },
            "rateLimits": {
                "enabled": true,
                "rules": [
                    { "label": "*:list", "duration": 60, "maxRequests": 1 },
                    { "label": "*:view", "duration": 60, "maxRequests": 1 },
                    { "label": "*:file", "duration": 60, "maxRequests": 1 },
                    { "label": "*:listAuthMethods", "duration": 60, "maxRequests": 1 },
                    { "label": "GET /api/health", "duration": 60, "maxRequests": 1 },
                ],
            },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let routes = [
        "/api/collections/users/records",
        "/api/collections/users/aggregate",
        "/api/collections/users/records/aaa",
        "/api/collections/users/records/aaa/history",
        "/api/files/users/aaa/a.png",
        "/api/collections/users/auth-methods",
        "/api/health",
    ];
    for (i, uri) in routes.iter().enumerate() {
        // a GET uses up the limit: a HEAD is refused, and the other way round
        for (n, (first, then)) in [("GET", "HEAD"), ("HEAD", "GET")].iter().enumerate() {
            let ip = format!("203.0.113.{}", i * 2 + n + 1);
            let (status, _) = call(&app, &ip, None, first, uri, None).await;
            assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "{first} {uri}");
            for method in [then, first] {
                let (status, _) = call(&app, &ip, None, method, uri, None).await;
                assert_eq!(
                    status,
                    StatusCode::TOO_MANY_REQUESTS,
                    "{first}, then {method} {uri}"
                );
            }
        }
    }

    drop(app);
    tdb.drop_db().await;
}

/// With several instances on one database, rate limits count the requests of all of them.
#[tokio::test]
async fn rate_limits_are_shared_by_instances() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, token, _dir) = ready_app(&tdb).await;
    let (status, res) = call(
        &first,
        "10.0.0.1",
        Some(&token),
        "POST",
        "/api/collections",
        Some(json!({ "name": "notes", "listRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &first,
        "10.0.0.1",
        Some(&token),
        "PATCH",
        "/api/settings",
        Some(json!({
            "trustedProxy": { "headers": ["X-Forwarded-For"] },
            "rateLimits": { "enabled": true, "rules": [
                { "label": "notes:list", "duration": 60, "maxRequests": 4 },
            ] },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (_dir2, config2) = temp_config();
    let second = new_app(&config2, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    let (core1, core2) = (first.core().unwrap(), second.core().unwrap());
    for _ in 0..200 {
        let settled = core1.realtime.other_instances() == 1
            && core2.realtime.other_instances() == 1
            && core2.settings().rate_limits.enabled;
        if settled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        (
            core1.realtime.other_instances(),
            core2.realtime.other_instances()
        ),
        (1, 1)
    );

    // alternating between the instances, the client gets 4 in all, not 4 from each
    let mut statuses = Vec::new();
    for i in 0..8 {
        let app = if i % 2 == 0 { &first } else { &second };
        let (status, _) = call(
            app,
            "8.8.4.4",
            None,
            "GET",
            "/api/collections/notes/records",
            None,
        )
        .await;
        statuses.push(status.as_u16());
    }
    assert_eq!(statuses, [200, 200, 200, 200, 429, 429, 429, 429]);
    // the shared window says when it ends
    let response = tower::ServiceExt::oneshot(
        slonbase::server::router(second.clone()),
        axum::http::Request::get("/api/collections/notes/records")
            .header("x-forwarded-for", "8.8.4.4")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
    .unwrap();
    let wait: u64 = response.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&wait), "{wait}");
    // another client has its own window
    let (status, _) = call(
        &second,
        "8.8.8.8",
        None,
        "GET",
        "/api/collections/notes/records",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    drop((first, second, core1, core2));
    tdb.drop_db().await;
}

/// The sign-in lockout is on for new installations, locks one identity from one address, and is
/// switched on once for installations that had it off (migration 19).
#[tokio::test]
async fn lockout_is_on_by_default_and_upgraded() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {admin}");
    let headers = [("authorization", auth.as_str())];
    let (_, settings) = request(&app, "GET", "/api/settings", &headers, None).await;
    assert_eq!(
        settings["security"]["loginLockout"]["attempts"], 10,
        "{settings}"
    );

    // ten wrong passwords lock the identity, even with the right one after
    let sign_in = |password: &'static str| {
        let app = app.clone();
        async move {
            request(
                &app,
                "POST",
                "/api/collections/_superusers/auth-with-password",
                &[],
                Some(json!({ "identity": ADMIN_EMAIL, "password": password })),
            )
            .await
            .0
        }
    };
    for _ in 0..10 {
        assert_eq!(sign_in("wrong-password").await, StatusCode::BAD_REQUEST);
    }
    assert_eq!(sign_in(ADMIN_PASSWORD).await, StatusCode::TOO_MANY_REQUESTS);

    // an installation that had it off, before 2.4: switched on at the next start
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &headers,
        Some(json!({ "security": { "loginLockout": { "attempts": 0, "minutes": 15 } } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.pool()
        .get()
        .await
        .unwrap()
        .batch_execute(
            "INSERT INTO _slonbase.params (key, value) VALUES ('upgrade_login_lockout', 'true')",
        )
        .await
        .unwrap();
    let (_config, path) = temp_config();
    let second = new_app(&path, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    let core = second.core().unwrap();
    assert_eq!(core.settings().security.login_lockout.attempts, 10);
    let marker = tdb
        .pool()
        .get()
        .await
        .unwrap()
        .query_opt(
            "SELECT 1 FROM _slonbase.params WHERE key = 'upgrade_login_lockout'",
            &[],
        )
        .await
        .unwrap();
    assert!(marker.is_none(), "the marker is removed");

    // a deliberate 0 afterwards is kept: the upgrade runs once
    let (_config, path) = temp_config();
    let (status, res) = request(
        &second,
        "PATCH",
        "/api/settings",
        &headers,
        Some(json!({ "security": { "loginLockout": { "attempts": 0, "minutes": 15 } } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let third = new_app(&path, Some(tdb.url.clone()));
    third.bootstrap().await.unwrap();
    assert_eq!(
        third
            .core()
            .unwrap()
            .settings()
            .security
            .login_lockout
            .attempts,
        0
    );

    tdb.drop_db().await;
}

/// Sign-in failures of one account from many addresses lock it only when
/// `loginLockout.accountAttempts` is set; superusers are never locked that way.
#[tokio::test]
async fn account_lockout_counts_failures_from_every_address_when_turned_on() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {admin}");
    let headers = [("authorization", auth.as_str())];
    // the address of a request is the one a proxy says
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &headers,
        Some(json!({ "trustedProxy": { "headers": ["X-Forwarded-For"] } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &headers,
        Some(json!({ "name": "members", "type": "auth" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for email in ["a@example.com", "b@example.com"] {
        let (status, res) = request(
            &app,
            "POST",
            "/api/collections/members/records",
            &headers,
            Some(json!({
                "email": email, "password": "member-password-1",
                "passwordConfirm": "member-password-1",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let sign_in =
        |collection: &'static str, email: &'static str, password: &'static str, n: u32| {
            let app = app.clone();
            async move {
                let ip = format!("203.0.113.{n}");
                request(
                    &app,
                    "POST",
                    &format!("/api/collections/{collection}/auth-with-password"),
                    &[("x-forwarded-for", ip.as_str())],
                    Some(json!({ "identity": email, "password": password })),
                )
                .await
                .0
            }
        };

    // off by default: failures from many addresses never lock the account
    for n in 1..=12 {
        assert_eq!(
            sign_in("members", "a@example.com", "wrong-password", n).await,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        sign_in("members", "a@example.com", "member-password-1", 100).await,
        StatusCode::OK
    );

    // it has to be higher than the limit per address
    let (status, _) = request(
        &app,
        "PATCH",
        "/api/settings",
        &headers,
        Some(json!({ "security": { "loginLockout": { "accountAttempts": 5 } } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &headers,
        Some(json!({ "security": { "loginLockout": { "accountAttempts": 15 } } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // on: 15 failures from 15 addresses lock the account from a new one, not another account
    for n in 1..=15 {
        assert_eq!(
            sign_in("members", "a@example.com", "wrong-password", n).await,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        sign_in("members", "a@example.com", "member-password-1", 101).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        sign_in("members", "b@example.com", "member-password-1", 101).await,
        StatusCode::OK
    );

    // superusers are not locked out by account
    for n in 1..=16 {
        let _ = sign_in("_superusers", ADMIN_EMAIL, "wrong-password", n).await;
    }
    assert_eq!(
        sign_in("_superusers", ADMIN_EMAIL, ADMIN_PASSWORD, 102).await,
        StatusCode::OK
    );
    tdb.drop_db().await;
}

/// The cleanup keeps a counter until its window ends, and a sent email for as long as the
/// next one is held back.
#[tokio::test]
async fn the_cleanup_keeps_what_still_limits() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {admin}");
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &[("authorization", auth.as_str())],
        Some(json!({ "security": { "authEmailInterval": 7200 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let core = app.core().unwrap();
    // two hours ago: a day's window, one of a minute, and an email of each age
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "INSERT INTO _slonbase.rate_limits (key, started, remaining, expires) VALUES
                 ('day', now() - interval '2 hours', 0, now() + interval '22 hours'),
                 ('minute', now() - interval '2 hours', 0, now() - interval '119 minutes');
             INSERT INTO _slonbase.mail_sent (account, kind, sent_at, sent) VALUES
                 ('held', 'otp', now() - interval '90 minutes', ''),
                 ('over', 'otp', now() - interval '3 hours', '')",
        )
        .await
        .unwrap();
    slonbase::scheduler::prune_expired(&core).await.unwrap();
    let left = client
        .query_one(
            "SELECT (SELECT string_agg(key, ',') FROM _slonbase.rate_limits
                     WHERE key IN ('day', 'minute')),
                    (SELECT string_agg(account, ',') FROM _slonbase.mail_sent)",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(left.get::<_, Option<String>>(0).as_deref(), Some("day"));
    assert_eq!(left.get::<_, Option<String>>(1).as_deref(), Some("held"));
    drop(client);
    tdb.drop_db().await;
}
