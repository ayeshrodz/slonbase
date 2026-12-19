//! Memory stays bounded while the delete of one record that cascades to many runs: the records
//! an after-success hook receives go to a temporary file. The test binary counts allocated bytes
//! (not process memory, which varies from run to run), so the bound can be asserted. See
//! `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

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
/// The most a delete may hold at once that cascades to `ROWS` rows of 4 KiB and clears the
/// reference in as many (about 160 MiB of values).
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

/// One parent, `ROWS` children of 4 KiB that its delete cascades to, and `ROWS` notes of 4 KiB
/// that refer to it without cascading (its delete clears them).
async fn parent_with_children(tdb: &TestDb, app: &Arc<App>, token: &str) {
    let parents = create(
        app,
        token,
        json!({ "name": "parents", "fields": [{ "name": "title", "type": "text" }] }),
    )
    .await;
    create(
        app,
        token,
        json!({ "name": "children", "fields": [
            { "name": "parent", "type": "relation", "collectionId": parents["id"],
              "maxSelect": 1, "cascadeDelete": true },
            { "name": "body", "type": "text", "max": 5000 },
        ] }),
    )
    .await;
    create(
        app,
        token,
        json!({ "name": "notes", "fields": [
            { "name": "parent", "type": "relation", "collectionId": parents["id"], "maxSelect": 1 },
            { "name": "body", "type": "text", "max": 5000 },
        ] }),
    )
    .await;
    let client = tdb.pool().get().await.unwrap();
    client
        .batch_execute(&format!(
            "INSERT INTO slonbase.parents (id, title) VALUES ('p00000000000001', 'parent');
             INSERT INTO slonbase.children (id, parent, body)
             SELECT 'h' || lpad(g::text, 14, '0'), 'p00000000000001', repeat('x', 4096)
             FROM generate_series(1, {ROWS}) g;
             INSERT INTO slonbase.notes (id, parent, body)
             SELECT 'n' || lpad(g::text, 14, '0'), 'p00000000000001', repeat('x', 4096)
             FROM generate_series(1, {ROWS}) g"
        ))
        .await
        .unwrap();
}

/// The records an after-success hook is given go to a file as they are deleted, and are read
/// back for the hook once the delete has committed: the request and the replay each hold a
/// small part of the 160 MiB the records come to (those the cascade deletes and the notes whose
/// reference is cleared), and the hooks are given every record once.
#[tokio::test]
async fn a_cascade_seen_by_after_success_hooks_keeps_its_memory_bounded() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // one flag per child, made before the memory is measured; a record given twice is counted
    let seen: Arc<Vec<AtomicU8>> = Arc::new((0..ROWS).map(|_| AtomicU8::new(0)).collect());
    let again = Arc::new(AtomicUsize::new(0));
    let (flags, repeated) = (seen.clone(), again.clone());
    let mut ext = slonbase::Extensions::default();
    ext.hooks
        .on_record_after_delete_success
        .add(&["children"], move |e, next| {
            let id = e.record["id"].as_str().unwrap().to_string();
            let n: usize = id[1..].parse().unwrap();
            if flags[n - 1].swap(1, Ordering::SeqCst) == 1 {
                repeated.fetch_add(1, Ordering::SeqCst);
            }
            async move { next.run(e).await }
        });
    let cleared = Arc::new(AtomicUsize::new(0));
    let counted = cleared.clone();
    ext.hooks
        .on_record_after_update_success
        .add(&["notes"], move |e, next| {
            counted.fetch_add(1, Ordering::SeqCst);
            async move { next.run(e).await }
        });
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    parent_with_children(&tdb, &app, &token).await;

    // one window from the request to the last record given to the hook (the replay starts at
    // the commit, before the answer)
    let baseline = CURRENT.load(Ordering::SeqCst);
    PEAK.store(baseline, Ordering::SeqCst);
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/parents/records/p00000000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    while seen.iter().any(|f| f.load(Ordering::SeqCst) == 0)
        || cleared.load(Ordering::SeqCst) < ROWS
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the hook was given {} of {ROWS} records",
            seen.iter()
                .filter(|f| f.load(Ordering::SeqCst) == 1)
                .count()
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(again.load(Ordering::SeqCst), 0, "a record was given twice");
    assert_eq!(
        cleared.load(Ordering::SeqCst),
        ROWS,
        "a note was given twice"
    );
    let held = PEAK.load(Ordering::SeqCst).saturating_sub(baseline);
    assert!(
        held < BOUND,
        "a delete cascading to {ROWS} rows of 4 KiB and its hook held {held} bytes at their peak"
    );
    tdb.drop_db().await;
}
