//! The `slonbase` command line, also available to programs that embed slonbase with
//! their own hooks and routes (see [`crate::Extensions`]).

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use tracing_subscriber::{EnvFilter, Layer};

use crate::Extensions;
use crate::app::{App, Mode};
use crate::config::{self, Overrides};
use crate::{db, server, setup};

mod config_command;

#[derive(Parser)]
#[command(
    name = "slonbase",
    version,
    about = "Your whole backend, built on PostgreSQL",
    // every subcommand's help lists these too: under a heading of their own, so that what the
    // subcommand itself takes comes first and the rest can be skipped
    next_help_heading = "Server options"
)]
struct Cli {
    /// Path to the config file (created by the setup wizard if missing).
    #[arg(
        long,
        global = true,
        env = "SLONBASE_CONFIG",
        default_value = "slonbase.toml"
    )]
    config: PathBuf,

    /// Address to listen on [default: 127.0.0.1:8090].
    #[arg(long, global = true, env = "SLONBASE_BIND")]
    bind: Option<String>,

    /// Address serving Prometheus metrics at /metrics, e.g. 127.0.0.1:9090 (off by default;
    /// not authenticated, so keep it private).
    #[arg(long, global = true, env = "SLONBASE_METRICS_BIND")]
    metrics_bind: Option<String>,

    /// Extra PEM CA bundle to trust for outbound HTTPS: S3 and OAuth2 providers with
    /// private certificates.
    #[arg(long, global = true, env = "SLONBASE_HTTP_CA_FILE")]
    http_ca_file: Option<PathBuf>,

    /// PostgreSQL connection URL.
    #[arg(
        long,
        global = true,
        env = "SLONBASE_DATABASE_URL",
        hide_env_values = true
    )]
    database_url: Option<String>,

    /// PostgreSQL URL for LISTEN/NOTIFY when --database-url points at a pooler in transaction
    /// mode (e.g. PgBouncer): a direct or session-mode connection to the same server.
    #[arg(
        long,
        global = true,
        env = "SLONBASE_DATABASE_LISTEN_URL",
        hide_env_values = true
    )]
    database_listen_url: Option<String>,

    /// Maximum number of pooled database connections [default: 16].
    #[arg(long, global = true, env = "SLONBASE_DATABASE_MAX_CONNECTIONS")]
    database_max_connections: Option<usize>,

    /// How much performance to trade for security: balanced (the default) or hardened.
    #[arg(long, global = true, env = "SLONBASE_SECURITY_PROFILE")]
    security_profile: Option<String>,

    /// Key exchange of the TLS connections out (database, SMTP, S3, OAuth2, webhooks):
    /// hybrid (post-quantum first), pq_required or classical [default: hybrid, or pq_required
    /// with the hardened profile].
    #[arg(long, global = true, env = "SLONBASE_TLS_KEY_EXCHANGE")]
    tls_key_exchange: Option<String>,

    /// Refuse to write a backup that isn't encrypted [default: false, true when hardened].
    #[arg(long, global = true, env = "SLONBASE_REQUIRE_BACKUP_ENCRYPTION")]
    require_backup_encryption: Option<bool>,

    /// How new passwords are hashed: bcrypt (PocketBase's) or argon2id [default: bcrypt,
    /// argon2id when hardened]. Passwords hashed either way keep working.
    #[arg(long, global = true, env = "SLONBASE_PASSWORD_HASH")]
    password_hash: Option<String>,

    /// Extra PEM CA bundle to trust for database TLS connections.
    #[arg(long, global = true, env = "SLONBASE_DATABASE_CA_FILE")]
    database_ca_file: Option<PathBuf>,

    /// Directory for uploaded files [default: slonbase_data/storage].
    #[arg(long, global = true, env = "SLONBASE_STORAGE_PATH")]
    storage_path: Option<PathBuf>,

    /// Directory for backups [default: slonbase_data/backups].
    #[arg(long, global = true, env = "SLONBASE_BACKUPS_PATH")]
    backups_path: Option<PathBuf>,

    /// Encrypt new backups with this passphrase (at least 12 characters), which restoring
    /// them needs. Prefer the env var, which stays out of the process list.
    #[arg(
        long,
        global = true,
        env = "SLONBASE_BACKUPS_ENCRYPTION_KEY",
        hide_env_values = true
    )]
    backups_encryption_key: Option<String>,

    /// Encrypt new backups for an offline key (the `slonbase1…` recipient that
    /// `slonbase backup keygen` prints): only its identity file can decrypt them.
    #[arg(long, global = true, env = "SLONBASE_BACKUPS_RECIPIENT")]
    backups_recipient: Option<String>,

    /// Encrypt the settings and the token signing secret in the database with this key
    /// (32 characters, e.g. from `openssl rand -hex 16`, or longer: up to 1024); every instance
    /// needs the same one.
    /// Prefer the env var, which stays out of the process list.
    #[arg(
        long,
        global = true,
        env = "SLONBASE_ENCRYPTION_KEY",
        hide_env_values = true
    )]
    encryption_key: Option<String>,

    /// Enable the dashboard's SQL console (runs any SQL with the database role's privileges).
    #[arg(
        long,
        global = true,
        env = "SLONBASE_SQL_CONSOLE",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true
    )]
    sql_console: Option<bool>,

    /// Let the SQL console change data (INSERT, UPDATE, DELETE, DDL, scripts); without it, the
    /// console only runs reads, one statement at a time, in read-only transactions.
    #[arg(
        long,
        global = true,
        env = "SLONBASE_SQL_CONSOLE_WRITES",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true
    )]
    sql_console_writes: Option<bool>,

    /// Run the SQL console's statements as this PostgreSQL role (`SET LOCAL ROLE`), e.g. a
    /// role that can only read; slonbase's own role must be a member of it. This guards against
    /// mistakes by the owners who use the console, not against them: a statement can switch
    /// back to slonbase's role (`RESET ROLE`). For that, use `--sql-console-url`.
    #[arg(long, global = true, env = "SLONBASE_SQL_CONSOLE_ROLE")]
    sql_console_role: Option<String>,

    /// Run the SQL console's statements on connections of a PostgreSQL login that has only the
    /// privileges the console should have (a URL like `postgres://console:pw@host/db`). Unlike
    /// `--sql-console-role`, a statement can't switch back to slonbase's own login.
    #[arg(
        long,
        global = true,
        env = "SLONBASE_SQL_CONSOLE_URL",
        hide_env_values = true
    )]
    sql_console_url: Option<String>,

    /// Don't gzip JSON answers (saves their CPU where bandwidth costs nothing).
    #[arg(
        long,
        global = true,
        env = "SLONBASE_NO_COMPRESSION",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true
    )]
    no_compression: Option<bool>,

    /// Development mode (never for production): keeps the type definitions of the hook API
    /// and the collections up to date in types.d.ts, logs the SQL that runs, and tells
    /// superusers the details of errors.
    #[arg(
        long,
        global = true,
        env = "SLONBASE_DEV",
        value_name = "BOOL",
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true
    )]
    dev: Option<bool>,

    /// Directory with JavaScript hooks (`*.pb.js`) [default: slonbase_hooks].
    #[arg(long, global = true, env = "SLONBASE_HOOKS_DIR")]
    hooks_dir: Option<PathBuf>,

    /// Number of JavaScript runtimes for the hooks [default: 10].
    #[arg(long, global = true, env = "SLONBASE_HOOKS_POOL")]
    hooks_pool: Option<usize>,

    /// Restart when the hook files change [default: true].
    #[arg(long, global = true, env = "SLONBASE_HOOKS_WATCH")]
    hooks_watch: Option<bool>,

    /// Seconds a JavaScript handler may run, 0 for no limit [default: 0].
    #[arg(long, global = true, env = "SLONBASE_HOOKS_TIMEOUT")]
    hooks_timeout: Option<u64>,

    /// MB of memory one JavaScript runtime may use, 0 for no limit [default: 0].
    #[arg(long, global = true, env = "SLONBASE_HOOKS_MEMORY")]
    hooks_memory: Option<usize>,

    /// Directory with JavaScript migrations (`*.js`) [default: slonbase_migrations].
    #[arg(long, global = true, env = "SLONBASE_MIGRATIONS_DIR")]
    migrations_dir: Option<PathBuf>,

    /// Write a migration file for every collection change made in the dashboard [default: false].
    #[arg(long, global = true, env = "SLONBASE_AUTOMIGRATE")]
    automigrate: Option<bool>,

    /// Directory for the projects' files, backups and hooks [default: slonbase_data/projects].
    #[arg(long, global = true, env = "SLONBASE_PROJECTS_PATH")]
    projects_path: Option<PathBuf>,

    /// Run `superuser`, `import-pocketbase`, `import-records`, `migrate` or `types` on this project
    /// instead of the main installation.
    #[arg(long, global = true, env = "SLONBASE_PROJECT")]
    project: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum SuperuserAction {
    /// Create a superuser, or set the password of the one with this email.
    Upsert { email: String, password: String },
    /// Set the password of an existing superuser (signs out its sessions).
    Update { email: String, password: String },
    /// Delete a superuser (the last owner can't be deleted).
    Delete { email: String },
    /// Print a one-time password for a superuser, to sign in when emails can't be sent
    /// (for example to pass multi-factor auth). OTPs must be on for _superusers.
    Otp { email: String },
}

