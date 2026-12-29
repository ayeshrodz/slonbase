//! Auth endpoints (`/api/collections/{collection}/auth-with-password` and friends),
//! compatible with PocketBase, for auth collections and for `_superusers`.
//!
//! Endpoints that start a flow by email (verification, password reset) always answer 204,
//! whether or not the email exists, and send the email in the background, so they can't
//! be used to find out which emails are registered.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use deadpool_postgres::Transaction;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::auth_hooks::{self, Ctx};
use super::oauth2_api::{account_written, before_verifying, lock_unverified};
use super::store::{self, ALIAS, record_json, visible_fields};
use super::unit::RecordWrite;
use super::values::{self, Values};
use crate::app::App;
use crate::auth::{AuthRecord, TokenType, try_verify_record_token};
use crate::collections::indexes::Index;
use crate::collections::model::{
    Collection, EmailTemplate, FIELD_EMAIL, FIELD_PASSWORD, FIELD_TOKEN_KEY, FIELD_VERIFIED,
};
use crate::collections::schema::{email_key, table_ref};
use crate::core::Core;
use crate::db::TextQuery;
use crate::error::ApiError;
use crate::extract::JsonObject;
use crate::filter::compile::compile_protection;
use crate::filter::{Params, RequestContext, RequestInfo, Scope, parse, quote_ident, rule_to_sql};
use crate::hooks::AuthRequestEvent;
use crate::ip::Client;
use crate::mail;
use crate::validation::Errors;

/// A real hash to compare against when no record matched, so that unknown identities take as
/// long to reject as wrong passwords.
fn dummy_hash(c: &Collection) -> String {
    crate::passwords::dummy_hash(bcrypt_cost(c))
}

/// The bcrypt cost of the collection's password field.
fn bcrypt_cost(c: &Collection) -> u32 {
    match c.field(FIELD_PASSWORD).map(|f| &f.kind) {
        Some(crate::collections::model::FieldKind::Password(o)) if o.cost != 0 => o.cost,
        _ => 10,
    }
}

/// After a sign-in with a hash that is older than `security.password_hash` (bcrypt, when it is
/// Argon2id now), stores the password again under the setting, in the background: only the
/// hash changes (no tokens are invalidated, no hook runs), and only if nobody changed the
/// password meanwhile.
fn rehash_in_background(core: &Arc<Core>, c: &Collection, id: &str, plain: &str, old: String) {
    // bcrypt looks only at a password's first 72 bytes (71 and a terminator), so a longer one
    // can match a stored hash of another password with the same start: storing it under
    // Argon2id, which reads all of it, would replace the real password. An Argon2id hash has no
    // such limit, and its cost can be raised whatever the length.
    let bcrypt = !old.starts_with("$argon2");
    if (bcrypt && plain.len() > 71) || !crate::passwords::needs_rehash(&old) {
        return;
    }
    crate::passwords::REHASHES_STARTED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let (core, table, id, plain, cost) = (
        core.clone(),
        table_ref(&c.name),
        id.to_string(),
        plain.to_string(),
        bcrypt_cost(c),
    );
    tokio::spawn(async move {
        let result: anyhow::Result<()> = async {
            let new = crate::passwords::hash(plain, cost).await?;
            let client = core.db().get().await?;
            client
                .execute(
                    &format!(
                        "UPDATE {table} SET {col} = $2::text WHERE id = $1::text AND {col} = $3::text",
                        col = quote_ident(FIELD_PASSWORD)
                    ),
                    &[&id, &new, &old],
                )
                .await?;
            Ok(())
        }
        .await;
        if let Err(err) = result {
            tracing::warn!(error = %err, "couldn't store a password under the configured hash");
        }
        crate::passwords::REHASHES_FINISHED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
}

pub(super) fn auth_collection(core: &Core, name: &str) -> Result<Arc<Collection>, ApiError> {
    core.registry()
        .get(name)
        .filter(|c| c.is_auth())
        .cloned()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "Missing or invalid auth collection context.",
            )
        })
}

pub(super) fn body_str<'a>(body: &'a Map<String, Value>, key: &str) -> &'a str {
    body.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// A record as returned to itself: visible fields, including its email.
pub(super) fn self_json(c: &Collection, values: &Values) -> Value {
    let fields = visible_fields(c, false);
    let mut out = Values::new();
    for f in fields {
        if let Some(v) = values.get(&f.name) {
            out.insert(f.name.clone(), v.clone());
        }
    }
    record_json(c, out)
}

/// Whether the collection's `authRule` lets this record sign in.
pub(super) async fn auth_rule_allows(
    core: &Core,
    record: &AuthRecord,
    ctx: &Ctx,
) -> Result<bool, ApiError> {
    let rule = record
        .collection
        .auth_options()
        .and_then(|a| a.auth_rule.clone());
    record_matches(core, record, rule.as_deref(), ctx, Effect::Allows).await
}

/// What a sign-in rule does when it holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    /// `authRule`: the sign-in goes on.
    Allows,
    /// `mfa.rule`: a second method is asked for, so the rule errs on the side of holding.
    Protects,
}

