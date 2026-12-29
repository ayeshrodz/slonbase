//! Application state and the startup state machine.
//!
//! ```text
//! Starting ──(no database configured, or no superuser yet)──▶ Setup ──(setup completed)──▶ Ready
//!     └──────────────────────(installed)──────────────────────────────────────────────────▲
//! ```
//!
//! Once `Ready`, the app never returns to `Setup`: a database outage only makes
//! requests fail with 503 while the pool keeps reconnecting.

use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use anyhow::{Context, Result};
use deadpool_postgres::Pool;

use crate::config::Loaded;
use crate::core::Core;
use crate::{db, ids, migrations, superusers};

const MIN_SETUP_TOKEN_LENGTH: usize = 32;

#[derive(Clone)]
pub enum Mode {
    Starting { status: String },
    Setup(SetupMode),
    Ready { core: Arc<Core> },
}

#[derive(Clone)]
pub struct SetupMode {
    pub token: Arc<str>,
    /// Set when the database is already configured (config file or env)
    /// and only the first superuser is missing.
    pub pool: Option<Pool>,
}

/// Why the extensions of a project's app couldn't be loaded. Such an app doesn't start: it
/// would be served without its hooks, and the checks they make.
#[derive(Debug, Clone)]
pub(crate) struct LoadError(pub(crate) String);

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the project's hooks failed to load: {}", self.0)
    }
}

impl std::error::Error for LoadError {}

pub struct App {
    mode: RwLock<Mode>,
    config: Mutex<Loaded>,
    setup_token: Arc<str>,
    /// Serializes setup completion requests.
    pub(crate) setup_lock: tokio::sync::Mutex<()>,
    /// The task that looks for a superuser made while this app waits to be set up.
    setup_watch: Mutex<SetupWatch>,
    this: Weak<App>,
    /// Signalled once the first attempt to start has passed what no retry fixes (the encryption
    /// key), so that "listening" isn't logged for a server that exits with that error.
    started_ok: tokio::sync::watch::Sender<bool>,
    pub(crate) hooks: Arc<crate::hooks::Hooks>,
    /// Extra routes, merged into the router.
    routes: axum::Router<Arc<App>>,
    /// The `POST` routes of lists that the extension routes have the place of.
    pub(crate) taken_posted_lists: std::sync::OnceLock<Vec<&'static str>>,
    /// The project's name, for the apps of projects (`None` for the main installation).
    project: Option<String>,
    /// The projects hosted by the main installation (empty for projects).
    pub(crate) projects: crate::projects::Projects,
    /// A project's start running in a task of its own ([`App::spawn_bootstrap`]), to stop it
    /// when the project is stopped or replaced before it is ready.
    bootstrap_task: Mutex<Option<tokio::task::AbortHandle>>,
    /// Set when a project's hooks failed to load: [`App::bootstrap`] then refuses.
    load_error: Option<LoadError>,
}

/// How many failed attempts to reach the database before it is reported as an error.
const UNREACHABLE_AFTER: u32 = 5;
/// After that, how many attempts pass between two error reports.
const REPORT_EVERY: u32 = 20;
/// How often a server that waits to be set up looks for a superuser.
const SUPERUSER_LOOK_EVERY: Duration = Duration::from_secs(3);

/// Clears the service's "database not ready" line once the database answered (it was
/// only set after `UNREACHABLE_AFTER` failures).
fn clear_waiting_status(main_app: bool, failures: u32) {
    if main_app && failures >= UNREACHABLE_AFTER {
        crate::service_status::set("");
    }
}

/// Why the database can't be used yet.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Waiting {
    Unreachable,
    /// A PostgreSQL server older than slonbase supports.
    ServerTooOld,
    /// A database migrated by a newer slonbase.
    SchemaTooNew,
}

impl Waiting {
    fn of(err: &anyhow::Error) -> Self {
        if err.chain().any(|e| e.is::<crate::db::UnsupportedVersion>()) {
            Self::ServerTooOld
        } else if err.chain().any(|e| e.is::<migrations::NewerSchema>()) {
            Self::SchemaTooNew
        } else {
            Self::Unreachable
        }
    }
}

/// The service's status line while the database is not usable: a server that answers but is too
/// old, or a database that is too new, is not "not ready".
fn waiting_status(why: Waiting, target: &str, error: &str) -> String {
    let what = match why {
        Waiting::ServerTooOld => "PostgreSQL version not supported",
        Waiting::SchemaTooNew => "database newer than this slonbase",
        Waiting::Unreachable => "database not ready",
    };
    format!("{what} ({target}): {error}")
}

