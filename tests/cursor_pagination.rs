//! `?cursor=` on record lists.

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

fn ids(res: &Value) -> Vec<String> {
    res["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{res}"))
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

/// Posts with repeated, empty and missing values to sort by, and an index on one of them.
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
            "name": "posts",
            "listRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "views", "type": "number" },
                { "name": "due", "type": "date" },
                { "name": "meta", "type": "json" },
                { "name": "author", "type": "relation", "collectionId": people["id"], "maxSelect": 1 },
            ],
            "indexes": ["CREATE INDEX posts_search ON posts USING gin (fts('simple', title))"],
        }),
    )
    .await;
    let mut authors = vec![json!("")];
    for (name, public) in [("ann", true), ("bo", false)] {
        let person = create(
            app,
            token,
            "/api/collections/people/records",
            json!({ "name": name, "public": public }),
        )
        .await;
        authors.push(person["id"].clone());
    }
    for i in 0..11 {
        let due = if i % 3 == 0 {
            String::new()
        } else {
            format!("2026-0{}-01 10:00:00.123Z", 1 + i % 2)
        };
        let meta = match i % 4 {
            0 => json!(null),
            1 => json!({ "rank": 10 }),
            2 => json!({ "rank": 9 }),
            _ => json!({}),
        };
        create(
            app,
            token,
            "/api/collections/posts/records",
            json!({
                "title": format!("post {} {}", ["b", "a", "B"][i % 3], "post ".repeat(i % 2)),
                "views": i % 4,
                "due": due,
                "meta": meta,
                "author": authors[i % 3],
            }),
        )
        .await;
    }
}

/// Every page of the list through cursors, checking the size of each.
async fn walk(app: &Arc<App>, token: Option<&str>, query: &str, per_page: usize) -> Vec<String> {
    let mut found = Vec::new();
    let mut cursor = String::new();
    loop {
        let uri =
            format!("/api/collections/posts/records?{query}&perPage={per_page}&cursor={cursor}");
        let (status, res) = match token {
            Some(token) => admin(app, token, "GET", &uri, None).await,
            None => request(app, "GET", &uri, &[], None).await,
        };
        assert_eq!(status, StatusCode::OK, "{uri}: {res}");
        let page = ids(&res);
        cursor = res["cursor"].as_str().unwrap().to_string();
        assert!(page.len() == per_page || cursor.is_empty(), "{uri}: {res}");
        found.extend(page);
        assert!(found.len() <= 100, "the pages don't end: {uri}");
        if cursor.is_empty() {
            return found;
        }
    }
}

