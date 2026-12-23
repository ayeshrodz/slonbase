//! What rules and filters make of values that aren't there, of empty ones and of lists, as
//! tables of the records each comparison matches. See `setup_flow.rs` for how to point the
//! tests at a database.
//!
//! The records of `items`: `E` has nothing set and no related record; `A` and `B` hold values
//! (`B` two items in its lists); `C` has nothing set but a related record that exists and is
//! itself empty, and a JSON object whose key holds `""`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::*;
use slonbase::app::App;

struct Env {
    app: Arc<App>,
    admin: String,
}

impl Env {
    async fn send(
        &self,
        token: Option<&str>,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let auth = token.map(|t| format!("Bearer {t}"));
        let headers: Vec<(&str, &str)> =
            auth.iter().map(|a| ("authorization", a.as_str())).collect();
        request(&self.app, method, uri, &headers, body).await
    }

    async fn admin(&self, method: &str, uri: &str, body: Value) -> Value {
        let (status, res) = self.send(Some(&self.admin), method, uri, Some(body)).await;
        assert!(status.is_success(), "{method} {uri} -> {status}: {res}");
        res
    }

    /// The records of `items` that `filter` matches for `token`, by their letters.
    async fn matched(&self, token: &str, filter: &str, query: &str) -> String {
        let filter: String = form_urlencoded::byte_serialize(filter.as_bytes()).collect();
        let uri = format!("/api/collections/items/records?perPage=50&filter={filter}{query}");
        let (status, res) = self.send(Some(token), "GET", &uri, None).await;
        if status != StatusCode::OK {
            return status.as_u16().to_string();
        }
        letters(&res)
    }

