//! Helpers shared by the integration tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use slonbase::app::App;
use slonbase::config::{self, DatabaseConfig, Overrides};
use slonbase::{db, ids, server};

pub struct TestDb {
    pub admin_url: String,
    pub name: String,
    pub url: String,
    dropped: bool,
}

impl TestDb {
    /// The same database reached through another URL (a proxy, say): it doesn't drop the
    /// database when it goes.
    #[allow(dead_code)]
    pub fn through(&self, url: String) -> TestDb {
        TestDb {
            admin_url: self.admin_url.clone(),
            name: self.name.clone(),
            url,
            dropped: true,
        }
    }

    pub async fn create() -> Option<Self> {
        let Ok(admin_url) = std::env::var("SLONBASE_TEST_DATABASE_URL") else {
            // CI sets this, so that a missing database fails the run instead of skipping the
            // test and reporting success
            assert!(
                std::env::var("SLONBASE_REQUIRE_TEST_DATABASE").is_err(),
                "SLONBASE_TEST_DATABASE_URL is not set, and SLONBASE_REQUIRE_TEST_DATABASE says the database tests must run"
            );
            eprintln!("SLONBASE_TEST_DATABASE_URL not set, skipping");
            return None;
        };
        let name = format!("slonbase_test_{}", ids::random_id(10));
        admin_exec(&admin_url, &format!("CREATE DATABASE {name}")).await;

        let url = with_database(&admin_url, &name);
        Some(Self {
            admin_url,
            name,
            url,
            dropped: false,
        })
    }

    /// A database with `extension` installed, on the server of
    /// `SLONBASE_TEST_EXTENSIONS_DATABASE_URL` or the usual one: `None` when it can't be had.
    #[allow(dead_code)]
    pub async fn create_with_extension(extension: &str) -> Option<Self> {
        Self::create_with_extension_from("SLONBASE_TEST_EXTENSIONS_DATABASE_URL", extension).await
    }

    /// A database with TimescaleDB installed, on the server of
    /// `SLONBASE_TEST_TIMESCALEDB_DATABASE_URL` or the usual one (TimescaleDB has to be
    /// preloaded, so it has a server of its own): `None` when it can't be had.
    #[allow(dead_code)]
    pub async fn create_with_timescaledb() -> Option<Self> {
        Self::create_with_extension_from("SLONBASE_TEST_TIMESCALEDB_DATABASE_URL", "timescaledb")
            .await
    }

    /// A database with `extension` installed, on the server `variable` names or the usual one.
    async fn create_with_extension_from(variable: &str, extension: &str) -> Option<Self> {
        let admin_url = std::env::var(variable)
            .or_else(|_| std::env::var("SLONBASE_TEST_DATABASE_URL"))
            .ok()?;
        let name = format!("slonbase_test_{}", ids::random_id(10));
        admin_exec(&admin_url, &format!("CREATE DATABASE {name}")).await;
        let url = with_database(&admin_url, &name);
        let database = Self {
            admin_url,
            name,
            url,
            dropped: false,
        };
        let client = database.pool().get().await.unwrap();
        let made = client
            .batch_execute(&format!("CREATE EXTENSION IF NOT EXISTS {extension}"))
            .await;
        match made {
            Ok(()) => Some(database),
            // CI names a server that has it, so that its absence fails rather than skips
            Err(err) if std::env::var(variable).is_ok() => {
                panic!("CREATE EXTENSION {extension}: {err}")
            }
            Err(_) => None,
        }
    }

    pub fn pool(&self) -> deadpool_postgres::Pool {
        db::connect(&self.url, &DatabaseConfig::default()).unwrap()
    }

    pub async fn drop_db(mut self) {
        self.dropped = true;
        admin_exec(
            &self.admin_url,
            &format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name),
        )
        .await;
    }
}

/// The database goes with the test, also when it fails (a panic unwinds through here).
impl Drop for TestDb {
    fn drop(&mut self) {
        if self.dropped {
            return;
        }
        let (admin_url, name) = (self.admin_url.clone(), self.name.clone());
        // (a thread and runtime of their own: this may run inside a runtime that is shutting down)
        let _ = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            // (bounded: a server that takes the connection and never answers must not hold up the
            // test, or the report of its failure)
            // (the timeout is made inside the runtime: its timer needs one)
            let dropped = runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    let Ok((client, conn)) =
                        tokio_postgres::connect(&admin_url, tokio_postgres::NoTls).await
                    else {
                        return;
                    };
                    tokio::spawn(conn);
                    let _ = client
                        .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                        .await;
                })
                .await
            });
            if dropped.is_err() {
                eprintln!("the test database {name} could not be dropped in 20 s");
            }
        })
        .join();
    }
}

