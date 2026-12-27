//! What requests get when no turn to compute a password hash comes free. This file holds one
//! test because the turns are shared by the whole process. See `setup_flow.rs` for how to point
//! the tests at a database.

mod common;

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use common::*;

const USERS: &str = "/api/collections/users";
const SUPERUSERS: &str = "/api/collections/_superusers";
const PASSWORD: &str = "correct-horse-battery";

#[tokio::test]
async fn a_request_that_gets_no_turn_is_asked_to_try_again_and_counts_for_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let admin = format!("Bearer {admin}");
    let admin = [("authorization", admin.as_str())];
    let ok = |(status, body): (StatusCode, Value)| {
        assert!(status.is_success(), "{status} {body}");
        body
    };
    ok(request(
        &app,
        "POST",
        "/api/collections",
        &admin,
        Some(json!({
            "name": "users", "type": "auth", "createRule": "",
            "updateRule": "id = @request.auth.id", "otp": { "enabled": true }
        })),
    )
    .await);
    ok(request(
        &app,
        "PATCH",
        "/api/settings",
        &admin,
        Some(json!({
            "rateLimits": { "enabled": false },
            "security": { "loginLockout": { "attempts": 2, "minutes": 15 } }
        })),
    )
    .await);
    let new_record =
        |email: &str| json!({ "email": email, "password": PASSWORD, "passwordConfirm": PASSWORD });
    ok(request(
        &app,
        "POST",
        &format!("{USERS}/records"),
        &[],
        Some(new_record("a@example.com")),
    )
    .await);
    let sign_in = |collection: &'static str, identity: &'static str, password: &'static str| {
        let app = app.clone();
        async move {
            raw_request(
                &app,
                "POST",
                &format!("{collection}/auth-with-password"),
                &[("content-type", "application/json")],
                json!({ "identity": identity, "password": password })
                    .to_string()
                    .into_bytes(),
            )
            .await
        }
    };
    let signed_in = ok(request(
        &app,
        "POST",
        &format!("{USERS}/auth-with-password"),
        &[],
        Some(json!({ "identity": "a@example.com", "password": PASSWORD })),
    )
    .await);
    let user = format!("Bearer {}", signed_in["token"].as_str().unwrap());
    let record = format!(
        "{USERS}/records/{}",
        signed_in["record"]["id"].as_str().unwrap()
    );
    let core = app.core().expect("a ready app");
    let (otp_id, code) = slonbase::records::otp::issue(&core, "users", "a@example.com")
        .await
        .unwrap();
    let wrong_code = if code == "00000000" {
        "11111111"
    } else {
        "00000000"
    };

    // a turn is kept for superusers, whom others' sign-ins don't keep out
    let shared = slonbase::passwords::occupy_shared().await;
    let (status, ..) = sign_in(SUPERUSERS, "admin@example.com", ADMIN_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    drop(shared);

    // only so many one-time passwords wait to be made; a known address and an unknown one are
    // answered alike when there is no place for another
    let every_place = slonbase::passwords::occupy_code_slots().await;
    let request_otp = |email: &'static str| {
        let app = app.clone();
        async move {
            let uri = format!("{USERS}/request-otp");
            request(&app, "POST", &uri, &[], Some(json!({ "email": email }))).await
        }
    };
    let (known, unknown) = tokio::join!(
        request_otp("a@example.com"),
        request_otp("nobody@example.com")
    );
    assert_eq!(known.0, StatusCode::SERVICE_UNAVAILABLE, "{}", known.1);
    assert_eq!(known, unknown);
    drop(every_place);

    let every_turn = slonbase::passwords::occupy().await;

    let otp = |password: &str| {
        let (app, otp_id, password) = (app.clone(), otp_id.clone(), password.to_string());
        async move {
            request(
                &app,
                "POST",
                &format!("{USERS}/auth-with-otp"),
                &[],
                Some(json!({ "otpId": otp_id, "password": password })),
            )
            .await
        }
    };
    let records = format!("{USERS}/records");
    let authorization = [("authorization", user.as_str())];
    let wrong = || sign_in(USERS, "a@example.com", "wrong-password");

    // all at once, as each waits the whole time
    let (sign_ins, guesses, codes, writes) = tokio::join!(
        async {
            tokio::join!(
                wrong(),
                sign_in(USERS, "nobody@example.com", "wrong-password"),
                sign_in(USERS, "a@example.com", PASSWORD),
                sign_in(SUPERUSERS, "admin@example.com", "wrong-password"),
                sign_in(SUPERUSERS, "nobody@example.com", "wrong-password"),
            )
        },
        // more than the lock-out's two
        async { tokio::join!(wrong(), wrong(), wrong(), wrong()) },
        // more than a code's five attempts
        async {
            tokio::join!(
                otp(wrong_code),
                otp(wrong_code),
                otp(wrong_code),
                otp(wrong_code),
                otp(wrong_code),
                otp(wrong_code),
            )
        },
        // writes that hash or check a password
        async {
            tokio::join!(
                request(
                    &app,
                    "POST",
                    &records,
                    &[],
                    Some(new_record("b@example.com"))
                ),
                request(
                    &app,
                    "PATCH",
                    &record,
                    &authorization,
                    Some(json!({
                        "oldPassword": PASSWORD, "password": "another-password",
                        "passwordConfirm": "another-password"
                    })),
                ),
            )
        },
    );
    let (known, unknown, right, superuser, stranger) = sign_ins;
    for (status, headers, body) in [&known, &unknown, &right, &superuser, &stranger] {
        assert_eq!(*status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers[header::RETRY_AFTER], "5");
        assert_eq!(body, &known.2, "the same answer whether the account exists");
    }
    for (status, ..) in [guesses.0, guesses.1, guesses.2, guesses.3] {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
    for (status, body) in [
        codes.0, codes.1, codes.2, codes.3, codes.4, codes.5, writes.0, writes.1,
    ] {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    }

    // asking for a code answers at once, for a known address as for an unknown one; the code
    // is made when a turn comes
    for email in ["a@example.com", "nobody@example.com"] {
        ok(request(
            &app,
            "POST",
            &format!("{USERS}/request-otp"),
            &[],
            Some(json!({ "email": email })),
        )
        .await);
    }

    drop(every_turn);

    // (signing in with the code comes second: it verifies the address, which replaces the
    // password of an account that wasn't verified)
    assert_eq!(
        sign_in(USERS, "a@example.com", PASSWORD).await.0,
        StatusCode::OK,
        "no failed sign-in was counted"
    );
    let (status, body) = otp(&code).await;
    assert_eq!(status, StatusCode::OK, "no attempt was used up: {body}");
}
