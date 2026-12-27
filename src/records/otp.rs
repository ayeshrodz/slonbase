//! One-time passwords sent by email (`request-otp`, `auth-with-otp`), compatible with
//! PocketBase. Only a bcrypt hash of each password is stored; a password is single-use,
//! expires after the collection's `otp.duration`, ends with the record's token key and
//! is invalidated after too many wrong attempts. The attempts are counted by address: the one
//! that asked for the password has its own, so that others' guesses don't use them up, and
//! the others share more than a few addresses can use (see [`max_other_attempts`]).

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::auth_api::{
    METHOD_OTP, METHOD_PASSWORD, auth_collection, auth_rule_allows, body_str, find_by_email,
    replace_password, unknown_password, with_response,
};
use super::auth_hooks::{self, Ctx};
use super::oauth2_api::{account_written, before_verifying, lock_unverified, rotate_token_key};
use super::store;
use super::unit::RecordWrite;
use crate::app::App;
use crate::auth::AuthRecord;
use crate::collections::model::{Collection, FIELD_TOKEN_KEY, FIELD_VERIFIED};
use crate::collections::schema::table_ref;
use crate::core::Core;
use crate::error::ApiError;
use crate::extract::JsonObject;
use crate::filter::{RequestContext, quote_ident};
use crate::ids;
use crate::mail;
use crate::passwords;
use crate::validation::Errors;

/// Passwords the address that asked for an OTP may try against it.
const MAX_ATTEMPTS: i32 = 5;
/// Passwords each other address may try against it.
const MAX_ATTEMPTS_ELSEWHERE: i32 = 3;

/// Passwords that all the other addresses may try against an OTP of `length` digits, together:
/// one guess for every 20,000 codes there are, from 15 (short codes) to 95, which with the five
/// of the address that asked stays at 100 wrong guesses a code (NIST SP 800-63B's most for an
/// account). A code of the default 8 digits is then guessed at odds of one in a million, and
/// 32 addresses are needed to use a code up for its owner.
fn max_other_attempts(length: usize) -> i32 {
    let codes = 10_u64.saturating_pow(u32::try_from(length.clamp(4, 32)).unwrap_or(32));
    (codes / 20_000).clamp(15, 95) as i32
}
/// Unexpired OTPs a record can have; further requests reuse the last one (no new email).
const MAX_ACTIVE: i64 = 9;
const OTP_COST: u32 = 10;

fn otp_enabled(c: &Collection) -> Result<(), ApiError> {
    if !c.auth_options().is_some_and(|a| a.otp.enabled) {
        return Err(ApiError::forbidden(
            "The collection is not configured to allow OTP authentication.",
        ));
    }
    Ok(())
}

/// `POST /api/collections/{collection}/request-otp`: emails a one-time password and
/// returns its id. The answer is the same whether or not the email is registered.
pub async fn request_otp(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    otp_enabled(&c)?;
    let email = body_str(&body, "email").trim();
    if email.is_empty() {
        let mut errors = Errors::new();
        errors.add("email", "validation_required", "Cannot be blank.");
        return Err(ApiError::invalid_data(
            "An error occurred while validating the submitted data.",
            &errors,
        ));
    }
    let record = find_by_email(&core, &c, email).await?;
    let email = email.to_string();
    let length = c
        .auth_options()
        .expect("auth collection")
        .otp
        .length
        .clamp(4, 32);
    let password =
        ids::generate_from_pattern(&format!("[0-9]{{{length}}}")).expect("valid pattern");

    let caller = caller_of(&core, &ctx);
    let ctx = ctx.with_body(&body);
    let e = ctx.event(
        &core,
        &c,
        record,
        auth_hooks::data([("password", Value::String(password))]),
    );
    auth_hooks::run(
        |h| &h.on_record_request_otp_request,
        e,
        |mut e| async move {
            let otp_id = create_otp(
                e.core.clone(),
                e.collection.clone(),
                e.record.clone(),
                e.str("password").to_string(),
                email,
                caller,
            )
            .await?;
            e.response = Some(Json(json!({ "otpId": otp_id })).into_response());
            Ok(e)
        },
    )
    .await
}

