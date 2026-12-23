//! The job queue (`_slonbase.jobs`): a scheduled job is queued once, background work doesn't
//! use the API's connections, and a job left by an instance that stopped is picked up.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::sync::RwLock;

use common::*;
use slonbase::app::App;

/// The metrics count runs for the whole process, which the tests of this binary share unless
/// each runs in its own (as under nextest): the tests that run the cleanup job hold this for
/// reading, the one that compares the counts for writing.
static CLEANUP_RUNS: RwLock<()> = RwLock::const_new(());

async fn call(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

async fn db(tdb: &TestDb) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    client
}

async fn eventually(mut check: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..200 {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// An app with an `events` collection (three records) and a job that deletes the old ones.
async fn with_cleanup_job(tdb: &TestDb) -> (Arc<App>, String, tempfile::TempDir, String) {
    with_cleanup_job_in(tdb, "").await
}

/// [`with_cleanup_job`] with this configuration file.
async fn with_cleanup_job_in(
    tdb: &TestDb,
    toml: &str,
) -> (Arc<App>, String, tempfile::TempDir, String) {
    let (app, token, dir) = ready_app_with_file(tdb, toml).await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "events", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for title in ["old a", "keep", "old b"] {
        let (status, _) = call(
            &app,
            &token,
            "POST",
            "/api/collections/events/records",
            Some(json!({ "title": title })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, job) = call(
        &app,
        &token,
        "POST",
        "/api/crons",
        Some(json!({
            "name": "Old events", "expression": "* * * * *", "type": "cleanup",
            "config": { "collection": "events", "filter": "title ~ 'old'" },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{job}");
    let id = job["id"].as_str().unwrap().to_string();
    (app, token, dir, id)
}

async fn states(client: &tokio_postgres::Client) -> Vec<(String, String, i32)> {
    client
        .query(
            "SELECT state, error, attempt FROM _slonbase.jobs ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}

#[tokio::test]
async fn a_scheduled_job_is_queued_once_a_minute_and_run() {
    let _runs = CLEANUP_RUNS.read().await;
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir, id) = with_cleanup_job(&tdb).await;
    let core = app.core().unwrap();
    let client = db(&tdb).await;

    // several instances notice the same minute: one row
    let minute = || chrono::Utc::now().format("%H:%M").to_string();
    let before = minute();
    for _ in 0..3 {
        slonbase::hooks::run_scheduled_crons(&core).await;
    }
    let same_minute = before == minute();
    let queued: i64 = client
        .query_one(
            "SELECT count(*) FROM _slonbase.jobs WHERE kind = 'cron.user' AND ref = $1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    if same_minute {
        assert_eq!(queued, 1);
    }
    // a worker runs it, and the queue says so
    assert!(
        eventually(async || states(&client).await.iter().all(|s| s.0 == "done")).await,
        "{:?}",
        states(&client).await
    );
    let runs: i64 = client
        .query_one(
            "SELECT count(*) FROM _slonbase.job_runs WHERE job = $1 AND status = 'ok'",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    if same_minute {
        assert_eq!(runs, queued, "each queued run is in the history");
    } else {
        // the calls straddled a minute, so the job was queued twice: the second run starts only
        // if the first had ended, since runs of one job don't overlap
        assert!((1..=queued).contains(&runs), "{runs} of {queued}");
    }
}

#[tokio::test]
async fn background_jobs_dont_use_the_apis_connections() {
    let _runs = CLEANUP_RUNS.read().await;
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, id) = with_cleanup_job(&tdb).await;
    let core = app.core().unwrap();
    let client = db(&tdb).await;

    // a job due in a moment (and a run now, so the workers look and see when it is due)
    client
        .execute(
            "INSERT INTO _slonbase.jobs (kind, ref, payload, run_after)
             VALUES ('cron.user', $1, '{\"trigger\":\"manual\"}', now() + interval '2 seconds')",
            &[&id],
        )
        .await
        .unwrap();
    let (status, _) = call(&app, &token, "POST", &format!("/api/crons/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        eventually(async || states(&client)
            .await
            .iter()
            .filter(|s| s.0 == "done")
            .count()
            == 1)
        .await
    );
    // new records for the second run, then every API connection is taken
    for title in ["old c", "old d"] {
        call(
            &app,
            &token,
            "POST",
            "/api/collections/events/records",
            Some(json!({ "title": title })),
        )
        .await;
    }
    let mut held = Vec::new();
    for _ in 0..core.pool.status().max_size {
        held.push(core.pool.get().await.unwrap());
    }
    assert_eq!(core.pool.status().available, 0);

    // the job still runs to the end: it reads, deletes and records on the workers' connections
    assert!(
        eventually(async || states(&client).await.iter().all(|s| s.0 == "done")).await,
        "{:?}",
        states(&client).await
    );
    let left: i64 = client
        .query_one(
            "SELECT count(*) FROM slonbase.events WHERE title LIKE 'old%'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(left, 0, "the second run deleted its records");
    let ok: i64 = client
        .query_one(
            "SELECT count(*) FROM _slonbase.job_runs WHERE job = $1 AND status = 'ok'",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(ok, 2);
    drop(held);
}

/// How many connections to the test's database are open, other than this test's own.
async fn open_connections(client: &tokio_postgres::Client) -> i64 {
    client
        .query_one(
            // client backends only: an autovacuum worker on this database isn't a connection
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND pid <> pg_backend_pid()
               AND backend_type = 'client backend'",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
async fn the_reserve_is_the_jobs_while_they_work_and_the_apis_otherwise() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // 4 connections: 3 for the API, 1 reserved for jobs (and no job of its own, so the
    // workers only work when this test says so)
    let (app, _token, _dir) = ready_app_with_file(&tdb, "[database]\nmax_connections = 4\n").await;
    let core = app.core().unwrap();
    let client = db(&tdb).await;
    let db = core.db();
    assert_eq!(db.reserved(), 1);
    assert_eq!(core.pool.status().max_size, 3);
    let now = Duration::from_millis(500);
    // (the workers sleep: nothing is due)
    tokio::time::sleep(Duration::from_millis(300)).await;

    // no job running: the API has all four, and no more
    let mut held = Vec::new();
    for n in 0..4 {
        let got = tokio::time::timeout(Duration::from_secs(5), db.get()).await;
        held.push(got.unwrap_or_else(|_| panic!("connection {n}")).unwrap());
    }
    assert!(tokio::time::timeout(now, db.get()).await.is_err());
    assert!(db.status().size <= 4);
    drop(held);

    // a worker working: the API has its three, the jobs the fourth
    let working = db.working();
    let mut held = Vec::new();
    for n in 0..3 {
        let got = tokio::time::timeout(Duration::from_secs(5), db.get()).await;
        held.push(got.unwrap_or_else(|_| panic!("connection {n}")).unwrap());
    }
    assert!(
        tokio::time::timeout(now, db.get()).await.is_err(),
        "the API took a reserved connection while a job was running"
    );
    let job = tokio::time::timeout(now, db.for_jobs()).await;
    let job = job.expect("a job waited for the API").unwrap();
    // the budget holds: never more than the 4 (beside the 2 listeners)
    assert!(db.status().size <= 4, "{:?}", db.status());
    assert!(open_connections(&client).await <= 4 + 2);

    // a second job while the first holds the reserve: one of the API's, after a short wait
    drop(held.pop());
    let started = std::time::Instant::now();
    let second = tokio::time::timeout(Duration::from_secs(5), db.for_jobs()).await;
    let second = second.expect("a second job waited for ever").unwrap();
    assert!(started.elapsed() >= slonbase::connections::JOB_WAIT);
    assert!(db.status().size <= 4);
    drop((job, second, held, working));

    // the workers done: the API has all four again
    let mut held = Vec::new();
    for n in 0..4 {
        let got = tokio::time::timeout(Duration::from_secs(5), db.get()).await;
        held.push(
            got.unwrap_or_else(|_| panic!("connection {n} after the jobs"))
                .unwrap(),
        );
    }
    assert!(open_connections(&client).await <= 4 + 2);
    drop(held);
}

#[tokio::test]
async fn a_waiting_request_or_job_takes_whichever_connection_frees_first() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app_with_file(&tdb, "[database]\nmax_connections = 4\n").await;
    let core = app.core().unwrap();
    let db = core.db();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let soon = Duration::from_secs(1);

    // no job running, the API's three and the reserve's one in use: a request waiting for a
    // connection gets the reserve's as soon as it is free, not only one of the API's
    let mut api = Vec::new();
    for _ in 0..3 {
        api.push(core.pool.get().await.unwrap());
    }
    let reserved = db.get().await.unwrap();
    let waiting = tokio::spawn({
        let core = core.clone();
        async move { core.db().get().await.map(drop) }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(reserved);
    let got = tokio::time::timeout(soon, waiting).await;
    got.expect("the request didn't take the freed reserved connection")
        .unwrap()
        .unwrap();

    // a request begun while a job runs, the API's three in use: it gets the reserved connection
    // as soon as the job is done
    let working = db.working();
    let waiting = tokio::spawn({
        let core = core.clone();
        async move { core.db().get().await.map(drop) }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !waiting.is_finished(),
        "a request took the reserve while a job ran"
    );
    drop(working);
    let got = tokio::time::timeout(soon, waiting).await;
    got.expect("the request didn't take the reserve once the job was done")
        .unwrap()
        .unwrap();

    // a job running and past its wait, the API's three still in use: it gets the reserved
    // connection as soon as the other job lets it go
    let working = db.working();
    let first = db.for_jobs().await.unwrap();
    let second = tokio::spawn({
        let core = core.clone();
        async move { core.db().for_jobs().await.map(drop) }
    });
    tokio::time::sleep(slonbase::connections::JOB_WAIT + Duration::from_millis(500)).await;
    drop(first);
    let got = tokio::time::timeout(soon, second).await;
    got.expect("the job didn't take the freed reserved connection")
        .unwrap()
        .unwrap();
    drop((working, api));
}

#[tokio::test]
async fn no_reserve_when_it_is_turned_off() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app_with_file(&tdb, "[database]\njob_connections = 0\n").await;
    let core = app.core().unwrap();
    assert_eq!(core.db().reserved(), 0);
    assert_eq!(core.pool.status().max_size, 16);
    // jobs take the API's connections, as before 2.7
    let _job = core.db().for_jobs().await.unwrap();
}

#[tokio::test]
async fn a_job_left_by_an_instance_that_stopped_is_picked_up() {
    let _runs = CLEANUP_RUNS.read().await;
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, id) = with_cleanup_job(&tdb).await;
    let client = db(&tdb).await;

    // two jobs another instance was running when it stopped (their leases ran out): one has an
    // attempt left, the other doesn't
    for max_attempts in [2, 1] {
        client
            .execute(
                "INSERT INTO _slonbase.jobs
                     (kind, ref, payload, state, attempt, max_attempts, locked_by, locked_until, started)
                 VALUES ('cron.user', $1, '{\"trigger\":\"manual\"}', 'running', 1, $2, 'gone',
                         now() - interval '1 minute', now() - interval '5 minutes')",
                &[&id, &max_attempts],
            )
            .await
            .unwrap();
    }
    // (anything queued makes the workers look)
    let (status, _) = call(&app, &token, "POST", &format!("/api/crons/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    assert!(
        eventually(async || states(&client)
            .await
            .iter()
            .all(|s| s.0 != "running" && s.0 != "queued"))
        .await,
        "{:?}",
        states(&client).await
    );
    let all = states(&client).await;
    assert_eq!(
        (all[0].0.as_str(), all[0].2),
        ("done", 2),
        "run again: {all:?}"
    );
    assert_eq!(all[1].0, "failed", "{all:?}");
    assert!(all[1].1.contains("Interrupted"), "{all:?}");
    assert_eq!(all[2].0, "done", "{all:?}");
}

/// A run whose lease another attempt has taken over doesn't record its end over that attempt,
/// even when the attempt that took over is on the same instance id (a job retried and claimed
/// again while the first run still works).
#[tokio::test]
async fn a_run_that_lost_its_lease_leaves_the_job_to_the_attempt_that_has_it() {
    let _runs = CLEANUP_RUNS.write().await;
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir, id) = with_cleanup_job(&tdb).await;
    let client = db(&tdb).await;
    let blocker = db(&tdb).await;
    let counted = runs_counted(&app).await;
    // the job's delete waits for this lock, so its run stays going
    blocker
        .batch_execute("BEGIN; LOCK TABLE slonbase.events IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let (status, _) = call(&app, &token, "POST", &format!("/api/crons/{id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        eventually(async || states(&client).await.iter().any(|s| s.0 == "running")).await,
        "{:?}",
        states(&client).await
    );
    // another attempt takes the job over (same holder, next attempt)
    client
        .execute(
            "UPDATE _slonbase.jobs SET attempt = attempt + 1,
                    locked_until = now() + interval '1 hour' WHERE state = 'running'",
            &[],
        )
        .await
        .unwrap();
    blocker.batch_execute("ROLLBACK").await.unwrap();
    // the stale run goes on to do its work (the old events go), and then tries to record its end
    assert!(
        eventually(async || {
            client
                .query_one(
                    "SELECT count(*) FROM slonbase.events WHERE title ~ 'old'",
                    &[],
                )
                .await
                .unwrap()
                .get::<_, i64>(0)
                == 0
        })
        .await,
        "the run didn't do its work"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let all = states(&client).await;
    assert_eq!(
        (all[0].0.as_str(), all[0].2),
        ("running", 2),
        "the stale run recorded its end: {all:?}"
    );
    // nor did it end the run in the history, which the attempt that has the job resumes
    let status: String = client
        .query_one("SELECT status FROM _slonbase.job_runs", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(status, "running", "the stale run ended the history's run");
    // and the run isn't counted: the attempt that has the job counts its end
    assert_eq!(
        runs_counted(&app).await,
        counted,
        "the stale run was counted"
    );
    tdb.drop_db().await;
}

/// The cron runs the metrics count as ended on this process (see [`CLEANUP_RUNS`]).
async fn runs_counted(app: &Arc<App>) -> u64 {
    use tower::ServiceExt;
    let res = slonbase::metrics::router(app.clone())
        .oneshot(
            axum::http::Request::get("/metrics")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = http_body_util::BodyExt::collect(res.into_body())
        .await
        .unwrap()
        .to_bytes();
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|l| l.starts_with("slonbase_queue_runs_total{kind=\"cron.user\""))
        .map(|l| l.rsplit(' ').next().unwrap().parse::<u64>().unwrap())
        .sum()
}

/// Queues a run of the code-registered cron job `id`, scheduled for `minutes_ago` minutes ago.
async fn queue_cron_run(core: &slonbase::core::Core, id: &str, minutes_ago: i64) {
    let minute = (chrono::Utc::now() - chrono::Duration::minutes(minutes_ago))
        .format("%Y-%m-%dT%H:%M")
        .to_string();
    let queued = slonbase::queue::enqueue(
        core,
        slonbase::queue::NewJob {
            kind: slonbase::hooks::CRON_QUEUE_KIND,
            reference: id,
            payload: json!({ "trigger": "schedule", "minute": minute }),
            dedupe: None,
            max_attempts: 60,
        },
    )
    .await
    .unwrap();
    assert!(queued);
}

#[tokio::test]
async fn a_run_of_a_cron_job_this_instance_lacks_waits_for_one_that_has_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // the first instance is the old version of a rolling deploy: it has no "newer" job
    let (old, _token, _old_dir) = ready_app(&tdb).await;
    let client = db(&tdb).await;
    queue_cron_run(&old.core().unwrap(), "newer", 0).await;
    assert!(
        eventually(async || {
            states(&client)
                .await
                .iter()
                .any(|s| s.0 == "queued" && s.1.contains("newer") && s.2 >= 1)
        })
        .await,
        "the old instance never left the run for another: {:?}",
        states(&client).await
    );
    let all = states(&client).await;
    assert_eq!(all.len(), 1);
    assert_ne!(all[0].0, "done", "the run was marked done unrun: {all:?}");

    // the new version comes up with the job; the run is given to it, once
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut extensions = slonbase::Extensions::default();
    {
        let runs = runs.clone();
        extensions
            .hooks
            .cron("newer", "15 4 1 1 *", move |_| {
                let runs = runs.clone();
                async move {
                    runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }
            })
            .unwrap();
    }
    // the old instance stops, and the run is due: the new one looks for it as it starts (a
    // change made in SQL wakes no worker, which would otherwise wait out the run's delay)
    assert!(slonbase::queue::drain(&old.core().unwrap(), Duration::from_secs(5)).await);
    client
        .execute("UPDATE _slonbase.jobs SET run_after = now()", &[])
        .await
        .unwrap();
    let (dir, config) = temp_config();
    let new = new_app_with(&config, Some(tdb.url.clone()), extensions);
    new.bootstrap().await.unwrap();
    assert!(
        eventually(async || states(&client).await.iter().all(|s| s.0 == "done")).await,
        "{:?}",
        states(&client).await
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(dir);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_stale_run_of_a_cron_job_nobody_has_is_dropped() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app(&tdb).await;
    let client = db(&tdb).await;
    queue_cron_run(&app.core().unwrap(), "removed", 30).await;
    assert!(
        eventually(async || states(&client).await.iter().all(|s| s.0 == "done")).await,
        "{:?}",
        states(&client).await
    );
    assert_eq!(states(&client).await.len(), 1);
    tdb.drop_db().await;
}
