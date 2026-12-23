//! A write that stores files transfers them before it takes a pooled connection: a slow upload
//! to S3 holds no connection, no transaction and no lock. A write that is refused before it
//! would store anything stores nothing, and the files of one refused later are removed.

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;
use tokio::sync::Semaphore;

const DOCS: &str = "/api/collections/docs/records";

/// An S3 server in memory whose uploads (PUT) can be held until the test lets them go.
#[derive(Clone, Default)]
struct FakeS3 {
    objects: Arc<std::sync::Mutex<HashMap<String, Bytes>>>,
    /// The uploads that arrived (held or not).
    puts: Arc<AtomicUsize>,
    /// Held uploads wait for a permit when set.
    gate: Arc<std::sync::Mutex<Option<Arc<Semaphore>>>>,
    /// Uploads fail when set.
    failing: Arc<std::sync::atomic::AtomicBool>,
    /// Deletions fail when set.
    refusing_deletes: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeS3 {
    /// Serves on a local port; returns its endpoint.
    async fn start(&self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(serve).with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// Holds the uploads from now on.
    fn hold(&self) -> Arc<Semaphore> {
        let gate = Arc::new(Semaphore::new(0));
        *self.gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    fn puts(&self) -> usize {
        self.puts.load(Ordering::SeqCst)
    }

    /// The keys stored, sorted.
    fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.objects.lock().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    /// Waits until `count` uploads have arrived; false if they don't within a few seconds.
    async fn arrived(&self, count: usize) -> bool {
        for _ in 0..500 {
            if self.puts() >= count {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }
}

/// The object key of a path-style request (`/{bucket}/{key}`).
fn object_key(path: &str) -> String {
    path.trim_start_matches('/')
        .split_once('/')
        .map(|(_, key)| key.to_string())
        .unwrap_or_default()
}

async fn serve(State(s3): State<FakeS3>, request: Request) -> Response {
    let key = object_key(request.uri().path());
    let listing = request
        .uri()
        .query()
        .is_some_and(|q| q.contains("list-type"));
    match *request.method() {
        Method::PUT if s3.failing.load(Ordering::SeqCst) => {
            s3.puts.fetch_add(1, Ordering::SeqCst);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Method::PUT => {
            s3.puts.fetch_add(1, Ordering::SeqCst);
            let data = axum::body::to_bytes(request.into_body(), usize::MAX)
                .await
                .unwrap();
            let gate = s3.gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            s3.objects.lock().unwrap().insert(key, data);
            (StatusCode::OK, [("etag", "\"x\"")]).into_response()
        }
        Method::GET if listing => {
            let prefix = request
                .uri()
                .query()
                .and_then(|q| q.split('&').find_map(|p| p.strip_prefix("prefix=")))
                .unwrap_or_default()
                .replace("%2F", "/");
            let listed: String = s3
                .objects
                .lock()
                .unwrap()
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .map(|k| format!("<Contents><Key>{k}</Key></Contents>"))
                .collect();
            // (a prefix is sent with its slashes as %2F: all these tests' keys need)
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><IsTruncated>false</IsTruncated>{listed}</ListBucketResult>"
            );
            (StatusCode::OK, xml).into_response()
        }
        Method::GET | Method::HEAD => match s3.objects.lock().unwrap().get(&key).cloned() {
            Some(data) => (StatusCode::OK, data).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Method::DELETE if s3.refusing_deletes.load(Ordering::SeqCst) => {
            StatusCode::FORBIDDEN.into_response()
        }
        Method::DELETE => {
            s3.objects.lock().unwrap().remove(&key);
            StatusCode::NO_CONTENT.into_response()
        }
        Method::POST => {
            // (a multi-object delete: the keys it names are removed)
            let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&body);
            for named in body.split("<Key>").skip(1) {
                if let Some((named_key, _)) = named.split_once("</Key>") {
                    s3.objects.lock().unwrap().remove(named_key);
                }
            }
            (StatusCode::OK, "<DeleteResult></DeleteResult>").into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

struct Setup {
    tdb: TestDb,
    app: Arc<App>,
    token: String,
    _dir: tempfile::TempDir,
    s3: FakeS3,
}

/// An app with `connections` pooled connections (none of them kept for jobs), its files in the
/// fake S3, and a `docs` collection with a file field.
async fn setup(connections: usize, extensions: slonbase::Extensions) -> Option<Setup> {
    let tdb = TestDb::create().await?;
    let s3 = FakeS3::default();
    let endpoint = s3.start().await;
    let toml = format!(
        "[database]\nmax_connections = {connections}\njob_connections = 0\n\n[storage]\ns3_allow_hosts = [\"127.0.0.1\"]\n"
    );
    let (app, token, dir) = ready_app_with_file_and(&tdb, &toml, extensions).await;
    let s = Setup {
        tdb,
        app,
        token,
        _dir: dir,
        s3,
    };
    let s3_settings = json!({
        "s3": {
            "enabled": true, "bucket": "files", "region": "us-east-1", "endpoint": endpoint,
            "accessKey": "key", "secret": "secret", "forcePathStyle": true,
        },
        "batch": { "enabled": true, "maxRequests": 10 },
    });
    let (status, body) = s
        .json("PATCH", "/api/settings", &s.token, s3_settings)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let docs = json!({
        "name": "docs",
        "type": "base",
        "createRule": "title != 'refused'",
        "updateRule": "@request.auth.id != ''",
        "listRule": "",
        "viewRule": "",
        "fields": [
            { "name": "title", "type": "text", "required": true },
            { "name": "file", "type": "file", "maxSelect": 1, "maxSize": 1_000_000 },
        ],
    });
    let (status, body) = s.json("POST", "/api/collections", &s.token, docs).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    Some(s)
}

impl Setup {
    async fn json(&self, method: &str, uri: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let auth = format!("Bearer {token}");
        request(
            &self.app,
            method,
            uri,
            &[("authorization", auth.as_str())],
            Some(body),
        )
        .await
    }

    /// Sends a write with a file in the background; `token` may be empty.
    fn send(
        &self,
        method: &'static str,
        uri: String,
        token: &str,
        fields: Vec<(&'static str, String)>,
        files: Vec<(&'static str, &'static str, Vec<u8>)>,
    ) -> tokio::task::JoinHandle<(StatusCode, Value)> {
        let (app, auth) = (self.app.clone(), format!("Bearer {token}"));
        let anonymous = token.is_empty();
        tokio::spawn(async move {
            let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let files: Vec<(&str, &str, &[u8])> = files
                .iter()
                .map(|(k, n, d)| (*k, *n, d.as_slice()))
                .collect();
            let (content_type, body) = multipart(&fields, &files);
            let mut headers = vec![("content-type", content_type.as_str())];
            if !anonymous {
                headers.push(("authorization", auth.as_str()));
            }
            let (status, _, bytes) = raw_request(&app, method, &uri, &headers, body).await;
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        })
    }

    /// Pooled connections in use.
    fn connections_in_use(&self) -> usize {
        let status = self.app.core().unwrap().pool.status();
        status.size.saturating_sub(status.available)
    }

    /// While `count` uploads are held: no pooled connection is in use (once what else ran, a
    /// log written say, has given its back), and a read gets one at once.
    async fn uploads_hold_no_connection(&self, count: usize) {
        assert!(
            self.s3.arrived(count).await,
            "only {} of {count} uploads started",
            self.s3.puts()
        );
        let mut in_use = self.connections_in_use();
        for _ in 0..200 {
            if in_use == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            in_use = self.connections_in_use();
        }
        assert_eq!(in_use, 0, "connections held while the files upload");
        assert_eq!(self.s3.puts(), count, "uploads went through while held");
        let read = tokio::time::timeout(
            Duration::from_secs(5),
            self.json("GET", DOCS, &self.token, Value::Null),
        );
        let (status, body) = read.await.expect("a read found no connection");
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn create(&self, title: &str) -> String {
        let (status, body) = self
            .json("POST", DOCS, &self.token, json!({ "title": title }))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["id"].as_str().unwrap().to_string()
    }
}

/// Writes held in their uploads (as many as take turns at once: all connections but one) hold no
/// connection; once the uploads go through, every write is saved with its file.
#[tokio::test]
async fn creates_and_updates_hold_no_connection_while_their_files_upload() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let ids = [s.create("a").await];
    let gate = s.s3.hold();
    let mut writes = Vec::new();
    for i in 0..2 {
        let fields = vec![("title", format!("new {i}"))];
        let file = vec![("file", "a.txt", format!("created {i}").into_bytes())];
        writes.push(s.send("POST", DOCS.into(), &s.token, fields, file));
    }
    for (i, id) in ids.iter().enumerate() {
        let file = vec![("file", "b.txt", format!("updated {i}").into_bytes())];
        writes.push(s.send("PATCH", format!("{DOCS}/{id}"), &s.token, vec![], file));
    }
    s.uploads_hold_no_connection(3).await;
    gate.add_permits(1000);
    for write in writes {
        let (status, body) = write.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let name = body["file"].as_str().unwrap();
        let key = format!(
            "{}/{}/{name}",
            body["collectionId"].as_str().unwrap(),
            body["id"].as_str().unwrap()
        );
        assert!(s.s3.keys().contains(&key), "{key} not in {:?}", s.s3.keys());
    }
    // (every file stored is one a record has, and each was uploaded once: before its write,
    // not again inside it)
    assert_eq!(s.s3.keys().len(), 3, "{:?}", s.s3.keys());
    assert_eq!(s.s3.puts(), 3, "files uploaded again inside their writes");
    s.tdb.drop_db().await;
}

/// Truncates `docs`, two records with files, on a pool of one connection: the removal of their
/// files takes a connection once the truncate has given its own back.
async fn truncating_removes_the_files(s: &Setup) {
    for i in 0..2 {
        let fields = vec![("title", format!("doc {i}"))];
        let file = vec![("file", "a.txt", format!("file {i}").into_bytes())];
        let (status, body) = s
            .send("POST", DOCS.into(), &s.token, fields, file)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(s.s3.keys().len(), 2);
    let (status, body) = s
        .json(
            "DELETE",
            "/api/collections/docs/truncate",
            &s.token,
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(s.s3.keys().is_empty(), "{:?}", s.s3.keys());
}

/// A truncate hands its connection back before its deleted records' files are removed, which
/// take connections of their own: even a pool of one serves it (one statement for a collection
/// nothing refers to).
#[tokio::test]
async fn a_truncate_leaves_a_connection_for_the_removal_of_the_files_it_deleted() {
    let Some(s) = setup(1, Default::default()).await else {
        return;
    };
    truncating_removes_the_files(&s).await;
    s.tdb.drop_db().await;
}

/// The same when the records are deleted one by one, as a relation to the collection requires.
#[tokio::test]
async fn a_truncate_record_by_record_leaves_a_connection_for_the_removal_of_the_files() {
    let Some(s) = setup(1, Default::default()).await else {
        return;
    };
    let (status, docs) = s
        .json("GET", "/api/collections/docs", &s.token, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK, "{docs}");
    let notes = json!({
        "name": "notes",
        "type": "base",
        "fields": [{ "name": "doc", "type": "relation", "collectionId": docs["id"], "maxSelect": 1 }],
    });
    let (status, body) = s.json("POST", "/api/collections", &s.token, notes).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    truncating_removes_the_files(&s).await;
    s.tdb.drop_db().await;
}

/// So do batches: their files are stored before the batch's transaction begins.
#[tokio::test]
async fn batches_hold_no_connection_while_their_files_upload() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let id = s.create("a").await;
    let gate = s.s3.hold();
    let mut writes = Vec::new();
    for i in 0..3 {
        let payload = json!({ "requests": [
            { "method": "POST", "url": "/api/collections/docs/records", "body": { "title": format!("new {i}") } },
            { "method": "PATCH", "url": format!("/api/collections/docs/records/{id}"), "body": {} },
        ]});
        let fields = vec![("@jsonPayload", payload.to_string())];
        let files = vec![
            (
                "requests.0.file",
                "a.txt",
                format!("created {i}").into_bytes(),
            ),
            (
                "requests.1.file",
                "b.txt",
                format!("updated {i}").into_bytes(),
            ),
        ];
        writes.push(s.send("POST", "/api/batch".into(), &s.token, fields, files));
    }
    s.uploads_hold_no_connection(6).await;
    gate.add_permits(1000);
    for write in writes {
        let (status, body) = write.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // the three created records' files and the updated record's last file; the files the
    // other updates replaced are removed
    let (status, list) = s
        .json("GET", &format!("{DOCS}?perPage=10"), &s.token, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let mut named: Vec<String> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["file"] != "")
        .map(|r| {
            format!(
                "{}/{}/{}",
                r["collectionId"].as_str().unwrap(),
                r["id"].as_str().unwrap(),
                r["file"].as_str().unwrap()
            )
        })
        .collect();
    named.sort();
    assert_eq!(named.len(), 4, "{list}");
    assert_eq!(s.s3.keys(), named);
    assert_eq!(s.s3.puts(), 6, "files uploaded again inside their writes");
    s.tdb.drop_db().await;
}

/// A batch that fails before a request with a file is written removes that file, which was
/// stored before the transaction and that no write took.
#[tokio::test]
async fn a_failed_batch_removes_the_files_stored_for_requests_it_did_not_reach() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let payload = json!({ "requests": [
        { "method": "PATCH", "url": "/api/collections/docs/records/missing", "body": { "title": "x" } },
        { "method": "POST", "url": "/api/collections/docs/records", "body": { "title": "new" } },
    ]});
    let fields = vec![("@jsonPayload", payload.to_string())];
    let files = vec![("requests.1.file", "a.txt", b"some text".to_vec())];
    let (status, body) = s
        .send("POST", "/api/batch".into(), &s.token, fields, files)
        .await
        .unwrap();
    assert!(status.is_client_error(), "{status}: {body}");
    assert_eq!(s.s3.puts(), 1, "the file wasn't stored before the batch");
    assert!(s.s3.keys().is_empty(), "{:?}", s.s3.keys());
    s.tdb.drop_db().await;
}

/// Holds a create's upload, applies `settings` while it is held, lets it go, and returns the
/// record and the path of its file in storage.
async fn create_while_settings_change(s: &Setup, settings: Value) -> (Value, String) {
    let gate = s.s3.hold();
    let write = s.send(
        "POST",
        DOCS.into(),
        &s.token,
        vec![("title", "t".to_string())],
        vec![("file", "a.txt", b"some text".to_vec())],
    );
    assert!(s.s3.arrived(1).await, "the upload never started");
    let (status, body) = s.json("PATCH", "/api/settings", &s.token, settings).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    gate.add_permits(1000);
    let (status, body) = write.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let path = format!(
        "{}/{}/{}",
        body["collectionId"].as_str().unwrap(),
        body["id"].as_str().unwrap(),
        body["file"].as_str().unwrap()
    );
    (body, path)
}

/// The file at `path`, as the API serves it.
async fn served(s: &Setup, path: &str) -> (StatusCode, Vec<u8>) {
    let (status, _, served) =
        raw_request(&s.app, "GET", &format!("/api/files/{path}"), &[], vec![]).await;
    (status, served)
}

/// A file stored before its write in a storage the settings replace meanwhile is stored by the
/// write in the new one, and removed from the old one.
#[tokio::test]
async fn a_storage_replaced_during_the_upload_gets_the_file() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let (_, path) = create_while_settings_change(&s, json!({ "s3": { "enabled": false } })).await;
    assert_eq!(
        served(&s, &path).await,
        (StatusCode::OK, b"some text".to_vec())
    );
    assert!(s.s3.keys().is_empty(), "{:?}", s.s3.keys());
    s.tdb.drop_db().await;
}

/// Settings that make a new storage for the same bucket (downloads now presigned) while a file is
/// stored before its write keep it: the write takes it as it is.
#[tokio::test]
async fn a_storage_remade_for_the_same_bucket_keeps_the_file() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let settings = json!({ "s3": { "presignedDownloads": true } });
    let (_, path) = create_while_settings_change(&s, settings).await;
    assert_eq!(
        s.s3.keys(),
        std::slice::from_ref(&path),
        "the file the record names is gone"
    );
    assert_eq!(s.s3.puts(), 1, "the file was uploaded again");
    s.tdb.drop_db().await;
}

/// So do new credentials for the same bucket.
#[tokio::test]
async fn new_credentials_for_the_same_bucket_keep_the_file() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let settings = json!({ "s3": { "accessKey": "other-key", "secret": "other-secret" } });
    let (_, path) = create_while_settings_change(&s, settings).await;
    assert_eq!(
        s.s3.keys(),
        std::slice::from_ref(&path),
        "the file the record names is gone"
    );
    assert_eq!(
        served(&s, &path).await,
        (StatusCode::OK, b"some text".to_vec())
    );
    assert_eq!(s.s3.puts(), 1, "the file was uploaded again");
    s.tdb.drop_db().await;
}

/// A write the caller may not make, or that is invalid, stores nothing: it is refused before its
/// files would be transferred.
#[tokio::test]
async fn refused_writes_store_nothing() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let id = s.create("a").await;
    let file = || vec![("file", "a.txt", b"some text".to_vec())];
    let title = || vec![("title", "t".to_string())];
    let refusals = [
        // nobody signed in: the update rule refuses it
        s.send("PATCH", format!("{DOCS}/{id}"), "", vec![], file()),
        // invalid: the title is required
        s.send("POST", DOCS.into(), &s.token, vec![], file()),
        // a file too large
        s.send(
            "POST",
            DOCS.into(),
            &s.token,
            title(),
            vec![("file", "big.bin", vec![b'x'; 1_000_001])],
        ),
        // a record that isn't there
        s.send("PATCH", format!("{DOCS}/missing"), &s.token, vec![], file()),
    ];
    for refusal in refusals {
        let (status, body) = refusal.await.unwrap();
        assert!(status.is_client_error(), "{status}: {body}");
    }
    assert_eq!(s.s3.puts(), 0, "uploads made for refused writes");
    assert!(s.s3.keys().is_empty(), "{:?}", s.s3.keys());
    s.tdb.drop_db().await;
}

/// A write refused once it is made (by the create rule, checked against the inserted record)
/// leaves none of its files.
#[tokio::test]
async fn the_files_of_a_write_refused_by_its_rule_are_removed() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let fields = vec![("title", "refused".to_string())];
    let file = vec![("file", "a.txt", b"some text".to_vec())];
    let (status, body) = s.send("POST", DOCS.into(), "", fields, file).await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(s.s3.puts(), 1);
    assert!(s.s3.keys().is_empty(), "{:?}", s.s3.keys());
    s.tdb.drop_db().await;
}

/// A hook that gives the record another id gets its file under that id: the file stored for the
/// id made before the write is removed.
#[tokio::test]
async fn a_hook_that_changes_the_id_gets_the_file_under_its_own() {
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_record_create
        .add(&["docs"], |mut e, next| async move {
            e.record.insert("id".into(), json!("hookchosenid123"));
            next.run(e).await
        });
    let Some(s) = setup(4, ext).await else {
        return;
    };
    let fields = vec![("title", "t".to_string())];
    let file = vec![("file", "a.txt", b"some text".to_vec())];
    let (status, body) = s
        .send("POST", DOCS.into(), &s.token, fields, file)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "hookchosenid123");
    let key = format!(
        "{}/hookchosenid123/{}",
        body["collectionId"].as_str().unwrap(),
        body["file"].as_str().unwrap()
    );
    assert_eq!(s.s3.keys(), [key]);
    s.tdb.drop_db().await;
}

/// A batch's uploads count toward its time limit: one held past it fails the batch, which
/// writes nothing.
#[tokio::test]
async fn a_batch_whose_uploads_outlast_its_time_limit_fails() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let limit = json!({ "batch": { "enabled": true, "maxRequests": 10, "timeout": 1 } });
    let (status, body) = s.json("PATCH", "/api/settings", &s.token, limit).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let gate = s.s3.hold();
    let payload = json!({ "requests": [
        { "method": "POST", "url": "/api/collections/docs/records", "body": { "title": "new" } },
    ]});
    let fields = vec![("@jsonPayload", payload.to_string())];
    let files = vec![("requests.0.file", "a.txt", b"some text".to_vec())];
    let batch = s.send("POST", "/api/batch".into(), &s.token, fields, files);
    let (status, body) = tokio::time::timeout(Duration::from_secs(10), batch)
        .await
        .expect("the batch outlasted its time limit")
        .unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("too long"), "{body}");
    gate.add_permits(1000);
    let (status, list) = s.json("GET", DOCS, &s.token, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["totalItems"], 0, "{list}");
    s.tdb.drop_db().await;
}

/// A write whose files can't be stored before it fails as a write does: its after-error hooks
/// are told.
#[tokio::test]
async fn a_write_whose_files_cant_be_stored_tells_the_after_error_hooks() {
    let told = Arc::new(AtomicUsize::new(0));
    let mut ext = slonbase::Extensions::default();
    let counter = told.clone();
    ext.hooks
        .on_record_after_create_error
        .add(&["docs"], move |e, next| {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                next.run(e).await
            }
        });
    let Some(s) = setup(4, ext).await else {
        return;
    };
    s.s3.failing.store(true, Ordering::SeqCst);
    let fields = vec![("title", "t".to_string())];
    let file = vec![("file", "a.txt", b"some text".to_vec())];
    let (status, body) = s
        .send("POST", DOCS.into(), &s.token, fields, file)
        .await
        .unwrap();
    assert!(status.is_server_error(), "{status}: {body}");
    for _ in 0..500 {
        if told.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        told.load(Ordering::SeqCst),
        1,
        "the after-error hooks weren't told"
    );
    s.tdb.drop_db().await;
}

/// A request dropped while its write waits for a connection (a hook gave up on it) removes the
/// files it stored before.
#[tokio::test]
async fn a_write_dropped_before_its_transaction_removes_its_files() {
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_record_create_request
        .add(&["docs"], |e, next| async move {
            match tokio::time::timeout(Duration::from_millis(500), next.run(e)).await {
                Ok(result) => result,
                Err(_) => Err(slonbase::error::ApiError::bad_request("Gave up.")),
            }
        });
    let Some(s) = setup(4, ext).await else {
        return;
    };
    // every connection taken: the write waits for one once its file is stored
    let pool = s.app.core().unwrap().pool.clone();
    let mut held = Vec::new();
    for _ in 0..pool.status().max_size {
        held.push(pool.get().await.unwrap());
    }
    let fields = vec![("title", "t".to_string())];
    let file = vec![("file", "a.txt", b"some text".to_vec())];
    // (nobody signed in: no account to read, which would wait for a connection too)
    let (status, body) = s.send("POST", DOCS.into(), "", fields, file).await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(s.s3.puts(), 1, "the file wasn't stored before the write");
    for _ in 0..500 {
        if s.s3.keys().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(s.s3.keys().is_empty(), "left behind: {:?}", s.s3.keys());
    drop(held);
    s.tdb.drop_db().await;
}

/// A batch's create with a generated id (`id:autogenerate`) writes the id its file was stored
/// for: the file isn't stored again inside the transaction.
#[tokio::test]
async fn a_batch_create_with_a_generated_id_stores_its_file_once() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let payload = json!({ "requests": [
        { "method": "POST", "url": "/api/collections/docs/records",
          "body": { "title": "new", "id:autogenerate": "" } },
    ]});
    let fields = vec![("@jsonPayload", payload.to_string())];
    let files = vec![("requests.0.file", "a.txt", b"some text".to_vec())];
    let (status, body) = s
        .send("POST", "/api/batch".into(), &s.token, fields, files)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let record = &body[0]["body"];
    let path = format!(
        "{}/{}/{}",
        record["collectionId"].as_str().unwrap(),
        record["id"].as_str().unwrap(),
        record["file"].as_str().unwrap()
    );
    assert_eq!(s.s3.keys(), std::slice::from_ref(&path));
    assert_eq!(
        s.s3.puts(),
        1,
        "the file was stored again inside the transaction"
    );
    s.tdb.drop_db().await;
}

/// A file that couldn't be stored before the write isn't transferred again while the write holds
/// its connection: the write fails as it is.
#[tokio::test]
async fn a_failed_upload_is_not_repeated_inside_the_write() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    s.s3.failing.store(true, Ordering::SeqCst);
    let fields = vec![("title", "t".to_string())];
    let file = vec![("file", "a.txt", b"some text".to_vec())];
    let (status, body) = s
        .send("POST", DOCS.into(), &s.token, fields, file)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    // the one transfer and its retry
    assert_eq!(s.s3.puts(), 2);
    s.tdb.drop_db().await;
}

