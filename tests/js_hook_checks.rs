//! Checks made in JavaScript hooks refuse what they are meant to. See `setup_flow.rs` for how
//! to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::*;
use slonbase::app::App;
use slonbase::config::HooksConfig;

struct Server {
    app: Arc<App>,
    token: String,
    tdb: TestDb,
    _hooks: tempfile::TempDir,
    _config: tempfile::TempDir,
}

impl Server {
    async fn start(hooks: &str) -> Option<Self> {
        let tdb = TestDb::create().await?;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.pb.js"), hooks).unwrap();
        let mut ext = slonbase::Extensions::default();
        slonbase::js::load(
            &HooksConfig {
                dir: dir.path().to_path_buf(),
                pool_size: 2,
                watch: false,
                ..Default::default()
            },
            &mut ext,
        )
        .await
        .unwrap();
        let (app, token, config) = ready_app_with(&tdb, ext).await;
        Some(Self {
            app,
            token,
            tdb,
            _hooks: dir,
            _config: config,
        })
    }

    /// A request by a guest.
    async fn guest(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        request(&self.app, method, uri, &[], body).await
    }

    /// A request by the superuser.
    async fn admin(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let bearer = format!("Bearer {}", self.token);
        let headers = [("authorization", bearer.as_str())];
        request(&self.app, method, uri, &headers, body).await
    }

