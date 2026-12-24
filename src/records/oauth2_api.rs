//! OAuth2 sign-in (`auth-with-oauth2`), the redirect endpoint used by the SDKs' popup
//! flow (`/api/oauth2-redirect`) and the accounts linked to a record, compatible with
//! PocketBase.
//!
//! The provider's account is linked to a record in the `_externalAuths` collection. Without a
//! link, the signed-in record (if any) is linked, else the record with the provider's
//! verified email, else a new record is created (subject to the collection's create
//! rule).

use std::collections::HashMap;
use std::sync::Arc;

use crate::extract::Query;
use axum::extract::{Form, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::{Json, extract};
use bytes::Bytes;
use deadpool_postgres::{GenericClient, Transaction};
use serde_json::{Map, Value, json};

use super::access::drop_hidden_input;
use super::api;
use super::auth_api::{
    METHOD_OAUTH2, auth_collection, auth_rule_allows, body_str, find_by_email, new_token_key,
    with_response,
};
use super::auth_hooks::{self, Ctx};
use super::files::{RecordBody, Upload};
use super::store;
use super::unit::{self, RecordWrite};
use super::values::{self, Values};
use crate::app::App;
use crate::auth::{AuthRecord, RequestAuth};
use crate::collections::model::{
    Collection, FIELD_EMAIL, FIELD_PASSWORD, FIELD_TOKEN_KEY, FIELD_VERIFIED, FieldKind,
};
use crate::collections::schema::table_ref;
use crate::collections::system::{EXTERNAL_AUTHS_COLLECTION_ID, EXTERNAL_AUTHS_TABLE};
use crate::core::Core;
use crate::datetime;
use crate::error::ApiError;
use crate::extract::JsonObject;
use crate::filter::{RequestContext, quote_ident};
use crate::ledger::Ledger;
use crate::oauth2::{AuthUser, Provider};
use crate::validation::Errors;
use crate::{ids, realtime};

fn str_of<'a>(values: &'a Values, key: &str) -> &'a str {
    values.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `POST /api/collections/{collection}/auth-with-oauth2`
