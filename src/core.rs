//! State shared by request handlers once the app is ready.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use deadpool_postgres::Pool;

use crate::collections::store::{self, Registry};
use crate::config::Config;
use crate::db::describe_pool_error;
use crate::ids;
use crate::mail::{self, Mailer, SmtpMailer};
use crate::realtime::{self, Hub};
use crate::settings::Settings;
use crate::storage::Storage;

pub struct Core {
    /// The API's pool (`max_connections` less the connections reserved for background jobs).
    /// Take a connection with [`Core::db`], which also uses the reserve while no job runs,
    /// and the reserve itself on a worker.
    pub pool: Pool,
    /// The API's pool and the job queue's reserve (see [`crate::connections`]).
    connections: crate::connections::Connections,
    /// The job queue: what runs each kind of job, and what wakes the workers.
    pub(crate) queue: crate::queue::Queue,
    /// Maintenance ticks of this installation (one a minute), counted for the hourly pruning
    /// of its job history and queue: each installation counts its own, so none is skipped
    /// because another one's ticks fall on the hour.
    pub(crate) maintenance_ticks: std::sync::atomic::AtomicU32,
    /// How many heavy writes (`/api/batch`, uploads, upserts) may run at once: the pool's size
    /// less one.
    /// The others wait here rather than for a connection (see `http_policy`).
    pub(crate) heavy_writes: Arc<tokio::sync::Semaphore>,
    /// The requests whose work runs on even when their client leaves (see [`crate::detach`]).
    pub(crate) detached: crate::detach::Running,
    /// How many writes that set a password may hold a connection at once: half of the API pool.
    /// Hashing is slow on purpose and waits for a free CPU, so a burst of sign-ups would
    /// otherwise take every connection; the others wait here (see
    /// `records::api::password_turn`).
    pub(crate) password_writes: tokio::sync::Semaphore,
    /// How many `$app.runInTransaction` calls of hooks may run at once: half of the API pool
    /// (`database.max_connections` less the job reserve), none when it has one connection only,
    /// so that they never take all of it (and how many that is). Other requests, and the job
    /// reserve, still share what is left.
    pub(crate) hook_transactions: Arc<tokio::sync::Semaphore>,
    pub(crate) hook_transaction_slots: usize,
    /// The collections, with a generation that every replacement bumps.
    registry: RwLock<(u64, Arc<Registry>)>,
    auth_secret: RwLock<Arc<Vec<u8>>>,
    settings: RwLock<Arc<Settings>>,
    /// Held by a settings change from its transaction until the new settings are published, so
    /// that two changes on this instance publish in the order they committed (a role change
    /// published late would give a demoted owner their access back until the next change).
    pub(crate) settings_changes: tokio::sync::Mutex<()>,
    /// Bumped by every settings replacement (held while replacing them).
    settings_generation: std::sync::Mutex<u64>,
    /// What the last check of the stored templates and automations found (see
    /// [`crate::warnings::stored`]).
    pub(crate) stored_check: std::sync::Mutex<crate::warnings::StoredCheck>,
    mailer: RwLock<Arc<dyn Mailer>>,
    /// Realtime subscribers connected to this instance.
    pub realtime: Hub,
    /// The directory for backups (unless they're stored in S3).
    pub backups_dir: PathBuf,
    /// List totals kept between requests (see [`crate::count_cache`]).
    pub(crate) counts: crate::count_cache::CountCache,
    /// The log's figures of the status answer (see `status::LogFigures`).
    pub(crate) log_figures: crate::status::LogFigures,
    /// The last database probe of the health check (see `server::health`).
    pub(crate) health: crate::server::HealthProbe,
    /// Where view collections' file fields come from: (view id, field) to the collection and
    /// column, at a registry generation (see `files::view_file_owner`).
    #[allow(clippy::type_complexity)]
    pub(crate) view_file_sources: std::sync::Mutex<
        std::collections::HashMap<(String, String), (u64, Option<(String, String)>)>,
    >,
    /// Encrypts the settings and the signing secret in the database (`server.encryption_key`).
    secrets_key: Option<Arc<crate::secrets::SecretsKey>>,
    /// Opens backups encrypted with a passphrase (`backups.encryption_key`).
    pub(crate) backup_key: Option<String>,
    /// Encrypts new backups: for `backups.recipient`, else with `backups.encryption_key`.
    pub(crate) backup_sealer: Option<crate::backup_crypt::Sealer>,
    /// Refuses to write unencrypted backups (`security.require_backup_encryption`).
    pub(crate) backup_encryption_required: bool,
    /// Held while a backup is created or restored on this instance.
    pub backup_lock: tokio::sync::Mutex<()>,
    /// Tests: a restore ends right after its database part commits, as if the process had
    /// stopped there.
    pub(crate) restore_stops_before_swap: std::sync::atomic::AtomicBool,
    /// Rate limit counters of this instance.
    pub rate_limiter: crate::guard::RateLimiter,
    pub mail_throttle: crate::guard::MailThrottle,
    /// The request and app logs queue.
    pub logs: crate::logs::Logger,
    /// Whether the dashboard's SQL console may run queries.
    pub sql_console: bool,
    /// The SQL console may change data (`--sql-console-writes`); otherwise it only reads.
    pub sql_console_writes: bool,
    /// The role the SQL console runs as (`SET LOCAL ROLE`), if not slonbase's own.
    pub sql_console_role: Option<String>,
    /// Connections of the login the SQL console runs as (`server.sql_console_url`), if set.
    pub(crate) sql_console_pool: Option<Pool>,
    /// Development mode (see [`crate::config::ServerConfig::dev`]).
    pub dev: bool,
    /// The storage directory used unless S3 is enabled in the settings.
    local_storage: PathBuf,
    storage: RwLock<Arc<Storage>>,
    /// Serializes collection changes within this instance (the database
    /// advisory lock serializes them across instances); see [`crate::collections::lock`].
    pub(crate) schema_lock: crate::collections::lock::SchemaLock,
    /// Where automigrate writes migration files (when it's on).
    automigrate_dir: Option<std::path::PathBuf>,
    /// The registered hooks and cron jobs.
    pub hooks: Arc<crate::hooks::Hooks>,
    /// Whether hook files exist and no time or memory limit applies to them (see
    /// [`crate::warnings`]).
    hooks_unlimited: bool,
}

