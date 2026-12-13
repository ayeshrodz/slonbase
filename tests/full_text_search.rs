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
