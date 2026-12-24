//! Stopping the job queue: the jobs that run are waited for (up to a limit), and no new job is
//! taken meanwhile. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{Value, json};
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

/// A stop waits for a heavy write that still waits for its turn, as for the one that has it.
#[tokio::test]
async fn stopping_counts_a_heavy_write_waiting_for_its_turn() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // two connections: one turn
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.max_connections = Some(2)).await;
    let core = app.core().unwrap();
    let auth = [("authorization", token.as_str())];
    let collection = json!({ "name": "held", "fields": [{ "name": "title", "type": "text" }] });
    let (status, body) = request(&app, "POST", "/api/collections", &auth, Some(collection)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // the only turn is taken, by nothing a stop counts
    let turn = core.hold_heavy_turn().await;
    let write = tokio::spawn({
        let (app, token) = (app.clone(), token.clone());
        async move {
            let (content_type, body) = multipart(&[("title", "t")], &[]);
            let headers = [
                ("authorization", token.as_str()),
                ("content-type", content_type.as_str()),
            ];
            let uri = "/api/collections/held/records";
            raw_request(&app, "POST", uri, &headers, body).await.0
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!write.is_finished(), "it waits for its turn");
    assert!(!slonbase::queue::drain(&core, Duration::from_millis(300)).await);

    drop(turn);
    assert_eq!(write.await.unwrap(), StatusCode::OK);
    assert!(slonbase::queue::drain(&core, Duration::from_secs(5)).await);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_waits_for_the_hooks_of_a_request_already_answered() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let finished = Arc::new(AtomicBool::new(false));
    let mut extensions = slonbase::Extensions::default();
    {
        let finished = finished.clone();
        extensions
            .hooks
            .on_record_after_create_success
            .add(&["posts"], move |e, next| {
                let finished = finished.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    finished.store(true, Ordering::SeqCst);
                    next.run(e).await
                }
            });
    }
    let (app, token, _dir) = ready_app_configured(&tdb, extensions, |_| {}).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let body = json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] });
    let (status, res) = request(&app, "POST", "/api/collections", &headers, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let core = app.core().unwrap();
    let uri = "/api/collections/posts/records";
    let body = json!({ "title": "one" });
    let (status, res) = request(&app, "POST", uri, &headers, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    assert!(slonbase::queue::drain(&core, Duration::from_secs(30)).await);
    assert!(finished.load(Ordering::SeqCst), "the hook was waited for");

    drop((app, core));
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_waits_for_a_one_time_password_being_made() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let users = json!({
        "name": "users", "type": "auth", "fields": [],
        "otp": { "enabled": true, "length": 6, "duration": 300 },
    });
    let (status, res) = request(&app, "POST", "/api/collections", &headers, Some(users)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let user = json!({
        "email": "one@example.com", "password": "password123", "passwordConfirm": "password123",
    });
    let uri = "/api/collections/users/records";
    let (status, res) = request(&app, "POST", uri, &headers, Some(user)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let uri = "/api/collections/users/request-otp";
    let body = json!({ "email": "one@example.com" });
    let (status, res) = request(&app, "POST", uri, &[], Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(slonbase::queue::drain(&core, Duration::from_secs(30)).await);
    let client = tdb.pool().get().await.unwrap();
    let saved: i64 = client
        .query_one("SELECT count(*) FROM _slonbase.otps", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(saved, 1, "the code was waited for");

    drop((app, core, client));
    tdb.drop_db().await;
}

/// Cron jobs of the code that stay running until told, and count their runs.
fn held_jobs(ids: &[&str], release: &Arc<Notify>) -> (slonbase::Extensions, Vec<Arc<AtomicUsize>>) {
    let mut extensions = slonbase::Extensions::default();
    let runs = ids
        .iter()
        .map(|id| {
            let runs = Arc::new(AtomicUsize::new(0));
            let (count, release) = (runs.clone(), release.clone());
            extensions
                .hooks
                .cron(id, "15 4 1 1 *", move |_| {
                    let (count, release) = (count.clone(), release.clone());
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        release.notified().await;
                        Ok(())
                    }
                })
                .unwrap();
            runs
        })
        .collect();
    (extensions, runs)
}

async fn run_now(app: &Arc<App>, token: &str, id: &str) {
    let (status, res) = admin(app, token, "POST", &format!("/api/crons/{id}")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
}

async fn history(app: &Arc<App>, token: &str, id: &str) -> Value {
    let uri = format!("/api/jobs/runs?kind=cron&job={id}");
    admin(app, token, "GET", &uri).await.1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_code_job_is_not_run_twice_at_once_and_leaves_a_worker_free() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let release = Arc::new(Notify::new());
    let (extensions, runs) = held_jobs(&["slow", "other"], &release);
    let (app, token, _dir) = ready_app_configured(&tdb, extensions, |_| {}).await;
    run_now(&app, &token, "slow").await;
    assert!(eventually(async || runs[0].load(Ordering::SeqCst) == 1).await);
    run_now(&app, &token, "slow").await;
    run_now(&app, &token, "other").await;
    // the free worker takes neither: code jobs have all but one
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(runs[0].load(Ordering::SeqCst), 1);
    assert_eq!(
        runs[1].load(Ordering::SeqCst),
        0,
        "one code job at a time of two workers"
    );
    // a job that isn't code is run meanwhile
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let events = json!({ "name": "events", "fields": [{ "name": "title", "type": "text" }] });
    request(&app, "POST", "/api/collections", &headers, Some(events)).await;
    let job = json!({ "name": "Cleanup", "type": "cleanup", "expression": "0 0 29 2 *",
        "config": { "collection": "events", "filter": "title = 'old'" } });
    let (status, job) = request(&app, "POST", "/api/crons", &headers, Some(job)).await;
    assert_eq!(status, StatusCode::OK, "{job}");
    let id = job["id"].as_str().unwrap().to_string();
    run_now(&app, &token, &id).await;
    assert!(
        eventually(async || history(&app, &token, &id).await["items"][0]["status"] == "ok").await
    );

    // the first run ends: the second of the job starts, or the other job
    assert!(
        eventually(async || {
            release.notify_waiters();
            runs[1].load(Ordering::SeqCst) == 1
        })
        .await
    );
    release.notify_waiters();
    drop(app);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_job_is_taken_by_an_idle_instance_at_once() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let release = Arc::new(Notify::new());
    let (first, _) = held_jobs(&["mark"], &release);
    let (second, runs) = held_jobs(&["mark"], &release);
    let (app, token, _dir) = ready_app_configured(&tdb, first, |_| {}).await;
    let (_dir2, config) = temp_config();
    let other = new_app_configured(&config, Some(tdb.url.clone()), second, |_| {});
    other.bootstrap().await.unwrap();
    // (listening, and its workers asleep)
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(slonbase::queue::drain(&app.core().unwrap(), Duration::from_secs(5)).await);
    run_now(&app, &token, "mark").await;
    assert!(eventually(async || runs[0].load(Ordering::SeqCst) == 1).await);
    release.notify_waiters();
    drop((app, other));
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_is_not_made_is_in_the_history() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let release = Arc::new(Notify::new());
    let (extensions, runs) = held_jobs(&["slow"], &release);
    let (app, token, _dir) = ready_app_configured(&tdb, extensions, |_| {}).await;
    // another instance's run of the job is going (a row of the queue with its lease)
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "WITH j AS (INSERT INTO _slonbase.jobs (kind, ref, payload, max_attempts, state,
                            attempt, locked_until, locked_by)
                        VALUES ('cron.hook', 'slow', '{}', 1, 'running', 1,
                            now() + interval '1 hour', 'elsewhere') RETURNING id)
             INSERT INTO _slonbase.job_runs (kind, job, trigger, queue_job)
             SELECT 'cron', 'slow', 'schedule', id FROM j",
        )
        .await
        .unwrap();
    run_now(&app, &token, "slow").await;
    assert!(
        eventually(async || {
            history(&app, &token, "slow").await["items"][0]["status"] == "skipped"
        })
        .await
    );
    let res = history(&app, &token, "slow").await;
    assert!(
        res["items"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("still going"),
        "{res}"
    );
    assert_eq!(runs[0].load(Ordering::SeqCst), 0);
    drop(app);
    tdb.drop_db().await;
}

/// Queued jobs wait while the start is still under way (here, on a migration that fails): a
/// stop then has no job to wait for.
#[cfg(feature = "js")]
#[tokio::test]
async fn jobs_start_when_the_application_is_ready() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir) = ready_app(&tdb).await;
    drop(app);
    let client = tdb.pool().get().await.unwrap();
    client
        .execute(
            "INSERT INTO _slonbase.jobs (kind, ref, payload, max_attempts)
             VALUES ('nothing', 'early', '{}', 1)",
            &[],
        )
        .await
        .unwrap();
    let migrations = dir.path().join("migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    std::fs::write(
        migrations.join("1_fails.js"),
        "migrate((app) => { throw new Error('not yet') })",
    )
    .unwrap();

    let app = new_app_configured(
        &dir.path().join("config.toml"),
        Some(tdb.url.clone()),
        Default::default(),
        {
            let migrations = migrations.clone();
            move |o| o.migrations_dir = Some(migrations)
        },
    );
    let starting = tokio::spawn({
        let app = app.clone();
        async move { app.bootstrap().await }
    });
    assert!(
        eventually(async || matches!(
            app.mode(),
            slonbase::app::Mode::Starting { status } if status.contains("not yet")
        ))
        .await
    );
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(state(&tdb, "early").await.as_deref(), Some("queued"));

    std::fs::remove_file(migrations.join("1_fails.js")).unwrap();
    assert!(eventually(async || state(&tdb, "early").await.as_deref() != Some("queued")).await);
    starting.await.unwrap().unwrap();
    drop(app);
    tdb.drop_db().await;
}

/// A core started by a program that uses the crate runs its queued jobs.
#[tokio::test]
async fn a_core_started_from_the_library_runs_jobs() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app(&tdb).await;
    drop(app);
    // (queued before the workers start: a row written by SQL wakes none of them, so they would
    // only see it at their next look)
    let client = tdb.pool().get().await.unwrap();
    client
        .execute(
            "INSERT INTO _slonbase.jobs (kind, ref, payload, max_attempts)
             VALUES ('nothing', 'library', '{}', 1)",
            &[],
        )
        .await
        .unwrap();
    let config = slonbase::config::Config::default();
    let core = slonbase::core::Core::start(
        tdb.pool(),
        &tdb.url,
        &config,
        Arc::new(slonbase::hooks::Hooks::default()),
    )
    .await
    .unwrap();
    assert!(eventually(async || state(&tdb, "library").await.as_deref() != Some("queued")).await);
    drop(core);
    drop(client);
    tdb.drop_db().await;
}