fn hooks_unlimited(config: &crate::config::HooksConfig) -> bool {
    #[cfg(feature = "js")]
    {
        config.timeout_seconds == 0
            && config.memory_limit_mb == 0
            && crate::js::has_hook_files(&config.dir)
    }
    #[cfg(not(feature = "js"))]
    {
        let _ = config;
        false
    }
}

/// The installation's signing secret, created once and shared by all instances (encrypted
/// with `key` if there's one).
async fn load_auth_secret(
    client: &deadpool_postgres::Client,
    key: Option<&crate::secrets::SecretsKey>,
) -> Result<String> {
    let new = serde_json::Value::String(ids::random_secret(32));
    client
        .execute(
            "INSERT INTO _slonbase.params (key, value) VALUES ('auth_secret', $1)
             ON CONFLICT (key) DO NOTHING",
            &[&crate::secrets::to_stored(&new, key, "auth_secret")],
        )
        .await?;
    let stored = client
        .query_one(
            "SELECT value FROM _slonbase.params WHERE key = 'auth_secret'",
            &[],
        )
        .await?
        .get(0);
    match crate::secrets::from_stored(stored, key, "auth_secret", "token signing secret")? {
        serde_json::Value::String(secret) => Ok(secret),
        _ => anyhow::bail!("the token signing secret isn't text"),
    }
}

/// The encryption key of the configuration, if there's one.
fn secrets_key(config: &Config) -> Result<Option<Arc<crate::secrets::SecretsKey>>> {
    config
        .server
        .encryption_key
        .as_deref()
        .map(|key| crate::secrets::SecretsKey::new(key).map(Arc::new))
        .transpose()
}

fn storage_for(settings: &Settings, local: &std::path::Path) -> Storage {
    if settings.s3.enabled {
        Storage::s3(settings.s3.config())
    } else {
        Storage::local(local)
    }
}

