//! Rules and filters don't support back-relations (`comments_via_user`): saving a rule that
//! uses one is refused, and a stored one refuses the requests it is for, and nothing else.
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
    /// A user who has written a comment.
    user: String,
    dir: tempfile::TempDir,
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

    /// Writes a rule into the stored collection, as one saved by an earlier release, and
    /// starts the server again.
    async fn store_rule(&mut self, collection: &str, path: &[&str], rule: &str) {
        let client = self.tdb.pool().get().await.unwrap();
        let path = path.join(",");
        let updated = client
            .execute(
                &format!(
                    "UPDATE _slonbase.collections SET data = jsonb_set(data, '{{{path}}}', \
                     to_jsonb($1::text)) WHERE data->>'name' = $2"
                ),
                &[&rule, &collection],
            )
            .await
            .unwrap();
        assert_eq!(updated, 1);
        drop(client);
        self.restart().await;
    }

    async fn restart(&mut self) {
        let app = new_app(
            &self.dir.path().join("config.toml"),
            Some(self.tdb.url.clone()),
        );
        app.bootstrap().await.unwrap();
        self.app = app;
    }

    /// Waits for the warning about `subject`: the stored check runs in the background.
    async fn wait_for_warning(&self, subject: &str) {
        for _ in 0..100 {
            let uri = "/api/settings/warnings";
            let (status, res) = send(&self.app, Some(&self.admin), "GET", uri, None).await;
            assert_eq!(status, StatusCode::OK, "{res}");
            let mut items = res["items"].as_array().unwrap().iter();
            if items.any(|w| w["code"] == "backRelationRule" && w["subject"] == subject) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("no warning about {subject}");
    }
}

