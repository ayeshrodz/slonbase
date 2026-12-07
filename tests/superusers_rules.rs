//! The `_superusers` collection keeps its API rules null (superusers only), for every caller.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use axum::http::StatusCode;
use serde_json::json;

use common::*;

#[tokio::test]
async fn the_superusers_rules_cannot_be_opened() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    for rule in [
        "createRule",
        "listRule",
        "viewRule",
        "updateRule",
        "deleteRule",
    ] {
        let (status, res) = request(
            &app,
            "PATCH",
            "/api/collections/_superusers",
            &[("authorization", auth.as_str())],
            Some(json!({ rule: "" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{rule}: {res}");
        assert!(res["data"][rule]["message"].is_string(), "{rule}: {res}");
    }
    // guests still can't create a superuser
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/_superusers/records",
        &[],
        Some(json!({ "email": "evil@example.com", "password": "a-long-password-1", "passwordConfirm": "a-long-password-1" })),
    )
    .await;
    assert!(!status.is_success(), "{status} {res}");
    // and the rules stay as they are
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/_superusers",
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res["createRule"].is_null(), "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn the_manage_rule_and_the_provider_links_stay_closed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    for (collection, body, field) in [
        ("_superusers", json!({ "manageRule": "" }), "manageRule"),
        ("_externalAuths", json!({ "createRule": "" }), "createRule"),
        (
            "_externalAuths",
            json!({ "updateRule": "@request.auth.id != ''" }),
            "updateRule",
        ),
    ] {
        let (status, res) = request(
            &app,
            "PATCH",
            &format!("/api/collections/{collection}"),
            &[("authorization", auth.as_str())],
            Some(body),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{collection} {field}: {res}"
        );
        assert!(res["data"][field]["message"].is_string(), "{res}");
    }
    // the sign-in rule is still the superusers' to change
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/collections/_superusers",
        &[("authorization", auth.as_str())],
        Some(json!({ "authRule": "verified = true" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_import_cannot_open_the_superusers_rules() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/_superusers",
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let mut opened = res.clone();
    opened["createRule"] = json!("");
    let (status, res) = request(
        &app,
        "PUT",
        "/api/collections/import",
        &[("authorization", auth.as_str())],
        Some(json!({ "collections": [opened], "deleteMissing": false })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["data"]["collections"]["0"]["createRule"]["message"].is_string()
            || res.to_string().contains("createRule"),
        "{res}"
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn rules_stored_by_an_earlier_version_are_ignored_on_load() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app(&tdb).await;
    drop(app);
    // what an older version let a superuser save
    admin_exec(
        &tdb.url,
        r#"UPDATE _slonbase.collections
           SET data = data || '{"listRule":"","viewRule":"","createRule":"","updateRule":"","deleteRule":"","manageRule":""}'::jsonb
           WHERE name = '_superusers'"#,
    )
    .await;
    admin_exec(
        &tdb.url,
        r#"UPDATE _slonbase.collections
           SET data = data || '{"createRule":"","updateRule":""}'::jsonb
           WHERE name = '_externalAuths'"#,
    )
    .await;
    // a new instance on the same database
    let (_dir2, config2) = temp_config();
    let app = new_app(&config2, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    // what was loaded, not only what the requests below enforce
    let registry = app.core().unwrap().registry();
    let su = registry.get("_superusers").unwrap();
    assert!(
        su.list_rule.is_none()
            && su.view_rule.is_none()
            && su.create_rule.is_none()
            && su.update_rule.is_none()
            && su.delete_rule.is_none()
            && su.auth.as_ref().unwrap().manage_rule.is_none()
    );
    let ext = registry.get("_externalAuths").unwrap();
    assert!(ext.create_rule.is_none() && ext.update_rule.is_none());
    let (status, res) = request(
        &app,
        "GET",
        "/api/collections/_superusers/records",
        &[],
        None,
    )
    .await;
    assert!(!status.is_success(), "{status} {res}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/_superusers/records",
        &[],
        Some(json!({ "email": "evil@example.com", "password": "a-long-password-1", "passwordConfirm": "a-long-password-1" })),
    )
    .await;
    assert!(!status.is_success(), "{status} {res}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/_externalAuths/records",
        &[],
        Some(json!({ "collectionRef": "x", "recordRef": "y", "provider": "google", "providerId": "z" })),
    )
    .await;
    assert!(!status.is_success(), "{status} {res}");
    tdb.drop_db().await;
}
