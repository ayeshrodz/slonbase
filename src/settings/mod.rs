//! App settings, in PocketBase's format (`meta`, `smtp`, `s3`, `backups`, `logs`, `batch`,
//! `rateLimits`, `trustedProxy`, `superuserIPs`), stored in `_slonbase.params`.

use std::sync::{Arc, Mutex};

use crate::extract::Query;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use deadpool_postgres::GenericClient;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::app::App;
use crate::auth::RequestAuth;
use crate::core::Core;
use crate::error::ApiError;
use crate::extract::JsonObject;
use crate::hooks::{self, DataEvent};
use crate::validation::Errors;

mod api;
mod store;
mod validate;

pub use api::*;
pub use store::*;
use validate::*;

/// The params key the settings were stored under as one value, up to 2.6. It is still read (a
/// database not yet converted, a restored backup) and goes away at the next save.
const LEGACY_KEY: &str = "settings";
/// The params key of a section: `settings:<section>`.
const SECTION_PREFIX: &str = "settings:";
/// The parameter that holds [`Settings::revision`].
const REVISION_KEY: &str = "settingsRevision";
/// Serializes the changes of the settings across requests and instances
/// (`pg_advisory_xact_lock`).
const SETTINGS_LOCK_KEY: i64 = crate::migrations::SCHEMA_LOCK_KEY + 2;

/// A section of the settings: one top-level key of [`Settings`], stored in a row of its own.
///
/// This table is the one place that says what a section is: where it is shown and changed, and
/// which of its values are secrets. The storage, the API's representation and the merging of
/// updates all go by it, so a new section is a field of [`Settings`] and a line here.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Section {
    /// The key in the settings' JSON.
    pub name: &'static str,
    /// What it holds, in a few words.
    pub title: &'static str,
    /// Private sections are never sent by `/api/settings` nor changed by it: an API of their own
    /// shows and changes them.
    pub private: bool,
    /// Values that are never sent back, and kept when an update leaves them empty (JSON
    /// pointers within the section).
    pub secrets: &'static [&'static str],
}

const fn section(name: &'static str, title: &'static str) -> Section {
    Section {
        name,
        title,
        private: false,
        secrets: &[],
    }
}

/// Every section of the settings, in the order of [`Settings`]'s fields.
pub const SECTIONS: &[Section] = &[
    section("meta", "Application name, address and branding"),
    Section {
        secrets: &["/password"],
        ..section("smtp", "Mail server")
    },
    Section {
        secrets: &["/secret"],
        ..section("s3", "File storage")
    },
    Section {
        secrets: &["/s3/secret"],
        ..section("backups", "Automatic backups and where backups are kept")
    },
    section("schedule", "Time zone of schedules, pausing of jobs"),
    section("logs", "Request logs"),
    section("batch", "Batch requests"),
    section("rateLimits", "Rate limits"),
    section("trustedProxy", "Reverse proxy headers"),
    section("superuserIPs", "Addresses superusers may sign in from"),
    section("login", "Sign-in page"),
    section(
        "security",
        "Browser origins, upload limits, HTTPS, lockout, maintenance",
    ),
    section("mailLayout", "Layout of emails"),
    section("files", "File tokens and thumbnails"),
    section("realtime", "Custom realtime topics"),
    Section {
        private: true,
        ..section("superuserRoles", "Roles of the team")
    },
    Section {
        private: true,
        ..section("apiKeys", "API keys")
    },
    Section {
        private: true,
        ..section("cronJobs", "Automations")
    },
    Section {
        private: true,
        ..section("templates", "Email templates")
    },
    Section {
        private: true,
        ..section("extensions", "Settings of extensions")
    },
];

