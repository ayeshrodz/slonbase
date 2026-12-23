//! The `slonbase superuser` commands. See `setup_flow.rs` for how to point the tests at a
//! database.

mod common;

use common::*;

/// Sign-in ignores the case of an address, and so do the commands.
#[tokio::test]
async fn an_address_written_in_another_case_is_found() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_slonbase"))
            .args(args)
            .arg("--config")
            .arg(dir.path().join("slonbase.toml"))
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
        "Admin@Example.com",
        "--password",
        "first-password-1",
    ]);
    assert!(ok, "{out}");
    let (ok, out) = run(&[
        "superuser",
        "upsert",
        "admin@example.com",
        "second-password-1",
    ]);
    assert!(ok && out.contains("Updated"), "{out}");
    let (ok, out) = run(&[
        "superuser",
        "update",
        "ADMIN@example.com",
        "third-password-1",
    ]);
    assert!(ok, "{out}");
    // (another superuser, so that the first one isn't the last)
    let (ok, out) = run(&[
        "superuser",
        "upsert",
        "other@example.com",
        "other-password-1",
    ]);
    assert!(ok, "{out}");
    let (ok, out) = run(&["superuser", "delete", "aDmin@example.com"]);
    assert!(ok, "{out}");
    let (ok, out) = run(&[
        "superuser",
        "update",
        "admin@example.com",
        "fourth-password-1",
    ]);
    assert!(!ok && out.contains("no superuser"), "{out}");
    tdb.drop_db().await;
}
