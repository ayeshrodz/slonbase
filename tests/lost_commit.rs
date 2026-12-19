//! A write whose COMMIT gets no answer (the connection fails after the server received it) may
//! have committed: the files stored for it stay, and the caller is told that the outcome is not
//! known. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::records::files::Upload;

struct Env {
    /// The database as the server reaches it, and as the test does.
    tdb: TestDb,
    relay: CutRelay,
    app: Arc<App>,
    admin: String,
    dir: tempfile::TempDir,
    client: tokio_postgres::Client,
    table: String,
    /// How many times the after-success and the after-error hooks of `docs` ran.
    told: Arc<std::sync::atomic::AtomicUsize>,
}

impl Env {
    async fn new() -> Option<Env> {
        let tdb = TestDb::create().await?;
        let (relay, through) = relay_to(&tdb).await;
        // (every record write of `docs` tells a hook, whichever way it ended)
        let told = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut ext = slonbase::Extensions::default();
        macro_rules! count {
            ($($hook:ident),*) => {$({
                let told = told.clone();
                ext.hooks.$hook.add(&["docs"], move |e, next| {
                    told.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move { next.run(e).await }
                });
            })*};
        }
        count!(
            on_record_after_create_success,
            on_record_after_update_success,
            on_record_after_delete_success,
            on_record_after_create_error,
            on_record_after_update_error,
            on_record_after_delete_error
        );
        let (app, admin, dir) = ready_app_with(&through, ext).await;
        let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        let env = Env {
            tdb,
            relay,
            app,
            admin,
            dir,
            client,
            table: String::new(),
            told,
        };
        let (status, body) = request(
            &env.app,
            "POST",
            "/api/collections",
            &[("authorization", env.auth().as_str())],
            Some(json!({
                "name": "docs",
                "fields": [
                    { "name": "title", "type": "text" },
                    { "name": "files", "type": "file", "maxSelect": 3 }
                ],
                "listRule": "", "viewRule": "",
                "createRule": "", "updateRule": "", "deleteRule": ""
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let table: String = env
            .client
            .query_one(
                "SELECT quote_ident(table_schema) || '.' || quote_ident(table_name)
                 FROM information_schema.tables
                 WHERE table_name = 'docs' AND table_type = 'BASE TABLE'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        Some(Env { table, ..env })
    }

    fn auth(&self) -> String {
        format!("Bearer {}", self.admin)
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        files: &[(&str, &str, &[u8])],
    ) -> (StatusCode, Value) {
        let (content_type, body) = multipart(&[("title", "lost")], files);
        let auth = self.auth();
        let (status, _, bytes) = raw_request(
            &self.app,
            method,
            uri,
            &[
                ("content-type", content_type.as_str()),
                ("authorization", auth.as_str()),
            ],
            body,
        )
        .await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A record with a file, written while nothing waits at the commit.
    async fn record_with(&self, file: &str) -> String {
        let before = self.told.load(std::sync::atomic::Ordering::SeqCst);
        let (status, record) = self
            .send(
                "POST",
                "/api/collections/docs/records",
                &[("files", file, b"content")],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        // (its after-create-success hook runs in a task of its own: waited for, so what the
        // counter shows later is the writes under test)
        self.wait_for_told(before + 1).await;
        record["id"].as_str().unwrap().to_string()
    }

    /// Waits (a few seconds at most) until the hooks have been told `count` times.
    async fn wait_for_told(&self, count: usize) {
        let mut now = 0;
        for _ in 0..100 {
            now = self.told.load(std::sync::atomic::Ordering::SeqCst);
            if now >= count {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the hooks were told {now} times, not {count}");
    }

    fn stored(&self) -> Vec<String> {
        let mut stored = Vec::new();
        let mut stack = vec![self.dir.path().join("storage")];
        while let Some(next) = stack.pop() {
            for entry in std::fs::read_dir(&next).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    stored.push(path.file_name().unwrap().to_string_lossy().to_string());
                }
            }
        }
        stored.sort();
        stored
    }

    fn has_stored(&self, name: &str) -> bool {
        self.stored().iter().any(|f| f.contains(name))
    }

    /// Makes a commit that writes to the collection wait for a lock the test holds.
    async fn stall_commits(&self) {
        self.client
            .batch_execute(&format!(
                "CREATE FUNCTION stuck_commit() RETURNS trigger LANGUAGE plpgsql AS
                   $$ BEGIN PERFORM pg_advisory_xact_lock(424243); RETURN NULL; END $$;
                 CREATE CONSTRAINT TRIGGER stuck_commit AFTER INSERT OR UPDATE OR DELETE
                   ON {} DEFERRABLE INITIALLY DEFERRED
                   FOR EACH ROW EXECUTE FUNCTION stuck_commit();
                 SELECT pg_advisory_lock(424243);",
                self.table
            ))
            .await
            .unwrap();
    }

    /// Makes a commit that writes to the collection be refused by the server.
    async fn refuse_commits(&self) {
        self.client
            .batch_execute(&format!(
                "CREATE FUNCTION refuse_commit() RETURNS trigger LANGUAGE plpgsql AS
                   $$ BEGIN RAISE EXCEPTION 'refused at commit'; END $$;
                 CREATE CONSTRAINT TRIGGER refuse_commit AFTER INSERT OR UPDATE OR DELETE
                   ON {} DEFERRABLE INITIALLY DEFERRED
                   FOR EACH ROW EXECUTE FUNCTION refuse_commit();",
                self.table
            ))
            .await
            .unwrap();
    }

    /// Runs `write` while a commit waits for the lock, cuts the connections once COMMIT has
    /// been received, and returns what the write answered. The lock is let go after, and the
    /// server finishes the commit.
    async fn lose_the_commit<T: Send + 'static>(
        &self,
        write: impl std::future::Future<Output = T> + Send + 'static,
    ) -> T {
        let told_before = self.told.load(std::sync::atomic::Ordering::SeqCst);
        let running = tokio::spawn(write);
        until_active(&self.tdb.url, "COMMIT", 1).await;
        self.relay.cut();
        let answer = running.await.unwrap();
        // (the write is not known to have succeeded or failed: no hook is told either way)
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(
            self.told.load(std::sync::atomic::Ordering::SeqCst),
            told_before
        );
        self.client
            .batch_execute("SELECT pg_advisory_unlock(424243)")
            .await
            .unwrap();
        answer
    }

    /// Waits until the number of the rows of the collection that `condition` selects is `count`.
    async fn wait_for_rows(&self, condition: &str, count: i64) {
        let mut rows = -1i64;
        for _ in 0..100 {
            rows = self
                .client
                .query_one(
                    &format!("SELECT count(*) FROM {} WHERE {condition}", self.table),
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if rows == count {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{rows} rows where {condition}, not {count}");
    }
}

fn assert_not_known(status: StatusCode, res: &Value) {
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("not known"), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_whose_commit_is_lost_keeps_its_files() {
    let Some(env) = Env::new().await else { return };
    env.stall_commits().await;
    let (app, auth) = (env.app.clone(), env.auth());
    let (content_type, body) = multipart(&[("title", "lost")], &[("files", "lostfile.txt", b"x")]);
    let (status, _, bytes) = env
        .lose_the_commit(async move {
            raw_request(
                &app,
                "POST",
                "/api/collections/docs/records",
                &[
                    ("content-type", content_type.as_str()),
                    ("authorization", auth.as_str()),
                ],
                body,
            )
            .await
        })
        .await;
    let res: Value = serde_json::from_slice(&bytes).unwrap();
    assert_not_known(status, &res);
    assert!(env.has_stored("lostfile"), "{:?}", env.stored());
    // (the server finishes the commit: the record is there, and its file is too)
    env.wait_for_rows("title = 'lost'", 1).await;
    assert!(env.has_stored("lostfile"), "{:?}", env.stored());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_whose_commit_is_lost_keeps_the_old_and_the_new_files() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with("oldfile.txt").await;
    env.stall_commits().await;
    let (app, auth) = (env.app.clone(), env.auth());
    let (content_type, body) =
        multipart(&[("title", "renewed")], &[("files", "newfile.txt", b"y")]);
    let (status, _, bytes) = env
        .lose_the_commit(async move {
            raw_request(
                &app,
                "PATCH",
                &format!("/api/collections/docs/records/{id}"),
                &[
                    ("content-type", content_type.as_str()),
                    ("authorization", auth.as_str()),
                ],
                body,
            )
            .await
        })
        .await;
    let res: Value = serde_json::from_slice(&bytes).unwrap();
    assert_not_known(status, &res);
    env.wait_for_rows("title = 'renewed'", 1).await;
    // (the record names the new file, which is there; the old one is left, as nothing is
    // removed when the outcome is not known)
    assert!(env.has_stored("newfile"), "{:?}", env.stored());
    assert!(env.has_stored("oldfile"), "{:?}", env.stored());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_whose_commit_is_lost_keeps_the_files() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with("keptfile.txt").await;
    env.stall_commits().await;
    let (app, auth) = (env.app.clone(), env.auth());
    let (status, res) = env
        .lose_the_commit(async move {
            request(
                &app,
                "DELETE",
                &format!("/api/collections/docs/records/{id}"),
                &[("authorization", auth.as_str())],
                None,
            )
            .await
        })
        .await;
    assert_not_known(status, &res);
    assert!(env.has_stored("keptfile"), "{:?}", env.stored());
    env.wait_for_rows("true", 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_save_whose_commit_is_lost_keeps_the_files() {
    let Some(env) = Env::new().await else { return };
    env.stall_commits().await;
    let core = env.app.core().unwrap();
    let upload = Upload {
        key: "files".into(),
        original_name: "savedfile.txt".into(),
        data: b"z".to_vec().into(),
        staged: None,
    };
    let err = env
        .lose_the_commit(async move {
            let data = json!({ "title": "lost" }).as_object().unwrap().clone();
            core.save_record_with_files("docs", data, vec![upload])
                .await
        })
        .await
        .expect_err("the save is not known to have succeeded");
    assert!(err.message.contains("not known"), "{}", err.message);
    env.wait_for_rows("title = 'lost'", 1).await;
    assert!(env.has_stored("savedfile"), "{:?}", env.stored());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_through_the_rust_api_whose_commit_is_lost_keeps_the_files() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with("keptfile.txt").await;
    env.stall_commits().await;
    let core = env.app.core().unwrap();
    let err = env
        .lose_the_commit(async move { core.delete_record("docs", &id).await })
        .await
        .expect_err("the delete is not known to have succeeded");
    assert!(err.message.contains("not known"), "{}", err.message);
    env.wait_for_rows("true", 0).await;
    assert!(env.has_stored("keptfile"), "{:?}", env.stored());
}

/// A commit the server refuses is a failure that is known: the files stored for the write are
/// removed, and the files of the record stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_commit_removes_the_files_stored_for_the_write() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with("oldfile.txt").await;
    env.refuse_commits().await;
    let told = env.told.load(std::sync::atomic::Ordering::SeqCst);
    let (status, res) = env
        .send(
            "POST",
            "/api/collections/docs/records",
            &[("files", "newfile.txt", b"x")],
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{res}");
    assert!(
        !res["message"].as_str().unwrap().contains("not known"),
        "{res}"
    );
    let (status, res) = env
        .send(
            "PATCH",
            &format!("/api/collections/docs/records/{id}"),
            &[("files", "replacement.txt", b"y")],
        )
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{res}");
    assert!(
        !res["message"].as_str().unwrap().contains("not known"),
        "{res}"
    );
    assert_eq!(env.stored().len(), 1, "{:?}", env.stored());
    assert!(env.has_stored("oldfile"), "{:?}", env.stored());
    // (a failure that is known is told to the after-error hooks)
    env.wait_for_told(told + 2).await;
    // (and no more than the two failures)
    assert_eq!(env.told.load(std::sync::atomic::Ordering::SeqCst), told + 2);
}

/// A truncate is a record write too: with no answer to its COMMIT it keeps the files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_truncate_whose_commit_is_lost_keeps_the_files() {
    let Some(env) = Env::new().await else { return };
    env.record_with("keptfile.txt").await;
    env.stall_commits().await;
    let (app, auth) = (env.app.clone(), env.auth());
    let (status, res) = env
        .lose_the_commit(async move {
            request(
                &app,
                "DELETE",
                "/api/collections/docs/truncate",
                &[("authorization", auth.as_str())],
                None,
            )
            .await
        })
        .await;
    assert_not_known(status, &res);
    env.wait_for_rows("true", 0).await;
    assert!(env.has_stored("keptfile"), "{:?}", env.stored());
}

/// A session that ends during the commit (the server is shut down, or a pooler loses its
/// backend) answers with a fatal error, not with the result of COMMIT: the write is not known to
/// have failed either, so its files stay and no hook is told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_ended_during_the_commit_keeps_the_files() {
    let Some(env) = Env::new().await else { return };
    env.stall_commits().await;
    let (app, auth) = (env.app.clone(), env.auth());
    let (content_type, body) = multipart(&[("title", "lost")], &[("files", "endedfile.txt", b"x")]);
    let told = env.told.load(std::sync::atomic::Ordering::SeqCst);
    let running = tokio::spawn(async move {
        raw_request(
            &app,
            "POST",
            "/api/collections/docs/records",
            &[
                ("content-type", content_type.as_str()),
                ("authorization", auth.as_str()),
            ],
            body,
        )
        .await
    });
    until_active(&env.tdb.url, "COMMIT", 1).await;
    // (the server tells the client with a FATAL 57P01 as it ends the session)
    env.client
        .batch_execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE datname = current_database() AND state = 'active'
               AND query LIKE '%COMMIT%' AND pid <> pg_backend_pid()",
        )
        .await
        .unwrap();
    let (status, _, bytes) = running.await.unwrap();
    let res: Value = serde_json::from_slice(&bytes).unwrap();
    assert_not_known(status, &res);
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(env.told.load(std::sync::atomic::Ordering::SeqCst), told);
    assert!(env.has_stored("endedfile"), "{:?}", env.stored());
}
