//! PostgreSQL connection pool and server checks.

use std::path::Path;

use std::time::Duration;

use anyhow::{Context, Result};
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Runtime};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use serde::Serialize;

use crate::config::DatabaseConfig;

/// Oldest supported PostgreSQL major version (15; 14 reached its end of life in November 2026).
pub const MIN_SERVER_VERSION_NUM: i32 = 150_000;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POOL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a connection may stay without a sign of life from the server (data unacknowledged,
/// or idle between keepalive probes) before it is taken as lost, unless the URL says otherwise.
const DEAD_AFTER: Duration = Duration::from_secs(10);

fn parse_url(url: &str, cfg: &DatabaseConfig) -> Result<tokio_postgres::Config> {
    let mut pg: tokio_postgres::Config = url
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid database URL: {e}"))?;
    if let Some(dbname) = &cfg.dbname {
        pg.dbname(dbname);
    }
    if let Some((user, password)) = &cfg.user {
        pg.user(user);
        pg.password(password);
    }
    if pg.get_application_name().is_none() {
        pg.application_name("slonbase");
    }
    if pg.get_connect_timeout().is_none() {
        pg.connect_timeout(CONNECT_TIMEOUT);
    }
    // a host that vanishes closes no connection: without these, a request on one waits for
    // as long as the operating system retries (in code: the unit of these in a URL differs
    // between versions of the driver)
    if pg.get_tcp_user_timeout().is_none() {
        pg.tcp_user_timeout(DEAD_AFTER);
    }
    if !sets_keepalives_idle(url) {
        pg.keepalives_idle(DEAD_AFTER);
    }
    if pg.get_keepalives_interval().is_none() {
        pg.keepalives_interval(DEAD_AFTER / 2);
    }
    require_post_quantum(&mut pg, crate::tls::mode())?;
    Ok(pg)
}

/// What [`manager`] would refuse in a connection URL, without connecting.
pub(crate) fn check_url(url: &str, mode: crate::tls::KeyExchange) -> Result<()> {
    // (the parser's message isn't repeated: it may quote the URL)
    let mut pg: tokio_postgres::Config = url
        .parse()
        .map_err(|_| anyhow::anyhow!("not a PostgreSQL connection URL"))?;
    require_post_quantum(&mut pg, mode)
}

/// Whether the URL sets `keepalives_idle` itself (what the driver parsed doesn't say: its
/// default is a value too).
fn sets_keepalives_idle(url: &str) -> bool {
    let after_scheme = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"));
    if let Some(rest) = after_scheme {
        // (as the driver reads it: the user and password end at the first `@`)
        let rest = rest.split_once('@').map_or(rest, |(_, after)| after);
        return rest.split_once('?').is_some_and(|(_, query)| {
            form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key == "keepalives_idle")
        });
    }
    // `key=value` pairs: a setting put before them is replaced by one of theirs
    let after = |first: u8| {
        format!("keepalives_idle={first} {url}")
            .parse::<tokio_postgres::Config>()
            .map(|pg| pg.get_keepalives_idle())
    };
    matches!((after(1), after(2)), (Ok(one), Ok(two)) if one == two)
}

