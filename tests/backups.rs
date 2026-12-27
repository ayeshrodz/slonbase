//! Backups: create, list, download, upload, delete, restore (also into another
//! installation), automatic backups, and backups in S3 (when `SLONBASE_TEST_S3_ENDPOINT`
//! is set). See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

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

async fn upload_record(app: &Arc<App>, token: &str, title: &str, file: &[u8]) -> Value {
    let (content_type, body) = multipart(&[("title", title)], &[("attachment", "notes.txt", file)]);
    let auth = format!("Bearer {token}");
    let (status, _, bytes) = raw_request(
        app,
        "POST",
        "/api/collections/posts/records",
        &[
            ("content-type", content_type.as_str()),
            ("authorization", auth.as_str()),
        ],
        body,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn backups(app: &Arc<App>, token: &str) -> Vec<Value> {
    let (status, list) = admin(app, token, "GET", "/api/backups", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list.as_array().unwrap().clone()
}

async fn download(app: &Arc<App>, token: &str, key: &str) -> Vec<u8> {
    let (_, file_token) = admin(app, token, "POST", "/api/files/token", None).await;
    let uri = format!(
        "/api/backups/{key}?token={}",
        file_token["token"].as_str().unwrap()
    );
    let (status, headers, body) = raw_request(app, "GET", &uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/zip");
    body
}

async fn upload_backup(
    app: &Arc<App>,
    token: &str,
    name: &str,
    data: &[u8],
) -> (StatusCode, Value) {
    let (content_type, body) = multipart(&[], &[("file", name, data)]);
    let auth = format!("Bearer {token}");
    let (status, _, bytes) = raw_request(
        app,
        "POST",
        "/api/backups/upload",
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

#[tokio::test]
async fn backup_and_restore() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;

    // some data: a collection with files, ordered records, settings
    let (status, _) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts", "listRule": "", "viewRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "meta", "type": "json" },
                { "name": "attachment", "type": "file" },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first = upload_record(&app, &token, "first, with \"quotes\"\tand a tab", b"hello").await;
    let second = upload_record(&app, &token, "second\nline", b"world").await;
    admin(
        &app,
        &token,
        "PATCH",
        &format!(
            "/api/collections/posts/records/{}",
            first["id"].as_str().unwrap()
        ),
        Some(json!({ "meta": { "a": [1, null, "\\\\x"] } })),
    )
    .await;
    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Before" } })),
    )
    .await;

    // superusers only
    let (status, _) = request(&app, "GET", "/api/backups", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "Bad Name.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "before.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "before.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, _) = admin(&app, &token, "POST", "/api/backups", Some(json!({}))).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let list = backups(&app, &token).await;
    assert_eq!(list.len(), 2);
    let named = list.iter().find(|b| b["key"] == "before.zip").unwrap();
    assert!(named["size"].as_u64().unwrap() > 100);
    assert!(named["modified"].as_str().unwrap().ends_with('Z'));
    assert!(
        list.iter()
            .any(|b| b["key"].as_str().unwrap().starts_with("slonbase_backup_"))
    );
    assert!(dir.path().join("backups/before.zip").exists());

    // changes after the backup
    admin(
        &app,
        &token,
        "DELETE",
        &format!(
            "/api/collections/posts/records/{}",
            second["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    upload_record(&app, &token, "third", b"!").await;
    admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "extra" })),
    )
    .await;
    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "After" } })),
    )
    .await;

    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups/before.zip/restore",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    // the same installation: the token still works
    let (_, posts) = admin(
        &app,
        &token,
        "GET",
        "/api/collections/posts/records?sort=@rowid",
        None,
    )
    .await;
    let titles: Vec<&str> = posts["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        vec!["first, with \"quotes\"\tand a tab", "second\nline"],
        "in the original order"
    );
    assert_eq!(
        posts["items"][0]["meta"],
        json!({ "a": [1, null, "\\\\x"] })
    );
    let (status, _) = admin(&app, &token, "GET", "/api/collections/extra", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, settings) = admin(&app, &token, "GET", "/api/settings", None).await;
    assert_eq!(settings["meta"]["appName"], "Before");
    let file_uri = format!(
        "/api/files/posts/{}/{}",
        second["id"].as_str().unwrap(),
        second["attachment"].as_str().unwrap()
    );
    let (status, _, body) = raw_request(&app, "GET", &file_uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"world");
    // new records continue the order
    upload_record(&app, &token, "after restore", b"x").await;
    let (_, posts) = admin(
        &app,
        &token,
        "GET",
        "/api/collections/posts/records?sort=-@rowid",
        None,
    )
    .await;
    assert_eq!(posts["items"][0]["title"], "after restore");

    // download needs a superuser file token
    let (status, _, _) = raw_request(&app, "GET", "/api/backups/before.zip", &[], vec![]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let archive = download(&app, &token, "before.zip").await;
    assert!(archive.starts_with(b"PK"));

    // upload: only backups
    let (status, _) = upload_backup(&app, &token, "copy.zip", &archive).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, res) = upload_backup(&app, &token, "copy.zip", &archive).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, res) = upload_backup(&app, &token, "junk.zip", b"not a zip").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["message"], "The file isn't a slonbase backup.");
    let (status, _) = upload_backup(&app, &token, "Bad.zip", &archive).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(backups(&app, &token).await.len(), 3);

    let (status, _) = admin(&app, &token, "DELETE", "/api/backups/copy.zip", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = admin(&app, &token, "DELETE", "/api/backups/copy.zip", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = admin(
        &app,
        &token,
        "POST",
        "/api/backups/missing.zip/restore",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // into another installation: its data and auth secret are replaced
    let Some(other_db) = TestDb::create().await else {
        return;
    };
    let (other, other_token, _other_dir) = ready_app(&other_db).await;
    let (status, res) = upload_backup(&other, &other_token, "imported.zip", &archive).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = admin(
        &other,
        &other_token,
        "POST",
        "/api/backups/imported.zip/restore",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, _) = admin(&other, &other_token, "GET", "/api/collections", None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "tokens of the replaced installation stop working"
    );
    let (status, login) = request(
        &other,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let restored_token = login["token"].as_str().unwrap();
    let (_, posts) = admin(
        &other,
        restored_token,
        "GET",
        "/api/collections/posts/records",
        None,
    )
    .await;
    assert_eq!(posts["totalItems"], 2);
    let (status, _, body) = raw_request(&other, "GET", &file_uri, &[], vec![]).await;
    assert_eq!(status, StatusCode::OK, "files were restored");
    assert_eq!(body, b"world");

    drop((app, other));
    tdb.drop_db().await;
    other_db.drop_db().await;
}

/// What a restore does with changes made to collection tables in SQL, as the docs say: tables
/// are rebuilt from the collections, so the changes are gone while declared indexes come back,
/// and an object of your own that depends on a table stops the restore before anything changes.
#[tokio::test]
async fn a_restore_rebuilds_tables_without_changes_made_in_sql() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let posts = json!({
        "name": "posts",
        "fields": [{ "name": "title", "type": "text" }],
        "indexes": ["CREATE INDEX idx_posts_title ON posts (title)"],
    });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(posts)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let db = tdb.pool().get().await.unwrap();
    db.batch_execute(
        "CREATE INDEX posts_title_lower ON slonbase.posts (lower(title));
         ALTER TABLE slonbase.posts ADD CONSTRAINT titled CHECK (title <> 'x');
         ALTER TABLE slonbase.posts ADD COLUMN extra text;
         CREATE FUNCTION public.noop() RETURNS trigger LANGUAGE plpgsql
           AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER posts_noop BEFORE INSERT ON slonbase.posts
           FOR EACH ROW EXECUTE FUNCTION public.noop();
         CREATE VIEW public.titles AS SELECT title FROM slonbase.posts;",
    )
    .await
    .unwrap();
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "raw.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let restore = "/api/backups/raw.zip/restore";
    // the index, constraint, column and trigger added in SQL
    let added = async || -> i64 {
        db.query_one(
            "SELECT (SELECT count(*) FROM pg_indexes WHERE indexname = 'posts_title_lower')
                  + (SELECT count(*) FROM pg_constraint WHERE conname = 'titled')
                  + (SELECT count(*) FROM information_schema.columns
                       WHERE table_schema = 'slonbase' AND table_name = 'posts'
                         AND column_name = 'extra')
                  + (SELECT count(*) FROM pg_trigger WHERE tgname = 'posts_noop')",
            &[],
        )
        .await
        .unwrap()
        .get(0)
    };
    let declared = async || -> i64 {
        db.query_one(
            "SELECT count(*) FROM pg_indexes WHERE indexname = 'idx_posts_title'",
            &[],
        )
        .await
        .unwrap()
        .get(0)
    };

    let (status, res) = admin(&app, &token, "POST", restore, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("view titles"), "names the view: {message}");
    assert_eq!(added().await, 4, "nothing changed");
    let view: i64 = db
        .query_one(
            "SELECT count(*) FROM pg_views WHERE viewname = 'titles'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(view, 1, "the view is still there");

    db.batch_execute("DROP VIEW public.titles").await.unwrap();
    let (status, res) = admin(&app, &token, "POST", restore, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        added().await,
        0,
        "not part of the collection, so not rebuilt"
    );
    assert_eq!(declared().await, 1, "declared indexes are rebuilt");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restore_makes_views_after_the_views_they_read() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let view = |name: &str, materialized: bool, query: &str| {
        json!({
            "name": name, "type": "view", "listRule": "",
            "materialized": materialized, "viewQuery": query,
        })
    };
    for body in [
        json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] }),
        // `early` is made first, and then changed to read `late`, made after it
        view("early", false, "SELECT id, title FROM posts"),
        view("late", true, "SELECT id, title FROM posts"),
        // made last, and reads the first view: dropped before it
        view("last", true, "SELECT id, title FROM early"),
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let body = json!({ "viewQuery": "SELECT id, title FROM late" });
    let (status, res) = admin(&app, &token, "PATCH", "/api/collections/early", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "title": "kept" });
    let uri = "/api/collections/posts/records";
    let (status, res) = admin(&app, &token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let body = json!({ "name": "views.zip" });
    let (status, res) = admin(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let uri = "/api/backups/views.zip/restore";
    let (status, res) = admin(&app, &token, "POST", uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    for name in ["early", "late", "last"] {
        let uri = format!("/api/collections/{name}/records");
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{name}: {res}");
        assert_eq!(res["items"][0]["title"], "kept", "{name}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restored_view_reads_the_collection_not_a_relation_of_that_name_in_public() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let view = |name: &str, query: &str| json!({ "name": name, "type": "view", "listRule": "", "viewQuery": query });
    for body in [
        json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] }),
        // `early` is made first, and then changed to read `late`, made after it
        view("early", "SELECT id, title FROM posts"),
        view("late", "SELECT id, title FROM posts"),
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let body = json!({ "viewQuery": "SELECT id, title FROM late" });
    let (status, res) = admin(&app, &token, "PATCH", "/api/collections/early", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "title": "kept" });
    let uri = "/api/collections/posts/records";
    let (status, res) = admin(&app, &token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "name": "public.zip" });
    let (status, res) = admin(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    // a table of the same name as the view `early` reads, where the search path also looks
    let db = tdb.pool().get().await.unwrap();
    db.batch_execute(
        "CREATE TABLE public.late (id text, title text);
         INSERT INTO public.late VALUES ('x', 'from public')",
    )
    .await
    .unwrap();
    let uri = "/api/backups/public.zip/restore";
    let (status, res) = admin(&app, &token, "POST", uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    for name in ["early", "late"] {
        let uri = format!("/api/collections/{name}/records");
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{name}: {res}");
        assert_eq!(res["items"][0]["title"], "kept", "{name}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restored_view_in_a_false_cycle_still_reads_the_collection_not_public() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let view = |name: &str, query: &str| json!({ "name": name, "type": "view", "listRule": "", "viewQuery": query });
    for body in [
        json!({ "name": "posts", "fields": [
            { "name": "title", "type": "text" }, { "name": "early", "type": "text" },
        ] }),
        // `early` is made first, and then changed to read `late`, made after it
        view("early", "SELECT id, title FROM posts"),
        view("late", "SELECT id, title FROM posts"),
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let body = json!({ "viewQuery": "SELECT id, title FROM late" });
    let (status, res) = admin(&app, &token, "PATCH", "/api/collections/early", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // a column of `posts` named like `early` makes the texts read each other
    let body = json!({ "viewQuery": "SELECT id, title, early FROM posts" });
    let (status, res) = admin(&app, &token, "PATCH", "/api/collections/late", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "title": "kept" });
    let uri = "/api/collections/posts/records";
    let (status, res) = admin(&app, &token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "name": "cycle.zip" });
    let (status, res) = admin(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    // a table of the same name as the view `early` reads, where the search path also looks
    let db = tdb.pool().get().await.unwrap();
    db.batch_execute(
        "CREATE TABLE public.late (id text, title text);
         INSERT INTO public.late VALUES ('x', 'from public')",
    )
    .await
    .unwrap();
    let uri = "/api/backups/cycle.zip/restore";
    let (status, res) = admin(&app, &token, "POST", uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    for name in ["early", "late"] {
        let uri = format!("/api/collections/{name}/records");
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{name}: {res}");
        assert_eq!(res["items"][0]["title"], "kept", "{name}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_backup_with_a_view_that_cant_be_made_changes_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let view = |name: &str, query: &str| json!({ "name": name, "type": "view", "listRule": "", "viewQuery": query });
    for body in [
        json!({ "name": "posts", "listRule": "", "fields": [{ "name": "title", "type": "text" }] }),
        view("early", "SELECT id, title FROM posts"),
        view("late", "SELECT id, title FROM posts"),
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let body = json!({ "viewQuery": "SELECT id, title FROM late" });
    let (status, res) = admin(&app, &token, "PATCH", "/api/collections/early", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "name": "base.zip" });
    let (status, res) = admin(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    // `late`, which `early` reads, reads a table that isn't there
    let archive = download(&app, &token, "base.zip").await;
    let broken = rewrite_archive(&archive, |name, data| {
        if !name.starts_with("db/_slonbase") || !name.contains("collections") {
            return data;
        }
        let text = String::from_utf8(data).unwrap();
        assert!(text.contains("SELECT id, title FROM posts"), "{text}");
        text.replace(
            "SELECT id, title FROM posts",
            "SELECT id, title FROM missing",
        )
        .into_bytes()
    });
    let (status, res) = upload_backup(&app, &token, "broken.zip", &broken).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    // what is there now: a record, and a collection the backup doesn't have
    let body = json!({ "title": "kept" });
    let uri = "/api/collections/posts/records";
    let (status, res) = admin(&app, &token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "name": "added" });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let uri = "/api/backups/broken.zip/restore";
    let (status, res) = admin(&app, &token, "POST", uri, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    // (the view that can't be made, not the one that waited for it)
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("late view"), "{message}");
    assert!(message.contains("missing"), "{message}");

    let (status, res) = admin(&app, &token, "GET", "/api/collections/added", None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for name in ["posts", "early", "late"] {
        let uri = format!("/api/collections/{name}/records");
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{name}: {res}");
        assert_eq!(res["items"][0]["title"], "kept", "{name}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restore_names_what_outside_slonbase_reads_a_view() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let view = |name: &str, query: &str| json!({ "name": name, "type": "view", "listRule": "", "viewQuery": query });
    for body in [
        json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] }),
        view("titles", "SELECT id, title FROM posts"),
        view("shown", "SELECT id, title FROM titles"),
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let body = json!({ "name": "b.zip" });
    let (status, res) = admin(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let db = tdb.pool().get().await.unwrap();
    db.batch_execute("CREATE VIEW public.report AS SELECT title FROM slonbase.shown")
        .await
        .unwrap();

    // `titles` waits for `shown`, which the view outside slonbase holds
    let uri = "/api/backups/b.zip/restore";
    let (status, res) = admin(&app, &token, "POST", uri, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("view report"), "names the view: {message}");
    // (and not the view of the collection that only waited)
    assert!(!message.contains("titles"), "{message}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn automatic_backups() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "backups": { "cron": "nope" } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (_, crons) = admin(&app, &token, "GET", "/api/crons", None).await;
    assert_eq!(crons, json!([]));

    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "backups": { "cron": "0 3 * * *", "cronMaxKeep": 2 } })),
    )
    .await;
    let (_, crons) = admin(&app, &token, "GET", "/api/crons", None).await;
    // the rest (next run, last run, description) in tests/operations.rs
    let crons: Vec<Value> = crons
        .as_array()
        .unwrap()
        .iter()
        .map(|j| json!({ "id": j["id"], "expression": j["expression"] }))
        .collect();
    assert_eq!(
        crons,
        vec![json!({ "id": "__pbAutoBackup__", "expression": "0 3 * * *" })]
    );
    for _ in 0..3 {
        let (status, res) = admin(&app, &token, "POST", "/api/crons/__pbAutoBackup__", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
        // names carry the time to the second
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    let list = backups(&app, &token).await;
    assert_eq!(
        list.len(),
        2,
        "only cronMaxKeep automatic backups are kept: {list:?}"
    );
    assert!(
        list.iter()
            .all(|b| b["key"].as_str().unwrap().starts_with("auto_backup_"))
    );
    let (status, _) = admin(&app, &token, "POST", "/api/crons/unknown", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    drop(app);
    tdb.drop_db().await;
}

/// Lowering the number of automatic backups to keep removes the extra ones at once (it used to
/// wait for the next automatic run, which can be a day away), and manual backups are never
/// counted or deleted.
#[tokio::test]
async fn lowering_the_number_to_keep_removes_the_extra_automatic_backups() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "backups": { "cron": "0 3 * * *", "cronMaxKeep": 4 } })),
    )
    .await;
    for _ in 0..4 {
        let (status, res) = admin(&app, &token, "POST", "/api/crons/__pbAutoBackup__", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "mine.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        backups(&app, &token).await.len(),
        5,
        "4 automatic and 1 manual"
    );

    // lower it: the newest two automatic backups stay, and so does the manual one
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "backups": { "cronMaxKeep": 2 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let mut list = Vec::new();
    for _ in 0..100 {
        list = backups(&app, &token).await;
        if list.len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let auto = list.iter().filter(|b| b["auto"] == true).count();
    assert_eq!((list.len(), auto), (3, 2), "{list:?}");
    assert!(list.iter().any(|b| b["key"] == "mine.zip"), "{list:?}");

    // a change that doesn't touch the number leaves the backups alone
    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Shop" } })),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(backups(&app, &token).await.len(), 3);

    drop(app);
    tdb.drop_db().await;
}

/// The schedule is read on the clocks of `schedule.timezone` (UTC by default, as in PocketBase):
/// `0 3 * * *` set on a machine in Auckland used to run at 16:00 there.
#[tokio::test]
async fn automatic_backups_follow_the_time_zone() {
    use chrono::{Timelike, Utc};
    use chrono_tz::Tz;

    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();

    // UTC by default, so nothing moves for an installation that has set nothing
    let (_, res) = admin(&app, &token, "GET", "/api/settings", None).await;
    assert_eq!(res["schedule"]["timezone"], "UTC", "{res}");
    // names that aren't a time zone are refused, and so is a very long one
    for bad in [
        "Mars/Olympus",
        " Pacific/Auckland",
        "Pacific/Auckland ",
        "UTC\0",
        "system",
        "auckland",
        "NZST",
        "../etc/passwd",
        &"x".repeat(100),
    ] {
        let (status, res) = admin(
            &app,
            &token,
            "PATCH",
            "/api/settings",
            Some(json!({ "schedule": { "timezone": bad } })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {res}");
        assert!(
            res["data"]["schedule"]["timezone"].is_object(),
            "{bad}: {res}"
        );
    }
    let (_, res) = admin(&app, &token, "GET", "/api/settings", None).await;
    assert_eq!(
        res["schedule"]["timezone"], "UTC",
        "a refused name changes nothing"
    );

    let in_auckland = |t: chrono::DateTime<Utc>| {
        let local = t.with_timezone(&Tz::Pacific__Auckland);
        format!("{} {} * * *", local.minute(), local.hour())
    };
    let set = |patch: Value| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let (status, res) = admin(&app, &token, "PATCH", "/api/settings", Some(patch)).await;
            assert_eq!(status, StatusCode::OK, "{res}");
        }
    };

    // a schedule for this minute on New Zealand's clocks, read as UTC (13 or 12 hours away), is
    // not due
    set(json!({ "backups": { "cron": in_auckland(Utc::now()), "cronMaxKeep": 5 } })).await;
    slonbase::backups::run_scheduled(&core).await;
    assert!(
        backups(&app, &token).await.is_empty(),
        "an Auckland time is not due on UTC's clocks"
    );

    // read in Auckland, it is: the minute can turn between the expression and the check, so
    // the expression is made again
    set(json!({ "schedule": { "timezone": "Pacific/Auckland" } })).await;
    let mut ran = false;
    for _ in 0..3 {
        set(json!({ "backups": { "cron": in_auckland(Utc::now()) } })).await;
        slonbase::backups::run_scheduled(&core).await;
        // the backup runs in the background
        for _ in 0..100 {
            if !backups(&app, &token).await.is_empty() {
                ran = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if ran {
            break;
        }
    }
    assert!(ran, "the same schedule runs when it is read in Auckland");

    // the next run shown is that clock time, in UTC like every date
    set(json!({ "backups": { "cron": "0 3 * * *" } })).await;
    let (_, crons) = admin(&app, &token, "GET", "/api/crons", None).await;
    let job = &crons[0];
    assert_eq!(job["timezone"], "Pacific/Auckland", "{job}");
    let next =
        chrono::DateTime::parse_from_rfc3339(&job["next"].as_str().unwrap().replace(' ', "T"))
            .unwrap()
            .with_timezone(&Tz::Pacific__Auckland);
    assert_eq!((next.hour(), next.minute()), (3, 0), "{job}");

    drop((app, core));
    tdb.drop_db().await;
}

#[tokio::test]
async fn backups_in_s3() {
    let Ok(endpoint) = std::env::var("SLONBASE_TEST_S3_ENDPOINT") else {
        return;
    };
    // the test server runs on this machine, which is a private address
    slonbase::s3::allow_private_hosts(&["127.0.0.1".into(), "localhost".into()]);
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let bucket = format!("slonbase-backups-{}", slonbase::ids::random_id(8));
    let config = slonbase::s3::Config {
        endpoint: endpoint.clone(),
        bucket: bucket.clone(),
        region: "us-east-1".into(),
        access_key: std::env::var("SLONBASE_TEST_S3_ACCESS_KEY").unwrap_or_default(),
        secret: std::env::var("SLONBASE_TEST_S3_SECRET").unwrap_or_default(),
        force_path_style: true,
    };
    let client = slonbase::s3::Client::new(config.clone()).unwrap();
    client.create_bucket().await.unwrap();
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "backups": { "s3": {
        "enabled": true, "bucket": bucket, "region": "us-east-1", "endpoint": endpoint,
        "accessKey": config.access_key, "secret": config.secret, "forcePathStyle": true,
    } } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/test/s3",
        Some(json!({ "filesystem": "backups" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "notes", "fields": [{ "name": "text", "type": "text" }] })),
    )
    .await;
    admin(
        &app,
        &token,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "text": "kept" })),
    )
    .await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "in-s3.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(client.list("").await.unwrap(), vec!["in-s3.zip"]);
    assert!(!dir.path().join("backups/in-s3.zip").exists());
    let list = backups(&app, &token).await;
    assert_eq!(list[0]["key"], "in-s3.zip");
    assert!(list[0]["size"].as_u64().unwrap() > 100);

    admin(
        &app,
        &token,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "text": "lost" })),
    )
    .await;
    let (status, res) = admin(&app, &token, "POST", "/api/backups/in-s3.zip/restore", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, notes) = admin(&app, &token, "GET", "/api/collections/notes/records", None).await;
    assert_eq!(notes["totalItems"], 1);
    let archive = download(&app, &token, "in-s3.zip").await;
    assert!(archive.starts_with(b"PK"));

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test]
async fn encrypted_backups() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let key = "a long test passphrase";
    let (app, token, dir) = ready_app_configured(&tdb, Default::default(), |o| {
        o.backups_encryption_key = Some(key.into())
    })
    .await;
    let (status, _) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "notes", "fields": [{ "name": "text", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, note) = admin(
        &app,
        &token,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "text": "a secret note" })),
    )
    .await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "sealed.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    // stored, and downloaded, encrypted
    let stored = std::fs::read(dir.path().join("backups/sealed.zip")).unwrap();
    assert!(stored.starts_with(slonbase::backup_crypt::MAGIC));
    let archive = download(&app, &token, "sealed.zip").await;
    assert_eq!(archive, stored);

    // restored with the key
    admin(
        &app,
        &token,
        "DELETE",
        &format!(
            "/api/collections/notes/records/{}",
            note["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups/sealed.zip/restore",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, list) = admin(&app, &token, "GET", "/api/collections/notes/records", None).await;
    assert_eq!(list["items"][0]["text"], "a secret note");

    // another installation needs the same key
    let Some(other_db) = TestDb::create().await else {
        return;
    };
    let (other, other_token, _other_dir) = ready_app(&other_db).await;
    let (status, res) = upload_backup(&other, &other_token, "sealed.zip", &archive).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        res["message"].as_str().unwrap().contains("encrypted"),
        "{res}"
    );
    let Some(third_db) = TestDb::create().await else {
        return;
    };
    let (third, third_token, _third_dir) =
        ready_app_configured(&third_db, Default::default(), |o| {
            o.backups_encryption_key = Some("a different passphrase".into())
        })
        .await;
    let (status, res) = upload_backup(&third, &third_token, "sealed.zip", &archive).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        res["message"]
            .as_str()
            .unwrap()
            .contains("couldn't be decrypted"),
        "{res}"
    );

    // a plain backup uploaded where there's a key is stored encrypted
    let (status, _) = admin(
        &other,
        &other_token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "plain.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let plain = download(&other, &other_token, "plain.zip").await;
    assert!(plain.starts_with(b"PK"));
    let (status, res) = upload_backup(&app, &token, "plain.zip", &plain).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let stored = std::fs::read(dir.path().join("backups/plain.zip")).unwrap();
    assert!(stored.starts_with(slonbase::backup_crypt::MAGIC));

    // a short key is refused at startup
    let (_config, path) = temp_config();
    let overrides = slonbase::config::Overrides {
        backups_encryption_key: Some("short".into()),
        ..Default::default()
    };
    assert!(slonbase::config::load(&path, overrides).is_err());

    drop((app, other, third));
    tdb.drop_db().await;
    other_db.drop_db().await;
    third_db.drop_db().await;
}

/// Backups encrypted for an offline key: the server can't open them, the identity file can.
#[tokio::test]
async fn backups_for_an_offline_key() {
    use slonbase::backup_crypt::Identity;
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let identity = Identity::generate().unwrap();
    let recipient = identity.recipient().to_string();
    let identity_file = identity.to_file().unwrap().to_string();
    let (app, token, dir) = ready_app_configured(&tdb, Default::default(), |o| {
        o.backups_recipient = Some(recipient.clone());
        // still opens the older passphrase backups, but doesn't seal new ones
        o.backups_encryption_key = Some("a long test passphrase".into());
    })
    .await;
    admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "notes", "fields": [{ "name": "text", "type": "text" }] })),
    )
    .await;
    let (_, note) = admin(
        &app,
        &token,
        "POST",
        "/api/collections/notes/records",
        Some(json!({ "text": "a secret note" })),
    )
    .await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "offline.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let stored = std::fs::read(dir.path().join("backups/offline.zip")).unwrap();
    assert_eq!(
        slonbase::backup_crypt::kind(&stored),
        Some(slonbase::backup_crypt::Kind::Recipient)
    );
    let (_, list) = admin(&app, &token, "GET", "/api/backups", None).await;
    assert_eq!(list[0]["encryption"], "recipient", "{list}");
    assert_eq!(list[0]["encrypted"], true);

    admin(
        &app,
        &token,
        "DELETE",
        &format!(
            "/api/collections/notes/records/{}",
            note["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    // not without the identity
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups/offline.zip/restore",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["message"].as_str().unwrap().contains("offline key"),
        "{res}"
    );
    // nor with another one, or a damaged one
    let other = Identity::generate().unwrap().to_file().unwrap().to_string();
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups/offline.zip/restore",
        Some(json!({ "identity": other })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["message"]
            .as_str()
            .unwrap()
            .contains("another offline key"),
        "{res}"
    );
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups/offline.zip/restore",
        Some(json!({ "identity": "SLONBASE-IDENTITY-1-AAAA" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["data"]["identity"].is_object(), "{res}");
    let (_, list) = admin(&app, &token, "GET", "/api/collections/notes/records", None).await;
    assert_eq!(list["totalItems"], 0);
    // with it
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups/offline.zip/restore",
        Some(json!({ "identity": identity_file })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, list) = admin(&app, &token, "GET", "/api/collections/notes/records", None).await;
    assert_eq!(list["items"][0]["text"], "a secret note");

    // uploaded elsewhere, it's kept as it is (it can't be opened there)
    let Some(other_db) = TestDb::create().await else {
        return;
    };
    let (other, other_token, other_dir) = ready_app(&other_db).await;
    let (status, res) = upload_backup(&other, &other_token, "offline.zip", &stored).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        std::fs::read(other_dir.path().join("backups/offline.zip")).unwrap(),
        stored
    );
    drop((app, other));
    tdb.drop_db().await;
    other_db.drop_db().await;
}

/// `security.require_backup_encryption` (on with the hardened profile) refuses plain backups.
#[tokio::test]
async fn required_backup_encryption() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app_configured(&tdb, Default::default(), |o| {
        o.require_backup_encryption = Some(true)
    })
    .await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "plain.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["message"]
            .as_str()
            .unwrap()
            .contains("must be encrypted"),
        "{res}"
    );
    assert!(!dir.path().join("backups/plain.zip").exists());
    let (status, res) = upload_backup(&app, &token, "up.zip", b"PK\x03\x04").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["message"]
            .as_str()
            .unwrap()
            .contains("must be encrypted"),
        "{res}"
    );
    // stubs that only start like an encrypted backup are refused as bad requests
    let mut newer = b"SLONBENC\x09\x01".to_vec();
    newer.resize(2000, 1);
    for (name, stub) in [
        ("stub.zip", b"SLONBENC\x02\x02".to_vec()),
        ("magic.zip", b"SLONBENC".to_vec()),
        ("newer.zip", newer),
    ] {
        let (status, res) = upload_backup(&app, &token, name, &stub).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {res}");
        assert!(!dir.path().join("backups").join(name).exists(), "{name}");
    }
    drop(app);
    tdb.drop_db().await;
}

