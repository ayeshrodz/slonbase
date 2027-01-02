use super::*;

/// `setup` keeps writing what it wrote before: through a link.
#[cfg(unix)]
#[test]
fn saving_replaces_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let (real, path) = (dir.path().join("real.toml"), dir.path().join("config.toml"));
    fs::write(&real, "# kept\n").unwrap();
    std::os::unix::fs::symlink(&real, &path).unwrap();
    save(&path, &Config::default()).unwrap();
    assert!(!path.symlink_metadata().unwrap().is_symlink());
    assert!(fs::read_to_string(&path).unwrap().starts_with("# kept\n"));
    assert_eq!(fs::read_to_string(&real).unwrap(), "# kept\n");
}

/// `setup` writes an existing file with the writer `config set` uses.
#[test]
fn saving_over_a_file_changes_only_what_differs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let written = "# kept\n[server]\nbind = \"127.0.0.1:1\" # why\n\n[database]\n\
                   max_connections = 16\n";
    fs::write(&path, written).unwrap();
    let mut config = read(&path, Overrides::default()).unwrap().file;
    config.database.url = Some("postgres://localhost/app".into());
    save(&path, &config).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("{written}url = \"postgres://localhost/app\"\n")
    );
}

/// A parse error names the place, not the line's text, which may hold a password.
#[test]
fn a_parse_error_does_not_repeat_the_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "[database]\nurl = postgres://u:hunter2@h/db\n").unwrap();
    let error = format!("{:#}", read(&path, Overrides::default()).unwrap_err());
    assert!(error.contains("line 2"), "{error}");
    assert!(!error.contains("hunter2"), "{error}");
}

#[test]
fn kept_paths_are_the_given_ones_as_absolute_and_leave_what_the_file_sets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    // a file somebody wrote: a bind address and one folder of its own
    fs::write(
        &path,
        "[server]\nbind = \"127.0.0.1:1\"\n\n[storage]\npath = \"mine\"\n",
    )
    .unwrap();
    let loaded = read(
        &path,
        Overrides {
            storage_path: Some("from-flag".into()),
            backups_path: Some("rel/backups".into()),
            hooks_dir: Some(dir.path().join("hooks")),
            ..Default::default()
        },
    )
    .unwrap();
    let mut file = loaded.file.clone();
    keep_paths(&mut file, &loaded.effective, &path);
    // set by the file: as it is, whatever a flag says
    assert_eq!(file.storage.path, PathBuf::from("mine"));
    // given and not set by it: written, as an absolute path
    assert_eq!(
        file.backups.path,
        std::path::absolute("rel/backups").unwrap()
    );
    assert_eq!(file.hooks.dir, dir.path().join("hooks"));
    // not given: the default stays (relative, so that it moves with its folder)
    let defaults = Config::default();
    assert_eq!(file.migrations.dir, defaults.migrations.dir);
    assert_eq!(file.projects.path, defaults.projects.path);
    assert!(!file.migrations.dir.is_absolute());
    // (and with no file, only what was given is written)
    let mut fresh = Config::default();
    keep_paths(&mut fresh, &loaded.effective, &dir.path().join("none.toml"));
    assert!(fresh.storage.path.is_absolute());
    assert_eq!(fresh.migrations.dir, defaults.migrations.dir);
}

/// A switch given as `false` (by a flag or the environment) turns off what the file turns
/// on, and the other way round.
#[test]
fn switches_override_the_file_both_ways() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    for on in [true, false] {
        fs::write(
            &path,
            format!(
                "[server]\nsql_console = {on}\nsql_console_writes = {on}\n\
                 compression = {on}\ndev = {on}\n"
            ),
        )
        .unwrap();
        let overrides = Overrides {
            sql_console: Some(!on),
            sql_console_writes: Some(!on),
            compression: Some(!on),
            dev: Some(!on),
            ..Default::default()
        };
        let server = read(&path, overrides).unwrap().effective.server;
        let kept = read(&path, Overrides::default()).unwrap().effective.server;
        for (server, expected) in [(server, !on), (kept, on)] {
            assert_eq!(server.sql_console, expected);
            assert_eq!(server.sql_console_writes, expected);
            assert_eq!(server.compression, expected);
            assert_eq!(server.dev, expected);
        }
    }
}

#[test]
fn missing_file_uses_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = read(&dir.path().join("config.toml"), Overrides::default()).unwrap();
    assert_eq!(loaded.effective, Config::default());
    assert!(!loaded.database_url_locked);
}

#[test]
fn overrides_win_but_are_not_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        "[server]\nbind = \"0.0.0.0:9000\"\n[database]\nurl = \"postgres://file\"\n",
    )
    .unwrap();

    let loaded = load(
        &path,
        Overrides {
            database_url: Some("postgres://env".into()),
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(loaded.effective.server.bind, "0.0.0.0:9000");
    assert_eq!(
        loaded.effective.database.url.as_deref(),
        Some("postgres://env")
    );
    assert_eq!(loaded.file.database.url.as_deref(), Some("postgres://file"));
    assert!(loaded.database_url_locked);
}

#[test]
fn rejects_unknown_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "[database]\nurll = \"typo\"\n").unwrap();
    assert!(read(&path, Overrides::default()).is_err());
}

#[test]
fn the_job_reserve_is_part_of_max_connections() {
    let with = |max, jobs| DatabaseConfig {
        max_connections: max,
        job_connections: jobs,
        ..Default::default()
    };
    // not set: 2, or 1 for a small pool
    assert_eq!(with(16, None).job_reserve(), 2);
    assert_eq!(with(16, None).api_connections(), 14);
    assert_eq!(with(8, None).job_reserve(), 2);
    assert_eq!(with(7, None).job_reserve(), 1);
    assert_eq!(with(4, None).api_connections(), 3);
    // the API always keeps one
    assert_eq!(with(1, None).job_reserve(), 0);
    assert_eq!(with(2, Some(5)).job_reserve(), 1);
    // 0: none reserved
    assert_eq!(with(16, Some(0)).job_reserve(), 0);
    assert_eq!(with(16, Some(0)).api_connections(), 16);
    assert_eq!(with(16, Some(4)).job_reserve(), 4);
}

