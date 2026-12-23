//! Authentication: HS256 JWTs for records of auth collections (including `_superusers`),
//! and the request extractor that resolves the caller.
//!
//! Each token is signed with a key derived from the installation secret, the collection,
//! the token type and the record's `token_key`. A token of one type can't be used as
//! another, and rotating a record's token key (on password or email change) invalidates
//! all of its tokens, which also makes reset and email change tokens single-use.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::header;
use axum::http::request::Parts;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;

use crate::app::App;
use crate::collections::model::{
    Collection, FIELD_EMAIL, FIELD_TOKEN_KEY, SUPERUSERS_COLLECTION_ID,
};
use crate::core::Core;
use crate::error::ApiError;
use crate::filter::compile::AuthInfo;
use crate::records::store;
use crate::records::values::Values;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenType {
    Auth,
    Verification,
    PasswordReset,
    EmailChange,
    File,
}

impl TokenType {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenType::Auth => "auth",
            TokenType::Verification => "verification",
            TokenType::PasswordReset => "passwordReset",
            TokenType::EmailChange => "emailChange",
            TokenType::File => "file",
        }
    }
}

fn signing_key(core: &Core, collection_id: &str, kind: TokenType, token_key: &str) -> Vec<u8> {
    let mut key = core.auth_secret().as_ref().clone();
    for part in [collection_id, kind.as_str(), token_key] {
        key.push(0);
        key.extend_from_slice(part.as_bytes());
    }
    key
}

fn mac(key: &[u8], message: &str) -> HmacSha256 {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    mac
}

