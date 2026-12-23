//! Smaller things hooks do as in PocketBase. See `setup_flow.rs` for how to point the tests at
//! a database.
#![cfg(feature = "js")]

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::config::HooksConfig;

const HOOKS: &str = r#"
routerAdd("GET", "/api/js/super", (e) => e.noContent(204), $apis.requireSuperuserAuth());
routerAdd("GET", "/api/js/owner/{id}", (e) => e.noContent(204), $apis.requireSuperuserOrOwnerAuth("id"));

routerAdd("GET", "/api/js/query", (e) =>
  e.json(200, { q: e.request.url.query().get("q"), info: e.requestInfo().query.q }));

routerAdd("GET", "/api/js/values", (e) => {
  const notes = $app.findCollectionByNameOrId("notes");
  const record = new Record(notes, { tags: ["a"], meta: { n: [1] } });
  record.set("due", new Date(Date.UTC(2020, 0, 2, 3, 4, 5)));
  const copy = record.clone();
  copy.get("tags").push("b");
  copy.get("meta").n.push(2);

  for (const title of ["one", "two", "three"]) $app.save(new Record(notes, { title }));
  e.json(200, {
    due: record.getString("due"),
    created: new Record(notes, { due: new Date(Date.UTC(2021, 0, 1)) }).getString("due"),
    tags: record.get("tags"),
    meta: record.get("meta"),
    all: $app.countRecords("notes"),
    filtered: $app.countRecords("notes", "title = {:t}", { t: "one" }),
    expression: $app.countRecords("notes", $dbx.in("title", "one", "two")),
    both: $app.countRecords("notes", $dbx.hashExp({ title: "one" }), $dbx.exp("title <> {:t}", { t: "one" })),
    hash: $app.countRecords("notes", { title: "three" }),
    raw: $app.db().newQuery("SELECT 1 AS n -- the end").all(),
    records: $app.db().newQuery("SELECT * FROM notes WHERE title = 'one' -- the end").all().length,
  });
});

routerAdd("GET", "/api/js/require", (e) => {
  const tries = [];
  for (let i = 0; i < 2; i++) {
    try {
      tries.push(require(`${__hooks}/broken.js`));
    } catch (err) {
      tries.push(err.message);
    }
  }
  e.json(200, tries);
});

routerAdd("GET", "/api/js/http", (e) => {
  const url = e.requestInfo().query.url;
  e.json(200, [0, undefined, null].map((timeout) => $http.send({ url, timeout }).statusCode));
});

routerAdd("POST", "/api/js/mail", (e) => {
  const meta = $app.settings().meta;
  const message = new MailerMessage(Object.assign({ to: [{ address: "a@example.com" }], subject: "s", html: "h" },
    e.requestInfo().body.sender ? { from: { address: meta.senderAddress, name: meta.senderName } } : {},
    e.requestInfo().body.extra));
  $app.newMailClient().send(message);
  e.noContent(204);
});
onMailerSend((e) => {
  if (e.message.subject === "add") e.message.to.push({ address: "b@example.com" });
  if (e.message.subject === "copy") e.message.bcc = [{ address: "b@example.com" }];
  e.next();
});

routerUse((e) => {
  if (!e.request.url.path.startsWith("/api/js/fail")) return e.next();
  e.setHeader("X-Seen", "yes");
  if (e.request.url.query().get("pass") === "1") return e.next();
  try {
    e.next();
  } catch (err) {
    return e.json(418, { status: err.status, message: err.message, data: err.data });
  }
});
routerAdd("GET", "/api/js/fail", () => {
  throw new BadRequestError("nope", { field: { code: "c", message: "m" } });
});
"#;

