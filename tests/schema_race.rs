//! Collection changes from instances that share one database: a change is applied on what is
//! stored once the schema lock is held, not on what its instance read before waiting for it.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::collections::store::{self, Change, WriteError};

async fn as_admin(
    app: &std::sync::Arc<slonbase::app::App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

async fn docs(app: &std::sync::Arc<slonbase::app::App>, token: &str) -> String {
    let (status, body) = as_admin(
        app,
        token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "docs", "type": "base", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// An update or a delete that was checked against a collection which another instance changed
/// meanwhile is refused, and what is stored (the metadata and the table) is the other change.
#[tokio::test]
async fn a_change_built_on_a_stale_collection_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let id = docs(&app, &token).await;
    let pool = tdb.pool();
    // what a second instance read before waiting for the lock
    let stale = store::load_from_pool_with(&pool, None).await.unwrap();
    let old = stale.by_id(&id).unwrap().as_ref().clone();

    // the first change is made meanwhile
    let (status, body) = as_admin(
        &app,
        &token,
        "PATCH",
        &format!("/api/collections/{id}"),
        Some(json!({ "name": "notes" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut new = old.clone();
    new.name = "papers".into();
    let refused = store::apply_with(
        &pool,
        Change::Update {
            old: &old,
            new: &new,
        },
        None,
    )
    .await;
    match refused {
        Err(WriteError::Changed(message)) => {
            assert!(message.contains("changed by another request"), "{message}")
        }
        Err(WriteError::Conflict(e)) => panic!("expected a stale change: {e}"),
        Err(WriteError::Other(e)) => panic!("expected a stale change: {e:#}"),
        Ok(_) => panic!("the stale update was applied"),
    }
    let refused = store::apply_with(&pool, Change::Delete(&old), None).await;
    assert!(matches!(refused, Err(WriteError::Changed(_))));

    // metadata and table agree: the first change stands
    let stored = store::load_from_pool_with(&pool, None).await.unwrap();
    assert_eq!(stored.by_id(&id).unwrap().name, "notes");
    let client = pool.get().await.unwrap();
    let rows = client
        .query(
            "SELECT to_regclass('slonbase.notes') IS NOT NULL, to_regclass('slonbase.papers') IS NULL",
            &[],
        )
        .await
        .unwrap();
    assert!(rows[0].get::<_, bool>(0) && rows[0].get::<_, bool>(1));
    let (status, body) =
        as_admin(&app, &token, "GET", "/api/collections/notes/records", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Two instances creating the same collection at once: one wins and the other is told the name
/// is taken, not that something failed.
#[tokio::test]
async fn a_concurrent_create_of_the_same_name_is_refused_cleanly() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, token, _dir1) = ready_app(&tdb).await;
    let (dir, config) = temp_config();
    let second = new_app(&config, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();
    let _keep = dir;
    let body =
        json!({ "name": "docs", "type": "base", "fields": [{ "name": "title", "type": "text" }] });
    let (a, b) = tokio::join!(
        as_admin(
            &first,
            &token,
            "POST",
            "/api/collections",
            Some(body.clone())
        ),
        as_admin(
            &second,
            &token,
            "POST",
            "/api/collections",
            Some(body.clone())
        ),
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::BAD_REQUEST],
        "{a:?} {b:?}"
    );
}

/// An import that changes a table and a view that reads it applies in more than one pass of one
/// transaction: the first rebuilds the view (and so rewrites its stamp), the second applies the
/// view of the import. The import must not be refused for a change it made itself.
#[tokio::test]
async fn an_import_is_not_refused_for_what_it_changed_itself() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    let (status, body) = as_admin(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [
            { "name": "items", "type": "base", "fields": [{ "name": "title", "type": "text" }] },
            { "name": "items_view", "type": "view", "viewQuery": "SELECT id, title FROM items" },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    // the options of the column the view reads change, which the view takes on when it is rebuilt
    let (_, mut items) = as_admin(&app, &token, "GET", "/api/collections/items", None).await;
    for field in items["fields"].as_array_mut().unwrap() {
        if field["name"] == "title" {
            field["max"] = json!(50);
        }
    }
    let (status, body) = as_admin(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [
            items,
            { "name": "items_view", "type": "view", "viewQuery": "SELECT id, title FROM items", "listRule": "" },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// Hooks on the instance that changes a collection slowly, so that another instance changes it
/// meanwhile: what the slow change was checked against is out of date when it is applied.
#[cfg(feature = "js")]
mod through_the_api {
    use super::*;
    use slonbase::config::HooksConfig;

    const HOOKS: &str = r#"
onCollectionUpdate((e) => { if (e.collection.name.startsWith("slow") || e.collection.name === "taken") sleep(1500); e.next(); });
onCollectionDelete((e) => { if (e.collection.name.startsWith("slow")) sleep(1500); e.next(); });
"#;

    /// The instance with the hooks, and one without, on one database.
    async fn instances(
        tdb: &TestDb,
    ) -> (
        std::sync::Arc<slonbase::app::App>,
        std::sync::Arc<slonbase::app::App>,
        String,
        Vec<tempfile::TempDir>,
    ) {
        let hooks_dir = tempfile::tempdir().unwrap();
        std::fs::write(hooks_dir.path().join("main.pb.js"), HOOKS).unwrap();
        let mut ext = slonbase::Extensions::default();
        slonbase::js::load(
            &HooksConfig {
                dir: hooks_dir.path().to_path_buf(),
                pool_size: 2,
                watch: false,
                ..Default::default()
            },
            &mut ext,
        )
        .await
        .unwrap();
        let (slow, token, dir) =
            ready_app_configured(tdb, ext, |o| o.sql_console = Some(true)).await;
        let (dir2, config) = temp_config();
        let fast = new_app_configured(&config, Some(tdb.url.clone()), Default::default(), |o| {
            o.sql_console = Some(true)
        });
        fast.bootstrap().await.unwrap();
        (slow, fast, token, vec![hooks_dir, dir, dir2])
    }

    async fn create(app: &std::sync::Arc<slonbase::app::App>, token: &str, name: &str) -> String {
        let (status, body) = as_admin(
            app,
            token,
            "POST",
            "/api/collections",
            Some(json!({ "name": name, "type": "base", "fields": [{ "name": "title", "type": "text" }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["id"].as_str().unwrap().to_string()
    }

    async fn names(app: &std::sync::Arc<slonbase::app::App>, token: &str) -> Vec<String> {
        let (_, body) = as_admin(app, token, "GET", "/api/collections?perPage=100", None).await;
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn a_stale_update_answers_409_and_leaves_the_other_change() {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let (slow, fast, token, _dirs) = instances(&tdb).await;
        let id = create(&slow, &token, "slow").await;
        let uri = format!("/api/collections/{id}");
        let (late, (status, body)) = tokio::join!(
            as_admin(
                &slow,
                &token,
                "PATCH",
                &uri,
                Some(json!({ "name": "slow_late" }))
            ),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                as_admin(
                    &fast,
                    &token,
                    "PATCH",
                    &uri,
                    Some(json!({ "name": "slow_first" })),
                )
                .await
            }
        );
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(late.0, StatusCode::CONFLICT, "{:?}", late.1);
        let message = late.1["message"].as_str().unwrap();
        assert!(message.contains("try again"), "{message}");
        // the other change stands, in the metadata and in the table
        let names = names(&fast, &token).await;
        assert!(names.contains(&"slow_first".to_string()), "{names:?}");
        assert!(!names.contains(&"slow_late".to_string()), "{names:?}");
        let (status, body) = as_admin(
            &fast,
            &token,
            "GET",
            "/api/collections/slow_first/records",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn a_stale_delete_answers_409_and_keeps_the_collection() {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let (slow, fast, token, _dirs) = instances(&tdb).await;
        let id = create(&slow, &token, "slow").await;
        let uri = format!("/api/collections/{id}");
        let (late, (status, body)) =
            tokio::join!(as_admin(&slow, &token, "DELETE", &uri, None), async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                as_admin(
                    &fast,
                    &token,
                    "PATCH",
                    &uri,
                    Some(json!({ "name": "slow_first" })),
                )
                .await
            });
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(late.0, StatusCode::CONFLICT, "{:?}", late.1);
        assert!(
            names(&fast, &token)
                .await
                .contains(&"slow_first".to_string())
        );
    }

    /// A rename onto a name another instance has just taken is refused as a conflict.
    #[tokio::test]
    async fn a_rename_onto_a_name_just_created_is_refused() {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let (slow, fast, token, _dirs) = instances(&tdb).await;
        let id = create(&slow, &token, "slow").await;
        let uri = format!("/api/collections/{id}");
        let (late, _) = tokio::join!(
            as_admin(
                &slow,
                &token,
                "PATCH",
                &uri,
                Some(json!({ "name": "taken" }))
            ),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                create(&fast, &token, "taken").await
            }
        );
        assert!(late.0.is_client_error(), "{:?}", late.1);
        let names = names(&fast, &token).await;
        assert!(names.contains(&"slow".to_string()) && names.contains(&"taken".to_string()));
        let (status, _) =
            as_admin(&fast, &token, "GET", "/api/collections/slow/records", None).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// A view the import leaves out, which can't be made again before the import's own views, is
    /// made again from what is stored, not from what the request read: a rename by another
    /// instance in between stays.
    #[tokio::test]
    async fn a_view_the_import_leaves_out_keeps_a_change_made_meanwhile() {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let (slow, fast, token, _dirs) = instances(&tdb).await;
        create(&slow, &token, "slow_table").await;
        for (name, query) in [
            ("w", "SELECT id, title FROM slow_table"),
            ("v", "SELECT id, title FROM w"),
        ] {
            let (status, body) = as_admin(
                &slow,
                &token,
                "POST",
                "/api/collections",
                Some(json!({ "name": name, "type": "view", "viewQuery": query })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (_, mut table) =
            as_admin(&slow, &token, "GET", "/api/collections/slow_table", None).await;
        for field in table["fields"].as_array_mut().unwrap() {
            if field["name"] == "title" {
                field["name"] = json!("name");
            }
        }
        let v = names_ids(&slow, &token, "v").await;
        let import = json!({ "collections": [
            table,
            { "name": "w", "type": "view", "viewQuery": "SELECT id, name AS title FROM slow_table" },
        ] });
        let (late, renamed) = tokio::join!(
            as_admin(
                &slow,
                &token,
                "PUT",
                "/api/collections/import",
                Some(import)
            ),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                as_admin(
                    &fast,
                    &token,
                    "PATCH",
                    &format!("/api/collections/{v}"),
                    Some(json!({ "name": "v_renamed" })),
                )
                .await
            }
        );
        assert_eq!(renamed.0, StatusCode::OK, "{:?}", renamed.1);
        assert_eq!(late.0, StatusCode::NO_CONTENT, "{:?}", late.1);
        let names = names(&fast, &token).await;
        assert!(names.contains(&"v_renamed".to_string()), "{names:?}");
        assert!(!names.contains(&"v".to_string()), "{names:?}");
        let (status, body) = as_admin(
            &fast,
            &token,
            "GET",
            "/api/collections/v_renamed/records",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn names_ids(
        app: &std::sync::Arc<slonbase::app::App>,
        token: &str,
        name: &str,
    ) -> String {
        let (_, body) =
            as_admin(app, token, "GET", &format!("/api/collections/{name}"), None).await;
        body["id"].as_str().unwrap().to_string()
    }

    /// The relation checks are made again under the schema lock: a collection deleted on one
    /// instance while another adds a relation to it leaves no relation to nothing.
    #[tokio::test]
    async fn a_relation_and_the_delete_of_its_target_cannot_both_go_through() {
        for delete_is_late in [true, false] {
            let Some(tdb) = TestDb::create().await else {
                return;
            };
            let (slow, fast, token, _dirs) = instances(&tdb).await;
            // (the slow instance's request is checked first and applied last)
            let target = create(
                &slow,
                &token,
                if delete_is_late { "slow_t" } else { "target" },
            )
            .await;
            let source = create(
                &slow,
                &token,
                if delete_is_late { "source" } else { "slow_s" },
            )
            .await;
            let target_uri = format!("/api/collections/{target}");
            let source_uri = format!("/api/collections/{source}");
            // (the second instance hears of the new collections a moment later)
            for uri in [&target_uri, &source_uri] {
                for _ in 0..100 {
                    let (status, _) = as_admin(&fast, &token, "GET", uri, None).await;
                    if status.is_success() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            let (status, mut relation) = as_admin(&fast, &token, "GET", &source_uri, None).await;
            assert!(status.is_success(), "{relation}");
            relation["fields"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": "to", "type": "relation", "collectionId": target }));
            let relation = json!({ "fields": relation["fields"] });
            let (late_app, late) = match delete_is_late {
                true => (&slow, ("DELETE", &target_uri, None)),
                false => (&slow, ("PATCH", &source_uri, Some(relation.clone()))),
            };
            let early = match delete_is_late {
                true => ("PATCH", &source_uri, Some(relation.clone())),
                false => ("DELETE", &target_uri, None),
            };
            let (late, (status, body)) =
                tokio::join!(as_admin(late_app, &token, late.0, late.1, late.2), async {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    as_admin(&fast, &token, early.0, early.1, early.2).await
                });
            assert!(status.is_success(), "{body}");
            assert_eq!(late.0, StatusCode::CONFLICT, "{:?}", late.1);
            // the target is kept exactly when its delete was the refused one
            let (status, body) = as_admin(&fast, &token, "GET", &target_uri, None).await;
            assert_eq!(status.is_success(), delete_is_late, "{body}");
            tdb.drop_db().await;
        }
    }
}