/// Whether a record matches a rule (`None`: no record does, `""`: every record does).
async fn record_matches(
    core: &Core,
    record: &AuthRecord,
    rule: Option<&str>,
    ctx: &Ctx,
    effect: Effect,
) -> Result<bool, ApiError> {
    let c = &record.collection;
    let rule = match rule {
        None => return Ok(false),
        Some(rule) if rule.trim().is_empty() => return Ok(true),
        Some(rule) => rule,
    };
    let mut request = RequestInfo::new(ctx.method.as_str());
    request.context = ctx.request.context;
    request.auth = Some(record.info());
    request.registry = Some(core.registry());
    let scope = Scope {
        collection: c,
        alias: ALIAS,
        request: &request,
        allow_hidden: true,
    };
    let mut params = Params::default();
    let id_param = params.push(record.id());
    let invalid = |e: String| ApiError::internal(anyhow::anyhow!("invalid stored rule: {e}"));
    let condition = match effect {
        Effect::Allows => rule_to_sql(rule, &scope, &mut params).map_err(|e| invalid(e.0))?,
        Effect::Protects => {
            // as PocketBase has it, the rule sees the request's query, headers and body
            let mut sent = request.clone();
            sent.query.clone_from(&ctx.request.query);
            sent.headers.clone_from(&ctx.request.headers);
            sent.body.clone_from(&ctx.request.body);
            let now = Scope {
                request: &sent,
                ..scope
            };
            let expr = parse(rule).map_err(|e| invalid(e.0))?;
            let bound = params.0.len();
            match compile_protection(&expr, &now, &scope, &mut params) {
                Ok(condition) => condition,
                // an earlier release saved it: it holds, so that the second factor is asked
                // for rather than nobody signing in
                Err(e) if e.is_back_relation() => {
                    params.0.truncate(bound);
                    "TRUE".into()
                }
                Err(e) => return Err(invalid(e.0)),
            }
        }
    };
    let client = core.db().get().await?;
    let row = client
        .query_text_opt(
            &format!(
                "SELECT 1 FROM {} {ALIAS} WHERE {ALIAS}.\"id\" = {id_param} AND {condition}",
                table_ref(&c.name)
            ),
            &params,
        )
        .await?;
    Ok(row.is_some())
}

// ---------------------------------------------------------------------------
// multi-factor authentication

pub(super) const METHOD_PASSWORD: &str = "password";
pub(super) const METHOD_OTP: &str = "otp";
pub(super) const METHOD_OAUTH2: &str = "oauth2";

/// A password nobody knows, as it is stored, for [`replace_password`]: random bytes in the form
/// of a hash. Nothing is computed, so a server busy with sign-ins can't be in the way of a
/// request that replaces one.
pub(super) fn unknown_password(c: &Collection) -> String {
    dummy_hash(c)
}

/// Gives a record that is being verified a password nobody knows, which also signs it out
/// everywhere: whoever set the old one may not own the email, as PocketBase assumes. Superusers
/// are left alone, their accounts being made by superusers. Returns the new token key.
pub(super) async fn replace_password(
    tx: &Transaction<'_>,
    c: &Collection,
    record_id: &str,
    hash: &str,
) -> Result<Option<String>, ApiError> {
    if c.is_superusers() {
        return Ok(None);
    }
    let token_key = new_token_key();
    tx.execute(
        &format!(
            "UPDATE {} SET {} = $2::text, {} = $3::text WHERE id = $1::text",
            table_ref(&c.name),
            quote_ident(FIELD_PASSWORD),
            quote_ident(FIELD_TOKEN_KEY)
        ),
        &[&record_id, &hash, &token_key],
    )
    .await?;
    Ok(Some(token_key))
}

/// The MFA step of a sign-in made with `method`: when the collection requires MFA for the
/// record, the first sign-in answers `401 {"mfaId"}` (returned here), and the sign-in with
/// another method that sends that `mfaId` passes (`None`).
pub(super) async fn check_mfa(
    core: &Core,
    record: &AuthRecord,
    method: &str,
    ctx: &Ctx,
) -> Result<Option<Response>, ApiError> {
    let mfa_id = ctx.mfa_id.as_str();
    let c = &record.collection;
    let mfa = &c.auth_options().expect("auth collection").mfa;
    if !mfa.enabled || !record_matches(core, record, Some(&mfa.rule), ctx, Effect::Protects).await?
    {
        return Ok(None);
    }
    let client = core.db().get().await?;
    if mfa_id.is_empty() {
        let id = crate::ids::random_id(crate::ids::DEFAULT_ID_LENGTH);
        client
            .execute(
                "INSERT INTO _slonbase.mfas (id, collection_id, record_id, method) VALUES ($1, $2, $3, $4)",
                &[&id, &c.id, &record.id(), &method],
            )
            .await?;
        return Ok(Some(
            (StatusCode::UNAUTHORIZED, Json(json!({ "mfaId": id }))).into_response(),
        ));
    }

    let row = client
        .query_opt(
            "SELECT collection_id, record_id, method FROM _slonbase.mfas
             WHERE id = $1 AND created > now() - $2::bigint * interval '1 second'",
            &[&mfa_id, &mfa.duration],
        )
        .await?
        .ok_or_else(|| ApiError::bad_request("Invalid or expired MFA session."))?;
    let (collection_id, record_id, first): (String, String, String) =
        (row.get(0), row.get(1), row.get(2));
    if collection_id != c.id || record_id != record.id() {
        return Err(ApiError::bad_request("Invalid MFA session."));
    }
    if first == method {
        return Err(ApiError::bad_request(
            "A different authentication method is required.",
        ));
    }
    // single use, also when two requests race
    if client
        .execute("DELETE FROM _slonbase.mfas WHERE id = $1", &[&mfa_id])
        .await?
        == 0
    {
        return Err(ApiError::bad_request("Invalid or expired MFA session."));
    }
    Ok(None)
}

