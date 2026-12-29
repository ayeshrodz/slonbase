//! Projects: further installations hosted by the main one, each in its own PostgreSQL
//! database (one slonbase creates on the same server, or an existing one anywhere, connected by
//! URL), with its own collections, superusers, settings, files and hooks. A project is served under `/p/{name}/` by an [`App`] of its own, so everything
//! that works for the main installation works for a project unchanged.
//!
//! The list of projects lives in the main database (`_slonbase.projects`); changes are
//! announced on [`CHANNEL`], so every instance starts and stops the same projects.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, Request, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::app::LoadError;
use crate::app::{App, MigrationFailed, Mode};
use crate::auth::RequestAuth;
use crate::collections::schema::email_key;
use crate::config::Loaded;
use crate::core::Core;
use crate::error::ApiError;
use crate::filter::compile::quote_ident;
use crate::superusers::FieldErrors;

/// The path prefix of projects.
pub const PATH_PREFIX: &str = "/p/";
/// The notification channel announcing changes to the list of projects.
pub const CHANNEL: &str = "slonbase_projects";
/// How the notice that an instance restarted a project starts; the other notices are the
/// project's name, which can't hold a colon.
const RESTART_NOTICE: &str = "restart:";
const MAX_NAME_LENGTH: usize = 32;
/// How often the list of projects is read again, whatever notices arrived.
const RELOAD_EVERY: Duration = Duration::from_secs(10);

/// A running project.
pub struct Project {
    pub name: String,
    /// The PostgreSQL database holding the project.
    pub database: String,
    pub hosts: Vec<String>,
    pub created: String,
    /// The project's own PostgreSQL role, with its password.
    role: Option<(String, String)>,
    /// The connection URL of a database slonbase didn't create (perhaps on another server).
    url: Option<String>,
    pub app: Arc<App>,
    router: axum::Router,
}

impl Project {
    /// `ready`, `starting` (with the reason, e.g. the database is unreachable) or `setup`.
    pub fn status(&self) -> (&'static str, Option<String>) {
        match self.app.mode() {
            Mode::Ready { .. } => ("ready", None),
            Mode::Starting { status } => ("starting", Some(status)),
            Mode::Setup(_) => ("setup", None),
        }
    }

    /// The project as the command center lists it (see [`crate::fleet`]).
    pub(crate) fn overview_json(&self) -> Value {
        self.to_json()
    }

    fn to_json(&self) -> Value {
        let (status, detail) = self.status();
        json!({
            "name": self.name,
            "database": self.database,
            "hosts": self.hosts,
            "created": self.created,
            "path": format!("{PATH_PREFIX}{}/", self.name),
            "role": self.role.as_ref().map(|(role, _)| role.clone()),
            "external": self.url.is_some(),
            "server": self.url.as_deref().map(server_of),
            "status": status,
            "statusDetail": detail.unwrap_or_default(),
        })
    }
}

/// How long a restart waits for the new app to be ready by default (milliseconds).
const RESTART_WAIT_MS: u64 = 30_000;

/// The projects of the main installation.
pub struct Projects {
    root: Weak<App>,
    projects: RwLock<HashMap<String, Arc<Project>>>,
    /// Set once the main installation is ready and the projects are loaded.
    active: AtomicBool,
    /// Serializes changes to the list within this instance.
    lock: tokio::sync::Mutex<()>,
    /// One restart at a time. Apart from `lock`: a restart waits for its app, which for a
    /// database that can't be reached takes the whole wait.
    restarting: tokio::sync::Mutex<()>,
    /// Tells this instance's notices on [`CHANNEL`] from the others'.
    instance: String,
    /// The projects another instance restarted that wait for their restart here.
    queued: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The app that restart is starting, with its project's name: not in the list yet, and
    /// stopped with its project all the same.
    pending: std::sync::Mutex<Option<(String, Arc<App>)>>,
    /// Set once the server is stopping: no project's start begins any more. Read and written
    /// with `pending` held, so a start is either seen by the stop or not made.
    stopping: AtomicBool,
    /// How long a restart waits for the new app to be ready before it takes over (milliseconds;
    /// tests make it short).
    #[doc(hidden)]
    pub restart_wait_ms: std::sync::atomic::AtomicU64,
}

/// With a project's name, the `_slonbase.params` key that marks it as being deleted: it isn't
/// served, and its row goes once its database is dropped.
const DELETING_PARAM: &str = "project_deleting:";

/// What is left of a project's database.
#[derive(PartialEq)]
enum DatabaseState {
    Usable,
    /// Dropped part of the way: PostgreSQL only lets it be dropped again.
    Invalid,
    Missing,
}

async fn database_state(
    client: &tokio_postgres::Client,
    database: &str,
) -> Result<DatabaseState, tokio_postgres::Error> {
    let row = client
        .query_opt(
            "SELECT datconnlimit = -2 FROM pg_database WHERE datname = $1",
            &[&database],
        )
        .await?;
    Ok(match row.map(|r| r.get::<_, bool>(0)) {
        Some(false) => DatabaseState::Usable,
        Some(true) => DatabaseState::Invalid,
        None => DatabaseState::Missing,
    })
}

/// Whether an unfinished deletion left this project without a database to connect to.
pub(crate) async fn is_left_by_deletion(
    client: &tokio_postgres::Client,
    name: &str,
    database: &str,
) -> Result<bool, tokio_postgres::Error> {
    Ok(match database_state(client, database).await? {
        DatabaseState::Usable => false,
        DatabaseState::Invalid => true,
        DatabaseState::Missing => client
            .query_opt(
                "SELECT 1 FROM _slonbase.params WHERE key = $1",
                &[&format!("{DELETING_PARAM}{name}")],
            )
            .await?
            .is_some(),
    })
}

/// Held by a deletion from its mark to its end, so that a mark nobody holds is known to be left
/// over. A transaction's lock: it goes with the connection, also behind a pooler.
const DELETION_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";
const TRY_DELETION_LOCK: &str = "SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))";

/// Settles the deletions that stopped part-way (the process ended, or its connection did): a
/// project whose database is gone loses its row, and any other is listed and served again, to
/// be deleted again.
async fn recover_deletions(core: &Core, projects: &Path) -> anyhow::Result<()> {
    let mut client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let marks = client
        .query(
            "SELECT key FROM _slonbase.params WHERE starts_with(key, $1)",
            &[&DELETING_PARAM],
        )
        .await?;
    for mark in marks {
        let mark: String = mark.get(0);
        let name = mark.strip_prefix(DELETING_PARAM).unwrap_or_default();
        let tx = client.transaction().await?;
        // (held: the deletion is under way)
        if !tx
            .query_one(TRY_DELETION_LOCK, &[&mark])
            .await?
            .get::<_, bool>(0)
        {
            continue;
        }
        // read again under the lock: the deletion may have ended meanwhile
        let row = tx
            .query_opt(
                "SELECT p.database, p.role FROM _slonbase.params m
                 JOIN _slonbase.projects p ON p.name = $2 WHERE m.key = $1",
                &[&mark, &name],
            )
            .await?;
        let gone = match &row {
            Some(row) => database_state(tx.client(), row.get(0)).await? == DatabaseState::Missing,
            None => false,
        };
        tx.execute("DELETE FROM _slonbase.params WHERE key = $1", &[&mark])
            .await?;
        if gone {
            let stamp = chrono::Utc::now().format("%Y%m%d%H%M%S").to_string();
            // (before the row: the name stays taken until the files are out of its way)
            if let Err(err) = move_aside(&projects.join(name), &stamp) {
                tracing::warn!(project = %name, error = %err, "failed to move a deleted project's files");
                continue;
            }
            tx.execute("DELETE FROM _slonbase.projects WHERE name = $1", &[&name])
                .await?;
        }
        tx.commit().await?;
        if gone {
            if let Some(role) = row.and_then(|r| r.get::<_, Option<String>>(1))
                && let Err(err) = client
                    .batch_execute(&format!("DROP ROLE IF EXISTS {}", quote_ident(&role)))
                    .await
            {
                tracing::warn!(%role, error = %err, "failed to drop the project's role");
            }
            tracing::warn!(project = %name, "finished a deletion that was interrupted");
        } else {
            tracing::warn!(project = %name, "a deletion was interrupted: the project is kept, delete it again");
        }
    }
    Ok(())
}

/// Renames a deleted project's directory to `<name>.deleted-<stamp>`, so that a new project of
/// the same name starts empty. Returns its new path, `None` when there is no directory.
fn move_aside(dir: &Path, stamp: &str) -> std::io::Result<Option<PathBuf>> {
    let Some(name) = dir.file_name().filter(|_| dir.exists()) else {
        return Ok(None);
    };
    let mut target = name.to_os_string();
    target.push(format!(".deleted-{stamp}"));
    let target = dir.with_file_name(target);
    std::fs::rename(dir, &target)?;
    Ok(Some(target))
}

