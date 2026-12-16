//! `POST /api/collections/{collection}/import`.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

async fn admin(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

async fn import(app: &Arc<App>, token: &str, query: &str, body: &str) -> (StatusCode, Value) {
    import_into(app, token, "items", query, body).await
}

async fn import_into(
    app: &Arc<App>,
    token: &str,
    collection: &str,
    query: &str,
    body: &str,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    let uri = format!("/api/collections/{collection}/import?{query}");
    let headers = [("authorization", auth.as_str())];
    let (status, _, body) =
        raw_request(app, "POST", &uri, &headers, body.as_bytes().to_vec()).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn total(app: &Arc<App>, token: &str, filter: &str) -> Value {
    let uri = format!("/api/collections/items/records?filter={filter}");
    let (status, res) = admin(app, token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["totalItems"].clone()
}

/// `items` with a relation to `groups` (holding `group000000001`).
async fn setup(app: &Arc<App>, token: &str) {
    let post = async |uri: &str, body: Value| {
        let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res
    };
    let groups = post(
        "/api/collections",
        json!({ "name": "groups", "fields": [{ "name": "title", "type": "text" }] }),
    )
    .await;
    post(
        "/api/collections/groups/records",
        json!({ "id": "group0000000001", "title": "one" }),
    )
    .await;
    post(
        "/api/collections",
        json!({
            "name": "items",
            "fields": [
                { "name": "code", "type": "text", "required": true },
                { "name": "note", "type": "text" },
                { "name": "qty", "type": "number" },
                { "name": "ok", "type": "bool" },
                { "name": "tags", "type": "select", "maxSelect": 2, "values": ["a", "b"] },
                { "name": "meta", "type": "json" },
                { "name": "group", "type": "relation", "collectionId": groups["id"], "maxSelect": 1 },
                { "name": "double", "type": "number", "generated": "qty * 2" },
                { "name": "created", "type": "autodate", "onCreate": true },
            ],
            "indexes": ["CREATE UNIQUE INDEX i_code ON items (code)"],
        }),
    )
    .await;
}

#[tokio::test]
async fn csv_loads_the_good_rows() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;

    let csv = "\u{feff}code,note,qty,ok,tags,meta,group,created\r\n\
        x1,\"with, comma\nand \"\"quotes\"\"\tand a tab \\N\",2,true,\"[\"\"a\"\",\"\"b\"\"]\",\"{\"\"k\"\":1}\",group0000000001,2020-01-02 03:04:05.000Z\r\n\
        x2,,,,,,,\n\
        x3,,not a number,,,,,\n\
        ,no code,1,,,,,\n\
        x4,,1,,c,,,\n\
        x5,,1,,,,nogroup00000000,\n\
        x1,again,1,,,,,\n\
        too,few\n\
        x6,,3,,a,,,";
    let (status, res) = import(&app, &token, "format=csv", csv).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["imported"], 3, "{res}");
    assert_eq!(res["failed"], 6, "{res}");
    let failed: Vec<(u64, &str)> = res["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let field = e["data"].as_object().unwrap().keys().next().unwrap();
            (e["row"].as_u64().unwrap(), field.as_str())
        })
        .collect();
    assert_eq!(
        failed,
        [
            (3, "qty"),
            (4, "code"),
            (5, "tags"),
            (6, "group"),
            (7, "code"),
            (8, "row")
        ]
    );
    assert_eq!(
        res["errors"][4]["data"]["code"]["code"],
        "validation_not_unique"
    );

    let uri = "/api/collections/items/records?sort=code";
    let (_, list) = admin(&app, &token, "GET", uri, None).await;
    let first = &list["items"][0];
    assert_eq!(
        first["note"], "with, comma\nand \"quotes\"\tand a tab \\N",
        "{first}"
    );
    assert_eq!(first["tags"], json!(["a", "b"]));
    assert_eq!(first["meta"], json!({ "k": 1 }));
    assert_eq!(first["double"], 4);
    assert_eq!(first["ok"], true);
    assert_eq!(first["created"], "2020-01-02 03:04:05.000Z");
    assert_eq!(first["id"].as_str().unwrap().len(), 15);
    let second = &list["items"][1];
    assert_eq!(
        (&second["note"], &second["meta"]),
        (&json!(""), &Value::Null)
    );
    assert!(second["created"].as_str().unwrap() > "2025", "{second}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn ndjson_in_bulk_and_atomically() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;

    // several chunks, with rows only the database can refuse spread among them
    let lines: Vec<String> = (0..2500)
        .map(|i| {
            let code = if i % 700 == 699 { 0 } else { i };
            json!({ "code": format!("c{code}"), "qty": i }).to_string()
        })
        .collect();
    let body = lines.join("\n");
    let (status, res) = import(&app, &token, "format=ndjson&atomic=true", &body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(0), &json!(3)),
        "{res}"
    );
    assert_eq!(total(&app, &token, "").await, 0);

    let (status, res) = import(&app, &token, "format=ndjson", &body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(2497), &json!(3)),
        "{res}"
    );
    let rows: Vec<&Value> = res["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["row"])
        .collect();
    assert_eq!(rows, [&json!(700), &json!(1400), &json!(2100)]);
    assert_eq!(total(&app, &token, "").await, 2497);

    // an exported record can be loaded back into another, extra keys and all
    let body = "\n{\"collectionName\":\"items\",\"code\":\"z\",\"expand\":{}}\n\nnot json\n\
        {\"code\":\"y\",\"colour\":\"red\"}\n";
    let (status, res) = import(&app, &token, "format=ndjson", body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(1), &json!(2)),
        "{res}"
    );
    assert!(res["errors"][1]["data"]["colour"].is_object(), "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;

    for (query, body) in [
        ("format=csv", "code,colour\na,red\n"),
        ("format=csv", "code,code\na,b\n"),
        ("format=xml", "code\na\n"),
        ("", "code\na\n"),
    ] {
        let (status, res) = import(&app, &token, query, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {body}: {res}");
    }
    let (status, res) = import(&app, "nobody", "format=csv", "code\na\n").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{res}");
    assert_eq!(total(&app, &token, "").await, 0);

    let body = json!({ "name": "people", "type": "auth" });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for collection in ["people", "_superusers", "_externalAuths"] {
        let uri = format!("/api/collections/{collection}/import?format=csv");
        let (status, res) = admin(&app, &token, "POST", &uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{collection}: {res}");
    }
    tdb.drop_db().await;
}

fn failed_rows(res: &Value) -> Vec<(u64, String)> {
    res["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let field = e["data"].as_object().unwrap().keys().next().unwrap();
            (e["row"].as_u64().unwrap(), field.clone())
        })
        .collect()
}

#[tokio::test]
async fn relations_point_only_at_records_that_are_kept() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;
    let (_, groups) = admin(&app, &token, "GET", "/api/collections/groups", None).await;
    let body = json!({
        "id": "pbc_nodes000001",
        "name": "nodes",
        "fields": [
            { "name": "code", "type": "text" },
            { "name": "parent", "type": "relation", "collectionId": "pbc_nodes000001", "maxSelect": 1 },
            { "name": "group", "type": "relation", "collectionId": groups["id"], "maxSelect": 1 },
        ],
        "indexes": ["CREATE UNIQUE INDEX i_nodes_code ON nodes (code)"],
    });
    let (status, res) = admin(&app, &token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let body = json!({ "code": "taken" });
    let uri = "/api/collections/nodes/records";
    let (status, res) = admin(&app, &token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let rows = [
        // dropped for another field, after a row naming it was checked
        json!({ "id": "nodeb0000000001", "code": "b", "group": "missing00000000" }),
        json!({ "id": "nodea0000000001", "code": "a", "parent": "nodeb0000000001" }),
        // refused by the unique index, as are the rows naming it, directly or not
        json!({ "id": "nodec0000000001", "code": "taken" }),
        json!({ "id": "noded0000000001", "code": "d", "parent": "nodec0000000001" }),
        json!({ "id": "nodee0000000001", "code": "e", "parent": "noded0000000001" }),
        // a record later in the input can't be named
        json!({ "id": "nodef0000000001", "code": "f", "parent": "nodeg0000000001" }),
        json!({ "id": "nodeg0000000001", "code": "g", "group": "group0000000001" }),
        json!({ "id": "nodeh0000000001", "code": "h", "parent": "nodeg0000000001" }),
    ];
    let body: Vec<String> = rows.iter().map(Value::to_string).collect();
    let (status, res) = import_into(&app, &token, "nodes", "format=ndjson", &body.join("\n")).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(2), &json!(6)),
        "{res}"
    );
    let failed = failed_rows(&res);
    let failed: Vec<(u64, &str)> = failed.iter().map(|(r, f)| (*r, f.as_str())).collect();
    assert_eq!(
        failed,
        [
            (1, "group"),
            (2, "parent"),
            (3, "code"),
            (4, "parent"),
            (5, "parent"),
            (6, "parent")
        ]
    );

    // a record of an earlier chunk can be named
    let mut body: Vec<String> = (0..1001)
        .map(|i| json!({ "id": format!("fill{i:011}"), "code": format!("fill{i}") }).to_string())
        .collect();
    body.push(json!({ "code": "late", "parent": "fill00000000000" }).to_string());
    let (status, res) = import_into(&app, &token, "nodes", "format=ndjson", &body.join("\n")).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(1002), &json!(0)),
        "{res}"
    );

    // no record names one that isn't there
    let pool = tdb.pool();
    let client = pool.get().await.unwrap();
    let dangling: i64 = client
        .query_one(
            "SELECT count(*) FROM slonbase.nodes n WHERE n.parent <> '' \
             AND NOT EXISTS (SELECT 1 FROM slonbase.nodes p WHERE p.id = n.parent)",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(dangling, 0);
    drop(client);
    tdb.drop_db().await;
}

