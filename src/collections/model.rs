//! Collection and field definitions, (de)serialized in PocketBase's JSON format.

use std::borrow::Cow;

use chrono::{Datelike, Days, Months, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::constraints::Constraint;

/// Id PocketBase uses for its superusers collection (kept for SDK compatibility).
pub const SUPERUSERS_COLLECTION_ID: &str = "pbc_3142635823";
pub const SUPERUSERS_COLLECTION_NAME: &str = "_superusers";

/// A collection. Auth collections carry [`AuthOptions`], which PocketBase serializes
/// as top-level keys, so (de)serialization goes through [`RawCollection`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawCollection", into = "RawCollection")]
pub struct Collection {
    pub id: String,
    pub name: String,
    pub kind: CollectionKind,
    pub system: bool,
    pub fields: Vec<Field>,
    pub indexes: Vec<String>,
    pub constraints: Vec<Constraint>,
    pub list_rule: Option<String>,
    pub view_rule: Option<String>,
    pub create_rule: Option<String>,
    pub update_rule: Option<String>,
    pub delete_rule: Option<String>,
    pub created: String,
    pub updated: String,
    /// Set for auth collections (normalized by validation).
    pub auth: Option<AuthOptions>,
    /// The `SELECT` of view collections.
    pub view_query: Option<String>,
    /// A view collection whose rows are kept (`CREATE MATERIALIZED VIEW`) until refreshed.
    pub materialized: bool,
    /// When a materialized view is refreshed, as a cron expression (empty: only on demand).
    pub refresh_cron: String,
    /// Set when the changes of its records are kept.
    pub history: Option<HistoryOptions>,
    /// Set when the table is partitioned by a date field.
    pub time_series: Option<TimeSeriesOptions>,
}

/// The `history` option of a collection: its records' changes are kept.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryOptions {
    /// Who may read a record's history, as the API rules say it (`None`: superusers only).
    pub rule: Option<String>,
    /// How long changes are kept (0: for good).
    pub retention_days: u32,
}

/// The `timeSeries` option of a collection: its table is partitioned by ranges of a date
/// field (see [`crate::collections::time_series`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeSeriesOptions {
    /// The date or autodate field that says when a record is from.
    #[serde(default)]
    pub field: String,
    /// How long a period each partition holds.
    #[serde(default)]
    pub interval: Interval,
    /// How long records are kept (0: for good).
    #[serde(default)]
    pub retention_days: u32,
    /// What partitions the table: PostgreSQL itself, or TimescaleDB.
    #[serde(default, skip_serializing_if = "Engine::is_native")]
    pub engine: Engine,
    /// With TimescaleDB, how old a chunk's records are when it is compressed (0: never).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub compress_after_days: u32,
}

/// What partitions a time series' table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// PostgreSQL's declarative partitioning.
    #[default]
    Native,
    /// A TimescaleDB hypertable, where the extension is installed.
    Timescaledb,
}