/// The app of a restart under way (see [`Projects::start_pending`]). One that didn't take over,
/// also because the restart was dropped, is ended.
struct Pending<'a> {
    projects: &'a Projects,
    app: Arc<App>,
    installed: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.projects
            .pending
            .lock()
            .expect("pending lock")
            .take_if(|(_, app)| Arc::ptr_eq(app, &self.app));
        if !self.installed {
            shut_down(&self.app, "the restart didn't take over");
        }
    }
}

/// Ends a project's app: its start, its streams and listener, and its connections.
fn shut_down(app: &App, status: &str) {
    app.stop_bootstrap();
    if let Mode::Ready { core } = app.mode() {
        core.realtime.disconnect_all();
        core.realtime.stop_listening();
        core.db().close();
    }
    app.set_mode(Mode::Starting {
        status: status.into(),
    });
}

/// Restarts the project another instance says it restarted.
fn restart_as_told(root: &Weak<App>, notice: &str) {
    let Some((instance, name)) = notice
        .strip_prefix(RESTART_NOTICE)
        .and_then(|rest| rest.split_once(':'))
    else {
        return;
    };
    let Some(app) = root.upgrade() else { return };
    if instance == app.projects.instance {
        return;
    }
    let name = name.to_string();
    // one already waiting to restart it will read what this one would
    if !app.projects.queue_restart(&name) {
        return;
    }
    // in a task of its own: a slow start mustn't hold up the next notice
    tokio::spawn(async move {
        if let Err(err) = app.projects.restart_queued(&name).await {
            tracing::error!(project = %name, error = %format!("{err:#}"), "failed to restart a project");
        }
    });
}

/// How long a deletion waits for a connection that PostgreSQL won't let slonbase end.
const DROP_WAIT: Duration = Duration::from_secs(5);

/// Drops a project's database, ending the connections to it. One that this role may not end (a
/// superuser's, or a worker of the server) is usually gone a moment later.
async fn drop_database(
    client: &tokio_postgres::Client,
    database: &str,
) -> Result<(), tokio_postgres::Error> {
    let statement = format!(
        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
        quote_ident(database)
    );
    let started = std::time::Instant::now();
    loop {
        match client.batch_execute(&statement).await {
            Err(err)
                if may_not_end(&err)
                    && started.elapsed() < DROP_WAIT
                    && owns(client, database).await =>
            {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            done => return done,
        }
    }
}

fn may_not_end(err: &tokio_postgres::Error) -> bool {
    err.code() == Some(&tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE)
}

/// Whether this role may drop the database at all: one that may not is refused the same way.
async fn owns(client: &tokio_postgres::Client, database: &str) -> bool {
    client
        .query_one(
            "SELECT pg_has_role(datdba, 'USAGE') FROM pg_database WHERE datname = $1",
            &[&database],
        )
        .await
        .is_ok_and(|row| row.get(0))
}

/// Who is connected to the database, to say with why it couldn't be dropped.
async fn connected_to(client: &tokio_postgres::Client, database: &str) -> String {
    let rows = client
        .query(
            "SELECT DISTINCT coalesce(usename, backend_type, 'a server process')::text
             FROM pg_stat_activity WHERE datname = $1 ORDER BY 1",
            &[&database],
        )
        .await
        .unwrap_or_default();
    let names: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    if names.is_empty() {
        String::new()
    } else {
        format!("; connected: {}", names.join(", "))
    }
}

/// A row of `_slonbase.projects`.
#[derive(Clone)]
struct Row {
    name: String,
    database: String,
    hosts: Vec<String>,
    created: String,
    role: Option<(String, String)>,
    url: Option<String>,
}

impl Project {
    fn row(&self) -> Row {
        Row {
            name: self.name.clone(),
            database: self.database.clone(),
            hosts: self.hosts.clone(),
            created: self.created.clone(),
            role: self.role.clone(),
            url: self.url.clone(),
        }
    }
}

/// Where a connection URL points, without its password: `host:port`, or the socket directory.
pub fn server_of(url: &str) -> String {
    let Ok(config) = url.parse::<tokio_postgres::Config>() else {
        return "?".into();
    };
    let host = match config.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(host)) => host.clone(),
        #[cfg(unix)]
        Some(tokio_postgres::config::Host::Unix(path)) => path.display().to_string(),
        None => "localhost".into(),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    format!("{host}:{port}")
}

/// How a request reached a project (set on the requests a project serves).
#[derive(Clone, Debug)]
pub struct Routed {
    /// The path the project is served under: `/p/{name}`, or empty for its own host name.
    pub base: String,
    /// The main installation's dashboard: a path on the same host, or an absolute URL when
    /// the project is served on a host name of its own.
    pub main_dashboard: String,
}

impl Projects {
    pub(crate) fn new(root: Weak<App>) -> Self {
        Self {
            root,
            projects: RwLock::new(HashMap::new()),
            active: AtomicBool::new(false),
            lock: tokio::sync::Mutex::new(()),
            restarting: tokio::sync::Mutex::new(()),
            instance: crate::ids::random_id(15),
            queued: std::sync::Mutex::default(),
            pending: std::sync::Mutex::new(None),
            stopping: AtomicBool::new(false),
            restart_wait_ms: std::sync::atomic::AtomicU64::new(RESTART_WAIT_MS),
        }
    }

    /// The running project with this name.
    pub fn get(&self, name: &str) -> Option<Arc<Project>> {
        self.projects
            .read()
            .expect("projects lock")
            .get(name)
            .cloned()
    }

    /// The running project served on this host name (without a port).
    pub fn by_host(&self, host: &str) -> Option<Arc<Project>> {
        self.projects
            .read()
            .expect("projects lock")
            .values()
            .find(|p| p.hosts.iter().any(|h| h == host))
            .cloned()
    }

    /// The running projects, by name.
    pub fn list(&self) -> Vec<Arc<Project>> {
        let mut list: Vec<_> = self
            .projects
            .read()
            .expect("projects lock")
            .values()
            .cloned()
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    /// Loads and starts the projects, and follows changes made by other instances.
    /// Called when the main installation becomes ready (only the first call does anything).
    pub(crate) fn activate(&self) {
        if self.active.swap(true, Ordering::SeqCst) {
            return;
        }
        let root = self.root.clone();
        tokio::spawn(async move {
            let mut delay = Duration::from_secs(1);
            loop {
                let Some(app) = root.upgrade() else { return };
                let config = app.config().effective;
                let Some(url) = config.database.url.clone() else {
                    return;
                };
                drop(app);
                // listen first, so no change is missed between the load and the listen
                let listener = crate::db::listen(&url, &config.database, CHANNEL).await;
                if let Some(app) = root.upgrade() {
                    if let Err(err) = app.projects.reload().await {
                        tracing::error!(error = %format!("{err:#}"), "failed to load the projects");
                    }
                }
                let (_client, mut notifications) = match listener {
                    Ok(listener) => listener,
                    Err(err) => {
                        tracing::warn!(error = %format!("{err:#}"), retry_in = ?delay, "projects listener failed to connect");
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(30));
                        continue;
                    }
                };
                delay = Duration::from_secs(1);
                // read again on a notice, and regularly: a notice can be missed, and a read
                // can fail
                loop {
                    tokio::select! {
                        notice = notifications.recv() => match notice {
                            Some(notice) => restart_as_told(&root, notice.payload()),
                            None => break,
                        },
                        () = tokio::time::sleep(RELOAD_EVERY) => {}
                    }
                    let Some(app) = root.upgrade() else { return };
                    if let Err(err) = app.projects.reload().await {
                        tracing::error!(error = %format!("{err:#}"), "failed to reload the projects");
                    }
                }
                tracing::warn!("projects listener disconnected, reconnecting");
            }
        });
    }

