//! Configuration loading and persistence.
//!
//! Precedence (highest first): CLI flags > environment variables > config file > defaults.
//! Flags and env vars are resolved by clap (see `cli.rs`) and applied on top of the
//! file config via [`Overrides`].

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub mod edit;
pub mod keys;

pub use edit::save;

pub const DEFAULT_BIND: &str = "127.0.0.1:8090";
pub const DEFAULT_MAX_CONNECTIONS: usize = 16;
/// `database.statement_timeout` when it isn't set, in seconds: long enough for any query a
/// request makes on a healthy database, short enough that a heavy client filter can't hold a
/// pooled connection for good.
pub const DEFAULT_STATEMENT_TIMEOUT: u64 = 30;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerConfig,
    pub database: DatabaseConfig,
    pub storage: StorageConfig,
    pub backups: BackupsConfig,
    pub hooks: HooksConfig,
    pub migrations: MigrationsConfig,
    pub projects: ProjectsConfig,
    /// Written only when set, so an earlier version (which refuses sections it doesn't know)
    /// still reads a file that doesn't use it.
    #[serde(skip_serializing_if = "SecurityConfig::is_default")]
    pub security: SecurityConfig,
}

/// How much performance to trade for security, for what has a cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityProfile {
    /// Everything that costs nothing measurable (the default).
    #[default]
    Balanced,
    /// Also what costs CPU or memory, or refuses peers that are too old.
    Hardened,
}

impl SecurityProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            SecurityProfile::Balanced => "balanced",
            SecurityProfile::Hardened => "hardened",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "balanced" => Some(SecurityProfile::Balanced),
            "hardened" => Some(SecurityProfile::Hardened),
            _ => None,
        }
    }
}

/// `[security]`: a profile, and settings that override what it chooses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    pub profile: SecurityProfile,
    /// The key exchange of TLS connections out (see [`crate::tls`]): `hybrid`, `pq_required`
    /// or `classical`. Unset: `hybrid`, or `pq_required` with the hardened profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_key_exchange: Option<crate::tls::KeyExchange>,
    /// Refuses to write a backup that isn't encrypted (no `backups.encryption_key` or
    /// `backups.recipient`). Unset: off, or on with the hardened profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_backup_encryption: Option<bool>,
    /// How new passwords are hashed (see [`crate::passwords`]): `bcrypt` (PocketBase's) or
    /// `argon2id`. Unset: `bcrypt`, or `argon2id` with the hardened profile. Hashes made
    /// either way are always verified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<PasswordHash>,
    /// Argon2id's memory in MiB (1 to 256) [default: 19, OWASP's].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argon2_memory_mib: Option<u32>,
    /// Argon2id's passes (1 to 10) [default: 2].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argon2_iterations: Option<u32>,
    /// Argon2id's lanes (1 to 16) [default: 1].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argon2_parallelism: Option<u32>,
}

/// The algorithm new passwords are hashed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasswordHash {
    Bcrypt,
    Argon2id,
}

impl PasswordHash {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "bcrypt" => Some(PasswordHash::Bcrypt),
            "argon2id" => Some(PasswordHash::Argon2id),
            _ => None,
        }
    }
}

impl SecurityConfig {
    /// The algorithm new passwords are hashed with.
    pub fn password_hash(&self) -> PasswordHash {
        self.password_hash.unwrap_or(match self.profile {
            SecurityProfile::Balanced => PasswordHash::Bcrypt,
            SecurityProfile::Hardened => PasswordHash::Argon2id,
        })
    }