/// Where the database URL points, for a log line: the user, host, port and database, never the
/// password or the query.
fn database_target(url: &str) -> String {
    let Ok(config) = url.parse::<tokio_postgres::Config>() else {
        return "the configured database".into();
    };
    // one port is used for every host, as the driver does; none means the default
    let ports = config.get_ports();
    let port = |i: usize| ports.get(i).or(ports.first()).copied().unwrap_or(5432);
    let mut places: Vec<String> = config
        .get_hosts()
        .iter()
        .enumerate()
        .map(|(i, host)| match host {
            tokio_postgres::config::Host::Tcp(name) => format!("{name}:{}", port(i)),
            // the socket's own file name, which carries the port
            #[cfg(unix)]
            tokio_postgres::config::Host::Unix(path) => {
                format!("{}/.s.PGSQL.{}", path.display(), port(i))
            }
        })
        .collect();
    if places.is_empty() {
        // an address given without a host name
        places = config
            .get_hostaddrs()
            .iter()
            .enumerate()
            .map(|(i, addr)| format!("{addr}:{}", port(i)))
            .collect();
    }
    format!(
        "{}@{} database {}",
        config.get_user().unwrap_or("?"),
        places.join(","),
        config.get_dbname().unwrap_or("?")
    )
}

impl App {
    /// Creates the app in the `Starting` mode. `setup_token` lets automation
    /// preset the token; otherwise a random one is generated.
    pub fn new(config: Loaded, setup_token: Option<String>) -> Result<Arc<Self>> {
        Self::with_extensions(config, setup_token, crate::Extensions::default())
    }

    /// Creates the app with hooks, routes and cron jobs.
    pub fn with_extensions(
        config: Loaded,
        setup_token: Option<String>,
        extensions: crate::Extensions,
    ) -> Result<Arc<Self>> {
        Self::build(config, setup_token, extensions, None, None)
    }

    /// Creates the app of a project.
    pub(crate) fn for_project(
        name: &str,
        config: Loaded,
        extensions: crate::Extensions,
        load_error: Option<LoadError>,
    ) -> Result<Arc<Self>> {
        Self::build(config, None, extensions, Some(name.to_string()), load_error)
    }

    pub(crate) fn load_error(&self) -> Option<&LoadError> {
        self.load_error.as_ref()
    }

    fn build(
        config: Loaded,
        setup_token: Option<String>,
        extensions: crate::Extensions,
        project: Option<String>,
        load_error: Option<LoadError>,
    ) -> Result<Arc<Self>> {
        let token = match setup_token {
            Some(t) if t.len() < MIN_SETUP_TOKEN_LENGTH => {
                anyhow::bail!(
                    "the setup token must be at least {MIN_SETUP_TOKEN_LENGTH} characters"
                )
            }
            Some(t) => t,
            None => ids::random_secret(32),
        };
        crate::http::trust(config.effective.server.http_ca_file.as_deref())?;
        // also for an embedder that built the configuration itself
        crate::tls::configure(config.effective.security.key_exchange());
        crate::passwords::configure(&config.effective.security);

        Ok(Arc::new_cyclic(|app| Self {
            mode: RwLock::new(Mode::Starting {
                status: load_error
                    .as_ref()
                    .map_or_else(|| "starting".into(), LoadError::to_string),
            }),
            config: Mutex::new(config),
            setup_token: token.into(),
            setup_lock: tokio::sync::Mutex::new(()),
            setup_watch: Mutex::default(),
            this: app.clone(),
            started_ok: tokio::sync::watch::channel(false).0,
            hooks: Arc::new(extensions.hooks),
            routes: extensions.routes,
            taken_posted_lists: Default::default(),
            project: project.clone(),
            projects: crate::projects::Projects::new(app.clone()),
            bootstrap_task: Mutex::new(None),
            load_error,
        }))
    }

    /// The project this app serves, or `None` for the main installation.
    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    /// The projects hosted by this installation.
    pub fn projects(&self) -> &crate::projects::Projects {
        &self.projects
    }