    /// Tells the other instances to restart the project too. An instance from before this
    /// only reads the list again, and one that isn't listening right now misses it.
    pub(crate) async fn restart_elsewhere(&self, name: &str) -> anyhow::Result<()> {
        let root = self
            .root
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("stopped"))?;
        let core = root.core().map_err(|e| anyhow::anyhow!(e.message))?;
        let client = core
            .db()
            .get()
            .await
            .map_err(crate::db::describe_pool_error)?;
        let notice = format!("{RESTART_NOTICE}{}:{name}", self.instance);
        client
            .execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &notice])
            .await?;
        Ok(())
    }

    /// Starts the projects added and stops those removed since the last load.
    async fn reload(&self) -> anyhow::Result<()> {
        let _guard = self.lock.lock().await;
        let root = self
            .root
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("stopped"))?;
        let core = root.core().map_err(|e| anyhow::anyhow!(e.message))?;
        if let Err(err) = recover_deletions(&core, &root.config().effective.projects.path).await {
            tracing::warn!(error = %format!("{err:#}"), "failed to settle an interrupted deletion");
        }
        let rows = load_rows(&core).await?;

        let current: Vec<String> = self
            .projects
            .read()
            .expect("projects lock")
            .keys()
            .cloned()
            .collect();
        for name in current {
            if !rows.iter().any(|r| r.name == name) {
                self.stop(&name);
            }
        }
        // (one that can't be started doesn't keep the others from following)
        let mut failed = Ok(());
        for row in rows {
            let existing = self.get(&row.name);
            match existing {
                Some(project) if project.database == row.database && project.url == row.url => {
                    if project.hosts != row.hosts {
                        let updated = Project {
                            name: project.name.clone(),
                            database: project.database.clone(),
                            hosts: row.hosts,
                            created: project.created.clone(),
                            role: project.role.clone(),
                            url: project.url.clone(),
                            app: project.app.clone(),
                            router: project.router.clone(),
                        };
                        self.insert(updated);
                    }
                }
                _ => match start(&root, row).await {
                    Ok(project) => {
                        self.stop_pending(&project.name);
                        // (listed first: a stop finds it there, or it isn't started)
                        let project = self.insert(project);
                        self.spawn_unless_stopping(&project.app);
                    }
                    Err(err) => failed = Err(err),
                },
            }
        }
        failed
    }

    /// Restarts a project on this instance (its hooks changed, or a superuser asked): the new
    /// app takes over once it's ready, and requests in flight finish on the old one.
    pub async fn restart(&self, name: &str) -> anyhow::Result<()> {
        let restarting = self.restarting.lock().await;
        self.restart_holding(name, restarting).await
    }

    /// Whether no restart of the project was waiting already.
    fn queue_restart(&self, name: &str) -> bool {
        let mut queued = self.queued.lock().expect("queued lock");
        queued.insert(name.to_string())
    }

    /// The restart [`Projects::queue_restart`] queued: once it begins, another can be.
    async fn restart_queued(&self, name: &str) -> anyhow::Result<()> {
        let restarting = self.restarting.lock().await;
        self.queued.lock().expect("queued lock").remove(name);
        self.restart_holding(name, restarting).await
    }

    async fn restart_holding(
        &self,
        name: &str,
        _restarting: tokio::sync::MutexGuard<'_, ()>,
    ) -> anyhow::Result<()> {
        let guard = self.lock.lock().await;
        let root = self
            .root
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("stopped"))?;
        let Some(old) = self.get(name) else {
            return Ok(());
        };
        let project = start(&root, old.row()).await?;
        // in a task of its own: a start that takes longer than the wait goes on (dropped, it
        // would leave the project starting for good)
        let Some((mut pending, mut bootstrap)) = self.start_pending(name, project.app.clone())
        else {
            anyhow::bail!("slonbase is stopping");
        };
        // (the others are created, deleted and followed while this one gets ready)
        drop(guard);
        let wait = Duration::from_millis(self.restart_wait_ms.load(Ordering::Relaxed));
        if tokio::time::timeout(wait, &mut bootstrap).await.is_err() {
            tracing::warn!(project = %name, "the restarted project isn't ready yet; it goes on starting");
        }
        let _guard = self.lock.lock().await;
        // deleted or replaced meanwhile: the new app serves nobody (and `pending` ends it)
        let Some(current) = self.get(name).filter(|p| Arc::ptr_eq(&p.app, &old.app)) else {
            return Ok(());
        };
        self.insert(Project {
            hosts: current.hosts.clone(),
            ..project
        });
        pending.installed = true;
        // (the old app's own start, if it never ended, has nothing left to start)
        old.app.stop_bootstrap();
        if let Mode::Ready { core } = old.app.mode() {
            // the old app's database listener closes now, not when it next wakes (its connection
            // counts against the server's), and realtime clients reconnect, to the new app
            core.realtime.stop_listening();
            core.realtime.disconnect_all();
            // (requests in flight finish on it, with what they hold or open; what is idle goes)
            core.db().release_idle(Duration::ZERO);
        }
        tracing::info!(project = %name, "restarted project");
        Ok(())
    }

    fn insert(&self, project: Project) -> Arc<Project> {
        let project = Arc::new(project);
        self.projects
            .write()
            .expect("projects lock")
            .insert(project.name.clone(), project.clone());
        project
    }

    /// Starts `app`, unless the server is stopping.
    fn spawn_unless_stopping(&self, app: &Arc<App>) {
        let _pending = self.pending.lock().expect("pending lock");
        if !self.stopping.load(Ordering::Relaxed) {
            app.spawn_bootstrap();
        }
    }

    /// Starts the app of a restart, and records it until what is returned is dropped; `None`
    /// once the server is stopping.
    fn start_pending(
        &self,
        name: &str,
        app: Arc<App>,
    ) -> Option<(Pending<'_>, tokio::task::JoinHandle<()>)> {
        // (started under the lock: whoever finds the app here can end its start, where a stop
        // between the two steps would have found nothing to end)
        let mut pending = self.pending.lock().expect("pending lock");
        if self.stopping.load(Ordering::Relaxed) {
            return None;
        }
        let start = app.spawn_bootstrap();
        *pending = Some((name.to_string(), app.clone()));
        let guard = Pending {
            projects: self,
            app,
            installed: false,
        };
        Some((guard, start))
    }

    /// Ends the app a restart is starting for `name`: its project was stopped or replaced.
    fn stop_pending(&self, name: &str) {
        let pending = self
            .pending
            .lock()
            .expect("pending lock")
            .take_if(|(of, _)| of == name);
        if let Some((_, app)) = pending {
            shut_down(&app, "the project was stopped");
        }
    }

    /// The app a restart is starting. Public for the integration tests.
    #[doc(hidden)]
    pub fn pending_app(&self) -> Option<Arc<App>> {
        let pending = self.pending.lock().expect("pending lock");
        pending.as_ref().map(|(_, app)| app.clone())
    }

    /// The apps whose work a stop of the server waits for: the projects', and the one a
    /// restart is starting. From this call on no project starts, and the starts that aren't
    /// ready yet end here (they would run jobs nobody waits for). Public for the integration
    /// tests.
    #[doc(hidden)]
    pub fn apps_to_drain(&self) -> Vec<Arc<App>> {
        let pending = {
            let pending = self.pending.lock().expect("pending lock");
            self.stopping.store(true, Ordering::Relaxed);
            pending.as_ref().map(|(_, app)| app.clone())
        };
        // (read after `pending`: a restart lists its app before it lets go of it)
        let mut apps: Vec<_> = self.list().iter().map(|p| p.app.clone()).collect();
        apps.extend(pending);
        for app in &apps {
            if !matches!(app.mode(), Mode::Ready { .. }) {
                app.stop_bootstrap();
            }
        }
        apps
    }

    /// Stops a project on this instance: its requests answer 503 and its background
    /// work ends once the last request holding its core finishes.
    fn stop(&self, name: &str) {
        self.stop_pending(name);
        let removed = self.projects.write().expect("projects lock").remove(name);
        if let Some(project) = removed {
            shut_down(&project.app, "the project was deleted");
            tracing::info!(project = %name, "stopped project");
        }
    }

    /// Creates a project: a new database with slonbase's system tables, its first
    /// superuser, and the app serving it.
    /// With `own_role`, the project gets a PostgreSQL role of its own (named like its
    /// database), which owns the database and is the only other role that can connect to it.
    pub async fn create(
        &self,
        name: &str,
        email: &str,
        password: &str,
        own_role: bool,
        database_url: Option<&str>,
    ) -> Result<Arc<Project>, ApiError> {
        let mut errors = FieldErrors::new();
        if let Err(message) = validate_name(name) {
            errors.insert("name", message.to_string());
        } else if name == "overview" {
            // (`/api/projects/overview` is the overview of them all)
            errors.insert("name", "The name is reserved.".to_string());
        }
        let database_url = database_url.map(str::trim).filter(|u| !u.is_empty());
        if let Some(url) = database_url {
            match url.parse::<tokio_postgres::Config>() {
                Ok(config) if config.get_dbname().is_none_or(str::is_empty) => {
                    errors.insert("databaseUrl", "Name the database in the URL.".to_string());
                }
                Ok(_) => {}
                Err(_) => {
                    errors.insert(
                        "databaseUrl",
                        "Must be a PostgreSQL URL, e.g. postgres://user:password@host:5432/database."
                            .to_string(),
                    );
                }
            }
            if own_role {
                errors.insert(
                    "ownRole",
                    "A connected database uses the URL's role; it can't get a role of its own."
                        .to_string(),
                );
            }
        }
        for (field, message) in crate::superusers::validate(email, password) {
            let field = match field {
                "email" => "superuserEmail",
                "password" => "superuserPassword",
                other => other,
            };
            errors.insert(field, message);
        }
        if !errors.is_empty() {
            return Err(ApiError::validation(errors));
        }

        let _guard = self.lock.lock().await;
        let root = self
            .root
            .upgrade()
            .ok_or_else(|| ApiError::unavailable("slonbase is stopping."))?;
        let core = root.core()?;
        let client = core.db().get().await?;
        let taken = client
            .query_opt("SELECT 1 FROM _slonbase.projects WHERE name = $1", &[&name])
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        if taken.is_some() {
            return Err(name_error("A project with this name already exists."));
        }
        if let Some(url) = database_url {
            return self
                .connect(&root, &core, &client, name, email, password, url)
                .await;
        }
        let main_database: String = client
            .query_one("SELECT current_database()", &[])
            .await
            .map_err(|e| ApiError::internal(e.into()))?
            .get(0);
        let database = database_name(&main_database, name)
            .ok_or_else(|| name_error("The name is too long for this server's database names."))?;
        let exists = client
            .query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&database])
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        if exists.is_some() {
            return Err(name_error(format!(
                "A database named {database} already exists on the server."
            )));
        }
        let role = if own_role {
            let taken = client
                .query_opt("SELECT 1 FROM pg_roles WHERE rolname = $1", &[&database])
                .await
                .map_err(|e| ApiError::internal(e.into()))?;
            if taken.is_some() {
                return Err(name_error(format!(
                    "A role named {database} already exists on the server."
                )));
            }
            let password = crate::ids::random_secret(32);
            client
                .batch_execute(&create_role_sql(&database, &password))
                .await
                .map_err(role_error)?;
            Some((database.clone(), password))
        } else {
            None
        };
        let owner = role
            .as_ref()
            .map(|(role, _)| format!(" OWNER {}", quote_ident(role)))
            .unwrap_or_default();
        let created_db = client
            .batch_execute(&format!(
                "CREATE DATABASE {}{owner}",
                quote_ident(&database)
            ))
            .await;
        if let Err(err) = created_db {
            if let Some((role, _)) = &role {
                let _ = client
                    .batch_execute(&format!("DROP ROLE IF EXISTS {}", quote_ident(role)))
                    .await;
            }
            return Err(
                if err.code() == Some(&tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE) {
                    ApiError::bad_request(
                        "The database role can't create databases. Grant it the CREATEDB \
                         privilege (ALTER ROLE ... CREATEDB) to create projects.",
                    )
                } else {
                    ApiError::internal(
                        anyhow::anyhow!(err).context("failed to create the database"),
                    )
                },
            );
        }
        if role.is_some() {
            // only the owner (and the main installation, a member of it) may connect
            if let Err(err) = client
                .batch_execute(&format!(
                    "REVOKE ALL ON DATABASE {} FROM PUBLIC",
                    quote_ident(&database)
                ))
                .await
            {
                tracing::warn!(%database, error = %err, "failed to revoke public access to the project's database");
            }
        }
        tracing::info!(project = %name, %database, "created the project's database");

        let created = async {
            let row = Row {
                name: name.to_string(),
                database: database.clone(),
                hosts: Vec::new(),
                created: String::new(),
                role: role.clone(),
                url: None,
            };
            let project = start(&root, row).await?;
            if let Some(err) = project.app.load_error() {
                return Err(err.clone().into());
            }
            let pool = crate::db::connect(
                project
                    .app
                    .config()
                    .effective
                    .database
                    .url
                    .as_deref()
                    .unwrap_or_default(),
                &project.app.config().effective.database,
            )?;
            let prepared = match crate::secrets::from_config(&project.app.config().effective) {
                Ok(key) => crate::app::prepare(&pool, key.as_ref()).await,
                Err(err) => Err(err),
            };
            let first = match prepared {
                Ok(_) => crate::superusers::create_first(&pool, email, password).await,
                Err(err) => Err(err),
            };
            pool.close();
            first?;
            project.app.start_once().await?;
            let project_core = project.app.core().map_err(|e| anyhow::anyhow!(e.message))?;
            // email links and the dashboard's title point at the project
            let main_settings = core.settings();
            let app_url = format!(
                "{}{PATH_PREFIX}{name}",
                main_settings.meta.app_url.trim_end_matches('/')
            );
            let patch = json!({ "meta": { "appName": name, "appURL": app_url } });
            crate::settings::apply_patch(
                &project_core,
                patch.as_object().cloned().unwrap_or_default(),
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
            let created: String = client
                .query_one(
                    "INSERT INTO _slonbase.projects (name, database, role, role_password)
                     VALUES ($1, $2, $3, $4)
                     RETURNING to_char(created AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.MS\"Z\"')",
                    &[
                        &name,
                        &database,
                        &role.as_ref().map(|(r, _)| r.clone()),
                        &role
                            .as_ref()
                            .map(|(_, p)| {
                                crate::secrets::seal_text(
                                    p,
                                    core.secrets_key(),
                                    &crate::secrets::project_context(name, "role_password"),
                                )
                            }),
                    ],
                )
                .await?
                .get(0);
            client
                .execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &name])
                .await?;
            anyhow::Ok(Project { created, ..project })
        };
        match created.await {
            Ok(project) => {
                tracing::info!(project = %name, "created project");
                Ok(self.insert(project))
            }
            Err(err) => {
                // leave nothing behind
                if let Err(drop_err) = client
                    .batch_execute(&format!(
                        "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                        quote_ident(&database)
                    ))
                    .await
                {
                    tracing::error!(%database, error = %drop_err, "failed to drop the database of a project that couldn't be created");
                }
                if let Some((role, _)) = &role {
                    let _ = client
                        .batch_execute(&format!("DROP ROLE IF EXISTS {}", quote_ident(role)))
                        .await;
                }
                Err(if err.is::<LoadError>() || err.is::<MigrationFailed>() {
                    ApiError::bad_request(format!("The project wasn't created: {err}"))
                } else {
                    ApiError::internal(err.context("failed to create the project"))
                })
            }
        }
    }

    /// Deletes a project: backs it up (unless `backup` is false), stops it on every
    /// instance and drops its database. Its files, and the backup unless it's in S3, are
    /// kept in `<name>.deleted-<time>` in the projects directory.
    pub async fn delete(&self, name: &str, backup: bool) -> Result<Deleted, ApiError> {
        let _guard = self.lock.lock().await;
        let root = self
            .root
            .upgrade()
            .ok_or_else(|| ApiError::unavailable("slonbase is stopping."))?;
        let core = root.core()?;
        let client = core.db().get().await?;
        let row = client
            .query_opt(
                "SELECT database, role, role_password, url FROM _slonbase.projects WHERE name = $1",
                &[&name],
            )
            .await
            .map_err(|e| ApiError::internal(e.into()))?
            .ok_or_else(ApiError::not_found)?;
        let database: String = row.get(0);
        let role = role_of(&core, name, row.get(1), row.get(2)).map_err(ApiError::internal)?;
        let url = url_of(&core, name, row.get(3)).map_err(ApiError::internal)?;
        let stamp = chrono::Utc::now().format("%Y%m%d%H%M%S").to_string();

        // after an interrupted deletion there may be nothing left to back up
        let backup = backup
            && (url.is_some()
                || database_state(&client, &database)
                    .await
                    .map_err(|e| ApiError::internal(e.into()))?
                    == DatabaseState::Usable);

        // the backup comes first: no backup, no delete
        let mut backup_in_s3 = false;
        let backup_name = format!("pre-delete-{stamp}.zip");
        if backup {
            let project_core = match self.get(name).map(|p| p.app.core()) {
                Some(Ok(core)) => core,
                // not running here (e.g. from the command line): start it for the backup
                _ => {
                    let row = Row {
                        name: name.to_string(),
                        database: database.clone(),
                        hosts: Vec::new(),
                        created: String::new(),
                        role: role.clone(),
                        url: url.clone(),
                    };
                    // a start retries until the database answers, with the lock held
                    let config =
                        project_config(&root.config(), name, &database, role.clone(), url.clone());
                    let reached = async {
                        let url = config.effective.database.url.as_deref().unwrap_or_default();
                        let pool = crate::db::connect(url, &config.effective.database)?;
                        let reached = pool.get().await.map(drop);
                        pool.close();
                        reached.map_err(crate::db::describe_pool_error)
                    };
                    reached.await.map_err(|err| {
                        ApiError::bad_request(format!(
                            "The project can't be backed up: its database can't be reached \
                             ({err:#}). Delete it without a backup to go ahead anyway."
                        ))
                    })?;
                    let project = start(&root, row).await.map_err(ApiError::internal)?;
                    // (it serves nobody: broken hooks don't stand in the way of the backup)
                    project
                        .app
                        .bootstrap_unchecked()
                        .await
                        .map_err(ApiError::internal)?;
                    project.app.core().map_err(|e| {
                        ApiError::bad_request(format!(
                            "The project can't be backed up ({}). Delete it without a backup \
                             to go ahead anyway.",
                            e.message
                        ))
                    })?
                }
            };
            backup_in_s3 = project_core.settings().backups.s3.enabled;
            crate::backups::create(&project_core, &backup_name)
                .await
                .map_err(|err| {
                    let mut err = ApiError::from(err);
                    err.message = format!("The project couldn't be backed up: {}", err.message);
                    err
                })?;
            tracing::info!(project = %name, backup = %backup_name, "backed up the project before deleting it");
        }

        // the row stays until the database is gone, so that a deletion that fails can be
        // repeated; meanwhile the mark has every instance stop the project
        let mark = format!("{DELETING_PARAM}{name}");
        let statement = if url.is_none() {
            "INSERT INTO _slonbase.params (key, value) VALUES ($1, 'true')
             ON CONFLICT (key) DO NOTHING"
        } else {
            // (a connected database is kept: nothing can fail after the row is gone)
            "DELETE FROM _slonbase.projects WHERE name = $1"
        };
        let target = if url.is_none() { mark.as_str() } else { name };
        // (on a connection of its own: the pool may have none to spare beside `client`)
        let mut database_config = root.config().effective.database.clone();
        database_config.max_connections = 1;
        let lock_pool = crate::db::connect(
            database_config.url.as_deref().unwrap_or_default(),
            &database_config,
        )
        .map_err(ApiError::internal)?;
        let mut lock_client = lock_pool.get().await?;
        let lock = lock_client
            .transaction()
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        lock.batch_execute("SET LOCAL idle_in_transaction_session_timeout = 0")
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        lock.execute(DELETION_LOCK, &[&mark])
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        client
            .execute(statement, &[&target])
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        self.stop(name);
        let _ = client
            .execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &name])
            .await;
        // a connected database wasn't slonbase's to create, so it isn't slonbase's to drop
        if url.is_none() {
            // the project's own connections close as its work ends: wait for them, since
            // `WITH (FORCE)` can't end them where the installation's role isn't a member of
            // the project's role (PostgreSQL 14 and before)
            for _ in 0..50 {
                let open = client
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity WHERE datname = $1",
                        &[&database],
                    )
                    .await
                    .map(|row| row.get::<_, i64>(0))
                    .unwrap_or(0);
                if open == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            let dropped = drop_database(&client, &database).await;
            if let Err(err) = dropped {
                let connected = if may_not_end(&err) && owns(&client, &database).await {
                    connected_to(&client, &database).await
                } else {
                    String::new()
                };
                // the project is served again, and the deletion can be repeated
                client
                    .execute("DELETE FROM _slonbase.params WHERE key = $1", &[&mark])
                    .await
                    .map_err(|e| ApiError::internal(e.into()))?;
                let _ = client
                    .execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &name])
                    .await;
                drop(lock);
                // (the reload takes connections of its own)
                drop(client);
                drop(_guard);
                // (not from the command line, which serves no projects)
                if self.active.load(Ordering::SeqCst)
                    && let Err(err) = self.reload().await
                {
                    tracing::error!(error = %format!("{err:#}"), "failed to reload the projects");
                }
                let reason = err
                    .as_db_error()
                    .map_or_else(|| err.to_string(), |db| db.message().to_string());
                let reason = reason + &connected;
                tracing::warn!(project = %name, %database, %reason, "failed to drop a project's database");
                return Err(ApiError::bad_request(format!(
                    "The project wasn't deleted: its database couldn't be dropped ({reason}). \
                     Delete it again once that is solved."
                )));
            }
            client
                .execute(
                    "WITH mark AS (DELETE FROM _slonbase.params WHERE key = $2)
                     DELETE FROM _slonbase.projects WHERE name = $1",
                    &[&name, &mark],
                )
                .await
                .map_err(|e| ApiError::internal(e.into()))?;
        } else {
            tracing::info!(project = %name, %database, "kept the connected database of a deleted project");
        }
        if let Some((role, _)) = &role {
            if let Err(err) = client
                .batch_execute(&format!("DROP ROLE IF EXISTS {}", quote_ident(role)))
                .await
            {
                tracing::warn!(%role, error = %err, "failed to drop the project's role");
            }
        }

        let dir = root.config().effective.projects.path.join(name);
        let kept = move_aside(&dir, &stamp).unwrap_or_else(|err| {
            tracing::warn!(dir = %dir.display(), error = %err, "failed to move a deleted project's files");
            Some(dir.clone())
        });
        let backup = backup.then(|| {
            if backup_in_s3 {
                format!("{backup_name} in the project's backups bucket")
            } else {
                kept.as_ref()
                    .map(|dir| dir.join("backups").join(&backup_name).display().to_string())
                    .unwrap_or(backup_name)
            }
        });
        tracing::info!(project = %name, %database, "deleted project");
        Ok(Deleted {
            backup,
            files: kept.map(|dir| dir.display().to_string()),
            database_kept: url
                .as_deref()
                .map(|url| format!("{database} on {}", server_of(url))),
        })
    }
}

