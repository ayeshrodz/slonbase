//! What a refused request is told: unknown fields of a new API key, and when a `429` can be
//! tried again (`Retry-After`). See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn send(
    app: &Arc<App>,
    headers: &[(&str, &str)],
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap) {
    let mut headers = headers.to_vec();
    let body = body.map(|body| {
        headers.push(("content-type", "application/json"));
        body.to_string().into_bytes()
    });
    let (status, headers, _) =
        raw_request(app, method, uri, &headers, body.unwrap_or_default()).await;
    (status, headers)
}

fn retry_after(headers: &HeaderMap) -> Option<u64> {
    headers.get("retry-after")?.to_str().ok()?.parse().ok()
}

#[tokio::test]
async fn an_api_key_with_an_unknown_field_or_role_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let make = |body: Value| {
        let app = app.clone();
        async move { request(&app, "POST", "/api/team/keys", &headers, Some(body)).await }
    };

    let (status, res) = make(json!({
        "name": "ci", "expires": "2027-01-01", "allowedIps": ["10.0.0.1"]
    }))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["data"]["expires"].is_object(), "{res}");
    assert!(res["data"]["allowedIps"].is_object(), "{res}");

    for role in [json!("admim"), json!(3)] {
        let (status, res) = make(json!({ "name": "ci", "role": role })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{role}: {res}");
        assert!(res["data"]["role"].is_object(), "{res}");
    }

    // a limit that can't be read is refused too (an emptied field of a form, say)
    for days in [json!(""), json!("30"), json!(1.5)] {
        let (status, res) = make(json!({ "name": "ci", "expiresDays": days })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{days}: {res}");
        assert!(res["data"]["expiresDays"].is_object(), "{res}");
    }

    // nothing was made
    let (_, team) = request(&app, "GET", "/api/team", &headers, None).await;
    assert_eq!(team["apiKeys"], json!([]), "{team}");

    // a role left out, or given as nothing, is a viewer
    for body in [
        json!({ "name": "a" }),
        json!({ "name": "b", "role": null }),
        json!({ "name": "c", "role": "" }),
    ] {
        let (status, res) = make(body).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["role"], "viewer");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_429_says_when_to_try_again() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let admin = [("authorization", auth.as_str())];
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &admin,
        Some(json!({
            "trustedProxy": { "headers": ["X-Forwarded-For"] },
            "rateLimits": {
                "enabled": true,
                "rules": [{ "label": "/api/health", "duration": 30, "maxRequests": 1 }],
            },
            "security": { "loginLockout": { "attempts": 1, "minutes": 7 } },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // a rate limit rule: what is left of its window
    let client = [
        ("x-forwarded-for", "203.0.113.1"),
        ("origin", "http://app.test"),
    ];
    let (status, headers) = send(&app, &client, "GET", "/api/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retry_after(&headers), None);
    let (status, headers) = send(&app, &client, "GET", "/api/health", None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let wait = retry_after(&headers).expect("Retry-After");
    assert!((1..=30).contains(&wait), "{wait}");
    // a script of another origin can read it
    let exposed = headers["access-control-expose-headers"].to_str().unwrap();
    assert!(exposed.contains("Retry-After"), "{exposed}");

    // a locked-out sign-in: the lockout's length, whenever the failures were
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &admin,
        Some(json!({ "name": "users", "type": "auth" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let login = json!({ "identity": "nobody@example.com", "password": "wrong-password" });
    let uri = "/api/collections/users/auth-with-password";
    let (status, _) = send(&app, &client, "POST", uri, Some(login.clone())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, headers) = send(&app, &client, "POST", uri, Some(login)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(retry_after(&headers), Some(7 * 60));
    tdb.drop_db().await;
}

#[tokio::test]
async fn the_maintenance_answer_lets_another_origin_read_retry_after() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &[("authorization", auth.as_str())],
        Some(json!({ "security": { "maintenance": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, headers) = send(
        &app,
        &[("origin", "http://app.test")],
        "GET",
        "/api/collections/users/records",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(retry_after(&headers), Some(120));
    let exposed = headers["access-control-expose-headers"].to_str().unwrap();
    assert!(exposed.contains("Retry-After"), "{exposed}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_template_send_over_the_limit_says_when_to_try_again() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    app.core()
        .unwrap()
        .set_mailer(Arc::new(slonbase::mail::MemoryMailer::default()));
    let auth = format!("Bearer {token}");
    let admin = [("authorization", auth.as_str())];
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &admin,
        Some(json!({ "smtp": { "enabled": true, "host": "mail.acme.test", "port": 2525 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, template) = request(
        &app,
        "POST",
        "/api/templates",
        &admin,
        Some(json!({ "name": "Note", "subject": "Note", "body": "<p>Hi</p>" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{template}");
    let uri = format!("/api/templates/{}/send", template["id"].as_str().unwrap());
    let to: Vec<String> = (0..10).map(|n| format!("a{n}@example.com")).collect();
    let body = json!({ "to": to });
    // 100 addresses a minute: ten of these
    for _ in 0..10 {
        let (status, _) = send(&app, &admin, "POST", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let (status, headers) = send(&app, &admin, "POST", &uri, Some(body)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let wait = retry_after(&headers).expect("Retry-After");
    assert!((1..=60).contains(&wait), "{wait}");
    tdb.drop_db().await;
}
