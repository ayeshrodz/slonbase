//! Hidden fields are not for app users: what a client that isn't a superuser sends for one is
//! dropped. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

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

    async fn ok(&self, token: &str, method: &str, uri: &str, body: Value) -> Value {
        let (status, res) = self.send(token, method, uri, body).await;
        assert!(status.is_success(), "{method} {uri} -> {status}: {res}");
        res
    }

    async fn upload(&self, token: &str, method: &str, uri: &str, key: &str) -> StatusCode {
        let (content_type, body) = multipart(&[], &[(key, "a.txt", b"text")]);
        let auth = format!("Bearer {token}");
        let headers = [
            ("content-type", content_type.as_str()),
            ("authorization", auth.as_str()),
        ];
        raw_request(&self.app, method, uri, &headers, body).await.0
    }

    async fn stored(&self, id: &str) -> Value {
        let uri = format!("/api/collections/members/records/{id}");
        self.ok(&self.admin, "GET", &uri, json!(null)).await
    }

    async fn sign_in(&self, password: &str) -> String {
        let res = self
            .ok(
                "",
                "POST",
                "/api/collections/members/auth-with-password",
                json!({ "identity": "m@example.com", "password": password }),
            )
            .await;
        res["token"].as_str().unwrap().to_string()
    }
}

async fn env(tdb: &TestDb, extensions: slonbase::Extensions) -> (Env, tempfile::TempDir) {
    let (app, admin, dir) = ready_app_with(tdb, extensions).await;
    let env = Env { app, admin };
    env.ok(
        &env.admin,
        "POST",
        "/api/collections",
        json!({
            "name": "members", "type": "auth",
            "createRule": "", "updateRule": "id = @request.auth.id",
            "fields": [
                { "name": "nickname", "type": "text" },
                { "name": "plan", "type": "text", "hidden": true },
                { "name": "credits", "type": "number", "hidden": true },
                { "name": "badge", "type": "file", "maxSelect": 3, "hidden": true }
            ]
        }),
    )
    .await;
    (env, dir)
}

fn signup(extra: Value) -> Value {
    let mut body = json!({
        "email": "m@example.com", "password": "0123456789", "passwordConfirm": "0123456789"
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

#[tokio::test]
async fn app_users_cannot_write_hidden_fields() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb, Default::default()).await;
    let uri = "/api/collections/members/records";

    let forged = signup(json!({
        "nickname": "em", "plan": "pro", "credits+": 100, "plan:autogenerate": "gold"
    }));
    let record = env.ok("", "POST", uri, forged).await;
    let id = record["id"].as_str().unwrap().to_string();
    let stored = env.stored(&id).await;
    assert_eq!(stored["nickname"], "em");
    assert_eq!(stored["plan"], "");
    assert_eq!(stored["credits"], 0);

    let token = env.sign_in("0123456789").await;
    let one = format!("{uri}/{id}");
    for body in [
        json!({ "plan": "pro" }),
        json!({ "plan:autogenerate": "pro" }),
        json!({ "credits+": 100 }),
        json!({ "credits-": 100 }),
    ] {
        env.ok(&token, "PATCH", &one, body).await;
    }
    for key in ["badge", "badge+", "+badge"] {
        assert_eq!(
            env.upload(&token, "PATCH", &one, key).await,
            StatusCode::OK,
            "{key}"
        );
    }
    let stored = env.stored(&id).await;
    assert_eq!(stored["plan"], "");
    assert_eq!(stored["credits"], 0);
    assert_eq!(stored["badge"], json!([]));

    // the password is hidden too, and stays theirs to change
    env.ok(
        &token,
        "PATCH",
        &one,
        json!({
            "oldPassword": "0123456789",
            "password": "9876543210", "passwordConfirm": "9876543210"
        }),
    )
    .await;
    env.sign_in("9876543210").await;

    // superusers write every field
    env.ok(
        &env.admin,
        "PATCH",
        &one,
        json!({ "plan": "pro", "credits+": 5 }),
    )
    .await;
    assert_eq!(
        env.upload(&env.admin, "PATCH", &one, "badge").await,
        StatusCode::OK
    );
    let stored = env.stored(&id).await;
    assert_eq!(stored["plan"], "pro");
    assert_eq!(stored["credits"], 5);
    assert_eq!(stored["badge"].as_array().unwrap().len(), 1);

    tdb.drop_db().await;
}

#[tokio::test]
async fn batches_drop_hidden_fields_too() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb, Default::default()).await;
    env.ok(
        &env.admin,
        "PATCH",
        "/api/settings",
        json!({ "batch": { "enabled": true, "maxRequests": 10 } }),
    )
    .await;
    let records = "/api/collections/members/records";
    let res = env
        .ok(
            "",
            "POST",
            "/api/batch",
            json!({ "requests": [{
                "method": "POST", "url": records, "body": signup(json!({ "plan": "pro" }))
            }] }),
        )
        .await;
    let id = res[0]["body"]["id"].as_str().unwrap().to_string();
    assert_eq!(env.stored(&id).await["plan"], "");

    let token = env.sign_in("0123456789").await;
    env.ok(
        &token,
        "POST",
        "/api/batch",
        json!({ "requests": [
            { "method": "PATCH", "url": format!("{records}/{id}"), "body": { "plan": "pro" } },
            { "method": "PUT", "url": records, "body": { "id": id, "credits+": 9 } },
        ] }),
    )
    .await;
    let stored = env.stored(&id).await;
    assert_eq!(stored["plan"], "");
    assert_eq!(stored["credits"], 0);

    tdb.drop_db().await;
}

#[tokio::test]
async fn request_hooks_still_set_hidden_fields() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut extensions = slonbase::Extensions::default();
    extensions
        .hooks
        .on_record_create_request
        .add(&["members"], |mut e, next| async move {
            e.record.insert("plan".into(), json!("free"));
            next.run(e).await
        });
    let (env, _dir) = env(&tdb, extensions).await;
    let record = env
        .ok(
            "",
            "POST",
            "/api/collections/members/records",
            signup(json!({ "plan": "pro" })),
        )
        .await;
    let id = record["id"].as_str().unwrap();
    assert_eq!(env.stored(id).await["plan"], "free");

    tdb.drop_db().await;
}