#[allow(clippy::too_many_arguments)]
pub async fn auth_with_oauth2(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    let options = c.auth_options().expect("auth collection");
    if !options.oauth2.enabled {
        return Err(ApiError::forbidden(
            "The collection is not configured to allow OAuth2 authentication.",
        ));
    }

    let provider_name = body_str(&body, "provider");
    let code = body_str(&body, "code");
    let verifier = body_str(&body, "codeVerifier");
    let redirect_url = match body_str(&body, "redirectURL") {
        "" => body_str(&body, "redirectUrl"),
        url => url,
    };
    let mut errors = Errors::new();
    for (key, value) in [
        ("provider", provider_name),
        ("code", code),
        ("redirectURL", redirect_url),
    ] {
        if value.is_empty() {
            errors.add(key, "validation_required", "Cannot be blank.");
        }
    }
    let provider = options
        .oauth2
        .providers
        .iter()
        .find(|p| p.name == provider_name)
        .and_then(Provider::new);
    if provider.is_none() && !provider_name.is_empty() {
        errors.invalid(
            "provider",
            format!("Provider with name {provider_name:?} is missing or is not enabled."),
        );
    }
    let mut create_data = match body.get("createData") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(data)) => data.clone(),
        Some(_) => {
            errors.invalid("createData", "Must be an object.");
            Map::new()
        }
    };
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(
            "An error occurred while validating the submitted data.",
            &errors,
        ));
    }
    let provider = provider.expect("checked above");
    // the client's own input only: what hooks and the provider add is the server's to set
    if !ctx.auth.is_superuser() {
        drop_hidden_input(&c, &mut create_data, &mut Vec::new());
    }

    let token = provider
        .exchange(code, verifier, redirect_url)
        .await
        .map_err(|e| {
            report_refused_address(&provider.name, &e);
            tracing::debug!(provider = %provider.name, error = %format!("{e:#}"), "OAuth2 code exchange failed");
            ApiError::bad_request("Failed to fetch OAuth2 token.")
        })?;
    let mut user = provider.user(&token).await.map_err(|e| {
        report_refused_address(&provider.name, &e);
        tracing::debug!(provider = %provider.name, error = %format!("{e:#}"), "fetching the OAuth2 user failed");
        ApiError::bad_request("Failed to fetch OAuth2 user.")
    })?;
    if provider.is_apple() && user.name.is_empty() {
        user.name = take_redirect_name(&core, code).await.unwrap_or_default();
    }

    // the linked record, else the signed-in one, else the one with the same email
    let client = core.db().get().await?;
    let mut found = None;
    let mut linked_to = None;
    if let Some(row) = client
        .query_opt(
            &format!(
                r#"SELECT "recordRef" FROM {EXTERNAL_AUTHS_TABLE}
                   WHERE "collectionRef" = $1 AND provider = $2 AND "providerId" = $3"#
            ),
            &[&c.id, &provider.name, &user.id],
        )
        .await?
    {
        let record_id: String = row.get(0);
        found = store::find_by_id(&client, &c, &record_id).await?;
        if found.is_some() {
            linked_to = Some(record_id);
        }
    }
    drop(client);
    let signed_in = ctx
        .auth
        .any_record()
        .cloned()
        .filter(|r| r.collection.id == c.id);
    if found.is_none() {
        if let Some(record) = &signed_in {
            found = Some(record.values.clone());
        } else if !user.email.is_empty() {
            found = find_by_email(&core, &c, &user.email)
                .await?
                .map(|r| r.values);
        }
    }

    let is_new = found.is_none();
    let ctx = ctx.in_context(RequestContext::OAuth2).with_body(&body);
    let e = ctx.event(
        &core,
        &c,
        found.map(|values| AuthRecord {
            collection: c.clone(),
            values,
            refreshable: true,
        }),
        auth_hooks::data([
            ("providerName", Value::String(provider.name.clone())),
            ("oauth2User", user.to_json()),
            ("createData", Value::Object(create_data)),
            ("isNewRecord", Value::Bool(is_new)),
        ]),
    );
    auth_hooks::run(
        |h| &h.on_record_auth_with_oauth2_request,
        e,
        move |e| async move {
            let user = AuthUser::from_json(&e.data["oauth2User"]);
            let create_data = match &e.data["createData"] {
                Value::Object(data) => data.clone(),
                _ => Map::new(),
            };
            let (core, c) = (e.core.clone(), e.collection.clone());
            let is_new_record = e.record.is_none();
            let (values, session) = match e.record.clone() {
                Some(record) => {
                    // the key of the session asking, when it is this record's
                    let session = signed_in
                        .as_ref()
                        .filter(|r| r.id() == record.id())
                        .map(|r| r.token_key().to_string());
                    let keep = (provider.name.as_str(), user.id.as_str());
                    update_existing(&core, &c, record.values, &user, session, keep).await?
                }
                None => {
                    let values = create(&app, &core, &c, &provider, create_data, &user).await?;
                    (values, None)
                }
            };
            let record_id = str_of(&values, "id").to_string();
            if linked_to.as_deref() != Some(record_id.as_str()) {
                let session = session.as_deref();
                if let Err(err) = link(&core, &c, &provider, &user, &record_id, session).await {
                    // a record made for this sign-in must not outlive its failure (two
                    // sign-ins of the same new account racing: the loser's record is removed)
                    if is_new_record {
                        if let Ok(client) = core.db().get().await {
                            let _ = client
                                .execute(
                                    &format!(
                                        "DELETE FROM {} WHERE id = $1::text",
                                        table_ref(&c.name)
                                    ),
                                    &[&record_id],
                                )
                                .await;
                        }
                    }
                    return Err(err);
                }
            }

            let record = AuthRecord {
                collection: c,
                values,
                refreshable: true,
            };
            if !auth_rule_allows(&core, &record, &ctx).await? {
                return Err(ApiError::forbidden(
                    "The request doesn't satisfy the collection requirements to authenticate.",
                ));
            }
            let is_new = e.data["isNewRecord"].as_bool().unwrap_or(false);
            let token = record.issue_auth_token(&core, None, true);
            let response = auth_hooks::respond(
                &core,
                record,
                token,
                METHOD_OAUTH2,
                Some(user.meta(is_new)),
                ctx,
            )
            .await?;
            Ok(with_response(e, response))
        },
    )
    .await
}