/// Whether every connection of `pg` stays on this machine: a Unix socket or a loopback
/// address. With `hostaddr`, that's where it connects (the host name is only checked against
/// the certificate), so the addresses decide.
fn stays_local(pg: &tokio_postgres::Config) -> bool {
    use tokio_postgres::config::Host;
    if !pg.get_hostaddrs().is_empty() {
        return pg.get_hostaddrs().iter().all(|ip| ip.is_loopback());
    }
    let local = |host: &Host| match host {
        #[cfg(unix)]
        Host::Unix(_) => true,
        Host::Tcp(name) => {
            name.trim_end_matches('.').eq_ignore_ascii_case("localhost")
                || name
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
    };
    !pg.get_hosts().is_empty() && pg.get_hosts().iter().all(local)
}

/// Whether a database URL connects only on this machine (see `stays_local`).
pub fn is_local(url: &str) -> bool {
    url.parse::<tokio_postgres::Config>()
        .is_ok_and(|pg| stays_local(&pg))
}

/// With `security.tls_key_exchange = "pq_required"`, a connection to another machine must be
/// TLS: `sslmode=prefer` (the default) becomes `require`, so a server that declines TLS is
/// refused rather than used in the clear, and `sslmode=disable` is an error. A Unix socket or a
/// loopback address never leaves the machine, so it's left as it is.
fn require_post_quantum(
    pg: &mut tokio_postgres::Config,
    mode: crate::tls::KeyExchange,
) -> Result<()> {
    use tokio_postgres::config::SslMode;
    if mode != crate::tls::KeyExchange::PqRequired || stays_local(pg) {
        return Ok(());
    }
    match pg.get_ssl_mode() {
        SslMode::Disable => anyhow::bail!(
            "the database URL has sslmode=disable, and security.tls_key_exchange is pq_required: \
             use TLS (sslmode=require), or connect over a Unix socket or localhost"
        ),
        SslMode::Prefer => {
            pg.ssl_mode(SslMode::Require);
        }
        _ => {}
    }
    Ok(())
}

/// Lifts `database.statement_timeout` for the rest of a transaction, for the work a superuser or
/// the server starts that takes as long as the data is large: migrations (JavaScript ones too),
/// schema changes (an index build), imports, backups and restores, emptying a collection, and the
/// hourly cleanups. The bound is for the requests that serve clients (a heavy filter), and it
/// stays on everywhere else.
pub const NO_STATEMENT_TIMEOUT: &str = "SET LOCAL statement_timeout = 0";

/// Lifts the statement timeout in `tx` for the work that follows, and returns the one that was
/// in force, for [`restore_statement_timeout`]: for schema work in a transaction whose other
/// statements stay bounded (a hook's). A failure in between is undone by rolling back to a
/// savepoint taken before, which puts the timeout back too.
pub async fn lift_statement_timeout(
    tx: &impl deadpool_postgres::GenericClient,
) -> Result<String, tokio_postgres::Error> {
    Ok(tx
        .query_one(
            "SELECT current_setting('statement_timeout'), \
                    set_config('statement_timeout', '0', true)",
            &[],
        )
        .await?
        .get(0))
}

/// Puts back the statement timeout [`lift_statement_timeout`] returned.
pub async fn restore_statement_timeout(
    tx: &impl deadpool_postgres::GenericClient,
    bound: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.execute(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&bound],
    )
    .await
    .map(|_| ())
}

/// The statement timeout the server applies to `pool`'s connections, in milliseconds, when it
/// isn't `configured` (seconds): a pooler that ignores the `options` startup parameter, such as
/// PgBouncer with `ignore_startup_parameters = options`, drops the one slonbase sends.
pub async fn statement_timeout_dropped(pool: &Pool, configured: u64) -> Result<Option<u64>> {
    let client = pool.get().await.map_err(describe_pool_error)?;
    let applied: String = client
        .query_one(
            "SELECT setting FROM pg_settings WHERE name = 'statement_timeout'",
            &[],
        )
        .await?
        .get(0);
    let applied: u64 = applied.parse()?;
    Ok((applied != configured * 1000).then_some(applied))
}

/// Whether the connections of `pool` lack `slonbase.notify = off`, which slonbase sends as a
/// startup option: a pooler that ignores the `options` startup parameter drops it, and then the
/// realtime triggers notify for every write as well as slonbase announcing it. A setting made
/// for the role or the database (`ALTER ROLE .. SET slonbase.notify = 'off'`) counts, as it
/// reaches the connection whatever the pooler drops.
pub async fn notify_option_dropped(pool: &Pool) -> Result<bool> {
    let client = pool.get().await.map_err(describe_pool_error)?;
    let applied: Option<String> = client
        .query_one("SELECT current_setting('slonbase.notify', true)", &[])
        .await?
        .get(0);
    Ok(applied.as_deref() != Some("off"))
}

/// Builds a connection pool. Connections are opened lazily,
/// so call [`check_server`] to verify the database is reachable.
pub fn connect(url: &str, cfg: &DatabaseConfig) -> Result<Pool> {
    Pool::builder(manager(url, cfg)?)
        .max_size(cfg.max_connections)
        .runtime(Runtime::Tokio1)
        // the connection returned last goes out first, so those a burst opened stay idle
        // and can be closed
        .queue_mode(deadpool::managed::QueueMode::Lifo)
        .create_timeout(Some(CONNECT_TIMEOUT))
        .wait_timeout(Some(POOL_TIMEOUT))
        .recycle_timeout(Some(POOL_TIMEOUT))
        .build()
        .context("failed to build the connection pool")
}

/// What opens the connections of a [`connect`] pool, with slonbase's session options.
pub(crate) fn manager(url: &str, cfg: &DatabaseConfig) -> Result<Manager> {
    let mut pg = parse_url(url, cfg)?;
    // the realtime triggers don't NOTIFY for slonbase's own writes: it announces them after
    // they commit (see `realtime::written`), so writes don't queue on PostgreSQL's notify lock
    let options = match pg.get_options() {
        Some(own) if !own.is_empty() => format!("{own} -c slonbase.notify=off"),
        _ => "-c slonbase.notify=off".to_string(),
    };
    let options = if cfg.statement_timeout > 0 {
        format!(
            "{options} -c statement_timeout={}",
            cfg.statement_timeout * 1000
        )
    } else {
        options
    };
    pg.options(&options);
    let tls = tls_connector(cfg.ca_file.as_deref())?;
    Ok(Manager::from_config(
        pg,
        tls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    ))
}

