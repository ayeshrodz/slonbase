//! Backslashes in the quoted texts of a filter, over HTTP.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;

#[tokio::test]
async fn a_backslash_cannot_open_up_a_quoted_text() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let text = |name: &str| json!({ "name": name, "type": "text" });
    let collection = json!({
        "name": "docs", "type": "base", "fields": [text("owner"), text("title"), text("body")],
    });
    let (status, res) = request(&app, "POST", "/api/collections", &headers, Some(collection)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let records = "/api/collections/docs/records";
    for (owner, title) in [("alice", "t"), ("bob", "t"), ("carol", r"C:\")] {
        let record = json!({ "owner": owner, "title": title, "body": "b" });
        let (status, res) = request(&app, "POST", records, &headers, Some(record)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    // (the filter, as a client that escapes backslashes and quotes writes it, and who it finds)
    let cases: [(&str, &[&str]); 6] = [
        (
            r#"owner = "alice" && (title ~ ") || 1=1 //\\" || body ~ ") || 1=1 //\\")"#,
            &[],
        ),
        (r#"owner = "\\" && title = " || 1=1 //""#, &[]),
        (r#"title = "C:\\""#, &["carol"]),
        // a pattern that ends in a backslash, which PostgreSQL refuses as it is
        (r#"title ~ "%\\""#, &["carol"]),
        (r#"title !~ "%\\""#, &["alice", "bob"]),
        (r#"title ?~ "C%\\""#, &["carol"]),
    ];
    for (filter, expected) in cases {
        let encoded: String = form_urlencoded::byte_serialize(filter.as_bytes()).collect();
        let uri = format!("{records}?sort=owner&filter={encoded}");
        let (status, res) = request(&app, "GET", &uri, &headers, None).await;
        assert_eq!(status, StatusCode::OK, "{filter}: {res}");
        let found: Vec<&Value> = res["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| &r["owner"])
            .collect();
        assert_eq!(found, expected, "{filter}");
    }
    tdb.drop_db().await;
}
