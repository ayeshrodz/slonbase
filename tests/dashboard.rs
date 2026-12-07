//! The admin dashboard and the API it uses: serving the UI, scaffolds, OAuth2 providers,
//! settings, the test email, collection import and truncate, crons and the SQL console.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::mail::MemoryMailer;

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

#[tokio::test]
async fn serves_the_dashboard() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, _, _dir) = ready_app(&tdb).await;

    let (status, headers, body) = raw_request(
        &app,
        "GET",
        "/_/",
        &[("accept-encoding", "gzip, br")],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(headers["cache-control"], "no-cache");
    assert!(
        headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    assert!(body.starts_with(&[0x1f, 0x8b]), "gzipped");

    // decompressed for clients that don't accept gzip
    let (_, headers, body) = raw_request(&app, "GET", "/_/", &[], vec![]).await;
    assert!(headers.get("content-encoding").is_none());
    let html = String::from_utf8(body).unwrap();
    assert!(html.contains("<title>slonbase</title>"));
    let (status, headers, _) = raw_request(&app, "GET", "/_/main.js", &[], vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/javascript; charset=utf-8");
    // revalidated with the ETag
    let etag = headers["etag"].to_str().unwrap().to_string();
    let (status, _, body) = raw_request(
        &app,
        "GET",
        "/_/main.js",
        &[("if-none-match", etag.as_str())],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    // every module the dashboard imports is embedded
    for module in [
        "lib/core.js",
        "vendor/preact.js",
        "pages/records.js",
        "app.css",
        "favicon.svg",
    ] {
        let (status, _, _) = raw_request(&app, "GET", &format!("/_/{module}"), &[], vec![]).await;
        assert_eq!(status, StatusCode::OK, "{module}");
    }

    let (status, _, _) = raw_request(&app, "GET", "/_/missing.js", &[], vec![]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = raw_request(&app, "GET", "/_/../Cargo.toml", &[], vec![]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // the setup page is still there
    let (status, _, _) = raw_request(&app, "GET", "/_/setup", &[], vec![]).await;
    assert_eq!(status, StatusCode::OK);

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test]
async fn dashboard_endpoints() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let mailer = Arc::new(MemoryMailer::default());
    app.core().unwrap().set_mailer(mailer.clone());

    // superusers only
    for uri in [
        "/api/collections/meta/scaffolds",
        "/api/collections/meta/oauth2-providers",
        "/api/crons",
    ] {
        let (status, _) = request(&app, "GET", uri, &[], None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }

    let (status, scaffolds) =
        admin(&app, &token, "GET", "/api/collections/meta/scaffolds", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(scaffolds["base"]["fields"][0]["name"], "id");
    assert_eq!(scaffolds["base"]["id"], "");
    let auth_fields: Vec<&str> = scaffolds["auth"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    for name in [
        "id",
        "password",
        "tokenKey",
        "email",
        "emailVisibility",
        "verified",
    ] {
        assert!(auth_fields.contains(&name), "{name}");
    }
    // the system indexes are managed by slonbase, not listed
    assert_eq!(scaffolds["auth"]["indexes"], json!([]));
    assert_eq!(scaffolds["auth"]["passwordAuth"]["enabled"], true);
    assert_eq!(scaffolds["view"]["type"], "view");

    let (_, providers) = admin(
        &app,
        &token,
        "GET",
        "/api/collections/meta/oauth2-providers",
        None,
    )
    .await;
    let names: Vec<&str> = providers
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"github") && names.contains(&"oidc"),
        "{names:?}"
    );
    assert!(providers[0]["logo"].as_str().unwrap().contains("<svg"));

    let (_, crons) = admin(&app, &token, "GET", "/api/crons", None).await;
    assert_eq!(crons, json!([]));

    // the health check tells superusers what the dashboard shows
    let (_, health) = admin(&app, &token, "GET", "/api/health", None).await;
    assert_eq!(health["data"]["canBackup"], true);
    assert!(health["data"].get("realIP").is_some());
    let (_, guest_health) = request(&app, "GET", "/api/health", &[], None).await;
    assert_eq!(guest_health["data"], json!({}));

    // settings: every section, merged recursively, secrets kept
    let (_, settings) = admin(&app, &token, "GET", "/api/settings", None).await;
    for key in [
        "meta",
        "smtp",
        "s3",
        "backups",
        "logs",
        "batch",
        "rateLimits",
        "trustedProxy",
        "superuserIPs",
    ] {
        assert!(settings.get(key).is_some(), "{key}");
    }
    let (status, updated) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({
            "meta": { "accentColor": "#ff0000" },
            "smtp": { "password": "smtp-secret", "authMethod": "LOGIN" },
            "backups": { "s3": { "secret": "backup-secret" } },
            "rateLimits": { "enabled": true, "rules": [{ "label": "/api/", "duration": 1, "maxRequests": 10 }] },
            "trustedProxy": { "headers": ["X-Forwarded-For"] },
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["meta"]["accentColor"], "#ff0000");
    assert_eq!(updated["meta"]["appName"], settings["meta"]["appName"]);
    assert_eq!(updated["smtp"]["password"], "");
    assert_eq!(updated["backups"]["s3"]["secret"], "");
    assert_eq!(updated["rateLimits"]["rules"].as_array().unwrap().len(), 1);
    let core = app.core().unwrap();
    assert_eq!(core.settings().smtp.password, "smtp-secret");
    let (_, again) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "backups": { "s3": { "bucket": "b", "secret": "" } }, "smtp": { "password": "" } })),
    )
    .await;
    assert_eq!(again["backups"]["s3"]["bucket"], "b");
    assert_eq!(core.settings().backups.s3.secret, "backup-secret");
    assert_eq!(core.settings().smtp.password, "smtp-secret");
    for (body, key) in [
        (json!({ "superuserIPs": ["nope"] }), "/data/superuserIPs/0"),
        (
            json!({ "rateLimits": { "rules": [{ "label": "", "duration": 0, "maxRequests": 1 }] } }),
            "/data/rateLimits/rules/0/label",
        ),
        (
            json!({ "smtp": { "authMethod": "CRAM" } }),
            "/data/smtp/authMethod",
        ),
        (
            json!({ "trustedProxy": { "headers": ["bad header"] } }),
            "/data/trustedProxy/headers/0",
        ),
    ] {
        let (status, res) = admin(&app, &token, "PATCH", "/api/settings", Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        assert!(res.pointer(key).is_some(), "{key}: {res}");
    }

    // the test email uses the collection's template
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/test/email",
        Some(json!({ "email": "someone@example.com", "template": "password-reset" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let sent = mailer.sent.lock().unwrap().last().cloned().unwrap();
    assert_eq!(sent.to, "someone@example.com");
    assert!(sent.html.contains("TEST_TOKEN"), "{}", sent.html);
    let (status, _) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/test/email",
        Some(json!({ "email": "someone@example.com", "template": "nope" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // the SQL console is off unless the server enables it
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(json!({ "query": "SELECT 1" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    assert!(res["message"].as_str().unwrap().contains("--sql-console"));

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test]
async fn sql_console_when_enabled() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (first, token, _dir) = ready_app(&tdb).await;
    let (_dir2, config) = temp_config();
    std::fs::write(&config, "[server]\nsql_console = true\n").unwrap();
    let app = new_app(&config, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    let sql = |query: &str| json!({ "query": query });

    // the dashboard asks what the console may do
    let (status, res) = admin(&app, &token, "GET", "/api/sql", None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["enabled"], true);
    assert_eq!(res["writes"], false);
    assert_eq!(res["maxRows"], 5000);

    // collections by their names, as in the dashboard (the slonbase schema is searched first)
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql(
            "SELECT email, 41 + 1 AS answer, NULL AS nothing FROM _superusers;",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["columns"][0]["name"], "email");
    assert_eq!(res["columns"][1]["type"], "int4");
    assert_eq!(res["rows"][0], json!([ADMIN_EMAIL, "42", null]));
    assert_eq!(res["affectedRows"], 0);
    assert_eq!(res["readOnly"], true);
    assert_eq!(res["truncated"], false);

    // rows stop at maxRows, read through a cursor
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(json!({ "query": "SELECT n FROM generate_series(1, 100000) n", "maxRows": 10 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["rows"].as_array().unwrap().len(), 10);
    assert_eq!(res["truncated"], true);
    let (_, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(json!({ "query": "SELECT 1", "maxRows": 1_000_000 })),
    )
    .await;
    assert_eq!(res["maxRows"], 5000);
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql("SHOW search_path")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // read-only by default: writes, scripts and anything but a read are refused
    for query in [
        "INSERT INTO _superusers (id) VALUES ('x')",
        "TRUNCATE _superusers",
        "SET search_path = public",
        "COMMIT",
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/sql", Some(sql(query))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{query}: {res}");
        assert!(
            res["message"]
                .as_str()
                .unwrap()
                .contains("--sql-console-writes"),
            "{res}"
        );
    }
    // a read can't end its transaction and write after it
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql("SELECT 1; COMMIT; DELETE FROM _superusers")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    assert!(
        res["message"].as_str().unwrap().contains("one statement"),
        "{res}"
    );
    // nor write from inside a read
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql(
            "WITH x AS (DELETE FROM _slonbase.params RETURNING 1) SELECT count(*) FROM x",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");
    assert!(
        res["message"].as_str().unwrap().contains("read-only"),
        "{res}"
    );
    let (_, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql("SELECT count(*) FROM _superusers")),
    )
    .await;
    assert_eq!(res["rows"][0][0], "1");

    // errors say where
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql("SELECT *\nFROM nope")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = res["message"].as_str().unwrap();
    assert!(message.starts_with("Failed to execute query."), "{message}");
    assert!(message.contains("line 2, column 6"), "{message}");
    assert_eq!(res["data"]["line"], 2);
    let (status, _) = request(&app, "POST", "/api/sql", &[], Some(sql("SELECT 1"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    drop(app);

    // with writes: statements and scripts commit, and nothing a script sets outlives it
    let (_dir3, config) = temp_config();
    std::fs::write(
        &config,
        "[server]\nsql_console = true\nsql_console_writes = true\n",
    )
    .unwrap();
    let app = new_app(&config, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    let (_, res) = admin(&app, &token, "GET", "/api/sql", None).await;
    assert_eq!(res["writes"], true);
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql("CREATE TABLE public.console_test (n int); INSERT INTO public.console_test VALUES (1), (2)")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["affectedRows"], 2);
    assert_eq!(res["readOnly"], false);
    let (_, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql("SELECT sum(n) FROM public.console_test")),
    )
    .await;
    assert_eq!(res["rows"][0][0], "3");
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql("WITH d AS (DELETE FROM public.console_test WHERE n = 1 RETURNING n) SELECT count(*) FROM d")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["rows"][0][0], "1");
    assert_eq!(res["readOnly"], false);
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(sql("SET search_path = public")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for _ in 0..4 {
        let (status, res) = admin(
            &app,
            &token,
            "GET",
            "/api/collections/_superusers/records",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    drop((first, app));
    tdb.drop_db().await;
}

#[tokio::test]
async fn import_and_truncate() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;

    let (status, _) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "old_stuff", "fields": [{ "name": "n", "type": "number" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, exported) = admin(&app, &token, "GET", "/api/collections?perPage=100", None).await;
    let mut collections: Vec<Value> = exported["items"].as_array().unwrap().clone();

    // new collections referencing each other, an update, and the rest deleted
    collections.retain(|c| c["system"] == true);
    collections.push(json!({
        "id": "pbc_authors00001", "name": "authors", "type": "base",
        "fields": [{ "name": "name", "type": "text" }], "listRule": "",
    }));
    collections.push(json!({
        "name": "books", "type": "base",
        "fields": [
            { "name": "title", "type": "text", "required": true },
            { "name": "author", "type": "relation", "collectionId": "pbc_authors00001", "maxSelect": 1 },
            { "name": "cover", "type": "file" },
        ],
    }));
    let (status, res) = admin(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": collections, "deleteMissing": true })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, list) = admin(&app, &token, "GET", "/api/collections?perPage=100", None).await;
    let names: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"books") && names.contains(&"authors"),
        "{names:?}"
    );
    assert!(!names.contains(&"old_stuff"), "deleted: {names:?}");
    assert!(names.contains(&"_superusers"));

    // an invalid import changes nothing
    let (status, res) = admin(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [
            { "name": "valid_one", "type": "base" },
            { "name": "broken", "type": "base", "fields": [{ "name": "x", "type": "relation", "collectionId": "missing" }] },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res.pointer("/data/collections/1/fields").is_some(), "{res}");
    let (status, _) = admin(&app, &token, "GET", "/api/collections/valid_one", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // truncate deletes the records with their files
    let (_, author) = admin(
        &app,
        &token,
        "POST",
        "/api/collections/authors/records",
        Some(json!({ "name": "Ann" })),
    )
    .await;
    let (content_type, body) = multipart(
        &[
            ("title", "First"),
            ("author", author["id"].as_str().unwrap()),
        ],
        &[("cover", "c.txt", b"hello")],
    );
    let auth = format!("Bearer {token}");
    let (status, _, created) = raw_request(
        &app,
        "POST",
        "/api/collections/books/records",
        &[
            ("content-type", content_type.as_str()),
            ("authorization", auth.as_str()),
        ],
        body,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&created)
    );
    let book: Value = serde_json::from_slice(&created).unwrap();
    let book_dir = dir
        .path()
        .join("storage")
        .join(book["collectionId"].as_str().unwrap())
        .join(book["id"].as_str().unwrap());
    assert!(book_dir.exists());

    let (status, _) = request(&app, "DELETE", "/api/collections/books/truncate", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = admin(
        &app,
        &token,
        "DELETE",
        "/api/collections/books/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, books) = admin(&app, &token, "GET", "/api/collections/books/records", None).await;
    assert_eq!(books["totalItems"], 0);
    assert!(!book_dir.exists(), "files deleted");
    let (status, _) = admin(
        &app,
        &token,
        "DELETE",
        "/api/collections/_superusers/truncate",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    drop(app);
    tdb.drop_db().await;
}

/// `server.sql_console_role`: the console's statements run as that role, with its privileges.
#[tokio::test]
async fn sql_console_runs_as_its_role() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (_first, token, _dir) = ready_app(&tdb).await;
    let role = format!(
        "console_{}",
        tdb.url
            .rsplit('/')
            .next()
            .unwrap_or("x")
            .split('?')
            .next()
            .unwrap_or("x")
    );
    let role = role.replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_");
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(&format!(
            "CREATE ROLE {role} NOLOGIN; GRANT {role} TO CURRENT_USER;
             GRANT USAGE ON SCHEMA slonbase TO {role};"
        ))
        .await
        .unwrap();
    // a view written before the role was set, reading what the role can't, and a table the role
    // is given
    let (_dir1, config) = temp_config();
    std::fs::write(&config, "[server]\nsql_console = true\n").unwrap();
    let before = new_app(&config, Some(tdb.url.clone()));
    before.bootstrap().await.unwrap();
    let (status, res) = admin(
        &before,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "legacy", "type": "view", "viewQuery": "SELECT id, email FROM _superusers" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(
        &before,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    client
        .batch_execute(&format!(
            "GRANT SELECT ON slonbase.posts TO {role};
             ALTER DEFAULT PRIVILEGES IN SCHEMA slonbase GRANT SELECT ON TABLES TO {role};"
        ))
        .await
        .unwrap();
    drop(before);

    let (_dir2, config) = temp_config();
    std::fs::write(
        &config,
        format!("[server]\nsql_console = true\nsql_console_role = \"{role}\"\n"),
    )
    .unwrap();
    let app = new_app(&config, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();

    // a view's query is SQL a superuser writes, as the console's is: trying it, saving it and
    // importing it read only what the role may
    let secret = "SELECT id, email FROM _superusers";
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections/meta/dry-run-view",
        Some(json!({ "query": secret })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "dry run: {res}");
    assert!(res.to_string().contains("permission denied"), "{res}");
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "secrets", "type": "view", "viewQuery": secret })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "create: {res}");
    assert!(res.to_string().contains("permission denied"), "{res}");
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/legacy",
        Some(json!({ "viewQuery": "SELECT id, email, created FROM _superusers" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "change: {res}");
    let (status, res) = admin(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [
            { "name": "imported", "type": "view", "viewQuery": secret }
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "import: {res}");
    assert!(res.to_string().contains("permission denied"), "{res}");
    for name in ["secrets", "imported"] {
        let (status, _) = admin(
            &app,
            &token,
            "GET",
            &format!("/api/collections/{name}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name} was saved");
    }
    // what the role may read works, tried and saved
    let allowed = "SELECT id, title FROM posts";
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections/meta/dry-run-view",
        Some(json!({ "query": allowed })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "dry run: {res}");
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "titles", "type": "view", "viewQuery": allowed })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create: {res}");
    // an import of a table and a view over it: the view's query is run as the role once the table
    // exists (the role reads new tables, by default privileges)
    let (status, res) = admin(
        &app,
        &token,
        "PUT",
        "/api/collections/import",
        Some(json!({ "collections": [
            { "name": "articles", "fields": [{ "name": "title", "type": "text" }] },
            { "name": "article_titles", "type": "view", "viewQuery": "SELECT id, title FROM articles" }
        ] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "import a table and its view: {res}"
    );
    // and a view written before keeps working: its rules change without its query being run as
    // the role
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/legacy",
        Some(json!({ "listRule": null, "viewQuery": secret })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rules of an older view: {res}");

    // it runs as the role
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(json!({ "query": "SELECT current_user" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["rows"][0][0], role);
    // and has only its privileges: no SELECT was granted on the tables
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        Some(json!({ "query": "SELECT email FROM _superusers" })),
    )
    .await;
    assert!(!status.is_success(), "{status}: {res}");
    assert!(res.to_string().contains("permission denied"), "{res}");

    drop(client);
    tdb.drop_db().await;
    admin_exec(
        &std::env::var("SLONBASE_TEST_DATABASE_URL").unwrap(),
        &format!("DROP ROLE IF EXISTS {role}"),
    )
    .await;
}

/// `server.sql_console_url`: the console runs on a login of its own, which a statement can't
/// leave (`SET ROLE`, `RESET ROLE` and `set_config('role', ...)` change nothing about it).
#[tokio::test]
async fn sql_console_cannot_leave_its_login() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (_first, token, _dir) = ready_app(&tdb).await;
    let login = "console_login_test";
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(&format!(
            "DROP ROLE IF EXISTS {login};
             CREATE ROLE {login} LOGIN PASSWORD 'console-pw-1';
             GRANT USAGE ON SCHEMA slonbase TO {login};"
        ))
        .await
        .unwrap();
    let (_dir0, config) = temp_config();
    std::fs::write(&config, "[server]\nsql_console = true\n").unwrap();
    let before = new_app(&config, Some(tdb.url.clone()));
    before.bootstrap().await.unwrap();
    let (status, res) = admin(
        &before,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    client
        .batch_execute(&format!("GRANT SELECT ON slonbase.posts TO {login};"))
        .await
        .unwrap();
    drop(before);

    // the test URL with the console login's credentials (whatever its own user and password)
    let console_url = {
        let (scheme, rest) = tdb.url.split_once("://").unwrap();
        let rest = rest.split_once('@').map(|(_, host)| host).unwrap_or(rest);
        format!("{scheme}://{login}:console-pw-1@{rest}")
    };
    let (_dir1, config) = temp_config();
    std::fs::write(
        &config,
        format!("[server]\nsql_console = true\nsql_console_writes = true\nsql_console_url = \"{console_url}\"\n"),
    )
    .unwrap();
    let app = new_app(&config, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    let sql = |query: &str| Some(json!({ "query": query }));

    // what the login may read works
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/sql",
        sql("SELECT count(*) FROM posts"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // and what it may not stays out of reach, whatever the statement does with roles
    for query in [
        "SELECT count(*) FROM _superusers",
        "RESET ROLE; SELECT count(*) FROM _superusers",
        "SET ROLE NONE; SELECT count(*) FROM _superusers",
        "SELECT set_config('role', 'none', true), (SELECT count(*) FROM _superusers)",
    ] {
        let (status, res) = admin(&app, &token, "POST", "/api/sql", sql(query)).await;
        assert!(!status.is_success(), "{query}: {res}");
        assert!(
            res.to_string().contains("permission denied"),
            "{query}: {res}"
        );
    }
    // a view's query is tried and saved on the login too
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections/meta/dry-run-view",
        Some(json!({ "query": "SELECT id, email FROM _superusers" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res.to_string().contains("permission denied"), "{res}");
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections/meta/dry-run-view",
        Some(json!({ "query": "SELECT id, title FROM posts" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "secrets", "type": "view", "viewQuery": "SELECT id, email FROM _superusers" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    drop(app);
    client
        .batch_execute(&format!(
            "REVOKE ALL ON slonbase.posts FROM {login}; REVOKE ALL ON SCHEMA slonbase FROM {login};"
        ))
        .await
        .unwrap();
    tdb.drop_db().await;
    let _ = client
        .batch_execute(&format!("DROP ROLE IF EXISTS {login}"))
        .await;
}

/// A malformed `server.sql_console_url` stops startup, like a malformed `database.url`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_console_url_stops_startup() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (_dir, config) = temp_config();
    std::fs::write(
        &config,
        "[server]\nsql_console = true\nsql_console_url = \"postgres://u:pw@127.0.0.1:notaport/db\"\n",
    )
    .unwrap();
    let app = new_app(&config, Some(tdb.url.clone()));
    let err = tokio::time::timeout(std::time::Duration::from_secs(10), app.bootstrap())
        .await
        .expect("bootstrap returns instead of retrying")
        .expect_err("a malformed console URL is a configuration error");
    let message = format!("{err:#}");
    assert!(message.contains("sql_console_url"), "{message}");
    assert!(!message.contains("pw"), "the password stays out: {message}");
    drop(app);
    tdb.drop_db().await;
}