#[tokio::test]
async fn pages_by_cursor_list_what_one_list_does() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    let sorts = [
        "",
        "-@rowid",
        "title",
        "-title",
        "views,-title",
        "-views,title",
        "due",
        "-due",
        "due,-views",
        "meta",
        "-meta",
        "meta.rank",
        "-meta.rank,title",
        "author.name",
        "-author.name,views",
        "id",
    ];
    let filter = format!("filter={}", encode("fts('title', 'post') = true"));
    let cases = sorts.iter().map(|s| format!("sort={}", encode(s))).chain([
        format!("{filter}&sort=-%40rank"),
        // the answer that goes through expand and `fields`
        "sort=-views&expand=author".to_string(),
        "sort=due&fields=id".to_string(),
    ]);
    for query in cases {
        for caller in [Some(token.as_str()), None] {
            let uri = format!("/api/collections/posts/records?{query}&perPage=500");
            let (status, res) = match caller {
                Some(token) => admin(&app, token, "GET", &uri, None).await,
                None => request(&app, "GET", &uri, &[], None).await,
            };
            assert_eq!(status, StatusCode::OK, "{uri}: {res}");
            assert!(res.get("cursor").is_none(), "{res}");
            let expected = ids(&res);
            assert_eq!(expected.len(), 11);
            for per_page in [1, 3] {
                assert_eq!(
                    walk(&app, caller, &query, per_page).await,
                    expected,
                    "{query} {per_page} {}",
                    caller.is_some()
                );
            }
        }
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_cursor_keeps_its_place_and_opens_nothing_else() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    seed(&app, &token).await;
    let list = |query: &str| format!("/api/collections/posts/records?{query}");
    let (_, all) = admin(&app, &token, "GET", &list("sort=-%40rowid"), None).await;
    let all = ids(&all);

    let (_, first) = admin(
        &app,
        &token,
        "GET",
        &list("sort=-%40rowid&perPage=4&cursor="),
        None,
    )
    .await;
    assert_eq!(ids(&first), all[..4]);
    assert_eq!(first["totalItems"], 11);
    let cursor = first["cursor"].as_str().unwrap().to_string();

    // a new record before the page and the removal of the one it ended with move nothing
    create(
        &app,
        &token,
        "/api/collections/posts/records",
        json!({ "title": "new" }),
    )
    .await;
    let uri = format!("/api/collections/posts/records/{}", all[3]);
    let (status, _) = admin(&app, &token, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let query = format!("sort=-%40rowid&perPage=4&skipTotal=1&page=3&cursor={cursor}");
    let (status, second) = admin(&app, &token, "GET", &list(&query), None).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(ids(&second), all[4..8]);
    assert_eq!(second["page"], 1);

    // another sort, another collection, an altered or made-up cursor
    let mut altered = cursor.clone().into_bytes();
    let middle = altered.len() / 2;
    altered[middle] = if altered[middle] == b'A' { b'B' } else { b'A' };
    let altered = String::from_utf8(altered).unwrap();
    for uri in [
        list(&format!("sort=title&cursor={cursor}")),
        format!("/api/collections/people/records?sort=-%40rowid&cursor={cursor}"),
        list(&format!("sort=-%40rowid&cursor={altered}")),
        list("sort=-%40rowid&cursor=bm90IGEgY3Vyc29y"),
        list("sort=-%40rowid&cursor=%25"),
        list("sort=%40random&cursor="),
    ] {
        let (status, res) = admin(&app, &token, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {res}");
    }

    // the last page says so
    let (_, res) = admin(&app, &token, "GET", &list("perPage=50&cursor="), None).await;
    assert_eq!(res["cursor"], "");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_view_pages_by_cursor() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    seed(&app, &token).await;
    create(
        &app,
        &token,
        "/api/collections",
        json!({
            "name": "shown",
            "type": "view",
            "viewQuery": "SELECT id, views, due FROM posts",
        }),
    )
    .await;
    for sort in ["", "due", "-views,due"] {
        let base = format!("/api/collections/shown/records?sort={}", encode(sort));
        let (_, all) = admin(&app, &token, "GET", &base, None).await;
        let mut found = Vec::new();
        let mut cursor = String::new();
        loop {
            let uri = format!("{base}&perPage=2&cursor={cursor}");
            let (status, res) = admin(&app, &token, "GET", &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {res}");
            found.extend(ids(&res));
            cursor = res["cursor"].as_str().unwrap().to_string();
            if cursor.is_empty() {
                break;
            }
        }
        assert_eq!(found, ids(&all), "{sort}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_superusers_cursor_doesnt_open_for_a_guest() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // a superuser's `sort=email` orders by every email, a guest's only by the visible ones
    create(
        &app,
        &token,
        "/api/collections",
        json!({ "name": "members", "type": "auth", "listRule": "", "createRule": "" }),
    )
    .await;
    for (i, visible) in [(0, true), (1, false), (2, true)] {
        let (status, res) = request(
            &app,
            "POST",
            "/api/collections/members/records",
            &[],
            Some(json!({
                "email": format!("m{i}@example.com"), "password": "password123",
                "passwordConfirm": "password123", "emailVisibility": visible,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let uri = "/api/collections/members/records?sort=email&perPage=1&cursor=";
    let (status, res) = admin(&app, &token, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let cursor = res["cursor"].as_str().unwrap();
    assert!(!cursor.is_empty(), "{res}");

    let uri = format!("{uri}{cursor}");
    let (status, res) = request(&app, "GET", &uri, &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    // and the superuser's own goes on
    let (status, res) = admin(&app, &token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_cursor_opens_only_for_the_caller_who_made_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // each member lists only their own notes, so a cursor holds a title the others can't see
    let members = create(
        &app,
        &token,
        "/api/collections",
        json!({ "name": "members", "type": "auth", "listRule": "", "createRule": "" }),
    )
    .await;
    create(
        &app,
        &token,
        "/api/collections",
        json!({
            "name": "notes",
            "listRule": "owner = @request.auth.id",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "owner", "type": "relation", "collectionId": members["id"], "maxSelect": 1 },
            ],
        }),
    )
    .await;
    let mut tokens = Vec::new();
    for name in ["a", "b"] {
        let email = format!("{name}@example.com");
        let body = json!({
            "email": email, "password": "password123", "passwordConfirm": "password123",
        });
        let (status, member) = request(
            &app,
            "POST",
            "/api/collections/members/records",
            &[],
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{member}");
        for i in 0..3 {
            create(
                &app,
                &token,
                "/api/collections/notes/records",
                json!({ "title": format!("{name}{i}"), "owner": member["id"] }),
            )
            .await;
        }
        let (status, res) = request(
            &app,
            "POST",
            "/api/collections/members/auth-with-password",
            &[],
            Some(json!({ "identity": email, "password": "password123" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        tokens.push(res["token"].as_str().unwrap().to_string());
    }
    let uri = "/api/collections/notes/records?sort=title&perPage=1&cursor=";
    let (status, res) = admin(&app, &tokens[0], "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let cursor = res["cursor"].as_str().unwrap();
    assert!(!cursor.is_empty(), "{res}");

    let uri = format!("{uri}{cursor}");
    let (status, res) = admin(&app, &tokens[1], "GET", &uri, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, res) = request(&app, "GET", &uri, &[], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    // and its maker's goes on
    let (status, res) = admin(&app, &tokens[0], "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["items"][0]["title"], "a1", "{res}");
    tdb.drop_db().await;
}