/// The API's pool of an installation: [`connect`] with `max_connections` less the
/// connections reserved for background jobs, which [`crate::core::Core::start`] opens in a
/// pool of their own (see [`crate::connections`]).
pub fn connect_api(url: &str, cfg: &DatabaseConfig) -> Result<Pool> {
    let mut api = cfg.clone();
    api.max_connections = cfg.api_connections();
    connect(url, &api)
}

/// Opens a dedicated (non-pooled) connection that `LISTEN`s on `channel`. Notifications
/// are forwarded to the returned receiver, which closes when the connection is lost.
pub async fn listen(
    url: &str,
    cfg: &DatabaseConfig,
    channel: &str,
) -> Result<(
    tokio_postgres::Client,
    tokio::sync::mpsc::UnboundedReceiver<tokio_postgres::Notification>,
)> {
    // a pooler in transaction mode can't carry LISTEN: the listener may have a direct URL
    let pg = parse_url(cfg.listen_url.as_deref().unwrap_or(url), cfg)?;
    let tls = tls_connector(cfg.ca_file.as_deref())?;
    let (client, mut connection) = pg.connect(tls).await?;

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            match std::future::poll_fn(|cx| connection.poll_message(cx)).await {
                Some(Ok(tokio_postgres::AsyncMessage::Notification(n))) => {
                    if tx.send(n).is_err() {
                        break;
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => {
                    tracing::warn!(error = %err, "listener connection lost");
                    break;
                }
                None => break,
            }
        }
    });

    client.batch_execute(&format!("LISTEN {channel}")).await?;
    Ok((client, rx))
}

fn tls_connector(ca_file: Option<&Path>) -> Result<tls::MakeTls> {
    Ok(tls::MakeTls::new(crate::tls::database_config(roots(
        ca_file,
    )?)))
}

/// The certificates trusted for database connections: Mozilla's, and those of `ca_file`.
pub(crate) fn roots(ca_file: Option<&Path>) -> Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    if let Some(path) = ca_file {
        let certs = CertificateDer::pem_file_iter(path)
            .with_context(|| format!("failed to read CA file {}", path.display()))?;
        for cert in certs {
            let cert = cert.with_context(|| format!("invalid CA file {}", path.display()))?;
            roots.add(cert)?;
        }
    }

    Ok(roots)
}

/// What one fresh connection with `url` negotiates: the TLS key exchange group, or `None` when
/// it isn't TLS (a server that declined it with `sslmode=prefer`, `sslmode=disable`, a Unix
/// socket). It's this process's own connection, so a pooler in between doesn't change the
/// answer, and the group is known only once the handshake, the certificate check included, has
/// succeeded. The Health page asks at most once a minute per URL.
pub async fn tls_probe(url: &str, cfg: &DatabaseConfig) -> Result<Option<rustls::NamedGroup>> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use std::time::Instant;
    type Seen = HashMap<String, (Instant, Option<rustls::NamedGroup>)>;
    static SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    const FRESH: Duration = Duration::from_secs(60);
    let key = format!("{} {url}", crate::tls::mode().as_str());
    if let Some((at, group)) = SEEN.lock().unwrap_or_else(|e| e.into_inner()).get(&key)
        && at.elapsed() < FRESH
    {
        return Ok(*group);
    }
    let mut pg = parse_url(url, cfg)?;
    // Health waits for it: a slow server reports "unknown" rather than holding the page
    pg.connect_timeout(Duration::from_secs(5));
    let (tls, seen) = tls_connector(cfg.ca_file.as_deref())?.observed();
    let (client, connection) = tokio::time::timeout(Duration::from_secs(5), pg.connect(tls))
        .await
        .context("timed out")??;
    let task = tokio::spawn(connection);
    drop(client);
    let _ = task.await;
    let group = *seen.lock().unwrap_or_else(|e| e.into_inner());
    let mut cache = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|_, (at, _)| at.elapsed() < FRESH);
    cache.insert(key, (Instant::now(), group));
    Ok(group)
}

