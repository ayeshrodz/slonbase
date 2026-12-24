//! What the API accepts beyond rate limits (Settings → Security & limits, `security`):
//! browsers on which origins may call it (CORS), how large a request may be, HTTPS only
//! (HSTS), and maintenance, when only superusers get through. Only `/api/` is concerned: the
//! dashboard is served from the API's own address.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::app::App;
use crate::auth::RequestAuth;
use crate::collections::model::RuleAction;
use crate::core::Core;
use crate::error::ApiError;
use crate::settings::Security;

/// `scheme://host[:port]`, nothing more.
pub fn valid_origin(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    matches!(scheme, "http" | "https")
        && !rest.is_empty()
        && origin.len() <= 255
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

/// The `Access-Control-Allow-Origin` an origin gets, if it's allowed.
fn allow_origin(security: &Security, origin: &HeaderValue) -> Option<HeaderValue> {
    if security.allowed_origins.iter().any(|o| o == "*") {
        return Some(HeaderValue::from_static("*"));
    }
    let origin_str = origin.to_str().ok()?;
    security
        .allowed_origins
        .iter()
        .any(|o| o.eq_ignore_ascii_case(origin_str))
        .then(|| origin.clone())
}

/// Paths open during maintenance: health checks, and what superusers need to sign in to the
/// dashboard: its branding (logo, icon, background), the superusers collection, and the OAuth2
/// redirect. `path` is canonical (see [`crate::roles::canonical_path`]): the collection by id
/// or by a percent-encoded name reads as its name.
fn open_in_maintenance(method: &axum::http::Method, path: &str) -> bool {
    let under = |prefix: &str| {
        path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    path == "/api/health"
        || under("/api/collections/_superusers")
        || path == "/api/oauth2-redirect"
        || (matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD)
            && path.starts_with("/api/branding/assets/"))
}

/// `Strict-Transport-Security` for a year, for every subdomain too.
const HSTS: &str = "max-age=31536000; includeSubDomains";

/// Whether answers carry [`HSTS`]: the setting is on and the application URL is `https://`.
/// A project served under a path of the main host (`/p/{name}/`) never sends it: the header
/// is about the whole host, which the main installation's own answers speak for.
fn hsts_on(settings: &crate::settings::Settings, request: &Request) -> bool {
    let under_a_path = request
        .extensions()
        .get::<crate::projects::Routed>()
        .is_some_and(|routed| !routed.base.is_empty());
    !under_a_path && settings.security.hsts && settings.meta.app_url.starts_with("https://")
}

pub async fn middleware(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    // every body, whoever reads it: see [`crate::request_body`]
    let server = &app.config().effective.server;
    let (parts, body) = request.into_parts();
    let body = crate::request_body::limited(
        body,
        std::time::Duration::from_secs(server.request_body_timeout_seconds),
        server.request_body_min_bytes_per_second,
    );
    let request = Request::from_parts(parts, body);
    if !request.uri().path().starts_with("/api/") {
        // the dashboard and its assets get the header as well (the rest is for the API)
        let hsts = app
            .core()
            .is_ok_and(|core| hsts_on(&core.settings(), &request));
        let mut response = next.run(request).await;
        if hsts {
            response.headers_mut().insert(
                header::STRICT_TRANSPORT_SECURITY,
                HeaderValue::from_static(HSTS),
            );
        }
        return response;
    }
    let Ok(core) = app.core() else {
        return next.run(request).await;
    };
    let settings = core.settings();
    let security = &settings.security;
    let path = request.uri().path().to_string();
    let allowed = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|o| allow_origin(security, o));

    // a browser asking whether it may
    if request.method() == Method::OPTIONS
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        let mut response = StatusCode::NO_CONTENT.into_response();
        let h = response.headers_mut();
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
        if let Some(origin) = allowed {
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            h.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, HEAD, POST, PUT, PATCH, DELETE"),
            );
            let asked = request
                .headers()
                .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
                .cloned()
                .unwrap_or(HeaderValue::from_static("authorization, content-type"));
            h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, asked);
            h.insert(
                header::ACCESS_CONTROL_MAX_AGE,
                HeaderValue::from_static("86400"),
            );
        }
        return response;
    }

    // too large (backup uploads and bulk imports have no limit: they're as large as the data,
    // and read as they arrive; a batch has its own, `batch.max_body_size`, applied by
    // `heavy_turn`)
    let limit = u64::from(security.max_upload_mb) * 1024 * 1024;
    let request = if path == "/api/backups/upload" || is_import(request.method(), &path) {
        request
    } else if heavy(&request) == Some(Heavy::Batch) {
        // (its share of the memory for uploads is set by `heavy_turn` too, from the same limit)
        request
    } else {
        use axum::body::HttpBody;
        let length = request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .or_else(|| request.body().size_hint().exact());
        if length.is_some_and(|l| l > limit) {
            let mut response = ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("The request is larger than {} MB.", security.max_upload_mb),
            )
            .into_response();
            if let Some(origin) = allowed {
                response
                    .headers_mut()
                    .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            }
            return response;
        }
        // a body without a length is cut off at the limit
        let (mut parts, body) = request.into_parts();
        // (the uploads of a form are held in memory up to this size: see `UploadBudget`)
        parts
            .extensions
            .insert(crate::records::files::UploadLimitMb(security.max_upload_mb));
        Request::from_parts(
            parts,
            Body::new(http_body_util::Limited::new(body, limit as usize)),
        )
    };

    // the path as the handlers read it, worked out once for this check and the guard's
    let canonical = crate::roles::canonical_path(&path, &core.registry());
    let mut request = request;
    // maintenance: superusers only (signed in, or with an API key), on the path as the handlers
    // read it
    let open = open_in_maintenance(request.method(), canonical.as_deref().unwrap_or(&path));
    request
        .extensions_mut()
        .insert(crate::guard::CanonicalPath {
            sent: path,
            path: canonical,
        });
    if security.maintenance && !open {
        let token = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(crate::auth::token_from_header)
            .map(str::to_string);
        let superuser = match token {
            Some(token) => {
                let ip = crate::ip::user_ip(
                    request.headers(),
                    crate::ip::remote_ip(request.extensions()),
                    &settings.trusted_proxy,
                );
                let auth = match crate::guard::resolve_credentials(&core, &token, ip).await {
                    Ok(auth) => auth,
                    Err(err) => {
                        let mut response = err.into_response();
                        if let Some(origin) = allowed {
                            let h = response.headers_mut();
                            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
                        }
                        return response;
                    }
                };
                let superuser = auth.is_superuser();
                // the guard takes it from here rather than resolving the credentials again
                request
                    .extensions_mut()
                    .insert(crate::guard::EarlyAuth(auth));
                superuser
            }
            None => false,
        };
        if !superuser {
            let message = match security.maintenance_message.trim() {
                "" => "Down for maintenance. Try again shortly.",
                m => m,
            };
            let mut response = ApiError::unavailable(message).into_response();
            let h = response.headers_mut();
            h.insert(header::RETRY_AFTER, HeaderValue::from_static("120"));
            h.insert(
                header::ACCESS_CONTROL_EXPOSE_HEADERS,
                HeaderValue::from_static("Retry-After"),
            );
            if let Some(origin) = allowed {
                h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            }
            return response;
        }
    }

    let hsts = hsts_on(&settings, &request);
    let mut response = next.run(request).await;
    let h = response.headers_mut();
    if let Some(origin) = allowed {
        if origin != "*" {
            h.append(header::VARY, HeaderValue::from_static("Origin"));
        }
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        // what a script of another origin may read of a file's answer (the others are readable as
        // they are): why a thumbnail wasn't made, what a range request answers with, and when a
        // refused request may be tried again
        h.entry(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .or_insert(HeaderValue::from_static(
                "X-Thumb-Error, Content-Range, Accept-Ranges, Content-Disposition, Retry-After",
            ));
    }
    if hsts {
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static(HSTS),
        );
    }
    response
}