/// Removes the provider accounts linked to an auth record, all but `keep` (a provider and the
/// account's id there). Returns whether there were any.
pub(crate) async fn remove_links(
    client: &impl GenericClient,
    c: &Collection,
    record_id: &str,
    keep: Option<(&str, &str)>,
) -> Result<bool, tokio_postgres::Error> {
    let (provider, provider_id) = keep.unzip();
    let removed = client
        .execute(
            &format!(
                r#"DELETE FROM {EXTERNAL_AUTHS_TABLE}
                   WHERE "collectionRef" = $1 AND "recordRef" = $2
                     AND (provider = $3::text AND "providerId" = $4::text) IS NOT TRUE"#
            ),
            &[&c.id, &record_id, &provider, &provider_id],
        )
        .await?;
    Ok(removed > 0)
}

/// To run in the transaction that marks an auth record verified, before it does. Whoever
/// linked a provider account while the record was unverified may not own its email, so those
/// links are removed (all but `keep`) and, if there were any, the record is signed out
/// everywhere, as PocketBase does. Returns the record's new token key in that case.
pub(super) async fn before_verifying(
    tx: &Transaction<'_>,
    c: &Collection,
    record_id: &str,
    keep: Option<(&str, &str)>,
) -> Result<Option<String>, ApiError> {
    let unverified = lock_unverified(tx, c, record_id).await?;
    if !unverified || !remove_links(tx, c, record_id, keep).await? {
        return Ok(None);
    }
    Ok(Some(rotate_token_key(tx, c, record_id).await?))
}

/// Gives an auth record a new token key, which signs it out everywhere. Returns the key.
pub(super) async fn rotate_token_key(
    tx: &Transaction<'_>,
    c: &Collection,
    record_id: &str,
) -> Result<String, ApiError> {
    let token_key = new_token_key();
    tx.execute(
        &format!(
            "UPDATE {} SET {} = $2::text WHERE id = $1::text",
            table_ref(&c.name),
            quote_ident(FIELD_TOKEN_KEY)
        ),
        &[&record_id, &token_key],
    )
    .await?;
    Ok(token_key)
}

/// Locks the record's row for the transaction and returns whether it is still unverified.
pub(super) async fn lock_unverified(
    tx: &Transaction<'_>,
    c: &Collection,
    record_id: &str,
) -> Result<bool, ApiError> {
    let row = tx
        .query_opt(
            &format!(
                "SELECT 1 FROM {} WHERE id = $1::text AND {} IS NOT TRUE FOR UPDATE",
                table_ref(&c.name),
                quote_ident(FIELD_VERIFIED)
            ),
            &[&record_id],
        )
        .await?;
    Ok(row.is_some())
}

/// Locks the record's row and requires `session` to still be its token key. The request's
/// session was checked when it arrived, and the account may have been recovered since: nothing
/// lasting may be done for it then.
async fn require_session(
    tx: &Transaction<'_>,
    c: &Collection,
    record_id: &str,
    session: &str,
) -> Result<(), ApiError> {
    let row = tx
        .query_opt(
            &format!(
                "SELECT {} FROM {} WHERE id = $1::text FOR UPDATE",
                quote_ident(FIELD_TOKEN_KEY),
                table_ref(&c.name)
            ),
            &[&record_id],
        )
        .await?;
    if row.map(|r| r.get::<_, String>(0)).as_deref() != Some(session) {
        return Err(ApiError::unauthorized(
            "The request requires valid record authorization token.",
        ));
    }
    Ok(())
}

/// Notes that a write changed an account record, and dropped its provider links if `unlinked`.
pub(super) fn account_written(ledger: &mut Ledger, c: &Collection, unlinked: bool) {
    ledger.wrote_to(&c.id);
    if unlinked {
        ledger.wrote_to(EXTERNAL_AUTHS_COLLECTION_ID);
    }
}

