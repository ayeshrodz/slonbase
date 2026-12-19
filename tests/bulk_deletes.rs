//! Deletes that no hook needs to see record by record run as one statement: a truncate of a
//! collection nothing refers to, and the cascade to records nothing else refers to. What they
//! remove, the events they leave and the totals they drop are the same. Needs PostgreSQL.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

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

/// Counts the `DELETE` statements run on `table` (a statement-level trigger).
async fn count_deletes(client: &deadpool_postgres::Object, table: &str) {
    client
        .batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS public.deletes (tbl text);
             CREATE OR REPLACE FUNCTION public.count_delete() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN INSERT INTO public.deletes VALUES (TG_TABLE_NAME); RETURN NULL; END $$;
             CREATE TRIGGER count_delete AFTER DELETE ON slonbase.{table}
                 FOR EACH STATEMENT EXECUTE FUNCTION public.count_delete();"
        ))
        .await
        .unwrap();
}

async fn deletes(client: &deadpool_postgres::Object, table: &str) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM public.deletes WHERE tbl = $1",
            &[&table],
        )
        .await
        .unwrap()
        .get(0)
}

async fn scalar(client: &deadpool_postgres::Object, sql: &str) -> i64 {
    client.query_one(sql, &[]).await.unwrap().get(0)
}

async fn total(app: &Arc<App>, token: &str, collection: &str) -> i64 {
    let (status, res) = call(
        app,
        token,
        "GET",
        &format!("/api/collections/{collection}/records?perPage=1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["totalItems"].as_i64().unwrap()
}

#[tokio::test]
async fn a_truncate_of_a_collection_nothing_refers_to_is_one_delete() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "members", "type": "auth" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let collection_id = res["id"].as_str().unwrap().to_string();
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "INSERT INTO slonbase.members (id, email, password, \"tokenKey\")
             SELECT 'member' || lpad(g::text, 9, '0'), 'm' || g || '@example.com', 'x', 'k' || g
             FROM generate_series(1, 40) g",
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO _slonbase.otps (id, collection_id, record_id, password_hash)
             VALUES ('otp000000000001', $1, 'member000000001', 'x')",
            &[&collection_id],
        )
        .await
        .unwrap();
    client
        .execute(
            r#"INSERT INTO slonbase."_externalAuths"
                   (id, "collectionRef", "recordRef", provider, "providerId", created, updated)
               VALUES ('link00000000001', $1, 'member000000001', 'github', 'p1', now(), now())"#,
            &[&collection_id],
        )
        .await
        .unwrap();
    assert_eq!(total(&app, &token, "members").await, 40);
    // (the link's insert is counted once the poller reads its event)
    for _ in 0..100 {
        if total(&app, &token, "_externalAuths").await == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(total(&app, &token, "_externalAuths").await, 1);
    count_deletes(&client, "members").await;
    let events_before = scalar(
        &client,
        "SELECT count(*) FROM _slonbase.events WHERE action = 'delete' AND collection_id = (SELECT id FROM _slonbase.collections WHERE name = 'members')",
    )
    .await;

    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/members/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        deletes(&client, "members").await,
        1,
        "one statement, not one per record"
    );
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM slonbase.members").await,
        0
    );
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM _slonbase.otps").await,
        0,
        "the records' sign-in data goes with them"
    );
    assert_eq!(
        scalar(
            &client,
            "SELECT count(*) FROM _slonbase.events WHERE action = 'delete' AND collection_id = (SELECT id FROM _slonbase.collections WHERE name = 'members')"
        )
        .await
            - events_before,
        40,
        "a delete event for each record"
    );
    assert_eq!(total(&app, &token, "members").await, 0);
    assert_eq!(
        total(&app, &token, "_externalAuths").await,
        0,
        "the links went with them"
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_cascade_to_records_nothing_else_refers_to_is_one_delete() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, posts) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{posts}");
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "comments",
            "fields": [{
                "name": "post", "type": "relation", "collectionId": posts["id"],
                "maxSelect": 1, "cascadeDelete": true,
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "INSERT INTO slonbase.posts (id, title) VALUES ('post00000000001', 'a'), ('post00000000002', 'b');
             INSERT INTO slonbase.comments (id, post)
             SELECT 'comment' || lpad(g::text, 8, '0'), CASE WHEN g <= 30 THEN 'post00000000001' ELSE 'post00000000002' END
             FROM generate_series(1, 35) g",
        )
        .await
        .unwrap();
    assert_eq!(total(&app, &token, "comments").await, 35);
    count_deletes(&client, "comments").await;

    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/posts/records/post00000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        deletes(&client, "comments").await,
        1,
        "one statement, not one per comment"
    );
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM slonbase.comments").await,
        5,
        "the other post's comments stay"
    );
    assert_eq!(
        total(&app, &token, "comments").await,
        5,
        "the cascade's collection is counted again"
    );
    tdb.drop_db().await;
}

