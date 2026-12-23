//! `import-pocketbase` with what it can't carry over, and with sources it can't write beside.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::path::Path;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;

const COLUMNS: &str = "id TEXT, system BOOLEAN, type TEXT, name TEXT, fields TEXT, indexes TEXT, \
     listRule TEXT, viewRule TEXT, createRule TEXT, updateRule TEXT, deleteRule TEXT, \
     options TEXT, created TEXT";

fn id_field() -> Value {
    json!({ "id": "f_id", "name": "id", "type": "text", "system": true, "primaryKey": true,
            "required": true, "min": 15, "max": 15, "pattern": "^[a-z0-9]+$",
            "autogeneratePattern": "[a-z0-9]{15}" })
}

fn text(name: &str) -> Value {
    json!({ "id": format!("f_{name}"), "name": name, "type": "text" })
}

/// A collection with one record, its rules being `[list, view, create]`.
fn collection(
    db: &rusqlite::Connection,
    name: &str,
    fields: &[Value],
    indexes: Value,
    rules: [Option<&str>; 3],
) {
    let columns: Vec<String> = fields
        .iter()
        .map(|f| format!("\"{}\" TEXT DEFAULT 'v'", f["name"].as_str().unwrap()))
        .collect();
    db.execute_batch(&format!(
        "CREATE TABLE {name} ({}); INSERT INTO {name} (id) VALUES ('aaaaaaaaaaaaaaa')",
        columns.join(", ")
    ))
    .unwrap();
    db.execute(
        "INSERT INTO _collections VALUES (?1, 0, 'base', ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, \
         '{}', '2024-01-01')",
        rusqlite::params![
            format!("c_{name}"),
            name,
            Value::from(fields.to_vec()).to_string(),
            indexes.to_string(),
            rules[0],
            rules[1],
            rules[2],
        ],
    )
    .unwrap();
}

fn data_db(dir: &Path, wal: bool) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(dir.join("data.db")).unwrap();
    if wal {
        db.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
    }
    db.execute_batch(&format!("CREATE TABLE _collections ({COLUMNS})"))
        .unwrap();
    db
}

#[tokio::test]
async fn what_cannot_be_carried_over_is_reported_and_the_rest_imported() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let pb_data = tempfile::tempdir().unwrap();
    let db = data_db(pb_data.path(), false);
    collection(
        &db,
        "posts",
        &[id_field(), text("title"), text("_priv")],
        json!([
            "CREATE INDEX idx_priv ON posts (_priv)",
            "CREATE INDEX idx_title ON posts (title)"
        ]),
        [
            Some("comments_via_post.id != ''"),
            Some("title != ''"),
            Some("@request.body.title:changed = false"),
        ],
    );
    collection(
        &db,
        "notes",
        &[id_field(), text("title")],
        json!([]),
        [Some("posts_via_note.id != ''"), Some(""), None],
    );
    drop(db);

    let core = app.core().unwrap();
    let report = slonbase::import_pb::run(&core, pb_data.path(), false)
        .await
        .unwrap();
    let report = report.to_string();
    for named in [
        "\"posts\": field \"_priv\"",
        "\"posts\": an index wasn't imported",
        "\"posts\": listRule",
        "\"posts\": createRule",
        "\"notes\": listRule",
    ] {
        assert!(report.contains(named), "{named}: {report}");
    }
    let auth = format!("Bearer {token}");
    let get = async |uri: &str| {
        request(&app, "GET", uri, &[("authorization", auth.as_str())], None).await
    };
    let (status, posts) = get("/api/collections/posts").await;
    assert_eq!(status, StatusCode::OK, "{posts}");
    assert_eq!(posts["listRule"], Value::Null);
    assert_eq!(posts["createRule"], Value::Null);
    assert_eq!(posts["viewRule"], "title != ''");
    assert!(
        posts["indexes"].to_string().contains("idx_title"),
        "{posts}"
    );
    let (_, notes) = get("/api/collections/notes").await;
    assert_eq!(notes["listRule"], Value::Null, "{notes}");
    assert_eq!(notes["viewRule"], "");
    for name in ["posts", "notes"] {
        let (_, list) = get(&format!("/api/collections/{name}/records")).await;
        assert_eq!(list["totalItems"], 1, "{list}");
    }
    tdb.drop_db().await;
}