/// Creates and emails the event's one-time password, returning its id: an id that
/// looks like a real one when there's no record or the record has too many codes.
async fn create_otp(
    core: Arc<Core>,
    c: Arc<Collection>,
    record: Option<AuthRecord>,
    password: String,
    email: String,
    caller: String,
) -> Result<String, ApiError> {
    // (a known address and an unknown one wait the same for it, and keep it as long)
    let slot = passwords::code_slot().await?;
    let Some(record) = record else {
        // asked again within the interval, an unknown email gets the same id back, as a known
        // one does: two requests must not tell them apart
        let id = ids::random_id(ids::DEFAULT_ID_LENGTH);
        let account = format!(
            "{}/unknown/{}",
            c.id,
            email
                .to_ascii_lowercase()
                .chars()
                .take(254)
                .collect::<String>()
        );
        return Ok(
            match crate::guard::claim_mail(&core, &account, "otp", &id).await {
                Ok(()) => {
                    make_no_code(&core, slot, password);
                    id
                }
                Err(sent) => sent,
            },
        );
    };
    let options = c.auth_options().expect("auth collection").otp.clone();

    let client = core.db().get().await?;
    let active = client
        .query(
            "SELECT id FROM _slonbase.otps
             WHERE collection_id = $1 AND record_id = $2 AND attempts < $4
               AND created > now() - $3::bigint * interval '1 second'",
            &[
                &c.id,
                &record.id(),
                &options.duration,
                &max_other_attempts(options.length),
            ],
        )
        .await?;
    drop(client);

    // asked again within the interval: the code already sent stands, and nothing is sent. This
    // comes before the count below is acted on, so that a record with many codes is asked the
    // same as an unknown email: a new id for each interval, and the same one within it
    let id = ids::random_id(ids::DEFAULT_ID_LENGTH);
    let account = format!("{}/{}", c.id, record.id());
    if let Err(sent) = crate::guard::claim_mail(&core, &account, "otp", &id).await {
        return Ok(sent);
    }
    if active.len() as i64 >= MAX_ACTIVE {
        // too many codes: none is made, and the id handed back is one that doesn't exist, as
        // for an unknown email
        make_no_code(&core, slot, password);
        return Ok(id);
    }

    // hashing, saving and sending happen in the background, so the answer takes as long
    // as for an unknown email
    let otp_id = id.clone();
    let token_key = token_key_fingerprint(&record);
    let running = core.detached.enter();
    tokio::spawn(async move {
        let (_running, _slot) = (running, slot);
        let plain = password.clone();
        let saved = async {
            let hash = passwords::hash_otp(plain, OTP_COST).await?;
            let client = core.db().get().await?;
            client
                .execute(
                    "INSERT INTO _slonbase.otps
                         (id, collection_id, record_id, password_hash, sent_to, requester, token_key)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                    &[
                        &id,
                        &c.id,
                        &record.id(),
                        &hash,
                        &record.email(),
                        &caller,
                        &token_key,
                    ],
                )
                .await?;
            anyhow::Ok(())
        };
        if let Err(err) = saved.await {
            tracing::error!(error = %format!("{err:#}"), "failed to create an OTP");
            return;
        }
        send_otp(&core, &record, &id, &password);
    });
    Ok(otp_id)
}

/// Spends on a request that makes no code what making one takes, keeping its place as long:
/// otherwise, with few places left, how soon one came free would tell whether the address has
/// an account.
fn make_no_code(core: &Core, slot: passwords::CodeSlot, password: String) {
    let running = core.detached.enter();
    tokio::spawn(async move {
        let _held = (running, slot);
        if let Err(err) = passwords::hash_otp(password, OTP_COST).await {
            tracing::warn!(error = %format!("{err:#}"), "failed to hash");
        }
    });
}