/// A collection whose deletes a hook sees, or that a relation refers to, is still deleted record
/// by record (the hook gets each record, and the references to it are dropped). Once it
/// commits, the cached totals go and the deleted records' files with them.
#[tokio::test]
async fn hooks_and_references_keep_the_record_by_record_delete() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    // (a truncate reports its records to the after-success hooks, which need each one)
    let told = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = told.clone();
    ext.hooks
        .on_record_after_delete_success
        .add(&["hooked"], move |e, next| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move { next.run(e).await }
        });
    let (app, token, dir) = ready_app_with(&tdb, ext).await;
    let mut ids = Vec::new();
    for body in [
        json!({ "name": "hooked", "fields": [{ "name": "title", "type": "text" }] }),
        json!({ "name": "tags", "fields": [{ "name": "title", "type": "text" }] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        ids.push(res["id"].clone());
    }
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts",
            "fields": [{ "name": "tag", "type": "relation", "collectionId": ids[1], "maxSelect": 1 }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "INSERT INTO slonbase.hooked (id, title)
             SELECT 'hooked' || lpad(g::text, 9, '0'), 'h' FROM generate_series(1, 5) g;
             INSERT INTO slonbase.tags (id, title)
             SELECT 'tag' || lpad(g::text, 12, '0'), 't' FROM generate_series(1, 5) g;
             INSERT INTO slonbase.posts (id, tag) VALUES ('post00000000001', 'tag000000000001');",
        )
        .await
        .unwrap();
    count_deletes(&client, "hooked").await;
    count_deletes(&client, "tags").await;
    let folder = dir
        .path()
        .join("storage")
        .join(ids[1].as_str().unwrap())
        .join("tag000000000001");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("a.txt"), b"x").unwrap();

    for name in ["hooked", "tags"] {
        assert_eq!(total(&app, &token, name).await, 5, "{name}");
        let (status, res) = call(
            &app,
            &token,
            "DELETE",
            &format!("/api/collections/{name}/truncate"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{name}: {res}");
        assert_eq!(
            deletes(&client, name).await,
            5,
            "{name}: one statement per record"
        );
        assert_eq!(total(&app, &token, name).await, 0, "{name}: the total goes");
    }
    assert!(!folder.exists(), "the deleted records' files go");
    for _ in 0..100 {
        if told.load(std::sync::atomic::Ordering::SeqCst) == 5 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(
        told.load(std::sync::atomic::Ordering::SeqCst),
        5,
        "the after-success hooks are told of each record"
    );
    let tag: String = client
        .query_one("SELECT tag FROM slonbase.posts", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(tag, "", "the reference to the deleted tag is dropped");
    tdb.drop_db().await;
}

/// A cascade into an auth collection deleted in one statement takes the accounts' sign-in data
/// with them.
#[tokio::test]
async fn a_cascade_into_accounts_takes_their_sign_in_data() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, teams) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "teams", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{teams}");
    let (status, members) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "members", "type": "auth",
            "fields": [{
                "name": "team", "type": "relation", "collectionId": teams["id"],
                "maxSelect": 1, "cascadeDelete": true,
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{members}");
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "INSERT INTO slonbase.teams (id, title) VALUES ('team00000000001', 'a');
             INSERT INTO slonbase.members (id, email, password, \"tokenKey\", team)
             SELECT 'member' || lpad(g::text, 9, '0'), 'm' || g || '@example.com', 'x', 'k' || g,
                    'team00000000001'
             FROM generate_series(1, 10) g;",
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO _slonbase.otps (id, collection_id, record_id, password_hash)
             VALUES ('otp000000000001', $1, 'member000000003', 'x')",
            &[&members["id"].as_str().unwrap()],
        )
        .await
        .unwrap();
    count_deletes(&client, "members").await;

    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/teams/records/team00000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(deletes(&client, "members").await, 1);
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM slonbase.members").await,
        0
    );
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM _slonbase.otps").await,
        0
    );
    tdb.drop_db().await;
}

/// A cascade deleted in one statement isn't cut short by `database.statement_timeout`: the
/// statement does what many short ones did.
#[tokio::test]
async fn a_long_cascade_in_one_statement_passes_the_statement_limit() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app_with_file(&tdb, "[database]\nstatement_timeout = 1\n").await;
    let (status, posts) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{posts}");
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "comments",
            "fields": [{
                "name": "post", "type": "relation", "collectionId": posts["id"],
                "maxSelect": 1, "cascadeDelete": true,
            }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    // each comment takes 20 ms to delete: 75 of them, 1.5 s in all
    client
        .batch_execute(
            "INSERT INTO slonbase.posts (id, title) VALUES ('post00000000001', 'a');
             INSERT INTO slonbase.comments (id, post)
             SELECT 'comment' || lpad(g::text, 8, '0'), 'post00000000001' FROM generate_series(1, 75) g;
             CREATE FUNCTION public.slow() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN PERFORM pg_sleep(0.02); RETURN NULL; END $$;
             CREATE TRIGGER slow AFTER DELETE ON slonbase.comments
                 FOR EACH ROW EXECUTE FUNCTION public.slow();",
        )
        .await
        .unwrap();

    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/posts/records/post00000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM slonbase.comments").await,
        0
    );
    tdb.drop_db().await;
}

/// A truncate in one statement removes the folders of the records it deleted, not the whole
/// collection's: a record written after it (to a field added meanwhile, maybe on another
/// instance) keeps its files.
#[tokio::test]
async fn a_bulk_truncate_removes_only_the_deleted_records_files() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let (status, notes) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "notes", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{notes}");
    let id = notes["id"].as_str().unwrap();
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("INSERT INTO slonbase.notes (id, title) VALUES ('note00000000001', 'a')")
        .await
        .unwrap();
    let root = dir.path().join("storage").join(id);
    for record in ["note00000000001", "note00000000002"] {
        std::fs::create_dir_all(root.join(record)).unwrap();
        std::fs::write(root.join(record).join("a.txt"), b"x").unwrap();
    }

    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/notes/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert!(
        !root.join("note00000000001").exists(),
        "the deleted record's files go"
    );
    assert!(
        root.join("note00000000002/a.txt").exists(),
        "a record the truncate didn't delete keeps its files"
    );
    tdb.drop_db().await;
}