/// Links the provider's account to the record; fails when it's linked to another one.
async fn link(
    core: &Arc<Core>,
    c: &Collection,
    provider: &Provider,
    user: &AuthUser,
    record_id: &str,
    session: Option<&str>,
) -> Result<(), ApiError> {
    RecordWrite::without_failure_report(core)
        .run(move |tx, _, _| {
            Box::pin(async move {
                if let Some(session) = session {
                    require_session(tx, c, record_id, session).await?;
                }
                tx.execute(
                    &format!(
                        r#"INSERT INTO {EXTERNAL_AUTHS_TABLE}
                                   (id, "collectionRef", "recordRef", provider, "providerId", created, updated)
                               VALUES ($1, $2, $3, $4, $5, now(), now()) ON CONFLICT DO NOTHING"#
                    ),
                    &[
                        &ids::random_id(ids::DEFAULT_ID_LENGTH),
                        &c.id,
                        &record_id,
                        &provider.name,
                        &user.id,
                    ],
                )
                .await?;
                let owner: Option<String> = tx
                    .query_opt(
                        &format!(
                            r#"SELECT "recordRef" FROM {EXTERNAL_AUTHS_TABLE}
                               WHERE "collectionRef" = $1 AND provider = $2 AND "providerId" = $3"#
                        ),
                        &[&c.id, &provider.name, &user.id],
                    )
                    .await?
                    .map(|row| row.get(0));
                if owner.as_deref() != Some(record_id) {
                    return Err(ApiError::bad_request(format!(
                        "The record is already linked to another {} account.",
                        provider.display_name
                    )));
                }
                Ok(())
            })
        })
        .await
}

/// Says in the log, where an operator sees it, that a provider wasn't called because of where
/// it is: the answer to the client only says that the sign-in failed.
fn report_refused_address(provider: &str, error: &anyhow::Error) {
    let error = format!("{error:#}");
    if error.contains("server.oauth2_allow_hosts") || error.contains("metadata-service") {
        tracing::warn!(provider, %error, "an OAuth2 provider's address was refused");
    }
}