impl Projects {
    /// Creates a project on an existing database (`url`, perhaps on another server): checks it
    /// isn't the main installation's or another project's, prepares it (slonbase's tables, and
    /// the first superuser unless it already has some) and starts the project. A database
    /// that already holds a slonbase installation keeps its data, superusers and settings.
    /// Called from [`Self::create`], with the lock held.
    #[allow(clippy::too_many_arguments)]
    async fn connect(
        &self,
        root: &Arc<App>,
        core: &Arc<Core>,
        main: &deadpool_postgres::Object,
        name: &str,
        email: &str,
        password: &str,
        url: &str,
    ) -> Result<Arc<Project>, ApiError> {
        let url_error = |message: String| {
            let mut errors = FieldErrors::new();
            errors.insert("databaseUrl", message);
            ApiError::validation(errors)
        };
        let mut db_config = root.config().effective.database.clone();
        db_config.url = Some(url.to_string());
        db_config.dbname = None;
        db_config.user = None;
        db_config.max_connections = 2;
        let pool = crate::db::connect(url, &db_config)
            .map_err(|e| url_error(format!("Can't use this URL: {e:#}")))?;
        let client = tokio::time::timeout(Duration::from_secs(15), pool.get())
            .await
            .map_err(|_| url_error("The server didn't answer within 15 seconds.".into()))?
            .map_err(|e| {
                url_error(format!(
                    "Couldn't connect: {}",
                    crate::db::describe_pool_error(e)
                ))
            })?;
        // the same server answers with the same start time and port
        let identity =
            "SELECT current_database(), pg_postmaster_start_time()::text, current_setting('port')";
        let target = client
            .query_one(identity, &[])
            .await
            .map_err(|e| url_error(format!("Couldn't query the database: {e}")))?;
        // a server slonbase doesn't support is refused here, with its version, before anything
        // is started for it
        let version = client
            .query_one(
                "SELECT current_setting('server_version_num')::int, current_setting('server_version')",
                &[],
            )
            .await
            .map_err(|e| url_error(format!("Couldn't query the database: {e}")))?;
        crate::db::check_version_of(&target.get::<_, String>(0), version.get(0), version.get(1))
            .map_err(|e| url_error(format!("{e:#}")))?;
        let here = main
            .query_one(identity, &[])
            .await
            .map_err(|e| ApiError::internal(e.into()))?;
        let database: String = target.get(0);
        let same_server = target.get::<_, String>(1) == here.get::<_, String>(1)
            && target.get::<_, String>(2) == here.get::<_, String>(2);
        if same_server {
            if database == here.get::<_, String>(0) {
                return Err(url_error(
                    "This is the main installation's own database.".into(),
                ));
            }
            let owner = main
                .query_opt(
                    "SELECT name FROM _slonbase.projects WHERE url IS NULL AND database = $1",
                    &[&database],
                )
                .await
                .map_err(|e| ApiError::internal(e.into()))?;
            if let Some(owner) = owner {
                return Err(url_error(format!(
                    "This database belongs to the project {}.",
                    owner.get::<_, String>(0)
                )));
            }
        }
        let server = server_of(url);
        if let Some(other) = self.list().into_iter().find(|p| {
            p.url.as_deref().is_some_and(|u| server_of(u) == server) && p.database == database
        }) {
            return Err(url_error(format!(
                "The project {} already uses this database.",
                other.name
            )));
        }
        // a database that already has a slonbase installation is attached only for one of its
        // own superusers, as the first-run setup reconnects to one (setup::perform)
        let installed: bool = client
            .query_one(
                "SELECT to_regclass('slonbase.\"_superusers\"') IS NOT NULL",
                &[],
            )
            .await
            .map_err(|e| url_error(format!("Couldn't query the database: {e}")))?
            .get(0);
        drop(client);
        let installed = installed
            && crate::superusers::count(&pool)
                .await
                .map_err(ApiError::internal)?
                > 0;
        if installed
            && !crate::superusers::verify(&pool, email, password)
                .await
                .map_err(ApiError::internal)?
        {
            let mut errors = FieldErrors::new();
            errors.insert(
                "superuserEmail",
                "This database already has a slonbase installation. \
                 Sign in with one of its owners to connect it."
                    .to_string(),
            );
            return Err(ApiError::validation(errors));
        }
        // and for an owner of it, which is read from the database as it is: nothing is migrated
        // or started there for someone who may not connect it
        // (read with the key the project is started with: its settings are sealed by it)
        let secrets =
            crate::secrets::from_config(&root.config().effective).map_err(ApiError::internal)?;
        if installed && !is_owner_there(&pool, secrets.as_ref(), email).await {
            let mut errors = FieldErrors::new();
            errors.insert(
                "superuserEmail",
                "Only an owner of the connected installation can connect it.".to_string(),
            );
            return Err(ApiError::validation(errors));
        }

        let row = Row {
            name: name.to_string(),
            database: database.clone(),
            hosts: Vec::new(),
            created: String::new(),
            role: None,
            url: Some(url.to_string()),
        };
        let connected = async {
            let project = start(root, row).await?;
            // (before anything is written to the database)
            if let Some(err) = project.app.load_error() {
                return Err(err.clone().into());
            }
            let key = crate::secrets::from_config(&project.app.config().effective)?;
            crate::app::prepare(&pool, key.as_ref()).await?;
            let first = crate::superusers::create_first(&pool, email, password).await?;
            pool.close();
            project.app.start_once().await?;
            let project_core = project.app.core().map_err(|e| anyhow::anyhow!(e.message))?;
            if matches!(first, crate::superusers::CreateFirst::Created) {
                // a new installation: email links and the dashboard's title point at the project
                let app_url = format!(
                    "{}{PATH_PREFIX}{name}",
                    core.settings().meta.app_url.trim_end_matches('/')
                );
                let patch = json!({ "meta": { "appName": name, "appURL": app_url } });
                crate::settings::apply_patch(
                    &project_core,
                    patch.as_object().cloned().unwrap_or_default(),
                )
                .await
                .map_err(|e| anyhow::anyhow!(e.message))?;
            } else {
                // the credentials were checked above; they must also belong to an owner there
                let id = crate::superusers::id_of(&project_core, email)
                    .await?
                    .unwrap_or_default();
                if id.is_empty()
                    || crate::roles::role_of(&project_core, &id) != crate::roles::Role::Owner
                {
                    // (its roles are in its settings, read once it has started: what started for
                    // it stops, since it won't be a project here)
                    project_core.realtime.disconnect_all();
                    project_core.realtime.stop_listening();
                    project_core.db().close();
                    project.app.set_mode(Mode::Starting {
                        status: "not connected".into(),
                    });
                    return Err(anyhow::Error::new(NotAnOwner));
                }
                tracing::info!(project = %name, "the connected database already has a slonbase installation; kept its superusers and settings");
            }
            let created: String = main
                .query_one(
                    "INSERT INTO _slonbase.projects (name, database, url)
                     VALUES ($1, $2, $3)
                     RETURNING to_char(created AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.MS\"Z\"')",
                    &[
                        &name,
                        &database,
                        &crate::secrets::seal_text(
                            url,
                            core.secrets_key(),
                            &crate::secrets::project_context(name, "url"),
                        ),
                    ],
                )
                .await?
                .get(0);
            main.execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &name])
                .await?;
            anyhow::Ok(Project { created, ..project })
        };
        match connected.await {
            Ok(project) => {
                tracing::info!(project = %name, %database, %server, "connected project");
                Ok(self.insert(project))
            }
            Err(err) if err.is::<NotAnOwner>() => {
                let mut errors = FieldErrors::new();
                errors.insert(
                    "superuserEmail",
                    "Only an owner of the connected installation can connect it.".to_string(),
                );
                Err(ApiError::validation(errors))
            }
            Err(err) if err.is::<LoadError>() || err.is::<MigrationFailed>() => Err(
                ApiError::bad_request(format!("The project wasn't connected: {err}")),
            ),
            // the database isn't slonbase's: whatever was applied to it stays
            Err(err) => Err(ApiError::internal(
                err.context("failed to connect the project"),
            )),
        }
    }

    /// Sets the host names a project is served on (besides `/p/{name}/`).
    pub async fn set_hosts(&self, name: &str, hosts: &[String]) -> Result<Arc<Project>, ApiError> {
        self.set_hosts_except(name, hosts, &[]).await
    }

    /// [`Self::set_hosts`] for a request: the host it came to may not be given away either (a
    /// project on the host a caller is using would take the installation they are using).
    pub async fn set_hosts_except(
        &self,
        name: &str,
        hosts: &[String],
        reserved: &[String],
    ) -> Result<Arc<Project>, ApiError> {
        let mut clean: Vec<String> = Vec::new();
        for host in hosts {
            let host = normalize_host(host);
            if host.is_empty() {
                continue;
            }
            if !valid_host(&host) {
                return Err(ApiError::validation(FieldErrors::from([(
                    "hosts",
                    format!("{host:?} isn't a valid host name."),
                )])));
            }
            if !clean.contains(&host) {
                clean.push(host);
            }
        }
        {
            let _guard = self.lock.lock().await;
            let root = self
                .root
                .upgrade()
                .ok_or_else(|| ApiError::unavailable("slonbase is stopping."))?;
            let core = root.core()?;
            // the host names of the main installation stay its own: projects are dispatched
            // before its routes, so a project on one would shadow the dashboard and the API
            let main = app_url_host(&core.settings().meta.app_url);
            if let Some(host) = clean
                .iter()
                .find(|h| Some(h.as_str()) == main.as_deref() || reserved.contains(h))
            {
                return Err(ApiError::validation(FieldErrors::from([(
                    "hosts",
                    format!("{host} is the host name of the main installation."),
                )])));
            }
            let client = core.db().get().await?;
            let taken = client
                .query_opt(
                    "SELECT name FROM _slonbase.projects WHERE name <> $1 AND hosts && $2",
                    &[&name, &clean],
                )
                .await
                .map_err(|e| ApiError::internal(e.into()))?;
            if let Some(row) = taken {
                let other: String = row.get(0);
                return Err(ApiError::validation(FieldErrors::from([(
                    "hosts",
                    format!("The project {other} already uses one of these host names."),
                )])));
            }
            let updated = client
                .execute(
                    "UPDATE _slonbase.projects SET hosts = $2 WHERE name = $1",
                    &[&name, &clean],
                )
                .await
                .map_err(|e| ApiError::internal(e.into()))?;
            if updated == 0 {
                return Err(ApiError::not_found());
            }
            let _ = client
                .execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &name])
                .await;
        }
        self.reload().await.map_err(ApiError::internal)?;
        self.get(name).ok_or_else(ApiError::not_found)
    }
}

