//! How often a delete reads a table that refers to the deleted record: without an index on the
//! relation field each such read goes over the whole table.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

const POST: &str = "post00000000001";
const KEPT: &str = "post00000000002";

async fn call(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Option<Value>) {
    let auth = format!("Bearer {token}");
    let (status, res) = request(app, method, uri, &[("authorization", auth.as_str())], body).await;
    assert!(status.is_success(), "{uri}: {status} {res}");
}

/// Deletes a post that `referring` of 5000 comments refer to, and returns how often the comments
/// were read from start to end, with how many are left and how many of those name a post.
async fn delete_a_post(cascade: bool, referring: usize) -> Option<(i64, i64, i64)> {
    let tdb = TestDb::create().await?;
    let (app, token, _dir) = ready_app(&tdb).await;
    let posts = json!({ "name": "posts", "fields": [] });
    call(&app, &token, "POST", "/api/collections", Some(posts)).await;
    let posts = collection_id(&app, &token, "posts").await;
    let comments = json!({ "name": "comments", "fields": [{
        "name": "post", "type": "relation", "collectionId": posts, "maxSelect": 1,
        "cascadeDelete": cascade,
    }] });
    call(&app, &token, "POST", "/api/collections", Some(comments)).await;
    for id in [POST, KEPT] {
        let uri = "/api/collections/posts/records";
        call(&app, &token, "POST", uri, Some(json!({ "id": id }))).await;
    }
    let client = tdb.pool().get().await.unwrap();
    // the count is taken by the delete's own transaction, as its last statement
    client
        .batch_execute(&format!(
            "INSERT INTO slonbase.comments (id, post)
                 SELECT 'c' || lpad(g::text, 14, '0'),
                        CASE WHEN g <= {referring} THEN '{POST}' ELSE '{KEPT}' END
                   FROM generate_series(1, 5000) g;
             ANALYZE slonbase.comments;
             CREATE TABLE public.reads (n bigint);
             CREATE FUNCTION public.note_reads() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 INSERT INTO public.reads SELECT seq_scan FROM pg_stat_xact_user_tables
                  WHERE schemaname = 'slonbase' AND relname = 'comments';
                 RETURN NULL;
             END $$;
             CREATE TRIGGER note_reads AFTER DELETE ON slonbase.posts
                 FOR EACH STATEMENT EXECUTE FUNCTION public.note_reads();"
        ))
        .await
        .unwrap();
    // deleted by a server started now: a connection that read the comments before could still
    // hold that in its counters, and add it to the delete's
    let (_dir2, config) = temp_config();
    let fresh = new_app(&config, Some(tdb.url.clone()));
    fresh.bootstrap().await.unwrap();
    let uri = format!("/api/collections/posts/records/{POST}");
    call(&fresh, &token, "DELETE", &uri, None).await;
    let row = client
        .query_one(
            "SELECT (SELECT n FROM public.reads),
                    count(*), count(*) FILTER (WHERE post <> '')
               FROM slonbase.comments",
            &[],
        )
        .await
        .unwrap();
    let found = (row.get(0), row.get(1), row.get(2));
    drop(client);
    drop(app);
    drop(fresh);
    tdb.drop_db().await;
    Some(found)
}

async fn collection_id(app: &Arc<App>, token: &str, name: &str) -> String {
    let auth = format!("Bearer {token}");
    let uri = format!("/api/collections/{name}");
    let headers = [("authorization", auth.as_str())];
    let (status, res) = request(app, "GET", &uri, &headers, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_cascade_reads_the_referring_table_once() {
    if let Some(found) = delete_a_post(true, 3).await {
        assert_eq!(found, (1, 4997, 4997));
    }
}

#[tokio::test]
async fn dropping_references_reads_the_referring_table_once() {
    if let Some(found) = delete_a_post(false, 3).await {
        assert_eq!(found, (1, 5000, 4997));
    }
}

#[tokio::test]
async fn a_record_nothing_refers_to_is_looked_up_once() {
    for cascade in [true, false] {
        if let Some(found) = delete_a_post(cascade, 0).await {
            assert_eq!(found, (1, 5000, 5000));
        }
    }
}
