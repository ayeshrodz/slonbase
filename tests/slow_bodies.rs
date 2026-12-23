//! A request body that stops arriving is refused, and holds nothing other writes wait for
//! while it is still awaited. A write that needs no body to be refused is refused before it.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use common::*;
use futures_util::{StreamExt, stream};
use serde_json::json;
use slonbase::app::App;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const MULTIPART: &str = "multipart/form-data; boundary=----slonbase-test-boundary";

/// A body that sends `first` and then nothing, ever.
fn stalled(first: &[u8]) -> Body {
    let first = Bytes::copy_from_slice(first);
    Body::from_stream(stream::iter([Ok::<_, std::io::Error>(first)]).chain(stream::pending()))
}

/// Sends an anonymous request with `body`.
fn send(
    app: &Arc<App>,
    method: &'static str,
    uri: &'static str,
    content_type: &'static str,
    body: Body,
) -> JoinHandle<StatusCode> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", content_type)
        .body(body)
        .unwrap();
    let router = slonbase::server::router(app.clone());
    tokio::spawn(async move { router.oneshot(request).await.unwrap().status() })
}

/// The answer, which must come soon.
async fn soon(answer: JoinHandle<StatusCode>) -> StatusCode {
    tokio::time::timeout(Duration::from_secs(10), answer)
        .await
        .expect("an answer within 10 seconds")
        .unwrap()
}

/// Batches on, a collection anyone may write, and one only superusers may.
async fn collections(app: &Arc<App>, token: &str) {
    let (status, body) = request(
        app,
        "PATCH",
        "/api/settings",
        &[("authorization", token)],
        Some(json!({ "batch": { "enabled": true, "maxRequests": 10 } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (name, rule) in [("open", json!("")), ("locked", json!(null))] {
        let (status, body) = request(
            app,
            "POST",
            "/api/collections",
            &[("authorization", token)],
            Some(json!({
                "name": name,
                "type": "base",
                "fields": [{ "name": "title", "type": "text" }],
                "indexes": [format!("CREATE UNIQUE INDEX {name}_title ON {name} (title)")],
                "createRule": rule,
                "updateRule": rule,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

#[tokio::test]
async fn stalled_bodies_hold_no_turn_to_write() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // three connections for the API: two turns
    let (app, token, _dir) = ready_app_with_file(
        &tdb,
        "[database]\nmax_connections = 3\njob_connections = 0\n",
    )
    .await;
    collections(&app, &token).await;

    let form = b"------slonbase-test-boundary\r\n";
    let mut stuck = Vec::new();
    for _ in 0..4 {
        stuck.push(send(
            &app,
            "PUT",
            "/api/collections/open/records?onConflict=title",
            "application/json",
            stalled(b"{"),
        ));
        stuck.push(send(
            &app,
            "POST",
            "/api/collections/open/records",
            MULTIPART,
            stalled(form),
        ));
        stuck.push(send(
            &app,
            "POST",
            "/api/batch",
            "application/json",
            stalled(b"{"),
        ));
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(stuck.iter().all(|s| !s.is_finished()));

    let (content_type, body) = multipart(&[("title", "through")], &[]);
    let request = Request::builder()
        .method("POST")
        .uri("/api/collections/open/records")
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap();
    let router = slonbase::server::router(app.clone());
    let answer = tokio::spawn(async move { router.oneshot(request).await.unwrap().status() });
    assert_eq!(soon(answer).await, StatusCode::OK);

    stuck.iter().for_each(JoinHandle::abort);
    drop(app);
    tdb.drop_db().await;
}

#[tokio::test]
async fn what_needs_no_body_is_refused_without_reading_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    collections(&app, &token).await;

    for (method, uri, content_type, status) in [
        (
            "POST",
            "/api/collections/locked/records",
            MULTIPART,
            StatusCode::FORBIDDEN,
        ),
        (
            "PATCH",
            "/api/collections/locked/records/abc",
            MULTIPART,
            StatusCode::FORBIDDEN,
        ),
        (
            "PUT",
            "/api/collections/locked/records?onConflict=title",
            "application/json",
            StatusCode::FORBIDDEN,
        ),
        (
            "PUT",
            "/api/collections/nowhere/records?onConflict=title",
            "application/json",
            StatusCode::NOT_FOUND,
        ),
        (
            "POST",
            "/api/collections/nowhere/records",
            MULTIPART,
            StatusCode::NOT_FOUND,
        ),
        (
            "POST",
            "/api/collections/open/import?format=ndjson",
            "application/x-ndjson",
            StatusCode::UNAUTHORIZED,
        ),
    ] {
        let answer = send(&app, method, uri, content_type, stalled(b""));
        assert_eq!(soon(answer).await, status, "{method} {uri}");
    }

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_body_that_stops_arriving_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) =
        ready_app_with_file(&tdb, "[server]\nrequest_body_timeout_seconds = 1\n").await;
    collections(&app, &token).await;

    let records = "/api/collections/open/records";
    let part: &[u8] = b"------slonbase-test-boundary\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a\"\r\n\r\nabc";
    for (method, uri, content_type, first) in [
        ("POST", records, "application/json", &b"{"[..]),
        (
            "POST",
            records,
            MULTIPART,
            b"------slonbase-test-boundary\r\n",
        ),
        ("POST", records, MULTIPART, part),
        ("POST", "/api/batch", "application/json", b"{"),
    ] {
        let answer = send(&app, method, uri, content_type, stalled(first));
        assert_eq!(
            soon(answer).await,
            StatusCode::REQUEST_TIMEOUT,
            "{method} {uri} {content_type}"
        );
    }

    drop(app);
    tdb.drop_db().await;
}

#[tokio::test]
async fn declaring_a_large_upload_holds_no_memory_for_it() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    collections(&app, &token).await;

    // more than the whole budget for uploads, if it went by what is declared
    let form = |body: Body, length: Option<usize>| {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/collections/open/records")
            .header("content-type", MULTIPART);
        if let Some(length) = length {
            request = request.header("content-length", length);
        }
        let router = slonbase::server::router(app.clone());
        tokio::spawn(async move {
            router
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap()
                .status()
        })
    };
    let stuck: Vec<_> = (0..12)
        .map(|_| {
            form(
                stalled(b"------slonbase-test-boundary\r\n"),
                Some(128 << 20),
            )
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let (_, body) = multipart(&[("title", "through")], &[]);
    assert_eq!(soon(form(Body::from(body), None)).await, StatusCode::OK);

    stuck.iter().for_each(JoinHandle::abort);
    drop(app);
    tdb.drop_db().await;
}