/// A host name as matched against projects: lowercase, without a port or trailing dot.
pub fn normalize_host(host: &str) -> String {
    let host = host.trim().to_ascii_lowercase();
    let host = match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name.to_string(),
        _ => host,
    };
    host.trim_end_matches('.').to_string()
}

/// The host name of an app URL (`https://app.example.com:8090/x`), as projects match it.
fn app_url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = normalize_host(authority);
    (!host.is_empty()).then_some(host)
}

fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The statements that create a project's own role. The password goes to the server as its
/// SCRAM-SHA-256 verifier, which the server stores as it is, so a log of the statement doesn't
/// hold the password.
fn create_role_sql(role: &str, password: &str) -> String {
    let verifier = postgres_protocol::password::scram_sha_256(password.as_bytes());
    format!(
        "CREATE ROLE {role} LOGIN PASSWORD {verifier};
         GRANT {role} TO CURRENT_USER;",
        role = quote_ident(role),
        verifier = quote_literal(&verifier),
    )
}

/// Why the server didn't create a project's role.
fn role_error(err: tokio_postgres::Error) -> ApiError {
    use tokio_postgres::error::SqlState;
    if err.code() == Some(&SqlState::INSUFFICIENT_PRIVILEGE) {
        ApiError::bad_request(
            "The database role can't create roles. Grant it the CREATEROLE privilege (ALTER \
             ROLE ... CREATEROLE), or create the project without a role of its own.",
        )
    } else if err
        .as_db_error()
        .is_some_and(|e| wants_plain_password(e.message()))
    {
        ApiError::bad_request(
            "The PostgreSQL server only accepts passwords in clear text, which slonbase doesn't \
             send. Create the project without a role of its own.",
        )
    } else {
        ApiError::internal(anyhow::anyhow!(err).context("failed to create the role"))
    }
}

