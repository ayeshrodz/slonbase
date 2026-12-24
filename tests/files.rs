//! File fields end to end: multipart uploads, serving, thumbnails, protected files and
//! cleanup. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

fn png(width: u32, height: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

struct Env {
    tdb: TestDb,
    app: Arc<App>,
    admin: String,
    dir: tempfile::TempDir,
}

impl Env {
    fn auth(&self) -> String {
        format!("Bearer {}", self.admin)
    }

    async fn upload(
        &self,
        method: &str,
        uri: &str,
        fields: &[(&str, &str)],
        files: &[(&str, &str, &[u8])],
    ) -> (StatusCode, Value) {
        let (content_type, body) = multipart(fields, files);
        let auth = self.auth();
        let (status, _, bytes) = raw_request(
            &self.app,
            method,
            uri,
            &[
                ("content-type", content_type.as_str()),
                ("authorization", auth.as_str()),
            ],
            body,
        )
        .await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn get(&self, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        raw_request(&self.app, "GET", uri, &[], vec![]).await
    }

    fn stored_files(&self) -> Vec<String> {
        let root = self.dir.path().join("storage");
        let mut out = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(
                        path.strip_prefix(&root)
                            .unwrap()
                            .to_string_lossy()
                            .to_string(),
                    );
                }
            }
        }
        out.sort();
        out
    }
}