#[derive(Subcommand)]
enum MigrateAction {
    /// Apply the pending migrations (the server also does when it starts).
    Up,
    /// Revert the last applied migrations.
    Down {
        /// How many to revert.
        #[arg(default_value_t = 1)]
        count: usize,
    },
    /// Write a new, blank migration file.
    Create {
        /// What the migration does, for its file name (e.g. add_posts).
        name: String,
    },
    /// Write a migration that recreates every collection as it is now.
    Collections,
    /// Forget applied migrations whose files were deleted.
    HistorySync,
    /// List the migration files and whether they're applied.
    List,
}

#[derive(Subcommand)]
enum ProjectAction {
    /// List the projects.
    List,
    /// Create a project: a new database on the same server, with its first superuser.
    Create {
        /// The project's name (2 to 32 lowercase letters, digits and dashes, starting with a letter and
        /// not ending with a dash);
        /// it's served at /p/{name}/.
        name: String,
        /// Email of the project's first superuser.
        #[arg(long, env = "SLONBASE_SUPERUSER_EMAIL")]
        email: String,
        /// Password of the project's first superuser (prefer the env var).
        #[arg(long, env = "SLONBASE_SUPERUSER_PASSWORD", hide_env_values = true)]
        password: String,
        /// Give the project a PostgreSQL role of its own, owning its database (needs CREATEROLE).
        #[arg(long, conflicts_with = "connect")]
        own_role: bool,
        /// Connect an existing database (on any PostgreSQL server) instead of creating one on
        /// the main server, e.g. postgres://user:password@db2.internal:5432/shop. Deleting the
        /// project later leaves that database as it is.
        #[arg(
            long = "connect",
            value_name = "URL",
            env = "SLONBASE_PROJECT_DATABASE_URL",
            hide_env_values = true
        )]
        connect: Option<String>,
    },
    /// Show or set the host names a project is served on, besides /p/{name}/.
    Hosts {
        name: String,
        /// The host names (replacing the current ones), e.g. shop.example.com.
        hosts: Vec<String>,
        /// Remove all host names.
        #[arg(long, conflicts_with = "hosts")]
        clear: bool,
    },
    /// Delete a project: back it up, then drop its database.
    Delete {
        name: String,
        /// The project's name again, to confirm (asked for when missing).
        #[arg(long)]
        confirm: Option<String>,
        /// Don't back the project up first.
        #[arg(long)]
        no_backup: bool,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Start the server (default).
    Serve {
        /// Preset the one-time setup token instead of generating one (min 32 characters).
        #[arg(long, env = "SLONBASE_SETUP_TOKEN", hide_env_values = true)]
        setup_token: Option<String>,
    },
    /// Read and change the server's configuration (the config file).
    Config {
        #[command(subcommand)]
        action: config_command::ConfigAction,
    },
    /// Set up slonbase without the web wizard: initialize the database and
    /// create the first superuser. A --database-url passed here is saved to the config file.
    Setup {
        /// Email of the first superuser.
        #[arg(long, env = "SLONBASE_SUPERUSER_EMAIL")]
        email: String,
        /// Password of the first superuser (prefer the env var to keep it out of shell history).
        #[arg(long, env = "SLONBASE_SUPERUSER_PASSWORD", hide_env_values = true)]
        password: String,
    },
    /// Check that a local server is healthy (exit code 0) - for container health checks.
    Health,
    /// Manage superusers from the command line (with the database of the config).
    Superuser {
        #[command(subcommand)]
        action: SuperuserAction,
    },
    /// Import a PocketBase installation (a pb_data directory or a backup zip): collections,
    /// records with their password hashes, superusers, OAuth2 links, files and settings.
    /// Run it with the server stopped, against a database without those collections.
    ImportPocketbase {
        /// The pb_data directory (with data.db) or a PocketBase backup zip.
        source: std::path::PathBuf,
        /// Don't import PocketBase's settings (SMTP, S3, ...).
        #[arg(long)]
        no_settings: bool,
    },
    /// Load records from a CSV or NDJSON file into a collection, with COPY.
    ImportRecords {
        /// The collection's name.
        collection: String,
        file: PathBuf,
        /// csv or ndjson [default: by the file's extension].
        #[arg(long)]
        format: Option<String>,
        /// Load nothing if any row fails.
        #[arg(long)]
        atomic: bool,
        /// Publish a realtime event for each record.
        #[arg(long)]
        realtime: bool,
    },
    /// Manage projects: further installations, each in its own database (see docs/projects.md).
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Write the type definitions of the hook API and of each collection's records
    /// (types.d.ts), for completion and checks in an editor.
    Types {
        /// Where to write them [default: types.d.ts next to the storage directory].
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Apply, revert or write JavaScript migrations (see docs/migrations.md).
    Migrate {
        #[command(subcommand)]
        action: MigrateAction,
    },
    /// Re-encrypt the settings and the token signing secret, of the main installation and
    /// every project, from the current encryption key (or none) to another one (or none, to
    /// store them unencrypted). Stop every instance first, and start them with the new key.
    Rekey {
        /// The new key (32 characters, or longer: up to 1024); leave it out to remove the encryption.
        #[arg(long, env = "SLONBASE_NEW_ENCRYPTION_KEY", hide_env_values = true)]
        to: Option<String>,
    },
    /// Decrypt an encrypted backup into its zip archive, with the backups encryption key or,
    /// for a backup encrypted for an offline key, its identity file.
    DecryptBackup {
        /// The encrypted backup.
        input: PathBuf,
        /// Where to write the archive.
        output: PathBuf,
        /// The identity file (from `slonbase backup keygen`) of a backup encrypted for an
        /// offline key.
        #[arg(long)]
        identity: Option<PathBuf>,
    },
    /// Offline keys for backups.
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },
}

