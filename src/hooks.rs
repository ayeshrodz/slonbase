//! Hooks: code that runs around record requests and after record changes, plus cron jobs
//! and startup callbacks. They're registered before the server starts, from Rust (see
//! [`crate::Extensions`]) or from JavaScript files (`*.pb.js`).
//!
//! A hook receives the event and a [`Next`] handle. Calling `next.run(e)` runs the
//! following hooks and then the action itself (writing the record, for example), and
//! returns the event as the action left it. A hook can change the event before calling
//! `next`, change it afterwards, or return early (with an error, or with a custom
//! `response`) to skip the action:
//!
//! ```no_run
//! # let mut hooks = slonbase::hooks::Hooks::default();
//! hooks.on_record_create_request.add(&["posts"], |mut e, next| async move {
//!     e.record.insert("status".into(), "draft".into());
//!     next.run(e).await
//! });
//! ```

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::response::Response;
use serde_json::{Map, Value};

use crate::auth::{AuthRecord, RequestAuth};
use crate::collections::model::Collection;
use crate::core::Core;
use crate::error::ApiError;
use crate::filter::RequestInfo;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
pub type HookResult<E> = Result<E, ApiError>;

type HandlerFn<E> = dyn Fn(E, Next<E>) -> BoxFuture<HookResult<E>> + Send + Sync;
type LastFn<E> = Box<dyn FnOnce(E) -> BoxFuture<HookResult<E>> + Send>;

struct Handler<E> {
    /// Collection ids or names the handler is limited to (empty: all).
    collections: Vec<String>,
    f: Arc<HandlerFn<E>>,
}

/// Runs the rest of a hook chain: the following handlers, then the action.
pub struct Next<E> {
    handlers: Arc<[Arc<HandlerFn<E>>]>,
    index: usize,
    last: LastFn<E>,
}

impl<E: Send + 'static> Next<E> {
    pub async fn run(self, e: E) -> HookResult<E> {
        match self.handlers.get(self.index).cloned() {
            Some(handler) => {
                let next = Next {
                    handlers: self.handlers,
                    index: self.index + 1,
                    last: self.last,
                };
                handler(e, next).await
            }
            None => (self.last)(e).await,
        }
    }
}

/// The handlers of one event.
pub struct Hook<E> {
    handlers: Vec<Handler<E>>,
}

impl<E> Default for Hook<E> {
    fn default() -> Self {
        Self {
            handlers: Vec::new(),
        }
    }
}

impl<E: Send + 'static> Hook<E> {
    /// Adds a handler, limited to the given collections (ids or names; empty for all).
    pub fn add<F, Fut>(&mut self, collections: &[&str], f: F)
    where
        F: Fn(E, Next<E>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HookResult<E>> + Send + 'static,
    {
        self.add_boxed(
            collections.iter().map(|c| c.to_string()).collect(),
            Arc::new(move |e, next| Box::pin(f(e, next))),
        );
    }

    pub(crate) fn add_boxed(&mut self, collections: Vec<String>, f: Arc<HandlerFn<E>>) {
        self.handlers.push(Handler { collections, f });
    }

    fn applicable(&self, c: Option<&Collection>) -> Arc<[Arc<HandlerFn<E>>]> {
        self.handlers
            .iter()
            .filter(|h| {
                h.collections.is_empty()
                    || c.is_some_and(|c| h.collections.iter().any(|n| *n == c.id || *n == c.name))
            })
            .map(|h| h.f.clone())
            .collect()
    }

    /// Whether any handler is registered, for any collection.
    pub fn has_any_handlers(&self) -> bool {
        !self.handlers.is_empty()
    }

    /// Whether any handler runs for the collection.
    pub fn has_handlers(&self, c: Option<&Collection>) -> bool {
        !self.applicable(c).is_empty()
    }

    /// Runs the handlers for the collection, then `last` (the action).
    pub async fn trigger<L, LF>(&self, c: Option<&Collection>, e: E, last: L) -> HookResult<E>
    where
        L: FnOnce(E) -> LF + Send + 'static,
        LF: Future<Output = HookResult<E>> + Send + 'static,
    {
        let next = Next {
            handlers: self.applicable(c),
            index: 0,
            last: Box::new(move |e| Box::pin(last(e))),
        };
        next.run(e).await
    }

    /// [`Hook::trigger`], with whether `last` ran: every handler called `next`.
    pub(crate) async fn trigger_through<L, LF>(
        &self,
        c: Option<&Collection>,
        e: E,
        last: L,
    ) -> Result<(E, bool), ApiError>
    where
        L: FnOnce(E) -> LF + Send + 'static,
        LF: Future<Output = HookResult<E>> + Send + 'static,
    {
        let ran = Arc::new(AtomicBool::new(false));
        let reached = ran.clone();
        let e = self
            .trigger(c, e, move |e| {
                reached.store(true, Ordering::SeqCst);
                last(e)
            })
            .await?;
        Ok((e, ran.load(Ordering::SeqCst)))
    }
}

/// A record request (create, update, delete or view) before it's handled.
pub struct RecordRequestEvent {
    pub core: Arc<Core>,
    pub collection: Arc<Collection>,
    /// Create: the submitted data. Update: the current record with the submitted data
    /// applied. Delete and view: the record. After `next`, the record as the caller sees
    /// it (create, update), which is what's sent back.
    pub record: Map<String, Value>,
    pub auth: RequestAuth,
    pub request: Arc<RequestInfo>,
    /// Set to answer with this response instead of the record.
    pub response: Option<Response>,
}

