//! `GET /api/system/status` (superusers): the installation's health in one response, for the
//! dashboard's Health page: this instance, the others sharing the database, PostgreSQL, the
//! file storage, backups, recent errors, and checks with what to do about them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::app::App;
use crate::auth::RequestAuth;
use crate::error::ApiError;
use crate::realtime::SyncState;
use crate::storage::Storage;

/// A check: `ok`, `info`, `warn` or `error`, with what it found and where to fix it.
fn check(id: &str, status: &str, title: &str, detail: impl Into<String>, link: &str) -> Value {
    json!({ "id": id, "status": status, "title": title, "detail": detail.into(), "link": link })
}

/// What a connection to this installation's database negotiates (see `db::tls_probe`): the
/// group, `Some(None)` when it isn't TLS, `None` when that couldn't be found out.
type DatabaseTls = Option<Option<rustls::NamedGroup>>;

/// The key exchange of the TLS connections out, and what each kind negotiated.
fn tls_status(database: DatabaseTls) -> Value {
    use crate::tls::{Peer, group_name, negotiated};
    let group = |peer| negotiated(peer).map(group_name);
    json!({
        "keyExchange": crate::tls::mode().as_str(),
        "database": database.flatten().map(group_name),
        "http": group(Peer::Http),
        "smtp": group(Peer::Smtp),
    })
}

/// Whether the database connection is post-quantum, or a warning when it crosses the network
/// without TLS; nothing for one that stays on this machine without it (a Unix socket, say).
fn tls_check(database: DatabaseTls, local: bool) -> Option<Value> {
    use crate::tls::{KeyExchange, group_name, is_post_quantum};
    let Some(group) = database? else {
        return (!local).then(|| {
            check(
                "tls",
                "warn",
                "The database connection isn't encrypted",
                format!("PostgreSQL is on another machine, and the connection to it doesn't use TLS: anyone on the network between them can read and change the data. Turn on ssl in PostgreSQL. {PROBE_NOTE}"),
                "",
            )
        });
    };
    let mut found = if is_post_quantum(group) {
        check(
            "tls",
            "ok",
            "Post-quantum database connection",
            format!(
                "The connection to PostgreSQL uses {}, so a recording of it can't be decrypted later by a quantum computer.",
                group_name(group)
            ),
            "",
        )
    } else if crate::tls::mode() == KeyExchange::Classical {
        check(
            "tls",
            "info",
            "Classical database connection",
            format!(
                "The connection to PostgreSQL uses {}: security.tls_key_exchange is classical. Set it to hybrid to use post-quantum key exchange where PostgreSQL offers it.",
                group_name(group)
            ),
            "",
        )
    } else {
        check(
            "tls",
            "info",
            "The database doesn't offer post-quantum TLS",
            format!(
                "slonbase offered X25519MLKEM768, and PostgreSQL chose {}. PostgreSQL 18 built with OpenSSL 3.5 or later offers it when ssl_groups lists it first (ssl_groups = 'X25519MLKEM768:X25519:prime256v1').",
                group_name(group)
            ),
            "",
        )
    };
    // a probe, not a guarantee about every pooled connection
    found["detail"] = format!(
        "{} {PROBE_NOTE}",
        found["detail"].as_str().unwrap_or_default()
    )
    .into();
    Some(found)
}

/// What every database TLS check found out comes from: one test connection, which may since
/// have changed (a server that stopped or started offering TLS).
const PROBE_NOTE: &str = "Health checks this with a test connection of its own, made at most a minute ago, not each pooled connection, so a server that changed since may differ. With sslmode=prefer a connection falls back to plain text when the server doesn't offer TLS: set sslmode=require in the database URL to rule that out.";

/// This process's resident memory, from `/proc` (Linux), in bytes.
pub(crate) fn memory() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

/// The machine's name (a container's id, a pod's name), what tells instances apart on Health.
pub(crate) fn host_name() -> Option<String> {
    // (an empty or blank value, as a container may set, moves on to the next source)
    let clean = |name: String| {
        Some(name.trim().chars().take(100).collect::<String>()).filter(|n| !n.is_empty())
    };
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok().and_then(clean))
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .and_then(clean)
        })
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .and_then(clean)
        })
}