/// Rewrites the entries of a backup archive (a zip) through `edit(name, data)`.
fn rewrite_archive(archive: &[u8], edit: impl Fn(&str, Vec<u8>) -> Vec<u8>) -> Vec<u8> {
    use std::io::{Cursor, Read, Write};
    let mut input = zip::ZipArchive::new(Cursor::new(archive)).unwrap();
    let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for i in 0..input.len() {
        let mut entry = input.by_index(i).unwrap();
        let name = entry.name().unwrap().to_string();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        out.start_file(&name, zip::write::SimpleFileOptions::default())
            .unwrap();
        out.write_all(&edit(&name, data)).unwrap();
    }
    out.finish().unwrap().into_inner()
}

#[tokio::test]
async fn a_crafted_backup_is_refused_before_anything_is_replaced() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    for body in [
        json!({ "name": "posts", "listRule": "", "fields": [{ "name": "title", "type": "text" }] }),
        json!({ "name": "titles", "type": "view", "listRule": "", "viewQuery": "SELECT id, title FROM posts" }),
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let (status, _) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "base.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let archive = download(&app, &token, "base.zip").await;

    let crafted = [
        // a table whose file leaves the archive: a path above it, or an absolute one
        ("../../etc/passwd", "etc"),
        ("/etc/passwd", "etc"),
        ("db/../../x", "etc"),
        ("storage/x", "etc"),
    ]
    .map(|(file, _)| {
        rewrite_archive(&archive, |name, data| {
            if name != "slonbase-backup.json" {
                return data;
            }
            let mut manifest: Value = serde_json::from_slice(&data).unwrap();
            manifest["tables"][0]["file"] = json!(file);
            serde_json::to_vec(&manifest).unwrap()
        })
    });
    // a view query with a second statement
    let stacked = rewrite_archive(&archive, |name, data| {
        if !name.starts_with("db/_slonbase") || !name.contains("collections") {
            return data;
        }
        let text = String::from_utf8(data).unwrap();
        assert!(text.contains("SELECT id, title FROM posts"), "{text}");
        text.replace(
            "SELECT id, title FROM posts",
            "SELECT id, title FROM posts; CREATE TABLE public.pwned (x int)",
        )
        .into_bytes()
    });

    let mut n = 0;
    for bad in crafted.iter().chain([&stacked]) {
        n += 1;
        let key = format!("bad{n}.zip");
        let (status, res) = upload_backup(&app, &token, &key, bad).await;
        if status == StatusCode::BAD_REQUEST {
            // refused as it comes in
            continue;
        }
        assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
        let (status, res) = admin(
            &app,
            &token,
            "POST",
            &format!("/api/backups/{key}/restore"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{key}: {res}");
    }

    // nothing was run or replaced: the installation still works and no table was made
    let (status, res) = admin(&app, &token, "GET", "/api/collections", None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (client, conn) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let row = client
        .query_one("SELECT to_regclass('public.pwned')::text", &[])
        .await
        .unwrap();
    assert!(row.get::<_, Option<String>>(0).is_none());

    drop(app);
    tdb.drop_db().await;
}

/// What a killed backup, restore or upload leaves behind, as folders with a file in them.
fn leave_behind(dir: &std::path::Path, names: &[&str]) -> Vec<std::path::PathBuf> {
    let leave = |name: &&str| {
        let folder = dir.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("data"), b"x").unwrap();
        folder
    };
    names.iter().map(leave).collect()
}

/// Dates a folder and its file a week back.
fn age(folder: &std::path::Path) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 24 * 60 * 60);
    for path in [folder.join("data"), folder.to_path_buf()] {
        let file = std::fs::File::open(path).unwrap();
        file.set_modified(then).unwrap();
    }
}

