//! The `json*()` filter functions, and sorting by JSON and relation paths.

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

async fn create(app: &Arc<App>, token: &str, uri: &str, body: Value) -> Value {
    let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// The `name` of each record the list request returns, in order.
fn names(res: &Value) -> Vec<&str> {
    res["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{res}"))
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect()
}

/// Items with a JSON field, owned by people of whom one is only listed to superusers.
async fn seed(app: &Arc<App>, token: &str) {
    let people = create(
        app,
        token,
        "/api/collections",
        json!({
            "name": "people",
            "listRule": "public = true",
            "fields": [{ "name": "name", "type": "text" }, { "name": "public", "type": "bool" }],
        }),
    )
    .await;
    create(
        app,
        token,
        "/api/collections",
        json!({
            "name": "items",
            "listRule": "",
            "fields": [
                { "name": "name", "type": "text" },
                { "name": "meta", "type": "json" },
                { "name": "private", "type": "json", "hidden": true },
                { "name": "labels", "type": "select", "values": ["a", "b"], "maxSelect": 2 },
                { "name": "owner", "type": "relation", "collectionId": people["id"], "maxSelect": 1 },
                { "name": "fans", "type": "relation", "collectionId": people["id"], "maxSelect": 3 },
            ],
        }),
    )
    .await;
    let mut owners = Vec::new();
    for (name, public) in [("zed", true), ("amy", true), ("bob", false)] {
        let person = create(
            app,
            token,
            "/api/collections/people/records",
            json!({ "name": name, "public": public }),
        )
        .await;
        owners.push(person["id"].clone());
    }
    for (name, meta, labels, owner) in [
        (
            "ten",
            json!({ "price": 10, "tags": ["x"] }),
            json!(["a"]),
            &owners[0],
        ),
        (
            "nine",
            json!({ "price": 9, "tags": ["x", "y"] }),
            json!(["a", "b"]),
            &owners[1],
        ),
        (
            "hundred",
            json!({ "price": 100, "tags": [] }),
            json!(["b"]),
            &owners[2],
        ),
        ("none", json!(null), json!([]), &json!("")),
    ] {
        create(
            app,
            token,
            "/api/collections/items/records",
            json!({ "name": name, "meta": meta, "labels": labels, "owner": owner }),
        )
        .await;
    }
}