async fn setup() -> Option<Env> {
    let tdb = TestDb::create().await?;
    let (app, admin, dir) = ready_app(&tdb).await;
    let env = Env {
        tdb,
        app,
        admin,
        dir,
    };
    let auth = env.auth();
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/collections",
        &[("authorization", auth.as_str())],
        Some(json!({
            "name": "docs",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "meta", "type": "json" },
                { "name": "avatar", "type": "file", "maxSize": 4096, "mimeTypes": ["image/png"], "thumbs": ["50x50", "0x20"] },
                { "name": "files", "type": "file", "maxSelect": 3 },
                { "name": "secret", "type": "file", "protected": true }
            ],
            "listRule": "", "viewRule": "@request.auth.id != '' || title = 'public'",
            "createRule": "", "updateRule": "", "deleteRule": ""
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    Some(env)
}

#[tokio::test]
async fn uploads_serving_and_thumbnails() {
    let Some(env) = setup().await else { return };
    let image = png(120, 60);

    let (status, record) = env
        .upload(
            "POST",
            "/api/collections/docs/records",
            &[("title", "public"), ("meta", r#"{"a": 1}"#)],
            &[
                ("avatar", "My Avatar.PNG", &image),
                ("files", "one.txt", b"first"),
                ("files", "two.txt", b"second"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record["title"], "public");
    assert_eq!(
        record["meta"],
        json!({ "a": 1 }),
        "JSON fields are parsed from form values"
    );
    let avatar = record["avatar"].as_str().unwrap().to_string();
    assert!(
        avatar.starts_with("my_avatar_") && avatar.ends_with(".png"),
        "{avatar}"
    );
    assert_eq!(record["files"].as_array().unwrap().len(), 2);
    let id = record["id"].as_str().unwrap().to_string();
    let base = format!("/api/files/docs/{id}");

    // the original, inline, with protective headers
    let (status, headers, bytes) = env.get(&format!("{base}/{avatar}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, image);
    assert_eq!(headers["content-type"], "image/png");
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("inline")
    );
    assert!(
        headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("sandbox")
    );
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let (_, headers, _) = env.get(&format!("{base}/{avatar}?download=1")).await;
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment")
    );
    let text = record["files"][0].as_str().unwrap();
    let (_, headers, bytes) = env.get(&format!("{base}/{text}")).await;
    assert_eq!(bytes, b"first");
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment"),
        "text isn't inline"
    );

    // thumbnails: allowed sizes are generated once and cached
    for (thumb, expected) in [
        ("50x50", (50, 50)),
        ("0x20", (40, 20)),
        ("100x100", (100, 100)),
    ] {
        let (status, _, bytes) = env.get(&format!("{base}/{avatar}?thumb={thumb}")).await;
        assert_eq!(status, StatusCode::OK);
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), expected, "{thumb}");
    }
    assert!(
        env.stored_files()
            .iter()
            .any(|f| f.contains("thumbs_") && f.ends_with(&format!("50x50_{avatar}")))
    );
    let (_, headers, bytes) = env.get(&format!("{base}/{avatar}?thumb=10x10")).await;
    assert_eq!(
        bytes, image,
        "sizes that aren't configured serve the original"
    );
    // ... and say so, with the sizes there are, for a client to read
    let why = headers["x-thumb-error"].to_str().unwrap();
    assert!(
        why.contains("\"10x10\"") && why.contains("100x100") && why.contains("50x50"),
        "{why}"
    );
    let (_, headers, _) = env.get(&format!("{base}/{avatar}?thumb=bogus")).await;
    assert!(
        headers["x-thumb-error"]
            .to_str()
            .unwrap()
            .contains("not a size")
    );
    // a thumbnail that was made has no such header, and a file can be shown by an app of another
    // origin, which may read the header
    let (_, headers, _) = env.get(&format!("{base}/{avatar}?thumb=50x50")).await;
    assert!(headers.get("x-thumb-error").is_none());
    assert_eq!(headers["cross-origin-resource-policy"], "cross-origin");
    let (_, headers, _) = raw_request(
        &env.app,
        "GET",
        &format!("{base}/{avatar}?thumb=10x10"),
        &[("origin", "https://app.example.com")],
        vec![],
    )
    .await;
    assert!(
        headers["access-control-expose-headers"]
            .to_str()
            .unwrap()
            .contains("X-Thumb-Error")
    );
    // a file that isn't a picture says why too: a text file (with a size that is allowed) and a
    // file that is called a picture but isn't one
    let text = record["files"][0].as_str().unwrap();
    let (status, headers, bytes) = env.get(&format!("{base}/{text}?thumb=100x100")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"first", "the original");
    let why = headers["x-thumb-error"].to_str().unwrap();
    assert!(
        why.contains("text/plain") && why.contains("can't be resized"),
        "{why}"
    );

    // unknown files and traversal attempts
    for bad in [
        format!("{base}/nope.png"),
        format!("{base}/..%2F..%2Fetc%2Fpasswd"),
        format!("/api/files/docs/missing/{avatar}"),
        format!("/api/files/nope/{id}/{avatar}"),
    ] {
        let (status, _, _) = env.get(&bad).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{bad}");
    }

    env.tdb.drop_db().await;
}

#[tokio::test]
async fn validation_updates_and_cleanup() {
    let Some(env) = setup().await else { return };
    let image = png(10, 10);

    // invalid uploads leave nothing behind
    for files in [
        vec![(
            "avatar",
            "big.png",
            [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 5000]].concat(),
        )],
        vec![("avatar", "fake.png", b"not an image".to_vec())],
        vec![
            ("files", "a.txt", b"a".to_vec()),
            ("files", "b.txt", b"b".to_vec()),
            ("files", "c.txt", b"c".to_vec()),
            ("files", "d.txt", b"d".to_vec()),
        ],
    ] {
        let refs: Vec<(&str, &str, &[u8])> = files
            .iter()
            .map(|(k, n, d)| (*k, *n, d.as_slice()))
            .collect();
        let (status, body) = env
            .upload("POST", "/api/collections/docs/records", &[], &refs)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["data"]["avatar"].is_object() || body["data"]["files"].is_object(),
            "{body}"
        );
    }
    assert!(env.stored_files().is_empty(), "{:?}", env.stored_files());

    let (_, record) = env
        .upload(
            "POST",
            "/api/collections/docs/records",
            &[],
            &[("avatar", "a.png", &image), ("files", "1.txt", b"1")],
        )
        .await;
    let id = record["id"].as_str().unwrap().to_string();
    let uri = format!("/api/collections/docs/records/{id}");
    let first_avatar = record["avatar"].as_str().unwrap().to_string();
    let one = record["files"][0].as_str().unwrap().to_string();

    // append, then remove by name, then replace the single file
    let (status, record) = env
        .upload(
            "PATCH",
            &uri,
            &[],
            &[("files+", "2.txt", b"2"), ("files+", "3.txt", b"3")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record["files"].as_array().unwrap().len(), 3);
    assert_eq!(record["files"][0], one.as_str());

    let auth = env.auth();
    let (status, record) = request(
        &env.app,
        "PATCH",
        &uri,
        &[("authorization", auth.as_str())],
        Some(json!({ "files-": [one] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record["files"].as_array().unwrap().len(), 2);
    let (status, _, _) = env.get(&format!("/api/files/docs/{id}/{one}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "removed files are deleted");

    // a thumbnail of the old avatar is deleted with it
    env.get(&format!("/api/files/docs/{id}/{first_avatar}?thumb=50x50"))
        .await;
    let (_, record) = env
        .upload("PATCH", &uri, &[], &[("avatar", "b.png", &image)])
        .await;
    assert_ne!(record["avatar"], first_avatar.as_str());
    assert!(
        !env.stored_files().iter().any(|f| f.contains(&first_avatar)),
        "{:?}",
        env.stored_files()
    );

    // a failed update keeps the old files and adds none
    let before = env.stored_files();
    let (status, _) = env
        .upload("PATCH", &uri, &[], &[("avatar", "x.txt", b"text")])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(env.stored_files(), before);

    // clearing with JSON
    let (_, record) = request(
        &env.app,
        "PATCH",
        &uri,
        &[("authorization", auth.as_str())],
        Some(json!({ "avatar": "" })),
    )
    .await;
    assert_eq!(record["avatar"], "");

    // deleting the record deletes its files
    let (status, _) = request(
        &env.app,
        "DELETE",
        &uri,
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        !env.stored_files().iter().any(|f| f.contains(&id)),
        "{:?}",
        env.stored_files()
    );

    env.tdb.drop_db().await;
}

#[tokio::test]
async fn protected_files() {
    let Some(env) = setup().await else { return };
    let (_, record) = env
        .upload(
            "POST",
            "/api/collections/docs/records",
            &[("title", "private")],
            &[("secret", "s.txt", b"top secret")],
        )
        .await;
    let id = record["id"].as_str().unwrap();
    let file = record["secret"].as_str().unwrap();
    let uri = format!("/api/files/docs/{id}/{file}");

    // the view rule requires auth: no token, a bad token -> not found
    assert_eq!(env.get(&uri).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        env.get(&format!("{uri}?token=garbage")).await.0,
        StatusCode::NOT_FOUND
    );
    // an auth token isn't a file token
    assert_eq!(
        env.get(&format!("{uri}?token={}", env.admin)).await.0,
        StatusCode::NOT_FOUND
    );

    let (status, _) = request(&env.app, "POST", "/api/files/token", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let auth = env.auth();
    let (_, token) = request(
        &env.app,
        "POST",
        "/api/files/token",
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    let token = token["token"].as_str().unwrap();
    let (status, headers, bytes) = env.get(&format!("{uri}?token={token}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"top secret");
    assert_eq!(headers["cache-control"], "private, no-store");

    env.tdb.drop_db().await;
}

#[tokio::test]
async fn byte_ranges() {
    let Some(env) = setup().await else { return };
    let content: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
    let (status, record) = env
        .upload(
            "POST",
            "/api/collections/docs/records",
            &[("title", "ranges")],
            &[("files", "data.bin", &content)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    let id = record["id"].as_str().unwrap();
    let name = record["files"][0].as_str().unwrap();
    let uri = format!("/api/files/docs/{id}/{name}");
    let get = |range: &'static str| {
        let uri = uri.clone();
        let env = &env;
        async move { raw_request(&env.app, "GET", &uri, &[("range", range)], vec![]).await }
    };

    // the whole file says that ranges are accepted
    let (status, headers, bytes) = env.get(&uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["accept-ranges"], "bytes");
    assert_eq!(bytes, content);

    for (range, start, end) in [
        ("bytes=0-99", 0, 99),
        ("bytes=10000-10009", 10_000, 10_009),
        ("bytes=19990-", 19_990, 19_999),
        ("bytes=-5", 19_995, 19_999),
        ("bytes=19000-999999", 19_000, 19_999),
    ] {
        let (status, headers, bytes) = get(range).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{range}");
        assert_eq!(
            headers["content-range"],
            format!("bytes {start}-{end}/20000").as_str(),
            "{range}"
        );
        assert_eq!(
            headers["content-length"],
            (end - start + 1).to_string().as_str()
        );
        assert_eq!(bytes, content[start..=end], "{range}");
        // the type is the file's, wherever the range starts
        assert_eq!(
            headers["content-type"], "application/octet-stream",
            "{range}"
        );
    }

    let (status, headers, _) = get("bytes=20000-").await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(headers["content-range"], "bytes */20000");

    // several ranges, or a malformed header: the whole file
    for range in ["bytes=0-1,5-6", "bytes=abc", "items=0-1"] {
        let (status, _, bytes) = get(range).await;
        assert_eq!(status, StatusCode::OK, "{range}");
        assert_eq!(bytes.len(), 20_000, "{range}");
    }
    env.tdb.drop_db().await;
}

#[tokio::test]
async fn removed_file_fields() {
    let Some(env) = setup().await else { return };
    let image = png(10, 10);
    let auth = env.auth();
    let headers = [("authorization", auth.as_str())];
    let mut names: Vec<(String, String)> = Vec::new(); // (field, file name)
    for _ in 0..2 {
        let (status, record) = env
            .upload(
                "POST",
                "/api/collections/docs/records",
                &[],
                &[
                    ("avatar", "a.png", &image),
                    ("files", "1.txt", b"1"),
                    ("files", "2.txt", b"2"),
                    ("secret", "s.txt", b"s"),
                ],
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{record}");
        let id = record["id"].as_str().unwrap();
        let avatar = record["avatar"].as_str().unwrap();
        env.get(&format!("/api/files/docs/{id}/{avatar}?thumb=50x50"))
            .await;
        names.push(("avatar".into(), avatar.into()));
        names.push(("secret".into(), record["secret"].as_str().unwrap().into()));
        for f in record["files"].as_array().unwrap() {
            names.push(("files".into(), f.as_str().unwrap().into()));
        }
    }
    let stored = |field: &str| -> usize {
        let files = env.stored_files();
        names
            .iter()
            .filter(|(f, _)| f == field)
            .filter(|(_, name)| files.iter().any(|stored| stored.contains(name.as_str())))
            .count()
    };
    assert_eq!(
        (stored("avatar"), stored("files"), stored("secret")),
        (2, 4, 2)
    );
    assert_eq!(
        env.stored_files()
            .iter()
            .filter(|f| f.contains("thumbs_"))
            .count(),
        2
    );
    let without = |collection: &Value, field: &str| -> Value {
        let fields: Vec<Value> = collection["fields"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["name"] != field)
            .cloned()
            .collect();
        Value::Array(fields)
    };

    // a failed update deletes nothing
    let (_, collection) = request(&env.app, "GET", "/api/collections/docs", &headers, None).await;
    let mut fields = without(&collection, "files");
    fields
        .as_array_mut()
        .unwrap()
        .push(json!({ "name": "bad", "type": "nope" }));
    let (status, _) = request(
        &env.app,
        "PATCH",
        "/api/collections/docs",
        &headers,
        Some(json!({ "fields": fields })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(stored("files"), 4);

    // removing a field deletes its files, and only its files
    let (status, body) = request(
        &env.app,
        "PATCH",
        "/api/collections/docs",
        &headers,
        Some(json!({ "fields": without(&collection, "files") })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (stored("avatar"), stored("files"), stored("secret")),
        (2, 0, 2)
    );

    // renaming one keeps them
    let mut fields = without(&body, "");
    for f in fields.as_array_mut().unwrap() {
        if f["name"] == "secret" {
            f["name"] = json!("private");
        }
    }
    let (status, body) = request(
        &env.app,
        "PATCH",
        "/api/collections/docs",
        &headers,
        Some(json!({ "fields": fields })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(stored("secret"), 2);

    // through an import too, thumbnails included
    let mut definition = body.clone();
    definition["fields"] = without(&body, "avatar");
    let (status, res) = request(
        &env.app,
        "PUT",
        "/api/collections/import",
        &headers,
        Some(json!({ "collections": [definition] })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!((stored("avatar"), stored("secret")), (0, 2));
    assert!(
        !env.stored_files().iter().any(|f| f.contains("thumbs_")),
        "{:?}",
        env.stored_files()
    );
    drop(env.app);
    env.tdb.drop_db().await;
}

/// A hostile file name can't place a file outside the record's directory or change what is
/// served: path parts are dropped and nothing is written outside the storage directory.
#[tokio::test]
async fn hostile_file_names_stay_inside_storage() {
    let Some(env) = setup().await else { return };
    let names = [
        "../../../etc/evil.txt",
        "..\\..\\evil.txt",
        "/etc/passwd",
        "a/b/c.txt",
        "..",
        "....//x",
        "evil\u{0}.txt",
        "x.txt\r\nSet-Cookie: a=b",
        "%2e%2e%2fevil.txt",
    ];
    // a sentinel just outside the storage directory, that must never change
    let storage = env.dir.path().to_path_buf();
    let outside = storage.join("outside.txt");
    std::fs::write(&outside, "untouched").unwrap();
    let mut stored = Vec::new();
    for name in names {
        let (status, record) = env
            .upload(
                "POST",
                "/api/collections/docs/records",
                &[("title", "public")],
                &[("files", name, b"payload")],
            )
            .await;
        if !status.is_success() {
            continue; // refusing the name is fine too
        }
        let Some(file) = record["files"][0].as_str().map(str::to_string) else {
            continue; // a name with nothing left after cleaning stores no file
        };
        assert!(
            !file.contains('/')
                && !file.contains('\\')
                && !file.contains("..")
                && !file.contains('\r')
                && !file.contains('\n')
                && !file.contains('\0'),
            "{name:?} was stored as {file:?}"
        );
        stored.push((record["id"].as_str().unwrap().to_string(), file));
    }
    assert!(
        !stored.is_empty(),
        "no hostile name was accepted at all: the test proves nothing"
    );
    for (id, file) in &stored {
        let (status, headers, bytes) = env.get(&format!("/api/files/docs/{id}/{file}")).await;
        assert_eq!(status, StatusCode::OK, "{file}");
        assert_eq!(bytes, b"payload");
        for (k, v) in headers.iter() {
            assert!(
                !v.to_str().unwrap_or_default().contains("Set-Cookie"),
                "header {k} carries an injected line: {v:?}"
            );
        }
        assert!(headers.get("set-cookie").is_none());
    }
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
    // nothing was created beside the storage directory or above it by the uploads
    for escaped in ["etc", "evil.txt", "passwd"] {
        assert!(
            !storage.join(escaped).exists(),
            "{escaped} appeared in {storage:?}"
        );
    }
    env.tdb.drop_db().await;
}

/// A replacement that fails validation changes nothing: the record keeps its old file, which is
/// still served, and no stray file is left behind.
#[tokio::test]
async fn a_failed_replacement_keeps_the_old_file() {
    let Some(env) = setup().await else { return };
    let image = png(10, 10);
    let (status, record) = env
        .upload(
            "POST",
            "/api/collections/docs/records",
            &[("title", "public")],
            &[("avatar", "keep.png", &image), ("files", "1.txt", b"1")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    let id = record["id"].as_str().unwrap().to_string();
    let avatar = record["avatar"].as_str().unwrap().to_string();
    let uri = format!("/api/collections/docs/records/{id}");
    let before = env.stored_files();

    // too big, not an image, and too many files at once: each refused, with a valid change beside
    for files in [
        vec![(
            "avatar",
            "big.png",
            [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 5000]].concat(),
        )],
        vec![("avatar", "fake.png", b"not an image".to_vec())],
        vec![
            ("files+", "a.txt", b"a".to_vec()),
            ("files+", "b.txt", b"b".to_vec()),
            ("files+", "c.txt", b"c".to_vec()),
            ("files+", "d.txt", b"d".to_vec()),
        ],
    ] {
        let refs: Vec<(&str, &str, &[u8])> = files
            .iter()
            .map(|(k, n, d)| (*k, *n, d.as_slice()))
            .collect();
        let (status, body) = env
            .upload("PATCH", &uri, &[("title", "changed")], &refs)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    // nothing changed: the title, the avatar, its file and the file set
    let auth = env.auth();
    let (status, now) = request(
        &env.app,
        "GET",
        &uri,
        &[("authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{now}");
    assert_eq!(now["title"], "public", "a refused update changed the title");
    assert_eq!(now["avatar"], avatar.as_str());
    assert_eq!(now["files"].as_array().unwrap().len(), 1);
    let (status, _, bytes) = env.get(&format!("/api/files/docs/{id}/{avatar}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, image);
    assert_eq!(env.stored_files(), before, "files were left behind or lost");
    env.tdb.drop_db().await;
}

// Requests for a thumbnail that isn't there yet, all at once (a client app's page of pictures):
// it is made once, and every one of them gets it.
#[tokio::test]
async fn concurrent_requests_for_one_thumbnail_make_it_once() {
    let Some(env) = setup().await else { return };
    slonbase::records::files::track_thumbs_made();
    // a picture big enough to take a while to decode, so the requests overlap
    let image = {
        let mut img = image::RgbImage::new(2400, 1600);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgb([
                (x / 9 % 251) as u8,
                (y / 9 % 241) as u8,
                ((x / 13 + y / 7) % 239) as u8,
            ]);
        }
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    };
    let (status, record) = env
        .upload(
            "POST",
            "/api/collections/docs/records",
            &[("title", "public")],
            &[("files", "big.png", &image)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    let id = record["id"].as_str().unwrap();
    let name = record["files"][0].as_str().unwrap();
    let uri = format!("/api/files/docs/{id}/{name}?thumb=100x100");
    let answers = futures_util::future::join_all((0..12).map(|_| env.get(&uri))).await;
    let first = &answers[0].2;
    for (status, headers, bytes) in &answers {
        assert_eq!(*status, StatusCode::OK);
        assert_eq!(bytes, first);
        assert!(headers.get("x-thumb-error").is_none());
    }
    assert_ne!(first, &image, "a thumbnail, not the original");
    assert_eq!(
        slonbase::records::files::thumbs_made(&format!("100x100_{name}")),
        1,
        "twelve requests, one thumbnail made"
    );
    // asked for again: read, not made again
    env.get(&uri).await;
    assert_eq!(
        slonbase::records::files::thumbs_made(&format!("100x100_{name}")),
        1
    );
}

#[tokio::test]
async fn a_file_name_the_record_does_not_have_is_an_error_and_names_set_the_order() {
    let Some(env) = setup().await else { return };
    let (status, record) = env
        .upload(
            "POST",
            "/api/collections/docs/records",
            &[("title", "public")],
            &[
                ("secret", "one.txt", b"first"),
                ("files", "a.txt", b"a"),
                ("files", "b.txt", b"b"),
                ("files", "c.txt", b"c"),
            ],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    let id = record["id"].as_str().unwrap().to_string();
    let uri = format!("/api/collections/docs/records/{id}");
    let auth = env.auth();
    let secret = record["secret"].as_str().unwrap().to_string();
    let names: Vec<String> = record["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap().to_string())
        .collect();
    let stored = env.stored_files();

    let patch = async |body: Value| {
        request(
            &env.app,
            "PATCH",
            &uri,
            &[("authorization", auth.as_str())],
            Some(body),
        )
        .await
    };

    // a stale name, a URL, a number, and one unknown name among known ones
    for (field, value) in [
        ("secret", json!("replaced_elsewhere.txt")),
        (
            "secret",
            json!(format!("http://localhost/api/files/docs/{id}/{secret}")),
        ),
        ("secret", json!(5)),
        ("files", json!([names[0], "unknown.txt"])),
        ("files", json!("unknown.txt")),
    ] {
        let (status, body) = patch(json!({ "title": "changed", field: value })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field} {value}: {body}");
        assert_eq!(
            body["data"][field]["code"], "validation_invalid_file",
            "{body}"
        );
    }
    // a create with a name is refused as well
    let (status, body) = request(
        &env.app,
        "POST",
        "/api/collections/docs/records",
        &[("authorization", auth.as_str())],
        Some(json!({ "secret": secret })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["data"]["secret"]["code"], "validation_invalid_file");
    assert_eq!(env.stored_files(), stored, "nothing was stored or removed");

    // the names set the order, a repeated name counts once
    let (status, body) = patch(json!({ "files": [names[2], names[0], names[1], names[2]] })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files"], json!([names[2], names[0], names[1]]));
    assert_eq!(body["secret"], json!(secret));
    assert_eq!(env.stored_files(), stored);

    // the same from a form, with an upload after the names
    let (status, body) = env
        .upload(
            "PATCH",
            &uri,
            &[("files", names[1].as_str()), ("files", names[2].as_str())],
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files"], json!([names[1], names[2]]));

    // empty values still clear
    for value in [json!(""), json!(null), json!([])] {
        let (status, body) = patch(json!({ "secret": value })).await;
        assert_eq!(status, StatusCode::OK, "{value}: {body}");
        assert_eq!(body["secret"], json!(""));
    }
}

/// What a browser sends for a file input without a selection is an empty value, not a file.
#[tokio::test]
async fn an_empty_file_input_is_not_an_upload() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, dir) = ready_app(&tdb).await;
    let env = Env {
        tdb,
        app,
        admin,
        dir,
    };
    let auth = env.auth();
    let headers = [("authorization", auth.as_str())];
    let post = async |uri: &str, body: Value| {
        let (status, res) = request(&env.app, "POST", uri, &headers, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    };
    post(
        "/api/collections",
        json!({ "name": "forms", "fields": [
            { "name": "one", "type": "file", "maxSelect": 1, "mimeTypes": ["image/png"] },
            { "name": "many", "type": "file", "maxSelect": 3 },
        ] }),
    )
    .await;
    post(
        "/api/collections",
        json!({ "name": "needed", "fields": [
            { "name": "one", "type": "file", "maxSelect": 1, "required": true },
        ] }),
    )
    .await;
    let empty: [(&str, &str, &[u8]); 2] = [("one", "", b""), ("many", "", b"")];

    let (status, record) = env
        .upload("POST", "/api/collections/forms/records", &[], &empty)
        .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert_eq!(record["one"], "", "{record}");
    assert_eq!(record["many"], json!([]), "{record}");
    assert!(env.stored_files().is_empty());

    let (status, res) = env
        .upload("POST", "/api/collections/needed/records", &[], &empty[..1])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(res["data"]["one"]["code"], "validation_required", "{res}");

    // an empty value: the files are removed, as in PocketBase, and nothing is stored in
    // their place
    let image = png(2, 2);
    let uri = format!(
        "/api/collections/forms/records/{}",
        record["id"].as_str().unwrap()
    );
    let (status, res) = env
        .upload(
            "PATCH",
            &uri,
            &[],
            &[("one", "a.png", &image), ("many", "", b"")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res["one"].as_str().unwrap().starts_with('a'), "{res}");
    let (status, res) = env.upload("PATCH", &uri, &[], &empty).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["one"], "", "{res}");

    // in a batch too
    let (status, res) = request(
        &env.app,
        "PATCH",
        "/api/settings",
        &headers,
        Some(json!({ "batch": { "enabled": true, "maxRequests": 6 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let payload = json!({ "requests": [
        { "method": "POST", "url": "/api/collections/forms/records" },
    ] })
    .to_string();
    let (status, res) = env
        .upload(
            "POST",
            "/api/batch",
            &[("@jsonPayload", &payload)],
            &[("requests.0.one", "", b"")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res[0]["body"]["one"], "", "{res}");

    // a null body is an empty one
    let (status, res) = env
        .upload("PATCH", &uri, &[], &[("one", "a.png", &image)])
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let payload = json!({ "requests": [{ "method": "PATCH", "url": uri, "body": null }] });
    let (status, res) = env
        .upload(
            "POST",
            "/api/batch",
            &[("@jsonPayload", &payload.to_string())],
            &[("requests.0.one", "", b"")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res[0]["body"]["one"], "", "{res}");
    env.tdb.drop_db().await;
}

/// The view rule of a protected file sees the download's query and headers, to require a value
/// and to exclude by one.
#[tokio::test]
async fn a_protected_file_rule_sees_the_query_and_headers() {
    let Some(env) = setup().await else { return };
    let auth = env.auth();
    let (status, res) = request(
        &env.app,
        "PATCH",
        "/api/collections/docs",
        &[("authorization", auth.as_str())],
        Some(json!({
            "viewRule": "@request.query.pass = 'open' && @request.headers.x_blocked != 'yes'",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, record) = env
        .upload(
            "POST",
            "/api/collections/docs/records",
            &[("title", "private")],
            &[("secret", "s.txt", b"top secret")],
        )
        .await;
    let id = record["id"].as_str().unwrap();
    let file = record["secret"].as_str().unwrap();
    let uri = format!("/api/files/docs/{id}/{file}");

    for (query, blocked, expected) in [
        ("?pass=open", None, StatusCode::OK),
        ("?pass=open", Some("yes"), StatusCode::NOT_FOUND),
        ("?pass=shut", None, StatusCode::NOT_FOUND),
        ("", None, StatusCode::NOT_FOUND),
    ] {
        let headers: Vec<(&str, &str)> = blocked.iter().map(|v| ("x-blocked", *v)).collect();
        let uri = format!("{uri}{query}");
        let (status, _, _) = raw_request(&env.app, "GET", &uri, &headers, vec![]).await;
        assert_eq!(status, expected, "{query} {blocked:?}");
    }
    env.tdb.drop_db().await;
}
