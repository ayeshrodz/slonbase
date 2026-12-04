//! File storage in S3 end to end. Needs PostgreSQL (see `setup_flow.rs`) and an
//! S3-compatible server: `SLONBASE_TEST_S3_ENDPOINT` (path-style, e.g. MinIO at
//! `http://127.0.0.1:9000`), `SLONBASE_TEST_S3_ACCESS_KEY` and `SLONBASE_TEST_S3_SECRET`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;
use slonbase::s3;

fn s3_config(bucket: &str) -> Option<s3::Config> {
    let endpoint = std::env::var("SLONBASE_TEST_S3_ENDPOINT").ok()?;
    // the test server runs on this machine, which is a private address
    s3::allow_private_hosts(&["127.0.0.1".into(), "localhost".into()]);
    Some(s3::Config {
        endpoint,
        bucket: bucket.into(),
        region: std::env::var("SLONBASE_TEST_S3_REGION").unwrap_or_else(|_| "us-east-1".into()),
        access_key: std::env::var("SLONBASE_TEST_S3_ACCESS_KEY").unwrap_or_default(),
        secret: std::env::var("SLONBASE_TEST_S3_SECRET").unwrap_or_default(),
        force_path_style: true,
    })
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(width, height, image::Rgb([10, 120, 200]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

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

async fn upload(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    files: &[(&str, &str, &[u8])],
) -> (StatusCode, Value) {
    let (content_type, body) = multipart(&[("title", "x")], files);
    let auth = format!("Bearer {token}");
    let (status, _, bytes) = raw_request(
        app,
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

async fn sorted(client: &s3::Client, prefix: &str) -> Vec<String> {
    let mut keys = client.list(prefix).await.unwrap();
    keys.sort();
    keys
}

// one test, so both flows run on one runtime: the server's HTTP client is shared, and a
// connection it pooled on a finished test's runtime can't be used from another
#[tokio::test]
async fn s3_end_to_end() {
    files_in_s3().await;
    presigned_downloads_from_s3().await;
}

async fn files_in_s3() {
    let bucket = format!("slonbase-test-{}", slonbase::ids::random_id(8));
    let Some(config) = s3_config(&bucket) else {
        eprintln!("skipping: SLONBASE_TEST_S3_ENDPOINT is not set");
        return;
    };
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let bucket_client = s3::Client::new(config.clone()).unwrap();
    bucket_client.create_bucket().await.unwrap();

    let (app, token, dir) = ready_app(&tdb).await;
    // a second instance on the same database
    let (_dir2, config2) = temp_config();
    let second = new_app(&config2, Some(tdb.url.clone()));
    second.bootstrap().await.unwrap();

    // disabled by default
    let (_, settings) = admin(&app, &token, "GET", "/api/settings", None).await;
    assert_eq!(settings["s3"]["enabled"], false);
    let (status, _) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/test/s3",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // validation
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "s3": { "enabled": true, "endpoint": "ftp://nope" } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    for key in [
        "/data/s3/bucket",
        "/data/s3/region",
        "/data/s3/accessKey",
        "/data/s3/secret",
    ] {
        assert!(res.pointer(key).is_some(), "{key}: {res}");
    }

    let s3_settings = json!({
        "enabled": true,
        "bucket": config.bucket,
        "region": config.region,
        "endpoint": config.endpoint,
        "accessKey": config.access_key,
        "secret": config.secret,
        "forcePathStyle": true,
    });
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "s3": s3_settings })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["s3"]["secret"], "", "the secret is never returned");
    assert_eq!(res["s3"]["accessKey"], config.access_key.as_str());
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/test/s3",
        Some(json!({ "filesystem": "storage" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert!(
        sorted(&bucket_client, "").await.is_empty(),
        "the test file is removed"
    );

    // uploads go to the bucket
    admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "docs",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "image", "type": "file", "maxSelect": 1, "thumbs": ["50x50"] }
            ],
            "listRule": "", "viewRule": ""
        })),
    )
    .await;
    let (_, collection) = admin(&app, &token, "GET", "/api/collections/docs", None).await;
    let cid = collection["id"].as_str().unwrap().to_string();
    let original = png(300, 200);
    let (status, record) = upload(
        &app,
        &token,
        "POST",
        "/api/collections/docs/records",
        &[("image", "photo.png", &original)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    let rid = record["id"].as_str().unwrap().to_string();
    let name = record["image"].as_str().unwrap().to_string();
    assert_eq!(
        sorted(&bucket_client, &format!("{cid}/")).await,
        vec![format!("{cid}/{rid}/{name}")]
    );
    assert!(
        !dir.path().join("storage").join(&cid).exists(),
        "nothing is written to the local directory"
    );

    // served by the other instance once it reloads the settings
    let uri = format!("/api/files/{cid}/{rid}/{name}");
    let mut served = None;
    for _ in 0..100 {
        let (status, headers, body) = raw_request(&second, "GET", &uri, &[], vec![]).await;
        if status == StatusCode::OK {
            served = Some((headers, body));
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let (headers, body) = served.expect("the second instance serves the file");
    assert_eq!(body, original);
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(
        headers["content-length"],
        original.len().to_string().as_str()
    );

    // a byte range from S3 (the type still comes from the file's start)
    let (status, headers, body) =
        raw_request(&second, "GET", &uri, &[("range", "bytes=10-29")], vec![]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, original[10..30]);
    assert_eq!(
        headers["content-range"],
        format!("bytes 10-29/{}", original.len()).as_str()
    );
    assert_eq!(headers["content-type"], "image/png");

    // thumbnails are generated once and stored next to the file
    for _ in 0..2 {
        let (status, headers, body) =
            raw_request(&app, "GET", &format!("{uri}?thumb=50x50"), &[], vec![]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/png");
        let thumb = image::load_from_memory(&body).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (50, 50));
    }
    let keys = sorted(&bucket_client, &format!("{cid}/{rid}/")).await;
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert!(keys.iter().any(|k| k.contains("/thumbs_")), "{keys:?}");
    let (status, _, _) = raw_request(
        &app,
        "GET",
        &format!("/api/files/{cid}/{rid}/missing.png"),
        &[],
        vec![],
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // replacing the file deletes the old one and its thumbnails
    let (status, updated) = upload(
        &app,
        &token,
        "PATCH",
        &format!("/api/collections/docs/records/{rid}"),
        &[("image", "other.png", &png(20, 20))],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let new_name = updated["image"].as_str().unwrap();
    assert_eq!(
        sorted(&bucket_client, &format!("{cid}/{rid}/")).await,
        vec![format!("{cid}/{rid}/{new_name}")]
    );

    // an empty secret keeps the stored one
    let (status, _) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "s3": { "secret": "" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/test/s3",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    // wrong credentials: the test fails, and uploads fail without saving a record
    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "s3": { "secret": "wrong-secret" } })),
    )
    .await;
    let (status, res) = admin(
        &app,
        &token,
        "POST",
        "/api/settings/test/s3",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        res["message"]
            .as_str()
            .unwrap()
            .starts_with("Failed to initialize the S3 storage."),
        "{res}"
    );
    let (status, _) = upload(
        &app,
        &token,
        "POST",
        "/api/collections/docs/records",
        &[("image", "photo.png", &original)],
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let (_, list) = admin(&app, &token, "GET", "/api/collections/docs/records", None).await;
    assert_eq!(list["totalItems"], 1);
    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "s3": { "secret": config.secret } })),
    )
    .await;

    // deleting the record, then the collection, removes their files
    let (status, second_record) = upload(
        &app,
        &token,
        "POST",
        "/api/collections/docs/records",
        &[("image", "photo.png", &original)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second_record}");
    let (status, _) = admin(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/docs/records/{rid}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        sorted(&bucket_client, &format!("{cid}/{rid}/"))
            .await
            .is_empty()
    );
    assert_eq!(sorted(&bucket_client, &format!("{cid}/")).await.len(), 1);
    let (status, _) = admin(&app, &token, "DELETE", "/api/collections/docs", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(sorted(&bucket_client, &format!("{cid}/")).await.is_empty());

    // switching back to local storage
    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(json!({ "s3": { "enabled": false } })),
    )
    .await;
    admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({ "name": "local_docs", "fields": [
            { "name": "title", "type": "text" },
            { "name": "image", "type": "file" }
        ] })),
    )
    .await;
    let (status, record) = upload(
        &app,
        &token,
        "POST",
        "/api/collections/local_docs/records",
        &[("image", "photo.png", &original)],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    assert!(sorted(&bucket_client, "").await.is_empty());
    let local = dir
        .path()
        .join("storage")
        .join(record["collectionId"].as_str().unwrap())
        .join(record["id"].as_str().unwrap())
        .join(record["image"].as_str().unwrap());
    assert!(local.exists(), "{}", local.display());

    drop((app, second));
    tdb.drop_db().await;
}

