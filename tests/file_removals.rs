//! The removal of the files a write no longer needs (the files of a deleted record, a replaced
//! file) is recorded in the write's transaction and done after it commits; what a write that
//! was stopped in between left is removed by the periodic cleanup. See `setup_flow.rs` for how
//! to point the tests at a database.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

struct Env {
    tdb: TestDb,
    app: Arc<App>,
    admin: String,
    dir: tempfile::TempDir,
    client: tokio_postgres::Client,
}

impl Env {
    async fn new() -> Option<Env> {
        let tdb = TestDb::create().await?;
        let (app, admin, dir) = ready_app(&tdb).await;
        let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        let env = Env {
            tdb,
            app,
            admin,
            dir,
            client,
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
                    { "name": "files", "type": "file", "maxSelect": 20 }
                ],
                "listRule": "", "viewRule": "",
                "createRule": "", "updateRule": "", "deleteRule": ""
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        Some(env)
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
        let (content_type, body) = multipart(&[("title", "t")], files);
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

    /// A record with files named `names`.
    async fn record_with(&self, names: &[&str]) -> String {
        let files: Vec<(&str, &str, &[u8])> = names
            .iter()
            .map(|n| ("files", *n, b"content".as_slice()))
            .collect();
        let (status, record) = self
            .send("POST", "/api/collections/docs/records", &files)
            .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        record["id"].as_str().unwrap().to_string()
    }

    fn storage(&self) -> std::path::PathBuf {
        self.dir.path().join("storage")
    }

    /// The stored files, as paths under the storage directory.
    fn stored_files(&self) -> Vec<String> {
        let root = self.storage();
        let mut out = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(
                        path.strip_prefix(&root)
                            .unwrap()
                            .to_string_lossy()
                            .to_string(),
                    );
                }
            }
        }
        out.sort();
        out
    }

    /// The folder of a record's files under the storage directory.
    fn folder(&self, id: &str) -> std::path::PathBuf {
        let stored = self.stored_files();
        let first = stored
            .iter()
            .find(|f| f.contains(id))
            .unwrap_or_else(|| panic!("no file of {id} in {stored:?}"));
        self.storage()
            .join(first.split('/').next().unwrap())
            .join(id)
    }

    async fn collection_id(&self) -> String {
        self.client
            .query_one(
                "SELECT id FROM _slonbase.collections WHERE name = 'docs'",
                &[],
            )
            .await
            .unwrap()
            .get(0)
    }

    async fn pending(&self) -> i64 {
        self.client
            .query_one("SELECT count(*) FROM _slonbase.file_removals", &[])
            .await
            .unwrap()
            .get(0)
    }

    /// How many rows were ever recorded (the ones removed since are counted).
    async fn recorded_ever(&self) -> i64 {
        self.client
            .query_one(
                "SELECT coalesce(pg_sequence_last_value('_slonbase.file_removals_id_seq'), 0)::bigint",
                &[],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// Whether directory permissions can't stop this process (it runs as root).
    fn permissions_ignored(&self) -> bool {
        let folder = self.storage();
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = folder.join("probe");
        let writable = std::fs::File::create(&probe).is_ok();
        let _ = std::fs::remove_file(&probe);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        writable
    }

    /// Records a removal as if a write had, old enough for the cleanup.
    async fn record_removal(&self, collection_id: &str, id: &str, name: Option<&str>, age: &str) {
        self.client
            .execute(
                "INSERT INTO _slonbase.file_removals (batch, collection_id, record_id, name, created)
                 VALUES ('b', $1, $2, $3, now() - $4::text::interval)",
                &[&collection_id, &id, &name, &age],
            )
            .await
            .unwrap();
    }

    /// Makes what is recorded old enough for the cleanup to take.
    async fn age_pending(&self) {
        self.client
            .execute(
                "UPDATE _slonbase.file_removals SET created = now() - interval '2 minutes'",
                &[],
            )
            .await
            .unwrap();
    }

    async fn clean_up(&self) {
        slonbase::records::files::remove_pending(&self.app.core().unwrap()).await;
    }

    async fn until(&self, what: &str, mut ready: impl AsyncFnMut(&Env) -> bool) {
        for _ in 0..400 {
            if ready(self).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for {what}");
    }
}

/// A request running on a runtime of its own, which [`Running::stop`] ends: the work stops where
/// it is, as when the process dies. (Dropping the request alone doesn't stop a write.)
struct Running {
    stop: tokio::sync::oneshot::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl Running {
    fn delete(env: &Env, uri: String) -> Running {
        let (app, auth) = (env.app.clone(), env.auth());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let headers = [("authorization", auth.as_str())];
                tokio::select! {
                    _ = request(&app, "DELETE", &uri, &headers, None) => {}
                    _ = stopped => {}
                }
            });
        });
        Running { stop, thread }
    }

    fn stop(self) {
        let _ = self.stop.send(());
        self.thread.join().unwrap();
    }
}

