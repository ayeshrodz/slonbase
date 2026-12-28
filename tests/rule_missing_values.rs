//! What a rule reads that holds nothing doesn't count as something, as in PocketBase.
//! See `setup_flow.rs` for how to point the test at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

struct Env {
    tdb: TestDb,
    app: Arc<App>,
    admin: String,
    _dir: tempfile::TempDir,
}

async fn send(
    app: &Arc<App>,
    token: Option<&str>,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = token.map(|t| format!("Bearer {t}"));
    let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", a.as_str())).collect();
    request(app, method, uri, &headers, body).await
}

impl Env {
    async fn admin(&self, method: &str, uri: &str, body: Value) -> Value {
        let (status, res) = send(&self.app, Some(&self.admin), method, uri, Some(body)).await;
        assert!(status.is_success(), "{method} {uri} -> {status}: {res}");
        res
    }

    async fn rule(&self, key: &str, rule: &str) {
        self.admin("PATCH", "/api/collections/items", json!({ key: rule }))
            .await;
    }
}

async fn setup() -> Option<Env> {
    let tdb = TestDb::create().await?;
    let (app, admin, dir) = ready_app(&tdb).await;
    let env = Env {
        tdb,
        app,
        admin,
        _dir: dir,
    };
    env.admin(
        "POST",
        "/api/collections",
        json!({
            "name": "items",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "due", "type": "date" },
                { "name": "count", "type": "number" },
                { "name": "done", "type": "bool" },
                { "name": "tags", "type": "select", "values": ["a", "b"], "maxSelect": 2 }
            ],
            "listRule": "", "createRule": ""
        }),
    )
    .await;
    Some(env)
}

const RECORDS: &str = "/api/collections/items/records";