/// Replaces the database name in the admin URL.
pub fn with_database(admin_url: &str, name: &str) -> String {
    let (base, query) = match admin_url.split_once('?') {
        Some((b, q)) => (b, format!("?{q}")),
        None => (admin_url, String::new()),
    };
    let base = match base.rfind('/') {
        Some(i) if i > "postgres://".len() => &base[..i],
        _ => base,
    };
    format!("{base}/{name}{query}")
}

pub async fn admin_exec(admin_url: &str, sql: &str) {
    let (client, conn) = tokio_postgres::connect(admin_url, tokio_postgres::NoTls)
        .await
        .expect("connect to SLONBASE_TEST_DATABASE_URL");
    tokio::spawn(conn);
    client.batch_execute(sql).await.unwrap();
}

pub fn new_app(config_path: &Path, database_url: Option<String>) -> Arc<App> {
    new_app_with(config_path, database_url, slonbase::Extensions::default())
}

pub fn new_app_with(
    config_path: &Path,
    database_url: Option<String>,
    extensions: slonbase::Extensions,
) -> Arc<App> {
    new_app_configured(config_path, database_url, extensions, |_| {})
}

pub fn new_app_configured(
    config_path: &Path,
    database_url: Option<String>,
    extensions: slonbase::Extensions,
    configure: impl FnOnce(&mut Overrides),
) -> Arc<App> {
    let mut overrides = Overrides {
        database_url,
        // uploads go next to the test's config file
        storage_path: Some(config_path.parent().unwrap().join("storage")),
        backups_path: Some(config_path.parent().unwrap().join("backups")),
        projects_path: Some(config_path.parent().unwrap().join("projects")),
        ..Default::default()
    };
    configure(&mut overrides);
    let loaded = config::load(config_path, overrides).unwrap();
    App::with_extensions(loaded, None, extensions).unwrap()
}

