//! What the request guard lets through, for every role and every API key role: each route of
//! `server.rs` with every method, under the names a collection can be addressed by (its name, its
//! id, percent-encoded), with a trailing slash and under a project's path prefix (the path a
//! project's own guard sees for a request on its host name), and the odd paths around them.
//! The decisions are recorded in `tests/fixtures/guard_policy.txt`: a change to who may do what
//! shows there, line by line. Run with `UPDATE_GUARD_POLICY=1` to write the file after a change
//! made on purpose. See `setup_flow.rs` for how to point the tests at a database.
//!
//! The guard runs here in front of a handler that only answers that it was reached, so nothing a
//! request asks for is done, and the decision recorded is the guard's alone (a handler's own
//! checks are tested where the handler is).

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::*;
use slonbase::app::App;

const FIXTURE: &str = "tests/fixtures/guard_policy.txt";

const METHODS: [&str; 7] = ["GET", "HEAD", "OPTIONS", "POST", "PUT", "PATCH", "DELETE"];

/// Paths no route has, next to those that have one: a decision made on a path prefix or suffix
/// shows here when it reaches past the routes it was written for.
const ODD_PATHS: &[&str] = &[
    "/api/collectionsx",
    "/api/collectionsx/records",
    "/api/collections/_superusersx",
    "/api/collections/_superusersx/records",
    "/api/collections/_superusers//truncate",
    "/api/collections/_superusers//import",
    "/api/collections/_superusers/refresh",
    "/api/collections/_superusers/anything",
    "/api/collections/_superusers/x/revoke-tokens",
    "/api/collections/_superusers/records/revoke-tokens",
    "/api/collections/_superusers//records/x/revoke-tokens",
    "/api/collections/_superusers/records/{me}/external-auths/revoke-tokens",
    "/api/collections/_superusers/records/{me}/revoke-tokens/x",
    "/api/collections/_superusers/records/{me}/external-auths/google/x",
    "/api/collections/_superusers/records/{me}/external-auths/",
    "/api/collections/_superusers/records/{me}/x",
    "/api/collections/_externalAuthsx/records",
    "/api/collections/posts/impersonate/",
    "/api/collections/posts/x/impersonate/y",
    "/api/collections/a%2Fb/records",
    "/api/collections/%FF/records",
    "/api/collections/%ZZ/records",
    "/api/files/%74oken",
    "/api/files/token/x",
    "/api/files/%5Fsuperusers/x/f.txt",
    "/api/backups/x/y",
    "/api/backups/upload/restore",
    "/api/backups/x/restore/y",
    "/api/team/membersx",
    "/api/team/keysx",
    "/api/team/me/x",
    "/api/projectsx",
    "/api/sql/x",
    "/api/SQL",
    "/api//sql",
    "/api/crons/x/y",
    "/api/automations/x/y",
    "/api/templates/a/b/send",
    "/api/templates/x/sendx",
    "/api/extensions/x",
    "/api/settings/mail/preview/x",
    "/api/templates/preview/x",
    "/api/realtimex",
    "/api/batchx",
    "/api/custom/route",
    "/custom",
];