/// Updates an existing record signing in with a provider. An unverified record with the
/// provider's (verified) email may have been created by someone who doesn't own the
/// address, so its password and sessions are reset before it's marked verified.
async fn update_existing(
    core: &Arc<Core>,
    c: &Collection,
    values: Values,
    user: &AuthUser,
    mut session: Option<String>,
    signing_in_with: (&str, &str),
) -> Result<(Values, Option<String>), ApiError> {
    let id = str_of(&values, "id").to_string();
    let email = str_of(&values, FIELD_EMAIL).to_string();
    let verified = values
        .get(FIELD_VERIFIED)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut sets: Vec<(&str, Value)> = Vec::new();

    if !user.email.is_empty() && !verified && email.eq_ignore_ascii_case(&user.email) {
        if session.is_none() {
            let field = c
                .field(FIELD_PASSWORD)
                .expect("auth collections have a password");
            let hash = values::hash_password(field, ids::random_secret(24))
                .await
                .map_err(ApiError::internal)?;
            sets.push((FIELD_PASSWORD, Value::String(hash)));
            sets.push((FIELD_TOKEN_KEY, Value::String(new_token_key())));
        }
        sets.push((FIELD_VERIFIED, Value::Bool(true)));
    }
    if email.is_empty() && !user.email.is_empty() {
        sets.push((FIELD_EMAIL, Value::String(user.email.clone())));
        sets.push((FIELD_VERIFIED, Value::Bool(true)));
    }
    if sets.is_empty() {
        return Ok((values, session));
    }
    sets.dedup_by(|a, b| a.0 == b.0);

    let mut assignments = Vec::new();
    let mut texts: Vec<String> = vec![id.clone()];
    // (what is seen of the record, for its `updated`: not the password and token key)
    let mut visible: Vec<(&str, String)> = Vec::new();
    for (column, value) in &sets {
        let set = match value {
            Value::Bool(b) => b.to_string(),
            Value::String(s) => {
                texts.push(s.clone());
                format!("${}::text", texts.len())
            }
            _ => unreachable!(),
        };
        assignments.push(format!("{} = {set}", quote_ident(column)));
        if *column != FIELD_PASSWORD && *column != FIELD_TOKEN_KEY {
            visible.push((column, set));
        }
    }
    let visible: Vec<(&str, &str)> = visible.iter().map(|(c, v)| (*c, v.as_str())).collect();
    let touched = super::auth_api::touch(c, &visible);
    let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        texts.iter().map(|t| t as _).collect();
    // (every change made here marks the record verified)
    let (id, session_key, params) = (&id, &session, &params);
    let unlinked = RecordWrite::without_failure_report(core)
        .run_then(
            move |tx, _, _| {
                Box::pin(async move {
                    if let Some(session) = session_key {
                        require_session(tx, c, id, session).await?;
                    }
                    let unlinked = before_verifying(tx, c, id, Some(signing_in_with)).await?;
                    tx.execute(
                        &format!(
                            "UPDATE {} SET {}{touched} WHERE id = $1::text",
                            table_ref(&c.name),
                            assignments.join(", ")
                        ),
                        params,
                    )
                    .await
                    .map_err(|e| {
                        if e.as_db_error().map(|d| d.code())
                            == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
                        {
                            ApiError::bad_request(
                                "The provider's email is already used by another record.",
                            )
                        } else {
                            ApiError::from(e)
                        }
                    })?;
                    Ok(unlinked)
                })
            },
            |unlinked, ledger| {
                account_written(ledger, c, unlinked.is_some());
                unlinked
            },
        )
        .await?;
    let client = unit::pooled(core).await?;
    let values = store::find_by_id(&client, c, id)
        .await?
        .ok_or_else(ApiError::not_found)?;
    // the session stands, under the new key if this sign-in made one
    session = session.map(|current| unlinked.unwrap_or(current));
    Ok((values, session))
}

/// Creates a record for a new provider account, through the records API as a guest
/// (so the create rule applies), from `createData` and the mapped provider fields.
async fn create(
    app: &Arc<App>,
    core: &Arc<Core>,
    c: &Arc<Collection>,
    provider: &Provider,
    mut data: Map<String, Value>,
    user: &AuthUser,
) -> Result<Values, ApiError> {
    let options = c.auth_options().expect("auth collection");
    if !user.email.is_empty() {
        data.insert(FIELD_EMAIL.into(), Value::String(user.email.clone()));
    }
    if !data.contains_key(FIELD_PASSWORD) {
        let password = ids::random_secret(24);
        data.insert(FIELD_PASSWORD.into(), Value::String(password.clone()));
        data.insert("passwordConfirm".into(), Value::String(password));
    }
    let mapped = &options.oauth2.mapped_fields;
    // (the settings may spell a field in another case; a body's keys must not)
    let named = |name: &str| c.field(name).map_or(name, |f| &f.name).to_string();
    let mut uploads = Vec::new();
    for (field_name, value) in [
        (&mapped.id, &user.id),
        (&mapped.name, &user.name),
        (&mapped.username, &user.username),
    ] {
        let field_name = named(field_name);
        if !field_name.is_empty() && !value.is_empty() && !data.contains_key(&field_name) {
            data.insert(field_name, Value::String(value.clone()));
        }
    }
    let avatar_field = c
        .field(&mapped.avatar_url)
        .filter(|_| !mapped.avatar_url.is_empty());
    if let Some(field) =
        avatar_field.filter(|f| !data.contains_key(&f.name) && !user.avatar_url.is_empty())
    {
        if matches!(field.kind, FieldKind::File(_)) {
            if let Some(file) = provider.download_avatar(&user.avatar_url).await {
                uploads.push(Upload {
                    key: field.name.clone(),
                    original_name: "avatar".into(),
                    data: Bytes::from(file),
                    staged: None,
                });
            }
        } else {
            data.insert(field.name.clone(), Value::String(user.avatar_url.clone()));
        }
    }

    let created = api::create_request(
        &app.core()?,
        &c.name,
        &HashMap::new(),
        &Method::POST,
        &HeaderMap::new(),
        RequestAuth::default(),
        RequestContext::OAuth2,
        RecordBody {
            data,
            uploads,
            empty_files: Vec::new(),
            from_form: false,
            _budget: None,
        },
    )
    .await?;
    let id = created
        .record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    if !user.email.is_empty() {
        let id = &id;
        RecordWrite::without_failure_report(core)
            .run_then(
                move |tx, _, _| {
                    Box::pin(async move {
                        tx.execute(
                            &format!(
                                "UPDATE {} SET {} = TRUE{} WHERE id = $1::text",
                                table_ref(&c.name),
                                quote_ident(FIELD_VERIFIED),
                                super::auth_api::touch(c, &[(FIELD_VERIFIED, "TRUE")])
                            ),
                            &[id],
                        )
                        .await?;
                        Ok(())
                    })
                },
                |(), ledger| account_written(ledger, c, false),
            )
            .await?;
    }
    let client = unit::pooled(core).await?;
    store::find_by_id(&client, c, &id)
        .await?
        .ok_or_else(ApiError::not_found)
}

