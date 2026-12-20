//! Collection changes from instances that share one database: a change is applied on what is
//! stored once the schema lock is held, not on what its instance read before waiting for it.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::collections::store::{self, Change, WriteError};

async fn as_admin(
    app: &std::sync::Arc<slonbase::app::App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

async fn docs(app: &std::sync::Arc<slonbase::app::App>, token: &str) -> String {
    let (status, body) = as_admin(
        app,
        token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "docs", "type": "base", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// An update or a delete that was checked against a collection which another instance changed
/// meanwhile is refused, and what is stored (the metadata and the table) is the other change.
#[tokio::test]
async fn a_change_built_on_a_stale_collection_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let id = docs(&app, &token).await;
    let pool = tdb.pool();
    // what a second instance read before waiting for the lock
    let stale = store::load_from_pool_with(&pool, None).await.unwrap();
    let old = stale.by_id(&id).unwrap().as_ref().clone();

    // the first change is made meanwhile
    let (status, body) = as_admin(
        &app,
        &token,
        "PATCH",
        &format!("/api/collections/{id}"),
        Some(json!({ "name": "notes" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut new = old.clone();
    new.name = "papers".into();
    let refused = store::apply_with(
        &pool,
        Change::Update {
            old: &old,
            new: &new,
        },
        None,
    )
    .await;
    match refused {
        Err(WriteError::Changed(message)) => {
            assert!(message.contains("changed by another request"), "{message}")
        }
        Err(WriteError::Conflict(e)) => panic!("expected a stale change: {e}"),
        Err(WriteError::Other(e)) => panic!("expected a stale change: {e:#}"),
        Ok(_) => panic!("the stale update was applied"),
    }
    let refused = store::apply_with(&pool, Change::Delete(&old), None).await;
    assert!(matches!(refused, Err(WriteError::Changed(_))));

    // metadata and table agree: the first change stands
    let stored = store::load_from_pool_with(&pool, None).await.unwrap();
    assert_eq!(stored.by_id(&id).unwrap().name, "notes");
    let client = pool.get().await.unwrap();
    let rows = client
        .query(
            "SELECT to_regclass('slonbase.notes') IS NOT NULL, to_regclass('slonbase.papers') IS NULL",
            &[],
        )
        .await
        .unwrap();
    assert!(rows[0].get::<_, bool>(0) && rows[0].get::<_, bool>(1));
    let (status, body) =
        as_admin(&app, &token, "GET", "/api/collections/notes/records", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Two instances creating the same collection at once: one wins and the other is told the name
/// is taken, not that something failed.
#[tokio::test]
async fn a_concurrent_create_of_the_same_name_is_refused_cleanly() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, token, _dir1) = ready_app(&tdb).await;
    let (dir, config) = temp_config();
    let second = new_app(&config, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    let _keep = dir;
    let body =
        json!({ "name": "docs", "type": "base", "fields": [{ "name": "title", "type": "text" }] });
    let (a, b) = tokio::join!(
        as_admin(
            &first,
            &token,
            "POST",
            "/api/collections",
            Some(body.clone())
        ),
        as_admin(
            &second,
            &token,
            "POST",
            "/api/collections",
            Some(body.clone())
        ),
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::BAD_REQUEST],
        "{a:?} {b:?}"
    );
}
