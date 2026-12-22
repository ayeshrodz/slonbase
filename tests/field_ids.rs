//! Whole-path tests for collection definitions whose fields have no id, or the ids of another
//! installation: the values, files and indexes of the fields stay. See `setup_flow.rs` for how
//! to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

async fn admin(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let bearer = format!("Bearer {token}");
    request(
        app,
        method,
        uri,
        &[("authorization", bearer.as_str())],
        body,
    )
    .await
}

/// A collection "docs" with a record that has a title, an upload and a unique index.
async fn docs(app: &Arc<App>, token: &str) -> Value {
    let (status, c) = admin(
        app,
        token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "docs", "listRule": "", "viewRule": "", "createRule": "",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "attachment", "type": "file", "maxSelect": 1 }
            ],
            "indexes": ["CREATE UNIQUE INDEX idx_title ON docs (title)"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    let (content_type, body) =
        multipart(&[("title", "kept")], &[("attachment", "a.txt", b"hello")]);
    let (status, _, body) = raw_request(
        app,
        "POST",
        "/api/collections/docs/records",
        &[("content-type", &content_type)],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    c
}

/// The fields of `c`, each with `edit` applied, system fields left as they are.
fn edited(c: &Value, edit: impl Fn(&mut serde_json::Map<String, Value>)) -> Value {
    let mut fields = c["fields"].clone();
    for field in fields.as_array_mut().unwrap() {
        if field["name"] != "id" {
            edit(field.as_object_mut().unwrap());
        }
    }
    fields
}

fn without_ids(c: &Value) -> Value {
    edited(c, |f| {
        f.remove("id");
    })
}

fn with_other_ids(c: &Value) -> Value {
    edited(c, |f| {
        let other = format!("other{}", f["name"].as_str().unwrap());
        f.insert("id".into(), other.into());
    })
}

async fn assert_kept(app: &Arc<App>, token: &str, before: &Value) {
    let (_, list) = admin(app, token, "GET", "/api/collections/docs/records", None).await;
    let record = &list["items"][0];
    assert_eq!(record["title"], "kept", "{list}");
    let name = record["attachment"].as_str().unwrap();
    assert!(!name.is_empty(), "{list}");
    let (status, _, file) = raw_request(
        app,
        "GET",
        &format!("/api/files/docs/{}/{name}", record["id"].as_str().unwrap()),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!((status, &file[..]), (StatusCode::OK, &b"hello"[..]));
    let (_, now) = admin(app, token, "GET", "/api/collections/docs", None).await;
    assert_eq!(now["fields"], before["fields"]);
    assert_eq!(now["indexes"], before["indexes"]);
    // the unique index still refuses the title that is there
    let (status, _) = admin(
        app,
        token,
        "POST",
        "/api/collections/docs/records",
        Some(json!({ "title": "kept" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_without_the_field_ids_keeps_the_values() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let c = docs(&app, &token).await;
    for fields in [without_ids(&c), with_other_ids(&c)] {
        let (status, saved) = admin(
            &app,
            &token,
            "PATCH",
            "/api/collections/docs",
            Some(json!({ "fields": fields })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_kept(&app, &token, &c).await;
    }
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_without_the_field_ids_keeps_the_values() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let c = docs(&app, &token).await;
    for fields in [without_ids(&c), with_other_ids(&c)] {
        let mut definition = c.clone();
        definition["fields"] = fields;
        let (status, body) = admin(
            &app,
            &token,
            "PUT",
            "/api/collections/import",
            Some(json!({ "collections": [definition], "deleteMissing": false })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        assert_kept(&app, &token, &c).await;
    }
    tdb.drop_db().await;
}

/// A field of the same name and another type: an import is refused, a save makes a new field
/// in place of the old one.
#[tokio::test(flavor = "multi_thread")]
async fn another_type_is_refused_by_an_import_and_replaces_in_a_save() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let c = docs(&app, &token).await;
    for id in [None, Some("othertitle")] {
        let mut definition = c.clone();
        definition["indexes"] = json!([]);
        definition["fields"] = edited(&c, |f| {
            if f["name"] == "title" {
                f.insert("type".into(), "number".into());
                f.remove("id");
                if let Some(id) = id {
                    f.insert("id".into(), id.into());
                }
            }
        });
        let (status, body) = admin(
            &app,
            &token,
            "PUT",
            "/api/collections/import",
            Some(json!({ "collections": [definition] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.to_string().contains("type of an existing field"),
            "{body}"
        );
        assert_kept(&app, &token, &c).await;
    }
    let fields = edited(&c, |f| {
        if f["name"] == "title" {
            f.insert("type".into(), "number".into());
            f.remove("id");
        }
    });
    let (status, saved) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/docs",
        Some(json!({ "fields": fields, "indexes": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (_, list) = admin(&app, &token, "GET", "/api/collections/docs/records", None).await;
    assert_eq!(list["items"][0]["title"], 0, "{list}");
    tdb.drop_db().await;
}

/// A renamed field keeps its id, so a new field under its old name is a new one.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_field_under_a_renamed_fields_name_is_empty() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let c = docs(&app, &token).await;
    let mut fields = c["fields"].clone();
    for field in fields.as_array_mut().unwrap() {
        if field["name"] == "title" {
            field["name"] = "heading".into();
        }
    }
    fields
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "title", "type": "text" }));
    let (status, saved) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/docs",
        Some(json!({ "fields": fields, "indexes": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (_, list) = admin(&app, &token, "GET", "/api/collections/docs/records", None).await;
    assert_eq!(list["items"][0]["heading"], "kept", "{list}");
    assert_eq!(list["items"][0]["title"], "", "{list}");
    tdb.drop_db().await;
}

/// `fields.add` in a migration replaces the field of the same name with one without an id.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread")]
async fn a_migration_that_adds_a_field_again_keeps_the_values() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, token, _dir) = ready_app(&tdb).await;
    let c = docs(&first, &token).await;

    let migrations = tempfile::tempdir().unwrap();
    std::fs::write(
        migrations.path().join("1_add_again.js"),
        r#"
migrate((app) => {
    const c = app.findCollectionByNameOrId("docs");
    c.fields.add(new TextField({ name: "title" }));
    c.fields.add(new FileField({ name: "attachment", maxSelect: 1 }));
    app.save(c);
});
"#,
    )
    .unwrap();
    let (_second, path) = temp_config();
    let dir = migrations.path().to_path_buf();
    let app = new_app_configured(&path, Some(tdb.url.clone()), Default::default(), move |o| {
        o.migrations_dir = Some(dir);
    });
    app.bootstrap().await.unwrap();
    let (_, now) = admin(&app, &token, "GET", "/api/collections/docs", None).await;
    let ids = |c: &Value| {
        c["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&now), ids(&c), "{now}");
    let (_, list) = admin(&app, &token, "GET", "/api/collections/docs/records", None).await;
    assert_eq!(list["items"][0]["title"], "kept", "{list}");
    assert_ne!(list["items"][0]["attachment"], "", "{list}");
    tdb.drop_db().await;
}