#[derive(Subcommand, Debug)]
enum BackupAction {
    /// Make an offline key pair: writes the identity file (the secret half, keep it away from
    /// the server) and prints the recipient to set as `backups.recipient`
    /// (`SLONBASE_BACKUPS_RECIPIENT`). New backups are then encrypted for it, and only the
    /// identity file can decrypt them, quantum computers included.
    Keygen {
        /// Where to write the identity file (it must not exist yet).
        #[arg(long, default_value = "slonbase-backup-identity.txt")]
        out: PathBuf,
    },
}

/// Makes the logs include the SQL that runs (development mode), unless `RUST_LOG` is set.
static LOG_SQL: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

/// Runs the command line with the given extensions. Logs go
/// to stderr (filtered with `RUST_LOG`) unless a tracing subscriber is already set.
pub async fn run(extensions: Extensions) -> ExitCode {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter({
                    // (replaceable: development mode, known once the configuration is read,
                    // also logs the SQL that runs, unless RUST_LOG says what to log)
                    let (filter, handle) = tracing_subscriber::reload::Layer::new(
                        EnvFilter::try_from_default_env()
                            .unwrap_or_else(|_| EnvFilter::new("info")),
                    );
                    let _ = LOG_SQL.set(Box::new(move || {
                        if std::env::var_os("RUST_LOG").is_none() {
                            let _ = handle.reload(EnvFilter::new("info,tokio_postgres=debug"));
                        }
                    }));
                    filter
                }),
        )
        // warnings and errors also go to the logs shown in the dashboard
        .with(crate::logs::AppLogsLayer)
        .try_init();

    match run_cli(extensions).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Whether `--config` or `SLONBASE_CONFIG` names the config file, wherever the flag stands.
fn named_config(matches: &clap::ArgMatches) -> bool {
    std::iter::successors(Some(matches), |m| m.subcommand().map(|(_, sub)| sub)).any(|m| {
        !matches!(
            m.value_source("config"),
            None | Some(ValueSource::DefaultValue)
        )
    })
}

async fn run_cli(extensions: Extensions) -> Result<()> {
    let matches = Cli::command().get_matches();
    // global flags can appear before or after the subcommand
    let url_from_flag = std::iter::once(&matches)
        .chain(matches.subcommand().map(|(_, sub)| sub))
        .any(|m| m.value_source("database_url") == Some(ValueSource::CommandLine));
    let config_named = named_config(&matches);
    let cli = Cli::from_arg_matches(&matches)?;

    let overrides = Overrides {
        bind: cli.bind,
        metrics_bind: cli.metrics_bind,
        http_ca_file: cli.http_ca_file,
        database_url: cli.database_url,
        database_listen_url: cli.database_listen_url,
        max_connections: cli.database_max_connections,
        ca_file: cli.database_ca_file,
        storage_path: cli.storage_path,
        backups_path: cli.backups_path,
        backups_encryption_key: cli.backups_encryption_key,
        backups_recipient: cli.backups_recipient,
        encryption_key: cli.encryption_key,
        sql_console: cli.sql_console,
        sql_console_writes: cli.sql_console_writes,
        sql_console_role: cli.sql_console_role,
        sql_console_url: cli.sql_console_url,
        compression: cli.no_compression.map(|off| !off),
        dev: cli.dev,
        hooks_dir: cli.hooks_dir,
        hooks_pool_size: cli.hooks_pool,
        hooks_watch: cli.hooks_watch,
        hooks_timeout: cli.hooks_timeout,
        hooks_memory: cli.hooks_memory,
        migrations_dir: cli.migrations_dir,
        automigrate: cli.automigrate,
        projects_path: cli.projects_path,
        security_profile: cli.security_profile,
        tls_key_exchange: cli.tls_key_exchange,
        require_backup_encryption: cli.require_backup_encryption,
        password_hash: cli.password_hash,
    };

    match cli.command.unwrap_or(Command::Serve { setup_token: None }) {
        Command::Serve { setup_token } => {
            serve(
                config::load(&cli.config, overrides)?,
                setup_token,
                extensions,
            )
            .await
        }
        Command::Config { action } => {
            config_command::run(action, &cli.config, config_named, overrides)
        }
        Command::Health => {
            let loaded = config::load(&cli.config, overrides)?;
            server::check_local_health(&loaded.effective.server.bind).await
        }
        Command::ImportPocketbase {
            source,
            no_settings,
        } => {
            // the operator already has the database: view queries may be created
            let core = offline_core(
                &cli.config,
                Overrides {
                    sql_console: Some(true),
                    ..overrides
                },
                cli.project.as_deref(),
            )
            .await?;
            let report = crate::import_pb::run(&core, &source, !no_settings).await?;
            print!("{report}");
            Ok(())
        }
        Command::ImportRecords {
            collection,
            file,
            format,
            atomic,
            realtime,
        } => {
            let core = offline_core(&cli.config, overrides, cli.project.as_deref()).await?;
            let options = crate::records::bulk::Options {
                format: import_format(format.as_deref(), &file)?,
                atomic,
                realtime,
            };
            import_records(&core, &collection, &file, options).await
        }
        Command::Superuser { action } => {
            let core = offline_core(&cli.config, overrides, cli.project.as_deref()).await?;
            superuser_command(&core, action).await
        }
        Command::Project { action } => {
            let loaded = config::load(&cli.config, overrides)?;
            project_command(loaded, action).await
        }
        Command::Rekey { to } => {
            let loaded = config::load(&cli.config, overrides)?;
            rekey_command(&loaded, to.filter(|k| !k.is_empty())).await
        }
        Command::DecryptBackup {
            input,
            output,
            identity,
        } => {
            let loaded = config::load(&cli.config, overrides)?;
            let passphrase = loaded.effective.backups.encryption_key;
            let identity = match identity {
                Some(path) => {
                    let text = zeroize::Zeroizing::new(
                        std::fs::read_to_string(&path)
                            .with_context(|| format!("reading {}", path.display()))?,
                    );
                    Some(crate::backup_crypt::Identity::parse(&text)?)
                }
                None => None,
            };
            tokio::task::spawn_blocking(move || {
                let keys = crate::backup_crypt::Keys {
                    passphrase: passphrase.as_deref(),
                    identity: identity.as_ref(),
                };
                crate::backup_crypt::decrypt_file(&input, &output, &keys).map_err(|e| match e {
                    crate::backup_crypt::DecryptError::Other(e) => e,
                    crate::backup_crypt::DecryptError::NeedsIdentity => anyhow::anyhow!(
                        "the backup is encrypted for an offline key: pass its identity file \
                         with --identity"
                    ),
                    e => anyhow::anyhow!("{e}"),
                })
            })
            .await??;
            println!("Decrypted the backup.");
            Ok(())
        }
        Command::Backup {
            action: BackupAction::Keygen { out },
        } => backup_keygen(&out),
        #[cfg(feature = "js")]
        Command::Types { out } => {
            let (core, cfg) =
                offline_core_with_config(&cli.config, overrides, cli.project.as_deref()).await?;
            let path = out.unwrap_or_else(|| crate::js::types::default_path(&cfg.storage.path));
            crate::js::types::write(&core.registry(), &path)?;
            println!("Wrote {}", path.display());
            Ok(())
        }
        #[cfg(not(feature = "js"))]
        Command::Types { .. } => anyhow::bail!("This build has no JavaScript hooks."),
        Command::Migrate { action } => {
            let (core, cfg) =
                offline_core_with_config(&cli.config, overrides, cli.project.as_deref()).await?;
            migrate_command(&core, &cfg, action).await
        }
        Command::Setup { email, password } => {
            // a URL given on the command line is meant to be saved,
            // so treat it like one entered in the wizard
            // (SLONBASE_SETUP_DATABASE_URL does the same without putting the password in the
            // process list, which any local user can read; the installer uses it)
            let setup_env_url = std::env::var("SLONBASE_SETUP_DATABASE_URL")
                .ok()
                .filter(|u| !u.trim().is_empty());
            let request_url = if url_from_flag {
                overrides.database_url.clone()
            } else {
                setup_env_url
            };
            let loaded = config::load(
                &cli.config,
                Overrides {
                    database_url: if request_url.is_some() {
                        None
                    } else {
                        overrides.database_url.clone()
                    },
                    ..overrides
                },
            )?;

            let pool = match (&request_url, &loaded.effective.database.url) {
                (Some(_), _) => None,
                (None, Some(url)) => Some(db::connect(url, &loaded.effective.database)?),
                (None, None) => anyhow::bail!(
                    "no database configured: pass --database-url or set SLONBASE_DATABASE_URL"
                ),
            };

            let req = setup::SetupRequest {
                database_url: request_url,
                email,
                password,
            };
            let (_, saved) = setup::perform(pool, &loaded, req)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(saved) = saved {
                println!(
                    "Saved the database configuration to {}",
                    saved.path.display()
                );
            }
            println!("Setup completed. Start the server with `slonbase serve`.");
            Ok(())
        }
    }
}