// ---------------------------------------------------------------------------
// the redirect endpoint

fn redirect_page(success: bool) -> Response {
    let message = if success {
        "Sign-in complete. You can close this window and go back to the app."
    } else {
        "Sign-in failed. Close this window and try again."
    };
    let status = if success {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Html(format!(
            "<!doctype html><meta charset=utf-8><title>slonbase</title>\
             <p style=\"font-family:'IBM Plex Sans',system-ui,sans-serif;margin:3rem\">{message}</p>\
             <script>window.close()</script>"
        )),
    )
        .into_response()
}

/// How long a redirect's name waits for the sign-in.
const NAME_TTL: &str = "1 minute";

/// Keeps the user's name Apple POSTs with the first redirect (`user`:
/// `{"name": {"firstName", "lastName"}}`) for the sign-in with the same code.
async fn keep_redirect_name(core: &Core, code: &str, user: &str) -> Option<()> {
    if code.is_empty() || code.len() > 1000 {
        return None;
    }
    let data: Value = serde_json::from_str(user).ok()?;
    let name = format!(
        "{} {}",
        data["name"]["firstName"].as_str().unwrap_or_default(),
        data["name"]["lastName"].as_str().unwrap_or_default()
    );
    let name: String = name.trim().chars().take(150).collect();
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let client = core.db().get().await.ok()?;
    client
        .batch_execute(&format!(
            "DELETE FROM _slonbase.oauth2_names WHERE created < now() - interval '{NAME_TTL}'"
        ))
        .await
        .ok()?;
    client
        .execute(
            "INSERT INTO _slonbase.oauth2_names (code, name) VALUES ($1, $2)
             ON CONFLICT (code) DO UPDATE SET name = excluded.name, created = now()",
            &[&code, &name],
        )
        .await
        .ok()?;
    Some(())
}

/// The name kept for a code by [`keep_redirect_name`], once.
async fn take_redirect_name(core: &Core, code: &str) -> Option<String> {
    let client = core.db().get().await.ok()?;
    let row = client
        .query_opt(
            &format!(
                "DELETE FROM _slonbase.oauth2_names WHERE code = $1
                 RETURNING CASE WHEN created > now() - interval '{NAME_TTL}' THEN name END"
            ),
            &[&code],
        )
        .await
        .ok()??;
    row.get(0)
}

async fn redirect(core: &Core, params: &HashMap<String, String>) -> Response {
    let get = |key: &str| params.get(key).cloned().unwrap_or_default();
    let state = get("state");
    if state.is_empty() {
        return redirect_page(false);
    }
    let data = json!({ "state": state, "code": get("code"), "error": get("error") }).to_string();
    if data.len() > 7000 {
        return redirect_page(false);
    }
    if !realtime::send_to_client(core, &state, realtime::OAUTH2_TOPIC, data.clone()) {
        // the client may be connected to another instance
        let sent = async {
            let client = core.db().get().await.ok()?;
            crate::cluster::send(&client, &crate::cluster::Message::OAuth2(data))
                .await
                .ok()
        };
        if sent.await.is_none() {
            return redirect_page(false);
        }
    }
    let (code, user) = (get("code"), get("user"));
    if !user.is_empty() && get("error").is_empty() {
        // not critical: the record just gets no name
        if keep_redirect_name(core, &code, &user).await.is_none() {
            tracing::debug!("couldn't keep the name of an OAuth2 redirect");
        }
    }
    redirect_page(true)
}

