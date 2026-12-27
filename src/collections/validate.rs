//! Collection validation and normalization before a save.

use std::collections::HashSet;

use super::constraints::{ConstraintKind, MAX_CONSTRAINTS};
use super::indexes::{Expression, Index, IndexColumn, Pred};
use super::model::*;
use super::store::Registry;
use crate::error::ApiError;
use crate::filter::compile::{check_list_comparisons, compile_saving};
use crate::filter::{CompileError, Params, RequestInfo, Scope, parse};
use crate::records::decimal;
use crate::validation::Errors;
use crate::{datetime, ids};

pub const MAX_FIELDS: usize = 500;
/// PostgreSQL identifiers are limited to 63 bytes.
pub const MAX_NAME_LENGTH: usize = 63;
const RESERVED_FIELD_NAMES: &[&str] = &[
    "collectionid",
    "collectionname",
    "expand",
    "null",
    "true",
    "false",
    // request body keys of auth collections
    "passwordconfirm",
    "oldpassword",
];

/// The columns every table of PostgreSQL has, which no field can be named after (exactly:
/// PostgreSQL tells a quoted `XMIN` apart).
const SYSTEM_COLUMNS: &[&str] = &["xmin", "xmax", "cmin", "cmax", "ctid", "tableoid"];

/// Token durations must be between 10 seconds and 1 year.
const MIN_TOKEN_DURATION: i64 = 10;
const MAX_TOKEN_DURATION: i64 = 365 * 86_400;

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LENGTH
        && !name.starts_with('_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `c` may be deleted from `registry`: not a system collection, nor one other
/// collections refer to.
pub(crate) fn deletable(registry: &Registry, c: &Collection) -> Result<(), ApiError> {
    if c.system {
        return Err(ApiError::bad_request(
            "System collections can't be deleted.",
        ));
    }
    let referencing: Vec<String> = registry
        .references_to(&c.id)
        .into_iter()
        .filter(|(other, _)| other.id != c.id)
        .map(|(other, field)| format!("{}.{field}", other.name))
        .collect();
    if !referencing.is_empty() {
        return Err(ApiError::bad_request(format!(
            "The collection is referenced by other collections ({}); remove those relation fields first.",
            referencing.join(", ")
        )));
    }
    Ok(())
}

/// Normalizes `c` (ids, defaults, canonical indexes) and validates it.
/// `old` is the stored version when updating.
pub fn prepare(c: &mut Collection, old: Option<&Collection>, registry: &Registry) -> Errors {
    keep_field_ids(c, old, Source::Save);
    prepare_inner(c, old, registry, false)
}

/// Like [`prepare`], for a definition that is imported, which may come from another
/// installation: a field that keeps its name but not its type is refused, not replaced.
pub fn prepare_import(c: &mut Collection, old: Option<&Collection>, registry: &Registry) -> Errors {
    keep_field_ids(c, old, Source::Import);
    prepare_inner(c, old, registry, false)
}

/// Where a changed definition comes from.
#[derive(Clone, Copy, PartialEq)]
enum Source {
    Save,
    Import,
}

/// Columns belong to field ids. A submitted field with no id, or with one the collection
/// doesn't have (written by hand, or exported by another installation), is the stored field of
/// the same name, and takes its id so that the values stay. That isn't so when another
/// submitted field has that id, or, in a save, when the type differs or the field turns into a
/// generated one: the field is then a new one in place of the old.
fn keep_field_ids(c: &mut Collection, old: Option<&Collection>, source: Source) {
    // (a view's fields come from its query)
    let Some(old) = old.filter(|_| !c.is_view()) else {
        return;
    };
    let mut claimed: HashSet<String> = c.fields.iter().map(|f| f.id.clone()).collect();
    for field in &mut c.fields {
        if old.field_by_id(&field.id).is_some() {
            continue;
        }
        let Some(stored) = old.field(field.name.trim()) else {
            continue;
        };
        let replaces = source == Source::Save
            && (stored.type_name() != field.type_name()
                || (field.is_generated() && !stored.is_generated()));
        if !replaces && claimed.insert(stored.id.clone()) {
            field.id = stored.id.clone();
        }
    }
}

/// Like [`prepare`], for a new system collection (whose name starts with `_`).
pub fn prepare_system(c: &mut Collection, registry: &Registry) -> Errors {
    prepare_inner(c, None, registry, true)
}

fn prepare_inner(
    c: &mut Collection,
    old: Option<&Collection>,
    registry: &Registry,
    new_system: bool,
) -> Errors {
    let mut errors = Errors::new();

    // identity
    match old {
        Some(old) => {
            c.id = old.id.clone();
            c.system = old.system;
            c.created = old.created.clone();
        }
        None => {
            if c.id.is_empty() {
                c.id = format!("pbc_{}", ids::random_id(10));
            } else if c.id.len() > 100
                || !c
                    .id
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                errors.invalid("id", "Must contain only letters, digits and underscores.");
            } else if registry.by_id(&c.id).is_some() {
                errors.invalid("id", "The collection id is already in use.");
            }
            c.system = new_system;
        }
    }

    c.name = c.name.trim().to_string();
    let system_name = c.system && old.is_none_or(|old| old.name == c.name);
    if old.is_some_and(|old| old.system && old.name != c.name) {
        errors.invalid("name", "System collections can't be renamed.");
    } else if c.name.is_empty() {
        errors.add("name", "validation_required", "Cannot be blank.");
    } else if !system_name && !valid_name(&c.name) {
        errors.invalid(
            "name",
            format!(
                "Must contain only letters, digits and underscores, must not start with \
                 an underscore and must be at most {MAX_NAME_LENGTH} characters."
            ),
        );
    } else if registry
        .all()
        .iter()
        .any(|other| other.id != c.id && other.name.eq_ignore_ascii_case(&c.name))
    {
        errors.invalid(
            "name",
            "The collection name must be unique (case insensitive).",
        );
    } else if registry.all().iter().any(|other| {
        other.id != c.id && exclusion_names(other).any(|n| n.eq_ignore_ascii_case(&c.name))
    }) {
        // an exclude constraint is an index of that name, in the tables' namespace
        errors.invalid("name", "An exclude constraint has this name.");
    } else if old.is_none_or(|old| !old.name.eq_ignore_ascii_case(&c.name))
        && registry
            .all()
            .iter()
            .any(|other| other.id != c.id && index_named(other, &c.name))
    {
        // (so is an index; checked for a new name only, so that a collection saved before this
        // check, beside an index of its name in another case, can still be changed)
        errors.invalid("name", "An index has this name.");
    } else if let Some(old) = old
        && !old.name.eq_ignore_ascii_case(&c.name)
        && let Some((_, what)) = made_relations(old)
            .into_iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(&c.name))
    {
        // (the table keeps them when it is renamed: they still hold their names)
        errors.invalid(
            "name",
            format!("PostgreSQL gives this name to the {what} of this collection's table."),
        );
    } else if old.is_none_or(|old| !old.name.eq_ignore_ascii_case(&c.name))
        && let Some((other, what)) = registry
            .all()
            .iter()
            .filter(|other| other.id != c.id)
            .find_map(|other| {
                let (_, what) = made_relations(other)
                    .into_iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&c.name))?;
                Some((other.name.clone(), what))
            })
    {
        // (and so are the relations PostgreSQL makes and names itself)
        errors.invalid(
            "name",
            format!("PostgreSQL gives this name to the {what} of {other:?}."),
        );
    }

    if let Some(old) = old {
        if old.kind != c.kind {
            errors.invalid("type", "The collection type can't be changed.");
        }
    }
    if c.is_view() {
        // fields come from the query (see `view::infer_fields`)
        if let Err(message) = super::view::check_query(c.view_query.as_deref().unwrap_or_default())
        {
            errors.invalid("viewQuery", message);
        }
        c.create_rule = None;
        c.update_rule = None;
        c.delete_rule = None;
        if !c.materialized && !c.indexes.is_empty() {
            errors.invalid("indexes", "Only materialized views can have indexes.");
        }
        if !c.refresh_cron.trim().is_empty()
            && crate::cron::Schedule::parse(&c.refresh_cron).is_none()
        {
            errors.invalid("refreshCron", "Invalid cron expression.");
        }
    } else {
        c.view_query = None;
    }
    prepare_auth(c, &mut errors);
    keep_client_secrets(c, old);
    prepare_fields(c, old, registry, &mut errors);
    validate_rules(c, registry, &mut errors);
    prepare_indexes(c, old, registry, &mut errors);
    validate_time_series(c, old, registry, &mut errors);
    prepare_constraints(c, registry, &mut errors);
    validate_auth_options(c, old, registry, &mut errors);

    errors
}