/// Known devices kept per record.
const MAX_ORIGINS: i64 = 5;

/// Remembers the device a record signed in from, and emails the record when it's a new
/// one (but not on its first sign-in, or the first since a password change).
pub(super) async fn auth_alert(
    core: &Core,
    record: &AuthRecord,
    client: &Client,
) -> anyhow::Result<()> {
    let c = &record.collection;
    let settings = core.settings();
    let ip = client
        .ip(&settings.trusted_proxy)
        .map(|ip| ip.to_string())
        .unwrap_or_default();
    let user_agent = client.user_agent();
    let fingerprint = hex(&Sha256::digest(format!("{ip}\n{user_agent}")));
    let token_key = record
        .values
        .get(FIELD_TOKEN_KEY)
        .and_then(Value::as_str)
        .unwrap_or_default();
    let key_hash = hex(&Sha256::digest(token_key));

    let db = core.db().get().await?;
    // devices from before the last password change don't count
    db.execute(
        "DELETE FROM _slonbase.auth_origins
         WHERE collection_id = $1 AND record_id = $2 AND key_hash <> $3",
        &[&c.id, &record.id(), &key_hash],
    )
    .await?;
    let known: i64 = db
        .query_one(
            "SELECT count(*) FROM _slonbase.auth_origins WHERE collection_id = $1 AND record_id = $2",
            &[&c.id, &record.id()],
        )
        .await?
        .get(0);
    // (xmax = 0) is true for a row this statement inserted, false for an updated one
    let is_new: bool = db
        .query_one(
            "INSERT INTO _slonbase.auth_origins (collection_id, record_id, fingerprint, key_hash)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (collection_id, record_id, fingerprint) DO UPDATE SET updated = now()
             RETURNING (xmax = 0)",
            &[&c.id, &record.id(), &fingerprint, &key_hash],
        )
        .await?
        .get(0);
    db.execute(
        "DELETE FROM _slonbase.auth_origins WHERE collection_id = $1 AND record_id = $2
         AND fingerprint NOT IN (SELECT fingerprint FROM _slonbase.auth_origins
             WHERE collection_id = $1 AND record_id = $2 ORDER BY updated DESC LIMIT $3)",
        &[&c.id, &record.id(), &MAX_ORIGINS],
    )
    .await?;
    drop(db);

    let options = &c.auth_options().expect("auth collection").auth_alert;
    let email = record
        .values
        .get(FIELD_EMAIL)
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !options.enabled || !is_new || known == 0 || email.is_empty() {
        return Ok(());
    }
    send_auth_alert(core, record, &alert_info(&ip, user_agent));
    Ok(())
}

/// `{ALERT_INFO}`: when and where the sign-in came from, as text (escape it for a body). Braces
/// in what the client sent are dropped, so the details can't bring a placeholder in.
pub(crate) fn alert_info(ip: &str, user_agent: &str) -> String {
    let when = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC");
    let mut info = when.to_string();
    for part in [ip, user_agent] {
        if !part.is_empty() {
            info.push_str(" - ");
            info.extend(part.chars().filter(|c| !matches!(c, '{' | '}')));
        }
    }
    info
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) async fn find_by_email(
    core: &Core,
    c: &Collection,
    email: &str,
) -> Result<Option<AuthRecord>, ApiError> {
    let client = core.db().get().await?;
    let condition = format!(
        "{} = {}",
        email_key(&format!("{ALIAS}.{}", quote_ident(FIELD_EMAIL))),
        email_key("$1::text")
    );
    let values = store::find_by(&client, c, &condition, email.trim()).await?;
    Ok(values.map(|values| AuthRecord {
        collection: Arc::new(c.clone()),
        values,
        refreshable: true,
    }))
}

pub(super) fn send_template(
    core: &Core,
    template: &EmailTemplate,
    to: &str,
    token: &str,
    kind: &str,
    record: &AuthRecord,
) {
    let settings = core.settings();
    let (subject, html) = mail::compose(
        &settings,
        &template.subject,
        &template.body,
        token,
        Some(record),
    );
    core.send_mail_for(
        mail::Message {
            to: to.to_string(),
            subject,
            html,
        },
        kind,
        Some(record),
    );
}

/// Whether a requested email of `kind` may go to the record now (see
/// [`crate::guard::claim_mail`]). The request gets the same answer either way.
pub(super) async fn mail_allowed(core: &Core, record: &AuthRecord, kind: &'static str) -> bool {
    let account = format!("{}/{}", record.collection.id, record.id());
    crate::guard::claim_mail(core, &account, kind, "")
        .await
        .is_ok()
}

/// Sends the record an email that anyone may ask for, unless one went out within the
/// interval, without the request waiting for either: a known address is answered as fast as an
/// unknown one.
fn send_in_background(
    core: &Arc<Core>,
    record: AuthRecord,
    kind: &'static str,
    send: fn(&Core, &AuthRecord),
) {
    let core = core.clone();
    // (answered already: a stop waits for the email all the same)
    let running = core.detached.enter();
    tokio::spawn(async move {
        let _running = running;
        if mail_allowed(&core, &record, kind).await {
            send(&core, &record);
        }
    });
}