/// `GET /api/oauth2-redirect`: where providers send the user back in the SDKs' popup
/// flow. The code is passed to the realtime client whose id is the `state`.
pub async fn redirect_get(
    State(app): State<Arc<App>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    Ok(redirect(&core, &params).await)
}

/// `POST /api/oauth2-redirect` (`response_mode=form_post`)
pub async fn redirect_post(
    State(app): State<Arc<App>>,
    Form(params): Form<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    Ok(redirect(&core, &params).await)
}

// ---------------------------------------------------------------------------
// linked accounts

fn owner_or_superuser(auth: &RequestAuth, c: &Collection, id: &str) -> Result<(), ApiError> {
    if auth.is_superuser() || auth.is_record(&c.id, id) {
        Ok(())
    } else if auth.record.is_none() {
        Err(ApiError::unauthorized(
            "The request requires valid record authorization token.",
        ))
    } else {
        Err(ApiError::forbidden(
            "Only superusers and the record itself can manage its linked accounts.",
        ))
    }
}

/// `GET /api/collections/{collection}/records/{id}/external-auths`
pub async fn list_external_auths(
    State(app): State<Arc<App>>,
    extract::Path((collection, id)): extract::Path<(String, String)>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    owner_or_superuser(&auth, &c, &id)?;
    let client = core.db().get().await?;
    let rows = client
        .query(
            &format!(
                r#"SELECT id, provider, "providerId", {}, {} FROM {EXTERNAL_AUTHS_TABLE}
                   WHERE "collectionRef" = $1 AND "recordRef" = $2 ORDER BY created"#,
                datetime::sql_format("created"),
                datetime::sql_format("updated")
            ),
            &[&c.id, &id],
        )
        .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.get::<_, String>(0),
                "collectionId": c.id,
                "recordId": id,
                "provider": row.get::<_, String>(1),
                "providerId": row.get::<_, String>(2),
                "created": row.get::<_, String>(3),
                "updated": row.get::<_, String>(4),
            })
        })
        .collect();
    Ok(Json(Value::Array(items)))
}

/// `DELETE /api/collections/{collection}/records/{id}/external-auths/{provider}`
pub async fn unlink_external_auth(
    State(app): State<Arc<App>>,
    extract::Path((collection, id, provider)): extract::Path<(String, String, String)>,
    auth: RequestAuth,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    owner_or_superuser(&auth, &c, &id)?;
    // a link to a superuser signs in as them: a restricted role unlinks only its own account
    // (as the guard allows), an owner anyone's
    if c.is_superusers()
        && auth
            .role
            .is_some_and(|role| role != crate::roles::Role::Owner)
        && auth.superuser.as_ref().is_some_and(|me| me.id() != id)
    {
        return Err(ApiError::forbidden(
            "Only owners can unlink another superuser's account.",
        ));
    }
    let client = core.db().get().await?;
    let deleted = client
        .execute(
            &format!(
                r#"DELETE FROM {EXTERNAL_AUTHS_TABLE}
                   WHERE "collectionRef" = $1 AND "recordRef" = $2 AND provider = $3"#
            ),
            &[&c.id, &id, &provider],
        )
        .await?;
    if deleted == 0 {
        return Err(ApiError::not_found());
    }
    // the link's record is gone: totals and subscribers hear of it, as of any delete
    crate::realtime::written_to(
        &core,
        [crate::collections::system::EXTERNAL_AUTHS_COLLECTION_ID],
    );
    Ok(StatusCode::NO_CONTENT.into_response())
}