#[test]
fn a_written_file_has_no_new_setting_left_at_its_default() {
    // (so an earlier version, which refuses settings it doesn't know, still reads it)
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    save(&path, &Config::default()).unwrap();
    let written = fs::read_to_string(&path).unwrap();
    for key in [
        "timeout_seconds",
        "memory_limit_mb",
        "guard_http",
        "allow_hosts",
        "s3_allow_hosts",
        "oauth2_allow_hosts",
        "realtime_max_connections",
        "realtime_max_connections_per_ip",
        "realtime_idle_timeout_seconds",
        "realtime_max_timeout_seconds",
        "request_body_timeout_seconds",
        "request_body_min_bytes_per_second",
        "response_write_timeout_seconds",
        "db_wait_seconds",
        "files_dir",
        "job_connections",
        "dev",
        "security",
        "profile",
        "tls_key_exchange",
        "require_backup_encryption",
        "password_hash",
        "argon2",
        "recipient",
    ] {
        assert!(!written.contains(key), "{key} in:\n{written}");
    }
    let mut set = Config::default();
    set.database.job_connections = Some(2);
    set.hooks.timeout_seconds = 30;
    save(&path, &set).unwrap();
    assert_eq!(read(&path, Overrides::default()).unwrap().file, set);
}

#[test]
fn security_profile_and_key_exchange() {
    use crate::tls::KeyExchange;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let read = |body: &str, overrides: Overrides| {
        fs::write(&path, body).unwrap();
        read(&path, overrides)
    };
    let key_exchange = |l: Loaded| l.effective.security.key_exchange();
    assert_eq!(
        key_exchange(read("", Overrides::default()).unwrap()),
        KeyExchange::Hybrid
    );
    let hardened = "[security]\nprofile = \"hardened\"\n";
    assert_eq!(
        key_exchange(read(hardened, Overrides::default()).unwrap()),
        KeyExchange::PqRequired
    );
    // a setting wins over the profile, and a flag over the file
    let both = "[security]\nprofile = \"hardened\"\ntls_key_exchange = \"hybrid\"\n";
    assert_eq!(
        key_exchange(read(both, Overrides::default()).unwrap()),
        KeyExchange::Hybrid
    );
    let flag = Overrides {
        tls_key_exchange: Some("classical".into()),
        ..Overrides::default()
    };
    assert_eq!(
        key_exchange(read(hardened, flag).unwrap()),
        KeyExchange::Classical
    );
    assert!(
        read(
            "[security]\ntls_key_exchange = \"quantum\"\n",
            Overrides::default()
        )
        .is_err()
    );
    let bad = Overrides {
        security_profile: Some("paranoid".into()),
        ..Overrides::default()
    };
    assert!(read("", bad).is_err());
}

#[test]
fn security_password_hash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let read = |body: &str, overrides: Overrides| {
        fs::write(&path, body).unwrap();
        read(&path, overrides)
    };
    let hash = |l: Loaded| l.effective.security.password_hash();
    assert_eq!(
        hash(read("", Overrides::default()).unwrap()),
        PasswordHash::Bcrypt
    );
    let hardened = "[security]\nprofile = \"hardened\"\n";
    assert_eq!(
        hash(read(hardened, Overrides::default()).unwrap()),
        PasswordHash::Argon2id
    );
    // a setting wins over the profile, and a flag over the file
    let both = "[security]\nprofile = \"hardened\"\npassword_hash = \"bcrypt\"\n";
    assert_eq!(
        hash(read(both, Overrides::default()).unwrap()),
        PasswordHash::Bcrypt
    );
    let flag = Overrides {
        password_hash: Some("argon2id".into()),
        ..Overrides::default()
    };
    assert_eq!(hash(read(both, flag).unwrap()), PasswordHash::Argon2id);
    let bad = Overrides {
        password_hash: Some("md5".into()),
        ..Overrides::default()
    };
    assert!(read("", bad).is_err());
    assert!(
        read(
            "[security]\npassword_hash = \"scrypt\"\n",
            Overrides::default()
        )
        .is_err()
    );
    // the cost has to stay in a range a login can afford
    for body in [
        "[security]\nargon2_memory_mib = 0\n",
        "[security]\nargon2_memory_mib = 257\n",
        "[security]\nargon2_iterations = 11\n",
        "[security]\nargon2_parallelism = 17\n",
        // each is allowed alone, but the verifier refuses the product (1 GiB of passes)
        "[security]\nargon2_memory_mib = 256\nargon2_iterations = 5\n",
    ] {
        assert!(read(body, Overrides::default()).is_err(), "{body}");
    }
    let tuned = read(
        "[security]\nargon2_memory_mib = 64\nargon2_iterations = 3\nargon2_parallelism = 2\n",
        Overrides::default(),
    )
    .unwrap();
    assert_eq!(tuned.effective.security.argon2_params(), (64 * 1024, 3, 2));
}

#[test]
fn save_roundtrips_with_private_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("config.toml");
    let mut config = Config::default();
    config.database.url = Some("postgres://u:secret@db/app".into());

    save(&path, &config).unwrap();
    save(&path, &config).unwrap(); // overwriting works too

    let loaded = read(&path, Overrides::default()).unwrap();
    assert_eq!(loaded.file, config);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // no temp files left behind
    let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty());
}
