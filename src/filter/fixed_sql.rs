//! The SQL and parameters of filters and sorts, as stored in `tests/fixtures/filter_sql/`:
//! the collections they are compiled against are in `collections.json` there.
//!
//! A case has a `filter:` or a `sort:` (both, for `sort=@rank`), and may have:
//!
//! - `on:` the collection (`posts`);
//! - `as:` who asks, `client` (the signed-in user's filter), `guest` (a client that isn't
//!   signed in), `rule` (an API rule, asked by the user), `guest-rule` or `superuser` (`rule`);
//! - `read:` how the filter is read, `filter`, `job`, `check`, `saving` or `protection`
//!   (`filter`);
//! - `request:` what differs from [`request`], as JSON.
//!
//! A block with only `on:`, `as:` or `read:` sets them for the rest of its file.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use super::compile::{
    AuthInfo, CompileError, Params, RequestContext, RequestInfo, Scope, compile, compile_check,
    compile_job, compile_protection, compile_saving,
};
use super::{Expr, parse, sort_keys};
use crate::collections::model::{Collection, completed_for_tests};
use crate::collections::store::Registry;
use crate::fixed_text::{self, Case};

/// The signed-in user's record.
fn user() -> Value {
    json!({
        "email": "ann@example.com",
        "verified": true,
        "name": "Ann",
        "nickname": "Annie",
        "age": 30,
        "tags": ["a", "b"],
        "wallet": "9007199254740993",
        "team": "team00000000001",
        "groups": ["team00000000001", "team00000000002"],
        "home": { "lon": 23.32, "lat": 42.69 },
        "prefs": { "level": 3, "dark": true, "list": ["a", 1], "nothing": null },
        "note": "hidden from clients",
        "pin": "secret"
    })
}

/// The request of a case, at a fixed time, with `changes` over it.
fn request(registry: &Arc<Registry>, asker: &str, changes: Option<&str>) -> RequestInfo {
    let mut request = json!({
        "method": "GET",
        "context": "default",
        "now": "2024-03-15T10:30:45.123Z",
        "query": { "q": "news", "num": "5", "empty": "" },
        "headers": { "x_token": "abc" },
        "body": {
            "title": "Hello",
            "views": "10",
            "total": "9007199254740993",
            "price": 1.5,
            "active": true,
            "published": "2024-01-01 00:00:00.000Z",
            "tags": ["a", "b"],
            "none": [],
            "meta": { "color": "red", "size": 2 },
            "author": "user00000000001",
            "editors": ["user00000000001", "user00000000002"],
            "role": "",
            "nothing": null
        },
        "auth": null,
        "registry": true
    });
    if !asker.starts_with("guest") {
        let (collection_id, collection_name) = match asker {
            "superuser" => ("pbc_3142635823", "_superusers"),
            _ => ("pbc_users", "users"),
        };
        request["auth"] = json!({
            "id": "user00000000001",
            "collectionId": collection_id,
            "collectionName": collection_name,
            "values": user()
        });
    }
    if let Some(changes) = changes {
        let changes: Map<String, Value> =
            serde_json::from_str(changes).unwrap_or_else(|e| panic!("request: {changes}: {e}"));
        for (key, value) in changes {
            assert!(request.get(&key).is_some(), "request: unknown {key:?}");
            request[key] = value;
        }
    }

    let text = |v: &Value| v.as_str().expect("a text").to_string();
    let texts = |v: &Value| -> HashMap<String, String> {
        v.as_object()
            .expect("an object")
            .iter()
            .map(|(k, v)| (k.clone(), text(v)))
            .collect()
    };
    let object = |v: &Value| v.as_object().expect("an object").clone();
    let auth = &request["auth"];
    for key in auth.as_object().into_iter().flatten().map(|(key, _)| key) {
        let known = ["id", "collectionId", "collectionName", "values"];
        assert!(known.contains(&key.as_str()), "auth: unknown {key:?}");
    }
    assert!(
        matches!(request["registry"], Value::Null | Value::Bool(true)),
        "registry: true or null"
    );
    RequestInfo {
        method: text(&request["method"]),
        context: match request["context"].as_str() {
            Some("batch") => RequestContext::Batch,
            Some("default") => RequestContext::Default,
            _ => panic!("unknown context: {}", request["context"]),
        },
        auth: (!auth.is_null()).then(|| AuthInfo {
            id: text(&auth["id"]),
            collection_id: text(&auth["collectionId"]),
            collection_name: text(&auth["collectionName"]),
            values: object(&auth["values"]),
        }),
        query: texts(&request["query"]),
        headers: texts(&request["headers"]),
        body: object(&request["body"]),
        now: crate::datetime::parse(&text(&request["now"])).expect("a date"),
        // (`"registry": null` is a rule checked without the other collections)
        registry: (!request["registry"].is_null()).then(|| registry.clone()),
    }
}