/// TLS for PostgreSQL with rustls: a handshake that succeeds reports its key exchange group to
/// whoever asked (see [`tls_probe`]), and the stream offers SCRAM channel binding
/// (`tls-server-end-point`, RFC 5929).
pub(crate) mod tls {
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    use rustls::NamedGroup;
    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect};

    /// Where a connection's group is put once its handshake succeeds.
    pub type Seen = Arc<Mutex<Option<NamedGroup>>>;

    #[derive(Clone)]
    pub struct MakeTls {
        connector: tokio_rustls::TlsConnector,
        seen: Option<Seen>,
    }

    impl MakeTls {
        pub fn new(config: rustls::ClientConfig) -> Self {
            Self {
                connector: tokio_rustls::TlsConnector::from(Arc::new(config)),
                seen: None,
            }
        }

        /// The same, reporting the group of the connection it makes.
        pub fn observed(mut self) -> (Self, Seen) {
            let seen = Seen::default();
            self.seen = Some(seen.clone());
            (self, seen)
        }
    }

    impl<S> MakeTlsConnect<S> for MakeTls
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        type Stream = Stream<S>;
        type TlsConnect = Connect;
        type Error = io::Error;

        fn make_tls_connect(&mut self, domain: &str) -> io::Result<Connect> {
            // each host tried starts afresh: one abandoned after its handshake (a failed
            // target_session_attrs check, say) doesn't speak for the next, plain-text one
            if let Some(seen) = &self.seen {
                *seen.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            // the name is checked only when TLS is used: a Unix socket gets "" and no TLS
            Ok(Connect {
                connector: self.connector.clone(),
                domain: domain.to_string(),
                seen: self.seen.clone(),
            })
        }
    }

    pub struct Connect {
        connector: tokio_rustls::TlsConnector,
        domain: String,
        seen: Option<Seen>,
    }

    impl<S> TlsConnect<S> for Connect
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        type Stream = Stream<S>;
        type Error = io::Error;
        type Future = Pin<Box<dyn Future<Output = io::Result<Stream<S>>> + Send>>;

        fn connect(self, stream: S) -> Self::Future {
            Box::pin(async move {
                let name = ServerName::try_from(self.domain)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let stream = self.connector.connect(name, stream).await?;
                if let Some(seen) = self.seen {
                    let group = stream.get_ref().1.negotiated_key_exchange_group();
                    *seen.lock().unwrap_or_else(|e| e.into_inner()) = group.map(|g| g.name());
                }
                Ok(Stream(stream))
            })
        }
    }

    pub struct Stream<S>(tokio_rustls::client::TlsStream<S>);

    impl<S> tokio_postgres::tls::TlsStream for Stream<S>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        fn channel_binding(&self) -> ChannelBinding {
            let Some(cert) = self
                .0
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
            else {
                return ChannelBinding::none();
            };
            use sha2::Digest;
            match end_point_digest(cert) {
                Some(Hash::Sha256) => {
                    ChannelBinding::tls_server_end_point(sha2::Sha256::digest(cert).to_vec())
                }
                Some(Hash::Sha384) => {
                    ChannelBinding::tls_server_end_point(sha2::Sha384::digest(cert).to_vec())
                }
                Some(Hash::Sha512) => {
                    ChannelBinding::tls_server_end_point(sha2::Sha512::digest(cert).to_vec())
                }
                None => ChannelBinding::none(),
            }
        }
    }

    /// The hash `tls-server-end-point` uses for a certificate: its signature's, with MD5 and
    /// SHA-1 taken as SHA-256 (RFC 5929, 4.1); none for a signature without one (Ed25519).
    enum Hash {
        Sha256,
        Sha384,
        Sha512,
    }

    fn end_point_digest(cert: &[u8]) -> Option<Hash> {
        use x509_cert::der::Decode;
        use x509_cert::der::oid::db::rfc5912::{
            ECDSA_WITH_SHA_256, ECDSA_WITH_SHA_384, ECDSA_WITH_SHA_512, ID_SHA_1, ID_SHA_256,
            ID_SHA_384, ID_SHA_512, MD_5_WITH_RSA_ENCRYPTION, SHA_1_WITH_RSA_ENCRYPTION,
            SHA_256_WITH_RSA_ENCRYPTION, SHA_384_WITH_RSA_ENCRYPTION, SHA_512_WITH_RSA_ENCRYPTION,
        };
        let cert = x509_cert::Certificate::from_der(cert).ok()?;
        match cert.signature_algorithm().oid {
            ID_SHA_1
            | ID_SHA_256
            | MD_5_WITH_RSA_ENCRYPTION
            | SHA_1_WITH_RSA_ENCRYPTION
            | SHA_256_WITH_RSA_ENCRYPTION
            | ECDSA_WITH_SHA_256 => Some(Hash::Sha256),
            ID_SHA_384 | SHA_384_WITH_RSA_ENCRYPTION | ECDSA_WITH_SHA_384 => Some(Hash::Sha384),
            ID_SHA_512 | SHA_512_WITH_RSA_ENCRYPTION | ECDSA_WITH_SHA_512 => Some(Hash::Sha512),
            _ => None,
        }
    }

    impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Stream<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Stream<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_end_point_hash_follows_the_certificates_signature() {
            use rustls::pki_types::{CertificateDer, pem::PemObject};

            let pem = include_bytes!("../tests/fixtures/tls/server.pem");
            let cert = CertificateDer::from_pem_slice(pem).expect("a certificate");
            assert!(matches!(end_point_digest(&cert), Some(Hash::Sha256)));
            assert!(end_point_digest(b"not a certificate").is_none());
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub server_version: String,
    pub database: String,
    pub user: String,
    /// Whether a slonbase installation already exists in this database.
    pub existing_install: bool,
    /// Whether that installation already has at least one superuser.
    pub has_superusers: bool,
}

