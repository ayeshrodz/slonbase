//! The realtime triggers of existing collections are checked at start and made again when they
//! differ from what the collections call for.

mod common;

use axum::http::StatusCode;
use common::*;
use deadpool_postgres::Pool;
use serde_json::json;
use slonbase::collections::store::reconcile_realtime_triggers_with;

/// The arguments of the realtime trigger of `table`, if it has one.
async fn arguments(pool: &Pool, table: &str) -> Option<Vec<String>> {
    let client = pool.get().await.unwrap();
    let row = client
        .query_opt(
            "SELECT t.tgargs FROM pg_trigger t WHERE t.tgrelid = $1::text::regclass
             AND t.tgname = '_slonbase_realtime'",
            &[&format!("slonbase.\"{table}\"")],
        )
        .await
        .unwrap()?;
    let bytes: Vec<u8> = row.get(0);
    Some(
        bytes
            .split(|b| *b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8(part.to_vec()).unwrap())
            .collect(),
    )
}

/// What identifies the version of the trigger's catalog row: any DDL on it changes this.
async fn version(pool: &Pool, table: &str) -> String {
    let client = pool.get().await.unwrap();
    client
        .query_one(
            "SELECT t.xmin::text FROM pg_trigger t WHERE t.tgrelid = $1::text::regclass
             AND t.tgname = '_slonbase_realtime'",
            &[&format!("slonbase.\"{table}\"")],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
async fn triggers_that_differ_from_their_collections_are_made_again() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let auth = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &[("authorization", auth.as_str())],
        Some(json!({
            "name": "accounts",
            "fields": [
                { "name": "balance", "type": "number", "storage": "decimal",
                  "precision": 20, "scale": 2 },
                { "name": "opened", "type": "date" },
            ],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["id"].as_str().unwrap().to_string();
    let pool = tdb.pool();
    let whole = arguments(&pool, "accounts").await.unwrap();
    assert_eq!(
        whole,
        [id.as_str(), "{}", "{\"opened\"}", "{\"balance\"}"],
        "the trigger as the collection made it"
    );

    // nothing differs: nothing is done
    let before = version(&pool, "accounts").await;
    assert_eq!(
        reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
        0
    );
    assert_eq!(version(&pool, "accounts").await, before);

    // a trigger made by an earlier version, with fewer arguments
    let client = pool.get().await.unwrap();
    client
        .batch_execute(&format!(
            "CREATE OR REPLACE TRIGGER _slonbase_realtime AFTER INSERT OR UPDATE OR DELETE \
             ON slonbase.accounts FOR EACH ROW EXECUTE FUNCTION \
             _slonbase.record_change('{id}', '{{}}', '{{\"opened\"}}')"
        ))
        .await
        .unwrap();
    assert_eq!(arguments(&pool, "accounts").await.unwrap().len(), 3);
    assert_eq!(
        reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
        1
    );
    assert_eq!(arguments(&pool, "accounts").await.unwrap(), whole);

    // a trigger that is gone
    client
        .batch_execute("DROP TRIGGER _slonbase_realtime ON slonbase.accounts")
        .await
        .unwrap();
    assert_eq!(arguments(&pool, "accounts").await, None);
    assert_eq!(
        reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
        1
    );
    assert_eq!(arguments(&pool, "accounts").await.unwrap(), whole);

    // one that fires before, not for deletes, for some columns or under a condition: not what
    // the function is made for
    for (definition, when) in [
        ("BEFORE INSERT OR UPDATE OR DELETE", ""),
        ("AFTER INSERT OR UPDATE", ""),
        ("AFTER INSERT OR UPDATE OF balance OR DELETE", ""),
        ("AFTER INSERT OR UPDATE OR DELETE", "WHEN (false)"),
    ] {
        client
            .batch_execute(&format!(
                "CREATE OR REPLACE TRIGGER _slonbase_realtime {definition} \
                 ON slonbase.accounts FOR EACH ROW {when} EXECUTE FUNCTION \
                 _slonbase.record_change('{id}', '{{}}', '{{\"opened\"}}', '{{\"balance\"}}')"
            ))
            .await
            .unwrap();
        assert_eq!(
            reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
            1,
            "{definition} {when}"
        );
        assert_eq!(arguments(&pool, "accounts").await.unwrap(), whole);
        // (and what was made is what the collection calls for: nothing is left to repair)
        assert_eq!(
            reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
            0,
            "{definition} {when}: made again, still not as it should be"
        );
    }

    // a constraint trigger of that name can't be replaced, so it is dropped and made again (with
    // a condition, and without one: it still fires at the commit, not as the row is written)
    for when in ["WHEN (false)", ""] {
        client
            .batch_execute(&format!(
                "DROP TRIGGER _slonbase_realtime ON slonbase.accounts;
                 CREATE CONSTRAINT TRIGGER _slonbase_realtime AFTER INSERT OR UPDATE OR DELETE \
                 ON slonbase.accounts DEFERRABLE INITIALLY DEFERRED FOR EACH ROW {when} \
                 EXECUTE FUNCTION \
                 _slonbase.record_change('{id}', '{{}}', '{{\"opened\"}}', '{{\"balance\"}}')"
            ))
            .await
            .unwrap();
        assert_eq!(
            reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
            1,
            "a constraint trigger {when}"
        );
        assert_eq!(arguments(&pool, "accounts").await.unwrap(), whole);
        assert_eq!(
            reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
            0
        );
    }
    let enabled = || async {
        let client = pool.get().await.unwrap();
        let row = client
            .query_one(
                "SELECT tgenabled::text FROM pg_trigger
                 WHERE tgrelid = 'slonbase.accounts'::regclass AND tgname = '_slonbase_realtime'",
                &[],
            )
            .await
            .unwrap();
        row.get::<_, String>(0)
    };

    // one that was switched off
    client
        .batch_execute("ALTER TABLE slonbase.accounts DISABLE TRIGGER _slonbase_realtime")
        .await
        .unwrap();
    assert_eq!(enabled().await, "D");
    assert_eq!(
        reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
        1
    );
    assert_eq!(enabled().await, "O");

    // and a second run changes nothing
    let before = version(&pool, "accounts").await;
    assert_eq!(
        reconcile_realtime_triggers_with(&pool, None).await.unwrap(),
        0
    );
    assert_eq!(version(&pool, "accounts").await, before);
    drop(client);
    tdb.drop_db().await;
}
