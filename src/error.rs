//! API errors, serialized in the same shape as PocketBase:
//! `{"status": 400, "message": "...", "data": {"field": {"code": "...", "message": "..."}}}`.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use tokio_postgres::error::SqlState;

use crate::passwords::{Busy, Unchecked};
use crate::superusers::FieldErrors;
use crate::validation::Errors;

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    pub data: Map<String, Value>,
    /// The internal cause (logged, never returned; boxed to keep errors small).
    pub details: Option<Box<String>>,
    /// Whether sending the same request again may succeed (a deadlock, a busy pool): a caller
    /// that retries, such as an automation, tries again on a `4xx` that says so.
    pub retryable: bool,
    /// Sent as `Retry-After`: in how many seconds the request may be tried again.
    pub retry_after: Option<u32>,
}

/// Attached to error responses for the request log.
#[derive(Debug, Clone)]
pub struct ErrorInfo {
    pub message: String,
    /// The `data` of the answer.
    pub data: Map<String, Value>,
    pub details: Option<String>,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            data: Map::new(),
            details: None,
            retryable: false,
            retry_after: None,
        }
    }

    /// A 429, with when to try again where that is known.
    pub(crate) fn too_many_requests(message: impl Into<String>, retry_after: Option<u32>) -> Self {
        let mut error = Self::new(StatusCode::TOO_MANY_REQUESTS, message);
        error.retry_after = retry_after;
        error
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn validation(errors: FieldErrors) -> Self {
        let mut err = Self::bad_request("Failed to validate the submitted data.");
        for (field, message) in errors {
            err.data.insert(
                field.to_string(),
                json!({ "code": "validation_invalid", "message": message }),
            );
        }
        err
    }

    /// A 400 error with nested validation details.
    pub fn invalid_data(message: impl Into<String>, errors: &Errors) -> Self {
        let mut err = Self::bad_request(message);
        err.data = errors.to_json();
        err
    }

    pub fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "The requested resource wasn't found.",
        )
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    pub fn superusers_only() -> Self {
        Self::forbidden("Only superusers can perform this action.")
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, message)
    }

    /// The 409 of a request that a concurrent change stopped: sending it again may well work.
    pub(crate) fn concurrent_change(details: String) -> Self {
        let mut error = Self::new(
            StatusCode::CONFLICT,
            "The database could not complete this request because of a concurrent change; try again.",
        );
        error.details = Some(Box::new(details));
        error.retryable = true;
        error
    }

    pub fn internal(err: anyhow::Error) -> Self {
        // no turn to hash a password with: not a fault, and nothing was done
        if let Some(busy) = err.chain().find_map(|e| e.downcast_ref::<Busy>()) {
            return (*busy).into();
        }
        let details = format!("{err:#}");
        // a statement `database.statement_timeout` ended: a heavy request, or one that waited
        // for a lock, not a fault of the server's
        let canceled = err.chain().any(|e| {
            e.downcast_ref::<tokio_postgres::Error>()
                .and_then(tokio_postgres::Error::code)
                == Some(&SqlState::QUERY_CANCELED)
        });
        if canceled {
            tracing::warn!(error = %details, "statement timed out");
            let mut error = Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "The database took too long to answer this request.",
            );
            error.details = Some(Box::new(details));
            return error;
        }
        // text with a NUL character or a date out of range, which no check before the query
        // caught (a value a rule reads from the request, say)
        let unstorable = err.chain().any(|e| {
            matches!(
                e.downcast_ref::<tokio_postgres::Error>()
                    .and_then(tokio_postgres::Error::code),
                Some(code) if *code == SqlState::CHARACTER_NOT_IN_REPERTOIRE
                    || *code == SqlState::UNTRANSLATABLE_CHARACTER
                    || *code == SqlState::DATETIME_FIELD_OVERFLOW
                    || *code == SqlState::INVALID_DATETIME_FORMAT
                    // (a year long before 1)
                    || *code == SqlState::INVALID_TIME_ZONE_DISPLACEMENT_VALUE
            )
        });
        if unstorable {
            let mut error =
                Self::bad_request("The request holds a value the database can't store.");
            error.details = Some(Box::new(details));
            return error;
        }
        // a deadlock or a serialization failure: PostgreSQL ended the transaction because of a
        // concurrent one, and the same request may well succeed when it is sent again
        // (the same for a column that isn't of its field's type any more, and a prepared
        // statement whose columns changed: the collection was changed while it was in use)
        let conflict = err.chain().any(|e| {
            e.is::<tokio_postgres::types::WrongType>()
                || e.downcast_ref::<tokio_postgres::Error>().is_some_and(|e| {
                    matches!(
                        e.code(),
                        Some(code) if *code == SqlState::T_R_DEADLOCK_DETECTED
                            || *code == SqlState::T_R_SERIALIZATION_FAILURE
                    ) || crate::db::is_stale_plan(e)
                })
        });
        if conflict {
            tracing::warn!(error = %details, "concurrent change");
            return Self::concurrent_change(details);
        }
        // no connection came free in time: the server is busy, not broken
        let busy = err.chain().any(|e| {
            e.downcast_ref::<crate::db::NoConnection>()
                .is_some_and(|c| c.busy)
                || matches!(
                    e.downcast_ref::<deadpool_postgres::PoolError>(),
                    Some(deadpool_postgres::PoolError::Timeout(
                        deadpool_postgres::TimeoutType::Wait
                    ))
                )
        });
        if busy {
            tracing::warn!(error = %details, "no database connection came free");
            let mut error = Self::unavailable("The database is busy; try again.");
            error.details = Some(Box::new(details));
            error.retryable = true;
            return error;
        }
        // the database can't be reached, or the connection to it was lost
        let unreachable = err.chain().any(|e| {
            e.is::<crate::db::NoConnection>()
                || e.is::<deadpool_postgres::PoolError>()
                || e.downcast_ref::<tokio_postgres::Error>()
                    .is_some_and(crate::db::connection_failed)
        });
        if unreachable {
            tracing::error!(error = %details, "the database is unavailable");
            let mut error = Self::unavailable("The database is unavailable; try again.");
            error.details = Some(Box::new(details));
            error.retryable = true;
            return error;
        }
        // a `jsonPath()` PostgreSQL can't read: the path is the caller's, not a fault of the
        // server's
        if let Some(path_error) = err.chain().find_map(|e| {
            let db = e.downcast_ref::<tokio_postgres::Error>()?.as_db_error()?;
            invalid_json_path(db).then(|| db.message().to_string())
        }) {
            let mut error = Self::new(
                StatusCode::BAD_REQUEST,
                format!("Invalid jsonPath() expression: {path_error}."),
            );
            error.details = Some(Box::new(details));
            return error;
        }
        tracing::error!(error = %details, "internal error");
        let mut error = Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Something went wrong while processing your request.",
        );
        error.details = Some(Box::new(details));
        error
    }
}