#[tokio::test]
async fn json_functions_filter_records() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    for (filter, expected) in [
        (
            r#"jsonContains(meta, '{"tags":["y"]}') = true"#,
            vec!["nine"],
        ),
        (
            r#"true = jsonContains(meta.tags, '"x"')"#,
            vec!["ten", "nine"],
        ),
        (
            r#"jsonContains(meta, '{"price":10}') = false"#,
            vec!["nine", "hundred", "none"],
        ),
        (
            r#"jsonContains(meta.price, 9) != true"#,
            vec!["ten", "hundred", "none"],
        ),
        (r#"jsonContains(labels, '["a","b"]') = true"#, vec!["nine"]),
        (
            "jsonPath(meta, '$.price ? (@ > 9)') = true",
            vec!["ten", "hundred"],
        ),
        (
            "jsonPath(meta, '$.tags[*] ? (@ == \"y\")') = false",
            vec!["ten", "hundred", "none"],
        ),
        (
            "jsonType(meta.tags) = 'array'",
            vec!["ten", "nine", "hundred"],
        ),
        ("jsonType(meta.tags) = ''", vec!["none"]),
        ("jsonType(meta) = 'null'", vec!["none"]),
    ] {
        let uri = format!(
            "/api/collections/items/records?sort=@rowid&filter={}",
            encode(filter)
        );
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::OK, "{filter}: {res}");
        assert_eq!(names(&res), expected, "{filter}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn bad_json_functions_are_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    for filter in [
        "jsonContains(meta, 'nope') = true",
        "jsonContains(name, '\"x\"') = true",
        "jsonContains(private, '1') = true",
        "jsonContains(owner.name, '1') = true",
        "jsonContains(meta, meta) = true",
        "jsonPath(meta, '$.a ?? (') = true",
        "jsonPath(meta, '@.a') = true",
        "jsonPath(meta, '$other') = true",
        // PostgreSQL's text can't hold U+0000
        r#"jsonContains(meta, '"\u0000"') = true"#,
        r#"jsonContains(meta, '{"tags":["\u0000"]}') = true"#,
        r#"jsonContains(meta, '{"\u0000":1}') = true"#,
        r#"jsonPath(meta, '$.tags[*] ? (@ == "\u0000")') = true"#,
        r#"jsonPath(meta, '$.tags[*] ? (@ == "\x00")') = true"#,
    ] {
        let uri = format!("/api/collections/items/records?filter={}", encode(filter));
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{filter}: {res}");
    }
    // a client's regular expression, however the keyword is spelled
    for keyword in [
        "like_regex",
        "LIKE_REGEX",
        "Like_Regex",
        r"like\u005Fregex",
        r"like\u{5f}regex",
        r"like\x5fregex",
        r"like\_regex",
        r"\u006cike_regex",
    ] {
        let filter = format!("jsonPath(meta, '$.tags[*] ? (@ {keyword} \"^y\")') = true");
        let uri = format!("/api/collections/items/records?filter={}", encode(&filter));
        let (status, res) = request(&app, "GET", &uri, &[], None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{filter}: {res}");
        assert!(res.to_string().contains("like_regex"), "{filter}: {res}");
    }

    // a rule with a path PostgreSQL can't read isn't saved; a regular expression may be
    let uri = "/api/collections/items";
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        uri,
        Some(json!({ "listRule": "jsonPath(meta, '$.a ?? (') = true" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res.to_string().contains("jsonPath()"), "{res}");
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        uri,
        Some(json!({ "listRule": "jsonPath(meta, '$.tags[*] ? (@ like_regex \"^y\")') = true" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, res) = request(&app, "GET", "/api/collections/items/records", &[], None).await;
    assert_eq!(names(&res), ["nine"]);
    tdb.drop_db().await;
}

#[tokio::test]
async fn other_positionless_errors_stay_internal() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    seed(&app, &token).await;
    // a syntax error and a regular expression error without a position, which aren't about a
    // jsonPath()
    for (name, column) in [
        (
            "tsquery",
            "to_tsquery(CASE WHEN name = 'nine' THEN '&' ELSE 'a' END)::text",
        ),
        (
            "regex",
            "(name ~ CASE WHEN name = 'nine' THEN '(' ELSE 'a' END)::text",
        ),
    ] {
        create(
            &app,
            &token,
            "/api/collections",
            json!({
                "name": name,
                "type": "view",
                "viewQuery": format!("SELECT id, {column} AS q FROM items"),
            }),
        )
        .await;
        let uri = format!("/api/collections/{name}/records");
        let (status, res) = admin(&app, &token, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{name}: {res}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn records_sort_by_json_and_relation_paths() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    let list = |sort: &str| format!("/api/collections/items/records?sort={}", encode(sort));

    // numbers as numbers, missing values first
    for (sort, expected) in [
        ("meta.price", ["none", "nine", "ten", "hundred"]),
        ("-meta.price", ["hundred", "ten", "nine", "none"]),
        // whole values in PostgreSQL's JSON order
        ("meta", ["none", "hundred", "ten", "nine"]),
        ("owner.name,name", ["none", "nine", "hundred", "ten"]),
        ("-owner.name", ["ten", "hundred", "nine", "none"]),
    ] {
        let (status, res) = admin(&app, &token, "GET", &list(sort), None).await;
        assert_eq!(status, StatusCode::OK, "{sort}: {res}");
        assert_eq!(names(&res), expected, "{sort}");
    }

    // a client sorts only by what it could list: the owner it can't see counts as none
    let (status, res) = request(&app, "GET", &list("owner.name,name"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(names(&res), ["hundred", "none", "nine", "ten"]);
    // with a total, whose query takes none of the sort's parameters
    let (status, res) = request(
        &app,
        "GET",
        &format!("{}&filter={}", list("-owner.name"), encode("name != 'x'")),
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 4);

    for sort in ["fans.name", "private.x", "owner.nope", "name.x"] {
        let (status, res) = request(&app, "GET", &list(sort), &[], None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{sort}: {res}");
    }

    // the collections list sorts by paths too, though its fields have none
    let uri = format!(
        "/api/collections?filter={}&sort=-name",
        encode("name = 'items' || name = 'people'")
    );
    let (status, res) = admin(&app, &token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(names(&res), ["people", "items"]);
    let (status, res) = admin(&app, &token, "GET", "/api/collections?sort=name.x", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}
