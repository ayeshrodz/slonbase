//! What a hook that guards a write can rely on: `original()` in every kind of hook, redaction
//! when a hook fails after the write, mail that can't be sent as written, and the values of
//! one request of a batch. See `setup_flow.rs` for how to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::config::HooksConfig;
use slonbase::mail::MemoryMailer;

async fn app_with(hooks: &str, tdb: &TestDb) -> (Arc<App>, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("main.pb.js"), hooks).unwrap();
    let mut ext = slonbase::Extensions::default();
    let config = HooksConfig {
        dir: dir.path().to_path_buf(),
        pool_size: 2,
        watch: false,
        ..Default::default()
    };
    slonbase::js::load(&config, &mut ext).await.unwrap();
    let (app, token, _dir) = ready_app_with(tdb, ext).await;
    (app, format!("Bearer {token}"), dir)
}

async fn collection(app: &Arc<App>, admin: &str, body: Value) {
    let mut definition = json!({
        "listRule": "", "viewRule": "", "createRule": "", "updateRule": "", "deleteRule": "",
    });
    for (key, value) in body.as_object().unwrap() {
        definition[key] = value.clone();
    }
    let auth = [("authorization", admin)];
    let (status, res) = request(app, "POST", "/api/collections", &auth, Some(definition)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// Waits until the rows the background hooks write to `public.seen` have stopped coming: there
/// are some, and no more for a second and a half. (Ten seconds are enough to see that there are
/// none.)
async fn settled(client: &tokio_postgres::Client) {
    let started = std::time::Instant::now();
    let (mut count, mut since) = (0i64, started);
    while started.elapsed() < Duration::from_secs(60) {
        let now: i64 = client
            .query_one("SELECT count(*) FROM public.seen", &[])
            .await
            .unwrap()
            .get(0);
        if now != count {
            (count, since) = (now, std::time::Instant::now());
        } else if since.elapsed() >= Duration::from_millis(1500)
            && (count > 0 || started.elapsed() >= Duration::from_secs(10))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The hooks that see `original()`, each the only one of its collection (named after it).
const ALONE: [(&str, &str); 15] = [
    ("create_request", "onRecordCreateRequest"),
    ("update_request", "onRecordUpdateRequest"),
    ("delete_request", "onRecordDeleteRequest"),
    ("create_model", "onRecordCreate"),
    ("update_model", "onRecordUpdate"),
    ("delete_model", "onRecordDelete"),
    ("validate", "onRecordValidate"),
    ("create_execute", "onRecordCreateExecute"),
    ("update_execute", "onRecordUpdateExecute"),
    ("delete_execute", "onRecordDeleteExecute"),
    ("create_success", "onRecordAfterCreateSuccess"),
    ("update_success", "onRecordAfterUpdateSuccess"),
    ("delete_success", "onRecordAfterDeleteSuccess"),
    ("create_error", "onRecordAfterCreateError"),
    ("update_error", "onRecordAfterUpdateError"),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn original_holds_the_stored_values_in_every_hook() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut hooks = r#"
const seen = (e, when) => {
  let original;
  try {
    original = JSON.stringify(e.record.original().getString("title"));
  } catch (err) {
    original = err.message;
  }
  $app.db().newQuery("INSERT INTO public.seen (hook, what) VALUES ({:h}, {:w})")
    .bind({ h: e.collection.name, w: when + " " + original }).execute();
};
const both = (e) => {
  seen(e, "before");
  e.next();
  if (!(e.error instanceof ApiError)) seen(e, "after");
};
routerAdd("POST", "/api/js/save/{id}", (e) => {
  const record = $app.findRecordById("validate", e.request.pathValue("id"));
  record.set("title", "four");
  $app.save(record);
  e.noContent(204);
});
"#
    .to_string();
    for (name, hook) in ALONE {
        hooks.push_str(&format!("{hook}((e) => both(e), \"{name}\");\n"));
    }
    let (app, admin, _hooks) = app_with(&hooks, &tdb).await;
    let auth = [("authorization", admin.as_str())];
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("CREATE TABLE public.seen (n serial, hook text, what text)")
        .await
        .unwrap();
    // (the after-success and after-error hooks run in the background)
    let seen = async || -> BTreeMap<String, Vec<String>> {
        settled(&client).await;
        let rows = client
            .query("SELECT hook, what FROM public.seen ORDER BY n", &[])
            .await
            .unwrap();
        client
            .batch_execute("DELETE FROM public.seen")
            .await
            .unwrap();
        let mut seen = BTreeMap::<String, Vec<String>>::new();
        for row in rows {
            seen.entry(row.get(0)).or_default().push(row.get(1));
        }
        seen
    };
    let fields = json!([{ "name": "title", "type": "text", "max": 5 }]);
    for (name, _) in ALONE {
        collection(&app, &admin, json!({ "name": name, "fields": fields })).await;
    }
    let url = |name: &str| format!("/api/collections/{name}/records");
    for (name, _) in ALONE {
        let (status, res) = request(
            &app,
            "POST",
            &url(name),
            &[],
            Some(json!({ "title": "one" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {res}");
        let record = format!("{}/{}", url(name), res["id"].as_str().unwrap());
        if name.ends_with("_error") {
            let long = Some(json!({ "title": "too long" }));
            let (status, _) = request(&app, "POST", &url(name), &[], long.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let (status, _) = request(&app, "PATCH", &record, &[], long).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            continue;
        }
        let body = Some(json!({ "title": "two" }));
        let (status, res) = request(&app, "PATCH", &record, &[], body).await;
        assert_eq!(status, StatusCode::OK, "{name}: {res}");
        let (status, res) = request(&app, "DELETE", &record, &[], None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{name}: {res}");
    }

    let both = |original: &str| {
        vec![
            format!("before \"{original}\""),
            format!("after \"{original}\""),
        ]
    };
    let of = |parts: [&str; 2]| parts.into_iter().flat_map(both).collect::<Vec<_>>();
    let expected: BTreeMap<String, Vec<String>> = [
        ("create_request", both("")),
        ("update_request", both("one")),
        ("delete_request", both("two")),
        ("create_model", both("")),
        ("update_model", both("one")),
        ("delete_model", both("two")),
        // (on create and on update)
        ("validate", of(["", "one"])),
        ("create_execute", both("")),
        ("update_execute", both("one")),
        ("delete_execute", both("two")),
        ("create_success", both("")),
        ("update_success", both("one")),
        ("delete_success", both("two")),
        ("create_error", both("")[..1].to_vec()),
        ("update_error", both("one")[..1].to_vec()),
    ]
    .into_iter()
    .map(|(name, seen)| (name.to_string(), seen))
    .collect();
    assert_eq!(seen().await, expected);

    // also in a batch, and for a save of a hook or a route
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &auth,
        Some(json!({ "batch": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, res) = request(
        &app,
        "POST",
        &url("validate"),
        &[],
        Some(json!({ "title": "one" })),
    )
    .await;
    let id = res["id"].as_str().unwrap().to_string();
    seen().await;
    let batch = json!({ "requests": [
        { "method": "PATCH", "url": format!("{}/{id}", url("validate")), "body": { "title": "three" } },
    ] });
    let (status, res) = request(&app, "POST", "/api/batch", &[], Some(batch)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(seen().await["validate"], both("one"));
    let (status, res) = request(&app, "POST", &format!("/api/js/save/{id}"), &[], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(seen().await["validate"], both("three"));

    drop(client);
    drop(app);
    tdb.drop_db().await;
}

const GUARDS: &str = r#"
// a redaction after the write that the failure before it never reaches
const failing = (e) => {
  e.next();
  if (e.record.getString("title") === "fail") throw new Error("the audit is down");
  e.record.hide("note");
};
onRecordCreateRequest(failing, "secrets");
// (an enrich hook that needs a field the stripped record doesn't have)
onRecordEnrich((e) => {
  if (e.record.getString("title") === "") throw new Error("no title");
  e.next();
}, "secrets");
onRecordUpdateRequest(failing, "secrets");

routerUse((e) => {
  e.set("who", "middleware");
  e.next();
});
onRecordCreateRequest((e) => {
  const first = !e.get("checked");
  e.set("checked", true);
  e.record.set("note", (first ? "checked " : "not checked ") + e.get("who"));
  e.next();
}, "notes");

routerAdd("POST", "/api/js/mail", (e) => {
  $app.newMailClient().send(Object.assign({ to: [{ address: "a@example.com" }] }, e.requestInfo().body));
  e.noContent(204);
});
onMailerSend((e) => {
  const change = e.message.subject;
  if (change === "text") e.message.text = "more";
  if (change === "strings") e.message.to = ["c@example.com"];
  if (change === "object") e.message.to = { address: "d@example.com" };
  if (change === "nobody") e.message.to = [];
  if (change === "only text") {
    e.message.html = "";
    e.message.text = "x\ny";
  }
  e.next();
});

routerAdd("POST", "/api/js/bind", (e) => {
  const shape = new DynamicModel({ name: "a", age: 2, ok: true, tags: ["t"] });
  e.bindBody(shape);
  e.json(200, shape);
});
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guards_of_hooks_are_kept() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _hooks) = app_with(GUARDS, &tdb).await;
    let auth = [("authorization", admin.as_str())];
    let mailer = Arc::new(MemoryMailer::default());
    app.core().unwrap().set_mailer(mailer.clone());
    let fields = json!([{ "name": "title", "type": "text" }, { "name": "note", "type": "text" }]);
    for name in ["secrets", "notes"] {
        collection(&app, &admin, json!({ "name": name, "fields": fields })).await;
    }

    // nothing but the id of a record a hook failed on after writing it
    let secrets = "/api/collections/secrets/records";
    let only_the_id = |res: &Value| {
        let mut keys: Vec<&String> = res.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["collectionId", "collectionName", "id"], "{res}");
    };
    let body = json!({ "title": "fail", "note": "private" });
    let (status, res) = request(&app, "POST", secrets, &[], Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    only_the_id(&res);
    let url = format!("{secrets}/{}", res["id"].as_str().unwrap());
    let (status, res) = request(&app, "PATCH", &url, &[], Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    only_the_id(&res);
    let body = json!({ "title": "fine", "note": "private" });
    let (_, res) = request(&app, "POST", secrets, &[], Some(body)).await;
    assert_eq!(res["title"], "fine");
    assert_eq!(res.get("note"), None, "{res}");

    // each request of a batch has its own values, from those of the middleware
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &auth,
        Some(json!({ "batch": { "enabled": true } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let item = json!({ "method": "POST", "url": "/api/collections/notes/records", "body": {} });
    let batch = json!({ "requests": [item, item] });
    let (status, res) = request(&app, "POST", "/api/batch", &[], Some(batch)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let notes: Vec<&Value> = res
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["body"]["note"])
        .collect();
    assert_eq!(notes, ["checked middleware", "checked middleware"]);

    // mail: sent as written, or not at all
    let send = async |body: Value| -> (StatusCode, Vec<(String, String)>) {
        let (status, _) = request(&app, "POST", "/api/js/mail", &[], Some(body)).await;
        let sent = std::mem::take(&mut *mailer.sent.lock().unwrap());
        (status, sent.into_iter().map(|m| (m.to, m.html)).collect())
    };
    let to = |address: &str, html: &str| {
        (
            StatusCode::NO_CONTENT,
            vec![(address.to_string(), html.to_string())],
        )
    };
    let lines = "<div style=\"white-space: pre-wrap\">1 &lt; 2\nx</div>";
    assert_eq!(
        send(json!({ "text": "1 < 2\nx" })).await,
        to("a@example.com", lines)
    );
    assert_eq!(
        send(json!({ "html": "h", "text": "t" })).await,
        (StatusCode::BAD_REQUEST, vec![])
    );
    assert_eq!(
        send(json!({ "subject": "strings", "html": "h" })).await,
        to("c@example.com", "h")
    );
    assert_eq!(
        send(json!({ "subject": "object", "html": "h" })).await,
        to("d@example.com", "h")
    );
    assert_eq!(
        send(json!({ "subject": "only text", "html": "h" })).await,
        to(
            "a@example.com",
            "<div style=\"white-space: pre-wrap\">x\ny</div>"
        )
    );
    for subject in ["text", "nobody"] {
        let (status, sent) = send(json!({ "subject": subject, "html": "h" })).await;
        assert!(
            !status.is_success() && sent.is_empty(),
            "{subject}: {status} {sent:?}"
        );
    }

    // a null leaves a field of a DynamicModel as it is
    let nulls = json!({ "name": null, "age": null, "ok": null, "tags": null });
    let (status, res) = request(&app, "POST", "/api/js/bind", &[], Some(nulls)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        res,
        json!({ "name": "a", "age": 2, "ok": true, "tags": ["t"] })
    );

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn original_of_a_record_a_cascade_updated() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks = r#"
onRecordAfterUpdateSuccess((e) => {
  const stored = e.record.original();
  const what = [stored.getString("title"), stored.get("author"), JSON.stringify(stored.get("readers")),
    "now", e.record.get("author"), JSON.stringify(e.record.get("readers"))].join(" ");
  $app.db().newQuery("INSERT INTO public.seen (what) VALUES ({:w})").bind({ w: what }).execute();
  e.next();
}, "posts");
"#;
    let (app, admin, _hooks) = app_with(hooks, &tdb).await;
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("CREATE TABLE public.seen (what text)")
        .await
        .unwrap();
    collection(&app, &admin, json!({ "name": "authors", "fields": [] })).await;
    let authors = "/api/collections/authors/records";
    let (_, author) = request(&app, "POST", authors, &[], Some(json!({}))).await;
    let (_, other) = request(&app, "POST", authors, &[], Some(json!({}))).await;
    let (author, other) = (
        author["id"].as_str().unwrap(),
        other["id"].as_str().unwrap(),
    );
    let auth = [("authorization", admin.as_str())];
    let (_, res) = request(&app, "GET", "/api/collections/authors", &auth, None).await;
    let relation = |name: &str, many: u32| json!({ "name": name, "type": "relation", "collectionId": res["id"], "maxSelect": many });
    let fields =
        json!([{ "name": "title", "type": "text" }, relation("author", 1), relation("readers", 5)]);
    collection(&app, &admin, json!({ "name": "posts", "fields": fields })).await;
    let post = json!({ "title": "one", "author": author, "readers": [author, other] });
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/posts/records",
        &[],
        Some(post),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let url = format!("{authors}/{author}");
    let (status, res) = request(&app, "DELETE", &url, &[], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    // (the hooks run in the background)
    settled(&client).await;
    let rows = client
        .query("SELECT what FROM public.seen", &[])
        .await
        .unwrap();
    let mut seen: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    seen.sort();
    // one change for each relation field, each with what was stored before it
    let both = json!([author, other]).to_string();
    let left = json!([other]).to_string();
    let mut expected = vec![
        format!("one {author} {both} now  {both}"),
        format!("one  {both} now  {left}"),
    ];
    let other_order = vec![
        format!("one {author} {left} now  {left}"),
        format!("one {author} {both} now {author} {left}"),
    ];
    expected.sort();
    let mut other_order = other_order;
    other_order.sort();
    assert!(seen == expected || seen == other_order, "{seen:?}");

    drop(client);
    drop(app);
    tdb.drop_db().await;
}

/// An after-error hook makes a delete keep its changes in memory, not in the spool file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn original_of_a_record_a_cascade_updated_holds_no_secrets() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let hooks = r#"
onRecordAfterDeleteError((e) => e.next());
onRecordAfterUpdateSuccess((e) => {
  const stored = e.record.original();
  const what = [stored.getString("email"), "password=" + stored.getString("password"),
    "tokenKey=" + stored.getString("tokenKey")].join(" ");
  $app.db().newQuery("INSERT INTO public.seen (what) VALUES ({:w})").bind({ w: what }).execute();
  e.next();
}, "members");
"#;
    let (app, admin, _hooks) = app_with(hooks, &tdb).await;
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute("CREATE TABLE public.seen (what text)")
        .await
        .unwrap();
    collection(&app, &admin, json!({ "name": "teams", "fields": [] })).await;
    let teams = "/api/collections/teams/records";
    let (_, team) = request(&app, "POST", teams, &[], Some(json!({}))).await;
    let auth = [("authorization", admin.as_str())];
    let (_, res) = request(&app, "GET", "/api/collections/teams", &auth, None).await;
    let fields = json!([
        { "name": "team", "type": "relation", "collectionId": res["id"], "maxSelect": 1 },
    ]);
    let members = json!({ "name": "members", "type": "auth", "fields": fields });
    collection(&app, &admin, members).await;
    let member = json!({
        "email": "one@example.com", "password": "password123", "passwordConfirm": "password123",
        "team": team["id"],
    });
    let uri = "/api/collections/members/records";
    let (status, res) = request(&app, "POST", uri, &auth, Some(member)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let url = format!("{teams}/{}", team["id"].as_str().unwrap());
    let (status, res) = request(&app, "DELETE", &url, &[], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    // (the hooks run in the background)
    settled(&client).await;
    let what: String = client
        .query_one("SELECT what FROM public.seen", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(what, "one@example.com password= tokenKey=");

    drop(client);
    drop(app);
    tdb.drop_db().await;
}

/// A hook of a Rust program deletes on the task of the create it is part of.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn original_of_a_record_deleted_from_a_create_hook() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let guard = r#"
onRecordDelete((e) => {
  if (e.record.original().getBool("locked")) throw new BadRequestError("locked");
  e.next();
}, "things");
"#;
    std::fs::write(dir.path().join("main.pb.js"), guard).unwrap();
    let mut ext = slonbase::Extensions::default();
    let config = HooksConfig {
        dir: dir.path().to_path_buf(),
        pool_size: 2,
        watch: false,
        ..Default::default()
    };
    slonbase::js::load(&config, &mut ext).await.unwrap();
    ext.hooks
        .on_record_create
        .add(&["orders"], |e, next| async move {
            let target = e.record["target"].as_str().unwrap_or_default().to_string();
            e.core.delete_record("things", &target).await?;
            next.run(e).await
        });
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    let admin = format!("Bearer {token}");
    let locked = json!([{ "name": "locked", "type": "bool" }]);
    collection(&app, &admin, json!({ "name": "things", "fields": locked })).await;
    let target = json!([{ "name": "target", "type": "text" }]);
    collection(&app, &admin, json!({ "name": "orders", "fields": target })).await;

    let things = "/api/collections/things/records";
    let (_, thing) = request(&app, "POST", things, &[], Some(json!({ "locked": true }))).await;
    let id = thing["id"].as_str().unwrap();
    let orders = "/api/collections/orders/records";
    let order = Some(json!({ "target": id }));
    let (status, res) = request(&app, "POST", orders, &[], order).await;
    assert_eq!(res["message"], "locked", "{status} {res}");
    let (status, res) = request(&app, "GET", &format!("{things}/{id}"), &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    drop(app);
    tdb.drop_db().await;
}
