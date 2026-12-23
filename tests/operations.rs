//! Operations (2.0): the jobs' history (backups and cron jobs), whether backups are encrypted,
//! the cron jobs' next runs, the file storage's whereabouts, and the security and log
//! settings doing what they say: CORS, the upload limit, HTTPS only, maintenance, paths left
//! out of the logs, slow requests and the log's size.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::error::ApiError;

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

async fn settings(app: &Arc<App>, token: &str, patch: Value) {
    let (status, res) = admin(app, token, "PATCH", "/api/settings", Some(patch)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

async fn eventually(mut check: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..150 {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    false
}

async fn runs(app: &Arc<App>, token: &str, query: &str) -> Value {
    let (status, res) = admin(app, token, "GET", &format!("/api/jobs/runs{query}"), None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

#[tokio::test]
async fn jobs_history_backups_and_crons() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // the daily jobs run at hours far from now, so the scheduler never runs one by itself while
    // the test counts the runs it started (a fixed 02:00 failed a CI run that reached it at 02:00)
    let hour = |ahead: u32| (chrono::Timelike::hour(&chrono::Utc::now()) + ahead) % 24;
    let (report_hour, backup_hour) = (hour(11), hour(12));
    let mut extensions = slonbase::Extensions::default();
    extensions
        .hooks
        .cron("report", &format!("0 {report_hour} * * *"), |_| async {
            Ok(())
        })
        .unwrap();
    extensions
        .hooks
        .cron("flaky", "15 4 1 1 *", |_| async {
            Err(ApiError::bad_request("upstream returned 502"))
        })
        .unwrap();
    let (app, token, _dir) = ready_app_configured(&tdb, extensions, |o| {
        o.backups_encryption_key = Some("correct horse battery".into())
    })
    .await;

    // only superusers see the history
    let (status, _) = request(&app, "GET", "/api/jobs/runs", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(runs(&app, &token, "").await["total"], 0);

    // a manual backup, recorded with what it made
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "manual.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let history = runs(&app, &token, "?kind=backup").await;
    let run = &history["items"][0];
    assert_eq!(run["job"], "manual");
    assert_eq!(run["trigger"], "manual");
    assert_eq!(run["status"], "ok");
    assert_eq!(run["meta"]["key"], "manual.zip");
    assert_eq!(run["meta"]["encrypted"], true);
    assert!(run["meta"]["size"].as_u64().unwrap() > 0);
    assert!(run["durationMs"].as_i64().is_some());

    // backups say whether they're encrypted, and whether they're automatic
    let (_, list) = admin(&app, &token, "GET", "/api/backups", None).await;
    assert_eq!(list[0]["key"], "manual.zip");
    assert_eq!(list[0]["encrypted"], true);
    assert_eq!(list[0]["auto"], false);

    // the cron jobs: when they run next, in words, and how they last went
    settings(
        &app,
        &token,
        json!({ "backups": { "cron": format!("0 {backup_hour} * * *") } }),
    )
    .await;
    for id in ["report", "flaky", "__pbAutoBackup__"] {
        let (status, res) = admin(&app, &token, "POST", &format!("/api/crons/{id}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{id}: {res}");
    }
    assert!(
        eventually(async || runs(&app, &token, "?kind=cron").await["total"] == 2).await,
        "the cron runs are recorded"
    );
    let (_, crons) = admin(&app, &token, "GET", "/api/crons", None).await;
    let job = |id: &str| {
        crons
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["id"] == id)
            .unwrap()
            .clone()
    };
    let backup = job("__pbAutoBackup__");
    assert_eq!(
        backup["description"],
        format!("every day at {backup_hour:02}:00")
    );
    assert!(
        backup["next"]
            .as_str()
            .unwrap()
            .ends_with(&format!("{backup_hour:02}:00:00.000Z")),
        "{backup}"
    );
    assert_eq!(backup["lastRun"]["job"], "auto");
    assert_eq!(backup["lastRun"]["status"], "ok");
    assert!(
        backup["lastRun"]["meta"]["key"]
            .as_str()
            .unwrap()
            .starts_with("auto_backup_")
    );
    assert_eq!(job("report")["lastRun"]["status"], "ok");
    assert_eq!(
        job("report")["description"],
        format!("every day at {report_hour:02}:00")
    );
    let flaky = job("flaky");
    assert_eq!(flaky["lastRun"]["status"], "error");
    assert!(
        flaky["lastRun"]["detail"]
            .as_str()
            .unwrap()
            .contains("upstream returned 502"),
        "{flaky}"
    );

    // filtered
    let failed = runs(&app, &token, "?status=error").await;
    assert_eq!(failed["items"].as_array().unwrap().len(), 1);
    assert_eq!(failed["items"][0]["job"], "flaky");
    let all = runs(&app, &token, "").await;
    assert_eq!(all["total"], 4);
    assert_eq!(all["errors"], 1);
    tdb.drop_db().await;
}

#[tokio::test]
async fn storage_info() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let (status, _) = request(&app, "GET", "/api/settings/storage", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // a file and a thumbnail on disk
    let (_, info) = admin(&app, &token, "GET", "/api/settings/storage", None).await;
    assert_eq!(info["kind"], "local");
    let root = std::path::PathBuf::from(info["path"].as_str().unwrap());
    // (a temporary directory may be reached through a link, as on macOS, or by a short name, as
    // on Windows: the directory is made, and both are resolved)
    std::fs::create_dir_all(&root).unwrap();
    assert!(
        slonbase::fsutil::canonicalize(&root)
            .unwrap()
            .starts_with(slonbase::fsutil::canonicalize(dir.path()).unwrap()),
        "{info}"
    );
    std::fs::create_dir_all(root.join("pbc_1/rec1/thumbs_a.png")).unwrap();
    std::fs::write(root.join("pbc_1/rec1/a.png"), vec![0u8; 1000]).unwrap();
    std::fs::write(
        root.join("pbc_1/rec1/thumbs_a.png/10x10_a.png"),
        vec![0u8; 200],
    )
    .unwrap();

    assert!(
        eventually(async || {
            let (_, info) =
                admin(&app, &token, "GET", "/api/settings/storage?refresh=1", None).await;
            info["usage"]["bytes"] == 1200
        })
        .await
    );
    let (_, info) = admin(&app, &token, "GET", "/api/settings/storage", None).await;
    let usage = &info["usage"];
    assert_eq!(usage["files"], 2);
    assert_eq!(usage["thumbBytes"], 200);
    assert_eq!(usage["collections"][0]["id"], "pbc_1");
    // (the free space of the disk is not reported on Windows)
    if cfg!(unix) {
        assert!(info["disk"]["free"].as_u64().unwrap() > 0, "{info}");
    }

    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/storage/clear-thumbs",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["bytes"], 200);
    assert!(!root.join("pbc_1/rec1/thumbs_a.png").exists());
    assert!(root.join("pbc_1/rec1/a.png").exists(), "the file stays");

    // a file stored through the server shows in the figures without asking to measure again,
    // and so does its removal
    let storage = app.core().unwrap().storage();
    storage
        .put("pbc_1/rec2/b.txt", bytes::Bytes::from(vec![0u8; 500]))
        .await
        .unwrap();
    assert!(
        eventually(async || {
            let (_, info) = admin(&app, &token, "GET", "/api/settings/storage", None).await;
            info["usage"]["bytes"] == 1500
        })
        .await,
        "an upload should show without a refresh"
    );
    storage.delete("pbc_1/rec2/b.txt").await.unwrap();
    assert!(
        eventually(async || {
            let (_, info) = admin(&app, &token, "GET", "/api/settings/storage", None).await;
            info["usage"]["bytes"] == 1000
        })
        .await,
        "a deletion should show without a refresh"
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn security_settings() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let get = async |uri: &str, headers: &[(&str, &str)]| {
        raw_request(&app, "GET", uri, headers, vec![]).await
    };

    // by default, like PocketBase, pages anywhere may call the API
    let (status, headers, _) = get("/api/health", &[("origin", "https://app.example.com")]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["access-control-allow-origin"], "*");
    let (status, headers, _) = raw_request(
        &app,
        "OPTIONS",
        "/api/collections/posts/records",
        &[
            ("origin", "https://app.example.com"),
            ("access-control-request-method", "POST"),
            (
                "access-control-request-headers",
                "authorization, content-type",
            ),
        ],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert!(
        headers["access-control-allow-methods"]
            .to_str()
            .unwrap()
            .contains("PATCH")
    );
    assert_eq!(
        headers["access-control-allow-headers"],
        "authorization, content-type"
    );
    // the dashboard isn't concerned
    let (_, headers, _) = get("/_/", &[("origin", "https://app.example.com")]).await;
    assert!(headers.get("access-control-allow-origin").is_none());

    // only some origins
    settings(
        &app,
        &token,
        json!({ "security": { "allowedOrigins": ["https://app.example.com"] } }),
    )
    .await;
    let (_, headers, _) = get("/api/health", &[("origin", "https://app.example.com")]).await;
    assert_eq!(
        headers["access-control-allow-origin"],
        "https://app.example.com"
    );
    assert!(
        headers["vary"].to_str().unwrap().contains("Origin"),
        "{headers:?}"
    );
    let (status, headers, _) = get("/api/health", &[("origin", "https://evil.example.com")]).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "answered, but browsers won't let the page read it"
    );
    assert!(headers.get("access-control-allow-origin").is_none());
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(
            json!({ "security": { "allowedOrigins": ["app.example.com/path"], "maxUploadMb": 0 } }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        res["data"]["security"]["allowedOrigins"]["0"].is_object(),
        "{res}"
    );
    assert!(res["data"]["security"]["maxUploadMb"].is_object(), "{res}");

    // the upload limit
    settings(&app, &token, json!({ "security": { "maxUploadMb": 1 } })).await;
    let (content_type, body) = multipart(&[], &[("file", "big.bin", &vec![7u8; 1_100_000])]);
    let (status, _, _) = raw_request(
        &app,
        "POST",
        "/api/collections/posts/records",
        &[("content-type", content_type.as_str())],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // HTTPS only, when the application URL is https
    settings(&app, &token, json!({ "security": { "hsts": true } })).await;
    for uri in ["/api/health", "/", "/_/"] {
        let (_, headers, _) = get(uri, &[]).await;
        assert!(
            headers.get("strict-transport-security").is_none(),
            "http {uri}"
        );
    }
    settings(
        &app,
        &token,
        json!({ "meta": { "appURL": "https://api.example.com" } }),
    )
    .await;
    // the API, the redirect to the dashboard, and the dashboard itself (page and assets)
    for uri in ["/api/health", "/", "/_/", "/_/app.css"] {
        let (_, headers, _) = get(uri, &[]).await;
        assert_eq!(
            headers["strict-transport-security"], "max-age=31536000; includeSubDomains",
            "{uri}"
        );
    }

    // maintenance: superusers only
    settings(
        &app,
        &token,
        json!({ "security": { "maintenance": true, "maintenanceMessage": "Back at 14:00 UTC." } }),
    )
    .await;
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/_superusers/records",
        &[],
        None,
    )
    .await;
    assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE, "{res}");
    let (status, res) = request(&app, "GET", "/api/collections", &[], None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res["message"], "Back at 14:00 UTC.");
    let (status, _, _) = get("/api/health", &[]).await;
    assert_eq!(status, StatusCode::OK, "health checks get through");
    let (status, _) = admin(&app, &token, "GET", "/api/collections", None).await;
    assert_eq!(status, StatusCode::OK, "superusers get through");
    let (status, login) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "superusers can sign in: {login}");
    // and what the sign-in screen loads: the superusers by id, and the branding
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/pbc_3142635823/auth-methods",
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = request(&app, "GET", "/api/branding/assets/logo", &[], None).await;
    assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE, "{res}");
    settings(
        &app,
        &token,
        json!({ "security": { "maintenance": false } }),
    )
    .await;
    let (status, _) = request(&app, "GET", "/api/collections", &[], None).await;
    assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE);
    tdb.drop_db().await;
}

#[tokio::test]
async fn log_settings() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let count = async |filter: &str| -> i64 {
        let (_, res) = admin(
            &app,
            &token,
            "GET",
            &format!(
                "/api/logs?perPage=1&filter={}",
                form_urlencoded::byte_serialize(filter.as_bytes()).collect::<String>()
            ),
            None,
        )
        .await;
        res["totalItems"].as_i64().unwrap_or(-1)
    };

    // paths left out
    settings(
        &app,
        &token,
        json!({ "logs": { "excludePaths": ["/api/collections/nothing"] } }),
    )
    .await;
    for _ in 0..3 {
        request(&app, "GET", "/api/collections/nothing/records", &[], None).await;
        request(&app, "GET", "/api/collections/other/records", &[], None).await;
    }
    assert!(
        eventually(async || count("data.url ~ '/other/'").await == 3).await,
        "the others are logged"
    );
    assert_eq!(count("data.url ~ '/nothing/'").await, 0);

    // only errors, but slow requests all the same
    settings(
        &app,
        &token,
        json!({ "logs": { "minLevel": 8, "slowRequestMs": 1, "excludePaths": [] } }),
    )
    .await;
    for _ in 0..3 {
        request(
            &app,
            "GET",
            "/api/collections/posts/records?perPage=500",
            &[],
            None,
        )
        .await;
    }
    // a request at or over 1 ms is logged as a warning, marked slow
    assert!(eventually(async || count("data.slow = true && level = 4").await >= 1).await);

    // the log's size
    settings(
        &app,
        &token,
        // (the counting requests themselves are not logged, or they would be the entries counted)
        json!({ "logs": { "minLevel": 0, "slowRequestMs": 0, "maxRows": 2, "excludePaths": ["/api/logs"] } }),
    )
    .await;
    for _ in 0..5 {
        request(&app, "GET", "/api/collections/x/records", &[], None).await;
    }
    assert!(eventually(async || count("").await >= 5).await);
    // the writer flushes in batches: let the earlier requests' entries land first, or one
    // arriving after the cleanup would be counted
    // (the writer commits a batch at least every 500 ms: two equal counts that far apart mean
    // nothing is waiting)
    let mut seen = count("").await;
    let mut settled = false;
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        let now = count("").await;
        if now == seen {
            settled = true;
            break;
        }
        seen = now;
    }
    assert!(settled, "the log entries kept arriving");
    slonbase::logs::cleanup(&tdb.pool(), 5, 2).await.unwrap();
    assert_eq!(count("").await, 2);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bulk_batches_leave_the_dashboard_a_connection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // a pool of 3: at most 2 batches write at once
    let (app, token, _dir) = ready_app_configured(&tdb, slonbase::Extensions::default(), |o| {
        o.max_connections = Some(3)
    })
    .await;
    settings(
        &app,
        &token,
        json!({ "batch": { "enabled": true, "maxRequests": 1000, "timeout": 60 }, "rateLimits": { "enabled": false } }),
    )
    .await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "rows", "fields": [{ "name": "n", "type": "number" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // many more concurrent batches than the pool has connections
    let mut batches = Vec::new();
    for w in 0..8 {
        let (app, token) = (app.clone(), token.clone());
        batches.push(tokio::spawn(async move {
            let requests: Vec<Value> = (0..400)
                .map(|i| json!({ "method": "POST", "url": "/api/collections/rows/records", "body": { "n": w * 1000 + i } }))
                .collect();
            admin(&app, &token, "POST", "/api/batch", Some(json!({ "requests": requests }))).await.0
        }));
    }
    // while they run, everything else still gets a connection, quickly
    let mut slowest = Duration::ZERO;
    for _ in 0..15 {
        let t = std::time::Instant::now();
        let (status, _) = admin(&app, &token, "GET", "/api/collections", None).await;
        assert_eq!(status, StatusCode::OK);
        slowest = slowest.max(t.elapsed());
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(
        slowest < Duration::from_secs(3),
        "the dashboard waited {slowest:?}"
    );
    for b in batches {
        assert_eq!(
            b.await.unwrap(),
            StatusCode::OK,
            "no batch fails for want of a connection"
        );
    }
    let (_, count) = admin(
        &app,
        &token,
        "GET",
        "/api/collections/rows/records?perPage=1",
        None,
    )
    .await;
    assert_eq!(count["totalItems"], 8 * 400);
    tdb.drop_db().await;
}

#[tokio::test]
async fn health_says_when_logging_is_off() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let status = async || {
        admin(&app, &token, "GET", "/api/system/status", None)
            .await
            .1
    };
    let s = status().await;
    assert_eq!(s["logging"]["enabled"], true);
    assert!(
        s["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["id"] != "logging")
    );
    settings(&app, &token, json!({ "logs": { "maxDays": 0 } })).await;
    let s = status().await;
    assert_eq!(s["logging"]["enabled"], false);
    let check = s["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "logging")
        .expect("a check");
    assert_eq!(check["status"], "warn");
    assert_eq!(check["link"], "#/settings/logs");
    tdb.drop_db().await;
}

/// Ids can be chosen by the client: a collection or a record whose id begins with `thumbs_`
/// keeps its files when the thumbnails are cleared, and they don't count as thumbnails.
#[tokio::test]
async fn ids_that_look_like_thumbnail_folders_keep_their_files() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (_, info) = admin(&app, &token, "GET", "/api/settings/storage", None).await;
    let root = std::path::PathBuf::from(info["path"].as_str().unwrap());
    let kept = [
        "thumbs_coll/rec1/a.png",
        "thumbs_coll/thumbs_rec/a.png",
        "pbc_1/thumbs_rec/a.png",
    ];
    let thumb = "thumbs_coll/thumbs_rec/thumbs_a.png/10x10_a.png";
    for file in kept.iter().chain([&thumb]) {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0u8; 100]).unwrap();
    }
    assert!(
        eventually(async || {
            let (_, info) =
                admin(&app, &token, "GET", "/api/settings/storage?refresh=1", None).await;
            info["usage"]["files"] == 4 && info["usage"]["thumbFiles"] == 1
        })
        .await
    );

    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/storage/clear-thumbs",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["directories"], 1, "{res}");
    assert!(!root.join(thumb).exists());
    for file in kept {
        assert!(root.join(file).exists(), "{file} stays");
    }
    tdb.drop_db().await;
}
