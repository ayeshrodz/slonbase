//! The bounds on what waits to hash: saves made in code, and one-time passwords still to be
//! made. This file holds one test because the turns are shared by the whole process. See
//! `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use common::*;

const PASSWORD: &str = "correct-horse-battery";

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("an object"),
    }
}

#[tokio::test]
async fn what_waits_to_hash_is_bounded() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // a model hook that holds the saves of some records, with the place they took
    let go_on = Arc::new(Semaphore::new(0));
    let held = Arc::new(AtomicUsize::new(0));
    let mut ext = slonbase::Extensions::default();
    let (gate, count) = (go_on.clone(), held.clone());
    ext.hooks.on_record_create.add(&["users"], move |e, next| {
        let (gate, count) = (gate.clone(), count.clone());
        async move {
            let email = e.record.get("email").and_then(Value::as_str);
            if email.is_some_and(|email| email.starts_with("held")) {
                count.fetch_add(1, Ordering::SeqCst);
                gate.acquire().await.expect("open").forget();
            }
            next.run(e).await
        }
    });
    ext.hooks
        .on_record_update
        .add(&["users"], |e, next| next.run(e));
    let (app, admin, _dir) = ready_app_with(&tdb, ext).await;
    let bearer = format!("Bearer {admin}");
    let admin = [("authorization", bearer.as_str())];
    let (status, res) = request(
        &app,
        "POST",
        "/api/collections",
        &admin,
        Some(
            json!({ "name": "users", "type": "auth", "otp": { "enabled": true },
                     "fields": [{ "name": "name", "type": "text" }] }),
        ),
    )
    .await;
    assert!(status.is_success(), "{res}");
    let (status, res) = request(
        &app,
        "PATCH",
        "/api/settings",
        &admin,
        Some(json!({ "rateLimits": { "enabled": false } })),
    )
    .await;
    assert!(status.is_success(), "{res}");
    let core = app.core().expect("a ready app");
    let new_record = |email: String| {
        object(json!({ "email": email, "password": PASSWORD, "passwordConfirm": PASSWORD }))
    };
    let mut ids = Vec::new();
    for email in ["a@example.com", "b@example.com"] {
        let record = core
            .save_record("users", new_record(email.into()))
            .await
            .unwrap();
        ids.push(record["id"].as_str().unwrap().to_string());
    }

    // as many saves as may hold a connection to set a password, held
    let places = (core.pool.status().max_size / 2).max(1);
    let saves: Vec<_> = (0..places)
        .map(|i| {
            let (core, data) = (core.clone(), new_record(format!("held{i}@example.com")));
            tokio::spawn(async move { core.save_record("users", data).await })
        })
        .collect();
    while held.load(Ordering::SeqCst) < places {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // a save that sets no password needs no place, whatever hooks there are
    let rename = object(json!({ "id": ids[0], "name": "Ann" }));
    tokio::time::timeout(Duration::from_secs(2), core.save_record("users", rename))
        .await
        .expect("no wait for a place")
        .expect("saved");

    // one that does doesn't wait for a place forever
    let save = core.save_record("users", new_record("c@example.com".into()));
    let refused = tokio::time::timeout(slonbase::passwords::MAX_WAIT * 2, save)
        .await
        .expect("an end to the wait")
        .expect_err("no place came free");
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);

    go_on.add_permits(places);
    for save in saves {
        save.await.unwrap().expect("saved");
    }

    // a request for a one-time password holds a place while one is made, or as long as that
    // takes where none is: for an unknown address, and for an account that has its fill
    let client = tdb.pool().get().await.unwrap();
    client
        .execute(
            "INSERT INTO _slonbase.otps
                 (id, collection_id, record_id, password_hash, sent_to, token_key)
             SELECT 'full' || n, id, $1, '', '', ''
             FROM _slonbase.collections, generate_series(1, 9) n WHERE name = 'users'",
            &[&ids[1]],
        )
        .await
        .unwrap();
    let all = slonbase::passwords::free_code_slots();
    let every_turn = slonbase::passwords::occupy_shared().await;
    for (i, email) in ["a@example.com", "nobody@example.com", "b@example.com"]
        .into_iter()
        .enumerate()
    {
        let (status, res) = request(
            &app,
            "POST",
            "/api/collections/users/request-otp",
            &[],
            Some(json!({ "email": email })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(
            slonbase::passwords::free_code_slots(),
            all - i - 1,
            "{email}"
        );
    }
    drop(every_turn);
    tokio::time::timeout(Duration::from_secs(10), async {
        while slonbase::passwords::free_code_slots() < all {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the places come free");
}
