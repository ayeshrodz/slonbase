//! An empty date is the smallest one, when sorting and in filters and rules (not in check
//! constraints). See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;
use slonbase::filter::{Params, RequestInfo, Scope, to_sql};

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

const BEFORE_2025: &str = "< \"2025-01-01 00:00:00.000Z\"";

async fn matched(app: &Arc<App>, token: &str, collection: &str, filter: &str) -> String {
    let encoded: String = filter.bytes().map(|b| format!("%{b:02X}")).collect();
    let uri = format!("/api/collections/{collection}/records?sort=name&filter={encoded}");
    let (status, list) = admin(app, token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{filter}: {list}");
    names(&list)
}

/// `notes` with the relation `ev` to one event and `evs` to several: `p` (to `c`, which has no
/// date), `q` (to `a` of 2024; `a` and `b` of 2025) and `r` (to none).
async fn setup_notes(app: &Arc<App>, token: &str) {
    let (_, events) = admin(app, token, "GET", "/api/collections/events", None).await;
    let relation = |name: &str, many: u32| json!({ "name": name, "type": "relation", "collectionId": events["id"], "maxSelect": many });
    let body = json!({
        "name": "notes",
        "fields": [{ "name": "name", "type": "text" }, relation("ev", 1), relation("evs", 3)],
    });
    let (status, res) = admin(app, token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, list) = admin(app, token, "GET", &format!("{RECORDS}?sort=name"), None).await;
    let id = |name: &str| {
        let items = list["items"].as_array().unwrap();
        items.iter().find(|r| r["name"] == name).unwrap()["id"].clone()
    };
    for body in [
        json!({ "name": "p", "ev": id("c"), "evs": [id("c")] }),
        json!({ "name": "q", "ev": id("a"), "evs": [id("a"), id("b")] }),
        json!({ "name": "r" }),
    ] {
        let uri = "/api/collections/notes/records";
        let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
}

#[tokio::test]
async fn an_empty_date_is_below_every_date_in_a_filter() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;
    setup_notes(&app, &token).await;
    let before = format!("d {BEFORE_2025}");
    for (filter, expected) in [
        (before.as_str(), "ace"),
        ("d <= \"2024-01-01 00:00:00.000Z\"", "ace"),
        ("\"2025-01-01 00:00:00.000Z\" > d", "ace"),
        ("d < @now", "abce"),
        ("@now >= d", "abce"),
        ("d > \"2024-06-01 00:00:00.000Z\"", "b"),
        ("d >= @now", ""),
        ("d < \"\"", ""),
        ("d <= \"\"", "ce"),
        ("d >= \"\"", "abce"),
        ("d > \"\"", "ab"),
        ("d < d", ""),
        ("d <= d", "abce"),
    ] {
        let got = matched(&app, &token, "events", filter).await;
        assert_eq!(got, expected, "{filter}");
    }

    // a related record without a date; no related record has no date to compare
    for (filter, expected) in [
        (format!("ev.d {BEFORE_2025}"), "pq"),
        ("ev.d <= \"\"".to_string(), "p"),
        (format!("evs.d ?{BEFORE_2025}"), "pq"),
        (format!("evs.d {BEFORE_2025}"), "p"),
        // nor has it any other value
        (format!("ev.name {BEFORE_2025}"), ""),
        ("evs.name ?< @now".to_string(), ""),
        ("ev.name:lower < @now".to_string(), ""),
        (
            format!("@collection.events.id ?= ev && @collection.events.d ?{BEFORE_2025}"),
            "pq",
        ),
        (
            format!("@collection.events.name ?= \"none\" && @collection.events.d ?{BEFORE_2025}"),
            "",
        ),
    ] {
        let got = matched(&app, &token, "notes", &filter).await;
        assert_eq!(got, expected, "{filter}");
    }

    // a related record that is there with an empty value still matches
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("UPDATE slonbase.events SET name = '' WHERE name = 'c'")
        .await
        .unwrap();
    let got = matched(&app, &token, "notes", "ev.name:lower < @now").await;
    assert_eq!(got, "p");
    client
        .batch_execute("UPDATE slonbase.events SET name = 'c' WHERE name = ''")
        .await
        .unwrap();

    // an empty value of the request is no limit, and matches no empty date
    for (query, expected) in [("until=", ""), ("until=2024-06-01", "ace")] {
        let filter = "d%20%3C%3D%20%40request.query.until";
        let uri = format!("{RECORDS}?sort=name&filter={filter}&{query}");
        let (_, list) = admin(&app, &token, "GET", &uri, None).await;
        assert_eq!(names(&list), expected, "{query}");
    }

    // in a rule
    let rule = json!({ "listRule": format!("d {BEFORE_2025}") });
    let (status, res) = admin(&app, &token, "PATCH", "/api/collections/events", Some(rule)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, list) = request(&app, "GET", &format!("{RECORDS}?sort=name"), &[], None).await;
    assert_eq!(names(&list), "ace");

    // a job deletes what it did before: a record without a date isn't old
    let job = json!({ "name": "old", "expression": "0 3 * * *", "type": "cleanup",
        "config": { "collection": "events", "filter": "d < @now" } });
    let (status, res) = admin(&app, &token, "POST", "/api/cron-preview", Some(job)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["matching"], 2, "{res}");
    tdb.drop_db().await;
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

/// `logs` with the autodate `made` (set on create), the autodate `touched` (set on update
/// only) and the date `d`: `new` has all it gets, `old` is as a record from before the fields.
/// `refs` point at them: `p` to `old`, `q` to `new`.
async fn setup_logs(tdb: &TestDb, app: &Arc<App>, token: &str) {
    let body = json!({
        "name": "logs",
        "fields": [
            { "name": "name", "type": "text" },
            { "name": "made", "type": "autodate", "onCreate": true },
            { "name": "touched", "type": "autodate", "onUpdate": true },
            { "name": "d", "type": "date" },
        ],
        "indexes": [
            "CREATE INDEX i_made ON logs (made DESC)",
            "CREATE INDEX i_d ON logs (d DESC)",
        ],
    });
    let (status, logs) = admin(app, token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{logs}");
    let relation = |name: &str, many: u32| json!({ "name": name, "type": "relation", "collectionId": logs["id"], "maxSelect": many });
    let body = json!({
        "name": "refs",
        "fields": [{ "name": "name", "type": "text" }, relation("log", 1), relation("logs", 3)],
    });
    let (status, res) = admin(app, token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for (name, reference) in [("old", "p"), ("new", "q")] {
        let uri = "/api/collections/logs/records";
        let (status, log) = admin(app, token, "POST", uri, Some(json!({ "name": name }))).await;
        assert_eq!(status, StatusCode::OK, "{log}");
        let body = json!({ "name": reference, "log": log["id"], "logs": [log["id"]] });
        let uri = "/api/collections/refs/records";
        let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("UPDATE slonbase.logs SET made = NULL WHERE name = 'old'")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_date_set_on_create_is_compared_as_it_is() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup_logs(&tdb, &app, &token).await;
    for (collection, filter, expected) in [
        ("logs", "made < @now", "new"),
        ("logs", "made <= @now", "new"),
        ("logs", "@now > made", "new"),
        // any other date may be empty on any record
        ("logs", "touched < @now", "newold"),
        ("logs", "d < @now", "newold"),
        ("logs", "d != \"\" && d < @now", ""),
        ("logs", "d < @now && d != null", ""),
        ("logs", "d < @now || d != \"\"", "newold"),
        ("refs", "log.made < @now", "q"),
        ("refs", "logs.made ?< @now", "q"),
        ("refs", "logs.made < @now", "q"),
        (
            "refs",
            "@collection.logs.id ?= log && @collection.logs.made ?< @now",
            "q",
        ),
        ("refs", "log.d < @now", "pq"),
        ("refs", "logs.d ?< @now", "pq"),
    ] {
        let got = matched(&app, &token, collection, filter).await;
        assert_eq!(got, expected, "{collection}: {filter}");
    }

    // an index on the date serves the comparison as a range, for paging back by date
    let collection = app.core().unwrap().collection("logs").unwrap();
    let request = RequestInfo::new("GET");
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("SET enable_seqscan = off; SET enable_bitmapscan = off")
        .await
        .unwrap();
    for (filter, column) in [("made < @now", "made"), ("d != \"\" && d < @now", "d")] {
        let scope = Scope {
            collection: &collection,
            alias: "t",
            request: &request,
            allow_hidden: true,
        };
        let mut params = Params::default();
        let mut sql = to_sql(filter, &scope, &mut params).unwrap();
        for (i, value) in params.0.iter().enumerate().rev() {
            sql = sql.replace(
                &format!("${}", i + 1),
                &format!("'{}'", value.as_ref().unwrap()),
            );
        }
        let explain = format!(
            "EXPLAIN SELECT id FROM slonbase.logs t WHERE {sql} \
             ORDER BY t.{column} DESC NULLS LAST LIMIT 30"
        );
        let plan: Vec<String> = client
            .query(&explain, &[])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        let plan = plan.join("\n");
        let range = format!("{column} < ");
        assert!(
            plan.lines()
                .any(|line| line.contains("Index Cond") && line.contains(&range)),
            "{filter}: {plan}"
        );
    }
    tdb.drop_db().await;
}

/// A value of a `@collection` lookup without a row isn't an empty one, however it is read.
#[tokio::test]
async fn a_lookup_without_a_row_orders_no_date() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;
    let fields = [("meta", "json"), ("at", "date"), ("title", "text")]
        .map(|(name, kind)| json!({ "name": name, "type": kind }));
    for body in [
        json!({ "name": "limits", "fields": fields }),
        json!({ "name": "people", "type": "auth", "listRule": "" }),
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    // (a client's filter reads an email only where the record shows it)
    let rule = json!({ "listRule": "" });
    let (status, res) = admin(&app, &token, "PATCH", "/api/collections/events", Some(rule)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let filters = [
        "d <= @collection.limits.at",
        "d <= @collection.limits.title",
        "d <= @collection.limits.title:lower",
        "d <= @collection.limits.meta.until",
        "d <= @collection.limits.meta.until:lower",
        "@collection.limits.meta.until >= d",
        "d <= strftime('%Y-%m-%d', @collection.limits.at)",
        "d <= strftime('%Y-%m-%d', @collection.limits.meta.until)",
    ];
    for filter in filters {
        let got = matched(&app, &token, "events", filter).await;
        assert_eq!(got, "", "{filter}");
    }
    let email = "d%20%3C%3D%20%40collection.people.email";
    let uri = format!("{RECORDS}?sort=name&filter={email}");
    let (status, list) = request(&app, "GET", &uri, &[], None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(names(&list), "");

    // with a row that has no value, the value is empty
    let uri = "/api/collections/limits/records";
    let (status, res) = admin(&app, &token, "POST", uri, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for filter in filters {
        let got = matched(&app, &token, "events", filter).await;
        assert_eq!(got, "ce", "{filter}");
    }
    tdb.drop_db().await;
}
