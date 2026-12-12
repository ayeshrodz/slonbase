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
