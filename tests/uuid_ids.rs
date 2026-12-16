//! Text fields with `autogenerate: "uuidv7"`.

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

fn is_uuidv7(id: &str) -> bool {
    regex::Regex::new("^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
        .unwrap()
        .is_match(id)
}

async fn add(app: &Arc<App>, token: &str, body: Value) -> (StatusCode, Value) {
    let uri = "/api/collections/events/records";
    admin(app, token, "POST", uri, Some(body)).await
}

#[tokio::test]
async fn ids_are_time_ordered_uuids() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let body = json!({
        "name": "events",
        "fields": [
            // (PocketBase's limits, widened to hold a UUID)
            { "name": "id", "type": "text", "primaryKey": true, "autogenerate": "uuidv7",
              "max": 15, "pattern": "^[a-z0-9]+$" },
            { "name": "n", "type": "number" },
            { "name": "code", "type": "text", "autogenerate": "uuidv7" },
        ],
    });
    let (status, made) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    assert_eq!(made["fields"][0]["autogenerate"], "uuidv7", "{made}");
    assert_eq!(made["fields"][0]["max"], 36, "{made}");
    assert_eq!(made["fields"][0]["pattern"], "^[a-z0-9-]+$", "{made}");

    let mut ids = Vec::new();
    for n in 0..30 {
        let (status, res) = add(&app, &token, json!({ "n": n })).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let id = res["id"].as_str().unwrap().to_string();
        assert!(is_uuidv7(&id), "{id}");
        ids.push(id);
    }
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(sorted, ids);
    let (status, res) = admin(
        &app,
        &token,
        "GET",
        &format!("/api/collections/events/records/{}", ids[3]),
        None,
    )
    .await;
    assert_eq!((status, &res["n"]), (StatusCode::OK, &json!(3)), "{res}");

    // an id of the caller's is kept, if the field accepts it
    let (status, res) = add(&app, &token, json!({ "id": "abcdefghij12345" })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["id"], "abcdefghij12345");
    let (status, res) = add(&app, &token, json!({ "id": "not/an/id/at/all" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    // `:autogenerate` appends a UUID too
    let (status, res) = add(&app, &token, json!({ "code:autogenerate": "ORD-" })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let code = res["code"].as_str().unwrap();
    assert!(code.strip_prefix("ORD-").is_some_and(is_uuidv7), "{code}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn custom_id_limits_are_kept() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // no pattern and no maximum already take UUIDs, and the caller's own ids
    let body = json!({
        "name": "events",
        "fields": [{ "name": "id", "type": "text", "primaryKey": true, "autogenerate": "uuidv7",
                     "pattern": "", "max": 0 }],
    });
    let (status, made) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    assert_eq!(made["fields"][0]["pattern"], "", "{made}");
    assert_eq!(made["fields"][0]["max"], 0, "{made}");
    let (status, res) = add(&app, &token, json!({ "id": "Order_2024_ABC" })).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = add(&app, &token, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(is_uuidv7(res["id"].as_str().unwrap()), "{res}");

    // limits of the caller's own that can't hold a UUID are refused, not changed
    for limits in [json!({ "max": 20 }), json!({ "pattern": "^[a-z0-9]{15}$" })] {
        let mut id =
            json!({ "name": "id", "type": "text", "primaryKey": true, "autogenerate": "uuidv7" });
        id.as_object_mut()
            .unwrap()
            .extend(limits.as_object().unwrap().clone());
        let body = json!({ "name": "short", "fields": [id] });
        let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{limits} {res}");
        assert_eq!(
            res["data"]["fields"]["0"]["autogenerate"]["code"],
            "validation_invalid_autogenerate_value",
            "{limits} {res}"
        );
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_existing_collection_can_switch() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let body = json!({ "name": "events", "fields": [{ "name": "n", "type": "number" }] });
    let (status, made) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    assert!(made["fields"][0].get("autogenerate").is_none(), "{made}");
    let (_, old) = add(&app, &token, json!({ "n": 1 })).await;
    assert_eq!(old["id"].as_str().unwrap().len(), 15, "{old}");

    let collection = "/api/collections/events";
    let mut fields = made["fields"].clone();
    fields[0]["autogenerate"] = json!("uuidv7");
    let body = json!({ "fields": fields });
    let (status, res) = admin(&app, &token, "PATCH", collection, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["fields"][0]["max"], 36, "{res}");
    assert_eq!(res["fields"][0]["pattern"], "^[a-z0-9-]+$", "{res}");
    let (_, new) = add(&app, &token, json!({ "n": 2 })).await;
    assert!(is_uuidv7(new["id"].as_str().unwrap()), "{new}");
    // the old record can still be written
    let uri = format!("{collection}/records/{}", old["id"].as_str().unwrap());
    let (status, res) = admin(&app, &token, "PATCH", &uri, Some(json!({ "n": 3 }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // other generators don't exist, and a field that can't hold the value is refused
    fields[0]["autogenerate"] = json!("serial");
    let body = json!({ "fields": fields });
    let (status, res) = admin(&app, &token, "PATCH", collection, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["fields"]["0"]["autogenerate"]["code"], "validation_invalid_autogenerate",
        "{res}"
    );
    let body = json!({
        "name": "short",
        "fields": [{ "name": "ref", "type": "text", "autogenerate": "uuidv7", "max": 20 }],
    });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["fields"]["1"]["autogenerate"]["code"], "validation_invalid_autogenerate_value",
        "{res}"
    );
    tdb.drop_db().await;
}