/// The format of `import-records`: as asked, or else by the file's extension.
fn import_format(
    format: Option<&str>,
    file: &std::path::Path,
) -> Result<crate::records::bulk::Format> {
    use crate::records::bulk::Format;
    let extension = file.extension().and_then(|e| e.to_str());
    match format.or(extension) {
        Some("csv") => Ok(Format::Csv),
        Some("ndjson" | "jsonl") => Ok(Format::Ndjson),
        _ => anyhow::bail!("say the format: --format csv or --format ndjson"),
    }
}

/// `import-records`: prints the report, and fails when a row did.
async fn import_records(
    core: &std::sync::Arc<crate::core::Core>,
    collection: &str,
    file: &std::path::Path,
    options: crate::records::bulk::Options,
) -> Result<()> {
    use tokio::io::AsyncReadExt;
    let registry = core.registry();
    let c = crate::records::api::find_collection(&registry, collection)
        .map_err(|e| anyhow::anyhow!(e.message))?;
    let input = tokio::fs::File::open(file)
        .await
        .with_context(|| format!("failed to open {}", file.display()))?;
    let chunks = futures_util::stream::unfold(Some(input), |input| async move {
        let mut input = input?;
        let mut chunk = vec![0; 64 * 1024];
        match input.read(&mut chunk).await {
            Ok(0) => None,
            Ok(n) => {
                chunk.truncate(n);
                Some((Ok(bytes::Bytes::from(chunk)), Some(input)))
            }
            Err(e) => Some((Err(e), None)),
        }
    });
    futures_util::pin_mut!(chunks);
    let report = crate::records::bulk::import(core, &c, chunks, options)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    for error in &report.errors {
        println!(
            "row {}: {}",
            error.row,
            serde_json::Value::Object(error.data.clone())
        );
    }
    println!("{} imported, {} failed", report.imported, report.failed);
    anyhow::ensure!(report.failed == 0, "some rows weren't imported");
    Ok(())
}

/// The core for a command that works on the database without serving (import, superuser):
/// the main installation's, or a project's.
async fn offline_core(
    config_path: &std::path::Path,
    overrides: Overrides,
    project: Option<&str>,
) -> Result<std::sync::Arc<crate::core::Core>> {
    Ok(offline_core_with_config(config_path, overrides, project)
        .await?
        .0)
}

/// [`offline_core`] with the configuration it runs with.
async fn offline_core_with_config(
    config_path: &std::path::Path,
    overrides: Overrides,
    project: Option<&str>,
) -> Result<(std::sync::Arc<crate::core::Core>, config::Config)> {
    let loaded = config::load(config_path, overrides)?;
    let main = core_for(&loaded.effective).await?;
    let Some(name) = project else {
        return Ok((main, loaded.effective));
    };
    let db = crate::projects::database_of(&main, name)
        .await?
        .ok_or_else(|| anyhow::anyhow!("there's no project named {name:?}"))?;
    let project = crate::projects::project_config(&loaded, name, &db.database, db.role, db.url);
    Ok((core_for(&project.effective).await?, project.effective))
}

#[cfg(feature = "js")]
async fn migrate_command(
    core: &std::sync::Arc<crate::core::Core>,
    cfg: &config::Config,
    action: MigrateAction,
) -> Result<()> {
    use crate::js::migrate;
    let dir = &cfg.migrations.dir;
    match action {
        MigrateAction::Up => {
            let applied = migrate::up(core, dir, &cfg.hooks.dir).await?;
            if applied.is_empty() {
                println!("No pending migrations in {}.", dir.display());
            }
            for name in applied {
                println!("Applied {name}");
            }
        }
        MigrateAction::Down { count } => {
            let reverted = migrate::down(core, dir, &cfg.hooks.dir, count).await?;
            if reverted.is_empty() {
                println!("No applied migrations to revert.");
            }
            for name in reverted {
                println!("Reverted {name}");
            }
        }
        MigrateAction::Create { name } => {
            let path = migrate::write_blank(dir, &name)?;
            println!("Wrote {}", path.display());
        }
        MigrateAction::Collections => {
            let path = migrate::write_snapshot(dir, &core.registry())?;
            // it describes the collections as they are: there's nothing to apply
            let client = core.db().get().await.map_err(db::describe_pool_error)?;
            let file = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            client
                .execute(
                    "INSERT INTO _slonbase.app_migrations (file) VALUES ($1) ON CONFLICT DO NOTHING",
                    &[&file],
                )
                .await?;
            println!("Wrote {} (marked as applied here)", path.display());
        }
        MigrateAction::HistorySync => {
            let removed = migrate::sync_history(core, dir).await?;
            if removed.is_empty() {
                println!("The history matches the files in {}.", dir.display());
            }
            for name in removed {
                println!("Forgot {name}");
            }
        }
        MigrateAction::List => {
            let files = migrate::files(dir)?;
            let applied = migrate::applied(core).await?;
            if files.is_empty() && applied.is_empty() {
                println!("No migrations in {}.", dir.display());
            }
            for (name, _) in &files {
                let state = if applied.contains(name) {
                    "applied"
                } else {
                    "pending"
                };
                println!("{state:<8} {name}");
            }
            for name in applied
                .iter()
                .filter(|a| !files.iter().any(|(n, _)| n == *a))
            {
                println!("{:<8} {name} (the file is missing)", "applied");
            }
        }
    }
    Ok(())
}

