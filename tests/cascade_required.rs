//! A required relation keeps the record it points to, whatever the ids of the two records.
//! See `setup_flow.rs` for how to point the tests at a database.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use common::*;
use slonbase::app::App;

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

#[tokio::test]
async fn a_required_relation_holds_when_both_records_share_an_id() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let make = |body: Value| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
            assert_eq!(status, StatusCode::OK, "{res}");
        }
    };
    make(json!({ "id": "pbc_owners000001", "name": "owners", "listRule": "", "viewRule": "", "fields": [{ "name": "name", "type": "text" }] })).await;
    make(json!({ "name": "profiles", "listRule": "", "viewRule": "", "fields": [
        { "name": "owner", "type": "relation", "collectionId": "pbc_owners000001", "maxSelect": 1, "required": true },
    ] })).await;
    make(json!({ "name": "teams", "listRule": "", "viewRule": "", "fields": [
        { "name": "members", "type": "relation", "collectionId": "pbc_owners000001", "maxSelect": 5, "minSelect": 2 },
    ] })).await;
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/owners/records",
        Some(json!({ "id": "shared000000001", "name": "a" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, other) = call(
        &app,
        &token,
        "POST",
        "/api/collections/owners/records",
        Some(json!({ "name": "b" })),
    )
    .await;
    let other_id = other["id"].as_str().unwrap().to_string();

    // the profile has the same id as the owner it requires
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/profiles/records",
        Some(json!({ "id": "shared000000001", "owner": "shared000000001" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        "/api/collections/owners/records/shared000000001",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (_, profile) = call(
        &app,
        &token,
        "GET",
        "/api/collections/profiles/records/shared000000001",
        None,
    )
    .await;
    assert_eq!(profile["owner"], "shared000000001", "{profile}");

    // a relation that must keep two can't lose one of them
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/teams/records",
        Some(json!({ "members": ["shared000000001", other_id] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/owners/records/{other_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_optional_relation_may_end_up_empty() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for body in [
        json!({ "id": "pbc_owners000002", "name": "people", "listRule": "", "viewRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        json!({ "name": "groups", "listRule": "", "viewRule": "", "fields": [
            { "name": "members", "type": "relation", "collectionId": "pbc_owners000002", "maxSelect": 5, "minSelect": 1 },
        ] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let (_, person) = call(
        &app,
        &token,
        "POST",
        "/api/collections/people/records",
        Some(json!({ "name": "a" })),
    )
    .await;
    let id = person["id"].as_str().unwrap().to_string();
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/groups/records",
        Some(json!({ "members": [id] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the only member goes: the list is empty, which an optional relation allows
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/people/records/{id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_cascade_removes_what_a_minimum_would_have_blocked_whatever_the_order() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for body in [
        json!({ "id": "pbc_owners000003", "name": "members", "listRule": "", "viewRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        // `list` comes first and needs two, `owner` (declared after it) deletes the team with it
        json!({ "name": "teams", "listRule": "", "viewRule": "", "fields": [
            { "name": "list", "type": "relation", "collectionId": "pbc_owners000003", "maxSelect": 5, "minSelect": 2 },
            { "name": "owner", "type": "relation", "collectionId": "pbc_owners000003", "maxSelect": 1, "cascadeDelete": true },
        ] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let make = |name: &'static str| {
        let (app, token) = (app.clone(), token.clone());
        async move {
            let (_, r) = call(
                &app,
                &token,
                "POST",
                "/api/collections/members/records",
                Some(json!({ "name": name })),
            )
            .await;
            r["id"].as_str().unwrap().to_string()
        }
    };
    let (a, b) = (make("a").await, make("b").await);
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/teams/records",
        Some(json!({ "list": [a, b], "owner": a })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the team goes with its owner, so its minimum isn't left short
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/members/records/{a}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    let (_, teams) = call(&app, &token, "GET", "/api/collections/teams/records", None).await;
    assert_eq!(teams["totalItems"], 0, "{teams}");
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_block_by_a_minimum_undoes_what_a_cascade_deleted() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    for body in [
        json!({ "id": "pbc_owners000004", "name": "people", "listRule": "", "viewRule": "", "fields": [{ "name": "name", "type": "text" }] }),
        json!({ "name": "cards", "listRule": "", "viewRule": "", "fields": [
            { "name": "owner", "type": "relation", "collectionId": "pbc_owners000004", "maxSelect": 1, "cascadeDelete": true },
        ] }),
        json!({ "name": "crews", "listRule": "", "viewRule": "", "fields": [
            { "name": "members", "type": "relation", "collectionId": "pbc_owners000004", "maxSelect": 5, "minSelect": 2 },
        ] }),
    ] {
        let (status, res) = call(&app, &token, "POST", "/api/collections", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let mut ids = Vec::new();
    for name in ["a", "b"] {
        let (_, r) = call(
            &app,
            &token,
            "POST",
            "/api/collections/people/records",
            Some(json!({ "name": name })),
        )
        .await;
        ids.push(r["id"].as_str().unwrap().to_string());
    }
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/cards/records",
        Some(json!({ "owner": ids[0] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = call(
        &app,
        &token,
        "POST",
        "/api/collections/crews/records",
        Some(json!({ "members": ids })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    // the crew keeps two members, so the delete is refused, and the card it removed comes back
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/people/records/{}", ids[0]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (_, cards) = call(&app, &token, "GET", "/api/collections/cards/records", None).await;
    assert_eq!(cards["totalItems"], 1, "{cards}");
    tdb.drop_db().await;
}

// The minimums are judged against what is left once the cascades have removed their records, not
// against rows the delete hasn't reached yet.

async fn collection(app: &Arc<App>, token: &str, body: Value) {
    let (status, res) = call(app, token, "POST", "/api/collections", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

async fn record(app: &Arc<App>, token: &str, collection: &str, body: Value) -> String {
    let uri = format!("/api/collections/{collection}/records");
    let (status, res) = call(app, token, "POST", &uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res["id"].as_str().unwrap().to_string()
}

async fn total(app: &Arc<App>, token: &str, collection: &str) -> i64 {
    let uri = format!("/api/collections/{collection}/records");
    let (_, res) = call(app, token, "GET", &uri, None).await;
    res["totalItems"].as_i64().unwrap()
}

fn relation(name: &str, to: &str, extra: Value) -> Value {
    let mut field = json!({ "name": name, "type": "relation", "collectionId": to, "maxSelect": 1 });
    for (key, value) in extra.as_object().unwrap() {
        field[key] = value.clone();
    }
    field
}

fn plain(id: &str, name: &str, fields: Vec<Value>) -> Value {
    json!({ "id": id, "name": name, "listRule": "", "viewRule": "", "fields": fields })
}

#[tokio::test]
async fn sibling_cascades_do_not_block_each_other_on_a_required_relation() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // deleting an x deletes its bs and its cs; a c requires a b (declared first: it is reached first)
    collection(&app, &token, plain("pbc_sibx0000001", "xs", vec![])).await;
    collection(
        &app,
        &token,
        plain(
            "pbc_sibb0000001",
            "bs",
            vec![relation(
                "x",
                "pbc_sibx0000001",
                json!({ "cascadeDelete": true }),
            )],
        ),
    )
    .await;
    collection(
        &app,
        &token,
        plain(
            "pbc_sibc0000001",
            "cs",
            vec![
                relation("x", "pbc_sibx0000001", json!({ "cascadeDelete": true })),
                relation("b", "pbc_sibb0000001", json!({ "required": true })),
            ],
        ),
    )
    .await;
    let x = record(&app, &token, "xs", json!({})).await;
    let b = record(&app, &token, "bs", json!({ "x": x })).await;
    record(&app, &token, "cs", json!({ "x": x, "b": b })).await;

    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/xs/records/{x}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(total(&app, &token, "bs").await, 0);
    assert_eq!(total(&app, &token, "cs").await, 0);

    // a c that the delete does not remove still needs its b: the delete is refused, and nothing goes
    let x = record(&app, &token, "xs", json!({})).await;
    let b = record(&app, &token, "bs", json!({ "x": x })).await;
    record(&app, &token, "cs", json!({ "x": x, "b": b })).await;
    let other_x = record(&app, &token, "xs", json!({})).await;
    record(&app, &token, "cs", json!({ "x": other_x, "b": b })).await;
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/xs/records/{x}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(total(&app, &token, "xs").await, 2);
    assert_eq!(total(&app, &token, "bs").await, 1);
    assert_eq!(total(&app, &token, "cs").await, 2);
    tdb.drop_db().await;
}

#[tokio::test]
async fn an_ancestor_of_the_cascade_does_not_block_a_descendant() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // x <- y <- z by cascades; the x requires a z, which would block z's delete while x exists
    collection(&app, &token, plain("pbc_ancz0000001", "zs", vec![])).await;
    collection(&app, &token, plain("pbc_ancy0000001", "ys", vec![])).await;
    collection(&app, &token, plain("pbc_ancx0000001", "xs", vec![])).await;
    let y_from_x = json!({ "name": "x", "type": "relation", "collectionId": "pbc_ancx0000001", "maxSelect": 1, "cascadeDelete": true });
    let z_from_y = json!({ "name": "y", "type": "relation", "collectionId": "pbc_ancy0000001", "maxSelect": 1, "cascadeDelete": true });
    let x_needs_z = json!({ "name": "z", "type": "relation", "collectionId": "pbc_ancz0000001", "maxSelect": 1 });
    for (collection_name, field) in [("ys", y_from_x), ("zs", z_from_y), ("xs", x_needs_z)] {
        let (status, res) = call(
            &app,
            &token,
            "GET",
            &format!("/api/collections/{collection_name}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let mut fields = res["fields"].as_array().unwrap().clone();
        fields.push(field);
        let (status, res) = call(
            &app,
            &token,
            "PATCH",
            &format!("/api/collections/{collection_name}"),
            Some(json!({ "fields": fields })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    // (required afterwards, once the records can be made in an order)
    let z = record(&app, &token, "zs", json!({})).await;
    let x = record(&app, &token, "xs", json!({ "z": z })).await;
    let y = record(&app, &token, "ys", json!({ "x": x })).await;
    let (status, res) = call(
        &app,
        &token,
        "PATCH",
        &format!("/api/collections/zs/records/{z}"),
        Some(json!({ "y": y })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, xs) = call(&app, &token, "GET", "/api/collections/xs", None).await;
    let mut fields = xs["fields"].as_array().unwrap().clone();
    for field in &mut fields {
        if field["name"] == "z" {
            field["required"] = json!(true);
        }
    }
    let (status, res) = call(
        &app,
        &token,
        "PATCH",
        "/api/collections/xs",
        Some(json!({ "fields": fields })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/xs/records/{x}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    for name in ["xs", "ys", "zs"] {
        assert_eq!(total(&app, &token, name).await, 0, "{name}");
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn two_records_that_need_each_other_can_be_deleted_through_the_cascade() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // a q goes with its p (cascade); a p requires its q
    collection(&app, &token, plain("pbc_cycp0000001", "ps", vec![])).await;
    collection(
        &app,
        &token,
        plain(
            "pbc_cycq0000001",
            "qs",
            vec![relation(
                "p",
                "pbc_cycp0000001",
                json!({ "cascadeDelete": true }),
            )],
        ),
    )
    .await;
    let q = record(&app, &token, "qs", json!({})).await;
    let (_, ps) = call(&app, &token, "GET", "/api/collections/ps", None).await;
    let mut fields = ps["fields"].as_array().unwrap().clone();
    fields.push(relation(
        "q",
        "pbc_cycq0000001",
        json!({ "required": true }),
    ));
    let (status, res) = call(
        &app,
        &token,
        "PATCH",
        "/api/collections/ps",
        Some(json!({ "fields": fields })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let p = record(&app, &token, "ps", json!({ "q": q })).await;
    let (status, res) = call(
        &app,
        &token,
        "PATCH",
        &format!("/api/collections/qs/records/{q}"),
        Some(json!({ "p": p })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");

    // deleting the q: the p needs it, and nothing it takes with it is that p
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/qs/records/{q}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(total(&app, &token, "ps").await, 1);
    // deleting the p takes the q with it, and the q's removal doesn't need the p to be gone yet
    let (status, res) = call(
        &app,
        &token,
        "DELETE",
        &format!("/api/collections/ps/records/{p}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(total(&app, &token, "qs").await, 0);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_record_moved_away_during_the_delete_is_not_left_with_its_required_relation_cleared() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    collection(&app, &token, plain("pbc_racx0000001", "xs", vec![])).await;
    collection(
        &app,
        &token,
        plain(
            "pbc_racb0000001",
            "bs",
            vec![relation(
                "x",
                "pbc_racx0000001",
                json!({ "cascadeDelete": true }),
            )],
        ),
    )
    .await;
    collection(
        &app,
        &token,
        plain(
            "pbc_racc0000001",
            "cs",
            vec![
                relation("x", "pbc_racx0000001", json!({ "cascadeDelete": true })),
                relation("b", "pbc_racb0000001", json!({ "required": true })),
            ],
        ),
    )
    .await;
    let x1 = record(&app, &token, "xs", json!({})).await;
    let x2 = record(&app, &token, "xs", json!({})).await;
    let b = record(&app, &token, "bs", json!({ "x": x1 })).await;
    let c = record(&app, &token, "cs", json!({ "x": x1, "b": b })).await;

    // another request holds the c (a plain read doesn't wait for it, a lock does), the delete of
    // x1 gets to it, and the other request moves the c to x2 and commits
    let mut other = tdb.pool().get().await.unwrap();
    let held = other.transaction().await.unwrap();
    held.query("SELECT 1 FROM slonbase.cs WHERE id = $1 FOR UPDATE", &[&c])
        .await
        .unwrap();
    let deleting = {
        let (app, token, x1) = (app.clone(), token.clone(), x1.clone());
        tokio::spawn(async move {
            call(
                &app,
                &token,
                "DELETE",
                &format!("/api/collections/xs/records/{x1}"),
                None,
            )
            .await
        })
    };
    // wait for the signal that the delete is blocked on the held record: a backend of this
    // database waiting for a lock
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let waiting: i64 = held
            .query_one(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        if waiting > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline && !deleting.is_finished(),
            "the delete didn't wait for the held record"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    held.execute("UPDATE slonbase.cs SET x = $2 WHERE id = $1", &[&c, &x2])
        .await
        .unwrap();
    held.commit().await.unwrap();
    let (status, res) = deleting.await.unwrap();

    // the c is no longer part of the delete, and it still needs its b: the delete is refused
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    let (status, c) = call(
        &app,
        &token,
        "GET",
        &format!("/api/collections/cs/records/{c}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    assert_eq!(c["b"], b.as_str(), "{c}");
    assert_eq!(total(&app, &token, "xs").await, 2);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_big_truncate_with_hooks_checks_its_minimums_without_resending_the_closure() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let mut ext = slonbase::Extensions::default();
    // a delete hook on ys: they are removed one at a time, with their minimums checked each
    ext.hooks
        .on_record_delete
        .add(&["ys"], |e, next| async move { next.run(e).await });
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    collection(&app, &token, plain("pbc_bigx0000001", "xs", vec![])).await;
    collection(
        &app,
        &token,
        plain(
            "pbc_bigy0000001",
            "ys",
            vec![
                relation("x", "pbc_bigx0000001", json!({ "cascadeDelete": true })),
                // each y needs another y (a ring), so every one is checked against the others
                relation("peer", "pbc_bigy0000001", json!({ "required": true })),
            ],
        ),
    )
    .await;
    let x = record(&app, &token, "xs", json!({})).await;
    let client = tdb.pool().get().await.unwrap();
    client
        .execute(
            "INSERT INTO slonbase.ys (id, x, peer) \
             SELECT 'y' || g, $1, 'y' || (g % 1500 + 1) FROM generate_series(1, 1500) g",
            &[&x],
        )
        .await
        .unwrap();
    // a y outside the delete that needs one of them: nothing is deleted
    client
        .execute(
            "INSERT INTO slonbase.ys (id, x, peer) VALUES ('outsider', '', 'y1')",
            &[],
        )
        .await
        .unwrap();
    let (status, res) = call(&app, &token, "DELETE", "/api/collections/xs/truncate", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{res}");
    assert_eq!(total(&app, &token, "ys").await, 1501);
    assert_eq!(total(&app, &token, "xs").await, 1);
    client
        .execute("DELETE FROM slonbase.ys WHERE id = 'outsider'", &[])
        .await
        .unwrap();

    // with nothing outside, the ring goes with the x
    let (status, res) = call(&app, &token, "DELETE", "/api/collections/xs/truncate", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert_eq!(total(&app, &token, "ys").await, 0);
    assert_eq!(total(&app, &token, "xs").await, 0);
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_delete_hook_of_a_cascaded_record_may_save_that_record() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    // the handler of a record that a cascade removes updates it before the delete goes on: the
    // update is a transaction of its own, so nothing may hold the record while the hook runs
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut ext = slonbase::Extensions::default();
    let seen = ran.clone();
    ext.hooks.on_record_delete.add(&["bs"], move |e, next| {
        let seen = seen.clone();
        async move {
            let mut data = serde_json::Map::new();
            data.insert("id".into(), e.record["id"].clone());
            data.insert("note".into(), json!("seen"));
            e.core.save_record("bs", data).await?;
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
            next.run(e).await
        }
    });
    let (app, token, _dir) = ready_app_with(&tdb, ext).await;
    collection(&app, &token, plain("pbc_hokx0000001", "xs", vec![])).await;
    collection(
        &app,
        &token,
        plain(
            "pbc_hokb0000001",
            "bs",
            vec![
                relation("x", "pbc_hokx0000001", json!({ "cascadeDelete": true })),
                json!({ "name": "note", "type": "text" }),
            ],
        ),
    )
    .await;
    let x = record(&app, &token, "xs", json!({})).await;
    record(&app, &token, "bs", json!({ "x": x })).await;
    let deleting = {
        let (app, token, x) = (app.clone(), token.clone(), x.clone());
        tokio::spawn(async move {
            call(
                &app,
                &token,
                "DELETE",
                &format!("/api/collections/xs/records/{x}"),
                None,
            )
            .await
        })
    };
    let done = tokio::time::timeout(std::time::Duration::from_secs(20), deleting).await;
    let Ok(done) = done else {
        panic!("the delete hung: the hook's update waits for a lock the delete holds");
    };
    let (status, res) = done.unwrap();
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");
    assert!(
        ran.load(std::sync::atomic::Ordering::SeqCst),
        "the hook didn't run"
    );
    assert_eq!(total(&app, &token, "bs").await, 0);
    tdb.drop_db().await;
}