/// Signs a token. `claims` must contain `id` and `collectionId`; `type` and `exp` are added.
pub fn sign(
    core: &Core,
    kind: TokenType,
    token_key: &str,
    mut claims: Map<String, Value>,
    duration_secs: i64,
) -> String {
    claims.insert("type".into(), Value::String(kind.as_str().into()));
    claims.insert(
        "exp".into(),
        Value::from(chrono::Utc::now().timestamp() + duration_secs),
    );
    let collection_id = claims
        .get("collectionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let header = B64.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = B64.encode(Value::Object(claims).to_string());
    let message = format!("{header}.{payload}");
    let signature = mac(
        &signing_key(core, &collection_id, kind, token_key),
        &message,
    )
    .finalize()
    .into_bytes();
    format!("{message}.{}", B64.encode(signature))
}

/// Decoded but **unverified** claims of an unexpired token of the given type.
fn unverified_claims(token: &str, kind: TokenType) -> Option<Map<String, Value>> {
    let mut parts = token.split('.');
    let (header, payload, _signature) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let header: Value = serde_json::from_slice(&B64.decode(header).ok()?).ok()?;
    if header.get("alg")?.as_str()? != "HS256" {
        return None;
    }
    let claims: Map<String, Value> = serde_json::from_slice(&B64.decode(payload).ok()?).ok()?;
    if claims.get("type")?.as_str()? != kind.as_str()
        || claims.get("exp")?.as_i64()? <= chrono::Utc::now().timestamp()
    {
        return None;
    }
    Some(claims)
}

fn verify_signature(
    core: &Core,
    token: &str,
    collection_id: &str,
    kind: TokenType,
    token_key: &str,
) -> bool {
    let Some(dot) = token.rfind('.') else {
        return false;
    };
    let Ok(signature) = B64.decode(&token[dot + 1..]) else {
        return false;
    };
    mac(
        &signing_key(core, collection_id, kind, token_key),
        &token[..dot],
    )
    .verify_slice(&signature)
    .is_ok()
}

// ---------------------------------------------------------------------------
// auth collection records

/// A record of an auth collection, with all its values (including secrets).
#[derive(Debug, Clone)]
pub struct AuthRecord {
    pub collection: Arc<Collection>,
    pub values: Values,
    /// False when authenticated with a non-refreshable (impersonation) token.
    pub refreshable: bool,
}

impl AuthRecord {
    pub fn str(&self, field: &str) -> &str {
        self.values
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub fn id(&self) -> &str {
        self.str("id")
    }

    pub fn email(&self) -> &str {
        self.str(FIELD_EMAIL)
    }

    pub fn token_key(&self) -> &str {
        self.str(FIELD_TOKEN_KEY)
    }

    /// Signs a token of this record with extra claims.
    pub fn issue(
        &self,
        core: &Core,
        kind: TokenType,
        extra: Map<String, Value>,
        duration_secs: i64,
    ) -> String {
        let mut claims = extra;
        claims.insert("id".into(), Value::String(self.id().to_string()));
        claims.insert(
            "collectionId".into(),
            Value::String(self.collection.id.clone()),
        );
        sign(core, kind, self.token_key(), claims, duration_secs)
    }

    /// An auth token; `refreshable` is false for impersonation tokens.
    pub fn issue_auth_token(
        &self,
        core: &Core,
        duration_secs: Option<i64>,
        refreshable: bool,
    ) -> String {
        let duration = duration_secs.unwrap_or_else(|| {
            self.collection
                .auth_options()
                .map(|a| a.auth_token.duration)
                .unwrap_or(432_000)
        });
        let mut claims = Map::new();
        claims.insert("refreshable".into(), Value::Bool(refreshable));
        self.issue(core, TokenType::Auth, claims, duration)
    }

    pub fn info(&self) -> AuthInfo {
        AuthInfo {
            id: self.id().to_string(),
            collection_id: self.collection.id.clone(),
            collection_name: self.collection.name.clone(),
            values: self.values.clone(),
        }
    }
}

/// A lookup that may name no row: the values in it come from the caller, so one the database
/// can't read (class 22) finds nothing, while any other failure is the server's.
pub(crate) fn found<T>(looked_up: Result<Option<T>, anyhow::Error>) -> Result<Option<T>, ApiError> {
    match looked_up {
        Ok(found) => Ok(found),
        Err(err)
            if err.chain().any(|e| {
                e.downcast_ref::<tokio_postgres::Error>()
                    .and_then(tokio_postgres::Error::as_db_error)
                    .is_some_and(crate::db::is_data_error)
            }) =>
        {
            Ok(None)
        }
        Err(err) => Err(ApiError::internal(err)),
    }
}

/// Verifies a record token of the given type and returns its record and claims: `None` for one
/// that isn't good, or that can't be checked now.
pub async fn verify_record_token(
    core: &Core,
    token: &str,
    kind: TokenType,
) -> Option<(AuthRecord, Map<String, Value>)> {
    try_verify_record_token(core, token, kind)
        .await
        .ok()
        .flatten()
}

/// [`verify_record_token`], with an error for a token that couldn't be checked.
pub(crate) async fn try_verify_record_token(
    core: &Core,
    token: &str,
    kind: TokenType,
) -> Result<Option<(AuthRecord, Map<String, Value>)>, ApiError> {
    let Some(claims) = unverified_claims(token, kind) else {
        return Ok(None);
    };
    let (Some(collection_id), Some(id)) = (
        claims.get("collectionId").and_then(Value::as_str),
        claims.get("id").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };

    let Some(collection) = core.registry().by_id(collection_id).cloned() else {
        return Ok(None);
    };
    if !collection.is_auth() {
        return Ok(None);
    }
    let client = core.db().get().await?;
    let Some(values) = found(
        store::find_by_id(&client, &collection, id)
            .await
            .map_err(Into::into),
    )?
    else {
        return Ok(None);
    };
    let refreshable = claims
        .get("refreshable")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let record = AuthRecord {
        collection,
        values,
        refreshable,
    };
    if !verify_signature(core, token, collection_id, kind, record.token_key()) {
        return Ok(None);
    }
    Ok(Some((record, claims)))
}

// ---------------------------------------------------------------------------
// the request extractor

/// The authenticated caller. Invalid or expired tokens make the request a guest
/// request (like PocketBase), rather than failing it. A record of `_superusers` is a
/// superuser; any other record is in `record`.
#[derive(Debug, Clone, Default)]
pub struct RequestAuth {
    pub superuser: Option<AuthRecord>,
    pub record: Option<AuthRecord>,
    /// The superuser's role when it's known to be less than owner's (an API key's, or set by
    /// the guard); `None` for an owner or when not looked up (see [`crate::roles`]).
    pub role: Option<crate::roles::Role>,
    /// What the caller signed in with, for a long-lived stream to tell when it ends.
    pub credential: Credential,
}

/// How a request was authenticated: the token's expiry (Unix seconds) or the API key it came
/// with. A request is over before either ends, but a realtime stream outlives it, and must
/// close when the credential stops working.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Credential {
    pub token_expires: Option<i64>,
    pub api_key: Option<String>,
}

impl RequestAuth {
    fn from_record(record: Option<AuthRecord>, token_expires: Option<i64>) -> Self {
        let credential = Credential {
            token_expires,
            api_key: None,
        };
        match record {
            Some(r) if r.collection.is_superusers() => Self {
                superuser: Some(r),
                record: None,
                role: None,
                credential,
            },
            record => Self {
                superuser: None,
                record,
                role: None,
                credential,
            },
        }
    }

    /// Superuser access for trusted code (hooks and the record service), which bypasses
    /// API rules without being any particular superuser.
    pub fn system(core: &Core) -> Self {
        let collection = core
            .registry()
            .by_id(SUPERUSERS_COLLECTION_ID)
            .cloned()
            .expect("the superusers collection exists");
        let mut values = Values::new();
        values.insert("id".into(), Value::String(String::new()));
        Self {
            superuser: Some(AuthRecord {
                collection,
                values,
                refreshable: false,
            }),
            record: None,
            role: None,
            credential: Credential::default(),
        }
    }

    pub fn is_superuser(&self) -> bool {
        self.superuser.is_some()
    }

    pub fn require_superuser(&self) -> Result<&AuthRecord, ApiError> {
        self.superuser.as_ref().ok_or_else(|| {
            ApiError::unauthorized("The request requires valid superuser authorization token.")
        })
    }

    /// The signed-in record, superuser or not.
    pub fn any_record(&self) -> Option<&AuthRecord> {
        self.record.as_ref().or(self.superuser.as_ref())
    }

    /// The caller as seen by rules (`@request.auth.*`).
    pub fn info(&self) -> Option<AuthInfo> {
        self.any_record().map(AuthRecord::info)
    }

    /// Whether the caller is this record of this collection.
    pub fn is_record(&self, collection_id: &str, id: &str) -> bool {
        self.any_record()
            .is_some_and(|r| r.collection.id == collection_id && r.id() == id)
    }
}

/// Resolves an auth token of a superuser or of an auth collection record. A token that can't
/// be checked (the database is out of reach) is as one that isn't good.
pub async fn authenticate(core: &Core, token: &str) -> RequestAuth {
    authenticate_as(core, token, TokenType::Auth).await
}

/// Resolves a token of the given type (`auth` or `file`) of a superuser or a record.
pub async fn authenticate_as(core: &Core, token: &str, kind: TokenType) -> RequestAuth {
    try_authenticate_as(core, token, kind)
        .await
        .unwrap_or_else(|_| RequestAuth::from_record(None, None))
}

/// [`authenticate`], telling a token that isn't good from one that can't be checked now.
pub(crate) async fn try_authenticate(core: &Core, token: &str) -> Result<RequestAuth, ApiError> {
    try_authenticate_as(core, token, TokenType::Auth).await
}

/// [`authenticate_as`], telling a token that isn't good from one that can't be checked now.
pub(crate) async fn try_authenticate_as(
    core: &Core,
    token: &str,
    kind: TokenType,
) -> Result<RequestAuth, ApiError> {
    Ok(match try_verify_record_token(core, token, kind).await? {
        Some((record, claims)) => {
            let expires = claims.get("exp").and_then(Value::as_i64);
            RequestAuth::from_record(Some(record), expires)
        }
        None => RequestAuth::from_record(None, None),
    })
}

/// Extracts the token from an `Authorization` header value (`Bearer` prefix optional).
pub fn token_from_header(raw: &str) -> Option<&str> {
    let token = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .unwrap_or(raw)
        .trim();
    (!token.is_empty()).then_some(token)
}

impl FromRequestParts<Arc<App>> for RequestAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        app: &Arc<App>,
    ) -> Result<Self, Self::Rejection> {
        // already resolved by the guard middleware
        if let Some(resolved) = parts.extensions.get::<crate::guard::ResolvedAuth>() {
            let auth = resolved.0.clone();
            if let Some(context) = parts.extensions.get::<crate::logs::LogContext>() {
                context.set_auth(&auth);
            }
            crate::origin::signed_in(&auth);
            return Ok(auth);
        }
        let Some(token) = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(token_from_header)
        else {
            return Ok(Self::default());
        };
        let Ok(core) = app.core() else {
            return Ok(Self::default());
        };
        let auth = try_authenticate(&core, token).await?;
        if let Some(context) = parts.extensions.get::<crate::logs::LogContext>() {
            context.set_auth(&auth);
        }
        crate::origin::signed_in(&auth);
        Ok(auth)
    }
}
