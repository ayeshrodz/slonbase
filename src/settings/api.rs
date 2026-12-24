//! The settings API (`/api/settings`), with its tests of S3 and mail and the Apple client
//! secret generator.

use super::*;

/// `GET /api/settings`
pub async fn get(
    State(app): State<Arc<App>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    auth: RequestAuth,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    // a viewer sees what is on, not the details of the servers and addresses behind it
    let shown = if crate::roles::is_viewer(&core, &auth) {
        core.settings().viewer_json()
    } else {
        core.settings().public_json()
    };
    let request = request_info(
        &core,
        &auth,
        &axum::http::Method::GET,
        &query,
        &headers,
        None,
    );
    let e = DataEvent {
        core: core.clone(),
        collection: None,
        auth,
        request: Some(request),
        data: hooks::data([("settings", shown)]),
        response: None,
    };
    let listed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let e = {
        let listed = listed.clone();
        core.hooks
            .on_settings_list_request
            .trigger(None, e, move |e| async move {
                listed.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(e)
            })
            .await?
    };
    Ok(match e.response {
        Some(response) => response,
        None if listed.load(std::sync::atomic::Ordering::SeqCst) => {
            Json(e.data["settings"].clone()).into_response()
        }
        None => StatusCode::OK.into_response(),
    })
}

/// `PATCH /api/settings`. Sections are merged key by key; an empty or missing password or
/// secret keeps the stored one.
pub async fn update(
    State(app): State<Arc<App>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    auth: RequestAuth,
    headers: axum::http::HeaderMap,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let old = core.settings().public_json();
    // the settings with the request applied, before validation (like PocketBase's)
    let mut new = old.clone();
    for (section, value) in &body {
        if let Some(target) = new.get_mut(section) {
            merge(target, value.clone());
        }
    }
    refuse_protected_change(&core, &auth, &old, &new)?;
    let request = request_info(
        &core,
        &auth,
        &axum::http::Method::PATCH,
        &query,
        &headers,
        Some(&body),
    );
    let e = DataEvent {
        core: core.clone(),
        collection: None,
        auth,
        request: Some(request),
        data: hooks::data([("oldSettings", old), ("newSettings", new)]),
        response: None,
    };
    let saved: Arc<Mutex<Option<Settings>>> = Default::default();
    let (sent, requested) = (Value::Object(body.clone()), e.data["newSettings"].clone());
    let e = {
        let saved = saved.clone();
        core.hooks
            .clone()
            .on_settings_update_request
            .trigger(None, e, move |e| async move {
                let patch = match &e.data["newSettings"] {
                    Value::Object(patch) => patch.clone(),
                    _ => return Err(ApiError::bad_request("newSettings must be an object.")),
                };
                // what is applied, to the settings as they are under the lock: what the request
                // sent, and what a hook changed of it, not the whole settings as they were read
                // (a section changed meanwhile by another request, here or on another instance,
                // would be put back as it was)
                let mut changed = sent.clone();
                if let Some(by_hooks) = changes(&requested, &Value::Object(patch)) {
                    merge(&mut changed, by_hooks);
                }
                let patch = match changed {
                    Value::Object(patch) => patch,
                    _ => Map::new(),
                };
                let settings = apply_patch(&e.core, patch).await?;
                *saved.lock().expect("settings lock") = Some(settings);
                Ok(e)
            })
            .await?
    };
    if let Some(response) = e.response {
        return Ok(response);
    }
    Ok(match saved.lock().expect("settings lock").take() {
        Some(settings) => Json(settings.public_json()).into_response(),
        None => StatusCode::OK.into_response(),
    })
}

/// Refuses a change of the protected settings (see `key_may_not_change`) by an API key, or by
/// a superuser who isn't an owner. `main` is the installation whose roles count.
fn refuse_protected_change(
    main: &Core,
    auth: &RequestAuth,
    old: &Value,
    new: &Value,
) -> Result<(), ApiError> {
    let Some(what) = key_may_not_change(old, new) else {
        return Ok(());
    };
    if auth.credential.api_key.is_some() {
        return Err(ApiError::forbidden(format!(
            "An API key can't change {what}."
        )));
    }
    let owner = auth.superuser.as_ref().is_some_and(|su| {
        auth.role
            .unwrap_or_else(|| crate::roles::role_of(main, su.id()))
            == crate::roles::Role::Owner
    });
    if !owner {
        return Err(ApiError::forbidden(format!(
            "Only owners can change {what}."
        )));
    }
    Ok(())
}

/// [`refuse_protected_change`] for a patch that isn't applied yet.
pub(crate) fn refuse_protected_patch(
    main: &Core,
    auth: &RequestAuth,
    old: &Value,
    patch: &Map<String, Value>,
) -> Result<(), ApiError> {
    let mut new = old.clone();
    for (section, value) in patch {
        if let Some(target) = new.get_mut(section) {
            merge(target, value.clone());
        }
    }
    refuse_protected_change(main, auth, old, &new)
}