/// Emails the record a link to verify its email.
pub(crate) fn send_verification(core: &Core, record: &AuthRecord) {
    let options = record.collection.auth_options().expect("auth collection");
    let token = record_token(core, record, TokenType::Verification, None);
    send_template(
        core,
        &options.verification_template,
        record.email(),
        &token,
        "verification",
        record,
    );
}

/// Emails the record a link to reset its password.
pub(crate) fn send_password_reset(core: &Core, record: &AuthRecord) {
    let options = record.collection.auth_options().expect("auth collection");
    let token = record_token(core, record, TokenType::PasswordReset, None);
    send_template(
        core,
        &options.reset_password_template,
        record.email(),
        &token,
        "passwordReset",
        record,
    );
}

/// Emails the new address a link to confirm the record's email change.
pub(crate) fn send_email_change(core: &Core, record: &AuthRecord, new_email: &str) {
    let options = record.collection.auth_options().expect("auth collection");
    let token = record_token(core, record, TokenType::EmailChange, Some(new_email));
    send_template(
        core,
        &options.confirm_email_change_template,
        new_email,
        &token,
        "emailChange",
        record,
    );
}

/// Emails the record a sign-in alert, with `info` (HTML) about the sign-in.
pub(crate) fn send_auth_alert(core: &Core, record: &AuthRecord, info: &str) {
    let options = &record
        .collection
        .auth_options()
        .expect("auth collection")
        .auth_alert;
    let settings = core.settings();
    let (subject, html) = mail::compose(
        &settings,
        &options
            .email_template
            .subject
            .replace("{ALERT_INFO}", &mail::subject_text(info)),
        &options
            .email_template
            .body
            .replace("{ALERT_INFO}", &mail::html_escape(info)),
        "",
        Some(record),
    );
    core.send_mail_for(
        mail::Message {
            to: record.email().to_string(),
            subject,
            html,
        },
        "authAlert",
        Some(record),
    );
}

/// A verification, password reset or email change token of the record (with its
/// collection's duration); `new_email` is for email changes.
pub(crate) fn record_token(
    core: &Core,
    record: &AuthRecord,
    kind: TokenType,
    new_email: Option<&str>,
) -> String {
    let options = record.collection.auth_options().expect("auth collection");
    let duration = match kind {
        TokenType::Verification => options.verification_token.duration,
        TokenType::PasswordReset => options.password_reset_token.duration,
        TokenType::EmailChange => options.email_change_token.duration,
        TokenType::File => options.file_token.duration,
        TokenType::Auth => return record.issue_auth_token(core, None, true),
    };
    let claims = match kind {
        TokenType::File => Map::new(),
        _ => email_claims(record, new_email),
    };
    record.issue(core, kind, claims, duration)
}

/// The `SET` assignments, after the others, that move the collection's `onUpdate` autodate fields
/// (`updated`) to now when one of `visible` changes: each a column and the SQL it is set to.
/// The secret columns (the password, the token key) aren't shown, so changing only those leaves
/// the record as it is seen, and its `updated`, alone.
pub(super) fn touch(c: &Collection, visible: &[(&str, &str)]) -> String {
    if visible.is_empty() {
        return String::new();
    }
    let changed = visible
        .iter()
        .map(|(column, value)| format!("{} IS DISTINCT FROM {value}", quote_ident(column)))
        .collect::<Vec<_>>()
        .join(" OR ");
    c.fields
        .iter()
        .filter(
            |f| matches!(&f.kind, crate::collections::model::FieldKind::Autodate(o) if o.on_update),
        )
        .map(|f| {
            let column = quote_ident(&f.name);
            format!(", {column} = CASE WHEN {changed} THEN now() ELSE {column} END")
        })
        .collect()
}

pub(super) fn new_token_key() -> String {
    crate::ids::generate_from_pattern("[a-zA-Z0-9]{50}").expect("valid pattern")
}

// ---------------------------------------------------------------------------
// sign in

