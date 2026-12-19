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
const PEOPLE: &str = "/api/collections/people/records";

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
    let made = ok(app, token, "POST", PEOPLE, body).await;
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
    slonbase::scheduler::prune_expired(&core).await.unwrap();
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

#[tokio::test]
async fn a_reused_id_hides_the_history_of_the_deleted_record() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let people = json!({ "name": "people", "type": "auth" });
    ok(&app, &admin, "POST", "/api/collections", people).await;
    ok(&app, &admin, "POST", "/api/collections", notes()).await;
    let (ann, ann_token) = person(&app, &admin, "ann@example.com").await;
    let (bob, bob_token) = person(&app, &admin, "bob@example.com").await;

    let id = "abc123456789012";
    let uri = format!("{RECORDS}/{id}");
    let body = json!({ "id": id, "owner": ann, "title": "ann's" });
    ok(&app, &ann_token, "POST", RECORDS, body).await;
    let body = json!({ "title": "ann's secret" });
    ok(&app, &ann_token, "PATCH", &uri, body).await;
    let (status, _) = call(&app, &ann_token, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let body = json!({ "id": id, "owner": bob, "title": "bob's" });
    ok(&app, &bob_token, "POST", RECORDS, body).await;
    let body = json!({ "title": "bob's too" });
    ok(&app, &bob_token, "PATCH", &uri, body).await;
    let (status, res) = history(&app, &bob_token, id).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 2, "{res}");
    assert_eq!(res["totalPages"], 1, "{res}");
    let items = res["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{res}");
    assert_eq!(items[1]["action"], "create", "{res}");
    assert_eq!(items[1]["after"]["owner"], json!(bob), "{res}");
    assert!(!res.to_string().contains("ann's"), "{res}");

    // superusers still see every life of the id
    let (_, res) = history(&app, &admin, id).await;
    assert_eq!(res["totalItems"], 5, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn history_is_paged_like_a_list() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    ok(&app, &admin, "POST", "/api/collections", notes()).await;
    let made = ok(&app, &admin, "POST", RECORDS, json!({ "title": "one" })).await;
    let id = made["id"].as_str().unwrap().to_string();
    let uri = format!("{RECORDS}/{id}");
    ok(&app, &admin, "PATCH", &uri, json!({ "title": "two" })).await;
    ok(&app, &admin, "PATCH", &uri, json!({ "title": "three" })).await;

    let uri = format!("{RECORDS}/{id}/history?perPage=2&page=2");
    let (status, res) = call(&app, &admin, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["page"], 2, "{res}");
    assert_eq!(res["perPage"], 2, "{res}");
    assert_eq!(res["totalItems"], 3, "{res}");
    assert_eq!(res["totalPages"], 2, "{res}");
    let items = res["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{res}");
    assert_eq!(items[0]["action"], "create", "{res}");
    assert_eq!(items[0]["after"]["title"], "one", "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_email_is_shown_as_a_read_shows_it_now() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let people = json!({ "name": "people", "type": "auth", "history": { "rule": "" },
        "manageRule": "@request.auth.email = 'boss@example.com'" });
    ok(&app, &admin, "POST", "/api/collections", people).await;
    let body = json!({ "email": "ann@example.com", "emailVisibility": true,
        "password": "secret1234", "passwordConfirm": "secret1234" });
    let ann = ok(&app, &admin, "POST", PEOPLE, body).await;
    let ann = ann["id"].as_str().unwrap().to_string();
    let uri = format!("{PEOPLE}/{ann}");
    // ann hides her email after the fact
    let body = json!({ "emailVisibility": false });
    ok(&app, &admin, "PATCH", &uri, body).await;
    let (_, bob_token) = person(&app, &admin, "bob@example.com").await;
    let (_, boss_token) = person(&app, &admin, "boss@example.com").await;
    let body = json!({ "identity": "ann@example.com", "password": "secret1234" });
    let uri = "/api/collections/people/auth-with-password";
    let res = ok(&app, "", "POST", uri, body).await;
    let ann_token = res["token"].as_str().unwrap().to_string();

    let read = |token: String| {
        let app = app.clone();
        let uri = format!("{PEOPLE}/{ann}/history");
        async move {
            let (status, res) = call(&app, &token, "GET", &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{res}");
            assert_eq!(res["totalItems"], 2, "{res}");
            res
        }
    };
    // others don't see it in any change, not even the ones from when it was shown
    let res = read(bob_token).await;
    assert!(!res.to_string().contains("ann@example.com"), "{res}");
    assert!(
        res["items"][1]["after"].get("emailVisibility").is_some(),
        "{res}"
    );
    // she and whoever passes the manage rule do
    for token in [ann_token, boss_token] {
        let res = read(token).await;
        assert_eq!(
            res["items"][0]["before"]["email"], "ann@example.com",
            "{res}"
        );
        assert_eq!(
            res["items"][1]["after"]["email"], "ann@example.com",
            "{res}"
        );
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_view_hook_keeps_history_for_superusers() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_record_view_request
        .add(&["notes"], |mut e, next| async move {
            e.record.remove("title");
            next.run(e).await
        });
    let (app, admin, _dir) = ready_app_with(&tdb, ext).await;
    let mut body = notes();
    body["history"] = json!({ "rule": "" });
    ok(&app, &admin, "POST", "/api/collections", body).await;
    let made = ok(&app, &admin, "POST", RECORDS, json!({ "title": "one" })).await;
    let id = made["id"].as_str().unwrap().to_string();

    let (status, res) = history(&app, "", &id).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    let (status, res) = history(&app, &admin, &id).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["items"][0]["after"]["title"], "one", "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn turning_history_on_hides_what_was_kept_before() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let people = json!({ "name": "people", "type": "auth" });
    ok(&app, &admin, "POST", "/api/collections", people).await;
    ok(&app, &admin, "POST", "/api/collections", notes()).await;
    let (ann, ann_token) = person(&app, &admin, "ann@example.com").await;
    let (bob, bob_token) = person(&app, &admin, "bob@example.com").await;
    let id = "abc123456789012";
    let uri = format!("{RECORDS}/{id}");
    let body = json!({ "id": id, "owner": ann, "title": "ann's" });
    ok(&app, &ann_token, "POST", RECORDS, body).await;

    // deleted while history is off: no delete entry
    let off = json!({ "history": null });
    ok(&app, &admin, "PATCH", "/api/collections/notes", off).await;
    let (status, _) = call(&app, &ann_token, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let body = json!({ "id": id, "owner": bob, "title": "bob's" });
    ok(&app, &bob_token, "POST", RECORDS, body).await;
    let on = json!({ "history": { "rule": "owner = @request.auth.id" } });
    ok(&app, &admin, "PATCH", "/api/collections/notes", on).await;
    let body = json!({ "title": "bob's too" });
    ok(&app, &bob_token, "PATCH", &uri, body).await;

    let (status, res) = history(&app, &bob_token, id).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 1, "{res}");
    assert_eq!(res["items"][0]["action"], "update", "{res}");
    assert!(!res.to_string().contains("ann's"), "{res}");
    // superusers still see what was kept while it was on
    let (_, res) = history(&app, &admin, id).await;
    assert_eq!(res["totalItems"], 2, "{res}");
    assert_eq!(res["items"][1]["after"]["title"], "ann's", "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_reused_id_hides_a_record_removed_without_a_delete_entry() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let people = json!({ "name": "people", "type": "auth" });
    ok(&app, &admin, "POST", "/api/collections", people).await;
    ok(&app, &admin, "POST", "/api/collections", notes()).await;
    let (ann, ann_token) = person(&app, &admin, "ann@example.com").await;
    let (bob, bob_token) = person(&app, &admin, "bob@example.com").await;
    let id = "abc123456789012";
    let uri = format!("{RECORDS}/{id}");
    let body = json!({ "id": id, "owner": ann, "title": "ann's" });
    ok(&app, &ann_token, "POST", RECORDS, body).await;
    let body = json!({ "title": "ann's too" });
    ok(&app, &ann_token, "PATCH", &uri, body).await;

    // emptied in SQL: no row trigger runs, so no delete entry
    let db = tdb.pool().get().await.unwrap();
    db.batch_execute("TRUNCATE slonbase.notes").await.unwrap();
    let body = json!({ "id": id, "owner": bob, "title": "bob's" });
    ok(&app, &bob_token, "POST", RECORDS, body).await;

    let (status, res) = history(&app, &bob_token, id).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 1, "{res}");
    assert_eq!(res["items"][0]["action"], "create", "{res}");
    assert!(!res.to_string().contains("ann's"), "{res}");
    let (_, res) = history(&app, &admin, id).await;
    assert_eq!(res["totalItems"], 3, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn history_is_read_as_the_record_was_when_the_rule_passed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let people = json!({ "name": "people", "type": "auth" });
    ok(&app, &admin, "POST", "/api/collections", people).await;
    ok(&app, &admin, "POST", "/api/collections", notes()).await;
    let (ann, _) = person(&app, &admin, "ann@example.com").await;
    let (bob, bob_token) = person(&app, &admin, "bob@example.com").await;
    let body = json!({ "owner": bob, "title": "bob's" });
    let made = ok(&app, &bob_token, "POST", RECORDS, body).await;
    let id = made["id"].as_str().unwrap().to_string();

    // the history waits on a lock, after the rule passed for bob, while the record goes to ann
    let mut db = tdb.pool().get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    tx.batch_execute("LOCK TABLE _slonbase.history IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let read = tokio::spawn({
        let (app, token, id) = (app.clone(), bob_token.clone(), id.clone());
        async move { history(&app, &token, &id).await }
    });
    let watch = tdb.pool().get().await.unwrap();
    for _ in 0..500 {
        let waiting: i64 = watch
            .query_one(
                "SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid = l.relation
                 WHERE NOT l.granted AND c.relname = 'history'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        if waiting > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tx.execute(
        "UPDATE slonbase.notes SET owner = $1, title = 'ann''s now' WHERE id = $2",
        &[&ann, &id],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let (status, res) = read.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 1, "{res}");
    assert!(!res.to_string().contains("ann's now"), "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_restore_that_fails_leaves_history_writable() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    ok(&app, &admin, "POST", "/api/collections", notes()).await;
    let made = ok(&app, &admin, "POST", RECORDS, json!({ "title": "one" })).await;
    let id = made["id"].as_str().unwrap().to_string();
    let uri = format!("{RECORDS}/{id}");

    // a backup that this installation can't restore (settings sealed with a key it lacks)
    let db = tdb.pool().get().await.unwrap();
    db.batch_execute(
        r#"INSERT INTO _slonbase.params (key, value) VALUES ('settings:unreadable', '{"sealed": "x"}')"#,
    )
    .await
    .unwrap();
    let body = json!({ "name": "b.zip" });
    let (status, res) = call(&app, &admin, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    db.batch_execute("DELETE FROM _slonbase.params WHERE key = 'settings:unreadable'")
        .await
        .unwrap();
    for title in ["two", "three", "four"] {
        ok(&app, &admin, "PATCH", &uri, json!({ "title": title })).await;
    }

    let restore = "/api/backups/b.zip/restore";
    let (status, res) = call(&app, &admin, "POST", restore, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    // the entry ids go on after the kept ones
    ok(&app, &admin, "PATCH", &uri, json!({ "title": "five" })).await;
    let (_, res) = history(&app, &admin, &id).await;
    assert_eq!(res["totalItems"], 5, "{res}");
    assert_eq!(res["items"][0]["after"]["title"], "five", "{res}");
    tdb.drop_db().await;
}
