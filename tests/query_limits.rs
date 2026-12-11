//! How long a query may run: slonbase's connections end a statement after
//! `database.statement_timeout` (30 seconds unless set), so a client's heavy filter can't hold a
//! pooled connection for good, while migrations, backups and restores are not bounded.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use common::*;

#[tokio::test]
async fn a_statement_is_bounded_by_default() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _token, _dir) = ready_app(&tdb).await;
    let core = app.core().unwrap();
    let client = core.db().get().await.unwrap();
    let row = client
        .query_one("SHOW statement_timeout", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "30s");
    tdb.drop_db().await;
}