/// Job workers, and their connections, for the main installation and for each project.
pub(crate) const MAIN_JOB_WORKERS: usize = 2;
pub(crate) const PROJECT_JOB_WORKERS: usize = 2;

/// Which settings [`Core::publish`] takes.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Accept {
    /// Unless the ones held have a newer revision: settings just committed, or read from the
    /// database. (A snapshot read before a change committed can arrive after it, and must not
    /// undo it. A snapshot read before the database was restored can pass this check; the
    /// periodic read corrects that.)
    NotOlder,
    /// Whatever their revision, unless settings were published since this generation (see
    /// [`Core::settings_generation`]): read from a database that went back to an earlier state.
    Unreplaced(u64),
    /// Whatever their revision: a restored database's.
    Any,
}

/// What [`Core::publish`] did with settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Published {
    /// Not taken (see [`Accept`]).
    Refused,
    /// Taken, and the same as the ones held.
    Unchanged,
    /// Taken, and different from the ones held: what follows a change ran.
    Changed,
}

impl Published {
    /// Whether the settings were taken (the cache holds them now).
    pub(crate) fn taken(self) -> bool {
        self != Published::Refused
    }
}

impl Core {
    /// Takes a turn of the heavy writes until the guard is dropped, so a test can make one wait.
    #[doc(hidden)]
    pub async fn hold_heavy_turn(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.heavy_writes.clone().acquire_owned().await.ok()
    }

    /// Loads the core and starts the listener that delivers realtime events and keeps
    /// collections and settings in sync with other instances.
    pub async fn start(
        pool: Pool,
        url: &str,
        config: &Config,
        hooks: Arc<crate::hooks::Hooks>,
    ) -> Result<Arc<Self>> {
        let core = Self::start_with(pool, url, config, hooks, true).await?;
        core.hooks.ready(&core).await;
        crate::queue::spawn_workers(&core, MAIN_JOB_WORKERS);
        Ok(core)
    }

    /// [`Core::start`] without the `on_ready` handlers and the job workers, which the
    /// application runs once the migrations are applied; `app_logs` makes this core's logs
    /// receive the process's warnings and errors (the main installation's, not a project's).
    pub(crate) async fn start_with(
        pool: Pool,
        url: &str,
        config: &Config,
        hooks: Arc<crate::hooks::Hooks>,
        app_logs: bool,
    ) -> Result<Arc<Self>> {
        let core = Self::load(pool, config, hooks).await?;
        // the connections reserved for background jobs: what `max_connections` leaves beside
        // the API's pool (none when the pool was made with all of them, as by an embedder's
        // own `db::connect`)
        let reserve = config
            .database
            .max_connections
            .saturating_sub(core.pool.status().max_size)
            .min(config.database.job_reserve());
        if let Some(direct) = &config.database.listen_url {
            core.connections
                .set_direct(crate::db::manager(direct, &config.database)?);
        }
        if reserve > 0 {
            let mut jobs_db = config.database.clone();
            jobs_db.max_connections = reserve;
            core.connections
                .set_reserve(crate::db::connect(url, &jobs_db)?);
        }
        // an interrupted restore is finished before anything serves or runs
        crate::backups::recover_at_start(&core).await;
        if app_logs {
            crate::logs::capture_app_logs(&core.logs);
        }
        realtime::spawn_listener(&core, url.to_string(), config.database.clone());
        let swept = core.clone();
        tokio::spawn(async move { crate::backups::remove_leftovers_at_start(&swept).await });
        core.hooks.loaded_core(&core);
        crate::settings::reloaded(&core);
        // the stored templates and automations are checked against today's rules, and what is
        // found is logged (and shown with the other warnings)
        crate::warnings::check_stored_in_background(&core, true);
        Ok(core)
    }