impl Engine {
    pub fn is_native(&self) -> bool {
        *self == Engine::Native
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Interval {
    Day,
    Week,
    #[default]
    Month,
}

impl Interval {
    /// The first day of the period `day` is in.
    pub fn start_of(self, day: NaiveDate) -> NaiveDate {
        match self {
            Interval::Day => day,
            Interval::Week => day - Days::new(day.weekday().num_days_from_monday().into()),
            Interval::Month => day.with_day(1).expect("every month has a first day"),
        }
    }

    /// The first day of the period after the one starting on `start`.
    pub fn next(self, start: NaiveDate) -> NaiveDate {
        match self {
            Interval::Day => start + Days::new(1),
            Interval::Week => start + Days::new(7),
            Interval::Month => start + Months::new(1),
        }
    }

    /// The length of a TimescaleDB chunk holding such a period, as a PostgreSQL interval
    /// (TimescaleDB takes a month as 30 days).
    pub fn length(self) -> &'static str {
        match self {
            Interval::Day => "1 day",
            Interval::Week => "7 days",
            Interval::Month => "1 month",
        }
    }

    /// Its unit in PostgreSQL's `date_trunc`.
    pub fn unit(self) -> &'static str {
        match self {
            Interval::Day => "day",
            Interval::Week => "week",
            Interval::Month => "month",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawCollection {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: CollectionKind,
    #[serde(default)]
    pub system: bool,
    #[serde(default)]
    pub fields: Vec<Field>,
    #[serde(default)]
    pub indexes: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<Constraint>,
    #[serde(default)]
    pub list_rule: Option<String>,
    #[serde(default)]
    pub view_rule: Option<String>,
    #[serde(default)]
    pub create_rule: Option<String>,
    #[serde(default)]
    pub update_rule: Option<String>,
    #[serde(default)]
    pub delete_rule: Option<String>,
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub updated: String,
    /// Left out when off: PocketBase has no record history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<HistoryOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_series: Option<TimeSeriesOptions>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl TryFrom<RawCollection> for Collection {
    type Error = serde_json::Error;

    fn try_from(raw: RawCollection) -> Result<Self, Self::Error> {
        let view_query = match raw.kind {
            CollectionKind::View => Some(
                raw.extra
                    .get("viewQuery")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            ),
            _ => None,
        };
        let is_view = raw.kind == CollectionKind::View;
        let materialized = is_view
            && raw
                .extra
                .get("materialized")
                .and_then(Value::as_bool)
                .unwrap_or_default();
        let refresh_cron = raw
            .extra
            .get("refreshCron")
            .and_then(Value::as_str)
            .filter(|_| materialized)
            .unwrap_or_default()
            .to_string();
        let auth = match raw.kind {
            CollectionKind::Auth => Some(serde_json::from_value(Value::Object(raw.extra))?),
            CollectionKind::Base | CollectionKind::View => None,
        };
        Ok(Self {
            id: raw.id,
            name: raw.name,
            kind: raw.kind,
            system: raw.system,
            fields: raw.fields,
            indexes: raw.indexes,
            constraints: raw.constraints,
            list_rule: raw.list_rule,
            view_rule: raw.view_rule,
            create_rule: raw.create_rule,
            update_rule: raw.update_rule,
            delete_rule: raw.delete_rule,
            created: raw.created,
            updated: raw.updated,
            auth,
            view_query,
            materialized,
            refresh_cron,
            history: raw.history,
            time_series: raw.time_series,
        })
    }
}

impl From<Collection> for RawCollection {
    fn from(c: Collection) -> Self {
        let mut extra = match c.auth {
            Some(auth) => match serde_json::to_value(auth) {
                Ok(Value::Object(map)) => map,
                _ => Map::new(),
            },
            None => Map::new(),
        };
        if let Some(query) = c.view_query {
            extra.insert("viewQuery".into(), Value::String(query));
            // (always written for a view, so that an update can turn it off)
            extra.insert("materialized".into(), Value::Bool(c.materialized));
            extra.insert("refreshCron".into(), Value::String(c.refresh_cron));
        }
        Self {
            id: c.id,
            name: c.name,
            kind: c.kind,
            system: c.system,
            fields: c.fields,
            indexes: c.indexes,
            constraints: c.constraints,
            list_rule: c.list_rule,
            view_rule: c.view_rule,
            create_rule: c.create_rule,
            update_rule: c.update_rule,
            delete_rule: c.delete_rule,
            created: c.created,
            updated: c.updated,
            history: c.history,
            time_series: c.time_series,
            extra,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CollectionKind {
    #[default]
    Base,
    Auth,
    /// Read-only records from a SQL query.
    View,
}

/// Options of auth collections (PocketBase's names and defaults).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthOptions {
    /// Extra condition for signing in: `null` disables auth, `""` allows any record.
    pub auth_rule: Option<String>,
    /// Who may manage other records of this collection (change their email,
    /// password or verified state without knowing the password).
    pub manage_rule: Option<String>,
    pub password_auth: PasswordAuthOptions,
    pub auth_token: TokenOptions,
    pub password_reset_token: TokenOptions,
    pub email_change_token: TokenOptions,
    pub verification_token: TokenOptions,
    pub file_token: TokenOptions,
    pub verification_template: EmailTemplate,
    pub reset_password_template: EmailTemplate,
    pub confirm_email_change_template: EmailTemplate,
    pub oauth2: OAuth2Options,
    pub mfa: MfaOptions,
    pub otp: OtpOptions,
    /// Emails the record when it signs in from a new device.
    pub auth_alert: AuthAlertOptions,
}

impl Default for AuthOptions {
    fn default() -> Self {
        let duration = |d| TokenOptions { duration: d };
        Self {
            auth_rule: Some(String::new()),
            manage_rule: None,
            password_auth: PasswordAuthOptions::default(),
            auth_token: duration(432_000),
            password_reset_token: duration(1800),
            email_change_token: duration(1800),
            verification_token: duration(86_400),
            file_token: duration(180),
            verification_template: EmailTemplate {
                subject: "Verify your {APP_NAME} email".into(),
                body: "<p>Hello,</p>\n<p>Thank you for joining us at {APP_NAME}.</p>\n\
                       <p>Click on the link below to verify your email address.</p>\n\
                       <p><a href=\"{APP_URL}/_/#/auth/confirm-verification/{TOKEN}\">Verify</a></p>\n\
                       <p>Thanks,<br/>\n{APP_NAME} team</p>"
                    .into(),
            },
            reset_password_template: EmailTemplate {
                subject: "Reset your {APP_NAME} password".into(),
                body: "<p>Hello,</p>\n<p>Click on the link below to reset your password.</p>\n\
                       <p><a href=\"{APP_URL}/_/#/auth/confirm-password-reset/{TOKEN}\">Reset password</a></p>\n\
                       <p><i>If you didn't ask to reset your password, you can ignore this email.</i></p>\n\
                       <p>Thanks,<br/>\n{APP_NAME} team</p>"
                    .into(),
            },
            confirm_email_change_template: EmailTemplate {
                subject: "Confirm your {APP_NAME} new email address".into(),
                body: "<p>Hello,</p>\n<p>Click on the link below to confirm your new email address.</p>\n\
                       <p><a href=\"{APP_URL}/_/#/auth/confirm-email-change/{TOKEN}\">Confirm new email</a></p>\n\
                       <p><i>If you didn't ask to change your email address, you can ignore this email.</i></p>\n\
                       <p>Thanks,<br/>\n{APP_NAME} team</p>"
                    .into(),
            },
            auth_alert: AuthAlertOptions::default(),
            oauth2: OAuth2Options::default(),
            mfa: MfaOptions::default(),
            otp: OtpOptions::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OAuth2Options {
    pub enabled: bool,
    pub providers: Vec<OAuth2Provider>,
    /// Record fields filled from the provider's user on sign-up.
    pub mapped_fields: OAuth2MappedFields,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OAuth2Provider {
    /// A preset (`apple`, `google`, `github`, `gitlab`, `discord`, `microsoft`, `facebook`,
    /// `bitbucket`, `twitch`, `spotify`, `patreon`, `kakao`, `twitter`, `box`, `gitea`, `gitee`,
    /// `instagram2`, `lark`, `linear`, `livechat`, `mailcow`, `monday`, `notion`,
    /// `planningcenter`, `strava`, `trakt`, `vk`, `wakatime`, `yandex`) or `oidc`, `oidc2`, `oidc3`
    /// for any OpenID Connect provider. `mailcow` needs its URLs set, like `oidc`.
    pub name: String,
    pub client_id: String,
    /// Never returned by the API; an empty value on update keeps the stored one.
    pub client_secret: String,
    #[serde(rename = "authURL")]
    pub auth_url: String,
    #[serde(rename = "tokenURL")]
    pub token_url: String,
    #[serde(rename = "userInfoURL")]
    pub user_info_url: String,
    pub display_name: String,
    pub pkce: Option<bool>,
    pub extra: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OAuth2MappedFields {
    pub id: String,
    pub name: String,
    pub username: String,
    #[serde(rename = "avatarURL")]
    pub avatar_url: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MfaOptions {
    pub enabled: bool,
    /// Seconds to complete the second method.
    pub duration: i64,
    /// Records that need MFA (empty: all).
    pub rule: String,
}

impl Default for MfaOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            duration: 600,
            rule: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OtpOptions {
    pub enabled: bool,
    /// Seconds an OTP is valid.
    pub duration: i64,
    /// Number of digits.
    pub length: usize,
    pub email_template: EmailTemplate,
}

impl Default for OtpOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            duration: 180,
            length: 8,
            email_template: EmailTemplate {
                subject: "OTP for {APP_NAME}".into(),
                body: "<p>Hello,</p>\n<p>Your one-time password is: <strong>{OTP}</strong></p>\n\
                       <p><i>If you didn't ask for the one-time password, you can ignore this email.</i></p>\n\
                       <p>Thanks,<br/>\n{APP_NAME} team</p>"
                    .into(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthAlertOptions {
    pub enabled: bool,
    #[serde(deserialize_with = "alert_template")]
    pub email_template: EmailTemplate,
}

/// A blank alert template (collections stored before alerts were implemented, or imported
/// without one) is the default one.
fn alert_template<'de, D: serde::Deserializer<'de>>(d: D) -> Result<EmailTemplate, D::Error> {
    let t = EmailTemplate::deserialize(d)?;
    if t.subject.trim().is_empty() && t.body.trim().is_empty() {
        return Ok(AuthAlertOptions::default().email_template);
    }
    Ok(t)
}

impl Default for AuthAlertOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            email_template: EmailTemplate {
                subject: "Login from a new location".into(),
                body: "<p>Hello,</p>\n<p>We noticed a login to your {APP_NAME} account from a new location:</p>\n\
                       <p><em>{ALERT_INFO}</em></p>\n\
                       <p><strong>If this wasn't you, you should immediately change your {APP_NAME} account password to revoke access from all other locations.</strong></p>\n\
                       <p>If this was you, you may disregard this email.</p>\n\
                       <p>Thanks,<br/>\n{APP_NAME} team</p>"
                    .into(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PasswordAuthOptions {
    pub enabled: bool,
    pub identity_fields: Vec<String>,
}

impl Default for PasswordAuthOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            identity_fields: vec!["email".into()],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TokenOptions {
    /// Validity in seconds.
    pub duration: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EmailTemplate {
    pub subject: String,
    pub body: String,
}

impl Collection {
    pub fn field(&self, name: &str) -> Option<&Field> {
        self.fields
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
    }

    /// The vector field `name` (a hidden one only when `allow_hidden`, a secret one never): its
    /// column's name and options.
    pub fn vector_field(&self, name: &str, allow_hidden: bool) -> Option<(&str, &VectorOptions)> {
        match self.field(name.trim()) {
            Some(
                f @ Field {
                    kind: FieldKind::Vector(o),
                    ..
                },
            ) if !f.is_secret() && (!f.hidden || allow_hidden) => Some((&f.name, o)),
            _ => None,
        }
    }

    pub fn field_by_id(&self, id: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.id == id)
    }

    pub fn rule(&self, action: RuleAction) -> Option<&str> {
        match action {
            RuleAction::List => self.list_rule.as_deref(),
            RuleAction::View => self.view_rule.as_deref(),
            RuleAction::Create => self.create_rule.as_deref(),
            RuleAction::Update => self.update_rule.as_deref(),
            RuleAction::Delete => self.delete_rule.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleAction {
    List,
    View,
    Create,
    Update,
    Delete,
}

impl RuleAction {
    pub const ALL: [RuleAction; 5] = [
        RuleAction::List,
        RuleAction::View,
        RuleAction::Create,
        RuleAction::Update,
        RuleAction::Delete,
    ];

    pub fn json_name(self) -> &'static str {
        match self {
            RuleAction::List => "listRule",
            RuleAction::View => "viewRule",
            RuleAction::Create => "createRule",
            RuleAction::Update => "updateRule",
            RuleAction::Delete => "deleteRule",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Field {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub system: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub presentable: bool,
    #[serde(default)]
    pub help: String,
    /// The expression a generated field is computed by (see [`super::generated`]); empty for
    /// a field that is written. (Left out when empty: PocketBase has no such option.)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub generated: String,
    #[serde(flatten)]
    pub kind: FieldKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum FieldKind {
    Text(TextOptions),
    Editor(EditorOptions),
    Number(NumberOptions),
    Bool(BoolOptions),
    Email(DomainOptions),
    Url(DomainOptions),
    Date(DateOptions),
    Autodate(AutodateOptions),
    Select(SelectOptions),
    Json(JsonOptions),
    Relation(RelationOptions),
    Password(PasswordOptions),
    File(FileOptions),
    #[serde(rename = "geoPoint")]
    GeoPoint(GeoPointOptions),
    Vector(VectorOptions),
    Geography(GeographyOptions),
}

/// A shape on the globe as GeoJSON, or none (a slonbase field, kept in a column of the PostGIS
/// extension's type).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GeographyOptions {
    /// One of [`crate::geo::SHAPES`], or empty for any of them.
    pub shape: String,
    pub required: bool,
}

/// An embedding: a list of numbers of a fixed length, or none (a slonbase field, kept in a
/// column of the pgvector extension's type).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VectorOptions {
    pub dimensions: u32,
    pub metric: VectorMetric,
    pub required: bool,
}

/// What distance means for a vector field.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VectorMetric {
    #[default]
    #[serde(alias = "")]
    Cosine,
    L2,
    Ip,
}

impl VectorOptions {
    /// The distance operator, and the index operator class that serves it.
    pub fn operator(&self) -> (&'static str, &'static str) {
        match self.metric {
            VectorMetric::Cosine => ("<=>", "vector_cosine_ops"),
            VectorMetric::L2 => ("<->", "vector_l2_ops"),
            VectorMetric::Ip => ("<#>", "vector_ip_ops"),
        }
    }

    /// A vector of the field's length written as `[1,2,3]`, rewritten from the numbers read (so
    /// that it holds nothing else).
    pub fn literal(&self, text: &str) -> Result<String, String> {
        let numbers: Vec<f32> = serde_json::from_str(text.trim())
            .map_err(|_| "expected a list of numbers such as [1,2,3]".to_string())?;
        if numbers.len() != self.dimensions as usize || !numbers.iter().all(|n| n.is_finite()) {
            return Err(format!("expected {} numbers", self.dimensions));
        }
        let numbers: Vec<String> = numbers.iter().map(f32::to_string).collect();
        Ok(format!("[{}]", numbers.join(",")))
    }
}

/// A point as `{"lon": ..., "lat": ...}` (PocketBase's geoPoint field).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GeoPointOptions {
    /// Required points can't be `{"lon": 0, "lat": 0}`.
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FileOptions {
    pub max_select: usize,
    /// Max size per file in bytes, 0 means the default (5 MiB).
    pub max_size: i64,
    /// Allowed MIME types (detected from the content); empty allows any.
    pub mime_types: Vec<String>,
    /// Thumbnail sizes that may be requested: `WxH`, `WxHt` (top), `WxHb` (bottom),
    /// `WxHf` (fit), `0xH` / `Wx0` (keep the aspect ratio).
    pub thumbs: Vec<String>,
    /// Protected files need a file token and the record's view rule.
    pub protected: bool,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PasswordOptions {
    pub min: usize,
    /// 0 means the bcrypt limit (71 bytes).
    pub max: usize,
    pub pattern: String,
    /// bcrypt cost, 0 means the default (10).
    pub cost: u32,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TextOptions {
    pub min: usize,
    /// 0 means no limit.
    pub max: usize,
    pub pattern: String,
    pub autogenerate_pattern: String,
    pub required: bool,
    pub primary_key: bool,
    /// Compared, sorted and kept unique without regard to case (see [`CASE_COLLATION`]).
    /// (Left out when off: PocketBase has no such option.)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub case_insensitive: bool,
    /// `"uuidv7"`: a new value left empty is a time-ordered UUID, whatever the
    /// `autogeneratePattern`. (Left out when unset: PocketBase has no such option.)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub autogenerate: String,
}

/// The [`TextOptions::autogenerate`] of time-ordered UUIDs.
pub const AUTOGENERATE_UUIDV7: &str = "uuidv7";

/// The collation of case-insensitive text fields: ICU's root locale comparing letters and
/// their accents but not their case. Non-deterministic, so that PostgreSQL itself treats
/// `Ann` and `ANN` as equal, in unique indexes too.
pub const CASE_COLLATION: &str = "_slonbase.case_insensitive";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EditorOptions {
    /// Max size in bytes, 0 means the default limit.
    pub max_size: i64,
    #[serde(rename = "convertURLs")]
    pub convert_urls: bool,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NumberOptions {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub only_int: bool,
    pub required: bool,
    /// `""` (a float, as in PocketBase), [`STORAGE_BIGINT`] or [`STORAGE_DECIMAL`]. Fixed
    /// once the field exists. (This and the two below are left out when unset.)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub storage: String,
    /// The digits of a `decimal` value, in all.
    #[serde(skip_serializing_if = "is_zero")]
    pub precision: u32,
    /// The digits after the point of a `decimal` value.
    #[serde(skip_serializing_if = "is_zero")]
    pub scale: u32,
}

/// The [`NumberOptions::storage`] of 64-bit integers.
pub const STORAGE_BIGINT: &str = "bigint";
/// The [`NumberOptions::storage`] of exact decimals (`NUMERIC(precision, scale)`).
pub const STORAGE_DECIMAL: &str = "decimal";

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BoolOptions {
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DomainOptions {
    pub except_domains: Vec<String>,
    pub only_domains: Vec<String>,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DateOptions {
    /// Empty or a date string.
    pub min: String,
    pub max: String,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AutodateOptions {
    pub on_create: bool,
    pub on_update: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SelectOptions {
    pub values: Vec<String>,
    pub max_select: usize,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct JsonOptions {
    /// Max size in bytes, 0 means the default limit.
    pub max_size: i64,
    pub required: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RelationOptions {
    pub collection_id: String,
    pub cascade_delete: bool,
    pub min_select: usize,
    pub max_select: usize,
    pub required: bool,
}

/// How a field is stored and compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// `TEXT NOT NULL DEFAULT ''`
    Text,
    /// `DOUBLE PRECISION NOT NULL DEFAULT 0`
    Number,
    /// A `bigint` number field.
    Integer,
    /// A `decimal` number field, read and written as text.
    Decimal,
    /// `BOOLEAN NOT NULL DEFAULT FALSE`
    Bool,
    /// `TIMESTAMPTZ`, NULL when empty
    Date,
    /// `JSONB NOT NULL DEFAULT '[]'`, an array of strings
    Multi,
    /// `JSONB`, any JSON value or NULL
    Json,
    /// `vector(n)`, NULL when empty
    Vector,
    /// `geography`, NULL when empty
    Geography,
}

impl Storage {
    /// A `bigint` or `decimal` number, whose values a float would round.
    pub fn is_exact(self) -> bool {
        matches!(self, Storage::Integer | Storage::Decimal)
    }
}

impl Field {
    pub fn type_name(&self) -> &'static str {
        match self.kind {
            FieldKind::Text(_) => "text",
            FieldKind::Editor(_) => "editor",
            FieldKind::Number(_) => "number",
            FieldKind::Bool(_) => "bool",
            FieldKind::Email(_) => "email",
            FieldKind::Url(_) => "url",
            FieldKind::Date(_) => "date",
            FieldKind::Autodate(_) => "autodate",
            FieldKind::Select(_) => "select",
            FieldKind::Json(_) => "json",
            FieldKind::Relation(_) => "relation",
            FieldKind::Password(_) => "password",
            FieldKind::File(_) => "file",
            FieldKind::GeoPoint(_) => "geoPoint",
            FieldKind::Vector(_) => "vector",
            FieldKind::Geography(_) => "geography",
        }
    }

    pub fn is_primary_key(&self) -> bool {
        matches!(&self.kind, FieldKind::Text(o) if o.primary_key)
    }

    /// Computed by PostgreSQL from its `generated` expression rather than written.
    pub fn is_generated(&self) -> bool {
        !self.generated.is_empty()
    }

    pub fn is_multi(&self) -> bool {
        match &self.kind {
            FieldKind::Select(o) => o.max_select > 1,
            FieldKind::Relation(o) => o.max_select > 1,
            FieldKind::File(o) => o.max_select > 1,
            _ => false,
        }
    }

    pub fn storage(&self) -> Storage {
        match &self.kind {
            FieldKind::Text(_)
            | FieldKind::Editor(_)
            | FieldKind::Email(_)
            | FieldKind::Url(_)
            | FieldKind::Password(_) => Storage::Text,
            FieldKind::Number(o) => match o.storage.as_str() {
                STORAGE_BIGINT => Storage::Integer,
                STORAGE_DECIMAL => Storage::Decimal,
                _ => Storage::Number,
            },
            FieldKind::Bool(_) => Storage::Bool,
            FieldKind::Date(_) | FieldKind::Autodate(_) => Storage::Date,
            FieldKind::Select(_) | FieldKind::Relation(_) | FieldKind::File(_) => {
                if self.is_multi() {
                    Storage::Multi
                } else {
                    Storage::Text
                }
            }
            FieldKind::Json(_) | FieldKind::GeoPoint(_) => Storage::Json,
            FieldKind::Vector(_) => Storage::Vector,
            FieldKind::Geography(_) => Storage::Geography,
        }
    }

    /// Whether the field ignores case (see [`TextOptions::case_insensitive`]).
    pub fn is_case_insensitive(&self) -> bool {
        matches!(&self.kind, FieldKind::Text(o) if o.case_insensitive)
    }

    /// The scale of a `decimal` field (0 for any other).
    pub fn scale(&self) -> u32 {
        match &self.kind {
            FieldKind::Number(o) => o.scale,
            _ => 0,
        }
    }

    /// The PostgreSQL column definition (without the name).
    pub fn column_type(&self) -> Cow<'static, str> {
        if self.is_primary_key() {
            return "TEXT PRIMARY KEY".into();
        }
        if self.is_case_insensitive() {
            return format!("TEXT COLLATE {CASE_COLLATION} NOT NULL DEFAULT ''").into();
        }
        if let FieldKind::Number(o) = &self.kind
            && self.storage() == Storage::Decimal
        {
            return format!("NUMERIC({}, {}) NOT NULL DEFAULT 0", o.precision, o.scale).into();
        }
        if matches!(self.kind, FieldKind::GeoPoint(_)) {
            return r#"JSONB NOT NULL DEFAULT '{"lon":0,"lat":0}'"#.into();
        }
        if let FieldKind::Vector(o) = &self.kind {
            return format!("vector({})", o.dimensions).into();
        }
        // autodate values are set by slonbase (like PocketBase, an update-only
        // autodate field stays empty on create), so they have no default
        match self.storage() {
            Storage::Text => "TEXT NOT NULL DEFAULT ''",
            Storage::Number => "DOUBLE PRECISION NOT NULL DEFAULT 0",
            Storage::Integer => "BIGINT NOT NULL DEFAULT 0",
            Storage::Decimal | Storage::Vector => unreachable!("handled above"),
            Storage::Bool => "BOOLEAN NOT NULL DEFAULT FALSE",
            Storage::Date => "TIMESTAMPTZ",
            Storage::Multi => "JSONB NOT NULL DEFAULT '[]'",
            Storage::Json => "JSONB",
            // (longitude and latitude on WGS 84, as GeoJSON has them)
            Storage::Geography => "geography(Geometry, 4326)",
        }
        .into()
    }

    /// Whether the column can hold `NULL` (see [`Field::column_type`]).
    pub fn nullable(&self) -> bool {
        !self.is_primary_key()
            && !matches!(self.kind, FieldKind::GeoPoint(_))
            && matches!(
                self.storage(),
                Storage::Date | Storage::Json | Storage::Vector | Storage::Geography
            )
    }

    pub fn required(&self) -> bool {
        match &self.kind {
            FieldKind::Text(o) => o.required,
            FieldKind::Editor(o) => o.required,
            FieldKind::Number(o) => o.required,
            FieldKind::Bool(o) => o.required,
            FieldKind::Email(o) | FieldKind::Url(o) => o.required,
            FieldKind::Date(o) => o.required,
            FieldKind::Autodate(_) => false,
            FieldKind::Select(o) => o.required,
            FieldKind::Json(o) => o.required,
            FieldKind::Relation(o) => o.required,
            FieldKind::Password(o) => o.required,
            FieldKind::File(o) => o.required,
            FieldKind::GeoPoint(o) => o.required,
            FieldKind::Vector(o) => o.required,
            FieldKind::Geography(o) => o.required,
        }
    }
}

pub const FIELD_PASSWORD: &str = "password";
pub const FIELD_TOKEN_KEY: &str = "tokenKey";
pub const FIELD_EMAIL: &str = "email";
pub const FIELD_EMAIL_VISIBILITY: &str = "emailVisibility";
pub const FIELD_VERIFIED: &str = "verified";

impl Collection {
    pub fn is_auth(&self) -> bool {
        self.kind == CollectionKind::Auth
    }

    /// Whether `field` is a date column that can be empty: sorts put those records before
    /// every date, and indexes are ordered to match. (The time of a time series is required.)
    pub(crate) fn sorts_empty_first(&self, field: &Field) -> bool {
        field.storage() == Storage::Date
            && self
                .time_series
                .as_ref()
                .is_none_or(|options| options.field != field.name)
    }

    pub fn is_view(&self) -> bool {
        self.kind == CollectionKind::View
    }

    /// The superusers collection: its records sign in to the dashboard.
    pub fn is_superusers(&self) -> bool {
        self.id == SUPERUSERS_COLLECTION_ID
    }

    /// The auth options, for auth collections.
    pub fn auth_options(&self) -> Option<&AuthOptions> {
        self.auth.as_ref().filter(|_| self.is_auth())
    }
}

impl Field {
    /// Never returned in API responses, whoever asks (password hashes, token keys).
    pub fn is_secret(&self) -> bool {
        matches!(self.kind, FieldKind::Password(_)) || (self.system && self.name == FIELD_TOKEN_KEY)
    }
}

/// The system fields every auth collection has (PocketBase's definitions).
pub fn default_auth_fields() -> Vec<Field> {
    let field = |name: &str, kind: FieldKind, hidden: bool| Field {
        id: String::new(),
        name: name.into(),
        system: true,
        hidden,
        presentable: false,
        help: String::new(),
        generated: String::new(),
        kind,
    };
    vec![
        field(
            FIELD_PASSWORD,
            FieldKind::Password(PasswordOptions {
                min: 8,
                required: true,
                ..Default::default()
            }),
            true,
        ),
        field(
            FIELD_TOKEN_KEY,
            FieldKind::Text(TextOptions {
                min: 30,
                max: 60,
                autogenerate_pattern: "[a-zA-Z0-9]{50}".into(),
                required: true,
                ..Default::default()
            }),
            true,
        ),
        field(
            FIELD_EMAIL,
            FieldKind::Email(DomainOptions {
                required: true,
                ..Default::default()
            }),
            false,
        ),
        field(
            FIELD_EMAIL_VISIBILITY,
            FieldKind::Bool(BoolOptions::default()),
            false,
        ),
        field(
            FIELD_VERIFIED,
            FieldKind::Bool(BoolOptions::default()),
            false,
        ),
    ]
}

/// The default primary key field (matches PocketBase's).
pub fn default_id_field() -> Field {
    Field {
        id: "text3208210256".into(),
        name: "id".into(),
        system: true,
        hidden: false,
        presentable: false,
        help: String::new(),
        generated: String::new(),
        kind: FieldKind::Text(TextOptions {
            min: 15,
            max: 15,
            pattern: crate::ids::DEFAULT_ID_PATTERN.into(),
            autogenerate_pattern: "[a-z0-9]{15}".into(),
            required: true,
            primary_key: true,
            case_insensitive: false,
            autogenerate: String::new(),
        }),
    }
}

/// A collection of the fixture files of tests, which leave out what every collection has: the
/// id field, and the system fields of an auth collection.
#[cfg(test)]
pub(crate) fn completed_for_tests(mut value: Value) -> Collection {
    let given: Vec<Value> = value["fields"].as_array().cloned().unwrap_or_default();
    let mut fields = vec![default_id_field()];
    if value["type"] == "auth" {
        fields.extend(default_auth_fields().into_iter().map(|mut f| {
            f.id = format!("_{}", f.name);
            f
        }));
    }
    let mut fields: Vec<Value> = fields
        .into_iter()
        .filter(|f| !given.iter().any(|g| g["name"] == f.name.as_str()))
        .map(|f| serde_json::to_value(f).expect("a field"))
        .collect();
    fields.extend(given);
    value["fields"] = fields.into();
    let collection: Collection =
        serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("{value}: {e}"));
    let read = serde_json::to_value(&collection).expect("a collection");
    refuse_unread(&value, &read, "");
    collection
}

/// Panics for a key of `given` that reading it dropped: a misspelt one would pass unnoticed.
#[cfg(test)]
fn refuse_unread(given: &Value, read: &Value, path: &str) {
    match (given, read) {
        (Value::Object(given), Value::Object(read)) => {
            for (key, value) in given {
                let path = format!("{path}.{key}");
                match read.get(key) {
                    Some(read) => refuse_unread(value, read, &path),
                    None => panic!("unknown key, or a default that is left out: {path}"),
                }
            }
        }
        (Value::Array(given), Value::Array(read)) => {
            for (i, (given, read)) in given.iter().zip(read).enumerate() {
                refuse_unread(given, read, &format!("{path}[{i}]"));
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod completed_tests {
    use serde_json::json;

    use super::completed_for_tests;

    #[test]
    #[should_panic(expected = "materialised")]
    fn an_unknown_collection_key_is_refused() {
        completed_for_tests(json!({ "name": "a", "type": "view", "materialised": true }));
    }

    #[test]
    #[should_panic(expected = "caseInsensitve")]
    fn an_unknown_field_key_is_refused() {
        completed_for_tests(json!({ "name": "a", "fields": [
            { "id": "f", "name": "x", "type": "text", "caseInsensitve": true }
        ] }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roundtrips_pocketbase_json() {
        let input = json!({
            "id": "pbc_123",
            "name": "posts",
            "type": "base",
            "system": false,
            "fields": [
                {
                    "id": "text3208210256", "name": "id", "type": "text", "system": true,
                    "hidden": false, "presentable": false, "help": "",
                    "min": 15, "max": 15, "pattern": "^[a-z0-9]+$",
                    "autogeneratePattern": "[a-z0-9]{15}", "required": true, "primaryKey": true
                },
                {
                    "id": "number1", "name": "views", "type": "number", "system": false,
                    "hidden": false, "presentable": false, "help": "",
                    "min": null, "max": 100.0, "onlyInt": true, "required": false
                },
                {
                    "id": "select1", "name": "tags", "type": "select", "system": false,
                    "hidden": false, "presentable": false, "help": "",
                    "values": ["a", "b"], "maxSelect": 2, "required": false
                },
                {
                    "id": "editor1", "name": "body", "type": "editor", "system": false,
                    "hidden": false, "presentable": false, "help": "",
                    "maxSize": 0, "convertURLs": false, "required": false
                }
            ],
            "indexes": [],
            "listRule": "",
            "viewRule": null,
            "createRule": null,
            "updateRule": null,
            "deleteRule": null,
            "created": "",
            "updated": ""
        });

        let collection: Collection = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(collection.fields.len(), 4);
        assert_eq!(collection.list_rule.as_deref(), Some(""));
        assert_eq!(collection.view_rule, None);
        assert!(collection.fields[0].is_primary_key());
        assert!(collection.fields[2].is_multi());
        assert_eq!(collection.fields[2].storage(), Storage::Multi);

        // and `constraints`, which PocketBase ignores: always there, so that an update can
        // empty it
        let mut output = input;
        output["constraints"] = json!([]);
        assert_eq!(serde_json::to_value(&collection).unwrap(), output);
    }

    #[test]
    fn minimal_input_uses_defaults() {
        let collection: Collection = serde_json::from_value(json!({
            "name": "notes",
            "fields": [{ "name": "title", "type": "text" }]
        }))
        .unwrap();
        assert_eq!(collection.kind, CollectionKind::Base);
        assert_eq!(collection.list_rule, None);
        assert_eq!(
            collection.fields[0].kind,
            FieldKind::Text(TextOptions::default())
        );
    }

    #[test]
    fn nullable_matches_the_column() {
        let fields: Vec<Field> = [
            json!({ "name": "id", "type": "text", "primaryKey": true }),
            json!({ "name": "a", "type": "text" }),
            json!({ "name": "a", "type": "text", "caseInsensitive": true }),
            json!({ "name": "a", "type": "editor" }),
            json!({ "name": "a", "type": "number" }),
            json!({ "name": "a", "type": "number", "storage": "bigint" }),
            json!({ "name": "a", "type": "number", "storage": "decimal", "scale": 2 }),
            json!({ "name": "a", "type": "bool" }),
            json!({ "name": "a", "type": "email" }),
            json!({ "name": "a", "type": "url" }),
            json!({ "name": "a", "type": "date" }),
            json!({ "name": "a", "type": "autodate" }),
            json!({ "name": "a", "type": "select", "values": ["x"] }),
            json!({ "name": "a", "type": "select", "values": ["x"], "maxSelect": 2 }),
            json!({ "name": "a", "type": "json" }),
            json!({ "name": "a", "type": "relation", "collectionId": "c" }),
            json!({ "name": "a", "type": "password" }),
            json!({ "name": "a", "type": "file" }),
            json!({ "name": "a", "type": "geoPoint" }),
            json!({ "name": "a", "type": "vector", "dimensions": 3 }),
            json!({ "name": "a", "type": "geography" }),
        ]
        .into_iter()
        .map(|f| serde_json::from_value(f).unwrap())
        .collect();
        for field in fields {
            let ty = field.column_type();
            let not_null = ty.contains("NOT NULL") || ty.contains("PRIMARY KEY");
            assert_eq!(field.nullable(), !not_null, "{}: {ty}", field.type_name());
        }
    }

    #[test]
    fn vector_field_skips_hidden_and_secret_fields() {
        let c: Collection = serde_json::from_value(json!({
            "name": "x", "type": "base",
            "fields": [
                { "name": "e", "type": "vector", "dimensions": 2 },
                { "name": "h", "type": "vector", "dimensions": 2, "hidden": true },
                { "name": "tokenKey", "type": "vector", "dimensions": 2, "system": true }
            ]
        }))
        .unwrap();
        assert!(c.vector_field("e", false).is_some());
        assert!(c.vector_field("h", false).is_none());
        assert!(c.vector_field("h", true).is_some());
        assert!(c.vector_field("tokenKey", false).is_none());
        assert!(c.vector_field("tokenKey", true).is_none());
    }

    #[test]
    fn rejects_unknown_types() {
        let result: Result<Collection, _> = serde_json::from_value(json!({
            "name": "x", "type": "nope"
        }));
        assert!(result.is_err());
        let view: Collection = serde_json::from_value(json!({
            "name": "x", "type": "view", "viewQuery": "SELECT id FROM posts"
        }))
        .unwrap();
        assert_eq!(view.view_query.as_deref(), Some("SELECT id FROM posts"));
        assert_eq!(
            serde_json::to_value(&view).unwrap()["viewQuery"],
            "SELECT id FROM posts"
        );
        let result: Result<Field, _> = serde_json::from_value(json!({
            "name": "x", "type": "nope"
        }));
        assert!(result.is_err());
    }

    #[test]
    fn case_insensitive_columns_use_the_collation() {
        let field: Field = serde_json::from_value(json!({
            "name": "handle", "type": "text", "caseInsensitive": true
        }))
        .unwrap();
        let collation = format!(" COLLATE {CASE_COLLATION} ");
        assert!(field.column_type().contains(&collation));
    }
}
