//! Full-text indexes, the `fts()` filter function and `sort=@rank`.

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

fn encode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn titles(res: &Value) -> Vec<&str> {
    res["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{res}"))
        .iter()
        .map(|r| r["title"].as_str().unwrap())
        .collect()
}

fn posts(indexes: Value) -> Value {
    json!({
        "name": "posts",
        "listRule": "",
        "fields": [
            { "name": "title", "type": "text" },
            { "name": "body", "type": "editor" },
            { "name": "notes", "type": "text", "hidden": true },
            { "name": "views", "type": "number" },
        ],
        "indexes": indexes,
    })
}

async fn seed(app: &Arc<App>, token: &str) {
    let indexes = json!([
        "CREATE INDEX posts_search ON posts USING gin (fts('english', title, body))",
        "CREATE INDEX posts_notes ON posts USING gin (fts('simple', notes))",
    ]);
    let (status, res) = admin(app, token, "POST", "/api/collections", Some(posts(indexes))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        res["indexes"][0],
        "CREATE INDEX `posts_search` ON `posts` USING gin (fts('english', `title`, `body`))"
    );
    for (title, body, notes) in [
        ("Running a bakery", "<p>Bread and ovens.</p>", "draft"),
        (
            "Gardening",
            "<p>A garden for those who run out of time.</p>",
            "",
        ),
        ("Ovens", "<p>Nothing here about shoes.</p>", "secret"),
    ] {
        let (status, res) = admin(
            app,
            token,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": title, "body": body, "notes": notes })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
}

#[tokio::test]
async fn records_are_searched_and_ranked() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    let list = |filter: &str, sort: &str| {
        format!(
            "/api/collections/posts/records?filter={}&sort={}",
            encode(filter),
            encode(sort)
        )
    };
    for (filter, expected) in [
        // words are stemmed, and tags are not words
        (
            "fts('title,body', 'runs') = true",
            vec!["Gardening", "Running a bakery"],
        ),
        (
            "fts('body, title', 'oven') = true",
            vec!["Ovens", "Running a bakery"],
        ),
        ("fts('title,body', 'p') = true", vec![]),
        // the syntax of a web search, which never fails
        ("fts('title,body', 'oven -bread') = true", vec!["Ovens"]),
        (
            "fts('title,body', '\"run out of time\"') = true",
            vec!["Gardening"],
        ),
        ("fts('title,body', '((&!') = true", vec![]),
        ("fts('title,body', 'oven') = false", vec!["Gardening"]),
    ] {
        let (status, res) = request(&app, "GET", &list(filter, "title"), &[], None).await;
        assert_eq!(status, StatusCode::OK, "{filter}: {res}");
        assert_eq!(titles(&res), expected, "{filter}");
    }

    // a word of the title outweighs one of the body
    let filter = "fts('title,body', 'oven') = true";
    for (sort, expected) in [
        ("-@rank", ["Ovens", "Running a bakery"]),
        ("@rank", ["Running a bakery", "Ovens"]),
    ] {
        let (status, res) = request(&app, "GET", &list(filter, sort), &[], None).await;
        assert_eq!(status, StatusCode::OK, "{sort}: {res}");
        assert_eq!(titles(&res), expected, "{sort}");
        assert_eq!(res["totalItems"], 2);
    }

    // a hidden field is searched by superusers only
    let hidden = list("fts('notes', 'secret') = true", "title");
    let (status, res) = admin(&app, &token, "GET", &hidden, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(titles(&res), ["Ovens"]);
    for (filter, sort) in [
        ("fts('notes', 'secret') = true", "title"),
        ("fts('title', 'oven') = true", "title"),
        ("fts('title,body') = true", "title"),
        ("fts(title, 'oven') = true", "title"),
        ("title != ''", "-@rank"),
    ] {
        let (status, res) = request(&app, "GET", &list(filter, sort), &[], None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{filter} {sort}: {res}");
    }

    // the index is what serves the search
    let registry = app.core().unwrap().registry();
    let collection = registry.get("posts").unwrap().clone();
    let db = tdb.pool().get().await.unwrap();
    db.batch_execute("SET enable_seqscan = off").await.unwrap();
    let mut request_info = RequestInfo::new("GET");
    request_info.registry = Some(registry.clone());
    let scope = Scope {
        collection: &collection,
        alias: "t",
        request: &request_info,
        allow_hidden: true,
    };
    let mut params = Params::default();
    let condition = to_sql("fts('title,body', 'oven') = true", &scope, &mut params).unwrap();
    let plan: Vec<String> = db
        .query_typed(
            &format!("EXPLAIN SELECT 1 FROM slonbase.posts t WHERE {condition}"),
            &params.typed(),
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(plan.join("\n").contains("posts_search"), "{plan:?}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn searches_through_the_service_and_automations_are_ranked() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    let core = app.core().unwrap();

    // the words come as a parameter, which the sort reads too
    let mut params = serde_json::Map::new();
    params.insert("q".into(), json!("oven"));
    let filter = "fts('title,body', {:q}) = true";
    for (sort, expected) in [
        ("-@rank", ["Ovens", "Running a bakery"]),
        ("@rank", ["Running a bakery", "Ovens"]),
    ] {
        let records = core
            .find_records_by_filter("posts", filter, sort, 0, 0, &params)
            .await
            .unwrap();
        let found: Vec<&str> = records
            .iter()
            .map(|r| r["title"].as_str().unwrap())
            .collect();
        assert_eq!(found, expected, "{sort}");
    }
    assert!(
        core.find_records_by_filter("posts", "title != ''", "-@rank", 0, 0, &params)
            .await
            .is_err()
    );

    // an automation's sort is checked against its filter, with the parameters filled in
    for (filter, status) in [
        (filter, StatusCode::OK),
        ("title != {:q}", StatusCode::BAD_REQUEST),
    ] {
        let automation = json!({
            "name": "Search", "expression": "0 0 29 2 *", "type": "steps",
            "config": { "steps": [{ "name": "found", "type": "query", "config": {
                "collection": "posts", "filter": filter, "params": { "q": "oven" },
                "sort": "-@rank" } }] },
        });
        let (got, res) = admin(&app, &token, "POST", "/api/automations", Some(automation)).await;
        assert_eq!(got, status, "{filter}: {res}");
        if status == StatusCode::BAD_REQUEST {
            assert!(
                res.pointer("/data/config/steps/0/config/sort").is_some(),
                "{res}"
            );
        }
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn full_text_indexes_that_cannot_work_are_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for index in [
        "CREATE INDEX i ON posts (fts('english', title))",
        "CREATE INDEX i ON posts USING gin (fts('english', title), body)",
        "CREATE INDEX i ON posts USING gin (fts(title))",
        "CREATE INDEX i ON posts USING gin (fts('english'))",
        "CREATE INDEX i ON posts USING gin (fts('english'', 1', title))",
        "CREATE INDEX i ON posts USING gin (fts('english', title, title))",
        "CREATE INDEX i ON posts USING gin (fts('english', views))",
        "CREATE INDEX i ON posts USING gin (fts('english', missing))",
        "CREATE INDEX i ON posts USING gin (fts('klingon', title))",
        // a search doesn't repeat the condition, so it couldn't use the index
        "CREATE INDEX i ON posts USING gin (fts('english', title)) WHERE views > 0",
    ] {
        let (status, res) = admin(
            &app,
            &token,
            "POST",
            "/api/collections",
            Some(posts(json!([index]))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{index}: {res}");
    }
    // fts() finds an index by its fields, so a second one over them would never be searched
    let twice = posts(json!([
        "CREATE INDEX i ON posts USING gin (fts('english', title, body))",
        "CREATE INDEX j ON posts USING gin (fts('french', body, Title))",
    ]));
    // a search would reveal what the API never returns
    let mut password = posts(json!([
        "CREATE INDEX i ON posts USING gin (fts('english', title, pin))"
    ]));
    password["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "pin", "type": "password" }));
    let members = |field: &str| {
        json!({
            "name": "members",
            "type": "auth",
            "indexes": [format!("CREATE INDEX i ON members USING gin (fts('english', {field}))")],
        })
    };
    for body in [twice, password, members("email"), members("tokenKey")] {
        let (status, res) =
            admin(&app, &token, "POST", "/api/collections", Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {res}");
        assert!(res["data"]["indexes"].is_object(), "{body}: {res}");
    }
    // a rule that searches needs the index to stay
    let mut body = posts(json!([
        "CREATE INDEX i ON posts USING gin (fts('english', title))"
    ]));
    body["listRule"] = json!("fts('title', 'public') = true");
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/posts",
        Some(json!({ "indexes": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}
