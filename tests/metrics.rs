//! Prometheus metrics (`--metrics-bind`). See `setup_flow.rs` for how to point the tests at a
//! database.

mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

use common::*;

#[tokio::test]
async fn counts_requests_by_route() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {admin}");
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections",
        &[("authorization", auth.as_str())],
        Some(json!({ "name": "notes", "listRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for _ in 0..3 {
        request(&app, "GET", "/api/collections/notes/records", &[], None).await;
    }
    request(&app, "GET", "/api/collections/nope/records", &[], None).await;

    let res = slonbase::metrics::router(app.clone())
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        res.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let text =
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    let value = |prefix: &str| -> f64 {
        text.lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("no {prefix} in\n{text}"))
            .rsplit(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    // by route pattern, not by URL (the metrics are shared by this binary's tests: at least)
    let records = r#"slonbase_http_requests_total{project="",method="GET",route="/api/collections/{collection}/records",status="200"}"#;
    assert!(value(records) >= 3.0, "{text}");
    let missing = r#"slonbase_http_requests_total{project="",method="GET",route="/api/collections/{collection}/records",status="404"}"#;
    assert!(value(missing) >= 1.0);
    assert!(
        !text.contains("/api/collections/notes"),
        "URLs aren't labels"
    );
    let bucket = r#"slonbase_http_request_duration_seconds_bucket{project="",method="GET",route="/api/collections/{collection}/records",le="+Inf"}"#;
    assert!(value(bucket) >= 4.0);
    assert!(value(r#"slonbase_db_connections{state="max"}"#) > 0.0);
    assert_eq!(value("slonbase_instances"), 1.0);
    assert!(text.contains(&format!(
        "slonbase_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    )));
    drop(app);
    tdb.drop_db().await;
}

async fn eventually(mut check: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..200 {
        if check().await {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    false
}

/// A scrape that reads the queue afresh (it keeps what it read for a few seconds).
async fn scrape(app: &std::sync::Arc<slonbase::app::App>) -> String {
    slonbase::queue::forget_stats(&app.core().unwrap()).await;
    scrape_cached(app).await
}

/// A scrape that may answer for the queue from what an earlier one read.
async fn scrape_cached(app: &std::sync::Arc<slonbase::app::App>) -> String {
    let res = slonbase::metrics::router(app.clone())
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

fn sample(text: &str, series: &str) -> f64 {
    text.lines()
        .find(|l| l.starts_with(&format!("{series} ")))
        .unwrap_or_else(|| panic!("no {series} in\n{text}"))
        .rsplit(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn the_queue_and_the_backups_are_measured() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {admin}");
    let (db, conn) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);

    // nothing queued, no backup yet
    let text = scrape(&app).await;
    assert_eq!(
        sample(
            &text,
            r#"slonbase_queue_jobs{kind="cron.user",state="queued"}"#
        ),
        0.0
    );
    assert_eq!(
        sample(&text, "slonbase_backup_last_success_timestamp_seconds"),
        0.0
    );
    assert_eq!(sample(&text, "slonbase_backup_last_run_success"), 0.0);

    // a job that succeeds, and one nothing runs (it fails at once)
    let call = async |method: &str, uri: &str, body: Option<serde_json::Value>| {
        request(&app, method, uri, &[("authorization", auth.as_str())], body).await
    };
    let (status, res) = call(
        "POST",
        "/api/collections",
        Some(json!({ "name": "events", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, job) = call(
        "POST",
        "/api/crons",
        Some(json!({
            "name": "Old events", "expression": "0 0 29 2 *", "type": "cleanup",
            "config": { "collection": "events", "filter": "title ~ 'old'" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{job}");
    let (status, _) = call(
        "POST",
        &format!("/api/crons/{}", job["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let core = app.core().unwrap();
    slonbase::queue::enqueue(
        &core,
        slonbase::queue::NewJob {
            kind: "nobody.runs.this",
            max_attempts: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(
        eventually(async || {
            let text = scrape(&app).await;
            text.contains(r#"outcome="failed"}"#)
                && text.contains(r#"kind="cron.user",outcome="ok"}"#)
        })
        .await,
        "the runs weren't counted"
    );
    let text = scrape(&app).await;
    // (kinds nothing registers share a label)
    assert!(
        sample(
            &text,
            r#"slonbase_queue_runs_total{kind="other",outcome="failed"}"#
        ) >= 1.0
    );
    assert!(
        sample(
            &text,
            r#"slonbase_queue_runs_total{kind="cron.user",outcome="ok"}"#
        ) >= 1.0
    );
    assert!(!text.contains("nobody.runs.this"), "{text}");
    assert_eq!(
        sample(&text, r#"slonbase_queue_jobs{kind="other",state="failed"}"#),
        1.0
    );

    // a backup
    let (status, res) = request(
        &app,
        "POST",
        "/api/backups",
        &[("authorization", auth.as_str())],
        Some(json!({ "name": "m.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let text = scrape(&app).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    let at = sample(&text, "slonbase_backup_last_success_timestamp_seconds");
    assert!((now - 60.0..=now + 5.0).contains(&at), "{at} vs {now}");
    assert_eq!(sample(&text, "slonbase_backup_last_run_success"), 1.0);

    // a later backup that failed: the last success stays, the last run isn't one
    db.execute(
        "INSERT INTO _slonbase.job_runs (kind, job, trigger, status, finished, started)
         VALUES ('backup', 'auto', 'schedule', 'error', now() + interval '1 second',
                 now() + interval '1 second')",
        &[],
    )
    .await
    .unwrap();
    let text = scrape(&app).await;
    assert_eq!(
        sample(&text, "slonbase_backup_last_success_timestamp_seconds"),
        at
    );
    assert_eq!(sample(&text, "slonbase_backup_last_run_success"), 0.0);

    // waiting jobs: one runnable for two minutes, one not due for an hour (no worker looks:
    // nothing woke them since)
    db.execute(
        "INSERT INTO _slonbase.jobs (kind, run_after) VALUES
            ('cron.user', now() - interval '2 minutes'),
            ('cron.user', now() + interval '1 hour')",
        &[],
    )
    .await
    .unwrap();
    let text = scrape(&app).await;
    assert_eq!(
        sample(
            &text,
            r#"slonbase_queue_jobs{kind="cron.user",state="queued"}"#
        ),
        2.0
    );
    let age = sample(
        &text,
        r#"slonbase_queue_oldest_job_age_seconds{kind="cron.user"}"#,
    );
    assert!((119.0..300.0).contains(&age), "{age}");
    assert_eq!(
        sample(
            &text,
            r#"slonbase_queue_oldest_job_age_seconds{kind="backup.auto"}"#
        ),
        0.0
    );

    // the queue is read once in a few seconds, however often it is scraped
    db.execute(
        "INSERT INTO _slonbase.jobs (kind) VALUES ('cron.user')",
        &[],
    )
    .await
    .unwrap();
    let text = scrape_cached(&app).await;
    assert_eq!(
        sample(
            &text,
            r#"slonbase_queue_jobs{kind="cron.user",state="queued"}"#
        ),
        2.0
    );
    let text = scrape(&app).await;
    assert_eq!(
        sample(
            &text,
            r#"slonbase_queue_jobs{kind="cron.user",state="queued"}"#
        ),
        3.0
    );

    drop(app);
    tdb.drop_db().await;
}