    pub async fn load(
        pool: Pool,
        config: &Config,
        hooks: Arc<crate::hooks::Hooks>,
    ) -> Result<Arc<Self>> {
        let backup_sealer = backup_sealer(config)?;
        crate::s3::allow_private_hosts(&config.storage.s3_allow_hosts);
        crate::http::allow_provider_hosts(&config.server.oauth2_allow_hosts);
        let local_storage = config.storage.path.clone();
        let client = pool.get().await.map_err(describe_pool_error)?;
        let secrets_key = secrets_key(config)?;
        if let Some(key) = &secrets_key {
            let sealed = crate::secrets::seal_plain(&client, key).await?
                + crate::secrets::seal_plain_rows(&client, key).await?;
            if sealed > 0 {
                tracing::info!(count = sealed, "encrypted stored secrets");
            }
        }

        let secret = load_auth_secret(&client, secrets_key.as_deref()).await?;

        let registry = store::load_with(&client, secrets_key.as_deref()).await?;
        let settings = Settings::load(&client, secrets_key.as_deref()).await?;
        drop(client);

        let logs = crate::logs::Logger::start(pool.clone(), settings.logs.max_data_size);
        logs.set_max_days(settings.logs.max_days);
        let storage = storage_for(&settings, &local_storage);
        tracing::info!(storage = %storage.describe(), "file storage");
        // heavy writes (batches, uploads, upserts) hold a connection for a long time: they may use
        // all but one, so everything else (the dashboard, health checks) always finds one free
        let heavy_writes = Arc::new(tokio::sync::Semaphore::new(
            pool.status().max_size.saturating_sub(1).max(1),
        ));
        let password_writes = tokio::sync::Semaphore::new((pool.status().max_size / 2).max(1));
        let hook_transaction_slots = pool.status().max_size / 2;
        let mut handlers = crate::queue::Handlers::default();
        crate::cron_jobs::register(&mut handlers);
        crate::hooks::register_jobs(&mut handlers);
        crate::backups::register_jobs(&mut handlers);
        crate::templates::register_jobs(&mut handlers);
        crate::matviews::register_jobs(&mut handlers);
        crate::collections::time_series::register_jobs(&mut handlers);
        let core = Arc::new(Self {
            connections: crate::connections::Connections::new(pool.clone()),
            pool,
            queue: crate::queue::Queue::new(handlers),
            maintenance_ticks: Default::default(),
            heavy_writes,
            detached: Default::default(),
            password_writes,
            hook_transactions: Arc::new(tokio::sync::Semaphore::new(hook_transaction_slots)),
            hook_transaction_slots,
            registry: RwLock::new((0, Arc::new(registry))),
            auth_secret: RwLock::new(Arc::new(secret.into_bytes())),
            settings: RwLock::new(Arc::new(settings)),
            settings_changes: Default::default(),
            settings_generation: std::sync::Mutex::new(0),
            stored_check: Default::default(),
            mailer: RwLock::new(Arc::new(SmtpMailer)),
            realtime: Hub::with_limits((&config.server).into()),
            logs,
            rate_limiter: Default::default(),
            mail_throttle: Default::default(),
            backups_dir: config.backups.path.clone(),
            backup_key: config.backups.encryption_key.clone(),
            backup_sealer,
            backup_encryption_required: config.security.backup_encryption_required(),
            secrets_key,
            counts: Default::default(),
            log_figures: Default::default(),
            health: Default::default(),
            view_file_sources: Default::default(),
            backup_lock: tokio::sync::Mutex::new(()),
            restore_stops_before_swap: Default::default(),
            sql_console: config.server.sql_console,
            sql_console_writes: config.server.sql_console_writes,
            sql_console_role: config.server.sql_console_role.clone(),
            sql_console_pool: match config.server.sql_console_url.as_deref() {
                Some(url) => {
                    // (two at a time at most: the console allows no more)
                    let mut database = config.database.clone();
                    database.max_connections = 2;
                    Some(
                        crate::db::connect(url, &database)
                            .context("server.sql_console_url is not a usable PostgreSQL URL")?,
                    )
                }
                None => None,
            },
            dev: config.server.dev,
            local_storage,
            storage: RwLock::new(Arc::new(storage)),
            schema_lock: Default::default(),
            automigrate_dir: config
                .migrations
                .automigrate
                .then(|| config.migrations.dir.clone()),
            hooks,
            hooks_unlimited: hooks_unlimited(&config.hooks),
        });
        crate::warnings::log(&core);
        // a query that waits for a lock has no end of its own, and a hook that makes one holds
        // its runtime until it is released
        #[cfg(feature = "js")]
        if config.database.statement_timeout == 0 && crate::js::has_hook_files(&config.hooks.dir) {
            tracing::warn!(
                "database.statement_timeout is 0, so a query made by a hook that waits for a \
                 lock is not stopped; set it in seconds (30, the default, is a sensible value) \
                 or set hooks.db_wait_seconds."
            );
        }
        // the API's pool stands for the others: the jobs' and the direct one are made alike
        match crate::db::notify_option_dropped(&core.pool).await {
            Ok(true) => tracing::warn!(
                "the database connections lack slonbase.notify = off: a pooler in between drops \
                 it (PgBouncer with ignore_startup_parameters = options). Every write then \
                 sends a notification of its own, and writes queue on PostgreSQL's notify lock. Set it for \
                 slonbase's role instead: ALTER ROLE <role> SET slonbase.notify = 'off'."
            ),
            Ok(false) => {}
            Err(err) => {
                tracing::debug!(error = %format!("{err:#}"), "could not read slonbase.notify")
            }
        }
        if config.database.statement_timeout > 0 {
            match crate::db::statement_timeout_dropped(
                &core.pool,
                config.database.statement_timeout,
            )
            .await
            {
                Ok(Some(applied)) => tracing::warn!(
                    "database.statement_timeout is {} s, but the database applies {applied} ms: \
                     a pooler in between drops it (PgBouncer with \
                     ignore_startup_parameters = options). Set it for slonbase's role instead: \
                     ALTER ROLE <role> SET statement_timeout = '{}s'.",
                    config.database.statement_timeout,
                    config.database.statement_timeout
                ),
                Ok(None) => {}
                Err(err) => {
                    tracing::debug!(error = %format!("{err:#}"), "could not read statement_timeout")
                }
            }
        }
        Ok(core)
    }