/// A write that takes a turn in [`heavy_turn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heavy {
    /// A bulk import, which holds a connection for as long as it loads.
    Import,
    /// `POST /api/batch`
    Batch,
    /// a create or an update with uploads (`multipart/form-data`)
    Form,
    /// an upsert (`PUT` on a collection's records): a transaction that may wait for another
    /// upsert of its key while it holds its connection
    Upsert,
}

/// `POST /api/collections/{collection}/import`.
fn is_import(method: &Method, path: &str) -> bool {
    method == Method::POST
        && path
            .strip_prefix("/api/collections/")
            .and_then(|rest| rest.strip_suffix("/import"))
            .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

fn heavy(request: &Request) -> Option<Heavy> {
    let method = request.method();
    if method == Method::POST && request.uri().path() == "/api/batch" {
        return Some(Heavy::Batch);
    }
    if is_import(method, request.uri().path()) {
        return Some(Heavy::Import);
    }
    if method == Method::PUT
        && matches!(
            request
                .uri()
                .path()
                .trim_matches('/')
                .split('/')
                .collect::<Vec<_>>()[..],
            ["api", "collections", _, "records"]
        )
    {
        return Some(Heavy::Upsert);
    }
    let form = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("multipart/form-data"));
    (form && matches!(*method, Method::POST | Method::PATCH)).then_some(Heavy::Form)
}