#[tokio::test]
async fn an_empty_text_has_no_length() {
    let Some(env) = setup().await else { return };
    // (the body, and whether `:length > 0` and `:length = 0` admit it)
    for (field, body, more, none) in [
        // an empty text is neither: a rule that asks for a value and one that forbids
        // sending one both refuse it
        ("title", json!({ "title": "" }), false, false),
        ("title", json!({ "title": null }), false, false),
        ("other", json!({ "other": "" }), false, false),
        ("title", json!({}), false, true),
        ("other", json!({ "other": [] }), false, true),
        ("title", json!({ "title": "x" }), true, false),
        // a value, if a zero one
        ("other", json!({ "other": 0 }), true, false),
        ("other", json!({ "other": false }), true, false),
        ("count", json!({ "count": 0 }), true, false),
        ("done", json!({ "done": false }), true, false),
        // a list of none
        ("tags", json!({ "tags": "" }), false, true),
        ("tags", json!({ "tags": "a" }), true, false),
    ] {
        for (op, admitted) in [("> 0", more), ("= 0", none)] {
            env.rule("createRule", &format!("@request.body.{field}:length {op}"))
                .await;
            let (status, res) = send(&env.app, None, "POST", RECORDS, Some(body.clone())).await;
            assert_eq!(status.is_success(), admitted, "{field} {op} {body}: {res}");
        }
    }
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn an_unreadable_time_is_not_ordered_or_matched() {
    let Some(env) = setup().await else { return };
    env.admin("POST", RECORDS, json!({ "title": "empty" }))
        .await;
    env.admin(
        "POST",
        RECORDS,
        json!({ "title": "dated", "due": "2000-05-05 00:00:00.000Z" }),
    )
    .await;
    let listed = |res: &Value| -> Vec<String> {
        res["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["title"].as_str().unwrap().to_string())
            .collect()
    };
    for (rule, expected) in [
        (r#"strftime("%Y", due) < "3000""#, &["dated"][..]),
        (r#"strftime("%Y", due) <= 0"#, &[]),
        (r#"strftime("%Y", due) ~ """#, &["dated"]),
        (r#"strftime("%Y", due) !~ "1999""#, &["dated"]),
        (r#"strftime("%Y", title) < "3000""#, &[]),
        (r#"strftime("%Y", "nope") ~ """#, &[]),
        (r#"strftime("%Y", @request.query.when) < "3000""#, &[]),
        (r#"strftime("%Y", due) = """#, &["empty"]),
        (r#"strftime("%Y", due) != "2000""#, &["empty"]),
        // no time isn't below a date; an empty date stays below it
        (r#"strftime("%Y-%m-%d", title) < due"#, &[]),
        (r#"due > strftime("%Y-%m-%d", title)"#, &[]),
        (r#"due <= strftime("%Y-%m-%d", title)"#, &["empty"]),
    ] {
        env.rule("listRule", rule).await;
        let uri = format!("{RECORDS}?sort=title&when=never");
        let (status, res) = send(&env.app, None, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{rule}: {res}");
        assert_eq!(listed(&res), expected, "{rule}");
    }
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn an_unreadable_time_among_many_is_not_ordered_or_matched() {
    let Some(env) = setup().await else { return };
    let kids = env
        .admin(
            "POST",
            "/api/collections",
            json!({ "name": "kids", "fields": [{ "name": "due", "type": "date" }],
                    "listRule": "" }),
        )
        .await["id"]
        .clone();
    let (status, items) = send(
        &env.app,
        Some(&env.admin),
        "GET",
        "/api/collections/items",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{items}");
    let mut fields = items["fields"].as_array().unwrap().clone();
    fields
        .push(json!({ "name": "kids", "type": "relation", "collectionId": kids, "maxSelect": 5 }));
    env.admin(
        "PATCH",
        "/api/collections/items",
        json!({ "fields": fields }),
    )
    .await;
    for (title, due) in [("dated", "2000-05-05 00:00:00.000Z"), ("empty", "")] {
        let kid = env
            .admin(
                "POST",
                "/api/collections/kids/records",
                json!({ "due": due }),
            )
            .await["id"]
            .clone();
        env.admin(
            "POST",
            RECORDS,
            json!({ "title": title, "kids": [kid], "tags": ["a"] }),
        )
        .await;
    }
    for (rule, expected) in [
        (r#"strftime("%Y", kids.due) < "3000""#, &["dated"][..]),
        (r#"strftime("%Y", kids.due) ?< "3000""#, &["dated"]),
        (r#"strftime("%Y", kids.due) !~ "1999""#, &["dated"]),
        (r#"strftime("%Y", kids.due) ?~ """#, &["dated"]),
        (r#"strftime("%Y", tags) < "3000""#, &[]),
        (r#"strftime("%Y", tags) !~ "1999""#, &[]),
        (
            r#"title = "dated" && strftime("%Y", @collection.items.kids.due) ?< "3000""#,
            &["dated"],
        ),
        (
            r#"title = "dated" && strftime("%Y", @collection.items.tags) ?< "3000""#,
            &[],
        ),
        (
            r#"title = "dated" && strftime("%Y", @collection.items.tags) !~ "1999""#,
            &[],
        ),
        (r#"strftime("%Y", @request.query.when) ?< "3000""#, &[]),
    ] {
        env.rule("listRule", rule).await;
        let uri = format!("{RECORDS}?sort=title&when=never");
        let (status, res) = send(&env.app, None, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{rule}: {res}");
        let listed: Vec<&str> = res["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["title"].as_str().unwrap())
            .collect();
        assert_eq!(listed, expected, "{rule}");
    }
    // a list the request sends
    for rule in [
        r#"strftime("%Y", @request.body.when) ?< "3000""#,
        r#"strftime("%Y", @request.body.when) < "3000""#,
        r#"strftime("%Y", @request.body.when) !~ "1999""#,
        r#"strftime("%Y", @request.body.when) < kids.due"#,
    ] {
        env.rule("createRule", rule).await;
        let body = json!({ "title": "new", "when": ["never", ""] });
        let (status, res) = send(&env.app, None, "POST", RECORDS, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{rule}: {res}");
    }
    env.tdb.drop_db().await;
}