/// A collection that signs in with a username keeps its index, and the field signs in, when
/// another collection's rule makes the import fall back to taking one thing at a time.
#[tokio::test]
async fn identity_fields_keep_their_indexes_when_something_else_is_left_out() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let pb_data = tempfile::tempdir().unwrap();
    let db = data_db(pb_data.path(), false);
    collection(
        &db,
        "posts",
        &[id_field(), text("title")],
        json!([]),
        [Some("comments_via_post.id != ''"), None, None],
    );
    let members = [
        id_field(),
        json!({ "id": "f_password", "name": "password", "type": "password", "system": true,
                "hidden": true }),
        json!({ "id": "f_tokenKey", "name": "tokenKey", "type": "text", "system": true,
                "hidden": true }),
        json!({ "id": "f_email", "name": "email", "type": "email", "system": true }),
        json!({ "id": "f_emailVisibility", "name": "emailVisibility", "type": "bool",
                "system": true }),
        json!({ "id": "f_verified", "name": "verified", "type": "bool", "system": true }),
        text("username"),
        text("nick"),
    ];
    let indexes = json!([
        "CREATE UNIQUE INDEX idx_tokenKey ON members (tokenKey)",
        "CREATE UNIQUE INDEX idx_email ON members (email) WHERE email != ''",
        "CREATE UNIQUE INDEX idx_username ON members (username COLLATE NOCASE)",
        "CREATE UNIQUE INDEX idx_nick ON members (nick) WHERE no_such_column = 1",
    ]);
    collection(&db, "members", &members, indexes, [None, None, None]);
    // none of their identity fields can be imported, and email signs in to neither
    for (name, mfa) in [("staff", false), ("vault", true)] {
        let indexes = json!([
            format!("CREATE UNIQUE INDEX idx_{name}_tokenKey ON {name} (tokenKey)"),
            format!("CREATE UNIQUE INDEX idx_{name}_email ON {name} (email) WHERE email != ''"),
            format!("CREATE UNIQUE INDEX idx_{name}_nick ON {name} (nick) WHERE nothing = 1"),
        ]);
        collection(&db, name, &members, indexes, [None, None, None]);
        db.execute(
            "UPDATE _collections SET type = 'auth', options = ?1 WHERE name = ?2",
            [
                json!({ "authRule": "",
                        "passwordAuth": { "enabled": true, "identityFields": ["nick"] },
                        "otp": { "enabled": mfa }, "mfa": { "enabled": mfa } })
                .to_string(),
                name.to_string(),
            ],
        )
        .unwrap();
    }
    db.execute(
        "UPDATE _collections SET type = 'auth', options = ?1 WHERE name = 'members'",
        [json!({ "passwordAuth": { "enabled": true,
                                   "identityFields": ["username", "nick"] } })
        .to_string()],
    )
    .unwrap();
    db.execute_batch(
        "UPDATE members SET username = 'anna', email = 'anna@example.com', tokenKey = 'k',
         password = '', emailVisibility = 0, verified = 0",
    )
    .unwrap();
    drop(db);

    let core = app.core().unwrap();
    let report = slonbase::import_pb::run(&core, pb_data.path(), false)
        .await
        .unwrap()
        .to_string();
    assert!(report.contains("\"posts\": listRule"), "{report}");
    assert!(
        report.contains("\"nick\" isn't an identity field"),
        "{report}"
    );
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let (status, members) = request(&app, "GET", "/api/collections/members", &headers, None).await;
    assert_eq!(status, StatusCode::OK, "{members}");
    assert_eq!(
        members["passwordAuth"]["identityFields"],
        json!(["username"])
    );
    assert!(
        members["indexes"].to_string().contains("idx_username"),
        "{members}"
    );
    let (_, staff) = request(&app, "GET", "/api/collections/staff", &headers, None).await;
    assert_eq!(staff["passwordAuth"]["enabled"], false, "{staff}");
    assert!(
        report.contains("\"staff\": password sign-in is off"),
        "{report}"
    );
    // (two methods are needed for the second factor: nobody signs in instead)
    let (_, vault) = request(&app, "GET", "/api/collections/vault", &headers, None).await;
    assert_eq!(vault["authRule"], Value::Null, "{vault}");
    assert_eq!(vault["mfa"]["enabled"], true, "{vault}");
    assert!(report.contains("\"vault\": nobody can sign in"), "{report}");
    tdb.drop_db().await;
}

/// The directory is read-only (or another user's), and no temporary directory exists, as in
/// the container images.
#[cfg(unix)]
#[tokio::test]
async fn a_read_only_directory_and_a_zip_import_without_a_temporary_directory() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    for wal in [false, true] {
        let Some(tdb) = TestDb::create().await else {
            return;
        };
        let (_app, _token, dir) = ready_app(&tdb).await;
        let pb_data = tempfile::tempdir().unwrap();
        let db = data_db(pb_data.path(), wal);
        collection(&db, "posts", &[id_field()], json!([]), [None; 3]);
        // (with the writer still open, its changes are in the WAL file; without it, none is left)
        let source = tempfile::tempdir().unwrap();
        for name in ["data.db", "data.db-wal"] {
            if pb_data.path().join(name).is_file() {
                std::fs::copy(pb_data.path().join(name), source.path().join(name)).unwrap();
            }
        }
        assert_eq!(source.path().join("data.db-wal").is_file(), wal);
        drop(db);
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(source.path(), mode(0o555)).unwrap();
        let archive = dir.path().join("pb.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        for name in ["data.db", "data.db-wal"] {
            if let Ok(content) = std::fs::read(source.path().join(name)) {
                zip.start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(&content).unwrap();
            }
        }
        zip.finish().unwrap();

        let import = |from: &Path| {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_slonbase"))
                .arg("import-pocketbase")
                .arg(from)
                .arg("--no-settings")
                .arg("--config")
                .arg(dir.path().join("config.toml"))
                .arg("--backups-path")
                .arg(dir.path().join("backups"))
                .env("SLONBASE_DATABASE_URL", &tdb.url)
                .env("TMPDIR", "/nonexistent")
                .env("RUST_LOG", "error")
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success() && text.contains("posts: 1 record"),
                "wal {wal}, {}: {text}",
                from.display()
            );
        };
        import(source.path());
        let client = tdb.pool().get().await.unwrap();
        client
            .batch_execute(
                "DROP TABLE slonbase.posts; DELETE FROM _slonbase.collections WHERE name = 'posts'",
            )
            .await
            .unwrap();
        import(&archive);
        let scratch: Vec<_> = std::fs::read_dir(dir.path().join("backups"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(scratch.is_empty(), "{scratch:?}");
        std::fs::set_permissions(source.path(), mode(0o755)).unwrap();
        drop(client);
        tdb.drop_db().await;
    }
}
