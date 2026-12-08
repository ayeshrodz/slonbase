//! What the API accepts beyond rate limits (Settings → Security & limits, `security`):
//! browsers on which origins may call it (CORS), how large a request may be, HTTPS only
//! (HSTS), and maintenance, when only superusers get through. Only `/api/` is concerned: the
//! dashboard is served from the API's own address.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::app::App;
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

fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(json!({ "status": status.as_u16(), "message": message, "data": {} })),
    )
        .into_response()
}

/// Paths open during maintenance: health checks, and what superusers need to sign in to the
/// dashboard: its branding (logo, icon, background), the superusers collection by name or id,
/// and the OAuth2 redirect.
fn open_in_maintenance(method: &axum::http::Method, path: &str) -> bool {
    let under = |prefix: &str| {
        path == prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    path == "/api/health"
        || under("/api/collections/_superusers")
        || under(&format!(
            "/api/collections/{}",
            crate::collections::model::SUPERUSERS_COLLECTION_ID
        ))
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

    // too large (backup uploads have no limit: they're as large as the installation)
    let limit = u64::from(security.max_upload_mb) * 1024 * 1024;
    let request = if path == "/api/backups/upload" {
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
            let mut response = error(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!("The request is larger than {} MB.", security.max_upload_mb),
            );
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

    // maintenance: superusers only
    if security.maintenance && !open_in_maintenance(request.method(), &path) {
        let token = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(crate::auth::token_from_header)
            .map(str::to_string);
        let superuser = match token {
            Some(token) => crate::auth::authenticate(&core, &token)
                .await
                .is_superuser(),
            None => false,
        };
        if !superuser {
            let message = match security.maintenance_message.trim() {
                "" => "Down for maintenance. Try again shortly.",
                m => m,
            };
            let mut response = error(StatusCode::SERVICE_UNAVAILABLE, message);
            let h = response.headers_mut();
            h.insert(header::RETRY_AFTER, HeaderValue::from_static("120"));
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
        // they are): why a thumbnail wasn't made, and what a range request answers with
        h.entry(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .or_insert(HeaderValue::from_static(
                "X-Thumb-Error, Content-Range, Accept-Ranges, Content-Disposition",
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

/// Heavy writes (a batch, a multipart form) take turns, leaving one connection free for
/// everything else (a signed-in superuser's bulk import included: it's the pool, not the
/// caller, that has to stay usable). Inside the guard: a request refused for its credentials, its
/// address or its rate takes no turn, and a batch that's off is refused before its body is read.
pub async fn heavy_turn(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let Ok(core) = app.core() else {
        return next.run(request).await;
    };
    let path = request.uri().path();
    let batch = request.method() == Method::POST && path == "/api/batch";
    let heavy = batch
        || request.method() == Method::POST
            && request
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with("multipart/form-data"));
    if !heavy {
        return next.run(request).await;
    }
    let mut request = request;
    if batch {
        let settings = core.settings().batch.clone();
        if !settings.enabled || settings.max_requests == 0 {
            return ApiError::forbidden("Batch requests are not allowed.").into_response();
        }
        // a batch is read up to its own limit, whatever its length header says (or doesn't)
        let limit = match settings.max_body_size {
            0 => crate::records::batch::MAX_BODY,
            size => size.min(crate::records::batch::MAX_BODY),
        };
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
        let (parts, body) = request.into_parts();
        request = Request::from_parts(
            parts,
            Body::new(http_body_util::Limited::new(body, limit as usize)),
        );
    }
    let _turn = core.heavy_writes.acquire().await.ok();
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn what_stays_open_during_maintenance() {
        for (method, path) in [
            (Method::GET, "/api/health"),
            (
                Method::POST,
                "/api/collections/_superusers/auth-with-password",
            ),
            (Method::GET, "/api/collections/pbc_3142635823/auth-methods"),
            (Method::GET, "/api/collections/pbc_3142635823"),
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
            (Method::GET, "/api/collections/pbc_3142635823x/records"),
            (Method::POST, "/api/branding/assets/logo"),
            (Method::GET, "/api/branding/assets"),
            (Method::GET, "/api/oauth2-redirectx"),
        ] {
            assert!(!open_in_maintenance(&method, path), "{method} {path}");
        }
    }
}