#[cfg(not(feature = "js"))]
async fn migrate_command(
    _core: &std::sync::Arc<crate::core::Core>,
    _cfg: &config::Config,
    _action: MigrateAction,
) -> Result<()> {
    anyhow::bail!("this build has no JavaScript engine, which migrations need")
}

/// `slonbase backup keygen`: writes a new identity file (readable by its owner only) and
/// prints its recipient.
fn backup_keygen(out: &std::path::Path) -> Result<()> {
    use std::io::Write;
    let identity = crate::backup_crypt::Identity::generate()?;
    let text = identity.to_file()?;
    let mut file = crate::backup_crypt::create_private(out)
        .with_context(|| format!("writing {} (it must not exist yet)", out.display()))?;
    // a volume without file security (FAT, exFAT) ignores the owner-only descriptor
    #[cfg(windows)]
    if let Err(err) = crate::backup_crypt::require_file_security(&file) {
        drop(file);
        let _ = std::fs::remove_file(out);
        return Err(err).with_context(|| {
            format!(
                "{} is on a volume that can't keep a file private: write the identity to an \
                 NTFS or ReFS volume",
                out.display()
            )
        });
    }
    if let Err(err) = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
    {
        // a partial identity is useless, and would make the next attempt refuse the path
        drop(file);
        if let Err(removing) = std::fs::remove_file(out) {
            anyhow::bail!(
                "writing {} failed ({err}), and so did removing the partial file ({removing}): \
                 delete it before trying again",
                out.display()
            );
        }
        return Err(err).with_context(|| format!("writing {}", out.display()));
    }
    println!(
        "Wrote the identity file {}: move it off this server and keep it safe; \
         restoring the backups encrypted for it needs it.\n\n\
         Set the recipient in the configuration (backups.recipient) or the environment:\n\n\
         SLONBASE_BACKUPS_RECIPIENT={}",
        out.display(),
        identity.recipient()
    );
    Ok(())
}

async fn rekey_command(loaded: &config::Loaded, to: Option<String>) -> Result<()> {
    use crate::secrets::{SecretsKey, check_rekey, open_either, rekey};
    let from = loaded
        .effective
        .server
        .encryption_key
        .as_deref()
        .map(SecretsKey::new)
        .transpose()?;
    let to = to.as_deref().map(SecretsKey::new).transpose()?;
    let (from, to) = (from.as_ref(), to.as_ref());
    let url = loaded.effective.database.url.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "no database configured: run `slonbase setup` first, or pass --database-url"
        )
    })?;
    let pool = db::connect(&url, &loaded.effective.database)?;
    let mut main = pool.get().await.map_err(db::describe_pool_error)?;
    let has_url = main
        .query_opt(
            "SELECT 1 FROM information_schema.columns
             WHERE table_schema = '_slonbase' AND table_name = 'projects' AND column_name = 'url'",
            &[],
        )
        .await?
        .is_some();
    let projects = main
        .query(
            &format!(
                "SELECT name, database, role, role_password, {} FROM _slonbase.projects ORDER BY name",
                if has_url { "url" } else { "NULL::text" }
            ),
            &[],
        )
        .await?;
    let open = |stored: Option<String>, what: &str, project: &str, column: &str| {
        let context = crate::secrets::project_context(project, column);
        stored
            .map(|s| {
                open_either(from, to, |key| {
                    crate::secrets::open_text(&s, key, what, &context)
                })
            })
            .transpose()
    };

    // every database is connected to and its secrets opened before any of them is changed
    const UNCHANGED: &str = "nothing was changed";
    check_rekey(&mut main, from, to)
        .await
        .with_context(|| format!("{UNCHANGED}: the main installation"))?;
    let mut targets = Vec::new();
    for row in &projects {
        let name: String = row.get(0);
        let context = || format!("{UNCHANGED}: project {name}");
        // a deletion that didn't finish can leave the row of a database that is gone
        if row.get::<_, Option<String>>(4).is_none()
            && crate::projects::is_left_by_deletion(&main, &name, &row.get::<_, String>(1))
                .await
                .with_context(context)?
        {
            eprintln!(
                "project {name}: skipped, its deletion didn't finish and its database can't be \
                 used; delete it again"
            );
            continue;
        }
        let role = match (
            row.get::<_, Option<String>>(2),
            open(row.get(3), "project role passwords", &name, "role_password")
                .with_context(context)?,
        ) {
            (Some(role), Some(password)) => Some((role, password)),
            _ => None,
        };
        let url = open(row.get(4), "project database URLs", &name, "url").with_context(context)?;
        let project =
            crate::projects::project_config(loaded, &name, &row.get::<_, String>(1), role, url);
        let url = project
            .effective
            .database
            .url
            .clone()
            .expect("a project has a database");
        let database = project.effective.database;
        // closed again before the next: a server has a limit on connections
        check_at(&url, &database, from, to)
            .await
            .with_context(context)?;
        targets.push((name, url, database));
    }

    let count = targets.len();
    // the projects first: the main installation, where their passwords are read from, last
    let mut changed: Vec<String> = Vec::new();
    let mut left: Vec<String> = targets
        .iter()
        .map(|(name, ..)| format!("project {name}"))
        .chain(["the main installation".into()])
        .collect();
    let failed = |changed: &[String], left: &[String]| {
        format!(
            "the key was changed in: {}; not in: {}. Run the same command again, with the same \
             current key, to finish; don't start slonbase before",
            if changed.is_empty() {
                "nothing".into()
            } else {
                changed.join(", ")
            },
            left.join(", ")
        )
    };
    for (_, url, database) in targets {
        rekey_at(&url, &database, from, to)
            .await
            .with_context(|| failed(&changed, &left))?;
        changed.push(left.remove(0));
    }
    rekey(&mut main, from, to)
        .await
        .with_context(|| failed(&changed, &left))?;
    let projects = match count {
        0 => String::new(),
        1 => " and 1 project".into(),
        n => format!(" and {n} projects"),
    };
    if to.is_some() {
        println!(
            "Encrypted the main installation{projects} with the new key. Start every instance with it."
        );
    } else {
        println!(
            "Decrypted the main installation{projects}. Start every instance without an encryption key."
        );
    }
    Ok(())
}

/// [`secrets::check_rekey`](crate::secrets::check_rekey) on a connection of its own.
async fn check_at(
    url: &str,
    config: &config::DatabaseConfig,
    from: Option<&crate::secrets::SecretsKey>,
    to: Option<&crate::secrets::SecretsKey>,
) -> Result<()> {
    let pool = db::connect(url, config)?;
    let mut client = pool.get().await.map_err(db::describe_pool_error)?;
    let checked = crate::secrets::check_rekey(&mut client, from, to).await;
    drop(client);
    pool.close();
    checked
}

/// [`secrets::rekey`](crate::secrets::rekey) on a connection of its own.
async fn rekey_at(
    url: &str,
    config: &config::DatabaseConfig,
    from: Option<&crate::secrets::SecretsKey>,
    to: Option<&crate::secrets::SecretsKey>,
) -> Result<()> {
    let pool = db::connect(url, config)?;
    let mut client = pool.get().await.map_err(db::describe_pool_error)?;
    let changed = crate::secrets::rekey(&mut client, from, to).await;
    drop(client);
    pool.close();
    changed.map(|_| ())
}