pub async fn call(
    app: &Arc<App>,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        req = req.header("x-setup-token", token);
    }
    let req = match body {
        Some(body) => req
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();

    let res = server::router(app.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

pub fn temp_config() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    (dir, path)
}

/// Sends a request with optional headers and JSON body.
pub async fn request(
    app: &Arc<App>,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let req = match body {
        Some(body) => req
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();

    let res = server::router(app.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

/// Sends a request with a raw body; returns the status, headers and body bytes.
pub async fn raw_request(
    app: &Arc<App>,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let res = server::router(app.clone())
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, bytes)
}

/// A multipart/form-data body: text fields and `(key, filename, content)` files.
pub fn multipart(fields: &[(&str, &str)], files: &[(&str, &str, &[u8])]) -> (String, Vec<u8>) {
    let boundary = "----slonbase-test-boundary";
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    for (name, filename, content) in files {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

pub const ADMIN_EMAIL: &str = "admin@example.com";
pub const ADMIN_PASSWORD: &str = "0123456789";

/// A set-up app with a superuser, plus that superuser's auth token.
pub async fn ready_app(tdb: &TestDb) -> (Arc<App>, String, tempfile::TempDir) {
    ready_app_with(tdb, slonbase::Extensions::default()).await
}

/// [`ready_app`] with hooks and routes.
pub async fn ready_app_with(
    tdb: &TestDb,
    extensions: slonbase::Extensions,
) -> (Arc<App>, String, tempfile::TempDir) {
    ready_app_configured(tdb, extensions, |_| {}).await
}

/// [`ready_app`] with changed configuration overrides.
pub async fn ready_app_configured(
    tdb: &TestDb,
    extensions: slonbase::Extensions,
    configure: impl FnOnce(&mut Overrides),
) -> (Arc<App>, String, tempfile::TempDir) {
    ready_app_from(tdb, "", extensions, configure).await
}

/// [`ready_app`] started from a configuration file with this content.
#[allow(dead_code)]
pub async fn ready_app_with_file(
    tdb: &TestDb,
    toml: &str,
) -> (Arc<App>, String, tempfile::TempDir) {
    ready_app_from(tdb, toml, slonbase::Extensions::default(), |_| {}).await
}

/// [`ready_app`] started from a configuration file with this content, with hooks and routes.
#[allow(dead_code)]
pub async fn ready_app_with_file_and(
    tdb: &TestDb,
    toml: &str,
    extensions: slonbase::Extensions,
) -> (Arc<App>, String, tempfile::TempDir) {
    ready_app_from(tdb, toml, extensions, |_| {}).await
}

async fn ready_app_from(
    tdb: &TestDb,
    toml: &str,
    extensions: slonbase::Extensions,
    configure: impl FnOnce(&mut Overrides),
) -> (Arc<App>, String, tempfile::TempDir) {
    let (dir, config_path) = temp_config();
    if !toml.is_empty() {
        std::fs::write(&config_path, toml).unwrap();
    }
    let app = new_app_configured(&config_path, Some(tdb.url.clone()), extensions, configure);
    app.bootstrap().await.unwrap();
    let token = app.setup_token().to_string();
    let (status, body) = call(
        &app,
        "POST",
        "/api/setup/complete",
        Some(&token),
        Some(json!({ "email": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = request(
        &app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": ADMIN_EMAIL, "password": ADMIN_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let auth_token = body["token"].as_str().unwrap().to_string();
    (app, auth_token, dir)
}

/// Waits until a statement waits for a lock that the session `pid` holds (a bound of a few
/// seconds).
#[allow(dead_code)]
pub async fn until_blocked_by(url: &str, pid: i32) {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    for _ in 0..400 {
        let blocked: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                 WHERE $1 = ANY(pg_blocking_pids(pid)))",
                &[&pid],
            )
            .await
            .unwrap()
            .get(0);
        if blocked {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("nothing waited for the session {pid}");
}

/// Waits until PostgreSQL shows `count` statements with `text` active (a bound of a few seconds).
pub async fn until_active(url: &str, text: &str, count: i64) {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut seen = 0i64;
    for _ in 0..400 {
        seen = client
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND state = 'active'
                   AND query LIKE $1 AND pid <> pg_backend_pid()",
                &[&format!("%{text}%")],
            )
            .await
            .unwrap()
            .get(0);
        if seen == count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("{seen} of {count} statements with {text} became active");
}

/// `url` with the host and port of its authority (after any credentials, before the path and
/// the options) replaced by `address`, and without a `hostaddr` option (the driver connects
/// there instead of the host, which would go around the address); nothing else in it is
/// touched. A port left out is the default one.
pub fn url_through(url: &str, address: std::net::SocketAddr) -> String {
    let (scheme, rest) = url.split_once("://").expect("a url with a scheme");
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let credentials = authority.rfind('@').map_or("", |at| &authority[..=at]);
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let kept: Vec<&str> = query
                .split('&')
                .filter(|option| !option.to_ascii_lowercase().starts_with("hostaddr="))
                .collect();
            if kept.is_empty() {
                path.to_string()
            } else {
                format!("{path}?{}", kept.join("&"))
            }
        }
        None => tail.to_string(),
    };
    format!("{scheme}://{credentials}{address}{tail}")
}

/// A TCP relay to the database that can drop every connection it holds, as a network failure
/// would: no answer reaches the server's client, which doesn't know what the server did.
pub struct CutRelay {
    pub address: std::net::SocketAddr,
    cut: std::sync::Arc<tokio::sync::Notify>,
}

impl CutRelay {
    pub async fn start(to: std::net::SocketAddr) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let cut = std::sync::Arc::new(tokio::sync::Notify::new());
        let signal = cut.clone();
        tokio::spawn(async move {
            while let Ok((mut from, _)) = listener.accept().await {
                let cut = signal.clone();
                tokio::spawn(async move {
                    let Ok(mut onward) = tokio::net::TcpStream::connect(to).await else {
                        return;
                    };
                    let cut = cut.notified();
                    tokio::select! {
                        _ = cut => {}
                        _ = tokio::io::copy_bidirectional(&mut from, &mut onward) => {}
                    }
                });
            }
        });
        CutRelay { address, cut }
    }

    pub fn cut(&self) {
        self.cut.notify_waiters();
    }
}

/// A relay to the database of `tdb` that can be cut, and the same database reached through it.
pub async fn relay_to(tdb: &TestDb) -> (CutRelay, TestDb) {
    let config: tokio_postgres::Config = tdb.url.parse().unwrap();
    let port = config.get_ports()[0];
    // (the host as the url names it: an address, or a name such as localhost)
    let host = match &config.get_hosts()[0] {
        tokio_postgres::config::Host::Tcp(host) => host.clone(),
        other => panic!("a TCP host is needed: {other:?}"),
    };
    // (the first address the server answers on: a name may resolve to several, such as ::1 and
    // 127.0.0.1, and the server listen on one of them only; with `hostaddr`, the driver connects
    // to that address and the host is only a name)
    let mut target = None;
    let addresses: Vec<std::net::SocketAddr> = match config.get_hostaddrs().first() {
        Some(ip) => vec![std::net::SocketAddr::new(*ip, port)],
        None => tokio::net::lookup_host((host.as_str(), port))
            .await
            .unwrap()
            .collect(),
    };
    for address in addresses {
        if tokio::net::TcpStream::connect(address).await.is_ok() {
            target = Some(address);
            break;
        }
    }
    let target = target.expect("no address of the database host answers");
    let relay = CutRelay::start(target).await;
    let through = tdb.through(url_through(&tdb.url, relay.address));
    assert_ne!(through.url, tdb.url);
    (relay, through)
}