#[tokio::test]
async fn rows_too_large_to_read_are_reported() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    setup(&app, &token).await;
    let huge = "x".repeat(9 << 20);

    let body = format!("{{\"code\":\"n1\"}}\n{{\"code\":\"{huge}\"}}\n{{\"code\":\"n2\"}}\n");
    let (status, res) = import(&app, &token, "format=ndjson", &body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(2), &json!(1)),
        "{res}"
    );
    assert_eq!(failed_rows(&res), [(2, "row".to_string())]);

    let wide = vec!["1"; 3000].join(",");
    let body = format!("code,note\nc1,\n{huge},\nc2,\n{wide}\nc3,\n");
    let (status, res) = import(&app, &token, "format=csv", &body).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (&res["imported"], &res["failed"]),
        (&json!(3), &json!(2)),
        "{res}"
    );
    assert_eq!(
        failed_rows(&res),
        [(2, "row".to_string()), (4, "row".to_string())]
    );
    assert_eq!(total(&app, &token, "").await, 5);
    tdb.drop_db().await;
}

/// `slonbase import-records`, through the binary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_records_command() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    setup(&app, &token).await;
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_slonbase"))
            .arg("import-records")
            .args(args)
            .arg("--config")
            .arg(dir.path().join("config.toml"))
            .env("SLONBASE_DATABASE_URL", &tdb.url)
            .env("RUST_LOG", "error")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text)
    };
    let file = |name: &str, content: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path.to_str().unwrap().to_string()
    };

    // the format by the extension
    let csv = file("good.csv", "code,qty\nk1,1\nk2,2\n");
    let (ok, out) = run(&["items", &csv]);
    assert!(ok && out.contains("2 imported, 0 failed"), "{out}");
    let ndjson = file("good.jsonl", "{\"code\":\"k3\"}\n");
    let (ok, out) = run(&["items", &ndjson]);
    assert!(ok && out.contains("1 imported, 0 failed"), "{out}");
    // or as asked
    let other = file("rows.txt", "{\"code\":\"k4\"}\n");
    let (ok, out) = run(&["items", &other]);
    assert!(!ok && out.contains("--format"), "{out}");
    let (ok, out) = run(&["--format", "ndjson", "items", &other]);
    assert!(ok && out.contains("1 imported, 0 failed"), "{out}");

    // a failed row is printed, and fails the command
    let bad = file("bad.csv", "code\nk5\nk1\n");
    let (ok, out) = run(&["items", &bad]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("row 2: ") && out.contains("validation_not_unique"),
        "{out}"
    );
    assert!(out.contains("1 imported, 1 failed"), "{out}");
    let bad = file("bad2.csv", "code\nk6\nk1\n");
    let (ok, out) = run(&["--atomic", "items", &bad]);
    assert!(!ok && out.contains("0 imported, 1 failed"), "{out}");
    assert_eq!(total(&app, &token, "").await, 5);
    tdb.drop_db().await;
}