#[tokio::test]
async fn leftover_scratch_folders_are_removed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let backups = dir.path().join("backups");
    let crashed = |n: u32| {
        let mut left = leave_behind(&backups, &[&format!(".tmp-crashed{n}")]);
        left.extend(leave_behind(
            dir.path(),
            &[&format!(".storage-restoring-{n}")],
        ));
        left
    };

    // the next backup removes them
    let left = crashed(1);
    // the temporary file of a copy that was cut short, and one that may still be written
    let copies = [".tmp-cutcopy", ".tmp-newcopy"].map(|name| backups.join(name));
    for copy in &copies {
        std::fs::write(copy, b"x").unwrap();
    }
    let week = std::time::Duration::from_secs(7 * 24 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&copies[0])
        .unwrap()
        .set_modified(std::time::SystemTime::now() - week)
        .unwrap();
    let kept = leave_behind(dir.path(), &[".storage-before-restore-1"]);
    let uploads = leave_behind(&backups, &[".upload-running", ".upload-crashed"]);
    age(&uploads[1]);
    let auth = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/backups",
        &[("authorization", auth.as_str())],
        Some(json!({ "name": "after.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    for folder in left.iter().chain([&uploads[1]]) {
        assert!(!folder.exists(), "{}", folder.display());
    }
    assert!(!copies[0].exists());
    assert!(copies[1].exists());
    // an upload that may still be running, and the only copy of files a swap may have left
    assert!(uploads[0].exists());
    assert!(kept[0].exists());

    // and so does the next start
    let left = crashed(2);
    let restarted = new_app(&dir.path().join("config.toml"), Some(tdb.url.clone()));
    restarted.bootstrap().await.unwrap();
    for _ in 0..200 {
        if left.iter().all(|folder| !folder.exists()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    for folder in &left {
        assert!(!folder.exists(), "{}", folder.display());
    }
    tdb.drop_db().await;
}

/// Files of the backup at `storage/kept.txt`, files made after it at `storage/after.txt`.
async fn restore_cut_before_the_swap() -> Option<(
    TestDb,
    std::path::PathBuf,
    tempfile::TempDir,
    Arc<App>,
    String,
)> {
    let tdb = TestDb::create().await?;
    let (app, token, dir) = ready_app(&tdb).await;
    let storage = dir.path().join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::write(storage.join("kept.txt"), "in the backup").unwrap();
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "cut.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    std::fs::remove_file(storage.join("kept.txt")).unwrap();
    std::fs::write(storage.join("after.txt"), "made after the backup").unwrap();

    // the process ends after the database is restored and before the files are swapped in
    app.core().unwrap().stop_restores_before_swap(true);
    let (status, _) = admin(&app, &token, "POST", "/api/backups/cut.zip/restore", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        storage.join("after.txt").exists(),
        "the files weren't swapped"
    );
    assert!(!storage.join("kept.txt").exists());
    Some((tdb, storage, dir, app, token))
}

#[tokio::test]
async fn a_restore_cut_before_the_files_are_swapped_in_finishes_at_the_next_start() {
    let Some((tdb, storage, dir, app, _)) = restore_cut_before_the_swap().await else {
        return;
    };
    drop(app);

    let restarted = new_app(&dir.path().join("config.toml"), Some(tdb.url.clone()));
    restarted.bootstrap().await.unwrap();
    for _ in 0..200 {
        if storage.join("kept.txt").exists()
            && !dir.path().join(".storage-restore-pending").exists()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        std::fs::read_to_string(storage.join("kept.txt")).unwrap(),
        "in the backup"
    );
    assert!(!storage.join("after.txt").exists());
    // nothing is left of it beside the storage directory
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with(".storage"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(pending_rows(&tdb).await, 0, "the restore's mark is cleared");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restore_cut_before_the_swap_is_finished_before_the_next_backup_cleans_up() {
    let Some((tdb, storage, _dir, app, token)) = restore_cut_before_the_swap().await else {
        return;
    };
    // (the same instance goes on, not restarted: a backup tidies up first, and must not take
    // the staged files for leftovers)
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "next.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        std::fs::read_to_string(storage.join("kept.txt")).unwrap(),
        "in the backup"
    );
    assert!(!storage.join("after.txt").exists());
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restore_that_did_not_commit_leaves_the_files_and_its_marker_goes() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir) = ready_app(&tdb).await;
    let storage = dir.path().join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::write(storage.join("now.txt"), "current").unwrap();
    // the files of a restore that was cut before its database part committed
    let staged = dir.path().join(".storage-restoring-cut");
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::write(staged.join("never.txt"), "never restored").unwrap();
    std::fs::write(
        dir.path().join(".storage-restore-pending"),
        r#"{"id":"not-in-the-database","staged":".storage-restoring-cut"}"#,
    )
    .unwrap();
    drop(app);

    let restarted = new_app(&dir.path().join("config.toml"), Some(tdb.url.clone()));
    restarted.bootstrap().await.unwrap();
    for _ in 0..200 {
        if !staged.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!staged.exists());
    assert!(!dir.path().join(".storage-restore-pending").exists());
    assert_eq!(
        std::fs::read_to_string(storage.join("now.txt")).unwrap(),
        "current"
    );
    assert!(!storage.join("never.txt").exists());
    tdb.drop_db().await;
}

/// How many restores the database still counts as waiting for their files.
async fn pending_rows(tdb: &TestDb) -> i64 {
    let client = tdb.pool().get().await.unwrap();
    client
        .query_one(
            "SELECT count(*) FROM _slonbase.params WHERE key = 'restore_files_pending'",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

fn staged_of(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".storage-restoring-")
        })
        .collect()
}

async fn start_again(tdb: &TestDb, dir: &std::path::Path) -> Arc<App> {
    let restarted = new_app(&dir.join("config.toml"), Some(tdb.url.clone()));
    restarted.bootstrap().await.unwrap();
    restarted
}

/// Makes a directory read-only for the test, and writable again when dropped.
struct ReadOnly(std::path::PathBuf);

impl ReadOnly {
    fn new(path: &std::path::Path) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o555)).unwrap();
        Self(path.to_path_buf())
    }
}

