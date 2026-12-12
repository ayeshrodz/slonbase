//! What create and update rules see in `@request.body`: what a modifier key or an upload makes
//! of a field, under the field's own name. See `setup_flow.rs` for how to point the tests at a
//! database.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

struct Env {
    app: Arc<App>,
    admin: String,
}

impl Env {
    async fn send(&self, token: &str, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let auth = format!("Bearer {token}");
        request(
            &self.app,
            method,
            uri,
            &[("authorization", &auth)],
            Some(body),
        )
        .await
    }

    async fn admin(&self, method: &str, uri: &str, body: Value) -> Value {
        let (status, res) = self.send(&self.admin, method, uri, body).await;
        assert!(status.is_success(), "{method} {uri} -> {status}: {res}");
        res
    }

    async fn upload(
        &self,
        token: &str,
        method: &str,
        uri: &str,
        files: &[(&str, &str, &[u8])],
    ) -> StatusCode {
        let (content_type, body) = multipart(&[], files);
        let auth = format!("Bearer {token}");
        let headers = [
            ("content-type", content_type.as_str()),
            ("authorization", auth.as_str()),
        ];
        raw_request(&self.app, method, uri, &headers, body).await.0
    }

    /// A `members` collection where each record may be updated by its owner under `guard`, one
    /// record of it, and that record's token.
    async fn member(&self, guard: &str) -> (String, String) {
        self.admin(
            "POST",
            "/api/collections",
            json!({
                "name": "members", "type": "auth",
                "viewRule": "id = @request.auth.id",
                "updateRule": format!("id = @request.auth.id && ({guard})"),
                "fields": [
                    { "name": "role", "type": "text", "autogeneratePattern": "" },
                    { "name": "credits", "type": "number" },
                    { "name": "roles", "type": "select", "values": ["user", "admin"], "maxSelect": 2 },
                    { "name": "avatar", "type": "file", "maxSelect": 1 },
                    { "name": "docs", "type": "file", "maxSelect": 5 }
                ]
            }),
        )
        .await;
        let record = self
            .admin(
                "POST",
                "/api/collections/members/records",
                json!({
                    "email": "m@example.com", "password": "0123456789",
                    "passwordConfirm": "0123456789", "role": "user", "credits": 5,
                    "roles": ["user"]
                }),
            )
            .await;
        let (status, res) = request(
            &self.app,
            "POST",
            "/api/collections/members/auth-with-password",
            &[],
            Some(json!({ "identity": "m@example.com", "password": "0123456789" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        (
            record["id"].as_str().unwrap().to_string(),
            res["token"].as_str().unwrap().to_string(),
        )
    }

    async fn stored(&self, id: &str) -> Value {
        self.admin(
            "GET",
            &format!("/api/collections/members/records/{id}"),
            json!(null),
        )
        .await
    }
}

async fn env(tdb: &TestDb, extensions: slonbase::Extensions) -> (Env, tempfile::TempDir) {
    let (app, admin, dir) = ready_app_with(tdb, extensions).await;
    (Env { app, admin }, dir)
}

#[tokio::test]
async fn a_modifier_key_counts_as_setting_the_field() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb, Default::default()).await;
    let (id, token) = env
        .member(
            "@request.body.role:isset = false && @request.body.credits:isset = false \
             && @request.body.roles:isset = false",
        )
        .await;
    let uri = format!("/api/collections/members/records/{id}");

    for body in [
        json!({ "role": "admin" }),
        json!({ "role:autogenerate": "admin" }),
        json!({ "credits+": 1000 }),
        json!({ "credits-": 1 }),
        json!({ "roles+": ["admin"] }),
        json!({ "+roles": "admin" }),
        json!({ "roles-": ["user"] }),
    ] {
        let (status, res) = env.send(&token, "PATCH", &uri, body.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}: {res}");
    }
    let record = env.stored(&id).await;
    assert_eq!(record["role"], "user");
    assert_eq!(record["credits"], 5);
    assert_eq!(record["roles"], json!(["user"]));

    let (status, res) = env.send(&token, "PATCH", &uri, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    tdb.drop_db().await;
}

#[tokio::test]
async fn a_rule_checks_the_value_a_modifier_comes_to() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb, Default::default()).await;
    let (id, token) = env
        .member("@request.body.credits <= 10 && @request.body.role != 'admin'")
        .await;
    let uri = format!("/api/collections/members/records/{id}");

    let (status, res) = env
        .send(&token, "PATCH", &uri, json!({ "credits+": 6 }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    // the plain value passes the rule, what is stored would not
    let (status, res) = env
        .send(
            &token,
            "PATCH",
            &uri,
            json!({ "role": "member", "role:autogenerate": "admin" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");

    let (status, res) = env
        .send(&token, "PATCH", &uri, json!({ "credits+": 3 }))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(env.stored(&id).await["credits"], 8);

    tdb.drop_db().await;
}

#[tokio::test]
async fn an_upload_counts_as_setting_the_file_field() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb, Default::default()).await;
    let (id, token) = env
        .member("@request.body.avatar:isset = false && @request.body.docs:length < 3")
        .await;
    let uri = format!("/api/collections/members/records/{id}");
    let file = |key: &'static str| (key, "a.txt", b"text".as_slice());

    for key in ["avatar", "avatar+", "+avatar"] {
        let status = env.upload(&token, "PATCH", &uri, &[file(key)]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{key}");
    }
    let three = [file("docs"), file("docs"), file("docs")];
    assert_eq!(
        env.upload(&token, "PATCH", &uri, &three).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(env.stored(&id).await["avatar"], "");

    // the field's length counts the files it would hold, kept ones included
    let two = [file("docs"), file("docs")];
    assert_eq!(
        env.upload(&token, "PATCH", &uri, &two).await,
        StatusCode::OK
    );
    assert_eq!(
        env.upload(&token, "PATCH", &uri, &[file("docs+")]).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(env.stored(&id).await["docs"].as_array().unwrap().len(), 2);

    tdb.drop_db().await;
}

#[tokio::test]
async fn create_rules_see_the_same() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb, Default::default()).await;
    env.admin(
        "POST",
        "/api/collections",
        json!({
            "name": "posts",
            "createRule": "@request.body.status:isset = false \
                           && @request.body.tags:isset = false \
                           && @request.body.attachment:isset = false",
            "fields": [
                { "name": "status", "type": "text" },
                { "name": "tags", "type": "select", "values": ["pinned", "draft"], "maxSelect": 2 },
                { "name": "attachment", "type": "file", "maxSelect": 1 }
            ]
        }),
    )
    .await;
    let uri = "/api/collections/posts/records";

    for body in [
        json!({ "status:autogenerate": "published" }),
        json!({ "tags+": ["pinned"] }),
    ] {
        let (status, res) = env.send("", "POST", uri, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {res}");
    }
    let file = [("attachment", "a.txt", b"text".as_slice())];
    assert_eq!(
        env.upload("", "POST", uri, &file).await,
        StatusCode::BAD_REQUEST
    );
    let (status, res) = env.send("", "POST", uri, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    tdb.drop_db().await;
}

#[tokio::test]
async fn batches_and_request_hooks_see_the_same() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let ran = Arc::new(AtomicUsize::new(0));
    let counted = ran.clone();
    let mut extensions = slonbase::Extensions::default();
    extensions
        .hooks
        .on_record_update_request
        .add(&["members"], move |e, next| {
            counted.fetch_add(1, Ordering::SeqCst);
            async move { next.run(e).await }
        });
    let (env, _dir) = env(&tdb, extensions).await;
    env.admin(
        "PATCH",
        "/api/settings",
        json!({ "batch": { "enabled": true, "maxRequests": 10 } }),
    )
    .await;
    let (id, token) = env
        .member("@request.body.role:isset = false && @request.body.avatar:isset = false")
        .await;
    let uri = format!("/api/collections/members/records/{id}");

    // a refused request never reaches the request hooks
    let (status, res) = env
        .send(
            &token,
            "PATCH",
            &uri,
            json!({ "role:autogenerate": "admin" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    let avatar = [("avatar", "a.txt", b"text".as_slice())];
    assert_eq!(
        env.upload(&token, "PATCH", &uri, &avatar).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);

    for method in ["PATCH", "PUT"] {
        let (url, body) = match method {
            "PATCH" => (uri.clone(), json!({ "role:autogenerate": "admin" })),
            _ => (
                "/api/collections/members/records".to_string(),
                json!({ "id": id, "role:autogenerate": "admin" }),
            ),
        };
        let (status, res) = env
            .send(
                &token,
                "POST",
                "/api/batch",
                json!({ "requests": [{ "method": method, "url": url, "body": body }] }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method}: {res}");
    }
    assert_eq!(env.stored(&id).await["role"], "user");

    tdb.drop_db().await;
}

/// Keys name fields exactly (as PocketBase): another spelling must not reach a field, or it
/// would get past every check made of the field's name.
#[tokio::test]
async fn a_differently_cased_key_sets_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb, Default::default()).await;
    let (id, token) = env.member("@request.body.role:isset = false").await;
    let uri = format!("/api/collections/members/records/{id}");
    for body in [
        json!({ "Role": "admin" }),
        json!({ "CREDITS+": 7 }),
        json!({ "Verified": true }),
        json!({ "Email": "victim@example.com" }),
        json!({ "Password": "another-password" }),
    ] {
        let (status, res) = env.send(&token, "PATCH", &uri, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}: {res}");
    }
    let record = env.stored(&id).await;
    assert_eq!(record["role"], "user");
    assert_eq!(record["credits"], 5);
    assert_eq!(record["verified"], false);
    assert_eq!(record["email"], "m@example.com");
    let (status, res) = env
        .send(
            "",
            "POST",
            "/api/collections/members/auth-with-password",
            json!({ "identity": "m@example.com", "password": "0123456789" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "the password changed: {res}");

    env.admin(
        "POST",
        "/api/collections",
        json!({
            "name": "things", "createRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "plan", "type": "text", "hidden": true }
            ]
        }),
    )
    .await;
    let (status, res) = env
        .send(
            "",
            "POST",
            "/api/collections/things/records",
            json!({ "Title": "t", "PLAN": "pro" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let uri = format!(
        "/api/collections/things/records/{}",
        res["id"].as_str().unwrap()
    );
    let stored = env.admin("GET", &uri, json!(null)).await;
    assert_eq!(stored["title"], "");
    assert_eq!(stored["plan"], "");
    tdb.drop_db().await;
}

/// A rule checks a plain value in the form it will be stored in, as PocketBase has it.
#[tokio::test]
async fn a_rule_sees_a_plain_value_as_it_will_be_stored() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb, Default::default()).await;
    env.admin(
        "POST",
        "/api/collections",
        json!({
            "name": "things",
            "createRule": "@request.body.price <= 100 && \
                (@request.body.home:isset = false || @request.body.home.lat < 50)",
            "fields": [
                { "name": "price", "type": "number" },
                { "name": "home", "type": "geoPoint" }
            ]
        }),
    )
    .await;
    let uri = "/api/collections/things/records";
    for body in [
        json!({ "price": 1000 }),
        json!({ "price": " 1000" }),
        json!({ "price": 1, "home": { "lat": 80, "lon": 0 } }),
        json!({ "price": 1, "home": "{\"lat\":80,\"lon\":0}" }),
    ] {
        let (status, res) = env.send("", "POST", uri, body.clone()).await;
        assert_ne!(status, StatusCode::OK, "{body}: {res}");
    }
    let body = json!({ "price": " 10", "home": "{\"lat\":10,\"lon\":0}" });
    let (status, res) = env.send("", "POST", uri, body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}