/// A records list request, with the page of records about to be returned.
pub struct RecordsListEvent {
    pub core: Arc<Core>,
    pub collection: Arc<Collection>,
    pub records: Vec<Value>,
    pub page: i64,
    pub per_page: i64,
    pub total_items: i64,
    pub total_pages: i64,
    pub auth: RequestAuth,
    pub request: Arc<RequestInfo>,
    pub response: Option<Response>,
}

/// An auth request (signing in, refreshing a token, verification, password resets, email
/// changes and OTPs), before it's handled. `next` runs the action, which sets `response`;
/// a handler that doesn't call it answers with its own `response` (or an empty 200).
///
/// `data` holds what the hook has besides the record, by PocketBase's names, and changes
/// to it are used by the action:
///
/// | Hook | `data` |
/// |---|---|
/// | `on_record_auth_request` (every sign-in and refresh) | `token`, `meta`, `authMethod` |
/// | `on_record_auth_with_password_request` | `identity`, `identityField`, `password` |
/// | `on_record_auth_with_oauth2_request` | `providerName`, `oauth2User`, `createData`, `isNewRecord` |
/// | `on_record_request_otp_request` | `password` (the one-time password to send) |
/// | `on_record_auth_with_otp_request` | `otp` (`id`, `collectionRef`, `recordRef`, `sentTo`) |
/// | `on_record_request_email_change_request`, `on_record_confirm_email_change_request` | `newEmail` |
pub struct AuthRequestEvent {
    pub core: Arc<Core>,
    pub collection: Arc<Collection>,
    /// The auth record, with its secrets. `None` when no record matched the identity or
    /// email (password sign-ins and OTP requests); a handler can set it, to find records
    /// its own way.
    pub record: Option<AuthRecord>,
    pub data: Map<String, Value>,
    pub auth: RequestAuth,
    pub request: Arc<RequestInfo>,
    pub response: Option<Response>,
}