/// What the blocks before have set.
#[derive(Default)]
struct Set(HashMap<&'static str, String>);

const SETTABLE: [&str; 3] = ["on", "as", "read"];
const ASKERS: [&str; 5] = ["client", "guest", "rule", "guest-rule", "superuser"];
const READINGS: [&str; 5] = ["filter", "job", "check", "saving", "protection"];

fn params(lines: &mut Vec<String>, params: &Params) {
    for (i, value) in params.0.iter().enumerate() {
        lines.push(match value {
            Some(value) => format!("${} = {value:?}", i + 1),
            None => format!("${} = NULL", i + 1),
        });
    }
    if params.time_dependent() {
        lines.push("(depends on the time)".into());
    }
}

fn render(registry: &Arc<Registry>, set: &mut Set, case: &Case) -> Option<Vec<String>> {
    for (name, _) in case.inputs() {
        assert!(
            SETTABLE.contains(&name) || ["filter", "sort", "request"].contains(&name),
            "unknown input {name:?}"
        );
    }
    // (checked where they are written: a setting no case reads would pass)
    if let Some(on) = case.get("on") {
        assert!(registry.get(on).is_some(), "unknown collection {on:?}");
    }
    if let Some(asker) = case.get("as") {
        assert!(ASKERS.contains(&asker), "unknown as: {asker}");
    }
    if let Some(read) = case.get("read") {
        assert!(READINGS.contains(&read), "unknown read: {read}");
    }
    if case.get("filter").is_none() && case.get("sort").is_none() {
        assert!(case.get("request").is_none(), "request: without a case");
        for name in SETTABLE {
            if let Some(value) = case.get(name) {
                set.0.insert(name, value.into());
            }
        }
        return None;
    }
    assert!(
        case.get("filter").is_some() || case.get("read").is_none(),
        "read: without a filter"
    );
    let get = |name: &'static str, default: &'static str| {
        case.get(name)
            .or_else(|| set.0.get(name).map(String::as_str))
            .unwrap_or(default)
            .to_string()
    };
    let (on, asker, read) = (get("on", "posts"), get("as", "rule"), get("read", "filter"));
    let collection = registry
        .get(&on)
        .unwrap_or_else(|| panic!("unknown collection {on:?}"));
    let request = request(registry, &asker, case.get("request"));
    let scope = Scope {
        collection,
        alias: "t",
        request: &request,
        allow_hidden: !matches!(asker.as_str(), "client" | "guest"),
    };

    let expr: Option<Expr> = match case.get("filter").map(parse).transpose() {
        Ok(expr) => expr,
        Err(e) => return Some(vec![format!("parse error: {}", e.0)]),
    };
    let mut lines = Vec::new();
    let failed = |e: CompileError| format!("error: {e}");
    let mut bound = Params::default();
    if let Some(expr) = &expr {
        let compiled = match read.as_str() {
            "filter" => compile(expr, &scope, &mut bound),
            "job" => compile_job(expr, &scope, &mut bound),
            "check" => compile_check(expr, &scope, &mut bound),
            "saving" => compile_saving(expr, &scope, &mut bound),
            "protection" => {
                // (as releases up to 2.8.1 saw the request)
                let before = RequestInfo {
                    query: HashMap::new(),
                    headers: HashMap::new(),
                    body: Map::new(),
                    ..request.clone()
                };
                let before = Scope {
                    request: &before,
                    ..scope
                };
                compile_protection(expr, &scope, &before, &mut bound)
            }
            other => panic!("unknown read: {other}"),
        };
        match compiled {
            Ok(sql) => lines.push(sql),
            Err(e) => return Some(vec![failed(e)]),
        }
    }
    if let Some(sort) = case.get("sort") {
        match sort_keys(sort, &scope, &bound, expr.as_ref()) {
            Ok((keys, all)) => {
                for key in keys {
                    let mut line = format!("order by {}", key.order_by());
                    // (what a cursor has to know)
                    if key.nullable {
                        let nulls = if key.nulls_first { "first" } else { "last" };
                        line.push_str(&format!("  [nullable, NULLs {nulls}]"));
                    }
                    lines.push(line);
                }
                bound = all;
            }
            Err(e) => return Some(vec![failed(e)]),
        }
    }
    params(&mut lines, &bound);
    Some(lines)
}

#[test]
fn filters_and_sorts_give_the_stored_sql() {
    let dir = fixed_text::fixtures("filter_sql");
    let collections = std::fs::read_to_string(dir.join("collections.json")).unwrap();
    let collections: Vec<Value> = serde_json::from_str(&collections).unwrap();
    let collections: Vec<Collection> = collections.into_iter().map(completed_for_tests).collect();
    let registry = Arc::new(Registry::new(collections));
    fixed_text::check(&dir, Set::default, |set, case| render(&registry, set, case));
}

/// Renders a case, or a block of settings, given as its inputs.
#[cfg(test)]
fn rendered(inputs: &[(&str, &str)]) {
    let posts = completed_for_tests(json!({ "id": "pbc_posts", "name": "posts" }));
    let registry = Arc::new(Registry::new(vec![posts]));
    render(&registry, &mut Set::default(), &Case::new(inputs));
}

#[test]
fn inputs_that_would_be_ignored_are_refused() {
    let cases: &[&[(&str, &str)]] = &[
        &[("request", "{}")],
        &[("on", "posts"), ("request", "{}")],
        &[("on", "nope")],
        &[("as", "nobody")],
        &[("read", "nothing")],
        &[("sort", "id"), ("read", "check")],
        &[("sort", "id"), ("read", "nothing")],
        &[("filter", "id = 1"), ("request", r#"{"querry": {}}"#)],
        &[("filter", "id = 1"), ("request", r#"{"context": "bacth"}"#)],
        &[("filter", "id = 1"), ("request", r#"{"registry": false}"#)],
        &[
            ("filter", "id = 1"),
            (
                "request",
                r#"{"auth": {"id": "a", "collectionId": "b", "collectionName": "c", "values": {}, "name": "d"}}"#,
            ),
        ],
    ];
    for inputs in cases {
        let refused = std::panic::catch_unwind(|| rendered(inputs)).is_err();
        assert!(refused, "{inputs:?}");
    }
    rendered(&[("filter", "id = 1"), ("request", r#"{"context": "batch"}"#)]);
}