/// A 503: the server has more passwords to check than it can.
impl From<Busy> for ApiError {
    fn from(busy: Busy) -> Self {
        let mut error = Self::unavailable(busy.to_string());
        error.retryable = true;
        error.retry_after = u32::try_from(crate::passwords::MAX_WAIT.as_secs()).ok();
        error
    }
}

impl From<Unchecked> for ApiError {
    fn from(err: Unchecked) -> Self {
        match err {
            Unchecked::Busy(busy) => busy.into(),
            failed @ Unchecked::Failed(_) => Self::internal(failed.into()),
        }
    }
}

impl From<tokio_postgres::Error> for ApiError {
    fn from(err: tokio_postgres::Error) -> Self {
        Self::internal(err.into())
    }
}

impl From<deadpool_postgres::PoolError> for ApiError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        Self::internal(crate::db::describe_pool_error(err))
    }
}

/// Whether PostgreSQL refused to read a bound jsonpath: an error of its jsonpath code
/// (`jsonpath_scan.l`, `jsonpath_gram.y`, ...) with no position, which an error in a statement's
/// own text would have.
pub(crate) fn invalid_json_path(db: &tokio_postgres::error::DbError) -> bool {
    db.position().is_none() && db.file().is_some_and(|file| file.starts_with("jsonpath"))
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "status": self.status.as_u16(),
            "message": &self.message,
            "data": &self.data,
        });
        let mut response = (self.status, Json(body)).into_response();
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response.extensions_mut().insert(ErrorInfo {
            message: self.message,
            data: self.data,
            details: self.details.map(|d| *d),
        });
        response
    }
}

/// A migration that failed for what it does, where the database and the files were fine.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct MigrationFailed(pub(crate) String);
