//! Filters on multi-value fields: what they select, and that a GIN index serves them.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;
use slonbase::filter::{Params, RequestInfo, Scope, to_sql};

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

async fn create(app: &Arc<App>, token: &str, uri: &str, body: Value) -> Value {
    let (status, res) = admin(app, token, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    res
}

/// Things with labels and members, among them empty lists.
async fn seed(app: &Arc<App>, token: &str) -> (Vec<String>, Vec<(String, Value, Value)>) {
    let people = create(
        app,
        token,
        "/api/collections",
        json!({ "name": "people", "fields": [{ "name": "name", "type": "text" }] }),
    )
    .await;
    create(
        app,
        token,
        "/api/collections",
        json!({
            "name": "things",
            "fields": [
                { "name": "labels", "type": "select", "values": ["a", "b", "c"], "maxSelect": 3 },
                { "name": "members", "type": "relation", "collectionId": people["id"], "maxSelect": 3 },
            ],
            "indexes": [
                "CREATE INDEX i_labels ON things USING gin (labels)",
                "CREATE INDEX i_members ON things USING gin (members)",
            ],
        }),
    )
    .await;
    let mut ids = Vec::new();
    for name in ["ann", "bo"] {
        let person = create(
            app,
            token,
            "/api/collections/people/records",
            json!({ "name": name }),
        )
        .await;
        ids.push(person["id"].as_str().unwrap().to_string());
    }
    let mut things = Vec::new();
    for (labels, members) in [
        (json!([]), json!([])),
        (json!(["a"]), json!([ids[0]])),
        (json!(["a", "b"]), json!([ids[0], ids[1]])),
        (json!(["b", "c"]), json!([ids[1]])),
    ] {
        let thing = create(
            app,
            token,
            "/api/collections/things/records",
            json!({ "labels": labels, "members": members }),
        )
        .await;
        things.push((thing["id"].as_str().unwrap().to_string(), labels, members));
    }
    (ids, things)
}

#[tokio::test]
async fn filters_on_multiple_values_select_the_same_records() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (people, things) = seed(&app, &token).await;
    let ann = people[0].as_str();
    // (filter, the things it selects, by position in `seed`)
    let cases: Vec<(String, Vec<usize>)> = vec![
        ("labels ?= 'a'".into(), vec![1, 2]),
        ("'a' ?= labels".into(), vec![1, 2]),
        ("labels = 'a'".into(), vec![1]),
        ("labels ?= ''".into(), vec![0]),
        ("labels = ''".into(), vec![0]),
        ("labels ?!= 'a'".into(), vec![0, 2, 3]),
        ("labels ?= 'a' || labels ?= 'c'".into(), vec![1, 2, 3]),
        ("labels ?= 'a' && labels ?= 'b'".into(), vec![2]),
        ("labels:each ?= 'b'".into(), vec![2, 3]),
        (format!("members ?= '{ann}'"), vec![1, 2]),
        (format!("members = '{ann}'"), vec![1]),
        (format!("members.id ?= '{ann}'"), vec![1, 2]),
        (format!("members.id = '{ann}'"), vec![1]),
        ("members.id ?= ''".into(), vec![]),
        ("members.name ?= 'ann'".into(), vec![1, 2]),
    ];
    for (filter, expected) in cases {
        let encoded: String = form_urlencoded::byte_serialize(filter.as_bytes()).collect();
        let uri = format!("/api/collections/things/records?sort=@rowid&filter={encoded}");
        let (status, res) = admin(&app, &token, "GET", &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{filter}: {res}");
        let found: Vec<&str> = res["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        let expected: Vec<&str> = expected.iter().map(|i| things[*i].0.as_str()).collect();
        assert_eq!(found, expected, "{filter}");
    }

    // back-relation expand: each person with the things that list them
    let uri = "/api/collections/people/records?sort=@rowid&expand=things_via_members";
    let (status, res) = admin(&app, &token, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for (i, expected) in [(0, vec![1, 2]), (1, vec![2, 3])] {
        let mut found: Vec<&str> = res["items"][i]["expand"]["things_via_members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        let mut expected: Vec<&str> = expected.iter().map(|i| things[*i].0.as_str()).collect();
        found.sort_unstable();
        expected.sort_unstable();
        assert_eq!(found, expected);
    }
    tdb.drop_db().await;
}

#[tokio::test]
async fn a_gin_index_serves_membership_filters() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (people, _) = seed(&app, &token).await;
    let registry = app.core().unwrap().registry();
    let things = registry.get("things").unwrap().clone();
    let db = tdb.pool().get().await.unwrap();
    // (with a handful of rows a scan is cheaper: only say whether an index can be used)
    db.batch_execute("SET enable_seqscan = off").await.unwrap();
    for (filter, index) in [
        ("labels ?= 'a'".to_string(), "i_labels"),
        ("labels = 'a'".to_string(), "i_labels"),
        (format!("members ?= '{}'", people[0]), "i_members"),
        (format!("members.id ?= '{}'", people[0]), "i_members"),
        (
            r#"jsonContains(labels, '["a"]') = true"#.to_string(),
            "i_labels",
        ),
        (
            r#"jsonPath(labels, '$[*] ? (@ == "a")') = true"#.to_string(),
            "i_labels",
        ),
    ] {
        let mut request = RequestInfo::new("GET");
        request.registry = Some(registry.clone());
        let scope = Scope {
            collection: &things,
            alias: "t",
            request: &request,
            allow_hidden: true,
        };
        let mut params = Params::default();
        let condition = to_sql(&filter, &scope, &mut params).unwrap();
        let plan: Vec<String> = db
            .query_typed(
                &format!("EXPLAIN SELECT 1 FROM slonbase.things t WHERE {condition}"),
                &params.typed(),
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        let plan = plan.join("\n");
        assert!(plan.contains(index), "{filter}:\n{condition}\n{plan}");
    }
    tdb.drop_db().await;
}
