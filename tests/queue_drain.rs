//! Stopping the job queue: the jobs that run are waited for (up to a limit), and no new job is
//! taken meanwhile. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::Value;
use tokio::sync::Notify;

use common::*;
use slonbase::app::App;

async fn admin(app: &Arc<App>, token: &str, method: &str, uri: &str) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], None).await
}

async fn eventually(mut check: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..250 {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    false
}

async fn state(tdb: &TestDb, id: &str) -> Option<String> {
    let client = tdb.pool().get().await.unwrap();
    client
        .query_opt(
            "SELECT state FROM _slonbase.jobs WHERE ref = $1 ORDER BY id DESC LIMIT 1",
            &[&id],
        )
        .await
        .unwrap()
        .map(|row| row.get(0))
}

#[tokio::test]
async fn stopping_waits_for_a_running_job_and_takes_no_new_one() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let running = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let mut extensions = slonbase::Extensions::default();
    {
        let (running, finished) = (running.clone(), finished.clone());
        extensions
            .hooks
            .cron("slow", "15 4 1 1 *", move |_| {
                let (running, finished) = (running.clone(), finished.clone());
                async move {
                    running.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    finished.store(true, Ordering::SeqCst);
                    Ok(())
                }
            })
            .unwrap();
    }
    extensions
        .hooks
        .cron("later", "15 4 1 1 *", |_| async { Ok(()) })
        .unwrap();
    let (app, token, _dir) = ready_app_configured(&tdb, extensions, |_| {}).await;
    let core = app.core().unwrap();

    let (status, res) = admin(&app, &token, "POST", "/api/crons/slow").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert!(eventually(async || running.load(Ordering::SeqCst)).await);

    assert!(
        slonbase::queue::drain(&core, Duration::from_secs(30)).await,
        "the job finished within the limit"
    );
    assert!(finished.load(Ordering::SeqCst), "it was waited for");
    assert_eq!(state(&tdb, "slow").await.as_deref(), Some("done"));

    // a job queued after the stop stays queued: the workers take nothing more
    let (status, res) = admin(&app, &token, "POST", "/api/crons/later").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(state(&tdb, "later").await.as_deref(), Some("queued"));
    tdb.drop_db().await;
}

#[tokio::test]
async fn stopping_leaves_a_job_that_outlasts_the_limit() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let running = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    let mut extensions = slonbase::Extensions::default();
    {
        let (running, release) = (running.clone(), release.clone());
        extensions
            .hooks
            .cron("stuck", "15 4 1 1 *", move |_| {
                let (running, release) = (running.clone(), release.clone());
                async move {
                    running.store(true, Ordering::SeqCst);
                    release.notified().await;
                    Ok(())
                }
            })
            .unwrap();
    }
    let (app, token, _dir) = ready_app_configured(&tdb, extensions, |_| {}).await;
    let core = app.core().unwrap();

    let (status, res) = admin(&app, &token, "POST", "/api/crons/stuck").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert!(eventually(async || running.load(Ordering::SeqCst)).await);

    let started = Instant::now();
    assert!(
        !slonbase::queue::drain(&core, Duration::from_millis(400)).await,
        "the job is still running at the limit"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    // left running in the queue: its lease runs out, and another instance takes it over
    assert_eq!(state(&tdb, "stuck").await.as_deref(), Some("running"));
    release.notify_waiters();
    // (finished before the database goes)
    assert!(
        eventually(async || state(&tdb, "stuck").await.as_deref() == Some("done")).await,
        "the job ends once released"
    );
    tdb.drop_db().await;
}

/// A stop waits for a heavy write that still waits for its turn, not only for those that began.
#[tokio::test]
async fn stopping_counts_a_heavy_write_waiting_for_its_turn() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let release = Arc::new(Notify::new());
    let entered = Arc::new(AtomicBool::new(false));
    let mut extensions = slonbase::Extensions::default();
    {
        let (release, entered) = (release.clone(), entered.clone());
        extensions.route(
            "/api/upload",
            axum::routing::post(move || {
                let (release, entered) = (release.clone(), entered.clone());
                async move {
                    entered.store(true, Ordering::SeqCst);
                    release.notified().await;
                }
            }),
        );
    }
    let (app, _token, _dir) =
        ready_app_configured(&tdb, extensions, |o| o.max_connections = Some(2)).await;
    let core = app.core().unwrap();
    let upload = || {
        let app = app.clone();
        tokio::spawn(async move {
            let headers = [("content-type", "multipart/form-data; boundary=x")];
            raw_request(&app, "POST", "/api/upload", &headers, b"--x--".to_vec()).await;
        })
    };
    // one holds the only turn, and isn't counted as a write itself
    let first = upload();
    assert!(eventually(async || entered.load(Ordering::SeqCst)).await);
    let second = upload();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!slonbase::queue::drain(&core, Duration::from_millis(300)).await);

    release.notify_one();
    first.await.unwrap();
    assert!(eventually(async || !second.is_finished()).await);
    release.notify_one();
    second.await.unwrap();
    assert!(slonbase::queue::drain(&core, Duration::from_secs(5)).await);
    tdb.drop_db().await;
}