impl Drop for ReadOnly {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[tokio::test]
async fn files_that_cannot_be_swapped_in_yet_are_kept_until_they_can() {
    let Some((tdb, storage, dir, app, token)) = restore_cut_before_the_swap().await else {
        return;
    };
    let marker = dir.path().join(".storage-restore-pending");
    let staged = staged_of(dir.path());
    assert_eq!(staged.len(), 1);
    {
        // the swap fails (the storage directory can't be renamed), at the start and in the
        // cleanup of a backup: the restored files and the marker stay
        let _read_only = ReadOnly::new(dir.path());
        if std::fs::write(dir.path().join("probe"), "").is_ok() {
            // (permissions don't hold, as for root: the swap can't be made to fail)
            drop(_read_only);
            let _ = std::fs::remove_file(dir.path().join("probe"));
            tdb.drop_db().await;
            return;
        }
        let _restarted = start_again(&tdb, dir.path()).await;
        // (the start's own try holds the backup lock while it runs: on a slow machine it can
        // still be going, and the backup is answered as busy until it is done)
        let mut tries = 0;
        let (status, res) = loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let (status, res) = admin(
                &app,
                &token,
                "POST",
                "/api/backups",
                Some(json!({ "name": "blocked.zip" })),
            )
            .await;
            tries += 1;
            if status != StatusCode::BAD_REQUEST || tries >= 40 {
                break (status, res);
            }
        };
        assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
        assert!(
            staged[0].join("kept.txt").exists(),
            "the restored files are kept"
        );
        assert!(marker.exists());
        assert!(storage.join("after.txt").exists());
    }
    // the next run finishes it
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "free.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        std::fs::read_to_string(storage.join("kept.txt")).unwrap(),
        "in the backup"
    );
    assert!(!storage.join("after.txt").exists());
    assert!(!marker.exists());
    assert!(staged_of(dir.path()).is_empty());
    assert_eq!(pending_rows(&tdb).await, 0);
    tdb.drop_db().await;
}

