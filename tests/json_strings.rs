//! A JSON field sent as a string of JSON is decoded, in JSON bodies as in forms, as PocketBase
//! does. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn a_string_of_json_is_decoded() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let send = async |method: &str, uri: &str, body: Value| {
        let (status, res) = request(&app, method, uri, &headers, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res
    };
    let collection = json!({ "name": "notes", "fields": [{ "name": "data", "type": "json" }] });
    send("POST", "/api/collections", collection).await;
    send(
        "PATCH",
        "/api/settings",
        json!({ "batch": { "enabled": true, "maxRequests": 6 } }),
    )
    .await;
    let records = "/api/collections/notes/records";

    for (sent, stored) in [
        (r#"{"a":1}"#, json!({ "a": 1 })),
        ("[1,2]", json!([1, 2])),
        ("1", json!(1)),
        ("-2.5", json!(-2.5)),
        ("true", json!(true)),
        ("false", json!(false)),
        ("null", Value::Null),
        (r#""quoted""#, json!("quoted")),
        ("plain text", json!("plain text")),
        ("{not json", json!("{not json")),
        (" [1]", json!(" [1]")),
        ("", json!("")),
    ] {
        let created = send("POST", records, json!({ "data": sent })).await;
        assert_eq!(created["data"], stored, "create {sent:?}");
        let uri = format!("{records}/{}", created["id"].as_str().unwrap());
        let updated = send("PATCH", &uri, json!({ "data": sent })).await;
        assert_eq!(updated["data"], stored, "update {sent:?}");
        let upsert = json!({ "id": created["id"], "data": sent });
        assert_eq!(
            send("PUT", records, upsert).await["data"],
            stored,
            "{sent:?}"
        );
        let batch = json!({ "requests": [
            { "method": "POST", "url": records, "body": { "data": sent } },
            { "method": "PATCH", "url": uri, "body": { "data": sent } },
        ] });
        let results = send("POST", "/api/batch", batch).await;
        for result in results.as_array().unwrap() {
            assert_eq!(result["body"]["data"], stored, "batch {sent:?}");
        }
    }
    tdb.drop_db().await;
}
