//! A hook's `validatePassword` when no turn to check the password comes free. This file holds
//! one test because the turns are shared by the whole process. See `setup_flow.rs` for how to
//! point the tests at a database.
#![cfg(feature = "js")]

mod common;

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use common::*;
use slonbase::config::HooksConfig;

const HOOKS: &str = r#"
routerAdd("GET", "/api/check/{password}", (e) => {
  const user = $app.findAuthRecordByEmail("users", "a@example.com");
  return e.json(200, { valid: user.validatePassword(e.request.pathValue("password")) });
});
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validate_password_in_a_hook_asks_to_try_again() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks_dir = tempfile::tempdir().unwrap();
    std::fs::write(hooks_dir.path().join("main.pb.js"), HOOKS).unwrap();
    let mut ext = slonbase::Extensions::default();
    slonbase::js::load(
        &HooksConfig {
            dir: hooks_dir.path().to_path_buf(),
            pool_size: 2,
            watch: false,
            ..Default::default()
        },
        &mut ext,
    )
    .await
    .unwrap();
    let (app, admin, _dir) = ready_app_with(&tdb, ext).await;
    let bearer = format!("Bearer {admin}");
    for (uri, body) in [
        (
            "/api/collections",
            json!({ "name": "users", "type": "auth", "createRule": "" }),
        ),
        (
            "/api/collections/users/records",
            json!({ "email": "a@example.com", "password": "password-123",
                    "passwordConfirm": "password-123" }),
        ),
    ] {
        let (status, res) = request(
            &app,
            "POST",
            uri,
            &[("authorization", bearer.as_str())],
            Some(body),
        )
        .await;
        assert!(status.is_success(), "{res}");
    }
    let check = |password: &'static str| {
        let app = app.clone();
        async move {
            let uri = format!("/api/check/{password}");
            let (status, headers, body) = raw_request(&app, "GET", &uri, &[], Vec::new()).await;
            let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            (status, headers, body)
        }
    };
    assert_eq!(check("password-123").await.2["valid"], true);
    assert_eq!(check("wrong").await.2["valid"], false);

    let every_turn = slonbase::passwords::occupy().await;
    let (status, headers, body) = check("password-123").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(headers[header::RETRY_AFTER], "5");
    drop(every_turn);
}