    /// Checks a table of filters, as a superuser.
    async fn expect(&self, table: &[(&str, &str)]) {
        let mut wrong = Vec::new();
        for (filter, records) in table {
            let got = self.matched(&self.admin, filter, "&e=&p=a").await;
            if got != *records {
                wrong.push(format!("{filter}: got {got:?}, expected {records:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    async fn token(&self, user: &str) -> String {
        let (status, res) = self
            .send(
                None,
                "POST",
                "/api/collections/users/auth-with-password",
                Some(json!({ "identity": format!("{user}@example.com"), "password": PASSWORD })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        res["token"].as_str().unwrap().to_string()
    }

    /// Gives `items` the list rule `rule` and returns what each caller lists.
    async fn listed(&self, rule: &str, callers: &[Option<&str>]) -> Vec<String> {
        self.admin(
            "PATCH",
            "/api/collections/items",
            json!({ "listRule": rule }),
        )
        .await;
        let mut seen = Vec::new();
        for caller in callers {
            let (status, res) = self
                .send(*caller, "GET", "/api/collections/items/records", None)
                .await;
            seen.push(if status == StatusCode::OK {
                letters(&res)
            } else {
                status.as_u16().to_string()
            });
        }
        seen
    }
}

const PASSWORD: &str = "password-0123";

/// A list's records as their letters, `-` for none.
fn letters(list: &Value) -> String {
    let mut letters: Vec<char> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().chars().last().unwrap())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    letters.sort_unstable();
    if letters.is_empty() {
        return "-".into();
    }
    letters.into_iter().collect()
}

fn rel(n: u8) -> String {
    format!("rel00000000000{n}")
}

/// `items`, what it points at (`rel`) and three callers: `u1` with two teams, `u2` with one and
/// `u3` with nothing set.
async fn env(tdb: &TestDb) -> (Env, tempfile::TempDir) {
    let (app, admin, dir) = ready_app(tdb).await;
    let env = Env { app, admin };
    let tags =
        json!({ "name": "tags", "type": "select", "values": ["a", "b", "c"], "maxSelect": 3 });
    let related = env
        .admin(
            "POST",
            "/api/collections",
            json!({ "name": "rel", "listRule": "", "viewRule": "", "fields": [
                { "name": "name", "type": "text" },
                { "name": "num", "type": "number" },
                { "name": "flag", "type": "bool" },
                { "name": "dt", "type": "date" },
                tags,
            ] }),
        )
        .await;
    let relation = |name: &str, max: u8| json!({ "name": name, "type": "relation", "collectionId": related["id"], "maxSelect": max });
    env.admin(
        "POST",
        "/api/collections",
        json!({ "name": "users", "type": "auth", "fields": [
            { "name": "role", "type": "text" },
            { "name": "lvl", "type": "number" },
            { "name": "since", "type": "date" },
            relation("team", 1),
            relation("teams", 5),
        ] }),
    )
    .await;
    env.admin(
        "POST",
        "/api/collections",
        json!({ "name": "items", "listRule": "", "viewRule": "", "fields": [
            { "name": "t", "type": "text" },
            { "name": "n", "type": "number" },
            { "name": "b", "type": "bool" },
            { "name": "d", "type": "date" },
            { "name": "s", "type": "select", "values": ["a", "b", "c"], "maxSelect": 1 },
            { "name": "sm", "type": "select", "values": ["a", "b", "c"], "maxSelect": 3 },
            relation("r", 1),
            relation("rm", 5),
            { "name": "j", "type": "json" },
        ] }),
    )
    .await;

    for record in [
        json!({ "id": rel(1), "name": "a", "num": 1, "flag": true,
                "dt": "2024-01-01 00:00:00.000Z", "tags": ["a"] }),
        json!({ "id": rel(2), "name": "b", "num": 2, "flag": false,
                "dt": "2025-01-01 00:00:00.000Z", "tags": ["a", "b"] }),
        json!({ "id": rel(3) }),
    ] {
        env.admin("POST", "/api/collections/rel/records", record)
            .await;
    }
    for (name, mut record) in [
        (
            "u1",
            json!({ "role": "a", "lvl": 1, "since": "2024-01-01 00:00:00.000Z",
                    "team": rel(1), "teams": [rel(1), rel(2)] }),
        ),
        ("u2", json!({ "role": "b", "lvl": 2, "teams": [rel(2)] })),
        ("u3", json!({})),
    ] {
        record["email"] = json!(format!("{name}@example.com"));
        record["password"] = json!(PASSWORD);
        record["passwordConfirm"] = json!(PASSWORD);
        env.admin("POST", "/api/collections/users/records", record)
            .await;
    }
    for (letter, mut record) in [
        ("e", json!({})),
        (
            "a",
            json!({ "t": "a", "n": 1, "b": true, "d": "2024-01-01 00:00:00.000Z", "s": "a",
                    "sm": ["a"], "r": rel(1), "rm": [rel(1)], "j": { "k": "a" } }),
        ),
        (
            "b",
            json!({ "t": "b", "n": 2, "b": false, "d": "2025-01-01 00:00:00.000Z", "s": "b",
                    "sm": ["a", "b"], "r": rel(2), "rm": [rel(1), rel(2)], "j": { "k": "b" } }),
        ),
        (
            "c",
            json!({ "r": rel(3), "rm": [rel(3)], "j": { "k": "" } }),
        ),
    ] {
        record["id"] = json!(format!("item0000000000{letter}"));
        env.admin("POST", "/api/collections/items/records", record)
            .await;
    }
    (env, dir)
}

const FIELDS: &[&str] = &[
    "t", "n", "b", "d", "s", "sm", "r", "rm", "r.name", "r.num", "r.flag", "r.dt", "r.tags",
    "rm.name", "rm.id", "rm:each", "sm:each", "j.k", "j",
];

#[tokio::test]
async fn a_missing_operand_matches_nothing_but_equality() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    let mut wrong = Vec::new();
    for op in [
        "~", "!~", ">", ">=", "<", "<=", "?~", "?!~", "?>", "?>=", "?<", "?<=",
    ] {
        for missing in [
            "null",
            "@request.query.miss",
            "@request.headers.miss",
            "@request.body.miss",
        ] {
            for field in FIELDS {
                for filter in [
                    format!("{field} {op} {missing}"),
                    format!("{missing} {op} {field}"),
                ] {
                    let got = env.matched(&env.admin, &filter, "").await;
                    if got != "-" {
                        wrong.push(format!("{filter}: {got}"));
                    }
                }
            }
            for filter in [
                format!("{missing} {op} \"zz\""),
                format!("\"zz\" {op} {missing}"),
            ] {
                let got = env.matched(&env.admin, &filter, "").await;
                if got != "-" {
                    wrong.push(format!("{filter}: {got}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // `=` and `!=` take a missing value as an empty one
    env.expect(&[
        ("t = @request.query.miss", "CE"),
        ("@request.query.miss = t", "CE"),
        ("t != @request.query.miss", "AB"),
        ("t ?= null", "CE"),
        ("t ?!= null", "AB"),
        ("@request.query.miss != \"zz\"", "ABCE"),
        ("null = null", "ABCE"),
        ("null != null", "-"),
    ])
    .await;

    // for every kind of caller: a guest has no `@request.auth.*`, and no caller a field its
    // collection lacks
    let u3 = env.token("u3").await;
    for rule in [
        "sm ~ @request.auth.id",
        "rm.id ?~ @request.auth.id",
        "n >= @request.auth.lvl",
        "n > @request.auth.nofield",
        "@request.auth.lvl < 5",
        "@request.auth.role !~ \"banned\"",
        "@request.auth.team.name !~ \"banned\"",
        "@request.auth.teams.name ?!~ \"banned\"",
        "d < @request.auth.since",
    ] {
        assert_eq!(env.listed(rule, &[None]).await, ["-"], "{rule}");
    }
    assert_eq!(
        env.listed("@request.auth.team.name !~ \"banned\"", &[Some(&u3)])
            .await,
        ["-"]
    );

    tdb.drop_db().await;
}

#[tokio::test]
async fn empty_values_are_empty_however_they_are_stored() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    env.expect(&[
        // dates
        ("d = \"\"", "CE"),
        ("d != \"\"", "AB"),
        ("d != @request.query.e", "AB"),
        ("d ~ \"\"", "ABCE"),
        ("d !~ \"\"", "-"),
        ("d !~ \"2024\"", "BCE"),
        ("d ~ \"2024\"", "A"),
        // the end of a path: no related record, or an empty one
        ("r.name = \"\"", "CE"),
        ("r.name != \"\"", "AB"),
        ("r.name !~ \"\"", "-"),
        ("r.name !~ \"a\"", "BC"),
        ("r.num = \"\"", "E"),
        ("r.num != \"\"", "ABC"),
        ("r.flag = \"\"", "E"),
        ("r.flag != \"\"", "ABC"),
        ("r.dt = \"\"", "CE"),
        ("r.dt != \"\"", "AB"),
        ("r.dt !~ \"2024\"", "BC"),
        ("r.dt ~ \"\"", "ABC"),
        ("rm.name = \"\"", "CE"),
        ("rm.name != \"\"", "AB"),
        ("rm.id = \"\"", "E"),
        ("rm.id != \"\"", "ABC"),
        // an own bool is false when it is ""
        ("b = \"\"", "BCE"),
        ("b != \"\"", "A"),
        // a number is lower than a text that isn't one
        ("n > \"\"", "-"),
        ("n >= @request.query.e", "-"),
        ("n < \"\"", "ABCE"),
        ("n <= \"abc\"", "ABCE"),
        ("\"\" < n", "-"),
        ("\"\" > n", "ABCE"),
        ("n = \"\"", "-"),
        ("b > \"\"", "-"),
        ("b <= \"\"", "ABCE"),
        ("r.num > \"\"", "-"),
        ("r.num < \"\"", "ABC"),
        // JSON: "" and a missing key stay apart
        ("j.k = \"\"", "C"),
        ("j.k != \"\"", "ABE"),
        ("j.k !~ \"a\"", "BC"),
        ("j !~ \"a\"", "BC"),
        // two columns or paths
        ("r.name = t", "ABCE"),
        ("r.name != t", "-"),
        ("d = r.dt", "ABCE"),
        ("d = t", "CE"),
        ("d != t", "AB"),
        ("t != @request.auth.team.name", "AB"),
        ("t !~ @request.auth.team.name", "-"),
        ("j.k = t", "ABC"),
        ("j.k != t", "E"),
    ])
    .await;

    // the caller without a team, and one with: two empty values are equal
    let (u1, u3) = (env.token("u1").await, env.token("u3").await);
    assert_eq!(
        env.listed("r.name = @request.auth.team.name", &[Some(&u1), Some(&u3)])
            .await,
        ["A", "CE"]
    );
    assert_eq!(
        env.listed("r.name != @request.auth.team.name", &[Some(&u1), Some(&u3)])
            .await,
        ["BCE", "AB"]
    );
    assert_eq!(
        env.listed("d != @request.auth.since", &[Some(&u1), Some(&u3)])
            .await,
        ["BCE", "AB"]
    );

    tdb.drop_db().await;
}

#[tokio::test]
async fn a_list_on_its_own_is_read_as_a_whole() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    env.expect(&[
        ("sm ~ \"a\"", "AB"),
        ("sm !~ \"a\"", "CE"),
        ("sm ?~ \"a\"", "AB"),
        ("sm ?!~ \"a\"", "CE"),
        ("sm = \"a\"", "A"),
        ("sm ?= \"a\"", "AB"),
        ("sm != \"a\"", "CE"),
        ("sm ?!= \"a\"", "BCE"),
        ("sm = \"\"", "CE"),
        ("sm != null", "AB"),
        ("sm = \"[]\"", "CE"),
        ("sm != \"[]\"", "AB"),
        ("\"[]\" = sm", "CE"),
        ("sm:length = 2", "B"),
        // `:each` and paths through several records keep asking for every item
        ("sm:each ~ \"a\"", "A"),
        ("rm:each ~ \"1\"", "A"),
        ("rm.name ~ \"a\"", "A"),
        // a list at the end of single relations is a list on its own
        ("r.tags ~ \"b\"", "B"),
        ("r.tags !~ \"b\"", "AC"),
        ("r.tags ?!~ \"b\"", "AC"),
        ("r.tags = \"[]\"", "C"),
        ("r.tags != \"[]\"", "ABE"),
    ])
    .await;

    let u1 = env.token("u1").await;
    assert_eq!(
        env.listed("@request.auth.teams ~ r", &[Some(&u1)]).await,
        ["ABE"]
    );

    tdb.drop_db().await;
}

#[tokio::test]
async fn two_lists_are_compared() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    let (u1, u2, u3) = (
        env.token("u1").await,
        env.token("u2").await,
        env.token("u3").await,
    );
    let callers = [Some(u1.as_str()), Some(u2.as_str()), Some(u3.as_str())];
    for (rule, expected) in [
        ("rm.id ?= @request.auth.teams.id", ["AB", "B", "-"]),
        ("rm.id = @request.auth.teams.id", ["-", "-", "-"]),
        ("rm.id != @request.auth.teams.id", ["CE", "ACE", "ABC"]),
        ("rm.id ?!= @request.auth.teams.id", ["ABCE", "ABCE", "ABC"]),
        ("rm.id ?~ @request.auth.teams.id", ["AB", "B", "-"]),
        ("rm.id ~ @request.auth.teams.id", ["-", "-", "-"]),
        ("rm.id !~ @request.auth.teams.id", ["C", "AC", "-"]),
        ("rm.id ?> @request.auth.teams.id", ["BC", "C", "-"]),
        ("rm.id > @request.auth.teams.id", ["C", "C", "-"]),
        // two lists on their own: the same list, or an item in common
        ("rm = @request.auth.teams", ["B", "-", "E"]),
        ("rm != @request.auth.teams", ["ACE", "ABCE", "ABC"]),
        ("rm ?= @request.auth.teams", ["AB", "B", "-"]),
    ] {
        assert_eq!(env.listed(rule, &callers).await, expected, "{rule}");
    }

    // a submitted list against the record's
    env.admin(
        "PATCH",
        "/api/collections/items",
        json!({ "updateRule": "@request.body.sm = sm" }),
    )
    .await;
    let uri = "/api/collections/items/records/item0000000000b";
    for (body, status) in [
        (json!({ "sm": ["a", "b"] }), StatusCode::OK),
        (json!({ "sm": ["b", "a"] }), StatusCode::NOT_FOUND),
        (json!({ "sm": ["a"] }), StatusCode::NOT_FOUND),
    ] {
        let (got, res) = env.send(None, "PATCH", uri, Some(body.clone())).await;
        assert_eq!(got, status, "{body}: {res}");
    }

    // what has no meaning for two lists is refused when the rule is saved
    for rule in [
        "@request.body.sm ~ sm",
        "sm !~ @request.body.sm",
        "rm > @request.auth.teams",
        "rm ?!= @request.auth.teams",
        "rm.name ?= r.tags",
    ] {
        let (status, res) = env
            .send(
                Some(&env.admin),
                "PATCH",
                "/api/collections/items",
                Some(json!({ "listRule": rule })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{rule}: {res}");
    }

    tdb.drop_db().await;
}

#[tokio::test]
async fn a_submitted_relation_is_followed() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    // rel 1 is "locked" (its flag is true), rel 2 is open
    for (rule, locked, open, unsent) in [
        ("@request.body.r.flag != true", false, true, true),
        ("@request.body.R.flag != true", false, true, true),
        ("@request.body.r.flag = true", true, false, false),
        ("@request.body.rm.name != \"a\"", false, true, true),
        ("@request.body.rm.name ?= \"a\"", true, false, false),
        ("@request.body.rm.name !~ \"a\"", false, true, false),
    ] {
        env.admin(
            "PATCH",
            "/api/collections/items",
            json!({ "createRule": rule, "updateRule": rule }),
        )
        .await;
        for (body, allowed) in [
            (json!({ "r": rel(1), "rm": [rel(1), rel(2)] }), locked),
            (json!({ "r": rel(2), "rm": [rel(2)] }), open),
            (json!({}), unsent),
        ] {
            let (status, res) = env
                .send(
                    None,
                    "POST",
                    "/api/collections/items/records",
                    Some(body.clone()),
                )
                .await;
            assert_eq!(status.is_success(), allowed, "create {rule} {body}: {res}");
            let (status, res) = env
                .send(
                    None,
                    "PATCH",
                    "/api/collections/items/records/item0000000000a",
                    Some(body.clone()),
                )
                .await;
            assert_eq!(status.is_success(), allowed, "update {rule} {body}: {res}");
        }
    }
    for rule in ["@request.body.r.nope = 1", "@request.body.rm.name.x = 1"] {
        let (status, res) = env
            .send(
                Some(&env.admin),
                "PATCH",
                "/api/collections/items",
                Some(json!({ "createRule": rule })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{rule}: {res}");
    }

    tdb.drop_db().await;
}

/// A rule that compares with a value a guest doesn't have grants nothing, on any way to a
/// record.
#[tokio::test]
async fn a_missing_value_grants_no_operation() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    let rule = "sm ~ @request.auth.id";
    env.admin(
        "PATCH",
        "/api/collections/items",
        json!({ "listRule": rule, "viewRule": rule, "createRule": rule,
                "updateRule": rule, "deleteRule": rule }),
    )
    .await;
    let mut events = Events::open(&env.app).await;
    let (status, res) = env
        .send(
            None,
            "POST",
            "/api/realtime",
            Some(json!({ "clientId": events.client_id, "subscriptions": ["items"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{res}");

    let records = "/api/collections/items/records";
    let one = format!("{records}/item0000000000a");
    let (status, res) = env.send(None, "GET", records, None).await;
    assert_eq!((status, letters(&res).as_str()), (StatusCode::OK, "-"));
    for (method, uri, body, expected) in [
        ("GET", one.as_str(), None, StatusCode::NOT_FOUND),
        (
            "POST",
            records,
            Some(json!({ "sm": ["a"] })),
            StatusCode::BAD_REQUEST,
        ),
        (
            "PATCH",
            &one,
            Some(json!({ "t": "x" })),
            StatusCode::NOT_FOUND,
        ),
        ("DELETE", &one, None, StatusCode::NOT_FOUND),
    ] {
        let (status, res) = env.send(None, method, uri, body).await;
        assert_eq!(status, expected, "{method} {uri}: {res}");
    }
    env.admin("PATCH", &one, json!({ "t": "changed" })).await;
    assert_eq!(events.next(Duration::from_millis(1500)).await, None);

    tdb.drop_db().await;
}

/// An empty value of the caller or of the request doesn't pass a minimum.
#[tokio::test]
async fn an_empty_value_passes_no_minimum() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    let u3 = env.token("u3").await;
    for rule in [
        "@request.auth.role >= 3",
        "@request.auth.role > 3",
        "3 < @request.auth.role",
        "@request.auth.role >= true",
        "@request.auth.since > 3",
    ] {
        assert_eq!(env.listed(rule, &[Some(&u3)]).await, ["-"], "{rule}");
    }
    env.admin(
        "PATCH",
        "/api/collections/items",
        json!({ "listRule": "@request.query.min > 3" }),
    )
    .await;
    let (status, res) = env
        .send(None, "GET", "/api/collections/items/records?min=", None)
        .await;
    assert_eq!((status, letters(&res).as_str()), (StatusCode::OK, "-"));

    tdb.drop_db().await;
}

/// An empty value the request gives is no bound, level or limit: nothing is ordered against it.
/// The same text written in the rule keeps ordering below numbers.
#[tokio::test]
async fn an_empty_request_value_orders_nothing() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    env.admin(
        "PATCH",
        "/api/collections/users",
        json!({ "fields+": [{ "name": "meta", "type": "json" }] }),
    )
    .await;
    let (status, res) = env
        .send(
            Some(&env.admin),
            "GET",
            "/api/collections/users/records?filter=email%3D%22u3%40example.com%22",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["items"][0]["id"].as_str().unwrap();
    env.admin(
        "PATCH",
        &format!("/api/collections/users/records/{id}"),
        json!({ "meta": { "k": "" } }),
    )
    .await;
    let u3 = env.token("u3").await;
    let mut wrong = Vec::new();
    for value in [
        "@request.auth.role",
        "@request.auth.since",
        "@request.auth.meta.k",
        "@request.auth.role:lower",
        "@request.query.e",
        "@request.headers.x_e",
        "@request.body.e",
        "strftime(\"%Y\", @request.query.e)",
    ] {
        for side in [
            "n",
            "b",
            "r.num",
            "rm.num",
            "sm:length",
            "geoDistance(n, n, 0, 0)",
            // a number or bool written in the rule
            "3",
            "true",
        ] {
            for op in ["<", "<=", ">", ">=", "?<", "?<=", "?>", "?>="] {
                for rule in [
                    format!("{side} {op} {value}"),
                    format!("{value} {op} {side}"),
                ] {
                    env.admin(
                        "PATCH",
                        "/api/collections/items",
                        json!({ "listRule": rule }),
                    )
                    .await;
                    let (status, res) = request(
                        &env.app,
                        "GET",
                        "/api/collections/items/records?e=",
                        &[("authorization", &u3), ("x-e", "")],
                        Some(json!({ "e": "" })),
                    )
                    .await;
                    if status != StatusCode::OK || letters(&res) != "-" {
                        wrong.push(format!("{rule}: {status} {}", letters(&res)));
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} {:#?}",
        wrong.len(),
        &wrong[..wrong.len().min(20)]
    );
    // a caller's list, empty, is the same
    assert_eq!(
        env.listed("n <= @request.auth.teams.num", &[Some(&u3)])
            .await,
        ["-"]
    );
    assert_eq!(env.listed("n < \"\"", &[Some(&u3)]).await, ["ABCE"]);

    tdb.drop_db().await;
}

/// In pairs, a list without items has nothing to be equal to or contained in: not the empty
/// list of a related record, nor the caller's.
#[tokio::test]
async fn an_empty_list_matches_nothing_in_pairs() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    let (u2, u3) = (env.token("u2").await, env.token("u3").await);
    // u2's team, and item C's, has no tags; u3 has no team
    let (status, res) = env
        .send(
            Some(&env.admin),
            "GET",
            "/api/collections/users/records?filter=email%3D%22u2%40example.com%22",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let id = res["items"][0]["id"].as_str().unwrap();
    env.admin(
        "PATCH",
        &format!("/api/collections/users/records/{id}"),
        json!({ "teams": [rel(3)] }),
    )
    .await;
    for rule in [
        "rm.tags ?= @request.auth.teams.tags",
        "rm.tags ?~ @request.auth.teams.tags",
        "rm.tags = @request.auth.teams.tags",
        "rm.tags ~ @request.auth.teams.tags",
        "@request.auth.teams.tags ?= rm.tags",
        "@request.auth.teams.tags ?~ rm.tags",
    ] {
        assert_eq!(
            env.listed(rule, &[Some(&u2), Some(&u3)]).await,
            ["-", "-"],
            "{rule}"
        );
    }

    tdb.drop_db().await;
}

/// An `@collection` lookup without a row has no list: nothing is found in it or missing from it.
#[tokio::test]
async fn an_empty_lookup_has_no_list() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    env.admin(
        "POST",
        "/api/collections",
        json!({ "name": "locks", "fields": [
            { "name": "tags", "type": "select", "values": ["banned", "x"], "maxSelect": 2 }
        ] }),
    )
    .await;
    let u3 = env.token("u3").await;
    for rule in [
        "@collection.locks.tags ?!~ \"banned\"",
        "@collection.locks.tags !~ \"banned\"",
        "@collection.locks.tags ~ \"banned\"",
        "@collection.locks.tags = @request.auth.teams",
        "@collection.locks.tags != @request.auth.teams",
        "@collection.locks.tags:each != @request.auth.teams",
    ] {
        assert_eq!(env.listed(rule, &[Some(&u3)]).await, ["-"], "{rule}");
    }

    // nor does a column of it differ from another empty value
    assert_eq!(
        env.listed(
            "@collection.locks.id != @request.auth.team.name",
            &[Some(&u3)]
        )
        .await,
        ["-"]
    );

    tdb.drop_db().await;
}

/// The items of a list on its own gain nothing from a value that is missing on the other side,
/// and such a list isn't compared with a list of items.
#[tokio::test]
async fn a_list_on_its_own_gains_no_match_from_a_missing_value() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    let u3 = env.token("u3").await;
    for rule in [
        "rm ?= @request.auth.team.name",
        "rm = @request.auth.team.name",
        "rm.id ?= @request.auth.teams",
        "rm ?= @request.auth.teams.id",
        "rm.id != @request.auth.teams",
        "r.tags = @request.auth.teams",
        "rm.num > @request.auth.teams.name",
    ] {
        assert_eq!(env.listed(rule, &[Some(&u3)]).await, ["-"], "{rule}");
    }

    // (a related record that is there, with an empty name, still equals an empty list's item)
    assert_eq!(
        env.listed("@request.auth.teams ?= r.name", &[Some(&u3)])
            .await,
        ["C"]
    );

    tdb.drop_db().await;
}

/// `:length` and `:isset` read the request only, so they are refused on a path through a
/// submitted relation instead of reading nothing.
#[tokio::test]
async fn a_modifier_a_submitted_path_cant_have_is_refused() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    for rule in [
        "@request.body.r.tags:length = 0",
        "@request.body.rm.tags:length = 0",
        "@request.body.r.tags:isset = false",
        "@request.body.rm.name:lower = \"a\"",
        "@request.body.r.name:lower != \"x\"",
        "@request.body.rm.tags:each != \"x\"",
    ] {
        let (status, res) = env
            .send(
                Some(&env.admin),
                "PATCH",
                "/api/collections/items",
                Some(json!({ "createRule": rule })),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{rule}: {res}");
    }

    tdb.drop_db().await;
}

/// `mfa.rule` adds protection when it holds: an upgrade must not stop asking for the second
/// factor, and the rule sees the request's query, headers and body.
#[tokio::test]
async fn an_mfa_rule_errs_on_the_side_of_asking() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    let sign_in = async |rule: &str, user: &str, headers: &[(&str, &str)]| {
        env.admin(
            "PATCH",
            "/api/collections/users",
            json!({ "mfa": { "enabled": true, "duration": 600, "rule": rule },
                    "otp": { "enabled": true } }),
        )
        .await;
        let (status, res) = request(
            &env.app,
            "POST",
            "/api/collections/users/auth-with-password?q=1",
            headers,
            Some(json!({ "identity": format!("{user}@example.com"), "password": PASSWORD })),
        )
        .await;
        assert_eq!(
            status == StatusCode::UNAUTHORIZED,
            res.get("mfaId").is_some(),
            "{res}"
        );
        status == StatusCode::UNAUTHORIZED
    };
    // what 2.8.1 asked for stays asked for, whatever is empty or wasn't sent
    for rule in [
        "team.name !~ \"x\"",
        "@request.headers.x_trusted !~ \"s3cr\"",
        "@request.query.skip !~ \"1\"",
        "@request.headers.x_trusted != \"s3cr\"",
        "since != \"\"",
        "team.name != \"\"",
        "role >= @request.query.min",
        "lvl > \"\"",
    ] {
        assert!(sign_in(rule, "u3", &[]).await, "{rule}");
    }
    // an empty value the request sends still asks, though elsewhere it orders nothing
    assert!(sign_in("lvl <= @request.headers.x_e", "u3", &[("x-e", "")]).await);
    // and what the request sends is seen
    for rule in [
        "@request.query.q = \"1\"",
        "@request.headers.x_t = \"1\"",
        "@request.body.identity = \"u3@example.com\"",
    ] {
        assert!(sign_in(rule, "u3", &[("x-t", "1")]).await, "{rule}");
    }
    for rule in ["@request.headers.x_t = \"1\"", "lvl > 5", "role = \"x\""] {
        assert!(!sign_in(rule, "u3", &[]).await, "{rule}");
    }

    tdb.drop_db().await;
}

/// A log filter may bind values its SQL doesn't use.
#[tokio::test]
async fn a_log_filter_with_an_unused_value_answers() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let env = Env { app, admin };
    for filter in [
        "strftime(\"%Y\", null) = \"\"",
        "strftime(\"%Y\", created) ~ null",
    ] {
        let filter: String = form_urlencoded::byte_serialize(filter.as_bytes()).collect();
        for uri in [
            format!("/api/logs?filter={filter}"),
            format!("/api/logs/stats?filter={filter}"),
        ] {
            let (status, res) = env.send(Some(&env.admin), "GET", &uri, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {res}");
        }
    }

    tdb.drop_db().await;
}

/// Check constraints are compiled like rules, but an empty date doesn't break a comparison.
#[tokio::test]
async fn an_empty_date_keeps_a_check_constraint() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, admin, _dir) = ready_app(&tdb).await;
    let env = Env { app, admin };
    env.admin(
        "POST",
        "/api/collections",
        json!({ "name": "spans",
            "fields": [
                { "name": "start", "type": "date" },
                { "name": "end", "type": "date" },
            ],
            "constraints": [
                { "name": "ordered", "type": "check", "expression": "end >= start" },
                { "name": "unlike", "type": "check", "expression": "end !~ '1999'" },
                { "name": "same_year", "type": "check", "expression": "start ~ '2024'" },
            ] }),
    )
    .await;
    let records = "/api/collections/spans/records";
    for (body, status) in [
        (json!({}), StatusCode::OK),
        (
            json!({ "start": "2024-01-01 00:00:00.000Z" }),
            StatusCode::OK,
        ),
        (
            json!({ "start": "2024-02-01 00:00:00.000Z", "end": "2024-01-01 00:00:00.000Z" }),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (got, res) = env
            .send(Some(&env.admin), "POST", records, Some(body.clone()))
            .await;
        assert_eq!(got, status, "{body}: {res}");
    }

    tdb.drop_db().await;
}

/// A connected realtime client.
struct Events {
    body: Body,
    buffer: String,
    client_id: String,
}

impl Events {
    async fn open(app: &Arc<App>) -> Self {
        let res = slonbase::server::router(app.clone())
            .oneshot(Request::get("/api/realtime").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let mut events = Self {
            body: res.into_body(),
            buffer: String::new(),
            client_id: String::new(),
        };
        let connect = events
            .next(Duration::from_secs(5))
            .await
            .expect("PB_CONNECT");
        let data = connect
            .lines()
            .find_map(|l| l.strip_prefix("data:"))
            .expect("data");
        let data: Value = serde_json::from_str(data).unwrap();
        events.client_id = data["clientId"].as_str().unwrap().to_string();
        events
    }

    /// The next event, `None` when none comes in `wait` (comments aside).
    async fn next(&mut self, wait: Duration) -> Option<String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let event: String = self.buffer.drain(..end + 2).collect();
                if event.contains("data:") {
                    return Some(event);
                }
                continue;
            }
            let frame = tokio::time::timeout_at(deadline, self.body.frame())
                .await
                .ok()??
                .ok()?;
            if let Ok(bytes) = frame.into_data() {
                self.buffer.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
    }
}

/// A record whose relation is empty makes a manage rule through it NULL, which must read as
/// "doesn't manage" rather than fail the request.
#[tokio::test]
async fn a_manage_rule_through_an_empty_relation_hides() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (env, _dir) = env(&tdb).await;
    env.admin(
        "PATCH",
        "/api/collections/users",
        json!({
            "listRule": "@request.auth.id != \"\"",
            "viewRule": "@request.auth.id != \"\"",
            "createRule": "",
            "manageRule": "team.name = @request.auth.role",
        }),
    )
    .await;
    let token = env.token("u2").await;
    let users = "/api/collections/users/records";

    let (status, res) = env.send(Some(&token), "GET", users, None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let items = res["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{res}");
    // only its own email shows
    assert_eq!(
        items.iter().filter(|r| r.get("email").is_some()).count(),
        1,
        "{res}"
    );
    // u3 has no team
    let other = items.iter().find(|r| r["role"] == "").expect("u3")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, res) = env
        .send(Some(&token), "GET", &format!("{users}/{other}"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(res.get("email").is_none(), "{res}");

    let (status, res) = env
        .send(
            Some(&token),
            "POST",
            users,
            Some(json!({ "email": "u4@example.com", "password": PASSWORD,
                         "passwordConfirm": PASSWORD })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = env
        .send(
            Some(&token),
            "PATCH",
            &format!("{users}/{other}"),
            Some(json!({ "role": "x" })),
        )
        .await;
    // nobody but the record itself and superusers passes the update rule
    assert_eq!(status, StatusCode::FORBIDDEN, "{res}");

    // and in an expand
    let users_id = env
        .admin("GET", "/api/collections/users", json!(null))
        .await["id"]
        .clone();
    env.admin(
        "POST",
        "/api/collections",
        json!({ "name": "notes", "viewRule": "", "fields": [
            { "name": "by", "type": "relation", "collectionId": users_id, "maxSelect": 1 }
        ] }),
    )
    .await;
    let note = env
        .admin(
            "POST",
            "/api/collections/notes/records",
            json!({ "by": other }),
        )
        .await;
    let (status, res) = env
        .send(
            Some(&token),
            "GET",
            &format!(
                "/api/collections/notes/records/{}?expand=by",
                note["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["expand"]["by"]["id"], other, "{res}");
    assert!(res["expand"]["by"].get("email").is_none(), "{res}");

    tdb.drop_db().await;
}
