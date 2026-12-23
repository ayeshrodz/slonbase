//! What a hook that guards a write can rely on. See `setup_flow.rs` for how to point the tests at a database.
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
        tokio::time::sleep(Duration::from_millis(1500)).await;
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
