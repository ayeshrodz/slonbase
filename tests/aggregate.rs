//! `GET /api/collections/{collection}/aggregate`.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

async fn admin(app: &Arc<App>, token: &str, uri: &str, body: Value) -> Value {
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let (status, res) = request(app, "POST", uri, &headers, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

async fn aggregate(app: &Arc<App>, token: &str, query: &[(&str, &str)]) -> (StatusCode, Value) {
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(query)
        .finish();
    let uri = format!("/api/collections/orders/aggregate?{query}");
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let headers: &[_] = if token.is_empty() { &[] } else { &headers };
    request(app, "GET", &uri, headers, None).await
}

async fn items(app: &Arc<App>, token: &str, query: &[(&str, &str)]) -> Value {
    let (status, res) = aggregate(app, token, query).await;
    assert_eq!(status, StatusCode::OK, "{query:?}: {res}");
    res["items"].clone()
}

async fn setup(app: &Arc<App>, token: &str) {
    admin(
        app,
        token,
        "/api/collections",
        json!({
            "name": "orders",
            // the public sees what isn't private
            "listRule": "private = false",
            "fields": [
                { "name": "status", "type": "text" },
                { "name": "amount", "type": "number", "storage": "decimal",
                  "precision": 20, "scale": 2 },
                { "name": "qty", "type": "number", "storage": "bigint" },
                { "name": "weight", "type": "number" },
                { "name": "private", "type": "bool" },
                { "name": "cost", "type": "number", "hidden": true },
                { "name": "tags", "type": "json" },
                { "name": "placed", "type": "date" },
            ],
        }),
    )
    .await;
    for (status, amount, qty, weight, private, placed) in [
        ("open", "10.50", 1, 1.5, false, "2031-01-01 10:07:00.000Z"),
        ("open", "0.10", 2, 2.5, false, "2031-01-01 10:14:00.000Z"),
        (
            "done",
            "99999999999999.99",
            3,
            3.0,
            false,
            "2031-02-03 23:00:00.000Z",
        ),
        ("done", "1.00", 4, 0.0, true, ""),
    ] {
        let body = json!({
            "status": status, "amount": amount, "qty": qty, "weight": weight,
            "private": private, "placed": placed, "cost": 7,
        });
        admin(app, token, "/api/collections/orders/records", body).await;
    }
}

#[tokio::test]
async fn totals_and_groups() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;

    assert_eq!(items(&app, &token, &[]).await, json!([{ "count": 4 }]));
    let all = "count(), sum(amount), sum(qty) as pieces, sum(weight), avg(qty), min(amount), \
               max(placed), min(status), count_distinct(status)";
    assert_eq!(
        items(&app, &token, &[("aggregate", all)]).await,
        json!([{
            "count": 4, "sum_amount": "100000000000011.59", "pieces": 10, "sum_weight": 7,
            "avg_qty": 2.5, "min_amount": "0.10", "max_placed": "2031-02-03 23:00:00.000Z",
            "min_status": "done", "count_distinct_status": 2,
        }])
    );
    let query = [("groupBy", "status"), ("aggregate", "count(), sum(amount)")];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([
            { "status": "done", "count": 2, "sum_amount": "100000000000000.99" },
            { "status": "open", "count": 2, "sum_amount": "10.60" },
        ])
    );
    // sorted by a value, paged
    let query = [("groupBy", "status"), ("sort", "-status"), ("perPage", "1")];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([{ "status": "open", "count": 2 }])
    );
    let query = [("groupBy", "status"), ("perPage", "1"), ("page", "2")];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([{ "status": "open", "count": 2 }])
    );
    // spans of time
    assert_eq!(
        items(
            &app,
            &token,
            &[("groupBy", "date_trunc('month', placed) as month")]
        )
        .await,
        json!([
            { "month": "", "count": 1 },
            { "month": "2031-01-01 00:00:00.000Z", "count": 2 },
            { "month": "2031-02-01 00:00:00.000Z", "count": 1 },
        ])
    );
    let query = [
        ("groupBy", "date_bin(10 minutes, placed),status"),
        ("filter", "placed < '2031-02-01'  && placed != ''"),
    ];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([
            { "placed": "2031-01-01 10:00:00.000Z", "status": "open", "count": 1 },
            { "placed": "2031-01-01 10:10:00.000Z", "status": "open", "count": 1 },
        ])
    );
    // nothing matching
    let query = [
        ("filter", "qty > 100"),
        ("aggregate", "count(), sum(amount), min(placed)"),
    ];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([{ "count": 0, "sum_amount": null, "min_placed": null }])
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn only_what_a_list_shows() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;

    // the list rule
    let query = [("groupBy", "status"), ("aggregate", "count()")];
    assert_eq!(
        items(&app, "", &query).await,
        json!([{ "status": "done", "count": 1 }, { "status": "open", "count": 2 }])
    );
    // and hidden fields, which the superuser may use
    let cost = [("aggregate", "sum(cost)")];
    assert_eq!(
        items(&app, &token, &cost).await,
        json!([{ "sum_cost": 28 }])
    );
    for query in [
        ("aggregate", "sum(cost)"),
        ("groupBy", "cost"),
        ("filter", "cost > 0"),
    ] {
        let (status, res) = aggregate(&app, "", &[query]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query:?}: {res}");
    }
    for query in [
        ("aggregate", "sum(status)"),
        ("aggregate", "stddev(qty)"),
        ("aggregate", "count(status)"),
        ("aggregate", "pg_sleep(1)"),
        ("aggregate", "count() as \"x\""),
        ("aggregate", "count(), count()"),
        ("groupBy", "tags"),
        ("groupBy", "nothing"),
        ("groupBy", "date_trunc(century, placed)"),
        ("groupBy", "date_bin(1 day'); --, placed)"),
        ("groupBy", "date_bin(0 days, placed)"),
        ("sort", "amount"),
    ] {
        let (status, res) = aggregate(&app, &token, &[query]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query:?}: {res}");
    }

    // an account's email is its own to show
    let body = json!({ "name": "people", "type": "auth", "listRule": "" });
    admin(&app, &token, "/api/collections", body).await;
    let uri = "/api/collections/people/aggregate?groupBy=email";
    let (status, res) = request(&app, "GET", uri, &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let uri = "/api/collections/people/aggregate?groupBy=tokenKey";
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let (status, res) = request(&app, "GET", uri, &headers, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    // no list rule: superusers only
    let body = json!({ "name": "closed" });
    admin(&app, &token, "/api/collections", body).await;
    let uri = "/api/collections/closed/aggregate";
    let (status, res) = request(&app, "GET", uri, &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    tdb.drop_db().await;
}

/// A hook that hides something from a list can't be applied to a total.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooked_collections_are_for_superusers() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks_dir = tempfile::tempdir().unwrap();
    let hook = r#"onRecordEnrich((e) => { e.record.hide("amount"); e.next(); }, "orders");"#;
    std::fs::write(hooks_dir.path().join("main.pb.js"), hook).unwrap();
    let mut ext = slonbase::Extensions::default();
    slonbase::js::load(
        &slonbase::config::HooksConfig {
            dir: hooks_dir.path().to_path_buf(),
            pool_size: 1,
            watch: false,
            ..Default::default()
        },
        &mut ext,
    )
    .await
    .unwrap();
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    setup(&app, &token).await;

    let query = [("aggregate", "sum(amount)")];
    let (status, res) = aggregate(&app, "", &query).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    let (status, res) = aggregate(&app, &token, &query).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_total_too_large_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;
    let body = json!({ "status": "open", "qty": i64::MAX });
    admin(&app, &token, "/api/collections/orders/records", body).await;

    let (status, res) = aggregate(&app, &token, &[("aggregate", "sum(qty)")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["message"].as_str().unwrap().contains("out of range"),
        "{res}"
    );
    tdb.drop_db().await;
}

/// Text is compared byte by byte, as filters compare it, whatever the column's collation.
#[tokio::test]
async fn extremes_of_text_are_compared_as_filters_compare_them() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;
    for status in ["apple", "Zebra"] {
        let body = json!({ "status": status });
        admin(&app, &token, "/api/collections/orders/records", body).await;
    }
    // as on a database whose collation isn't "C"
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(
            "ALTER TABLE slonbase.orders ALTER COLUMN status TYPE text COLLATE \"und-x-icu\"",
        )
        .await
        .unwrap();

    let query = [("aggregate", "min(status), max(status)")];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([{ "min_status": "Zebra", "max_status": "open" }])
    );
    // a filter agrees, and so does the order of the groups
    let query = [("filter", "status < 'apple'"), ("groupBy", "status")];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([{ "status": "Zebra", "count": 1 }])
    );
    let query = [("groupBy", "status"), ("perPage", "1")];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([{ "status": "Zebra", "count": 1 }])
    );
    tdb.drop_db().await;
}