async fn presigned_downloads_from_s3() {
    let bucket = format!("slonbase-test-{}", slonbase::ids::random_id(8));
    let Some(config) = s3_config(&bucket) else {
        eprintln!("skipping: SLONBASE_TEST_S3_ENDPOINT is not set");
        return;
    };
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    s3::Client::new(config.clone())
        .unwrap()
        .create_bucket()
        .await
        .unwrap();
    let (app, token, _dir) = ready_app(&tdb).await;
    let s3_settings = |presigned: bool| {
        json!({ "s3": {
            "enabled": true,
            "bucket": config.bucket,
            "region": config.region,
            "endpoint": config.endpoint,
            "accessKey": config.access_key,
            "secret": config.secret,
            "forcePathStyle": true,
            "presignedDownloads": presigned,
        } })
    };
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(s3_settings(true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["s3"]["presignedDownloads"], true);
    admin(
        &app,
        &token,
        "POST",
        "/api/collections",
        Some(json!({
            "name": "pics",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "image", "type": "file", "maxSelect": 1, "thumbs": ["50x50"] },
                { "name": "doc", "type": "file", "maxSelect": 1, "protected": true }
            ],
            // protected files are for signed-in callers; the others are public anyway
            "listRule": "", "viewRule": "@request.auth.id != ''"
        })),
    )
    .await;
    let original = png(300, 200);
    let (status, record) = upload(
        &app,
        &token,
        "POST",
        "/api/collections/pics/records",
        &[
            ("image", "photo.png", &original),
            ("doc", "notes.txt", b"hello there"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{record}");
    let rid = record["id"].as_str().unwrap();
    let image = record["image"].as_str().unwrap();
    let doc = record["doc"].as_str().unwrap();

    // the server answers with a redirect, and the bucket serves the file with the headers
    // the server would have sent
    let redirect = |uri: String| {
        let app = app.clone();
        async move {
            let (status, headers, _) = raw_request(&app, "GET", &uri, &[], Vec::new()).await;
            let location = headers
                .get("location")
                .map(|v| v.to_str().unwrap().to_string());
            let cache = headers
                .get("cache-control")
                .map(|v| v.to_str().unwrap().to_string());
            (status, location, cache)
        }
    };
    let fetch = |url: String| async move {
        let response = slonbase::http::client().get(&url).send().await.unwrap();
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default()
        };
        let (content_type, disposition) = (header("content-type"), header("content-disposition"));
        let body = response.bytes().await.unwrap().to_vec();
        (status, content_type, disposition, body)
    };

    let (status, location, cache) = redirect(format!("/api/files/pics/{rid}/{image}")).await;
    assert_eq!(status, StatusCode::FOUND);
    let location = location.unwrap();
    assert!(
        location.starts_with(&format!(
            "{}/{bucket}/",
            config.endpoint.trim_end_matches('/')
        )),
        "{location}"
    );
    assert_eq!(cache.as_deref(), Some("max-age=600"));
    let (status, content_type, disposition, body) = fetch(location.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(content_type, "image/png");
    assert_eq!(disposition, format!("inline; filename={image:?}"));
    assert_eq!(body, original);
    // the signature covers the URL
    let tampered = location.replace(
        "response-content-type=image%2Fpng",
        "response-content-type=text%2Fhtml",
    );
    assert_ne!(tampered, location);
    assert_eq!(fetch(tampered).await.0, 403);

    let (_, location, _) = redirect(format!("/api/files/pics/{rid}/{image}?download=1")).await;
    let (_, _, disposition, _) = fetch(location.unwrap()).await;
    assert_eq!(disposition, format!("attachment; filename={image:?}"));

    // thumbnails are made first, then served from the bucket
    let (status, location, _) =
        redirect(format!("/api/files/pics/{rid}/{image}?thumb=50x50")).await;
    assert_eq!(status, StatusCode::FOUND);
    let (status, _, _, body) = fetch(location.unwrap()).await;
    assert_eq!(status, 200);
    let thumb = image::load_from_memory(&body).unwrap();
    assert_eq!((thumb.width(), thumb.height()), (50, 50));

    // protected files still need a file token, and their URLs aren't cached
    let (status, location, _) = redirect(format!("/api/files/pics/{rid}/{doc}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(location.is_none());
    let (_, res) = admin(&app, &token, "POST", "/api/files/token", None).await;
    let file_token = res["token"].as_str().unwrap();
    let (status, location, cache) =
        redirect(format!("/api/files/pics/{rid}/{doc}?token={file_token}")).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(cache.as_deref(), Some("private, no-store"));
    let location = location.unwrap();
    assert!(location.contains("X-Amz-Expires=300"), "{location}");
    let (status, content_type, disposition, body) = fetch(location).await;
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/plain"), "{content_type}");
    assert_eq!(disposition, format!("attachment; filename={doc:?}"));
    assert_eq!(body, b"hello there");

    // a missing file is a 404 here
    let (status, _, _) = redirect(format!("/api/files/pics/{rid}/missing_abc123.png")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // off: the server streams the file again
    admin(
        &app,
        &token,
        "PATCH",
        "/api/settings",
        Some(s3_settings(false)),
    )
    .await;
    let (status, _, bytes) = raw_request(
        &app,
        "GET",
        &format!("/api/files/pics/{rid}/{image}"),
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, original);

    drop(app);
    tdb.drop_db().await;
}
