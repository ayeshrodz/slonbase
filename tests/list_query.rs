//! Lists asked for in a request body (`POST .../query`, `POST .../aggregate`), and the logs
//! paged by cursor. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn call_as(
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

async fn posts(app: &Arc<App>, token: &str, list_rule: Value) {
    let (status, res) = call_as(
        app,
        Some(token),
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts",
            "fields": [{ "name": "title", "type": "text" }, { "name": "rank", "type": "number" }],
            "listRule": list_rule,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for (i, title) in ["a", "b", "c"].iter().enumerate() {
        let (status, res) = call_as(
            app,
            Some(token),
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": title, "rank": i })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
}

#[tokio::test]
async fn a_list_asked_for_in_a_body_is_the_list() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // the rule sees the request as the `GET` it stands for, with the body as its query
    posts(
        &app,
        &token,
        json!(r#"@request.method = "GET" && @request.query.key = "k""#),
    )
    .await;
    let uri = "/api/collections/posts/query";

    let (status, listed) = call_as(
        &app,
        None,
        "GET",
        "/api/collections/posts/records?key=k&filter=rank%3E0&sort=-rank&perPage=1&fields=title",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let body = json!({
        "key": "k", "filter": "rank>0", "sort": "-rank", "perPage": 1, "page": null,
        "fields": "title",
    });
    let (status, queried) = call_as(&app, None, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{queried}");
    assert_eq!(queried, listed);
    assert_eq!(queried["items"], json!([{ "title": "c" }]), "{queried}");
    assert_eq!(queried["totalItems"], 2);

    // cursors go from one form to the other
    let (_, first) = call_as(
        &app,
        None,
        "POST",
        uri,
        Some(json!({ "key": "k", "sort": "rank", "perPage": 2, "cursor": "", "skipTotal": true })),
    )
    .await;
    assert_eq!(first["totalItems"], -1, "{first}");
    let cursor = first["cursor"].as_str().unwrap();
    let (_, second) = call_as(
        &app,
        None,
        "GET",
        &format!("/api/collections/posts/records?key=k&sort=rank&perPage=2&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(second["items"][0]["title"], "c", "{second}");

    // a filter too long for an address
    let names: Vec<String> = (0..100)
        .map(|i| format!("title=\"{}{i}\"", "x".repeat(700)))
        .collect();
    let filter = format!("{} || rank=1", names.join(" || "));
    assert!(filter.len() > 64 * 1024);
    let (status, res) = call_as(
        &app,
        Some(&token),
        "POST",
        uri,
        Some(json!({ "filter": filter })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // the totals of a list
    let (_, listed) = call_as(
        &app,
        Some(&token),
        "GET",
        "/api/collections/posts/aggregate?aggregate=sum(rank)%20as%20total&filter=rank%3E1",
        None,
    )
    .await;
    let (status, queried) = call_as(
        &app,
        Some(&token),
        "POST",
        "/api/collections/posts/aggregate",
        Some(json!({ "aggregate": "sum(rank) as total", "filter": "rank>1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{queried}");
    assert_eq!(queried, listed);
    assert_eq!(queried["items"], json!([{ "total": 2 }]), "{queried}");
    let (_, picked) = call_as(
        &app,
        Some(&token),
        "POST",
        "/api/collections/posts/aggregate",
        Some(json!({ "aggregate": "sum(rank) as total", "fields": "items" })),
    )
    .await;
    assert_eq!(picked.as_object().unwrap().len(), 1, "{picked}");

    // what a body can't be
    for body in [json!({ "filter": ["rank>0"] }), json!({ "sort": {} })] {
        let (status, res) = call_as(&app, Some(&token), "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    }
    let (status, res) = call_as(
        &app,
        Some(&token),
        "POST",
        uri,
        Some(json!({ "filter": "x".repeat(1 << 20) })),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_list_asked_for_in_a_body_has_the_lists_access_and_limits() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    posts(&app, &token, Value::Null).await;
    let uri = "/api/collections/posts/query";
    let aggregate = "/api/collections/posts/aggregate";

    // a `null` rule: superusers only
    let (status, res) = call_as(&app, None, "POST", uri, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    // a viewer reads with it, by key too
    let (status, key) = call_as(
        &app,
        Some(&token),
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "reader", "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let key = key["key"].as_str().unwrap();
    for uri in [uri, aggregate] {
        let body = json!({ "aggregate": "count()" });
        let (status, res) = call_as(&app, Some(key), "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {res}");
    }

    // it counts against the list's limit, not against creating
    let (status, res) = call_as(
        &app,
        Some(&token),
        "PATCH",
        "/api/collections/posts",
        Some(json!({ "listRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call_as(
        &app,
        Some(&token),
        "PATCH",
        "/api/settings",
        Some(json!({
            "trustedProxy": { "headers": ["X-Forwarded-For"] },
            "rateLimits": { "enabled": true, "rules": [
                { "label": "posts:create", "duration": 60, "maxRequests": 1 },
                { "label": "posts:list", "duration": 60, "maxRequests": 2 },
            ] },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let guest = [("x-forwarded-for", "203.0.113.9")];
    let mut statuses = Vec::new();
    for (method, uri) in [
        ("POST", uri),
        ("GET", "/api/collections/posts/records"),
        ("POST", uri),
    ] {
        let (status, _) = request(&app, method, uri, &guest, None).await;
        statuses.push(status.as_u16());
    }
    assert_eq!(statuses, [200, 200, 429]);
    // a rule written for the `POST` itself applies too
    let (status, res) = call_as(
        &app,
        Some(&token),
        "PATCH",
        "/api/settings",
        Some(json!({ "rateLimits": { "rules": [
            { "label": "POST /api/collections/posts/query", "duration": 60, "maxRequests": 1 },
        ] } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let other = [("x-forwarded-for", "203.0.113.10")];
    let (status, _) = request(&app, "POST", uri, &other, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(&app, "POST", uri, &other, None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // parameters belong in the body: one in the address would be dropped
    // a rule for the bare path too, and one for every `POST` whichever rule comes first: it is
    // a further limit, so asking with a body is never a way round the list's
    let cases = [
        (
            json!([{ "label": "/api/collections/posts/query", "duration": 60, "maxRequests": 1 }]),
            [200, 429],
        ),
        (
            json!([
                { "label": "GET /api/", "duration": 60, "maxRequests": 100 },
                { "label": "POST /api/", "duration": 60, "maxRequests": 1 },
            ]),
            [200, 429],
        ),
        (
            json!([
                { "label": "POST /api/", "duration": 60, "maxRequests": 100 },
                { "label": "GET /api/", "duration": 60, "maxRequests": 1 },
            ]),
            [200, 429],
        ),
        // a rule for everything counts the request once
        (
            json!([{ "label": "/api/", "duration": 60, "maxRequests": 2 }]),
            [200, 200],
        ),
    ];
    for (i, (rules, expected)) in cases.into_iter().enumerate() {
        let (status, res) = call_as(
            &app,
            Some(&token),
            "PATCH",
            "/api/settings",
            Some(json!({ "rateLimits": { "rules": rules } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let ip = format!("203.0.113.{}", 20 + i);
        let client = [("x-forwarded-for", ip.as_str())];
        let mut statuses = Vec::new();
        for _ in 0..2 {
            let (status, _) = request(&app, "POST", uri, &client, None).await;
            statuses.push(status.as_u16());
        }
        assert_eq!(statuses, expected, "case {i}");
    }
    // only `filter` and `sort` are longer than an address could hold
    let long = "x".repeat(70_000);
    for name in ["fields", "expand", "groupBy", "perPage"] {
        let body = json!({ name: long });
        let (status, res) = call_as(&app, Some(&token), "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {res}");
        assert!(res["message"].as_str().unwrap().contains(name), "{res}");
    }
    let filter = format!("title != \"{long}\"");
    let body = json!({ "filter": filter });
    let (status, res) = call_as(&app, Some(&token), "POST", uri, Some(body)).await;
    assert_ne!(
        res["message"],
        json!("\"filter\" is at most 64 KB."),
        "{status}"
    );
    let (status, res) = call_as(
        &app,
        Some(&token),
        "POST",
        "/api/collections/posts/query?filter=rank%3E5",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn logs_are_paged_by_cursor() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let pool = tdb.pool();
    let add = async |id: &str, level: i32, data: Value| {
        pool.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO _slonbase.logs (id, level, message, data) VALUES ($1, $2, 'entry', $3)",
                &[&id, &level, &data],
            )
            .await
            .unwrap();
    };
    for i in 0..5 {
        // one without the value sorted by: NULLs come in a query of their own
        let data = if i == 2 { json!({}) } else { json!({ "n": i }) };
        add(&format!("entry{i}"), i, data).await;
    }
    let page = |query: String| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let uri = format!("/api/logs?filter=message='entry'&perPage=2&{query}");
            let (status, res) = call_as(&app, Some(&token), "GET", &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{res}");
            res
        }
    };
    let ids = |res: &Value| -> Vec<String> {
        res["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_string())
            .collect()
    };

    // newest first, and entries that arrive while reading don't shift the pages
    let first = page("cursor=".into()).await;
    assert_eq!(ids(&first), ["entry4", "entry3"]);
    assert_eq!(first["totalItems"], 5);
    add("later", 9, json!({})).await;
    let second = page(format!("cursor={}", first["cursor"].as_str().unwrap())).await;
    assert_eq!(ids(&second), ["entry2", "entry1"]);
    let third = page(format!("cursor={}", second["cursor"].as_str().unwrap())).await;
    assert_eq!(ids(&third), ["entry0"]);
    assert_eq!(third["cursor"], "");

    for sort in [
        "level",
        "-level",
        "data.n",
        "-data.n",
        "created,-level",
        "@rowid",
    ] {
        let uri = format!("/api/logs?filter=message='entry'&perPage=100&sort={sort}");
        let (_, whole) = call_as(&app, Some(&token), "GET", &uri, None).await;
        let mut read = Vec::new();
        let mut cursor = String::new();
        loop {
            let res = page(format!("sort={sort}&cursor={cursor}")).await;
            read.extend(ids(&res));
            cursor = res["cursor"].as_str().unwrap().to_string();
            if cursor.is_empty() {
                break;
            }
        }
        assert_eq!(read, ids(&whole), "{sort}");
    }

    // `fields` picks from the entries of a cursor's page, and keeps the cursor
    let picked = page("cursor=&fields=id".into()).await;
    assert_eq!(
        picked["items"],
        json!([{ "id": "later" }, { "id": "entry4" }])
    );
    assert!(!picked["cursor"].as_str().unwrap().is_empty(), "{picked}");

    // without it, the answer is as it was
    assert!(page("page=1".into()).await.get("cursor").is_none());
    let (status, res) = call_as(&app, Some(&token), "GET", "/api/logs?cursor=nonsense", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, _) = call_as(
        &app,
        Some(&token),
        "GET",
        "/api/logs?cursor=&sort=@random",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    tdb.drop_db().await;
}

/// Only the two list routes are reads: a route of an extension's own with such a path is what
/// it says, a `POST`.
#[cfg(feature = "js")]
#[tokio::test]
async fn an_extensions_post_route_of_that_shape_is_not_a_read() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks = tempfile::tempdir().unwrap();
    std::fs::write(
        hooks.path().join("main.pb.js"),
        r#"routerAdd("POST", "/api/collections/reports/query", (e) => e.json(200, { wrote: true }), $apis.requireSuperuserAuth());
           routerAdd("ANY", "/api/collections/anyway/query", (e) => e.json(200, {}));
           routerAdd("POST", "/api/collections/{name}/aggregate/{rest...}", (e) => e.json(200, {}));
           routerAdd("POST", "/api/collections/totals/{action}", (e) => e.json(200, {}));
           routerAdd("POST", "/api/collections/{collection}/{action}", (e) => e.json(200, {}));"#,
    )
    .unwrap();
    let mut extensions = slonbase::Extensions::default();
    let config = slonbase::config::HooksConfig {
        dir: hooks.path().to_path_buf(),
        ..Default::default()
    };
    slonbase::js::load(&config, &mut extensions).await.unwrap();
    // and routes added from Rust, one of them merged
    let answer = || axum::routing::post(|| async { "mine" });
    extensions.route("/api/collections/rusty/query", answer());
    extensions.merge(axum::Router::new().route("/api/collections/merged/aggregate", answer()));
    extensions.route("/api/collections/posts/query2", answer());
    extensions.route("/api/collections/named/query", answer());
    let (app, token, _dir) = ready_app_with(&tdb, extensions).await;
    let body = json!({ "name": "named", "fields": [] });
    let (status, named) = call_as(&app, Some(&token), "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{named}");
    let (status, key) = call_as(
        &app,
        Some(&token),
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "reader", "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let uri = "/api/collections/reports/query";
    let (status, res) = call_as(&app, key["key"].as_str(), "POST", uri, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");

    // which the dashboard's explanation says too: no list of `reports` there
    let ask = json!({ "method": "POST", "path": uri });
    let explain = "/api/settings/rate-limits/explain";
    let (status, res) = call_as(&app, Some(&token), "POST", explain, Some(ask)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let labels = res["labels"].to_string();
    assert!(!labels.contains("records"), "{labels}");
    // nor of a route for any method, or with a parameter
    for path in [
        "/api/collections/anyway/query",
        "/api/collections/totals/aggregate",
    ] {
        let ask = json!({ "method": "POST", "path": path });
        let (status, res) = call_as(&app, Some(&token), "POST", explain, Some(ask)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let labels = res["labels"].to_string();
        assert!(!labels.contains("GET "), "{path}: {labels}");
    }
    for path in [
        "/api/collections/rusty/query",
        "/api/collections/merged/aggregate",
        "/api/collections/named/query",
    ] {
        let ask = json!({ "method": "POST", "path": path });
        let (status, res) = call_as(&app, Some(&token), "POST", explain, Some(ask)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let labels = res["labels"].to_string();
        assert!(!labels.contains("GET "), "{path}: {labels}");
    }
    // (by its id the collection's path isn't the route's: the list takes it)
    let path = format!("/api/collections/{}/query", named["id"].as_str().unwrap());
    let ask = json!({ "method": "POST", "path": path });
    let (status, res) = call_as(&app, Some(&token), "POST", explain, Some(ask)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let labels = res["labels"].to_string();
    assert!(labels.contains("named/records"), "{labels}");
    // but the list's own route is taken before one with a parameter for the collection, so a
    // collection that doesn't exist is still asked of the list's route
    let ask = json!({ "method": "POST", "path": "/api/collections/missing/query" });
    let (status, res) = call_as(&app, Some(&token), "POST", explain, Some(ask)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let labels = res["labels"].to_string();
    assert!(labels.contains("missing/records"), "{labels}");
    // and its rate limit rules are still its own
    let (status, res) = call_as(
        &app,
        Some(&token),
        "PATCH",
        "/api/settings",
        Some(json!({
            "trustedProxy": { "headers": ["X-Forwarded-For"] },
            "rateLimits": { "enabled": true, "rules": [
                { "label": "POST /api/collections/reports/query", "duration": 60, "maxRequests": 1 },
            ] },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let guest = [("x-forwarded-for", "203.0.113.9")];
    let (status, _) = request(&app, "POST", uri, &guest, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = request(&app, "POST", uri, &guest, None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    tdb.drop_db().await;
}

/// A cursor holds the values the list is sorted by, so it can be longer than an address.
#[tokio::test]
async fn a_long_cursor_comes_back_in_the_body() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let collection = json!({
        "name": "pages",
        "fields": [{ "name": "body", "type": "editor" }],
    });
    let uri = "/api/collections";
    let (status, res) = call_as(&app, Some(&token), "POST", uri, Some(collection)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for letter in ["a", "b"] {
        let body = json!({ "body": letter.repeat(60_000) });
        let uri = "/api/collections/pages/records";
        let (status, res) = call_as(&app, Some(&token), "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let uri = "/api/collections/pages/query";
    let body = json!({ "sort": "body", "perPage": 1, "cursor": "" });
    let (status, first) = call_as(&app, Some(&token), "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let cursor = first["cursor"].as_str().unwrap();
    assert!(cursor.len() > 64 << 10);
    let body = json!({ "sort": "body", "perPage": 1, "cursor": cursor });
    let (status, second) = call_as(&app, Some(&token), "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{}", second["message"]);
    assert_ne!(second["items"][0]["id"], first["items"][0]["id"]);
    tdb.drop_db().await;
}

#[cfg(feature = "js")]
#[tokio::test]
async fn fields_cut_a_hooks_own_answer_to_a_posted_list() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks = tempfile::tempdir().unwrap();
    std::fs::write(
        hooks.path().join("main.pb.js"),
        r#"onRecordsListRequest((e) => {
            e.json(200, { items: [{ id: "x", title: "t", extra: "y" }] });
        }, "posts");"#,
    )
    .unwrap();
    let mut extensions = slonbase::Extensions::default();
    let config = slonbase::config::HooksConfig {
        dir: hooks.path().to_path_buf(),
        ..Default::default()
    };
    slonbase::js::load(&config, &mut extensions).await.unwrap();
    let (app, token, _dir) = ready_app_with(&tdb, extensions).await;
    posts(&app, &token, json!("")).await;
    let uri = "/api/collections/posts/query";
    let body = json!({ "fields": "items.id" });
    let (status, res) = call_as(&app, None, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res, json!({ "items": [{ "id": "x" }] }));
    let body = json!({ "fields": "x(" });
    let (status, res) = call_as(&app, None, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

/// Global middleware runs inside what bounds the body of a posted list and cuts its answer.
#[cfg(feature = "js")]
#[tokio::test]
async fn a_posted_list_is_bounded_and_cut_around_global_middleware() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks = tempfile::tempdir().unwrap();
    std::fs::write(
        hooks.path().join("main.pb.js"),
        r#"routerUse((e) => {
            if (e.request.header.get("X-Mine")) {
                return e.json(200, { id: "x", extra: "y" });
            }
            return e.next();
        });"#,
    )
    .unwrap();
    let mut extensions = slonbase::Extensions::default();
    let config = slonbase::config::HooksConfig {
        dir: hooks.path().to_path_buf(),
        ..Default::default()
    };
    slonbase::js::load(&config, &mut extensions).await.unwrap();
    let (app, token, _dir) = ready_app_with(&tdb, extensions).await;
    posts(&app, &token, json!("")).await;
    let mine = [("x-mine", "1")];
    for uri in [
        "/api/collections/posts/query",
        "/api/collections/posts/aggregate",
    ] {
        let body = Some(json!({ "fields": "id" }));
        let (status, res) = request(&app, "POST", uri, &mine, body).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {res}");
        assert_eq!(res, json!({ "id": "x" }), "{uri}");
        let body = Some(json!({ "filter": "x".repeat(2 << 20) }));
        let (status, res) = request(&app, "POST", uri, &mine, body).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{uri}: {res}");
    }
    tdb.drop_db().await;
}

/// A route an extension already has where a list is asked for in a body keeps its place: the
/// server starts, the route answers, and it is the `POST` it says, not a read.
#[tokio::test]
async fn an_extensions_route_keeps_the_place_of_a_posted_list() {
    use axum::routing::{MethodRouter, any, post};
    let mine = || async { "mine" };
    let cases: [(&str, MethodRouter<Arc<App>>); 5] = [
        ("/api/collections/{collection}/query", post(mine)),
        ("/api/collections/{name}/query", post(mine)),
        ("/api/collections/{collection}/query", any(mine)),
        ("/api/collections/{collection}/aggregate", post(mine)),
        ("/api/collections/{collection}/aggregate", any(mine)),
    ];
    for (route, handler) in cases {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let mut extensions = slonbase::Extensions::default();
        extensions.route(route, handler);
        let (app, token, _dir) = ready_app_with(&tdb, extensions).await;
        posts(&app, &token, json!("")).await;
        let (ours, other) = match route.ends_with("/query") {
            true => ("query", "aggregate"),
            false => ("aggregate", "query"),
        };
        let uri = format!("/api/collections/posts/{ours}");

        // the route's own answer, to a body of any size and with any `fields`
        let body = json!({ "fields": "id,(", "key": "x".repeat(2 << 20) });
        let (status, res) = call_as(&app, Some(&token), "POST", &uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{route}: {res}");
        assert!(res.get("items").is_none(), "{route}: {res}");

        // a write, as it was: not for a viewer's key
        let key = json!({ "name": "reader", "role": "viewer" });
        let (status, key) = call_as(&app, Some(&token), "POST", "/api/team/keys", Some(key)).await;
        assert_eq!(status, StatusCode::OK, "{key}");
        let (status, res) = call_as(&app, key["key"].as_str(), "POST", &uri, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{route}: {res}");

        let ask = json!({ "method": "POST", "path": uri });
        let explain = "/api/settings/rate-limits/explain";
        let (status, res) = call_as(&app, Some(&token), "POST", explain, Some(ask)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let labels = res["labels"].to_string();
        assert!(!labels.contains("GET "), "{route}: {labels}");

        // the other list asked for in a body is still there, and still a read
        let uri = format!("/api/collections/posts/{other}");
        let body = (other == "aggregate").then(|| json!({ "aggregate": "count()" }));
        let (status, res) = call_as(&app, key["key"].as_str(), "POST", &uri, body).await;
        assert_eq!(status, StatusCode::OK, "{route}: {res}");
        tdb.drop_db().await;
    }
}

/// An extension's route for another method there doesn't stop the server either.
#[tokio::test]
async fn an_extensions_get_route_there_lets_the_server_start() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut extensions = slonbase::Extensions::default();
    let mine = || axum::routing::get(|| async { "mine" });
    extensions.route("/api/collections/{name}/query", mine());
    // (nor does a route naming an odd collection hide one with a parameter there)
    let post = || axum::routing::post(|| async { "mine" });
    extensions.route("/api/collections/~probe~/aggregate", post());
    extensions.route("/api/collections/{collection}/aggregate", post());
    let (app, token, _dir) = ready_app_with(&tdb, extensions).await;
    posts(&app, &token, json!("")).await;
    let uri = "/api/collections/posts/aggregate";
    let body = json!({});
    let (status, res) = call_as(&app, Some(&token), "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res.get("items").is_none(), "{res}");
    tdb.drop_db().await;
}
