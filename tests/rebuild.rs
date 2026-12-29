//! Rebuilding a server with projects on an empty PostgreSQL from its backups, in the steps of
//! `docs/projects.md`.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;

const OWNER: (&str, &str) = ("owner@example.com", "owner-password-1");
const PROJECT_OWNER: (&str, &str) = ("project@example.com", "project-password-1");

/// The projects' databases are named after the server's, and aren't dropped with it.
async fn drop_project_databases(tdb: &TestDb) {
    for project in ["blog", "shop"] {
        let drop = format!(
            "DROP DATABASE IF EXISTS {}_{project} WITH (FORCE)",
            tdb.name
        );
        admin_exec(&tdb.admin_url, &drop).await;
    }
}

async fn server(tdb: &TestDb) -> (Arc<App>, tempfile::TempDir) {
    let (dir, config) = temp_config();
    let projects = dir.path().join("projects");
    let backups = dir.path().join("backups");
    let storage = dir.path().join("storage");
    let app = new_app_configured(
        &config,
        Some(tdb.url.clone()),
        slonbase::Extensions::default(),
        |o| {
            o.projects_path = Some(projects);
            o.backups_path = Some(backups);
            o.storage_path = Some(storage);
        },
    );
    app.bootstrap().await.unwrap();
    (app, dir)
}

