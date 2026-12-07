//! A restricted dashboard role (developer, admin, viewer) must not reach what its role forbids by
//! another route to the same thing: the collection's id instead of its name, a batch request,
//! an import, a project's collections. See `setup_flow.rs` for how to point the tests at a
//! database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

const SUPERUSERS_ID: &str = "pbc_3142635823";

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

async fn member(app: &Arc<App>, owner: &str, email: &str, role: &str) -> String {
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
    login["token"].as_str().unwrap().to_string()
}

async fn superuser_count(app: &Arc<App>, owner: &str) -> u64 {
    let (_, list) = as_(
        app,
        owner,
        "GET",
        "/api/collections/_superusers/records",
        None,
    )
    .await;
    list["totalItems"].as_u64().unwrap()
}

#[tokio::test]
async fn restricted_roles_cannot_reach_superusers_another_way() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (_, posts) = as_(
        &app,
        &owner,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    let posts_id = posts["id"].as_str().unwrap().to_string();
    let developer = member(&app, &owner, "dev@example.com", "developer").await;
    let admin = member(&app, &owner, "lead@example.com", "admin").await;
    let viewer = member(&app, &owner, "viewer@example.com", "viewer").await;
    // batch requests are off by default
    let (status, res) = as_(
        &app,
        &owner,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let before = superuser_count(&app, &owner).await;

    let new_account = |n: u32| {
        json!({
            "email": format!("planted{n}@example.com"),
            "password": "planted-password-1",
            "passwordConfirm": "planted-password-1"
        })
    };

    // the same operation by name and by id: refused for every restricted role
    let mut n = 0;
    for (who, token) in [
        ("developer", &developer),
        ("admin", &admin),
        ("viewer", &viewer),
    ] {
        for target in [
            "_superusers",
            SUPERUSERS_ID,
            "%5Fsuperusers",
            "_%73uperusers",
        ] {
            n += 1;
            let (status, res) = as_(
                &app,
                token,
                "POST",
                &format!("/api/collections/{target}/records"),
                Some(new_account(n)),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: create via {target}: {res}"
            );

            let (status, res) = as_(
                &app,
                token,
                "PATCH",
                &format!("/api/collections/{target}"),
                Some(json!({ "listRule": "" })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: change {target}: {res}"
            );

            let (status, res) = as_(
                &app,
                token,
                "DELETE",
                &format!("/api/collections/{target}/records/{}", "x".repeat(15)),
                None,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: delete in {target}: {res}"
            );

            let (status, res) = as_(
                &app,
                token,
                "DELETE",
                &format!("/api/collections/{target}/truncate"),
                None,
            )
            .await;
            assert!(
                status.is_client_error(),
                "{who}: truncate {target}: {status} {res}"
            );
        }
    }

    // a batch can't do what a direct request can't
    for (who, token) in [
        ("developer", &developer),
        ("admin", &admin),
        ("viewer", &viewer),
    ] {
        for target in [
            "_superusers",
            SUPERUSERS_ID,
            "%5Fsuperusers",
            "_%73uperusers",
        ] {
            n += 1;
            let (status, res) = as_(
                &app,
                token,
                "POST",
                "/api/batch",
                Some(json!({ "requests": [
                    { "method": "POST", "url": format!("/api/collections/{target}/records"), "body": new_account(n) }
                ]})),
            )
            .await;
            assert!(
                !status.is_success(),
                "{who}: batch create via {target}: {status} {res}"
            );
        }
    }
    // nor link an account of an OAuth2 provider to a superuser (which would sign in as them), by
    // name, by id, or in a batch
    let (_, owner_record) = as_(
        &app,
        &owner,
        "POST",
        "/api/collections/_superusers/auth-refresh",
        None,
    )
    .await;
    let link = json!({
        "collectionRef": SUPERUSERS_ID,
        "recordRef": owner_record["record"]["id"],
        "provider": "github",
        "providerId": "planted",
    });
    for (who, token) in [("developer", &developer), ("admin", &admin)] {
        for target in ["_externalAuths", "pbc_2281828961", "%5FexternalAuths"] {
            let (status, res) = as_(
                &app,
                token,
                "POST",
                &format!("/api/collections/{target}/records"),
                Some(link.clone()),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: link via {target}: {res}"
            );
            let (status, res) = as_(
                &app,
                token,
                "POST",
                "/api/batch",
                Some(json!({ "requests": [
                    { "method": "POST", "url": format!("/api/collections/{target}/records"), "body": link }
                ]})),
            )
            .await;
            assert!(
                !status.is_success(),
                "{who}: batch link via {target}: {status} {res}"
            );
        }
        let (status, _) = as_(
            &app,
            token,
            "GET",
            "/api/collections/_externalAuths/records",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{who} still reads them");
    }
    let (_, links) = as_(
        &app,
        &owner,
        "GET",
        "/api/collections/_externalAuths/records",
        None,
    )
    .await;
    assert_eq!(links["totalItems"], 0, "{links}");

    // an ordinary batch still works for a developer, and a mixed one commits nothing
    let (status, res) = as_(
        &app,
        &developer,
        "POST",
        "/api/batch",
        Some(json!({ "requests": [
            { "method": "POST", "url": "/api/collections/posts/records", "body": { "title": "ok" } }
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    n += 1;
    let (status, res) = as_(
        &app,
        &developer,
        "POST",
        "/api/batch",
        Some(json!({ "requests": [
            { "method": "POST", "url": "/api/collections/posts/records", "body": { "title": "must not stay" } },
            { "method": "POST", "url": format!("/api/collections/{SUPERUSERS_ID}/records"), "body": new_account(n) }
        ]})),
    )
    .await;
    assert!(!status.is_success(), "mixed batch: {status} {res}");
    let (_, list) = as_(
        &app,
        &owner,
        "GET",
        "/api/collections/posts/records?filter=title%3D%27must%20not%20stay%27",
        None,
    )
    .await;
    assert_eq!(
        list["totalItems"], 0,
        "the mixed batch left a record: {list}"
    );

    // an import can't replace the superusers collection either (by name or id)
    for who_token in [&developer, &admin] {
        let (status, res) = as_(
            &app,
            who_token,
            "PUT",
            "/api/collections/import",
            Some(json!({ "collections": [
                { "id": SUPERUSERS_ID, "name": "_superusers", "type": "auth", "listRule": "", "viewRule": "" }
            ], "deleteMissing": false })),
        )
        .await;
        assert!(!status.is_success(), "import: {status} {res}");
    }

    // ordinary collections, by name or id, still work for a developer
    for target in ["posts", posts_id.as_str()] {
        let (status, res) = as_(
            &app,
            &developer,
            "POST",
            &format!("/api/collections/{target}/records"),
            Some(json!({ "title": "fine" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "developer: {target}: {res}");
    }
    // and nothing was planted or changed
    assert_eq!(superuser_count(&app, &owner).await, before);
    let (_, su) = as_(
        &app,
        &owner,
        "GET",
        &format!("/api/collections/{SUPERUSERS_ID}"),
        None,
    )
    .await;
    assert_ne!(su["listRule"], "", "{su}");

    tdb.drop_db().await;
}

/// An API key acts for its superuser, with at most its own role: it must not be able to change
/// the credentials of the owner it belongs to, or end its sessions.
#[tokio::test]
async fn api_keys_cannot_edit_their_owner() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (_, me) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    for role in ["viewer", "developer", "admin"] {
        let (status, key) = as_(
            &app,
            &owner,
            "POST",
            "/api/team/keys",
            Some(json!({ "name": format!("{role} key"), "role": role })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{key}");
        let key = key["key"].as_str().unwrap().to_string();
        for target in [
            "_superusers",
            SUPERUSERS_ID,
            "%5Fsuperusers",
            "_%73uperusers",
        ] {
            let uri = format!("/api/collections/{target}/records/{owner_id}");
            let (status, res) = as_(
                &app,
                &key,
                "PATCH",
                &uri,
                Some(json!({ "password": "hijacked-password-1", "passwordConfirm": "hijacked-password-1" })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{role} key: change owner via {target}: {res}"
            );
            let (status, res) =
                as_(&app, &key, "POST", &format!("{uri}/revoke-tokens"), None).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{role} key: revoke owner's tokens via {target}: {res}"
            );
        }
    }
    // the owner's password is unchanged, and the owner's own session can still change it
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, res) = as_(
        &app,
        &owner,
        "PATCH",
        &format!("/api/collections/_superusers/records/{owner_id}"),
        Some(json!({ "password": "new-owner-password-1", "passwordConfirm": "new-owner-password-1", "oldPassword": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    tdb.drop_db().await;
}

/// A percent-encoded collection name is the same collection to the guard as to the handler:
/// a restricted role can't make an owner, change one, or sign in as one by encoding a letter of
/// `_superusers` (the router decodes it; the guard once read it as written).
#[tokio::test]
async fn an_encoded_collection_name_is_the_same_collection() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (_, me) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    let developer = member(&app, &owner, "dev@example.com", "developer").await;
    let admin = member(&app, &owner, "lead@example.com", "admin").await;
    let (status, key) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "admin key", "role": "admin" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let admin_key = key["key"].as_str().unwrap().to_string();
    let before = superuser_count(&app, &owner).await;
    for (who, token) in [
        ("developer", &developer),
        ("admin", &admin),
        ("admin key", &admin_key),
    ] {
        for target in [
            "%5Fsuperusers",
            "%5fsuperusers",
            "_super%75sers",
            "%5F%73%75%70%65%72%75%73%65%72%73",
        ] {
            let (status, res) = as_(
                &app,
                token,
                "POST",
                &format!("/api/collections/{target}/records"),
                Some(json!({ "email": "planted@example.com", "password": "planted-password-1", "passwordConfirm": "planted-password-1" })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: create via {target}: {res}"
            );
            let (status, res) = as_(
                &app,
                token,
                "PATCH",
                &format!("/api/collections/{target}/records/{owner_id}"),
                Some(json!({ "password": "hijacked-password-1", "passwordConfirm": "hijacked-password-1" })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: change owner via {target}: {res}"
            );
            let (status, res) = as_(
                &app,
                token,
                "DELETE",
                &format!("/api/collections/{target}/records/{owner_id}"),
                None,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: delete owner via {target}: {res}"
            );
            let (status, res) = as_(
                &app,
                token,
                "POST",
                &format!("/api/collections/{target}/impersonate/{owner_id}"),
                Some(json!({})),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: impersonate owner via {target}: {res}"
            );
        }
        // a segment the handler couldn't read as a collection is refused outright
        for target in ["%FF", "_superusers%2Frecords"] {
            let (status, res) = as_(
                &app,
                token,
                "POST",
                &format!("/api/collections/{target}/records"),
                Some(json!({})),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{who}: {target}: {res}");
        }
    }
    assert_eq!(superuser_count(&app, &owner).await, before);
    // the owner's password is unchanged
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // an owner addresses the collection however they like
    let (status, res) = as_(
        &app,
        &owner,
        "GET",
        "/api/collections/%5Fsuperusers/records",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    tdb.drop_db().await;
}

/// The last owner can't be deleted, by name or by id, while other superusers remain.
#[tokio::test]
async fn the_last_owner_stays() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (_, me) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    member(&app, &owner, "viewer@example.com", "viewer").await;
    for target in ["_superusers", SUPERUSERS_ID] {
        let (status, res) = as_(
            &app,
            &owner,
            "DELETE",
            &format!("/api/collections/{target}/records/{owner_id}"),
            None,
        )
        .await;
        assert!(
            status.is_client_error(),
            "delete last owner via {target}: {status} {res}"
        );
    }
    let (status, _) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    assert_eq!(status, StatusCode::OK, "the owner is still there");

    tdb.drop_db().await;
}

/// The SQL console reads every table (password hashes, token keys, the signing secret): only
/// owners may use it, whatever the console's own settings.
#[tokio::test]
async fn only_owners_use_the_sql_console() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let developer = member(&app, &owner, "dev@example.com", "developer").await;
    let admin = member(&app, &owner, "lead@example.com", "admin").await;
    let viewer = member(&app, &owner, "viewer@example.com", "viewer").await;
    // the console is off by default (which refuses everyone, so it proves nothing): a second
    // instance on the same database has it on
    let (_dir2, config) = temp_config();
    std::fs::write(&config, "[server]\nsql_console = true\n").unwrap();
    let app = new_app(&config, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    let query = json!({ "query": "SELECT 1 AS one" });
    let (status, res) = as_(&app, &owner, "POST", "/api/sql", Some(query.clone())).await;
    assert_eq!(status, StatusCode::OK, "the owner can use it: {res}");
    for (who, token) in [
        ("developer", &developer),
        ("admin", &admin),
        ("viewer", &viewer),
    ] {
        let (status, res) = as_(&app, token, "POST", "/api/sql", Some(query.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{who}: {res}");
        assert!(
            !res.to_string().contains("disabled"),
            "{who} was refused by the role, not by the console being off: {res}"
        );
    }

    // a view's query is SQL run as slonbase's role too: trying one, making one, changing one's
    // query and importing one are the owners', like the console
    let reads_hashes = "SELECT id, password AS hash FROM _superusers";
    let (status, res) = as_(
        &app,
        &owner,
        "POST",
        "/api/collections",
        Some(json!({ "name": "people_view", "type": "view", "viewQuery": "SELECT id, email FROM _superusers" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the owner makes a view: {res}");
    // a viewer changes nothing, a view's query least of all
    for (method, uri, body) in [
        (
            "POST",
            "/api/collections/meta/dry-run-view",
            json!({ "query": reads_hashes }),
        ),
        (
            "POST",
            "/api/collections",
            json!({ "name": "viewer_view", "type": "view", "viewQuery": reads_hashes }),
        ),
        (
            "PATCH",
            "/api/collections/people_view",
            json!({ "viewQuery": reads_hashes }),
        ),
        (
            "PUT",
            "/api/collections/import",
            json!({ "collections": [{ "name": "people_view", "viewQuery": reads_hashes }] }),
        ),
    ] {
        let (status, res) = as_(&app, &viewer, method, uri, Some(body)).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "viewer: {method} {uri}: {res}"
        );
    }
    for (who, token) in [("developer", &developer), ("admin", &admin)] {
        let attempts = [
            (
                "POST",
                "/api/collections/meta/dry-run-view".to_string(),
                json!({ "query": reads_hashes }),
            ),
            (
                "POST",
                "/api/collections".to_string(),
                json!({ "name": format!("{who}_view"), "type": "view", "viewQuery": reads_hashes }),
            ),
            (
                "PATCH",
                "/api/collections/people_view".to_string(),
                json!({ "viewQuery": reads_hashes }),
            ),
            (
                "PUT",
                "/api/collections/import".to_string(),
                json!({ "collections": [
                    { "name": format!("{who}_imported"), "type": "view", "viewQuery": reads_hashes }
                ] }),
            ),
            // (an existing view's query, without saying it's a view: it is one once merged)
            (
                "PUT",
                "/api/collections/import".to_string(),
                json!({ "collections": [{ "name": "people_view", "viewQuery": reads_hashes }] }),
            ),
        ];
        for (method, uri, body) in attempts {
            let (status, res) = as_(&app, token, method, &uri, Some(body)).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: {method} {uri}: {res}"
            );
        }
        // what isn't the query stays theirs to change
        let (status, res) = as_(
            &app,
            token,
            "PATCH",
            "/api/collections/people_view",
            Some(json!({ "listRule": "" })),
        )
        .await;
        assert!(status.is_success(), "{who}: a view's rule: {res}");
        // also when the whole collection is sent back, its query unchanged, as the dashboard does
        let (status, res) = as_(
            &app,
            token,
            "PATCH",
            "/api/collections/people_view",
            Some(json!({ "listRule": "", "viewQuery": "SELECT id, email FROM _superusers" })),
        )
        .await;
        assert!(
            status.is_success(),
            "{who}: a view sent back unchanged: {res}"
        );
        // and importing it as it is, even with an empty id (found by its name, as the import does)
        let (status, res) = as_(
            &app,
            token,
            "PUT",
            "/api/collections/import",
            Some(json!({ "collections": [{
                "id": "", "name": "people_view", "type": "view",
                "viewQuery": "SELECT id, email FROM _superusers",
            }] })),
        )
        .await;
        assert!(
            status.is_success(),
            "{who}: an unchanged view imported: {res}"
        );
        // and connecting a database from elsewhere is an owner's
        let (status, res) = as_(
            &app,
            token,
            "POST",
            "/api/projects",
            Some(
                json!({ "name": "elsewhere", "superuserEmail": "a@example.com",
                         "superuserPassword": "0123456789",
                         "databaseUrl": "postgres://u:p@127.0.0.1:1/other" }),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{who}: connect a database: {res}"
        );
    }
    tdb.drop_db().await;
}

/// Two owners deleting each other at the same moment: one of the deletes is refused, since
/// the other owner is gone by then.
#[tokio::test]
async fn owners_deleting_each_other_leave_one() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, first, _dir) = ready_app(&tdb).await;
    let second = member(&app, &first, "second-owner@example.com", "owner").await;
    let (_, me) = as_(&app, &first, "GET", "/api/team/me", None).await;
    let (_, other) = as_(&app, &second, "GET", "/api/team/me", None).await;
    let (first_id, second_id) = (
        me["id"].as_str().unwrap().to_string(),
        other["id"].as_str().unwrap().to_string(),
    );
    assert_eq!(superuser_count(&app, &first).await, 2);

    let delete = |token: String, id: String| {
        let app = app.clone();
        async move {
            as_(
                &app,
                &token,
                "DELETE",
                &format!("/api/collections/_superusers/records/{id}"),
                None,
            )
            .await
            .0
        }
    };
    let (a, b) = tokio::join!(
        delete(first.clone(), second_id),
        delete(second.clone(), first_id)
    );
    // one delete goes through; the other is refused (as the last owner, or, if the first
    // had finished before its caller was authenticated, as no longer signed in)
    let ok = [a, b]
        .iter()
        .filter(|s| **s == StatusCode::NO_CONTENT)
        .count();
    assert_eq!(ok, 1, "exactly one delete goes through: {a} and {b}");
    let refused = if a == StatusCode::NO_CONTENT { b } else { a };
    assert!(
        matches!(
            refused,
            StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "the other is refused: {refused}"
    );
    // one owner remains, whichever it is
    let survivor = if a == StatusCode::NO_CONTENT {
        &first
    } else {
        &second
    };
    assert_eq!(superuser_count(&app, survivor).await, 1);
    tdb.drop_db().await;
}

/// A connection of another instance, with its transaction holding the database-wide lock of
/// changes to the owners.
async fn another_instance_holds_the_owners_lock(
    tdb: &TestDb,
) -> (tokio_postgres::Client, tokio::task::JoinHandle<()>) {
    let (client, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    let handle = tokio::spawn(async move {
        let _ = connection.await;
    });
    client.batch_execute("BEGIN").await.unwrap();
    client
        .execute(
            "SELECT pg_advisory_xact_lock($1)",
            &[&slonbase::roles::OWNERS_LOCK_KEY],
        )
        .await
        .unwrap();
    (client, handle)
}

/// Runs `request` while another instance holds the database-wide owners lock: it must not go
/// on until the lock is released, and its status then is returned.
async fn waits_for_the_owners_lock(
    tdb: &TestDb,
    request: impl std::future::Future<Output = StatusCode> + Send + 'static,
) -> StatusCode {
    let (other_instance, handle) = another_instance_holds_the_owners_lock(tdb).await;
    let task = tokio::spawn(request);
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(!task.is_finished(), "it went on without the lock");
    other_instance.batch_execute("COMMIT").await.unwrap();
    let status = task.await.unwrap();
    handle.abort();
    status
}

/// The owners of a team, by role, as the first owner sees them.
async fn roles_of(app: &Arc<App>, token: &str) -> Vec<String> {
    let (_, team) = as_(app, token, "GET", "/api/team", None).await;
    let mut roles: Vec<String> = team["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap().to_string())
        .collect();
    roles.sort();
    roles
}

/// The check that an owner remains and the delete are one step across instances, too: while
/// another instance changes the owners (it holds the database-wide lock), a role change, a
/// delete and a batch with a delete each wait for it, and then go through.
#[tokio::test]
async fn changes_to_the_owners_wait_for_another_instance() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, first, _dir) = ready_app(&tdb).await;
    let second = member(&app, &first, "second-owner@example.com", "owner").await;
    let (_, other) = as_(&app, &second, "GET", "/api/team/me", None).await;
    let second_id = other["id"].as_str().unwrap().to_string();
    let third = member(&app, &first, "third@example.com", "viewer").await;
    let (_, other) = as_(&app, &third, "GET", "/api/team/me", None).await;
    let third_id = other["id"].as_str().unwrap().to_string();
    let fourth = member(&app, &first, "fourth@example.com", "viewer").await;
    let (_, other) = as_(&app, &fourth, "GET", "/api/team/me", None).await;
    let fourth_id = other["id"].as_str().unwrap().to_string();

    let (status, res) = as_(
        &app,
        &first,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        roles_of(&app, &first).await,
        ["owner", "owner", "viewer", "viewer"]
    );

    // a role change
    let status = waits_for_the_owners_lock(&tdb, {
        let (app, first, id) = (app.clone(), first.clone(), second_id.clone());
        async move {
            as_(
                &app,
                &first,
                "PATCH",
                &format!("/api/team/members/{id}"),
                Some(json!({ "role": "admin" })),
            )
            .await
            .0
        }
    })
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        roles_of(&app, &first).await,
        ["admin", "owner", "viewer", "viewer"]
    );

    // a delete
    let status = waits_for_the_owners_lock(&tdb, {
        let (app, first, id) = (app.clone(), first.clone(), third_id.clone());
        async move {
            as_(
                &app,
                &first,
                "DELETE",
                &format!("/api/collections/_superusers/records/{id}"),
                None,
            )
            .await
            .0
        }
    })
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(superuser_count(&app, &first).await, 3);

    // a batch with a delete
    let status = waits_for_the_owners_lock(&tdb, {
        let (app, first, id) = (app.clone(), first.clone(), fourth_id.clone());
        async move {
            as_(
                &app,
                &first,
                "POST",
                "/api/batch",
                Some(json!({ "requests": [{
                    "method": "DELETE",
                    "url": format!("/api/collections/_superusers/records/{id}"),
                }] })),
            )
            .await
            .0
        }
    })
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(superuser_count(&app, &first).await, 2);
    tdb.drop_db().await;
}

/// Two owners deleting each other through two instances on one database: one delete is
/// refused, and an owner remains, every time.
#[tokio::test]
async fn owners_deleting_each_other_through_two_instances_leave_one() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first_app, first, _dir) = ready_app(&tdb).await;
    // a second instance on the same database
    let (_dir2, config2) = temp_config();
    let second_app = new_app(&config2, Some(tdb.url.clone()));
    second_app.bootstrap().await.unwrap();
    two_instances_delete_each_other(&tdb, &first_app, &first, &second_app).await;
    tdb.drop_db().await;
}

/// The same with the smallest pools (a connection or two each, which is supported): the lock
/// is on the transaction that deletes, so it needs no connection of its own.
#[tokio::test]
async fn owners_deleting_each_other_through_small_pools_leave_one() {
    for (first_pool, second_pool) in [(1, 2), (2, 1), (1, 1)] {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let (first_app, first, _dir) = ready_app_with_file(
            &tdb,
            &format!("[database]\nmax_connections = {first_pool}\n"),
        )
        .await;
        let (_dir2, config2) = temp_config();
        let second_app = new_app_configured(
            &config2,
            Some(tdb.url.clone()),
            slonbase::Extensions::default(),
            |o| o.max_connections = Some(second_pool),
        );
        second_app.bootstrap().await.unwrap();
        two_instances_delete_each_other(&tdb, &first_app, &first, &second_app).await;
        tdb.drop_db().await;
    }
}

/// Two owners, one on each instance, delete each other at the same moment.
async fn two_instances_delete_each_other(
    tdb: &TestDb,
    first_app: &Arc<App>,
    first: &str,
    second_app: &Arc<App>,
) {
    let (first_app, first) = (first_app.clone(), first.to_string());
    let second_app = second_app.clone();
    let second = member(&first_app, &first, "second-owner@example.com", "owner").await;
    // (a viewer, who remains whatever happens: the owners are what must not run out)
    member(&first_app, &first, "viewer@example.com", "viewer").await;
    let (_, me) = as_(&first_app, &first, "GET", "/api/team/me", None).await;
    let (_, other) = as_(&first_app, &second, "GET", "/api/team/me", None).await;
    let (first_id, second_id) = (
        me["id"].as_str().unwrap().to_string(),
        other["id"].as_str().unwrap().to_string(),
    );
    let delete = |app: Arc<App>, token: String, id: String| async move {
        as_(
            &app,
            &token,
            "DELETE",
            &format!("/api/collections/_superusers/records/{id}"),
            None,
        )
        .await
    };
    // a delete takes a second: both deletes would have passed the check for another owner
    // before either is done (without the database-wide lock, both would go through)
    admin_exec(
        &tdb.url,
        "CREATE FUNCTION slonbase.slow_delete() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN PERFORM pg_sleep(1); RETURN OLD; END $$;
         CREATE TRIGGER slow_delete BEFORE DELETE ON slonbase._superusers
         FOR EACH ROW EXECUTE FUNCTION slonbase.slow_delete();",
    )
    .await;
    let one = tokio::spawn(delete(first_app.clone(), first.clone(), second_id));
    let other = tokio::spawn(delete(second_app.clone(), second.clone(), first_id));
    let ((a, a_body), (b, b_body)) = (one.await.unwrap(), other.await.unwrap());
    let ok = [a, b]
        .iter()
        .filter(|s| **s == StatusCode::NO_CONTENT)
        .count();
    assert_eq!(ok, 1, "exactly one delete goes through: {a} and {b}");
    let survivor = if a == StatusCode::NO_CONTENT {
        &first
    } else {
        &second
    };
    let owners = roles_of(&first_app, survivor)
        .await
        .iter()
        .filter(|r| *r == "owner")
        .count();
    assert_eq!(owners, 1, "{a} and {b}");
    let (refused, body) = if a == StatusCode::NO_CONTENT {
        (b, b_body)
    } else {
        (a, a_body)
    };
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("last owner"),
        "the owner check refused it: {refused} {body}"
    );
}

/// A batch deleting every owner is refused like the same deletes one at a time, and so is
/// demoting the owner a delete would leave.
#[tokio::test]
async fn a_batch_cannot_delete_the_last_owners() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, first, _dir) = ready_app(&tdb).await;
    let second = member(&app, &first, "second-owner@example.com", "owner").await;
    let _viewer = member(&app, &first, "viewer-only@example.com", "viewer").await;
    let (status, res) = as_(
        &app,
        &first,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, me) = as_(&app, &first, "GET", "/api/team/me", None).await;
    let (_, other) = as_(&app, &second, "GET", "/api/team/me", None).await;
    let urls: Vec<String> = [&me, &other]
        .iter()
        .map(|m| {
            format!(
                "/api/collections/_superusers/records/{}",
                m["id"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(superuser_count(&app, &first).await, 3);

    let requests: Vec<Value> = urls
        .iter()
        .map(|url| json!({ "method": "DELETE", "url": url }))
        .collect();
    let (status, res) = as_(
        &app,
        &first,
        "POST",
        "/api/batch",
        Some(json!({ "requests": requests })),
    )
    .await;
    assert!(
        !status.is_success(),
        "both owners in one batch: {status} {res}"
    );
    assert_eq!(
        superuser_count(&app, &first).await,
        3,
        "nothing was deleted"
    );

    // one of them is fine, as it is directly
    let (status, res) = as_(
        &app,
        &first,
        "POST",
        "/api/batch",
        Some(json!({ "requests": [{ "method": "DELETE", "url": urls[1] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(superuser_count(&app, &first).await, 2);
    tdb.drop_db().await;
}

/// A pool with a connection or two (supported) has no connection to spare for the
/// database-wide lock: changes to the owners still go through, under this instance's lock.
#[tokio::test]
async fn owners_change_with_the_smallest_pools() {
    for size in [1, 2] {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let (app, first, _dir) =
            ready_app_with_file(&tdb, &format!("[database]\nmax_connections = {size}\n")).await;
        let second = member(&app, &first, &format!("second{size}@example.com"), "owner").await;
        let (_, other) = as_(&app, &second, "GET", "/api/team/me", None).await;
        let second_id = other["id"].as_str().unwrap().to_string();
        let (status, res) = as_(
            &app,
            &first,
            "PATCH",
            &format!("/api/team/members/{second_id}"),
            Some(json!({ "role": "admin" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "pool of {size}: {res}");
        let (status, res) = as_(
            &app,
            &first,
            "DELETE",
            &format!("/api/collections/_superusers/records/{second_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "pool of {size}: {res}");
        // a batch with a delete
        let (status, res) = as_(
            &app,
            &first,
            "PATCH",
            "/api/settings",
            Some(json!({ "batch": { "enabled": true } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "pool of {size}: {res}");
        let third = member(&app, &first, &format!("third{size}@example.com"), "viewer").await;
        let (_, other) = as_(&app, &third, "GET", "/api/team/me", None).await;
        let third_id = other["id"].as_str().unwrap().to_string();
        let (status, res) = as_(
            &app,
            &first,
            "POST",
            "/api/batch",
            Some(json!({ "requests": [{
                "method": "DELETE",
                "url": format!("/api/collections/_superusers/records/{third_id}"),
            }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "pool of {size}: {res}");
        tdb.drop_db().await;
    }
}

/// A viewer sees the settings without the details of the servers and addresses behind them;
/// everyone else sees them as before.
#[tokio::test]
async fn a_viewer_does_not_see_the_infrastructure_in_the_settings() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let viewer = member(&app, &owner, "viewer-settings@example.com", "viewer").await;
    let (status, res) = as_(
        &app,
        &owner,
        "PATCH",
        "/api/settings",
        Some(json!({
            "smtp": { "host": "smtp.internal.example", "username": "mailer", "port": 587 },
            "trustedProxy": { "headers": ["X-Forwarded-For"], "peers": ["10.0.0.0/8"] },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (status, seen) = as_(&app, &owner, "GET", "/api/settings", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(seen["smtp"]["host"], "smtp.internal.example");
    assert_eq!(seen["smtp"]["username"], "mailer");
    assert_eq!(seen["trustedProxy"]["peers"], json!(["10.0.0.0/8"]));

    let (status, seen) = as_(&app, &viewer, "GET", "/api/settings", None).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["smtp"]["host"], "");
    assert_eq!(seen["smtp"]["username"], "");
    assert_eq!(seen["smtp"]["port"], 587, "what isn't a detail stays");
    assert_eq!(seen["trustedProxy"]["peers"], json!([]));
    assert_eq!(seen["trustedProxy"]["headers"], json!(["X-Forwarded-For"]));
    assert_eq!(seen["smtp"]["password"], "", "secrets are never returned");

    // nor in the overview of the installations
    let (status, res) = as_(
        &app,
        &owner,
        "PATCH",
        "/api/settings",
        Some(json!({ "smtp": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, all) = as_(&app, &owner, "GET", "/api/projects/overview", None).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    let main = &all["items"][0];
    assert!(
        main["server"].is_string() && main["database"].is_string(),
        "{main}"
    );
    assert_eq!(main["config"]["smtpHost"], "smtp.internal.example");
    let (status, all) = as_(&app, &viewer, "GET", "/api/projects/overview", None).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    let main = &all["items"][0];
    assert!(
        main["server"].is_null() && main["database"].is_null(),
        "{main}"
    );
    assert_eq!(main["config"]["smtpHost"], "");
    assert_eq!(main["config"]["smtp"], true, "what is on stays");
    assert!(!all.to_string().contains("smtp.internal.example"), "{all}");
    tdb.drop_db().await;
}

/// A batch that deletes a superuser waits for the owners lock without its own timeout running:
/// the wait is the lock's (up to 30 seconds), not the batch's (a second here).
#[tokio::test]
async fn a_batch_waits_for_the_owners_lock_outside_its_own_timeout() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, first, _dir) = ready_app(&tdb).await;
    let viewer = member(&app, &first, "viewer-batch@example.com", "viewer").await;
    let (_, other) = as_(&app, &viewer, "GET", "/api/team/me", None).await;
    let viewer_id = other["id"].as_str().unwrap().to_string();
    let (status, res) = as_(
        &app,
        &first,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true, "timeout": 1 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (other_instance, handle) = another_instance_holds_the_owners_lock(&tdb).await;
    let task = tokio::spawn({
        let (app, first) = (app.clone(), first.clone());
        async move {
            as_(
                &app,
                &first,
                "POST",
                "/api/batch",
                Some(json!({ "requests": [{
                    "method": "DELETE",
                    "url": format!("/api/collections/_superusers/records/{viewer_id}"),
                }] })),
            )
            .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    assert!(!task.is_finished(), "it went on without the lock");
    other_instance.batch_execute("COMMIT").await.unwrap();
    let (status, res) = task.await.unwrap();
    handle.abort();
    assert_eq!(
        status,
        StatusCode::OK,
        "the batch's timeout didn't run: {res}"
    );
    tdb.drop_db().await;
}

/// Role changes made at the same moment all show in the roles this instance goes by.
#[tokio::test]
async fn role_changes_made_at_once_all_take_effect() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, first, _dir) = ready_app(&tdb).await;
    let mut ids = Vec::new();
    for n in 0..3 {
        let token = member(&app, &first, &format!("owner{n}@example.com"), "owner").await;
        let (_, me) = as_(&app, &token, "GET", "/api/team/me", None).await;
        ids.push(me["id"].as_str().unwrap().to_string());
    }
    let demote = |id: String| {
        let (app, first) = (app.clone(), first.clone());
        async move {
            as_(
                &app,
                &first,
                "PATCH",
                &format!("/api/team/members/{id}"),
                Some(json!({ "role": "admin" })),
            )
            .await
            .0
        }
    };
    let statuses = tokio::join!(
        demote(ids[0].clone()),
        demote(ids[1].clone()),
        demote(ids[2].clone())
    );
    assert_eq!(
        [statuses.0, statuses.1, statuses.2],
        [StatusCode::OK; 3],
        "all three changes go through"
    );
    assert_eq!(
        roles_of(&app, &first).await,
        ["admin", "admin", "admin", "owner"]
    );
    tdb.drop_db().await;
}

/// Settings changes made at the same moment on two instances sharing a database leave both with
/// the same settings, whatever order they commit and publish in.
#[tokio::test]
async fn settings_changed_on_two_instances_at_once_agree_afterwards() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // (one instance has a pool of one connection: a change that must read the settings again
    // can't be holding its connection while it does)
    let (first_app, first, _dir) =
        ready_app_with_file(&tdb, "[database]\nmax_connections = 1\n").await;
    let (_dir2, config2) = temp_config();
    let second_app = new_app(&config2, Some(tdb.url.clone()));
    second_app.bootstrap().await.unwrap();

    let mut tasks = Vec::new();
    for i in 0..12 {
        let (app, token) = if i % 2 == 0 {
            (first_app.clone(), first.clone())
        } else {
            (second_app.clone(), first.clone())
        };
        tasks.push(tokio::spawn(async move {
            as_(
                &app,
                &token,
                "PATCH",
                "/api/settings",
                Some(json!({ "meta": { "appName": format!("name {i}") } })),
            )
            .await
            .0
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap(), StatusCode::OK);
    }
    let name = |app: Arc<App>, token: String| async move {
        let (_, res) = as_(&app, &token, "GET", "/api/settings", None).await;
        res["meta"]["appName"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let mut agreed = false;
    for _ in 0..100 {
        let (a, b) = (
            name(first_app.clone(), first.clone()).await,
            name(second_app.clone(), first.clone()).await,
        );
        if a == b && a.starts_with("name ") {
            agreed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(agreed, "both instances end with the same settings");
    tdb.drop_db().await;
}

/// Settings changes to different sections made at the same moment, on two instances, all stay:
/// a request doesn't put back the sections it didn't change as it read them.
#[tokio::test]
async fn settings_changes_to_different_sections_at_once_all_stay() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first_app, first, _dir) = ready_app(&tdb).await;
    let (_dir2, config2) = temp_config();
    let second_app = new_app(&config2, Some(tdb.url.clone()));
    second_app.bootstrap().await.unwrap();
    let patches = [
        json!({ "meta": { "appName": "Changed" } }),
        json!({ "logs": { "maxDays": 11 } }),
        json!({ "batch": { "maxRequests": 77 } }),
        json!({ "meta": { "senderName": "Sender" } }),
        json!({ "rateLimits": { "enabled": true } }),
        json!({ "logs": { "minLevel": 4 } }),
    ];
    for _ in 0..3 {
        let mut tasks = Vec::new();
        for (i, patch) in patches.iter().enumerate() {
            let app = if i % 2 == 0 {
                first_app.clone()
            } else {
                second_app.clone()
            };
            let (token, patch) = (first.clone(), patch.clone());
            tasks.push(tokio::spawn(async move {
                as_(&app, &token, "PATCH", "/api/settings", Some(patch)).await
            }));
        }
        for task in tasks {
            let (status, res) = task.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{res}");
        }
        // (each instance hears of the other's changes shortly after they commit)
        let all_stayed = |seen: &Value| {
            seen["meta"]["appName"] == "Changed"
                && seen["meta"]["senderName"] == "Sender"
                && seen["logs"]["maxDays"] == 11
                && seen["logs"]["minLevel"] == 4
                && seen["batch"]["maxRequests"] == 77
                && seen["rateLimits"]["enabled"] == true
        };
        for app in [&first_app, &second_app] {
            let mut seen = Value::Null;
            for _ in 0..100 {
                seen = as_(app, &first, "GET", "/api/settings", None).await.1;
                if all_stayed(&seen) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(all_stayed(&seen), "{}", seen["logs"]);
        }
        // (again from the defaults' values, so each round changes them all)
        let (status, res) = as_(
            &first_app,
            &first,
            "PATCH",
            "/api/settings",
            Some(json!({ "meta": { "appName": "Back", "senderName": "Back" },
                         "logs": { "maxDays": 5, "minLevel": 0 }, "batch": { "maxRequests": 50 },
                         "rateLimits": { "enabled": false } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    tdb.drop_db().await;
}

/// Every written settings change has a higher revision than the one before, and a snapshot that
/// was read before a demotion committed is not published over it, whenever it arrives: this is
/// the order a reload that read early and published late would have, forced.
#[tokio::test]
async fn a_snapshot_read_before_a_demotion_cannot_replace_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, first, _dir) = ready_app(&tdb).await;
    let second = member(&app, &first, "second-demoted@example.com", "owner").await;
    let (_, other) = as_(&app, &second, "GET", "/api/team/me", None).await;
    let second_id = other["id"].as_str().unwrap().to_string();
    let core = app.core().unwrap();

    // a reload reads the settings while the second is an owner ...
    let before = {
        let client = core.db().get().await.unwrap();
        slonbase::settings::Settings::load(&client, core.secrets_key_for_tests())
            .await
            .unwrap()
    };
    // ... and the demotion commits and is published before that read reaches the cache
    let (status, res) = as_(
        &app,
        &first,
        "PATCH",
        &format!("/api/team/members/{second_id}"),
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let after = core.settings().revision;
    assert!(
        after > before.revision,
        "{after} is newer than {}",
        before.revision
    );
    assert_eq!(
        slonbase::roles::role_of(&core, &second_id),
        slonbase::roles::Role::Admin
    );

    assert!(
        !core.publish_settings(before),
        "the older snapshot is not published"
    );
    assert_eq!(
        slonbase::roles::role_of(&core, &second_id),
        slonbase::roles::Role::Admin,
        "and the owner role does not come back"
    );
    assert_eq!(core.settings().revision, after);
    tdb.drop_db().await;
}

/// A link to an OAuth2 provider signs in as the account it names, so a restricted role must not be
/// able to change those links by any route: their records (by name or id, in a batch), emptying
/// the collection, or its rules (directly or by an import). A superuser still unlinks their own
/// account, whatever their role.
#[tokio::test]
async fn restricted_roles_cannot_change_the_oauth2_links() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (status, res) = as_(
        &app,
        &owner,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let developer = member(&app, &owner, "dev@example.com", "developer").await;
    let admin = member(&app, &owner, "lead@example.com", "admin").await;
    let (_, me) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    let (_, dev) = as_(&app, &developer, "GET", "/api/team/me", None).await;
    let developer_id = dev["id"].as_str().unwrap().to_string();

    // the owner's link, and one of the developer's own
    let mut links = Vec::new();
    for (record, provider_id) in [
        (&owner_id, "owner-at-github"),
        (&developer_id, "dev-at-github"),
    ] {
        let (status, link) = as_(
            &app,
            &owner,
            "POST",
            "/api/collections/_externalAuths/records",
            Some(json!({
                "collectionRef": SUPERUSERS_ID, "recordRef": record,
                "provider": "github", "providerId": provider_id,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{link}");
        links.push(link["id"].as_str().unwrap().to_string());
    }
    let owner_link = &links[0];

    for (who, token) in [("developer", &developer), ("admin", &admin)] {
        for target in ["_externalAuths", "pbc_2281828961", "%5FexternalAuths"] {
            // re-point the owner's link at their own provider account
            let uri = format!("/api/collections/{target}/records/{owner_link}");
            let (status, res) = as_(
                &app,
                token,
                "PATCH",
                &uri,
                Some(json!({ "providerId": "attacker" })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: change via {target}: {res}"
            );
            let (status, res) = as_(
                &app,
                token,
                "POST",
                "/api/batch",
                Some(json!({ "requests": [
                    { "method": "PATCH", "url": uri, "body": { "providerId": "attacker" } }
                ]})),
            )
            .await;
            assert!(
                !status.is_success(),
                "{who}: batch change via {target}: {status} {res}"
            );
            let (status, res) = as_(&app, token, "DELETE", &uri, None).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: delete via {target}: {res}"
            );
            let (status, res) = as_(
                &app,
                token,
                "DELETE",
                &format!("/api/collections/{target}/truncate"),
                None,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: truncate {target}: {res}"
            );
            // nor open the collection to everyone, which would let anyone link
            let (status, res) = as_(
                &app,
                token,
                "PATCH",
                &format!("/api/collections/{target}"),
                Some(json!({ "createRule": "", "updateRule": "" })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: rules via {target}: {res}"
            );
        }
        for definition in [
            json!({ "name": "_externalAuths", "createRule": "", "updateRule": "" }),
            json!({ "name": "_externalAuths", "system": true, "createRule": "", "updateRule": "" }),
            json!({ "id": "pbc_2281828961", "name": "_externalAuths", "createRule": "" }),
            // found by its name in any case, as the import finds it
            json!({ "name": "_EXTERNALAUTHS", "createRule": "" }),
            json!({ "name": "_SuperUsers", "listRule": "", "viewRule": "" }),
        ] {
            let (status, res) = as_(
                &app,
                token,
                "PUT",
                "/api/collections/import",
                Some(json!({ "collections": [definition], "deleteMissing": false })),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{who}: import {definition}: {res}"
            );
        }
    }
    // nothing changed
    let (_, collection) = as_(&app, &owner, "GET", "/api/collections/_externalAuths", None).await;
    assert!(collection["createRule"].is_null(), "{collection}");
    assert!(collection["updateRule"].is_null(), "{collection}");
    let (_, link) = as_(
        &app,
        &owner,
        "GET",
        &format!("/api/collections/_externalAuths/records/{owner_link}"),
        None,
    )
    .await;
    assert_eq!(link["providerId"], "owner-at-github", "{link}");
    let (_, all) = as_(
        &app,
        &owner,
        "GET",
        "/api/collections/_externalAuths/records",
        None,
    )
    .await;
    assert_eq!(all["totalItems"], 2, "{all}");

    let (_, superusers) = as_(&app, &owner, "GET", "/api/collections/_superusers", None).await;
    assert!(superusers["listRule"].is_null(), "{superusers}");
    // not even an owner empties a system collection at once
    let (status, res) = as_(
        &app,
        &owner,
        "DELETE",
        "/api/collections/_externalAuths/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "owner: truncate: {res}");

    // a superuser unlinks their own account, but not another's, and not with a key (which acts
    // for them with its own role)
    let (_, lead) = as_(&app, &admin, "GET", "/api/team/me", None).await;
    let admin_id = lead["id"].as_str().unwrap().to_string();
    let (status, key) = as_(
        &app,
        &admin,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "lead key", "role": "admin" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let (status, res) = as_(
        &app,
        key["key"].as_str().unwrap(),
        "DELETE",
        &format!("/api/collections/_superusers/records/{admin_id}/external-auths/github"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unlink with a key: {res}");
    let (status, res) = as_(
        &app,
        &developer,
        "DELETE",
        &format!("/api/collections/_superusers/records/{owner_id}/external-auths/github"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "unlink the owner: {res}");
    let (status, res) = as_(
        &app,
        &developer,
        "DELETE",
        &format!("/api/collections/_superusers/records/{developer_id}/external-auths/github"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "unlink their own: {res}");
    let (_, all) = as_(
        &app,
        &owner,
        "GET",
        "/api/collections/_externalAuths/records",
        None,
    )
    .await;
    assert_eq!(all["totalItems"], 1, "{all}");
    tdb.drop_db().await;
}

/// An owner's API key may expire and be limited to some addresses: it must not make a
/// superuser, an OAuth2 link, or a superuser's token, which would have neither limit.
#[tokio::test]
async fn an_owner_key_cannot_make_accounts_that_outlive_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (_, me) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    let (status, key) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "owner key", "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let key = key["key"].as_str().unwrap().to_string();

    let (status, res) = as_(
        &app,
        &key,
        "POST",
        &format!("/api/collections/_superusers/impersonate/{owner_id}"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "impersonate: {res}");
    let (status, res) = as_(
        &app,
        &key,
        "POST",
        "/api/collections/_superusers/records",
        Some(json!({ "email": "mallory@example.com", "password": "member-password-1", "passwordConfirm": "member-password-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "create superuser: {res}");
    let (status, res) = as_(
        &app,
        &key,
        "POST",
        "/api/collections/_externalAuths/records",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "create link: {res}");
    // nor is changing the definition of the superusers: an open createRule would let anyone
    // make an account the key's limits don't follow
    let (status, res) = as_(
        &app,
        &key,
        "PATCH",
        "/api/collections/_superusers",
        Some(json!({ "createRule": "" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "patch superusers: {res}");
    let (status, res) = as_(
        &app,
        &key,
        "PATCH",
        "/api/collections/_superusers",
        Some(json!({ "otp": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "otp on superusers: {res}");
    let (_, definition) = as_(&app, &owner, "GET", "/api/collections/_superusers", None).await;
    let mut opened = definition.clone();
    opened["createRule"] = json!("");
    let (status, res) = as_(
        &app,
        &key,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [opened], "deleteMissing": false })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "import superusers: {res}");
    // a system definition loses its id before the import looks for what it replaces, so the id
    // of an ordinary collection must not hide the superusers behind it
    let (status, posts) = as_(
        &app,
        &owner,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{posts}");
    let mut disguised = definition.clone();
    disguised["id"] = posts["id"].clone();
    disguised["createRule"] = json!("");
    let (status, res) = as_(
        &app,
        &key,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [disguised], "deleteMissing": false })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "disguised import: {res}");
    let (_, after) = as_(&app, &owner, "GET", "/api/collections/_superusers", None).await;
    assert!(
        after["createRule"].is_null(),
        "the rule is unchanged: {after}"
    );
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/_superusers/records",
        &[],
        Some(json!({ "email": "guest@example.com", "password": "member-password-1", "passwordConfirm": "member-password-1" })),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "a guest makes no superuser: {res}");
    // nor is naming the mail server: a superuser's password reset is sent by mail, and needs no
    // sign-in, so whoever reads that mail signs in as the superuser
    let (_, before) = as_(&app, &owner, "GET", "/api/settings", None).await;
    for patch in [
        json!({ "smtp": { "enabled": true, "host": "127.0.0.1", "port": 2525, "tls": false } }),
        json!({ "meta": { "senderAddress": "attacker@example.com" } }),
    ] {
        let (status, res) = as_(&app, &key, "PATCH", "/api/settings", Some(patch)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "mail settings: {res}");
    }
    let (_, after_mail) = as_(&app, &owner, "GET", "/api/settings", None).await;
    assert_eq!(before["smtp"], after_mail["smtp"], "smtp is unchanged");
    assert_eq!(
        before["meta"], after_mail["meta"],
        "the sender is unchanged"
    );
    // other settings are still the key's to change (and so is the mail's own, unchanged)
    let (status, res) = as_(
        &app,
        &key,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Renamed" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "other settings: {res}");
    // a batch is no way around it: the write itself is refused for a key
    let (status, _) = as_(
        &app,
        &owner,
        "PATCH",
        "/api/settings",
        Some(json!({ "batch": { "enabled": true, "maxRequests": 6 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, res) = as_(
        &app,
        &key,
        "POST",
        "/api/batch",
        Some(json!({ "requests": [{
            "method": "POST",
            "url": "/api/collections/_superusers/records",
            "body": { "email": "mallory@example.com", "password": "member-password-1", "passwordConfirm": "member-password-1" },
        }] })),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "batch create superuser: {res}");
    let (_, list) = as_(
        &app,
        &owner,
        "GET",
        "/api/collections/_superusers/records?filter=email%3D%27mallory%40example.com%27",
        None,
    )
    .await;
    assert_eq!(list["totalItems"], 0, "no account was made: {list}");
    // reading is still allowed, and so is the owner's own session
    let (status, res) = as_(
        &app,
        &key,
        "GET",
        "/api/collections/_superusers/records",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list: {res}");
    let (status, res) = as_(
        &app,
        &owner,
        "POST",
        &format!("/api/collections/_superusers/impersonate/{owner_id}"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "owner impersonates: {res}");

    // ending a superuser's sessions creates nothing, so a key may still do it (an incident script)
    let (status, res) = as_(
        &app,
        &key,
        "POST",
        &format!("/api/collections/_superusers/records/{owner_id}/revoke-tokens"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "revoke-tokens: {res}");
    tdb.drop_db().await;
}

/// A key may expire and be limited to some addresses, so even an owner's key can't do what would
/// open a way in without those limits: restore or add a backup, change a member's role, use the
/// SQL console, or change the application URL, the proxy headers, where superusers may sign in
/// from, or where backups are kept. The owner's own session can, and so can the key for the rest.
#[tokio::test]
async fn an_owners_key_cannot_open_a_way_in_without_its_limits() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (_, me) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    let (status, key) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "owner key", "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{key}");
    let key = key["key"].as_str().unwrap().to_string();

    for (method, uri, body) in [
        ("POST", "/api/backups/upload", json!({})),
        ("POST", "/api/backups/some.zip/restore", json!({})),
        (
            "PATCH",
            &format!("/api/team/members/{owner_id}") as &str,
            json!({ "role": "admin" }),
        ),
        (
            "PATCH",
            "/api/settings",
            json!({ "meta": { "appURL": "https://evil.example.com" } }),
        ),
        (
            "PATCH",
            "/api/settings",
            json!({ "trustedProxy": { "headers": ["X-Real-IP"] } }),
        ),
        (
            "PATCH",
            "/api/settings",
            json!({ "superuserIPs": ["203.0.113.7"] }),
        ),
        (
            "PATCH",
            "/api/settings",
            json!({ "backups": { "s3": { "enabled": true, "bucket": "b", "endpoint": "https://s3.evil.example.com" } } }),
        ),
    ] {
        let (status, res) = as_(&app, &key, method, uri, Some(body.clone())).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "key: {method} {uri} {body}: {res}"
        );
    }

    // nothing changed, and what a key may change it still can
    let (_, settings) = as_(&app, &owner, "GET", "/api/settings", None).await;
    assert_ne!(settings["meta"]["appURL"], "https://evil.example.com");
    assert_eq!(settings["superuserIPs"], json!([]));
    let (status, res) = as_(
        &app,
        &key,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appName": "Named by a key" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the owner's session is not held to it
    let (status, res) = as_(
        &app,
        &owner,
        "PATCH",
        "/api/settings",
        Some(json!({ "meta": { "appURL": "https://app.example.com" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tdb.drop_db().await;
}

/// The routes `KEY_POLICY` marks `Checked` are decided by a check the table can only find in the
/// source (the text of the call), so these send the requests that check refuses: with the call
/// there but unreachable, the text would still match and these would not.
#[tokio::test]
async fn a_key_is_refused_where_a_check_decides() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    let (_, me) = as_(&app, &owner, "GET", "/api/team/me", None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    let (status, made) = as_(
        &app,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "owner key", "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let key = made["key"].as_str().unwrap().to_string();
    let key_id = made["id"].as_str().unwrap().to_string();
    let (_, definition) = as_(&app, &owner, "GET", "/api/collections/_superusers", None).await;

    let superuser = json!({
        "email": "made-by-a-key@example.com",
        "password": "a-long-password-1",
        "passwordConfirm": "a-long-password-1"
    });
    let records = "/api/collections/_superusers/records";
    let one = format!("{records}/{owner_id}");
    let impersonate = format!("/api/collections/_superusers/impersonate/{owner_id}");
    let key_path = format!("/api/team/keys/{key_id}");
    let cases: Vec<(&str, &str, Option<Value>)> = vec![
        // via_key, in the guard
        (
            "POST",
            "/api/team/keys",
            Some(json!({ "name": "k", "role": "viewer" })),
        ),
        ("DELETE", key_path.as_str(), None),
        ("POST", "/api/files/token", None),
        // key_may_not, in the guard and in the import
        (
            "PATCH",
            "/api/collections/_superusers",
            Some(json!({ "authRule": "" })),
        ),
        ("DELETE", "/api/collections/_superusers", None),
        ("DELETE", "/api/collections/_superusers/truncate", None),
        (
            "PUT",
            "/api/collections/import",
            Some(json!({ "collections": [definition], "deleteMissing": false })),
        ),
        // may_write_record, where the write happens (a batch skips the guard's path)
        ("POST", records, Some(superuser.clone())),
        ("PATCH", one.as_str(), Some(json!({ "name": "x" }))),
        ("DELETE", one.as_str(), None),
        (
            "POST",
            "/api/batch",
            Some(json!({ "requests": [
                { "method": "POST", "url": records, "body": superuser }
            ] })),
        ),
        // api_key, in the impersonation, and `refreshable: false`, in the token refresh
        ("POST", impersonate.as_str(), Some(json!({}))),
        ("POST", "/api/collections/_superusers/auth-refresh", None),
        // the mail routing of a settings patch
        (
            "PATCH",
            "/api/settings",
            Some(json!({ "smtp": { "enabled": true, "host": "mail.evil.example.com" } })),
        ),
        (
            "PATCH",
            "/api/settings",
            Some(json!({ "meta": { "senderAddress": "ceo@evil.example.com" } })),
        ),
    ];
    for (method, uri, body) in cases {
        let (status, res) = as_(&app, &key, method, uri, body.clone()).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "key: {method} {uri} {body:?}: {res}"
        );
    }
    // nothing was made, and the key is still there
    let (_, list) = as_(&app, &owner, "GET", records, None).await;
    assert_eq!(list["totalItems"], 1, "{list}");
    let (_, team) = as_(&app, &owner, "GET", "/api/team", None).await;
    assert!(team.to_string().contains(&key_id), "{team}");
    tdb.drop_db().await;
}

/// Whatever runs SQL as slonbase's role reads the signing secret and the password hashes (and
/// writes them), so it is a person's, not an API key's, an owner's too: the console, a view's
/// query, an SQL job or an automation's SQL step, by any route. (The console is on here: off, it
/// refuses everyone, which proves nothing.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owners_key_cannot_run_sql_by_any_route() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (_first, owner, _dir) = ready_app(&tdb).await;
    let (status, made) = as_(
        &_first,
        &owner,
        "POST",
        "/api/team/keys",
        Some(json!({ "name": "owner key", "role": "owner" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let key = made["key"].as_str().unwrap().to_string();
    // a second instance on the same database, with the console on
    let (_dir2, config) = temp_config();
    std::fs::write(
        &config,
        "[server]\nsql_console = true\nsql_console_writes = true\n",
    )
    .unwrap();
    let app = new_app(&config, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();

    // the owner may make an SQL job, and so there is one for the key to reach
    let (status, job) = as_(
        &app,
        &owner,
        "POST",
        "/api/crons",
        Some(
            json!({ "name": "Owner's job", "expression": "0 0 29 2 *", "type": "sql",
                     "config": { "statement": "SELECT 1" } }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{job}");
    let id = job["id"].as_str().unwrap().to_string();

    let reads_hashes = "SELECT id, password AS hash FROM _superusers";
    let sql_job = json!({ "name": "Key's job", "expression": "0 0 29 2 *", "type": "sql",
                          "config": { "statement": reads_hashes } });
    let steps = json!({ "name": "Key's automation", "expression": "0 0 29 2 *", "type": "steps",
                        "config": { "steps": [{ "name": "q", "type": "sql", "config": { "statement": reads_hashes } }] } });
    let cases: Vec<(&str, String, Option<Value>)> = vec![
        (
            "POST",
            "/api/sql".into(),
            Some(json!({ "query": "select 1" })),
        ),
        (
            "POST",
            "/api/collections".into(),
            Some(json!({ "name": "hashes", "type": "view", "viewQuery": reads_hashes })),
        ),
        (
            "POST",
            "/api/collections/meta/dry-run-view".into(),
            Some(json!({ "query": reads_hashes })),
        ),
        ("POST", "/api/crons".into(), Some(sql_job.clone())),
        ("POST", "/api/automations".into(), Some(steps)),
        (
            "PATCH",
            format!("/api/crons/{id}"),
            Some(json!({ "name": "Renamed by a key" })),
        ),
        (
            "PATCH",
            format!("/api/automations/{id}"),
            Some(json!({ "name": "Renamed by a key" })),
        ),
        ("POST", format!("/api/crons/{id}"), None),
        ("POST", format!("/api/automations/{id}"), None),
        (
            "POST",
            "/api/cron-preview".into(),
            Some(
                json!({ "copyOf": id, "name": "preview", "expression": "0 0 29 2 *", "type": "sql",
                         "config": { "statement": "SELECT 1" } }),
            ),
        ),
        ("DELETE", format!("/api/crons/{id}"), None),
        ("DELETE", format!("/api/automations/{id}"), None),
    ];
    for (method, uri, body) in cases {
        let (status, res) = as_(&app, &key, method, &uri, body.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "key: {method} {uri}: {res}");
        assert!(
            !res.to_string().contains("disabled"),
            "refused for being a key, not for the console being off: {method} {uri}: {res}"
        );
    }

    // nothing was made or changed, and the owner's own session still can
    let (_, jobs) = as_(&app, &owner, "GET", "/api/crons", None).await;
    let names: Vec<&str> = jobs
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|j| j["name"].as_str())
        .collect();
    assert_eq!(names, ["Owner's job"], "{jobs}");
    let (status, res) = as_(
        &app,
        &owner,
        "POST",
        "/api/sql",
        Some(json!({ "query": "select 1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
}
