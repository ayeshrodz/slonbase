//! Argon2id passwords end to end: records written under bcrypt are rehashed when their owner
//! signs in, and keep working. This file holds one test because the hash setting is global to
//! the process. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::config::{PasswordHash, SecurityConfig};

async fn login(app: &std::sync::Arc<slonbase::app::App>, pw: &str) -> (StatusCode, Value) {
    request(
        app,
        "POST",
        "/api/collections/users/auth-with-password",
        &[],
        Some(json!({ "identity": "a@example.com", "password": pw })),
    )
    .await
}

async fn stored(tdb: &TestDb) -> String {
    let client = tdb.pool().get().await.unwrap();
    client
        .query_one(
            "SELECT password FROM slonbase.users WHERE email = 'a@example.com'",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
async fn bcrypt_hashes_become_argon2id_on_login() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {admin}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &[("authorization", bearer.as_str())],
        Some(json!({ "name": "users", "type": "auth", "createRule": "", "viewRule": "" })),
    )
    .await;
    assert!(status.is_success(), "{res}");

    // A record made while bcrypt is the setting (what an import from PocketBase looks like).
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/users/records",
        &[],
        Some(json!({
            "email": "a@example.com", "password": "correct-horse",
            "passwordConfirm": "correct-horse"
        })),
    )
    .await;
    assert!(status.is_success(), "{res}");
    let before = stored(&tdb).await;
    assert!(before.starts_with("$2"), "{before}");

    // Argon2id from now on.
    slonbase::passwords::configure(&SecurityConfig {
        password_hash: Some(PasswordHash::Argon2id),
        argon2_memory_mib: Some(1),
        ..SecurityConfig::default()
    });

    let (status, first) = login(&app, "correct-horse").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(login(&app, "wrong").await.0, StatusCode::BAD_REQUEST);

    // The rehash happens in the background.
    let mut after = before.clone();
    for _ in 0..100 {
        after = stored(&tdb).await;
        if after != before {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(after.starts_with("$argon2id$v=19$m=1024,"), "{after}");

    // The password still works, the old token is still valid, the wrong one still fails.
    let (status, second) = login(&app, "correct-horse").await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(login(&app, "wrong").await.0, StatusCode::BAD_REQUEST);
    let token = first["token"].as_str().unwrap();
    let bearer = format!("Bearer {token}");
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections/users/auth-refresh",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "tokens made before the rehash stay valid"
    );
    // A hash that's already argon2id isn't touched again.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(stored(&tdb).await, after);

    slonbase::passwords::configure(&SecurityConfig::default());
    tdb.drop_db().await;
}
