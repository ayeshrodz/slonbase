//! Memory stays bounded while a truncate that is walked record by record runs: the records no
//! hook reads aren't kept, and those an after-success hook receives go to a temporary file.
//! The test binary counts allocated bytes (not process memory, which varies from run to run),
//! so the bound can be asserted. See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(by: usize) {
    let now = CURRENT.fetch_add(by, Ordering::SeqCst) + by;
    PEAK.fetch_max(now, Ordering::SeqCst);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grow(layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::SeqCst);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            if new_size >= layout.size() {
                grow(new_size - layout.size());
            } else {
                CURRENT.fetch_sub(layout.size() - new_size, Ordering::SeqCst);
            }
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const ROWS: usize = 20_000;
/// The most a truncate of `ROWS` rows of 4 KiB (about 80 MiB of values) may hold at once.
const BOUND: usize = 16 * 1024 * 1024;

async fn call(
    app: &Arc<App>,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    request(app, method, uri, &[("authorization", auth.as_str())], body).await
}

async fn create(app: &Arc<App>, token: &str, body: Value) -> Value {
    let (status, res) = call(app, token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

async fn fill(tdb: &TestDb, table: &str) {
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(&format!(
            "INSERT INTO slonbase.{table} (id, body)
             SELECT 'h' || lpad(g::text, 14, '0'), repeat('x', 4096)
             FROM generate_series(1, {ROWS}) g"
        ))
        .await
        .unwrap();
}

/// Runs the truncate of `name`, and returns the most the process held on top of what it held
/// before.
async fn truncate_peak(app: &Arc<App>, token: &str, name: &str) -> usize {
    let baseline = CURRENT.load(Ordering::SeqCst);
    PEAK.store(baseline, Ordering::SeqCst);
    let (status, res) = call(
        app,
        token,
        "DELETE",
        &format!("/api/collections/{name}/truncate"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    PEAK.load(Ordering::SeqCst).saturating_sub(baseline)
}

/// A collection that is walked record by record only because a relation refers to it has no
/// hook to give its records to: none is kept.
#[tokio::test]
async fn a_truncate_walked_only_for_a_relation_keeps_no_values() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let docs = create(
        &app,
        &token,
        json!({ "name": "docs", "fields": [{ "name": "body", "type": "text", "max": 5000 }] }),
    )
    .await;
    create(
        &app,
        &token,
        json!({
            "name": "refs",
            "fields": [{ "name": "doc", "type": "relation", "collectionId": docs["id"], "maxSelect": 1 }],
        }),
    )
    .await;
    fill(&tdb, "docs").await;

    let held = truncate_peak(&app, &token, "docs").await;
    assert!(
        held < BOUND,
        "a truncate of {ROWS} rows of 4 KiB held {held} bytes at its peak"
    );
    tdb.drop_db().await;
}
