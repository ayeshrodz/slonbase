//! Errors at start that waiting doesn't solve. See `setup_flow.rs` for how to point the tests
//! at a database.

mod common;

use common::*;

#[tokio::test]
async fn a_malformed_listen_url_ends_the_start() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (_dir, config) = temp_config();
    let app = new_app_configured(&config, Some(tdb.url.clone()), Default::default(), |o| {
        o.database_listen_url = Some("db:5432/x".into());
    });
    let err = tokio::time::timeout(std::time::Duration::from_secs(10), app.bootstrap())
        .await
        .expect("the start ends")
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("database.listen_url"),
        "{err:#}"
    );
    tdb.drop_db().await;
}