async fn core_for(cfg: &config::Config) -> Result<std::sync::Arc<crate::core::Core>> {
    let url = cfg.database.url.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "no database configured: run `slonbase setup` first, or pass --database-url"
        )
    })?;
    let pool = db::connect(&url, &cfg.database)?;
    crate::migrations::run(&pool).await?;
    crate::core::Core::load(
        pool,
        cfg,
        std::sync::Arc::new(crate::hooks::Hooks::default()),
    )
    .await
}

async fn project_command(loaded: config::Loaded, action: ProjectAction) -> Result<()> {
    let core = core_for(&loaded.effective).await?;
    // the main installation, ready but without starting its projects
    let app = App::new(loaded, None)?;
    app.set_mode(crate::app::Mode::Ready { core: core.clone() });
    let fail = |err: crate::error::ApiError| {
        let mut message = err.message;
        for (field, detail) in &err.data {
            if let Some(detail) = detail["message"].as_str() {
                message.push_str(&format!("\n  {field}: {detail}"));
            }
        }
        anyhow::anyhow!(message)
    };
    match action {
        ProjectAction::List => {
            let client = core.db().get().await.map_err(db::describe_pool_error)?;
            let rows = client
                .query(
                    "SELECT name, database, to_char(created, 'YYYY-MM-DD HH24:MI') FROM _slonbase.projects ORDER BY name",
                    &[],
                )
                .await?;
            if rows.is_empty() {
                println!("No projects yet. Create one with `slonbase project create <name>`.");
            }
            for row in rows {
                let (name, database, created): (String, String, String) =
                    (row.get(0), row.get(1), row.get(2));
                println!("{name:<24} /p/{name}/  database {database}, created {created}");
            }
            Ok(())
        }
        ProjectAction::Create {
            name,
            email,
            password,
            own_role,
            connect,
        } => {
            let project = app
                .projects()
                .create(&name, &email, &password, own_role, connect.as_deref())
                .await
                .map_err(fail)?;
            println!(
                "Created project {name} (database {}{}). Running servers serve it at /p/{name}/.",
                project.database,
                if own_role {
                    ", with a role of its own"
                } else {
                    ""
                }
            );
            Ok(())
        }
        ProjectAction::Hosts { name, hosts, clear } => {
            if hosts.is_empty() && !clear {
                let client = core.db().get().await.map_err(db::describe_pool_error)?;
                let row = client
                    .query_opt(
                        "SELECT hosts FROM _slonbase.projects WHERE name = $1",
                        &[&name],
                    )
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("there's no project named {name:?}"))?;
                let hosts: Vec<String> = row.get(0);
                if hosts.is_empty() {
                    println!("{name} has no host names; it's served at /p/{name}/.");
                }
                for host in hosts {
                    println!("{host}");
                }
                return Ok(());
            }
            let project = app
                .projects()
                .set_hosts(&name, &hosts)
                .await
                .map_err(fail)?;
            if project.hosts.is_empty() {
                println!("{name} has no host names now.");
            } else {
                println!(
                    "{name} is served on {} (and /p/{name}/).",
                    project.hosts.join(", ")
                );
            }
            Ok(())
        }
        ProjectAction::Delete {
            name,
            confirm,
            no_backup,
        } => {
            let confirm = match confirm {
                Some(confirm) => confirm,
                None => {
                    use std::io::Write;
                    print!("This drops the database of project {name}. Type its name to confirm: ");
                    std::io::stdout().flush()?;
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line.trim().to_string()
                }
            };
            if confirm != name {
                anyhow::bail!("the name didn't match, nothing was deleted");
            }
            let deleted = app
                .projects()
                .delete(&name, !no_backup)
                .await
                .map_err(fail)?;
            println!("Deleted project {name}.");
            if let Some(backup) = deleted.backup {
                println!("Backup: {backup}");
            }
            if let Some(files) = deleted.files {
                println!("Files: {files}");
            }
            Ok(())
        }
    }
}

async fn superuser_command(
    core: &std::sync::Arc<crate::core::Core>,
    action: SuperuserAction,
) -> Result<()> {
    use crate::collections::model::SUPERUSERS_COLLECTION_NAME as SUPERUSERS;
    // as sign-in finds an account: whatever case the address is written in
    let find = |email: String| {
        let core = core.clone();
        async move {
            let superusers = core
                .registry()
                .get(SUPERUSERS)
                .cloned()
                .context("the superusers collection is missing")?;
            crate::records::auth_api::find_by_email(&core, &superusers, &email)
                .await
                .map_err(|e| anyhow::anyhow!(e.message))
                .map(|found| found.map(|record| record.id().to_string()))
        }
    };
    let save = |data: serde_json::Map<String, serde_json::Value>| {
        let core = core.clone();
        async move {
            core.save_record(SUPERUSERS, data).await.map_err(|e| {
                let details: Vec<String> = e
                    .data
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", v["message"].as_str().unwrap_or_default()))
                    .collect();
                anyhow::anyhow!("{} {}", e.message, details.join("; "))
            })
        }
    };
    let password_data = |id: Option<&str>, email: &str, password: &str| {
        let mut data = serde_json::Map::new();
        if let Some(id) = id {
            data.insert("id".into(), id.into());
        } else {
            data.insert("email".into(), serde_json::Value::String(email.to_string()));
        }
        data.insert(
            "password".into(),
            serde_json::Value::String(password.to_string()),
        );
        data.insert(
            "passwordConfirm".into(),
            serde_json::Value::String(password.to_string()),
        );
        data
    };
    match action {
        SuperuserAction::Upsert { email, password } => {
            let existing = find(email.clone()).await?;
            save(password_data(existing.as_deref(), &email, &password)).await?;
            println!(
                "{} superuser {email}",
                if existing.is_some() {
                    "Updated"
                } else {
                    "Created"
                }
            );
        }
        SuperuserAction::Update { email, password } => {
            let existing = find(email.clone())
                .await?
                .ok_or_else(|| anyhow::anyhow!("no superuser has the email {email:?}"))?;
            save(password_data(Some(&existing), &email, &password)).await?;
            println!("Updated superuser {email}");
        }
        SuperuserAction::Delete { email } => {
            let id = find(email.clone())
                .await?
                .ok_or_else(|| anyhow::anyhow!("no superuser has the email {email:?}"))?;
            core.delete_record(SUPERUSERS, &id)
                .await
                .map_err(|e| anyhow::anyhow!(e.message))?;
            println!("Deleted superuser {email}");
        }
        SuperuserAction::Otp { email } => {
            let (id, password) = crate::records::otp::issue(core, SUPERUSERS, &email).await?;
            let minutes = core
                .registry()
                .get(SUPERUSERS)
                .and_then(|c| c.auth_options().map(|o| o.otp.duration))
                .unwrap_or(0)
                / 60;
            println!("One-time password for {email}: {password}");
            println!("otpId: {id} (valid for about {minutes} min, single use)");
        }
    }
    Ok(())
}