/// A thumbnail that is being made while its file is deleted or replaced doesn't stay.
#[tokio::test]
async fn a_thumbnail_of_a_removed_file_is_not_kept() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    // a small PNG
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    for replace in [false, true] {
        let fields = vec![("title", "t".to_string())];
        let file = vec![("file", "a.png", PNG.to_vec())];
        let (status, record) = s
            .send("POST", DOCS.into(), &s.token, fields, file)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{record}");
        let (id, name) = (
            record["id"].as_str().unwrap().to_string(),
            record["file"].as_str().unwrap().to_string(),
        );
        let gate = s.s3.hold();
        let puts = s.s3.puts();
        let request = tokio::spawn({
            let app = s.app.clone();
            let url = format!("/api/files/docs/{id}/{name}?thumb=100x100");
            async move { raw_request(&app, "GET", &url, &[], vec![]).await.0 }
        });
        assert!(
            s.s3.arrived(puts + 1).await,
            "the thumbnail is being stored"
        );
        let record = format!("{DOCS}/{id}");
        let (status, body) = if replace {
            s.json("PATCH", &record, &s.token, json!({ "file": null }))
                .await
        } else {
            s.json("DELETE", &record, &s.token, Value::Null).await
        };
        assert!(status.is_success(), "{body}");
        gate.add_permits(1);
        request.await.unwrap();
        *s.s3.gate.lock().unwrap() = None;
        assert!(s.s3.keys().is_empty(), "left behind: {:?}", s.s3.keys());
    }
    s.tdb.drop_db().await;
}

