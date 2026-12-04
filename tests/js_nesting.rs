//! Handlers waiting on handlers: a chain deeper than the limit fails with an error instead of
//! holding runtimes until the pool deadlocks, and a chain within it works. See `setup_flow.rs`
//! for how to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;

use common::*;
use slonbase::config::HooksConfig;

/// Twenty collections, each one's create hook saving a record in the next.
const HOOKS: &str = r#"
for (let i = 0; i < 20; i++) {
  onRecordCreate((e) => {
    if (i < 19) {
      const next = new Record($app.findCollectionByNameOrId("c" + (i + 1)));
      next.set("n", 1);
      $app.save(next);
    }
    e.next();
  }, "c" + i);
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deep_chains_of_handlers_fail_instead_of_hanging() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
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
    // (every level of a chain holds a database connection while it waits, so there are enough)
    let (app, admin, _dir) =
        ready_app_configured(&tdb, ext, |o| o.max_connections = Some(40)).await;
    let bearer = format!("Bearer {admin}");
    let as_admin = [("authorization", bearer.as_str())];

    for i in 0..20 {
        let (status, body) = request(
            &app,
            "POST",
            "/api/collections",
            &as_admin,
            Some(json!({
                "name": format!("c{i}"),
                "type": "base",
                "fields": [{ "name": "n", "type": "number" }],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let create = |collection: &'static str| {
        let (app, as_admin) = (&app, &as_admin);
        async move {
            request(
                app,
                "POST",
                &format!("/api/collections/{collection}/records"),
                as_admin,
                Some(json!({ "n": 1 })),
            )
            .await
        }
    };

    // a few levels deep works
    let (status, body) = tokio::time::timeout(Duration::from_secs(60), create("c16"))
        .await
        .expect("a short chain finishes");
    assert_eq!(status, StatusCode::OK, "{body}");

    // nineteen levels, more than the limit: an error that says why, not a hang
    let (status, body) = tokio::time::timeout(Duration::from_secs(60), create("c0"))
        .await
        .expect("a chain deeper than the limit fails instead of hanging");
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("nested too deeply"), "{body}");

    drop(app);
    tdb.drop_db().await;
}
