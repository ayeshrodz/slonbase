//! Query parameters are read as PocketBase reads them: the first of a repeated one, and every
//! spelling of true that Go knows. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn the_first_of_a_repeated_parameter_counts() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let send = async |method: &str, uri: &str, body: Option<Value>| {
        let (status, res) = request(&app, method, uri, &headers, body).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {res}");
        res
    };
    let body = json!({ "name": "notes", "fields": [{ "name": "n", "type": "number" }] });
    send("POST", "/api/collections", Some(body)).await;
    let records = "/api/collections/notes/records";
    for n in 1..=3 {
        send("POST", records, Some(json!({ "n": n }))).await;
    }
    let list = async |query: &str| send("GET", &format!("{records}?{query}"), None).await;

    let res = list("perPage=1&perPage=3&sort=-n&sort=n&page=2&page=1").await;
    assert_eq!(res["perPage"], 1, "{res}");
    assert_eq!(res["page"], 2, "{res}");
    assert_eq!(res["items"][0]["n"], 2, "{res}");
    let res = list("filter=n%3D1&filter=n%3D2").await;
    assert_eq!(res["totalItems"], 1, "{res}");
    assert_eq!(res["items"][0]["n"], 1, "{res}");
    let res = list("skipTotal=false&skipTotal=true").await;
    assert_eq!(res["totalItems"], 3, "{res}");
    for spelling in ["1", "t", "T", "TRUE", "true", "True"] {
        let res = list(&format!("skipTotal={spelling}")).await;
        assert_eq!(res["totalItems"], -1, "{spelling}: {res}");
        let logs = send("GET", &format!("/api/logs?skipTotal={spelling}"), None).await;
        assert_eq!(logs["totalItems"], -1, "{spelling}: {logs}");
    }
    // the auth endpoints read them the same way
    let people = json!({
        "name": "people", "type": "auth", "otp": { "enabled": true },
        "mfa": { "enabled": true, "rule": "@request.query.second = 'yes'" },
    });
    send("POST", "/api/collections", Some(people)).await;
    let users = "/api/collections/people";
    let account = json!({ "email": "a@example.com", "password": "secret123456", "passwordConfirm": "secret123456" });
    send("POST", &format!("{users}/records"), Some(account)).await;
    let sign_in = json!({ "identity": "a@example.com", "password": "secret123456" });
    let auth = format!("{users}/auth-with-password");
    send(
        "POST",
        &format!("{auth}?second=no&second=yes"),
        Some(sign_in.clone()),
    )
    .await;
    let asked = format!("{auth}?second=yes&second=no");
    let (status, res) = request(&app, "POST", &asked, &[], Some(sign_in)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{res}");
    assert!(res["mfaId"].is_string(), "{res}");
    tdb.drop_db().await;
}