/// `POST /api/collections/{collection}/auth-with-password`
pub async fn auth_with_password(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let identity = body_str(&body, "identity").trim().to_string();
    let password = body_str(&body, "password").to_string();
    if identity.is_empty() || password.is_empty() {
        // which ones are missing, as PocketBase answers
        let mut errors = Errors::new();
        for (name, value) in [("identity", &identity), ("password", &password)] {
            if value.is_empty() {
                errors.add(name, "validation_required", "Cannot be blank.");
            }
        }
        return Err(ApiError::invalid_data(
            "An error occurred while validating the submitted data.",
            &errors,
        ));
    }

    let c = auth_collection(&core, &collection)?;
    let options = c.auth_options().expect("auth collection");
    if !options.password_auth.enabled {
        return Err(ApiError::forbidden(
            "The collection is not configured to allow password authentication.",
        ));
    }
    let ip = ctx.client.ip(&core.settings().trusted_proxy);
    let requested_field = body_str(&body, "identityField");
    let fields: Vec<&String> = if requested_field.is_empty() {
        options.password_auth.identity_fields.iter().collect()
    } else {
        match options
            .password_auth
            .identity_fields
            .iter()
            .find(|f| f.eq_ignore_ascii_case(requested_field))
        {
            Some(f) => vec![f],
            None => return Err(ApiError::bad_request("Invalid identity field.")),
        }
    };

    let client = core.db().get().await?;
    let mut found = None;
    for name in fields {
        let Some(field) = c.field(name) else { continue };
        let column = format!("{ALIAS}.{}", quote_ident(&field.name));
        // (a unique index with COLLATE NOCASE makes the identity case-insensitive, as in
        // PocketBase, when it holds every account that can sign in with it: with a condition
        // such as `verified = TRUE`, "Ada" and "ada" can be two accounts)
        let nocase = c
            .indexes
            .iter()
            .filter_map(|raw| Index::parse(raw).ok())
            .any(|i| {
                i.unique_on(&field.name).is_some_and(|item| item.nocase)
                    && i.covers_non_empty(&field.name)
            });
        let condition = if field.name == FIELD_EMAIL {
            format!("{} = {}", email_key(&column), email_key("$1::text"))
        } else if nocase {
            format!("lower({column}) = lower($1::text)")
        } else {
            format!("{column} = $1::text")
        };
        if let Some(values) = store::find_by(&client, &c, &condition, &identity).await? {
            found = Some(values);
            break;
        }
    }
    drop(client);

    // too many failures from here for this account (security.loginLockout): counted by the
    // account itself when it exists, so its email and its username share one count
    let lockout_identity = match &found {
        Some(values) => crate::guard::account_identity(
            values.get("id").and_then(Value::as_str).unwrap_or_default(),
        ),
        None => crate::guard::typed_identity(&identity),
    };
    crate::guard::check_lockout(&core, &c.id, &lockout_identity, ip).await?;

    let ctx = ctx.in_context(RequestContext::Password).with_body(&body);
    let record = found.map(|values| AuthRecord {
        collection: c.clone(),
        values,
        refreshable: true,
    });
    let e = ctx.event(
        &core,
        &c,
        record,
        auth_hooks::data([
            ("identity", Value::String(identity)),
            ("identityField", Value::String(requested_field.to_string())),
            ("password", Value::String(password)),
        ]),
    );
    auth_hooks::run(
        |h| &h.on_record_auth_with_password_request,
        e,
        move |e| async move {
            // compare against something even when nothing matched, so timing doesn't
            // reveal it
            // (an account without a password too, whose answer must not come sooner)
            let hash = e
                .record
                .as_ref()
                .map(|r| r.str(FIELD_PASSWORD).to_string())
                .filter(|hash| !hash.is_empty())
                .unwrap_or_else(|| dummy_hash(&e.collection));
            // (a busy server ends the request here: a password that wasn't checked isn't
            // counted as a wrong one)
            let password = e.str("password").to_string();
            let valid = if e.collection.is_superusers() {
                crate::passwords::verify_superuser(password, hash).await?
            } else {
                values::verify_password(password, hash).await?
            };
            let failed = || ApiError::bad_request("Failed to authenticate.");
            crate::guard::record_sign_in(&e.core, &e.collection.id, &lockout_identity, ip, !valid)
                .await;
            let Some(record) = e.record.clone().filter(|_| valid) else {
                return Err(failed());
            };
            if !auth_rule_allows(&e.core, &record, &ctx).await? {
                return Err(failed());
            }
            rehash_in_background(
                &e.core,
                &e.collection,
                record.id(),
                e.str("password"),
                record.str(FIELD_PASSWORD).to_string(),
            );
            let token = record.issue_auth_token(&e.core, None, true);
            let response =
                auth_hooks::respond(&e.core, record, token, METHOD_PASSWORD, None, ctx).await?;
            Ok(with_response(e, response))
        },
    )
    .await
}

/// Sets the event's response (for actions that end with another hooked response).
pub(super) fn with_response(mut e: AuthRequestEvent, response: Response) -> AuthRequestEvent {
    e.response = Some(response);
    e
}

/// `POST /api/collections/{collection}/auth-refresh`
pub async fn auth_refresh(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let record = ctx
        .auth
        .any_record()
        .cloned()
        .filter(|r| r.collection.id == c.id)
        .ok_or_else(|| {
            ApiError::unauthorized("The request requires valid record authorization token.")
        })?;
    if !record.refreshable {
        return Err(ApiError::forbidden(
            "The current auth token is not refreshable.",
        ));
    }

    let e = ctx.event(&core, &c, Some(record), Map::new());
    auth_hooks::run(
        |h| &h.on_record_auth_refresh_request,
        e,
        move |e| async move {
            let record = auth_hooks::record_of(&e)?;
            if !auth_rule_allows(&e.core, &record, &ctx).await? {
                return Err(ApiError::forbidden(
                    "The authenticated record is not allowed to sign in.",
                ));
            }
            let token = record.issue_auth_token(&e.core, None, true);
            let response = auth_hooks::respond(&e.core, record, token, "", None, ctx).await?;
            Ok(with_response(e, response))
        },
    )
    .await
}

/// `GET /api/collections/{collection}/auth-methods`
pub async fn auth_methods(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let o = c.auth_options().expect("auth collection");
    let providers: Vec<Value> = if o.oauth2.enabled {
        o.oauth2
            .providers
            .iter()
            .filter_map(crate::oauth2::Provider::new)
            .map(|p| p.auth_method())
            .collect()
    } else {
        vec![]
    };
    let duration = |enabled: bool, duration: i64| if enabled { duration } else { 0 };
    // the pre-0.23 SDKs read these, and PocketBase still sends them
    let identity = |field: &str| {
        o.password_auth.enabled && o.password_auth.identity_fields.iter().any(|f| f == field)
    };
    let legacy_providers: Vec<Value> = providers
        .iter()
        .cloned()
        .map(|mut p| {
            p["logo"] = json!("");
            p
        })
        .collect();
    Ok(Json(json!({
        "password": {
            "enabled": o.password_auth.enabled,
            "identityFields": o.password_auth.identity_fields,
        },
        "oauth2": { "enabled": o.oauth2.enabled, "providers": providers },
        "mfa": { "enabled": o.mfa.enabled, "duration": duration(o.mfa.enabled, o.mfa.duration) },
        "otp": { "enabled": o.otp.enabled, "duration": duration(o.otp.enabled, o.otp.duration) },
        "authProviders": legacy_providers,
        "usernamePassword": identity("username"),
        "emailPassword": identity("email"),
    })))
}

