//! The ids a record may be given: an id names the folder of the record's files. See
//! `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn create(app: &Arc<App>, collection: &str, id: &str) -> (StatusCode, Value) {
    let uri = format!("/api/collections/{collection}/records");
    request(app, "POST", &uri, &[], Some(json!({ "id": id }))).await
}

fn id_collection(name: &str, pattern: &str) -> Value {
    json!({ "name": name, "createRule": "", "fields": [
        { "name": "id", "type": "text", "system": true, "primaryKey": true, "required": true,
          "pattern": pattern, "max": 100 },
    ] })
}

#[tokio::test]
async fn ids_that_cannot_name_a_folder_are_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    for body in [
        id_collection("any_id", ""),
        id_collection("lower_id", "^[a-z0-9]+$"),
    ] {
        let headers = [("authorization", auth.as_str())];
        let (status, res) = request(&app, "POST", "/api/collections", &headers, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    // a pattern that would generate such ids is refused with the collection
    let mut dotted = id_collection("dotted_id", "");
    dotted["fields"][0]["autogeneratePattern"] = json!("x\\.[0-9]{5}");
    let headers = [("authorization", auth.as_str())];
    let (status, res) = request(&app, "POST", "/api/collections", &headers, Some(dotted)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["fields"]["0"]["autogeneratePattern"]["code"],
        "validation_invalid_autogenerate_pattern_value",
        "{res}"
    );

    for ch in [
        ".", "/", "\\", "|", "\"", "'", "`", "<", ">", ":", "?", "*", "%", "$", "\t", "\n", "\r",
        " ",
    ] {
        let (status, res) = create(&app, "any_id", &format!("a{ch}b")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ch:?}: {res}");
        assert_eq!(
            res["data"]["id"]["code"], "validation_forbidden_pk_character",
            "{ch:?}: {res}"
        );
    }
    let (_, res) = create(&app, "any_id", "a/b").await;
    assert_eq!(
        res["data"]["id"]["message"],
        "'/' is not a valid primary key character."
    );

    // file names Windows keeps for itself
    for id in ["con", "Nul", "COM1", "lpt9"] {
        let (status, res) = create(&app, "any_id", id).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{id}: {res}");
        assert_eq!(res["data"]["id"]["code"], "validation_reserved_pk", "{res}");
    }

    for id in ["a-b_C9", "console", "com10"] {
        let (status, res) = create(&app, "any_id", id).await;
        assert_eq!(status, StatusCode::OK, "{id}: {res}");
    }
    // as in PocketBase, the default pattern is left as it is
    let (status, res) = create(&app, "lower_id", "con").await;
    assert_eq!(status, StatusCode::OK, "{res}");
}