async fn app_with_hooks(tdb: &TestDb) -> (Arc<App>, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.pb.js"), HOOKS).unwrap();
    std::fs::write(
        dir.path().join("broken.js"),
        "module.exports = { half: true }; throw new Error('broken module');",
    )
    .unwrap();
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
async fn hooks_behave_as_in_pocketbase() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _hooks) = app_with_hooks(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let get = async |path: &str, headers: &[(&str, &str)]| -> (StatusCode, Value) {
        request(&app, "GET", path, headers, None).await
    };

    for (name, extra) in [
        (
            "notes",
            json!({ "fields": [
            { "name": "title", "type": "text" },
            { "name": "due", "type": "date" },
            { "name": "tags", "type": "select", "values": ["a", "b"], "maxSelect": 2 },
            { "name": "meta", "type": "json" },
        ] }),
        ),
        ("users", json!({ "type": "auth" })),
    ] {
        let mut body = extra;
        body["name"] = json!(name);
        let (status, res) = request(&app, "POST", "/api/collections", &admin, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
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
    let id = res["id"].as_str().unwrap().to_string();
    let (_, res) = request(
        &app,
        "POST",
        "/api/collections/users/auth-with-password",
        &[],
        Some(json!({ "identity": "a@example.com", "password": "password123" })),
    )
    .await;
    let user = format!("Bearer {}", res["token"].as_str().unwrap());
    let user = [("authorization", user.as_str())];

    // who may pass
    assert_eq!(get("/api/js/super", &[]).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(get("/api/js/super", &user).await.0, StatusCode::FORBIDDEN);
    assert_eq!(get("/api/js/super", &admin).await.0, StatusCode::NO_CONTENT);
    let owner = format!("/api/js/owner/{id}");
    assert_eq!(get(&owner, &[]).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        get("/api/js/owner/other", &user).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(get(&owner, &user).await.0, StatusCode::NO_CONTENT);

    let (_, res) = get("/api/js/query?q=1&q=2", &[]).await;
    assert_eq!(res, json!({ "q": "1", "info": "1" }));

    let (status, res) = get("/api/js/values", &[]).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        res,
        json!({
            "due": "2020-01-02 03:04:05.000Z", "created": "2021-01-01 00:00:00.000Z",
            "tags": ["a"], "meta": { "n": [1] },
            "all": 3, "filtered": 1, "expression": 2, "both": 0, "hash": 1,
            "raw": [{ "n": 1 }], "records": 1,
        })
    );

    // a module that failed fails again
    let (_, res) = get("/api/js/require", &[]).await;
    assert_eq!(res, json!(["broken module", "broken module"]));

    // no timeout is the default one, not one second
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let slow = axum::Router::new().fallback(async || {
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    });
    tokio::spawn(async move { axum::serve(listener, slow).await.unwrap() });
    let (status, res) = get(&format!("/api/js/http?url={url}"), &[]).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res, json!([200, 200, 200]));

    // what a mail can't carry is an error
    let mail = async |body: Value| {
        request(&app, "POST", "/api/js/mail", &[], Some(body))
            .await
            .0
    };
    assert_eq!(mail(json!({})).await, StatusCode::NO_CONTENT);
    assert_eq!(
        mail(json!({ "sender": true })).await,
        StatusCode::NO_CONTENT
    );
    for extra in [
        json!({ "cc": [{ "address": "b@example.com" }] }),
        json!({ "bcc": [{ "address": "b@example.com" }] }),
        json!({ "from": { "address": "other@example.com" } }),
        json!({ "headers": { "Reply-To": "b@example.com" } }),
    ] {
        assert_eq!(
            mail(json!({ "extra": extra })).await,
            StatusCode::BAD_REQUEST,
            "{extra}"
        );
    }
    // (in onMailerSend the send fails, as for any error of that hook)
    for subject in ["add", "copy"] {
        let status = mail(json!({ "extra": { "subject": subject } })).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{subject}");
    }

    // middleware catches the route's error, or lets it through as it was
    let (status, res) = get("/api/js/fail", &[]).await;
    assert_eq!(status, StatusCode::IM_A_TEAPOT, "{res}");
    assert_eq!(res["message"], "nope");
    assert_eq!(res["status"], 400);
    assert_eq!(res["data"]["field"]["code"], "c");
    let (status, headers, body) =
        raw_request(&app, "GET", "/api/js/fail?pass=1", &[], Vec::new()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(headers["x-seen"], "yes");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["data"]["field"]["code"], "c");

    drop(app);
    tdb.drop_db().await;
}