/// The server is older than [`MIN_SERVER_VERSION_NUM`]: it is reachable, so the startup retries
/// report this rather than a connection problem.
#[derive(Debug, thiserror::Error)]
#[error("PostgreSQL {0} is not supported (15 or newer is required)")]
pub struct UnsupportedVersion(pub String);

/// Refuses a PostgreSQL server older than [`MIN_SERVER_VERSION_NUM`].
fn check_server_version(version_num: i32, server_version: &str) -> Result<()> {
    if version_num < MIN_SERVER_VERSION_NUM {
        return Err(UnsupportedVersion(server_version.to_string()).into());
    }
    Ok(())
}

/// Tests name databases whose server is taken for PostgreSQL 14, to show how the refusal is
/// reported where no server that old is at hand. Debug builds only: release binaries don't have it.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub static TOO_OLD_FOR_TESTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// [`check_server_version`] for the server that `database` is on.
pub(crate) fn check_version_of(
    database: &str,
    version_num: i32,
    server_version: &str,
) -> Result<()> {
    #[cfg(debug_assertions)]
    {
        let too_old = TOO_OLD_FOR_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|d| d == database);
        if too_old {
            return check_server_version(140_000, "14.0");
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = database;
    check_server_version(version_num, server_version)
}

/// Connects and verifies that the server can host slonbase:
/// a supported version and the privileges needed to create our schema.
pub async fn check_server(pool: &Pool) -> Result<ServerInfo> {
    let client = pool.get().await.map_err(describe_pool_error)?;

    let row = client
        .query_one(
            "SELECT current_setting('server_version_num')::int,
                    current_setting('server_version'),
                    current_database()::text,
                    current_user::text,
                    has_database_privilege(current_database(), 'CREATE'),
                    to_regclass('_slonbase.migrations') IS NOT NULL,
                    EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = '_slonbase')",
            &[],
        )
        .await?;

    let version_num: i32 = row.get(0);
    let server_version: String = row.get(1);
    let can_create: bool = row.get(4);
    let existing_install: bool = row.get(5);
    let schema_exists: bool = row.get(6);

    check_version_of(row.get::<_, &str>(2), version_num, &server_version)?;
    if schema_exists && !existing_install {
        anyhow::bail!(
            "the database already has a \"_slonbase\" schema that was not created by slonbase"
        );
    }
    if !existing_install && !can_create {
        anyhow::bail!(
            "the database user lacks the CREATE privilege on this database \
             (needed once to create the \"_slonbase\" schema)"
        );
    }

    // the `_superusers` collection, or the table older versions used
    let mut has_superusers = false;
    if existing_install {
        for table in [r#"slonbase."_superusers""#, "_slonbase.superusers"] {
            let exists = client
                .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])
                .await
                .is_ok_and(|r| r.get::<_, bool>(0));
            if exists {
                has_superusers = client
                    .query_one(&format!("SELECT EXISTS (SELECT 1 FROM {table})"), &[])
                    .await
                    .is_ok_and(|r| r.get::<_, bool>(0));
                break;
            }
        }
    }

    Ok(ServerInfo {
        server_version,
        database: row.get(2),
        user: row.get(3),
        existing_install,
        has_superusers,
    })
}

/// No connection could be had from the pool: it couldn't be made or checked, or (`busy`) none
/// came free in time.
#[derive(Debug)]
pub struct NoConnection {
    pub busy: bool,
    message: String,
}

impl std::fmt::Display for NoConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NoConnection {}

/// Turns pool errors into messages a person can act on.
pub fn describe_pool_error(err: deadpool_postgres::PoolError) -> anyhow::Error {
    use deadpool_postgres::{PoolError, TimeoutType};
    let busy = matches!(err, PoolError::Timeout(TimeoutType::Wait));
    let message = match err {
        PoolError::Backend(e) => describe_pg_error(&e),
        PoolError::Timeout(_) => "timed out connecting to the database".to_string(),
        other => format!("database connection failed: {other}"),
    };
    anyhow::Error::new(NoConnection { busy, message })
}

/// Whether a statement failed because its connection did: it was lost, the server is stopping,
/// starting or has no connection to spare.
pub fn connection_failed(err: &tokio_postgres::Error) -> bool {
    match err.code() {
        Some(code) => {
            let code = code.code();
            code.starts_with("08") || code.starts_with("57P") || code == "53300"
        }
        None => {
            err.is_closed()
                || std::error::Error::source(err).is_some_and(|s| s.is::<std::io::Error>())
        }
    }
}

