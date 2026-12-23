//! A client that leaves doesn't stop a write, a backup or a restore: the request is dropped, the
//! work goes on. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use slonbase::hooks::{Next, RecordEvent};

use common::*;
use slonbase::app::App;

struct Env {
    tdb: TestDb,
    app: Arc<App>,
    bearer: String,
    dir: tempfile::TempDir,
    client: tokio_postgres::Client,
    /// How many updates the after-success hook was told of.
    updated: Arc<AtomicUsize>,
}

impl Env {
    async fn new() -> Option<Env> {
        let tdb = TestDb::create().await?;
        let updated = Arc::new(AtomicUsize::new(0));
        let mut ext = slonbase::Extensions::default();
        let seen = updated.clone();
        ext.hooks.on_record_after_update_success.add(
            &["docs"],
            move |e: RecordEvent, next: Next<RecordEvent>| {
                seen.fetch_add(1, Ordering::SeqCst);
                async move { next.run(e).await }
            },
        );
        let (app, admin, dir) = ready_app_configured(&tdb, ext, |_| {}).await;
        let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        let env = Env {
            tdb,
            app,
            bearer: format!("Bearer {admin}"),
            dir,
            client,
            updated,
        };
        let (status, body) = env
            .send(
                "POST",
                "/api/collections",
                Some(json!({ "name": "docs", "fields": [
                    { "name": "title", "type": "text" },
                    { "name": "file", "type": "file" },
                ] })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        Some(env)
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let headers = [("authorization", self.bearer.as_str())];
        request(&self.app, method, uri, &headers, body).await
    }

    /// Sends a request and drops it while it waits for the lock `lock` takes, then lets go of
    /// the lock: what a client that leaves does to a slow request.
    async fn leave_while_locked(
        &self,
        lock: &str,
        method: &str,
        uri: &str,
        content_type: &str,
        body: Vec<u8>,
    ) {
        self.client
            .batch_execute(&format!("BEGIN; LOCK TABLE {lock}"))
            .await
            .unwrap();
        let headers = [
            ("authorization", self.bearer.as_str()),
            ("content-type", content_type),
        ];
        let sent = tokio::time::timeout(
            Duration::from_millis(700),
            raw_request(&self.app, method, uri, &headers, body),
        )
        .await;
        assert!(sent.is_err(), "the request should be waiting for the lock");
        self.client.batch_execute("COMMIT").await.unwrap();
    }

    fn stored_files(&self) -> usize {
        let mut count = 0;
        let mut stack = vec![self.dir.path().join("storage")];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                match entry.path().is_dir() {
                    true => stack.push(entry.path()),
                    false => count += 1,
                }
            }
        }
        count
    }