type Given = Arc<std::sync::Mutex<Vec<(String, serde_json::Map<String, Value>)>>>;

/// Hooks that note each record they are given, by collection name, in order.
fn note_records(ext: &mut slonbase::Extensions, names: &[&str]) -> (Given, Given) {
    let deleted: Given = Arc::default();
    let updated: Given = Arc::default();
    let (d, u) = (deleted.clone(), updated.clone());
    ext.hooks
        .on_record_after_delete_success
        .add(names, move |e, next| {
            d.lock()
                .unwrap()
                .push((e.collection.name.clone(), e.record.clone()));
            async move { next.run(e).await }
        });
    ext.hooks
        .on_record_after_update_success
        .add(names, move |e, next| {
            u.lock()
                .unwrap()
                .push((e.collection.name.clone(), e.record.clone()));
            async move { next.run(e).await }
        });
    (deleted, updated)
}

async fn wait_for(given: &Given, count: usize) {
    // (a generous limit: a slow runner is several times slower than a development machine)
    for _ in 0..3000 {
        if given.lock().unwrap().len() >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!(
        "{} of {count} records given to the hooks",
        given.lock().unwrap().len()
    );
}

const SPILLED: usize = 2_000;

/// A truncate whose records pass the spool's buffer gives each to the after-success hook once,
/// in the order they were deleted, with the values the rows had (types and key order kept,
/// hidden fields included); the records that cascade and the records whose reference is
/// cleared reach their hooks too.
#[tokio::test]
async fn a_truncate_that_spills_gives_the_hooks_every_record_once_in_order() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let (deleted, updated) = note_records(&mut ext, &["parents", "children", "notes"]);
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    let (status, parents) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "parents", "fields": [
            { "name": "n", "type": "number" },
            { "name": "ratio", "type": "number" },
            { "name": "meta", "type": "json" },
            { "name": "secret", "type": "text", "hidden": true },
            { "name": "body", "type": "text", "max": 2000 },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{parents}");
    for body in [
        json!({ "name": "children", "fields": [{ "name": "parent", "type": "relation",
            "collectionId": parents["id"], "maxSelect": 1, "cascadeDelete": true }] }),
        json!({ "name": "notes", "fields": [{ "name": "parent", "type": "relation",
            "collectionId": parents["id"], "maxSelect": 1 }] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(&format!(
            "INSERT INTO slonbase.parents (id, n, ratio, meta, secret, body)
             SELECT 'p' || lpad(g::text, 14, '0'), g, g + 0.25,
                    jsonb_build_object('z', g, 'a', jsonb_build_array(g, null)),
                    'hidden' || g, repeat('x', 1024)
             FROM generate_series(1, {SPILLED}) g;
             INSERT INTO slonbase.children (id, parent)
             SELECT 'c' || lpad(g::text, 14, '0'), 'p' || lpad(g::text, 14, '0')
             FROM generate_series(1, {SPILLED}, 100) g;
             INSERT INTO slonbase.notes (id, parent)
             SELECT 'n' || lpad(g::text, 14, '0'), 'p' || lpad(g::text, 14, '0')
             FROM generate_series(1, {SPILLED}, 100) g;"
        ))
        .await
        .unwrap();
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/parents/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    // each parent, and the children that went with it
    wait_for(&deleted, SPILLED + SPILLED / 100).await;
    wait_for(&updated, SPILLED / 100).await;
    let deleted = std::mem::take(&mut *deleted.lock().unwrap());
    assert_eq!(deleted.len(), SPILLED + SPILLED / 100);
    let parents: Vec<_> = deleted.iter().filter(|(c, _)| c == "parents").collect();
    assert_eq!(parents.len(), SPILLED);
    let mut ids: Vec<String> = parents
        .iter()
        .map(|(_, r)| r["id"].as_str().unwrap().to_string())
        .collect();
    let given = ids.clone();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), SPILLED, "each record once");
    // the walk deletes them in the order the rows were read
    assert_eq!(given, ids, "in id order");
    for (i, (_, record)) in parents.iter().enumerate() {
        let n = i as u64 + 1;
        assert_eq!(record["n"], json!(n));
        assert_eq!(record["ratio"], json!(n as f64 + 0.25));
        assert_eq!(record["secret"], json!(format!("hidden{n}")));
        assert_eq!(record["meta"], json!({ "z": n, "a": [n, null] }));
        assert_eq!(
            serde_json::to_string(&record["meta"]).unwrap(),
            format!("{{\"a\":[{n},null],\"z\":{n}}}"),
            "key order (jsonb's own)"
        );
    }
    assert_eq!(deleted.iter().filter(|(c, _)| c == "children").count(), 20);
    let updated = std::mem::take(&mut *updated.lock().unwrap());
    assert_eq!(updated.len(), 20);
    assert!(
        updated
            .iter()
            .all(|(c, r)| c == "notes" && r["parent"] == "")
    );
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM slonbase.parents").await,
        0
    );
    tdb.drop_db().await;
}

/// The values of a deleted account reach the hook without its password hash and token key.
#[tokio::test]
async fn a_truncate_keeps_the_secrets_of_accounts_from_the_hooks() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let (deleted, _) = note_records(&mut ext, &["members"]);
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "members", "type": "auth", "fields": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/members/records",
        Some(json!({ "email": "a@example.com", "password": "password123", "passwordConfirm": "password123" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/members/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    wait_for(&deleted, 1).await;
    let deleted = std::mem::take(&mut *deleted.lock().unwrap());
    let record = &deleted[0].1;
    assert_eq!(record["email"], "a@example.com");
    assert!(!record.contains_key("password") && !record.contains_key("tokenKey"));
    tdb.drop_db().await;
}

/// A truncate that a relation's minimum refuses deletes nothing and tells no hook.
#[tokio::test]
async fn a_refused_truncate_tells_the_after_success_hooks_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let (deleted, updated) = note_records(&mut ext, &["targets"]);
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    let (status, targets) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "targets", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{targets}");
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(
            json!({ "name": "needs", "fields": [{ "name": "target", "type": "relation",
            "collectionId": targets["id"], "maxSelect": 1, "required": true }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "INSERT INTO slonbase.targets (id, title) SELECT 't' || lpad(g::text, 14, '0'), 'x'
                 FROM generate_series(1, 5) g;
             INSERT INTO slonbase.needs (id, target) VALUES ('n00000000000001', 't00000000000001');",
        )
        .await
        .unwrap();
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/targets/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM slonbase.targets").await,
        5
    );
    assert!(deleted.lock().unwrap().is_empty() && updated.lock().unwrap().is_empty());
    tdb.drop_db().await;
}

/// A truncate whose records can't be kept for the hooks (the backups directory is a file)
/// answers 500 and deletes nothing.
#[tokio::test]
async fn a_truncate_that_cannot_keep_its_records_deletes_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let (deleted, _) = note_records(&mut ext, &["hooked"]);
    let elsewhere = tempfile::tempdir().unwrap();
    let not_a_directory = elsewhere.path().join("backups");
    std::fs::write(&not_a_directory, b"x").unwrap();
    let (app, token, _dir) = ready_app_configured(&tdb, ext, |o| {
        o.backups_path = Some(not_a_directory.clone());
    })
    .await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "hooked", "fields": [{ "name": "body", "type": "text", "max": 2000 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(&format!(
            "INSERT INTO slonbase.hooked (id, body)
             SELECT 'h' || lpad(g::text, 14, '0'), repeat('x', 1024)
             FROM generate_series(1, {SPILLED}) g"
        ))
        .await
        .unwrap();
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/hooked/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{res}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM slonbase.hooked").await,
        SPILLED as i64
    );
    assert!(deleted.lock().unwrap().is_empty());
    tdb.drop_db().await;
}

/// Two parents, the first with `SPILLED` children (a kilobyte each, so that the spool passes
/// its buffer) that cascade, and five notes that refer to it without cascading. Returns the
/// app, with the hooks of `ext`.
async fn parent_with_children(
    tdb: &TestDb,
    ext: slonbase::Extensions,
    backups: Option<std::path::PathBuf>,
) -> (Arc<App>, String, tempfile::TempDir) {
    let (app, token, dir) = ready_app_configured(tdb, ext, |o| {
        o.backups_path = backups;
    })
    .await;
    let (status, parents_collection) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "parents", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{parents_collection}");
    for body in [
        json!({ "name": "children", "fields": [
            { "name": "parent", "type": "relation", "collectionId": parents_collection["id"],
              "maxSelect": 1, "cascadeDelete": true },
            { "name": "n", "type": "number" },
            { "name": "meta", "type": "json" },
            { "name": "body", "type": "text", "max": 2000 },
        ] }),
        json!({ "name": "notes", "fields": [{ "name": "parent", "type": "relation",
            "collectionId": parents_collection["id"], "maxSelect": 1 }] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(&format!(
            "INSERT INTO slonbase.parents (id, title)
               SELECT 'p' || lpad(g::text, 14, '0'), 'parent' FROM generate_series(1, 2) g;
             INSERT INTO slonbase.children (id, parent, n, meta, body)
               SELECT 'c' || lpad(g::text, 14, '0'), 'p00000000000001', g,
                      jsonb_build_object('z', g, 'a', jsonb_build_array(g, null)),
                      repeat('x', 1024)
               FROM generate_series(1, {SPILLED}) g;
             INSERT INTO slonbase.notes (id, parent)
               SELECT 'n' || lpad(g::text, 14, '0'), 'p00000000000001'
               FROM generate_series(1, 5) g;"
        ))
        .await
        .unwrap();
    (app, token, dir)
}

/// A delete of one record whose cascade passes the spool's buffer gives each record to the
/// after-success hooks once, in the order they were deleted (the children, then the record),
/// with the values the rows had (types and key order kept); the notes whose reference is
/// cleared reach their hook too.
#[tokio::test]
async fn a_single_delete_that_spills_gives_the_hooks_every_record_once_in_order() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let (deleted, updated) = note_records(&mut ext, &["parents", "children", "notes"]);
    let (app, token, _dir) = parent_with_children(&tdb, ext, None).await;
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/parents/records/p00000000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    wait_for(&deleted, SPILLED + 1).await;
    wait_for(&updated, 5).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let deleted = std::mem::take(&mut *deleted.lock().unwrap());
    assert_eq!(deleted.len(), SPILLED + 1, "each record once");
    for (i, (collection, record)) in deleted[..SPILLED].iter().enumerate() {
        let n = i as u64 + 1;
        assert_eq!(collection, "children");
        assert_eq!(record["id"], json!(format!("c{n:014}")));
        assert_eq!(record["n"], json!(n));
        assert_eq!(record["parent"], "p00000000000001");
        assert_eq!(
            serde_json::to_string(&record["meta"]).unwrap(),
            format!("{{\"a\":[{n},null],\"z\":{n}}}"),
            "key order (jsonb's own)"
        );
    }
    assert_eq!(deleted[SPILLED].0, "parents");
    assert_eq!(deleted[SPILLED].1["id"], "p00000000000001");
    let updated = std::mem::take(&mut *updated.lock().unwrap());
    assert_eq!(updated.len(), 5);
    assert!(
        updated
            .iter()
            .all(|(c, r)| c == "notes" && r["parent"] == "")
    );
    let client = tdb.pool().get().await.unwrap();
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM slonbase.children").await,
        0
    );
    tdb.drop_db().await;
}

/// Makes the delete of the first parent refused once its cascade has run: a record that needs
/// it (a required relation that doesn't cascade) is left.
async fn make_the_delete_refused(app: &Arc<App>, token: &str, tdb: &TestDb) {
    let (_, parents) = call(app, token, "GET", "/api/collections/parents", None).await;
    let (status, res) = call(
        app,
        token,
        "POST",
        "/api/collections",
        Some(
            json!({ "name": "needs", "fields": [{ "name": "parent", "type": "relation",
            "collectionId": parents["id"], "maxSelect": 1, "required": true }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.pool()
        .get()
        .await
        .unwrap()
        .batch_execute(
            "INSERT INTO slonbase.needs (id, parent) VALUES ('r00000000000001', 'p00000000000001')",
        )
        .await
        .unwrap();
}

/// A delete that a relation's minimum refuses after its cascade has spooled the records
/// deletes nothing and tells no after-success hook; an after-error hook for deletes is told of
/// the records the cascade undid.
#[tokio::test]
async fn a_refused_single_delete_tells_only_the_after_error_hooks() {
    for with_error_hook in [false, true] {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let mut ext = slonbase::Extensions::default();
        let (deleted, updated) = note_records(&mut ext, &["parents", "children", "notes"]);
        let failed: Given = Arc::default();
        if with_error_hook {
            let f = failed.clone();
            ext.hooks
                .on_record_after_delete_error
                .add(&["children"], move |e, next| {
                    f.lock()
                        .unwrap()
                        .push((e.collection.name.clone(), e.record.clone()));
                    async move { next.run(e).await }
                });
        }
        let (app, token, _dir) = parent_with_children(&tdb, ext, None).await;
        make_the_delete_refused(&app, &token, &tdb).await;
        let (status, res) = call(
            &app,
            &token,
            "DELETE",
            "/api/collections/parents/records/p00000000000001",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        if with_error_hook {
            wait_for(&failed, SPILLED).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(deleted.lock().unwrap().is_empty() && updated.lock().unwrap().is_empty());
        assert_eq!(
            failed.lock().unwrap().len(),
            if with_error_hook { SPILLED } else { 0 }
        );
        let client = tdb.pool().get().await.unwrap();
        assert_eq!(
            scalar(&client, "SELECT count(*) FROM slonbase.children").await,
            SPILLED as i64
        );
        tdb.drop_db().await;
    }
}

/// With an after-error hook for deletes registered, a delete that goes through still gives
/// every record to the after-success hooks once (the changes are held in memory then).
#[tokio::test]
async fn a_single_delete_with_an_after_error_hook_gives_the_hooks_every_record_once() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let (deleted, _) = note_records(&mut ext, &["parents", "children"]);
    ext.hooks
        .on_record_after_delete_error
        .add(&["children"], |e, next| async move { next.run(e).await });
    let (app, token, _dir) = parent_with_children(&tdb, ext, None).await;
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/parents/records/p00000000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    wait_for(&deleted, SPILLED + 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(deleted.lock().unwrap().len(), SPILLED + 1);
    tdb.drop_db().await;
}

/// A delete whose records can't be kept for the hooks (the backups directory is a file)
/// answers 500 and deletes nothing: not the record, and none of what cascades.
#[tokio::test]
async fn a_single_delete_that_cannot_keep_its_records_deletes_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let (deleted, updated) = note_records(&mut ext, &["parents", "children", "notes"]);
    let elsewhere = tempfile::tempdir().unwrap();
    let not_a_directory = elsewhere.path().join("backups");
    std::fs::write(&not_a_directory, b"x").unwrap();
    let (app, token, _dir) = parent_with_children(&tdb, ext, Some(not_a_directory)).await;
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/parents/records/p00000000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{res}");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let client = tdb.pool().get().await.unwrap();
    for (table, rows) in [("parents", 2), ("children", SPILLED as i64), ("notes", 5)] {
        assert_eq!(
            scalar(&client, &format!("SELECT count(*) FROM slonbase.{table}")).await,
            rows,
            "{table}"
        );
    }
    assert_eq!(
        scalar(
            &client,
            "SELECT count(*) FROM slonbase.notes WHERE parent = ''"
        )
        .await,
        0,
        "the notes still refer to the parent"
    );
    assert!(deleted.lock().unwrap().is_empty() && updated.lock().unwrap().is_empty());
    tdb.drop_db().await;
}

/// The hooks of a batch get the changes of its deletes in the order they ran, those of a delete
/// whose cascade spilled included, whatever the spools are between.
#[tokio::test]
async fn a_batch_of_deletes_gives_the_hooks_their_changes_in_order() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    let (deleted, _) = note_records(&mut ext, &["parents", "children"]);
    let (app, token, _dir) = parent_with_children(&tdb, ext, None).await;
    call(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true, "maxRequests": 6, "timeout": 60 } })),
    )
    .await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/batch",
        Some(json!({ "requests": [
            { "method": "DELETE", "url": "/api/collections/parents/records/p00000000000002" },
            { "method": "DELETE", "url": "/api/collections/parents/records/p00000000000001" },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    wait_for(&deleted, SPILLED + 2).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    {
        let deleted = deleted.lock().unwrap();
        assert_eq!(deleted.len(), SPILLED + 2);
        assert_eq!(deleted[0].1["id"], "p00000000000002");
        assert_eq!(deleted[1].1["id"], json!(format!("c{:014}", 1)));
        assert_eq!(deleted[SPILLED + 1].1["id"], "p00000000000001");
    }
    tdb.drop_db().await;
}

/// A batch whose changes are in memory before and after a delete whose cascade spilled gives
/// the hooks all of them in the order the writes ran: the spool is delivered between them,
/// and the writes no hook reads (before, between and after) don't move it.
#[tokio::test]
async fn a_batch_gives_the_hooks_the_changes_around_a_spool_in_order() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let log: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let mut ext = slonbase::Extensions::default();
    for (hook, what) in [
        (&mut ext.hooks.on_record_after_update_success, "update"),
        (&mut ext.hooks.on_record_after_delete_success, "delete"),
    ] {
        let log = log.clone();
        hook.add(&["parents", "children", "notes"], move |e, next| {
            let id = e.record["id"].as_str().unwrap().to_string();
            log.lock().unwrap().push(format!("{what}:{id}"));
            async move { next.run(e).await }
        });
    }
    let (app, token, _dir) = parent_with_children(&tdb, ext, None).await;
    call(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true, "maxRequests": 10, "timeout": 60 } })),
    )
    .await;
    // (a collection no hook reads: what is written in it is dropped from what is delivered)
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "plain", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let plain = json!({ "method": "POST", "url": "/api/collections/plain/records",
                        "body": { "title": "x" } });
    let note = "/api/collections/notes/records/n00000000000001";
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/batch",
        Some(json!({ "requests": [
            plain,
            { "method": "PATCH", "url": note, "body": { "parent": "p00000000000002" } },
            plain,
            { "method": "DELETE", "url": "/api/collections/parents/records/p00000000000001" },
            plain,
            { "method": "PATCH", "url": note, "body": { "parent": "" } },
            plain,
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the first update, the four notes still on the parent, the children and the parent, the
    // last update
    let total = 1 + 4 + SPILLED + 1 + 1;
    for _ in 0..3000 {
        if log.lock().unwrap().len() >= total {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let log = log.lock().unwrap().clone();
    assert_eq!(log.len(), total);
    assert_eq!(log[0], "update:n00000000000001");
    assert_eq!(log[total - 2], "delete:p00000000000001");
    assert_eq!(log[total - 1], "update:n00000000000001");
    assert_eq!(
        log[1..total - 2]
            .iter()
            .filter(|l| l.starts_with("delete:c"))
            .count(),
        SPILLED
    );
    tdb.drop_db().await;
}