/// Whether the server's message refuses a password because it came as a verifier: Neon's, and
/// that of the credcheck extension.
fn wants_plain_password(message: &str) -> bool {
    message.contains("only supports being given plaintext passwords")
        || message.contains("password type is not a plain text")
}

/// What's left of a deleted project.
pub struct Deleted {
    /// Where the backup made before deleting is.
    pub backup: Option<String>,
    /// Where the project's files were moved.
    pub files: Option<String>,
    /// A connected database, which deleting the project leaves as it is.
    pub database_kept: Option<String>,
}

async fn load_rows(core: &Core) -> anyhow::Result<Vec<Row>> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let rows = client
        .query(
            "SELECT name, database, hosts,
                    to_char(created AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS.MS\"Z\"'),
                    role, role_password, url
             FROM _slonbase.projects p
             WHERE NOT EXISTS (SELECT 1 FROM _slonbase.params WHERE key = $1 || p.name)
             ORDER BY name",
            &[&DELETING_PARAM],
        )
        .await?;
    rows.iter()
        .map(|r| {
            Ok(Row {
                name: r.get(0),
                database: r.get(1),
                hosts: r.get(2),
                created: r.get(3),
                role: role_of(core, &r.get::<_, String>(0), r.get(4), r.get(5))?,
                url: url_of(core, &r.get::<_, String>(0), r.get(6))?,
            })
        })
        .collect()
}