/// `POST /api/collections/{collection}/impersonate/{id}` (superusers): a non-refreshable
/// auth token for any record, optionally with a custom `duration` in seconds.
pub async fn impersonate(
    State(app): State<Arc<App>>,
    Path((collection, id)): Path<(String, String)>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    ctx.auth.require_superuser()?;
    let c = auth_collection(&core, &collection)?;
    // a token for a superuser, made with an API key, would outlive the key and its limits
    if c.is_superusers() && ctx.auth.credential.api_key.is_some() {
        return Err(ApiError::forbidden(
            "An API key can't impersonate a superuser.",
        ));
    }
    // (the guard decides this first from the path; checked here too, where the token is made)
    if let Some(role) = ctx.auth.role {
        let allowed = role == crate::roles::Role::Owner
            || (role >= crate::roles::Role::Admin && !c.is_superusers());
        if !allowed {
            return Err(ApiError::forbidden(format!(
                "Your role ({}) doesn't allow this.",
                role.as_str()
            )));
        }
    }
    // (refused rather than ignored: the token would last longer than was asked for)
    let duration = match body.get("duration") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(0) => None,
            Some(d) if (1..=365 * 86_400).contains(&d) => Some(d),
            _ => return Err(ApiError::bad_request("Invalid duration.")),
        },
    };
    let client = core.db().get().await?;
    let values = store::find_by_id(&client, &c, &id)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let record = AuthRecord {
        collection: c,
        values,
        refreshable: false,
    };
    let token = record.issue_auth_token(&core, duration, false);
    let ctx = ctx.with_body(&body);
    auth_hooks::respond(&core, record, token, "", None, ctx).await
}

// ---------------------------------------------------------------------------
// email verification

/// `POST /api/collections/{collection}/request-verification`
pub async fn request_verification(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let email = body_str(&body, "email");
    if email.trim().is_empty() {
        return Err(blank("email"));
    }
    let Some(record) = find_by_email(&core, &c, email).await? else {
        return Ok(no_content());
    };
    let ctx = ctx.with_body(&body);
    let e = ctx.event(&core, &c, Some(record), Map::new());
    auth_hooks::run(
        |h| &h.on_record_request_verification_request,
        e,
        |mut e| async move {
            let record = auth_hooks::record_of(&e)?;
            let verified = record
                .values
                .get(FIELD_VERIFIED)
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !verified {
                send_in_background(&e.core, record, "verification", send_verification);
            }
            e.response = Some(no_content());
            Ok(e)
        },
    )
    .await
}

/// `{"email"}` (and `"newEmail"`) claims of a token sent by email.
fn email_claims(record: &AuthRecord, new_email: Option<&str>) -> Map<String, Value> {
    let mut claims = Map::new();
    claims.insert("email".into(), Value::String(record.email().to_string()));
    if let Some(new_email) = new_email {
        claims.insert("newEmail".into(), Value::String(new_email.to_string()));
    }
    claims
}

fn blank(key: &str) -> ApiError {
    let mut errors = Errors::new();
    errors.add(key, "validation_required", "Cannot be blank.");
    ApiError::invalid_data(
        "An error occurred while validating the submitted data.",
        &errors,
    )
}

/// The validation code for a confirm request's token that didn't check out (as PocketBase's).
fn token_code(token: &str) -> &'static str {
    if token.is_empty() {
        "validation_required"
    } else {
        "validation_invalid_token"
    }
}

/// The answer to a confirm request whose token didn't check out.
fn invalid_token(token: &str) -> ApiError {
    let mut errors = Errors::new();
    let message = if token.is_empty() {
        "Cannot be blank."
    } else {
        "Invalid or expired token."
    };
    errors.add("token", token_code(token), message);
    ApiError::invalid_data(
        "An error occurred while validating the submitted data.",
        &errors,
    )
}