/// OAuth2 client secrets aren't returned by the API, so an empty one on update keeps the
/// stored secret of the provider with the same name.
fn keep_client_secrets(c: &mut Collection, old: Option<&Collection>) {
    let (Some(auth), Some(old)) = (c.auth.as_mut(), old.and_then(|o| o.auth_options())) else {
        return;
    };
    for provider in &mut auth.oauth2.providers {
        if provider.client_secret.is_empty() {
            if let Some(stored) = old
                .oauth2
                .providers
                .iter()
                .find(|p| p.name == provider.name)
            {
                provider.client_secret = stored.client_secret.clone();
            }
        }
    }
}

/// Adds the auth system fields and default options to auth collections.
fn prepare_auth(c: &mut Collection, errors: &mut Errors) {
    if !c.is_auth() {
        c.auth = None;
        if c.fields
            .iter()
            .any(|f| matches!(f.kind, FieldKind::Password(_)))
        {
            errors.invalid(
                "fields",
                "Password fields can only be used in auth collections.",
            );
        }
        return;
    }
    if c.auth.is_none() {
        c.auth = Some(AuthOptions::default());
    }
    if c.field("id").is_none() {
        c.fields.insert(0, default_id_field());
    }
    for default in default_auth_fields() {
        match c
            .fields
            .iter_mut()
            .find(|f| f.name.eq_ignore_ascii_case(&default.name))
        {
            None => c.fields.push(default),
            Some(existing) => {
                if existing.type_name() != default.type_name() {
                    errors.invalid(
                        "fields",
                        format!(
                            "The {:?} field must be of type {}.",
                            default.name,
                            default.type_name()
                        ),
                    );
                    continue;
                }
                existing.name = default.name.clone();
                existing.system = true;
                existing.hidden = default.hidden;
                match &mut existing.kind {
                    FieldKind::Password(o) => o.required = true,
                    FieldKind::Text(o) if existing.name == FIELD_TOKEN_KEY => {
                        o.required = true;
                        if o.autogenerate_pattern.is_empty() {
                            o.autogenerate_pattern = "[a-zA-Z0-9]{50}".into();
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let passwords = c
        .fields
        .iter()
        .filter(|f| matches!(f.kind, FieldKind::Password(_)))
        .count();
    if passwords > 1 {
        errors.invalid(
            "fields",
            "Auth collections can only have the system password field.",
        );
    }
}

fn validate_auth_options(
    c: &Collection,
    old: Option<&Collection>,
    registry: &Registry,
    errors: &mut Errors,
) {
    let Some(auth) = c.auth_options() else { return };

    let tokens = [
        ("authToken", &auth.auth_token),
        ("passwordResetToken", &auth.password_reset_token),
        ("emailChangeToken", &auth.email_change_token),
        ("verificationToken", &auth.verification_token),
        ("fileToken", &auth.file_token),
    ];
    for (name, token) in tokens {
        if !(MIN_TOKEN_DURATION..=MAX_TOKEN_DURATION).contains(&token.duration) {
            errors.invalid(
                format!("{name}.duration"),
                format!("Must be between {MIN_TOKEN_DURATION} and {MAX_TOKEN_DURATION} seconds."),
            );
        }
    }

    // identity fields must be unique, otherwise a login could match several records
    let indexes: Vec<Index> = c
        .indexes
        .iter()
        .filter_map(|raw| Index::parse(raw).ok())
        .collect();
    if auth.password_auth.identity_fields.is_empty() && auth.password_auth.enabled {
        errors.add(
            "passwordAuth.identityFields",
            "validation_required",
            "Cannot be blank.",
        );
    }
    for name in &auth.password_auth.identity_fields {
        // a collection saved under earlier rules is held to the whole of this one only once
        // its identity fields or indexes change
        let kept = old.is_some_and(|o| {
            o.indexes == c.indexes
                && o.auth_options()
                    .is_some_and(|a| a.password_auth.identity_fields.contains(name))
        });
        let ok = match c.field(name) {
            Some(f) if f.name == FIELD_EMAIL => true,
            Some(f) if f.storage() == Storage::Text && !f.is_secret() => indexes
                .iter()
                .any(|i| i.unique_on(&f.name).is_some() && (kept || i.covers_non_empty(&f.name))),
            _ => false,
        };
        if !ok {
            errors.invalid(
                "passwordAuth.identityFields",
                format!(
                    "{name:?} must be a text field with a unique index over every record that \
                     has a value (no condition, or only {name} != '')."
                ),
            );
        }
    }

    let mut request = RequestInfo::new("GET");
    request.registry = Some(std::sync::Arc::new(registry.clone()));
    let scope = Scope {
        collection: c,
        alias: "t",
        request: &request,
        allow_hidden: true,
    };
    for (key, rule) in [
        ("authRule", auth.auth_rule.as_deref()),
        ("manageRule", auth.manage_rule.as_deref()),
        ("mfa.rule", Some(auth.mfa.rule.as_str())),
    ] {
        if let Some(rule) = rule.filter(|r| !r.trim().is_empty()) {
            if let Err(e) = check_rule(rule, &scope) {
                errors.invalid(key, format!("Invalid rule: {e}."));
            }
        }
    }

    validate_auth_methods(c, auth, errors);
}

const MIN_AUTH_METHOD_DURATION: i64 = 10;
const MAX_AUTH_METHOD_DURATION: i64 = 86_400;

fn valid_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url.contains(char::is_whitespace)
}

fn validate_auth_methods(c: &Collection, auth: &AuthOptions, errors: &mut Errors) {
    let duration_range = MIN_AUTH_METHOD_DURATION..=MAX_AUTH_METHOD_DURATION;
    let duration_message = format!(
        "Must be between {MIN_AUTH_METHOD_DURATION} and {MAX_AUTH_METHOD_DURATION} seconds."
    );

    if auth.otp.enabled {
        if !duration_range.contains(&auth.otp.duration) {
            errors.invalid("otp.duration", duration_message.clone());
        }
        if !(4..=32).contains(&auth.otp.length) {
            errors.invalid("otp.length", "Must be between 4 and 32.");
        }
        if auth.otp.email_template.subject.trim().is_empty() {
            errors.add(
                "otp.emailTemplate.subject",
                "validation_required",
                "Cannot be blank.",
            );
        }
        if !auth.otp.email_template.body.contains("{OTP}") {
            errors.invalid(
                "otp.emailTemplate.body",
                "Must contain the {OTP} placeholder.",
            );
        }
    }

    if auth.auth_alert.enabled {
        let t = &auth.auth_alert.email_template;
        for (key, value) in [("subject", &t.subject), ("body", &t.body)] {
            if value.trim().is_empty() {
                errors.add(
                    format!("authAlert.emailTemplate.{key}"),
                    "validation_required",
                    "Cannot be blank.",
                );
            }
        }
    }

    if auth.mfa.enabled {
        if !duration_range.contains(&auth.mfa.duration) {
            errors.invalid("mfa.duration", duration_message);
        }
        let methods = [
            auth.password_auth.enabled,
            auth.oauth2.enabled,
            auth.otp.enabled,
        ];
        if methods.iter().filter(|enabled| **enabled).count() < 2 {
            errors.invalid(
                "mfa.enabled",
                "MFA requires at least 2 enabled authentication methods.",
            );
        }
    }

    let oauth2 = &auth.oauth2;
    let mut names = HashSet::new();
    for (i, provider) in oauth2.providers.iter().enumerate() {
        let key = |name: &str| format!("oauth2.providers.{i}.{name}");
        if !crate::oauth2::is_known(&provider.name) {
            errors.invalid(
                key("name"),
                format!("Unknown provider {:?}.", provider.name),
            );
            continue;
        }
        if !names.insert(provider.name.as_str()) {
            errors.invalid(key("name"), "Each provider can only be added once.");
        }
        if provider.client_id.trim().is_empty() {
            errors.add(key("clientId"), "validation_required", "Cannot be blank.");
        }
        if provider.client_secret.trim().is_empty() {
            errors.add(
                key("clientSecret"),
                "validation_required",
                "Cannot be blank.",
            );
        }
        // an OpenID Connect provider without a user info URL is read from its id_token
        for (name, url, required) in [
            ("authURL", &provider.auth_url, true),
            ("tokenURL", &provider.token_url, true),
            ("userInfoURL", &provider.user_info_url, false),
        ] {
            if url.is_empty() {
                if required && crate::oauth2::needs_urls(&provider.name) {
                    errors.add(key(name), "validation_required", "Cannot be blank.");
                }
            } else if !valid_url(url) {
                errors.invalid(key(name), "Must be an http(s) URL.");
            }
        }
        match provider.extra.get("jwksURL") {
            None | Some(serde_json::Value::Null) => {}
            Some(serde_json::Value::String(url)) if url.is_empty() || valid_url(url) => {}
            Some(_) => errors.invalid(key("extra.jwksURL"), "Must be an http(s) URL."),
        }
        match provider.extra.get("requireSignature") {
            None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false)) => {}
            Some(serde_json::Value::Bool(true)) => {
                let keys = provider
                    .extra
                    .get("jwksURL")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if keys.is_empty() && provider.name != "apple" {
                    errors.invalid(
                        key("extra.jwksURL"),
                        "Required when extra.requireSignature is set.",
                    );
                }
                // a signature only means something when the keys and the token come over TLS:
                // on a plain address, whoever is on the path can supply both
                let plain = |url: &str| {
                    !url.is_empty() && !url.to_ascii_lowercase().starts_with("https://")
                };
                if plain(keys) {
                    errors.invalid(
                        key("extra.jwksURL"),
                        "Must be an https:// address when extra.requireSignature is set.",
                    );
                }
                if plain(&provider.user_info_url) {
                    errors.invalid(
                        key("userInfoURL"),
                        "Must be an https:// address when extra.requireSignature is set (and leave it empty to take the user from the signed token).",
                    );
                }
                if plain(&provider.token_url) {
                    errors.invalid(
                        key("tokenURL"),
                        "Must be an https:// address when extra.requireSignature is set.",
                    );
                }
            }
            Some(_) => errors.invalid(key("extra.requireSignature"), "Must be true or false."),
        }
    }
    if oauth2.enabled && oauth2.providers.is_empty() {
        errors.add(
            "oauth2.providers",
            "validation_required",
            "Cannot be blank.",
        );
    }
    let mapped = &oauth2.mapped_fields;
    for (name, field) in [
        ("id", &mapped.id),
        ("name", &mapped.name),
        ("username", &mapped.username),
        ("avatarURL", &mapped.avatar_url),
    ] {
        let ok = field.is_empty()
            || c.field(field).is_some_and(|f| {
                !f.system
                    && match &f.kind {
                        FieldKind::File(_) => name == "avatarURL",
                        kind => {
                            f.storage() == Storage::Text && !matches!(kind, FieldKind::Password(_))
                        }
                    }
            });
        if !ok {
            errors.invalid(
                format!("oauth2.mappedFields.{name}"),
                format!("{field:?} must be a non-system text field of the collection."),
            );
        }
    }
}

fn prepare_fields(
    c: &mut Collection,
    old: Option<&Collection>,
    registry: &Registry,
    errors: &mut Errors,
) {
    if old.is_none() && c.field("id").is_none() {
        c.fields.insert(0, default_id_field());
    }
    if c.fields.len() > MAX_FIELDS {
        errors.invalid(
            "fields",
            format!("A collection can have at most {MAX_FIELDS} fields."),
        );
        return;
    }

    let mut names = HashSet::new();
    let mut field_ids = HashSet::new();
    let collection_id = c.id.clone();
    let is_auth = c.is_auth();

    for (i, field) in c.fields.iter_mut().enumerate() {
        let path = |key: &str| format!("fields.{i}.{key}");

        if field.id.is_empty() {
            field.id = format!("{}{}", field.type_name(), ids::random_id(10));
        } else if field.id.len() > 100
            || !field
                .id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            errors.invalid(
                path("id"),
                "Must contain only letters, digits and underscores.",
            );
        }
        if !field_ids.insert(field.id.clone()) {
            errors.invalid(path("id"), "Duplicated field id.");
        }

        field.name = field.name.trim().to_string();
        let is_id_field = field.name == "id";
        if field.name.is_empty() {
            errors.add(path("name"), "validation_required", "Cannot be blank.");
        } else if !valid_name(&field.name) {
            errors.invalid(
                path("name"),
                "Must contain only letters, digits and underscores and must not start with an underscore.",
            );
        } else if RESERVED_FIELD_NAMES.contains(&field.name.to_ascii_lowercase().as_str())
            || SYSTEM_COLUMNS.contains(&field.name.as_str())
        {
            errors.invalid(path("name"), "The name is reserved.");
        } else if !names.insert(field.name.to_ascii_lowercase()) {
            errors.invalid(path("name"), "Duplicated field name.");
        }

        // the primary key is the "id" text field and nothing else
        if field.is_primary_key() != is_id_field {
            if is_id_field {
                errors.invalid(
                    path("type"),
                    "The id field must be a text field with primaryKey enabled.",
                );
            } else {
                errors.invalid(
                    path("primaryKey"),
                    "Only the id field can be the primary key.",
                );
            }
        }
        if is_id_field {
            field.system = true;
            field.hidden = false;
            if let FieldKind::Text(o) = &mut field.kind {
                o.required = true;
            }
        }

        widen_for_uuids(field);
        validate_options(field, &collection_id, is_auth, registry, &path, errors);

        // existing fields keep their type
        if let Some(previous) = old.and_then(|o| o.field_by_id(&field.id)) {
            if let (FieldKind::Number(before), FieldKind::Number(after)) =
                (&previous.kind, &field.kind)
            {
                if before.storage != after.storage {
                    errors.invalid(path("storage"), "Can't be changed for an existing field.");
                } else if before.scale != after.scale {
                    errors.invalid(path("scale"), "Can't be changed for an existing field.");
                } else if after.precision < before.precision {
                    errors.invalid(path("precision"), "Can't be lowered for an existing field.");
                }
            }
            if let (FieldKind::Vector(before), FieldKind::Vector(after)) =
                (&previous.kind, &field.kind)
                && before.dimensions != after.dimensions
            {
                errors.invalid(
                    path("dimensions"),
                    "Can't be changed for an existing field.",
                );
            }
            if let (FieldKind::Geography(before), FieldKind::Geography(after)) =
                (&previous.kind, &field.kind)
                && !after.shape.is_empty()
                && before.shape != after.shape
            {
                errors.invalid(path("shape"), "Can only be lifted for an existing field.");
            }
            if previous.type_name() != field.type_name() {
                errors.invalid(
                    path("type"),
                    "The type of an existing field can't be changed.",
                );
            } else if let (FieldKind::Relation(a), FieldKind::Relation(b)) =
                (&previous.kind, &field.kind)
            {
                if a.collection_id != b.collection_id {
                    errors.invalid(
                        path("collectionId"),
                        "The related collection of an existing field can't be changed.",
                    );
                }
            }
            if previous.system && previous.name != field.name {
                errors.invalid(path("name"), "System fields can't be renamed.");
            }
            // the flag isn't the client's to clear: a system field stays one
            if previous.system {
                field.system = true;
            }
        }
    }

    if let Some(old) = old {
        for previous in old.fields.iter().filter(|f| f.system) {
            if c.field_by_id(&previous.id).is_none() {
                errors.invalid(
                    "fields",
                    format!("The system field {:?} can't be removed.", previous.name),
                );
            }
        }
    }
    check_generated(c, old, errors);
    if !c
        .fields
        .iter()
        .any(|f| f.name == "id" && f.is_primary_key())
    {
        errors.invalid(
            "fields",
            "The collection must have an \"id\" text primary key field.",
        );
    }
}

fn validate_options(
    field: &mut Field,
    collection_id: &str,
    is_auth: bool,
    registry: &Registry,
    path: &dyn Fn(&str) -> String,
    errors: &mut Errors,
) {
    match &mut field.kind {
        FieldKind::Text(o) => {
            if o.max > 0 && o.min > o.max {
                errors.invalid(path("min"), "Must be less than or equal to max.");
            }
            if !o.pattern.is_empty() && regex::Regex::new(&o.pattern).is_err() {
                errors.invalid(path("pattern"), "Invalid regular expression.");
            }
            // the id and an auth collection's token key
            let exact = o.primary_key || (is_auth && field.name == FIELD_TOKEN_KEY);
            if o.case_insensitive && exact {
                errors.invalid(path("caseInsensitive"), "This field is compared as it is.");
            }
            match o.autogenerate.as_str() {
                "" => {}
                AUTOGENERATE_UUIDV7 => {
                    let value = serde_json::Value::String(ids::uuid_v7());
                    if let Err(e) = crate::records::values::validate_value(field, &value) {
                        errors.add(
                            path("autogenerate"),
                            "validation_invalid_autogenerate_value",
                            format!("The field doesn't accept such a value: {}", e.1),
                        );
                    }
                }
                _ => errors.add(
                    path("autogenerate"),
                    "validation_invalid_autogenerate",
                    "Must be \"uuidv7\" or empty.",
                ),
            }
            let FieldKind::Text(o) = &field.kind else {
                return;
            };
            if !o.autogenerate_pattern.is_empty() {
                check_autogenerate(field, path, errors);
            }
        }
        FieldKind::Editor(o) => {
            if o.max_size < 0 {
                errors.invalid(path("maxSize"), "Must be 0 or more.");
            }
        }
        FieldKind::Vector(o) => {
            if !(1..=MAX_DIMENSIONS).contains(&o.dimensions) {
                errors.invalid(
                    path("dimensions"),
                    format!("Must be 1 to {MAX_DIMENSIONS}."),
                );
            }
        }
        FieldKind::Geography(o) => {
            if !o.shape.is_empty() && !crate::geo::SHAPES.contains(&o.shape.as_str()) {
                errors.invalid(
                    path("shape"),
                    format!("Must be empty or one of {}.", crate::geo::SHAPES.join(", ")),
                );
            }
        }
        FieldKind::Json(o) => {
            if o.max_size < 0 {
                errors.invalid(path("maxSize"), "Must be 0 or more.");
            }
        }
        FieldKind::Number(o) => {
            if let (Some(min), Some(max)) = (o.min, o.max) {
                if min > max {
                    errors.invalid(path("min"), "Must be less than or equal to max.");
                }
            }
            if o.min.is_some_and(|v| !v.is_finite()) || o.max.is_some_and(|v| !v.is_finite()) {
                errors.invalid(path("min"), "Must be a finite number.");
            }
            match o.storage.as_str() {
                STORAGE_DECIMAL => {
                    if !(1..=decimal::MAX_PRECISION).contains(&o.precision) {
                        errors.invalid(
                            path("precision"),
                            format!("Must be from 1 to {}.", decimal::MAX_PRECISION),
                        );
                    } else if o.scale > o.precision {
                        errors.invalid(path("scale"), "Must not be more than the precision.");
                    }
                }
                "" | STORAGE_BIGINT => {
                    for (key, set) in [("precision", o.precision), ("scale", o.scale)] {
                        if set != 0 {
                            errors.invalid(path(key), "Only a decimal has it.");
                        }
                    }
                }
                _ => errors.invalid(path("storage"), "Must be \"bigint\", \"decimal\" or empty."),
            }
        }
        FieldKind::Email(o) | FieldKind::Url(o) => {
            if !o.except_domains.is_empty() && !o.only_domains.is_empty() {
                errors.invalid(
                    path("onlyDomains"),
                    "Can't be used together with exceptDomains.",
                );
            }
            if o.except_domains
                .iter()
                .chain(&o.only_domains)
                .any(|d| d.trim().is_empty())
            {
                errors.invalid(path("onlyDomains"), "Domains can't be blank.");
            }
        }
        FieldKind::Date(o) => {
            let mut parsed = [None, None];
            for (i, (key, value)) in [("min", &mut o.min), ("max", &mut o.max)]
                .into_iter()
                .enumerate()
            {
                if value.trim().is_empty() {
                    value.clear();
                    continue;
                }
                match datetime::parse(value) {
                    Some(dt) => {
                        *value = datetime::format(&dt);
                        parsed[i] = Some(dt);
                    }
                    None => errors.invalid(path(key), "Must be a valid date."),
                }
            }
            if let [Some(min), Some(max)] = parsed {
                if min > max {
                    errors.invalid(path("min"), "Must be before max.");
                }
            }
        }
        FieldKind::Select(o) => {
            if o.max_select == 0 {
                o.max_select = 1;
            }
            if o.values.is_empty() {
                errors.add(path("values"), "validation_required", "Cannot be blank.");
            }
            let mut seen = HashSet::new();
            for v in &o.values {
                if v.is_empty() || !seen.insert(v.as_str()) {
                    errors.invalid(path("values"), "Values must be unique and non-empty.");
                    break;
                }
            }
            if !o.values.is_empty() && o.max_select > o.values.len() {
                errors.invalid(
                    path("maxSelect"),
                    "Must be less than or equal to the number of values.",
                );
            }
        }
        FieldKind::Relation(o) => {
            if o.max_select == 0 {
                o.max_select = 1;
            }
            if o.min_select > o.max_select {
                errors.invalid(
                    path("minSelect"),
                    "Must be less than or equal to maxSelect.",
                );
            }
            if o.collection_id.is_empty() {
                errors.add(
                    path("collectionId"),
                    "validation_required",
                    "Cannot be blank.",
                );
            } else if o.collection_id != collection_id && registry.by_id(&o.collection_id).is_none()
            {
                errors.invalid(
                    path("collectionId"),
                    "The related collection doesn't exist.",
                );
            }
        }
        FieldKind::Password(o) => {
            if o.max > 0 && o.min > o.max {
                errors.invalid(path("min"), "Must be less than or equal to max.");
            }
            if o.max > 71 {
                errors.invalid(path("max"), "Must be at most 71 (the bcrypt limit).");
            }
            if o.cost != 0 && !(4..=31).contains(&o.cost) {
                errors.invalid(path("cost"), "Must be between 4 and 31.");
            }
            if !o.pattern.is_empty() && regex::Regex::new(&o.pattern).is_err() {
                errors.invalid(path("pattern"), "Invalid regular expression.");
            }
        }
        FieldKind::File(o) => {
            if o.max_select == 0 {
                o.max_select = 1;
            }
            if o.max_size < 0 {
                errors.invalid(path("maxSize"), "Must be 0 or more.");
            }
            if o.mime_types.iter().any(|m| !m.contains('/')) {
                errors.invalid(path("mimeTypes"), "Must be MIME types like image/png.");
            }
            if let Some(bad) = o
                .thumbs
                .iter()
                .find(|t| crate::records::files::ThumbSize::parse(t).is_none())
            {
                errors.invalid(
                    path("thumbs"),
                    format!("Invalid thumb size {bad:?} (e.g. 100x100, 0x300, 200x100f)."),
                );
            }
        }
        FieldKind::Bool(_) | FieldKind::Autodate(_) | FieldKind::GeoPoint(_) => {}
    }
}

/// The most numbers a pgvector column holds.
const MAX_DIMENSIONS: u32 = 16_000;

/// The longest collection id a time-series collection can have: its partitions' names, which
/// start with it, have to fit PostgreSQL's limit.
const MAX_PARTITIONED_ID: usize = 40;
/// The fewest random bits in a generated id of a time series.
const MIN_ID_BITS: f64 = 64.0;

fn validate_time_series(
    c: &Collection,
    old: Option<&Collection>,
    registry: &Registry,
    errors: &mut Errors,
) {
    let was = old.and_then(|o| o.time_series.as_ref());
    if old.is_some() && was.is_some() != c.time_series.is_some() {
        errors.invalid(
            "timeSeries",
            "A collection is made as a time series or not: this can't change.",
        );
        return;
    }
    // (a time series may point to itself, which isn't in the registry when it is made)
    let to_time_series = c.fields.iter().any(|f| {
        matches!(&f.kind, FieldKind::Relation(o) if (o.collection_id == c.id
            && c.time_series.is_some())
            || registry
                .by_id(&o.collection_id)
                .is_some_and(|t| t.time_series.is_some()))
    });
    if to_time_series {
        errors.invalid(
            "fields",
            "Relations can't point to a time series: its old records go without notice.",
        );
    }
    let Some(options) = &c.time_series else {
        return;
    };
    if c.kind != CollectionKind::Base || c.system {
        errors.invalid("timeSeries", "Only base collections can be time series.");
        return;
    }
    if c.id.len() > MAX_PARTITIONED_ID {
        errors.invalid(
            "id",
            format!("A time series' id is at most {MAX_PARTITIONED_ID} characters."),
        );
    }
    if let Some(was) = was
        && (was.field != options.field
            || was.interval != options.interval
            || was.engine != options.engine)
    {
        errors.invalid(
            "timeSeries",
            "The field, the interval and the engine can't change.",
        );
    }
    if options.compress_after_days > 0 && options.engine != Engine::Timescaledb {
        errors.invalid(
            "timeSeries.compressAfterDays",
            "Only a time series kept by TimescaleDB (engine \"timescaledb\") is compressed.",
        );
    }
    if options.compress_after_days > MAX_RETENTION_DAYS {
        errors.invalid(
            "timeSeries.compressAfterDays",
            format!("Must be at most {MAX_RETENTION_DAYS}."),
        );
    }
    // TimescaleDB takes neither change while the table is compressed; turning compression off
    // in the same change decompresses it first
    let compressed = |o: &TimeSeriesOptions| o.compress_after_days > 0;
    if let Some(old) = old
        && was.is_some_and(compressed)
        && compressed(options)
    {
        let changed: Vec<usize> = c
            .fields
            .iter()
            .enumerate()
            .filter(|(_, f)| match old.field_by_id(&f.id) {
                Some(o) => o.column_type() != f.column_type() || o.generated != f.generated,
                None => f.is_generated(),
            })
            .map(|(i, _)| i)
            .collect();
        for i in changed {
            errors.invalid(
                format!("fields.{i}"),
                "A compressed time series takes no new type for a field, and no new computed \
                 field: set compressAfterDays to 0 first.",
            );
        }
    }
    let time = c.fields.iter().find(|f| f.name == options.field);
    let fixed = time.is_some_and(|f| match &f.kind {
        FieldKind::Autodate(o) => o.on_create && !o.on_update,
        FieldKind::Date(o) => o.required,
        _ => false,
    });
    if !fixed || time.is_some_and(|f| !f.generated.is_empty()) {
        errors.invalid(
            "timeSeries.field",
            "Name a required date field, or an autodate field set on create only.",
        );
    }
    // the column the table is partitioned by is that of the field it was made with
    if let Some(old) = old
        && let Some(made) = old.field(&options.field)
        && time.is_none_or(|f| f.id != made.id)
    {
        errors.invalid("timeSeries.field", "The time field can't be replaced.");
    }
    // nothing keeps two records of different times from having one id: it has to be too
    // random to repeat
    if let Some((i, FieldKind::Text(o))) = c
        .fields
        .iter()
        .enumerate()
        .find(|(_, f)| f.is_primary_key())
        .map(|(i, f)| (i, &f.kind))
        && o.autogenerate != AUTOGENERATE_UUIDV7
        && ids::pattern_bits(&o.autogenerate_pattern).is_none_or(|bits| bits < MIN_ID_BITS)
    {
        errors.invalid(
            format!("fields.{i}.autogeneratePattern"),
            format!(
                "A time series' ids are generated: autogenerate \"uuidv7\", or a pattern like \
                 [a-z0-9]{{15}} giving at least {MIN_ID_BITS} random bits."
            ),
        );
    }
    if options.retention_days > MAX_RETENTION_DAYS {
        errors.invalid(
            "timeSeries.retentionDays",
            format!("Must be at most {MAX_RETENTION_DAYS}."),
        );
    }
    if c.fields
        .iter()
        .any(|f| matches!(f.kind, FieldKind::File(_)))
    {
        errors.invalid(
            "timeSeries",
            "A time series can't have file fields: the files of dropped records would stay.",
        );
    }
    for (i, raw) in c.indexes.iter().enumerate() {
        if let Ok(index) = Index::parse(raw)
            && index.unique
            && !index
                .columns
                .iter()
                .any(|column| column.name == options.field)
        {
            errors.invalid(
                format!("indexes.{i}"),
                format!(
                    "A unique index of a time series includes {}.",
                    options.field
                ),
            );
        }
        // TimescaleDB writes no column of a unique index in a compressed chunk, and an update
        // of a record writes all its fields
        if options.compress_after_days > 0 && Index::parse(raw).is_ok_and(|index| index.unique) {
            errors.invalid(
                format!("indexes.{i}"),
                "A compressed time series takes no unique index: TimescaleDB can't change its \
                 records' fields in a compressed chunk. Drop the index, or set \
                 compressAfterDays to 0.",
            );
        }
    }
}

/// The longest history retention, in days (a hundred years).
const MAX_RETENTION_DAYS: u32 = 36_500;

/// Whether a rule compiles, and compares nothing that has no meaning.
fn check_rule(rule: &str, scope: &Scope) -> Result<(), CompileError> {
    let expr = parse(rule).map_err(|e| CompileError(e.0))?;
    compile_saving(&expr, scope, &mut Params::default())?;
    check_list_comparisons(&expr, scope)
}

/// Lets a migration store the rules with back-relations that releases up to 2.8.4 saved and
/// wrote into migration files: they refuse what they are for. (Each is logged.)
pub(crate) fn keep_back_relations(errors: &mut Errors, what: &str) {
    let start = format!("Invalid rule: {}", crate::filter::compile::BACK_RELATION);
    errors.retain(|field, issue| {
        let refused = issue.message.starts_with(&start);
        if refused {
            tracing::warn!(
                what,
                field,
                "a migration stored a rule that uses a back-relation, which refuses what it \
                 is for: {}",
                issue.message
            );
        }
        !refused
    });
}

/// The rules of a stored collection that read a back-relation, which refuse what they are for
/// (releases up to 2.8.4 saved some): by the name the API has for each.
pub(crate) fn back_relation_rules(c: &Collection, registry: &Registry) -> Vec<&'static str> {
    let mut request = RequestInfo::new("GET");
    request.registry = Some(std::sync::Arc::new(registry.clone()));
    let scope = Scope {
        collection: c,
        alias: "t",
        request: &request,
        allow_hidden: true,
    };
    let auth = c.auth_options();
    RuleAction::ALL
        .iter()
        .map(|&action| (action.json_name(), c.rule(action)))
        .chain([
            ("authRule", auth.and_then(|a| a.auth_rule.as_deref())),
            ("manageRule", auth.and_then(|a| a.manage_rule.as_deref())),
            ("mfa.rule", auth.map(|a| a.mfa.rule.as_str())),
            (
                "history.rule",
                c.history.as_ref().and_then(|h| h.rule.as_deref()),
            ),
        ])
        .filter(|(_, rule)| {
            rule.is_some_and(|rule| {
                !rule.trim().is_empty()
                    && check_rule(rule, &scope).is_err_and(|e| e.is_back_relation())
            })
        })
        .map(|(name, _)| name)
        .collect()
}

fn validate_history(c: &Collection, scope: &Scope, errors: &mut Errors) {
    let Some(history) = &c.history else {
        return;
    };
    if c.is_view() || c.system {
        errors.invalid("history", "View and system collections keep no history.");
        return;
    }
    if history.retention_days > MAX_RETENTION_DAYS {
        errors.invalid(
            "history.retentionDays",
            format!("Must be at most {MAX_RETENTION_DAYS}."),
        );
    }
    if let Some(rule) = history.rule.as_deref().filter(|r| !r.trim().is_empty())
        && let Err(e) = check_rule(rule, scope)
    {
        errors.invalid("history.rule", format!("Invalid rule: {e}."));
    }
}

fn validate_rules(c: &Collection, registry: &Registry, errors: &mut Errors) {
    let mut request = RequestInfo::new("GET");
    request.registry = Some(std::sync::Arc::new(registry.clone()));
    let scope = Scope {
        collection: c,
        alias: "t",
        request: &request,
        allow_hidden: true,
    };
    validate_history(c, &scope, errors);
    for action in RuleAction::ALL {
        // the superusers' own rules stay null (superusers only): anything else would let a
        // request create, list or change superuser accounts
        if c.is_superusers() && c.rule(action).is_some() {
            errors.invalid(
                action.json_name(),
                "The _superusers collection's rules must stay null (superusers only).",
            );
            continue;
        }
        // nobody creates or edits the links between accounts and providers through the API: an
        // open rule would let a request link its own provider account to any record
        if c.id == super::system::EXTERNAL_AUTHS_COLLECTION_ID
            && matches!(action, RuleAction::Create | RuleAction::Update)
            && c.rule(action).is_some()
        {
            errors.invalid(
                action.json_name(),
                "The _externalAuths collection's create and update rules must stay null.",
            );
            continue;
        }
        if let Some(rule) = c.rule(action) {
            if rule.trim().is_empty() {
                continue;
            }
            if let Err(e) = check_rule(rule, &scope) {
                errors.invalid(action.json_name(), format!("Invalid rule: {e}."));
            }
        }
    }
    // the manage rule would let a request change other superusers' email and password
    if c.is_superusers() && c.auth.as_ref().is_some_and(|a| a.manage_rule.is_some()) {
        errors.invalid(
            "manageRule",
            "The _superusers collection's manageRule must stay null (superusers only).",
        );
    }
}

fn prepare_indexes(
    c: &mut Collection,
    old: Option<&Collection>,
    registry: &Registry,
    errors: &mut Errors,
) {
    let mut names = HashSet::new();
    // the fields of each fts() index: fts() finds an index by its fields, so a second one over
    // the same fields (in another language) would never be searched
    let mut searched = HashSet::new();
    let mut canonical = Vec::with_capacity(c.indexes.len());

    for (i, raw) in c.indexes.iter().enumerate() {
        let path = format!("indexes.{i}");
        let index = match Index::parse(raw) {
            Ok(index) => index,
            Err(e) => {
                errors.invalid(path, format!("Invalid index: {e}."));
                continue;
            }
        };

        // the table must be this collection (the old name is accepted on rename)
        let table = Index::table_of(raw).unwrap_or_default();
        let table_ok = table.eq_ignore_ascii_case(&c.name)
            || old.is_some_and(|o| table.eq_ignore_ascii_case(&o.name));
        if !table_ok {
            errors.invalid(
                path,
                format!("The index must be on the {:?} table.", c.name),
            );
            continue;
        }

        if index.name.starts_with('_') {
            errors.invalid(path, "Index names must not start with an underscore.");
            continue;
        }
        let lower = index.name.to_ascii_lowercase();
        let taken_elsewhere = registry.all().iter().filter(|o| o.id != c.id).any(|o| {
            o.name.eq_ignore_ascii_case(&index.name)
                || index_named(o, &index.name)
                || exclusion_names(o).any(|name| name.eq_ignore_ascii_case(&index.name))
        });
        if !names.insert(lower)
            || taken_elsewhere
            || index.name.eq_ignore_ascii_case(&c.name)
            || exclusion_names(c).any(|name| name.eq_ignore_ascii_case(&index.name))
        {
            errors.invalid(path, "The index name must be unique.");
            continue;
        }

        let mut index = index;
        let mut ok = true;
        // the columns of a partial index's condition are the collection's too: an unknown one
        // would fail in the database, as a server error (a JSON column may be tested there,
        // `WHERE meta IS NOT NULL`: only the indexed columns can't be JSON)
        for token in index.predicate.iter_mut().flatten() {
            if let Pred::Column(column) = token {
                match c.field(column) {
                    Some(f) => *column = f.name.clone(),
                    None => {
                        errors.invalid(&path, format!("Unknown column {column:?}."));
                        ok = false;
                    }
                }
            }
        }
        let method = index.method;
        for column in index.columns.iter_mut() {
            if let Err(message) = check_index_column(c, method, column) {
                errors.invalid(&path, message);
                ok = false;
            }
        }
        for column in index.include.iter_mut() {
            match c.field(column) {
                Some(f) => *column = f.name.clone(),
                None => {
                    errors.invalid(&path, format!("Unknown column {column:?}."));
                    ok = false;
                }
            }
        }
        if ok
            && let Some(IndexColumn {
                name,
                expression: Expression::Search { rest, .. },
                ..
            }) = index.columns.first()
        {
            let mut fields: Vec<String> = std::iter::once(name)
                .chain(rest)
                .map(|f| f.to_lowercase())
                .collect();
            fields.sort_unstable();
            if !searched.insert(fields) {
                errors.invalid(&path, "Only one fts() index can cover a set of fields.");
                ok = false;
            }
        }
        if ok {
            canonical.push(index.to_pocketbase_sql(&c.name));
        }
    }

    if errors.iter().all(|(p, _)| !p.starts_with("indexes")) {
        c.indexes = canonical;
    }
}

/// The names of a collection's exclusion constraints. PostgreSQL builds an index of each, named
/// after it, so they share one namespace with the schema's tables and indexes.
fn exclusion_names(c: &Collection) -> impl Iterator<Item = &str> {
    c.constraints
        .iter()
        .filter(|k| k.kind == ConstraintKind::Exclude)
        .map(|k| k.name.as_str())
}

fn prepare_constraints(c: &mut Collection, registry: &Registry, errors: &mut Errors) {
    if c.constraints.is_empty() {
        return;
    }
    if c.is_view() {
        errors.invalid("constraints", "View collections can't have constraints.");
        return;
    }
    if c.constraints.len() > MAX_CONSTRAINTS {
        errors.invalid(
            "constraints",
            format!("A collection has at most {MAX_CONSTRAINTS} constraints."),
        );
        return;
    }
    let mut constraints = std::mem::take(&mut c.constraints);
    let mut names = HashSet::new();
    for (i, constraint) in constraints.iter_mut().enumerate() {
        let path = format!("constraints.{i}");
        if let Err(message) = constraint.prepare(c) {
            errors.invalid(&path, message);
        }
        if !names.insert(constraint.name.to_lowercase()) {
            errors.invalid(&path, "Another constraint has this name.");
        } else if constraint.kind == ConstraintKind::Exclude && c.time_series.is_some() {
            // (its index would hold within each partition only)
            errors.invalid(
                &path,
                "A time-series collection can't have exclude constraints.",
            );
        } else if constraint.kind == ConstraintKind::Exclude {
            // (as index names: the system's own indexes start with one)
            if constraint.name.starts_with('_') {
                errors.invalid(
                    &path,
                    "Exclude constraint names must not start with an underscore.",
                );
            } else if exclusion_name_taken(c, registry, &constraint.name) {
                errors.invalid(
                    &path,
                    "An exclude constraint's name must not be that of a collection, an index or \
                     another collection's exclude constraint.",
                );
            }
        }
    }
    c.constraints = constraints;
}

/// Whether one of a collection's indexes is named `name` (case insensitive).
fn index_named(c: &Collection, name: &str) -> bool {
    c.indexes
        .iter()
        .any(|raw| Index::parse(raw).is_ok_and(|idx| idx.name.eq_ignore_ascii_case(name)))
}

/// The relations PostgreSQL makes for a collection's table and names after it, each with what
/// it is: the index of its primary key and, unless it is a time series (whose sequence is named
/// here, after its id), the sequence of its `_seq` column. Its partitions are named after its id
/// too, and its TOAST table lives in another schema.
fn made_relations(c: &Collection) -> Vec<(String, &'static str)> {
    if c.is_view() {
        return Vec::new();
    }
    let mut made = vec![(object_name(&c.name, None, "pkey"), "primary key")];
    if c.time_series.is_none() {
        made.push((object_name(&c.name, Some("_seq"), "seq"), "sequence"));
    }
    made
}

/// The name PostgreSQL makes of a table's name, a column's and a label (its `makeObjectName`):
/// joined with `_`, the longer of the two names shortened, a character at a time, until the
/// whole fits in 63 bytes.
fn object_name(table: &str, column: Option<&str>, label: &str) -> String {
    let overhead = label.len() + 1 + usize::from(column.is_some());
    let available = MAX_NAME_LENGTH.saturating_sub(overhead);
    let (mut a, mut b) = (table.len(), column.map_or(0, str::len));
    while a + b > available {
        if a > b {
            a -= 1;
        } else {
            b -= 1;
        }
    }
    // (names are ASCII: see `valid_name`)
    let clip = |s: &str, n: usize| s.get(..n).unwrap_or(s).to_string();
    match column {
        Some(column) => format!("{}_{}_{label}", clip(table, a), clip(column, b)),
        None => format!("{}_{label}", clip(table, a)),
    }
}

/// Whether an exclusion constraint's name is a table's or an index's already (or will be one).
fn exclusion_name_taken(c: &Collection, registry: &Registry, name: &str) -> bool {
    name.eq_ignore_ascii_case(&c.name)
        || index_named(c, name)
        || registry.all().iter().filter(|o| o.id != c.id).any(|o| {
            o.name.eq_ignore_ascii_case(name)
                || index_named(o, name)
                || exclusion_names(o).any(|n| n.eq_ignore_ascii_case(name))
        })
}

/// Checks an index item against the column it reads, and gives it the field's own name. What
/// PostgreSQL itself refuses (an operator class that doesn't fit the type, a method that
/// can't have several columns) is reported when the index is built.
fn check_index_column(c: &Collection, method: &str, item: &mut IndexColumn) -> Result<(), String> {
    let name = &item.name;
    let field = c
        .field(name)
        .ok_or_else(|| format!("Unknown column {name:?}."))?;
    let text = field.storage() == Storage::Text;
    // the point of a geoPoint is indexed as one, for distance filters
    let point = matches!(field.kind, FieldKind::GeoPoint(_)) && method == "gist";
    if field.storage() == Storage::Geography && method != "gist" {
        return Err(format!(
            "A geography field is indexed with USING gist ({name:?})."
        ));
    }
    match &item.expression {
        // a GIN index takes a whole JSON value (JSON fields and multi-value ones)
        Expression::Column if field.storage() == Storage::Json && method != "gin" && !point => {
            return Err(format!(
                "JSON fields can only be indexed with USING gin, or by a path ({name:?})."
            ));
        }
        Expression::Json(_) if !matches!(field.kind, FieldKind::Json(_)) => {
            return Err(format!("Only JSON fields have paths ({name:?})."));
        }
        Expression::Lower if !text => {
            return Err(format!("lower() takes a text field ({name:?})."));
        }
        Expression::Column if item.nocase && !text => {
            return Err(format!("COLLATE NOCASE takes a text field ({name:?})."));
        }
        _ => {}
    }
    // an index of vectors serves the distance of the field's metric
    if let FieldKind::Vector(o) = &field.kind {
        if !matches!(method, "hnsw" | "ivfflat") {
            return Err(format!(
                "A vector field is indexed with USING hnsw or ivfflat ({name:?})."
            ));
        }
        // (the field's metric decides: an index of another would serve no query)
        item.class = Some(o.operator().1);
    }
    item.name = field.name.clone();
    if let Expression::Search { rest, .. } = &mut item.expression {
        for name in std::iter::once(&mut item.name).chain(rest.iter_mut()) {
            let field = c
                .field(name)
                .ok_or_else(|| format!("Unknown column {name:?}."))?;
            // (a search would tell a hidden email apart: see `emailVisibility`)
            if field.storage() != Storage::Text
                || field.is_secret()
                || (c.is_auth() && field.name == FIELD_EMAIL)
            {
                return Err(format!(
                    "fts() takes text fields ({name:?} can't be searched)."
                ));
            }
            *name = field.name.clone();
        }
    }
    Ok(())
}

/// Generated expressions are checked once every field is in place, as they read each other.
fn check_generated(c: &Collection, old: Option<&Collection>, errors: &mut Errors) {
    for (index, field) in c.fields.iter().enumerate() {
        if !field.is_generated() || c.is_view() {
            continue;
        }
        let path = format!("fields.{index}.generated");
        let previous = old.and_then(|o| o.field_by_id(&field.id));
        let refusal = if field.system || field.is_primary_key() {
            Some("This field can't be generated.".to_string())
        } else if field.required() {
            Some("A generated field can't be required.".to_string())
        } else if previous.is_some_and(|p| !p.is_generated()) {
            // (its stored values would be replaced)
            Some("An existing field can't become generated: add a new one.".to_string())
        } else {
            super::generated::compile(c, field).err()
        };
        if let Some(message) = refusal {
            errors.invalid(&path, message);
        }
    }
}

/// PocketBase's default limits on an id are for its own 15 characters: an id generated as a
/// UUID gets ones that hold it, and still the ids already there. Limits of the collection's
/// own are kept (and refused if they can't hold a UUID).
fn widen_for_uuids(field: &mut Field) {
    let FieldKind::Text(o) = &mut field.kind else {
        return;
    };
    if !o.primary_key || o.autogenerate != AUTOGENERATE_UUIDV7 {
        return;
    }
    // (no pattern and no maximum already hold one)
    if o.pattern == ids::DEFAULT_ID_PATTERN {
        o.pattern = ids::UUID_ID_PATTERN.into();
    }
    if o.max == ids::DEFAULT_ID_LENGTH {
        o.max = ids::UUID_LENGTH;
    }
}

/// An `autogeneratePattern` must be a pattern slonbase can generate from, and (checked on ten
/// samples, as PocketBase does) give values the field accepts.
fn check_autogenerate(field: &Field, path: &dyn Fn(&str) -> String, errors: &mut Errors) {
    let FieldKind::Text(o) = &field.kind else {
        return;
    };
    if let Err(reason) = ids::check_pattern(&o.autogenerate_pattern) {
        errors.add(
            path("autogeneratePattern"),
            "validation_invalid_autogenerate_pattern",
            reason,
        );
        return;
    }
    for _ in 0..10 {
        let value = ids::generate_from_pattern(&o.autogenerate_pattern).unwrap_or_default();
        if value.is_empty() {
            continue;
        }
        let sample = serde_json::Value::String(value.clone());
        let refused = crate::records::values::validate_value(field, &sample).is_err()
            || (field.is_primary_key()
                && crate::records::values::validate_new_id(field, &sample).is_err());
        if refused {
            errors.add(
                path("autogeneratePattern"),
                "validation_invalid_autogenerate_pattern_value",
                format!("The provided autogenerate pattern could produce invalid field values, ex.: {value:?}"),
            );
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: serde_json::Value) -> Collection {
        serde_json::from_value(value).unwrap()
    }

    fn paths(errors: &Errors) -> Vec<String> {
        errors.iter().map(|(p, _)| p.clone()).collect()
    }

    #[test]
    fn normalizes_a_minimal_collection() {
        let mut c = parse(json!({
            "name": " posts ",
            "fields": [
                { "name": "title", "type": "text" },
                { "name": "tags", "type": "select", "values": ["a", "b"] }
            ],
            "indexes": ["create unique index idx_title on posts (TITLE)"]
        }));
        let errors = prepare(&mut c, None, &Registry::default());
        assert!(errors.is_empty(), "{errors:?}");

        assert!(c.id.starts_with("pbc_"));
        assert_eq!(c.name, "posts");
        assert_eq!(c.fields[0].name, "id");
        assert!(c.fields.iter().all(|f| !f.id.is_empty()));
        assert_eq!(
            c.indexes,
            vec!["CREATE UNIQUE INDEX `idx_title` ON `posts` (`title`)"]
        );
        match &c.fields[2].kind {
            FieldKind::Select(o) => assert_eq!(o.max_select, 1),
            _ => unreachable!(),
        }
    }

    #[test]
    fn reports_invalid_definitions() {
        let mut c = parse(json!({
            "name": "_bad name",
            "fields": [
                { "name": "title", "type": "text", "min": 5, "max": 2, "pattern": "(" },
                { "name": "TITLE", "type": "text" },
                { "name": "expand", "type": "text" },
                { "name": "tags", "type": "select", "values": [] },
                { "name": "owner", "type": "relation", "collectionId": "missing" },
                { "name": "when", "type": "date", "min": "nope" }
            ],
            "listRule": "nope = 1",
            "indexes": ["CREATE INDEX idx ON other (title)", "CREATE INDEX idx2 ON _bad_name (missing)"]
        }));
        let errors = prepare(&mut c, None, &Registry::default());
        let p = paths(&errors);
        for expected in [
            "name",
            "fields.1.min",
            "fields.1.pattern",
            "fields.2.name",
            "fields.3.name",
            "fields.4.values",
            "fields.5.collectionId",
            "fields.6.min",
            "listRule",
            "indexes.0",
        ] {
            assert!(
                p.contains(&expected.to_string()),
                "missing {expected} in {p:?}"
            );
        }
    }

    #[test]
    fn autogenerate_patterns() {
        let mut c = parse(json!({
            "name": "invoices",
            "fields": [
                { "name": "number", "type": "text", "autogeneratePattern": "INV-[0-9]{6}" },
                { "name": "bad", "type": "text", "autogeneratePattern": "(abc" },
                { "name": "anchored", "type": "text", "autogeneratePattern": "^x$" },
                { "name": "long", "type": "text", "max": 5, "autogeneratePattern": "[a-z]{8}" },
                { "name": "format", "type": "text", "pattern": "^[0-9]+$", "autogeneratePattern": "[a-z]{3}" }
            ]
        }));
        let errors = prepare(&mut c, None, &Registry::default());
        let code = |path: &str| {
            errors
                .iter()
                .find(|(p, _)| p.as_str() == path)
                .map(|(_, issue)| issue.code)
        };
        assert_eq!(code("fields.1.autogeneratePattern"), None, "{errors:?}");
        assert_eq!(
            code("fields.2.autogeneratePattern"),
            Some("validation_invalid_autogenerate_pattern")
        );
        assert_eq!(
            code("fields.3.autogeneratePattern"),
            Some("validation_invalid_autogenerate_pattern")
        );
        for path in [
            "fields.4.autogeneratePattern",
            "fields.5.autogeneratePattern",
        ] {
            assert_eq!(
                code(path),
                Some("validation_invalid_autogenerate_pattern_value"),
                "{path}"
            );
        }
    }

    #[test]
    fn update_rules() {
        let mut original = parse(json!({
            "name": "posts",
            "fields": [{ "name": "title", "type": "text" }]
        }));
        assert!(prepare(&mut original, None, &Registry::default()).is_empty());
        let registry = Registry::new(vec![original.clone()]);

        // changing a field type is rejected
        let mut changed = original.clone();
        changed.fields[1].kind = FieldKind::Number(NumberOptions::default());
        let errors = prepare(&mut changed, Some(&original), &registry);
        assert!(errors.contains("fields.1.type"), "{errors:?}");

        // removing the id field is rejected
        let mut removed = original.clone();
        removed.fields.remove(0);
        let errors = prepare(&mut removed, Some(&original), &registry);
        assert!(!errors.is_empty());

        // renaming is fine and keeps the identity
        let mut renamed = original.clone();
        renamed.name = "articles".into();
        renamed.id = "something-else".into();
        assert!(prepare(&mut renamed, Some(&original), &registry).is_empty());
        assert_eq!(renamed.id, original.id);

        // another collection can't take the name
        let mut other = parse(json!({ "name": "POSTS" }));
        assert!(prepare(&mut other, None, &registry).contains("name"));
    }

    #[test]
    fn exclusion_names_are_unique_in_the_schema() {
        let rooms = |name: &str, constraint: &str, index: &str| {
            parse(json!({
                "name": name,
                "fields": [
                    { "name": "start", "type": "number" },
                    { "name": "end", "type": "number" }
                ],
                "indexes": [format!("CREATE INDEX {index} ON {name} (start)")],
                "constraints": [
                    { "name": constraint, "type": "exclude", "overlap": ["start", "end"] },
                    { "name": "ends_later", "type": "check", "expression": "end > start" }
                ]
            }))
        };
        let mut first = rooms("rooms_a", "one_booking", "idx_a");
        assert!(prepare(&mut first, None, &Registry::default()).is_empty());
        let registry = Registry::new(vec![first.clone()]);

        // PostgreSQL makes an index of the exclude constraint's name, so it can't be another
        // collection's exclude constraint, index or table (check constraints are the table's own)
        for (constraint, index) in [
            ("ONE_BOOKING", "idx_b"),
            ("idx_a", "idx_b"),
            ("rooms_a", "idx_b"),
            ("rooms_b", "idx_b"),
            ("idx_b", "idx_b"),
            ("_seq_x", "idx_b"),
        ] {
            let mut second = rooms("rooms_b", constraint, index);
            let errors = prepare(&mut second, None, &registry);
            assert!(errors.contains("constraints.0"), "{constraint}: {errors:?}");
            assert!(
                !errors.contains("constraints.1"),
                "{constraint}: {errors:?}"
            );
        }
        // nor can an index take an exclude constraint's name
        let mut second = rooms("rooms_b", "other_booking", "one_booking");
        let errors = prepare(&mut second, None, &registry);
        assert_eq!(paths(&errors), ["indexes.0"], "{errors:?}");
        let mut second = rooms("rooms_b", "other_booking", "other_booking");
        assert!(prepare(&mut second, None, &registry).contains("indexes.0"));

        // nor a collection
        let mut second = rooms("one_booking", "other_booking", "idx_b");
        assert_eq!(paths(&prepare(&mut second, None, &registry)), ["name"]);

        let mut second = rooms("rooms_b", "other_booking", "idx_b");
        assert!(prepare(&mut second, None, &registry).is_empty());
        // and the collection keeps its own names on update
        let mut renamed = first.clone();
        renamed.name = "rooms_c".into();
        assert!(prepare(&mut renamed, Some(&first), &registry).is_empty());
    }

    #[test]
    fn collection_names_are_not_index_names() {
        let mut posts = parse(json!({
            "name": "posts",
            "fields": [{ "name": "title", "type": "text" }],
            "indexes": ["CREATE INDEX idx_title ON posts (title)"]
        }));
        assert!(prepare(&mut posts, None, &Registry::default()).is_empty());
        let mut notes = parse(json!({ "name": "notes" }));
        assert!(prepare(&mut notes, None, &Registry::default()).is_empty());
        let registry = Registry::new(vec![posts.clone(), notes.clone()]);

        // indexes share the tables' namespace in PostgreSQL, case insensitively here
        let mut new = parse(json!({ "name": "IDX_title" }));
        assert_eq!(paths(&prepare(&mut new, None, &registry)), ["name"]);
        let mut renamed = notes.clone();
        renamed.name = "idx_title".into();
        assert_eq!(
            paths(&prepare(&mut renamed, Some(&notes), &registry)),
            ["name"]
        );

        let mut new = parse(json!({ "name": "idx_other" }));
        assert!(prepare(&mut new, None, &registry).is_empty());

        // a collection that has such a name already (saved before it was checked: PostgreSQL
        // took it, in another case) can still be changed, as long as its name stays
        let mut older = parse(json!({ "name": "IDX_TITLE" }));
        assert!(prepare(&mut older, None, &Registry::default()).is_empty());
        let registry = Registry::new(vec![posts.clone(), older.clone()]);
        let mut changed = older.clone();
        changed.list_rule = Some(String::new());
        assert!(prepare(&mut changed, Some(&older), &registry).is_empty());
        let mut changed = older.clone();
        changed.name = "Idx_Title".into();
        assert!(prepare(&mut changed, Some(&older), &registry).is_empty());
    }

    #[test]
    fn object_names_are_made_as_postgresql_makes_them() {
        assert_eq!(object_name("posts", None, "pkey"), "posts_pkey");
        assert_eq!(object_name("posts", Some("_seq"), "seq"), "posts__seq_seq");
        // shortened to 63 bytes: the table's name first, the longer one
        let long = "a".repeat(63);
        assert_eq!(
            object_name(&long, None, "pkey"),
            format!("{}_pkey", "a".repeat(58))
        );
        assert_eq!(
            object_name(&long, Some("_seq"), "seq"),
            format!("{}__seq_seq", "a".repeat(54))
        );
        assert_eq!(
            object_name("ab", Some(&long), "seq"),
            format!("ab_{}_seq", "a".repeat(56))
        );
    }

    #[test]
    fn collection_names_are_not_those_postgresql_gives_others_relations() {
        let mut posts = parse(json!({ "name": "posts" }));
        assert!(prepare(&mut posts, None, &Registry::default()).is_empty());
        let mut readings = parse(json!({
            "name": "readings",
            "timeSeries": { "field": "at", "interval": "day" },
            "fields": [{ "name": "at", "type": "date", "required": true }],
        }));
        assert!(prepare(&mut readings, None, &Registry::default()).is_empty());
        let mut totals =
            parse(json!({ "name": "totals", "type": "view", "viewQuery": "SELECT id FROM posts" }));
        assert!(prepare(&mut totals, None, &Registry::default()).is_empty());
        let mut notes = parse(json!({ "name": "notes" }));
        assert!(prepare(&mut notes, None, &Registry::default()).is_empty());
        let registry = Registry::new(vec![posts, readings, totals, notes.clone()]);

        // a primary key's index and the sequence of `_seq`, case insensitively
        for taken in [
            "posts_pkey",
            "POSTS_PKEY",
            "posts__seq_seq",
            "readings_pkey",
        ] {
            let mut new = parse(json!({ "name": taken }));
            let errors = prepare(&mut new, None, &registry);
            assert_eq!(paths(&errors), ["name"], "{taken}");
        }
        let mut renamed = notes.clone();
        renamed.name = "posts_pkey".into();
        assert_eq!(
            paths(&prepare(&mut renamed, Some(&notes), &registry)),
            ["name"]
        );
        // a time series' sequence is named after its id, and a view has neither; a name that
        // only contains such a word is no relation's
        for free in [
            "readings__seq_seq",
            "totals_pkey",
            "pkey",
            "my_pkey",
            "posts_pkey_archive",
            "notes_pkey_seq",
        ] {
            let mut new = parse(json!({ "name": free }));
            assert!(prepare(&mut new, None, &registry).is_empty(), "{free}");
        }
        // nor is a collection's own: it keeps its name
        let mut changed = notes.clone();
        changed.list_rule = Some(String::new());
        assert!(prepare(&mut changed, Some(&notes), &registry).is_empty());

        // a collection's own table keeps its relations' names when it is renamed: it can't take
        // one of them (shortened as PostgreSQL shortens them)
        for taken in ["notes_pkey", "NOTES__SEQ_SEQ"] {
            let mut renamed = notes.clone();
            renamed.name = taken.into();
            let errors = prepare(&mut renamed, Some(&notes), &registry);
            assert_eq!(paths(&errors), ["name"], "{taken}");
        }
        let mut long = parse(json!({ "name": "a".repeat(63) }));
        assert!(prepare(&mut long, None, &Registry::default()).is_empty());
        let mut renamed = long.clone();
        renamed.name = format!("{}__seq_seq", "a".repeat(54));
        assert_eq!(
            paths(&prepare(&mut renamed, Some(&long), &Registry::default())),
            ["name"]
        );
        // a time series' sequence is named after its id
        let mut readings = parse(json!({
            "name": "readings",
            "timeSeries": { "field": "at", "interval": "day" },
            "fields": [{ "name": "at", "type": "date", "required": true }],
        }));
        assert!(prepare(&mut readings, None, &Registry::default()).is_empty());
        let mut renamed = readings.clone();
        renamed.name = "readings__seq_seq".into();
        assert!(prepare(&mut renamed, Some(&readings), &Registry::default()).is_empty());
    }
}
