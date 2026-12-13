//! Record history.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

async fn call(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    let headers: &[(&str, &str)] = if token.is_empty() {
        &[]
    } else {
        &[("authorization", auth.as_str())]
    };
    request(app, method, uri, headers, body).await
}

async fn ok(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Value) -> Value {
    let (status, res) = call(app, token, method, uri, Some(body)).await;
    assert!(status.is_success(), "{method} {uri}: {res}");
    res
}

const RECORDS: &str = "/api/collections/notes/records";

fn notes() -> Value {
    json!({
        "name": "notes",
        "listRule": "", "viewRule": "", "createRule": "", "updateRule": "", "deleteRule": "",
        "history": { "rule": "owner = @request.auth.id" },
        "fields": [
            { "name": "owner", "type": "text" },
            { "name": "title", "type": "text" },
            { "name": "private", "type": "text", "hidden": true },
            { "name": "due", "type": "date" },
            { "name": "amount", "type": "number", "storage": "decimal", "precision": 20, "scale": 2 },
        ],
    })
}

async fn history(app: &Arc<App>, token: &str, id: &str) -> (StatusCode, Value) {
    let uri = format!("{RECORDS}/{id}/history");
    call(app, token, "GET", &uri, None).await
}

/// A user of the `people` auth collection, and their token.
async fn person(app: &Arc<App>, token: &str, email: &str) -> (String, String) {
    let body = json!({ "email": email, "password": "secret1234", "passwordConfirm": "secret1234" });
    let made = ok(app, token, "POST", "/api/collections/people/records", body).await;
    let body = json!({ "identity": email, "password": "secret1234" });
    let uri = "/api/collections/people/auth-with-password";
    let res = ok(app, "", "POST", uri, body).await;
    (
        made["id"].as_str().unwrap().to_string(),
        res["token"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn changes_are_kept_with_who_made_them() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let people = json!({ "name": "people", "type": "auth" });
    ok(&app, &admin, "POST", "/api/collections", people).await;
    ok(&app, &admin, "POST", "/api/collections", notes()).await;
    let (ann, ann_token) = person(&app, &admin, "ann@example.com").await;
    let (_, bob_token) = person(&app, &admin, "bob@example.com").await;

    let body = json!({ "owner": ann, "title": "one", "private": "x",
        "due": "2026-01-02 03:04:05.000Z", "amount": "12345678901234567.89" });
    let made = ok(&app, &ann_token, "POST", RECORDS, body).await;
    let id = made["id"].as_str().unwrap().to_string();
    let uri = format!("{RECORDS}/{id}");
    ok(&app, &admin, "PATCH", &uri, json!({ "title": "two" })).await;
    // the same values again: nothing changed
    ok(&app, &admin, "PATCH", &uri, json!({ "title": "two" })).await;

    let (status, res) = history(&app, &ann_token, &id).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 2, "{res}");
    let update = &res["items"][0];
    assert_eq!(update["action"], "update", "{res}");
    assert_eq!(update["before"]["title"], "one", "{res}");
    assert_eq!(update["after"]["title"], "two", "{res}");
    assert_eq!(update["actor"], json!({ "type": "superuser" }), "{res}");
    let create = &res["items"][1];
    assert_eq!(create["action"], "create", "{res}");
    assert_eq!(create["before"], Value::Null, "{res}");
    assert_eq!(create["actor"]["id"], json!(ann), "{res}");
    assert_eq!(create["after"]["due"], "2026-01-02 03:04:05.000Z", "{res}");
    assert_eq!(create["after"]["amount"], "12345678901234567.89", "{res}");
    assert!(create["after"].get("private").is_none(), "{res}");

    // the rule is applied to the record
    let (status, _) = history(&app, &bob_token, &id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = history(&app, "", &id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = call(&app, &ann_token, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = history(&app, &ann_token, &id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, res) = history(&app, &admin, &id).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["items"][0]["action"], "delete", "{res}");
    assert_eq!(res["items"][0]["after"], Value::Null, "{res}");
    assert_eq!(res["items"][0]["actor"]["id"], json!(ann), "{res}");
    assert_eq!(res["items"][1]["actor"]["type"], "superuser", "{res}");
    assert!(res["items"][1]["actor"]["id"].is_string(), "{res}");
    // (a hidden field, which only a superuser is shown)
    assert_eq!(res["items"][2]["after"]["private"], "", "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn history_follows_the_fields_and_the_option() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let mut body = notes();
    body["history"] = json!({});
    let made = ok(&app, &admin, "POST", "/api/collections", body).await;
    assert_eq!(
        made["history"],
        json!({ "rule": null, "retentionDays": 0 }),
        "{made}"
    );
    let body = json!({ "title": "one", "private": "x" });
    let record = ok(&app, &admin, "POST", RECORDS, body).await;
    let id = record["id"].as_str().unwrap().to_string();
    let uri = format!("{RECORDS}/{id}");

    // renaming a field renames it in what was kept; removing one removes it
    let (_, c) = call(&app, &admin, "GET", "/api/collections/notes", None).await;
    let mut fields = c["fields"].as_array().unwrap().clone();
    fields.retain(|f| f["name"] != "private");
    for f in &mut fields {
        if f["name"] == "title" {
            f["name"] = json!("heading");
        }
    }
    let body = json!({ "fields": fields });
    ok(&app, &admin, "PATCH", "/api/collections/notes", body).await;
    let (_, res) = history(&app, &admin, &id).await;
    assert_eq!(
        res["totalItems"], 1,
        "a change of fields is no change of records: {res}"
    );
    let after = &res["items"][0]["after"];
    assert_eq!(after["heading"], "one", "{res}");
    assert!(
        after.get("title").is_none() && after.get("private").is_none(),
        "{res}"
    );

    // off: nothing more is recorded, and it can't be read
    ok(
        &app,
        &admin,
        "PATCH",
        "/api/collections/notes",
        json!({ "history": null }),
    )
    .await;
    ok(&app, &admin, "PATCH", &uri, json!({ "heading": "two" })).await;
    let (status, _) = history(&app, &admin, &id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // on again: what was kept is still there
    let body = json!({ "history": { "retentionDays": 30 } });
    ok(&app, &admin, "PATCH", "/api/collections/notes", body).await;
    ok(&app, &admin, "PATCH", &uri, json!({ "heading": "three" })).await;
    let (_, res) = history(&app, &admin, &id).await;
    assert_eq!(res["totalItems"], 2, "{res}");

    // kept by a backup, and new entries follow the restored ones
    let body = json!({ "name": "b.zip" });
    let (status, res) = call(&app, &admin, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let uri_restore = "/api/backups/b.zip/restore";
    let (status, res) = call(&app, &admin, "POST", uri_restore, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    ok(&app, &admin, "PATCH", &uri, json!({ "heading": "four" })).await;
    let (_, res) = history(&app, &admin, &id).await;
    assert_eq!(res["totalItems"], 3, "{res}");
    assert_eq!(res["items"][0]["after"]["heading"], "four", "{res}");

    // retention
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    client
        .execute(
            "UPDATE _slonbase.history SET created = now() - interval '31 days' WHERE action = 'create'",
            &[],
        )
        .await
        .unwrap();
    drop(client);
    slonbase::realtime::prune_expired(&core).await.unwrap();
    let (_, res) = history(&app, &admin, &id).await;
    assert_eq!(res["totalItems"], 2, "{res}");

    // deleting the collection deletes what was kept
    let (status, res) = call(&app, &admin, "DELETE", "/api/collections/notes", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let client = core.db().get().await.unwrap();
    let left: i64 = client
        .query_one("SELECT count(*) FROM _slonbase.history", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(left, 0);
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    for history in [
        json!({ "rule": "nope = 1" }),
        json!({ "retentionDays": 100000 }),
    ] {
        let mut body = notes();
        body["history"] = history;
        let (status, res) = call(&app, &admin, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    }
    let body = json!({ "name": "v", "type": "view", "history": {},
        "viewQuery": "SELECT id FROM users" });
    let (status, res) = call(&app, &admin, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}