/// `POST /api/collections/{collection}/confirm-verification`
pub async fn confirm_verification(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let invalid = || invalid_token(body_str(&body, "token"));

    let (record, claims) =
        try_verify_record_token(&core, body_str(&body, "token"), TokenType::Verification)
            .await?
            .filter(|(r, _)| r.collection.id == c.id)
            .ok_or_else(invalid)?;
    let claimed = claims
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !claimed.eq_ignore_ascii_case(record.email()) {
        return Err(invalid());
    }

    let ctx = ctx.with_body(&body);
    let e = ctx.event(&core, &c, Some(record), Map::new());
    auth_hooks::run(
        |h| &h.on_record_confirm_verification_request,
        e,
        |mut e| async move {
            let record = auth_hooks::record_of(&e)?;
            // a password that is switched off now may be switched on later
            let options = e.collection.auth_options().expect("auth collection");
            let unknown = match options.password_auth.enabled {
                true => None,
                false => Some(unknown_password(&e.collection)),
            };
            let (c, id) = (&e.collection, record.id());
            RecordWrite::without_failure_report(&e.core)
                .run_then(
                    move |tx, _, _| {
                        Box::pin(async move {
                            let unlinked = before_verifying(tx, c, id, None).await?;
                            if let Some(hash) = unknown
                                && lock_unverified(tx, c, id).await?
                            {
                                replace_password(tx, c, id, &hash).await?;
                            }
                            tx.execute(
                                &format!(
                                    "UPDATE {} SET {} = TRUE{} WHERE id = $1::text",
                                    table_ref(&c.name),
                                    quote_ident(FIELD_VERIFIED),
                                    touch(c, &[(FIELD_VERIFIED, "TRUE")])
                                ),
                                &[&id],
                            )
                            .await?;
                            Ok(unlinked)
                        })
                    },
                    |unlinked, ledger| account_written(ledger, c, unlinked.is_some()),
                )
                .await?;
            e.response = Some(no_content());
            Ok(e)
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// password reset

/// `POST /api/collections/{collection}/request-password-reset`
pub async fn request_password_reset(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let email = body_str(&body, "email");
    if email.trim().is_empty() {
        return Err(blank("email"));
    }
    let Some(record) = find_by_email(&core, &c, email).await? else {
        return Ok(no_content());
    };
    let ctx = ctx.with_body(&body);
    let e = ctx.event(&core, &c, Some(record), Map::new());
    auth_hooks::run(
        |h| &h.on_record_request_password_reset_request,
        e,
        |mut e| async move {
            let record = auth_hooks::record_of(&e)?;
            send_in_background(&e.core, record, "passwordReset", send_password_reset);
            e.response = Some(no_content());
            Ok(e)
        },
    )
    .await
}

/// `POST /api/collections/{collection}/confirm-password-reset`
pub async fn confirm_password_reset(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let password = body_str(&body, "password").to_string();

    let mut errors = Errors::new();
    let field = c
        .field(FIELD_PASSWORD)
        .expect("auth collections have a password field");
    if password.is_empty() {
        errors.add("password", "validation_required", "Cannot be blank.");
    } else if let Err(message) = values::check_password(field, &password) {
        errors.invalid("password", message);
    }
    if body_str(&body, "passwordConfirm") != password {
        errors.invalid("passwordConfirm", "Values don't match.");
    }
    let token_result =
        try_verify_record_token(&core, body_str(&body, "token"), TokenType::PasswordReset)
            .await?
            .filter(|(r, _)| r.collection.id == c.id)
            .filter(|(r, claims)| {
                claims
                    .get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case(r.email()))
            });
    if token_result.is_none() {
        errors.add(
            "token",
            token_code(body_str(&body, "token")),
            "Invalid or expired token.",
        );
    }
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(
            "Failed to reset the password.",
            &errors,
        ));
    }
    let (record, _) = token_result.expect("checked above");

    let ctx = ctx.with_body(&body);
    let e = ctx.event(&core, &c, Some(record), Map::new());
    auth_hooks::run(
        |h| &h.on_record_confirm_password_reset_request,
        e,
        move |mut e| async move {
            let record = auth_hooks::record_of(&e)?;
            let field = e
                .collection
                .field(FIELD_PASSWORD)
                .expect("auth collections have a password field");
            let hash = values::hash_password(field, password)
                .await
                .map_err(ApiError::internal)?;
            let (c, id, hash) = (&e.collection, record.id(), &hash);
            RecordWrite::without_failure_report(&e.core)
                .run_then(
                    move |tx, _, _| {
                        Box::pin(async move {
                            let unlinked = before_verifying(tx, c, id, None).await?;
                            // a new token key signs out every session and makes the reset
                            // token single-use; receiving the email also proves ownership of
                            // the address
                            tx.execute(
                                &format!(
                                    "UPDATE {} SET {} = $2::text, {} = $3::text, {} = TRUE{} WHERE id = $1::text",
                                    table_ref(&c.name),
                                    quote_ident(FIELD_PASSWORD),
                                    quote_ident(FIELD_TOKEN_KEY),
                                    quote_ident(FIELD_VERIFIED),
                                    touch(c, &[(FIELD_VERIFIED, "TRUE")])
                                ),
                                &[&id, hash, &new_token_key()],
                            )
                            .await?;
                            Ok(unlinked)
                        })
                    },
                    |unlinked, ledger| account_written(ledger, c, unlinked.is_some()),
                )
                .await?;
            e.response = Some(no_content());
            Ok(e)
        },
    )
    .await
}

// ---------------------------------------------------------------------------
// signing out everywhere

/// `POST /api/collections/{collection}/records/{id}/revoke-tokens`: gives the record a new
/// token key, which invalidates every token it has (sessions, file tokens, pending reset and
/// verification links) on every instance at once. The record itself, or a superuser, may ask
/// (only an owner for a superuser other than themselves). Tokens are stateless, so this is
/// what "sign out everywhere" means; a client signs out of one device by discarding its token.
pub async fn revoke_tokens(
    State(app): State<Arc<App>>,
    Path((collection, id)): Path<(String, String)>,
    auth: crate::auth::RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    if !auth.is_record(&c.id, &id) {
        if auth.record.is_none() && !auth.is_superuser() {
            return Err(ApiError::unauthorized(
                "The request requires valid record authorization token.",
            ));
        }
        if !auth.is_superuser() || (c.is_superusers() && auth.role.is_some()) {
            return Err(ApiError::forbidden(
                "Only the record itself and superusers can revoke its tokens (superusers' only by an owner).",
            ));
        }
    }
    let client = core.db().get().await?;
    let updated = client
        .execute(
            &format!(
                "UPDATE {} SET {} = $2::text WHERE id = $1::text",
                table_ref(&c.name),
                quote_ident(FIELD_TOKEN_KEY)
            ),
            &[&id, &new_token_key()],
        )
        .await?;
    if updated == 0 {
        return Err(ApiError::not_found());
    }
    Ok(no_content())
}