/// Whether an error is the data's doing (classes 22, data exception, and 23, integrity
/// constraint violation): a value or a row that the statement can't take.
pub fn is_data_error(db: &tokio_postgres::error::DbError) -> bool {
    matches!(&db.code().code()[..2], "22" | "23")
}

pub fn describe_pg_error(err: &tokio_postgres::Error) -> String {
    if let Some(db) = err.as_db_error() {
        return format!("database error: {}", db.message());
    }
    // include the source chain (e.g. "connection refused", TLS errors)
    let mut msg = format!("database connection failed: {err}");
    let mut source = std::error::Error::source(err);
    while let Some(s) = source {
        msg.push_str(&format!(": {s}"));
        source = s.source();
    }
    msg
}

/// Statements kept prepared on one connection, at most; past it, that connection's are
/// dropped and prepared again as they come.
const MAX_STATEMENTS: usize = 256;
/// SQL texts remembered for [`seen_before`]; past it, they're forgotten.
const MAX_SEEN: usize = 8192;

/// The longest statement kept prepared: a connection holds each one's text and plan, and a
/// request can make one of nearly any length, with a long filter or JSON path.
const MAX_PREPARED_SQL: usize = 64 << 10;

/// Whether `sql` is one to prepare: short enough to keep, and seen before.
fn worth_preparing(sql: &str) -> bool {
    sql.len() <= MAX_PREPARED_SQL && seen_before(sql)
}

/// Whether this SQL text ran recently. Only SQL seen before is prepared and kept, so a query
/// that comes once (a filter typed once, or many sent to fill the caches) runs as before, and
/// the cache holds what repeats: the queries of the app's screens.
fn seen_before(sql: &str) -> bool {
    use std::hash::BuildHasher;
    static STATE: std::sync::LazyLock<std::hash::RandomState> =
        std::sync::LazyLock::new(std::hash::RandomState::new);
    static SEEN: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
        std::sync::LazyLock::new(Default::default);
    let hash = STATE.hash_one(sql);
    let mut seen = SEEN.lock().expect("seen SQL lock");
    if seen.contains(&hash) {
        return true;
    }
    if seen.len() >= MAX_SEEN {
        seen.clear();
    }
    seen.insert(hash);
    false
}

/// A prepared statement whose result columns changed under it (a table altered by another
/// program); it's dropped from the cache.
pub(crate) fn is_stale_plan(err: &tokio_postgres::Error) -> bool {
    // (by the function that raised it: the message is translated, `lc_messages`)
    err.code() == Some(&tokio_postgres::error::SqlState::FEATURE_NOT_SUPPORTED)
        && err
            .as_db_error()
            .is_some_and(|db| db.routine() == Some("RevalidateCachedQuery"))
}

/// Runs queries whose parameters are all text (the filter compiler's [`Params`]). SQL that
/// repeats runs as a statement prepared once per connection (PostgreSQL parses and plans it
/// once: a lookup by id costs about a third), the rest in one round trip with the parameter
/// types sent along, unprepared. Statements are bounded per connection (`MAX_STATEMENTS`)
/// and dropped when collections change.
///
/// [`Params`]: crate::filter::Params
pub trait TextQuery: Sync {
    type Inner: tokio_postgres::GenericClient + Sync;

    fn inner(&self) -> &Self::Inner;

    fn statement_cache(&self) -> &deadpool_postgres::StatementCache;

    /// Whether a failed statement aborts a transaction (no retry then).
    fn in_transaction(&self) -> bool;

    fn prepare_text(
        &self,
        sql: &str,
        count: usize,
    ) -> impl std::future::Future<Output = Result<tokio_postgres::Statement, tokio_postgres::Error>> + Send;

    /// The statement for `sql` when it repeats (see `seen_before`).
    fn prepared(
        &self,
        sql: &str,
        count: usize,
    ) -> impl std::future::Future<
        Output = Result<Option<tokio_postgres::Statement>, tokio_postgres::Error>,
    > + Send {
        async move {
            if !worth_preparing(sql) {
                return Ok(None);
            }
            let cache = self.statement_cache();
            if cache.size() >= MAX_STATEMENTS {
                cache.clear();
            }
            self.prepare_text(sql, count).await.map(Some)
        }
    }