async fn serve(
    #[allow(unused_mut)] mut loaded: config::Loaded,
    setup_token: Option<String>,
    #[allow(unused_mut)] mut extensions: Extensions,
) -> Result<()> {
    // the hook workers are built here and keep these limits, so a new installation (no
    // database configured yet) gets its default limits before the setup wizard runs
    crate::setup::apply_new_install_hook_limits(&mut loaded);
    // the routes of the program, which changed hook files are checked against
    #[cfg(feature = "js")]
    let routes = extensions.routes.clone();
    #[cfg(feature = "js")]
    crate::js::load(&loaded.effective.hooks, &mut extensions).await?;
    #[cfg(feature = "js")]
    let checked = loaded.clone();
    let bind = loaded.effective.server.bind.clone();
    let metrics_bind = loaded.effective.server.metrics_bind.clone();
    let dev = loaded.effective.server.dev;
    #[cfg(feature = "js")]
    let types_path = crate::js::types::default_path(&loaded.effective.storage.path);
    let app = App::with_extensions(loaded, setup_token, extensions)?;
    if dev {
        if let Some(log_sql) = LOG_SQL.get() {
            log_sql();
        }
        let local = bind
            .rsplit_once(':')
            .map(|(host, _)| host.trim_matches(['[', ']']))
            .is_some_and(|host| {
                host == "localhost"
                    || host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            });
        if local {
            tracing::warn!("development mode is on: not for production");
        } else {
            tracing::error!(
                address = %bind,
                "DEVELOPMENT MODE IS ON AND THE SERVER LISTENS BEYOND THIS MACHINE: errors tell superusers their details and the logs hold the SQL that runs, values included. Turn --dev off for anything but local development."
            );
        }
        // the type definitions follow the collections
        #[cfg(feature = "js")]
        {
            let app = app.clone();
            tokio::spawn(async move {
                let mut written = None;
                loop {
                    if let Ok(core) = app.core() {
                        let generation = core.registry_generation();
                        if written != Some(generation) {
                            match crate::js::types::write(&core.registry(), &types_path) {
                                Ok(wrote) => {
                                    if wrote {
                                        tracing::info!(path = %types_path.display(), "wrote the type definitions");
                                    }
                                    written = Some(generation);
                                }
                                // (tried again: the cause may pass, a full disk or a
                                // directory that can't be written)
                                Err(err) => {
                                    tracing::warn!(error = %format!("{err:#}"), "failed to write the type definitions")
                                }
                            }
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
            });
        }
    }
    let router = server::try_router(app.clone())
        .map_err(|clash| anyhow::anyhow!("failed to add the routes: {clash}"))?;
    std::sync::LazyLock::force(&crate::metrics::STARTED);
    if let Some(metrics_bind) = metrics_bind {
        let listener = tokio::net::TcpListener::bind(&metrics_bind)
            .await
            .with_context(|| format!("failed to listen on {metrics_bind} (metrics)"))?;
        tracing::info!(address = %metrics_bind, "serving metrics at /metrics");
        let metrics = crate::metrics::router(app.clone());
        tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, metrics).await {
                tracing::error!(error = %err, "the metrics server stopped");
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .with_context(|| format!("failed to listen on {bind}"))?;
    // said after the first attempt to reach the database, unless that attempt ended startup with
    // the encryption key error; the task holds the signal, not the app, so that it ends with the
    // app when startup fails
    {
        let mut started = app.started_signal();
        let address = bind.clone();
        tokio::spawn(async move {
            if started.wait_for(|started| *started).await.is_ok() {
                tracing::info!(%address, version = env!("CARGO_PKG_VERSION"), "slonbase listening");
            }
        });
    }

    // the server answers health checks (503) while the database is being prepared;
    // an unrecoverable bootstrap error shuts the server down gracefully
    let (fatal_tx, fatal_rx) = tokio::sync::oneshot::channel::<anyhow::Error>();
    {
        let app = app.clone();
        tokio::spawn(async move {
            match app.bootstrap().await {
                Ok(()) => {
                    if let Mode::Setup(_) = app.mode() {
                        server::announce_setup(&app, &bind);
                    }
                }
                Err(err) => {
                    let _ = fatal_tx.send(err);
                }
            }
        });
    }

    let fatal = std::sync::Arc::new(std::sync::Mutex::new(None));
    let restart = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut signals = server::shutdown_signals();
    // how many signals had arrived when the stop began: one more ends it at once
    let (began, mut beginning) = tokio::sync::watch::channel(None);
    let shutdown = {
        let (fatal, restart, stopping) = (fatal.clone(), restart.clone(), stopping.clone());
        let app = app.clone();
        let mut signals = signals.clone();
        #[cfg(feature = "js")]
        let changed = hooks_changed(checked, routes);
        #[cfg(not(feature = "js"))]
        let changed = std::future::pending::<()>();
        async move {
            tokio::select! {
                Ok(_) = signals.wait_for(|count| *count > 0) => {}
                Ok(err) = fatal_rx => {
                    *fatal.lock().expect("fatal lock") = Some(err);
                }
                _ = changed => {
                    tracing::info!("the hook files changed, restarting");
                    restart.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            // (a server that waits to be set up mustn't start while it stops)
            app.stop_waiting_for_setup();
            // end the realtime streams, so only requests in flight hold up the stop
            if let Ok(core) = app.core() {
                core.realtime.disconnect_all();
            }
            began.send_replace(Some(*signals.borrow()));
            stopping.notify_one();
        }
    };
    let forced = async move {
        let seen = match beginning.wait_for(|seen| seen.is_some()).await {
            Ok(seen) => seen.expect("checked"),
            Err(_) => return std::future::pending().await,
        };
        if signals.wait_for(|count| *count > seen).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(forced);
    let mut now = false;

    let terminating = app.clone();
    // (a client that stops reading is let go of: nothing else can end its connection)
    let limit = app.config().effective.server.response_write_timeout_seconds;
    let listener = axum::serve::ListenerExt::tap_io(listener, move |stream| {
        if limit > 0 {
            limit_unread(stream, std::time::Duration::from_secs(limit));
        }
    });
    let serve = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown);
    tokio::select! {
        result = serve => result.context("server error")?,
        // nor do connections that don't finish in time
        _ = async {
            stopping.notified().await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => {}
        () = &mut forced => now = true,
    }

    let restarting = restart.load(std::sync::atomic::Ordering::SeqCst);
    // no further job is taken, here or in the projects, also when nothing is waited for: one
    // taken now would be cut off, its attempt spent
    let cores = job_cores(&terminating);
    cores
        .iter()
        .for_each(|core| crate::queue::stop_claiming(core));
    // what the jobs and a restore are in the middle of is finished first, here and in the
    // projects: ending the process in the middle of them leaves half of the work done
    // (a second signal ends the wait)
    if !now {
        tokio::select! {
            _ = drain_jobs(&cores) => {}
            () = &mut forced => now = true,
        }
    }
    if now {
        tracing::warn!("stopping now: the running jobs were not waited for");
    }
    if let Ok(core) = terminating.core() {
        crate::hooks::terminate(&core, restarting).await;
    }
    if let Some(err) = fatal.lock().expect("fatal lock").take() {
        return Err(err);
    }
    if restarting {
        return restart_process();
    }
    Ok(())
}

/// Has the kernel close a connection whose peer takes nothing of what was sent for `limit`:
/// a write waits for good otherwise, and nothing above the socket (a stream's time limits, say)
/// runs while it waits. A peer that reads slowly makes room in bursts, so one so slow that no
/// room shows for `limit` (around 1 KB/s at 60 seconds) is closed too. Linux only.
#[cfg(target_os = "linux")]
fn limit_unread(stream: &tokio::net::TcpStream, limit: std::time::Duration) {
    if let Err(err) = socket2::SockRef::from(stream).set_tcp_user_timeout(Some(limit)) {
        tracing::debug!(%err, "failed to limit a connection's writes");
    }
}

#[cfg(not(target_os = "linux"))]
fn limit_unread(_stream: &tokio::net::TcpStream, _limit: std::time::Duration) {}

/// How long a stop or restart waits for the running jobs, and a backup or restore, to finish
/// (after the requests, which have [`SHUTDOWN_GRACE`]). It is longer than what `docker stop`
/// allows by default (10 seconds), because a restore is cut off mid-way otherwise: raise the
/// orchestrator's own limit (`stop_grace_period`, `terminationGracePeriodSeconds`) to match.
/// A job that outlasts it is handled as [`crate::queue::drain`] says; a second signal ends the wait.
const JOBS_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// The cores of the main installation and of its projects, whose jobs a stop ends.
fn job_cores(app: &std::sync::Arc<crate::app::App>) -> Vec<std::sync::Arc<crate::core::Core>> {
    let mut cores = Vec::new();
    if let Ok(core) = app.core() {
        cores.push(core);
    }
    cores.extend(
        app.projects()
            .apps_to_drain()
            .iter()
            .filter_map(|app| app.core().ok()),
    );
    cores
}

/// Stops the job queues of `cores`, and waits for the work that runs, for at most
/// [`JOBS_GRACE`] in all.
async fn drain_jobs(cores: &[std::sync::Arc<crate::core::Core>]) {
    futures_util::future::join_all(
        cores
            .iter()
            .map(|core| crate::queue::drain(core, JOBS_GRACE)),
    )
    .await;
}

/// How long a stop or restart waits for open requests.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolves when the hook files have changed into ones that load (never, when watching is
/// off).
#[cfg(feature = "js")]
async fn hooks_changed(loaded: config::Loaded, routes: axum::Router<std::sync::Arc<App>>) {
    if loaded.effective.hooks.watch {
        let dir = loaded.effective.hooks.dir.clone();
        return crate::js::changed_and_loads(dir, || {
            crate::js::check(&loaded, routes.clone(), None)
        })
        .await;
    }
    std::future::pending::<()>().await
}

/// Replaces the process with a fresh start of the same command.
fn restart_process() -> Result<()> {
    let exe = std::env::current_exe().context("failed to find the executable to restart")?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .exec();
        Err(anyhow::anyhow!(
            "failed to restart {}: {err}",
            exe.display()
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = exe;
        anyhow::bail!("the hook files changed; restart slonbase to load them")
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    fn acl(path: &std::path::Path) -> String {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let listed = std::process::Command::new(
            std::path::Path::new(&system)
                .join("System32")
                .join("icacls.exe"),
        )
        .arg(path)
        .output()
        .unwrap();
        // the listing starts with the path, which may hold `Users` itself
        String::from_utf8_lossy(&listed.stdout).replace(&path.display().to_string(), "")
    }

    /// The file is its owner's only, inheriting nothing, from the moment it is created and
    /// before anything is written to it; while it is being written nothing else can open it.
    #[test]
    fn files_are_created_their_owners_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("backup.identity");
        let created = crate::backup_crypt::create_private(&file).unwrap();
        let competing = std::fs::File::open(&file).unwrap_err();
        // ERROR_SHARING_VIOLATION
        assert_eq!(competing.raw_os_error(), Some(32), "{competing}");
        let acl = acl(&file);
        assert!(acl.contains("OWNER RIGHTS"), "{acl}");
        for other in ["Users", "Everyone", "Administrators", "SYSTEM", "(I)"] {
            assert!(!acl.contains(other), "{other} in {acl}");
        }
        drop(created);
        assert!(crate::backup_crypt::create_private(&file).is_err());
    }

    #[test]
    fn identity_files_are_their_owners_only() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("backup.identity");
        super::backup_keygen(&out).unwrap();
        let acl = acl(&out);
        // nothing inherited from the folder (its owner, SYSTEM, Administrators, ...), only the
        // owner's own entry
        assert!(acl.contains("OWNER RIGHTS"), "{acl}");
        for other in ["Users", "Everyone", "Administrators", "SYSTEM", "(I)"] {
            assert!(!acl.contains(other), "{other} in {acl}");
        }
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn identity_files_are_their_owners_only_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("backup.identity");
        super::backup_keygen(&out).unwrap();
        let mode = std::fs::metadata(&out).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        crate::backup_crypt::Identity::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let first = std::fs::read(&out).unwrap();
        assert!(super::backup_keygen(&out).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), first);
        // nothing but the identity is left in the folder
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["backup.identity"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_work_without_a_value_and_take_false() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(["slonbase"].iter().chain(args)).unwrap();
            [
                cli.sql_console,
                cli.sql_console_writes,
                cli.no_compression,
                cli.dev,
            ]
        };
        let flags = [
            "--sql-console",
            "--sql-console-writes",
            "--no-compression",
            "--dev",
        ];
        assert_eq!(parse(&[&flags[..], &["serve"]].concat()), [Some(true); 4]);
        let off = flags.map(|flag| format!("{flag}=false"));
        assert_eq!(parse(&off.each_ref().map(String::as_str)), [Some(false); 4]);
    }

    /// What the packaged service and compose.yaml allow a stop outlasts what a stop may take.
    #[test]
    fn packaged_stop_limits_outlast_a_stop() {
        let needed = (SHUTDOWN_GRACE + JOBS_GRACE).as_secs();
        for (file, text, setting) in [
            (
                "packaging/slonbase.service",
                include_str!("../packaging/slonbase.service"),
                "TimeoutStopSec=",
            ),
            (
                "compose.yaml",
                include_str!("../compose.yaml"),
                "stop_grace_period: ",
            ),
            (
                "docs/installation.md",
                include_str!("../docs/installation.md"),
                "AppStopMethodConsole ",
            ),
        ] {
            let value: u64 = text
                .split_once(setting)
                .and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|digits| digits.parse().ok())
                .unwrap_or_else(|| panic!("{file} has no {setting}"));
            // (NSSM counts in milliseconds)
            let seconds = if setting.starts_with("App") {
                value / 1000
            } else {
                value
            };
            assert!(
                seconds > needed,
                "{file}: {seconds} s, a stop takes {needed}"
            );
        }
    }

    #[test]
    fn a_subcommands_help_puts_the_server_options_under_their_own_heading() {
        // (the global options reach the subcommands when the command is built)
        let mut command = Cli::command();
        command.build();
        let help = command
            .find_subcommand("project")
            .and_then(|c| c.find_subcommand("create"))
            .expect("project create")
            .clone()
            .render_long_help()
            .to_string();
        let (own, shared) = help
            .split_once("Server options:")
            .unwrap_or_else(|| panic!("no heading in {help}"));
        assert!(
            own.contains("--email <EMAIL>") && own.contains("--own-role"),
            "{help}"
        );
        assert!(!own.contains("--database-url"), "{help}");
        assert!(
            shared.contains("--database-url") && shared.contains("--config"),
            "{help}"
        );
    }
}
