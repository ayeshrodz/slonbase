//! Writes that hash a password hold at most half of the pool: hashing is slow on purpose, and
//! a burst of sign-ups must not leave reads waiting for a connection.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;
use tokio::sync::Semaphore;

const USERS: &str = "/api/collections/users/records";

/// Holds every users write at its execute hook (inside the write, with its connection) until
/// the gate opens, and counts the writes that got there.
#[derive(Clone)]
struct Gate {
    entered: Arc<AtomicUsize>,
    open: Arc<Semaphore>,
}

impl Gate {
    fn closed() -> Self {
        Self {
            entered: Default::default(),
            open: Arc::new(Semaphore::new(0)),
        }
    }

    fn extensions(&self, armed: Arc<std::sync::atomic::AtomicBool>) -> slonbase::Extensions {
        let mut ext = slonbase::Extensions::default();
        for hook in [
            &mut ext.hooks.on_record_create_execute,
            &mut ext.hooks.on_record_update_execute,
        ] {
            let (gate, armed) = (self.clone(), armed.clone());
            hook.add(&["users"], move |e, next| {
                let (gate, armed) = (gate.clone(), armed.clone());
                async move {
                    if armed.load(Ordering::SeqCst) {
                        gate.entered.fetch_add(1, Ordering::SeqCst);
                        gate.open.acquire().await.unwrap().forget();
                    }
                    next.run(e).await
                }
            });
        }
        ext
    }

    /// Waits for writes to arrive, then returns how many did.
    async fn settled(&self) -> usize {
        tokio::time::sleep(Duration::from_secs(2)).await;
        self.entered.load(Ordering::SeqCst)
    }

    fn release(&self) {
        self.open.add_permits(1000);
    }
}

/// A request, with `token` as its bearer when there is one.
async fn send(
    app: &Arc<App>,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {token}");
    let headers: Vec<(&str, &str)> = if token.is_empty() {
        vec![]
    } else {
        vec![("authorization", auth.as_str())]
    };
    request(app, method, uri, &headers, body).await
}

fn signup(i: usize) -> Value {
    json!({
        "email": format!("user{i}@example.com"),
        "password": "user-password-1",
        "passwordConfirm": "user-password-1",
    })
}