/// A project's own role and its password, decrypted (see [`crate::secrets`]).
fn role_of(
    core: &Core,
    project: &str,
    role: Option<String>,
    password: Option<String>,
) -> anyhow::Result<Option<(String, String)>> {
    Ok(match (role, password) {
        (Some(role), Some(password)) => Some((
            role,
            crate::secrets::open_text(
                &password,
                core.secrets_key(),
                "project role passwords",
                &crate::secrets::project_context(project, "role_password"),
            )?,
        )),
        _ => None,
    })
}

/// A connected database's URL, decrypted (see [`crate::secrets`]).
fn url_of(core: &Core, project: &str, url: Option<String>) -> anyhow::Result<Option<String>> {
    url.map(|url| {
        crate::secrets::open_text(
            &url,
            core.secrets_key(),
            "project database URLs",
            &crate::secrets::project_context(project, "url"),
        )
    })
    .transpose()
}

/// The superuser connecting an existing installation isn't one of its owners.
#[derive(Debug)]
struct NotAnOwner;

/// Whether the superuser `email` of an installation (read through `pool`) is an owner of it.
/// An installation without roles stored (an older one) has owners only.
async fn is_owner_there(
    pool: &deadpool_postgres::Pool,
    key: Option<&crate::secrets::SecretsKey>,
    email: &str,
) -> bool {
    let Ok(client) = pool.get().await else {
        return false;
    };
    let id: Option<String> = match client
        .query_opt(
            &format!(
                "SELECT id FROM slonbase.\"_superusers\" WHERE {} = {}",
                email_key("email"),
                email_key("$1::text")
            ),
            &[&email.trim()],
        )
        .await
    {
        Ok(row) => row.map(|r| r.get(0)),
        Err(_) => return false,
    };
    let Some(id) = id else {
        return false;
    };
    // Settings that can't be read (sealed for another key, unparseable) refuse the connection: the
    // start that follows would fail on them anyway. An installation without a settings table
    // (an older one) has no roles stored, so its superusers are owners.
    match crate::settings::Settings::load(&client, key).await {
        Ok(settings) => {
            settings
                .superuser_roles
                .get(&id)
                .and_then(|r| crate::roles::Role::parse(r))
                .unwrap_or(crate::roles::Role::Owner)
                == crate::roles::Role::Owner
        }
        Err(err) => {
            err.downcast_ref::<tokio_postgres::Error>()
                .and_then(|e| e.code())
                == Some(&tokio_postgres::error::SqlState::UNDEFINED_TABLE)
        }
    }
}

impl std::fmt::Display for NotAnOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the superuser isn't an owner of the connected installation")
    }
}

impl std::error::Error for NotAnOwner {}

/// Builds a project's app (not started yet): the main configuration, with the project's
/// database and its own directories under `projects.path`.
async fn start(root: &App, row: Row) -> anyhow::Result<Project> {
    let config = project_config(
        &root.config(),
        &row.name,
        &row.database,
        row.role.clone(),
        row.url.clone(),
    );

    #[allow(unused_mut)]
    let mut extensions = crate::Extensions::default();
    // a project's hooks failing to load leaves the project unavailable, not the server
    #[cfg(feature = "js")]
    let load_error = crate::js::load(&config.effective.hooks, &mut extensions)
        .await
        .err()
        .map(|err| format!("{err:#}"));
    #[cfg(not(feature = "js"))]
    let load_error: Option<String> = None;

    let build = |extensions, load_error: Option<String>| {
        // (without the watcher, correcting the files isn't enough to start the project)
        let load_error = load_error.map(|err| match config.effective.hooks.watch {
            true => LoadError(err),
            false => LoadError(format!("{err} (restart the project once it is corrected)")),
        });
        let failed = load_error.is_some();
        // (hooks that failed to load may be there in part)
        let extensions = if failed {
            crate::Extensions::default()
        } else {
            extensions
        };
        App::for_project(&row.name, config.clone(), extensions, load_error)
    };
    let app = build(extensions, load_error)?;
    let (app, router) = match crate::server::try_router(app.clone()) {
        Ok(router) => (app, router),
        Err(clash) => {
            let app = build(Default::default(), Some(format!("routerAdd: {clash}")))?;
            (app.clone(), crate::server::router(app))
        }
    };
    #[cfg(feature = "js")]
    if config.effective.hooks.watch {
        watch_hooks(root, &row.name, &app, config.clone());
    }
    Ok(Project {
        name: row.name,
        database: row.database,
        hosts: row.hosts,
        created: row.created,
        role: row.role,
        url: row.url,
        app,
        router,
    })
}

/// Restarts the project when its hook files change, as long as this app serves it.
#[cfg(feature = "js")]
fn watch_hooks(root: &App, name: &str, app: &Arc<App>, config: Loaded) {
    let root = root.projects.root.clone();
    let watched = Arc::downgrade(app);
    let name = name.to_string();
    tokio::spawn(async move {
        let gone = {
            let watched = watched.clone();
            async move {
                while watched.strong_count() > 0 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        };
        let dir = config.effective.hooks.dir.clone();
        let check = || crate::js::check(&config, axum::Router::new(), Some(&name));
        tokio::select! {
            _ = crate::js::changed_and_loads(dir, check) => {}
            _ = gone => return,
        }
        let Some(root) = root.upgrade() else { return };
        let current = root.projects.get(&name);
        let still_served = matches!(
            (current, watched.upgrade()),
            (Some(project), Some(app)) if Arc::ptr_eq(&project.app, &app)
        );
        if still_served {
            tracing::info!(project = %name, "the project's hook files changed, restarting it");
            if let Err(err) = root.projects.restart(&name).await {
                tracing::error!(project = %name, error = %format!("{err:#}"), "failed to restart the project");
            }
        }
    });
}

/// The configuration of a project: the main one, with the project's database (on the main
/// server, or a connected one's URL) and its own directories under `projects.path`.
pub fn project_config(
    main: &Loaded,
    name: &str,
    database: &str,
    role: Option<(String, String)>,
    url: Option<String>,
) -> Loaded {
    let dir = main.effective.projects.path.join(name);
    let mut effective = main.effective.clone();
    if let Some(url) = url {
        effective.database.url = Some(url);
        // a connected database is reached directly, not through the main server's pooler
        effective.database.listen_url = None;
        effective.database.dbname = None;
        effective.database.user = None;
    } else {
        effective.database.dbname = Some(database.to_string());
        effective.database.user = role;
    }
    // a project never uses the main installation's console login (it would be rewritten to the
    // project's database and role); its console follows `sql_console_role` instead
    effective.server.sql_console_url = None;
    effective.database.max_connections = main.effective.projects.max_connections;
    // a project reserves its own share for jobs (1 of its 4), none when the main one doesn't
    effective.database.job_connections = match main.effective.database.job_connections {
        Some(0) => Some(0),
        _ => None,
    };
    effective.storage.path = dir.join("storage");
    effective.backups.path = dir.join("backups");
    effective.hooks.dir = dir.join("hooks");
    effective.migrations.dir = dir.join("migrations");
    Loaded {
        path: main.path.clone(),
        file: main.file.clone(),
        effective,
        // a project never saves the main configuration
        database_url_locked: true,
        hook_timeout_overridden: false,
        hook_memory_overridden: false,
    }
}

/// Where a project's data is, from the main installation's list.
pub struct ProjectDatabase {
    pub database: String,
    /// The project's own role, with its password.
    pub role: Option<(String, String)>,
    /// A connected database's URL.
    pub url: Option<String>,
}

/// The database of the project with this name, its own role if it has one, and the URL of a
/// connected database, from the main installation's list.
pub async fn database_of(core: &Core, name: &str) -> anyhow::Result<Option<ProjectDatabase>> {
    let client = core
        .db()
        .get()
        .await
        .map_err(crate::db::describe_pool_error)?;
    let Some(r) = client
        .query_opt(
            "SELECT database, role, role_password, url FROM _slonbase.projects WHERE name = $1",
            &[&name],
        )
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(ProjectDatabase {
        database: r.get(0),
        role: role_of(core, name, r.get(1), r.get(2))?,
        url: url_of(core, name, r.get(3))?,
    }))
}

