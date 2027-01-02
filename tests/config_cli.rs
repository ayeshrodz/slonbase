//! The `slonbase config` commands. They need no database.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const HAND_WRITTEN: &str = r#"# my server
[server]
bind = "127.0.0.1:9000" # behind the proxy

[database]
url = "postgres://app:s3cret-pw@db.example.com:5432/app?sslmode=require"
"#;

struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

/// `slonbase <args>` in `dir`, with nothing of the caller's environment that configures it.
fn run_with(dir: &Path, args: &[&str], env: &[(&str, &str)], stdin: &str) -> Run {
    let mut command = Command::new(env!("CARGO_BIN_EXE_slonbase"));
    command.current_dir(dir).args(args).env("RUST_LOG", "error");
    for (name, _) in std::env::vars() {
        if name.starts_with("SLONBASE_") {
            command.env_remove(name);
        }
    }
    command.env("HOME", dir);
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // (a command that reads nothing may be gone before this is written)
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let output = child.wait_with_output().unwrap();
    Run {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn run(dir: &Path, args: &[&str]) -> Run {
    run_with(dir, args, &[], "")
}

fn hand_written() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("slonbase.toml"), HAND_WRITTEN).unwrap();
    dir
}

fn file(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("slonbase.toml")).unwrap()
}

#[test]
fn show_lists_values_and_where_they_come_from_without_secrets() {
    let dir = hand_written();
    let out = run_with(
        dir.path(),
        &["config", "show"],
        &[("SLONBASE_HOOKS_POOL", "3")],
        "",
    );
    assert!(out.ok, "{}", out.stderr);
    for line in [
        "server.bind = \"127.0.0.1:9000\"  # file",
        "hooks.pool_size = 3  # flag or environment",
        "database.max_connections = 16  # default",
        "database.url = \"postgres://app:********@db.example.com:5432/app?sslmode=require\"  # file",
        "server.encryption_key  # not set",
    ] {
        assert!(
            out.stdout.lines().any(|l| l == line),
            "{line}:\n{}",
            out.stdout
        );
    }
    assert!(!out.stdout.contains("s3cret-pw"), "{}", out.stdout);
    assert!(out.stderr.contains("slonbase.toml"), "{}", out.stderr);
}

#[test]
fn get_prints_one_value() {
    let dir = hand_written();
    let out = run(dir.path(), &["config", "get", "server.bind"]);
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(out.stdout, "127.0.0.1:9000\n");
    let out = run(dir.path(), &["config", "get", "database.url"]);
    assert!(out.stdout.contains("********"), "{}", out.stdout);
    let out = run(dir.path(), &["config", "get", "server.nothing"]);
    assert!(!out.ok);
    assert!(out.stderr.contains("no setting"), "{}", out.stderr);
}

