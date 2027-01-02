# Configuration

slonbase has two kinds of configuration:

- **Server configuration** covers what the process needs before it can reach the database:
  where to listen, the database connection, and local paths. It comes from flags, environment
  variables and a TOML file.
- **Application settings** are stored in the database and shared by every instance: app name
  and URL, mail, S3, backups, logs, rate limits and so on. You change them in the dashboard
  (Settings) or with `PATCH /api/settings`, and they apply right away, without a restart.

## Server configuration

Values come from (highest priority first) command-line flags, environment variables, the config
file, and then the defaults.

| Flag | Environment variable | Config file | Default |
|---|---|---|---|
| `--config` | `SLONBASE_CONFIG` | | `slonbase.toml` |
| `--bind` | `SLONBASE_BIND` | `server.bind` | `127.0.0.1:8090` |
| `--metrics-bind` | `SLONBASE_METRICS_BIND` | `server.metrics_bind` | none (no metrics) |
| `--http-ca-file` | `SLONBASE_HTTP_CA_FILE` | `server.http_ca_file` | none |
| `--database-url` | `SLONBASE_DATABASE_URL` | `database.url` | none (setup mode) |
| `--database-max-connections` | `SLONBASE_DATABASE_MAX_CONNECTIONS` | `database.max_connections` | `16` |
| | | `database.statement_timeout` | `30` (seconds; 0: no limit) |
| | | `database.job_connections` | `2` (1 when `max_connections` is below 8): of `max_connections`, reserved for background jobs while they run; 0 for none |
| `--database-ca-file` | `SLONBASE_DATABASE_CA_FILE` | `database.ca_file` | none |
| `--database-listen-url` | `SLONBASE_DATABASE_LISTEN_URL` | `database.listen_url` | none (the listeners use `database.url`) |
| `--storage-path` | `SLONBASE_STORAGE_PATH` | `storage.path` | `slonbase_data/storage` |
| `--backups-path` | `SLONBASE_BACKUPS_PATH` | `backups.path` | `slonbase_data/backups` |
| `--backups-encryption-key` | `SLONBASE_BACKUPS_ENCRYPTION_KEY` | `backups.encryption_key` | none (not encrypted) |
| `--backups-recipient` | `SLONBASE_BACKUPS_RECIPIENT` | `backups.recipient` | none (see [encryption](#backups)): new backups are encrypted for this offline key |
| `--require-backup-encryption=true` | `SLONBASE_REQUIRE_BACKUP_ENCRYPTION` | `security.require_backup_encryption` | off (on with the hardened profile): refuse to write unencrypted backups |
| `--password-hash` | `SLONBASE_PASSWORD_HASH` | `security.password_hash` | `bcrypt` (`argon2id` with the hardened profile): how new passwords are hashed |
| `--security-profile` | `SLONBASE_SECURITY_PROFILE` | `security.profile` | `balanced` (or `hardened`; see [the profiles](#security-profile-and-post-quantum-tls)) |
| `--tls-key-exchange` | `SLONBASE_TLS_KEY_EXCHANGE` | `security.tls_key_exchange` | `hybrid` (`pq_required` with the hardened profile; or `classical`) |
| | | `security.argon2_memory_mib`, `argon2_iterations`, `argon2_parallelism` | `19` (MiB, 1 to 256), `2` (passes, 1 to 10) and `1` (lanes, 1 to 16): Argon2id's cost for new password hashes |
| `--encryption-key` | `SLONBASE_ENCRYPTION_KEY` | `server.encryption_key` | none (settings not encrypted) |
| `--sql-console` | `SLONBASE_SQL_CONSOLE` | `server.sql_console` | off |
| `--sql-console-writes` | `SLONBASE_SQL_CONSOLE_WRITES` | `server.sql_console_writes` | off (the console only reads) |
| `--sql-console-role` | `SLONBASE_SQL_CONSOLE_ROLE` | `server.sql_console_role` | none (slonbase's own role) |
| `--sql-console-url` | `SLONBASE_SQL_CONSOLE_URL` | `server.sql_console_url` | none (slonbase's own login; a login of its own for the console, see [the SQL console](#sql-console)) |
| `--no-compression` | `SLONBASE_NO_COMPRESSION` | `server.compression` | on ([gzip for JSON](api.md#compression)) |
| | | `storage.s3_allow_hosts` | `[]` (S3 endpoints that may be on a private address, such as a MinIO on the internal network; see [files in S3](configuration.md#s3-endpoints-on-private-networks)) |
| | | `server.oauth2_allow_hosts` | `[]` (OAuth2 providers that may be on a private address, such as an identity server on the internal network; see [OAuth2 providers on private networks](#oauth2-providers-on-private-networks)) |
| | | `server.realtime_max_connections` | `0` (most open realtime connections on this instance; a new one gets `429`; `0`: no limit) |
| | | `server.realtime_max_connections_per_ip` | `0` (most from one client address; set the trusted proxy settings first when behind a proxy; `0`: no limit) |
| | | `server.realtime_idle_timeout_seconds` | `0` (closes a connection that got no event for this long; the default of the hook's `idleTimeout`; `0`: never) |
| | | `server.realtime_max_timeout_seconds` | `0` (closes a connection after this long; the default of `maxTimeout`; `0`: never) |
| | | `server.request_body_timeout_seconds` | `30` (a request body that stops arriving for this long is refused, and `request_body_min_bytes_per_second` is measured over it; `0`: no limit on reading bodies; see [slow request bodies](#slow-request-bodies)) |
| | | `server.request_body_min_bytes_per_second` | `1024` (the average rate a request body must keep, over every such window; `0`: no minimum) |
| | | `server.response_write_timeout_seconds` | `60` (on Linux, a connection whose client takes nothing of what is sent to it for this long is closed: a response, a download or a realtime stream; one that reads slowly is kept, but one that reads very slowly can look the same: in a test with the default, a client reading 1 KB a second was closed, ones reading 5 KB a second or more were not; `0`: no limit) |
| `--hooks-dir` | `SLONBASE_HOOKS_DIR` | `hooks.dir` | `slonbase_hooks` |
| `--hooks-pool` | `SLONBASE_HOOKS_POOL` | `hooks.pool_size` | `10` |
| `--hooks-watch=false` | `SLONBASE_HOOKS_WATCH` | `hooks.watch` | `true` (the flag takes a value: `--hooks-watch=false`) |
| `--hooks-timeout` | `SLONBASE_HOOKS_TIMEOUT` | `hooks.timeout_seconds` | `0` (seconds a JavaScript handler may run; `0`: no limit). `setup` writes `60` into the config file of a new installation |
| `--hooks-memory` | `SLONBASE_HOOKS_MEMORY` | `hooks.memory_limit_mb` | `0` (MB per JavaScript runtime; `0`: no limit). `setup` writes `128` into the config file of a new installation |
| | | `hooks.db_wait_seconds` | `0` (the longest a database read from a hook may take; `0`: no limit) |
| | | `hooks.guard_http` | `false` (`true` refuses hook calls to this server and to private networks, see [extending](extending.md)) |
| | | `hooks.allow_hosts` | `[]` (with `guard_http`: internal hosts that hooks may still call) |
| | | `hooks.files_dir` | none (the one directory hooks may read with `$os.readFile`, `$os.dirFS` and `e.fileFS`; off unless set) |
| `--dev` | `SLONBASE_DEV` | `server.dev` | off ([development mode](extending.md#development-mode)) |
| `--migrations-dir` | `SLONBASE_MIGRATIONS_DIR` | `migrations.dir` | `slonbase_migrations` |
| `--automigrate=true` | `SLONBASE_AUTOMIGRATE` | `migrations.automigrate` | `false` (the flag takes a value: `--automigrate=true`) |
| `--projects-path` | `SLONBASE_PROJECTS_PATH` | `projects.path` | `slonbase_data/projects` |
| | | `projects.max_connections` | `4` |
| `--project` | `SLONBASE_PROJECT` | | none: runs `superuser`, `import-pocketbase`, `migrate` and `types` on this project instead of the main installation ([projects](projects.md#command-line)) |
| `project create --connect` | `SLONBASE_PROJECT_DATABASE_URL` | | none: the existing database a new project uses |
| `serve --setup-token` | `SLONBASE_SETUP_TOKEN` | | random |
| `setup --email`, `--password` | `SLONBASE_SUPERUSER_EMAIL`, `SLONBASE_SUPERUSER_PASSWORD` | | required by `setup` (the password is better in the environment) |
| `setup` | `SLONBASE_SETUP_DATABASE_URL` | | none: the database URL that `setup` uses and saves to the config file ([details](cli.md#setup)) |
| `rekey --to` | `SLONBASE_NEW_ENCRYPTION_KEY` | | none (removes the encryption) |

Settings with no flag or environment variable are set in the config file only. You can edit the
file, or use [`slonbase config`](cli.md#config), which checks a value before it writes it.

Relative paths are relative to the working directory. The Docker image sets
`SLONBASE_CONFIG=/data/slonbase.toml` and keeps the paths under `/data`. The packages pass
`--config /etc/slonbase/config.toml` and paths under `/var/lib/slonbase` in the service file. The
file that `setup` writes keeps the relative defaults, so a command you run yourself on a packaged
install (`project`, `migrate`, `import-pocketbase`) needs the same path flags as the service, such
as `--projects-path /var/lib/slonbase/projects`, or it looks in the working directory.

A config file with every option:

```toml
[server]
bind = "127.0.0.1:8090"
sql_console = false
# sql_console_writes = false   # let the SQL console change data (INSERT, UPDATE, DELETE, DDL)
# compression = false   # don't gzip JSON answers (saves their CPU where bandwidth is free)
# metrics_bind = "127.0.0.1:9090"   # Prometheus metrics at /metrics (not authenticated)
# http_ca_file = "/etc/slonbase/private-ca.pem"   # extra CAs for S3 and OAuth2 providers
# encryption_key = "..."   # encrypts the settings in the database; prefer SLONBASE_ENCRYPTION_KEY
# realtime_max_connections = 0            # most open realtime connections (0: no limit)
# realtime_max_connections_per_ip = 0     # most from one client address (0: no limit)
# realtime_idle_timeout_seconds = 0       # close a stream with no event for this long (0: never)
# realtime_max_timeout_seconds = 0        # close a stream after this long (0: never)
# request_body_timeout_seconds = 30       # refuse a body that stops arriving (0: no limit)
# request_body_min_bytes_per_second = 1024  # and one that trickles in (0: no minimum)
# response_write_timeout_seconds = 60     # close a connection that takes nothing (0: no limit)
# oauth2_allow_hosts = ["keycloak.internal"]  # OAuth2 providers on a private address (default: none)

[database]
url = "postgres://slonbase:secret@127.0.0.1:5432/slonbase"
max_connections = 16
# statement_timeout = 30   # seconds (the default; 0: no limit); ends a statement that runs, or waits for a lock, longer (migrations, schema changes, imports, backups and the hourly cleanups are exempt; behind PgBouncer see scaling.md)
# job_connections = 2      # of max_connections, reserved for jobs while they run (0: none)
# ca_file = "/etc/ssl/certs/rds-global-bundle.pem"

[storage]
path = "slonbase_data/storage"
# s3_allow_hosts = ["minio.internal"]   # S3 endpoints that may be on a private address (default: none)

[backups]
path = "slonbase_data/backups"
# encryption_key = "..."   # encrypts new backups; prefer SLONBASE_BACKUPS_ENCRYPTION_KEY
# recipient = "slonbase1..." # or for an offline key, from `slonbase backup keygen`

[hooks]
dir = "slonbase_hooks"
pool_size = 10
watch = true
timeout_seconds = 0     # a handler that runs longer is stopped; 0 = no limit (e.g. 60)
memory_limit_mb = 0     # per runtime; 0 = no limit (e.g. 128)
db_wait_seconds = 0     # the longest a database read from a hook may take; 0 = no limit (e.g. 30)
guard_http = false      # refuse hook calls ($http.send, fileFromURL) to this server or private networks
allow_hosts = []        # with guard_http: internal hosts hooks may still call
# files_dir = "/var/lib/slonbase/pages"   # the one directory hooks may read ($os.readFile, e.fileFS); off unless set

[migrations]          # see migrations.md
dir = "slonbase_migrations"
automigrate = false

[projects]            # see projects.md
path = "slonbase_data/projects"
max_connections = 4
```

The setup wizard writes `database.url` into this file with `0600` permissions, since it contains
the password. When the URL comes from a flag or the environment, the wizard doesn't change it.

### Database URLs

**Database URLs** use the libpq format, e.g.
`postgres://user:pass@host:5432/db?sslmode=require`. Percent-encode special characters in the
password. `sslmode` can be `disable`, `prefer` (the default) or `require`. TLS checks the server's
certificate against the Mozilla root certificates; for providers with their own CA (such as
Amazon RDS), pass it with `--database-ca-file`.

### Connections

**Connections:** each instance opens up to `max_connections` to PostgreSQL, plus two for
`LISTEN` (realtime and projects), and each [project](projects.md) adds up to `projects.max_connections`
(4) plus one more. N instances and P projects use at most N × (18 + 5 × P) connections, so with several
instances keep the total below the server's `max_connections`: lower the pools, raise the limit,
or use a pooler. Health warns from 80% of the limit. Of `max_connections`,
`database.job_connections` (by default 2, 1 of a project's) are reserved for background jobs
while they run, and requests have the others, so neither waits for the other in the usual case;
0 reserves none. See [the connection budget](scaling.md#the-connection-budget).

### Slow request bodies

A request whose body stops arriving for `server.request_body_timeout_seconds` (30), or arrives
at less than `server.request_body_min_bytes_per_second` (1024) on average over that time, is
cut off and refused, with `408` for record writes, uploads and custom routes (other endpoints
may answer `400`). Only the time spent waiting for the client counts, so an import or a backup
upload of any size takes as long as it takes. A script that pipes an import from a source that
pauses for longer than the timeout needs a higher one.

### Behind a pooler

**Behind a pooler:** a transaction-mode pooler (PgBouncer `pool_mode = transaction`, version 1.21
or newer, with `max_prepared_statements` set) can carry the queries but not `LISTEN`. Set
`database.listen_url` to a direct (or session-mode) URL for the same database: the listeners use
it, and so does ending the session of a hook transaction that passed `hooks.db_wait_seconds`
(the pooler may have no free connection for that; `database.url` is tried when the direct one
can't end it). Everything else goes through `database.url`. Without it the instances stop hearing
each other, and Health shows a **sync** error saying so. See the [scaling guide](scaling.md#d-several-instances-behind-pgbouncer).

### Server logging

**Logging** goes to stderr and is controlled by `RUST_LOG` (default `info`; `warn`, `debug`, and
per-module filters such as `info,slonbase=debug` also work). Requests are logged to the
database too; see [logs](#logs).

### SQL console

**SQL console** (`--sql-console`): the dashboard's SQL page, for superusers. See
[security](deployment.md#security-checklist) before you turn it on.

- **Read-only by default.** It runs one statement at a time, and only reads: `SELECT`, `WITH`,
  `SHOW`, `EXPLAIN`, `VALUES` and `TABLE`, in a `READ ONLY` transaction. PostgreSQL itself
  refuses anything that would write, including a `WITH ... DELETE` or a function that writes.
- **Writes** (`--sql-console-writes`, `SLONBASE_SQL_CONSOLE_WRITES=true`) let it run any
  statement or script (`INSERT`, `UPDATE`, `DELETE`, DDL), in one transaction that commits. Turn
  it on where you need it, not everywhere. A single statement that begins like a read runs once,
  in a writable transaction that is kept if it changed something. It runs to the end, since a
  function may write at any row, so a large read can take longer than with writes off.
- **Limits:** rows come through a cursor (a script's rows past the limit are dropped as they
  arrive), 1,000 by default and at most 5,000 a query (16 MB of
  values); statements stop after 30 seconds, or 5 seconds waiting for a lock; queries are at most
  20,000 characters; two run at a time per instance. Each query gets a connection of its own,
  closed afterwards, so nothing it sets outlives it.
- **A role of its own** (`--sql-console-role`, `SLONBASE_SQL_CONSOLE_ROLE`): the console's
  statements run as this PostgreSQL role (`SET LOCAL ROLE`), so the console can have fewer
  privileges than slonbase. slonbase's role must be a member of it. It guards against mistakes, not against an owner: a statement on slonbase's own connection can switch back with `RESET ROLE`. (Owners can already run hooks and restore backups; to confine a console for real, give slonbase a role that doesn't hold what the console must not reach.) For a console that can only
  read slonbase's data:

  ```sql
  CREATE ROLE slonbase_console NOLOGIN;
  GRANT USAGE ON SCHEMA slonbase TO slonbase_console;
  GRANT SELECT ON ALL TABLES IN SCHEMA slonbase TO slonbase_console;
  ALTER DEFAULT PRIVILEGES IN SCHEMA slonbase GRANT SELECT ON TABLES TO slonbase_console;
  GRANT slonbase_console TO slonbase;   -- slonbase's own role
  -- and, to keep the superusers' password hashes and token keys out of its reach:
  REVOKE SELECT ON slonbase._superusers FROM slonbase_console;
  ```

  A view's query is SQL an owner writes too, so with `--sql-console-role` set it is checked against the role:
  trying one (`dry-run-view`) runs it as the role, and creating a view, changing its query or
  importing one through the API runs the new query as the role (for no rows) and refuses it if
  the role may not read the tables and views it names, or call the functions it calls. A
  function's own body isn't run by that check, so what a function reads isn't checked. The view
  itself is then saved and read as slonbase's role, as every view is. Views written before the
  role was set keep working, and their rules can still change; only a new query is checked.

  The role setting is a guard against mistakes, not a boundary: the connection is still slonbase's
  (`session_user`), so a statement can go back to slonbase's privileges with `RESET ROLE` or
  `SET ROLE`. slonbase logs a warning at startup (and lists it under the dashboard's configuration
  warnings) when the role is set with `--sql-console-writes` and without a login of its own.
  Only owners use the console; treat it as giving them slonbase's own database
  privileges.

- **A login of its own** (`--sql-console-url`, `SLONBASE_SQL_CONSOLE_URL`): a connection URL for
  a PostgreSQL login that has only the privileges the console should have (create it as above
  with `LOGIN`, without the `GRANT ... TO slonbase`, and set its password with psql's
  `\password`). The console's statements,
  and the checks of a view's query (`dry-run-view`, creating or changing a view), then run on
  connections of that login, two at most. A statement can't leave it: unlike `SET ROLE`,
  `RESET ROLE` and `set_config('role', ...)` have nothing to switch back to. This is the setting
  that confines the console against an owner; the role setting guards against mistakes. A
  collections import still checks its new view queries with `--sql-console-role` (inside its own
  transaction, where the console's connections can't see the tables it creates).

  With `--sql-console-url` set, the paragraphs above about the role (the view check and the
  guard against mistakes) don't apply: the console's connections are the login's, and its
  privileges are the limit. If both are set, the login is used and the role is ignored, except
  that a collections import still checks its new view queries with the role. With only the login
  set, an import's new view queries are not checked against any role (a view created or changed
  through the API is, on the login), so set the role as well if imports should be checked. A hosted project doesn't use the
  main installation's login: its console follows `--sql-console-role`. A URL that isn't a
  PostgreSQL URL stops startup; a login that can't connect is logged as a warning at startup.
- Collections are tables in the `slonbase` schema, which the console searches first:
  `SELECT * FROM tasks` works as written.
- Results can be exported from the dashboard as Excel (`.xlsx`), CSV, TSV or JSON: the rows the
  query returned, built in the browser.

### Encrypting the settings

The database holds secrets: the settings' (the SMTP password, the S3 secret keys), the secret
every token is signed with (whoever reads it can sign in as anyone), the OAuth2 providers'
client secrets in auth collections, and the passwords of [projects](projects.md)' own database
roles. With an encryption key, all of them are stored encrypted (AES-256-GCM), so a database
dump, a read-only database role or a backup gives nothing away without the key.

```sh
export SLONBASE_ENCRYPTION_KEY="$(openssl rand -hex 16)"   # 32 characters; keep it safe
slonbase serve
```

- **Key length.** A key of exactly 32 characters is used as the AES key as it is, which is
  PocketBase's scheme, so settings can move between the two. A **longer** key (up to 1024
  characters, random: `openssl rand -base64 48`) is not used directly: every value is sealed
  under a key of its own, derived from it with HKDF-SHA256 and a random salt (stored as
  `v3.…`), and it only opens where it was sealed: the setting, the collection and OAuth2
  provider, or the project and column it belongs to are authenticated with it, so a value
  copied over another field by someone who can write to the database doesn't decrypt there.
  (`v2.…` values, sealed without that, are still read, and `slonbase rekey` rewrites them.) A
  key of exactly 32 characters can't carry this, because its format is PocketBase's. The scheme
  follows from the key's length. To change an installation's key or scheme,
  stop every instance and run `slonbase rekey --to <new key>` (the current key is the one
  configured); it is how the key is rotated. It first connects to the main database and every
  project's and checks that their secrets open, and changes nothing if one can't be reached or
  read. Each database is then re-encrypted in a transaction of its own. If that stops part-way,
  the message says which were changed: run the same command again, with the same current key,
  before starting slonbase. A derived key assumes a random key: a typed passphrase has little
  entropy, whatever its length.
- **Existing installations** are encrypted on the first start with a key (the settings, the
  signing secret, client secrets and project role passwords); tokens stay valid.
- **Every instance**, and the `slonbase` commands you run against the database, need the same
  key. Projects use the main installation's.
- **Without the key, or with another one,** slonbase doesn't start, and says why. A lost key
  can't be recovered: keep it in a password manager or your secrets store, apart from the
  database and its backups.
- **Backups** carry them encrypted, and restore only where the key is the same; a restore that
  can't read them is refused and changes nothing. Restoring a backup made without a key
  encrypts its settings again.
- **Changing or removing the key:** stop every instance, run
  `slonbase rekey --to <new key>` (or `slonbase rekey` with no `--to`, to store them
  unencrypted) with the current key set as usual, then start the instances with the new one.
  It covers the main installation and every project.
- **PocketBase:** the format is `PB_ENCRYPTION`'s, so with the same value as the key, an import
  brings PocketBase's encrypted settings along.

Records themselves aren't encrypted: protect them with the database's own access control, and
encrypted disks and backups.

### Security profile and post-quantum TLS

`[security]` weighs security against performance, for what has a cost. The `balanced` profile
(the default) turns on what costs nothing measurable; `hardened` adds what costs CPU or memory,
or refuses servers that are too old. A setting in the section wins over the profile, and a flag
or an environment variable wins over the file.

```toml
[security]
profile = "balanced"           # or "hardened"; --security-profile, SLONBASE_SECURITY_PROFILE
tls_key_exchange = "hybrid"    # hybrid | pq_required | classical; --tls-key-exchange,
                               # SLONBASE_TLS_KEY_EXCHANGE (hardened: pq_required)
require_backup_encryption = false  # refuse unencrypted backups (hardened: true);
                               # --require-backup-encryption, SLONBASE_REQUIRE_BACKUP_ENCRYPTION
password_hash = "bcrypt"        # bcrypt | argon2id; --password-hash, SLONBASE_PASSWORD_HASH
                               # (hardened: argon2id)
argon2_memory_mib = 19         # Argon2id's memory (1 to 256), passes (1 to 10) and lanes (1 to 16)
argon2_iterations = 2
argon2_parallelism = 1
```

`require_backup_encryption` makes a backup, scheduled or not, fail rather than be written in
the clear when neither `backups.recipient` nor `backups.encryption_key` is set; so does an
unencrypted upload. The Health page and `GET /api/settings/warnings` say so
(`backupsRefused`). See [backup encryption](#backups).

`password_hash` is how a password is hashed when it is set or changed: `bcrypt` (PocketBase's, the
default) or `argon2id` (OWASP's recommendation, `$argon2id$` hashes). Both kinds are always
verified, so turning it on breaks no one, and PocketBase hashes imported into a collection keep
working. With `argon2id`, a bcrypt hash is rewritten as Argon2id in the background right after
its owner signs in with the right password (a plain `UPDATE` of the hash: it doesn't sign
anyone out or run hooks), so accounts move over as they are used; nothing is rehashed back to
bcrypt. (A bcrypt hash of a password longer than 71 bytes stays bcrypt until the password is
changed or reset, because bcrypt reads only 72 bytes; see [security](security.md).) Argon2id
makes guessing a stolen hash slow on GPUs, which bcrypt's 4 KiB of memory doesn't: with the
default cost (19 MiB, 2 passes, 1 lane) a sign-in takes less CPU than bcrypt
cost 10 but holds 19 MiB for its duration. With either setting at most one hash per CPU is
computed at a time (and one more for a superuser's sign-in), one-time passwords' included, the
rest wait, and a request that has waited 5 seconds is answered `503` with `Retry-After`, its password unchecked and not counted as a failed
sign-in. So a burst of logins runs at most that many at once, each using the memory its own
hash asks for (one stored by someone else, or written under a higher setting, may ask for up to 256 MiB). `argon2_memory_mib`
times `argon2_iterations` can't exceed 1024 (256 MiB for 4 passes), the most a hash may ask for
and still be verified.
Raise `argon2_memory_mib` and `argon2_iterations` only after measuring: see
[security](security.md#password-hashes). One-time codes (OTP) stay on bcrypt, being short-lived
and limited in attempts. Going back to `bcrypt` doesn't break accounts either, but an
installation moved back to PocketBase (or exported to it) can't verify `$argon2id$` hashes: let
those users reset their password, or keep `bcrypt` if you may need that.

`tls_key_exchange` is the key exchange of slonbase's TLS connections out: to PostgreSQL, SMTP,
S3, OAuth2 providers and webhooks.

- **`hybrid`** (the default) offers X25519MLKEM768 first: X25519 combined with ML-KEM-768
  (FIPS 203), so a recording of the connection can't be decrypted later by a quantum computer as
  long as one of the two holds. The same first message also carries a classical X25519 share,
  so a server without it connects as before: one that takes X25519 with no extra round trip, one
  that only takes P-256 (PostgreSQL 17 and earlier by default) with the second round trip it
  already needed. It costs about 2 KB and
  a few dozen microseconds when a connection opens; pooled connections stay open, so requests
  don't pay it.
- **`pq_required`** offers X25519MLKEM768 only, over TLS 1.3: a server without it is refused,
  with a TLS error. Use it once every server slonbase connects to supports it. A database on
  another machine must then be reached over TLS: `sslmode=prefer` (the default) is taken as
  `require`, so a server that declines TLS is refused, and `sslmode=disable` is an error (with
  `hostaddr`, it's that address that counts). An SMTP server on another machine must offer
  STARTTLS, or the mail isn't sent, rather than going out in the clear. SMTP's provider is set
  once per process, so after switching to `pq_required` without a restart (or when a program
  embedding slonbase installed its own provider first) mail to such a server is refused until
  that provider offers only X25519MLKEM768. A Unix socket, `localhost` or a loopback address is
  left as it is.
- **`classical`** offers X25519, P-256 and P-384 only, as before 2.7.3. The Health page and
  `GET /api/settings/warnings` list it (`tlsClassical`).

The Health page shows which group a connection to this installation's database negotiates: it
opens one of its own (at most once a minute), so the answer is about slonbase's own connection
even behind a pooler, and a group is shown only once the handshake, certificate check
included, has succeeded. It warns when a database on another machine is reached without TLS.
It's a probe, not a record of every pooled connection: with `sslmode=prefer`, a connection
opened after the probe could still fall back to plain text if the server stopped offering TLS
in between. Use `sslmode=require` when that matters (slonbase checks the certificate and host name
whenever it uses TLS). PostgreSQL offers
X25519MLKEM768 from version 18, built with OpenSSL 3.5 or later, when `ssl_groups` lists it:

```ini
# postgresql.conf (PostgreSQL 18)
ssl_groups = 'X25519MLKEM768:X25519:prime256v1'
```

PostgreSQL 17 and earlier use the one curve of `ssl_ecdh_curve` (P-256 by default), so they
connect with it under `hybrid` and are refused under `pq_required`. slonbase serves plain HTTP:
the TLS of the visitors' connections is your reverse proxy's. Caddy 2.10 and later, and nginx or
HAProxy with OpenSSL 3.5 or later, offer X25519MLKEM768 to browsers that support it.

## Application settings

These are the sections of `GET/PATCH /api/settings`, and of the dashboard's Settings pages.

| Section | What it controls |
|---|---|
| `meta` | `appName` (the browser tab, the sidebar, the sign-in page, emails), `appURL` (email links, OAuth2 redirects), `senderName`, `senderAddress`, `accentColor` (a named accent such as `ocean`, or `#rrggbb`), `hideControls`, and the images `logo`, `logoDark`, `favicon` (ids from Settings → Branding) |
| `smtp` | Outgoing mail: `enabled`, `host`, `port`, `username`, `password`, `authMethod`, `tls`, `localName`. While it's disabled, emails are written to the log. |
| `s3` | File storage in an S3 bucket instead of `--storage-path` |
| `backups` | `cron` (automatic backups), `cronMaxKeep` (3; a value below 1 keeps 1), and `s3` (keep backups in a bucket) |
| `logs` | `maxDays` (5; 0 turns logging off; at most 36500), `minLevel` (0), `logIP` (on), `logAuthId` (off), `maxDataSize` (0: 16 KiB), and slonbase's `excludePaths` (none), `slowRequestMs` (0: off), `maxRows` (0: no limit) |
| `batch` | `enabled` (off), `maxRequests` (50), `timeout` (3 seconds), `maxBodySize` (0: 128 MiB, the most) for `/api/batch` |
| `rateLimits` | `enabled`, `rules` |
| `trustedProxy` | `headers` carrying the client IP, `useLeftmostIP` |
| `superuserIPs` | Addresses or ranges superusers may use |
| `security` | slonbase's: `allowedOrigins` (CORS; `["*"]` by default), `maxUploadMb` (128), `hsts` (off; when on, and with an `https://` `meta.appURL`: the answers of the API, the dashboard and its files carry `Strict-Transport-Security: max-age=31536000; includeSubDomains`, so browsers use HTTPS for the host and **all its subdomains** for a year; off for an `http://` URL; a project served under a path of the main host, `/p/<name>/`, doesn't send it, one on a host name of its own does), `maintenance`, `maintenanceMessage`, `authEmailInterval` (seconds between auth emails to an account, 60), `loginLockout` (`attempts` 10, `minutes` 15; `attempts: 0` turns it off; `accountAttempts` 0, off, also counts an account's failures from every address, see below) |
| `files` | slonbase's: `defaultMaxSize` (bytes, for file fields without a size of their own; 0 is 5 MiB), `thumbs` (off: the original file is served instead of a thumbnail) |
| `realtime` | slonbase's: `topics`, who receives each [custom realtime topic](api/realtime.md#custom-realtime-topics) (`name`, which may end in `*`, and `rule`) |
| `login` | slonbase's: the sign-in page's `layout` (`split`, `centered`, `minimal`), `background` (`none`, `grid`, `asset`) and `backgroundAsset`, `title`, `subtitle`, `logo`, `notice`, `footerLinks` (up to 3, `https:` or `mailto:`), `showPoweredBy` |
| `mailLayout` | slonbase's: `enabled`, `html` (a document with `{CONTENT}` where each email's body goes) |
| `schedule` | slonbase's: `timezone`: `UTC` (default, as in PocketBase) or an IANA name (`Pacific/Auckland`) that cron expressions are read in, for the automatic backups, the cron jobs of hooks and scheduled [automations](automations.md); `pauseJobs` (default `false`): `true` stops the cron jobs made in the dashboard from running on their schedule ("Run now" still works; hook jobs and the backup are not affected) |

Roles and API keys are kept with the settings but only `/api/team` shows and changes them.

Emails fill `{APP_NAME}`, `{APP_URL}`, `{TOKEN}` (and `{OTP}`, `{OTP_ID}`, `{ALERT_INFO}` in their
templates) as PocketBase does, and slonbase's `{APP_LOGO}` (the logo, or the name),
`{APP_LOGO_URL}`, `{ACCENT}` and `{RECORD:field}` (the recipient's fields: escaped in the body,
and in a subject as plain text on one line, at most 200 characters; hidden fields stay empty).

**Uploads.** A request is at most `security.maxUploadMb` (128 MB; backup uploads have no limit,
and a batch is held to its own limit, `batch.maxBodySize`).
The files of a form are held in memory while the record is saved, so slonbase bounds that
memory: a file larger than the biggest limit of the collection's file fields is read and dropped
as it arrives, and not held whole (it fails its field's size check with the same error as
before), and the uploads of all requests together share a budget of 8 times `maxUploadMb` (at
least 512 MB): a request waits, up to a minute, for its share before its body is read, and is
refused with `503` after that. Normal use never meets the budget.

**Lockout.** On by default since 2.4 (10 attempts in 15 minutes): an identity that fails
`security.loginLockout.attempts` password sign-ins from one address within `minutes` gets `429`
until the window ends, even with the right password; a successful sign-in clears the count. It's
counted per account *and* address, so someone elsewhere can't lock a user out; an account's
email and username share one count, and confirming an email change counts as a sign-in. It's
counted in the database, so every instance shares it. `attempts: 0` turns it off (Health then warns).

With `security.loginLockout.accountAttempts` (0, off, by default; higher than `attempts`), an
account's failures are also counted from **every** address together, so a guesser who changes
address for each try is stopped too: past that many in `minutes`, sign-in for the account gets
`429` from everywhere. This is a trade-off, which is why it's off: anyone who knows an email
can use it to lock that user out for the window. Superusers are never locked out this way (they
keep the per-address lockout), so an owner can always sign in to the dashboard, and the lockout
ends by itself after `minutes`. `POST /api/settings/rate-limits/explain` (`{method, path, audience}`)
says which rate-limit rule a request would meet.

**CORS.** Pages on any site may call the API, as with PocketBase (`security.allowedOrigins` is
`["*"]`). List origins (`https://app.example.com`) to allow only those; an empty list allows
none, so browsers only call the API from its own address. **Maintenance** answers `503` with
your message to everyone but superusers (signed in, or with an API key) and `/api/health`.

Secrets (the SMTP password, S3 secrets, OAuth2 client secrets) are never returned by the API.
`POST /api/settings/test/email` and `POST /api/settings/test/s3` check the mail and S3 settings.

### File storage in S3

When `s3.enabled` is set, every instance stores new files in the bucket. You need this when you
run several instances behind a load balancer.

```sh
curl -X PATCH localhost:8090/api/settings -H "Authorization: $TOKEN" -H 'content-type: application/json' \
  -d '{"s3": {"enabled": true, "bucket": "my-files", "region": "eu-west-1",
       "endpoint": "https://s3.eu-west-1.amazonaws.com", "accessKey": "...", "secret": "...",
       "forcePathStyle": false}}'
curl -X POST localhost:8090/api/settings/test/s3 -H "Authorization: $TOKEN" -d '{}'   # 204 when it works
```

Any S3-compatible service works: AWS, MinIO, Cloudflare R2, Backblaze B2, Wasabi or DigitalOcean
Spaces. Use `forcePathStyle: true` for MinIO and other servers addressed by IP or a single host
name. Existing files aren't moved when you switch storage.

An S3 server with a certificate from a private CA (a MinIO on your network, say) needs that CA:
pass its PEM file with `--http-ca-file`. It's trusted besides the usual public roots, for all
outbound HTTPS (S3, and OAuth2 providers on the same network).

**Downloads straight from the bucket.** With `s3.presignedDownloads` on, a file request
gets a redirect to a short-lived signed URL of the bucket instead of the file itself, so the
bytes don't pass through slonbase. The checks stay in slonbase: the file must exist, a protected
file still needs a valid file token, thumbnails are made first, and the download hook runs. The
signed URL makes the bucket answer with the type, disposition and caching slonbase would have
sent. Public files get a URL that stays the same for an hour, so browsers cache them; a protected
file's URL lasts five minutes at most and isn't cached. Clients must be able to reach the S3
endpoint, so this suits a public endpoint (AWS, R2, ...) more than a MinIO on an internal
network. It's off by default, and backups ignore it.

Large files (backups, mostly) are uploaded in 16 MiB parts above 64 MiB, so each part is
retried on its own and objects can pass the 5 GiB a single upload allows. A failed upload is
aborted, so no parts are left behind.

### Logs

Every request is logged at level 0, or level 8 with the error for failed requests. Dashboard
files (and the browser's checks that its copy is current), the redirect from `/` to the dashboard
and successful health checks are skipped; a failed one is logged. slonbase's own warnings and
errors are logged too. Logs are kept for `logs.maxDays` days (5 by default) in an unlogged PostgreSQL table, so
writing them is cheap. They're written in batches in the background, and they don't survive a
PostgreSQL crash. Browse them in the dashboard or with `/api/logs`; `DELETE /api/logs` deletes
every entry. An entry's data is kept
under `logs.maxDataSize` bytes (16 KiB when 0): a larger one keeps the attributes that fit and
is marked `"__pb_truncated__": true`. Paths in `logs.excludePaths` aren't logged unless they
fail with a server error; requests slower than `logs.slowRequestMs` are logged as warnings (and
marked `"slow": true`) whatever `minLevel`; `logs.maxRows` caps the entries kept.

Turning logging off (`maxDays` 0), as a bulk import often does, stores neither requests nor
warnings and errors (they still go to the process's output), so traffic isn't
counted: the overview says so, and Health warns.

#### What the dashboard's figures count

The request figures are counted from these logs, so they count what is logged, in the last 24
hours (rolling, not since midnight), and every place shows the same number:

- **Requests** (the Overview's graph and total, Health, and each installation in the command
  center) are the requests the server answered, from the application and from API clients. They
  leave out the dashboard's own calls: a request whose `Referer` is a page of the dashboard
  (`/_/`, or `/p/{name}/_/` for a project) on the same host is logged with `"dashboard": true`
  and not counted, so opening the dashboard doesn't move the figures. They also leave out the
  requests that aren't logged (above), and they are short by what a setting keeps out: Health
  says so when `minLevel` is above 0 or `excludePaths` is set (*Not every request is counted*),
  and when entries were dropped because the database took them too slowly (*Some log entries were
  dropped*; the queue holds 10,000). The logs list every entry, the dashboard's own included.
- **Errors** are the requests that failed on the server (5xx) and the errors outside requests
  (hooks, jobs, mail). A `401` or `403` is the caller's, so it isn't one.
- **Records** are the records of your collections, without the system ones (the superusers and
  linked sign-in accounts), exact up to 200,000 rows a table; a larger table is taken at
  PostgreSQL's estimate and marked `~`.
- **Latency** (average and 95th percentile, in the command center) is the time the server took
  to answer the counted requests.

### Rate limits

`rateLimits` limits requests per client IP. New installations (and new projects) start with them
on and these rules: `*:auth` 2 requests per 3 seconds, `*:create` 20 per 5 seconds,
`/api/batch` 3 per second and `/api/` 300 per 10 seconds. Installations from before 0.4.2, and
imported ones, start with them off. A rule's `label` is one of:

- `{collection}:{action}` or `*:{action}`, where the action is `list`, `view`, `create`,
  `update`, `delete`, `auth`, `authWithPassword`, `requestOTP`, `file`, and so on;
- `METHOD /path`;
- a path prefix ending in `/`.

Each rule can apply only to `@guest` or `@auth` requests, and allows `maxRequests` per
`duration` seconds per client IP. A `HEAD` request counts as the `GET` of the same path, against
its action's rule or a `GET /path` rule. Over the limit, requests get `429`. Superusers and
`excludedIPs` aren't limited. A single instance counts in memory; with several on one
database, the counters are shared through PostgreSQL, so the limits apply across instances.

### Trusted proxy and superuser IPs

Behind a reverse proxy, every request comes from the proxy's address. Set
`trustedProxy.headers` (e.g. `["X-Forwarded-For"]` or `["X-Real-IP"]`) so logs, rate limits,
auth alerts and `superuserIPs` see the client's address. By default the rightmost
`X-Forwarded-For` address is used, the one your proxy added; `useLeftmostIP` takes the first
one instead, which a client can forge unless every proxy in front overwrites the header.

**`trustedProxy.peers`** (e.g. `["10.0.0.0/8", "192.168.1.5"]`) lists the proxies allowed to set
those headers. With it, the headers are believed only on connections that come from one of those
addresses, so a client that reaches slonbase directly can't forge its address by sending the
header; and in a list of addresses, your proxies' own hops are skipped from the right, so the
client is the first address that isn't one of them. Without it, the headers are believed from
any connection, which is only safe when nothing but the proxy can reach slonbase (Health warns).
Set it.

`superuserIPs` (e.g. `["10.0.0.0/8", "203.0.113.7"]`): when set, superuser requests, superuser
sign-in and the `_superusers` endpoints only work from those addresses.

### Batch requests

`POST /api/batch` (`sb.createBatch()` in the SDKs) runs record creates, updates, upserts and
deletes in one transaction: all of them apply, or none, and the response carries the failing
request's error. It is off by default: enable it with `batch.enabled`, or `/api/batch` answers
`403`. Each request uses the batch's auth and rules and runs the request hooks. The request and
answer formats are in [batch requests](api/records.md#batch-several-writes-at-once).

### Backups

Backups (`/api/backups`, or the dashboard's Backups page) are zip files containing every
collection, the settings, and the local files (unless files are in S3). They don't hold queued
jobs, the history of runs, the request and hook logs, the hooks and migrations directories, or
anything of [projects](projects.md#rebuild-a-server-with-projects). Restoring one replaces
all of that in one transaction, on every instance. It also restores the installation's signing
key and each record's `tokenKey`, so a token issued after the backup stops working only if one
of them had changed since: a restore is not a way to revoke tokens. Changes you made to
collection tables in SQL are not part of a backup: see
[changes made in SQL](deployment.md#changes-made-in-sql).

The database is copied from one snapshot; local files are read afterwards. A file uploaded,
replaced or deleted while a backup runs can be missing from it (deleted ones are counted in the
log), so a restored record can name a file that isn't there.

Backups are kept in `--backups-path`, or in an S3 bucket (`backups.s3`). `backups.cron`
(e.g. `0 3 * * *`) creates them automatically, and `backups.cronMaxKeep` limits how many automatic backups are
kept (the oldest are deleted after each automatic backup, and at once when you lower the number;
manual backups are never deleted). A schedule is read on the clocks of the time zone in `schedule.timezone` (Settings →
Backups → Time zone): UTC until you change it, so `0 3 * * *` runs at 03:00 UTC, which is
16:00 in Auckland in the southern summer; set `Pacific/Auckland` for 03:00 there, daylight saving
time included. A fixed time that the clocks skip (02:30 when they go forward) runs once, right
after the change, and one they repeat (02:30 when they go back) runs once, the first time;
jobs in every hour, such as `*/10 * * * *`, keep to the clock. See [deployment](deployment.md#backups) for how they fit with PostgreSQL's own backups.

**Encryption.** Backups can be encrypted in two ways. Either way they keep their names,
download encrypted, and a copy in a bucket or on a laptop reveals nothing.

- **For an offline key** (`backups.recipient`, `SLONBASE_BACKUPS_RECIPIENT`; the strongest).
  `slonbase backup keygen` writes an identity file (the secret half, readable by its owner only:
  mode `0600`, or on Windows an access list with only its owner) and prints a recipient
  (`slonbase1…`, the public half) to set. New backups are encrypted for it, and only the identity
  file can decrypt them: the server holds the public half only, so someone who takes it over
  can't read the encrypted backups it made (a backup's archive is still plain on its disk while
  it is made, and a restore's while it is applied), and neither can a quantum computer later (the key exchange is
  X25519 combined with ML-KEM-768, FIPS 203). That holds while the identity file stays out of
  their reach. Keep it off the server, in a password manager or a safe, with a copy. To restore,
  the dashboard asks for the identity file and `POST /api/backups/{key}/restore` takes its text as
  `{"identity": "..."}`: it's used for that restore only and never stored, but the server does see
  it then, so a server you no longer trust shouldn't get it. Instead,
  `slonbase decrypt-backup --identity <file> <backup> <archive.zip>` decrypts one on a machine
  you trust. A backup uploaded encrypted for an offline key is stored as it is; it's
  checked when it's restored.
- **With a passphrase** (`backups.encryption_key`, `SLONBASE_BACKUPS_ENCRYPTION_KEY`, at least 12
  characters). The key is derived with Argon2id (64 MiB, three passes: a fraction of a second, once
  per backup or restore). Backups restore on any installation with the same passphrase, and a
  plain backup uploaded there is stored encrypted. Keep the passphrase somewhere other than the
  backups, because a lost one can't be recovered.
  `slonbase decrypt-backup <backup> <archive.zip>` turns one back into its zip.

With both set, new backups are encrypted for the recipient, and the passphrase still opens the
older ones: that's how to move from one to the other. Backups encrypted before 2.7.3 (PBKDF2) still
restore. The keys live in the configuration, never in the database, since the database is what's
backed up. Encryption adds no measurable time to a backup: the archive itself is sealed with
AES-256-GCM as before.

### Auth alerts

`authAlert` (per auth collection, on by default) emails a record when it signs in from an IP
address and user agent it hasn't used before. It isn't sent on the first sign-in, nor on the
first sign-in after a password change. The last 5 devices per record are remembered.

## OAuth2 providers on private networks

A provider's token, user info and key (`jwksURL`) URLs are set in a collection's options, and
slonbase calls them itself. So that they can't be used to reach what only the server can, a
host on a private address (`127.0.0.1`, `10.x`, `192.168.x`, a name that resolves to one...) is
refused unless it is listed in `server.oauth2_allow_hosts` in the configuration file, which
only whoever runs the server can edit:

```toml
[server]
oauth2_allow_hosts = ["keycloak.internal", "10.0.0.5"]
```

List the host as the URLs write it, without a port. A name under a listed one isn't listed.
Public providers (Google, GitHub, Microsoft...) need nothing. Metadata-service addresses
(`169.254.169.254` and the like) are never allowed, and redirects are checked like the URL
they came from; a listed host may only redirect to listed hosts. A sign-in refused for this is
logged as `an OAuth2 provider's address was refused`.

Requests to providers that aren't listed don't use the proxy of `HTTP_PROXY` or `HTTPS_PROXY`,
which would resolve the name itself. When the server only reaches the internet through such a
proxy, list the provider's hosts: their requests go through it.

## S3 endpoints on private networks

The S3 endpoint is a setting, and a project's admin can change it. So that it can't be used to
reach what only the server can (other services on its network, its own loopback), an endpoint on
a private address (`127.0.0.1`, `10.x`, `192.168.x`, a name that resolves to one...) is refused
unless its host is listed in `storage.s3_allow_hosts` in the configuration file, which only
whoever runs the server can edit:

```toml
[storage]
s3_allow_hosts = ["minio.internal", "10.0.0.5"]
```

Public endpoints (AWS, Cloudflare R2, Backblaze...) need nothing. Metadata-service addresses
(`169.254.169.254` and the like) are never allowed.