/// users (team) <- comments (user); notes (author), the collection the rules are on.
async fn setup() -> Option<Env> {
    let tdb = TestDb::create().await?;
    let (app, admin, dir) = ready_app(&tdb).await;
    let mut env = Env {
        tdb,
        app,
        admin,
        user: String::new(),
        dir,
    };
    let teams = env
        .admin(
            "POST",
            "/api/collections",
            json!({ "name": "teams", "fields": [{ "name": "name", "type": "text" }] }),
        )
        .await["id"]
        .clone();
    let users = env
        .admin(
            "POST",
            "/api/collections",
            json!({
                "name": "users",
                "type": "auth",
                "fields": [
                    { "name": "team", "type": "relation", "collectionId": teams },
                    // a field whose name only looks like a back-relation
                    { "name": "joined_via_email", "type": "text" }
                ],
                "listRule": ""
            }),
        )
        .await;
    env.admin(
        "POST",
        "/api/collections",
        json!({
            "name": "comments",
            "fields": [
                { "name": "user", "type": "relation", "collectionId": users["id"] },
                { "name": "body", "type": "text" }
            ],
            "listRule": "", "viewRule": ""
        }),
    )
    .await;
    env.admin(
        "POST",
        "/api/collections",
        json!({
            "name": "notes",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "author", "type": "relation", "collectionId": users["id"] }
            ],
            "listRule": "", "viewRule": "", "createRule": "", "updateRule": "", "deleteRule": ""
        }),
    )
    .await;
    let user = env
        .admin(
            "POST",
            "/api/collections/users/records",
            json!({ "email": "u@example.com", "password": "password123456",
                    "passwordConfirm": "password123456" }),
        )
        .await["id"]
        .clone();
    env.admin(
        "POST",
        "/api/collections/comments/records",
        json!({ "user": user, "body": "hi" }),
    )
    .await;
    env.admin(
        "POST",
        "/api/collections/notes/records",
        json!({ "title": "n1", "author": user }),
    )
    .await;
    let (status, res) = send(
        &env.app,
        None,
        "POST",
        "/api/collections/users/auth-with-password",
        Some(json!({ "identity": "u@example.com", "password": "password123456" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    env.user = res["token"].as_str().unwrap().to_string();
    Some(env)
}

const RULES: &[&str] = &[
    // from the signed-in user
    r#"@request.auth.comments_via_user.id = """#,
    r#"@request.auth.comments_via_user = """#,
    r#"@request.auth.comments_via_user.id != "x""#,
    r#"@request.auth.comments_via_user.body ?!= "x""#,
    r#"id = "none" || @request.auth.comments_via_user.id = """#,
    r#"@request.auth.team.users_via_team.id = """#,
    // of a collection or relation that was renamed or removed since
    r#"@request.auth.replies_via_user.id = """#,
    // the record's own, and through relations
    r#"comments_via_post.id = """#,
    r#"author.comments_via_user.id = """#,
    r#"@request.body.author.comments_via_user.id = """#,
    r#"@collection.users.comments_via_user.id != "x""#,
];

#[tokio::test]
async fn a_rule_with_a_back_relation_cannot_be_saved() {
    let Some(env) = setup().await else { return };
    for rule in RULES {
        for key in ["listRule", "createRule"] {
            let (status, res) = send(
                &env.app,
                Some(&env.admin),
                "PATCH",
                "/api/collections/notes",
                Some(json!({ key: rule })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{rule}: {res}");
            let message = res["data"][key]["message"].as_str().unwrap_or_default();
            assert!(message.contains("back-relation"), "{rule}: {res}");
        }
    }
    // a field with such a name is a field
    env.admin(
        "PATCH",
        "/api/collections/notes",
        json!({ "listRule": "@request.auth.joined_via_email = \"\"" }),
    )
    .await;
    let (status, res) = send(
        &env.app,
        Some(&env.user),
        "GET",
        "/api/collections/notes/records",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 1, "{res}");
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn a_filter_with_a_back_relation_is_refused() {
    let Some(env) = setup().await else { return };
    for filter in [
        "%40request.auth.comments_via_user.id%3D%22%22",
        "comments_via_post.id%3D%22%22",
        "author.comments_via_user.id%3D%22%22",
    ] {
        let uri = format!("/api/collections/notes/records?filter={filter}");
        for token in [None, Some(env.user.as_str())] {
            let (status, res) = send(&env.app, token, "GET", &uri, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{filter}: {res}");
        }
    }
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn a_stored_rule_with_a_back_relation_admits_nobody() {
    let Some(mut env) = setup().await else { return };
    let (_, list) = send(
        &env.app,
        Some(&env.admin),
        "GET",
        "/api/collections/notes/records",
        None,
    )
    .await;
    let note = list["items"][0]["id"].as_str().unwrap().to_string();
    let record = format!("/api/collections/notes/records/{note}");
    let records = "/api/collections/notes/records";

    for rule in RULES {
        for key in [
            "listRule",
            "viewRule",
            "createRule",
            "updateRule",
            "deleteRule",
        ] {
            env.store_rule("notes", &[key], rule).await;
        }
        for token in [None, Some(env.user.clone())] {
            let token = token.as_deref();
            for (method, uri, body) in [
                ("GET", records, None),
                ("GET", record.as_str(), None),
                ("POST", records, Some(json!({ "title": "new" }))),
                (
                    "PATCH",
                    record.as_str(),
                    Some(json!({ "title": "changed" })),
                ),
                ("DELETE", record.as_str(), None),
            ] {
                let (status, res) = send(&env.app, token, method, uri, body).await;
                assert!(!status.is_success(), "{rule}: {method} -> {status}: {res}");
                assert!(res["items"].is_null(), "{rule}: {res}");
            }
        }
        // other collections, and superusers, aren't affected
        let (status, res) = send(
            &env.app,
            Some(&env.user),
            "GET",
            "/api/collections/comments/records?expand=user",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{rule}: {res}");
        let (status, res) = send(&env.app, Some(&env.admin), "GET", records, None).await;
        assert_eq!(status, StatusCode::OK, "{rule}: {res}");
        assert_eq!(res["totalItems"], 1, "{rule}: {res}");
        assert_eq!(res["items"][0]["title"], "n1", "{rule}: {res}");
    }
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn a_stored_manage_rule_with_a_back_relation_manages_nobody() {
    let Some(mut env) = setup().await else { return };
    env.store_rule(
        "users",
        &["manageRule"],
        r#"@request.auth.comments_via_user.id = """#,
    )
    .await;
    let other = env
        .admin(
            "POST",
            "/api/collections/users/records",
            json!({ "email": "o@example.com", "password": "password123456",
                    "passwordConfirm": "password123456" }),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    // the records are listed still, without what only managers see
    let (status, res) = send(
        &env.app,
        Some(&env.user),
        "GET",
        "/api/collections/users/records?sort=@rowid",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 2, "{res}");
    assert!(res["items"][1]["email"].is_null(), "{res}");
    let (status, res) = send(
        &env.app,
        Some(&env.user),
        "PATCH",
        &format!("/api/collections/users/records/{other}"),
        Some(json!({ "verified": true })),
    )
    .await;
    assert!(!status.is_success(), "{res}");
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn a_stored_rule_with_a_back_relation_is_warned_about() {
    let Some(mut env) = setup().await else { return };
    env.store_rule(
        "notes",
        &["listRule"],
        r#"@request.auth.comments_via_user.id = """#,
    )
    .await;
    env.wait_for_warning("notes: listRule").await;
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn a_rule_is_refused_at_save_when_it_would_be_for_some_caller() {
    let Some(env) = setup().await else { return };
    // a real field on one auth collection, and a back-relation from another
    env.admin(
        "POST",
        "/api/collections",
        json!({ "name": "staff", "type": "auth",
                "fields": [{ "name": "comments_via_user", "type": "text" }] }),
    )
    .await;
    let (status, res) = send(
        &env.app,
        Some(&env.admin),
        "PATCH",
        "/api/collections/notes",
        Some(json!({ "listRule": "@request.auth.comments_via_user = \"\"" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    env.tdb.drop_db().await;
}

/// Turns on one-time passwords and MFA for an auth collection.
async fn with_mfa(env: &Env, collection: &str) {
    env.admin(
        "PATCH",
        &format!("/api/collections/{collection}"),
        json!({ "otp": { "enabled": true }, "mfa": { "enabled": true } }),
    )
    .await;
}

#[tokio::test]
async fn a_stored_mfa_rule_with_a_back_relation_asks_for_the_second_factor() {
    let Some(mut env) = setup().await else { return };
    for (collection, email, password) in [
        ("users", "u@example.com", "password123456"),
        ("_superusers", ADMIN_EMAIL, ADMIN_PASSWORD),
    ] {
        with_mfa(&env, collection).await;
        env.store_rule(
            collection,
            &["mfa", "rule"],
            r#"@request.auth.comments_via_user.id != """#,
        )
        .await;
        let (status, res) = send(
            &env.app,
            None,
            "POST",
            &format!("/api/collections/{collection}/auth-with-password"),
            Some(json!({ "identity": email, "password": password })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{collection}: {res}");
        let mfa_id = res["mfaId"].as_str().expect("an mfaId").to_string();
        // a one-time password from the command line completes it, without email
        let core = env.app.core().unwrap();
        let (otp_id, otp) = slonbase::records::otp::issue(&core, collection, email)
            .await
            .unwrap();
        let (status, res) = send(
            &env.app,
            None,
            "POST",
            &format!("/api/collections/{collection}/auth-with-otp"),
            Some(json!({ "otpId": otp_id, "password": otp, "mfaId": mfa_id })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{collection}: {res}");
    }
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn a_stored_topic_rule_with_a_back_relation_is_warned_about() {
    let Some(mut env) = setup().await else { return };
    env.admin(
        "PATCH",
        "/api/settings",
        json!({ "realtime": { "topics": [{ "name": "news", "rule": "" }] } }),
    )
    .await;
    let client = env.tdb.pool().get().await.unwrap();
    let updated = client
        .execute(
            "UPDATE _slonbase.params SET value = jsonb_set(value, '{topics,0,rule}', \
             to_jsonb($1::text)) WHERE value ? 'topics'",
            &[&r#"@request.auth.comments_via_user.id = """#],
        )
        .await
        .unwrap();
    assert_eq!(updated, 1);
    drop(client);
    env.restart().await;
    env.wait_for_warning("realtime topic news").await;
    env.tdb.drop_db().await;
}