/// The value at `pointer` when it is a string.
fn secret_at<'a>(section: &'a mut Value, pointer: &str) -> Option<&'a mut String> {
    match section.pointer_mut(pointer) {
        Some(Value::String(secret)) => Some(secret),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// Which version of the stored settings this is: it goes up with every change that is
    /// written (in the same transaction), so of two snapshots the one with the higher number is
    /// the newer, whatever order they were read or published in. Not a setting: 0 for settings
    /// stored before there was one.
    #[serde(skip)]
    pub revision: u64,
    pub meta: Meta,
    pub smtp: Smtp,
    /// File storage in an S3 bucket instead of the local storage directory.
    pub s3: S3,
    pub backups: Backups,
    /// The time zone cron expressions are read in, for the automatic backups and the cron jobs of
    /// hooks (a slonbase setting; PocketBase always uses UTC).
    pub schedule: Schedule,
    pub logs: Logs,
    pub batch: Batch,
    pub rate_limits: RateLimits,
    pub trusted_proxy: TrustedProxy,
    /// When not empty, superusers can only sign in and act from these IPs or ranges.
    #[serde(rename = "superuserIPs")]
    pub superuser_ips: Vec<String>,
    /// The dashboard's sign-in page (a slonbase setting; PocketBase has none).
    pub login: Login,
    /// Who may call the API from a browser, how much it may upload, HTTPS and maintenance
    /// (a slonbase setting).
    pub security: Security,
    /// The HTML around every email's body (a slonbase setting).
    pub mail_layout: MailLayout,
    pub files: Files,
    /// Custom realtime topics (a slonbase setting; see [`crate::topics`]).
    pub realtime: Realtime,
    /// Superusers' roles by id (none: owner). Changed with `/api/team`, never sent by
    /// `/api/settings` nor changed by it.
    pub superuser_roles: std::collections::BTreeMap<String, String>,
    /// API keys (their hashes). Like the roles, only `/api/team` shows and changes them.
    pub api_keys: Vec<crate::roles::ApiKey>,
    /// Automations (and the cron jobs made in the dashboard, which are automations of one
    /// step). Only `/api/automations` and `/api/crons` show and change them.
    pub cron_jobs: Vec<crate::cron_jobs::JobDef>,
    /// The email templates automations send. Only `/api/templates` shows and changes them.
    pub templates: Vec<crate::templates::Template>,
    /// The values of the settings pages hook files declare (`settingsAdd`), by page. Only
    /// `/api/extensions/settings` shows and changes them.
    pub extensions: std::collections::BTreeMap<String, Map<String, Value>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Realtime {
    /// Who may receive what is published to each custom topic.
    pub topics: Vec<TopicRule>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TopicRule {
    /// A topic's name, or the start of names followed by `*`.
    pub name: String,
    /// As the API rules say it (`None`: superusers only).
    pub rule: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct MailLayout {
    pub enabled: bool,
    /// A whole HTML document with `{CONTENT}` where the email's body goes.
    pub html: String,
}

impl Default for MailLayout {
    fn default() -> Self {
        Self {
            enabled: true,
            html: crate::mail::DEFAULT_LAYOUT.into(),
        }
    }
}

/// An accent (a name or `#rrggbb`) as a color for emails: the named accents' light tone.
pub fn accent_hex(accent: &str) -> &str {
    match accent {
        "slate" => "#4f6478",
        "mauve" => "#7a5f86",
        "clay" => "#a2553b",
        "sand" => "#85693a",
        "teal" => "#1f7676",
        "ocean" => "#1f63a8",
        "indigo" => "#4c4fb3",
        "rose" => "#a8405e",
        "forest" => "#2f6b3f",
        "amber" => "#8f5c0e",
        "plum" => "#7d3b72",
        "graphite" => "#4b5563",
        a if a.len() == 7
            && a.starts_with('#')
            && a[1..].chars().all(|c| c.is_ascii_hexdigit())
            && !["#1055c9", "#4a5a72", "#5062a6"].contains(&a.to_ascii_lowercase().as_str()) =>
        {
            a
        }
        _ => "#4f7a6c",
    }
}

/// What the API accepts beyond rate limits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Security {
    /// Origins (`https://app.example.com`) whose pages may call the API; `*` for any, as
    /// PocketBase allows; empty for none (browsers then only call it from its own address).
    pub allowed_origins: Vec<String>,
    /// The largest request body, in MB (file uploads, mostly). Backups uploads aren't limited.
    pub max_upload_mb: u32,
    /// Tells browsers to use HTTPS only (`Strict-Transport-Security`), when the application
    /// URL is https.
    pub hsts: bool,
    /// The API answers 503 to everyone but superusers (the dashboard keeps working).
    pub maintenance: bool,
    pub maintenance_message: String,
    /// How often each account may be sent each kind of auth email, in seconds.
    pub auth_email_interval: u32,
    /// Refuses password sign-ins for an identity from an address after too many failures.
    pub login_lockout: LoginLockout,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LoginLockout {
    /// Failed sign-ins allowed in the window (0: off).
    pub attempts: u32,
    /// The window, in minutes (1 to 60).
    pub minutes: u32,
    /// Failed sign-ins allowed in the window for an account from all addresses together
    /// (0: off, the default). Counts failures whoever they come from, so someone who changes
    /// address between guesses is stopped too, and so can someone who wants a user locked out
    /// for the window; superusers are never locked out this way. Higher than `attempts`.
    pub account_attempts: u32,
}

/// The lockout's default: on since 2.4 (older installations are switched on once, see
/// `upgrade_login_lockout`).
pub const DEFAULT_LOCKOUT_ATTEMPTS: u32 = 10;

impl Default for LoginLockout {
    fn default() -> Self {
        Self {
            attempts: DEFAULT_LOCKOUT_ATTEMPTS,
            minutes: 15,
            account_attempts: 0,
        }
    }
}

/// Uploaded files (a slonbase setting).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Files {
    /// The largest file, in bytes, for file fields without a size of their own (0: 5 MB).
    pub default_max_size: i64,
    /// Thumbnails are made when asked for (off: the original is served).
    pub thumbs: bool,
}

impl Default for Files {
    fn default() -> Self {
        Self {
            default_max_size: 0,
            thumbs: true,
        }
    }
}

impl Default for Security {
    fn default() -> Self {
        Self {
            allowed_origins: vec!["*".into()],
            max_upload_mb: 128,
            hsts: false,
            maintenance: false,
            maintenance_message: String::new(),
            auth_email_interval: 60,
            login_lockout: LoginLockout::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Meta {
    pub app_name: String,
    /// Public URL of the app, used in email links.
    #[serde(rename = "appURL")]
    pub app_url: String,
    pub sender_name: String,
    pub sender_address: String,
    /// The dashboard's accent: one of [`ACCENTS`] or a `#rrggbb` color.
    pub accent_color: String,
    /// Hides the collection and record controls in the dashboard.
    pub hide_controls: bool,
    /// Branding assets (ids in `_slonbase.assets`, empty for none): the logo on light and on
    /// dark backgrounds (the dashboard, its sign-in page and emails) and the browser icon.
    pub logo: String,
    pub logo_dark: String,
    pub favicon: String,
}

/// The named accents the dashboard knows (their colors are in its stylesheet).
pub const ACCENTS: &[&str] = &[
    "sage", "slate", "mauve", "clay", "sand", "teal", "ocean", "indigo", "rose", "forest", "amber",
    "plum", "graphite",
];

/// The dashboard's sign-in page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Login {
    /// The heading (empty: "Sign in").
    pub title: String,
    /// The line under it (empty: the application's name).
    pub subtitle: String,
    /// An asset shown above the form (empty: the application's logo).
    pub logo: String,
    /// `split` (the form beside a code panel), `centered` (a card) or `minimal` (the form).
    pub layout: String,
    /// `none`, `grid` or `asset` (the image in `background_asset`).
    pub background: String,
    pub background_asset: String,
    /// A notice shown above the form, as plain text.
    pub notice: String,
    /// Links under the form (`https:` or `mailto:`), at most three.
    pub footer_links: Vec<LoginLink>,
    /// "Powered by slonbase" under the form.
    pub show_powered_by: bool,
}

impl Default for Login {
    fn default() -> Self {
        Self {
            title: String::new(),
            subtitle: String::new(),
            logo: String::new(),
            layout: "split".into(),
            background: "none".into(),
            background_asset: String::new(),
            notice: String::new(),
            footer_links: Vec::new(),
            show_powered_by: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LoginLink {
    pub label: String,
    pub url: String,
}

impl Settings {
    /// The branding assets the settings use, with where each is used.
    pub fn asset_uses(&self) -> Vec<(&str, &'static str)> {
        [
            (self.meta.logo.as_str(), "the logo"),
            (self.meta.logo_dark.as_str(), "the logo on dark backgrounds"),
            (self.meta.favicon.as_str(), "the browser icon"),
            (self.login.logo.as_str(), "the sign-in page's logo"),
            (
                self.login.background_asset.as_str(),
                "the sign-in page's background",
            ),
        ]
        .into_iter()
        .filter(|(id, _)| !id.is_empty())
        .collect()
    }
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            app_name: "slonbase".into(),
            app_url: "http://localhost:8090".into(),
            sender_name: "Support".into(),
            sender_address: "support@example.com".into(),
            accent_color: "sage".into(),
            hide_controls: false,
            logo: String::new(),
            logo_dark: String::new(),
            favicon: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Smtp {
    /// When disabled, emails are written to the log instead of being sent.
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    /// `PLAIN` or `LOGIN` (empty: chosen automatically).
    pub auth_method: String,
    /// Implicit TLS (usually port 465). Otherwise STARTTLS is used when offered.
    pub tls: bool,
    /// The name sent in `HELO`/`EHLO` (empty: the machine's host name).
    pub local_name: String,
}

impl Default for Smtp {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "smtp.example.com".into(),
            port: 587,
            username: String::new(),
            password: String::new(),
            auth_method: String::new(),
            tls: false,
            local_name: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct S3 {
    pub enabled: bool,
    pub bucket: String,
    pub region: String,
    /// e.g. `https://s3.eu-west-1.amazonaws.com` or `http://minio:9000`.
    pub endpoint: String,
    pub access_key: String,
    /// Never returned by the API; an empty value on update keeps the stored one.
    pub secret: String,
    pub force_path_style: bool,
    /// For file storage: answer file downloads with a redirect to a short-lived presigned
    /// URL, so clients download straight from the bucket (which they must be able to reach).
    pub presigned_downloads: bool,
}

impl S3 {
    pub fn config(&self) -> crate::s3::Config {
        crate::s3::Config {
            endpoint: self.endpoint.trim().to_string(),
            bucket: self.bucket.trim().to_string(),
            region: self.region.trim().to_string(),
            access_key: self.access_key.trim().to_string(),
            secret: self.secret.clone(),
            force_path_style: self.force_path_style,
        }
    }

    fn validate(&self, prefix: &str, errors: &mut Errors) {
        if !self.enabled {
            return;
        }
        for (key, value) in [
            ("bucket", &self.bucket),
            ("region", &self.region),
            ("endpoint", &self.endpoint),
            ("accessKey", &self.access_key),
            ("secret", &self.secret),
        ] {
            if value.trim().is_empty() {
                errors.add(
                    format!("{prefix}.{key}"),
                    "validation_required",
                    "Cannot be blank.",
                );
            }
        }
        if !self.endpoint.trim().is_empty() && !self.bucket.trim().is_empty() {
            if let Err(err) = crate::s3::Client::new(self.config()) {
                errors.invalid(format!("{prefix}.endpoint"), format!("{err:#}."));
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Schedule {
    /// `UTC` (the default, what PocketBase uses) or an IANA name (`Pacific/Auckland`).
    /// `0 3 * * *` runs at 03:00 on that zone's clocks.
    pub timezone: String,
    /// While true, the jobs made in the dashboard don't run on their schedule (for a
    /// maintenance window). "Run now" still works; hook jobs and the backup are not affected.
    pub pause_jobs: bool,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            timezone: "UTC".into(),
            pause_jobs: false,
        }
    }
}

/// A time zone by its IANA name (empty: UTC); `None` when it isn't one.
pub fn parse_timezone(name: &str) -> Option<chrono_tz::Tz> {
    if name.is_empty() {
        return Some(chrono_tz::Tz::UTC);
    }
    if name.len() > 64 {
        return None;
    }
    name.parse().ok()
}

impl Settings {
    /// The time zone schedules are read in (UTC when the setting isn't a valid name).
    pub fn timezone(&self) -> chrono_tz::Tz {
        parse_timezone(&self.schedule.timezone).unwrap_or(chrono_tz::Tz::UTC)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Backups {
    /// Automatic backups schedule (cron expression, empty: none).
    pub cron: String,
    /// Automatic backups to keep.
    pub cron_max_keep: u32,
    /// Where backups are stored (the local backups directory when disabled).
    pub s3: S3,
}

impl Default for Backups {
    fn default() -> Self {
        Self {
            cron: String::new(),
            cron_max_keep: 3,
            s3: S3::default(),
        }
    }
}

/// The largest integer JSON clients can read exactly (2^53 - 1).
const MAX_SAFE_JSON_INT: i64 = (1 << 53) - 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Logs {
    /// Largest serialized `data` of an entry, in bytes (0: 16 KiB); larger entries keep their
    /// leading attributes and get `"__pb_truncated__": true`.
    pub max_data_size: i64,
    /// Days logs are kept (0: logging disabled).
    pub max_days: u32,
    pub min_level: i32,
    #[serde(rename = "logIP")]
    pub log_ip: bool,
    pub log_auth_id: bool,
    /// Requests to paths starting with one of these aren't logged unless they fail with a
    /// server error (a slonbase setting).
    pub exclude_paths: Vec<String>,
    /// Requests slower than this many milliseconds are logged as warnings, whatever the
    /// minimum level (0: off; a slonbase setting).
    pub slow_request_ms: u32,
    /// At most this many entries are kept, the oldest deleted first (0: no limit; a
    /// slonbase setting).
    pub max_rows: u32,
}

impl Default for Logs {
    fn default() -> Self {
        Self {
            max_data_size: 0,
            max_days: 5,
            min_level: 0,
            log_ip: true,
            log_auth_id: false,
            exclude_paths: Vec::new(),
            slow_request_ms: 0,
            max_rows: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Batch {
    pub enabled: bool,
    pub max_requests: u32,
    /// Seconds.
    pub timeout: u64,
    /// Bytes (0: the default limit).
    pub max_body_size: u64,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            enabled: false,
            max_requests: 50,
            timeout: 3,
            max_body_size: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RateLimits {
    pub rules: Vec<RateLimitRule>,
    #[serde(rename = "excludedIPs")]
    pub excluded_ips: Vec<String>,
    pub enabled: bool,
}

impl Default for RateLimits {
    fn default() -> Self {
        let rule = |label: &str, duration, max_requests| RateLimitRule {
            label: label.into(),
            audience: String::new(),
            duration,
            max_requests,
        };
        Self {
            rules: vec![
                rule("*:auth", 3, 2),
                rule("*:create", 5, 20),
                rule("/api/batch", 1, 3),
                rule("/api/", 10, 300),
            ],
            excluded_ips: vec![],
            enabled: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RateLimitRule {
    /// A path prefix (`/api/`, `POST /api/files`) or `collection:action` (`*:auth`).
    pub label: String,
    /// `""` (everyone), `@guest` or `@auth`.
    pub audience: String,
    /// Seconds.
    pub duration: u64,
    pub max_requests: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TrustedProxy {
    /// Headers with the client IP set by a trusted proxy (e.g. `X-Forwarded-For`).
    pub headers: Vec<String>,
    #[serde(rename = "useLeftmostIP")]
    pub use_leftmost_ip: bool,
    /// The addresses or ranges of the proxies allowed to set those headers (`10.0.0.0/8`,
    /// `192.168.1.5`). When there are some, the headers are believed only on connections from
    /// them, and trusted proxies in a list are skipped from the right. Empty: the headers are
    /// believed from any connection (only safe when nothing but the proxy can reach slonbase).
    #[serde(default)]
    pub peers: Vec<String>,
}

impl Settings {
    /// Loads the settings, decrypting them with `key` when they're stored encrypted (see
    /// [`crate::secrets`]).
    ///
    /// Each section is a row (`settings:<section>`). Settings stored as one value (up to 2.6)
    /// are read too, a section's own row counting over them; a section with no row has its
    /// defaults.
    pub async fn load(
        client: &impl GenericClient,
        key: Option<&crate::secrets::SecretsKey>,
    ) -> anyhow::Result<Self> {
        let rows = client
            .query(
                "SELECT key, value FROM _slonbase.params
                 WHERE key = $1 OR starts_with(key, $2) OR key = $3",
                &[&LEGACY_KEY, &SECTION_PREFIX, &REVISION_KEY],
            )
            .await?;
        let mut whole = Map::new();
        let mut sections = Map::new();
        let mut revision = 0;
        for row in rows {
            let name: String = row.get(0);
            if name == REVISION_KEY {
                let stored: Value = row.get(1);
                revision = stored.as_u64().unwrap_or(0);
                continue;
            }
            let value = crate::secrets::from_stored(row.get(1), key, &name, "settings")?;
            match name.strip_prefix(SECTION_PREFIX) {
                Some(section) => {
                    sections.insert(section.to_string(), value);
                }
                None => {
                    if let Value::Object(legacy) = value {
                        whole = legacy;
                    }
                }
            }
        }
        whole.extend(sections);
        let mut settings: Settings = serde_json::from_value(Value::Object(whole))?;
        settings.revision = revision;
        Ok(settings)
    }

    /// The sections as they are stored: each section's name and value.
    fn sections(&self) -> Vec<(&'static str, Value)> {
        let mut value = serde_json::to_value(self).expect("settings serialize");
        SECTIONS
            .iter()
            .map(|s| (s.name, value[s.name].take()))
            .collect()
    }

    /// Saves the settings of a new installation: the defaults, with rate limits on.
    /// Settings saved before (by a migration, say) are kept.
    pub(crate) async fn init(client: &impl GenericClient) -> anyhow::Result<()> {
        let stored = client
            .query_opt(
                "SELECT 1 FROM _slonbase.params WHERE key = $1 OR starts_with(key, $2) LIMIT 1",
                &[&LEGACY_KEY, &SECTION_PREFIX],
            )
            .await?;
        if stored.is_some() {
            return Ok(());
        }
        let mut settings = Self::default();
        settings.rate_limits.enabled = true;
        for (name, value) in settings.sections() {
            client
                .execute(
                    "INSERT INTO _slonbase.params (key, value) VALUES ($1, $2)
                     ON CONFLICT (key) DO NOTHING",
                    &[&format!("{SECTION_PREFIX}{name}"), &value],
                )
                .await?;
        }
        Ok(())
    }

    /// Saves the settings, encrypted with `key` if there's one: every section, or only those
    /// that differ from `stored` (the settings as they were just read, in the same
    /// transaction). Settings still stored as one value are converted: every section is
    /// written and the one value removed.
    ///
    /// Returns the revision these settings now have: one more than the stored one when a
    /// section was written, which is bumped in the same transaction (and under the row's lock,
    /// so concurrent saves get distinct, ordered numbers); the stored one when nothing differed.
    pub(crate) async fn save(
        &self,
        client: &impl GenericClient,
        key: Option<&crate::secrets::SecretsKey>,
        stored: Option<&Settings>,
    ) -> anyhow::Result<u64> {
        let converted = client
            .execute(
                "DELETE FROM _slonbase.params WHERE key = $1",
                &[&LEGACY_KEY],
            )
            .await?
            > 0;
        let before = match converted {
            true => None,
            false => stored.map(Settings::sections),
        };
        let mut written = converted;
        for (n, (name, value)) in self.sections().into_iter().enumerate() {
            if before.as_ref().is_some_and(|b| b[n].1 == value) {
                continue;
            }
            client
                .execute(
                    "INSERT INTO _slonbase.params (key, value) VALUES ($1, $2)
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated = now()",
                    &[
                        &format!("{SECTION_PREFIX}{name}"),
                        &crate::secrets::to_stored(&value, key, &format!("{SECTION_PREFIX}{name}")),
                    ],
                )
                .await?;
            written = true;
        }
        if !written {
            return Ok(stored.map_or(self.revision, |s| s.revision));
        }
        // (a number, bumped by the statement itself: no read in between that another change
        // could slip a bump into)
        let row = client
            .query_one(
                "INSERT INTO _slonbase.params (key, value) VALUES ($1, to_jsonb(1::bigint))
                 ON CONFLICT (key) DO UPDATE
                 SET value = to_jsonb((params.value #>> '{}')::bigint + 1), updated = now()
                 RETURNING (value #>> '{}')::bigint",
                &[&REVISION_KEY],
            )
            .await?;
        Ok(row.get::<_, i64>(0).max(0) as u64)
    }

    /// The representation returned by the API: no private sections, and no passwords or
    /// secrets.
    pub(crate) fn public_json(&self) -> Value {
        let mut value = serde_json::to_value(self).expect("settings serialize");
        for section in SECTIONS {
            if section.private {
                if let Some(o) = value.as_object_mut() {
                    o.remove(section.name);
                }
                continue;
            }
            for pointer in section.secrets {
                if let Some(secret) = secret_at(&mut value[section.name], pointer) {
                    secret.clear();
                }
            }
        }
        value
    }
}

impl Settings {
    /// [`Settings::public_json`] for a viewer: the same shape, without the details of the
    /// installation's infrastructure (mail and storage servers, the proxies and the addresses
    /// superusers may use). What is on or off stays visible. Passwords and secrets are never
    /// returned, to anyone.
    pub(crate) fn viewer_json(&self) -> Value {
        let mut value = self.public_json();
        fn blank(value: &mut Value, pointer: &str) {
            if let Some(v) = value.pointer_mut(pointer) {
                *v = match v {
                    Value::Array(_) => Value::Array(Vec::new()),
                    _ => Value::String(String::new()),
                };
            }
        }
        for pointer in [
            "/smtp/host",
            "/smtp/username",
            "/smtp/localName",
            "/s3/bucket",
            "/s3/endpoint",
            "/s3/accessKey",
            "/backups/s3/bucket",
            "/backups/s3/endpoint",
            "/backups/s3/accessKey",
            "/trustedProxy/peers",
            "/superuserIPs",
        ] {
            blank(&mut value, pointer);
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn changes_are_what_differs() {
        let old = json!({ "meta": { "appName": "A", "appURL": "u" }, "logs": { "maxDays": 7 },
                          "trustedProxy": { "peers": ["10.0.0.0/8"] } });
        assert_eq!(changes(&old, &old), None);
        let new = json!({ "meta": { "appName": "B", "appURL": "u" }, "logs": { "maxDays": 7 },
                          "trustedProxy": { "peers": [] } });
        assert_eq!(
            changes(&old, &new),
            Some(json!({ "meta": { "appName": "B" }, "trustedProxy": { "peers": [] } }))
        );
        // a key that wasn't there is a change
        assert_eq!(
            changes(&old, &json!({ "smtp": { "host": "h" } })),
            Some(json!({ "smtp": { "host": "h" } }))
        );
    }

    #[test]
    fn defaults_match_pocketbase_shape() {
        let value = Settings::default().public_json();
        for key in [
            "meta",
            "smtp",
            "s3",
            "backups",
            "logs",
            "batch",
            "rateLimits",
            "trustedProxy",
            "superuserIPs",
        ] {
            assert!(value.get(key).is_some(), "{key}");
        }
        assert_eq!(value["rateLimits"]["rules"][0]["label"], "*:auth");
        assert_eq!(value["logs"]["logIP"], true);
        assert_eq!(value["backups"]["s3"]["secret"], "");
        assert!(validate(&Settings::default()).is_empty());
    }

    #[test]
    fn every_field_of_the_settings_is_a_section() {
        let value = serde_json::to_value(Settings::default()).unwrap();
        let fields: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut sections: Vec<&str> = SECTIONS.iter().map(|s| s.name).collect();
        sections.sort_unstable();
        let mut sorted = fields.clone();
        sorted.sort_unstable();
        assert_eq!(sections, sorted);
        // and every secret a section names is there
        for section in SECTIONS {
            for pointer in section.secrets {
                assert!(
                    matches!(value[section.name].pointer(pointer), Some(Value::String(_))),
                    "{}{pointer}",
                    section.name
                );
            }
        }
    }

    #[test]
    fn secrets_are_hidden_and_kept_when_left_empty() {
        let mut current = Settings::default();
        current.smtp.password = "p".into();
        current.s3.secret = "s".into();
        current.backups.s3.secret = "b".into();
        let public = current.public_json();
        assert_eq!(public["smtp"]["password"], "");
        assert_eq!(public["s3"]["secret"], "");
        assert_eq!(public["backups"]["s3"]["secret"], "");
        assert!(public.get("apiKeys").is_none() && public.get("cronJobs").is_none());
        assert!(public.get("superuserRoles").is_none());

        let body = json!({ "smtp": { "password": "", "port": 2525 }, "s3": { "secret": "new" } });
        let Value::Object(body) = body else {
            unreachable!()
        };
        let next = prepare_patch(&current, body, &Default::default(), false).unwrap();
        assert_eq!(next.smtp.password, "p");
        assert_eq!(next.smtp.port, 2525);
        assert_eq!(next.s3.secret, "new");
        assert_eq!(next.backups.s3.secret, "b");
    }

    #[test]
    fn topic_rules_are_checked_when_they_change() {
        let patch = |body: Value| {
            let Value::Object(body) = body else {
                unreachable!()
            };
            body
        };
        let bad = json!({ "realtime": { "topics": [{ "name": "a", "rule": "nope = 1" }] } });
        let err = prepare_patch(&Settings::default(), patch(bad), &Default::default(), false)
            .expect_err("an invalid rule");
        assert!(
            err.data["realtime"]["topics"]["0"].get("rule").is_some(),
            "{err:?}"
        );
        // a rule stored before doesn't stop another section from being saved
        let mut current = Settings::default();
        current.realtime.topics.push(TopicRule {
            name: "a".into(),
            rule: Some("@collection.gone.id != ''".into()),
        });
        let other = json!({ "meta": { "appName": "Other" } });
        prepare_patch(&current, patch(other), &Default::default(), false).unwrap();
    }

    #[test]
    fn merges_recursively() {
        let mut target = json!({ "a": { "b": 1, "c": { "d": 2, "e": 3 } }, "list": [1, 2] });
        merge(
            &mut target,
            json!({ "a": { "c": { "d": 9 } }, "list": [3] }),
        );
        assert_eq!(
            target,
            json!({ "a": { "b": 1, "c": { "d": 9, "e": 3 } }, "list": [3] })
        );
    }
}