// ---------------------------------------------------------------------------
// email change

/// `POST /api/collections/{collection}/request-email-change` (the record itself)
pub async fn request_email_change(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let record = ctx
        .auth
        .any_record()
        .cloned()
        .filter(|r| r.collection.id == c.id)
        .ok_or_else(|| {
            ApiError::unauthorized("The request requires valid record authorization token.")
        })?;

    let new_email = body_str(&body, "newEmail").trim().to_string();
    let mut errors = Errors::new();
    let field = c
        .field(FIELD_EMAIL)
        .expect("auth collections have an email field");
    if new_email.is_empty() {
        errors.add("newEmail", "validation_required", "Cannot be blank.");
    } else if let Err(message) = values::check_value(field, &Value::String(new_email.clone())) {
        errors.invalid("newEmail", message);
    } else if find_by_email(&core, &c, &new_email).await?.is_some() {
        errors.invalid("newEmail", "Invalid or already in use email address.");
    }
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(
            "Failed to request the email change.",
            &errors,
        ));
    }

    let ctx = ctx.with_body(&body);
    let e = ctx.event(
        &core,
        &c,
        Some(record),
        auth_hooks::data([("newEmail", Value::String(new_email))]),
    );
    auth_hooks::run(
        |h| &h.on_record_request_email_change_request,
        e,
        |mut e| async move {
            let record = auth_hooks::record_of(&e)?;
            if mail_allowed(&e.core, &record, "emailChange").await {
                send_email_change(&e.core, &record, e.str("newEmail"));
            }
            e.response = Some(no_content());
            Ok(e)
        },
    )
    .await
}

/// `POST /api/collections/{collection}/confirm-email-change`
pub async fn confirm_email_change(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let mut errors = Errors::new();

    let token_result =
        try_verify_record_token(&core, body_str(&body, "token"), TokenType::EmailChange)
            .await?
            .filter(|(r, _)| r.collection.id == c.id)
            .filter(|(r, claims)| {
                claims
                    .get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case(r.email()))
            });
    let Some((record, claims)) = token_result else {
        errors.add(
            "token",
            token_code(body_str(&body, "token")),
            "Invalid or expired token.",
        );
        return Err(ApiError::invalid_data(
            "Failed to confirm the email change.",
            &errors,
        ));
    };
    // the account's password, guessed here as at sign-in: counted the same way
    let ip = ctx.client.ip(&core.settings().trusted_proxy);
    let lockout_identity = crate::guard::account_identity(record.id());
    crate::guard::check_lockout(&core, &c.id, &lockout_identity, ip).await?;
    let hash = record.str(FIELD_PASSWORD).to_string();
    let valid = values::verify_password(body_str(&body, "password").to_string(), hash).await?;
    crate::guard::record_sign_in(&core, &c.id, &lockout_identity, ip, !valid).await;
    if !valid {
        errors.invalid("password", "Invalid account password.");
        return Err(ApiError::invalid_data(
            "Failed to confirm the email change.",
            &errors,
        ));
    }
    let new_email = claims
        .get("newEmail")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let ctx = ctx.with_body(&body);
    let e = ctx.event(
        &core,
        &c,
        Some(record),
        auth_hooks::data([("newEmail", Value::String(new_email))]),
    );
    auth_hooks::run(
        |h| &h.on_record_confirm_email_change_request,
        e,
        |mut e| async move {
            let record = auth_hooks::record_of(&e)?;
            let (c, id, new_email) = (&e.collection, record.id(), e.str("newEmail"));
            RecordWrite::without_failure_report(&e.core)
                .run_then(
                    move |tx, _, _| {
                        Box::pin(async move {
                            let unlinked = before_verifying(tx, c, id, None).await?;
                            let result = tx
                                .execute(
                                    &format!(
                                        "UPDATE {} SET {} = $2::text, {} = $3::text, {} = TRUE{} WHERE id = $1::text",
                                        table_ref(&c.name),
                                        quote_ident(FIELD_EMAIL),
                                        quote_ident(FIELD_TOKEN_KEY),
                                        quote_ident(FIELD_VERIFIED),
                                        touch(
                                            c,
                                            &[(FIELD_EMAIL, "$2::text"), (FIELD_VERIFIED, "TRUE")]
                                        )
                                    ),
                                    &[&id, &new_email, &new_token_key()],
                                )
                                .await;
                            if let Err(err) = result {
                                if err.as_db_error().map(|d| d.code())
                                    == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
                                {
                                    let mut errors = Errors::new();
                                    errors.invalid(
                                        "token",
                                        "The new email address is already in use.",
                                    );
                                    return Err(ApiError::invalid_data(
                                        "Failed to confirm the email change.",
                                        &errors,
                                    ));
                                }
                                return Err(ApiError::from(err));
                            }
                            Ok(unlinked)
                        })
                    },
                    |unlinked, ledger| account_written(ledger, c, unlinked.is_some()),
                )
                .await?;
            e.response = Some(no_content());
            Ok(e)
        },
    )
    .await
}