/// What `new` changes in `old` that only an owner may, and no API key (an owner's neither), if
/// anything. These are ways to another superuser's account. A key may expire and be limited to
/// some addresses; these would let it open a way in that has neither limit, or take away what
/// keeps one out:
///
/// * the layout around every email (it is filled with the token of the email it wraps, and its
///   markup surrounds the link),
/// * where mail goes (a superuser's password reset needs no sign-in and is sent by mail, so a
///   key that could name the mail server or the sender could read the link),
/// * the application's URL (the links in those mails),
/// * the proxy headers the client address is read from, and the addresses superusers may sign
///   in from (the limit the installation puts on where a superuser comes from),
/// * where backups are kept (every backup holds the whole installation).
pub(crate) fn key_may_not_change(old: &Value, new: &Value) -> Option<&'static str> {
    let sender = |v: &Value, key: &str| v["meta"][key].clone();
    if old["smtp"] != new["smtp"]
        || sender(old, "senderAddress") != sender(new, "senderAddress")
        || sender(old, "senderName") != sender(new, "senderName")
    {
        Some("the mail settings (smtp, the sender)")
    } else if old["mailLayout"] != new["mailLayout"] {
        Some("the mail layout")
    } else if sender(old, "appURL") != sender(new, "appURL") {
        Some("the application URL")
    } else if old["trustedProxy"] != new["trustedProxy"] {
        Some("the reverse proxy headers")
    } else if old["superuserIPs"] != new["superuserIPs"] {
        Some("the addresses superusers may sign in from")
    } else if old["backups"]["s3"] != new["backups"]["s3"] {
        Some("where backups are kept")
    } else {
        None
    }
}