/// How long the log's figures are kept: every open tab asks for the status, and the two reads
/// cover a day of log entries.
const LOG_FIGURES_KEPT: Duration = Duration::from_secs(10);

/// What the status says from the log of the last 24 hours.
#[derive(Clone)]
struct LogCounts {
    errors: i64,
    warnings: i64,
    requests_per_hour: Vec<i64>,
}

/// A read of the [`LogCounts`], as it ended.
struct Read {
    started: Instant,
    finished: Instant,
    counts: Result<LogCounts, ApiError>,
}

impl Read {
    /// Whether this answers a request that arrived at `arrived`: a read that ended while the
    /// request waited, failed ones included, or a recent one. A `fresh` request takes only a
    /// read that began after it asked.
    fn answers(&self, arrived: Instant, fresh: bool) -> bool {
        if fresh {
            return self.started >= arrived;
        }
        self.finished >= arrived
            || (self.counts.is_ok() && self.finished.elapsed() < LOG_FIGURES_KEPT)
    }
}

/// The last read of the [`LogCounts`]. The lock is held while they are read, so that those who
/// ask meanwhile get that answer instead of reading the log too.
#[derive(Default)]
pub(crate) struct LogFigures(tokio::sync::Mutex<Option<Read>>);

impl LogFigures {
    async fn get<R>(&self, fresh: bool, read: impl FnOnce() -> R) -> Result<LogCounts, ApiError>
    where
        R: Future<Output = Result<LogCounts, ApiError>>,
    {
        let arrived = Instant::now();
        let mut last = self.0.lock().await;
        if let Some(last) = last.as_ref().filter(|last| last.answers(arrived, fresh)) {
            return last.counts.clone();
        }
        let started = Instant::now();
        let counts = read().await;
        *last = Some(Read {
            started,
            finished: Instant::now(),
            counts: counts.clone(),
        });
        counts
    }

    /// The log was emptied.
    pub(crate) async fn clear(&self) {
        *self.0.lock().await = None;
    }
}

