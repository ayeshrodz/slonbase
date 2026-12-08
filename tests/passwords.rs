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

fn started() -> u64 {
    slonbase::passwords::REHASHES_STARTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Waits for the rewrites that were scheduled to be over.
async fn wait_for_rewrites() {
    for _ in 0..200 {
        if slonbase::passwords::REHASHES_FINISHED.load(std::sync::atomic::Ordering::SeqCst)
            == started()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("a rewrite didn't finish");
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
    // A hash that's already argon2id isn't scheduled for another rewrite: the handler decides
    // that before it answers, so the count is final as soon as the logins have returned.
    wait_for_rewrites().await;
    assert_eq!(started(), 1, "one rewrite for the one bcrypt hash");
    assert_eq!(stored(&tdb).await, after);

    // bcrypt reads only the first 72 bytes of a password. A stored hash of a longer password,
    // met through an import, also matches another one that starts the same: neither is stored
    // as Argon2id, which reads all of it, or the real one would stop working.
    let start = "x".repeat(72);
    let (a, b) = (format!("{start}-one"), format!("{start}-two"));
    let legacy = bcrypt::hash(&start, 4).unwrap();
    let client = tdb.pool().get().await.unwrap();
    client
        .execute(
            "UPDATE slonbase.users SET password = $1 WHERE email = 'a@example.com'",
            &[&legacy],
        )
        .await
        .unwrap();
    for pw in [&a, &b, &a] {
        assert_eq!(login(&app, pw).await.0, StatusCode::OK, "{pw}");
    }
    wait_for_rewrites().await;
    assert_eq!(started(), 1, "no rewrite for a long password");
    assert_eq!(stored(&tdb).await, legacy);

    // An Argon2id hash has no such limit: a long password's hash is brought up to a higher cost
    // like any other (1 MiB now, 2 MiB asked for).
    let long = "y".repeat(100);
    let weak = slonbase::passwords::hash(long.clone(), 4).await.unwrap();
    assert!(weak.starts_with("$argon2id$v=19$m=1024,"), "{weak}");
    client
        .execute(
            "UPDATE slonbase.users SET password = $1 WHERE email = 'a@example.com'",
            &[&weak],
        )
        .await
        .unwrap();
    slonbase::passwords::configure(&SecurityConfig {
        password_hash: Some(PasswordHash::Argon2id),
        argon2_memory_mib: Some(2),
        ..SecurityConfig::default()
    });
    assert_eq!(login(&app, &long).await.0, StatusCode::OK);
    wait_for_rewrites().await;
    assert_eq!(started(), 2, "one more rewrite, for the long password");
    let raised = stored(&tdb).await;
    assert!(raised.starts_with("$argon2id$v=19$m=2048,"), "{raised}");
    assert_eq!(login(&app, &long).await.0, StatusCode::OK);
    assert_eq!(login(&app, "y").await.0, StatusCode::BAD_REQUEST);

    slonbase::passwords::configure(&SecurityConfig::default());
    tdb.drop_db().await;
}