struct Setup {
    tdb: TestDb,
    app: Arc<App>,
    token: String,
    _dir: tempfile::TempDir,
    gate: Gate,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

/// An app with an API pool of 4 or 5 connections (so 2 turns) and the writes held once `armed`.
async fn setup() -> Option<Setup> {
    setup_with(|_| {}).await
}

/// [`setup`], with more hooks.
async fn setup_with(hooks: impl FnOnce(&mut slonbase::hooks::Hooks)) -> Option<Setup> {
    let tdb = TestDb::create().await?;
    let gate = Gate::closed();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut ext = gate.extensions(armed.clone());
    hooks(&mut ext.hooks);
    let (app, token, dir) =
        ready_app_with_file_and(&tdb, "[database]\nmax_connections = 5\n", ext).await;
    // (one of the 5 may be reserved for background jobs)
    assert_eq!(app.core().unwrap().pool.status().max_size / 2, 2);
    let s = Setup {
        tdb,
        app,
        token,
        _dir: dir,
        gate,
        armed,
    };
    // anyone may sign up
    let users = json!({ "name": "users", "type": "auth", "createRule": "", "listRule": "" });
    let (status, body) = admin(&s, "POST", "/api/collections", users).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    Some(s)
}

/// Reads go on while the held writes wait, and every write succeeds once released.
async fn reads_go_on_and_writes_finish(s: Setup, writes: Vec<tokio::task::JoinHandle<StatusCode>>) {
    assert_eq!(s.gate.settled().await, 2, "writes holding a connection");
    let read = tokio::time::timeout(
        Duration::from_secs(5),
        send(&s.app, "GET", USERS, &s.token, None),
    );
    assert_eq!(
        read.await.expect("a read found no connection").0,
        StatusCode::OK
    );
    s.gate.release();
    for write in writes {
        assert_eq!(write.await.unwrap(), StatusCode::OK);
    }
    s.tdb.drop_db().await;
}

/// A superuser's request.
async fn admin(s: &Setup, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    send(&s.app, method, uri, &s.token, Some(body)).await
}

#[tokio::test]
async fn sign_ups_hold_at_most_half_of_the_pool() {
    let Some(s) = setup().await else {
        return;
    };
    s.armed.store(true, Ordering::SeqCst);
    let writes = (0..6)
        .map(|i| {
            let app = s.app.clone();
            tokio::spawn(async move { send(&app, "POST", USERS, "", Some(signup(i))).await.0 })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}

#[tokio::test]
async fn password_changes_hold_at_most_half_of_the_pool() {
    let Some(s) = setup().await else {
        return;
    };
    let mut ids = Vec::new();
    for i in 0..6 {
        let (status, body) = admin(&s, "POST", USERS, signup(i)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        ids.push(body["id"].as_str().unwrap().to_string());
    }
    s.armed.store(true, Ordering::SeqCst);
    let writes = ids
        .into_iter()
        .map(|id| {
            let (app, token) = (s.app.clone(), s.token.clone());
            tokio::spawn(async move {
                let body =
                    json!({ "password": "user-password-2", "passwordConfirm": "user-password-2" });
                send(&app, "PATCH", &format!("{USERS}/{id}"), &token, Some(body))
                    .await
                    .0
            })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}

#[tokio::test]
async fn batches_that_set_passwords_hold_at_most_half_of_the_pool() {
    let Some(s) = setup().await else {
        return;
    };
    let settings = json!({ "batch": { "enabled": true, "maxRequests": 5, "timeout": 60 } });
    let (status, body) = admin(&s, "PATCH", "/api/settings", settings).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    s.armed.store(true, Ordering::SeqCst);
    let writes = (0..6)
        .map(|i| {
            let (app, token) = (s.app.clone(), s.token.clone());
            tokio::spawn(async move {
                let body =
                    json!({ "requests": [{ "method": "POST", "url": USERS, "body": signup(i) }] });
                send(&app, "POST", "/api/batch", &token, Some(body)).await.0
            })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}

/// A write without a password takes no turn: it gets past the held sign-ups.
#[tokio::test]
async fn other_writes_are_not_limited() {
    let Some(s) = setup().await else {
        return;
    };
    let (status, body) = admin(&s, "POST", USERS, signup(0)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    s.armed.store(true, Ordering::SeqCst);
    let held: Vec<_> = (1..3)
        .map(|i| {
            let app = s.app.clone();
            tokio::spawn(async move { send(&app, "POST", USERS, "", Some(signup(i))).await.0 })
        })
        .collect();
    assert_eq!(s.gate.settled().await, 2);
    let (app, token) = (s.app.clone(), s.token.clone());
    let rename = tokio::spawn(async move {
        send(
            &app,
            "PATCH",
            &format!("{USERS}/{id}"),
            &token,
            Some(json!({ "name": "new" })),
        )
        .await
        .0
    });
    assert_eq!(s.gate.settled().await, 3, "the rename was made to wait");
    s.gate.release();
    assert_eq!(rename.await.unwrap(), StatusCode::OK);
    for write in held {
        assert_eq!(write.await.unwrap(), StatusCode::OK);
    }
    s.tdb.drop_db().await;
}

fn signup_without_password(i: usize) -> Value {
    json!({ "email": format!("user{i}@example.com") })
}

/// A sign-up whose password a model hook sets (as an invite without one would) takes a turn too.
#[tokio::test]
async fn sign_ups_with_a_password_set_by_a_hook_hold_at_most_half_of_the_pool() {
    let Some(s) = setup_with(|hooks| {
        hooks
            .on_record_create
            .add(&["users"], |mut e, next| async move {
                e.record.insert("password".into(), json!("hook-password-1"));
                next.run(e).await
            });
    })
    .await
    else {
        return;
    };
    s.armed.store(true, Ordering::SeqCst);
    let writes = (0..6)
        .map(|i| {
            let app = s.app.clone();
            tokio::spawn(async move {
                let body = signup_without_password(i);
                send(&app, "POST", USERS, "", Some(body)).await.0
            })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}

/// So does an update whose password a model hook sets.
#[tokio::test]
async fn updates_with_a_password_set_by_a_hook_hold_at_most_half_of_the_pool() {
    let Some(s) = setup_with(|hooks| {
        hooks
            .on_record_update
            .add(&["users"], |mut e, next| async move {
                e.record.insert("password".into(), json!("hook-password-2"));
                next.run(e).await
            });
    })
    .await
    else {
        return;
    };
    let mut ids = Vec::new();
    for i in 0..6 {
        let (status, body) = admin(&s, "POST", USERS, signup(i)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        ids.push(body["id"].as_str().unwrap().to_string());
    }
    s.armed.store(true, Ordering::SeqCst);
    let writes = ids
        .into_iter()
        .map(|id| {
            let (app, token) = (s.app.clone(), s.token.clone());
            tokio::spawn(async move {
                let body = json!({ "name": "new" });
                send(&app, "PATCH", &format!("{USERS}/{id}"), &token, Some(body))
                    .await
                    .0
            })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}

/// And a batch whose request hook sets a password (it runs inside the batch's transaction).
#[tokio::test]
async fn batches_with_a_password_set_by_a_request_hook_hold_at_most_half_of_the_pool() {
    let Some(s) = setup_with(|hooks| {
        hooks
            .on_record_create_request
            .add(&["users"], |mut e, next| async move {
                for key in ["password", "passwordConfirm"] {
                    e.record.insert(key.into(), json!("hook-password-3"));
                }
                next.run(e).await
            });
    })
    .await
    else {
        return;
    };
    let settings = json!({ "batch": { "enabled": true, "maxRequests": 5, "timeout": 60 } });
    let (status, body) = admin(&s, "PATCH", "/api/settings", settings).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    s.armed.store(true, Ordering::SeqCst);
    let writes = (0..6)
        .map(|i| {
            let (app, token) = (s.app.clone(), s.token.clone());
            tokio::spawn(async move {
                let request =
                    json!({ "method": "POST", "url": USERS, "body": signup_without_password(i) });
                let body = json!({ "requests": [request] });
                send(&app, "POST", "/api/batch", &token, Some(body)).await.0
            })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}

/// Upserts on their own take a turn too, as an update (of the record with the body's id) and as
/// a create (a sign-up).
#[tokio::test]
async fn upserts_that_set_passwords_hold_at_most_half_of_the_pool() {
    let Some(s) = setup().await else {
        return;
    };
    let mut ids = Vec::new();
    for i in 0..3 {
        let (status, body) = admin(&s, "POST", USERS, signup(i)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        ids.push(body["id"].clone());
    }
    s.armed.store(true, Ordering::SeqCst);
    let writes = (0..6)
        .map(|i| {
            let (app, token) = (s.app.clone(), s.token.clone());
            let mut body = signup(i);
            if let Some(id) = ids.get(i) {
                body["id"] = id.clone();
            }
            tokio::spawn(async move { send(&app, "PUT", USERS, &token, Some(body)).await.0 })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}

/// And an upsert whose request hook sets a password: it runs inside the upsert's transaction.
#[tokio::test]
async fn upserts_with_a_password_set_by_a_request_hook_hold_at_most_half_of_the_pool() {
    let Some(s) = setup_with(|hooks| {
        hooks
            .on_record_create_request
            .add(&["users"], |mut e, next| async move {
                for key in ["password", "passwordConfirm"] {
                    e.record.insert(key.into(), json!("hook-password-4"));
                }
                next.run(e).await
            });
    })
    .await
    else {
        return;
    };
    s.armed.store(true, Ordering::SeqCst);
    let writes = (0..6)
        .map(|i| {
            let app = s.app.clone();
            tokio::spawn(async move {
                let body = signup_without_password(i);
                send(&app, "PUT", USERS, "", Some(body)).await.0
            })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}

/// So do upserts in a batch.
#[tokio::test]
async fn batched_upserts_that_set_passwords_hold_at_most_half_of_the_pool() {
    let Some(s) = setup().await else {
        return;
    };
    let settings = json!({ "batch": { "enabled": true, "maxRequests": 5, "timeout": 60 } });
    let (status, body) = admin(&s, "PATCH", "/api/settings", settings).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    s.armed.store(true, Ordering::SeqCst);
    let writes = (0..6)
        .map(|i| {
            let (app, token) = (s.app.clone(), s.token.clone());
            tokio::spawn(async move {
                let request = json!({ "method": "PUT", "url": USERS, "body": signup(i) });
                let body = json!({ "requests": [request] });
                send(&app, "POST", "/api/batch", &token, Some(body)).await.0
            })
        })
        .collect();
    reads_go_on_and_writes_finish(s, writes).await;
}
