//! Materialized view collections.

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

async fn post(app: &Arc<App>, token: &str, uri: &str, body: Value) -> Value {
    let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

async fn sale(app: &Arc<App>, token: &str, shop: &str, amount: i64) {
    let body = json!({ "shop": shop, "amount": amount });
    post(app, token, "/api/collections/sales/records", body).await;
}

/// The view's rows, as `shop:total` (anyone may list them).
async fn totals(app: &Arc<App>) -> Vec<String> {
    let uri = "/api/collections/totals/records?sort=shop";
    let (status, res) = request(app, "GET", uri, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| format!("{}:{}", r["shop"].as_str().unwrap(), r["total"]))
        .collect()
}

async fn refresh(app: &Arc<App>, token: &str, name: &str) -> (StatusCode, Value) {
    let uri = format!("/api/collections/{name}/refresh");
    admin(app, token, "POST", &uri, None).await
}

fn view(materialized: bool) -> Value {
    json!({
        "name": "totals",
        "type": "view",
        "listRule": "",
        "materialized": materialized,
        "viewQuery": "SELECT min(id) AS id, shop, sum(amount) AS total FROM sales GROUP BY shop",
    })
}

async fn setup(app: &Arc<App>, token: &str) {
    let sales = json!({
        "name": "sales",
        "fields": [
            { "name": "shop", "type": "text" },
            { "name": "amount", "type": "number" },
        ],
    });
    post(app, token, "/api/collections", sales).await;
    sale(app, token, "a", 1).await;
}

#[tokio::test]
async fn rows_are_kept_until_refreshed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    let mut body = view(true);
    body["indexes"] = json!(["CREATE INDEX i_total ON totals (total)"]);
    body["refreshCron"] = json!("*/5 * * * *");
    let made = post(&app, &token, "/api/collections", body).await;
    assert_eq!(made["materialized"], true, "{made}");
    assert_eq!(made["refreshCron"], "*/5 * * * *", "{made}");
    assert_eq!(totals(&app).await, ["a:1"]);

    sale(&app, &token, "a", 2).await;
    sale(&app, &token, "b", 5).await;
    assert_eq!(totals(&app).await, ["a:1"]);
    let (status, res) = refresh(&app, &token, "totals").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(totals(&app).await, ["a:3", "b:5"]);
    let (status, _) = refresh(&app, "nobody", "totals").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = refresh(&app, &token, "sales").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // a change of rules alone doesn't run the query again
    sale(&app, &token, "c", 7).await;
    let uri = "/api/collections/totals";
    let body = json!({ "viewRule": "" });
    let (status, res) = admin(&app, &token, "PATCH", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(totals(&app).await, ["a:3", "b:5"]);
    // a change of a table it reads does: it is made again
    let body = json!({ "fields": [
        { "name": "shop", "type": "text" },
        { "name": "amount", "type": "number" },
        { "name": "note", "type": "text" },
    ] });
    let (_, sales) = admin(&app, &token, "GET", "/api/collections/sales", None).await;
    let mut fields = sales["fields"].clone();
    fields
        .as_array_mut()
        .unwrap()
        .push(body["fields"][2].clone());
    let body = json!({ "fields": fields });
    let (status, res) = admin(&app, &token, "PATCH", "/api/collections/sales", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(totals(&app).await, ["a:3", "b:5", "c:7"]);

    // turned into an ordinary view, which needs no refresh and has no indexes
    let body = json!({ "materialized": false });
    let (status, res) = admin(&app, &token, "PATCH", uri, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let body = json!({ "materialized": false, "indexes": [] });
    let (status, res) = admin(&app, &token, "PATCH", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["materialized"], false, "{res}");
    assert_eq!(res["refreshCron"], "", "{res}");
    sale(&app, &token, "d", 9).await;
    assert_eq!(totals(&app).await, ["a:3", "b:5", "c:7", "d:9"]);
    let (status, res) = admin(&app, &token, "DELETE", uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_scheduled_refresh_and_a_restore() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    let mut body = view(true);
    body["refreshCron"] = json!("* * * * *");
    post(&app, &token, "/api/collections", body).await;
    sale(&app, &token, "a", 2).await;
    let core = app.core().unwrap();
    let refreshes = async || -> i64 {
        let client = tdb.pool().get().await.unwrap();
        let sql = "SELECT count(*) FROM _slonbase.jobs WHERE kind = 'view.refresh'";
        client.query_one(sql, &[]).await.unwrap().get(0)
    };
    // (each instance queues it, and one runs it: here twice in the same minute)
    let minute = || chrono::Utc::now().format("%H:%M").to_string();
    let before = minute();
    slonbase::matviews::run_scheduled(&core).await;
    slonbase::matviews::run_scheduled(&core).await;
    if minute() == before {
        assert_eq!(refreshes().await, 1);
    }
    for _ in 0..200 {
        if totals(&app).await == ["a:3"] {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(totals(&app).await, ["a:3"]);

    // nothing is queued while jobs are paused
    let body = json!({ "schedule": { "pauseJobs": true } });
    let (status, res) = admin(&app, &token, "PATCH", "/api/settings", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let client = tdb.pool().get().await.unwrap();
    client
        .execute(
            "DELETE FROM _slonbase.jobs WHERE kind = 'view.refresh'",
            &[],
        )
        .await
        .unwrap();
    slonbase::matviews::run_scheduled(&core).await;
    assert_eq!(refreshes().await, 0);
    let body = json!({ "schedule": { "pauseJobs": false } });
    let (status, res) = admin(&app, &token, "PATCH", "/api/settings", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let body = json!({ "name": "b.zip" });
    let (status, res) = admin(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let uri = "/api/backups/b.zip/restore";
    let (status, res) = admin(&app, &token, "POST", uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(totals(&app).await, ["a:3"]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    sale(&app, &token, "a", 2).await;
    let create =
        async |body: Value| admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    let mut body = view(false);
    body["indexes"] = json!(["CREATE INDEX i_total ON totals (total)"]);
    let (status, res) = create(body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let mut body = view(true);
    body["refreshCron"] = json!("often");
    let (status, res) = create(body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    // the same id twice
    let mut body = view(true);
    body["viewQuery"] = json!("SELECT 'x' AS id, amount FROM sales");
    let (status, res) = create(body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_rules_change_leaves_the_views_that_read_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    post(&app, &token, "/api/collections", view(true)).await;
    let body = json!({
        "name": "top",
        "type": "view",
        "listRule": "",
        "materialized": true,
        "viewQuery": "SELECT id, shop FROM totals WHERE total > 2",
    });
    post(&app, &token, "/api/collections", body).await;
    let top = async || {
        let uri = "/api/collections/top/records";
        let (status, res) = request(&app, "GET", uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res["totalItems"].clone()
    };
    assert_eq!(top().await, 0);

    sale(&app, &token, "a", 5).await;
    refresh(&app, &token, "totals").await;
    // (top isn't refreshed: it still has none)
    let body = json!({ "viewRule": "" });
    let uri = "/api/collections/totals";
    let (status, res) = admin(&app, &token, "PATCH", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(top().await, 0);
    // a change of its query makes the views that read it again
    let body = json!({ "viewQuery": "SELECT min(id) AS id, shop, sum(amount) AS total FROM sales GROUP BY 2" });
    let (status, res) = admin(&app, &token, "PATCH", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(top().await, 1);
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_index_on_a_field_the_view_loses() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    let body = json!({
        "name": "plain",
        "type": "view",
        "viewQuery": "SELECT id, shop, amount FROM sales",
    });
    post(&app, &token, "/api/collections", body).await;
    // the field in the key, in INCLUDE, and in the condition of a partial index
    for index in [
        "CREATE INDEX i_amount ON copy (amount)",
        "CREATE INDEX i_amount ON copy (shop) INCLUDE (amount)",
        "CREATE INDEX i_amount ON copy (shop) WHERE amount > 0",
    ] {
        let body = json!({
            "name": "copy",
            "type": "view",
            "materialized": true,
            "viewQuery": "SELECT p.* FROM plain p",
            "indexes": [index],
        });
        post(&app, &token, "/api/collections", body).await;

        // the view it reads renames the field: its query still works, but not the index
        let body = json!({ "viewQuery": "SELECT id, shop, amount AS price FROM sales" });
        let uri = "/api/collections/plain";
        let (status, res) = admin(&app, &token, "PATCH", uri, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{index}: {res}");
        let message =
            res["message"].as_str().unwrap_or_default().to_string() + &res["data"].to_string();
        assert!(
            message.contains("copy") && message.contains("amount"),
            "{index}: {res}"
        );
        let (status, res) = admin(&app, &token, "DELETE", "/api/collections/copy", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restore_fills_a_view_once_its_tables_have_rows() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    // (the query fails over an empty table)
    let body = json!({
        "name": "ratio",
        "type": "view",
        "listRule": "",
        "materialized": true,
        "viewQuery": "SELECT 'summary' AS id, 100 / count(*) AS ratio FROM sales",
    });
    post(&app, &token, "/api/collections", body).await;
    let body = json!({ "name": "b.zip" });
    let (status, res) = admin(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let uri = "/api/backups/b.zip/restore";
    let (status, res) = admin(&app, &token, "POST", uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let uri = "/api/collections/ratio/records";
    let (status, res) = request(&app, "GET", uri, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["items"][0]["ratio"], 100, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn long_ids_get_their_own_index() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    // (the same first 54 characters, past what fits in a name)
    for (id, name) in [("x", "totals"), ("y", "others")] {
        let mut body = view(true);
        body["id"] = json!(format!("{}{id}", "a".repeat(54)));
        body["name"] = json!(name);
        post(&app, &token, "/api/collections", body).await;
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_refresh_that_makes_the_same_row_twice() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    let mut body = view(true);
    body["viewQuery"] = json!("SELECT 'x' AS id, amount FROM sales");
    post(&app, &token, "/api/collections", body).await;
    sale(&app, &token, "b", 1).await;
    let (status, res) = refresh(&app, &token, "totals").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_scheduled_refresh_skips_a_view_being_refreshed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    let mut body = view(true);
    body["refreshCron"] = json!("* * * * *");
    let made = post(&app, &token, "/api/collections", body).await;
    let id = made["id"].as_str().unwrap().to_string();
    sale(&app, &token, "a", 2).await;

    // another refresh of it is running (it holds the view's lock)
    let mut client = tdb.pool().get().await.unwrap();
    let busy = client.transaction().await.unwrap();
    busy.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('slonbase.view:' || $1, 0))",
        &[&id],
    )
    .await
    .unwrap();
    let core = app.core().unwrap();
    slonbase::matviews::run_scheduled(&core).await;
    let state = async || -> Option<String> {
        let client = tdb.pool().get().await.unwrap();
        let sql = "SELECT state FROM _slonbase.jobs WHERE kind = 'view.refresh'";
        client.query_opt(sql, &[]).await.unwrap().map(|r| r.get(0))
    };
    for _ in 0..200 {
        if state().await.as_deref() == Some("done") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(state().await.as_deref(), Some("done"));
    assert_eq!(totals(&app).await, ["a:1"]);
    busy.rollback().await.unwrap();

    // and is refreshed as usual once it is free
    let (status, res) = refresh(&app, &token, "totals").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(totals(&app).await, ["a:3"]);
    tdb.drop_db().await;
}

/// A save that changes no table's columns leaves the views and their rows as they are.
#[tokio::test]
async fn a_save_that_changes_no_column_doesnt_run_the_query() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    setup(&app, &token).await;
    post(&app, &token, "/api/collections", view(true)).await;
    // (a row the view holds only once its query runs again)
    sale(&app, &token, "a", 2).await;

    let uri = "/api/collections/sales";
    let (_, sales) = admin(&app, &token, "GET", uri, None).await;
    for body in [
        json!({ "listRule": "" }),
        json!({}),
        json!({ "fields": sales["fields"] }),
        json!({ "indexes": ["CREATE INDEX i_shop ON sales (shop)"] }),
    ] {
        let (status, res) = admin(&app, &token, "PATCH", uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(totals(&app).await, ["a:1"], "{body}");
    }
    let other = json!({ "name": "other", "fields": [] });
    post(&app, &token, "/api/collections", other).await;
    assert_eq!(totals(&app).await, ["a:1"]);

    // hiding a source field needs no DDL, yet the views built on it have to hide it too
    let (_, sales) = admin(&app, &token, "GET", uri, None).await;
    let mut fields = sales["fields"].clone();
    for field in fields.as_array_mut().unwrap() {
        if field["name"] == "shop" {
            field["hidden"] = json!(true);
        }
    }
    let body = json!({ "fields": fields });
    let (status, res) = admin(&app, &token, "PATCH", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let uri = "/api/collections/totals/records";
    let (status, res) = request(&app, "GET", uri, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // (made again, so it holds what was added since)
    assert_eq!(res["items"][0]["total"], 3, "{res}");
    assert!(res["items"][0].get("shop").is_none(), "{res}");
    tdb.drop_db().await;
}
