//! `@collection` lookups in filters and rules. See `setup_flow.rs` for how to point the
//! tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn call(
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

fn q(filter: &str) -> String {
    form_urlencoded::byte_serialize(filter.as_bytes()).collect()
}

async fn titles(app: &Arc<App>, token: Option<&str>, query: &str) -> (StatusCode, Vec<String>) {
    let (status, list) = call(
        app,
        token,
        "GET",
        &format!("/api/collections/posts/records?sort=title&{query}"),
        None,
    )
    .await;
    let items = list["items"].as_array().cloned().unwrap_or_default();
    (
        status,
        items
            .iter()
            .map(|r| r["title"].as_str().unwrap_or_default().to_string())
            .collect(),
    )
}

#[tokio::test]
async fn collection_lookups() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let admin = Some(token.as_str());
    for body in [
        json!({ "id": "pbc_posts000001", "name": "posts", "listRule": null, "viewRule": "", "createRule": "", "fields": [{ "name": "title", "type": "text" }] }),
        json!({ "name": "members", "createRule": "", "fields": [
            { "name": "post", "type": "relation", "collectionId": "pbc_posts000001", "maxSelect": 1 },
            { "name": "user", "type": "text" },
        ] }),
        json!({ "name": "empty", "fields": [{ "name": "name", "type": "text" }] }),
    ] {
        let (status, res) = call(&app, admin, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let mut ids = Vec::new();
    for title in ["p1", "p2", "p3"] {
        let (_, post) = call(
            &app,
            None,
            "POST",
            "/api/collections/posts/records",
            Some(json!({ "title": title })),
        )
        .await;
        ids.push(post["id"].as_str().unwrap().to_string());
    }
    for (post, user) in [(&ids[0], "ann"), (&ids[1], "bob")] {
        let (status, res) = call(
            &app,
            None,
            "POST",
            "/api/collections/members/records",
            Some(json!({ "post": post, "user": user })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    // references to the same collection share a row
    let (status, t) = titles(
        &app,
        admin,
        &format!(
            "filter={}",
            q("@collection.members.post = id && @collection.members.user = 'ann'")
        ),
    )
    .await;
    assert_eq!((status, t), (StatusCode::OK, vec!["p1".to_string()]));
    // aliases are independent rows
    let (_, t) = titles(
        &app,
        admin,
        &format!(
            "filter={}",
            q("@collection.members:a.post = id && @collection.members:b.user = 'bob'")
        ),
    )
    .await;
    assert_eq!(t, vec!["p1", "p2"]);
    // relation paths from a lookup
    let (_, t) = titles(
        &app,
        admin,
        &format!(
            "filter={}",
            q("@collection.members.post.title = title && @collection.members.user = 'bob'")
        ),
    )
    .await;
    assert_eq!(t, vec!["p2"]);
    // other conditions still work when nothing matches, or the lookup collection is empty
    let (_, t) = titles(
        &app,
        admin,
        &format!(
            "filter={}",
            q("title = 'p3' || @collection.members.user = 'nobody'")
        ),
    )
    .await;
    assert_eq!(t, vec!["p3"]);
    let (_, t) = titles(
        &app,
        admin,
        &format!(
            "filter={}",
            q("title = 'p3' || @collection.empty.name = 'x'")
        ),
    )
    .await;
    assert_eq!(t, vec!["p3"]);

    // in API rules
    let (status, res) = call(&app, admin, "PATCH", "/api/collections/posts", Some(json!({
        "listRule": "@collection.members.post = id && @collection.members.user = @request.query.u",
    }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, t) = titles(&app, None, "u=bob").await;
    assert_eq!(t, vec!["p2"]);
    let (_, t) = titles(&app, None, "u=zed").await;
    assert!(t.is_empty());

    // unknown collections and fields
    let (status, _) = titles(
        &app,
        admin,
        &format!("filter={}", q("@collection.nope.x = 1")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, res) = call(
        &app,
        admin,
        "PATCH",
        "/api/collections/posts",
        Some(json!({ "listRule": "@collection.members.nope = 1" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");

    drop(app);
    tdb.drop_db().await;
}

/// Each `@collection` alias a client's filter names is another join, with no condition on a
/// collection anyone may list: a client gets two, the superuser's rules more.
#[tokio::test]
async fn a_client_filter_joins_only_a_few_collections() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let admin = Some(token.as_str());
    let (status, res) = call(
        &app,
        admin,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "posts", "listRule": "", "viewRule": "", "createRule": "",
            "fields": [{ "name": "title", "type": "text" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let filter = |n: usize| {
        (1..=n)
            .map(|i| format!("@collection.posts:a{i}.title != \"x\""))
            .collect::<Vec<_>>()
            .join(" && ")
    };
    let uri = |n: usize| format!("/api/collections/posts/records?filter={}", q(&filter(n)));
    let (status, res) = call(&app, None, "GET", &uri(2), None).await;
    assert_eq!(status, StatusCode::OK, "two aliases: {res}");
    let (status, res) = call(&app, None, "GET", &uri(3), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "three aliases: {res}");
    tdb.drop_db().await;
}

/// `!=` takes a value of a lookup without a row as empty, however it is read, so it doesn't
/// differ from the value of a related record that isn't there either.
#[tokio::test]
async fn a_lookup_without_a_row_differs_from_no_missing_value() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let admin = Some(token.as_str());
    for body in [
        json!({ "id": "pbc_people00001", "name": "people", "listRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        json!({ "name": "blocked", "listRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        json!({ "name": "accounts", "type": "auth", "listRule": "" }),
        json!({ "name": "posts", "listRule": "", "createRule": "", "fields": [
            { "name": "title", "type": "text" },
            { "name": "owner", "type": "relation", "collectionId": "pbc_people00001", "maxSelect": 1 },
        ] }),
    ] {
        let (status, res) = call(&app, admin, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let body = json!({ "name": "Ann" });
    let uri = "/api/collections/people/records";
    let (status, owner) = call(&app, admin, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{owner}");
    for body in [
        json!({ "title": "owned", "owner": owner["id"] }),
        json!({ "title": "unowned" }),
    ] {
        let uri = "/api/collections/posts/records";
        let (status, res) = call(&app, None, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    let filters = [
        "owner.name != @collection.blocked.name",
        "owner.name != @collection.blocked.name:lower",
        "@collection.blocked.name:lower != owner.name",
        // (an email is read through its visibility)
        "owner.name != @collection.accounts.email",
    ];
    for filter in filters {
        let query = format!("filter={}", q(filter));
        let (status, got) = titles(&app, None, &query).await;
        assert_eq!(status, StatusCode::OK, "{filter}");
        assert_eq!(got, ["owned"], "{filter}");
    }
    // and in a rule
    let rule = json!({ "listRule": "owner.name != @collection.blocked.name:lower" });
    let (status, res) = call(&app, admin, "PATCH", "/api/collections/posts", Some(rule)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, got) = titles(&app, None, "").await;
    assert_eq!(got, ["owned"]);
    tdb.drop_db().await;
}

/// A lookup without a row has no value that is there to ask for with `!= ""`, its values differ
/// from no empty one, and its lists hold nothing, as in PocketBase. A row with nothing set, or
/// with values, compares as its columns do.
#[tokio::test]
async fn a_lookup_without_a_row_has_no_value() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let admin = Some(token.as_str());
    let fields = json!([
        { "name": "name", "type": "text" },
        { "name": "n", "type": "number" },
        { "name": "b", "type": "bool" },
        { "name": "tags", "type": "select", "values": ["a", "b"], "maxSelect": 2 },
        { "name": "pos", "type": "geoPoint" },
        { "name": "d", "type": "date" },
        { "name": "j", "type": "json" },
    ]);
    for body in [
        json!({ "id": "pbc_places00001", "name": "places", "listRule": "", "fields": [
            { "name": "name", "type": "text" }, { "name": "pos", "type": "geoPoint" },
        ] }),
        json!({ "name": "blocked", "listRule": "", "fields": fields.as_array().unwrap().iter().cloned()
            .chain([
                json!({ "name": "rel", "type": "relation", "collectionId": "pbc_places00001", "maxSelect": 1 }),
                json!({ "name": "rels", "type": "relation", "collectionId": "pbc_places00001", "maxSelect": 2 }),
            ])
            .collect::<Vec<_>>() }),
        json!({ "name": "accounts", "type": "auth", "listRule": "" }),
        json!({ "name": "posts", "listRule": "", "createRule": "", "fields": [{ "name": "title", "type": "text" }] }),
    ] {
        let (status, res) = call(&app, admin, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    for title in ["", "x"] {
        let body = json!({ "title": title });
        let uri = "/api/collections/posts/records";
        let (status, res) = call(&app, None, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let check = async |filters: &[&str], expected: &[&str]| {
        for filter in filters {
            let query = format!("filter={}", q(filter));
            let (status, got) = titles(&app, None, &query).await;
            assert_eq!(status, StatusCode::OK, "{filter}");
            assert_eq!(got, expected, "{filter}");
        }
    };

    // no row
    check(
        &[
            r#"@collection.blocked.name = """#,
            "@collection.blocked.name = null",
            r#"@collection.blocked.name != """#,
            r#""" != @collection.blocked.name"#,
            r#"@collection.blocked.name:lower != """#,
            r#"@collection.blocked.name:length != """#,
            r#"@collection.blocked.n != """#,
            "@collection.blocked.n != null",
            r#"@collection.blocked.b != """#,
            r#"@collection.blocked.tags = "a""#,
            r#"@collection.blocked.tags:each = "a""#,
            r#"@collection.blocked.tags != """#,
            "@collection.blocked.tags:length != 0",
            r#"@collection.blocked.tags >= """#,
            r#"@collection.accounts.email != """#,
            // a point is read as a whole, and the length of a text is a number
            r#"@collection.blocked.pos != """#,
            "@collection.blocked.pos != null",
            "@collection.blocked.name:length = 0",
            "@collection.blocked.name:length < 1",
            r#"@collection.blocked.j = """#,
            r#"@collection.blocked.n = """#,
            r#"@collection.blocked.b = """#,
            // and through its relations
            r#"@collection.blocked.rel.pos != """#,
            r#"@collection.blocked.rels.pos != """#,
            "@collection.blocked.rel.name:length = 0",
            "@collection.blocked.rel.pos:length = 0",
            "@collection.blocked.j.k:length = 0",
        ],
        &[],
    )
    .await;
    // (the empty title differs from none of these)
    check(
        &[
            "title != @collection.blocked.name",
            "@collection.blocked.name != title",
            "title != @collection.blocked.name:lower",
            "title != @collection.blocked.n",
            "title != @collection.blocked.tags",
            "title != @collection.accounts.email",
            "title != @collection.blocked.pos",
            "title != @collection.blocked.rel.pos",
            "title != @collection.blocked.rels.pos",
        ],
        &["x"],
    )
    .await;
    check(&[r#"@collection.blocked.tags != "a""#], &["", "x"]).await;
    // a date is empty without a row, and so are a point and a JSON field to `= null`
    check(
        &[
            r#"@collection.blocked.d = """#,
            "@collection.blocked.d = null",
            "@collection.blocked.pos = null",
            "@collection.blocked.j = null",
        ],
        &["", "x"],
    )
    .await;
    let rule = json!({ "listRule": r#"@collection.blocked.name != """# });
    let (status, res) = call(&app, admin, "PATCH", "/api/collections/posts", Some(rule)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    check(&["title != null"], &[]).await;
    let (_, got) = titles(&app, None, "").await;
    assert!(got.is_empty(), "{got:?}");
    let rule = json!({ "listRule": "" });
    let (status, res) = call(&app, admin, "PATCH", "/api/collections/posts", Some(rule)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // a row with nothing set
    let uri = "/api/collections/blocked/records";
    let (status, blank) = call(&app, admin, "POST", uri, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{blank}");
    check(
        &[
            r#"@collection.blocked.name != """#,
            r#"@collection.blocked.tags = "a""#,
            "@collection.blocked.tags:length != 0",
        ],
        &[],
    )
    .await;
    check(&["title != @collection.blocked.name"], &["x"]).await;
    check(
        &[
            "@collection.blocked.n != null",
            r#"@collection.blocked.name = """#,
            r#"@collection.blocked.tags != "a""#,
        ],
        &["", "x"],
    )
    .await;

    // and one with values
    let uri = format!("{uri}/{}", blank["id"].as_str().unwrap());
    let body = json!({ "name": "y", "n": 1, "b": true, "tags": ["a"] });
    let (status, res) = call(&app, admin, "PATCH", &uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    check(
        &[
            r#"@collection.blocked.name != """#,
            "@collection.blocked.n != null",
            r#"@collection.blocked.b != """#,
            r#"@collection.blocked.tags = "a""#,
            "@collection.blocked.tags:length != 0",
            "title != @collection.blocked.name",
        ],
        &["", "x"],
    )
    .await;
    tdb.drop_db().await;
}

/// A value of a view's column can be NULL without being marked so (the longitude of a place
/// an outer join didn't find): `!=` takes it as empty too against a lookup without a row.
#[tokio::test]
async fn a_null_view_value_differs_from_no_lookup_without_a_row() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app_configured(&tdb, slonbase::Extensions::default(), |o| {
        o.sql_console = Some(true)
    })
    .await;
    let admin = Some(token.as_str());
    for body in [
        json!({ "name": "blocked", "listRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        json!({ "name": "places", "fields": [
            { "name": "title", "type": "text" },
            { "name": "spot", "type": "geoPoint" },
        ] }),
        json!({ "name": "drafts", "createRule": "", "fields": [{ "name": "title", "type": "text" }] }),
        // (`spot` is NULL for a draft without a place of its title)
        json!({ "name": "posts", "type": "view", "listRule": "", "viewQuery":
            "SELECT d.id, d.title, p.spot FROM drafts d LEFT JOIN places p ON p.title = d.title" }),
    ] {
        let (status, res) = call(&app, admin, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let place = json!({ "title": "known", "spot": { "lon": 1, "lat": 2 } });
    let uri = "/api/collections/places/records";
    let (status, res) = call(&app, admin, "POST", uri, Some(place)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for title in ["known", "unknown"] {
        let body = json!({ "title": title });
        let uri = "/api/collections/drafts/records";
        let (status, res) = call(&app, None, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    for filter in [
        "spot.lon != @collection.blocked.name",
        "@collection.blocked.name != spot.lon",
        "spot.lat != @collection.blocked.name:lower",
    ] {
        let query = format!("filter={}", q(filter));
        let (status, got) = titles(&app, None, &query).await;
        assert_eq!(status, StatusCode::OK, "{filter}");
        assert_eq!(got, ["known"], "{filter}");
    }
    tdb.drop_db().await;
}
