//! Projects: each in its own database, served under /p/{name}/. See `setup_flow.rs` for how
//! to point the tests at a database.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

const PROJECT_EMAIL: &str = "owner@example.com";
const PROJECT_PASSWORD: &str = "project-password-1";

async fn eventually(mut check: impl AsyncFnMut() -> bool) -> bool {
    for _ in 0..250 {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    false
}

async fn database_exists(tdb: &TestDb, name: &str) -> bool {
    let (client, conn) = tokio_postgres::connect(&tdb.admin_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    client
        .query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&name])
        .await
        .unwrap()
        .is_some()
}

async fn sign_in(
    app: &Arc<App>,
    prefix: &str,
    email: &str,
    password: &str,
) -> (StatusCode, String) {
    let (status, body) = request(
        app,
        "POST",
        &format!("{prefix}/api/collections/_superusers/auth-with-password"),
        &[],
        Some(json!({ "identity": email, "password": password })),
    )
    .await;
    (
        status,
        body["token"].as_str().unwrap_or_default().to_string(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projects_are_separate_installations() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let database = format!("{}_blog", tdb.name);

    // only superusers of the main installation manage projects
    let (status, _) = request(&app, "GET", "/api/projects", &[], None).await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED,
        "{status}"
    );
    let (status, list) = request(&app, "GET", "/api/projects", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"], json!([]));

    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({ "name": "Not Valid", "superuserEmail": "x", "superuserPassword": "1" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for field in ["name", "superuserEmail", "superuserPassword"] {
        assert!(res["data"][field].is_object(), "{field}: {res}");
    }

    let (status, project) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "blog", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{project}");
    assert_eq!(project["status"], "ready", "{project}");
    assert_eq!(project["database"], database.as_str());
    assert_eq!(project["path"], "/p/blog/");
    assert!(database_exists(&tdb, &database).await);

    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "blog", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(res["data"]["name"].is_object(), "{res}");

    // each installation has its own branding and images (a project is named after itself)
    let (_, ctx_body) = {
        let (s, _, b) = raw_request(&app, "GET", "/p/blog/_/context.js", &[], vec![]).await;
        (s, b)
    };
    assert!(
        String::from_utf8(ctx_body)
            .unwrap()
            .contains(r#""appName":"blog""#)
    );
    let (_, project_token) = sign_in(&app, "/p/blog", PROJECT_EMAIL, PROJECT_PASSWORD).await;
    let project_auth = format!("Bearer {project_token}");
    let (content_type, body) = multipart(
        &[],
        &[(
            "file",
            "blog.svg",
            &br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#[..],
        )],
    );
    let (status, _, uploaded) = raw_request(
        &app,
        "POST",
        "/p/blog/api/branding/assets",
        &[
            ("content-type", content_type.as_str()),
            ("authorization", project_auth.as_str()),
        ],
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let asset: serde_json::Value = serde_json::from_slice(&uploaded).unwrap();
    let asset_id = asset["id"].as_str().unwrap();
    let (status, res) = request(
        &app,
        "PATCH",
        "/p/blog/api/settings",
        &[("authorization", project_auth.as_str())],
        Some(json!({ "meta": { "appName": "The Blog", "accentColor": "rose", "logo": asset_id } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, main_assets) = request(&app, "GET", "/api/branding/assets", &admin, None).await;
    assert_eq!(main_assets, json!([]), "the main installation has none");
    let context_of = |body: Vec<u8>| -> serde_json::Value {
        let text = String::from_utf8(body).unwrap();
        serde_json::from_str(
            text.trim()
                .trim_start_matches("window.SLONBASE_CONTEXT = ")
                .trim_end_matches(';'),
        )
        .unwrap()
    };
    let (_, _, body) = raw_request(&app, "GET", "/p/blog/_/context.js", &[], vec![]).await;
    let ctx = context_of(body);
    assert_eq!(ctx["branding"]["appName"], "The Blog");
    assert_eq!(ctx["branding"]["accent"], "rose");
    assert_eq!(
        ctx["branding"]["logo"],
        format!("/p/blog/api/branding/assets/{asset_id}")
    );
    let (status, _, _) = raw_request(
        &app,
        "GET",
        &format!("/p/blog/api/branding/assets/{asset_id}"),
        &[],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = raw_request(
        &app,
        "GET",
        &format!("/api/branding/assets/{asset_id}"),
        &[],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not the main installation's");
    let (_, _, body) = raw_request(&app, "GET", "/_/context.js", &[], vec![]).await;
    assert_eq!(context_of(body)["branding"]["appName"], "slonbase");

    // routing
    let (status, health) = request(&app, "GET", "/p/blog/api/health", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{health}");
    let (status, headers, _) = raw_request(&app, "GET", "/p/blog?x=1", &[], vec![]).await;
    assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(headers["location"], "/p/blog/?x=1");
    let (status, headers, _) = raw_request(&app, "GET", "/p/blog/", &[], vec![]).await;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(headers["location"], "./_/");
    let (status, _, page) = raw_request(&app, "GET", "/p/blog/_/", &[], vec![]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&page).contains("slonbase"));
    let (status, _) = request(&app, "GET", "/p/nope/api/health", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // projects don't host projects
    let (status, _) = request(&app, "GET", "/p/blog/p/blog/api/health", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // separate superusers: the main installation's token means nothing in the project
    let (status, _) = request(&app, "GET", "/p/blog/api/collections", &admin, None).await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED,
        "{status}"
    );
    let (status, _) = sign_in(&app, "/p/blog", ADMIN_EMAIL, ADMIN_PASSWORD).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, owner) = sign_in(&app, "/p/blog", PROJECT_EMAIL, PROJECT_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = sign_in(&app, "", PROJECT_EMAIL, PROJECT_PASSWORD).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "project superusers can't sign in to the main installation"
    );
    let owner_bearer = format!("Bearer {owner}");
    let owner_auth = [("authorization", owner_bearer.as_str())];
    let (status, _) = request(&app, "GET", "/api/projects", &owner_auth, None).await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED,
        "{status}"
    );

    // separate data
    let (status, res) = request(
        &app,
        "POST",
        "/p/blog/api/collections",
        &owner_auth,
        Some(json!({
            "name": "posts", "listRule": "", "createRule": "",
            "fields": [{ "name": "title", "type": "text" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, post) = request(
        &app,
        "POST",
        "/p/blog/api/collections/posts/records",
        &[],
        Some(json!({ "title": "Hello from the blog" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{post}");
    let (status, _) = request(&app, "GET", "/api/collections/posts", &admin, None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the main installation has no posts"
    );
    let (_, settings) = request(&app, "GET", "/p/blog/api/settings", &owner_auth, None).await;
    // named after the project when created (renamed above)
    assert_eq!(settings["meta"]["appName"], "The Blog");
    assert!(
        settings["meta"]["appURL"]
            .as_str()
            .unwrap()
            .ends_with("/p/blog"),
        "{settings}"
    );

    // another instance on the same database serves the project too
    let (_dir2, config2) = temp_config();
    let app2 = new_app(&config2, Some(tdb.url.clone()));
    app2.bootstrap().await.unwrap();
    assert!(
        eventually(async || {
            request(
                &app2,
                "GET",
                "/p/blog/api/collections/posts/records",
                &[],
                None,
            )
            .await
            .1["totalItems"]
                == 1
        })
        .await,
        "the second instance loaded the project"
    );

    // restarting it restarts it there too
    let there = app2.projects().get("blog").unwrap();
    let (status, res) = request(&app, "POST", "/api/projects/blog/restart", &admin, None).await;
    assert!(status.is_success(), "{res}");
    assert!(
        eventually(async || {
            app2.projects()
                .get("blog")
                .is_some_and(|now| !std::sync::Arc::ptr_eq(&now, &there))
        })
        .await,
        "the second instance restarted the project"
    );

    // deleting needs the name repeated, then stops the project everywhere
    let (status, _) = request(&app, "DELETE", "/api/projects/blog", &admin, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, deleted) = request(
        &app,
        "DELETE",
        "/api/projects/blog?confirm=blog",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    // backed up first, kept with the project's files
    let backup = std::path::PathBuf::from(deleted["backup"].as_str().unwrap());
    assert!(backup.is_file(), "{deleted}");
    assert!(
        backup.starts_with(deleted["files"].as_str().unwrap()),
        "{deleted}"
    );
    assert!(
        backup.to_string_lossy().contains("blog.deleted-"),
        "{deleted}"
    );
    let (status, _) = request(&app, "GET", "/p/blog/api/health", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        !database_exists(&tdb, &database).await,
        "the database was dropped"
    );
    assert!(
        eventually(
            async || request(&app2, "GET", "/p/blog/api/health", &[], None)
                .await
                .0
                == StatusCode::NOT_FOUND
        )
        .await,
        "the second instance stopped the project"
    );
    let (_, list) = request(&app, "GET", "/api/projects", &admin, None).await;
    assert_eq!(list["items"], json!([]));

    // without a backup
    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "scratch", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, deleted) = request(
        &app,
        "DELETE",
        "/api/projects/scratch?confirm=scratch&backup=false",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert!(deleted["backup"].is_null(), "{deleted}");
    assert!(!database_exists(&tdb, &format!("{}_scratch", tdb.name)).await);

    drop(app2);
    drop(app);
    tdb.drop_db().await;
}

/// The `project` commands, and `--project` for the other commands, through the binary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_commands() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_slonbase"))
            .args(args)
            .arg("--config")
            .arg(dir.path().join("slonbase.toml"))
            .arg("--projects-path")
            .arg(dir.path().join("projects"))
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

    let (ok, out) = run(&[
        "setup",
        "--email",
        ADMIN_EMAIL,
        "--password",
        ADMIN_PASSWORD,
    ]);
    assert!(ok, "{out}");
    let (ok, out) = run(&["project", "list"]);
    assert!(ok && out.contains("No projects yet"), "{out}");
    let (ok, out) = run(&[
        "project",
        "create",
        "Bad Name",
        "--email",
        PROJECT_EMAIL,
        "--password",
        PROJECT_PASSWORD,
    ]);
    assert!(!ok && out.contains("name:"), "{out}");
    let (ok, out) = run(&[
        "project",
        "create",
        "shop",
        "--email",
        PROJECT_EMAIL,
        "--password",
        PROJECT_PASSWORD,
    ]);
    assert!(ok && out.contains("Created project shop"), "{out}");
    let (ok, out) = run(&["project", "list"]);
    assert!(
        ok && out.contains("/p/shop/") && out.contains(&format!("{}_shop", tdb.name)),
        "{out}"
    );

    // the other commands work on a project with --project
    let (ok, out) = run(&[
        "superuser",
        "upsert",
        "second@example.com",
        "second-password-1",
        "--project",
        "shop",
    ]);
    assert!(ok, "{out}");
    let (ok, out) = run(&[
        "superuser",
        "otp",
        "second@example.com",
        "--project",
        "nope",
    ]);
    assert!(!ok && out.contains("no project named"), "{out}");

    // a server picks the project up, and the new superuser signs in to it, not to the main one
    let (_dir2, config) = temp_config();
    let app = new_app(&config, Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    let mut signed_in = false;
    for _ in 0..150 {
        let (status, _) = request(
            &app,
            "POST",
            "/p/shop/api/collections/_superusers/auth-with-password",
            &[],
            Some(json!({ "identity": "second@example.com", "password": "second-password-1" })),
        )
        .await;
        if status == StatusCode::OK {
            signed_in = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(signed_in);
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": "second@example.com", "password": "second-password-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (ok, out) = run(&["project", "delete", "shop", "--confirm", "shp"]);
    assert!(!ok && out.contains("didn't match"), "{out}");
    let (ok, out) = run(&["project", "delete", "shop", "--confirm", "shop"]);
    assert!(
        ok && out.contains("Deleted project shop") && out.contains("Backup: "),
        "{out}"
    );
    assert!(!database_exists(&tdb, &format!("{}_shop", tdb.name)).await);
    assert!(
        eventually(
            async || request(&app, "GET", "/p/shop/api/health", &[], None)
                .await
                .0
                == StatusCode::NOT_FOUND
        )
        .await,
        "the running server stopped the project"
    );

    drop(app);
    tdb.drop_db().await;
}

/// Host names route to a project, and the dashboard learns where it's served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_names() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    for name in ["shop", "blog"] {
        let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(json!({
            "name": name, "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        }))).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }

    let (status, res) = request(
        &app,
        "PATCH",
        "/api/projects/shop",
        &admin,
        Some(json!({ "hosts": ["not a host"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["data"]["hosts"].is_object(), "{res}");
    let (status, _) = request(
        &app,
        "PATCH",
        "/api/projects/shop",
        &[],
        Some(json!({ "hosts": ["shop.test"] })),
    )
    .await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED,
        "{status}"
    );
    let (status, shop) = request(
        &app,
        "PATCH",
        "/api/projects/shop",
        &admin,
        Some(json!({
            "hosts": ["Shop.Example.com:443", "shop.example.com", "www.shop.test."],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shop}");
    assert_eq!(shop["hosts"], json!(["shop.example.com", "www.shop.test"]));
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/projects/blog",
        &admin,
        Some(json!({ "hosts": ["shop.example.com"] })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "another project has it: {res}"
    );
    // the main installation's own host names stay its own: its app URL, and the host this
    // request came to (a project on those would shadow the dashboard and the API)
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/projects/blog",
        &admin,
        Some(json!({ "hosts": ["LocalHost:8090"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "the app URL's host: {res}");
    assert!(res["data"]["hosts"].is_object(), "{res}");
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/projects/blog",
        &[admin[0], ("host", "main.example.com")],
        Some(json!({ "hosts": ["blog.example.com", "Main.Example.com"] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "the request's host: {res}");

    // the project answers on its host name, at the root path
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[("host", "shop.example.com")],
        Some(json!({ "identity": PROJECT_EMAIL, "password": PROJECT_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, _) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[("host", "localhost:8090")],
        Some(json!({ "identity": PROJECT_EMAIL, "password": PROJECT_PASSWORD })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "other hosts reach the main installation"
    );
    let (status, res) = request(
        &app,
        "GET",
        "/api/projects",
        &[
            ("host", "www.shop.test"),
            ("authorization", bearer.as_str()),
        ],
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the project has no projects API: {res}"
    );

    // the dashboard's context
    let context = |host: &'static str, path: &'static str| {
        let app = app.clone();
        async move {
            let (status, headers, body) =
                raw_request(&app, "GET", path, &[("host", host)], vec![]).await;
            assert_eq!(status, StatusCode::OK);
            assert!(
                headers["content-type"]
                    .to_str()
                    .unwrap()
                    .starts_with("text/javascript")
            );
            let body = String::from_utf8(body).unwrap();
            let json = body
                .trim()
                .trim_start_matches("window.SLONBASE_CONTEXT = ")
                .trim_end_matches(';');
            let mut ctx = serde_json::from_str::<serde_json::Value>(json).unwrap();
            // each installation's branding (see tests/branding.rs), here its name
            let branding = ctx.as_object_mut().unwrap().remove("branding").unwrap();
            assert!(branding["appName"].is_string(), "{branding}");
            ctx
        }
    };
    let main = context("localhost", "/_/context.js").await;
    assert_eq!(main, json!({ "project": null, "base": "", "main": "/_/" }));
    let by_path = context("localhost", "/p/blog/_/context.js").await;
    assert_eq!(
        by_path,
        json!({ "project": "blog", "base": "/p/blog", "main": "/_/" })
    );
    let by_host = context("shop.example.com", "/_/context.js").await;
    assert_eq!(by_host["project"], "shop");
    assert_eq!(by_host["base"], "");
    assert!(
        by_host["main"].as_str().unwrap().ends_with("/_/"),
        "{by_host}"
    );

    // another instance routes the host names too
    let (_dir2, config2) = temp_config();
    let app2 = new_app(&config2, Some(tdb.url.clone()));
    app2.bootstrap().await.unwrap();
    assert!(
        eventually(async || request(
            &app2,
            "GET",
            "/_/context.js",
            &[("host", "www.shop.test")],
            None
        )
        .await
        .0 == StatusCode::OK
            && raw_request(
                &app2,
                "GET",
                "/_/context.js",
                &[("host", "www.shop.test")],
                vec![]
            )
            .await
            .2
            .windows(6)
            .any(|w| w == b"\"shop\""))
        .await
    );

    // removing them
    let (status, shop) = request(
        &app,
        "PATCH",
        "/api/projects/shop",
        &admin,
        Some(json!({ "hosts": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shop}");
    let by_host = context("shop.example.com", "/_/context.js").await;
    assert_eq!(by_host["project"], json!(null));

    drop(app2);
    for name in ["shop", "blog"] {
        request(
            &app,
            "DELETE",
            &format!("/api/projects/{name}?confirm={name}&backup=false"),
            &admin,
            None,
        )
        .await;
    }
    drop(app);
    tdb.drop_db().await;
}

/// A project with a role of its own, created by a main role that isn't a superuser.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_role() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // the main installation's role: CREATEDB and CREATEROLE, no superuser
    let main_role = format!("{}_main", tdb.name);
    admin_exec(
        &tdb.admin_url,
        &format!(
            "CREATE ROLE {main_role} LOGIN PASSWORD 'main-role-password' CREATEDB CREATEROLE;
         ALTER DATABASE {} OWNER TO {main_role};",
            tdb.name
        ),
    )
    .await;
    // a server set to hash new passwords with MD5 keeps a SCRAM-SHA-256 verifier as it is sent,
    // so what the project's role ends up with shows what slonbase sent
    admin_exec(
        &tdb.admin_url,
        &format!("ALTER ROLE {main_role} SET password_encryption = 'md5';"),
    )
    .await;
    let main_url = {
        let (scheme, rest) = tdb.url.split_once("://").unwrap();
        let rest = rest.split_once('@').map(|(_, host)| host).unwrap_or(rest);
        format!("{scheme}://{main_role}:main-role-password@{rest}")
    };
    let (dir, config) = temp_config();
    let app = new_app(&config, Some(main_url.clone()));
    app.bootstrap().await.unwrap();
    let (status, body) = call(
        &app,
        "POST",
        "/api/setup/complete",
        Some(app.setup_token()),
        Some(json!({ "email": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, auth) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    let bearer = format!("Bearer {}", auth["token"].as_str().unwrap());
    let admin = [("authorization", bearer.as_str())];

    let (status, project) = request(&app, "POST", "/api/projects", &admin, Some(json!({
        "name": "vault", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD, "ownRole": true,
    }))).await;
    assert_eq!(status, StatusCode::OK, "{project}");
    let database = format!("{}_vault", tdb.name);
    assert_eq!(project["role"], database.as_str());

    // the role owns the database and its tables; other roles can't connect
    let (client, conn) = tokio_postgres::connect(&tdb.admin_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let row = client
        .query_one(
            "SELECT pg_get_userbyid(datdba), has_database_privilege('public', datname, 'CONNECT')
         FROM pg_database WHERE datname = $1",
            &[&database],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), database);
    assert!(!row.get::<_, bool>(1), "PUBLIC can't connect");
    let stored: String = client
        .query_one(
            "SELECT rolpassword FROM pg_authid WHERE rolname = $1",
            &[&database],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        stored.starts_with("SCRAM-SHA-256$"),
        "slonbase sends a verifier, not the password"
    );
    let other = format!("{}_other", tdb.name);
    admin_exec(
        &tdb.admin_url,
        &format!("CREATE ROLE {other} LOGIN PASSWORD 'other-password'"),
    )
    .await;
    let other_url = {
        let (scheme, rest) = tdb.url.split_once("://").unwrap();
        let rest = rest.split_once('@').map(|(_, host)| host).unwrap_or(rest);
        let rest = rest.replacen(&tdb.name, &database, 1);
        format!("{scheme}://{other}:other-password@{rest}")
    };
    assert!(
        tokio_postgres::connect(&other_url, tokio_postgres::NoTls)
            .await
            .is_err(),
        "another role is refused"
    );

    // the project works, with tables owned by its role
    let (_, owner) = request(
        &app,
        "POST",
        "/p/vault/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": PROJECT_EMAIL, "password": PROJECT_PASSWORD })),
    )
    .await;
    let owner_bearer = format!("Bearer {}", owner["token"].as_str().unwrap());
    let (status, res) = request(&app, "POST", "/p/vault/api/collections", &[("authorization", owner_bearer.as_str())],
        Some(json!({ "name": "secrets", "createRule": "", "fields": [{ "name": "v", "type": "text" }] }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, _) = request(
        &app,
        "POST",
        "/p/vault/api/collections/secrets/records",
        &[],
        Some(json!({ "v": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // deleting drops the role too (after a backup made with it)
    let (status, deleted) = request(
        &app,
        "DELETE",
        "/api/projects/vault?confirm=vault",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert!(deleted["backup"].is_string(), "{deleted}");
    let roles = client
        .query_one(
            "SELECT count(*) FROM pg_roles WHERE rolname = $1",
            &[&database],
        )
        .await
        .unwrap();
    assert_eq!(roles.get::<_, i64>(0), 0, "the role was dropped");
    assert!(!database_exists(&tdb, &database).await);

    drop(app);
    drop(dir);
    let admin_url = tdb.admin_url.clone();
    tdb.drop_db().await;
    admin_exec(
        &admin_url,
        &format!("DROP ROLE IF EXISTS {other}; DROP ROLE IF EXISTS {main_role};"),
    )
    .await;
}

/// Changing a project's hook files restarts that project, not the server.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_hooks_reload() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(json!({
        "name": "hooked", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
    }))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, _) = request(&app, "GET", "/p/hooked/api/hello", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let hooks = dir.path().join("projects").join("hooked").join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let write = |version: u32| {
        std::fs::write(
            hooks.join("main.pb.js"),
            format!(
                "routerAdd('GET', '/api/hello', (e) => e.json(200, {{ version: {version} }}));"
            ),
        )
        .unwrap()
    };
    write(1);
    assert!(
        eventually(
            async || request(&app, "GET", "/p/hooked/api/hello", &[], None)
                .await
                .1["version"]
                == 1
        )
        .await,
        "the project restarted with its new hook"
    );
    write(2);
    assert!(
        eventually(
            async || request(&app, "GET", "/p/hooked/api/hello", &[], None)
                .await
                .1["version"]
                == 2
        )
        .await,
        "and again"
    );
    let (status, _) = request(&app, "GET", "/api/hello", &[], None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the main installation doesn't have the route"
    );

    request(
        &app,
        "DELETE",
        "/api/projects/hooked?confirm=hooked&backup=false",
        &admin,
        None,
    )
    .await;
    drop(app);
    tdb.drop_db().await;
}

/// A project whose hooks can't be loaded isn't served without them: after a restart, when it
/// is created and when its routes clash, it stays unavailable, and the others keep working.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_with_broken_hooks_is_not_served() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let create = |name: &str| json!({ "name": name, "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD });
    let hooks_of = |name: &str| dir.path().join("projects").join(name).join("hooks");
    let write = |name: &str, source: &str| {
        std::fs::create_dir_all(hooks_of(name)).unwrap();
        std::fs::write(hooks_of(name).join("main.pb.js"), source).unwrap();
    };
    let guarded = "routerAdd('GET', '/api/hello', (e) => e.json(200, { hello: true }));";
    let broken = "routerAdd('GET', '/api/hello', (e) => {";

    // a project isn't created with hooks that don't load
    write("early", broken);
    let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(create("early"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["message"].as_str().unwrap().contains("main.pb.js"),
        "{res}"
    );
    write("early", guarded);
    let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(create("early"))).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    for name in ["broken", "twice", "taken"] {
        let (status, res) =
            request(&app, "POST", "/api/projects", &admin, Some(create(name))).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    drop(app);

    write("broken", broken);
    write("twice", &format!("{guarded}\n{guarded}"));
    write(
        "taken",
        "routerAdd('GET', '/api/health', (e) => e.noContent(204));",
    );
    let app = new_app(&dir.path().join("config.toml"), Some(tdb.url.clone()));
    app.bootstrap().await.unwrap();
    assert!(
        eventually(
            async || request(&app, "GET", "/p/early/api/hello", &[], None)
                .await
                .0
                == StatusCode::OK
        )
        .await,
        "the other project is served"
    );
    for name in ["broken", "twice", "taken"] {
        let (status, res) = request(&app, "GET", &format!("/p/{name}/api/health"), &[], None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{name}: {res}");
        let (status, res) = request(
            &app,
            "POST",
            &format!("/api/projects/{name}/restart"),
            &admin,
            None,
        )
        .await;
        assert!(status.is_success(), "{name}: {res}");
        let (status, res) = request(&app, "GET", &format!("/p/{name}/api/health"), &[], None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{name}: {res}");
    }

    // it can still be backed up and deleted
    let (status, res) = request(
        &app,
        "DELETE",
        "/api/projects/twice?confirm=twice",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // corrected, it starts with its hooks
    write("broken", guarded);
    assert!(
        eventually(
            async || request(&app, "GET", "/p/broken/api/hello", &[], None)
                .await
                .1["hello"]
                == true
        )
        .await,
        "the corrected project started"
    );

    for name in ["early", "broken", "taken"] {
        request(
            &app,
            "DELETE",
            &format!("/api/projects/{name}?confirm={name}&backup=false"),
            &admin,
            None,
        )
        .await;
    }
    drop(app);
    tdb.drop_db().await;
}

/// Takes a database's server for PostgreSQL 14 until it is dropped (only that database: the
/// tests run side by side). The switch exists in debug builds only.
#[cfg(debug_assertions)]
struct TooOld(String);

#[cfg(debug_assertions)]
impl TooOld {
    fn start(database: &str) -> Self {
        slonbase::db::TOO_OLD_FOR_TESTS
            .lock()
            .unwrap()
            .push(database.to_string());
        TooOld(database.to_string())
    }
}

#[cfg(debug_assertions)]
impl Drop for TooOld {
    fn drop(&mut self) {
        let mut list = slonbase::db::TOO_OLD_FOR_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        list.retain(|d| d != &self.0);
    }
}

// A database on a server slonbase doesn't support is refused with the version, as a problem
// with the URL, and nothing is started or written for it.
#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connecting_a_database_on_a_server_too_old_names_the_version() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let external = format!("{}_old", tdb.name);
    admin_exec(&tdb.admin_url, &format!("CREATE DATABASE {external}")).await;
    let external_url = with_database(&tdb.admin_url, &external);
    let too_old = TooOld::start(&external);

    let body = json!({
        "name": "old", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        "databaseUrl": external_url, "ownRole": false,
    });
    let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(
        res["data"]["databaseUrl"]["message"],
        "PostgreSQL 14.0 is not supported (15 or newer is required)",
        "{res}"
    );
    let (status, list) = request(&app, "GET", "/api/projects", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"], json!([]), "{list}");
    let schema = tokio_postgres::connect(&external_url, tokio_postgres::NoTls)
        .await
        .map(|(client, conn)| {
            tokio::spawn(conn);
            client
        })
        .unwrap()
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = '_slonbase')",
            &[],
        )
        .await
        .unwrap()
        .get::<_, bool>(0);
    assert!(!schema, "nothing is written to a refused database");

    drop(too_old);
    drop(app);
    admin_exec(
        &tdb.admin_url,
        &format!("DROP DATABASE {external} WITH (FORCE)"),
    )
    .await;
    tdb.drop_db().await;
}

// The main installation's command center: every installation's numbers, a project's settings
// and restart; and projects on databases slonbase didn't create (here on the same server, as
// one on another server would be, by URL).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn command_center_and_connected_databases() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let external = format!("{}_ext", tdb.name);
    admin_exec(&tdb.admin_url, &format!("CREATE DATABASE {external}")).await;
    let external_url = with_database(&tdb.admin_url, &external);
    let create = |name: &str, url: Option<&str>, own_role: bool| {
        json!({
            "name": name, "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
            "databaseUrl": url, "ownRole": own_role,
        })
    };

    // what a connected database can't be
    for (body, field) in [
        (create("ext", Some(&external_url), true), "ownRole"),
        (create("ext", Some(&tdb.url), false), "databaseUrl"),
        (create("ext", Some("not a url"), false), "databaseUrl"),
        (
            create("ext", Some("postgres://nobody@127.0.0.1:1/x"), false),
            "databaseUrl",
        ),
    ] {
        let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
        assert!(res["data"][field].is_object(), "{field}: {res}");
    }

    let (status, project) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(create("ext", Some(&external_url), false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{project}");
    assert_eq!(project["external"], true);
    assert_eq!(project["database"], external.as_str());
    assert!(
        project["server"].as_str().unwrap().contains(':'),
        "{project}"
    );
    assert!(
        !project.to_string().contains("postgres://"),
        "no URL, no password: {project}"
    );
    let (status, _) = request(&app, "GET", "/p/ext/api/health", &[], None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(create("ext2", Some(&external_url), false)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["data"]["databaseUrl"]["message"]
            .as_str()
            .unwrap()
            .contains("ext"),
        "{res}"
    );
    let (status, local) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(create("local", None, false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{local}");
    assert_eq!(local["external"], false);

    // the overview: the main installation first, then the projects
    let (status, _) = request(&app, "GET", "/api/projects/overview", &[], None).await;
    assert!(
        status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
        "{status}"
    );
    let (status, overview) = request(&app, "GET", "/api/projects/overview", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    let items = overview["items"].as_array().unwrap();
    let names: Vec<&str> = items.iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["main", "ext", "local"]);
    assert_eq!(items[0]["main"], true);
    for item in items {
        assert_eq!(item["status"], "ready", "{item}");
        assert_eq!(
            item["traffic"]["perMinute"].as_array().unwrap().len(),
            60,
            "{item}"
        );
        assert_eq!(
            item["traffic"]["perHour"].as_array().unwrap().len(),
            24,
            "{item}"
        );
        assert!(item["db"]["sizeBytes"].as_i64().unwrap() > 0, "{item}");
        assert!(item["server"].is_string(), "{item}");
    }
    assert_eq!(items[1]["external"], true);
    assert_eq!(items[1]["config"]["appName"], "ext");

    // a project's settings, from the main installation
    let (status, settings) = request(&app, "GET", "/api/projects/ext/settings", &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    assert_eq!(settings["meta"]["appName"], "ext");
    assert_eq!(settings["smtp"]["password"], "");
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/projects/ext/settings",
        &admin,
        Some(json!({ "meta": { "appName": "Shop" }, "backups": { "cron": "0 3 * * *", "cronMaxKeep": 7 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["meta"]["appName"], "Shop");
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/projects/ext/settings",
        &admin,
        Some(json!({ "backups": { "cron": "not a cron" } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (_, overview) = request(&app, "GET", "/api/projects/overview", &admin, None).await;
    assert_eq!(overview["items"][1]["config"]["appName"], "Shop");
    assert_eq!(overview["items"][1]["config"]["backupsCron"], "0 3 * * *");
    // and the project's own superusers see the change
    let (status, project_token) = sign_in(&app, "/p/ext", PROJECT_EMAIL, PROJECT_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let project_bearer = format!("Bearer {project_token}");
    let (_, own) = request(
        &app,
        "GET",
        "/p/ext/api/settings",
        &[("authorization", project_bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(own["meta"]["appName"], "Shop", "{own}");
    // a project has no command center of its own
    let (status, _) = request(
        &app,
        "GET",
        "/p/ext/api/projects/overview",
        &[("authorization", project_bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(&app, "GET", "/api/projects/nope/settings", &admin, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // restart
    let (status, _) = request(&app, "POST", "/api/projects/ext/restart", &admin, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        eventually(
            async || request(&app, "GET", "/p/ext/api/health", &[], None).await.0 == StatusCode::OK
        )
        .await
    );
    // and the old app's database listener is closed: one listener, the new app's
    let listeners = async || {
        let (client, conn) = tokio_postgres::connect(&tdb.admin_url, tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(conn);
        client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND query LIKE 'LISTEN %'",
                &[&external],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    // (within a second: on its own, it would notice only when it next wakes)
    let mut one = false;
    for _ in 0..20 {
        if listeners().await == 1 {
            one = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(one, "{}", listeners().await);

    // a second superuser of the connected installation, not an owner there
    let (status, member) = request(
        &app,
        "POST",
        "/p/ext/api/collections/_superusers/records",
        &[("authorization", project_bearer.as_str())],
        Some(json!({
            "email": "member@example.com", "password": PROJECT_PASSWORD,
            "passwordConfirm": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{member}");
    let (status, res) = request(
        &app,
        "PATCH",
        &format!("/p/ext/api/team/members/{}", member["id"].as_str().unwrap()),
        &[("authorization", project_bearer.as_str())],
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // deleting a project leaves a connected database as it is
    let (status, deleted) = request(
        &app,
        "DELETE",
        "/api/projects/ext?confirm=ext&backup=false",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert!(
        deleted["databaseKept"]
            .as_str()
            .unwrap()
            .starts_with(&external),
        "{deleted}"
    );
    assert!(database_exists(&tdb, &external).await);

    // connecting it again takes one of its own owners: a wrong password, someone else's
    // credentials and a superuser who isn't an owner there are all refused
    for (email, password) in [
        (PROJECT_EMAIL, "wrong-password-1"),
        ("nobody@example.com", PROJECT_PASSWORD),
        ("member@example.com", PROJECT_PASSWORD),
    ] {
        let (status, res) = request(
            &app,
            "POST",
            "/api/projects",
            &admin,
            Some(json!({
                "name": "again", "superuserEmail": email, "superuserPassword": password,
                "databaseUrl": external_url,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{email}: {res}");
        assert!(res["data"]["superuserEmail"].is_object(), "{email}: {res}");
        let (_, list) = request(&app, "GET", "/api/projects", &admin, None).await;
        assert!(!list.to_string().contains("\"again\""), "{email}: {list}");
    }
    let (status, again) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(create("again", Some(&external_url), false)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    let (status, _) = request(
        &app,
        "DELETE",
        "/api/projects/again?confirm=again&backup=false",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = request(
        &app,
        "DELETE",
        "/api/projects/local?confirm=local&backup=false",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!database_exists(&tdb, &format!("{}_local", tdb.name)).await);

    drop(app);
    admin_exec(
        &tdb.admin_url,
        &format!("DROP DATABASE IF EXISTS {external} WITH (FORCE)"),
    )
    .await;
    tdb.drop_db().await;
}

/// An installation whose settings are sealed (the server has an encryption key) is checked for
/// its owners like any other: someone who isn't one changes nothing in its database.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_non_owner_changes_nothing_in_an_encrypted_installation() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app_configured(&tdb, slonbase::Extensions::default(), |o| {
        o.encryption_key = Some("0123456789abcdef0123456789abcdef-test-key".to_string());
    })
    .await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let external = format!("{}_enc", tdb.name);
    admin_exec(&tdb.admin_url, &format!("CREATE DATABASE {external}")).await;
    let external_url = with_database(&tdb.admin_url, &external);
    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "enc", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
            "databaseUrl": external_url, "ownRole": false,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, project_token) = sign_in(&app, "/p/enc", PROJECT_EMAIL, PROJECT_PASSWORD).await;
    let project_bearer = format!("Bearer {project_token}");
    let (status, member) = request(
        &app,
        "POST",
        "/p/enc/api/collections/_superusers/records",
        &[("authorization", project_bearer.as_str())],
        Some(json!({
            "email": "member@example.com", "password": PROJECT_PASSWORD,
            "passwordConfirm": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{member}");
    let (status, res) = request(
        &app,
        "PATCH",
        &format!("/p/enc/api/team/members/{}", member["id"].as_str().unwrap()),
        &[("authorization", project_bearer.as_str())],
        Some(json!({ "role": "developer" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, _) = request(
        &app,
        "DELETE",
        "/api/projects/enc?confirm=enc&backup=false",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // the newest migration is taken out, to see whether a refused connection applies it again
    let (client, conn) = tokio_postgres::connect(&external_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    let newest = async || {
        client
            .query_one(
                "SELECT COALESCE(max(version), 0)::bigint FROM _slonbase.migrations",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    let before = newest().await;
    client
        .execute(
            "DELETE FROM _slonbase.migrations WHERE version = (SELECT max(version) FROM _slonbase.migrations)",
            &[],
        )
        .await
        .unwrap();
    let removed = newest().await;
    assert!(removed < before, "{removed} < {before}");

    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "again", "superuserEmail": "member@example.com",
            "superuserPassword": PROJECT_PASSWORD, "databaseUrl": external_url,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(res["data"]["superuserEmail"].is_object(), "{res}");
    assert_eq!(newest().await, removed, "nothing was migrated");

    // and an owner of it can connect it again, with the key reading its settings
    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "again", "superuserEmail": PROJECT_EMAIL,
            "superuserPassword": PROJECT_PASSWORD, "databaseUrl": external_url,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(newest().await, before, "and its migrations are applied");

    drop(app);
    drop(client);
    admin_exec(
        &tdb.admin_url,
        &format!("DROP DATABASE IF EXISTS {external} WITH (FORCE)"),
    )
    .await;
    tdb.drop_db().await;
}

/// `slonbase setup` takes the database URL from `SLONBASE_SETUP_DATABASE_URL` and saves it, as
/// `--database-url` does (the installer uses it so the password is not on the command line);
/// `SLONBASE_DATABASE_URL` is still not saved, and a blank value counts as unset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_database_url_from_the_environment() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let setup = |dir: &std::path::Path, var: &str, value: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_slonbase"))
            .args([
                "setup",
                "--email",
                ADMIN_EMAIL,
                "--password",
                ADMIN_PASSWORD,
            ])
            .arg("--config")
            .arg(dir.join("slonbase.toml"))
            .arg("--projects-path")
            .arg(dir.join("projects"))
            .env_remove("SLONBASE_DATABASE_URL")
            .env_remove("SLONBASE_SETUP_DATABASE_URL")
            .env(var, value)
            .env("RUST_LOG", "error")
            .output()
            .unwrap();
        (
            output.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    };

    // the setup variable is saved to the configuration file
    let saved = tempfile::tempdir().unwrap();
    let (ok, out) = setup(saved.path(), "SLONBASE_SETUP_DATABASE_URL", &tdb.url);
    assert!(ok, "{out}");
    let config = std::fs::read_to_string(saved.path().join("slonbase.toml")).unwrap();
    assert!(config.contains(&tdb.url), "{config}");

    // the ordinary variable is used but not written down
    let plain = tempfile::tempdir().unwrap();
    let (ok, out) = setup(plain.path(), "SLONBASE_DATABASE_URL", &tdb.url);
    assert!(ok, "{out}");
    let config = std::fs::read_to_string(plain.path().join("slonbase.toml")).unwrap_or_default();
    assert!(!config.contains(&tdb.url), "{config}");

    // a blank setup variable is ignored: with no other URL there is nothing to set up
    let blank = tempfile::tempdir().unwrap();
    let (ok, out) = setup(blank.path(), "SLONBASE_SETUP_DATABASE_URL", "  ");
    assert!(!ok && out.contains("no database configured"), "{out}");

    tdb.drop_db().await;
}

/// A project hosted on the main server doesn't inherit `server.sql_console_url`: its console
/// follows `sql_console_role`, not the project's own role or the main installation's login.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_console_ignores_the_main_console_login() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let main_role = format!("{}_main", tdb.name);
    let console_role = format!("{}_cons", tdb.name);
    let login = format!("{}_login", tdb.name);
    admin_exec(
        &tdb.admin_url,
        &format!(
            "CREATE ROLE {main_role} LOGIN PASSWORD 'main-role-password' CREATEDB CREATEROLE;
             ALTER DATABASE {} OWNER TO {main_role};
             CREATE ROLE {console_role} NOLOGIN;
             CREATE ROLE {login} LOGIN PASSWORD 'console-pw-1';",
            tdb.name
        ),
    )
    .await;
    let with_user = |user: &str, password: &str| {
        let (scheme, rest) = tdb.url.split_once("://").unwrap();
        let rest = rest.split_once('@').map(|(_, host)| host).unwrap_or(rest);
        format!("{scheme}://{user}:{password}@{rest}")
    };
    let main_url = with_user(&main_role, "main-role-password");
    let console_url = with_user(&login, "console-pw-1");
    let (dir, config) = temp_config();
    std::fs::write(
        &config,
        format!(
            "[server]\nsql_console = true\nsql_console_role = \"{console_role}\"\nsql_console_url = \"{console_url}\"\n"
        ),
    )
    .unwrap();
    let app = new_app(&config, Some(main_url));
    app.bootstrap().await.unwrap();
    let (status, body) = call(
        &app,
        "POST",
        "/api/setup/complete",
        Some(app.setup_token()),
        Some(json!({ "email": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, auth) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    let bearer = format!("Bearer {}", auth["token"].as_str().unwrap());
    let admin = [("authorization", bearer.as_str())];
    let (status, project) = request(&app, "POST", "/api/projects", &admin, Some(json!({
        "name": "vault", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD, "ownRole": true,
    }))).await;
    assert_eq!(status, StatusCode::OK, "{project}");
    let project_role = format!("{}_vault", tdb.name);
    // the project's role may switch to the console role
    admin_exec(
        &tdb.admin_url,
        &format!("GRANT {console_role} TO {project_role}"),
    )
    .await;
    let (_, owner) = request(
        &app,
        "POST",
        "/p/vault/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": PROJECT_EMAIL, "password": PROJECT_PASSWORD })),
    )
    .await;
    let owner_bearer = format!("Bearer {}", owner["token"].as_str().unwrap());
    let (status, res) = request(
        &app,
        "POST",
        "/p/vault/api/sql",
        &[("authorization", owner_bearer.as_str())],
        Some(json!({ "query": "SELECT current_user" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        res["rows"][0][0],
        console_role.as_str(),
        "the project's console runs as sql_console_role, not as its own role or the main login"
    );
    // clean up: the project (its database and role), the main database, then the roles
    let (status, deleted) = request(
        &app,
        "DELETE",
        "/api/projects/vault?confirm=vault",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    drop(app);
    drop(dir);
    let admin_url = tdb.admin_url.clone();
    tdb.drop_db().await;
    admin_exec(
        &admin_url,
        &format!("DROP ROLE IF EXISTS {console_role}; DROP ROLE IF EXISTS {login}; DROP ROLE IF EXISTS {main_role};"),
    )
    .await;
}

/// HSTS covers a whole host: a project served under a path of the main host doesn't send it
/// (only the main installation's own answers and a project on a host of its own do).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_under_a_path_sends_no_hsts() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "shop", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
            "hosts": ["shop.example.com"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, project_token) = sign_in(&app, "/p/shop", PROJECT_EMAIL, PROJECT_PASSWORD).await;
    assert_eq!(status, StatusCode::OK);
    let patch = |token: String, uri: &'static str| {
        let app = app.clone();
        async move {
            let bearer = format!("Bearer {token}");
            let (status, res) = request(
                &app,
                "PATCH",
                uri,
                &[("authorization", bearer.as_str())],
                Some(json!({
                    "meta": { "appURL": "https://app.example.com" },
                    "security": { "hsts": true },
                })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{res}");
        }
    };
    patch(token.clone(), "/api/settings").await;
    patch(project_token, "/p/shop/api/settings").await;

    let hsts = async |uri: &str, host: &str| {
        let (status, headers, _) =
            raw_request(&app, "GET", uri, &[("host", host)], Vec::new()).await;
        assert!(
            status.is_success() || status.is_redirection(),
            "{uri}: {status}"
        );
        headers
            .get("strict-transport-security")
            .map(|v| v.to_str().unwrap().to_string())
    };
    let full = Some("max-age=31536000; includeSubDomains".to_string());
    // the main installation
    assert_eq!(hsts("/api/health", "app.example.com").await, full);
    assert_eq!(hsts("/_/", "app.example.com").await, full);
    // the project under a path of that host: none, for its API and its dashboard
    assert_eq!(hsts("/p/shop/api/health", "app.example.com").await, None);
    assert_eq!(hsts("/p/shop/_/", "app.example.com").await, None);
    // the project on a host of its own
    assert_eq!(hsts("/api/health", "shop.example.com").await, full);
    assert_eq!(hsts("/_/", "shop.example.com").await, full);
}

/// A restarted project whose start takes longer than the restart waits goes on starting, and
/// serves once it is ready (#304).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_restart_goes_on_starting() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let (status, project) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "blog", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{project}");
    // the project's migrations wait for the schema lock, held for longer than the restart waits
    let project_url =
        tdb.url
            .replacen(&format!("/{}", tdb.name), &format!("/{}_blog", tdb.name), 1);
    let (client, connection) = tokio_postgres::connect(&project_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .execute(
            "SELECT pg_advisory_lock($1)",
            &[&slonbase::migrations::SCHEMA_LOCK_KEY],
        )
        .await
        .unwrap();
    app.projects()
        .restart_wait_ms
        .store(200, std::sync::atomic::Ordering::Relaxed);
    let (status, _) = request(&app, "POST", "/api/projects/blog/restart", &admin, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = request(&app, "GET", "/p/blog/api/health", &[], None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    client
        .execute(
            "SELECT pg_advisory_unlock($1)",
            &[&slonbase::migrations::SCHEMA_LOCK_KEY],
        )
        .await
        .unwrap();
    assert!(
        eventually(
            async || request(&app, "GET", "/p/blog/api/health", &[], None)
                .await
                .0
                == StatusCode::OK
        )
        .await,
        "the restarted project never became ready"
    );
    tdb.drop_db().await;
}

/// A restart while the project still starts stops that start: two would run its migrations and
/// its bootstrap hooks at once, and the first one would go on for an app nobody serves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_stops_the_start_it_replaces() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let (status, project) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "blog", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{project}");
    let project_url =
        tdb.url
            .replacen(&format!("/{}", tdb.name), &format!("/{}_blog", tdb.name), 1);
    let (client, connection) = tokio_postgres::connect(&project_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
        .execute(
            "SELECT pg_advisory_lock($1)",
            &[&slonbase::migrations::SCHEMA_LOCK_KEY],
        )
        .await
        .unwrap();
    app.projects()
        .restart_wait_ms
        .store(200, std::sync::atomic::Ordering::Relaxed);
    let (status, _) = request(&app, "POST", "/api/projects/blog/restart", &admin, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let replaced = app.projects().get("blog").unwrap().app.clone();
    let (status, _) = request(&app, "POST", "/api/projects/blog/restart", &admin, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    client
        .execute(
            "SELECT pg_advisory_unlock($1)",
            &[&slonbase::migrations::SCHEMA_LOCK_KEY],
        )
        .await
        .unwrap();
    assert!(
        eventually(
            async || request(&app, "GET", "/p/blog/api/health", &[], None)
                .await
                .0
                == StatusCode::OK
        )
        .await
    );
    // the start of the app the second restart replaced was stopped: it never got ready
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        matches!(replaced.mode(), slonbase::app::Mode::Starting { .. }),
        "the replaced app went on starting"
    );
    tdb.drop_db().await;
}

/// The list of projects is read again on its own, so a change whose notice never arrived (here:
/// made without one) is followed.
#[tokio::test]
async fn a_project_change_nobody_announced_is_followed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &[("authorization", &bearer)],
        Some(json!({
            "name": "shop", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let by_host = || request(&app, "GET", "/api/health", &[("host", "shop.test")], None);

    let client = tdb.pool().get().await.unwrap();
    client
        .execute("UPDATE _slonbase.projects SET hosts = '{shop.test}'", &[])
        .await
        .unwrap();
    let followed = tokio::time::timeout(Duration::from_secs(20), async {
        while app.projects().by_host("shop.test").is_none() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    assert!(followed.await.is_ok());
    assert_eq!(by_host().await.0, StatusCode::OK);

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_url_gets_the_json_error_like_any_other() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let (status, res) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "blog", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    for uri in ["/nowhere", "/api/nowhere", "/p/blog/api/nowhere"] {
        let origin = [("origin", "https://app.example.com")];
        let (status, headers, body) = raw_request(&app, "GET", uri, &origin, Vec::new()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        let body: Value = serde_json::from_slice(&body)
            .unwrap_or_else(|_| panic!("{uri}: the answer isn't JSON"));
        assert_eq!(body["status"], 404, "{uri}: {body}");
        // (CORS is the API's)
        assert_eq!(
            headers.contains_key("access-control-allow-origin"),
            uri.contains("/api/"),
            "{uri}"
        );
        assert!(headers.contains_key("x-content-type-options"), "{uri}");
    }

    delete_blog(&app, &admin).await;
}

async fn delete_blog(app: &std::sync::Arc<slonbase::app::App>, admin: &[(&str, &str)]) {
    let uri = "/api/projects/blog?confirm=blog&backup=false";
    let (status, res) = request(app, "DELETE", uri, admin, None).await;
    assert!(status.is_success(), "{res}");
}

/// A project whose database can't be dropped stays, is served again, and can be deleted once
/// the database can be dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_whose_database_cannot_be_dropped_is_kept() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/projects",
        Some(json!({ "name": "stuck", "superuserEmail": "p@example.com",
                     "superuserPassword": "project-password-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let database = format!("{}_stuck", tdb.name);
    let answers = async || {
        request(&app, "GET", "/p/stuck/api/health", &[], None)
            .await
            .0
            == StatusCode::OK
    };
    assert!(eventually(answers).await);

    // (PostgreSQL doesn't drop a template database)
    admin_exec(
        &tdb.admin_url,
        &format!("ALTER DATABASE {database} IS_TEMPLATE true"),
    )
    .await;
    let delete = "/api/projects/stuck?confirm=stuck&backup=false";
    let (status, res) = admin(&app, &token, "DELETE", delete, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        res["message"].as_str().unwrap().contains("template"),
        "{res}"
    );
    assert!(database_exists(&tdb, &database).await);
    let (_, list) = admin(&app, &token, "GET", "/api/projects", None).await;
    assert!(list.to_string().contains("\"stuck\""), "{list}");
    assert!(eventually(answers).await, "the project is served again");

    admin_exec(
        &tdb.admin_url,
        &format!("ALTER DATABASE {database} IS_TEMPLATE false"),
    )
    .await;
    let (status, res) = admin(&app, &token, "DELETE", delete, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!database_exists(&tdb, &database).await);
    let (_, list) = admin(&app, &token, "GET", "/api/projects", None).await;
    assert!(!list.to_string().contains("\"stuck\""), "{list}");
    drop(app);
    tdb.drop_db().await;
}

/// A project is deleted, or stays served when its database can't be dropped, also where the
/// main installation has a single connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_single_connection_is_enough_to_delete_a_project() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app_with_file(&tdb, "[database]\nmax_connections = 1\n").await;
    let body = json!({ "name": "only", "superuserEmail": PROJECT_EMAIL,
                       "superuserPassword": PROJECT_PASSWORD });
    let (status, res) = admin(&app, &token, "POST", "/api/projects", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let database = format!("{}_only", tdb.name);
    let template = async |is: bool| {
        let sql = format!("ALTER DATABASE {database} IS_TEMPLATE {is}");
        admin_exec(&tdb.admin_url, &sql).await;
    };
    let delete = "/api/projects/only?confirm=only&backup=false";

    template(true).await;
    let (status, res) = admin(&app, &token, "DELETE", delete, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert!(
        app.projects().get("only").is_some(),
        "it is served again at once"
    );
    template(false).await;
    let (status, res) = admin(&app, &token, "DELETE", delete, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!database_exists(&tdb, &database).await);
    drop(app);
    tdb.drop_db().await;
}

/// A deletion that stopped part-way (its mark is left) can be completed, and a running server
/// settles it: without the database the project goes, with it the project is served again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_deletion_is_settled() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    for name in ["again", "gone", "kept"] {
        let (status, res) = admin(
            &app,
            &token,
            "POST",
            "/api/projects",
            Some(json!({ "name": name, "superuserEmail": "p@example.com",
                         "superuserPassword": "project-password-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let client = tdb.pool().get().await.unwrap();
    let mark = async |name: &str| {
        client
            .execute(
                "INSERT INTO _slonbase.params (key, value) VALUES ($1, 'true')",
                &[&format!("project_deleting:{name}")],
            )
            .await
            .unwrap();
    };
    let drop_database = async |name: &str| {
        let sql = format!("DROP DATABASE {}_{name} WITH (FORCE)", tdb.name);
        admin_exec(&tdb.admin_url, &sql).await;
    };
    // a deletion holds this lock while it is under way, and the server leaves its mark alone: the
    // steps of one are taken under it, so that no reload settles it half-way
    let deletion = tdb.pool().get().await.unwrap();
    let lock = async |name: &str, function: &str| {
        let sql = format!("SELECT {function}(hashtextextended($1, 0))");
        deletion
            .execute(&sql, &[&format!("project_deleting:{name}")])
            .await
            .unwrap();
    };
    let registered = async |name: &str| {
        client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM _slonbase.projects WHERE name = $1)",
                &[&name],
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
    };

    // deleting again completes it, with the backup that is asked for by default
    lock("again", "pg_advisory_lock").await;
    mark("again").await;
    drop_database("again").await;
    let delete = admin(
        &app,
        &token,
        "DELETE",
        "/api/projects/again?confirm=again",
        None,
    );
    // (the lock goes once the request waits for it: it holds off the reloads from then on)
    let release = async {
        let waits = async || {
            client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                     WHERE d.datname = current_database() AND l.locktype = 'advisory' AND NOT l.granted)",
                    &[],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
        };
        assert!(eventually(waits).await);
        lock("again", "pg_advisory_unlock").await;
    };
    let ((status, res), ()) = tokio::join!(delete, release);
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!registered("again").await);

    let projects = dir.path().join("projects");
    std::fs::create_dir_all(projects.join("gone").join("hooks")).unwrap();
    std::fs::write(projects.join("gone").join("hooks/old.txt"), "old").unwrap();
    lock("gone", "pg_advisory_lock").await;
    mark("gone").await;
    drop_database("gone").await;
    lock("gone", "pg_advisory_unlock").await;
    mark("kept").await;
    client
        .execute("SELECT pg_notify('slonbase_projects', 'gone')", &[])
        .await
        .unwrap();
    assert!(eventually(async || !registered("gone").await).await);
    // its files are moved aside, so a new project of this name doesn't take them over
    assert!(!projects.join("gone").exists());
    let moved = std::fs::read_dir(&projects)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().contains("gone.deleted-"))
        .expect("the folder is kept");
    assert!(moved.join("hooks/old.txt").is_file());
    let listed = async || {
        let (_, list) = admin(&app, &token, "GET", "/api/projects", None).await;
        list.to_string().contains("\"kept\"")
    };
    assert!(eventually(listed).await);
    assert!(registered("kept").await);
    delete_project(&app, &token, "kept").await;
    drop(client);
    drop(deletion);
    drop(app);
    tdb.drop_db().await;
}

/// A restart that waits for a database that can't be reached holds up nothing else, and one
/// whose project is deleted meanwhile doesn't bring it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_that_waits_holds_up_no_other_change() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let create = async |name: &str| {
        let body = json!({ "name": name, "superuserEmail": "p@example.com",
                           "superuserPassword": "project-password-1" });
        let (status, res) = admin(&app, &token, "POST", "/api/projects", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    };
    create("stuck").await;
    let sql = format!("DROP DATABASE {}_stuck WITH (FORCE)", tdb.name);
    admin_exec(&tdb.admin_url, &sql).await;
    let wait = Duration::from_secs(30);
    app.projects().restart_wait_ms.store(
        wait.as_millis() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    let restarting = tokio::spawn({
        let app = app.clone();
        async move { app.projects().restart("stuck").await }
    });
    let pending = pending_app(&app).await;

    tokio::time::timeout(Duration::from_secs(25), create("other"))
        .await
        .expect("it waits for the restart");
    assert!(!restarting.is_finished());
    // the deletion ends the start the restart waits for, so a new project of this name doesn't
    // get its database taken by it
    let delete = "/api/projects/stuck?confirm=stuck&backup=false";
    let (status, res) = admin(&app, &token, "DELETE", delete, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    tokio::time::timeout(Duration::from_secs(10), restarting)
        .await
        .expect("the restart goes on waiting")
        .unwrap()
        .unwrap();
    assert!(app.projects().get("stuck").is_none());
    create("stuck").await;
    assert!(matches!(
        pending.mode(),
        slonbase::app::Mode::Starting { .. }
    ));
    for name in ["other", "stuck"] {
        delete_project(&app, &token, name).await;
    }
    drop(app);
    tdb.drop_db().await;
}

/// Deletes a project, and with it its database, which [`TestDb::drop_db`] leaves.
async fn delete_project(app: &Arc<App>, token: &str, name: &str) {
    let delete = format!("/api/projects/{name}?confirm={name}&backup=false");
    let (status, res) = admin(app, token, "DELETE", &delete, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// The app a restart under way is starting.
async fn pending_app(app: &Arc<App>) -> Arc<App> {
    assert!(eventually(async || app.projects().pending_app().is_some()).await);
    app.projects().pending_app().unwrap()
}

/// The app a restart is still starting is stopped when the restart is dropped, and when the
/// server stops, which also waits for its work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_app_a_restart_is_starting_is_not_left_behind() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let body = json!({ "name": "blog", "superuserEmail": PROJECT_EMAIL,
                       "superuserPassword": PROJECT_PASSWORD });
    let (status, res) = admin(&app, &token, "POST", "/api/projects", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let project_url =
        tdb.url
            .replacen(&format!("/{}", tdb.name), &format!("/{}_blog", tdb.name), 1);
    let (client, connection) = tokio_postgres::connect(&project_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let schema_lock = async |function: &str| {
        let sql = format!("SELECT {function}($1)");
        client
            .execute(&sql, &[&slonbase::migrations::SCHEMA_LOCK_KEY])
            .await
            .unwrap();
    };
    let restart = || {
        let app = app.clone();
        tokio::spawn(async move { app.projects().restart("blog").await })
    };
    let ready = |app: &Arc<App>| matches!(app.mode(), slonbase::app::Mode::Ready { .. });
    let served = app.projects().get("blog").unwrap().app.clone();

    // dropped while it waits
    schema_lock("pg_advisory_lock").await;
    let restarting = restart();
    let dropped = pending_app(&app).await;
    restarting.abort();
    assert!(restarting.await.unwrap_err().is_cancelled());
    assert!(app.projects().pending_app().is_none());
    schema_lock("pg_advisory_unlock").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !ready(&dropped),
        "the dropped restart's app went on starting"
    );
    assert!(Arc::ptr_eq(
        &served,
        &app.projects().get("blog").unwrap().app
    ));

    // the server stops while it waits
    schema_lock("pg_advisory_lock").await;
    let restarting = restart();
    let pending = pending_app(&app).await;
    let drained = app.projects().apps_to_drain();
    assert!(drained.iter().any(|a| Arc::ptr_eq(a, &pending)));
    schema_lock("pg_advisory_unlock").await;
    restarting.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!ready(&pending), "it started after the stop");
    delete_project(&app, &token, "blog").await;
    drop(app);
    tdb.drop_db().await;
}

/// Once the server stops, no project is left starting, and none starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_ends_every_start_and_allows_no_new_one() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let body = json!({ "name": "blog", "superuserEmail": PROJECT_EMAIL,
                       "superuserPassword": PROJECT_PASSWORD });
    let (status, res) = admin(&app, &token, "POST", "/api/projects", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let project_url =
        tdb.url
            .replacen(&format!("/{}", tdb.name), &format!("/{}_blog", tdb.name), 1);
    let (client, connection) = tokio_postgres::connect(&project_url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let schema_lock = async |function: &str| {
        let sql = format!("SELECT {function}($1)");
        client
            .execute(&sql, &[&slonbase::migrations::SCHEMA_LOCK_KEY])
            .await
            .unwrap();
    };
    let ready = |app: &Arc<App>| matches!(app.mode(), slonbase::app::Mode::Ready { .. });

    // a restart that gave up waiting leaves a listed project that is still starting
    app.projects()
        .restart_wait_ms
        .store(100, std::sync::atomic::Ordering::Relaxed);
    schema_lock("pg_advisory_lock").await;
    app.projects().restart("blog").await.unwrap();
    let starting = app.projects().get("blog").unwrap().app.clone();
    assert!(!ready(&starting));
    app.projects().apps_to_drain();
    schema_lock("pg_advisory_unlock").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!ready(&starting), "it started after the stop");

    // and a restart asked for later starts nothing
    let res = app.projects().restart("blog").await;
    assert!(res.is_err(), "a project was restarted after the stop");
    assert!(app.projects().pending_app().is_none());
    assert!(Arc::ptr_eq(
        &starting,
        &app.projects().get("blog").unwrap().app
    ));
    delete_project(&app, &token, "blog").await;
    drop(app);
    tdb.drop_db().await;
}

/// A project another instance adds is listed by a stopping one, and not started.
#[tokio::test]
async fn a_stopping_instance_starts_no_project_added_elsewhere() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (_dir2, config2) = temp_config();
    let other = new_app(&config2, Some(tdb.url.clone()));
    other.bootstrap().await.unwrap();
    app.projects().apps_to_drain();

    let body = json!({ "name": "shop", "superuserEmail": PROJECT_EMAIL,
                       "superuserPassword": PROJECT_PASSWORD });
    let (status, res) = admin(&other, &token, "POST", "/api/projects", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(
        eventually(async || app.projects().get("shop").is_some()).await,
        "the stopping instance didn't list the project"
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    let listed = app.projects().get("shop").unwrap().app.clone();
    assert!(
        !matches!(listed.mode(), slonbase::app::Mode::Ready { .. }),
        "it was started after the stop"
    );
    delete_project(&other, &token, "shop").await;
    drop((app, other));
    tdb.drop_db().await;
}

/// A request with a superuser's token.
async fn admin(
    app: &std::sync::Arc<slonbase::app::App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

/// A connection PostgreSQL won't let the installation's role end holds a deletion back only
/// while it is open, and one that stays is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_waits_for_a_connection_it_may_not_end() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let main_role = format!("{}_main", tdb.name);
    admin_exec(
        &tdb.admin_url,
        &format!(
            "CREATE ROLE {main_role} LOGIN PASSWORD 'main-role-password' CREATEDB;
             ALTER DATABASE {} OWNER TO {main_role};",
            tdb.name
        ),
    )
    .await;
    let (scheme, rest) = tdb.url.split_once("://").unwrap();
    let rest = rest.split_once('@').map(|(_, host)| host).unwrap_or(rest);
    let main_url = format!("{scheme}://{main_role}:main-role-password@{rest}");
    let (_dir, config) = temp_config();
    let app = new_app(&config, Some(main_url));
    app.bootstrap().await.unwrap();
    let (status, body) = call(
        &app,
        "POST",
        "/api/setup/complete",
        Some(app.setup_token()),
        Some(json!({ "email": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, auth) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    let bearer = format!("Bearer {}", auth["token"].as_str().unwrap());
    let admin = [("authorization", bearer.as_str())];
    let (status, project) = request(
        &app,
        "POST",
        "/api/projects",
        &admin,
        Some(json!({
            "name": "vault", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{project}");

    // a superuser's connection to the project's database, which only a superuser may end
    let database = format!("{}_vault", tdb.name);
    let (base, query) = tdb
        .admin_url
        .split_once('?')
        .unwrap_or((&tdb.admin_url, ""));
    let (server, _) = base.rsplit_once('/').unwrap();
    let (held, connection) = tokio_postgres::connect(
        &format!("{server}/{database}?{query}"),
        tokio_postgres::NoTls,
    )
    .await
    .unwrap();
    tokio::spawn(connection);

    let delete = "/api/projects/vault?confirm=vault";
    let (status, res) = request(&app, "DELETE", delete, &admin, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("connected: "), "{message}");

    // one that closes meanwhile doesn't stop it
    let closing = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(7)).await;
        drop(held);
    });
    let (status, res) = request(&app, "DELETE", delete, &admin, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    closing.await.unwrap();
    assert!(!database_exists(&tdb, &database).await);
    let admin_url = tdb.admin_url.clone();
    admin_exec(&admin_url, &format!("DROP OWNED BY {main_role}")).await;
    tdb.drop_db().await;
    admin_exec(&admin_url, &format!("DROP ROLE IF EXISTS {main_role}")).await;
}

/// A migration that fails is the answer to creating its project, which holds up no other.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_that_fails_is_the_answer_to_a_create() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let create = |name: &str| json!({ "name": name, "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD });
    let migrations = dir.path().join("projects").join("blog").join("migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    std::fs::write(
        migrations.join("1_missing.js"),
        "migrate((app) => { app.findCollectionByNameOrId('posts'); });",
    )
    .unwrap();

    let answered = tokio::time::timeout(
        Duration::from_secs(30),
        request(&app, "POST", "/api/projects", &admin, Some(create("blog"))),
    )
    .await;
    let (status, res) = answered.expect("the create is answered");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let message = res["message"].as_str().unwrap();
    assert!(message.contains("1_missing.js"), "{message}");
    assert!(!database_exists(&tdb, &format!("{}_blog", tdb.name)).await);

    // migrations that can't be read are the server's trouble, not one migration's
    let news = dir.path().join("projects").join("news");
    std::fs::create_dir_all(&news).unwrap();
    std::fs::write(news.join("migrations"), "not a directory").unwrap();
    let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(create("news"))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{res}");

    // nor has a migration failed when it ran and the history then can't be written
    let docs = dir.path().join("projects").join("docs").join("migrations");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(
        docs.join("1_history.js"),
        "migrate((app) => { app.db().newQuery('ALTER TABLE _slonbase.app_migrations \
         ADD CHECK (false) NOT VALID').execute(); });",
    )
    .unwrap();
    let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(create("docs"))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{res}");

    let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(create("shop"))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, _) = request(
        &app,
        "DELETE",
        "/api/projects/shop?confirm=shop&backup=false",
        &admin,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    tdb.drop_db().await;
}

/// A project whose migration fails at a later start stays unavailable, and can still be
/// backed up and deleted.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_with_a_failing_migration_can_be_deleted() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, dir) = ready_app(&tdb).await;
    let bearer = format!("Bearer {token}");
    let admin = [("authorization", bearer.as_str())];
    let project = json!({ "name": "blog", "superuserEmail": PROJECT_EMAIL, "superuserPassword": PROJECT_PASSWORD });
    let (status, res) = request(&app, "POST", "/api/projects", &admin, Some(project)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let migrations = dir.path().join("projects").join("blog").join("migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    std::fs::write(
        migrations.join("1_missing.js"),
        "migrate((app) => { app.findCollectionByNameOrId('posts'); });",
    )
    .unwrap();
    let (status, _) = request(&app, "POST", "/api/projects/blog/restart", &admin, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = request(&app, "GET", "/p/blog/api/health", &[], None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let uri = "/api/projects/blog?confirm=blog";
    let answered = tokio::time::timeout(
        Duration::from_secs(60),
        request(&app, "DELETE", uri, &admin, None),
    )
    .await;
    let (status, res) = answered.expect("the delete is answered");
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!database_exists(&tdb, &format!("{}_blog", tdb.name)).await);
    tdb.drop_db().await;
}