    fn query_text(
        &self,
        sql: &str,
        params: &crate::filter::Params,
    ) -> impl std::future::Future<Output = Result<Vec<tokio_postgres::Row>, tokio_postgres::Error>> + Send
    {
        let typed = params.typed();
        async move {
            use tokio_postgres::GenericClient as _;
            if let Some(statement) = self.prepared(sql, typed.len()).await? {
                let values: Vec<_> = typed.iter().map(|(v, _)| *v).collect();
                match self.inner().query(&statement, &values).await {
                    Err(err) if is_stale_plan(&err) => {
                        self.statement_cache()
                            .remove(sql, &vec![tokio_postgres::types::Type::TEXT; typed.len()]);
                        if self.in_transaction() {
                            return Err(err);
                        }
                    }
                    result => return result,
                }
            }
            self.inner().query_typed(sql, &typed).await
        }
    }

    fn query_text_one(
        &self,
        sql: &str,
        params: &crate::filter::Params,
    ) -> impl std::future::Future<Output = Result<tokio_postgres::Row, tokio_postgres::Error>> + Send
    {
        let typed = params.typed();
        async move {
            use tokio_postgres::GenericClient as _;
            if let Some(statement) = self.prepared(sql, typed.len()).await? {
                let values: Vec<_> = typed.iter().map(|(v, _)| *v).collect();
                match self.inner().query_one(&statement, &values).await {
                    Err(err) if is_stale_plan(&err) => {
                        self.statement_cache()
                            .remove(sql, &vec![tokio_postgres::types::Type::TEXT; typed.len()]);
                        if self.in_transaction() {
                            return Err(err);
                        }
                    }
                    result => return result,
                }
            }
            self.inner().query_typed_one(sql, &typed).await
        }
    }

    fn query_text_opt(
        &self,
        sql: &str,
        params: &crate::filter::Params,
    ) -> impl std::future::Future<
        Output = Result<Option<tokio_postgres::Row>, tokio_postgres::Error>,
    > + Send {
        let typed = params.typed();
        async move {
            use tokio_postgres::GenericClient as _;
            if let Some(statement) = self.prepared(sql, typed.len()).await? {
                let values: Vec<_> = typed.iter().map(|(v, _)| *v).collect();
                match self.inner().query_opt(&statement, &values).await {
                    Err(err) if is_stale_plan(&err) => {
                        self.statement_cache()
                            .remove(sql, &vec![tokio_postgres::types::Type::TEXT; typed.len()]);
                        if self.in_transaction() {
                            return Err(err);
                        }
                    }
                    result => return result,
                }
            }
            self.inner().query_typed_opt(sql, &typed).await
        }
    }
}

impl TextQuery for deadpool_postgres::Client {
    type Inner = tokio_postgres::Client;
    fn inner(&self) -> &Self::Inner {
        self
    }
    fn statement_cache(&self) -> &deadpool_postgres::StatementCache {
        &self.statement_cache
    }
    fn in_transaction(&self) -> bool {
        false
    }
    fn prepare_text(
        &self,
        sql: &str,
        count: usize,
    ) -> impl std::future::Future<Output = Result<tokio_postgres::Statement, tokio_postgres::Error>> + Send
    {
        let types = vec![tokio_postgres::types::Type::TEXT; count];
        async move { self.prepare_typed_cached(sql, &types).await }
    }
}