    /// Where to take a connection from (`core.db().get()`): on a worker running a job, the
    /// connections reserved for jobs; anywhere else, the API's, and the reserve too while no
    /// job runs. Work a job hands to another task, such as a hook handler, is the API's.
    pub fn db(&self) -> &crate::connections::Connections {
        &self.connections
    }

    /// True when hook files exist and neither `hooks.timeout_seconds` nor
    /// `hooks.memory_limit_mb` is set, so a hook that loops or allocates without end is not
    /// stopped.
    pub fn hooks_unlimited(&self) -> bool {
        self.hooks_unlimited
    }

    /// Where automigrate writes migration files, or `None` when it's off.
    pub fn automigrate_dir(&self) -> Option<&std::path::Path> {
        self.automigrate_dir.as_deref()
    }

    pub fn registry(&self) -> Arc<Registry> {
        self.registry.read().expect("registry lock").1.clone()
    }

    pub(crate) fn set_registry(&self, registry: Registry) {
        // a changed collection (a dropped field, a new rule) can change any count
        self.counts.changed();
        // and the prepared statements' tables may have changed
        self.connections.clear_statements();
        let mut current = self.registry.write().expect("registry lock");
        *current = (current.0 + 1, Arc::new(registry));
    }

    /// The registry's generation, to pass to [`Core::set_registry_if`].
    pub(crate) fn registry_generation(&self) -> u64 {
        self.registry.read().expect("registry lock").0
    }

    /// Replaces the registry unless it was replaced since `generation`: a reload that read
    /// the collections before a newer local change committed must not undo it.
    pub(crate) fn set_registry_if(&self, generation: u64, registry: Registry) -> bool {
        let mut current = self.registry.write().expect("registry lock");
        if current.0 != generation {
            return false;
        }
        // (as in `set_registry`: the prepared statements may name columns and types that changed)
        self.counts.changed();
        self.connections.clear_statements();
        *current = (generation + 1, Arc::new(registry));
        true
    }

    /// The local storage directory (used unless S3 is enabled).
    pub fn local_storage_path(&self) -> &std::path::Path {
        &self.local_storage
    }

    pub(crate) fn auth_secret(&self) -> Arc<Vec<u8>> {
        self.auth_secret.read().expect("secret lock").clone()
    }

