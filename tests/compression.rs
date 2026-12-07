//! JSON answers are gzipped for clients that take it, except small ones and
//! those carrying tokens or secrets (BREACH). Needs PostgreSQL.

mod common;

use std::io::Read;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;

#[tokio::test]
async fn compressed_json_answers() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let admin = [("authorization", auth.as_str())];
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections",
        &admin,
        Some(json!({ "name": "notes", "listRule": "", "fields": [{ "name": "text", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for i in 0..40 {
        request(
            &app,
            "POST",
            "/api/collections/notes/records",
            &admin,
            Some(json!({ "text": format!("note number {i}, with some words") })),
        )
        .await;
    }

    let get = |encoding: &'static str, uri: &'static str| {
        let app = app.clone();
        async move {
            raw_request(
                &app,
                "GET",
                uri,
                &[("accept-encoding", encoding)],
                Vec::new(),
            )
            .await
        }
    };
    let (_, headers, plain) = get("identity", "/api/collections/notes/records?perPage=40").await;
    assert!(headers.get("content-encoding").is_none());
    let expected: Value = serde_json::from_slice(&plain).unwrap();

    let (_, headers, gz) = get("gzip", "/api/collections/notes/records?perPage=40").await;
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(headers["content-length"], gz.len().to_string());
    assert_eq!(headers["vary"], "accept-encoding");
    assert!(
        gz.len() * 4 < plain.len(),
        "{} vs {}",
        gz.len(),
        plain.len()
    );
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(&gz[..])
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&out).unwrap(), expected);

    // gzip only: brotli isn't offered, whatever the client prefers
    let (_, headers, gz) = get(
        "br;q=1, gzip;q=0.5",
        "/api/collections/notes/records?perPage=40",
    )
    .await;
    assert_eq!(headers["content-encoding"], "gzip");
    assert!(gz.len() * 4 < plain.len());
    let (_, headers, _) = get("br", "/api/collections/notes/records?perPage=40").await;
    assert!(headers.get("content-encoding").is_none());

    // small answers aren't worth it
    let (_, headers, _) = get("gzip", "/api/collections/notes/records?perPage=1").await;
    assert!(headers.get("content-encoding").is_none());

    // answers with tokens never are, however large
    let body = json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })
        .to_string()
        .into_bytes();
    let (status, headers, _) = raw_request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[
            ("accept-encoding", "gzip, br"),
            ("content-type", "application/json"),
        ],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-encoding").is_none());
    let (status, headers, _) = raw_request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-refresh",
        &[
            ("accept-encoding", "gzip, br"),
            ("authorization", auth.as_str()),
        ],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-encoding").is_none());

    // nor any JSON with a "token" key, wherever it comes from (a record's field here; a custom
    // route's sign-in in practice)
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections",
        &admin,
        Some(json!({ "name": "keys", "listRule": "", "fields": [{ "name": "token", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for i in 0..40 {
        request(
            &app,
            "POST",
            "/api/collections/keys/records",
            &admin,
            Some(json!({ "token": format!("secret-{i:04}-abcdefghijklmnopqrstuvwxyz") })),
        )
        .await;
    }
    let (_, headers, body) = get("gzip", "/api/collections/keys/records?perPage=40").await;
    assert!(body.len() > 1024);
    assert!(headers.get("content-encoding").is_none());
    serde_json::from_slice::<Value>(&body).unwrap();
}

#[tokio::test]
async fn compression_can_be_turned_off() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.compression = Some(false)).await;
    let (_, headers, body) = raw_request(
        &app,
        "GET",
        "/api/collections",
        &[
            ("accept-encoding", "gzip"),
            ("authorization", token.as_str()),
        ],
        Vec::new(),
    )
    .await;
    assert!(body.len() > 1024, "{}", body.len());
    assert!(headers.get("content-encoding").is_none());
    serde_json::from_slice::<Value>(&body).unwrap();
    tdb.drop_db().await;
}

/// The answer that creates an API key carries its secret in `"key"`, so it is never compressed,
/// however long it is (a long `allowedIPs` list takes it past the size that is compressed).
#[tokio::test]
async fn new_api_key_is_never_compressed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let ranges: Vec<String> = (0..60).map(|i| format!("10.{i}.0.0/16")).collect();
    let body = json!({ "name": "ci", "role": "viewer", "allowedIPs": ranges })
        .to_string()
        .into_bytes();
    let (status, headers, answer) = raw_request(
        &app,
        "POST",
        "/api/team/keys",
        &[
            ("accept-encoding", "gzip"),
            ("authorization", auth.as_str()),
            ("content-type", "application/json"),
        ],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-encoding").is_none());
    assert!(answer.len() > 1024, "{} bytes", answer.len());
    let created: Value = serde_json::from_slice(&answer).unwrap();
    assert!(
        created["key"]
            .as_str()
            .is_some_and(|k| k.starts_with("sb_"))
    );
}

/// Saving a job or an automation can answer with the signing secret made for its failure
/// webhook (`secrets.notify`, once), so those answers are never compressed either.
#[tokio::test]
async fn new_webhook_secrets_are_never_compressed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let auth = format!("Bearer {token}");
    let headers = [
        ("accept-encoding", "gzip"),
        ("authorization", auth.as_str()),
        ("content-type", "application/json"),
    ];
    // a long statement takes the answer past the size that is compressed
    let statement = format!("SELECT 1 /* {} */", "padding ".repeat(200));
    for (n, path) in ["/api/crons", "/api/automations"].into_iter().enumerate() {
        let body = json!({
            "name": format!("Nightly check {n}"), "expression": "0 0 29 2 *", "type": "sql",
            "config": { "statement": statement },
            "notify": { "webhook": "https://93.184.216.34/hooks/T0K3N" },
        })
        .to_string()
        .into_bytes();
        let (status, h, answer) = raw_request(&app, "POST", path, &headers, body).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(h.get("content-encoding").is_none(), "POST {path}");
        assert!(answer.len() > 1024, "{path}: {} bytes", answer.len());
        let created: Value = serde_json::from_slice(&answer).unwrap();
        assert!(
            created["secrets"]["notify"]
                .as_str()
                .is_some_and(|s| s.starts_with("whsec_")),
            "{path}: {created}"
        );

        // rotating the secret answers with the new one
        let id = created["id"].as_str().unwrap();
        let body = json!({ "notify": { "webhook": "https://93.184.216.34/hooks/T0K3N", "rotateSecret": true } })
            .to_string()
            .into_bytes();
        let (status, h, answer) =
            raw_request(&app, "PATCH", &format!("{path}/{id}"), &headers, body).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(h.get("content-encoding").is_none(), "PATCH {path}");
        assert!(answer.len() > 1024, "{path}: {} bytes", answer.len());
        let rotated: Value = serde_json::from_slice(&answer).unwrap();
        assert!(
            rotated["secrets"]["notify"].is_string(),
            "{path}: {rotated}"
        );
    }
    tdb.drop_db().await;
}