/// The request as hooks see it.
pub(super) fn request_info(
    core: &Core,
    auth: &RequestAuth,
    method: &axum::http::Method,
    query: &std::collections::HashMap<String, String>,
    headers: &axum::http::HeaderMap,
    body: Option<&Map<String, Value>>,
) -> Arc<crate::filter::RequestInfo> {
    Arc::new(crate::records::api::request_info(
        method,
        query,
        headers,
        body,
        auth,
        &core.registry(),
    ))
}
/// `POST /api/settings/test/s3` (`{"filesystem": "storage" | "backups"}`): writes, reads
/// and deletes a test file with the saved S3 settings.
pub async fn test_s3(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let settings = core.settings();
    let s3 = match body.get("filesystem").and_then(Value::as_str) {
        None | Some("storage") => &settings.s3,
        Some("backups") => &settings.backups.s3,
        Some(_) => {
            return Err(invalid_field(
                "filesystem",
                "Must be \"storage\" or \"backups\".",
            ));
        }
    };
    if !s3.enabled {
        return Err(ApiError::bad_request("S3 storage is not enabled."));
    }
    let storage = crate::storage::Storage::s3(s3.config());
    if let Err(err) = storage.check().await {
        return Err(ApiError::bad_request(format!(
            "Failed to initialize the S3 storage. Raw error: {err:#}."
        )));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Longest validity of an Apple client secret (about 6 months, Apple's limit).
pub(super) const APPLE_SECRET_MAX_DURATION: i64 = 15_777_000;

/// `POST /api/settings/apple/generate-client-secret` (`{"clientId", "teamId", "keyId",
/// "privateKey", "duration"}`): an Apple client secret, `{"secret"}`, as PocketBase's.
pub async fn generate_apple_client_secret(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    app.core()?;
    auth.require_superuser()?;
    let str_of = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default();
    let (client_id, team_id, key_id, private_key) = (
        str_of("clientId"),
        str_of("teamId"),
        str_of("keyId"),
        str_of("privateKey"),
    );
    let duration = body.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    let mut errors = Errors::new();
    for (key, value) in [
        ("clientId", client_id),
        ("teamId", team_id),
        ("keyId", key_id),
        ("privateKey", private_key),
    ] {
        if value.is_empty() {
            errors.add(key, "validation_required", "Cannot be blank.");
        } else if (key == "teamId" || key == "keyId") && value.chars().count() != 10 {
            errors.add(
                key,
                "validation_length_invalid",
                "The length must be exactly 10.",
            );
        } else if key == "privateKey"
            && !(value.contains("-----BEGIN PRIVATE KEY----")
                && value.contains("-----END PRIVATE KEY-----"))
        {
            errors.add(
                key,
                "validation_match_invalid",
                "Must be in a valid format.",
            );
        }
    }
    if duration == 0.0 {
        errors.add("duration", "validation_required", "Cannot be blank.");
    } else if duration < 1.0 {
        errors.add(
            "duration",
            "validation_min_greater_equal_than_required",
            "Must be no less than 1.",
        );
    } else if duration > APPLE_SECRET_MAX_DURATION as f64 {
        errors.add(
            "duration",
            "validation_max_less_equal_than_required",
            format!("Must be no greater than {APPLE_SECRET_MAX_DURATION}."),
        );
    }
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(
            "Invalid client secret data.",
            &errors,
        ));
    }
    let secret = crate::oauth2::apple_client_secret(
        client_id,
        team_id,
        key_id,
        private_key,
        duration as i64,
        chrono::Utc::now().timestamp(),
    )
    .map_err(|e| {
        ApiError::bad_request(format!(
            "Failed to generate client secret. Raw error: \n{e:#}"
        ))
    })?;
    Ok(Json(serde_json::json!({ "secret": secret })).into_response())
}

/// `POST /api/settings/test/email` (`{"email", "template", "collection"}`): sends a
/// template's email with a placeholder token, and reports SMTP errors.
pub async fn test_email(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Response, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let str_of = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default();
    let email = str_of("email").trim();
    if !email.contains('@') {
        return Err(invalid_field("email", "Must be a valid email address."));
    }
    let collection = match str_of("collection") {
        "" => crate::collections::model::SUPERUSERS_COLLECTION_NAME,
        name => name,
    };
    let registry = core.registry();
    let options = registry
        .get(collection)
        .and_then(|c| c.auth_options())
        .ok_or_else(|| invalid_field("collection", "Must be an auth collection."))?;
    let template = match str_of("template") {
        "verification" => &options.verification_template,
        "password-reset" => &options.reset_password_template,
        "email-change" => &options.confirm_email_change_template,
        "otp" => &options.otp.email_template,
        "login-alert" => &options.auth_alert.email_template,
        _ => {
            return Err(invalid_field(
                "template",
                "Must be verification, password-reset, email-change, otp or login-alert.",
            ));
        }
    };
    let settings = core.settings();
    let (subject, html) = sample_mail(&settings, &template.subject, &template.body);
    let message = crate::mail::Message {
        to: email.to_string(),
        subject,
        html,
    };
    if let Err(err) = core.send_mail_now(message).await {
        return Err(ApiError::bad_request(format!(
            "Failed to send the test email. Raw error: {err:#}."
        )));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A template filled with sample values (for the test email and the preview).
pub(super) fn sample_mail(settings: &Settings, subject: &str, body: &str) -> (String, String) {
    let info = crate::records::auth_api::alert_info("127.0.0.1", "Test client");
    let sample = |text: &str, info: &str| {
        text.replace("{OTP}", "123456")
            .replace("{OTP_ID}", "OTP_ID")
            .replace("{ALERT_INFO}", info)
    };
    crate::mail::compose(
        settings,
        &sample(subject, &crate::mail::subject_text(&info)),
        &sample(body, &crate::mail::html_escape(&info)),
        "TEST_TOKEN",
        None,
    )
}

/// `POST /api/settings/mail/preview`: an email as it would be sent, with sample values.
/// `{collection, template}` picks a collection's template; `subject`, `body` and `layout`
/// (the draft being edited) stand in for the saved ones.
pub async fn mail_preview(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    JsonObject(body): JsonObject,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let str_of = |key: &str| body.get(key).and_then(Value::as_str);
    let mut settings = (*core.settings()).clone();
    if let Some(layout) = body.get("layout").and_then(Value::as_object) {
        if let Some(enabled) = layout.get("enabled").and_then(Value::as_bool) {
            settings.mail_layout.enabled = enabled;
        }
        if let Some(html) = layout.get("html").and_then(Value::as_str) {
            settings.mail_layout.html = html.chars().take(100_000).collect();
        }
    }
    let (mut subject, mut text) = (String::new(), String::new());
    if let (Some(collection), Some(template)) = (str_of("collection"), str_of("template")) {
        let registry = core.registry();
        let options = registry
            .get(collection)
            .and_then(|c| c.auth_options())
            .ok_or_else(|| invalid_field("collection", "Must be an auth collection."))?;
        let t = match template {
            "verification" => &options.verification_template,
            "password-reset" => &options.reset_password_template,
            "email-change" => &options.confirm_email_change_template,
            "otp" => &options.otp.email_template,
            "login-alert" => &options.auth_alert.email_template,
            _ => return Err(invalid_field("template", "Unknown template.")),
        };
        subject.clone_from(&t.subject);
        text.clone_from(&t.body);
    }
    if let Some(s) = str_of("subject") {
        subject = s.chars().take(1000).collect();
    }
    if let Some(b) = str_of("body") {
        text = b.chars().take(200_000).collect();
    }
    let (subject, html) = sample_mail(&settings, &subject, &text);
    Ok(Json(
        serde_json::json!({ "subject": subject, "html": html }),
    ))
}
