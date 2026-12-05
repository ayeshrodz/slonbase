//! `GET /api/system/status`: the Health page's data. See `setup_flow.rs` for how to point the
//! tests at a database.

mod common;

use axum::http::StatusCode;
use serde_json::json;

use common::*;

#[tokio::test]
async fn reports_the_installation() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, _) = request(&app, "GET", "/api/system/status", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let (status, body) = request(&app, "GET", "/api/system/status", &headers, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert!(body["database"]["latencyMs"].as_f64().unwrap() >= 0.0);
    assert!(body["database"]["sizeBytes"].as_i64().unwrap() > 0);
    assert!(body["database"]["migration"].as_i64().unwrap() >= 13);
    assert!(body["database"]["pool"]["max"].as_u64().unwrap() > 0);
    assert_eq!(body["storage"]["kind"], "local");
    assert_eq!(body["backups"]["count"], 0);
    assert_eq!(body["backups"]["encrypted"], false);
    let ids: Vec<&str> = body["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    for id in [
        "database",
        "backups",
        "smtp",
        "app-url",
        "backup-encryption",
    ] {
        assert!(ids.contains(&id), "{id}: {ids:?}");
    }
    let check = |id: &str| {
        body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(check("database")["status"], "ok");
    assert_eq!(check("backups")["status"], "warn");

    // a backup and an application URL clear their checks
    request(
        &app,
        "PATCH",
        "/api/settings",
        &headers,
        Some(json!({ "meta": { "appURL": "https://app.example.com" } })),
    )
    .await;
    let (status, _) = request(&app, "POST", "/api/backups", &headers, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, body) = request(&app, "GET", "/api/system/status", &headers, None).await;
    let checks = body["checks"].as_array().unwrap();
    assert!(!checks.iter().any(|c| c["id"] == "app-url"), "{body}");
    assert!(
        checks
            .iter()
            .any(|c| c["id"] == "backups" && c["status"] == "ok"),
        "{body}"
    );
    assert_eq!(body["backups"]["count"], 1);
    drop(app);
    tdb.drop_db().await;
}

// The errors check counts what needs looking at: server errors (5xx) and errors outside requests.
// Requests refused with 401 or 403 are logged at the error level too (PocketBase's format), but an
// expired session or a disabled SQL console isn't something to fix.
#[tokio::test]
async fn the_errors_check_ignores_refused_requests() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let client = tdb.pool().get().await.unwrap();
    let log = |id: &'static str, level: i32, data: serde_json::Value| {
        let client = &client;
        async move {
            client
                .execute(
                    "INSERT INTO _slonbase.logs (id, created, level, message, data) VALUES ($1, now(), $2, '', $3)",
                    &[&id, &level, &data],
                )
                .await
                .unwrap();
        }
    };
    let errors_check = |body: &serde_json::Value| {
        body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "errors")
            .cloned()
    };

    log(
        "log00000000401",
        8,
        json!({ "type": "request", "status": 401 }),
    )
    .await;
    log(
        "log00000000403",
        8,
        json!({ "type": "request", "status": 403 }),
    )
    .await;
    let (_, body) = request(&app, "GET", "/api/system/status", &headers, None).await;
    assert!(errors_check(&body).is_none(), "{body}");

    log("log0000000hook", 8, json!({ "type": "hook" })).await;
    log(
        "log00000000500",
        8,
        json!({ "type": "request", "status": 500 }),
    )
    .await;
    let (_, body) = request(&app, "GET", "/api/system/status", &headers, None).await;
    let check = errors_check(&body).expect("an errors check");
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .starts_with("2 logged errors"),
        "{check}"
    );
    drop(client);
    drop(app);
    tdb.drop_db().await;
}

/// What application code writes to the log (`data` can hold anything) can't make the Health
/// page or the projects overview fail.
#[tokio::test]
async fn odd_log_values_dont_break_health() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let client = tdb.pool().get().await.unwrap();
    for (n, data) in [
        json!({ "type": "request", "status": "9999999999", "execTime": "1.2.3" }),
        json!({ "type": "request", "status": "99999999999999999999", "execTime": "." }),
        json!({ "type": "request", "status": 200, "execTime": format!("{}1", "9".repeat(400)) }),
        json!({ "type": "request", "status": 500, "execTime": 12.5 }),
    ]
    .into_iter()
    .enumerate()
    {
        client
            .execute(
                "INSERT INTO _slonbase.logs (id, created, level, message, data) VALUES ($1, now(), 8, '', $2)",
                &[&format!("odd0000000{n:03}"), &data],
            )
            .await
            .unwrap();
    }
    let (status, body) = request(&app, "GET", "/api/system/status", &headers, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, overview) = request(&app, "GET", "/api/projects/overview", &headers, None).await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert!(
        overview.to_string().contains("\"requests\""),
        "the overview has its traffic: {overview}"
    );
    tdb.drop_db().await;
}

/// The key exchange Health reports is that of the installation's own connection: one without
/// TLS reports none, even after another connection to the same server negotiated one.
#[tokio::test]
async fn a_connection_without_tls_reports_no_key_exchange() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // a TLS connection to the same server first, where it offers TLS (with the fixtures'
    // certificate, as in CI's PostgreSQL 18 and some local setups)
    let tls_url = if tdb.url.contains("sslmode=") {
        tdb.url
            .replace("sslmode=disable", "sslmode=require")
            .replace("sslmode=prefer", "sslmode=require")
    } else if tdb.url.contains('?') {
        format!("{}&sslmode=require", tdb.url)
    } else {
        format!("{}?sslmode=require", tdb.url)
    };
    let cfg = slonbase::config::DatabaseConfig {
        ca_file: Some(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls/ca.pem").into()),
        max_connections: 1,
        ..Default::default()
    };
    let pool = slonbase::db::connect(&tls_url, &cfg).unwrap();
    match pool.get().await {
        Ok(_) => {
            eprintln!("a TLS connection to the same server was made first");
            // a connection of slonbase's own reports its group once its handshake succeeded
            let group = slonbase::db::tls_probe(&tls_url, &cfg).await.unwrap();
            assert!(group.is_some(), "a TLS connection has a group");
        }
        Err(e) => eprintln!("the server has no TLS here ({e}); checking the plain case only"),
    }
    let plain = tdb.url.contains("sslmode=disable");
    if plain {
        // and one in plain text reports none, deterministically
        let group = slonbase::db::tls_probe(&tdb.url, &cfg).await.unwrap();
        assert_eq!(group, None);
    }
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let (status, body) = request(&app, "GET", "/api/system/status", &headers, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    if plain {
        assert!(body["tls"]["database"].is_null(), "{body}");
        // plain text gets a warning when the database is on another machine, none on this one
        let warned = body["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "tls" && c["status"] == "warn");
        assert_eq!(warned, !slonbase::db::is_local(&tdb.url), "{body}");
    }
    drop((app, pool));
    tdb.drop_db().await;
}