#[test]
fn set_and_unset_touch_only_their_key() {
    let dir = hand_written();
    let out = run(dir.path(), &["config", "set", "server.bind", "0.0.0.0:80"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stderr.contains("Restart slonbase"), "{}", out.stderr);
    assert_eq!(
        file(dir.path()),
        HAND_WRITTEN.replace("127.0.0.1:9000", "0.0.0.0:80")
    );

    // a key of a section the file doesn't have, by its type
    let out = run(dir.path(), &["config", "set", "hooks.pool_size", "4"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(
        file(dir.path()).ends_with("[hooks]\npool_size = 4\n"),
        "{}",
        file(dir.path())
    );
    let out = run(
        dir.path(),
        &["config", "set", "storage.s3_allow_hosts", "[\"minio\"]"],
    );
    assert!(out.ok, "{}", out.stderr);
    assert!(file(dir.path()).contains("s3_allow_hosts = [\"minio\"]"));

    // digits for a setting that is text stay text
    let out = run(
        dir.path(),
        &["config", "set", "server.sql_console_role", "123"],
    );
    assert!(out.ok, "{}", out.stderr);
    assert!(file(dir.path()).contains("sql_console_role = \"123\""));

    for key in [
        "hooks.pool_size",
        "storage.s3_allow_hosts",
        "server.sql_console_role",
    ] {
        let out = run(dir.path(), &["config", "unset", key]);
        assert!(out.ok, "{}", out.stderr);
    }
    // (a section left empty goes too)
    assert_eq!(
        file(dir.path()),
        HAND_WRITTEN.replace("127.0.0.1:9000", "0.0.0.0:80")
    );
    let out = run(dir.path(), &["config", "unset", "hooks.pool_size"]);
    assert!(out.ok, "{}", out.stderr);
    assert!(out.stderr.contains("not in the file"), "{}", out.stderr);
}

#[test]
fn what_the_server_would_refuse_is_not_written() {
    let dir = hand_written();
    for (key, value) in [
        ("server.bind", "nonsense"),
        ("server.metrics_bind", "localhost"),
        ("database.max_connections", "0"),
        ("database.max_connections", "many"),
        ("security.profile", "loose"),
        ("hooks.watch", "yes"),
        ("server.nothing", "1"),
    ] {
        let out = run(dir.path(), &["config", "set", key, value]);
        assert!(!out.ok, "{key} = {value} was taken");
        assert_eq!(file(dir.path()), HAND_WRITTEN, "{key} = {value}");
    }
}

#[test]
fn a_secret_is_read_from_the_input_never_from_the_arguments() {
    let dir = hand_written();
    let out = run(
        dir.path(),
        &["config", "set", "database.url", "postgres://u:in-argv@h/db"],
    );
    assert!(!out.ok);
    assert_eq!(file(dir.path()), HAND_WRITTEN);

    let out = run_with(
        dir.path(),
        &["config", "set", "database.url"],
        &[],
        "postgres://u:piped-pw@h/db\n",
    );
    assert!(out.ok, "{}", out.stderr);
    assert!(file(dir.path()).contains("url = \"postgres://u:piped-pw@h/db\""));
    assert!(!out.stdout.contains("piped-pw") && !out.stderr.contains("piped-pw"));

    // a refused secret isn't repeated
    let out = run_with(
        dir.path(),
        &["config", "set", "server.encryption_key"],
        &[],
        "too-short-key\n",
    );
    assert!(!out.ok);
    assert!(!out.stderr.contains("too-short-key"), "{}", out.stderr);
}

#[test]
fn validate_checks_the_file_as_a_start_would() {
    let dir = hand_written();
    let out = run(dir.path(), &["config", "validate"]);
    assert!(out.ok, "{}", out.stderr);
    std::fs::write(
        dir.path().join("slonbase.toml"),
        "[database]\nmax_connections = 0\n",
    )
    .unwrap();
    let out = run(dir.path(), &["config", "validate"]);
    assert!(!out.ok);
    assert!(out.stderr.contains("max_connections"), "{}", out.stderr);

    let empty = tempfile::tempdir().unwrap();
    let out = run(empty.path(), &["config", "validate", "--config", "no.toml"]);
    assert!(!out.ok);
    assert!(out.stderr.contains("no.toml"), "{}", out.stderr);
}

#[cfg(unix)]
#[test]
fn the_file_keeps_its_mode_and_a_link_is_not_written_through() {
    use std::os::unix::fs::PermissionsExt;
    let dir = hand_written();
    let path = dir.path().join("slonbase.toml");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let out = run(dir.path(), &["config", "set", "server.bind", "0.0.0.0:80"]);
    assert!(out.ok, "{}", out.stderr);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o640);

    std::fs::rename(&path, dir.path().join("real.toml")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("real.toml"), &path).unwrap();
    let out = run(dir.path(), &["config", "set", "server.bind", "0.0.0.0:81"]);
    assert!(!out.ok);
    assert!(out.stderr.contains("link"), "{}", out.stderr);
    assert!(path.symlink_metadata().unwrap().file_type().is_symlink());
}

#[test]
fn validate_and_set_refuse_what_only_a_start_would_find() {
    let dir = tempfile::tempdir().unwrap();
    for text in [
        "[server]\nhttp_ca_file = \"/nonexistent.pem\"\n",
        "[database]\nca_file = \"/nonexistent.pem\"\n",
        "[security]\nprofile = \"hardened\"\n\n[database]\n\
         url = \"postgres://u@db.example.com/app?sslmode=disable\"\n",
        "[database]\nstatement_timeout = 3000000\n",
    ] {
        std::fs::write(dir.path().join("slonbase.toml"), text).unwrap();
        let out = run(dir.path(), &["config", "validate"]);
        assert!(!out.ok, "{text}");
    }
    std::fs::write(dir.path().join("slonbase.toml"), HAND_WRITTEN).unwrap();
    for (key, value) in [
        ("server.http_ca_file", "/nonexistent.pem"),
        ("database.statement_timeout", "3000000"),
        ("server.bind", "http://h:80"),
        ("server.bind", "::1"),
        ("server.bind", "[::1:8090"),
    ] {
        let out = run(dir.path(), &["config", "set", key, value]);
        assert!(!out.ok, "{key} = {value} was taken");
        assert_eq!(file(dir.path()), HAND_WRITTEN);
    }
}

#[test]
fn no_error_repeats_a_secret() {
    let dir = tempfile::tempdir().unwrap();
    for text in [
        "database = \"postgres://u:hunter2@h/db\"\n",
        "[server]\nencryption_key = 9182736450\n",
    ] {
        std::fs::write(dir.path().join("slonbase.toml"), text).unwrap();
        let out = run(dir.path(), &["config", "validate"]);
        assert!(!out.ok);
        assert!(
            !out.stderr.contains("hunter2") && !out.stderr.contains("9182736450"),
            "{}",
            out.stderr
        );
    }
    let out = run(
        dir.path(),
        &["config", "set", "database.url=postgres://u:hunter2@h/db"],
    );
    assert!(!out.ok);
    assert!(!out.stderr.contains("hunter2"), "{}", out.stderr);
}

#[test]
fn unset_leaves_the_comments() {
    let dir = tempfile::tempdir().unwrap();
    for (before, after) in [
        (
            "# head\n[server]\n# why we listen here\nbind = \"a:1\" # gone with its line\n\
             dev = true\n",
            "# head\n[server]\n# why we listen here\ndev = true\n",
        ),
        ("# head\nserver.bind = \"a:1\"\n", "# head\n"),
        (
            "server = { bind = \"a:1\" } # note\n",
            "server = {} # note\n",
        ),
        (
            "[server]\r\nbind = \"a:1\"\r\n# end\r\n",
            "[server]\r\n# end\r\n",
        ),
    ] {
        std::fs::write(dir.path().join("slonbase.toml"), before).unwrap();
        let out = run(dir.path(), &["config", "unset", "server.bind"]);
        assert!(out.ok, "{}", out.stderr);
        assert_eq!(file(dir.path()), after, "{before:?}");
    }
}

#[test]
fn set_keeps_line_endings_and_a_byte_order_mark() {
    let dir = tempfile::tempdir().unwrap();
    let before = "\u{feff}[server]\r\nbind = \"a:1\"\r\n";
    std::fs::write(dir.path().join("slonbase.toml"), before).unwrap();
    let out = run(dir.path(), &["config", "set", "server.bind", "b:2"]);
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(file(dir.path()), before.replace("a:1", "b:2"));
}

#[cfg(unix)]
#[test]
fn a_secret_written_into_a_file_others_may_read_closes_it_to_them() {
    use std::os::unix::fs::PermissionsExt;
    let dir = hand_written();
    let path = dir.path().join("slonbase.toml");
    std::fs::write(&path, "[server]\nbind = \"a:1\"\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert!(run(dir.path(), &["config", "set", "server.bind", "b:2"]).ok);
    assert_eq!(mode(), 0o644);
    let out = run_with(
        dir.path(),
        &["config", "set", "database.url"],
        &[],
        "postgres://u:pw@h/db\n",
    );
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(mode(), 0o640);
}

#[test]
fn what_is_added_to_a_file_of_comments_goes_under_them() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("slonbase.toml"), "# mine\n").unwrap();
    let out = run(dir.path(), &["config", "set", "server.bind", "a:1"]);
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(file(dir.path()), "# mine\n\n[server]\nbind = \"a:1\"\n");
}