/// The address a caller's guesses are counted under (empty when it isn't known).
fn caller_of(core: &Core, ctx: &Ctx) -> String {
    ctx.client
        .ip(&core.settings().trusted_proxy)
        .map(|ip| crate::guard::limit_key(ip).to_string())
        .unwrap_or_default()
}

/// What an OTP keeps of the token key it was made under.
fn token_key_fingerprint(record: &AuthRecord) -> String {
    let key = record
        .values
        .get(FIELD_TOKEN_KEY)
        .and_then(Value::as_str)
        .unwrap_or_default();
    Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Emails the record a one-time password (with its id).
pub(crate) fn send_otp(core: &Core, record: &AuthRecord, otp_id: &str, password: &str) {
    let options = &record
        .collection
        .auth_options()
        .expect("auth collection")
        .otp;
    let settings = core.settings();
    let fill = |template: &str| {
        template
            .replace("{OTP}", password)
            .replace("{OTP_ID}", otp_id)
    };
    let (subject, html) = mail::compose(
        &settings,
        &fill(&options.email_template.subject),
        &fill(&options.email_template.body),
        "",
        Some(record),
    );
    core.send_mail_for(
        mail::Message {
            to: record.email().to_string(),
            subject,
            html,
        },
        "otp",
        Some(record),
    );
}

/// `POST /api/collections/{collection}/auth-with-otp` (`{"otpId", "password"}`)
pub async fn auth_with_otp(
    State(app): State<Arc<App>>,
    Path(collection): Path<String>,
    ctx: Ctx,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    let c = auth_collection(&core, &collection)?;
    otp_enabled(&c)?;
    let options = &c.auth_options().expect("auth collection").otp;
    let invalid = || ApiError::bad_request("Invalid or expired OTP.");

    let otp_id = body_str(&body, "otpId");
    let password = body_str(&body, "password");
    if otp_id.is_empty() || password.is_empty() {
        let mut errors = Errors::new();
        for (key, value) in [("otpId", otp_id), ("password", password)] {
            if value.is_empty() {
                errors.add(key, "validation_required", "Cannot be blank.");
            }
        }
        return Err(ApiError::invalid_data(
            "An error occurred while validating the submitted data.",
            &errors,
        ));
    }

    let caller = caller_of(&core, &ctx);
    // a code that can still be guessed by this caller (parameters as below)
    let open = "id = $1 AND collection_id = $2
               AND COALESCE((callers ->> $5)::int, 0)
                   < CASE WHEN requester <> $5 THEN $7::int4 ELSE $3::int4 END
               AND (requester = $5 OR attempts < $6)
               AND created > now() - $4::bigint * interval '1 second'";
    let most_elsewhere = max_other_attempts(options.length);
    let limits: [&(dyn tokio_postgres::types::ToSql + Sync); 7] = [
        &otp_id,
        &c.id,
        &MAX_ATTEMPTS,
        &options.duration,
        &caller,
        &most_elsewhere,
        &MAX_ATTEMPTS_ELSEWHERE,
    ];
    let client = core.db().get().await?;
    let hash: String = client
        .query_opt(
            &format!("SELECT password_hash FROM _slonbase.otps WHERE {open}"),
            &limits,
        )
        .await?
        .ok_or_else(invalid)?
        .get(0);
    // (no connection while the turn is waited for and held: see `crate::passwords`)
    drop(client);
    let turn = passwords::turn(c.is_superusers()).await?;
    let valid = turn.verify(password.to_string(), hash).await?;

    let client = core.db().get().await?;
    // each checked guess takes an attempt before its outcome is told, in the statement that
    // checks the limits, so guesses sent at the same time can't get past them
    let row = client
        .query_opt(
            &format!(
                "UPDATE _slonbase.otps SET
                     attempts = attempts + CASE WHEN requester = $5 THEN 0 ELSE 1 END,
                     callers = jsonb_set(callers, ARRAY[$5::text],
                                         to_jsonb(COALESCE((callers ->> $5)::int, 0) + 1))
                 WHERE {open}
                 RETURNING record_id, sent_to, token_key"
            ),
            &limits,
        )
        .await?
        .ok_or_else(invalid)?;
    if !valid {
        return Err(invalid());
    }
    let (record_id, sent_to): (String, String) = (row.get(0), row.get(1));
    let values = store::find_by_id(&client, &c, &record_id)
        .await?
        .ok_or_else(invalid)?;
    drop(client);

    let record = AuthRecord {
        collection: c.clone(),
        values,
        refreshable: true,
    };
    // (a password change, a change of address or the end of all sessions since it was sent;
    // a code from before an upgrade has no key and ends with its duration)
    let made_under: Option<String> = row.get(2);
    if made_under.is_some_and(|key| key != token_key_fingerprint(&record)) {
        return Err(invalid());
    }
    let otp = json!({
        "id": otp_id,
        "collectionRef": c.id,
        "recordRef": record_id,
        "sentTo": sent_to,
    });
    let ctx = ctx.in_context(RequestContext::Otp).with_body(&body);
    let e = ctx.event(&core, &c, Some(record), auth_hooks::data([("otp", otp)]));
    auth_hooks::run(
        |h| &h.on_record_auth_with_otp_request,
        e,
        move |e| async move {
            let (record, otp) = (auth_hooks::record_of(&e)?, e.data["otp"].clone());
            let record = use_otp(&e.core, record, otp, &ctx.mfa_id).await?;
            if !auth_rule_allows(&e.core, &record, &ctx).await? {
                return Err(ApiError::forbidden(
                    "The request doesn't satisfy the collection requirements to authenticate.",
                ));
            }
            let token = record.issue_auth_token(&e.core, None, true);
            let response =
                auth_hooks::respond(&e.core, record, token, METHOD_OTP, None, ctx).await?;
            Ok(with_response(e, response))
        },
    )
    .await
}

/// Whether `mfa_id` is a running MFA sign-in of the record that began with its password.
async fn passed_password(
    client: &deadpool_postgres::Client,
    record: &AuthRecord,
    mfa_id: &str,
    duration: i64,
) -> Result<bool, ApiError> {
    let row = client
        .query_opt(
            "SELECT 1 FROM _slonbase.mfas
             WHERE id = $1 AND collection_id = $2 AND record_id = $3 AND method = $4
               AND created > now() - $5::bigint * interval '1 second'",
            &[
                &mfa_id,
                &record.collection.id,
                &record.id(),
                &METHOD_PASSWORD,
                &duration,
            ],
        )
        .await?;
    Ok(row.is_some())
}

/// Uses up the event's OTP, and marks the record verified when the password was sent to
/// its email (receiving it proves the address). Returns the record.
async fn use_otp(
    core: &Arc<Core>,
    mut record: AuthRecord,
    otp: Value,
    mfa_id: &str,
) -> Result<AuthRecord, ApiError> {
    let invalid = || ApiError::bad_request("Invalid or expired OTP.");
    let sent_to = otp["sentTo"].as_str().unwrap_or_default();
    let verified = record
        .values
        .get(FIELD_VERIFIED)
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let proves_address =
        !verified && !record.email().is_empty() && record.email().eq_ignore_ascii_case(sent_to);
    // the one-time password proves who owns the address. A password set before that may be
    // someone else's, unless it can't sign in by itself: MFA for every record, or it was just
    // used as the first factor, by whoever now proves the address
    let mut unknown = None;
    if proves_address {
        let options = record.collection.auth_options().expect("auth collection");
        let kept = options.mfa.enabled
            && (options.mfa.rule.trim().is_empty() || {
                let client = core.db().get().await?;
                passed_password(&client, &record, mfa_id, options.mfa.duration).await?
            });
        if !kept {
            unknown = Some(unknown_password(&record.collection));
        }
    }
    // single use, also when two requests race
    let client = core.db().get().await?;
    if client
        .execute(
            "DELETE FROM _slonbase.otps WHERE id = $1",
            &[&otp["id"].as_str().unwrap_or_default()],
        )
        .await?
        == 0
    {
        return Err(invalid());
    }
    // (the connection goes back before the write takes its own)
    drop(client);
    if proves_address {
        let c = &record.collection;
        let id = record.id();
        let written = RecordWrite::without_failure_report(core)
            .run_then(
                move |tx, _, _| {
                    Box::pin(async move {
                        // (verified meanwhile: whoever did that has set the account straight)
                        if !lock_unverified(tx, c, id).await? {
                            return Ok(None);
                        }
                        let unlinked = before_verifying(tx, c, id, None).await?;
                        let replaced = match &unknown {
                            None => None,
                            Some(hash) => replace_password(tx, c, id, hash).await?,
                        };
                        // neither may a session from before, password replaced or not
                        let token_key = match replaced {
                            None if !c.is_superusers() => Some(rotate_token_key(tx, c, id).await?),
                            replaced => replaced.or(unlinked.clone()),
                        };
                        tx.execute(
                            &format!(
                                "UPDATE {} SET {} = TRUE{} WHERE id = $1::text",
                                table_ref(&c.name),
                                quote_ident(FIELD_VERIFIED),
                                super::auth_api::touch(c, &[(FIELD_VERIFIED, "TRUE")])
                            ),
                            &[&id],
                        )
                        .await?;
                        Ok(Some((unlinked, token_key)))
                    })
                },
                |written, ledger| {
                    if let Some((unlinked, _)) = &written {
                        account_written(ledger, c, unlinked.is_some());
                    }
                    written
                },
            )
            .await?;
        let Some((_, token_key)) = written else {
            return Ok(record);
        };
        if let Some(token_key) = token_key {
            // the token this sign-in answers with is made with the new key
            record
                .values
                .insert(FIELD_TOKEN_KEY.into(), Value::String(token_key));
        }
        record
            .values
            .insert(FIELD_VERIFIED.into(), Value::Bool(true));
    }
    Ok(record)
}

/// Creates a one-time password for the auth record with `email` without sending it (the
/// `slonbase superuser otp` command): its id and the password. Fails when the collection's
/// OTPs are off or no record has the email.
pub async fn issue(
    core: &crate::core::Core,
    collection: &str,
    email: &str,
) -> anyhow::Result<(String, String)> {
    let c = core
        .registry()
        .get(collection)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no collection {collection:?}"))?;
    let options = c
        .auth_options()
        .ok_or_else(|| anyhow::anyhow!("{collection} isn't an auth collection"))?
        .otp
        .clone();
    anyhow::ensure!(
        options.enabled,
        "one-time passwords are off for {collection}: turn them on in the collection's sign-in options"
    );
    let record = find_by_email(core, &c, email)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?
        .ok_or_else(|| anyhow::anyhow!("no {collection} record has the email {email:?}"))?;
    let length = options.length.clamp(4, 32);
    let password =
        ids::generate_from_pattern(&format!("[0-9]{{{length}}}")).expect("valid pattern");
    let plain = password.clone();
    let hash = passwords::hash_otp(plain, OTP_COST).await?;
    let id = ids::random_id(ids::DEFAULT_ID_LENGTH);
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    client
        .execute(
            "INSERT INTO _slonbase.otps
                 (id, collection_id, record_id, password_hash, sent_to, token_key)
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[
                &id,
                &c.id,
                &record.id(),
                &hash,
                &record.email(),
                &token_key_fingerprint(&record),
            ],
        )
        .await?;
    Ok((id, password))
}
