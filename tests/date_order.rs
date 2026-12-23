//! An empty date is the smallest one, when sorting and in filters and rules (not in check
//! constraints). See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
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

const RECORDS: &str = "/api/collections/events/records";

/// `events` with the date `d`: `a` (2024), `b` (2025) and two without one, `c` and `e`.
async fn setup(app: &Arc<App>, token: &str) {
    let body = json!({
        "name": "events",
        "fields": [{ "name": "name", "type": "text" }, { "name": "d", "type": "date" }],
        "indexes": ["CREATE INDEX i_d ON events (d)"],
    });
    let (status, res) = admin(app, token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for (name, date) in [
        ("c", ""),
        ("b", "2025-01-01 00:00:00.000Z"),
        ("e", ""),
        ("a", "2024-01-01 00:00:00.000Z"),
    ] {
        let body = json!({ "name": name, "d": date });
        let (status, res) = admin(app, token, "POST", RECORDS, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
}

fn names(list: &Value) -> String {
    list["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{list}"))
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn empty_dates_sort_below_every_date() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;
    for (sort, expected) in [("d", "ceab"), ("-d", "bace")] {
        let uri = format!("{RECORDS}?sort={sort}");
        let (_, list) = admin(&app, &token, "GET", &uri, None).await;
        assert_eq!(names(&list), expected, "{sort}");
        // the same order a page at a time
        let (mut cursor, mut paged) = (String::new(), String::new());
        loop {
            let uri = format!("{RECORDS}?sort={sort}&perPage=1&cursor={cursor}");
            let (status, list) = admin(&app, &token, "GET", &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{list}");
            paged.push_str(&names(&list));
            cursor = list["cursor"].as_str().unwrap().to_string();
            if cursor.is_empty() {
                break;
            }
        }
        assert_eq!(paged, expected, "{sort} by cursor");
    }

    // the index on the field serves both directions
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("SET enable_seqscan = off; SET enable_sort = off")
        .await
        .unwrap();
    for order in ["ASC NULLS FIRST", "DESC NULLS LAST"] {
        let sql = format!("EXPLAIN SELECT id FROM slonbase.events ORDER BY d {order} LIMIT 2");
        let plan: Vec<String> = client
            .query(&sql, &[])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert!(plan.join("\n").contains("i_d"), "{order}: {plan:?}");
    }
    tdb.drop_db().await;
}