impl<'a> TextQuery for deadpool_postgres::Transaction<'a> {
    type Inner = tokio_postgres::Transaction<'a>;
    fn inner(&self) -> &Self::Inner {
        self
    }
    fn statement_cache(&self) -> &deadpool_postgres::StatementCache {
        &self.statement_cache
    }
    fn in_transaction(&self) -> bool {
        true
    }
    fn prepare_text(
        &self,
        sql: &str,
        count: usize,
    ) -> impl std::future::Future<Output = Result<tokio_postgres::Statement, tokio_postgres::Error>> + Send
    {
        let types = vec![tokio_postgres::types::Type::TEXT; count];
        async move { self.prepare_typed_cached(sql, &types).await }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_very_long_statement_is_never_prepared() {
        let short = "SELECT 1 -- worth keeping";
        assert!(!worth_preparing(short));
        assert!(worth_preparing(short));
        let long = format!("SELECT '{}'", "x".repeat(MAX_PREPARED_SQL));
        assert!(!worth_preparing(&long));
        assert!(!worth_preparing(&long));
    }
    use crate::tls::KeyExchange;
    use tokio_postgres::config::SslMode;

    #[test]
    fn a_server_older_than_15_is_refused() {
        let err = check_server_version(140_020, "14.20").unwrap_err();
        assert!(err.chain().any(|e| e.is::<UnsupportedVersion>()));
        assert_eq!(
            err.to_string(),
            "PostgreSQL 14.20 is not supported (15 or newer is required)"
        );
        assert!(check_server_version(150_000, "15.0").is_ok());
        assert!(check_server_version(180_006, "18.6").is_ok());
    }

    #[test]
    fn the_tls_adapter_checks_the_name_only_for_tls_and_forgets_earlier_hosts() {
        use tokio_postgres::tls::MakeTlsConnect;
        let make = tls::MakeTls::new(crate::tls::database_config(rustls::RootCertStore::empty()));
        let (mut make, seen) = make.observed();
        *seen.lock().unwrap() = Some(rustls::NamedGroup::X25519MLKEM768);
        // a Unix socket asks with no host name, and never uses TLS
        assert!(MakeTlsConnect::<tokio::net::TcpStream>::make_tls_connect(&mut make, "").is_ok());
        // a new host attempt clears what an abandoned one negotiated
        assert_eq!(*seen.lock().unwrap(), None);
    }

    #[test]
    fn a_vanished_database_host_is_noticed_unless_the_url_says_how() {
        let cfg = DatabaseConfig::default();
        let pg = parse_url("postgres://u:p@db.example/app", &cfg).unwrap();
        assert_eq!(pg.get_tcp_user_timeout(), Some(&DEAD_AFTER));
        assert_eq!(pg.get_keepalives_idle(), DEAD_AFTER);
        assert_eq!(pg.get_keepalives_interval(), Some(DEAD_AFTER / 2));
        let own = "postgres://u:p@db.example/app?keepalives_idle=60&keepalives_interval=20&tcp_user_timeout=30";
        let pg = parse_url(own, &cfg).unwrap();
        // in milliseconds, as libpq reads it
        assert_eq!(pg.get_tcp_user_timeout(), Some(&Duration::from_millis(30)));
        assert_eq!(pg.get_keepalives_idle(), Duration::from_secs(60));
        assert_eq!(pg.get_keepalives_interval(), Some(Duration::from_secs(20)));
        // a parameter's name may be percent-encoded, and the text may appear elsewhere
        for own in [
            "postgres://u:p@db.example/app?keepalives%5fidle=60",
            "host=db.example user=u keepalives_idle = 60",
        ] {
            let pg = parse_url(own, &cfg).unwrap();
            assert_eq!(pg.get_keepalives_idle(), Duration::from_secs(60), "{own}");
        }
        for other in [
            "postgres://u:p@db.example/app?application_name=keepalives_idle_monitor",
            "postgres://u:keepalives_idle@db.example/app",
            "host=db.example user=u application_name='keepalives_idle=60'",
        ] {
            let pg = parse_url(other, &cfg).unwrap();
            assert_eq!(pg.get_keepalives_idle(), DEAD_AFTER, "{other}");
        }
    }

    fn mode_after(url: &str, mode: KeyExchange) -> Result<SslMode> {
        let mut pg: tokio_postgres::Config = url.parse().unwrap();
        require_post_quantum(&mut pg, mode)?;
        Ok(pg.get_ssl_mode())
    }

    #[test]
    fn post_quantum_required_means_tls_to_other_machines() {
        let remote = "postgres://u:p@db.example.com/app";
        assert_eq!(
            mode_after(remote, KeyExchange::Hybrid).unwrap(),
            SslMode::Prefer
        );
        assert_eq!(
            mode_after(remote, KeyExchange::PqRequired).unwrap(),
            SslMode::Require
        );
        assert!(
            mode_after(
                "postgres://u:p@db.example.com/app?sslmode=disable",
                KeyExchange::PqRequired
            )
            .is_err()
        );
        let mut locals = vec![
            "postgres://u:p@localhost/app?sslmode=disable",
            "postgres://u:p@127.0.0.1/app",
            "postgres://u:p@[::1]:5433/app",
        ];
        // a Unix socket (elsewhere, such a path is read as a host name)
        if cfg!(unix) {
            locals.push("host=/var/run/postgresql dbname=app");
        }
        for local in locals {
            let before: tokio_postgres::Config = local.parse().unwrap();
            assert_eq!(
                mode_after(local, KeyExchange::PqRequired).unwrap(),
                before.get_ssl_mode(),
                "{local}"
            );
        }
        // hostaddr is where it connects: a remote address isn't local whatever the host name
        assert_eq!(
            mode_after(
                "postgres://u:p@localhost/app?hostaddr=203.0.113.10",
                KeyExchange::PqRequired
            )
            .unwrap(),
            SslMode::Require
        );
        assert!(
            mode_after(
                "postgres://u:p@localhost/app?hostaddr=203.0.113.10&sslmode=disable",
                KeyExchange::PqRequired
            )
            .is_err()
        );
        for local in [
            "postgresql:///app?user=u&hostaddr=127.0.0.1&sslmode=disable",
            "postgres://u:p@localhost./app?sslmode=disable",
        ] {
            assert!(
                mode_after(local, KeyExchange::PqRequired).is_ok(),
                "{local}"
            );
            assert!(is_local(local), "{local}");
        }
        assert!(!is_local(remote));
        assert!(!is_local(
            "postgres://u:p@localhost/app?hostaddr=203.0.113.10"
        ));
    }
}
