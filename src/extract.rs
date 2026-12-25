//! Request extractors with PocketBase-style JSON errors.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use serde_json::{Map, Value};

use crate::error::ApiError;

/// The query parameters, the first of a repeated one (as Go's `Query().Get` reads it, and so
/// PocketBase).
pub struct Query<T>(pub T);

impl<S: Send + Sync> FromRequestParts<S> for Query<HashMap<String, String>> {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(first_values(parts.uri.query().unwrap_or_default())))
    }
}

/// The parameters of a query string, each with its first value.
pub(crate) fn first_values(query: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        values
            .entry(name.into_owned())
            .or_insert_with(|| value.into_owned());
    }
    values
}

/// The most bytes of a body that asks for a list.
const MAX_LIST_BODY: usize = 1 << 20;

/// The most bytes of a parameter in it, as much as an address could hold. The work some do
/// (`fields`, for every record) grows with them. `filter` and `sort`, which the body is for, and
/// a `cursor`, which holds the values sorted by, are bounded by the body alone.
const MAX_ADDRESS_PARAM: usize = 64 << 10;

/// A list's query parameters, sent as a JSON object: each a text, a number or a boolean, as it
/// would be in the address; `null` leaves it out.
pub struct ListBody(pub HashMap<String, String>);

impl<S: Send + Sync> FromRequest<S> for ListBody {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let (parts, body) = req.into_parts();
        if parts.uri.query().is_some_and(|q| !q.is_empty()) {
            return Err(ApiError::bad_request(
                "A list asked for in a body takes its parameters there, not in the address.",
            ));
        }
        let bytes = list_body(body).await?;
        let req = Request::from_parts(parts, bytes.into());
        let JsonObject(body) = JsonObject::from_request(req, state).await?;
        let mut query = HashMap::new();
        for (name, value) in body {
            if let Some(value) = list_param(&name, value)? {
                query.insert(name, value);
            }
        }
        Ok(Self(query))
    }
}

/// The body of a request for a list, which is at most [`MAX_LIST_BODY`].
pub(crate) async fn list_body(body: axum::body::Body) -> Result<Bytes, ApiError> {
    axum::body::to_bytes(body, MAX_LIST_BODY)
        .await
        .map_err(|e| {
            let longer = std::iter::successors(Some(&e as &dyn std::error::Error), |e| e.source())
                .any(|e| e.is::<http_body_util::LengthLimitError>());
            if longer {
                ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "The body of a list request is at most 1 MB.",
                )
            } else {
                crate::records::files::body_error(&e, "Failed to read the request body.")
            }
        })
}

/// A parameter of such a body, as it would be in the address: `None` for `null`.
pub(crate) fn list_param(name: &str, value: Value) -> Result<Option<String>, ApiError> {
    let value = match value {
        Value::Null => return Ok(None),
        Value::String(text) => text,
        Value::Number(_) | Value::Bool(_) => value.to_string(),
        _ => {
            return Err(ApiError::bad_request(format!(
                "{name:?} must be a text, a number or a boolean."
            )));
        }
    };
    if value.len() > MAX_ADDRESS_PARAM && !matches!(name, "filter" | "sort" | "cursor") {
        return Err(ApiError::bad_request(format!("{name:?} is at most 64 KB.")));
    }
    Ok(Some(value))
}

/// A JSON object request body. An empty body is treated as `{}`.
pub struct JsonObject(pub Map<String, Value>);

impl<S: Send + Sync> FromRequest<S> for JsonObject {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let content_type = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|e| ApiError::bad_request(format!("Failed to read the request body: {e}")))?;

        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self(Map::new()));
        }
        if !content_type.is_empty() && !content_type.starts_with("application/json") {
            return Err(ApiError::bad_request(
                "Unsupported Content-Type, only application/json is supported for now.",
            ));
        }
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => Ok(Self(map)),
            Ok(_) => Err(ApiError::bad_request(
                "The request body must be a JSON object.",
            )),
            Err(e) => Err(ApiError::bad_request(format!("Invalid JSON body: {e}"))),
        }
    }
}