    /// Argon2id's cost: memory in KiB, passes and lanes.
    pub fn argon2_params(&self) -> (u32, u32, u32) {
        (
            self.argon2_memory_mib.unwrap_or(19).saturating_mul(1024),
            self.argon2_iterations.unwrap_or(2),
            self.argon2_parallelism.unwrap_or(1),
        )
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The key exchange in effect.
    pub fn key_exchange(&self) -> crate::tls::KeyExchange {
        self.tls_key_exchange.unwrap_or(match self.profile {
            SecurityProfile::Balanced => crate::tls::KeyExchange::Hybrid,
            SecurityProfile::Hardened => crate::tls::KeyExchange::PqRequired,
        })
    }

    /// Whether backups must be encrypted.
    pub fn backup_encryption_required(&self) -> bool {
        self.require_backup_encryption
            .unwrap_or(self.profile == SecurityProfile::Hardened)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MigrationsConfig {
    /// Directory with the JavaScript migrations (`*.js`, PocketBase's `pb_migrations`);
    /// ignored when it doesn't exist.
    pub dir: PathBuf,
    /// Writes a migration file for every collection change made in the dashboard or with
    /// the collections API.
    pub automigrate: bool,
}

impl Default for MigrationsConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("slonbase_migrations"),
            automigrate: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectsConfig {
    /// Directory with each project's files, backups and hooks (`<path>/<project>/...`).
    pub path: PathBuf,
    /// Maximum number of pooled connections of each project.
    pub max_connections: usize,
}

impl Default for ProjectsConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("slonbase_data/projects"),
            max_connections: 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HooksConfig {
    /// Directory with the JavaScript hooks (`*.pb.js`); ignored when it doesn't exist.
    pub dir: PathBuf,
    /// Number of JavaScript runtimes (each runs one hook at a time).
    pub pool_size: usize,
    /// Restart the server when the hook files change.
    pub watch: bool,
    /// How long a JavaScript handler may run, in seconds (the time it waits in `e.next()` not
    /// counted); 0 for no limit. A handler that takes longer is stopped and fails.
    #[serde(skip_serializing_if = "is_zero")]
    pub timeout_seconds: u64,
    /// The most memory one JavaScript runtime may use, in MB; 0 for no limit.
    #[serde(skip_serializing_if = "is_zero")]
    pub memory_limit_mb: usize,
    /// Refuse what `$http.send` and `$filesystem.fileFromURL` would send to this server or to a
    /// private network (loopback, private, link-local and metadata addresses), the way the
    /// dashboard's cron jobs are. Off unless set: hooks that call internal services keep working.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub guard_http: bool,
    /// The longest a database read made from a hook may take, in seconds; 0 for no limit (the
    /// default). Past it the call fails in the hook instead of waiting, for example, for a row
    /// lock held elsewhere, which would hold a JavaScript runtime until it is released. Writes
    /// are not bounded this way (see `database.statement_timeout`).
    #[serde(skip_serializing_if = "is_zero")]
    pub db_wait_seconds: u64,
    /// A directory hooks may read files from (`$os.readFile`, `$os.dirFS`, `$filepath.walkDir`
    /// and `glob`, `e.fileFS`): read only, and only inside it (a path that leads out of it, by
    /// `..` or a link, is refused). Off unless set. Relative paths are read from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_dir: Option<PathBuf>,
    /// With `guard_http`: hosts (names or addresses) hooks may still call although they are
    /// private, such as an internal service.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_hosts: Vec<String>,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("slonbase_hooks"),
            pool_size: 10,
            watch: true,
            // (off unless set: hooks that ran before keep running as they did)
            timeout_seconds: 0,
            memory_limit_mb: 0,
            guard_http: false,
            allow_hosts: Vec::new(),
            db_wait_seconds: 0,
            files_dir: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackupsConfig {
    /// Directory for backups (unless the settings store them in S3).
    pub path: PathBuf,
    /// Encrypts new backups with this passphrase (AES-256-GCM); it's needed to restore them.
    /// Kept out of the database, since the database is what's backed up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption_key: Option<String>,
    /// Encrypts new backups for an offline key instead (`slonbase1…`, from
    /// `slonbase backup keygen`): the server can't decrypt them, only the identity file can.
    /// Wins over `encryption_key` for new backups; that key still opens the older ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
}

impl Default for BackupsConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("slonbase_data/backups"),
            encryption_key: None,
            recipient: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    /// Directory for uploaded files. Instances sharing a database must share it too.
    pub path: PathBuf,
    /// S3 endpoints (host names or addresses) that may be private, such as a MinIO on the
    /// internal network. The S3 endpoint is a setting that a project's admin can change, so
    /// an endpoint on a private address (loopback, 10.x, 192.168.x...) is refused unless its
    /// host is listed here; metadata-service addresses are never allowed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub s3_allow_hosts: Vec<String>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::from("slonbase_data/storage"),
            s3_allow_hosts: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// Address the HTTP server listens on.
    pub bind: String,
    /// Enables the dashboard's SQL console, which runs any SQL a superuser enters with the
    /// database role's privileges (off by default, see the README).
    pub sql_console: bool,
    /// Lets the SQL console change data (INSERT, UPDATE, DELETE, DDL, scripts). Off by default:
    /// the console then runs one read statement at a time, in a read-only transaction.
    #[serde(skip_serializing_if = "is_false")]
    pub sql_console_writes: bool,
    /// Runs the SQL console's statements as this PostgreSQL role (`SET LOCAL ROLE`), so the
    /// console can have fewer privileges than slonbase itself (none: slonbase's own role).
    /// slonbase's role must be a member of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql_console_role: Option<String>,
    /// A connection URL for a PostgreSQL login that has only the privileges the SQL console
    /// should have. The console's statements (and a view query's checks) then run on
    /// connections of that login, which a statement can't leave (`SET ROLE` can be undone,
    /// a login can't). Not set: they run as slonbase's own login, as `sql_console_role` says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sql_console_url: Option<String>,
    /// Gzips JSON answers for clients that take it (on by default; answers carrying tokens
    /// never are). Turn it off when bandwidth costs nothing, to save its CPU.
    #[serde(skip_serializing_if = "is_true")]
    pub compression: bool,
    /// Development mode (off by default; never for production): the type definitions of the
    /// hook API and the collections are kept up to date in `types.d.ts`, the SQL that runs is
    /// logged, and errors tell superusers their details.
    #[serde(skip_serializing_if = "is_false")]
    pub dev: bool,
    /// Address serving Prometheus metrics at `/metrics` (none by default). Keep it private:
    /// it isn't authenticated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics_bind: Option<String>,
    /// Extra PEM CA bundle to trust for outbound HTTPS (S3, OAuth2 providers), e.g. for an S3
    /// server with a private certificate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_ca_file: Option<PathBuf>,
    /// Hosts (names or addresses) of OAuth2 providers that may be private, such as an identity
    /// server on the internal network. A provider's token, user info and key URLs are set in a
    /// collection's options, so a private address (loopback, 10.x, 192.168.x...) is refused
    /// unless its host is listed here; metadata-service addresses are never allowed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub oauth2_allow_hosts: Vec<String>,
    /// Encrypts the settings and the token signing secret in the database (32 characters in
    /// PocketBase's `PB_ENCRYPTION` format, or longer, up to 1024; AES-256-GCM). Every instance needs the same one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption_key: Option<String>,
    /// Most realtime connections (`/api/realtime`) this instance keeps open at once; a new one
    /// is refused with 429 beyond it. 0 (the default): no limit.
    #[serde(skip_serializing_if = "is_zero")]
    pub realtime_max_connections: usize,
    /// Most realtime connections from one client address (as the trusted proxy settings tell
    /// it); 0 (the default): no limit. Behind a proxy, set the trusted proxy settings first:
    /// every client would share the proxy's address otherwise.
    #[serde(skip_serializing_if = "is_zero")]
    pub realtime_max_connections_per_ip: usize,
    /// Closes a realtime connection that got no event for this many seconds (the default
    /// of `onRealtimeConnectRequest`'s `idleTimeout`, which a hook can still change);
    /// 0 (the default): never.
    #[serde(skip_serializing_if = "is_zero")]
    pub realtime_idle_timeout_seconds: u64,
    /// Closes a realtime connection after this many seconds, whatever happens (the default
    /// of `maxTimeout`); 0 (the default): never.
    #[serde(skip_serializing_if = "is_zero")]
    pub realtime_max_timeout_seconds: u64,
    /// Seconds a request body may stop arriving before the request is refused, and the window
    /// the minimum rate is measured over (30 by default; 0: no limit on reading bodies).
    #[serde(skip_serializing_if = "is_default_body_timeout")]
    pub request_body_timeout_seconds: u64,
    /// The bytes a second a request body must arrive at, on average over every such window of
    /// waiting for it (1024 by default; 0: no minimum).
    #[serde(skip_serializing_if = "is_default_body_rate")]
    pub request_body_min_bytes_per_second: u64,
    /// Seconds a client may take nothing of what is being sent to it before its connection
    /// is closed (60 by default; 0: no limit). A client that reads very slowly (around
    /// 1 KB/s at 60 seconds) can look the same. On Linux only.
    #[serde(skip_serializing_if = "is_default_write_timeout")]
    pub response_write_timeout_seconds: u64,
}

const DEFAULT_WRITE_TIMEOUT: u64 = 60;
const DEFAULT_BODY_TIMEOUT: u64 = 30;
const DEFAULT_BODY_RATE: u64 = 1024;

fn is_default_write_timeout(seconds: &u64) -> bool {
    *seconds == DEFAULT_WRITE_TIMEOUT
}

fn is_default_body_timeout(seconds: &u64) -> bool {
    *seconds == DEFAULT_BODY_TIMEOUT
}

fn is_default_body_rate(rate: &u64) -> bool {
    *rate == DEFAULT_BODY_RATE
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// (settings added in 2.7 are left out of a written file while they are 0, so the file stays
/// one an earlier version reads)
fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND.to_string(),
            sql_console: false,
            sql_console_writes: false,
            sql_console_role: None,
            sql_console_url: None,
            compression: true,
            dev: false,
            metrics_bind: None,
            http_ca_file: None,
            oauth2_allow_hosts: Vec::new(),
            encryption_key: None,
            realtime_max_connections: 0,
            realtime_max_connections_per_ip: 0,
            realtime_idle_timeout_seconds: 0,
            realtime_max_timeout_seconds: 0,
            request_body_timeout_seconds: DEFAULT_BODY_TIMEOUT,
            request_body_min_bytes_per_second: DEFAULT_BODY_RATE,
            response_write_timeout_seconds: DEFAULT_WRITE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    /// PostgreSQL connection URL. When missing, the server starts in setup mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Maximum number of pooled connections.
    pub max_connections: usize,
    /// A direct (or session-mode) connection URL for `LISTEN/NOTIFY`, when `url` points at a
    /// pooler in transaction mode (PgBouncer, say), which can't carry `LISTEN`. Defaults to `url`.
    /// Also used to end the session of a hook transaction that ran out of time, which the pooler
    /// may have no free connection for. Only used for databases on the same server as `url`,
    /// never for a connected project.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen_url: Option<String>,
    /// Seconds after which PostgreSQL ends a statement of slonbase's connections (0: never; 30
    /// by default). It bounds a slow view or a heavy filter that would otherwise hold a pooled
    /// connection; migrations, schema changes, imports, backups, restores and emptying a
    /// collection are exempt (see [`crate::db::NO_STATEMENT_TIMEOUT`]).
    pub statement_timeout: u64,
    /// Extra PEM CA bundle to trust for TLS connections (e.g. a managed provider's CA).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
    /// How many of the `max_connections` are reserved for background jobs while they run
    /// (the API uses them too while none does; see [`crate::connections`]). Not set: 2, or 1
    /// when `max_connections` is below 8. 0: jobs take the API's connections as they come.
    /// Never more than `max_connections` less one. A project reserves 1 of its own, or none
    /// when this is 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_connections: Option<usize>,
    /// Connects to this database instead of the URL's (set for projects, never saved).
    #[serde(skip)]
    pub dbname: Option<String>,
    /// Connects as this role instead of the URL's (projects with a role of their own).
    #[serde(skip)]
    pub user: Option<(String, String)>,
}

impl DatabaseConfig {
    /// How many connections are reserved for background jobs (see `job_connections`).
    pub fn job_reserve(&self) -> usize {
        let wanted = self
            .job_connections
            .unwrap_or(if self.max_connections >= 8 { 2 } else { 1 });
        wanted.min(self.max_connections.saturating_sub(1))
    }

    /// The size of the API's pool: `max_connections` less the reserve.
    pub fn api_connections(&self) -> usize {
        self.max_connections - self.job_reserve()
    }
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: None,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            listen_url: None,
            statement_timeout: DEFAULT_STATEMENT_TIMEOUT,
            ca_file: None,
            job_connections: None,
            dbname: None,
            user: None,
        }
    }
}

/// Values coming from CLI flags or environment variables.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub bind: Option<String>,
    pub metrics_bind: Option<String>,
    pub http_ca_file: Option<PathBuf>,
    pub database_url: Option<String>,
    pub database_listen_url: Option<String>,
    pub max_connections: Option<usize>,
    pub ca_file: Option<PathBuf>,
    pub storage_path: Option<PathBuf>,
    pub backups_path: Option<PathBuf>,
    pub backups_encryption_key: Option<String>,
    pub backups_recipient: Option<String>,
    pub encryption_key: Option<String>,
    pub sql_console: Option<bool>,
    pub sql_console_writes: Option<bool>,
    pub sql_console_role: Option<String>,
    pub sql_console_url: Option<String>,
    pub compression: Option<bool>,
    pub dev: Option<bool>,
    pub hooks_dir: Option<PathBuf>,
    pub hooks_pool_size: Option<usize>,
    pub hooks_watch: Option<bool>,
    pub hooks_timeout: Option<u64>,
    pub hooks_memory: Option<usize>,
    pub migrations_dir: Option<PathBuf>,
    pub automigrate: Option<bool>,
    pub projects_path: Option<PathBuf>,
    /// `security.profile`: `balanced` or `hardened`.
    pub security_profile: Option<String>,
    /// `security.tls_key_exchange`: `hybrid`, `pq_required` or `classical`.
    pub tls_key_exchange: Option<String>,
    /// `security.require_backup_encryption`.
    pub require_backup_encryption: Option<bool>,
    /// `security.password_hash`: `bcrypt` or `argon2id`.
    pub password_hash: Option<String>,
}