async fn set_up(app: &Arc<App>, (email, password): (&str, &str)) {
    let (status, res) = call(
        app,
        "POST",
        "/api/setup/complete",
        Some(app.setup_token()),
        Some(json!({ "email": email, "password": password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// The `Authorization` of a superuser of the installation served under `base`.
async fn sign_in(app: &Arc<App>, base: &str, (email, password): (&str, &str)) -> String {
    let uri = format!("{base}/api/collections/_superusers/auth-with-password");
    let body = json!({ "identity": email, "password": password });
    let (status, res) = request(app, "POST", &uri, &[], Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {res}");
    format!("Bearer {}", res["token"].as_str().unwrap())
}

async fn send(app: &Arc<App>, auth: &str, method: &str, uri: &str, body: Value) -> Value {
    let (status, res) = request(app, method, uri, &[("authorization", auth)], Some(body)).await;
    assert!(status.is_success(), "{method} {uri}: {status} {res}");
    res
}

/// A collection with one record.
async fn fill(app: &Arc<App>, auth: &str, base: &str, title: &str) {
    let collection = json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] });
    let uri = format!("{base}/api/collections");
    send(app, auth, "POST", &uri, collection).await;
    let uri = format!("{base}/api/collections/posts/records");
    send(app, auth, "POST", &uri, json!({ "title": title })).await;
}

async fn title_in(app: &Arc<App>, auth: &str, base: &str) -> Value {
    let uri = format!("{base}/api/collections/posts/records");
    let (status, res) = request(app, "GET", &uri, &[("authorization", auth)], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["items"][0]["title"].clone()
}

async fn create_project(app: &Arc<App>, auth: &str, name: &str, owner: (&str, &str)) {
    let (email, password) = owner;
    let project = json!({ "name": name, "superuserEmail": email, "superuserPassword": password });
    send(app, auth, "POST", "/api/projects", project).await;
    let hosts = json!({ "hosts": [format!("{name}.example.com")] });
    send(app, auth, "PATCH", &format!("/api/projects/{name}"), hosts).await;
}

/// The hooks and migrations of the blog, which no backup holds.
#[cfg(feature = "js")]
const FILES: [(&str, &str); 2] = [
    (
        "hooks/main.pb.js",
        "routerAdd('GET', '/api/hello', (e) => e.json(200, { hello: true }));",
    ),
    (
        "migrations/1_tags.js",
        "migrate((app) => app.save(new Collection({ name: 'tags', type: 'base' })));",
    ),
];

async fn upload_and_restore(app: &Arc<App>, auth: &str, base: &str, zip: &[u8]) {
    let (content_type, body) = multipart(&[], &[("file", "kept.zip", zip)]);
    let headers = [
        ("content-type", content_type.as_str()),
        ("authorization", auth),
    ];
    let uri = format!("{base}/api/backups/upload");
    let (status, _, res) = raw_request(app, "POST", &uri, &headers, body).await;
    assert!(status.is_success(), "{}", String::from_utf8_lossy(&res));
    let uri = format!("{base}/api/backups/kept.zip/restore");
    send(app, auth, "POST", &uri, json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_with_projects_is_rebuilt_from_its_backups() {
    let Some(old_db) = TestDb::create().await else {
        return;
    };
    // the server to be lost: the main installation and two projects, each backed up
    let (old, old_dir) = server(&old_db).await;
    set_up(&old, OWNER).await;
    let owner = sign_in(&old, "", OWNER).await;
    fill(&old, &owner, "", "of the main installation").await;
    #[cfg(feature = "js")]
    for (file, source) in FILES {
        let path = old_dir.path().join("projects/blog").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    let mut zips = Vec::new();
    let name = json!({ "name": "kept.zip" });
    send(&old, &owner, "POST", "/api/backups", name.clone()).await;
    let main_zip = std::fs::read(old_dir.path().join("backups/kept.zip")).unwrap();
    for project in ["blog", "shop"] {
        create_project(&old, &owner, project, PROJECT_OWNER).await;
        let base = format!("/p/{project}");
        let auth = sign_in(&old, &base, PROJECT_OWNER).await;
        fill(&old, &auth, &base, project).await;
        let uri = format!("{base}/api/backups");
        send(&old, &auth, "POST", &uri, name.clone()).await;
        let file = format!("projects/{project}/backups/kept.zip");
        zips.push((project, std::fs::read(old_dir.path().join(file)).unwrap()));
    }
    drop_project_databases(&old_db).await;
    old_db.drop_db().await;

    // a new server on an empty database
    let new_db = TestDb::create().await.unwrap();
    let (new, new_dir) = server(&new_db).await;
    let first = ("first@example.com", "first-password-1");
    set_up(&new, first).await;
    let auth = sign_in(&new, "", first).await;
    upload_and_restore(&new, &auth, "", &main_zip).await;
    // the backup's superusers replace the ones made for the rebuild
    let owner = sign_in(&new, "", OWNER).await;
    assert_eq!(title_in(&new, &owner, "").await, "of the main installation");
    let headers = [("authorization", owner.as_str())];
    let (_, projects) = request(&new, "GET", "/api/projects", &headers, None).await;
    assert_eq!(
        projects["items"].as_array().map(Vec::len),
        Some(0),
        "{projects}"
    );

    for (project, zip) in zips {
        create_project(&new, &owner, project, first).await;
        let base = format!("/p/{project}");
        let auth = sign_in(&new, &base, first).await;
        upload_and_restore(&new, &auth, &base, &zip).await;
        let auth = sign_in(&new, &base, PROJECT_OWNER).await;
        assert_eq!(title_in(&new, &auth, &base).await, project);
    }

    // the hooks and migrations go back last, and the project restarts
    #[cfg(feature = "js")]
    {
        for (file, source) in FILES {
            let path = new_dir.path().join("projects/blog").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        }
        let uri = "/api/projects/blog/restart";
        let headers = [("authorization", owner.as_str())];
        let (status, res) = request(&new, "POST", uri, &headers, None).await;
        assert!(status.is_success(), "{res}");
        let (status, res) = request(&new, "GET", "/p/blog/api/hello", &[], None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        // both keep their records
        for project in ["blog", "shop"] {
            let base = format!("/p/{project}");
            let auth = sign_in(&new, &base, PROJECT_OWNER).await;
            assert_eq!(title_in(&new, &auth, &base).await, project);
        }
    }
    drop_project_databases(&new_db).await;
    new_db.drop_db().await;
}
