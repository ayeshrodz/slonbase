//! A back-relation expands to one record when a unique index allows only one, as in PocketBase.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn create(app: &Arc<App>, token: &str, uri: &str, body: Value) -> Value {
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let (status, res) = request(app, "POST", uri, &headers, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

#[tokio::test]
async fn a_unique_index_makes_a_back_relation_one_record() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let people = create(
        &app,
        &token,
        "/api/collections",
        json!({ "name": "people", "type": "base", "fields": [{ "name": "name", "type": "text" }] }),
    )
    .await;
    // (collection, its unique index, whether one person can have only one of its records)
    let cases = [
        ("passports", Some("(owner)"), true),
        ("badges", Some("(`Owner`) WHERE owner != ''"), true),
        ("visits", None, false),
        // the index leaves rows out, or takes in another column: several records can point here
        ("tickets", Some("(owner) WHERE label = 'open'"), false),
        ("seats", Some("(owner, label)"), false),
    ];
    for (name, index, _) in cases {
        let indexes: Vec<String> = index
            .map(|columns| format!("CREATE UNIQUE INDEX idx_{name}_owner ON {name} {columns}"))
            .into_iter()
            .collect();
        create(
            &app,
            &token,
            "/api/collections",
            json!({
                "name": name,
                "type": "base",
                "fields": [
                    { "name": "owner", "type": "relation", "collectionId": people["id"], "maxSelect": 1 },
                    { "name": "label", "type": "text" },
                ],
                "indexes": indexes,
            }),
        )
        .await;
    }
    let records = "/api/collections/people/records";
    let ann = create(&app, &token, records, json!({ "name": "Ann" })).await;
    let bob = create(&app, &token, records, json!({ "name": "Bob" })).await;
    for (name, ..) in cases {
        let uri = format!("/api/collections/{name}/records");
        create(&app, &token, &uri, json!({ "owner": ann["id"] })).await;
    }

    let expand = cases
        .map(|(name, ..)| format!("{name}_via_owner"))
        .join(",");
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    for (person, has_records) in [(&ann, true), (&bob, false)] {
        let uri = format!(
            "{records}/{}?expand={expand}",
            person["id"].as_str().unwrap()
        );
        let (status, res) = request(&app, "GET", &uri, &headers, None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        for (name, _, one) in cases {
            let found = &res["expand"][format!("{name}_via_owner")];
            if !has_records {
                assert!(found.is_null(), "{name}: {found}");
            } else if one {
                assert_eq!(found["owner"], person["id"], "{name}: {found}");
            } else {
                assert_eq!(found[0]["owner"], person["id"], "{name}: {found}");
            }
        }
    }
    tdb.drop_db().await;
}