/// Project names: lowercase letters, digits and dashes, starting with a letter and not ending
/// with a dash.
pub fn validate_name(name: &str) -> Result<(), &'static str> {
    let valid = (2..=MAX_NAME_LENGTH).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if valid {
        Ok(())
    } else {
        Err(
            "Use 2 to 32 lowercase letters, digits and dashes, starting with a letter and not ending with a dash.",
        )
    }
}

/// The database of a project: `<main database>_<name>` (dashes become underscores).
fn database_name(main: &str, name: &str) -> Option<String> {
    let database = format!("{main}_{}", name.replace('-', "_"));
    // PostgreSQL truncates longer names
    (database.len() <= 63).then_some(database)
}

fn name_error(message: impl Into<String>) -> ApiError {
    ApiError::validation(FieldErrors::from([("name", message.into())]))
}

// ---------------------------------------------------------------------- routing

/// Serves `/p/{name}/...` with the project's app (the path without the prefix).
pub(crate) async fn dispatch(State(app): State<Arc<App>>, req: Request) -> Response {
    let path = req.uri().path();
    let rest = &path[PATH_PREFIX.len()..];
    let (name, tail) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let Some(project) = app.projects.get(name) else {
        return ApiError::new(StatusCode::NOT_FOUND, "The project doesn't exist.").into_response();
    };
    if tail.is_empty() {
        // relative links (the dashboard's, `./_/`) need the trailing slash
        let query = req
            .uri()
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default();
        return Redirect::permanent(&format!("{PATH_PREFIX}{name}/{query}")).into_response();
    }
    let path_and_query = match req.uri().query() {
        Some(query) => format!("{tail}?{query}"),
        None => tail.to_string(),
    };
    let routed = Routed {
        base: format!("{PATH_PREFIX}{name}"),
        main_dashboard: "/_/".into(),
    };
    forward(&project, req, &path_and_query, routed).await
}

/// Serves requests for a project's host names with the project's app; other requests go
/// on to the main installation.
pub(crate) async fn host_dispatch(
    State(app): State<Arc<App>>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| req.uri().host())
        .map(normalize_host);
    let project = host.and_then(|host| app.projects.by_host(&host));
    let Some(project) = project else {
        return next.run(req).await;
    };
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    // the main installation's dashboard is on its app URL
    let main_dashboard = match app.core() {
        Ok(core) => format!("{}/_/", core.settings().meta.app_url.trim_end_matches('/')),
        Err(_) => "/_/".into(),
    };
    let routed = Routed {
        base: String::new(),
        main_dashboard,
    };
    forward(&project, req, &path_and_query, routed).await
}

async fn forward(
    project: &Project,
    req: Request,
    path_and_query: &str,
    routed: Routed,
) -> Response {
    let uri = match path_and_query.parse::<Uri>() {
        Ok(uri) => uri,
        Err(_) => return ApiError::bad_request("Invalid path.").into_response(),
    };
    // a fresh request: the main router's path parameters must not reach the project's
    // handlers, only the client's address
    let (parts, body) = req.into_parts();
    let mut forwarded = Request::new(body);
    *forwarded.method_mut() = parts.method;
    *forwarded.uri_mut() = uri;
    *forwarded.version_mut() = parts.version;
    *forwarded.headers_mut() = parts.headers;
    if let Some(connect_info) = parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
    {
        forwarded.extensions_mut().insert(*connect_info);
    }
    forwarded.extensions_mut().insert(routed);
    match project.router.clone().oneshot(forwarded).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

// ---------------------------------------------------------------------- API

/// `GET /api/projects`
pub(crate) async fn list(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    auth.require_superuser()?;
    let core = app.core()?;
    let items: Vec<Value> = app
        .projects
        .list()
        .iter()
        .map(|p| shown_to(&core, &auth, p.to_json()))
        .collect();
    Ok(Json(json!({ "items": items })))
}

/// `GET /api/projects/{name}`
pub(crate) async fn view(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Result<Json<Value>, ApiError> {
    auth.require_superuser()?;
    let core = app.core()?;
    let project = app.projects.get(&name).ok_or_else(ApiError::not_found)?;
    Ok(Json(shown_to(&core, &auth, project.to_json())))
}

/// A project as the caller may see it: a viewer doesn't see where its database is or the
/// role it is reached as.
fn shown_to(core: &crate::core::Core, auth: &RequestAuth, mut project: Value) -> Value {
    if crate::roles::is_viewer(core, auth) {
        crate::fleet::redact_for_viewer(&mut project);
    }
    project
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    superuser_email: String,
    #[serde(default)]
    superuser_password: String,
    #[serde(default)]
    own_role: bool,
    /// An existing database to connect, instead of creating one on the main server.
    #[serde(default)]
    database_url: Option<String>,
}

/// `POST /api/projects`
pub(crate) async fn create(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    Json(req): Json<CreateRequest>,
) -> Result<Json<Value>, ApiError> {
    auth.require_superuser()?;
    if req
        .database_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
    {
        // connecting a database from elsewhere hands its installation to this one
        let core = app.core()?;
        crate::services::access::require(
            &core,
            &auth,
            crate::roles::Role::Owner,
            "Only owners can connect a database from another server.",
        )?;
    }
    let project = app
        .projects
        .create(
            &req.name,
            &req.superuser_email,
            &req.superuser_password,
            req.own_role,
            req.database_url.as_deref(),
        )
        .await?;
    Ok(Json(project.to_json()))
}

#[derive(Deserialize)]
pub(crate) struct UpdateRequest {
    hosts: Option<Vec<String>>,
}

/// `PATCH /api/projects/{name}`: `{"hosts": [...]}`
pub(crate) async fn update(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Path(name): axum::extract::Path<String>,
    Json(req): Json<UpdateRequest>,
) -> Result<Json<Value>, ApiError> {
    auth.require_superuser()?;
    let used: Vec<String> = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        // (over HTTP/2 the host is the URI's authority, as `host_dispatch` reads it)
        .or_else(|| uri.host())
        .map(normalize_host)
        .into_iter()
        .collect();
    let project = match req.hosts {
        Some(hosts) => app.projects.set_hosts_except(&name, &hosts, &used).await?,
        None => app.projects.get(&name).ok_or_else(ApiError::not_found)?,
    };
    Ok(Json(project.to_json()))
}

#[derive(Deserialize)]
pub(crate) struct DeleteQuery {
    #[serde(default)]
    confirm: String,
    #[serde(default = "default_true")]
    backup: bool,
}

fn default_true() -> bool {
    true
}

/// `DELETE /api/projects/{name}?confirm={name}[&backup=false]`: the name is repeated so a
/// project is never deleted by mistake. Answers where the backup and files were kept.
pub(crate) async fn delete(
    State(app): State<Arc<App>>,
    auth: RequestAuth,
    axum::extract::Path(name): axum::extract::Path<String>,
    Query(query): Query<DeleteQuery>,
) -> Result<Json<Value>, ApiError> {
    auth.require_superuser()?;
    if query.confirm != name {
        return Err(ApiError::bad_request(
            "Repeat the project's name in the confirm parameter to delete it.",
        ));
    }
    let deleted = app.projects.delete(&name, query.backup).await?;
    Ok(Json(
        json!({ "backup": deleted.backup, "files": deleted.files, "databaseKept": deleted.database_kept }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_role_gets_a_verifier_not_its_password() {
        let sql = create_role_sql("main_shop", "0123456789abcdef");
        assert!(!sql.contains("0123456789abcdef"), "{sql}");
        assert!(sql.contains("PASSWORD 'SCRAM-SHA-256$4096:"), "{sql}");
    }

    #[test]
    fn servers_that_want_the_password_itself() {
        for refusal in [
            "Neon only supports being given plaintext passwords",
            "password type is not a plain text",
        ] {
            assert!(wants_plain_password(refusal), "{refusal}");
        }
        assert!(!wants_plain_password("permission denied to create role"));
    }

    #[test]
    fn names() {
        for ok in ["ab", "blog", "my-app-2", "a1"] {
            assert!(validate_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "a",
            "Blog",
            "1app",
            "my_app",
            "app-",
            "a b",
            &"x".repeat(33),
        ] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
        assert_eq!(
            database_name("slonbase", "my-app").as_deref(),
            Some("slonbase_my_app")
        );
        assert_eq!(database_name(&"d".repeat(60), "abcd"), None);
        assert_eq!(normalize_host("Shop.Example.com:8090"), "shop.example.com");
        assert_eq!(normalize_host("shop.example.com."), "shop.example.com");
        assert!(valid_host("shop.example.com") && valid_host("localhost"));
        assert!(!valid_host("-x.com") && !valid_host("a..b") && !valid_host("a_b.com"));
    }
}
