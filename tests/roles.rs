//! Dashboard roles and API keys (2.0): what owners, admins, developers and viewers may do,
//! that there's always an owner, and keys that act for a superuser with a role of their own.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn as_(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

/// A superuser with a role, signed in.
async fn member(app: &Arc<App>, owner: &str, email: &str, role: &str) -> (String, String) {
    let (status, res) = as_(
        app,
        owner,
        "POST",
        "/api/collections/_superusers/records",
        Some(json!({ "email": email, "password": "member-password-1", "passwordConfirm": "member-password-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["id"].as_str().unwrap().to_string();
    let (status, res) = as_(
        app,
        owner,
        "PATCH",
        &format!("/api/team/members/{id}"),
        Some(json!({ "role": role })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, login) = request(
        app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": email, "password": "member-password-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{login}");
    (id, login["token"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn roles() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (status, posts) = as_(
        &app,
        &owner,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{posts}");
    as_(
        &app,
        &owner,
        "POST",
        "/api/backups",
        Some(json!({ "name": "b.zip" })),
    )
    .await;

    let (dev_id, mut dev) = member(&app, &owner, "dev@example.com", "developer").await;
    let (_, viewer) = member(&app, &owner, "viewer@example.com", "viewer").await;
    let (_, admin) = member(&app, &owner, "lead@example.com", "admin").await;

    let (_, me) = as_(&app, &dev, "GET", "/api/team/me", None).await;
    assert_eq!(me["role"], "developer");
    let (_, me) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    assert_eq!(me["role"], "owner");

    // everyone reads
    for token in [&dev, &viewer, &admin] {
        let (status, _) = as_(&app, token, "GET", "/api/collections", None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = as_(&app, token, "GET", "/api/settings", None).await;
        assert_eq!(status, StatusCode::OK);
    }
    // viewers change nothing, nor download the installation
    let (status, res) = as_(
        &app,
        &viewer,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    assert!(res["message"].as_str().unwrap().contains("viewer"));
    let file_token = async |token: &str| -> String {
        let (_, res) = as_(&app, token, "POST", "/api/files/token", None).await;
        res["token"].as_str().unwrap().to_string()
    };
    let t = file_token(&viewer).await;
    let (status, _, _) = raw_request(
        &app,
        "GET",
        &format!("/api/backups/b.zip?token={t}"),
        &[],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // but refresh their session
    let (status, _) = as_(
        &app,
        &viewer,
        "POST",
        "/api/collections/_superusers/auth-refresh",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // developers work on the data, not on the settings, backups or superusers
    let (status, _) = as_(
        &app,
        &dev,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "by dev" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = as_(
        &app,
        &dev,
        "PATCH",
        "/api/collections/posts",
        Some(json!({ "listRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for (method, uri, body) in [
        (
            "PATCH",
            "/api/settings",
            Some(json!({ "meta": { "appName": "x" } })),
        ),
        ("POST", "/api/backups", Some(json!({}))),
        (
            "POST",
            "/api/collections/_superusers/records",
            Some(json!({ "email": "x@example.com" })),
        ),
        (
            "PATCH",
            "/api/team/members/x",
            Some(json!({ "role": "owner" })),
        ),
    ] {
        let (status, _) = as_(&app, &dev, method, uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
    }
    // their own password, though
    let (status, res) = as_(
        &app,
        &dev,
        "PATCH",
        &format!("/api/collections/_superusers/records/{dev_id}"),
        Some(json!({ "password": "member-password-2", "passwordConfirm": "member-password-2", "oldPassword": "member-password-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // (which ended their sessions)
    let (_, login) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": "dev@example.com", "password": "member-password-2" })),
    )
    .await;
    dev = login["token"].as_str().unwrap().to_string();

    // admins: the settings and backups, not roles, superusers, downloads or restores
    let (status, _) = as_(
        &app,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Acme" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let t = file_token(&admin).await;
    let (status, _, _) = raw_request(
        &app,
        "GET",
        &format!("/api/backups/b.zip?token={t}"),
        &[],
        vec![],
    )
    .await;
    // a backup holds the signing secrets, so downloading one is for owners
    assert_eq!(status, StatusCode::FORBIDDEN);
    let t = file_token(&owner).await;
    let (status, _, _) = raw_request(
        &app,
        "GET",
        &format!("/api/backups/b.zip?token={t}"),
        &[],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = as_(&app, &admin, "POST", "/api/backups/b.zip/restore", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = as_(
        &app,
        &admin,
        "PATCH",
        &format!("/api/team/members/{dev_id}"),
        Some(json!({ "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "no promoting");
    let (status, _) = as_(
        &app,
        &admin,
        "DELETE",
        &format!("/api/collections/_superusers/records/{dev_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // the roles aren't settings: not sent, not changed through them
    let (_, s) = as_(&app, &owner, "GET", "/api/settings", None).await;
    assert!(
        s.get("superuserRoles").is_none() && s.get("apiKeys").is_none(),
        "{s}"
    );
    let (status, _) = as_(
        &app,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "superuserRoles": {}, "apiKeys": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, me) = as_(&app, &dev, "GET", "/api/team/me", None).await;
    assert_eq!(me["role"], "developer", "unchanged");

    // there's always an owner
    let (_, team) = as_(&app, &owner, "GET", "/api/team", None).await;
    let owner_id = team["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "owner")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, res) = as_(
        &app,
        &owner,
        "PATCH",
        &format!("/api/team/members/{owner_id}"),
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, res) = as_(
        &app,
        &owner,
        "DELETE",
        &format!("/api/collections/_superusers/records/{owner_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    // with another owner, it can go
    let (status, _) = as_(
        &app,
        &owner,
        "PATCH",
        &format!("/api/team/members/{dev_id}"),
        Some(json!({ "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, me) = as_(&app, &dev, "GET", "/api/team/me", None).await;
    assert_eq!(me["role"], "owner");
    let (status, _) = as_(
        &app,
        &owner,
        "PATCH",
        &format!("/api/team/members/{owner_id}"),
        Some(json!({ "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    tdb.drop_db().await;
}

/// A collection named like the file-token endpoint doesn't hide it from the refusal of file tokens
/// to API keys: the path is checked as sent, as well as with collection names resolved.
#[tokio::test]
async fn a_collection_named_token_leaves_file_tokens_refused_to_keys() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (status, res) = as_(
        &app,
        &owner,
        "POST",
        "/api/collections",
        Some(json!({ "name": "token", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, key) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "CI", "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let secret = key["key"].as_str().unwrap().to_string();
    let (status, res) = as_(&app, &secret, "POST", "/api/files/token", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    tdb.drop_db().await;
}

/// The file-token handler refuses an API key itself, whatever path reaches it: here it's mounted
/// without the guard, with a key's auth set as the guard would, so the refusal can only come from
/// the handler.
#[tokio::test]
async fn the_file_token_handler_refuses_api_keys_without_the_guard() {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    let signed_in = slonbase::auth::authenticate(&core, &owner).await;
    assert!(signed_in.superuser.is_some());
    let mut by_key = signed_in.clone();
    by_key.credential.api_key = Some("key-id".into());
    let send = |auth: slonbase::auth::RequestAuth| {
        let router = axum::Router::new()
            .route(
                "/api/files/token",
                axum::routing::post(slonbase::records::files::token),
            )
            .with_state(app.clone());
        async move {
            let mut req = Request::builder()
                .method("POST")
                .uri("/api/files/token")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(slonbase::guard::ResolvedAuth(auth));
            router.oneshot(req).await.unwrap().status()
        }
    };
    assert_eq!(send(by_key).await, StatusCode::FORBIDDEN);
    // the same handler gives the signed-in superuser a token
    assert_eq!(send(signed_in).await, StatusCode::OK);
    tdb.drop_db().await;
}

#[tokio::test]
async fn api_keys() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    as_(
        &app,
        &owner,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;

    // a key, shown once
    let (status, key) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "CI reader", "role": "viewer" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let secret = key["key"].as_str().unwrap().to_string();
    assert!(secret.starts_with("sb_") && secret.len() > 40);
    assert!(secret.starts_with(key["prefix"].as_str().unwrap()));
    let (_, team) = as_(&app, &owner, "GET", "/api/team", None).await;
    let listed = team["apiKeys"].to_string();
    assert!(!listed.contains(&secret), "never shown again");
    assert!(!listed.contains("hash"), "{listed}");

    // it acts for the superuser, with its role
    let (status, _) = as_(&app, &secret, "GET", "/api/collections/posts/records", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = as_(
        &app,
        &secret,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, me) = as_(&app, &secret, "GET", "/api/team/me", None).await;
    assert_eq!(me["role"], "viewer");
    // keys make no file tokens (those would act with the superuser's role)
    let (status, _) = as_(&app, &secret, "POST", "/api/files/token", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // a wrong key is no one
    let (status, _) = as_(&app, &format!("{secret}x"), "GET", "/api/settings", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // keys can be held to IPs (tests come from no IP: refused)
    let (_, limited) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "office", "role": "admin", "allowedIPs": ["10.0.0.0/8"] })),
    )
    .await;
    let (status, _) = as_(
        &app,
        limited["key"].as_str().unwrap(),
        "GET",
        "/api/settings",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // no key above its maker's role
    let (status, writer) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "deploy", "role": "admin", "expiresDays": 30 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!writer["expires"].as_str().unwrap().is_empty());
    let writer_key = writer["key"].as_str().unwrap().to_string();
    let (status, res) = as_(
        &app,
        &writer_key,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "escalate", "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    // nor a key that outlives it: a key makes and deletes no keys (an expiring or
    // address-limited one could otherwise replace itself with one that is neither)
    let (status, res) = as_(
        &app,
        &writer_key,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "forever", "role": "admin", "expiresDays": 0, "allowedIPs": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    let (status, _) = as_(
        &app,
        &writer_key,
        "DELETE",
        &format!("/api/team/keys/{}", key["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, team) = as_(&app, &writer_key, "GET", "/api/team", None).await;
    assert!(team["apiKeys"].as_array().unwrap().len() >= 3);
    let (status, _) = as_(
        &app,
        &writer_key,
        "POST",
        "/api/collections/posts/records",
        Some(json!({ "title": "via key" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // revoked
    let (status, _) = as_(
        &app,
        &owner,
        "DELETE",
        &format!("/api/team/keys/{}", key["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = as_(&app, &secret, "GET", "/api/settings", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    tdb.drop_db().await;
}

/// What an admin may not do to reach an owner's account, what a key is refused rather than
/// made without, and a new superuser that has its role from the start.
#[tokio::test]
async fn limits_of_roles_and_keys() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (_, admin) = member(&app, &owner, "lead@example.com", "admin").await;

    // where mail and links go is for owners
    for body in [
        json!({ "smtp": { "enabled": true, "host": "mail.example.net", "port": 25 } }),
        json!({ "mailLayout": { "enabled": true,
                "html": "{CONTENT}<img src=\"https://elsewhere.example.net/{TOKEN}\">" } }),
        json!({ "meta": { "appURL": "https://elsewhere.example.net" } }),
        json!({ "superuserIPs": ["203.0.113.0/24"] }),
    ] {
        let (status, res) = as_(&app, &admin, "PATCH", "/api/settings", Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}: {res}");
    }
    let (status, res) = as_(
        &app,
        &admin,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Renamed" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // a limit of a key that can't be read, or is misspelled, is an error, not a key without it
    for (field, value) in [
        ("expiresDays", json!("30")),
        ("expiresDays", json!("")),
        ("expiresDays", json!(1.5)),
        ("allowedIPs", json!("203.0.113.7")),
        ("allowedIPs", json!([7])),
        ("expires", json!("2027-01-01")),
        ("allowedIps", json!(["203.0.113.7"])),
        ("role", json!("admim")),
        ("role", json!(1)),
    ] {
        let mut body = json!({ "name": "k", "role": "viewer" });
        body[field] = value.clone();
        let (status, res) = as_(&app, &owner, "POST", "/api/team/keys", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field} {value}: {res}");
        assert!(res["data"][field].is_object(), "{res}");
    }
    let (_, team) = as_(&app, &owner, "GET", "/api/team", None).await;
    assert!(
        !team["apiKeys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k["name"] == "k"),
        "{team}"
    );
    // without a role or limits: a viewer that doesn't expire
    let (status, key) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "plain", "role": null })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    assert_eq!(
        (&key["role"], &key["expires"]),
        (&json!("viewer"), &json!(""))
    );

    // the role is given with the account, or neither is made
    let account = |email: &str| {
        json!({ "email": email, "password": "member-password-1",
                "passwordConfirm": "member-password-1" })
    };
    let records = "/api/collections/_superusers/records";
    let (status, res) = as_(
        &app,
        &owner,
        "POST",
        &format!("{records}?role=nobody"),
        Some(account("new@example.com")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, made) = as_(
        &app,
        &owner,
        "POST",
        &format!("{records}?role=viewer"),
        Some(account("new@example.com")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let (_, team) = as_(&app, &owner, "GET", "/api/team", None).await;
    let listed = team["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == made["id"])
        .unwrap();
    assert_eq!(listed["role"], "viewer", "{team}");

    // a token for another lasts as long as asked, or isn't made
    let id = made["id"].as_str().unwrap();
    let uri = format!("/api/collections/_superusers/impersonate/{id}");
    for duration in [json!("60"), json!(1.5), json!(true)] {
        let (status, res) = as_(
            &app,
            &owner,
            "POST",
            &uri,
            Some(json!({ "duration": duration })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{duration}: {res}");
    }
    tdb.drop_db().await;
}