    /// Reloads everything a restored backup replaced: the auth secret, collections and
    /// settings. (A token issued before the restore stops working only if the backup has
    /// another secret or token key: a restore is no way to revoke tokens.) Realtime clients are
    /// disconnected, since their auth may no longer exist. (This does not run `onSettingsReload`,
    /// which needs the `Arc` of the core: the restore itself does.)
    pub async fn reload_after_restore(&self) -> Result<()> {
        let settings = self.load_restored().await?;
        self.swap_settings(settings, Accept::Any);
        self.restored();
        Ok(())
    }

    /// [`Core::reload_after_restore`], with what follows a change of the settings when the
    /// restore changed them. (The restoring instance also hears its own notice: what follows
    /// runs once.)
    pub(crate) async fn reload_and_notify_hooks(self: &Arc<Self>) -> Result<()> {
        let settings = self.load_restored().await?;
        self.publish(settings, Accept::Any);
        self.restored();
        Ok(())
    }

    /// Takes the auth secret and the collections from a restored database, and returns its
    /// settings, to publish.
    async fn load_restored(&self) -> Result<Settings> {
        let client = self.db().get().await.map_err(describe_pool_error)?;
        // a backup made without the key comes back unencrypted
        if let Some(key) = self.secrets_key() {
            crate::secrets::seal_plain(&client, key).await?;
            crate::secrets::seal_plain_rows(&client, key).await?;
        }
        let secret = load_auth_secret(&client, self.secrets_key()).await?;
        let registry = store::load_with(&client, self.secrets_key()).await?;
        let settings = Settings::load(&client, self.secrets_key()).await?;
        drop(client);
        *self.auth_secret.write().expect("secret lock") = Arc::new(secret.into_bytes());
        self.set_registry(registry);
        Ok(settings)
    }

    /// Reads again what differs in the database from what is held: the collections with their
    /// rules, and the signing secret. Other instances say when they change these, but a notice
    /// can be missed and the read it asks for can fail.
    pub(crate) async fn follow_database(self: &Arc<Self>) -> Result<()> {
        let client = self.db().get().await.map_err(describe_pool_error)?;
        let row = client
            .query_one(
                &format!(
                    "SELECT (SELECT {} FROM _slonbase.collections),
                            (SELECT value FROM _slonbase.params WHERE key = 'auth_secret')",
                    store::FINGERPRINT
                ),
                &[],
            )
            .await?;
        drop(client);
        // the collections first: whatever is wrong with the secret mustn't keep the rules
        // from being followed
        if !self.registry().matches(row.get(0)) {
            crate::realtime::reload_collections(self).await;
        }
        let Some(stored) = row.get::<_, Option<serde_json::Value>>(1) else {
            return Ok(());
        };
        let stored = crate::secrets::from_stored(
            stored,
            self.secrets_key(),
            "auth_secret",
            "token signing secret",
        )?;
        // another secret: a backup was restored
        if stored
            .as_str()
            .is_some_and(|s| s.as_bytes() != self.auth_secret().as_slice())
        {
            self.reload_and_notify_hooks().await?;
        }
        Ok(())
    }

    /// What follows a restore, once its settings are published.
    fn restored(&self) {
        self.counts.changed();
        self.realtime.disconnect_all();
    }

    /// Records a change of data that the realtime triggers don't report (a `TRUNCATE`, say),
    /// here and on the other instances, so no stale list total is served.
    pub(crate) async fn data_changed_everywhere(
        &self,
        client: &impl deadpool_postgres::GenericClient,
    ) {
        crate::realtime::written(self);
        use crate::cluster::Message;
        for message in [Message::Changed, Message::CountsStale] {
            if let Err(err) = crate::cluster::send(client, &message).await {
                tracing::debug!(error = %err, "failed to tell the other instances about a data change");
                break;
            }
        }
    }

    /// [`Core::data_changed_everywhere`], of one collection's data only (records imported
    /// with their realtime events off): the cached totals of the others stay, here and on the
    /// other instances.
    pub(crate) async fn data_changed_everywhere_in(
        &self,
        client: &impl deadpool_postgres::GenericClient,
        collection: &str,
    ) {
        crate::realtime::written_to(self, [collection]);
        let message = crate::cluster::Message::CountsStaleIn(collection.to_string());
        if let Err(err) = crate::cluster::send(client, &message).await {
            tracing::debug!(error = %err, "failed to tell the other instances about a data change");
        }
    }