    /// Switches to `Ready`, and for the main installation starts its projects.
    pub(crate) fn ready(&self, core: Arc<Core>) {
        // the queued jobs run from here on: none while the start is still under way, when a
        // stop wouldn't know to wait for them
        let workers = if self.project.is_none() {
            self.projects.activate();
            crate::core::MAIN_JOB_WORKERS
        } else {
            crate::core::PROJECT_JOB_WORKERS
        };
        crate::queue::spawn_workers(&core, workers);
        self.set_mode(Mode::Ready { core });
    }

    /// The ready state, or a 503 while starting or in setup.
    pub fn core(&self) -> Result<Arc<Core>, crate::error::ApiError> {
        match self.mode() {
            Mode::Ready { core } => Ok(core),
            Mode::Setup(_) => Err(crate::error::ApiError::unavailable(
                "slonbase hasn't been set up yet.",
            )),
            Mode::Starting { .. } => Err(crate::error::ApiError::unavailable(
                "slonbase is starting, try again shortly.",
            )),
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode.read().expect("mode lock").clone()
    }

    pub(crate) fn set_mode(&self, mode: Mode) {
        *self.mode.write().expect("mode lock") = mode;
    }

    pub fn config(&self) -> Loaded {
        self.config.lock().expect("config lock").clone()
    }

    pub(crate) fn set_config(&self, loaded: Loaded) {
        *self.config.lock().expect("config lock") = loaded;
    }

    /// Whether an extension's route has the place of a list asked for in a body (known once
    /// the router is built).
    pub(crate) fn has_taken(&self, route: &str) -> bool {
        self.taken_posted_lists
            .get()
            .is_some_and(|taken| taken.contains(&route))
    }

    pub(crate) fn extra_routes(&self) -> axum::Router<Arc<App>> {
        self.routes.clone()
    }

    /// The registered hooks.
    pub fn hooks(&self) -> &crate::hooks::Hooks {
        &self.hooks
    }

    /// Resolves once startup has got past the checks no retry fixes, such as the encryption key
    /// (it never does when startup ends with one of those errors). Can be awaited any number of
    /// times, before or after. Public for the integration tests.
    #[doc(hidden)]
    pub async fn started_ok(&self) {
        let _ = self.started_signal().wait_for(|started| *started).await;
    }

    /// The signal behind [`App::started_ok`], for a task that must not keep the `App` alive: its
    /// `wait_for` fails when the `App` is dropped without the signal having been given.
    #[doc(hidden)]
    pub fn started_signal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.started_ok.subscribe()
    }

    pub fn setup_token(&self) -> &str {
        &self.setup_token
    }

