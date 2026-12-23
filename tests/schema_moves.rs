//! Whole-path tests for a field name that moves to another field: the indexes, constraints and
//! generated columns that read the name follow it. See `setup_flow.rs` for how to point the
//! tests at a database.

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

/// A collection with two numbers "a" and "b", a unique index on "a", a check on "a", and a
/// generated "double" of "a".
async fn pairs(app: &Arc<App>, token: &str) -> Value {
    let (status, c) = admin(
        app,
        token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "pairs",
            "fields": [
                { "id": "fa", "name": "a", "type": "number" },
                { "id": "fb", "name": "b", "type": "number" },
                { "id": "fd", "name": "double", "type": "number", "generated": "a * 2" }
            ],
            "indexes": ["CREATE UNIQUE INDEX idx_a ON pairs (a)"],
            "constraints": [{ "name": "a_small", "type": "check", "expression": "a < 100" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    c
}

fn field<'a>(c: &'a mut Value, id: &str) -> &'a mut Value {
    c["fields"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|f| f["id"] == id)
        .unwrap()
}

/// The three ways a name moves to another field, and the field that has the name "a" after.
fn moves(c: &Value) -> [(&'static str, Value); 3] {
    let mut exchanged = c.clone();
    field(&mut exchanged, "fa")["name"] = "b".into();
    field(&mut exchanged, "fb")["name"] = "a".into();

    let mut renamed = c.clone();
    field(&mut renamed, "fa")["name"] = "old".into();
    renamed["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "id": "fnew", "name": "a", "type": "number" }));

    let mut replaced = c.clone();
    replaced["fields"]
        .as_array_mut()
        .unwrap()
        .retain(|f| f["id"] != "fa");
    field(&mut replaced, "fb")["name"] = "a".into();
    [
        ("exchanged", exchanged),
        ("renamed", renamed),
        ("replaced", replaced),
    ]
}

async fn create(app: &Arc<App>, token: &str, body: Value) -> (StatusCode, Value) {
    admin(
        app,
        token,
        "POST",
        "/api/collections/pairs/records",
        Some(body),
    )
    .await
}

/// The rules hold for the field that is named "a" now.
async fn assert_rules_on_a(app: &Arc<App>, token: &str, case: &str) {
    let (status, record) = create(app, token, json!({ "a": 7 })).await;
    assert_eq!(status, StatusCode::OK, "{case}: {record}");
    assert_eq!(record["double"], 14, "{case}: {record}");
    let (status, body) = create(app, token, json!({ "a": 7 })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: unique: {body}");
    let (status, body) = create(app, token, json!({ "a": 100 })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: check: {body}");
}

async fn save_and_restore(app: &Arc<App>, token: &str, case: &str) {
    let name = format!("{case}.zip");
    let (status, body) = admin(
        app,
        token,
        "POST",
        "/api/backups",
        Some(json!({ "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{case}: {body}");
    let (status, body) = admin(
        app,
        token,
        "POST",
        &format!("/api/backups/{name}/restore"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{case}: {body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn indexes_constraints_and_generated_fields_follow_the_name() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let c = pairs(&app, &token).await;
    for (case, changed) in moves(&c) {
        // each case starts from the collection as first made
        let (status, saved) = admin(
            &app,
            &token,
            "PATCH",
            "/api/collections/pairs",
            Some(json!({ "fields": changed["fields"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{case}: {saved}");
        assert_rules_on_a(&app, &token, case).await;
        save_and_restore(&app, &token, case).await;
        assert_rules_on_a_after_restore(&app, &token, case).await;
        let (status, body) = admin(&app, &token, "DELETE", "/api/collections/pairs", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{case}: {body}");
        pairs(&app, &token).await;
    }
    tdb.drop_db().await;
}

async fn assert_rules_on_a_after_restore(app: &Arc<App>, token: &str, case: &str) {
    let (status, body) = create(app, token, json!({ "a": 7 })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: unique: {body}");
}

/// The statements that leave the table as 2.8.1 left it after exchanging the names.
const LEFT_BY_AN_EARLIER_VERSION: &str = "
    ALTER TABLE slonbase.pairs DROP COLUMN double;
    ALTER TABLE slonbase.pairs ADD COLUMN double DOUBLE PRECISION
        GENERATED ALWAYS AS (COALESCE(b, 0) * 2) STORED NOT NULL;
    DROP INDEX slonbase.idx_a;
    CREATE UNIQUE INDEX idx_a ON slonbase.pairs (b);
    ALTER TABLE slonbase.pairs DROP CONSTRAINT a_small;
    ALTER TABLE slonbase.pairs ADD CONSTRAINT a_small CHECK (b < 100);
";

async fn sql(tdb: &TestDb, statements: &str) {
    let client = tdb.pool().get().await.unwrap();
    client.batch_execute(statements).await.unwrap();
}

/// What PostgreSQL says the table's generated column, index and check are.
async fn catalog(tdb: &TestDb) -> Vec<String> {
    let client = tdb.pool().get().await.unwrap();
    client
        .query(
            "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef
             JOIN pg_attribute a ON a.attrelid = adrelid AND a.attnum = adnum
             WHERE adrelid = 'slonbase.pairs'::regclass AND a.attname = 'double'
             UNION ALL SELECT pg_get_indexdef(to_regclass('slonbase.idx_a'))
             UNION ALL SELECT pg_get_constraintdef(oid) FROM pg_constraint
             WHERE conname = 'a_small'",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get::<_, Option<String>>(0).unwrap_or_default())
        .collect()
}

async fn start_again(tdb: &TestDb) -> Arc<App> {
    let (_dir, path) = temp_config();
    let app = new_app(&path, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    app
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_repairs_what_an_earlier_version_left_on_the_old_column() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    pairs(&app, &token).await;
    let right = catalog(&tdb).await;
    sql(&tdb, LEFT_BY_AN_EARLIER_VERSION).await;
    assert_ne!(catalog(&tdb).await, right);

    start_again(&tdb).await;
    assert_eq!(catalog(&tdb).await, right);
    assert_rules_on_a(&app, &token, "repaired").await;
    tdb.drop_db().await;
}

/// A unique index the records already break is left as it was, and a restore of a backup of
/// them names the collection and the index.
#[tokio::test(flavor = "multi_thread")]
async fn records_that_break_a_definition_are_named() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    pairs(&app, &token).await;
    sql(&tdb, LEFT_BY_AN_EARLIER_VERSION).await;
    for b in [1, 2] {
        let (status, body) = create(&app, &token, json!({ "a": 5, "b": b })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    start_again(&tdb).await;
    let after = catalog(&tdb).await;
    assert!(after[1].ends_with("(b)"), "{after:?}");
    assert!(after[2].contains("(a < "), "{after:?}");

    let (status, body) = admin(
        &app,
        &token,
        "POST",
        "/api/backups",
        Some(json!({ "name": "broken.zip" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = admin(
        &app,
        &token,
        "POST",
        "/api/backups/broken.zip/restore",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("pairs collection") && message.contains("\"idx_a\""),
        "{body}"
    );
    tdb.drop_db().await;
}

/// A collection with every kind of definition is not taken for one to repair: its index and
/// constraints keep their identity over a start.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_leaves_definitions_that_are_right() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, c) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "kinds",
            "fields": [
                { "name": "title", "type": "text", "caseInsensitive": true },
                { "name": "body", "type": "text" },
                { "name": "tags", "type": "select", "values": ["x", "y"], "maxSelect": 2 },
                { "name": "meta", "type": "json" },
                { "name": "state", "type": "select", "values": ["x", "y"] },
                { "name": "start", "type": "date" },
                { "name": "end", "type": "date" },
                { "name": "price", "type": "number", "storage": "decimal",
                  "precision": 10, "scale": 2 },
                { "name": "count", "type": "number", "onlyInt": true },
                { "name": "total", "type": "number", "generated": "price * count" },
                { "name": "shout", "type": "text", "generated": "upper(title)" }
            ],
            "indexes": [
                "CREATE UNIQUE INDEX k_title ON kinds (title COLLATE NOCASE) WHERE title != ''",
                "CREATE INDEX k_two ON kinds (body DESC, count) WHERE count > 1 AND state = 'x'",
                "CREATE INDEX k_tags ON kinds USING gin (tags)",
                "CREATE INDEX k_fts ON kinds USING gin (fts('english', title, body))",
                "CREATE INDEX k_lower ON kinds (lower(body)) INCLUDE (total)"
            ],
            "constraints": [
                { "name": "k_order", "type": "check", "expression": "end > start" },
                { "name": "k_state", "type": "check",
                  "expression": "state = 'x' || state = 'y' || state = ''" }
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    // (a partitioned table)
    let (status, c) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "k_readings",
            "timeSeries": { "field": "at", "interval": "day" },
            "fields": [
                { "name": "at", "type": "date", "required": true },
                { "name": "value", "type": "number" }
            ],
            "indexes": ["CREATE UNIQUE INDEX k_at ON k_readings (value, at)"],
            "constraints": [{ "name": "k_value", "type": "check", "expression": "value >= 0" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    let oids = || async {
        let client = tdb.pool().get().await.unwrap();
        client
            .query(
                "SELECT oid::int8 FROM pg_class WHERE relname LIKE 'k\\_%'
                 UNION ALL SELECT oid::int8 FROM pg_constraint WHERE conname LIKE 'k\\_%'
                 UNION ALL SELECT oid::int8 FROM pg_attrdef
                 WHERE adrelid = 'slonbase.kinds'::regclass ORDER BY 1",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<_, i64>(0))
            .collect::<Vec<_>>()
    };
    let before = oids().await;
    start_again(&tdb).await;
    assert_eq!(oids().await, before);
    tdb.drop_db().await;
}

async fn views_on(tdb: &TestDb) -> (Arc<App>, String, tempfile::TempDir) {
    ready_app_configured(tdb, Default::default(), |o| o.sql_console = Some(true)).await
}

/// Views over a generated column, one of them materialized and one reading another view, don't
/// keep it from being repaired.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_repairs_a_generated_column_that_views_read() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = views_on(&tdb).await;
    pairs(&app, &token).await;
    let right = catalog(&tdb).await;
    sql(&tdb, LEFT_BY_AN_EARLIER_VERSION).await;
    let (status, body) = create(&app, &token, json!({ "a": 3, "b": 40 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (name, materialized, query) in [
        ("seen", false, "SELECT id, double FROM pairs"),
        ("kept", true, "SELECT id, double FROM pairs"),
        ("again", false, "SELECT id, double FROM seen"),
    ] {
        let (status, body) = admin(
            &app,
            &token,
            "POST",
            "/api/collections",
            Some(json!({
                "name": name, "type": "view", "materialized": materialized,
                "viewQuery": query
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let app = start_again(&tdb).await;
    assert_eq!(catalog(&tdb).await, right);
    for view in ["seen", "kept", "again"] {
        let uri = format!("/api/collections/{view}/records");
        let (status, list) = admin(&app, &token, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{view}: {list}");
        assert_eq!(list["items"][0]["double"], 6, "{view}: {list}");
    }
    tdb.drop_db().await;
}

/// A check the records break stays as it was when a generated column beside it is repaired.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_check_is_left_beside_a_repaired_generated_column() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    pairs(&app, &token).await;
    let right = catalog(&tdb).await;
    sql(&tdb, LEFT_BY_AN_EARLIER_VERSION).await;
    let (status, body) = create(&app, &token, json!({ "a": 200, "b": 1 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    start_again(&tdb).await;
    let after = catalog(&tdb).await;
    assert_eq!(after[0], right[0], "{after:?}");
    assert_eq!(after.len(), 3, "{after:?}");
    assert!(after[2].contains("(b < "), "{after:?}");
    tdb.drop_db().await;
}

/// A check on the generated column that the records break keeps the column and the check as
/// they were: the column can't be made again without dropping it.
#[tokio::test(flavor = "multi_thread")]
async fn a_generated_column_with_a_broken_check_is_left_as_it_is() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let c = pairs(&app, &token).await;
    let mut constraints = c["constraints"].clone();
    constraints.as_array_mut().unwrap().push(json!(
        { "name": "double_small", "type": "check", "expression": "double < 100" }
    ));
    let (status, body) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/pairs",
        Some(json!({ "constraints": constraints })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sql(&tdb, LEFT_BY_AN_EARLIER_VERSION).await;
    sql(
        &tdb,
        "ALTER TABLE slonbase.pairs ADD CONSTRAINT double_small CHECK (double < 100)",
    )
    .await;
    let left = catalog(&tdb).await;
    let (status, body) = create(&app, &token, json!({ "a": 60, "b": 1 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    start_again(&tdb).await;
    let client = tdb.pool().get().await.unwrap();
    let kept: i64 = client
        .query_one(
            "SELECT count(*) FROM pg_constraint WHERE conname = 'double_small'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(kept, 1);
    assert_eq!(catalog(&tdb).await[0], left[0]);
    tdb.drop_db().await;
}

/// An index of the generated column whose name is found on another column is made again with
/// the column.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_repairs_an_index_of_a_generated_column_that_is_on_another() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let c = pairs(&app, &token).await;
    let mut indexes = c["indexes"].clone();
    indexes
        .as_array_mut()
        .unwrap()
        .push(json!("CREATE INDEX idx_double ON pairs (double)"));
    let uri = "/api/collections/pairs";
    let body = json!({ "indexes": indexes });
    let (status, body) = admin(&app, &token, "PATCH", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let right = catalog(&tdb).await;
    let definition = async || {
        let client = tdb.pool().get().await.unwrap();
        client
            .query_one(
                "SELECT pg_get_indexdef(to_regclass('slonbase.idx_double'))",
                &[],
            )
            .await
            .unwrap()
            .get::<_, Option<String>>(0)
    };
    let on_double = definition().await;
    sql(&tdb, LEFT_BY_AN_EARLIER_VERSION).await;
    sql(&tdb, "CREATE INDEX idx_double ON slonbase.pairs (b)").await;

    start_again(&tdb).await;
    assert_eq!(catalog(&tdb).await, right);
    assert_eq!(definition().await, on_double);
    tdb.drop_db().await;
}
