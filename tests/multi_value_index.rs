//! Filters on multi-value fields: what they select, and that a GIN index serves them.

mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};
use slonbase::app::App;
use slonbase::filter::{Params, RequestInfo, Scope, to_sql};
use slonbase::records::expand::back_relation_condition;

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
        ("members.id ?= ''".into(), vec![0]),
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

/// The ids of the records a list request returns.
async fn listed(app: &Arc<App>, token: &str, collection: &str, filter: &str) -> Vec<String> {
    let encoded: String = form_urlencoded::byte_serialize(filter.as_bytes()).collect();
    let uri = format!("/api/collections/{collection}/records?sort=@rowid&filter={encoded}");
    let (status, res) = admin(app, token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{filter}: {res}");
    res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

/// `relation.id` looks at the related records that exist and that the caller may see, which the
/// relation can list more of: a missing record, or one a rule hides.
#[tokio::test]
async fn relation_ids_leave_out_missing_and_hidden_records() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    // users see only themselves
    let users = create(
        &app,
        &token,
        "/api/collections",
        json!({
            "name": "users", "type": "auth",
            "listRule": "id = @request.auth.id", "viewRule": "id = @request.auth.id",
        }),
    )
    .await;
    create(
        &app,
        &token,
        "/api/collections",
        json!({
            "name": "teams",
            "listRule": "members ?= @request.auth.id",
            "fields": [
                { "name": "members", "type": "relation", "collectionId": users["id"], "maxSelect": 3 },
            ],
            "indexes": ["CREATE INDEX i_team_members ON teams USING gin (members)"],
        }),
    )
    .await;
    let mut people = Vec::new();
    for email in ["ann@example.com", "bo@example.com"] {
        let user = create(
            &app,
            &token,
            "/api/collections/users/records",
            json!({ "email": email, "password": "password-123", "passwordConfirm": "password-123" }),
        )
        .await;
        let (status, signed) = request(
            &app,
            "POST",
            "/api/collections/users/auth-with-password",
            &[],
            Some(json!({ "identity": email, "password": "password-123" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{signed}");
        people.push((
            user["id"].as_str().unwrap().to_string(),
            signed["token"].as_str().unwrap().to_string(),
        ));
    }
    let (ann, ann_token) = (people[0].0.as_str(), people[0].1.as_str());
    let bo = people[1].0.as_str();
    let missing = "missingid000001";
    let mut teams = Vec::new();
    for members in [json!([ann]), json!([ann, bo]), json!([bo]), json!([ann])] {
        let team = create(
            &app,
            &token,
            "/api/collections/teams/records",
            json!({ "members": members }),
        )
        .await;
        teams.push(team["id"].as_str().unwrap().to_string());
    }
    // the last one also lists a record that doesn't exist (one deleted outside the API)
    tdb.pool()
        .get()
        .await
        .unwrap()
        .execute(
            "UPDATE slonbase.teams SET members = jsonb_build_array($1::text, $2::text) WHERE id = $3",
            &[&ann, &missing, &teams[3]],
        )
        .await
        .unwrap();

    // (filter, the teams it selects for a superuser, and for ann, by position)
    let cases: Vec<(String, Vec<usize>, Vec<usize>)> = vec![
        ("".into(), vec![0, 1, 2, 3], vec![0, 1, 3]),
        (format!("members ?= '{ann}'"), vec![0, 1, 3], vec![0, 1, 3]),
        (format!("members = '{ann}'"), vec![0], vec![0]),
        (format!("members ?= '{missing}'"), vec![3], vec![3]),
        (
            format!("members.id ?= '{ann}'"),
            vec![0, 1, 3],
            vec![0, 1, 3],
        ),
        // bo is hidden from ann: her teams list only her
        (format!("members.id = '{ann}'"), vec![0, 3], vec![0, 1, 3]),
        (format!("members.id ?= '{bo}'"), vec![1, 2], vec![]),
        (format!("members.id ?= '{missing}'"), vec![], vec![]),
        (format!("members.id ?!= '{ann}'"), vec![1, 2], vec![]),
    ];
    for (filter, as_superuser, as_ann) in cases {
        for (caller, expected) in [(token.as_str(), as_superuser), (ann_token, as_ann)] {
            let expected: Vec<&str> = expected.iter().map(|i| teams[*i].as_str()).collect();
            assert_eq!(
                listed(&app, caller, "teams", &filter).await,
                expected,
                "{filter}"
            );
        }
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
    let mut request = RequestInfo::new("GET");
    request.registry = Some(registry.clone());
    let scope = Scope {
        collection: &things,
        alias: "t",
        request: &request,
        allow_hidden: true,
    };
    let mut conditions = Vec::new();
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
        let mut params = Params::default();
        let condition = to_sql(&filter, &scope, &mut params).unwrap();
        conditions.push((filter, condition, params, index));
    }
    // expanding `things_via_members`
    let mut params = Params::default();
    let condition = back_relation_condition(r#"t."members""#, true, &people, &mut params);
    conditions.push(("things_via_members".into(), condition, params, "i_members"));
    for (what, condition, params, index) in conditions {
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
        assert!(plan.contains(index), "{what}:\n{condition}\n{plan}");
    }
    tdb.drop_db().await;
}

/// An `@collection` lookup with no rows gives NULL lists, and a relation that is empty or points at
/// no record has no list: an index that serves the filters on them doesn't change what they
/// select, rules included. A list that isn't there holds no value, as in PocketBase.
#[tokio::test]
async fn lookups_without_rows_select_as_before() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, token, _dir) = ready_app(&tdb).await;
    let (people, things) = seed(&app, &token).await;
    let (ann, bo) = (people[0].as_str(), people[1].as_str());
    let people_id = admin(&app, &token, "GET", "/api/collections/people", None)
        .await
        .1["id"]
        .clone();
    create(
        &app,
        &token,
        "/api/collections",
        json!({
            "name": "nothing",
            "fields": [
                { "name": "labels", "type": "select", "values": ["a", "b"], "maxSelect": 2 },
                { "name": "members", "type": "relation", "collectionId": people_id, "maxSelect": 2 },
            ],
            "indexes": ["CREATE INDEX i_nothing_labels ON nothing USING gin (labels)"],
        }),
    )
    .await;

    // (filter on people, the people it selects, by position)
    let cases: Vec<(String, Vec<usize>)> = vec![
        // no list at all holds nothing
        ("@collection.nothing.labels = 'a'".into(), vec![]),
        ("'a' = @collection.nothing.labels".into(), vec![]),
        (
            "@collection.nothing.labels = 'a' && name = 'ann'".into(),
            vec![],
        ),
        (
            "@collection.nothing.labels = 'a' || name = 'ann'".into(),
            vec![0],
        ),
        ("@collection.nothing.labels ?= 'a'".into(), vec![]),
        (
            "@collection.nothing.labels ?= 'a' || name = 'ann'".into(),
            vec![0],
        ),
        ("@collection.nothing.labels ?!= 'a'".into(), vec![]),
        (format!("@collection.nothing.members = '{ann}'"), vec![]),
        (format!("@collection.nothing.members ?= '{ann}'"), vec![]),
        (format!("@collection.nothing.members.id = '{ann}'"), vec![]),
        (
            format!("@collection.nothing.members.id ?= '{ann}' || name = 'bo'"),
            vec![1],
        ),
        // lookups with rows
        ("@collection.things.labels = 'a'".into(), vec![0, 1]),
        ("@collection.things.labels = 'c'".into(), vec![]),
        (format!("@collection.things.members = '{bo}'"), vec![0, 1]),
        (
            "@collection.things.members ?= id && @collection.things.labels = 'a'".into(),
            vec![0],
        ),
        (
            "@collection.things.members ?= id && @collection.things.labels ?= 'c'".into(),
            vec![1],
        ),
    ];
    for (filter, expected) in cases {
        let expected: Vec<&str> = expected.iter().map(|i| people[*i].as_str()).collect();
        assert_eq!(
            listed(&app, &token, "people", &filter).await,
            expected,
            "{filter}"
        );
    }

    // as a rule
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/people",
        Some(json!({ "listRule": "@collection.nothing.labels = 'a'" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = request(&app, "GET", "/api/collections/people/records", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["totalItems"], 0, "{res}");

    // lists reached through a single relation that is empty or points at no record
    let things_id = admin(&app, &token, "GET", "/api/collections/things", None)
        .await
        .1["id"]
        .clone();
    create(
        &app,
        &token,
        "/api/collections",
        json!({
            "name": "cards", "listRule": "",
            "fields": [{ "name": "owner", "type": "relation", "collectionId": things_id, "maxSelect": 1 }],
        }),
    )
    .await;
    let mut cards = Vec::new();
    for owner in [
        "",
        things[1].0.as_str(),
        things[1].0.as_str(),
        things[2].0.as_str(),
    ] {
        let card = create(
            &app,
            &token,
            "/api/collections/cards/records",
            json!({ "owner": owner }),
        )
        .await;
        cards.push(card["id"].as_str().unwrap().to_string());
    }
    // the third points at a record that doesn't exist (one deleted outside the API)
    tdb.pool()
        .get()
        .await
        .unwrap()
        .execute(
            "UPDATE slonbase.cards SET owner = 'missingid000001' WHERE id = $1",
            &[&cards[2]],
        )
        .await
        .unwrap();
    let users = create(
        &app,
        &token,
        "/api/collections",
        json!({
            "name": "users", "type": "auth",
            "fields": [{ "name": "fav", "type": "relation", "collectionId": things_id, "maxSelect": 1 }],
        }),
    )
    .await;
    assert_eq!(users["type"], "auth");
    create(
        &app,
        &token,
        "/api/collections/users/records",
        json!({ "email": "ann@example.com", "password": "password-123", "passwordConfirm": "password-123" }),
    )
    .await;
    let (status, signed) = request(
        &app,
        "POST",
        "/api/collections/users/auth-with-password",
        &[],
        Some(json!({ "identity": "ann@example.com", "password": "password-123" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{signed}");
    let user_token = signed["token"].as_str().unwrap();

    // (filter on cards, the caller, the cards it selects, by position)
    let cases: Vec<(&str, &str, Vec<usize>)> = vec![
        ("owner.labels = 'a'", &token, vec![1]),
        ("owner.labels ?= 'a'", &token, vec![1, 3]),
        ("owner.labels = 'a' || owner = ''", &token, vec![0, 1]),
        ("owner.members.name = 'ann'", &token, vec![1]),
        ("@request.auth.fav.labels = 'a'", user_token, vec![]),
        (
            "@request.auth.fav.labels ?= 'a' || owner = ''",
            user_token,
            vec![0],
        ),
        (
            "@request.auth.fav.members.id = 'x' || owner = ''",
            user_token,
            vec![0],
        ),
    ];
    for (filter, caller, expected) in cases {
        let expected: Vec<&str> = expected.iter().map(|i| cards[*i].as_str()).collect();
        assert_eq!(
            listed(&app, caller, "cards", filter).await,
            expected,
            "{filter}"
        );
    }
    // (filter on people, through a lookup and then a relation)
    let cases: Vec<(&str, Vec<usize>)> = vec![
        ("@collection.cards.owner.labels = 'a'", vec![0, 1]),
        ("@collection.nothing.members.name = 'ann'", vec![]),
        (
            "@collection.nothing.members.name ?= 'ann' || name = 'bo'",
            vec![1],
        ),
    ];
    for (filter, expected) in cases {
        let expected: Vec<&str> = expected.iter().map(|i| people[*i].as_str()).collect();
        assert_eq!(
            listed(&app, &token, "people", filter).await,
            expected,
            "{filter}"
        );
    }
    let (status, res) = admin(
        &app,
        &token,
        "PATCH",
        "/api/collections/cards",
        Some(json!({ "listRule": "owner.labels = 'a'" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = request(&app, "GET", "/api/collections/cards/records", &[], None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let found: Vec<&str> = res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(found, [cards[1].as_str()], "{res}");
    tdb.drop_db().await;
}