#[tokio::test]
async fn files_missing_for_a_restore_that_committed_are_said_and_the_marker_goes() {
    let Some((tdb, storage, dir, app, _)) = restore_cut_before_the_swap().await else {
        return;
    };
    drop(app);
    for staged in staged_of(dir.path()) {
        std::fs::remove_dir_all(staged).unwrap();
    }
    let _restarted = start_again(&tdb, dir.path()).await;
    // (before the app serves: the start has dealt with it)
    assert!(!dir.path().join(".storage-restore-pending").exists());
    assert_eq!(pending_rows(&tdb).await, 0);
    assert!(storage.join("after.txt").exists());
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_swap_cut_between_its_two_renames_is_finished_and_the_old_files_are_kept() {
    let Some((tdb, storage, dir, app, _)) = restore_cut_before_the_swap().await else {
        return;
    };
    drop(app);
    let old = dir.path().join(".storage-before-restore-cut");
    std::fs::rename(&storage, &old).unwrap();
    let _restarted = start_again(&tdb, dir.path()).await;
    assert_eq!(
        std::fs::read_to_string(storage.join("kept.txt")).unwrap(),
        "in the backup"
    );
    assert!(
        old.join("after.txt").exists(),
        "the old files are not removed"
    );
    assert_eq!(pending_rows(&tdb).await, 0);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_marker_that_cannot_be_read_keeps_every_staged_folder() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let staged = dir.path().join(".storage-restoring-whose");
    std::fs::create_dir_all(&staged).unwrap();
    std::fs::write(staged.join("kept.txt"), "maybe restored").unwrap();
    let marker = dir.path().join(".storage-restore-pending");
    std::fs::write(&marker, "{ torn").unwrap();

    // a backup's cleanup, then a start
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "torn.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let _restarted = start_again(&tdb, dir.path()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(staged.join("kept.txt").exists());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "{ torn");
    tdb.drop_db().await;
}

/// `meanwhile` is SQL that the restore's commit runs, and `staged` whether the files stay staged.
/// Returns the restore's answer and the database, the storage directory and the temporary one.
async fn restore_with_a_lost_commit_answer(
    meanwhile: &str,
    staged: bool,
) -> Option<(StatusCode, serde_json::Value, TestDb, tempfile::TempDir)> {
    let tdb = TestDb::create().await?;
    let (relay, through) = relay_to(&tdb).await;
    let (app, token, dir) = ready_app(&through).await;
    let storage = dir.path().join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::write(storage.join("kept.txt"), "in the backup").unwrap();
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "lost.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    std::fs::remove_file(storage.join("kept.txt")).unwrap();

    // the restore's commit waits for a lock the test holds
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!(
            "CREATE FUNCTION public.stuck_commit() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN PERFORM pg_advisory_xact_lock(424243); {meanwhile} RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER stuck_commit AFTER INSERT OR UPDATE ON _slonbase.params
               DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
               WHEN (NEW.key = 'restore_files_pending')
               EXECUTE FUNCTION public.stuck_commit();
             SELECT pg_advisory_lock(424243);"
        ))
        .await
        .unwrap();

    let restore = {
        let (app, token) = (app.clone(), token.clone());
        tokio::spawn(async move {
            admin(&app, &token, "POST", "/api/backups/lost.zip/restore", None).await
        })
    };
    let mut waiting = false;
    for _ in 0..200 {
        waiting = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory'
                 AND objid = 424243 AND NOT granted
                 AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        if waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(waiting, "the restore didn't reach its commit");
    // the answer can't arrive any more; the server goes on and commits a moment later
    relay.cut();
    if !staged {
        let beside = std::fs::read_dir(dir.path()).unwrap();
        let beside: Vec<_> = beside.map(|entry| entry.unwrap().path()).collect();
        let files: Vec<_> = beside
            .iter()
            .filter(|path| path.is_dir() && path.join("kept.txt").exists())
            .collect();
        assert_eq!(files.len(), 1, "{beside:?}");
        std::fs::remove_dir_all(files[0]).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    client
        .batch_execute("SELECT pg_advisory_unlock(424243)")
        .await
        .unwrap();

    let (status, res) = restore.await.unwrap();
    Some((status, res, tdb, dir))
}

/// The database commits a restore and the connection fails before the answer arrives: the
/// restored files are put in place, not removed.
#[tokio::test]
async fn a_restore_whose_commit_answer_is_lost_keeps_the_restored_files() {
    let Some((status, res, tdb, dir)) = restore_with_a_lost_commit_answer("", true).await else {
        return;
    };
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("storage/kept.txt")).unwrap(),
        "in the backup"
    );
    assert_eq!(pending_rows(&tdb).await, 0);
    tdb.drop_db().await;
}

/// A restore known to have committed isn't answered as done when the server then can't read
/// what it restored.
#[tokio::test]
async fn a_lost_commit_answer_doesnt_hide_a_failed_reload() {
    let broken = "UPDATE _slonbase.params SET value = '1' WHERE key = 'settings:meta';";
    let Some((status, res, tdb, _dir)) = restore_with_a_lost_commit_answer(broken, true).await
    else {
        return;
    };
    assert!(
        status.is_server_error() || status.is_client_error(),
        "{status} {res}"
    );
    tdb.drop_db().await;
}

/// Nor when the files to be put in place are gone.
#[tokio::test]
async fn a_lost_commit_answer_with_the_files_gone_is_not_a_success() {
    let Some((status, res, tdb, _dir)) = restore_with_a_lost_commit_answer("", false).await else {
        return;
    };
    assert!(
        status.is_server_error() || status.is_client_error(),
        "{status} {res}"
    );
    assert_eq!(pending_rows(&tdb).await, 0);
    tdb.drop_db().await;
}

/// A file that is listed and gone before it is read (deleted meanwhile, here a link to
/// nothing) is left out of the backup, which succeeds.
#[cfg(unix)]
#[tokio::test]
async fn a_file_deleted_during_a_backup_is_left_out() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let storage = dir.path().join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    std::fs::write(storage.join("there.txt"), "kept").unwrap();
    std::os::unix::fs::symlink(storage.join("deleted"), storage.join("gone.txt")).unwrap();
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "gone.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let archive = download(&app, &token, "gone.zip").await;
    let zip = zip::ZipArchive::new(std::io::Cursor::new(archive)).unwrap();
    let names: Vec<String> = zip.file_names().map(|n| n.unwrap().into_owned()).collect();
    assert!(names.iter().any(|n| n == "storage/there.txt"), "{names:?}");
    assert!(!names.iter().any(|n| n == "storage/gone.txt"), "{names:?}");
    tdb.drop_db().await;
}

/// Old automatic backups that can't be listed (and so not removed) don't make the new one,
/// which is stored, count as failed.
#[cfg(unix)]
#[tokio::test]
async fn an_automatic_backup_succeeds_when_old_ones_cannot_be_listed() {
    use std::os::unix::fs::PermissionsExt;

    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, dir) = ready_app(&tdb).await;
    let backups = dir.path().join("slonbase_data/backups");
    let core = app.core().unwrap();
    // (made once, so that the directory exists wherever it is)
    let first = slonbase::backups::run_auto_backup(&core).await.unwrap();
    let backups = if backups.join(&first).is_file() {
        backups
    } else {
        dir.path().join("backups")
    };
    assert!(backups.join(&first).is_file(), "{}", backups.display());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // writable, but not listable
    let mode = |mode| std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(&backups, mode(0o300)).unwrap();
    let made = slonbase::backups::run_auto_backup(&core).await;
    std::fs::set_permissions(&backups, mode(0o755)).unwrap();
    let name = made.expect("the backup is made");
    assert!(backups.join(name).is_file());
    tdb.drop_db().await;
}
