//! What record hooks see of a write and what `e.next()` does, as in PocketBase. See
//! `setup_flow.rs` for how to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::config::HooksConfig;

const HOOKS: &str = r#"
const seen = (e, what) => e.app.db().newQuery("INSERT INTO public.seen (what) VALUES ({:w})").bind({ w: what }).execute();

onRecordEnrich((e) => {
  const info = e.requestInfo;
  e.record.set("asked", [info.method, info.context, info.auth ? "auth" : "guest", e.requestInfo().method].join(" "));
  e.next();
}, "notes");

onRecordCreate((e) => {
  seen(e, "create id=" + (e.record.id !== "") + " new=" + e.record.isNew() + " original=" + JSON.stringify(e.record.original().getString("title")));
  e.next();
}, "notes");
onRecordValidate((e) => {
  seen(e, "validate new=" + e.record.isNew() + " original=" + e.record.original().getString("title"));
  e.next();
}, "notes");
onRecordUpdate((e) => {
  seen(e, "update original=" + e.record.original().getString("title") + " title=" + e.record.getString("title"));
  e.next();
  seen(e, "updated original=" + e.record.original().getString("title"));
}, "notes");
onRecordUpdateExecute((e) => {
  e.next();
  seen(e, "executed original=" + e.record.original().getString("title"));
}, "notes");
onRecordAfterUpdateSuccess((e) => {
  seen(e, "after original=" + e.record.original().getString("title"));
  e.next();
}, "notes");

onRecordCreateRequest((e) => {
  const title = e.record.getString("title");
  if (title === "twice") {
    e.next();
    e.next();
    return;
  }
  e.next();
  if (title.startsWith("after")) throw new Error("after the write");
}, "notes");
onRecordUpdateRequest((e) => {
  seen(e, "request original=" + e.record.original().getString("title") + " title=" + e.record.getString("title"));
  e.next();
  if (e.record.getString("title") === "after update") throw new BadRequestError("after the write");
}, "notes");
onRecordDeleteRequest((e) => {
  e.next();
  throw new BadRequestError("after the write");
}, "notes");
onRecordViewRequest((e) => {
  e.next();
  if (e.record.getString("title") === "private") throw new ForbiddenError("Not this one.");
}, "notes");

// model hooks roll back, sign-in hooks refuse
onRecordCreateExecute((e) => {
  e.next();
  if (e.record.getString("title") === "rolled back") throw new BadRequestError("undone");
}, "notes");
onRecordAuthWithPasswordRequest((e) => {
  e.next();
  throw new ForbiddenError("no sign-ins");
}, "users");
"#;

async fn app_with_hooks(tdb: &TestDb) -> (Arc<App>, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.pb.js"), HOOKS).unwrap();
    let mut ext = slonbase::Extensions::default();
    let config = HooksConfig {
        dir: dir.path().to_path_buf(),
        pool_size: 2,
        watch: false,
        ..Default::default()
    };
    slonbase::js::load(&config, &mut ext).await.unwrap();
    let (app, token, _dir) = ready_app_with(tdb, ext).await;
    (app, token, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_hooks_see_the_write_and_errors_after_it_dont_undo_the_answer() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _hooks) = app_with_hooks(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("CREATE TABLE public.seen (n serial, what text)")
        .await
        .unwrap();
    let seen = async || -> Vec<String> {
        let rows = client
            .query("DELETE FROM public.seen RETURNING n, what", &[])
            .await
            .unwrap();
        let mut rows: Vec<(i32, String)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
        rows.sort();
        rows.into_iter().map(|(_, what)| what).collect()
    };
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &admin,
        Some(json!({
            "name": "notes", "listRule": "", "viewRule": "", "createRule": "", "updateRule": "",
            "deleteRule": "", "fields": [{ "name": "title", "type": "text" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let records = "/api/collections/notes/records";
    let create = async |title: &str| -> (StatusCode, Value) {
        request(&app, "POST", records, &[], Some(json!({ "title": title }))).await
    };
    let count = async |title: &str| -> i64 {
        let sql = "SELECT count(*) FROM slonbase.notes WHERE title = $1";
        client.query_one(sql, &[&title]).await.unwrap().get(0)
    };

    // the id is there before the create hooks, the record new in them and in validation
    let (status, res) = create("first").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["asked"], "POST default guest POST");
    let id = res["id"].as_str().unwrap().to_string();
    assert_eq!(
        seen().await,
        [
            "create id=true new=true original=\"\"",
            "validate new=true original="
        ]
    );

    let url = format!("{records}/{id}");
    let (status, res) = request(&app, "PATCH", &url, &[], Some(json!({ "title": "second" }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // (the hook of the success runs in the background)
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let mut got = seen().await;
    // (it runs in the background, so anywhere among the others)
    let after = got.iter().position(|w| w.starts_with("after ")).unwrap();
    assert_eq!(got.remove(after), "after original=first");
    assert_eq!(
        got,
        [
            "request original=first title=second",
            "update original=first title=second",
            "updated original=first",
            "validate new=false original=first",
            "executed original=first",
        ]
    );

    // a second `e.next()` does nothing more
    let (status, res) = create("twice").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(count("twice").await, 1);

    // the write stands, and is answered as such, when a request hook fails after it
    let (status, res) = create("after create").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res.get("title"), None, "{res}");
    assert_eq!(res["collectionName"], "notes");
    let (status, res) = request(
        &app,
        "PATCH",
        &url,
        &[],
        Some(json!({ "title": "after update" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["id"].as_str(), Some(id.as_str()));
    let (status, res) = request(&app, "DELETE", &url, &[], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(count("after update").await, 0);

    // in a batch nothing is committed yet: the error undoes it all
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &admin,
        Some(json!({ "batch": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let batch = json!({ "requests": [{ "method": "POST", "url": records, "body": { "title": "after in batch" } }] });
    let (status, res) = request(&app, "POST", "/api/batch", &[], Some(batch)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(count("after in batch").await, 0);

    // a view is still refused, model hooks roll back, sign-in hooks refuse
    let (_, res) = create("private").await;
    let private = format!("{records}/{}", res["id"].as_str().unwrap());
    let (status, res) = request(&app, "GET", &private, &[], None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    let (status, res) = create("rolled back").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(count("rolled back").await, 0);
    let users = json!({ "name": "users", "type": "auth" });
    let (status, res) = request(&app, "POST", "/api/collections", &admin, Some(users)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let user = json!({ "email": "a@example.com", "password": "password123", "passwordConfirm": "password123" });
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/users/records",
        &admin,
        Some(user),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/users/auth-with-password",
        &[],
        Some(json!({ "identity": "a@example.com", "password": "password123" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");

    drop(client);
    drop(app);
    tdb.drop_db().await;
}