/// Files of a failed write that can't be removed then are removed by a later cleanup.
#[tokio::test]
async fn files_of_a_failed_write_are_removed_once_the_storage_allows_it() {
    let Some(s) = setup(4, Default::default()).await else {
        return;
    };
    let index = json!({ "indexes": ["CREATE UNIQUE INDEX one_title ON docs (title)"] });
    let (status, body) = s
        .json("PATCH", "/api/collections/docs", &s.token, index)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let create = || {
        let fields = vec![("title", "t".to_string())];
        let file = vec![("file", "a.txt", b"some text".to_vec())];
        s.send("POST", DOCS.into(), &s.token, fields, file)
    };
    let (status, body) = create().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let kept = s.s3.keys();
    s.s3.refusing_deletes.store(true, Ordering::SeqCst);
    let (status, body) = create().await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(s.s3.keys().len(), 2, "the delete was refused");
    s.s3.refusing_deletes.store(false, Ordering::SeqCst);

    let core = s.app.core().unwrap();
    slonbase::records::files::remove_pending(&core).await;
    // (a recorded removal is left to its write for a minute)
    let client = core.db().get().await.unwrap();
    client
        .execute(
            "UPDATE _slonbase.file_removals SET created = now() - interval '2 minutes'",
            &[],
        )
        .await
        .unwrap();
    slonbase::records::files::remove_pending(&core).await;
    assert_eq!(s.s3.keys(), kept);
    s.tdb.drop_db().await;
}
