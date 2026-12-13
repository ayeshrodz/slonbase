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
    slonbase::matviews::run_scheduled(&core).await;
    for _ in 0..200 {
        if totals(&app).await == ["a:3"] {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(totals(&app).await, ["a:3"]);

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
