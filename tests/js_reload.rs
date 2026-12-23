//! Changed hook files are loaded before they replace the running ones. See `setup_flow.rs`
//! for how to point the tests at a database.
// (a restart after a change replaces the process, which needs Unix)
#![cfg(all(feature = "js", unix))]

mod common;

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::*;

/// The server process, stopped when the test ends.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn slonbase(dir: &Path, url: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_slonbase"));
    command
        .current_dir(dir)
        .env("SLONBASE_DATABASE_URL", url)
        .env("SLONBASE_CONFIG", dir.join("slonbase.toml"))
        .env("SLONBASE_STORAGE_PATH", dir.join("storage"))
        .env("SLONBASE_HOOKS_DIR", dir.join("hooks"))
        .env("SLONBASE_PROJECTS_PATH", dir.join("projects"))
        .env("SLONBASE_HOOKS_POOL", "2")
        .env("RUST_LOG", "info");
    command
}

fn serve(dir: &Path, url: &str, address: &str) -> Server {
    let log = std::fs::File::create(dir.join("server.log")).unwrap();
    let child = slonbase(dir, url)
        .args(["serve", "--bind", address])
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    Server(child)
}

/// The body of `GET path`, when the server answers 200.
fn get(address: &str, path: &str) -> Option<String> {
    let mut stream = std::net::TcpStream::connect(address).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    let (head, body) = answer.split_once("\r\n\r\n")?;
    head.starts_with("HTTP/1.1 200").then(|| body.to_string())
}

fn wait_for(address: &str, path: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while get(address, path).as_deref() != Some(expected) {
        assert!(
            Instant::now() < deadline,
            "{path} never answered {expected}: {:?}",
            get(address, path)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn hooks(version: &str) -> String {
    format!(
        "routerAdd('GET', '/api/js/version', (e) => \
         e.string(200, '{version} ' + require(`${{__hooks}}/lib.js`).name));"
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_hook_file_leaves_the_running_hooks_in_place() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = slonbase(dir.path(), &tdb.url).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&[
        "setup",
        "--email",
        ADMIN_EMAIL,
        "--password",
        ADMIN_PASSWORD,
    ]);
    run(&[
        "project",
        "create",
        "blog",
        "--email",
        ADMIN_EMAIL,
        "--password",
        ADMIN_PASSWORD,
    ]);
    let places = [
        (dir.path().join("hooks"), "/api/js/version"),
        (
            dir.path().join("projects/blog/hooks"),
            "/p/blog/api/js/version",
        ),
    ];
    for (hooks_dir, _) in &places {
        std::fs::create_dir_all(hooks_dir).unwrap();
        std::fs::write(
            hooks_dir.join("lib.js"),
            "module.exports = { name: 'lib' };",
        )
        .unwrap();
        std::fs::write(hooks_dir.join("main.pb.js"), hooks("v1")).unwrap();
    }
    let address = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let server = serve(dir.path(), &tdb.url, &address);

    for (hooks_dir, path) in &places {
        wait_for(&address, path, "v1 lib");
        // files that wouldn't start: a syntax error, a cron expression, a route of the API's
        for broken in [
            "routerAdd(".to_string(),
            hooks("v2") + "\ncronAdd('x', 'never', () => {});",
            hooks("v2") + "\nrouterAdd('GET', '/api/health', (e) => e.noContent());",
        ] {
            std::fs::write(hooks_dir.join("main.pb.js"), &broken).unwrap();
            std::thread::sleep(Duration::from_secs(4));
            assert_eq!(get(&address, path).as_deref(), Some("v1 lib"), "{broken}");
        }
        // corrected: the new version is served
        std::fs::write(hooks_dir.join("main.pb.js"), hooks("v3")).unwrap();
        wait_for(&address, path, "v3 lib");
    }
    let log = std::fs::read_to_string(dir.path().join("server.log")).unwrap();
    assert!(log.contains("the changed hook files don't load"), "{log}");
    drop(server);

    // a cold start with a broken file still fails
    std::fs::write(places[0].0.join("main.pb.js"), "routerAdd(").unwrap();
    let mut server = serve(dir.path(), &tdb.url, &address);
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the server started");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(!status.success());

    let client = tdb.pool().get().await.unwrap();
    let databases = client
        .query(
            "SELECT datname::text FROM pg_database WHERE datname = $1",
            &[&format!("{}_blog", tdb.name)],
        )
        .await
        .unwrap();
    for row in databases {
        let name: String = row.get(0);
        client
            .batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)"))
            .await
            .unwrap();
    }
    drop(client);
    tdb.drop_db().await;
}