/// What a heavy write's handler does around reading its body: refuse first what needs no
/// body to be refused, and take its turn once the body has arrived, so that a client still
/// sending holds no turn. An extension of the request, used by
/// [`RecordBody`](crate::records::files::RecordBody).
#[derive(Clone)]
pub(crate) struct WriteGate(Arc<Gate>);

struct Gate {
    turns: Arc<Semaphore>,
    refusal: Option<ApiError>,
    turn: std::sync::Mutex<Option<OwnedSemaphorePermit>>,
}

impl WriteGate {
    /// Before the body is read, and before any memory is set aside for it.
    pub(crate) fn admit(&self) -> Result<(), ApiError> {
        match &self.0.refusal {
            Some(refusal) => Err(refusal.clone()),
            None => Ok(()),
        }
    }

    /// Once the body is read: waits for a turn, held until the request is answered (by the
    /// task that takes the request on, if its client leaves: see [`crate::detach`]). Fails,
    /// for nothing to be written, when the client leaves before the turn comes.
    pub(crate) async fn take_turn(&self) -> Result<(), ApiError> {
        let turn = crate::detach::while_client_waits(self.0.turns.clone().acquire_owned())
            .await
            .ok_or_else(|| ApiError::bad_request("The client left before the write began."))?;
        *self.0.turn.lock().expect("write turn") = turn.ok();
        Ok(())
    }

    fn release(&self) {
        self.0.turn.lock().expect("write turn").take();
    }
}

/// What is wrong with a write whatever its body says: a collection that doesn't exist or
/// can't be written, or a rule that allows superusers only.
async fn refused_without_body(app: &Arc<App>, request: Request) -> (Request, Option<ApiError>) {
    let (mut parts, body) = request.into_parts();
    let refusal = match (
        app.core(),
        RequestAuth::from_request_parts(&mut parts, app).await,
    ) {
        (Ok(core), Ok(auth)) => {
            let path = parts
                .extensions
                .get::<crate::guard::CanonicalPath>()
                .and_then(|p| p.path.as_deref())
                .unwrap_or_else(|| parts.uri.path());
            check_write(&core, &parts.method, path, &auth).err()
        }
        _ => None,
    };
    (Request::from_parts(parts, body), refusal)
}