    async fn collection(&self, name: &str, fields: Value) {
        let (status, res) = self
            .admin(
                "POST",
                "/api/collections",
                Some(json!({
                    "name": name, "listRule": "", "viewRule": "", "createRule": "",
                    "updateRule": "", "deleteRule": "", "fields": fields,
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    /// The stored records of a collection, read in SQL so that no hook is in the way.
    async fn stored(&self, name: &str, column: &str) -> Vec<String> {
        let client = self.tdb.pool().get().await.unwrap();
        client
            .query(
                &format!("SELECT {column}::text FROM slonbase.\"{name}\" ORDER BY 1"),
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    async fn stop(self) {
        drop(self.app);
        self.tdb.drop_db().await;
    }
}

fn records(collection: &str) -> String {
    format!("/api/collections/{collection}/records")
}

const FORGETFUL: &str = r#"
const skip = (e) => { if (e.record && e.record.getString("title") === "keep") e.next(); };
onRecordCreate((e) => { if (e.record.getString("title") !== "vetoed") e.next(); }, "posts");
onRecordUpdate((e) => { if (e.record.getString("title") !== "vetoed") e.next(); }, "posts");
onModelDelete((e) => { if (e.record.getString("title") !== "kept") e.next(); }, "posts");
onCollectionCreate((e) => { if (e.collection.name !== "vetoed") e.next(); });
onCollectionUpdate((e) => { if (e.collection.name !== "posts") e.next(); });
onCollectionDelete((e) => { if (e.collection.name !== "posts") e.next(); });
// a validate hook needs no `next`
onRecordValidate(() => {}, "posts");
onCollectionValidate(() => {});

onRecordViewRequest(() => {}, "quiet");
onRecordsListRequest(() => {}, "quiet");
onRecordCreateRequest(() => {}, "quiet");
onRecordUpdateRequest(() => {}, "quiet");
onRecordViewRequest((e) => e.json(418, { own: true }), "loud");
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_does_not_call_next_stops_the_action() {
    let Some(server) = Server::start(FORGETFUL).await else {
        return;
    };
    let title = json!([{ "name": "title", "type": "text" }]);
    for name in ["posts", "quiet", "loud"] {
        server.collection(name, title.clone()).await;
    }

    let posts = records("posts");
    let (status, res) = server
        .guest("POST", &posts, Some(json!({ "title": "vetoed" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["message"], "The write was cancelled by a hook.");
    let (status, kept) = server
        .guest("POST", &posts, Some(json!({ "title": "kept" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    let one = format!("{posts}/{}", kept["id"].as_str().unwrap());
    let (status, res) = server
        .guest("PATCH", &one, Some(json!({ "title": "vetoed" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, res) = server.guest("DELETE", &one, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(server.stored("posts", "title").await, ["kept"]);

    let (status, res) = server
        .admin(
            "POST",
            "/api/collections",
            Some(json!({ "name": "vetoed" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["message"], "The change was cancelled by a hook.");
    let (status, res) = server
        .admin(
            "PATCH",
            "/api/collections/posts",
            Some(json!({ "listRule": null })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, res) = server.admin("DELETE", "/api/collections/posts", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(server.stored("posts", "title").await, ["kept"]);

    // request hooks: no records are sent, and nothing is written
    let (status, record) = server
        .admin("POST", &records("loud"), Some(json!({ "title": "secret" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    let (status, res) = server
        .guest(
            "GET",
            &format!("{}/{}", records("loud"), record["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(
        (status, &res["own"]),
        (StatusCode::IM_A_TEAPOT, &json!(true))
    );

    let quiet = records("quiet");
    let client = server.tdb.pool().get().await.unwrap();
    client
        .execute(
            "INSERT INTO slonbase.quiet (id, title) VALUES ('quietrecord0001', 'secret')",
            &[],
        )
        .await
        .unwrap();
    drop(client);
    let one = format!("{quiet}/quietrecord0001");
    for (method, uri, body) in [
        ("GET", quiet.as_str(), None),
        ("GET", one.as_str(), None),
        ("POST", quiet.as_str(), Some(json!({ "title": "new" }))),
        ("PATCH", one.as_str(), Some(json!({ "title": "changed" }))),
    ] {
        let (status, res) = server.guest(method, uri, body).await;
        assert_eq!(
            (status, &res),
            (StatusCode::OK, &Value::Null),
            "{method} {uri}"
        );
    }
    let (status, res) = server
        .guest(
            "POST",
            "/api/batch",
            Some(json!({ "requests": [{ "method": "POST", "url": quiet, "body": { "title": "new" } }] })),
        )
        .await;
    assert_ne!(res[0]["body"]["title"], "new", "{status} {res}");
    assert_eq!(server.stored("quiet", "title").await, ["secret"]);

    server.stop().await;
}

const GUARDS: &str = r#"
const guard = (e) => {
  if (e.record.getString("role") === "admin" || e.record.getStringSlice("tags").includes("admin")
      || e.record.getInt("n") > 100) {
    throw new ForbiddenError("no");
  }
  if (e.record.getString("title") === "force") {
    e.record.set("n", 1);
    e.record.set("tags", ["a"]);
    e.record.set("role", "user");
  }
  e.next();
};
onRecordCreateRequest(guard, "asked");
onRecordUpdateRequest(guard, "asked");
onRecordCreate(guard, "modelled");
onRecordUpdate(guard, "modelled");
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hooks_check_the_values_that_would_be_written() {
    let Some(server) = Server::start(GUARDS).await else {
        return;
    };
    let fields = json!([
        { "name": "title", "type": "text" },
        { "name": "role", "type": "select", "values": ["user", "admin"], "maxSelect": 1 },
        { "name": "tags", "type": "select", "values": ["a", "b", "admin"], "maxSelect": 3 },
        { "name": "n", "type": "number" },
    ]);
    let (status, res) = server
        .admin(
            "PATCH",
            "/api/settings",
            Some(json!({ "batch": { "enabled": true } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for name in ["asked", "modelled"] {
        server.collection(name, fields.clone()).await;
        let url = records(name);
        let (status, record) = server.guest("POST", &url, Some(json!({ "n": "1" }))).await;
        assert_eq!(status, StatusCode::OK, "{record}");
        let one = format!("{url}/{}", record["id"].as_str().unwrap());
        for body in [
            json!({ "role": ["admin"] }),
            json!({ "role": ["user", "admin"] }),
            json!({ "tags+": "admin" }),
            json!({ "+tags": ["admin"] }),
            json!({ "n+": 500 }),
            json!({ "n": "500" }),
        ] {
            for (method, uri) in [("POST", &url), ("PATCH", &one)] {
                let (status, res) = server.guest(method, uri, Some(body.clone())).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "{name} {method} {body}: {res}"
                );
            }
            let batch = json!({ "requests": [{ "method": "PATCH", "url": one, "body": body }] });
            let (status, res) = server.guest("POST", "/api/batch", Some(batch)).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{name} batch {body}: {res}"
            );
        }

        // what a handler sets is what is written, whatever modifiers were sent
        for (method, uri) in [("POST", &url), ("PATCH", &one)] {
            let body = json!({ "title": "force", "n+": 50, "tags+": "b", "role": ["user"] });
            let (status, res) = server.guest(method, uri, Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{res}");
            assert_eq!(res["n"], 1, "{res}");
            assert_eq!(res["tags"], json!(["a"]), "{res}");
            assert_eq!(res["role"], "user", "{res}");
        }

        // a modifier the handlers leave alone still counts from the record as written
        let (status, res) = server
            .guest("PATCH", &one, Some(json!({ "title": "counter", "n": 0 })))
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let add = || server.guest("PATCH", &one, Some(json!({ "n+": 1 })));
        let added = futures_util::future::join_all((0..20).map(|_| add())).await;
        for (status, res) in added {
            assert_eq!(status, StatusCode::OK, "{res}");
        }
        let (_, res) = server.guest("GET", &one, None).await;
        assert_eq!(res["n"], 20, "{name}: {res}");
    }

    server.stop().await;
}

const ASYNC: &str = r#"
const refuse = async (e) => {
  if (e.record.getString("title") === "no") throw new ForbiddenError("no");
  e.next();
};
onRecordCreateRequest(refuse, "requests");
onRecordCreate(refuse, "models");
onRecordValidate(async (e) => {
  await null;
  if (e.record.getString("title") === "no") throw new ForbiddenError("no");
}, "validated");
onRecordViewRequest(async () => { throw new ForbiddenError("no"); }, "requests");
onRecordCreateRequest((e) => {
  if (e.record.getString("title") === "no") return new ForbiddenError("no");
  e.next();
}, "returned");

routerAdd("GET", "/api/js/throws", async () => { throw new BadRequestError("thrown"); });
routerAdd("GET", "/api/js/returns", () => new BadRequestError("returned"));
routerAdd("GET", "/api/js/forbids", async (e) => e.forbiddenError("no"));
routerAdd("GET", "/api/js/waits", async (e) => { await null; return e.json(200, { late: true }); });
routerAdd("GET", "/api/js/never", async () => { await new Promise(() => {}); });
const silent = (e) => { e.next(); };
routerAdd("GET", "/api/js/behind", async () => { throw new ForbiddenError("behind"); }, silent);
routerAdd("GET", "/api/js/behind-returned", (e) => e.forbiddenError("behind"), silent);
routerAdd("GET", "/api/js/guarded", (e) => e.json(200, {}), async () => { throw new ForbiddenError("no"); });
routerUse((e) => {
  if (e.request.url.path === "/api/js/used") return e.forbiddenError("no");
  return e.next();
});
routerAdd("GET", "/api/js/used", (e) => e.json(200, {}));
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn errors_of_async_handlers_and_returned_errors_refuse() {
    let Some(server) = Server::start(ASYNC).await else {
        return;
    };
    let title = json!([{ "name": "title", "type": "text" }]);
    for name in ["requests", "models", "validated", "returned"] {
        server.collection(name, title.clone()).await;
        let (status, res) = server
            .guest("POST", &records(name), Some(json!({ "title": "no" })))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {res}");
        let (status, res) = server
            .guest("POST", &records(name), Some(json!({ "title": "yes" })))
            .await;
        assert_eq!(status, StatusCode::OK, "{name}: {res}");
        assert_eq!(server.stored(name, "title").await, ["yes"], "{name}");
    }
    let id = server.stored("requests", "id").await.remove(0);
    let (status, res) = server
        .guest("GET", &format!("{}/{id}", records("requests")), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");

    for (path, expected) in [
        ("throws", StatusCode::BAD_REQUEST),
        ("returns", StatusCode::BAD_REQUEST),
        ("forbids", StatusCode::FORBIDDEN),
        ("waits", StatusCode::OK),
        ("never", StatusCode::BAD_REQUEST),
        ("behind", StatusCode::FORBIDDEN),
        ("behind-returned", StatusCode::FORBIDDEN),
        ("guarded", StatusCode::FORBIDDEN),
        ("used", StatusCode::FORBIDDEN),
    ] {
        let (status, res) = server.guest("GET", &format!("/api/js/{path}"), None).await;
        assert_eq!(status, expected, "{path}: {res}");
    }

    server.stop().await;
}

const ADDRESSES: &str = r#"
const check = (e) => {
  if (e.realIP() === "203.0.113.9") throw new ForbiddenError("blocked");
  if (e.realIP() !== "203.0.113.7") throw new BadRequestError("no address: " + e.realIP());
  e.next();
};
onRecordCreateRequest(check, "posts");
onRecordViewRequest(check, "posts");
onRecordsListRequest(check, "posts");
onRecordAuthWithPasswordRequest(check, "members");
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_hooks_know_the_callers_address() {
    let Some(server) = Server::start(ADDRESSES).await else {
        return;
    };
    server
        .collection("posts", json!([{ "name": "title", "type": "text" }]))
        .await;
    let (status, res) = server
        .admin(
            "PATCH",
            "/api/settings",
            Some(json!({ "trustedProxy": { "headers": ["X-Test-IP"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (status, res) = server
        .admin(
            "POST",
            "/api/collections",
            Some(json!({ "name": "members", "type": "auth" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let member = json!({ "email": "member@example.com", "password": ADMIN_PASSWORD, "passwordConfirm": ADMIN_PASSWORD });
    let (status, res) = server
        .admin("POST", &records("members"), Some(member))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    for (address, expected) in [
        ("203.0.113.7", StatusCode::OK),
        ("203.0.113.9", StatusCode::FORBIDDEN),
    ] {
        let headers = [("x-test-ip", address)];
        let (status, res) = request(
            &server.app,
            "POST",
            &records("posts"),
            &headers,
            Some(json!({ "title": "hello" })),
        )
        .await;
        assert_eq!(status, expected, "{res}");
        let (status, res) = request(&server.app, "GET", &records("posts"), &headers, None).await;
        assert_eq!(status, expected, "{res}");
        let (status, res) = request(
            &server.app,
            "POST",
            "/api/collections/members/auth-with-password",
            &headers,
            Some(json!({ "identity": "member@example.com", "password": ADMIN_PASSWORD })),
        )
        .await;
        assert_eq!(status, expected, "{res}");
    }

    server.stop().await;
}

const SHOWN: &str = r#"
onRecordViewRequest((e) => {
  if (e.record.getString("secret") === "locked" || e.record.email() === "locked@example.com") {
    throw new ForbiddenError("locked");
  }
  e.next();
}, "guarded");
onRecordsListRequest((e) => {
  if (e.records.some((r) => r.getString("secret") === "locked")) throw new ForbiddenError("locked");
  e.next();
}, "guarded");
onRecordEnrich((e) => {
  if (e.record.getString("secret") === "locked") e.record.hide("nick");
  e.next();
}, "guarded");

const mark = (e) => {
  const all = e.records || [e.record];
  for (const r of all) r.hide("nick").unhide("secret");
  e.next();
};
onRecordViewRequest(mark, "marked");
onRecordsListRequest(mark, "marked");
onRecordCreateRequest(mark, "marked");
onRecordUpdateRequest(mark, "marked");
onRecordCreate((e) => { e.record.hide("nick"); e.next(); }, "modelled");
onRecordAuthRequest((e) => { e.record.hide("nick").unhide("secret"); e.next(); }, "marked");

const found = () => $app.findRecordById("people", "personrecord001");
routerAdd("GET", "/api/js/one", (e) => e.json(200, found()));
routerAdd("GET", "/api/js/list", (e) => e.json(200, { items: $app.findRecordsByFilter("people", "") }));
routerAdd("GET", "/api/js/forms", (e) => e.json(200, {
  exported: found().publicExport(), text: JSON.parse(JSON.stringify(found())),
}));
routerAdd("GET", "/api/js/unhidden", (e) => e.json(200, found().unhide("secret").ignoreEmailVisibility(true)));
routerAdd("GET", "/api/js/superuser", (e) => e.json(200, $app.findAuthRecordByEmail("_superusers", "admin@example.com")));
"#;

fn person(email: &str, secret: &str) -> Value {
    json!({
        "email": email, "password": ADMIN_PASSWORD, "passwordConfirm": ADMIN_PASSWORD,
        "nick": "nick", "secret": secret,
    })
}

async fn people(server: &Server, name: &str) {
    let (status, res) = server
        .admin(
            "POST",
            "/api/collections",
            Some(json!({
                "name": name, "type": "auth", "listRule": "", "viewRule": "", "createRule": "",
                "updateRule": "",
                "fields": [
                    { "name": "nick", "type": "text" },
                    { "name": "secret", "type": "text", "hidden": true },
                ],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// What of `nick`, `secret` and `email` a record was sent with.
fn sent(record: &Value) -> Vec<&'static str> {
    ["nick", "secret", "email"]
        .into_iter()
        .filter(|key| record.get(key).is_some())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routes_leave_out_hidden_fields_and_private_addresses() {
    let Some(server) = Server::start(SHOWN).await else {
        return;
    };
    people(&server, "people").await;
    let mut body = person("one@example.com", "s3cret");
    body["id"] = json!("personrecord001");
    let (status, res) = server.admin("POST", &records("people"), Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (_, one) = server.guest("GET", "/api/js/one", None).await;
    assert_eq!(sent(&one), ["nick"], "{one}");
    let (_, list) = server.guest("GET", "/api/js/list", None).await;
    assert_eq!(sent(&list["items"][0]), ["nick"], "{list}");
    let (_, forms) = server.guest("GET", "/api/js/forms", None).await;
    assert_eq!(sent(&forms["exported"]), ["nick"], "{forms}");
    assert_eq!(sent(&forms["text"]), ["nick"], "{forms}");
    let (_, unhidden) = server.guest("GET", "/api/js/unhidden", None).await;
    assert_eq!(sent(&unhidden), ["nick", "secret", "email"], "{unhidden}");
    let (_, superuser) = server.guest("GET", "/api/js/superuser", None).await;
    assert!(superuser.get("id").is_some(), "{superuser}");
    assert!(superuser.get("email").is_none(), "{superuser}");

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_list_and_enrich_hooks_can_check_hidden_values() {
    let Some(server) = Server::start(SHOWN).await else {
        return;
    };
    people(&server, "guarded").await;
    let url = records("guarded");
    let mut ids = Vec::new();
    for (email, secret) in [
        ("open@example.com", "open"),
        ("other@example.com", "locked"),
        ("locked@example.com", "open"),
    ] {
        let (status, res) = server
            .admin("POST", &url, Some(person(email, secret)))
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        ids.push(res["id"].as_str().unwrap().to_string());
    }
    let view = |i: usize| format!("{url}/{}", ids[i]);

    let (status, res) = server.guest("GET", &view(0), None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(sent(&res), ["nick"], "{res}");
    for i in [1, 2] {
        let (status, res) = server.guest("GET", &view(i), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    }
    let (status, res) = server.guest("GET", &url, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    // enrich, on a response the request hooks don't see
    let (status, res) = server
        .guest("PATCH", &view(1), Some(json!({ "nick": "new" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(sent(&res), Vec::<&str>::new(), "{res}");

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hide_and_unhide_work_in_record_and_auth_hooks() {
    let Some(server) = Server::start(SHOWN).await else {
        return;
    };
    for name in ["marked", "modelled"] {
        people(&server, name).await;
    }
    let url = records("marked");
    let (status, res) = server
        .guest("POST", &url, Some(person("one@example.com", "s3cret")))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(sent(&res), ["secret"], "create: {res}");
    let one = format!("{url}/{}", res["id"].as_str().unwrap());
    let (_, res) = server.guest("GET", &one, None).await;
    assert_eq!(sent(&res), ["secret"], "view: {res}");
    assert_eq!(res["collectionName"], "marked", "{res}");
    let (_, res) = server.guest("GET", &url, None).await;
    assert_eq!(sent(&res["items"][0]), ["secret"], "list: {res}");
    let (_, res) = server
        .guest("PATCH", &one, Some(json!({ "nick": "new" })))
        .await;
    assert_eq!(sent(&res), ["secret"], "update: {res}");
    let (status, res) = server
        .guest(
            "POST",
            "/api/collections/marked/auth-with-password",
            Some(json!({ "identity": "one@example.com", "password": ADMIN_PASSWORD })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(sent(&res["record"]), ["secret", "email"], "sign-in: {res}");
    // superusers see every field, whatever the handlers hide
    let (_, res) = server.admin("GET", &one, None).await;
    assert_eq!(sent(&res), ["nick", "secret", "email"], "{res}");

    let (status, res) = server
        .guest(
            "POST",
            &records("modelled"),
            Some(person("one@example.com", "s3cret")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(sent(&res), Vec::<&str>::new(), "{res}");

    server.stop().await;
}

const BATCHED: &str = r#"
onRecordCreate((e) => { e.record.hide("nick"); e.next(); }, "modelled");
const copied = (e) => {
  e.record.set("secret", e.record.getString("nick"));
  e.next();
  if (e.record.getString("secret") !== e.record.getString("nick") || e.record.getString("nick") === "bad") {
    throw new ForbiddenError("refused: " + e.record.getString("secret"));
  }
};
onRecordCreateRequest(copied, "checked");
onRecordUpdateRequest(copied, "checked");
onRecordCreateRequest((e) => {
  if (e.realIP() !== "203.0.113.7") throw new ForbiddenError("no address: " + e.realIP());
  e.next();
}, "addressed");
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_do_the_same_inside_a_batch() {
    let Some(server) = Server::start(BATCHED).await else {
        return;
    };
    let fields = json!([
        { "name": "nick", "type": "text" },
        { "name": "secret", "type": "text", "hidden": true },
    ]);
    for name in ["modelled", "checked", "addressed"] {
        server.collection(name, fields.clone()).await;
    }
    let (status, res) = server
        .admin(
            "PATCH",
            "/api/settings",
            Some(json!({
                "batch": { "enabled": true, "maxRequests": 10 },
                "rateLimits": { "enabled": false },
                "trustedProxy": { "headers": ["X-Test-IP"] },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let batch = |method: &str, url: String, body: Value| json!({ "requests": [{ "method": method, "url": url, "body": body }] });
    let send = async |body: Value| {
        let headers = [("x-test-ip", "203.0.113.7")];
        request(&server.app, "POST", "/api/batch", &headers, Some(body)).await
    };

    // what a model hook hides
    for method in ["POST", "PUT"] {
        let body = batch(method, records("modelled"), json!({ "nick": "nick" }));
        let (status, res) = send(body).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res[0]["status"], 200, "{res}");
        assert!(res[0]["body"].get("nick").is_none(), "{method}: {res}");
    }
    let (status, res) = server
        .guest("PUT", &records("modelled"), Some(json!({ "nick": "nick" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res.get("nick").is_none(), "{res}");

    // a request hook reads what the batch wrote
    let body = batch("POST", records("checked"), json!({ "nick": "one" }));
    let (status, res) = send(body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let one = format!(
        "{}/{}",
        records("checked"),
        res[0]["body"]["id"].as_str().unwrap()
    );
    let (status, res) = send(batch("PATCH", one.clone(), json!({ "nick": "two" }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = send(batch("PATCH", one, json!({ "nick": "bad" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(server.stored("checked", "nick").await, ["two"]);

    // and knows the caller's address
    let body = batch("POST", records("addressed"), json!({ "nick": "here" }));
    let (status, res) = send(body).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    server.stop().await;
}

const WRITTEN: &str = r#"
onRecordUpdateRequest((e) => e.json(418, {
  docs: e.record.get("docs"), created: e.record.get("created"), id: e.record.id,
}), "papers");
onRecordCreateRequest((e) => { e.record.set("title", "set by hook"); e.next(); }, "deep");
onRecordsListRequest((e) => { e.records.forEach((r) => r.hide("title")); e.next(); }, "deep");
onRecordViewRequest((e) => { e.record.unhide("secret"); e.next(); }, "both");
onRecordEnrich((e) => { e.record.hide("secret"); e.next(); }, "both");
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_see_files_and_dates_as_they_will_be_written() {
    let Some(server) = Server::start(WRITTEN).await else {
        return;
    };
    server
        .collection(
            "papers",
            json!([
                { "name": "docs", "type": "file", "maxSelect": 5, "maxSize": 100 },
                { "name": "created", "type": "autodate", "onCreate": true },
            ]),
        )
        .await;
    let (status, res) = server
        .admin("POST", &records("papers"), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let created = res["created"].clone();
    let one = format!("{}/{}", records("papers"), res["id"].as_str().unwrap());
    let client = server.tdb.pool().get().await.unwrap();
    client
        .execute(
            r#"UPDATE slonbase."papers" SET "docs" = '["a.txt","b.txt"]'"#,
            &[],
        )
        .await
        .unwrap();
    drop(client);

    for (body, docs) in [
        (json!({ "docs-": "a.txt" }), json!(["b.txt"])),
        (json!({ "docs-": ["a.txt", "b.txt"] }), json!([])),
        (
            json!({ "docs": ["b.txt", "made-up.txt"] }),
            json!(["b.txt"]),
        ),
        (json!({ "docs+": "made-up.txt" }), json!(["a.txt", "b.txt"])),
        (
            json!({ "created": "2030-01-01 00:00:00.000Z", "id": "anotherrecord01" }),
            json!(["a.txt", "b.txt"]),
        ),
    ] {
        let (status, seen) = server.guest("PATCH", &one, Some(body.clone())).await;
        assert_eq!(status, StatusCode::IM_A_TEAPOT, "{seen}");
        assert_eq!(seen["docs"], docs, "{body}: {seen}");
        assert_eq!(seen["created"], created, "{body}: {seen}");
        assert!(
            one.ends_with(seen["id"].as_str().unwrap()),
            "{body}: {seen}"
        );
    }

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deep_values_keep_what_hooks_do_and_enrich_has_the_last_word() {
    let Some(server) = Server::start(WRITTEN).await else {
        return;
    };
    server
        .collection(
            "deep",
            json!([{ "name": "title", "type": "text" }, { "name": "data", "type": "json" }]),
        )
        .await;
    // (as deep as a request body may be)
    let data = (0..126).fold(json!(1), |inner, _| json!([inner]));
    let (status, res) = server
        .guest("POST", &records("deep"), Some(json!({ "data": data })))
        .await;
    assert_eq!(status, StatusCode::OK, "{res:.200}");
    assert_eq!(server.stored("deep", "title").await, ["set by hook"]);
    let (status, res) = server.guest("GET", &records("deep"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(res["items"][0].get("title").is_none(), "{res:.200}");

    server
        .collection(
            "both",
            json!([{ "name": "secret", "type": "text", "hidden": true }]),
        )
        .await;
    let (status, res) = server
        .admin(
            "POST",
            &records("both"),
            Some(json!({ "secret": "s3cret" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let one = format!("{}/{}", records("both"), res["id"].as_str().unwrap());
    let (status, res) = server.guest("GET", &one, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res.get("secret").is_none(), "{res}");

    server.stop().await;
}

const WATCHED: &str = r#"
onRecordEnrich((e) => {
  if (e.record.getString("secret") === "locked") e.record.hide("nick");
  if (e.record.getString("nick") === "refused" && !e.requestInfo().auth) throw new ForbiddenError("no");
  if (e.record.getString("nick") === "down" && !e.requestInfo().auth) throw new InternalServerError("down");
  e.next();
}, "watched");
"#;

/// The next realtime event of a stream, or `None` after a quiet while.
async fn next_event(stream: &mut Body, buffer: &mut String) -> Option<(String, Value)> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(end) = buffer.find("\n\n") {
            let block: String = buffer.drain(..end + 2).collect();
            let line = |start: &str| {
                block
                    .lines()
                    .find_map(|l| l.strip_prefix(start))
                    .map(str::trim)
            };
            let Some(event) = line("event:") else {
                continue;
            };
            let data = serde_json::from_str(line("data:").unwrap_or_default());
            return Some((event.to_string(), data.unwrap_or_default()));
        }
        let frame = tokio::time::timeout_at(deadline, stream.frame())
            .await
            .ok()??
            .ok()?;
        if let Ok(bytes) = frame.into_data() {
            buffer.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn realtime_events_follow_enrich_hooks() {
    let Some(server) = Server::start(WATCHED).await else {
        return;
    };
    server
        .collection(
            "watched",
            json!([
                { "name": "nick", "type": "text" },
                { "name": "secret", "type": "text", "hidden": true },
            ]),
        )
        .await;
    let mut stream = slonbase::server::router(server.app.clone())
        .oneshot(Request::get("/api/realtime").body(Body::empty()).unwrap())
        .await
        .unwrap()
        .into_body();
    let mut buffer = String::new();
    let (_, connect) = next_event(&mut stream, &mut buffer).await.unwrap();
    let (status, res) = server
        .guest(
            "POST",
            "/api/realtime",
            Some(json!({ "clientId": connect["clientId"], "subscriptions": ["watched/*"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    let url = records("watched");
    let locked = json!({ "nick": "nick", "secret": "locked" });
    let (status, res) = server.admin("POST", &url, Some(locked)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let one = format!("{url}/{}", res["id"].as_str().unwrap());
    let (_, event) = next_event(&mut stream, &mut buffer).await.unwrap();
    assert!(event["record"].get("nick").is_none(), "{event}");

    // a record that is gone is still checked
    let (status, res) = server.admin("DELETE", &one, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, event) = next_event(&mut stream, &mut buffer).await.unwrap();
    assert_eq!(event["action"], "delete", "{event}");
    assert!(event["record"].get("nick").is_none(), "{event}");

    // an event the handlers refuse isn't sent
    for nick in ["refused", "sent"] {
        let (status, res) = server
            .admin("POST", &url, Some(json!({ "nick": nick })))
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let (_, event) = next_event(&mut stream, &mut buffer).await.unwrap();
    assert_eq!(event["record"]["nick"], "sent", "{event}");

    // a failure of the server ends the stream, so that the client knows it missed something
    for nick in ["down", "after"] {
        let (status, res) = server
            .admin("POST", &url, Some(json!({ "nick": nick })))
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let next = next_event(&mut stream, &mut buffer).await;
    assert!(next.is_none(), "{next:?}");

    server.stop().await;
}

/// Events that wait together are prepared at the same time: one that the server fails on
/// still ends the stream before any later one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_event_follows_one_the_server_failed_on() {
    let Some(server) = Server::start(WATCHED).await else {
        return;
    };
    server
        .collection("watched", json!([{ "name": "nick", "type": "text" }]))
        .await;
    let mut stream = slonbase::server::router(server.app.clone())
        .oneshot(Request::get("/api/realtime").body(Body::empty()).unwrap())
        .await
        .unwrap()
        .into_body();
    let mut buffer = String::new();
    let (_, connect) = next_event(&mut stream, &mut buffer).await.unwrap();
    let (status, res) = server
        .guest(
            "POST",
            "/api/realtime",
            Some(json!({ "clientId": connect["clientId"], "subscriptions": ["watched/*"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    let held = server.app.core().unwrap().realtime.hold_delivery().await;
    for nick in ["sent", "down", "after"] {
        let (status, res) = server
            .admin("POST", &records("watched"), Some(json!({ "nick": nick })))
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    drop(held);
    // (the stream may end before `sent` too, when `down` fails before `sent` is added)
    if let Some((_, event)) = next_event(&mut stream, &mut buffer).await {
        assert_eq!(event["record"]["nick"], "sent", "{event}");
        let next = next_event(&mut stream, &mut buffer).await;
        assert!(next.is_none(), "{next:?}");
    }

    server.stop().await;
}

/// A message that doesn't fit what waits for a client ends its stream, like an event does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_misses_a_message_is_disconnected() {
    let Some(server) = Server::start(WATCHED).await else {
        return;
    };
    let mut stream = slonbase::server::router(server.app.clone())
        .oneshot(Request::get("/api/realtime").body(Body::empty()).unwrap())
        .await
        .unwrap()
        .into_body();
    let mut buffer = String::new();
    let (_, connect) = next_event(&mut stream, &mut buffer).await.unwrap();
    let client = connect["clientId"].as_str().unwrap();
    let (status, res) = server
        .guest(
            "POST",
            "/api/realtime",
            Some(json!({ "clientId": client, "subscriptions": ["note"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    // nothing reads the stream: at some point one more doesn't fit
    let core = server.app.core().unwrap();
    let send = || slonbase::realtime::send_to_client(&core, client, "note", "{}".into());
    assert!((0..100_000).any(|_| !send()));
    let next = next_event(&mut stream, &mut buffer).await;
    assert!(next.is_none(), "{next:?}");

    server.stop().await;
}

const LEFT: &str = r#"
onRecordCreateRequest((e) => {
  e.record.hide("nick");
  e.next();
  // after the write: by now the client may be gone
  const seen = new Record($app.findCollectionByNameOrId("seen"));
  seen.set("ip", e.realIP());
  seen.set("secret", e.record.getString("secret"));
  $app.save(seen);
}, "posts");
onRecordCreate((e) => { e.record.set("secret", "kept"); e.next(); }, "posts");
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hooks_of_a_write_keep_the_request_when_its_client_leaves() {
    let Some(server) = Server::start(LEFT).await else {
        return;
    };
    let fields = json!([
        { "name": "nick", "type": "text" },
        { "name": "secret", "type": "text", "hidden": true },
    ]);
    server.collection("posts", fields).await;
    server
        .collection(
            "seen",
            json!([{ "name": "ip", "type": "text" }, { "name": "secret", "type": "text" }]),
        )
        .await;
    let (status, res) = server
        .admin(
            "PATCH",
            "/api/settings",
            Some(json!({ "trustedProxy": { "headers": ["X-Test-IP"] } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let headers = [
        ("x-test-ip", "203.0.113.7"),
        ("authorization", server.token.as_str()),
    ];
    let body = json!({ "nick": "nick" });

    // a client that stays isn't sent what the hook hid
    let guest = &headers[..1];
    let posts = records("posts");
    let (status, res) = request(&server.app, "POST", &posts, guest, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res.get("nick").is_none(), "{res}");

    // one that leaves while its write waits
    let mut client = server.tdb.pool().get().await.unwrap();
    let lock = client.transaction().await.unwrap();
    lock.batch_execute("LOCK TABLE slonbase.posts IN EXCLUSIVE MODE")
        .await
        .unwrap();
    let sent = tokio::time::timeout(
        Duration::from_millis(700),
        request(&server.app, "POST", &posts, guest, Some(body)),
    )
    .await;
    assert!(sent.is_err(), "the request should be waiting for the lock");
    lock.commit().await.unwrap();

    for _ in 0..600 {
        if server.stored("seen", "id").await.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        server.stored("seen", "ip").await,
        ["203.0.113.7", "203.0.113.7"]
    );
    assert_eq!(server.stored("seen", "secret").await, ["kept", "kept"]);

    drop(client);
    server.stop().await;
}
