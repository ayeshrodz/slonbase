//! What happens at a start: pending migrations, then the `onBootstrap` handlers. See
//! `setup_flow.rs` for how to point the tests at a database.
#![cfg(feature = "js")]

mod common;

use common::*;
use slonbase::config::HooksConfig;

/// An `onBootstrap` handler finds the collections of the migrations of the same start, at
/// the setup of a new installation and at a later start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bootstrap_handlers_run_after_the_migrations() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (hooks, migrations) = (dir.path().join("hooks"), dir.path().join("migrations"));
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::create_dir_all(&migrations).unwrap();
    std::fs::write(
        hooks.join("main.pb.js"),
        r#"
onBootstrap((e) => {
  for (const name of ["first", "second"]) {
    let collection;
    try {
      collection = $app.findCollectionByNameOrId(name);
    } catch (_) {
      continue;
    }
    $app.save(new Record(collection));
  }
  e.next();
});
"#,
    )
    .unwrap();
    let create = |name: &str| {
        format!("migrate((app) => {{ app.save(new Collection({{ name: \"{name}\" }})); }})")
    };
    std::fs::write(migrations.join("1_first.js"), create("first")).unwrap();
    let toml = format!(
        "[migrations]\ndir = {:?}\n",
        migrations.to_string_lossy().to_string()
    );
    let extensions = || async {
        let mut extensions = slonbase::Extensions::default();
        let config = HooksConfig {
            dir: hooks.clone(),
            pool_size: 1,
            watch: false,
            ..Default::default()
        };
        slonbase::js::load(&config, &mut extensions).await.unwrap();
        extensions
    };
    let count = async |table: &str| -> i64 {
        let client = tdb.pool().get().await.unwrap();
        let sql = format!("SELECT count(*) FROM slonbase.{table}");
        client.query_one(&sql, &[]).await.unwrap().get(0)
    };

    let (app, _token, _keep) = ready_app_with_file_and(&tdb, &toml, extensions().await).await;
    assert_eq!(count("first").await, 1);
    drop(app);

    std::fs::write(migrations.join("2_second.js"), create("second")).unwrap();
    let (_keep, path) = temp_config();
    std::fs::write(&path, &toml).unwrap();
    let app = new_app_configured(&path, Some(tdb.url.clone()), extensions().await, |_| {});
    app.bootstrap().await.unwrap();
    assert_eq!(count("first").await, 2);
    assert_eq!(count("second").await, 1);
    drop(app);
    tdb.drop_db().await;
}