/// The `(path)` of every route registered in `server.rs`.
fn routes() -> Vec<String> {
    let source = include_str!("../src/server.rs");
    let path = regex::Regex::new(r#"\.route\(\s*"([^"]+)""#).unwrap();
    let mut out: Vec<String> = path
        .captures_iter(source)
        .map(|c| c[1].to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The paths a route template stands for: each name a collection goes by, a superuser's own
/// record (`{me}`, the signed-in superuser's id) next to another one's.
fn samples(template: &str) -> Vec<String> {
    let collections: &[&str] = if template.contains("{collection}") {
        &[
            "posts",
            "_superusers",
            "{superusers}",
            "%5Fsuperusers",
            "_externalAuths",
        ]
    } else {
        &["posts"]
    };
    let mut out = Vec::new();
    for collection in collections {
        let ids: &[&str] = if template.contains("{id}") && collection.contains("superusers") {
            &["x", "{me}"]
        } else {
            &["x"]
        };
        for id in ids {
            out.push(
                template
                    .replace("{collection}", collection)
                    .replace("{id}", id)
                    .replace("{name}", "x")
                    .replace("{key}", "b.zip")
                    .replace("{provider}", "google")
                    .replace("{record}", "x")
                    .replace("{filename}", "f.txt")
                    .replace("{project}", "demo")
                    .replace("{*rest}", "api/sql")
                    .replace("{*path}", "index.js"),
            );
        }
    }
    out
}

/// Every path checked: each sample as it is, with a trailing slash, and under a project prefix.
fn paths() -> Vec<String> {
    let mut base: Vec<String> = routes().iter().flat_map(|r| samples(r)).collect();
    base.extend(ODD_PATHS.iter().map(|p| p.to_string()));
    let mut out = Vec::new();
    for path in base {
        if !path.ends_with('/') {
            out.push(format!("{path}/"));
        }
        if !path.starts_with("/p/") {
            out.push(format!("/p/demo{path}"));
        }
        out.push(path);
    }
    out.sort();
    out.dedup();
    out
}

/// Who asks: a superuser of each role, signed in, and an API key of each role (the owner's).
struct Principal {
    label: &'static str,
    token: String,
    /// The superuser the credential acts for.
    id: String,
}

async fn send(app: &Arc<App>, token: &str, method: &str, uri: &str, body: Option<Value>) -> Value {
    let auth = format!("Bearer {token}");
    let (status, res) = request(app, method, uri, &[("authorization", auth.as_str())], body).await;
    assert!(status.is_success(), "{method} {uri} -> {status}: {res}");
    res
}

async fn member(app: &Arc<App>, owner: &str, email: &str, role: &str) -> (String, String) {
    let password = "member-password-1";
    let created = send(
        app,
        owner,
        "POST",
        "/api/collections/_superusers/records",
        Some(json!({ "email": email, "password": password, "passwordConfirm": password })),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_string();
    send(
        app,
        owner,
        "PATCH",
        &format!("/api/team/members/{id}"),
        Some(json!({ "role": role })),
    )
    .await;
    let (status, login) = request(
        app,
        "POST",
        "/api/collections/_superusers/auth-with-password",
        &[],
        Some(json!({ "identity": email, "password": password })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{login}");
    (id, login["token"].as_str().unwrap().to_string())
}

/// What the guard did with a request: `ok` when it reached the handler, else the refusal.
fn outcome(status: StatusCode, body: &[u8]) -> String {
    // (the handler is the only one to answer 200)
    if status == StatusCode::OK {
        return "ok".into();
    }
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_string))
        .unwrap_or_default();
    let known = match (status, message.as_str()) {
        (StatusCode::FORBIDDEN, m) if m.starts_with("Your role (") => "role",
        (StatusCode::FORBIDDEN, "An API key can't create or delete API keys.") => "keys",
        (StatusCode::FORBIDDEN, m) if m.starts_with("An API key can't do that:") => "key",
        (StatusCode::FORBIDDEN, "API keys can't make file tokens.") => "token",
        (StatusCode::BAD_REQUEST, "Invalid collection in the request path.") => "path",
        _ => "",
    };
    if known.is_empty() {
        format!("{}:{message}", status.as_u16())
    } else {
        known.into()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_each_role_and_key_may_request() {
    let Some(tdb) = TestDb::create().await else {
        return;
    };
    let (app, owner, _dir) = ready_app(&tdb).await;
    send(
        &app,
        &owner,
        "POST",
        "/api/collections",
        Some(json!({ "name": "posts", "fields": [{ "name": "title", "type": "text" }] })),
    )
    .await;
    let me = send(&app, &owner, "GET", "/api/team/me", None).await;
    let owner_id = me["id"].as_str().unwrap().to_string();
    let superusers = send(&app, &owner, "GET", "/api/collections/_superusers", None).await;
    let superusers_id = superusers["id"].as_str().unwrap().to_string();

    let mut principals = Vec::new();
    for (label, role) in [
        ("viewer", "viewer"),
        ("developer", "developer"),
        ("admin", "admin"),
    ] {
        let (id, token) = member(&app, &owner, &format!("{role}-member@example.com"), role).await;
        principals.push(Principal { label, token, id });
    }
    principals.push(Principal {
        label: "owner",
        token: owner.clone(),
        id: owner_id.clone(),
    });
    for (label, role) in [
        ("key:viewer", "viewer"),
        ("key:developer", "developer"),
        ("key:admin", "admin"),
        ("key:owner", "owner"),
    ] {
        let key = send(
            &app,
            &owner,
            "POST",
            "/api/team/keys",
            Some(json!({ "name": label, "role": role })),
        )
        .await;
        principals.push(Principal {
            label,
            token: key["key"].as_str().unwrap().to_string(),
            id: owner_id.clone(),
        });
    }

    // the guard, with the request policy outside it as in `server.rs`, in front of a handler
    // that does nothing (as a plain service: a router would drop the body of an answer to `HEAD`,
    // and with it what the refusal was)
    let router = tower::ServiceBuilder::new()
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            slonbase::http_policy::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            slonbase::guard::middleware,
        ))
        .service_fn(|_: Request<Body>| async {
            Ok::<_, std::convert::Infallible>("reached".into_response())
        });
    // the routes the guard knows by name (a list asked for in a body is a read only there):
    // these go through a router, which says which route a request matched
    let reached = || axum::routing::any(|| async { "reached" });
    let routed = axum::Router::new()
        .route("/api/collections/{collection}/query", reached())
        .route("/api/collections/{collection}/aggregate", reached())
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            slonbase::guard::middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            slonbase::http_policy::middleware,
        ));

    // one line for each path and the methods that get the same decisions there
    let lines: Vec<String> = futures_util::stream::iter(paths())
        .map(|path| {
            let router = router.clone();
            let routed = routed.clone();
            let principals = &principals;
            let superusers_id = &superusers_id;
            async move {
                let mut groups: Vec<(Vec<&str>, Vec<String>)> = Vec::new();
                for method in METHODS {
                    let mut outcomes = Vec::new();
                    for p in principals {
                        let uri = path
                            .replace("{me}", &p.id)
                            .replace("{superusers}", superusers_id);
                        let req = Request::builder()
                            .method(method)
                            .uri(&uri)
                            .header("authorization", format!("Bearer {}", p.token))
                            .body(Body::empty())
                            .unwrap();
                        let listed = uri.starts_with("/api/")
                            && (uri.ends_with("/query") || uri.ends_with("/aggregate"));
                        let res = match listed {
                            true => routed.clone().oneshot(req).await.unwrap(),
                            false => router.clone().oneshot(req).await.unwrap(),
                        };
                        let status = res.status();
                        let body = res.into_body().collect().await.unwrap().to_bytes();
                        outcomes.push(outcome(status, &body));
                    }
                    match groups.iter_mut().find(|(_, same)| *same == outcomes) {
                        Some((methods, _)) => methods.push(method),
                        None => groups.push((vec![method], outcomes)),
                    }
                }
                groups
                    .into_iter()
                    .map(|(methods, outcomes)| {
                        format!("{} {path}  {}", methods.join(","), outcomes.join(" "))
                    })
                    .collect::<Vec<_>>()
            }
        })
        .buffered(16)
        .flat_map(futures_util::stream::iter)
        .collect()
        .await;

    let labels: Vec<&str> = principals.iter().map(|p| p.label).collect();
    let mut got = format!(
        "# What the request guard decides, for each role and API key role (tests/guard_policy.rs).\n\
         # Each line: the methods that get the same decisions, the path, and the decision for each\n\
         # principal, in the order below (key:role: an API key of that role).\n\
         # ok: on to the handler; role: refused for the role; key: refused to any API key;\n\
         # keys: an API key can't manage keys; token: an API key can't make file tokens;\n\
         # path: the collection in the path can't be read; {{status}}:{{message}}: anything else.\n\
         # {{me}}: the requester's own id; {{superusers}}: the superusers collection's id.\n\
         # principals: {}\n",
        labels.join(" ")
    );
    for line in &lines {
        got.push_str(line);
        got.push('\n');
    }
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE);
    if std::env::var("UPDATE_GUARD_POLICY").is_ok() {
        std::fs::write(&file, &got).unwrap();
    }
    let want = std::fs::read_to_string(&file).unwrap_or_default();
    let changed: Vec<String> = {
        let wanted: std::collections::HashSet<&str> = want.lines().collect();
        let have: std::collections::HashSet<&str> = got.lines().collect();
        let mut changed: Vec<String> = got
            .lines()
            .filter(|l| !wanted.contains(l))
            .map(|l| format!("+ {l}"))
            .chain(
                want.lines()
                    .filter(|l| !have.contains(l))
                    .map(|l| format!("- {l}")),
            )
            .collect();
        changed.sort_by(|a, b| a[2..].cmp(&b[2..]));
        changed
    };
    assert!(
        changed.is_empty(),
        "the guard's decisions changed ({} lines); if on purpose, run with UPDATE_GUARD_POLICY=1:\n{}",
        changed.len(),
        changed.join("\n")
    );
    drop(router);
    drop(app);
    tdb.drop_db().await;
}
