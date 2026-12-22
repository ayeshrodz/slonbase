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