    /// Runs [`App::bootstrap`] in a task of its own (a project's start), logging what fails;
    /// [`App::stop_bootstrap`] ends it.
    pub(crate) fn spawn_bootstrap(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let app = self.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = app.bootstrap().await {
                tracing::error!(project = app.project().unwrap_or_default(), error = %format!("{err:#}"), "failed to start a project");
            }
        });
        *self.bootstrap_task.lock().expect("bootstrap task lock") = Some(task.abort_handle());
        task
    }

    /// Ends the wait for a superuser made elsewhere: the app is stopping.
    pub(crate) fn stop_waiting_for_setup(&self) {
        let mut watch = self.setup_watch.lock().expect("setup watch lock");
        // (a start still under way could reach setup afterwards)
        watch.stopped = true;
        if let Some(task) = watch.task.take() {
            task.abort();
        }
    }

    /// Ends the start [`App::spawn_bootstrap`] began, if it is still running: the project was
    /// stopped or replaced (a start that retries would otherwise go on for good).
    pub(crate) fn stop_bootstrap(&self) {
        if let Some(task) = self
            .bootstrap_task
            .lock()
            .expect("bootstrap task lock")
            .take()
        {
            task.abort();
        }
        // (after the start, which could have begun one)
        self.stop_waiting_for_setup();
    }

    /// Brings the app to `Setup` or `Ready`. Transient database errors are retried
    /// with backoff (useful when the database starts after the app); only errors
    /// that a retry can't fix are returned.
    pub async fn bootstrap(&self) -> Result<()> {
        if let Some(err) = &self.load_error {
            return Err(err.clone().into());
        }
        let config = self.config();
        let Some(url) = config.effective.database.url.clone() else {
            self.enter_setup(None);
            self.started_ok.send_replace(true);
            return Ok(());
        };

        // fails only on configuration errors (bad URL, unreadable CA file)
        let pool = db::connect_api(&url, &config.effective.database)?;
        let key = crate::secrets::from_config(&config.effective)?;
        // and the direct connection (`listen_url`), which is only used once connected
        if let Some(direct) = config.effective.database.listen_url.as_deref() {
            db::manager(direct, &config.effective.database)
                .context("database.listen_url is not a usable PostgreSQL URL")?;
        }
        // the console's login too: a malformed URL stops startup like a malformed database URL
        if let Some(console_url) = config.effective.server.sql_console_url.as_deref() {
            let console = db::connect(console_url, &config.effective.database)
                .context("server.sql_console_url is not a usable PostgreSQL URL")?;
            // probed in the background: a host that drops packets must not delay readiness
            tokio::spawn(async move {
                if let Err(err) = console.get().await {
                    tracing::warn!(
                        error = %format!("{err:#}"),
                        "the SQL console's login (server.sql_console_url) cannot connect"
                    );
                }
            });
        }

        let mut delay = Duration::from_secs(1);
        let mut failures = 0u32;
        let mut next_report = UNREACHABLE_AFTER;
        loop {
            let attempt = async {
                if prepare(&pool, key.as_ref()).await? {
                    Ok(Some(
                        Core::start_with(
                            pool.clone(),
                            &url,
                            &config.effective,
                            self.hooks.clone(),
                            self.project.is_none(),
                        )
                        .await?,
                    ))
                } else {
                    anyhow::Ok(None)
                }
            };
            let result = attempt.await;
            // (a missing or wrong key is the one error that ends startup)
            if !matches!(&result, Err(err) if err.chain().any(|e| e.is::<crate::secrets::KeyError>()))
            {
                self.started_ok.send_replace(true);
            }
            match result {
                Ok(Some(core)) => {
                    clear_waiting_status(self.project.is_none(), failures);
                    self.migrate_and_ready(core).await;
                    match &self.project {
                        Some(project) => tracing::info!(%project, "project ready"),
                        None => tracing::info!("database ready"),
                    }
                    return Ok(());
                }
                Ok(None) => {
                    clear_waiting_status(self.project.is_none(), failures);
                    self.enter_setup(Some(pool.clone()));
                    self.watch_for_superuser(pool, url);
                    return Ok(());
                }
                // a missing or wrong encryption key won't fix itself
                Err(err) if err.chain().any(|e| e.is::<crate::secrets::KeyError>()) => {
                    return Err(err);
                }
                Err(err) => {
                    let status = format!("{err:#}");
                    let why = Waiting::of(&err);
                    failures += 1;
                    if failures == next_report && why == Waiting::SchemaTooNew {
                        next_report += REPORT_EVERY;
                        tracing::error!(
                            target = %database_target(&url),
                            error = %status,
                            attempts = failures,
                            "a newer slonbase has migrated this database: run that version or a \
                             later one, or restore a backup made before the upgrade"
                        );
                    } else if failures == next_report && why == Waiting::ServerTooOld {
                        next_report += REPORT_EVERY;
                        tracing::error!(
                            target = %database_target(&url),
                            error = %status,
                            attempts = failures,
                            "the database runs a PostgreSQL version slonbase doesn't support: \
                             upgrade the server, or point database.url (or SLONBASE_DATABASE_URL) \
                             at a PostgreSQL 15 or newer; slonbase keeps checking and starts by \
                             itself once it can"
                        );
                    } else if failures == next_report {
                        next_report += REPORT_EVERY;
                        // the service reports itself as running while it waits, so say what
                        // it is waiting for
                        tracing::error!(
                            target = %database_target(&url),
                            error = %status,
                            attempts = failures,
                            "the database is still unreachable: check that PostgreSQL is running \
                             and that database.url (or SLONBASE_DATABASE_URL) is right; slonbase \
                             keeps trying and starts by itself when it can connect"
                        );
                    } else {
                        tracing::warn!(error = %status, retry_in = ?delay, "database not ready");
                    }
                    // (the line is the process's: only the main app reports to it, not a project,
                    // whose start may be stopped)
                    if self.project.is_none() && failures >= UNREACHABLE_AFTER {
                        crate::service_status::set(&waiting_status(
                            why,
                            &database_target(&url),
                            &status,
                        ));
                    }
                    self.set_mode(Mode::Starting { status });
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    /// Applies the pending JavaScript migrations, then switches to `Ready`. While a
    /// migration fails, the app stays starting (with the error as its status) and tries
    /// again with backoff, so a fixed file is picked up without a restart.
    pub(crate) async fn migrate_and_ready(&self, core: Arc<Core>) {
        let mut delay = Duration::from_secs(1);
        while let Err(err) = self.migrate(&core).await {
            let status = format!("{err:#}");
            tracing::error!(error = %status, retry_in = ?delay, "a migration failed");
            self.set_mode(Mode::Starting { status });
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(60));
        }
        core.hooks.ready(&core).await;
        self.ready(core);
    }

    /// Starts a project that is being created or connected: a migration that fails is the
    /// error, where [`App::bootstrap`] would try it again for good while the request holds up
    /// the other projects.
    pub(crate) async fn start_once(&self) -> Result<()> {
        let config = self.config().effective;
        let url = config.database.url.clone().context("no database URL")?;
        let pool = db::connect_api(&url, &config.database)?;
        let core = Core::start_with(pool, &url, &config, self.hooks.clone(), false).await?;
        if let Err(err) = self.migrate(&core).await {
            core.realtime.stop_listening();
            return Err(MigrationFailed(format!("{err:#}")).into());
        }
        self.started_ok.send_replace(true);
        core.hooks.ready(&core).await;
        self.ready(core);
        if let Some(project) = &self.project {
            tracing::info!(%project, "project ready");
        }
        Ok(())
    }

    /// What the backup made before a project is deleted needs of it: one try, with no
    /// migration applied and nothing served, so that hooks or migrations that fail don't stand
    /// in the way.
    pub(crate) async fn start_for_backup(&self) -> Result<Arc<Core>> {
        let config = self.config().effective;
        let url = config.database.url.clone().context("no database URL")?;
        let pool = db::connect_api(&url, &config.database)?;
        let key = crate::secrets::from_config(&config)?;
        prepare(&pool, key.as_ref()).await?;
        Core::start_with(pool, &url, &config, self.hooks.clone(), false).await
    }

    /// Applies the pending JavaScript migrations once.
    pub(crate) async fn migrate(&self, core: &Arc<Core>) -> Result<()> {
        let config = self.config().effective;
        #[cfg(feature = "js")]
        {
            let applied =
                crate::js::migrate::up(core, &config.migrations.dir, &config.hooks.dir).await?;
            if !applied.is_empty() {
                tracing::info!(?applied, "applied migrations");
            }
        }
        #[cfg(not(feature = "js"))]
        {
            let _ = core;
            if config.migrations.dir.is_dir() {
                tracing::warn!(
                    dir = %config.migrations.dir.display(),
                    "this build has no JavaScript engine, so migrations aren't applied"
                );
            }
        }
        Ok(())
    }

    /// Starts the app once there is a superuser that setup didn't make here: one made by
    /// `slonbase superuser`, or by the setup of another instance.
    fn watch_for_superuser(&self, pool: Pool, url: String) {
        let app = self.this.clone();
        let mut watch = self.setup_watch.lock().expect("setup watch lock");
        if watch.stopped {
            return;
        }
        let task = tokio::spawn(async move {
            let mut delay = SUPERUSER_LOOK_EVERY;
            loop {
                tokio::time::sleep(delay).await;
                // (held only while it looks: a waiting app can be dropped)
                let Some(app) = app.upgrade() else {
                    return;
                };
                match app.start_if_set_up(&pool, &url).await {
                    Ok(true) => return,
                    Ok(false) => delay = SUPERUSER_LOOK_EVERY,
                    Err(error) => {
                        delay = (delay * 2).min(Duration::from_secs(30));
                        tracing::warn!(error = %format!("{error:#}"), retry_in = ?delay, "set up elsewhere, but not ready");
                    }
                }
            }
        });
        watch.task = Some(task.abort_handle());
    }

    /// Whether the app no longer waits to be set up, after starting it if it can be.
    async fn start_if_set_up(&self, pool: &Pool, url: &str) -> Result<bool> {
        // not while a setup request is being answered here
        let guard = self.setup_lock.lock().await;
        if !matches!(self.mode(), Mode::Setup(_)) {
            return Ok(true);
        }
        // (an error until the first start has made the table is no news)
        if !matches!(superusers::count(pool).await, Ok(count) if count > 0) {
            return Ok(false);
        }
        let config = self.config().effective;
        let main = self.project.is_none();
        // the checks of a start: a newer version may have migrated the database meanwhile
        let key = crate::secrets::from_config(&config)?;
        prepare(pool, key.as_ref()).await?;
        let core = Core::start_with(pool.clone(), url, &config, self.hooks.clone(), main).await?;
        self.set_mode(Mode::Starting {
            status: "starting".into(),
        });
        drop(guard);
        self.migrate_and_ready(core).await;
        tracing::info!("set up elsewhere: ready");
        Ok(true)
    }

    fn enter_setup(&self, pool: Option<Pool>) {
        self.set_mode(Mode::Setup(SetupMode {
            token: self.setup_token.clone(),
            pool,
        }));
    }
}

/// The wait of [`App::watch_for_superuser`], which a stop ends for good.
#[derive(Default)]
struct SetupWatch {
    task: Option<tokio::task::AbortHandle>,
    stopped: bool,
}

/// What [`App::start_once`] says of a migration that failed.
#[derive(Debug, thiserror::Error)]
#[error("a migration failed: {0}")]
pub(crate) struct MigrationFailed(String);

/// Checks the server, applies migrations and reports whether a superuser exists.
pub(crate) async fn prepare(pool: &Pool, key: Option<&crate::secrets::SecretsKey>) -> Result<bool> {
    db::check_server(pool).await?;
    let applied = migrations::run(pool).await?;
    if !applied.is_empty() {
        tracing::info!(?applied, "applied system migrations");
    }
    crate::settings::upgrade_login_lockout(pool, key).await?;
    crate::settings::convert_stored(pool, key).await?;
    crate::collections::system::ensure_with(pool, key).await?;
    crate::collections::store::heal_views_with(pool, key).await?;
    // (the triggers that are there keep working: the function reads what they pass, and what
    // they lack, as it did before the upgrade)
    if let Err(error) = crate::collections::store::reconcile_realtime_triggers_with(pool, key).await
    {
        tracing::warn!(
            ?error,
            "the realtime triggers could not be checked; the existing ones keep working; \
             they are checked again at the next start"
        );
    }
    if let Err(error) = crate::collections::store::repair_definitions_with(pool, key).await {
        tracing::warn!(
            ?error,
            "the indexes and constraints of the collections could not be repaired; \
             they are checked again at the next start"
        );
    }
    Ok(superusers::count(pool).await? > 0)
}

#[cfg(test)]
mod target_tests {
    use super::{Waiting, database_target, waiting_status};

    #[test]
    fn a_database_too_new_is_not_reported_as_not_ready() {
        let err = anyhow::Error::new(crate::migrations::NewerSchema::for_test(99, 35))
            .context("failed to apply migrations");
        assert_eq!(Waiting::of(&err), Waiting::SchemaTooNew);
        let line = waiting_status(
            Waiting::of(&err),
            "u@h:5432 database d",
            &format!("{err:#}"),
        );
        assert!(
            line.starts_with("database newer than this slonbase ("),
            "{line}"
        );
    }

    #[test]
    fn a_server_too_old_is_not_reported_as_not_ready() {
        let target = "postgres@127.0.0.1:5432/db";
        let old = waiting_status(
            Waiting::ServerTooOld,
            target,
            "PostgreSQL 14.25 is not supported",
        );
        assert!(
            old.starts_with("PostgreSQL version not supported (postgres@"),
            "{old}"
        );
        assert!(!old.contains("not ready"), "{old}");
        let down = waiting_status(Waiting::Unreachable, target, "connection refused");
        assert!(down.starts_with("database not ready ("), "{down}");
    }

    #[test]
    fn the_target_names_the_place_and_never_the_password() {
        let line =
            database_target("postgres://slonbase:s3cret%40x@127.0.0.1:5433/app?sslmode=disable");
        assert_eq!(line, "slonbase@127.0.0.1:5433 database app");
        assert!(!line.contains("s3cret"));
        assert_eq!(
            database_target("postgres://u:p@db.internal/app"),
            "u@db.internal:5432 database app"
        );
        assert_eq!(database_target("not a url"), "the configured database");
        // one port for every host
        assert_eq!(
            database_target("host=db1,db2 port=6432 user=u dbname=app"),
            "u@db1:6432,db2:6432 database app"
        );
        // an address without a host name
        assert_eq!(
            database_target("postgresql:///app?user=u&hostaddr=127.0.0.1&port=6432"),
            "u@127.0.0.1:6432 database app"
        );
        // a socket, with its port (where there are sockets of that kind)
        #[cfg(unix)]
        assert_eq!(
            database_target("postgresql:///app?user=u&host=/var/run/postgresql&port=6432"),
            "u@/var/run/postgresql/.s.PGSQL.6432 database app"
        );
    }
}