    async fn until(&self, what: &str, mut ready: impl AsyncFnMut(&Env) -> bool) {
        for _ in 0..600 {
            if ready(self).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for {what}");
    }

    async fn records(&self) -> Vec<Value> {
        let (status, body) = self
            .send("GET", "/api/collections/docs/records", None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["items"].as_array().unwrap().clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_go_on_when_their_client_leaves() {
    let Some(env) = Env::new().await else { return };
    let (content_type, body) = multipart(&[("title", "t")], &[("file", "a.txt", b"content")]);
    env.leave_while_locked(
        "slonbase.docs IN EXCLUSIVE MODE",
        "POST",
        "/api/collections/docs/records",
        &content_type,
        body,
    )
    .await;
    env.until("the record", async |env| env.records().await.len() == 1)
        .await;
    assert_eq!(env.stored_files(), 1, "the file the record names");

    let id = env.records().await[0]["id"].as_str().unwrap().to_string();
    env.leave_while_locked(
        "slonbase.docs IN EXCLUSIVE MODE",
        "PATCH",
        &format!("/api/collections/docs/records/{id}"),
        "application/json",
        br#"{"title":"changed"}"#.to_vec(),
    )
    .await;
    env.until("the after-success hook", async |env| {
        env.updated.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(env.records().await[0]["title"], "changed");

    drop(env.app);
    env.tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backups_and_restores_go_on_when_their_client_leaves() {
    let Some(env) = Env::new().await else { return };
    let (status, body) = env
        .send(
            "POST",
            "/api/collections/docs/records",
            Some(json!({ "title": "kept" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    env.leave_while_locked(
        "slonbase.docs IN ACCESS EXCLUSIVE MODE",
        "POST",
        "/api/backups",
        "application/json",
        br#"{"name":"left.zip"}"#.to_vec(),
    )
    .await;
    env.until("the backup", async |env| {
        let (_, list) = env.send("GET", "/api/backups", None).await;
        list.as_array()
            .is_some_and(|l| l.iter().any(|b| b["key"] == "left.zip"))
    })
    .await;
    env.until("the end of its run", async |env| {
        env.client
            .query_one(
                "SELECT count(*) FROM _slonbase.job_runs WHERE status = 'running'",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
            == 0
    })
    .await;

    let (status, body) = env
        .send(
            "POST",
            "/api/collections/docs/records",
            Some(json!({ "title": "later" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    env.leave_while_locked(
        "slonbase.docs IN ACCESS SHARE MODE",
        "POST",
        "/api/backups/left.zip/restore",
        "application/json",
        b"{}".to_vec(),
    )
    .await;
    env.until("the restore", async |env| {
        let (status, body) = env.send("GET", "/api/collections/docs/records", None).await;
        status == StatusCode::OK && body["totalItems"] == 1
    })
    .await;

    drop(env.app);
    env.tdb.drop_db().await;
}

/// A write whose client left is logged like any other (and counted by the same means).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_whose_client_left_is_logged() {
    let Some(env) = Env::new().await else { return };
    env.leave_while_locked(
        "slonbase.docs IN EXCLUSIVE MODE",
        "POST",
        "/api/collections/docs/records",
        "application/json",
        br#"{"title":"left"}"#.to_vec(),
    )
    .await;
    env.until("its log entry", async |env| {
        let (_, logs) = env.send("GET", "/api/logs?perPage=100", None).await;
        logs["items"].as_array().is_some_and(|items| {
            items.iter().any(|l| {
                l["data"]["method"] == "POST" && l["data"]["url"] == "/api/collections/docs/records"
            })
        })
    })
    .await;

    drop(env.app);
    env.tdb.drop_db().await;
}

/// A client that leaves while its password write still waits for a turn takes it with it, so
/// that such writes don't pile up behind the ones running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_password_write_still_waiting_for_its_turn_goes_with_its_client() {
    let Some(env) = Env::new().await else { return };
    let turns = env.app.core().unwrap().db().status().max_size / 2;
    let body = |i: usize| {
        let email = format!("u{i}@example.com");
        serde_json::to_vec(&json!({
            "email": email, "password": "secret-password", "passwordConfirm": "secret-password"
        }))
        .unwrap()
    };
    let people = json!({ "name": "people", "type": "auth", "createRule": "" });
    let (status, made) = env.send("POST", "/api/collections", Some(people)).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    env.client
        .batch_execute("BEGIN; LOCK TABLE slonbase.people IN EXCLUSIVE MODE")
        .await
        .unwrap();
    let headers = [("content-type", "application/json")];
    let send = |i: usize, wait: u64| {
        let (app, body) = (&env.app, body(i));
        async move {
            let uri = "/api/collections/people/records";
            let sent = raw_request(app, "POST", uri, &headers, body);
            tokio::time::timeout(Duration::from_millis(wait), sent)
                .await
                .is_err()
        }
    };
    // enough to take every turn (they wait for the lock while they hold them), then one more
    let holding = futures_util::future::join_all((0..turns).map(|i| send(i, 1500)));
    let waiting = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        send(turns, 500).await
    };
    let (held, waited) = tokio::join!(holding, waiting);
    assert!(waited && held.iter().all(|h| *h));
    env.client.batch_execute("COMMIT").await.unwrap();

    let emails = async |env: &Env| {
        let uri = "/api/collections/people/records?perPage=500";
        let (status, body) = env.send("GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["totalItems"].as_u64().unwrap()
    };
    // the writes that had their turn are made; a few may still hash their passwords
    env.until("the writes that had their turn", async |env| {
        emails(env).await > 0
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let uri = format!("/api/collections/people/records?filter=(email='u{turns}@example.com')");
    let (status, body) = env.send("GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["totalItems"], 0, "the write that was still waiting");

    drop(env.app);
    env.tdb.drop_db().await;
}

/// The automatic backup started by hand is taken by the request itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_started_by_hand_goes_on_when_its_client_leaves() {
    let Some(env) = Env::new().await else { return };
    let (status, body) = env
        .send(
            "PATCH",
            "/api/settings",
            Some(json!({ "backups": { "cron": "0 3 * * *" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    env.leave_while_locked(
        "slonbase.docs IN ACCESS EXCLUSIVE MODE",
        "POST",
        "/api/crons/__pbAutoBackup__",
        "application/json",
        b"{}".to_vec(),
    )
    .await;
    env.until("the backup", async |env| {
        let (_, list) = env.send("GET", "/api/backups", None).await;
        list.as_array().is_some_and(|l| !l.is_empty())
    })
    .await;

    drop(env.app);
    env.tdb.drop_db().await;
}

/// The turn of a heavy write goes on with it when its client leaves, and one whose client
/// leaves while it waits for the turn isn't made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_heavy_write_keeps_its_turn_when_its_client_leaves() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // two connections: one turn
    let (app, admin, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.max_connections = Some(2)).await;
    let bearer = format!("Bearer {admin}");
    let auth = [("authorization", bearer.as_str())];
    for name in ["held", "other"] {
        let collection = json!({ "name": name, "fields": [{ "name": "title", "type": "text" }] });
        let uri = "/api/collections";
        let (status, body) = request(&app, "POST", uri, &auth, Some(collection)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (content_type, body) = multipart(&[("title", "t")], &[]);
    let headers = [
        ("authorization", bearer.as_str()),
        ("content-type", content_type.as_str()),
    ];
    let leaves = async |collection: &str, after: u64| {
        let uri = format!("/api/collections/{collection}/records");
        let sent = raw_request(&app, "POST", &uri, &headers, body.clone());
        tokio::time::timeout(Duration::from_millis(after), sent)
            .await
            .is_err()
    };

    let mut client = tdb.pool().get().await.unwrap();
    let lock = client.transaction().await.unwrap();
    lock.batch_execute("LOCK TABLE slonbase.held IN EXCLUSIVE MODE")
        .await
        .unwrap();
    assert!(leaves("held", 2000).await, "waiting for the lock");
    // the turn is still taken by the write whose client left: this one waits, and leaves
    assert!(leaves("other", 2000).await, "waiting for the turn");
    lock.commit().await.unwrap();

    let total = async |collection: &str| {
        let uri = format!("/api/collections/{collection}/records");
        let (status, body) = request(&app, "GET", &uri, &auth, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["totalItems"].as_u64().unwrap()
    };
    for _ in 0..600 {
        if total("held").await == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(total("held").await, 1, "the write that had its turn");
    let core = app.core().unwrap();
    assert!(slonbase::queue::drain(&core, Duration::from_secs(10)).await);
    assert_eq!(total("other").await, 0, "the write that was still waiting");

    drop(client);
    drop(app);
    tdb.drop_db().await;
}