/// Holds, until dropped, the lock a write takes for a record's files: whoever removes the files
/// of the record then waits for it.
struct HeldLock {
    client: tokio_postgres::Client,
}

impl HeldLock {
    async fn take(env: &Env, collection_id: &str, id: &str) -> HeldLock {
        let (client, connection) = tokio_postgres::connect(&env.tdb.url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        client.batch_execute("BEGIN").await.unwrap();
        client
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                &[&format!("slonbase.files:{collection_id}/{id}")],
            )
            .await
            .unwrap();
        HeldLock { client }
    }

    async fn release(self) {
        self.client.batch_execute("COMMIT").await.unwrap();
    }
}

/// A delete whose request is dropped after its commit (the client left, a timeout, a shutdown)
/// leaves its files to the cleanup, which removes them once they are a minute old, not before.
#[tokio::test]
async fn files_of_a_write_stopped_after_its_commit_are_removed_by_the_cleanup() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with(&["a.txt", "b.txt"]).await;
    let cid = env.collection_id().await;
    assert_eq!(env.stored_files().len(), 2);

    // (the removal waits for the record's lock, after the delete committed)
    let lock = HeldLock::take(&env, &cid, &id).await;
    let deleting = Running::delete(&env, format!("/api/collections/docs/records/{id}"));
    env.until("the delete to be committed", async |env| {
        env.pending().await > 0
    })
    .await;
    deleting.stop();
    lock.release().await;

    let (status, _) = request(
        &env.app,
        "GET",
        &format!("/api/collections/docs/records/{id}"),
        &[("authorization", env.auth().as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the record was deleted");
    assert_eq!(env.stored_files().len(), 2, "nothing removed them");

    // (a write that is still running its own removal isn't raced)
    env.clean_up().await;
    assert_eq!(env.stored_files().len(), 2, "too young for the cleanup");
    assert_eq!(env.pending().await, 1);

    env.age_pending().await;
    env.clean_up().await;
    assert!(env.stored_files().is_empty(), "{:?}", env.stored_files());
    assert_eq!(env.pending().await, 0, "the row goes with the files");
    env.tdb.drop_db().await;
}

/// A removal recorded for a record that exists again with the id (made again, or put back by
/// SQL) keeps the files the record names, and its row goes.
#[tokio::test]
async fn a_recorded_removal_keeps_the_files_of_a_record_that_exists_again() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with(&["kept.txt"]).await;
    let cid = env.collection_id().await;
    assert_eq!(env.pending().await, 0);
    env.client
        .execute(
            "INSERT INTO _slonbase.file_removals (batch, collection_id, record_id, name, created)
             VALUES ('b', $1, $2, NULL, now() - interval '2 minutes')",
            &[&cid, &id],
        )
        .await
        .unwrap();
    env.clean_up().await;
    assert_eq!(env.stored_files().len(), 1, "{:?}", env.stored_files());
    assert_eq!(env.pending().await, 0);
    env.tdb.drop_db().await;
}

/// A removal the storage refuses leaves its row, for the next run: after a delete, and after a
/// file was replaced. A file that is already gone is removed all the same.
#[tokio::test]
async fn a_failed_removal_leaves_its_row_for_the_next_run() {
    let Some(env) = Env::new().await else { return };
    if env.permissions_ignored() {
        return;
    }
    let id = env.record_with(&["a.txt", "b.txt"]).await;
    let folder = env.folder(&id);
    let uri = format!("/api/collections/docs/records/{id}");
    let auth = env.auth();

    // (the folder can't be changed: the files can't be removed)
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (status, _) = request(
        &env.app,
        "PATCH",
        &uri,
        &[("authorization", auth.as_str())],
        Some(json!({ "files": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(env.pending().await, 2, "a row for each replaced file");
    assert_eq!(env.stored_files().len(), 2);
    env.age_pending().await;
    env.clean_up().await;
    assert_eq!(env.pending().await, 2, "still there for the next run");

    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    // (one of the two is gone already)
    let one = env.stored_files().remove(0);
    std::fs::remove_file(env.storage().join(one)).unwrap();
    env.clean_up().await;
    assert!(env.stored_files().is_empty(), "{:?}", env.stored_files());
    assert_eq!(env.pending().await, 0);

    let id = env.record_with(&["c.txt"]).await;
    let folder = env.folder(&id);
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (status, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/collections/docs/records/{id}"),
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(env.pending().await, 1);
    env.age_pending().await;
    env.clean_up().await;
    assert_eq!(env.pending().await, 1, "still there for the next run");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    env.clean_up().await;
    assert!(env.stored_files().is_empty(), "{:?}", env.stored_files());
    assert_eq!(env.pending().await, 0);
    env.tdb.drop_db().await;
}

/// A write that is rolled back records nothing to remove, and its files stay.
#[tokio::test]
async fn a_rolled_back_write_records_no_removal() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with(&["a.txt"]).await;
    let auth = env.auth();
    let (status, res) = request(
        &env.app,
        "PATCH",
        "/api/settings",
        &[("authorization", auth.as_str())],
        Some(json!({ "batch": { "enabled": true, "maxRequests": 6 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = request(
        &env.app,
        "POST",
        "/api/batch",
        &[("authorization", auth.as_str())],
        Some(json!({ "requests": [
            { "method": "DELETE", "url": format!("/api/collections/docs/records/{id}") },
            { "method": "POST", "url": "/api/collections/nothing/records", "body": {} },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(env.pending().await, 0);
    assert_eq!(env.stored_files().len(), 1);
    env.tdb.drop_db().await;
}

/// The write has given its connection back when its files are removed: only the removal's own
/// is in use, even while it waits, and with many files to remove.
#[tokio::test]
async fn the_connection_of_a_write_is_released_before_its_files_are_removed() {
    let Some(env) = Env::new().await else { return };
    let names: Vec<String> = (0..20).map(|i| format!("f{i}.txt")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let id = env.record_with(&names).await;
    let cid = env.collection_id().await;
    let core = env.app.core().unwrap();

    let lock = HeldLock::take(&env, &cid, &id).await;
    let (app, auth, uri) = (
        env.app.clone(),
        env.auth(),
        format!("/api/collections/docs/records/{id}"),
    );
    let deleting = tokio::spawn(async move {
        request(
            &app,
            "DELETE",
            &uri,
            &[("authorization", auth.as_str())],
            None,
        )
        .await
    });
    env.until("the delete to be committed", async |env| {
        env.pending().await > 0
    })
    .await;
    // (the removal waits for the lock)
    env.until("the removal to wait for the lock", async |env| {
        let waiting: i64 = env
            .client
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        waiting > 0
    })
    .await;
    // (what is in use is the removal waiting for the lock; a connection another task has for a
    // moment does not count, one the write kept would stay)
    env.until("the write to have given its connection back", async |_| {
        let status = core.pool.status();
        status.size - status.available <= 1
    })
    .await;
    lock.release().await;
    let (status, _) = deleting.await.unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(env.stored_files().is_empty());
    assert_eq!(env.pending().await, 0);
    env.tdb.drop_db().await;
}

/// A delete or a truncate in a collection with no file field records nothing: there is nothing
/// to remove.
#[tokio::test]
async fn a_collection_without_file_fields_records_no_removal() {
    let Some(env) = Env::new().await else { return };
    let auth = env.auth();
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/collections",
        &[("authorization", auth.as_str())],
        Some(json!({
            "name": "notes",
            "fields": [{ "name": "title", "type": "text" }],
            "listRule": "", "viewRule": "",
            "createRule": "", "updateRule": "", "deleteRule": ""
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut ids = Vec::new();
    for _ in 0..3 {
        let (status, record) = request(
            &env.app,
            "POST",
            "/api/collections/notes/records",
            &[("authorization", auth.as_str())],
            Some(json!({ "title": "t" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        ids.push(record["id"].as_str().unwrap().to_string());
    }
    let (status, _) = request(
        &env.app,
        "DELETE",
        &format!("/api/collections/notes/records/{}", ids[0]),
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = request(
        &env.app,
        "DELETE",
        "/api/collections/notes/truncate",
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(env.recorded_ever().await, 0);
    env.tdb.drop_db().await;
}

/// A truncate whose request is dropped after its commit leaves its files to the cleanup.
#[tokio::test]
async fn files_of_a_truncate_stopped_after_its_commit_are_removed_by_the_cleanup() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with(&["a.txt"]).await;
    let cid = env.collection_id().await;
    let lock = HeldLock::take(&env, &cid, &id).await;
    let truncating = Running::delete(&env, "/api/collections/docs/truncate".into());
    env.until("the truncate to be committed", async |env| {
        env.pending().await > 0
    })
    .await;
    truncating.stop();
    lock.release().await;
    assert_eq!(env.stored_files().len(), 1);
    env.age_pending().await;
    env.clean_up().await;
    assert!(env.stored_files().is_empty(), "{:?}", env.stored_files());
    assert_eq!(env.pending().await, 0);
    env.tdb.drop_db().await;
}

/// A row for a file is run by the cleanup only if the record doesn't name the file: the files
/// it still names stay (a row left from before a restore, say), and the row goes either way.
#[tokio::test]
async fn a_file_row_removes_a_file_only_when_the_record_no_longer_names_it() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with(&["kept.txt"]).await;
    let cid = env.collection_id().await;
    let folder = env.folder(&id);
    let kept = env.stored_files().remove(0);
    let kept_name = kept.rsplit('/').next().unwrap().to_string();
    // (a file the update replaced, as it was left)
    std::fs::write(folder.join("replaced_0123456789.txt"), b"old").unwrap();
    env.record_removal(&cid, &id, Some(&kept_name), "2 minutes")
        .await;
    env.record_removal(&cid, &id, Some("replaced_0123456789.txt"), "2 minutes")
        .await;
    env.clean_up().await;
    assert_eq!(
        env.stored_files(),
        vec![kept],
        "only the file nothing names went"
    );
    assert_eq!(env.pending().await, 0);
    env.tdb.drop_db().await;
}

/// A row for a collection the instance doesn't know stays for a later run, unless it is a day
/// old.
#[tokio::test]
async fn a_row_of_an_unknown_collection_stays_for_a_later_run() {
    let Some(env) = Env::new().await else { return };
    env.record_removal("pbc_unknown0001", "r1", None, "2 minutes")
        .await;
    env.record_removal("pbc_unknown0001", "r2", Some("f.txt"), "2 minutes")
        .await;
    env.clean_up().await;
    assert_eq!(env.pending().await, 2);
    env.record_removal("pbc_unknown0001", "r3", None, "2 days")
        .await;
    env.clean_up().await;
    assert_eq!(env.pending().await, 2, "the one a day old went");
    env.tdb.drop_db().await;
}

/// Whether storage holds exactly the files `names` (and what local storage keeps beside them).
fn holds_only(env: &Env, names: &[&str]) -> bool {
    let files: Vec<String> = env
        .stored_files()
        .into_iter()
        .filter(|f| !f.ends_with(".attrs"))
        .collect();
    files.len() == names.len()
        && names
            .iter()
            .all(|name| files.iter().any(|f| f.ends_with(&format!("/{name}"))))
}

/// Gives `docs.files` the given `maxSelect`.
async fn set_max_select(env: &Env, max_select: i64) {
    let uri = "/api/collections/docs";
    let auth = env.auth();
    let headers = [("authorization", auth.as_str())];
    let (_, mut collection) = request(&env.app, "GET", uri, &headers, None).await;
    for field in collection["fields"].as_array_mut().unwrap() {
        if field["name"] == "files" {
            field["maxSelect"] = json!(max_select);
        }
    }
    let body = json!({ "fields": collection["fields"] });
    let (status, res) = request(&env.app, "PATCH", uri, &headers, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

#[tokio::test]
async fn single_values_store_only_the_file_they_keep() {
    let Some(env) = Env::new().await else { return };
    let id = env.record_with(&["a.txt", "b.txt", "c.txt"]).await;
    let record_uri = format!("/api/collections/docs/records/{id}");
    let auth = env.auth();
    let headers = [("authorization", auth.as_str())];

    set_max_select(&env, 1).await;
    let (_, record) = request(&env.app, "GET", &record_uri, &headers, None).await;
    let kept = record["files"].as_str().unwrap().to_string();
    assert!(kept.starts_with('c'), "{record}");
    env.until("the dropped files to go", async |env| {
        holds_only(env, &[&kept])
    })
    .await;

    // several files sent to the single field: only the last is stored, on create and update
    for (method, uri) in [
        ("PATCH", record_uri.as_str()),
        ("POST", "/api/collections/docs/records"),
    ] {
        let files: [(&str, &str, &[u8]); 2] = [("files", "d.txt", b"d"), ("files", "e.txt", b"e")];
        let (status, record) = env.send(method, uri, &files).await;
        assert_eq!(status, StatusCode::OK, "{record}");
    }
    let (_, list) = request(
        &env.app,
        "GET",
        "/api/collections/docs/records",
        &headers,
        None,
    )
    .await;
    let names: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["files"].as_str().unwrap())
        .collect();
    assert!(names.iter().all(|n| n.starts_with('e')), "{list}");
    env.until("only the kept files", async |env| holds_only(env, &names))
        .await;
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn a_collection_change_that_removes_its_files_leaves_no_row() {
    let Some(env) = Env::new().await else { return };
    env.record_with(&["a.txt", "b.txt"]).await;
    let auth = env.auth();
    let headers = [("authorization", auth.as_str())];
    let uri = "/api/collections/docs";
    let (_, mut docs) = request(&env.app, "GET", uri, &headers, None).await;
    for field in docs["fields"].as_array_mut().unwrap() {
        if field["name"] == "files" {
            field["maxSelect"] = json!(1);
        }
    }
    let (status, res) = request(&env.app, "PATCH", uri, &headers, Some(docs)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(env.stored_files().len(), 1);
    assert_eq!(env.pending().await, 0);
}

/// The files a lowered `maxSelect` drops are recorded with the change: what the server could not
/// remove, the cleanup does.
#[tokio::test]
async fn files_dropped_by_a_collection_change_are_left_to_the_cleanup() {
    let Some(env) = Env::new().await else { return };
    if env.permissions_ignored() {
        return;
    }
    let id = env.record_with(&["a.txt", "b.txt"]).await;
    let folder = env.folder(&id);
    let record = format!("/api/collections/docs/records/{id}");
    let auth = env.auth();
    let headers = [("authorization", auth.as_str())];
    let (_, mut docs) = request(&env.app, "GET", "/api/collections/docs", &headers, None).await;
    for field in docs["fields"].as_array_mut().unwrap() {
        if field["name"] == "files" {
            field["maxSelect"] = json!(1);
        }
    }
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    let uri = "/api/collections/docs";
    let (status, res) = request(&env.app, "PATCH", uri, &headers, Some(docs)).await;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(env.stored_files().len(), 2);
    assert_eq!(env.pending().await, 1);

    env.age_pending().await;
    env.clean_up().await;
    let left = env.stored_files();
    // the record's last file is the one kept
    let (_, record) = request(&env.app, "GET", &record, &headers, None).await;
    let kept = record["files"].as_str().unwrap();
    assert!(
        left.len() == 1 && left[0].ends_with(kept),
        "{left:?} {record}"
    );
    assert_eq!(env.pending().await, 0);
}