/// The default `count()` is a column called `count`, which a group can't be called too.
#[tokio::test]
async fn a_group_called_count_needs_another_name() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let body = json!({ "name": "orders", "fields": [{ "name": "count", "type": "number" }] });
    admin(&app, &token, "/api/collections", body).await;
    admin(
        &app,
        &token,
        "/api/collections/orders/records",
        json!({ "count": 2 }),
    )
    .await;

    let (status, res) = aggregate(&app, &token, &[("groupBy", "count")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["message"].as_str().unwrap().contains("`as`"), "{res}");
    assert_eq!(
        items(&app, &token, &[("groupBy", "count as n")]).await,
        json!([{ "n": 2, "count": 1 }])
    );
    tdb.drop_db().await;
}

/// Default names longer than PostgreSQL keeps of an identifier stay apart.
#[tokio::test]
async fn long_default_names_stay_apart() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // `sum_` makes each 64 bytes, and they differ only in their last byte
    let (a, b) = (
        format!("{}a", "n".repeat(59)),
        format!("{}b", "n".repeat(59)),
    );
    let fields = json!([{ "name": a, "type": "number" }, { "name": b, "type": "number" }]);
    let body = json!({ "name": "orders", "fields": fields });
    admin(&app, &token, "/api/collections", body).await;
    let body = json!({ a.as_str(): 1, b.as_str(): 2 });
    admin(&app, &token, "/api/collections/orders/records", body).await;

    let (sum_a, sum_b) = (format!("sum_{a}"), format!("sum_{b}"));
    let query = format!("sum({a}), sum({b})");
    let sort = format!("-{sum_b}");
    let query = [("aggregate", query.as_str()), ("sort", sort.as_str())];
    assert_eq!(
        items(&app, &token, &query).await,
        json!([{ sum_a: 1, sum_b: 2 }])
    );
    tdb.drop_db().await;
}