/// The result of loading the configuration.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// Where the config file lives (it may not exist yet).
    pub path: PathBuf,
    /// The config as stored in the file, without overrides.
    /// This is what gets written back, so env values are never persisted.
    pub file: Config,
    /// The config the server actually runs with.
    pub effective: Config,
    /// True when the database URL comes from a flag or env var,
    /// so the setup wizard must not ask for (or save) one.
    pub database_url_locked: bool,
    /// True when a flag or an environment variable sets the hook time limit (a 0 is the
    /// operator's choice: no limit).
    pub hook_timeout_overridden: bool,
    /// The same for the hook memory limit.
    pub hook_memory_overridden: bool,
}

/// [`read`], then makes its TLS key exchange the one of the connections made from now on (the
/// database and HTTP). SMTP uses the process's default provider, which is set once: by the
/// first load, by an SMTP send that came first (with the key exchange set at that moment), or
/// by the program embedding slonbase. What SMTP offers and whether it requires STARTTLS follow
/// that provider (see [`crate::tls::smtp_mode`]), and under `pq_required` mail to a server on
/// another machine is refused when that provider offers more than the post-quantum group.
pub fn load(path: &Path, overrides: Overrides) -> Result<Loaded> {
    let loaded = read(path, overrides)?;
    crate::tls::configure(loaded.effective.security.key_exchange());
    crate::passwords::configure(&loaded.effective.security);
    Ok(loaded)
}