impl LogCounts {
    async fn read(client: &deadpool_postgres::Object) -> Result<Self, ApiError> {
        let logs = client
        .query_one(
            "SELECT
                    -- errors that need looking at: a request that failed on the server (5xx), or an
                    -- error outside requests (hooks, crons, mail). A 401 or 403 is logged at the
                    -- error level too (PocketBase's format), but it's the client's, not the server's.
                    count(*) FILTER (WHERE level >= 8 AND (data->>'type' IS DISTINCT FROM 'request'
                                                          OR CASE WHEN data->>'status' ~ '^[0-9]{1,9}$'
                                                               THEN (data->>'status')::int >= 500 END)),
                    count(*) FILTER (WHERE level >= 4 AND level < 8)
             FROM _slonbase.logs WHERE created > now() - interval '24 hours'",
            &[],
        )
        .await?;
        let (errors, warnings): (i64, i64) = (logs.get(0), logs.get(1));
        // requests are the ones the server answered, not the dashboard's own calls to show
        // itself; the total is the sum of the hours, read once, so the two always agree
        let requests_per_hour = crate::logs::counted_requests_by_period(client, 3600, 24)
            .await
            .map_err(ApiError::internal)?;
        Ok(Self {
            errors,
            warnings,
            requests_per_hour,
        })
    }
}

pub async fn status(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    auth: RequestAuth,
) -> Result<Json<Value>, ApiError> {
    let core = app.core()?;
    auth.require_superuser()?;
    let settings = core.settings();
    let mut checks = Vec::new();

    // the database: a round trip, its version and size, the pool
    let client = core.db().get().await?;
    // the round trip of a query on a connection in hand: waiting for a free one is not part of
    // it (the pool's own figures, and its check, say that)
    let started = Instant::now();
    client.simple_query("SELECT 1").await?;
    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
    let row = client
        .query_one(
            "SELECT current_setting('server_version'), pg_database_size(current_database()),
                    current_database(),
                    (SELECT COALESCE(max(version), 0) FROM _slonbase.migrations),
                    (SELECT count(*) FROM _slonbase.app_migrations)",
            &[],
        )
        .await?;
    let (pg_version, db_size, db_name, migration, app_migrations): (String, i64, String, i32, i64) =
        (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
    // every instance that reported in the last ten minutes (the heartbeat is every 20 seconds, a
    // row is deleted after ten): `live` when it reported in the last minute, the age as the
    // database's clock sees it (a browser's clock may differ from the server's)
    let instances: Vec<Value> = client
        .query(
            "SELECT id, extract(epoch FROM now() - seen)::float8, info
             FROM _slonbase.instances WHERE seen > now() - interval '10 minutes' ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|r| {
            let id: String = r.get(0);
            let age: f64 = r.get(1);
            let mut instance = json!({
                "id": id,
                "ageSeconds": age.max(0.0).round() as i64,
                "live": age < 60.0,
                "current": id == core.realtime.instance_id(),
            });
            if let (Some(map), Value::Object(info)) =
                (instance.as_object_mut(), r.get::<_, Value>(2))
            {
                map.extend(info);
            }
            instance
        })
        .collect();
    let live_instances = instances.iter().filter(|i| i["live"] == true).count();
    // every client of the server, not only this instance's: what the server's limit is spent on
    let connections = client
        .query_one(
            "SELECT count(*) FILTER (WHERE backend_type = 'client backend')::int8,
                    (current_setting('max_connections')::int - current_setting('superuser_reserved_connections')::int)::int8,
                    (SELECT rolsuper FROM pg_roles WHERE rolname = current_user)
             FROM pg_stat_activity",
            &[],
        )
        .await?;
    let (connections_used, connections_max): (i64, i64) = (connections.get(0), connections.get(1));
    let role_is_superuser = connections.get::<_, Option<bool>>(2).unwrap_or(false);
    drop(client);
    // (after the connection is given back: a request that waits for another's read holds none)
    let fresh = query
        .get("fresh")
        .is_some_and(|v| crate::picker::go_parse_bool(v));
    let LogCounts {
        errors,
        warnings,
        requests_per_hour,
    } = core
        .log_figures
        .get(fresh, || async {
            let client = core.db().get().await?;
            LogCounts::read(&client).await
        })
        .await?;
    let requests: i64 = requests_per_hour.iter().sum();
    let pool = core.db().status();
    let in_use = pool.size.saturating_sub(pool.available);

    checks.push(if latency_ms > 100.0 {
        check(
            "database",
            "warn",
            "The database is slow to answer",
            format!("A round trip took {latency_ms:.0} ms. Is PostgreSQL far away, or busy?"),
            "",
        )
    } else {
        check(
            "database",
            "ok",
            "Database",
            format!(
                "PostgreSQL {} answers in {latency_ms:.1} ms",
                pg_version.split(' ').next().unwrap_or_default()
            ),
            "",
        )
    });
    // a connection of this process's own, so what's between (a pooler) doesn't change it
    let database = app.config().effective.database.clone();
    let url = database.url.clone().unwrap_or_default();
    let database_tls = crate::db::tls_probe(&url, &database).await.ok();
    if let Some(check) = tls_check(database_tls, crate::db::is_local(&url)) {
        checks.push(check);
    }
    let logs_off = core.settings().logs.max_days == 0;
    if logs_off {
        checks.push(check(
            "logging",
            "warn",
            "Request logging is off",
            "Requests aren't logged, so the overview and the logs show nothing about traffic. Turn it on by keeping logs for at least a day.",
            "#/settings/logs",
        ));
    }
    // what the request figures leave out, when the settings say so
    let log_settings = core.settings().logs.clone();
    let mut partial = Vec::new();
    if log_settings.min_level > 0 {
        partial.push(
            "only requests that failed or were slow are kept (the minimum level is above info)",
        );
    }
    if !log_settings.exclude_paths.is_empty() {
        partial.push("requests to the paths Settings → Logs leaves out are not kept");
    }
    let partial = if logs_off {
        String::new()
    } else {
        partial.join("; ")
    };
    if !partial.is_empty() {
        checks.push(check(
            "logging-partial",
            "info",
            "Not every request is counted",
            format!("The request figures count what is logged: {partial}."),
            "#/settings/logs",
        ));
    }
    let dropped = core.logs.dropped();
    if dropped > 0 {
        checks.push(check(
            "logging-dropped",
            "warn",
            "Some log entries were dropped",
            format!("{dropped} log entries were dropped since this instance started, because they came faster than the database took them, so the request and error figures may be incomplete. Check that the database is not slow or down."),
            "#/health",
        ));
    }
    if pool.waiting > 0 {
        checks.push(check(
            "pool",
            "warn",
            "Requests are waiting for a database connection",
            format!(
                "{} waiting, all {} connections in use. {}, or check for slow queries; heavy batch writes can fill the pool, so keep bulk-import workers below its size.",
                pool.waiting,
                pool.max_size,
                if app.project().is_some() {
                    "Raise projects.max_connections"
                } else {
                    "Raise --database-max-connections"
                }
            ),
            "#/logs",
        ));
    }

    // storage and instances
    let storage = core.storage();
    let local_files = matches!(storage.as_ref(), Storage::Local(_));
    if let Storage::Unavailable(message) = storage.as_ref() {
        checks.push(check(
            "storage",
            "error",
            "File storage is unavailable",
            message.clone(),
            "#/settings/storage",
        ));
    }
    if live_instances > 1 && local_files {
        checks.push(check(
            "shared-storage",
            "warn",
            "Several instances store files locally",
            format!(
                "{live_instances} instances share this database. Unless they share the storage directory, a file uploaded through one isn't found by the others: use S3."
            ),
            "#/settings/storage",
        ));
    }

    // do the instances hear each other (the live ones that say they don't, besides this one)
    let deaf_peers: Vec<&Value> = instances
        .iter()
        .filter(|i| i["live"] == true && i["current"] == false && i["sync"] == "broken")
        .collect();
    match core.realtime.sync_state() {
        SyncState::Broken if core.realtime.disconnected() => checks.push(check(
            "sync",
            "error",
            "This instance can't listen for changes",
            "The connection that listens for PostgreSQL's notifications isn't open, so changes made through other instances don't arrive and realtime events may be late; scheduled jobs and cleanups still run. Check database.listen_url (--database-listen-url, SLONBASE_DATABASE_LISTEN_URL) if it is set, the database's connection limit and the logs.",
            "",
        )),
        SyncState::Broken => checks.push(check(
            "sync",
            "error",
            "Changes made elsewhere aren't reaching this instance",
            "This instance sent itself a notification through PostgreSQL and didn't get it back, so schema changes, settings, realtime events and rate limits from other instances don't arrive (and its own don't reach them). The usual cause is a connection pooler (PgBouncer) in transaction mode between slonbase and PostgreSQL, which can't carry LISTEN: set database.listen_url (--database-listen-url, SLONBASE_DATABASE_LISTEN_URL) to a direct or session-mode connection to the same server. See the scaling guide.",
            "",
        )),
        SyncState::Working if live_instances > 1 && deaf_peers.is_empty() => checks.push(check(
            "sync",
            "ok",
            "Instances stay in step",
            format!("{live_instances} instances share this database and hear each other's changes"),
            "",
        )),
        _ => {}
    }
    // an instance that reports, with its heartbeat, that it doesn't get the others' changes
    for other in deaf_peers {
        let name = other["host"]
            .as_str()
            .unwrap_or_else(|| other["id"].as_str().unwrap_or("?"));
        checks.push(check(
            "sync-other",
            "error",
            "Another instance isn't receiving changes",
            format!("The instance {name} sent itself a notification through PostgreSQL and didn't get it back, so it misses schema changes, settings and realtime events from the others. Look at its own Health page: the usual cause is a connection pooler in transaction mode, fixed with database.listen_url (see the scaling guide)."),
            "",
        ));
    }
    // the server's connection limit, which every instance and every project spends from
    if connections_max > 0 {
        let share = connections_used as f64 / connections_max as f64;
        if share >= 0.8 {
            checks.push(check(
                "connections",
                if share >= 0.95 { "error" } else { "warn" },
                "PostgreSQL is close to its connection limit",
                format!(
                    "{connections_used} of {connections_max} connections to this server are in use. Each slonbase instance keeps up to {} (a pool of {} plus 2 for notifications), and every project adds its own, so several instances multiply that. Raise PostgreSQL's max_connections, lower --database-max-connections and projects.max_connections, or put a pooler in front (see the scaling guide).",
                    pool.max_size + 2,
                    pool.max_size
                ),
                "",
            ));
        }
    }

    // backups
    let backup_storage = crate::backups::storage(&core);
    let backups_in_s3 = matches!(backup_storage, Storage::S3(_));
    let mut backups: Vec<(String, u64, String)> = backup_storage
        .list_root()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|(key, _, _)| crate::backups::valid_name(key))
        .collect();
    backups.sort_by(|a, b| b.2.cmp(&a.2));
    let last = backups.first();
    let encrypted = core.backup_sealer.is_some();
    match last {
        None => checks.push(check(
            "backups",
            "warn",
            "No backups yet",
            if settings.backups.cron.trim().is_empty() {
                "Create one, and schedule them so there's always a recent one."
            } else {
                "The schedule hasn't made one yet."
            },
            "#/settings/backups",
        )),
        Some((_, _, modified)) => {
            let age = chrono::DateTime::parse_from_rfc3339(modified)
                .or_else(|_| {
                    chrono::DateTime::parse_from_str(
                        &format!("{modified} +0000"),
                        "%Y-%m-%d %H:%M:%S%.fZ %z",
                    )
                })
                .map(|t| chrono::Utc::now().signed_duration_since(t));
            match age {
                Ok(age) if age.num_days() >= 7 => checks.push(check(
                    "backups",
                    "warn",
                    "The last backup is old",
                    format!(
                        "It's {} days old. Schedule backups so there's always a recent one.",
                        age.num_days()
                    ),
                    "#/settings/backups",
                )),
                _ => checks.push(check(
                    "backups",
                    "ok",
                    "Backups",
                    "A recent backup exists",
                    "#/settings/backups",
                )),
            }
        }
    }
    if settings.backups.cron.trim().is_empty() {
        checks.push(check(
            "backup-schedule",
            "info",
            "Backups aren't scheduled",
            "Automatic backups (e.g. every night) keep a recent copy without anyone thinking of it.",
            "#/settings/backups",
        ));
    }
    if !backups_in_s3 && last.is_some() {
        checks.push(check(
            "backup-place",
            "info",
            "Backups are on this server",
            "A copy elsewhere (an S3 bucket) survives losing the server.",
            "#/settings/backups",
        ));
    }
    // settings that are allowed, and need something more to be safe
    let stored = crate::warnings::stored(&core);
    for warning in crate::warnings::collect(&core).iter().chain(stored.iter()) {
        checks.push(check(
            &format!("config-{}-{}", warning.code, warning.subject),
            "warn",
            warning.title,
            warning.message.clone(),
            warning.link,
        ));
    }
    // when encryption is required, the configuration warning above already says so
    if !encrypted && !core.backup_encryption_required {
        checks.push(check(
            "backup-encryption",
            "info",
            "Backups aren't encrypted",
            "Encrypt them for an offline key (slonbase backup keygen, then \
             SLONBASE_BACKUPS_RECIPIENT), so neither a leaked copy nor this server reveals them, \
             or with a passphrase (SLONBASE_BACKUPS_ENCRYPTION_KEY).",
            "",
        ));
    }

    // settings that matter in production
    if !settings.smtp.enabled {
        checks.push(check(
            "smtp",
            "warn",
            "Emails aren't sent",
            "SMTP is off, so verification, password reset and OTP emails are only written to the logs.",
            "#/settings/mail",
        ));
    }
    let app_url = settings.meta.app_url.trim();
    if app_url.contains("localhost") || app_url.contains("127.0.0.1") {
        checks.push(check(
            "app-url",
            "warn",
            "The application URL is a local address",
            format!("Links in emails point to {app_url}. Set the URL people use."),
            "#/settings/general",
        ));
    }
    if !settings.rate_limits.enabled {
        checks.push(check(
            "rate-limits",
            "warn",
            "Rate limits are off",
            "Nothing slows down password guessing or floods of requests.",
            "#/settings/security",
        ));
    }
    if settings.rate_limits.enabled {
        if let Some(ago) = core.rate_limiter.degraded_for() {
            checks.push(check(
                "rate-limits-degraded",
                "warn",
                "The shared rate limits failed recently",
                format!(
                    "{} minute(s) ago this instance couldn't count requests in the database, so it counted its share of each limit in memory. The limits still hold in total; check the database and the logs.",
                    ago / 60
                ),
                "#/logs",
            ));
        }
    }
    // automations started by record changes: the dispatcher keeps up, or says so
    if settings
        .cron_jobs
        .iter()
        .any(|j| j.enabled && j.trigger.is_record())
    {
        match crate::events::behind(&core).await {
            Ok(0) => {}
            Ok(waiting) => checks.push(check(
                "automations-behind",
                "warn",
                "Record changes are waiting to start automations",
                format!(
                    "{waiting} change(s) made more than a minute ago have not been turned into runs yet. Check the database connections and the logs; changes wait for up to a day."
                ),
                "#/automations",
            )),
            Err(err) => {
                tracing::debug!(error = %format!("{err:#}"), "failed to read how far automations are behind")
            }
        }
    }
    if settings.security.login_lockout.attempts == 0 {
        checks.push(check(
            "login-lockout",
            "warn",
            "The sign-in lockout is off",
            "Rate limits count requests per address, not per account. Turn the lockout on so an account can't be guessed at from one address.",
            "#/settings/security",
        ));
    }
    if app_url.starts_with("http://")
        && !(app_url.contains("localhost") || app_url.contains("127.0.0.1"))
    {
        checks.push(check(
            "app-url-https",
            "warn",
            "The application URL isn't https",
            format!("Sign-ins and tokens travel to {app_url} unencrypted. Serve slonbase behind TLS and set an https URL."),
            "#/settings/general",
        ));
    }
    if role_is_superuser {
        checks.push(check(
            "database-role",
            "warn",
            "slonbase connects as a PostgreSQL superuser",
            "A superuser can do anything on the server: read other databases, run programs. Connect with a role that owns slonbase's database instead (see the production guide).",
            "",
        ));
    }
    if core.sql_console {
        checks.push(check(
            "sql-console",
            "info",
            "The SQL console is on",
            "Superusers can run any SQL with the database role's privileges.",
            "#/sql",
        ));
    }
    if errors > 0 {
        checks.push(check(
            "errors",
            "warn",
            "Errors in the last 24 hours",
            format!("{errors} logged errors: server errors (5xx) or errors in hooks, crons or mail."),
            // level >= 8 && (data.type != 'request' || data.status >= 500)
            "#/logs?filter=level%20%3E%3D%208%20%26%26%20(data.type%20!%3D%20'request'%20%7C%7C%20data.status%20%3E%3D%20500)",
        ));
    }

    let started = *crate::metrics::STARTED;
    let uptime = std::time::SystemTime::now()
        .duration_since(started)
        .unwrap_or_default()
        .as_secs();
    let started_at: chrono::DateTime<chrono::Utc> = started.into();
    Ok(Json(json!({
        "logging": { "enabled": !logs_off, "partial": partial, "dropped": dropped },
        "version": env!("CARGO_PKG_VERSION"),
        "startedAt": crate::datetime::format(&started_at),
        "uptimeSeconds": uptime,
        "instance": {
            "id": core.realtime.instance_id(),
            "memoryBytes": memory(),
            "realtimeClients": core.realtime.client_count(),
            "realtimeEvents": crate::metrics::METRICS.realtime_events.load(std::sync::atomic::Ordering::Relaxed),
        },
        "instances": instances,
        "database": {
            "version": pg_version,
            "name": db_name,
            "sizeBytes": db_size,
            "latencyMs": (latency_ms * 10.0).round() / 10.0,
            "migration": migration,
            "appMigrations": app_migrations,
            "pool": { "size": pool.size, "inUse": in_use, "idle": pool.available, "max": pool.max_size, "waiting": pool.waiting },
        },
        "tls": tls_status(database_tls),
        "storage": { "kind": if local_files { "local" } else { "s3" }, "description": storage.describe() },
        "backups": {
            "count": backups.len(),
            "last": last.map(|(key, size, modified)| json!({ "key": key, "size": size, "modified": modified })),
            "encrypted": encrypted,
            "encryption": match core.backup_sealer {
                Some(crate::backup_crypt::Sealer::Recipient(_)) => "recipient",
                Some(crate::backup_crypt::Sealer::Passphrase(_)) => "passphrase",
                None => "none",
            },
            "schedule": settings.backups.cron,
            "inS3": backups_in_s3,
        },
        "logs": { "requests24h": requests, "requestsPerHour": requests_per_hour, "errors24h": errors, "warnings24h": warnings },
        "checks": checks,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_without_tls_is_flagged_only_across_the_network() {
        let id = |c: Option<Value>| c.map(|c| c["status"].as_str().unwrap().to_string());
        // plain text to another machine: a warning
        assert_eq!(id(tls_check(Some(None), false)).as_deref(), Some("warn"));
        // plain text on this machine, or not found out: nothing
        assert_eq!(id(tls_check(Some(None), true)), None);
        assert_eq!(id(tls_check(None, false)), None);
        assert_eq!(
            id(tls_check(
                Some(Some(rustls::NamedGroup::X25519MLKEM768)),
                false
            ))
            .as_deref(),
            Some("ok")
        );
        // what's found, with TLS or without, is labelled as a probe of one connection
        for group in [
            Some(rustls::NamedGroup::X25519MLKEM768),
            Some(rustls::NamedGroup::X25519),
            None,
        ] {
            let found = tls_check(Some(group), false).unwrap();
            assert!(
                found["detail"].as_str().unwrap().ends_with(PROBE_NOTE),
                "{found}"
            );
        }
    }
}

#[cfg(test)]
mod log_figures_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::StatusCode;

    use super::*;

    /// A read that takes `took` and says how many reads there were so far, or fails.
    async fn read(reads: &AtomicUsize, took: Duration, fails: bool) -> Result<LogCounts, ApiError> {
        let errors = reads.fetch_add(1, Ordering::SeqCst) as i64 + 1;
        tokio::time::sleep(took).await;
        if fails {
            return Err(ApiError::internal(anyhow::anyhow!("timed out")));
        }
        Ok(LogCounts {
            errors,
            warnings: 0,
            requests_per_hour: Vec::new(),
        })
    }

    async fn three(
        figures: &LogFigures,
        reads: &AtomicUsize,
        fresh: bool,
        fails: bool,
    ) -> Vec<Option<i64>> {
        // (slower than the figures are kept)
        let slow = LOG_FIGURES_KEPT * 2;
        let ask = || async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            figures
                .get(fresh, || read(reads, slow, fails))
                .await
                .ok()
                .map(|counts| counts.errors)
        };
        let first = figures.get(fresh, || read(reads, slow, fails));
        let (first, second, third) = tokio::join!(first, ask(), ask());
        vec![first.ok().map(|counts| counts.errors), second, third]
    }

    #[tokio::test(start_paused = true)]
    async fn those_who_wait_for_a_slow_read_share_it() {
        let (figures, reads) = (LogFigures::default(), AtomicUsize::new(0));
        assert_eq!(three(&figures, &reads, false, false).await, [Some(1); 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn those_who_wait_for_a_failing_read_fail_with_it_and_the_next_reads_again() {
        let (figures, reads) = (LogFigures::default(), AtomicUsize::new(0));
        assert_eq!(three(&figures, &reads, false, true).await, [None; 3]);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(1)).await;
        let next = figures.get(false, || read(&reads, Duration::ZERO, false));
        assert_eq!(next.await.unwrap().errors, 2);
    }

    /// The waiters answer as the reader did, not with an error of their own.
    #[tokio::test(start_paused = true)]
    async fn a_shared_failure_keeps_its_status() {
        let figures = LogFigures::default();
        let busy = || async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "busy"))
        };
        let waiter = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            figures.get(false, busy).await.err()
        };
        let (_, shared) = tokio::join!(figures.get(false, busy), waiter);
        assert_eq!(shared.unwrap().status, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// A `fresh` request doesn't take a read that began before it, and those that wait together
    /// share the next one.
    #[tokio::test(start_paused = true)]
    async fn fresh_requests_that_wait_share_one_read_begun_after_them() {
        let (figures, reads) = (LogFigures::default(), AtomicUsize::new(0));
        assert_eq!(
            three(&figures, &reads, true, false).await,
            [Some(1), Some(2), Some(2)]
        );
    }
}
