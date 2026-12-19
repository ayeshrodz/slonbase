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