impl AuthRequestEvent {
    /// A string of `data` (empty when missing).
    pub fn str(&self, key: &str) -> &str {
        self.data
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// Any request (the API, the dashboard and custom routes), before it's routed: global
/// middleware. `next` hands the request to the router and sets the response; a handler
/// that doesn't call it answers with its own response (or an empty 200).
pub struct RequestEvent {
    pub core: Arc<Core>,
    /// The caller (none for a missing or invalid token).
    pub auth: RequestAuth,
    /// The request, until `next` takes it.
    pub request: Option<axum::extract::Request>,
    pub response: Option<Response>,
}

/// A collection change, before it's applied (create, update, delete) or after it was.
pub struct CollectionEvent {
    pub core: Arc<Core>,
    /// The collection as JSON (with secrets before the change, masked after it). Changes
    /// made by a create or update handler are applied and validated like the request.
    pub collection: Map<String, Value>,
}

/// A collection change that failed (validation, a hook or the database), with its error.
pub struct CollectionErrorEvent {
    pub core: Arc<Core>,
    /// The collection as it would have been saved (or the stored one, for a delete).
    pub collection: Map<String, Value>,
    pub error: ApiError,
}

/// A record about to be sent to a client: in record responses (lists, views, creates,
/// updates, batches and auth responses), as an expanded relation and in realtime messages.
/// `record` is the record as the client sees it (hidden fields left out, with `expand`);
/// changes to it are sent.
pub struct RecordEnrichEvent {
    pub core: Arc<Core>,
    pub collection: Arc<Collection>,
    pub record: Map<String, Value>,
    /// The request the record is sent for (for realtime, the subscriber's auth).
    pub request: Arc<RequestInfo>,
}

/// An email about to be sent (`next` sends it; a handler that doesn't call it skips it).
pub struct MailerEvent {
    pub message: crate::mail::Message,
    /// What the email is for: `verification`, `passwordReset`, `emailChange`, `otp`,
    /// `authAlert`, or empty for other emails (test emails, hooks).
    pub kind: String,
    /// The auth collection and record of an auth email.
    pub collection: Option<Arc<Collection>>,
    /// The record without its secrets (password hash, token key).
    pub record: Option<Map<String, Value>>,
}

/// A record that was created, updated or deleted (after its transaction committed).
pub struct RecordEvent {
    pub core: Arc<Core>,
    pub collection: Arc<Collection>,
    /// All values of the record, including hidden fields (but not password hashes and
    /// token keys).
    pub record: Map<String, Value>,
}

/// A record create, update or delete that failed (its own error, or its transaction's),
/// reported after the transaction rolled back.
pub struct RecordErrorEvent {
    pub core: Arc<Core>,
    pub collection: Arc<Collection>,
    /// The record: what a create would have written, or the stored record with an update's
    /// data applied (without passwords and token keys).
    pub record: Map<String, Value>,
    pub error: ApiError,
}

/// An event of the realtime, file, settings, backup and terminate hooks: the request (when
/// there is one) and the event's values by PocketBase's names in `data`, which handlers can
/// read and change. `next` runs the action, which uses `data`; a request handler that
/// doesn't call it answers with its own `response` (or an empty 200).
///
/// | Hook | `data` |
/// |---|---|
/// | `on_realtime_connect_request` | `client` (`id`, `subscriptions`, `auth`), `idleTimeout`, `maxTimeout` (nanoseconds, like Go's durations; 0 = none) |
/// | `on_realtime_subscribe_request` | `client`, `subscriptions` (the topics to set) |
/// | `on_realtime_message_send` | `client`, `message` (`name`, `data` as text) |
/// | `on_file_download_request` | `record`, `fileField`, `servedPath`, `servedName`, `thumbError` |
/// | `on_file_token_request` | `record` (the caller), `token` |
/// | `on_settings_list_request` | `settings` (secrets masked) |
/// | `on_settings_update_request` | `oldSettings`, `newSettings` (what's saved) |
/// | `on_settings_reload` | `settings` |
/// | `on_backup_create`, `on_backup_restore` | `name`, `exclude` |
/// | `on_terminate` | `isRestart` |
/// | `on_collections_list_request` | `collections` (the page), `result` (`page`, `perPage`, `totalItems`, `totalPages`, `items`: what's sent) |
/// | `on_collection_view_request`, `on_collection_delete_request` | `collection` |
/// | `on_collection_create_request`, `on_collection_update_request` | `collection` (what's saved; after `next`, as saved) |
/// | `on_collections_import_request` | `collectionsData`, `deleteMissing` |
/// | `on_batch_request` | `batch` (the requests: `method`, `url`, `headers`, `body`) |
pub struct DataEvent {
    pub core: Arc<Core>,
    /// The collection of file hooks (handlers limited to collections see only theirs).
    pub collection: Option<Arc<Collection>>,
    pub auth: RequestAuth,
    /// The request, for request hooks (realtime, files, settings).
    pub request: Option<Arc<RequestInfo>>,
    pub data: Map<String, Value>,
    pub response: Option<Response>,
}

impl DataEvent {
    /// An event without a request (settings reloads, backups, terminate).
    pub fn new(core: &Arc<Core>, data: Map<String, Value>) -> Self {
        Self {
            core: core.clone(),
            collection: None,
            auth: RequestAuth::default(),
            request: None,
            data,
            response: None,
        }
    }

    /// A string of `data` (empty when missing).
    pub fn str(&self, key: &str) -> &str {
        self.data
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// `data` from `(key, value)` pairs.
pub fn data<const N: usize>(pairs: [(&str, Value); N]) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// A cron job, run by one instance each minute its schedule matches.
pub struct CronJob {
    pub id: String,
    pub expression: String,
    pub(crate) schedule: crate::cron::Schedule,
    pub(crate) run: Arc<CronFn>,
}

/// A settings page an extension declares: the dashboard draws its form under Settings,
/// Extensions, the values are stored with the settings (sealed, backed up, the same on every
/// instance) and the extension reads them (`$app.settings().ext(name)`).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SettingsForm {
    /// What the values are stored and read by: 1 to 40 lower case letters, digits, `_`, `-`.
    pub name: String,
    pub title: String,
    pub fields: Vec<SettingsField>,
}

/// One value of a [`SettingsForm`].
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SettingsField {
    pub name: String,
    pub label: String,
    /// `text`, `textarea`, `number`, `bool`, `select` or `secret` (never sent back).
    #[serde(rename = "type")]
    pub kind: String,
    pub help: String,
    /// The choices of a `select`.
    pub options: Vec<String>,
    /// The value while none is saved.
    pub default: Value,
    pub required: bool,
}

impl SettingsForm {
    /// The saved `values` of the form with the defaults of what isn't saved.
    pub fn values(&self, saved: Option<&Map<String, Value>>) -> Map<String, Value> {
        self.fields
            .iter()
            .map(|field| {
                let value = saved
                    .and_then(|s| s.get(&field.name))
                    .cloned()
                    .unwrap_or_else(|| field.default.clone());
                (field.name.clone(), value)
            })
            .collect()
    }
}

type LoadFn = dyn Fn(&Arc<Core>) + Send + Sync;
type ReadyFn = dyn Fn(Arc<Core>) -> BoxFuture<()> + Send + Sync;
pub(crate) type CronFn = dyn Fn(Arc<Core>) -> BoxFuture<Result<(), ApiError>> + Send + Sync;
/// A function an automation's `script` step runs: it gets the step's input and the run's
/// context (`automation`, `now`, `item`, `index`, `trigger`), and what it returns is the
/// step's result.
pub(crate) type StepFn =
    dyn Fn(Arc<Core>, Value, Value) -> BoxFuture<Result<Value, ApiError>> + Send + Sync;

/// All registered hooks.
#[derive(Default)]
pub struct Hooks {
    /// What loading the hook files registered, for the Extensions page.
    pub(crate) loaded: crate::extensions::Loaded,
    /// Runs for every request when the server is ready (see [`RequestEvent`]).
    pub on_request: Hook<RequestEvent>,
    pub on_record_create_request: Hook<RecordRequestEvent>,
    pub on_record_update_request: Hook<RecordRequestEvent>,
    pub on_record_delete_request: Hook<RecordRequestEvent>,
    pub on_record_view_request: Hook<RecordRequestEvent>,
    pub on_records_list_request: Hook<RecordsListEvent>,
    /// Every sign-in (password, OTP, OAuth2), token refresh and impersonation, before the
    /// token and record are sent back (and before the MFA check).
    pub on_record_auth_request: Hook<AuthRequestEvent>,
    pub on_record_auth_with_password_request: Hook<AuthRequestEvent>,
    pub on_record_auth_with_oauth2_request: Hook<AuthRequestEvent>,
    pub on_record_auth_refresh_request: Hook<AuthRequestEvent>,
    pub on_record_request_otp_request: Hook<AuthRequestEvent>,
    pub on_record_auth_with_otp_request: Hook<AuthRequestEvent>,
    pub on_record_request_verification_request: Hook<AuthRequestEvent>,
    pub on_record_confirm_verification_request: Hook<AuthRequestEvent>,
    pub on_record_request_password_reset_request: Hook<AuthRequestEvent>,
    pub on_record_confirm_password_reset_request: Hook<AuthRequestEvent>,
    pub on_record_request_email_change_request: Hook<AuthRequestEvent>,
    pub on_record_confirm_email_change_request: Hook<AuthRequestEvent>,
    /// Model hooks: every create, update and delete (the API, batches and the record
    /// service), before it's written, inside its transaction. Changes to `record` are
    /// written; an error aborts the write.
    pub on_record_create: Hook<RecordEvent>,
    pub on_record_update: Hook<RecordEvent>,
    pub on_record_delete: Hook<RecordEvent>,
    /// Runs after a record's own validation passed, before it's written (create and
    /// update); an error rejects the write.
    pub on_record_validate: Hook<RecordEvent>,
    /// The write itself (after validation, in its transaction): `next` writes the record,
    /// so code after it sees the written record. Field changes made before `next` are
    /// written (checked like the request's; files and passwords can't change here); an
    /// error, or a handler that doesn't call `next`, cancels the write.
    pub on_record_create_execute: Hook<RecordEvent>,
    pub on_record_update_execute: Hook<RecordEvent>,
    pub on_record_delete_execute: Hook<RecordEvent>,
    /// After a create, update or delete failed: a hook or validation error, a database
    /// error, or the transaction failing (run in the background, after the rollback).
    pub on_record_after_create_error: Hook<RecordErrorEvent>,
    pub on_record_after_update_error: Hook<RecordErrorEvent>,
    pub on_record_after_delete_error: Hook<RecordErrorEvent>,
    /// Collection changes through the API, before they're applied; an error cancels them.
    pub on_collection_create: Hook<CollectionEvent>,
    pub on_collection_update: Hook<CollectionEvent>,
    pub on_collection_delete: Hook<CollectionEvent>,
    /// After a collection's own validation passed (API changes, before the execute hooks);
    /// an error rejects the change. Changes to the collection are ignored.
    pub on_collection_validate: Hook<CollectionEvent>,
    /// The schema change itself, after validation: `next` applies it. Changes to the
    /// collection are ignored here (make them in `on_collection_create`, ...); an error, or a
    /// handler that doesn't call `next`, cancels the change. Imports don't run these.
    pub on_collection_create_execute: Hook<CollectionEvent>,
    pub on_collection_update_execute: Hook<CollectionEvent>,
    pub on_collection_delete_execute: Hook<CollectionEvent>,
    /// After a collection change through the API or a hook failed (run in the background).
    pub on_collection_after_create_error: Hook<CollectionErrorEvent>,
    pub on_collection_after_update_error: Hook<CollectionErrorEvent>,
    pub on_collection_after_delete_error: Hook<CollectionErrorEvent>,
    /// After a collection change was applied (run in the background).
    pub on_collection_after_create_success: Hook<CollectionEvent>,
    pub on_collection_after_update_success: Hook<CollectionEvent>,
    pub on_collection_after_delete_success: Hook<CollectionEvent>,
    /// Every record sent to a client (see [`RecordEnrichEvent`]).
    pub on_record_enrich: Hook<RecordEnrichEvent>,
    /// Every email (handlers limited to collections see only auth emails of those).
    pub on_mailer_send: Hook<MailerEvent>,
    pub on_record_after_create_success: Hook<RecordEvent>,
    pub on_record_after_update_success: Hook<RecordEvent>,
    pub on_record_after_delete_success: Hook<RecordEvent>,
    /// A realtime connection being opened: `next` registers the client and opens the
    /// stream, and returns right away (in PocketBase it returns when the connection
    /// closes). A handler that doesn't call it refuses the connection.
    pub on_realtime_connect_request: Hook<DataEvent>,
    /// A client setting its subscriptions: `next` applies `subscriptions`.
    pub on_realtime_subscribe_request: Hook<DataEvent>,
    /// Every message sent to a realtime client, `PB_CONNECT` included: `next` sends
    /// `message`; a handler that doesn't call it skips the message, and an error closes
    /// the connection.
    pub on_realtime_message_send: Hook<DataEvent>,
    /// A file download (handlers can be limited to collections): `next` serves
    /// `servedPath` (a storage key) as `servedName`.
    pub on_file_download_request: Hook<DataEvent>,
    /// A file token request (handlers can be limited to the caller's collection): `next`
    /// answers with `token`.
    pub on_file_token_request: Hook<DataEvent>,
    pub on_settings_list_request: Hook<DataEvent>,
    /// `next` saves `newSettings` (validated like the request).
    pub on_settings_update_request: Hook<DataEvent>,
    /// After the settings changed: an update here or on another instance, a restore, and
    /// once at startup.
    pub on_settings_reload: Hook<DataEvent>,
    /// Every backup: the API, automatic backups and hooks. `next` creates it as `name`.
    pub on_backup_create: Hook<DataEvent>,
    /// Before a restore; `next` restores `name`.
    pub on_backup_restore: Hook<DataEvent>,
    /// When the server stops (after it stops taking requests).
    pub on_terminate: Hook<DataEvent>,
    /// The collections API (superusers): `next` answers the request.
    pub on_collections_list_request: Hook<DataEvent>,
    pub on_collection_view_request: Hook<DataEvent>,
    pub on_collection_create_request: Hook<DataEvent>,
    pub on_collection_update_request: Hook<DataEvent>,
    pub on_collection_delete_request: Hook<DataEvent>,
    pub on_collections_import_request: Hook<DataEvent>,
    /// A batch request, before its requests run: `next` runs `batch`.
    pub on_batch_request: Hook<DataEvent>,
    pub(crate) crons: Vec<CronJob>,
    pub(crate) steps: std::collections::BTreeMap<String, Arc<StepFn>>,
    pub(crate) settings_forms: Vec<SettingsForm>,
    pub(crate) on_ready: Vec<Arc<ReadyFn>>,
    /// What needs the core as soon as there is one, before the migrations.
    pub(crate) on_load: Vec<Arc<LoadFn>>,
}

impl Hooks {
    /// Adds a cron job (`minute hour day month weekday`, read in the `schedule.timezone` setting,
    /// UTC by default). The id must be unique.
    pub fn cron<F, Fut>(&mut self, id: &str, expression: &str, f: F) -> anyhow::Result<()>
    where
        F: Fn(Arc<Core>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), ApiError>> + Send + 'static,
    {
        self.add_cron(id, expression, Arc::new(move |core| Box::pin(f(core))))
    }

    pub(crate) fn add_cron(
        &mut self,
        id: &str,
        expression: &str,
        run: Arc<CronFn>,
    ) -> anyhow::Result<()> {
        let schedule = crate::cron::Schedule::parse(expression)
            .ok_or_else(|| anyhow::anyhow!("invalid cron expression {expression:?}"))?;
        anyhow::ensure!(
            !id.is_empty() && !id.starts_with("__") && !id.starts_with(crate::cron_jobs::ID_PREFIX),
            "invalid cron job id {id:?}"
        );
        // re-adding a job replaces it (like PocketBase)
        self.crons.retain(|job| job.id != id);
        self.crons.push(CronJob {
            id: id.to_string(),
            expression: expression.to_string(),
            schedule,
            run,
        });
        Ok(())
    }

    /// Registers a function that automations can run as a step (`automationStep` in hook
    /// files): `f` gets the step's input and the run's context, and returns the step's result.
    /// The name is what a step refers to: 1 to 60 letters, digits, `_`, `-` and `.`.
    pub fn step<F, Fut>(&mut self, name: &str, f: F) -> anyhow::Result<()>
    where
        F: Fn(Arc<Core>, Value, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, ApiError>> + Send + 'static,
    {
        self.add_step(
            name,
            Arc::new(move |core, input, context| Box::pin(f(core, input, context))),
        )
    }

    pub(crate) fn add_step(&mut self, name: &str, run: Arc<StepFn>) -> anyhow::Result<()> {
        anyhow::ensure!(
            !name.is_empty()
                && name.len() <= 60
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
            "invalid step function name {name:?}: 1 to 60 letters, digits, _, - and ."
        );
        // registering a name again replaces it (as for cron jobs)
        self.steps.insert(name.to_string(), run);
        Ok(())
    }

    /// Declares a settings page (`settingsAdd` in hook files). Declaring a name again replaces
    /// the page.
    pub fn settings(&mut self, form: SettingsForm) -> anyhow::Result<()> {
        let plain = |name: &str, max: usize| {
            !name.is_empty()
                && name.len() <= max
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
        };
        anyhow::ensure!(
            plain(&form.name, 40),
            "invalid settings page name {:?}: 1 to 40 lower case letters, digits, _ and -",
            form.name
        );
        anyhow::ensure!(
            !form.fields.is_empty() && form.fields.len() <= 40,
            "settings page {:?}: 1 to 40 fields",
            form.name
        );
        let mut names = std::collections::BTreeSet::new();
        for field in &form.fields {
            anyhow::ensure!(
                !field.name.is_empty()
                    && field.name.len() <= 40
                    && field
                        .name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && names.insert(&field.name),
                "settings page {:?}: invalid or repeated field name {:?}",
                form.name,
                field.name
            );
            anyhow::ensure!(
                ["text", "textarea", "number", "bool", "select", "secret"]
                    .contains(&field.kind.as_str()),
                "settings page {:?}: field {:?} has an unknown type {:?}",
                form.name,
                field.name,
                field.kind
            );
            anyhow::ensure!(
                field.kind != "select" || !field.options.is_empty(),
                "settings page {:?}: the select {:?} has no options",
                form.name,
                field.name
            );
        }
        self.settings_forms.retain(|f| f.name != form.name);
        self.settings_forms.push(form);
        Ok(())
    }

    /// The settings pages extensions declared.
    pub fn settings_forms(&self) -> &[SettingsForm] {
        &self.settings_forms
    }

    /// The names of the functions automations can run as a step.
    pub fn steps(&self) -> Vec<&str> {
        self.steps.keys().map(String::as_str).collect()
    }

    /// Removes a cron job.
    pub fn remove_cron(&mut self, id: &str) {
        self.crons.retain(|job| job.id != id);
    }

    pub fn crons(&self) -> &[CronJob] {
        &self.crons
    }

    /// Runs `f` once the app is ready (database prepared and set up, migrations applied), on
    /// every start.
    pub fn on_ready<F, Fut>(&mut self, f: F)
    where
        F: Fn(Arc<Core>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.on_ready.push(Arc::new(move |core| Box::pin(f(core))));
    }

    /// Runs `f` as soon as there is a core, before anything of it has run (tests).
    #[doc(hidden)]
    pub fn on_core_loaded(&mut self, f: impl Fn(&Arc<Core>) + Send + Sync + 'static) {
        self.on_load.push(Arc::new(f));
    }

    pub(crate) fn loaded_core(&self, core: &Arc<Core>) {
        for f in &self.on_load {
            f(core);
        }
    }

    pub(crate) async fn ready(&self, core: &Arc<Core>) {
        for f in &self.on_ready {
            f(core.clone()).await;
        }
    }

    /// Fires the after-success hooks of committed changes, in the background. `spools` hold
    /// changes a delete kept in a file rather than in memory, each as it was made after the
    /// first `at` of `changes` (see [`crate::ledger::Ledger::changed_spooled`]): all are
    /// delivered one by one, in the order they were made. (The collections the spools' changes
    /// were made in are reported with the rest of the write.)
    pub(crate) fn committed(
        core: &Arc<Core>,
        changes: Vec<Change>,
        spools: Vec<(usize, crate::records::spool::ChangeSpool)>,
    ) {
        if !changes.is_empty() {
            // here at once (the poller delivers the events); the other instances hear of it
            // through the announcer
            // (a deleted account's OAuth2 links go with it, with no change of their own)
            let links = changes
                .iter()
                .any(|c| c.action == crate::realtime::Action::Delete && c.collection.is_auth());
            crate::realtime::written_to(
                core,
                changes.iter().map(|c| c.collection.id.as_str()).chain(
                    links.then_some(crate::collections::system::EXTERNAL_AUTHS_COLLECTION_ID),
                ),
            );
        }
        let hooks = core.hooks.clone();
        let read = |change: &Change| {
            hooks
                .after_hook(change.action)
                .has_handlers(Some(&change.collection))
        };
        // only the changes some hook reads are kept for the delivery, and the spools' places
        // among them move with them
        let spools: Vec<_> = spools
            .into_iter()
            .map(|(at, spool)| {
                (
                    changes[..at.min(changes.len())]
                        .iter()
                        .filter(|c| read(c))
                        .count(),
                    spool,
                )
            })
            .collect();
        let changes: Vec<Change> = changes.into_iter().filter(|c| read(c)).collect();
        if spools.is_empty() && changes.is_empty() {
            return;
        }
        let core = core.clone();
        // (a stop waits for the hooks of changes already answered)
        let running = core.detached.enter();
        tokio::spawn(async move {
            let _running = running;
            let hooks = core.hooks.clone();
            let mut changes = changes.into_iter();
            let mut taken = 0;
            for (at, spool) in spools {
                for change in changes.by_ref().take(at.saturating_sub(taken)) {
                    Self::deliver(&core, &hooks, change).await;
                }
                taken = taken.max(at);
                Self::deliver_spooled(&core, &hooks, spool).await;
            }
            for change in changes {
                Self::deliver(&core, &hooks, change).await;
            }
        });
    }

    async fn deliver_if_read(core: &Arc<Core>, hooks: &Hooks, change: Change) {
        if hooks
            .after_hook(change.action)
            .has_handlers(Some(&change.collection))
        {
            Self::deliver(core, hooks, change).await;
        }
    }

    /// Gives the committed changes a delete kept in `spool` to the after-success hooks, one by
    /// one in the order they were made. A spool that can't be read is logged, and what is left
    /// of it isn't delivered.
    async fn deliver_spooled(
        core: &Arc<Core>,
        hooks: &Hooks,
        spool: crate::records::spool::ChangeSpool,
    ) {
        let mut reader = match spool.into_reader().await {
            Ok(reader) => reader,
            Err(err) => {
                tracing::error!(error = %err, "the deleted records kept for the after-success hooks can't be read");
                return;
            }
        };
        let mut delivered = 0usize;
        loop {
            match reader.next().await {
                Ok(Some(change)) => {
                    Self::deliver_if_read(core, hooks, change).await;
                    delivered += 1;
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::error!(error = %err, delivered, "the deleted records kept for the after-success hooks can't be read; the rest is not delivered");
                    break;
                }
            }
        }
    }

    /// Gives one committed change to its after-success hooks: hidden fields are included,
    /// secrets aren't. A hook that fails is logged.
    async fn deliver(core: &Arc<Core>, hooks: &Hooks, mut change: Change) {
        for field in change.collection.fields.iter().filter(|f| f.is_secret()) {
            change.values.remove(&field.name);
            if let Some(original) = &mut change.original {
                original.remove(&field.name);
            }
        }
        let original = match change.action {
            crate::realtime::Action::Delete => Some(change.values.clone()),
            _ => change.original.take(),
        };
        let e = RecordEvent {
            core: core.clone(),
            collection: change.collection.clone(),
            record: change.values,
        };
        let hook = hooks.after_hook(change.action);
        let run = hook.trigger(Some(&change.collection), e, |e| async { Ok(e) });
        let run =
            crate::records::hook_state::after(&change.collection, change.action, original, run);
        if let Err(err) = run.await {
            tracing::error!(
                collection = %change.collection.name,
                error = %err.details.as_deref().unwrap_or(&err.message),
                "an after-success record hook failed"
            );
        }
    }

    /// Fires the after-error hooks of failed changes, in the background. Updates and deletes
    /// report the record as it was before the change (as stored now where that isn't known),
    /// with an update's data applied.
    pub(crate) fn failed(core: &Arc<Core>, failures: Vec<(Change, ApiError)>) {
        let hooks = core.hooks.clone();
        let failures: Vec<_> = failures
            .into_iter()
            .filter(|(change, _)| {
                hooks
                    .error_hook(change.action)
                    .has_handlers(Some(&change.collection))
            })
            .collect();
        if failures.is_empty() {
            return;
        }
        let core = core.clone();
        let running = core.detached.enter();
        tokio::spawn(async move {
            let _running = running;
            for (mut change, error) in failures {
                let c = change.collection.clone();
                let mut original = change.original.take().or_else(|| {
                    // a delete that was undone carries the whole record, a refused one its id
                    (change.action == crate::realtime::Action::Delete && change.values.len() > 1)
                        .then(|| change.values.clone())
                });
                if original.is_none() && change.action != crate::realtime::Action::Create {
                    if let Some(id) = change.values.get("id").and_then(Value::as_str) {
                        original = core.find_record_by_id(&c.name, id).await.ok().flatten();
                    }
                }
                let mut record = original.clone().unwrap_or_default();
                record.extend(change.values);
                for field in c.fields.iter().filter(|f| f.is_secret()) {
                    record.remove(&field.name);
                    if let Some(original) = &mut original {
                        original.remove(&field.name);
                    }
                }
                let e = RecordErrorEvent {
                    core: core.clone(),
                    collection: c.clone(),
                    record,
                    error,
                };
                let hook = hooks.error_hook(change.action);
                let run = hook.trigger(Some(&c), e, |e| async { Ok(e) });
                let run = crate::records::hook_state::after(&c, change.action, original, run);
                if let Err(err) = run.await {
                    tracing::error!(
                        collection = %c.name,
                        error = %err.details.as_deref().unwrap_or(&err.message),
                        "an after-error record hook failed"
                    );
                }
            }
        });
    }

    /// Whether a hook sees the deletes of `c`'s records (before, while or after they run, or
    /// when they fail).
    pub(crate) fn see_deletes(&self, c: &Collection) -> bool {
        use crate::realtime::Action;
        self.on_record_delete.has_handlers(Some(c))
            || self.on_record_delete_execute.has_handlers(Some(c))
            || self.after_hook(Action::Delete).has_handlers(Some(c))
            || self.error_hook(Action::Delete).has_handlers(Some(c))
    }

    pub(crate) fn error_hook(&self, action: crate::realtime::Action) -> &Hook<RecordErrorEvent> {
        use crate::realtime::Action;
        match action {
            Action::Create => &self.on_record_after_create_error,
            Action::Update => &self.on_record_after_update_error,
            Action::Delete => &self.on_record_after_delete_error,
        }
    }

    pub(crate) fn after_hook(&self, action: crate::realtime::Action) -> &Hook<RecordEvent> {
        use crate::realtime::Action;
        match action {
            Action::Create => &self.on_record_after_create_success,
            Action::Update => &self.on_record_after_update_success,
            Action::Delete => &self.on_record_after_delete_success,
        }
    }
}

/// A record change of a transaction, reported to the after-success hooks once it commits.
pub(crate) struct Change {
    pub collection: Arc<Collection>,
    pub action: crate::realtime::Action,
    pub values: Map<String, Value>,
    /// The record as stored before an update (a cascade's too) or a failed delete, where an
    /// after-success or after-error hook will see it.
    pub(crate) original: Option<Map<String, Value>>,
}

/// Queues the custom cron jobs whose schedule fires this minute. Each is queued once for the
/// minute, whichever instance notices first, and run by a queue worker.
#[doc(hidden)]
pub async fn run_scheduled_crons(core: &Arc<Core>) {
    let now = chrono::Utc::now();
    let minute = now.format("%Y-%m-%dT%H:%M").to_string();
    let tz = core.settings().timezone();
    for job in core
        .hooks
        .crons
        .iter()
        .filter(|j| j.schedule.matches(&now, tz))
    {
        let dedupe = format!("cron:{}:{minute}", job.id);
        if let Err(err) = enqueue_cron(core, &job.id, "schedule", &minute, Some(&dedupe)).await {
            tracing::warn!(job = %job.id, error = %format!("{err:#}"), "failed to schedule a cron job");
        }
    }
    crate::cron_jobs::run_scheduled(core, now, &minute, tz).await;
}

/// How long a run of a cron job registered by code is waited for. A job that hangs would
/// otherwise hold its queue worker for good, and with it the other background work of the
/// installation; after this the run is recorded as failed and the worker goes on.
pub(crate) const CRON_RUN_LIMIT: std::time::Duration = std::time::Duration::from_secs(3600);

/// The queue's kind for a run of a cron job registered by code.
pub const CRON_QUEUE_KIND: &str = "cron.hook";

/// Queues a run of the cron job `id` (`trigger`: `schedule` or `manual`).
pub(crate) async fn enqueue_cron(
    core: &Core,
    id: &str,
    trigger: &str,
    minute: &str,
    dedupe: Option<&str>,
) -> anyhow::Result<bool> {
    crate::queue::enqueue(
        core,
        crate::queue::NewJob {
            kind: CRON_QUEUE_KIND,
            reference: id,
            payload: serde_json::json!({ "trigger": trigger, "minute": minute }),
            dedupe,
            max_attempts: CRON_MAX_ATTEMPTS,
        },
    )
    .await
}

/// How long a run waits before it is offered again when this instance has no function for its
/// job: another instance, one that is already on the newer version, may have it.
const CRON_MISSING_RETRY: std::time::Duration = std::time::Duration::from_secs(15);

/// How many times a run may be tried. A run is tried again while no instance has its function
/// (during a rolling deploy), until it goes stale and is dropped: 60 tries, 15 seconds apart,
/// more than cover the ten minutes a scheduled run is waited for (see `cron_jobs::stale`). A
/// manual run is never stale, so one of a job nobody has ends failed after the last try. A run that
/// does fail is not tried again, whatever this says.
const CRON_MAX_ATTEMPTS: i32 = 60;

/// Tells the queue what runs a cron job registered by code: the function registered under the
/// job's id on the instance whose worker picks it up.
pub(crate) fn register_jobs(handlers: &mut crate::queue::Handlers) {
    handlers.register(CRON_QUEUE_KIND, |core, job| async move {
        let trigger = match job.payload["trigger"] == "manual" {
            true => "manual",
            false => "schedule",
        };
        let scheduled_for = job.payload["minute"].as_str().unwrap_or_default();
        if trigger == "schedule" && crate::cron_jobs::stale(scheduled_for, chrono::Utc::now()) {
            tracing::warn!(job = %job.reference, scheduled_for, "a cron job's run waited too long: dropped");
            crate::jobs::skipped(
                &core,
                crate::jobs::CRON,
                &job.reference,
                trigger,
                job.id,
                crate::cron_jobs::STALE,
            )
            .await;
            return Ok(());
        }
        let Some(run) = core
            .hooks
            .crons
            .iter()
            .find(|j| j.id == job.reference)
            .map(|j| j.run.clone())
        else {
            // not marked done: an instance that has the job (a newer version, during a rolling
            // deploy) may take the run. If none does, it goes stale and is dropped above.
            if job.attempt >= job.max_attempts {
                tracing::warn!(job = %job.reference, tries = job.attempt, "no instance had this cron job's function: the run is given up");
            } else {
                tracing::info!(job = %job.reference, "this instance has no cron job of this id: left for another");
            }
            return Err(crate::services::Failure::transient(format!(
                "This instance has no cron job {}.",
                job.reference
            ))
            .after(CRON_MISSING_RETRY));
        };
        run_cron_recorded(core, job.reference, job.id, run, trigger).await
    });
}

/// Runs a cron job for the queued job `queue_job`, recorded in the jobs' history. Returns why
/// it failed, if it did: a history that can't be read is tried again, a function that ran and
/// failed isn't.
async fn run_cron_recorded(
    core: Arc<Core>,
    id: String,
    queue_job: i64,
    run: Arc<CronFn>,
    trigger: &'static str,
) -> Result<(), crate::services::Failure> {
    use crate::services::Failure;
    let later = |e: anyhow::Error| Failure::transient(format!("{e:#}")).after(CRON_MISSING_RETRY);
    // one run of a job at a time; a run an instance left unfinished goes on as the same run
    let resumed = crate::jobs::resume(&core, queue_job).await.map_err(later)?;
    let record = match resumed {
        Some(record) => record,
        None => {
            let _ = crate::jobs::close_orphans(&core, crate::jobs::CRON, Some(&id)).await;
            let started =
                crate::jobs::start_exclusive(&core, crate::jobs::CRON, &id, trigger, queue_job)
                    .await
                    .map_err(later)?;
            let Some(record) = started else {
                tracing::warn!(job = %id, "a cron job is still running: not started");
                let why = crate::cron_jobs::STILL_RUNNING;
                crate::jobs::skipped(&core, crate::jobs::CRON, &id, trigger, queue_job, why).await;
                return Ok(());
            };
            record
        }
    };
    let outcome = match tokio::time::timeout(CRON_RUN_LIMIT, run(core)).await {
        Ok(outcome) => outcome,
        Err(_) => Err(ApiError::internal(anyhow::anyhow!(
            "Not finished after {} minutes: no longer waited for.",
            CRON_RUN_LIMIT.as_secs() / 60
        ))),
    };
    match outcome {
        Ok(()) => {
            record.finish(Ok(serde_json::json!({}))).await;
            Ok(())
        }
        Err(err) => {
            let detail = err.details.as_deref().unwrap_or(&err.message).to_string();
            tracing::error!(job = %id, error = %detail, "a cron job failed");
            record.finish(Err(detail.clone())).await;
            Err(Failure::permanent(detail))
        }
    }
}

/// Runs the [`Hooks::on_terminate`] handlers, for at most 5 seconds so a stuck one can't
/// hold up the stop.
pub(crate) async fn terminate(core: &Arc<Core>, is_restart: bool) {
    let hook = &core.hooks.on_terminate;
    if !hook.has_handlers(None) {
        return;
    }
    let e = DataEvent::new(core, data([("isRestart", is_restart.into())]));
    let run = hook.trigger(None, e, |e| async { Ok(e) });
    match tokio::time::timeout(std::time::Duration::from_secs(5), run).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => tracing::error!(
            error = %err.details.as_deref().unwrap_or(&err.message),
            "an onTerminate handler failed"
        ),
        Err(_) => tracing::warn!("the onTerminate handlers didn't finish within 5 seconds"),
    }
}

/// Runs the [`Hooks::on_request`] handlers around the router.
pub(crate) async fn request_middleware(
    axum::extract::State(app): axum::extract::State<Arc<crate::app::App>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::extract::FromRequestParts;
    use axum::response::IntoResponse;

    let Ok(core) = app.core() else {
        return next.run(req).await;
    };
    let hook = &core.hooks.on_request;
    if !hook.has_handlers(None) {
        return next.run(req).await;
    }
    let (mut parts, body) = req.into_parts();
    let auth = RequestAuth::from_request_parts(&mut parts, &app)
        .await
        .unwrap_or_default();
    let e = RequestEvent {
        core: core.clone(),
        auth,
        request: Some(axum::extract::Request::from_parts(parts, body)),
        response: None,
    };
    let result = hook
        .trigger(None, e, move |mut e| async move {
            if let Some(req) = e.request.take() {
                e.response = Some(next.run(req).await);
            }
            Ok(e)
        })
        .await;
    match result {
        Ok(e) => e
            .response
            .unwrap_or_else(|| axum::http::StatusCode::OK.into_response()),
        Err(err) => err.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chain_order_and_short_circuit() {
        let mut hook: Hook<Vec<&'static str>> = Hook::default();
        hook.add(&[], |mut e, next| async move {
            e.push("a");
            let mut e = next.run(e).await?;
            e.push("a after");
            Ok(e)
        });
        hook.add(&["posts"], |mut e, next| async move {
            e.push("b");
            next.run(e).await
        });
        let e = hook
            .trigger(None, vec![], |mut e| async move {
                e.push("action");
                Ok(e)
            })
            .await
            .unwrap();
        // "b" is limited to a collection
        assert_eq!(e, vec!["a", "action", "a after"]);

        let mut stop: Hook<Vec<&'static str>> = Hook::default();
        stop.add(&[], |_, _| async { Err(ApiError::bad_request("no")) });
        let err = stop
            .trigger(None, vec![], |_| async {
                panic!("the action must not run")
            })
            .await
            .unwrap_err();
        assert_eq!(err.message, "no");
    }
}