    /// [`Core::secrets_key`], to keep (in a task, say).
    pub(crate) fn secrets_key_owned(&self) -> Option<Arc<crate::secrets::SecretsKey>> {
        self.secrets_key.clone()
    }

    /// The key the settings and the signing secret are encrypted with, if any.
    pub(crate) fn secrets_key(&self) -> Option<&crate::secrets::SecretsKey> {
        self.secrets_key.as_deref()
    }

    /// [`Core::secrets_key`], for tests that read the stored settings themselves.
    #[doc(hidden)]
    pub fn secrets_key_for_tests(&self) -> Option<&crate::secrets::SecretsKey> {
        self.secrets_key()
    }

    /// Tests: makes a restore end right after its database part commits, as if the process had
    /// stopped there.
    #[doc(hidden)]
    pub fn stop_restores_before_swap(&self, stop: bool) {
        self.restore_stops_before_swap
            .store(stop, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn settings(&self) -> Arc<Settings> {
        self.settings.read().expect("settings lock").clone()
    }

    /// Keeps list totals for `ttl` (see [`crate::count_cache::TTL`]), for tests that must
    /// tell a total made stale from one that expired.
    #[doc(hidden)]
    pub fn set_count_cache_ttl_for_tests(&self, ttl: std::time::Duration) {
        self.counts.set_ttl(ttl);
    }

    /// Reads the settings again from the database, as the instance does once a minute.
    #[doc(hidden)]
    pub async fn refresh_settings(self: &Arc<Self>) -> bool {
        crate::realtime::reload_settings(self).await
    }

    /// The settings' generation: it goes up with every publication of settings (for
    /// `Accept::Unreplaced`).
    #[doc(hidden)]
    pub fn settings_generation(&self) -> u64 {
        *self
            .settings_generation
            .lock()
            .expect("settings generation")
    }

    /// Publishes settings that were read from the database or just committed to it, unless
    /// the cache already holds a newer revision of them (see `Accept::NotOlder`). Returns
    /// whether they were published. (For tests: this doesn't run `onSettingsReload`.)
    #[doc(hidden)]
    pub fn publish_settings(&self, settings: Settings) -> bool {
        self.swap_settings(settings, Accept::NotOlder).taken()
    }

    /// Publishes settings to this instance, the one way they reach it: from the request or the
    /// transaction that committed them, from a notice of the cluster, from the periodic read, from
    /// a restore. They are compared with the ones held, taken if `accept` says so, and when they
    /// differ, what follows a change of the settings runs: the file storage, the rate limits and
    /// the log size follow them (see `replace_settings`), and `onSettingsReload` runs. A change
    /// reaches an instance more than once (the instance that made it also hears its notice, and
    /// reads it again once a minute): only the first publication of it differs from what is
    /// held, so what follows runs once for each change on every instance.
    pub(crate) fn publish(self: &Arc<Self>, settings: Settings, accept: Accept) -> Published {
        let published = self.swap_settings(settings, accept);
        if published == Published::Changed {
            crate::settings::reloaded(self);
        }
        published
    }

    /// [`Core::publish`] without `onSettingsReload` (which needs the `Arc` of the core).
    fn swap_settings(&self, settings: Settings, accept: Accept) -> Published {
        let mut generation = self
            .settings_generation
            .lock()
            .expect("settings generation");
        let held = self.settings();
        let taken = match accept {
            Accept::NotOlder => settings.revision >= held.revision,
            Accept::Unreplaced(since) => *generation == since,
            Accept::Any => true,
        };
        if !taken {
            return Published::Refused;
        }
        let changed = *held != settings;
        self.replace_settings(settings);
        *generation += 1;
        match changed {
            true => Published::Changed,
            false => Published::Unchanged,
        }
    }

    fn replace_settings(&self, settings: Settings) {
        let previous = self.settings();
        self.logs.set_max_data_size(settings.logs.max_data_size);
        self.logs.set_max_days(settings.logs.max_days);
        let storage_changed = previous.s3 != settings.s3;
        if previous.rate_limits != settings.rate_limits {
            self.rate_limiter.reset();
        }
        if storage_changed {
            let storage = storage_for(&settings, &self.local_storage);
            tracing::info!(storage = %storage.describe(), "file storage changed");
            *self.storage.write().expect("storage lock") = Arc::new(storage);
        }
        *self.settings.write().expect("settings lock") = Arc::new(settings);
    }

    /// The file storage. Hold on to the returned value for one operation only, so a
    /// settings change takes effect for the next one.
    pub fn storage(&self) -> Arc<Storage> {
        self.storage.read().expect("storage lock").clone()
    }

    /// Replaces the mailer (tests use [`mail::MemoryMailer`]).
    pub fn set_mailer(&self, mailer: Arc<dyn Mailer>) {
        *self.mailer.write().expect("mailer lock") = mailer;
    }

    /// Sends an email and waits for the result (the settings' test email).
    pub async fn send_mail_now(&self, message: mail::Message) -> Result<()> {
        let mailer = self.mailer.read().expect("mailer lock").clone();
        let settings = self.settings();
        let event = crate::hooks::MailerEvent {
            message,
            kind: String::new(),
            collection: None,
            record: None,
        };
        let sent = Arc::new(std::sync::Mutex::new(None));
        let result = self
            .hooks
            .on_mailer_send
            .trigger(None, event, {
                let sent = sent.clone();
                move |e| async move {
                    let result = mailer.send(&settings, e.message.clone()).await;
                    *sent.lock().expect("sent lock") = Some(result);
                    Ok(e)
                }
            })
            .await;
        result.map_err(|e| anyhow::anyhow!(e.message))?;
        // a handler that skipped `next` didn't send it
        sent.lock().expect("sent lock").take().unwrap_or(Ok(()))
    }

    /// Sends an email in the background; failures are logged. Sending in the background
    /// also keeps response times the same whether or not an email was sent.
    pub fn send_mail(&self, message: mail::Message) {
        self.send_mail_for(message, "", None);
    }

    /// [`Core::send_mail`] for an auth email: `kind` and the record reach the mail hooks.
    pub(crate) fn send_mail_for(
        &self,
        message: mail::Message,
        kind: &str,
        record: Option<&crate::auth::AuthRecord>,
    ) {
        let mailer = self.mailer.read().expect("mailer lock").clone();
        let settings = self.settings();
        let hooks = self.hooks.clone();
        let collection = record.map(|r| r.collection.clone());
        let event = crate::hooks::MailerEvent {
            message,
            kind: kind.to_string(),
            collection: collection.clone(),
            record: record.map(|r| {
                let mut values = r.values.clone();
                values.remove(crate::collections::model::FIELD_PASSWORD);
                values.remove(crate::collections::model::FIELD_TOKEN_KEY);
                values
            }),
        };
        let running = self.detached.enter();
        tokio::spawn(async move {
            let _running = running;
            let to = event.message.to.clone();
            let result = hooks
                .on_mailer_send
                .trigger(collection.as_deref(), event, move |e| async move {
                    if let Err(err) = mailer.send(&settings, e.message.clone()).await {
                        let to = &e.message.to;
                        tracing::error!(%to, error = %format!("{err:#}"), "failed to send an email");
                    }
                    Ok(e)
                })
                .await;
            if let Err(err) = result {
                tracing::error!(%to, error = %err.message, "a mail hook failed; the email wasn't sent");
            }
        });
    }
}

/// How new backups are encrypted, from the configuration. A recipient that doesn't parse is an
/// error (never a fallback to the passphrase or to none), also for a configuration that wasn't
/// checked when it was loaded.
fn backup_sealer(config: &crate::config::Config) -> Result<Option<crate::backup_crypt::Sealer>> {
    use crate::backup_crypt::{Recipient, Sealer};
    if let Some(recipient) = config.backups.recipient.as_deref() {
        let recipient = Recipient::parse(recipient).context("backups.recipient")?;
        return Ok(Some(Sealer::Recipient(recipient)));
    }
    Ok(config
        .backups
        .encryption_key
        .clone()
        .map(|key| Sealer::Passphrase(zeroize::Zeroizing::new(key))))
}