fn check_write(
    core: &Core,
    method: &Method,
    path: &str,
    auth: &RequestAuth,
) -> Result<(), ApiError> {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let (collection, actions): (&str, &[RuleAction]) = match segments[..] {
        ["api", "collections", c, "records"] if method == Method::POST => {
            (c, &[RuleAction::Create])
        }
        // an upsert creates or updates: refused only when it may do neither
        ["api", "collections", c, "records"] if method == Method::PUT => {
            (c, &[RuleAction::Create, RuleAction::Update])
        }
        ["api", "collections", c, "records", _] if method == Method::PATCH => {
            (c, &[RuleAction::Update])
        }
        ["api", "collections", c, "import"] => {
            auth.require_superuser()?;
            (c, &[RuleAction::Create])
        }
        _ => return Ok(()),
    };
    let collection = percent_encoding::percent_decode_str(collection).decode_utf8_lossy();
    let registry = core.registry();
    let c = crate::records::api::find_collection(&registry, &collection)?;
    let mut refusal = Ok(());
    for action in actions {
        refusal = crate::records::api::ensure_allowed(&c, *action, auth);
        if refusal.is_ok() {
            break;
        }
    }
    refusal
}

/// Heavy writes (a batch, a multipart form, an upsert) take turns, leaving one connection free for
/// everything else (a signed-in superuser's bulk import included: it's the pool, not the
/// caller, that has to stay usable). Inside the guard: a request refused for its credentials, its
/// address or its rate takes no turn, and a batch that's off is refused before its body is read.
/// An import holds its connection while it reads, so it takes its turn first; the others take
/// theirs once their body has arrived (see [`WriteGate`]).
pub async fn heavy_turn(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let Ok(core) = app.core() else {
        return next.run(request).await;
    };
    let Some(kind) = heavy(&request) else {
        return next.run(request).await;
    };
    let mut request = request;
    if kind == Heavy::Batch {
        let settings = core.settings().batch.clone();
        if !settings.enabled || settings.max_requests == 0 {
            return ApiError::forbidden("Batch requests are not allowed.").into_response();
        }
        // a batch is read up to its own limit, whatever its length header says (or doesn't)
        let limit = crate::records::batch::body_limit(&settings);
        // (a declared length over the limit is refused as it always was; a body that only
        // turns out too large while it is read is cut off by the limit below)
        let declared = request
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        if declared > limit {
            return ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "Request entity too large.")
                .into_response();
        }
        let (mut parts, body) = request.into_parts();
        // its uploads take their share of the memory for uploads by that same limit: the
        // settings may change while the guard resolves the credentials
        parts
            .extensions
            .insert(crate::records::files::UploadLimitMb(
                u32::try_from(limit.div_ceil(1 << 20)).unwrap_or(u32::MAX),
            ));
        request = Request::from_parts(
            parts,
            Body::new(http_body_util::Limited::new(body, limit as usize)),
        );
    }
    // (counted while it waits too, so that a stop doesn't end the process just as it starts)
    let _queued = core.detached.enter();
    let (mut request, refusal) = refused_without_body(&app, request).await;
    if kind == Heavy::Import {
        // (a refused one is answered by the handler, which reads nothing)
        let _turn = match refusal {
            Some(_) => None,
            None => core.heavy_writes.acquire().await.ok(),
        };
        return next.run(request).await;
    }
    let gate = WriteGate(Arc::new(Gate {
        turns: core.heavy_writes.clone(),
        refusal,
        turn: Default::default(),
    }));
    request.extensions_mut().insert(gate.clone());
    let response = next.run(request).await;
    gate.release();
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bulk_import_takes_a_heavy_turn() {
        let request = |method: Method, path: &str| {
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap()
        };
        let import = "/api/collections/posts/import";
        assert_eq!(heavy(&request(Method::POST, import)), Some(Heavy::Import));
        // the collections' own import, and anything that only ends like it
        for path in [
            "/api/collections/import",
            "/api/collections//import",
            "/api/collections/posts/records/import",
        ] {
            assert_eq!(heavy(&request(Method::POST, path)), None, "{path}");
        }
        assert_eq!(heavy(&request(Method::PUT, import)), None);
    }

    #[test]
    fn multipart_writes_batches_and_upserts_take_a_heavy_turn() {
        let request = |method: Method, path: &str, content_type: &str| {
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::empty())
                .unwrap()
        };
        let form = "multipart/form-data; boundary=x";
        let record = "/api/collections/posts/records/abc";
        assert_eq!(
            heavy(&request(
                Method::POST,
                "/api/collections/posts/records",
                form
            )),
            Some(Heavy::Form)
        );
        assert_eq!(
            heavy(&request(Method::PATCH, record, form)),
            Some(Heavy::Form),
            "an update's uploads too"
        );
        assert_eq!(
            heavy(&request(Method::POST, "/api/batch", "application/json")),
            Some(Heavy::Batch)
        );
        assert_eq!(
            heavy(&request(Method::PATCH, record, "application/json")),
            None
        );
        assert_eq!(
            heavy(&request(Method::GET, "/api/batch", "application/json")),
            None
        );
        assert_eq!(
            heavy(&request(
                Method::PUT,
                "/api/collections/posts/records?onConflict=sku",
                "application/json"
            )),
            Some(Heavy::Upsert),
            "an upsert, whatever its body"
        );
        assert_eq!(
            heavy(&request(Method::PUT, record, "application/json")),
            None
        );
    }

    #[test]
    fn origins() {
        for ok in [
            "https://app.example.com",
            "http://localhost:5173",
            "https://[::1]:8443",
        ] {
            assert!(valid_origin(ok), "{ok}");
        }
        for bad in [
            "app.example.com",
            "https://a.example.com/",
            "ftp://x",
            "https://",
            "https://a b",
        ] {
            assert!(!valid_origin(bad), "{bad}");
        }
        let security = Security {
            allowed_origins: vec!["https://app.example.com".into()],
            ..Security::default()
        };
        let o = |s: &str| HeaderValue::from_str(s).unwrap();
        assert_eq!(
            allow_origin(&security, &o("https://app.example.com")),
            Some(o("https://app.example.com"))
        );
        assert_eq!(
            allow_origin(&security, &o("https://evil.example.com")),
            None
        );
        assert_eq!(
            allow_origin(&Security::default(), &o("https://any.example.com")),
            Some(o("*"))
        );
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::open_in_maintenance;
    use axum::http::Method;

    // (paths as `roles::canonical_path` gives them: the superusers collection by id or by a
    // percent-encoded name reads as `_superusers`, see tests/request_policy.rs)
    #[test]
    fn what_stays_open_during_maintenance() {
        for (method, path) in [
            (Method::GET, "/api/health"),
            (
                Method::POST,
                "/api/collections/_superusers/auth-with-password",
            ),
            (Method::GET, "/api/collections/_superusers/auth-methods"),
            (Method::GET, "/api/collections/_superusers"),
            (Method::GET, "/api/oauth2-redirect"),
            (Method::POST, "/api/oauth2-redirect"),
            (Method::GET, "/api/branding/assets/logo"),
            (Method::HEAD, "/api/branding/assets/favicon"),
        ] {
            assert!(open_in_maintenance(&method, path), "{method} {path}");
        }
        for (method, path) in [
            (Method::GET, "/api/collections/posts/records"),
            (Method::GET, "/api/collections/_superusersx/records"),
            (Method::POST, "/api/branding/assets/logo"),
            (Method::GET, "/api/branding/assets"),
            (Method::GET, "/api/oauth2-redirectx"),
        ] {
            assert!(!open_in_maintenance(&method, path), "{method} {path}");
        }
    }
}
