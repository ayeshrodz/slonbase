# Running slonbase in production

Production servers run Linux: the packages, the binaries or the Docker image. The macOS and
Windows builds are for development.

- [Reverse proxy](#reverse-proxy)
- [systemd](#systemd)
- [Docker](#docker)
- [PostgreSQL](#postgresql)
- [Several instances](#several-instances)
- [Backups](#backups)
- [Monitoring](#monitoring)
- [Security checklist](#security-checklist)

## Reverse proxy

slonbase speaks plain HTTP. Put it behind a reverse proxy that terminates TLS, keep it listening
on `127.0.0.1` (the default), and set the app URL (`meta.appURL`) to the public address, since
email links use it.

Three things matter for the proxy:

- **Realtime** uses Server-Sent Events (`/api/realtime`), which are long-lived responses. The
  proxy must not buffer them, and its read timeout must be longer than slonbase's 30 second
  keep-alive. slonbase sends `X-Accel-Buffering: no`, which nginx honors.
- **Uploads:** raise the proxy's body size limit to your largest file field.
- **HTTP/2:** turn it on for browsers (the examples below have it). Over HTTP/1.1 a browser opens
  six connections to a server, and live updates and images can take them all, so that other
  requests wait.

slonbase compresses its JSON answers itself (gzip, never the ones that carry tokens;
see [compression](api.md#compression)), so leave compression off for `/api/` at the
proxy, or at least don't compress responses slonbase sent uncompressed: a proxy that gzips
sign-in answers undoes that protection.

**Caddy** handles both by default:

```
app.example.com {
    reverse_proxy 127.0.0.1:8090
}
```

**nginx:**

```nginx
server {
    listen 443 ssl;
    http2 on;
    server_name app.example.com;
    # ssl_certificate ...; ssl_certificate_key ...;

    client_max_body_size 100m;

    location / {
        proxy_pass http://127.0.0.1:8090;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;          # realtime
        proxy_read_timeout 360s;
    }
}
```

Then tell slonbase which header has the client's address: in the dashboard's settings (Trusted proxy),
or `{"trustedProxy": {"headers": ["X-Forwarded-For"]}}`. Without it, logs, rate
limits and `superuserIPs` see the proxy's address. Only set it when slonbase can't be reached
except through the proxy, or clients can send any address they like.

## systemd

The `.deb`/`.rpm` packages install `slonbase.service`. It runs as the `slonbase` user and is
sandboxed: the file system is read-only except `/etc/slonbase` and `/var/lib/slonbase`, there are
no capabilities, and it has a private `/tmp`.

```sh
sudo systemctl status slonbase
sudo journalctl -u slonbase -f
sudoedit /etc/default/slonbase && sudo systemctl restart slonbase   # SLONBASE_BIND, RUST_LOG, ...
```

While PostgreSQL can't be reached at start, the service stays `active (running)` and retries
(1, 2, 4, 8, 16 seconds, then every 30), and `systemctl status` shows a line such as
`database not ready (slonbase@127.0.0.1:5432 database app): ...` after the fifth failed attempt; the
journal says the same with an error that names the host, port, user and database (never the
password). It starts by itself once it can connect. To have systemd start a local PostgreSQL
together with slonbase (not wanted when the database is remote), add a drop-in:

```ini
# sudo systemctl edit slonbase
[Unit]
Wants=postgresql.service
```

Any `SLONBASE_*` variable from [configuration](configuration.md) can go in
`/etc/default/slonbase`. To change the flags in `ExecStart`, use a drop-in
(`sudo systemctl edit slonbase`) rather than editing the unit, which upgrades replace.

On a stop or restart, slonbase finishes requests in flight for up to 5 seconds, then waits up to
30 seconds for running jobs, for a backup or restore, and for writes whose client has left to
finish, and takes no new job meanwhile.
A second `SIGINT` or `SIGTERM` ends the wait. Realtime clients are disconnected; the SDKs
reconnect and resubscribe on their own. Give the service at least 35 seconds before it is killed
(the packaged systemd unit and `compose.yaml` allow 40).

## Docker

The image runs as an unprivileged user (uid 65532) and writes only to `/data`. Docker volumes
keep that ownership. A disk or bind mount owned by root doesn't: slonbase starts, but file
uploads fail (the client gets a generic `500`, and only the log says "Permission denied").
`chown 65532:65532` the directory, or run the container as root, as the
[platform setups](platforms.md) do. Its health check
(`slonbase health`) fails while the server starts or can't reach the database. Pin a version tag
(`ghcr.io/ayeshrodz/slonbase:2.8.7`) rather than `latest` in production. A stop takes up to
35 seconds when jobs or a restore are running, and `docker stop` kills after 10 by default: set
`stop_grace_period: 40s` (Compose, as the repository's `compose.yaml` does) or
`terminationGracePeriodSeconds: 40` (Kubernetes) or more.

## PostgreSQL

- **Version:** 15 or newer. CI runs the tests on every supported version, 15 to 18, before every
  release and every night.
- **Role:** slonbase needs a role that can create schemas in its database (`CREATE` on the
  database), such as the database owner. It doesn't need to be a PostgreSQL superuser, and
  shouldn't be one: view collections' queries and the SQL console run with its privileges (see
  the [security review](security-review.md#advice-not-changed)).
- **Connections:** each instance uses up to `--database-max-connections` (16) plus two for
  `LISTEN/NOTIFY`, and up to `projects.max_connections` (4) plus one more for each
  [project](projects.md). A pooler in transaction mode (PgBouncer) works if the listeners get a
  direct connection (`database.listen_url`); see [Scaling](scaling.md).
- **Managed services:** use `sslmode=require`, and `--database-ca-file` when the provider has its
  own CA.
- **Durability vs. write latency:** with PostgreSQL's default `synchronous_commit = on`, every
  write waits for the WAL to reach the disk. `ALTER DATABASE slonbase SET synchronous_commit = off`
  makes single writes faster still (see the [benchmarks](../bench/README.md)). A crash can then lose
  the last fraction of a second of commits, but never corrupts data. (PocketBase's
  SQLite settings make the same trade-off.)
- **Your data is ordinary tables** in the `slonbase` schema, so you can query them, replicate
  them, and back them up with the usual tools. Change their structure only through slonbase (the
  dashboard or the collections API), so the collection definitions stay in sync.

## Several instances

Any number of slonbase instances can share one PostgreSQL database behind a load balancer, with no
sticky sessions. Realtime, schema changes, settings, rate limits, cron jobs and migrations are all
coordinated through the database. Instances that use the same `database.url` find each other and
appear on **Health → Instances** within 20 seconds. Files (use S3 or a shared volume), JavaScript
hooks, migrations and the settings encryption key must match on every instance.

See the [scaling guide](scaling.md) for the tested layouts (load balancer, PgBouncer, projects on
other servers, managed failover), the [connection budget](scaling.md#the-connection-budget),
balancer recipes and [upgrades](scaling.md#upgrades) (rolling upgrades are not supported).

## Backups

There are two complementary ways to back up:

- **slonbase backups** (dashboard → Backups, `/api/backups`, or `backups.cron`) are zip files with
  every collection, the settings and the local files. They're portable between servers and
  PostgreSQL versions, and are restored from the dashboard or with
  `POST /api/backups/{key}/restore`. Keep them off the server with `backups.s3`, and encrypt
  them with a [backups encryption key](configuration.md#backups) when they leave it.
- **PostgreSQL backups** (`pg_dump`, `pg_basebackup`, WAL archiving, or your provider's
  snapshots) cover the whole database, with point-in-time recovery if you need it. Back up the
  storage directory (or bucket) alongside them.

While a slonbase backup copies the database, collection changes wait, as do time series upkeep
and the start of another instance; records go on being read and written. It doesn't hold back SQL
of your own: don't run `ALTER TABLE` or `TRUNCATE` on collection tables (in the SQL console or a
migration) while a backup runs, or the backup can miss those tables' rows.

Test a restore before you need one. Restoring a slonbase backup replaces every collection and
the settings on every instance. It also restores the signing key and each record's token key, so
it is [not a way to sign everyone out](configuration.md#backups).

### Changes made in SQL

A restore rebuilds each collection's table from the collection's definition and then loads the
records. What you added to a collection table yourself, in the SQL console or in a migration, is
not part of the definition:

- **Indexes, constraints, triggers and columns** added in SQL are gone after a restore. So are
  the values in those columns: adding a column again creates it empty, so copy the values out
  before you restore, or use a PostgreSQL backup.
- **A view, foreign key or other object of yours that depends on a collection table** makes the
  restore fail, with nothing changed. Drop it, restore, and create it again.
- **Migrations don't run again** for these: the backup holds the list of applied migrations, so
  a migration that had run when the backup was made counts as applied after the restore.

So after restoring, run the SQL again: keep it in a script of your own that is safe to run
twice (`CREATE INDEX IF NOT EXISTS`, `ADD COLUMN IF NOT EXISTS`). Indexes you can declare in the
collection's `indexes` are rebuilt, so declare them there. A PostgreSQL backup (`pg_dump` and
friends) keeps everything.

## Monitoring

- `GET /api/health` answers `200` when the server is ready (with `"setupRequired": true` while
  it waits for the setup wizard), and `503` while it starts or while the database is
  unreachable (the database check is shared for a second, so an outage shows within one, and
  a load balancer probing often costs at most a query a second). `slonbase health` checks the
  local server
  and is meant for container health checks.
- Errors and warnings go to stderr (the journal or `docker logs`), and are also stored in the
  request logs (dashboard → Logs, level ≥ 4).
- `GET /api/logs/stats` gives the log entries per hour (UTC, `filter` narrows them); it counts every entry, the dashboard's own requests included. For the requests the server answered, as the dashboard shows them, read `logs.requests24h` and `logs.requestsPerHour` of `GET /api/system/status`.
- **Prometheus metrics** at `/metrics` on a separate address, with `--metrics-bind
  127.0.0.1:9090` (or `SLONBASE_METRICS_BIND`). The endpoint isn't authenticated, so bind it to a
  private interface. It has:
  - `slonbase_http_requests_total{project,method,route,status}` and
    `slonbase_http_request_duration_seconds` (a histogram), by route pattern
    (`/api/collections/{collection}/records`), so the series stay few;
  - `slonbase_db_connections{state="idle|in_use|max"}` and `slonbase_db_waiting` (requests
    waiting for a pooled connection: a sign the pool is too small);
  - `slonbase_realtime_clients`, `slonbase_realtime_events_total`, `slonbase_instances`;
  - `slonbase_queue_jobs{kind,state="queued|running|failed"}` (failed jobs are kept a week),
    `slonbase_queue_oldest_job_age_seconds{kind}` (how long the oldest queued job that is due
    has waited) and `slonbase_queue_runs_total{kind,outcome="ok|retried|failed"}` (runs that
    ended on this instance, since it started). Kinds nothing runs share the label `other`;
  - `slonbase_backup_last_success_timestamp_seconds` (0 until a backup succeeds) and
    `slonbase_backup_last_run_success` (1 when the last backup that ended succeeded);
  - `slonbase_info{version}` and `process_start_time_seconds`.

  The queue and backup series are read from the database, with a two-second limit each, and
  the queue's are kept for ten seconds, so scraping often costs the database no more. When the
  database can't answer in time, the backup series (and the queue's gauges) are left out of
  that scrape: an alert must treat absent data as it sees fit. The oldest-age gauge counts the
  queued jobs that are due; a running job whose lease ran out isn't counted. Alerts on them:

  ```yaml
  # jobs waiting more than 10 minutes: the workers are stuck or can't keep up
  - alert: SlonbaseQueueStuck
    expr: max by (kind) (slonbase_queue_oldest_job_age_seconds) > 600
    for: 5m
  # the last successful backup is over a day old; an installation that never made one
  # (the timestamp is 0) is left out with `> 0`, and a scrape with no answer is not an alert
  - alert: SlonbaseBackupStale
    expr: |
      (time() - max(slonbase_backup_last_success_timestamp_seconds) > 86400)
      and max(slonbase_backup_last_success_timestamp_seconds) > 0
  # to alert when the series are gone too, add `or absent(slonbase_backup_last_run_success)`
  # (with `for: 15m`)
  ```

  ```yaml
  # prometheus.yml
  scrape_configs:
    - job_name: slonbase
      static_configs:
        - targets: ["10.0.0.11:9090", "10.0.0.12:9090"]
  ```

### The Health page

The dashboard's Health page (`GET /api/system/status`, superusers) lists the instances on the
database and a set of checks. A check is `ok`, `info` (worth knowing), `warn` (worth fixing) or
`error` (something doesn't work):

| Check | Shown when |
|---|---|
| Database | always; `warn` when a round trip takes over 100 ms |
| Connections | the database server's connections are 80% used (`error` from 95%) |
| Pool | requests are waiting for one of this instance's database connections |
| Database role | slonbase connects as a PostgreSQL superuser |
| Sync, sync of another instance | changes made through one instance don't reach another, as behind a pooler in transaction mode (see [behind a pooler](configuration.md#behind-a-pooler)) |
| Storage | the file storage can't be reached (`error`) |
| Shared storage | several instances keep files on their own disks |
| Backups | none yet, or the last is a week old or more; `info` when they aren't scheduled, kept only on this server, or not encrypted |
| SMTP | mail is off, so verification, password reset and OTP emails only reach the logs |
| Application URL | it's a local address, or `http://` for a public one |
| Rate limits | they're off, or the shared counting in the database failed recently |
| Sign-in lockout | it's off (`attempts: 0`) |
| Trusted proxy | proxy headers are read without `trustedProxy.peers` |
| SQL console | it's on (`info`) |
| Logging | request logging is off, the figures leave some requests out (`info`), or entries were dropped |
| Automations | record changes have waited over a minute to start automations |
| Errors | errors were logged in the last 24 hours |

The page also lists everything `GET /api/settings/warnings` returns (open API rules, hooks with
no limits, templates or automations that no longer validate, ...), which slonbase also logs
once at start. Each check links to the page where it is fixed.

## Security checklist

- Serve over HTTPS, and keep slonbase on `127.0.0.1` or a private network.
- Set `trustedProxy` when every request goes through your proxy, and list the proxies'
  addresses in `trustedProxy.peers`, so the headers are believed only from them.
- Restrict superusers to known addresses with `superuserIPs`, and turn on MFA for the
  `_superusers` collection.
- Leave the **SQL console** off unless you need it. It runs any SQL with the database role's
  privileges, and a PostgreSQL superuser role can read server files or run programs
  (`COPY ... PROGRAM`). When it's on, it only reads (one statement at a time, in a read-only
  transaction, at most 5,000 rows, a 30 second timeout) unless you also start slonbase with
  `--sql-console-writes`; leave that off in production, or give slonbase a role that isn't a
  PostgreSQL superuser. Creating or changing view collections also requires
  it, because their queries run with the role's privileges. To give the console fewer
  privileges than slonbase, set [`--sql-console-role`](configuration.md#server-configuration).
- Connect with a role that owns slonbase's database, not a PostgreSQL superuser; Health warns
  when it is one.
- Review API rules: `null` allows superusers only, and `""` allows anyone.
- Keep rate limits on (new installations start with them on), and turn them on for
  installations from before 0.4.2. With several instances, they're counted in PostgreSQL; if
  that fails, each instance counts its share of each limit until it works again, and Health
  says so.
- Keep the sign-in lockout on (on by default since 2.4).
- Look at **Health**: its security checks flag a superuser database role, rate limits or the
  lockout turned off, and an application URL without https.
- Read the [threat model](security.md) for what slonbase protects and what it trusts.
- Keep the config file private (`0600`, which the wizard sets), since it contains the database
  password.
- Set an [encryption key](configuration.md#encrypting-the-settings) (`SLONBASE_ENCRYPTION_KEY`),
  so the settings' secrets and the token signing secret aren't readable in the database, its
  dumps and its backups. Keep it apart from them.
- Report vulnerabilities as described in [SECURITY.md](../SECURITY.md).
