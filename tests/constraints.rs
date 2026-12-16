//! `check` and `exclude` constraints of collections.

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

fn bookings(constraints: Value) -> Value {
    json!({
        "name": "bookings",
        "fields": [
            { "name": "room", "type": "text" },
            { "name": "start", "type": "date" },
            { "name": "end", "type": "date" },
            { "name": "price", "type": "number" },
            { "name": "discount", "type": "number" },
        ],
        "constraints": constraints,
    })
}

fn both() -> Value {
    json!([
        { "name": "fair_discount", "type": "check", "expression": "discount <= price" },
        {
            "name": "one_booking", "type": "exclude", "equal": ["room"],
            "overlap": ["start", "end"], "message": "The room is taken then."
        },
    ])
}

fn booking(room: &str, from: u32, to: u32) -> Value {
    json!({
        "room": room,
        "start": format!("2026-01-{from:02} 12:00:00.000Z"),
        "end": format!("2026-01-{to:02} 12:00:00.000Z"),
        "price": 10,
    })
}

async fn extension(tdb: &TestDb) {
    tdb.pool()
        .get()
        .await
        .unwrap()
        .batch_execute("CREATE EXTENSION IF NOT EXISTS btree_gist")
        .await
        .unwrap();
}

#[tokio::test]
async fn constraints_hold_for_every_write() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    extension(&tdb).await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(bookings(both())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["constraints"], both());
    let records = "/api/collections/bookings/records";
    let create = async |body: Value| admin(&app, &token, "POST", records, Some(body)).await;

    let (status, first) = create(booking("a", 1, 5)).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    // the next guest may arrive when this one leaves, and other rooms are other rooms
    for other in [booking("a", 5, 6), booking("b", 1, 5)] {
        let (status, res) = create(other).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    // a booking without a room or an end is none
    let mut open = booking("a", 2, 3);
    open["end"] = json!("");
    for none in [open, booking("", 1, 5), booking("", 1, 5)] {
        let (status, res) = create(none).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    let (status, res) = create(booking("a", 4, 7)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    for field in ["room", "start", "end"] {
        assert_eq!(res["data"][field]["code"], "validation_constraint", "{res}");
        assert_eq!(res["data"][field]["message"], "The room is taken then.");
    }
    let (status, res) = create(booking("c", 7, 4)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["data"]["end"]["code"], "validation_invalid_range");

    // an update is held too
    let uri = format!("{records}/{}", first["id"].as_str().unwrap());
    let (status, res) = admin(&app, &token, "PATCH", &uri, Some(json!({ "discount": 11 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["data"]["discount"]["code"], "validation_constraint");
    assert_eq!(res["data"]["price"]["code"], "validation_constraint");

    // and so is SQL that doesn't go through the API
    let db = tdb.pool().get().await.unwrap();
    let error = db
        .execute("UPDATE slonbase.bookings SET discount = 99", &[])
        .await
        .unwrap_err();
    assert_eq!(
        error.as_db_error().and_then(|e| e.constraint()),
        Some("fair_discount")
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn constraints_change_with_the_collection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, made) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(bookings(json!([]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    assert_eq!(made["constraints"], json!([]), "{made}");
    let collection = "/api/collections/bookings";
    let records = "/api/collections/bookings/records";
    let patch = async |body: Value| admin(&app, &token, "PATCH", collection, Some(body)).await;

    // without the extension, the save says what to run
    let (status, res) = patch(json!({ "constraints": both() })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res.to_string().contains("btree_gist"), "{res}");
    extension(&tdb).await;

    // records that break a constraint keep it from being added
    let mut over = booking("a", 1, 2);
    over["discount"] = json!(20);
    let (status, res) = admin(&app, &token, "POST", records, Some(over)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = patch(json!({ "constraints": both() })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let uri = format!("{records}/{}", res_id(&app, &token).await);
    let (status, res) = admin(&app, &token, "PATCH", &uri, Some(json!({ "discount": 0 }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = patch(json!({ "constraints": both() })).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // a field a constraint reads can't be removed, and may be renamed with it
    let mut fields = res["fields"].as_array().unwrap().clone();
    let without: Vec<Value> = fields
        .iter()
        .filter(|f| f["name"] != "discount")
        .cloned()
        .collect();
    let (status, res) = patch(json!({ "fields": without })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    for field in &mut fields {
        if field["name"] == "discount" {
            field["name"] = json!("rebate");
        }
    }
    let mut renamed = both();
    renamed[0]["expression"] = json!("rebate <= price");
    let (status, res) = patch(json!({ "fields": fields, "constraints": renamed })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(&app, &token, "PATCH", &uri, Some(json!({ "rebate": 99 }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    // a removed constraint stops holding
    let (status, res) = patch(json!({ "constraints": [] })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(&app, &token, "PATCH", &uri, Some(json!({ "rebate": 99 }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // what can't be a constraint is refused
    for constraint in [
        json!({ "name": "x", "type": "check", "expression": "start > @now" }),
        json!({ "name": "x", "type": "check", "expression": "nope > 1" }),
        json!({ "name": "x", "type": "exclude", "overlap": ["start", "price"] }),
    ] {
        let (status, res) = patch(json!({ "constraints": [constraint] })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        assert!(res["data"]["constraints"].is_object(), "{res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_exclusion_compares_a_case_insensitive_field_in_any_case() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    extension(&tdb).await;
    let mut schema = bookings(json!([both()[1]]));
    schema["fields"][0]["caseInsensitive"] = json!(true);
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(schema)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let records = "/api/collections/bookings/records";
    let create = async |body: Value| admin(&app, &token, "POST", records, Some(body)).await;

    let (status, res) = create(booking("Room A", 1, 5)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = create(booking("room a", 2, 3)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["room"]["code"], "validation_constraint",
        "{res}"
    );
    let (status, res) = create(booking("room b", 2, 3)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn constraints_hold_exact_numbers() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    extension(&tdb).await;
    let decimal = |name: &str| json!({ "name": name, "type": "number", "storage": "decimal", "precision": 20, "scale": 2 });
    let schema = json!({
        "name": "slots",
        "fields": [
            { "name": "shelf", "type": "number", "storage": "bigint" },
            decimal("from"),
            decimal("to"),
            decimal("cap"),
        ],
        "constraints": [
            { "name": "capped", "type": "check", "expression": "to <= cap" },
            { "name": "one_slot", "type": "exclude", "equal": ["shelf"], "overlap": ["from", "to"] },
        ],
    });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(schema)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let records = "/api/collections/slots/records";
    let create = async |shelf: &str, from: &str, to: &str| {
        let body = json!({ "shelf": shelf, "from": from, "to": to, "cap": "9000000000000000.60" });
        admin(&app, &token, "POST", records, Some(body)).await
    };

    // values a float would round are compared as written
    let (status, res) = create("1", "0.10", "9000000000000000.61").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["data"]["cap"]["code"], "validation_constraint", "{res}");
    let (status, res) = create("9007199254740993", "0.10", "0.20").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = create("9007199254740992", "0.10", "0.20").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = create("9007199254740993", "0.19", "0.30").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["shelf"]["code"], "validation_constraint",
        "{res}"
    );
    let (status, res) = create("9007199254740993", "0.20", "0.30").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn exclusion_names_are_unique_across_collections() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    extension(&tdb).await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(bookings(both())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // the exclude constraint's index would clash: refused as invalid, not as a failed build
    let mut copy = bookings(both());
    copy["name"] = json!("bookings_copy");
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(copy.clone())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["data"]["constraints"]["1"].is_object(), "{res}");
    assert!(res["data"]["constraints"]["0"].is_null(), "{res}");

    // a check constraint is the table's own
    copy["constraints"] = json!([both()[0]]);
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(copy)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

async fn res_id(app: &Arc<App>, token: &str) -> String {
    let (_, res) = admin(app, token, "GET", "/api/collections/bookings/records", None).await;
    res["items"][0]["id"].as_str().unwrap().to_string()
}
