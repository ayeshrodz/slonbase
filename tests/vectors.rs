//! Vector fields (pgvector). Skipped where the server has no `vector` extension; CI points
//! `SLONBASE_TEST_EXTENSIONS_DATABASE_URL` at one that has it.

mod common;

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

async fn call(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    let headers: &[(&str, &str)] = if token.is_empty() {
        &[]
    } else {
        &[("authorization", auth.as_str())]
    };
    request(app, method, uri, headers, body).await
}

async fn ok(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Value) -> Value {
    let (status, res) = call(app, token, method, uri, Some(body)).await;
    assert!(status.is_success(), "{method} {uri}: {res}");
    res
}

const RECORDS: &str = "/api/collections/docs/records";

fn docs() -> Value {
    json!({
        "name": "docs",
        "listRule": "", "viewRule": "",
        "history": {},
        "fields": [
            { "name": "title", "type": "text" },
            { "name": "embedding", "type": "vector", "dimensions": 3, "metric": "l2" },
        ],
    })
}

/// A database with the extension, or `None` to skip.
async fn database() -> Option<TestDb> {
    let tdb = TestDb::create_with_extension("vector").await;
    if tdb.is_none() {
        eprintln!("no pgvector, skipping");
    }
    tdb
}

async fn titles(app: &Arc<App>, query: &str) -> Vec<String> {
    let uri = format!("{RECORDS}?{query}");
    let (status, res) = call(app, "", "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["title"].as_str().unwrap().to_string())
        .collect()
}

fn encoded(text: &str) -> String {
    form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

#[tokio::test]
async fn vectors_are_stored_searched_and_indexed() {
    let Some(tdb) = database().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_configured(&tdb, Default::default(), |o| o.sql_console = Some(true)).await;
    ok(&app, &token, "POST", "/api/collections", docs()).await;
    let mut made = Value::Null;
    for (title, embedding) in [
        ("near", json!([1, 0, 0])),
        ("far", json!("[0, 9, 0]")),
        ("middle", json!([1, 2, 0.5])),
    ] {
        let body = json!({ "title": title, "embedding": embedding });
        made = ok(&app, &token, "POST", RECORDS, body).await;
    }
    assert_eq!(made["embedding"], json!([1, 2, 0.5]), "{made}");
    let none = ok(&app, &token, "POST", RECORDS, json!({ "title": "none" })).await;
    assert_eq!(none["embedding"], Value::Null, "{none}");

    // the history holds lists too
    let uri = format!("{RECORDS}/{}/history", made["id"].as_str().unwrap());
    let (_, res) = call(&app, &token, "GET", &uri, None).await;
    assert_eq!(
        res["items"][0]["after"]["embedding"],
        json!([1, 2, 0.5]),
        "{res}"
    );
    // and so do the changes waiting for realtime and automations, whatever the field is
    // called by the time they are read
    let client = app.core().unwrap().db().get().await.unwrap();
    let events: Vec<Value> = client
        .query(
            "SELECT record->'embedding' FROM _slonbase.events WHERE record ? 'embedding' \
             ORDER BY id",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(
        events,
        [
            json!([1, 0, 0]),
            json!([0, 9, 0]),
            json!([1, 2, 0.5]),
            Value::Null
        ]
    );

    let nearest = format!("sort={}", encoded("@nearest(embedding,[1,0,0])"));
    // (a record without a vector comes last)
    assert_eq!(
        titles(&app, &nearest).await,
        ["near", "middle", "far", "none"]
    );
    // (and with `-`, still last)
    let farthest = format!("sort={}", encoded("-@nearest(embedding,[1,0,0])"));
    assert_eq!(
        titles(&app, &farthest).await,
        ["far", "middle", "near", "none"]
    );
    // a JSON string isn't taken for no vector
    let body = json!({ "title": "bad", "embedding": "\"x\"" });
    let (status, res) = call(&app, &token, "POST", RECORDS, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let filter = encoded("vectorDistance(embedding, \"[1,0,0]\") < 3");
    assert_eq!(
        titles(&app, &format!("filter={filter}&{nearest}")).await,
        ["near", "middle"]
    );
    let filter = encoded("embedding = \"\"");
    assert_eq!(titles(&app, &format!("filter={filter}")).await, ["none"]);

    for bad in [
        "sort=embedding".to_string(),
        format!("sort={}", encoded("@nearest(embedding,[1,0])")),
        format!("sort={}", encoded("@nearest(title,[1,0,0])")),
        format!("sort={}", encoded("@nearest(embedding,[1,0,0]);drop")),
        format!("filter={}", encoded("vectorDistance(embedding, \"x\") < 1")),
    ] {
        let uri = format!("{RECORDS}?{bad}");
        let (status, res) = call(&app, "", "GET", &uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {res}");
    }
    for embedding in [
        json!([1, 2]),
        json!("nope"),
        json!([1, 2, "x"]),
        json!([1e39, 0, 0]),
    ] {
        let body = json!({ "title": "bad", "embedding": embedding });
        let (status, res) = call(&app, &token, "POST", RECORDS, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        assert!(res["data"]["embedding"].is_object(), "{res}");
    }

    // an index of the field's metric
    let body = json!({ "indexes": ["CREATE INDEX i_emb ON docs USING hnsw (embedding)"] });
    let saved = ok(&app, &token, "PATCH", "/api/collections/docs", body).await;
    assert!(
        saved["indexes"][0]
            .as_str()
            .unwrap()
            .contains("vector_l2_ops"),
        "{saved}"
    );
    assert_eq!(titles(&app, &nearest).await[..3], ["near", "middle", "far"]);

    // a view shows them as the table does
    let view = json!({ "name": "v", "type": "view", "listRule": "",
        "viewQuery": "SELECT id, title, embedding FROM docs" });
    ok(&app, &token, "POST", "/api/collections", view).await;
    let uri = format!("/api/collections/v/records?{nearest}");
    let (status, res) = call(&app, "", "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["items"][0]["embedding"], json!([1, 0, 0]), "{res}");
    let (status, res) = call(&app, &token, "DELETE", "/api/collections/v", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    // a materialized one keeps the dimensions, which a vector index needs
    let view = json!({ "name": "m", "type": "view", "listRule": "", "materialized": true,
        "viewQuery": "SELECT id, title, embedding FROM docs",
        "indexes": ["CREATE INDEX i_m_emb ON m USING hnsw (embedding)"] });
    ok(&app, &token, "POST", "/api/collections", view).await;
    let uri = format!("/api/collections/m/records?{nearest}");
    let (status, res) = call(&app, "", "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["items"][0]["embedding"], json!([1, 0, 0]), "{res}");
    let (status, res) = call(&app, &token, "DELETE", "/api/collections/m", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    // another metric: the index follows it
    let mut fields = saved["fields"].clone();
    fields[2]["metric"] = json!("cosine");
    let body = json!({ "fields": fields });
    let saved = ok(&app, &token, "PATCH", "/api/collections/docs", body).await;
    assert!(
        saved["indexes"][0]
            .as_str()
            .unwrap()
            .contains("vector_cosine_ops"),
        "{saved}"
    );
    let filter = encoded("vectorDistance(embedding, \"[1,0,0]\") < 0.1");
    assert_eq!(titles(&app, &format!("filter={filter}")).await, ["near"]);

    // kept by a backup
    let body = json!({ "name": "b.zip" });
    let (status, res) = call(&app, &token, "POST", "/api/backups", Some(body)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (status, res) = call(&app, &token, "POST", "/api/backups/b.zip/restore", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(titles(&app, &nearest).await[..3], ["near", "middle", "far"]);
    tdb.drop_db().await;
}

/// An index scan for `@nearest` goes on past its first candidates (`hnsw.ef_search`), so later
/// pages are full.
#[tokio::test]
async fn nearest_pages_go_past_the_index_candidates() {
    let Some(tdb) = database().await else {
        return;
    };
    // (few candidates, no iterative scans as before pgvector 1.0, and the index used even for
    // few records)
    let settings = format!(
        "ALTER DATABASE {0} SET hnsw.ef_search = 10; \
         ALTER DATABASE {0} SET hnsw.iterative_scan = off; \
         ALTER DATABASE {0} SET enable_seqscan = off",
        tdb.name
    );
    admin_exec(&tdb.admin_url, &settings).await;
    let (app, token, _dir) = ready_app(&tdb).await;
    let mut collection = docs();
    collection["indexes"] = json!(["CREATE INDEX i_emb ON docs USING hnsw (embedding)"]);
    ok(&app, &token, "POST", "/api/collections", collection).await;
    for i in 0..45 {
        let body = json!({ "title": i.to_string(), "embedding": [i, 0, 0] });
        ok(&app, &token, "POST", RECORDS, body).await;
    }
    let nearest = encoded("@nearest(embedding,[0,0,0])");
    let mut seen = Vec::new();
    for page in 1..=3 {
        let query = format!("sort={nearest}&perPage=15&page={page}");
        let found = titles(&app, &query).await;
        assert_eq!(found.len(), 15, "page {page}: {found:?}");
        seen.extend(found);
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 45, "{seen:?}");

    // the same for hooks' $app.findRecordsByFilter
    let core = app.core().unwrap();
    let sort = "@nearest(embedding,[0,0,0])";
    let params = Default::default();
    let found = core
        .find_records_by_filter("docs", "", sort, 15, 30, &params)
        .await
        .unwrap();
    let found: Vec<_> = found.iter().map(|r| r["title"].clone()).collect();
    assert_eq!(found.len(), 15, "{found:?}");

    // in a transaction under way, the settings are gone after the query
    let mut client = core.pool.get().await.unwrap();
    let tx = client.transaction().await.unwrap();
    let setting = "SELECT current_setting('hnsw.iterative_scan')";
    let none = slonbase::filter::Params::default();
    let rows = slonbase::filter::sort::query_nearest(&tx, setting, &none)
        .await
        .unwrap();
    assert_eq!(rows[0].get::<_, String>(0), "strict_order");
    let after = tx.query_one(setting, &[]).await.unwrap();
    assert_eq!(after.get::<_, String>(0), "off");
    tx.commit().await.unwrap();
    drop(client);
    tdb.drop_db().await;
}

/// pgvector keeps single precision: the hooks after a write get the numbers it kept, as the
/// response does, not the ones sent.
#[tokio::test]
async fn hooks_get_the_vectors_kept() {
    let Some(tdb) = database().await else {
        return;
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut ext = slonbase::Extensions::default();
    for hook in [
        &mut ext.hooks.on_record_after_create_success,
        &mut ext.hooks.on_record_after_update_success,
    ] {
        let seen = seen.clone();
        hook.add(&["docs"], move |e, next| {
            seen.lock().unwrap().push(e.record["embedding"].clone());
            async move { next.run(e).await }
        });
    }
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    ok(&app, &token, "POST", "/api/collections", docs()).await;
    let body = json!({ "title": "a", "embedding": [16777217, 0.5, 0] });
    let made = ok(&app, &token, "POST", RECORDS, body).await;
    assert_eq!(made["embedding"], json!([16777216, 0.5, 0]), "{made}");
    let uri = format!("{RECORDS}/{}", made["id"].as_str().unwrap());
    let body = json!({ "embedding": [0, 33554435, 1] });
    let updated = ok(&app, &token, "PATCH", &uri, body).await;
    assert_eq!(updated["embedding"], json!([0, 33554436, 1]), "{updated}");
    for _ in 0..100 {
        if seen.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    assert_eq!(
        *seen.lock().unwrap(),
        [made["embedding"].clone(), updated["embedding"].clone()]
    );
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_is_refused() {
    let Some(tdb) = database().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for field in [
        json!({ "name": "e", "type": "vector" }),
        json!({ "name": "e", "type": "vector", "dimensions": 3, "metric": "manhattan" }),
    ] {
        let body = json!({ "name": "c", "fields": [field] });
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    }
    let made = ok(&app, &token, "POST", "/api/collections", docs()).await;
    let uri = "/api/collections/docs";
    let mut fields = made["fields"].clone();
    fields[2]["dimensions"] = json!(4);
    for body in [
        json!({ "fields": fields }),
        json!({ "indexes": ["CREATE INDEX i ON docs (embedding)"] }),
        json!({ "indexes": ["CREATE INDEX i ON docs USING hnsw (title)"] }),
    ] {
        let (status, res) = call(&app, &token, "PATCH", uri, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    }
    // a cursor can't page an order by distance
    let sort = encoded("@nearest(embedding,[1,2,3])");
    let uri = format!("{RECORDS}?sort={sort}&cursor=");
    let (status, res) = call(&app, "", "GET", &uri, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["message"].as_str().unwrap().contains("cursor"), "{res}");
    tdb.drop_db().await;
}

/// Where the extension isn't, saving says what to do.
#[tokio::test]
async fn without_the_extension_saving_says_what_to_do() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = call(&app, &token, "POST", "/api/collections", Some(docs())).await;
    // (a server whose template database has the extension lets it through)
    if status != StatusCode::OK {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        assert!(res.to_string().contains("CREATE EXTENSION vector"), "{res}");
    }
    tdb.drop_db().await;
}