/// After a second signal no job is taken any more, also while the hooks of the stop run.
#[cfg(all(unix, feature = "js"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_signal_takes_no_further_job() {
    use tokio::io::AsyncWriteExt;

    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // set up, so the server has a core from its start
    drop(ready_app(&tdb).await);
    let dir = tempfile::tempdir().unwrap();
    let hooks = dir.path().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(
        hooks.join("main.pb.js"),
        "onTerminate((e) => { sleep(3000); e.next() });
         cronAdd('later', '15 4 1 1 *', () => {})",
    )
    .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let address = format!("127.0.0.1:{port}");
    let mut server = std::process::Command::new(env!("CARGO_BIN_EXE_slonbase"))
        .arg("serve")
        .arg("--config")
        .arg(dir.path().join("slonbase.toml"))
        .arg("--storage-path")
        .arg(dir.path().join("storage"))
        .arg("--hooks-dir")
        .arg(&hooks)
        .args(["--bind", &address])
        .env("SLONBASE_DATABASE_URL", &tdb.url)
        .env("RUST_LOG", "error")
        .current_dir(dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(eventually(async || healthy(&address).await).await);
    // (a request whose body never arrives keeps the stop waiting for the second signal)
    let mut held = tokio::net::TcpStream::connect(&address).await.unwrap();
    held.write_all(
        b"POST /api/collections/_superusers/auth-with-password HTTP/1.1\r\nHost: x\r\n\
          Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{",
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let terminate = || {
        let status = std::process::Command::new("kill")
            .args(["-TERM", &server.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    };
    terminate();
    tokio::time::sleep(Duration::from_millis(500)).await;
    terminate();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "INSERT INTO _slonbase.jobs (kind, ref, payload, max_attempts)
             VALUES ('cron', 'later', '{}', 1);
             SELECT pg_notify('slonbase', 'queued');",
        )
        .await
        .unwrap();
    assert!(server.try_wait().unwrap().is_none(), "the hooks still run");
    let started = Instant::now();
    while server.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < Duration::from_secs(30), "still running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(state(&tdb, "later").await.as_deref(), Some("queued"));
    tdb.drop_db().await;
}

/// Whether the server at `address` answers its health check.
#[cfg(unix)]
async fn healthy(address: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Ok(mut connection) = tokio::net::TcpStream::connect(address).await else {
        return false;
    };
    let request = "GET /api/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let mut answer = String::new();
    connection.write_all(request.as_bytes()).await.is_ok()
        && connection.read_to_string(&mut answer).await.is_ok()
        && answer.starts_with("HTTP/1.1 200")
}

/// A second signal ends the stop at once, also while the open requests are still waited for.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_signal_stops_at_once() {
    use tokio::io::AsyncWriteExt;

    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let address = format!("127.0.0.1:{port}");
    let mut server = std::process::Command::new(env!("CARGO_BIN_EXE_slonbase"))
        .arg("serve")
        .arg("--config")
        .arg(dir.path().join("slonbase.toml"))
        .arg("--storage-path")
        .arg(dir.path().join("storage"))
        .args(["--bind", &address])
        .env("SLONBASE_DATABASE_URL", &tdb.url)
        .env("RUST_LOG", "error")
        .current_dir(dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(eventually(async || healthy(&address).await).await);
    // a request whose body never arrives holds up the stop for its whole grace
    let mut held = tokio::net::TcpStream::connect(&address).await.unwrap();
    held.write_all(
        b"POST /api/collections/_superusers/auth-with-password HTTP/1.1\r\nHost: x\r\n\
          Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{",
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let terminate = || {
        let status = std::process::Command::new("kill")
            .args(["-TERM", &server.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    };
    let started = Instant::now();
    terminate();
    tokio::time::sleep(Duration::from_millis(500)).await;
    terminate();
    while server.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < Duration::from_secs(30), "still running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the second signal was ignored: {:?}",
        started.elapsed()
    );
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_history_that_cant_be_read_delays_a_code_job_and_doesnt_drop_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let release = Arc::new(Notify::new());
    let (extensions, runs) = held_jobs(&["mark"], &release);
    let (app, token, _dir) = ready_app_configured(&tdb, extensions, |_| {}).await;
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("ALTER TABLE _slonbase.job_runs RENAME TO job_runs_away")
        .await
        .unwrap();
    run_now(&app, &token, "mark").await;
    // tried, and left in the queue to try again
    assert!(
        eventually(async || {
            client
                .query_one(
                    "SELECT count(*) FROM _slonbase.jobs
                     WHERE ref = 'mark' AND attempt = 1 AND state = 'queued'",
                    &[],
                )
                .await
                .unwrap()
                .get::<_, i64>(0)
                == 1
        })
        .await,
        "{:?}",
        state(&tdb, "mark").await
    );
    client
        .batch_execute("ALTER TABLE _slonbase.job_runs_away RENAME TO job_runs")
        .await
        .unwrap();
    for _ in 0..300 {
        if runs[0].load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(runs[0].load(Ordering::SeqCst), 1);
    release.notify_waiters();
    drop(app);
    tdb.drop_db().await;
}

/// The task that prepares an account email is waited for too: here it is held up at the table it
/// writes, after its request was answered.
async fn stop_while_an_email_is_prepared(request_uri: &str, held_table: &str) {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    let mailer = Arc::new(slonbase::mail::MemoryMailer::default());
    core.set_mailer(mailer.clone());
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let people = json!({ "name": "people", "type": "auth", "otp": { "enabled": true } });
    let (status, res) = request(&app, "POST", "/api/collections", &headers, Some(people)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let user = json!({ "email": "a@example.com", "password": "secret-password",
        "passwordConfirm": "secret-password" });
    let uri = "/api/collections/people/records";
    let (status, res) = request(&app, "POST", uri, &headers, Some(user)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(&format!("BEGIN; LOCK TABLE {held_table} IN EXCLUSIVE MODE"))
        .await
        .unwrap();
    let email = json!({ "email": "a@example.com" });
    let (status, res) = request(&app, "POST", request_uri, &[], Some(email)).await;
    assert!(status.is_success(), "{res}");

    let stop = tokio::spawn({
        let core = core.clone();
        async move { slonbase::queue::drain(&core, Duration::from_secs(30)).await }
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        !stop.is_finished(),
        "the stop didn't wait for the email being prepared"
    );
    client.batch_execute("COMMIT").await.unwrap();
    assert!(stop.await.unwrap());
    let sent = mailer.sent.lock().unwrap().len();
    assert_eq!(sent, 1, "the email was sent before the stop ended");

    drop((app, core));
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_waits_for_a_password_reset_email_being_prepared() {
    stop_while_an_email_is_prepared(
        "/api/collections/people/request-password-reset",
        "_slonbase.mail_sent",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_waits_for_a_one_time_password_being_prepared() {
    stop_while_an_email_is_prepared("/api/collections/people/request-otp", "_slonbase.otps").await;
}
