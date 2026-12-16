//! Number fields with `storage: "bigint"` or `"decimal"`.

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

fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

const RECORDS: &str = "/api/collections/accounts/records";

/// 2^53 + 1, which a float can't hold.
const BIG: i64 = 9_007_199_254_740_993;

fn accounts() -> Value {
    json!({
        "name": "accounts",
        "listRule": "",
        "createRule": "@request.body.balance <= 1000000",
        "fields": [
            { "name": "name", "type": "text" },
            { "name": "count", "type": "number", "storage": "bigint" },
            { "name": "balance", "type": "number", "storage": "decimal",
              "precision": 20, "scale": 2, "min": -100 },
        ],
    })
}

async fn made(app: &Arc<App>, token: &str, uri: &str, body: Value) -> Value {
    let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

#[tokio::test]
async fn values_stay_exact() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let collection = made(&app, &token, "/api/collections", accounts()).await;
    assert_eq!(collection["fields"][3]["precision"], 20, "{collection}");

    let a = made(
        &app,
        &token,
        RECORDS,
        json!({ "name": "a", "count": BIG, "balance": "123456789012345678.91" }),
    )
    .await;
    assert_eq!(a["count"], json!(BIG), "{a}");
    assert_eq!(a["balance"], "123456789012345678.91", "{a}");
    let b = made(
        &app,
        &token,
        RECORDS,
        json!({ "name": "b", "balance": 0.1 }),
    )
    .await;
    assert_eq!((&b["count"], &b["balance"]), (&json!(0), &json!("0.10")));
    let c = made(
        &app,
        &token,
        RECORDS,
        json!({ "name": "c", "count": "-5", "balance": "20" }),
    )
    .await;
    assert_eq!((&c["count"], &c["balance"]), (&json!(-5), &json!("20.00")));

    // adding and taking away is exact
    let uri = format!("{RECORDS}/{}", b["id"].as_str().unwrap());
    for _ in 0..2 {
        let (status, res) = admin(
            &app,
            &token,
            "PATCH",
            &uri,
            Some(json!({ "balance+": "0.1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let body = json!({ "balance-": 0.3, "count+": BIG });
    let (status, res) = admin(&app, &token, "PATCH", &uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["balance"], &res["count"]),
        (&json!("0.00"), &json!(BIG))
    );

    // what the column can't hold is refused, not rounded
    for (body, field) in [
        (json!({ "balance": "1.005" }), "balance"),
        (json!({ "balance": "1234567890123456789" }), "balance"),
        (json!({ "balance": "-100.01" }), "balance"),
        (json!({ "balance": "money" }), "balance"),
        (json!({ "count": 1.5 }), "count"),
        (json!({ "count": "9223372036854775808" }), "count"),
        (json!({ "count+": BIG, "count": i64::MAX }), "count"),
    ] {
        let (status, res) = admin(&app, &token, "PATCH", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {res}");
        assert!(res["data"][field].is_object(), "{body}: {res}");
    }
    for (body, message) in [
        (json!({ "balance+": "abc" }), "Must be a number."),
        (
            json!({ "balance-": "1.005" }),
            "Must have at most 2 decimals.",
        ),
        (json!({ "count+": 0.5 }), "Decimal numbers are not allowed."),
    ] {
        let (status, res) = admin(&app, &token, "PATCH", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {res}");
        let field = if body.get("count+").is_some() {
            "count"
        } else {
            "balance"
        };
        assert_eq!(res["data"][field]["message"], message, "{body}: {res}");
    }

    // sorting is by value, and filters compare exactly
    let listed = |query: String| {
        let app = app.clone();
        async move {
            let (status, res) =
                request(&app, "GET", &format!("{RECORDS}?{query}"), &[], None).await;
            assert_eq!(status, StatusCode::OK, "{query}: {res}");
            res["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["name"].as_str().unwrap().to_string())
                .collect::<String>()
        }
    };
    assert_eq!(listed("sort=balance".into()).await, "bca");
    assert_eq!(listed("sort=count".into()).await, "cab");
    for (filter, names) in [
        ("balance = '123456789012345678.91'", "a"),
        ("balance = '123456789012345678.90'", ""),
        ("balance > 19.99 && balance <= 20", "c"),
        ("balance = 0", "b"),
        ("count = '9007199254740993'", "ab"),
        ("count = '9007199254740992'", ""),
        ("count < 0", "c"),
        ("count < 0.5", "c"),
        ("balance > count", "ac"),
        ("balance ~ '678.9'", "a"),
    ] {
        let query = format!("sort=name&filter={}", encode(filter));
        assert_eq!(listed(query).await, names, "{filter}");
    }

    // rules see the values too
    let (status, res) = request(&app, "POST", RECORDS, &[], Some(json!({ "balance": "5" }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "balance": "1000000.01" });
    let (status, res) = request(&app, "POST", RECORDS, &[], Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn the_storage_is_fixed_and_views_keep_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let collection = made(&app, &token, "/api/collections", accounts()).await;
    let body = json!({ "name": "a", "count": BIG, "balance": "123456789012345678.91" });
    made(&app, &token, RECORDS, body).await;

    let view = json!({
        "name": "balances",
        "type": "view",
        "viewQuery": "SELECT id, count, balance FROM accounts",
    });
    made(&app, &token, "/api/collections", view).await;
    let uri = "/api/collections/balances/records";
    let (status, res) = admin(&app, &token, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["items"][0]["count"], json!(BIG), "{res}");
    assert_eq!(res["items"][0]["balance"], "123456789012345678.91", "{res}");

    let patch = |index: usize, key: &str, value: Value| {
        let mut fields = collection["fields"].clone();
        fields[index][key] = value;
        json!({ "fields": fields })
    };
    let target = "/api/collections/accounts";
    for body in [
        patch(2, "storage", json!("")),
        patch(3, "scale", json!(3)),
        patch(3, "precision", json!(19)),
        patch(3, "precision", json!(37)),
        patch(3, "storage", json!("bigint")),
    ] {
        let (status, res) = admin(&app, &token, "PATCH", target, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {res}");
    }
    let body = patch(3, "precision", json!(30));
    let (status, res) = admin(&app, &token, "PATCH", target, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "balance": "1234567890123456789012345678.99" });
    made(&app, &token, RECORDS, body).await;
    tdb.drop_db().await;
}

/// What the change trigger records is what realtime events and automations are given.
#[tokio::test]
async fn change_events_keep_every_digit() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    made(&app, &token, "/api/collections", accounts()).await;
    let body = json!({ "count": BIG, "balance": "123456789012345678.91" });
    let a = made(&app, &token, RECORDS, body).await;
    let uri = format!("{RECORDS}/{}", a["id"].as_str().unwrap());
    let body = json!({ "balance": "7.5" });
    let (status, res) = admin(&app, &token, "PATCH", &uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    let events: Vec<Value> = client
        .query(
            "SELECT record FROM _slonbase.events WHERE record ? 'balance' ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["balance"], "123456789012345678.91");
    assert_eq!(events[0]["count"], json!(BIG));
    assert_eq!(events[1]["balance"], "7.50");
    tdb.drop_db().await;
}

/// A rule compares a submitted value as the number it is stored as, however it is sent,
/// never as text.
#[tokio::test]
async fn rules_compare_submitted_values_exactly() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let collection = json!({
        "name": "limits",
        "listRule": "amount <= @request.query.max",
        "createRule": "@request.body.amount <= \"5\" && @request.body.big <= \"9007199254740992\" \
                       && @request.body.low <= \"-5\"",
        "fields": [
            { "name": "amount", "type": "number", "storage": "bigint" },
            { "name": "big", "type": "number", "storage": "bigint" },
            { "name": "low", "type": "number", "storage": "decimal",
              "precision": 10, "scale": 2 },
        ],
    });
    made(&app, &token, "/api/collections", collection).await;
    let uri = "/api/collections/limits/records";
    for (body, allowed) in [
        (json!({ "amount": 10 }), false),
        (json!({ "amount": "10" }), false),
        (json!({ "amount": 10.0 }), false),
        (json!({ "amount": true }), true),
        (json!({ "amount": 5 }), true),
        (json!({ "big": BIG }), false),
        (json!({ "big": BIG - 1 }), true),
        (json!({ "low": null }), false),
        (json!({ "low": "" }), false),
        (json!({ "low": " " }), false),
        (json!({ "low": -5 }), true),
        (json!({ "low": "-5.01" }), true),
    ] {
        let (status, res) = request(&app, "POST", uri, &[], Some(body.clone())).await;
        let expected = if allowed {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        };
        assert_eq!(status, expected, "{body}: {res}");
    }

    // a value from the request that isn't a number matches nothing
    let listed = |query: &str| {
        let (app, uri) = (app.clone(), format!("{uri}?sort=amount&{query}"));
        async move {
            let (status, res) = request(&app, "GET", &uri, &[], None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {res}");
            res["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["amount"].to_string())
                .collect::<Vec<_>>()
                .join(",")
        }
    };
    assert_eq!(listed("max=10").await, "0,0,0,1,5");
    assert_eq!(listed("max=1e0").await, "0,0,0,1");
    assert_eq!(listed("max=abc").await, "");
    assert_eq!(listed("max=").await, "");
    // nor does a number beyond what numeric holds, rather than failing in the database
    let filter = encode("low > '1e-20000' || low < '1e-20000'");
    assert_eq!(listed(&format!("max=10&filter={filter}")).await, "");
    let filter = encode("low < '-1e2' || low >= '1E+0'");
    assert_eq!(listed(&format!("max=10&filter={filter}")).await, "");
    let filter = encode("low < '-.5e1'");
    assert_eq!(listed(&format!("max=10&filter={filter}")).await, "0");
    tdb.drop_db().await;
}
