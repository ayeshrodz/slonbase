//! What is, and isn't, held while a turn to compute a password hash is waited for. This file
//! holds one test because the turns are shared by the whole process. See `setup_flow.rs` for
//! how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

const USERS: &str = "/api/collections/users";
const PASSWORD: &str = "correct-horse-battery";

/// Well under the wait for a turn: what has to be free is free at once.
const AT_ONCE: Duration = Duration::from_secs(2);

#[tokio::test]
async fn turns_and_connections_are_not_held_for_one_another() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {admin}");
    let admin = [("authorization", bearer.as_str())];
    let post = |uri: &'static str, body: Value| {
        let app = app.clone();
        let bearer = bearer.clone();
        async move {
            let (status, res) = request(
                &app,
                "POST",
                uri,
                &[("authorization", bearer.as_str())],
                Some(body),
            )
            .await;
            assert!(status.is_success(), "{status} {res}");
        }
    };
    post(
        "/api/collections",
        json!({ "name": "users", "type": "auth", "createRule": "", "listRule": "",
                "otp": { "enabled": true } }),
    )
    .await;
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &admin,
        Some(json!({ "rateLimits": { "enabled": false }, "batch": { "enabled": true } })),
    )
    .await;
    assert!(status.is_success(), "{res}");
    let new_record =
        |email: &str| json!({ "email": email, "password": PASSWORD, "passwordConfirm": PASSWORD });
    post(
        "/api/collections/users/records",
        new_record("a@example.com"),
    )
    .await;
    post(
        "/api/collections/users/records",
        new_record("b@example.com"),
    )
    .await;
    let core = app.core().expect("a ready app");

    let code_for = |email: &'static str| {
        let core = core.clone();
        async move {
            slonbase::records::otp::issue(&core, "users", email)
                .await
                .unwrap()
        }
    };
    let sign_in_with = |otp_id: String, password: String| {
        let app: Arc<App> = app.clone();
        tokio::spawn(async move {
            request(
                &app,
                "POST",
                &format!("{USERS}/auth-with-otp"),
                &[],
                Some(json!({ "otpId": otp_id, "password": password })),
            )
            .await
        })
    };
    let turns_are_free = || async {
        let every_turn = tokio::time::timeout(AT_ONCE, slonbase::passwords::occupy()).await;
        assert!(every_turn.is_ok(), "a turn is held by a request that waits");
    };

    // a guess that waits for its code's row holds no turn
    let (otp_id, code) = code_for("a@example.com").await;
    let (locker, connection) = tokio_postgres::connect(&tdb.url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let pid: i32 = locker
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    locker.batch_execute("BEGIN").await.unwrap();
    locker
        .execute(
            "SELECT 1 FROM _slonbase.otps WHERE id = $1 FOR UPDATE",
            &[&otp_id],
        )
        .await
        .unwrap();
    let guess = sign_in_with(otp_id, code);
    until_blocked_by(&tdb.url, pid).await;
    turns_are_free().await;
    // and once it is checked it needs no other, though the address it proves has a password to
    // be replaced: a busy server can't take the attempt and then refuse the code
    let every_turn = slonbase::passwords::occupy().await;
    locker.batch_execute("ROLLBACK").await.unwrap();
    let (status, body) = guess.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    drop(every_turn);

    // nor one that waits for a connection
    let (otp_id, code) = code_for("b@example.com").await;
    let mut held = Vec::new();
    for _ in 0..core.pool.status().max_size {
        held.push(core.db().get().await.unwrap());
    }
    let guess = sign_in_with(otp_id, code);
    tokio::time::sleep(Duration::from_millis(500)).await;
    turns_are_free().await;
    drop(held);
    let (status, body) = guess.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");

    // saves made in code that wait for a turn leave connections for everything else
    let every_turn = slonbase::passwords::occupy().await;
    let saves: Vec<_> = (0..core.pool.status().max_size * 2)
        .map(|i| {
            let core = core.clone();
            let Value::Object(data) = new_record(&format!("saved{i}@example.com")) else {
                unreachable!()
            };
            tokio::spawn(async move { core.save_record("users", data).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let list = format!("{USERS}/records");
    let listed = tokio::time::timeout(AT_ONCE, request(&app, "GET", &list, &[], None))
        .await
        .expect("a connection for a list");
    assert_eq!(listed.0, StatusCode::OK, "{}", listed.1);
    drop(every_turn);
    for save in saves {
        save.await.unwrap().expect("saved once a turn came");
    }

    // a batch that gets no turn is answered as any request is
    let every_turn = slonbase::passwords::occupy().await;
    let create = |email: &str| {
        json!({ "method": "POST", "url": "/api/collections/users/records",
                "body": new_record(email) })
    };
    let batch = json!({ "requests": [create("c@example.com"), create("d@example.com")] });
    let (status, headers, body) = raw_request(
        &app,
        "POST",
        "/api/batch",
        &[("content-type", "application/json")],
        batch.to_string().into_bytes(),
    )
    .await;
    let body = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers[header::RETRY_AFTER], "5");

    // and so is the setup of a new installation
    let fresh = TestDb::create().await.expect("a second database");
    let (_dir, config) = temp_config();
    let new = new_app(&config, Some(fresh.url.clone()));
    new.bootstrap().await.unwrap();
    let token = new.setup_token().to_string();
    let (status, body) = call(
        &new,
        "POST",
        "/api/setup/complete",
        Some(&token),
        Some(json!({ "email": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    drop(every_turn);
}