/// Reads and checks the configuration, with no effect on the process (see [`load`]).
pub fn read(path: &Path, overrides: Overrides) -> Result<Loaded> {
    let file = match fs::read_to_string(path) {
        Ok(raw) => parse(path, &raw)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    resolve(path, file, overrides)
}

/// The config a file's text gives. An error names the line, without repeating it: the line
/// may hold a password.
fn parse(path: &Path, text: &str) -> Result<Config> {
    toml::from_str::<Config>(text).map_err(|err| {
        let before = text.get(..err.span().map_or(0, |s| s.start)).unwrap_or("");
        let line = before.matches('\n').count() + 1;
        anyhow::anyhow!(
            "invalid config file {}, line {line}: {}",
            path.display(),
            err.message()
        )
    })
}

/// Applies the flags and environment variables to the file's config, and checks the result.
fn resolve(path: &Path, file: Config, mut overrides: Overrides) -> Result<Loaded> {
    let mut effective = file.clone();
    let database_url_locked = overrides.database_url.is_some();
    let hook_timeout_overridden = overrides.hooks_timeout.is_some();
    let hook_memory_overridden = overrides.hooks_memory.is_some();
    apply_security(&mut effective, &mut overrides)?;
    apply(&mut effective, overrides);
    check_settings(&effective)?;
    Ok(Loaded {
        path: path.to_path_buf(),
        file,
        effective,
        database_url_locked,
        hook_timeout_overridden,
        hook_memory_overridden,
    })
}

/// The flags and environment variables of `[security]`, whose values are words to be read.
fn apply_security(effective: &mut Config, overrides: &mut Overrides) -> Result<()> {
    if let Some(profile) = overrides.security_profile.as_deref() {
        effective.security.profile = SecurityProfile::parse(profile).with_context(|| {
            format!("the security profile must be balanced or hardened, not {profile:?}")
        })?;
    }
    if let Some(mode) = overrides.tls_key_exchange.as_deref() {
        effective.security.tls_key_exchange =
            Some(crate::tls::KeyExchange::parse(mode).with_context(|| {
                format!(
                    "the TLS key exchange must be hybrid, pq_required or classical, not {mode:?}"
                )
            })?);
    }
    if let Some(required) = overrides.require_backup_encryption {
        effective.security.require_backup_encryption = Some(required);
    }
    if let Some(algorithm) = overrides.password_hash.as_deref() {
        effective.security.password_hash =
            Some(PasswordHash::parse(algorithm).with_context(|| {
                format!("the password hash must be bcrypt or argon2id, not {algorithm:?}")
            })?);
    }
    Ok(())
}

/// The other flags and environment variables, which are taken as they are.
fn apply(effective: &mut Config, overrides: Overrides) {
    if let Some(bind) = overrides.bind {
        effective.server.bind = bind;
    }
    if let Some(bind) = overrides.metrics_bind {
        effective.server.metrics_bind = Some(bind);
    }
    if let Some(path) = overrides.http_ca_file {
        effective.server.http_ca_file = Some(path);
    }
    if let Some(url) = overrides.database_url {
        effective.database.url = Some(url);
    }
    if let Some(url) = overrides.database_listen_url {
        effective.database.listen_url = Some(url);
    }
    if let Some(max) = overrides.max_connections {
        effective.database.max_connections = max;
    }
    if let Some(ca_file) = overrides.ca_file {
        effective.database.ca_file = Some(ca_file);
    }
    if let Some(path) = overrides.storage_path {
        effective.storage.path = path;
    }
    if let Some(path) = overrides.backups_path {
        effective.backups.path = path;
    }
    if let Some(key) = overrides.backups_encryption_key {
        effective.backups.encryption_key = Some(key);
    }
    if let Some(recipient) = overrides.backups_recipient {
        effective.backups.recipient = Some(recipient);
    }
    if let Some(key) = overrides.encryption_key {
        effective.server.encryption_key = Some(key);
    }
    if let Some(enabled) = overrides.sql_console {
        effective.server.sql_console = enabled;
    }
    if let Some(enabled) = overrides.sql_console_writes {
        effective.server.sql_console_writes = enabled;
    }
    if let Some(role) = overrides.sql_console_role {
        effective.server.sql_console_role = Some(role);
    }
    if let Some(url) = overrides.sql_console_url {
        effective.server.sql_console_url = Some(url);
    }
    if let Some(enabled) = overrides.compression {
        effective.server.compression = enabled;
    }
    if let Some(dev) = overrides.dev {
        effective.server.dev = dev;
    }
    if let Some(dir) = overrides.hooks_dir {
        effective.hooks.dir = dir;
    }
    if let Some(size) = overrides.hooks_pool_size {
        effective.hooks.pool_size = size;
    }
    if let Some(watch) = overrides.hooks_watch {
        effective.hooks.watch = watch;
    }
    if let Some(seconds) = overrides.hooks_timeout {
        effective.hooks.timeout_seconds = seconds;
    }
    if let Some(mb) = overrides.hooks_memory {
        effective.hooks.memory_limit_mb = mb;
    }
    if let Some(dir) = overrides.migrations_dir {
        effective.migrations.dir = dir;
    }
    if let Some(on) = overrides.automigrate {
        effective.migrations.automigrate = on;
    }
    if let Some(path) = overrides.projects_path {
        effective.projects.path = path;
    }
}

/// What the configuration in effect must hold for the server to start.
fn check_settings(effective: &Config) -> Result<()> {
    if let Some(key) = effective.backups.encryption_key.as_deref() {
        crate::backup_crypt::check_key(key)?;
    }
    if let Some(recipient) = effective.backups.recipient.as_deref() {
        crate::backup_crypt::Recipient::parse(recipient).context("backups.recipient")?;
    }
    if let Some(key) = effective.server.encryption_key.as_deref() {
        crate::secrets::check_key(key)?;
    }
    if effective
        .server
        .sql_console_url
        .as_deref()
        .is_some_and(|url| url.trim().is_empty())
    {
        anyhow::bail!("server.sql_console_url must be a PostgreSQL connection URL");
    }
    if let Some(role) = effective.server.sql_console_role.as_deref()
        && (role.is_empty() || role.len() > 63)
    {
        anyhow::bail!(
            "server.sql_console_role must be a PostgreSQL role name (1 to 63 characters)"
        );
    }
    let security = &effective.security;
    for (name, value, range) in [
        ("argon2_memory_mib", security.argon2_memory_mib, 1..=256),
        ("argon2_iterations", security.argon2_iterations, 1..=10),
        ("argon2_parallelism", security.argon2_parallelism, 1..=16),
    ] {
        if let Some(value) = value
            && !range.contains(&value)
        {
            anyhow::bail!(
                "security.{name} must be between {} and {}",
                range.start(),
                range.end()
            );
        }
    }

    // A hash this slonbase writes has to be one it verifies: see `passwords::MAX_WORK_KIB`.
    let (memory_kib, passes, _) = security.argon2_params();
    if u64::from(memory_kib) * u64::from(passes) > crate::passwords::MAX_WORK_KIB {
        anyhow::bail!(
            "security.argon2_memory_mib times security.argon2_iterations must not exceed {} \
             (e.g. 256 MiB for 4 passes)",
            crate::passwords::MAX_WORK_KIB / 1024
        );
    }

    if effective.database.max_connections == 0 {
        anyhow::bail!("database.max_connections must be greater than 0");
    }
    if effective.projects.max_connections == 0 {
        anyhow::bail!("projects.max_connections must be greater than 0");
    }
    Ok(())
}

/// Copies the folders a flag or an environment variable gave this run (`effective` differs from
/// `file` there) into `file`, the config about to be written to `path`, as absolute paths so
/// that the file doesn't depend on the folder a command is run from. A folder that nothing
/// gave stays as it is (a built-in default is relative, and moves with its folder), and so
/// does one that the file `path` already sets, as its owner wrote it.
pub fn keep_paths(file: &mut Config, effective: &Config, path: &Path) {
    let existing = fs::read_to_string(path)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok());
    let set = |section: &str, key: &str| {
        existing
            .as_ref()
            .and_then(|t| t.get(section))
            .and_then(|s| s.get(key))
            .is_some()
    };
    let absolute = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let keep = |section: &str, key: &str, kept: &mut PathBuf, given: &Path| {
        if kept.as_path() != given && !set(section, key) {
            *kept = absolute(given);
        }
    };
    keep(
        "storage",
        "path",
        &mut file.storage.path,
        &effective.storage.path,
    );
    keep(
        "backups",
        "path",
        &mut file.backups.path,
        &effective.backups.path,
    );
    keep("hooks", "dir", &mut file.hooks.dir, &effective.hooks.dir);
    keep(
        "migrations",
        "dir",
        &mut file.migrations.dir,
        &effective.migrations.dir,
    );
    keep(
        "projects",
        "path",
        &mut file.projects.path,
        &effective.projects.path,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `setup` writes an existing file with the writer `config set` uses.
    #[test]
    fn saving_over_a_file_changes_only_what_differs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let written = "# kept\n[server]\nbind = \"127.0.0.1:1\" # why\n\n[database]\n\
                       max_connections = 16\n";
        fs::write(&path, written).unwrap();
        let mut config = read(&path, Overrides::default()).unwrap().file;
        config.database.url = Some("postgres://localhost/app".into());
        save(&path, &config).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{written}url = \"postgres://localhost/app\"\n")
        );
    }

    /// A parse error names the place, not the line's text, which may hold a password.
    #[test]
    fn a_parse_error_does_not_repeat_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[database]\nurl = postgres://u:hunter2@h/db\n").unwrap();
        let error = format!("{:#}", read(&path, Overrides::default()).unwrap_err());
        assert!(error.contains("line 2"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[test]
    fn kept_paths_are_the_given_ones_as_absolute_and_leave_what_the_file_sets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // a file somebody wrote: a bind address and one folder of its own
        fs::write(
            &path,
            "[server]\nbind = \"127.0.0.1:1\"\n\n[storage]\npath = \"mine\"\n",
        )
        .unwrap();
        let loaded = read(
            &path,
            Overrides {
                storage_path: Some("from-flag".into()),
                backups_path: Some("rel/backups".into()),
                hooks_dir: Some(dir.path().join("hooks")),
                ..Default::default()
            },
        )
        .unwrap();
        let mut file = loaded.file.clone();
        keep_paths(&mut file, &loaded.effective, &path);
        // set by the file: as it is, whatever a flag says
        assert_eq!(file.storage.path, PathBuf::from("mine"));
        // given and not set by it: written, as an absolute path
        assert_eq!(
            file.backups.path,
            std::path::absolute("rel/backups").unwrap()
        );
        assert_eq!(file.hooks.dir, dir.path().join("hooks"));
        // not given: the default stays (relative, so that it moves with its folder)
        let defaults = Config::default();
        assert_eq!(file.migrations.dir, defaults.migrations.dir);
        assert_eq!(file.projects.path, defaults.projects.path);
        assert!(!file.migrations.dir.is_absolute());
        // (and with no file, only what was given is written)
        let mut fresh = Config::default();
        keep_paths(&mut fresh, &loaded.effective, &dir.path().join("none.toml"));
        assert!(fresh.storage.path.is_absolute());
        assert_eq!(fresh.migrations.dir, defaults.migrations.dir);
    }

    /// A switch given as `false` (by a flag or the environment) turns off what the file turns
    /// on, and the other way round.
    #[test]
    fn switches_override_the_file_both_ways() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for on in [true, false] {
            fs::write(
                &path,
                format!(
                    "[server]\nsql_console = {on}\nsql_console_writes = {on}\n\
                     compression = {on}\ndev = {on}\n"
                ),
            )
            .unwrap();
            let overrides = Overrides {
                sql_console: Some(!on),
                sql_console_writes: Some(!on),
                compression: Some(!on),
                dev: Some(!on),
                ..Default::default()
            };
            let server = read(&path, overrides).unwrap().effective.server;
            let kept = read(&path, Overrides::default()).unwrap().effective.server;
            for (server, expected) in [(server, !on), (kept, on)] {
                assert_eq!(server.sql_console, expected);
                assert_eq!(server.sql_console_writes, expected);
                assert_eq!(server.compression, expected);
                assert_eq!(server.dev, expected);
            }
        }
    }

    #[test]
    fn missing_file_uses_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = read(&dir.path().join("config.toml"), Overrides::default()).unwrap();
        assert_eq!(loaded.effective, Config::default());
        assert!(!loaded.database_url_locked);
    }

    #[test]
    fn overrides_win_but_are_not_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[server]\nbind = \"0.0.0.0:9000\"\n[database]\nurl = \"postgres://file\"\n",
        )
        .unwrap();

        let loaded = load(
            &path,
            Overrides {
                database_url: Some("postgres://env".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(loaded.effective.server.bind, "0.0.0.0:9000");
        assert_eq!(
            loaded.effective.database.url.as_deref(),
            Some("postgres://env")
        );
        assert_eq!(loaded.file.database.url.as_deref(), Some("postgres://file"));
        assert!(loaded.database_url_locked);
    }

    #[test]
    fn rejects_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[database]\nurll = \"typo\"\n").unwrap();
        assert!(read(&path, Overrides::default()).is_err());
    }

    #[test]
    fn the_job_reserve_is_part_of_max_connections() {
        let with = |max, jobs| DatabaseConfig {
            max_connections: max,
            job_connections: jobs,
            ..Default::default()
        };
        // not set: 2, or 1 for a small pool
        assert_eq!(with(16, None).job_reserve(), 2);
        assert_eq!(with(16, None).api_connections(), 14);
        assert_eq!(with(8, None).job_reserve(), 2);
        assert_eq!(with(7, None).job_reserve(), 1);
        assert_eq!(with(4, None).api_connections(), 3);
        // the API always keeps one
        assert_eq!(with(1, None).job_reserve(), 0);
        assert_eq!(with(2, Some(5)).job_reserve(), 1);
        // 0: none reserved
        assert_eq!(with(16, Some(0)).job_reserve(), 0);
        assert_eq!(with(16, Some(0)).api_connections(), 16);
        assert_eq!(with(16, Some(4)).job_reserve(), 4);
    }

    #[test]
    fn a_written_file_has_no_new_setting_left_at_its_default() {
        // (so an earlier version, which refuses settings it doesn't know, still reads it)
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        save(&path, &Config::default()).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        for key in [
            "timeout_seconds",
            "memory_limit_mb",
            "guard_http",
            "allow_hosts",
            "s3_allow_hosts",
            "oauth2_allow_hosts",
            "realtime_max_connections",
            "realtime_max_connections_per_ip",
            "realtime_idle_timeout_seconds",
            "realtime_max_timeout_seconds",
            "request_body_timeout_seconds",
            "request_body_min_bytes_per_second",
            "response_write_timeout_seconds",
            "db_wait_seconds",
            "files_dir",
            "job_connections",
            "dev",
            "security",
            "profile",
            "tls_key_exchange",
            "require_backup_encryption",
            "password_hash",
            "argon2",
            "recipient",
        ] {
            assert!(!written.contains(key), "{key} in:\n{written}");
        }
        let mut set = Config::default();
        set.database.job_connections = Some(2);
        set.hooks.timeout_seconds = 30;
        save(&path, &set).unwrap();
        assert_eq!(read(&path, Overrides::default()).unwrap().file, set);
    }

    #[test]
    fn security_profile_and_key_exchange() {
        use crate::tls::KeyExchange;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let read = |body: &str, overrides: Overrides| {
            fs::write(&path, body).unwrap();
            read(&path, overrides)
        };
        let key_exchange = |l: Loaded| l.effective.security.key_exchange();
        assert_eq!(
            key_exchange(read("", Overrides::default()).unwrap()),
            KeyExchange::Hybrid
        );
        let hardened = "[security]\nprofile = \"hardened\"\n";
        assert_eq!(
            key_exchange(read(hardened, Overrides::default()).unwrap()),
            KeyExchange::PqRequired
        );
        // a setting wins over the profile, and a flag over the file
        let both = "[security]\nprofile = \"hardened\"\ntls_key_exchange = \"hybrid\"\n";
        assert_eq!(
            key_exchange(read(both, Overrides::default()).unwrap()),
            KeyExchange::Hybrid
        );
        let flag = Overrides {
            tls_key_exchange: Some("classical".into()),
            ..Overrides::default()
        };
        assert_eq!(
            key_exchange(read(hardened, flag).unwrap()),
            KeyExchange::Classical
        );
        assert!(
            read(
                "[security]\ntls_key_exchange = \"quantum\"\n",
                Overrides::default()
            )
            .is_err()
        );
        let bad = Overrides {
            security_profile: Some("paranoid".into()),
            ..Overrides::default()
        };
        assert!(read("", bad).is_err());
    }

    #[test]
    fn security_password_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let read = |body: &str, overrides: Overrides| {
            fs::write(&path, body).unwrap();
            read(&path, overrides)
        };
        let hash = |l: Loaded| l.effective.security.password_hash();
        assert_eq!(
            hash(read("", Overrides::default()).unwrap()),
            PasswordHash::Bcrypt
        );
        let hardened = "[security]\nprofile = \"hardened\"\n";
        assert_eq!(
            hash(read(hardened, Overrides::default()).unwrap()),
            PasswordHash::Argon2id
        );
        // a setting wins over the profile, and a flag over the file
        let both = "[security]\nprofile = \"hardened\"\npassword_hash = \"bcrypt\"\n";
        assert_eq!(
            hash(read(both, Overrides::default()).unwrap()),
            PasswordHash::Bcrypt
        );
        let flag = Overrides {
            password_hash: Some("argon2id".into()),
            ..Overrides::default()
        };
        assert_eq!(hash(read(both, flag).unwrap()), PasswordHash::Argon2id);
        let bad = Overrides {
            password_hash: Some("md5".into()),
            ..Overrides::default()
        };
        assert!(read("", bad).is_err());
        assert!(
            read(
                "[security]\npassword_hash = \"scrypt\"\n",
                Overrides::default()
            )
            .is_err()
        );
        // the cost has to stay in a range a login can afford
        for body in [
            "[security]\nargon2_memory_mib = 0\n",
            "[security]\nargon2_memory_mib = 257\n",
            "[security]\nargon2_iterations = 11\n",
            "[security]\nargon2_parallelism = 17\n",
            // each is allowed alone, but the verifier refuses the product (1 GiB of passes)
            "[security]\nargon2_memory_mib = 256\nargon2_iterations = 5\n",
        ] {
            assert!(read(body, Overrides::default()).is_err(), "{body}");
        }
        let tuned = read(
            "[security]\nargon2_memory_mib = 64\nargon2_iterations = 3\nargon2_parallelism = 2\n",
            Overrides::default(),
        )
        .unwrap();
        assert_eq!(tuned.effective.security.argon2_params(), (64 * 1024, 3, 2));
    }

    #[test]
    fn save_roundtrips_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let mut config = Config::default();
        config.database.url = Some("postgres://u:secret@db/app".into());

        save(&path, &config).unwrap();
        save(&path, &config).unwrap(); // overwriting works too

        let loaded = read(&path, Overrides::default()).unwrap();
        assert_eq!(loaded.file, config);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // no temp files left behind
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }
}
