# Command line

`slonbase` is one binary. With no command it runs `serve`. `slonbase --help` lists the commands,
and `slonbase <command> --help` lists the options of one. This page has all of them.

```
slonbase [OPTIONS] [COMMAND]
```

| Command | What it does |
|---|---|
| [`serve`](#serve) | Start the server (the default) |
| [`setup`](#setup) | Initialise the database and create the first superuser, without the web wizard |
| [`health`](#health) | Check that a local server is healthy |
| [`config`](#config) | Read and change the server's configuration |
| [`superuser`](#superuser) | Create, update, delete or sign in a superuser |
| [`import-pocketbase`](#import-pocketbase) | Import a PocketBase installation |
| [`import-records`](#import-records) | Load CSV or NDJSON into a collection |
| [`migrate`](#migrate) | Apply, revert or write migrations |
| [`types`](#types) | Write `types.d.ts` for your editor |
| [`project`](#project) | Manage projects |
| [`rekey`](#rekey) | Change the key that encrypts the settings |
| [`backup keygen`](#backup-keygen) | Make an offline key for backups |
| [`decrypt-backup`](#decrypt-backup) | Turn an encrypted backup back into its zip |

## Options for every command

These options come before or after the command name, and every command accepts them. Each has an
environment variable (and most a key in the config file); what they mean is in
[configuration](configuration.md#server-configuration). A flag overrides the environment variable,
which overrides the config file, which overrides the default.

An option that takes `true` or `false` needs its value: `--automigrate=true`,
`--hooks-watch=false`, `--require-backup-encryption=true`. `--sql-console`,
`--sql-console-writes`, `--no-compression` and `--dev` also work without a value, meaning
`true`; to turn `--sql-console`, `--sql-console-writes` or `--dev` off where the config file
turns it on, give `false` (`--sql-console=false`, `SLONBASE_SQL_CONSOLE=false`).
`--no-compression` turns compression off, and `--no-compression=false` turns it on, also where
the config file turns it off.

| Option | Environment variable | Default |
|---|---|---|
| **Server** | | |
| `--config <path>` | `SLONBASE_CONFIG` | `slonbase.toml` |
| `--bind <address>` | `SLONBASE_BIND` | `127.0.0.1:8090` |
| `--metrics-bind <address>` | `SLONBASE_METRICS_BIND` | off |
| `--no-compression` | `SLONBASE_NO_COMPRESSION` | JSON answers are gzipped |
| `--dev` | `SLONBASE_DEV` | off (never for production) |
| **Database** | | |
| `--database-url <url>` | `SLONBASE_DATABASE_URL` | none |
| `--database-listen-url <url>` | `SLONBASE_DATABASE_LISTEN_URL` | none |
| `--database-max-connections <n>` | `SLONBASE_DATABASE_MAX_CONNECTIONS` | 16 |
| `--database-ca-file <path>` | `SLONBASE_DATABASE_CA_FILE` | none |
| `--http-ca-file <path>` | `SLONBASE_HTTP_CA_FILE` | none |
| **Security** | | |
| `--security-profile <balanced\|hardened>` | `SLONBASE_SECURITY_PROFILE` | `balanced` |
| `--tls-key-exchange <hybrid\|pq_required\|classical>` | `SLONBASE_TLS_KEY_EXCHANGE` | `hybrid` (`pq_required` when hardened) |
| `--password-hash <bcrypt\|argon2id>` | `SLONBASE_PASSWORD_HASH` | `bcrypt` (`argon2id` when hardened) |
| `--require-backup-encryption=<true\|false>` | `SLONBASE_REQUIRE_BACKUP_ENCRYPTION` | `false` (`true` when hardened) |
| `--encryption-key <key>` | `SLONBASE_ENCRYPTION_KEY` | none |
| **Files and backups** | | |
| `--storage-path <dir>` | `SLONBASE_STORAGE_PATH` | `slonbase_data/storage` |
| `--backups-path <dir>` | `SLONBASE_BACKUPS_PATH` | `slonbase_data/backups` |
| `--backups-encryption-key <passphrase>` | `SLONBASE_BACKUPS_ENCRYPTION_KEY` | none |
| `--backups-recipient <recipient>` | `SLONBASE_BACKUPS_RECIPIENT` | none |
| **SQL console** | | |
| `--sql-console` | `SLONBASE_SQL_CONSOLE` | off |
| `--sql-console-writes` | `SLONBASE_SQL_CONSOLE_WRITES` | off (reads only) |
| `--sql-console-role <role>` | `SLONBASE_SQL_CONSOLE_ROLE` | none |
| `--sql-console-url <url>` | `SLONBASE_SQL_CONSOLE_URL` | none |
| **Hooks and migrations** | | |
| `--hooks-dir <dir>` | `SLONBASE_HOOKS_DIR` | `slonbase_hooks` |
| `--hooks-pool <n>` | `SLONBASE_HOOKS_POOL` | 10 |
| `--hooks-watch=<true\|false>` | `SLONBASE_HOOKS_WATCH` | `true` |
| `--hooks-timeout <seconds>` | `SLONBASE_HOOKS_TIMEOUT` | 0 (no limit) |
| `--hooks-memory <MB>` | `SLONBASE_HOOKS_MEMORY` | 0 (no limit) |
| `--migrations-dir <dir>` | `SLONBASE_MIGRATIONS_DIR` | `slonbase_migrations` |
| `--automigrate=<true\|false>` | `SLONBASE_AUTOMIGRATE` | `false` |
| **Projects** | | |
| `--projects-path <dir>` | `SLONBASE_PROJECTS_PATH` | `slonbase_data/projects` |
| `--project <name>` | `SLONBASE_PROJECT` | none |

`--project <name>` makes `superuser`, `import-pocketbase`, `import-records`, `migrate` and
`types` work on a project instead of the main installation. The other commands ignore it.
`-h`/`--help` prints help and `-V`/`--version` the version.

Keep secrets (`--encryption-key`, `--backups-encryption-key`, passwords) in environment
variables: a flag shows in the process list.

### On a package install

The systemd unit of the Linux packages starts the server with path flags that the config file
doesn't hold:

```
--config /etc/slonbase/config.toml --storage-path /var/lib/slonbase/storage
--backups-path /var/lib/slonbase/backups --hooks-dir /var/lib/slonbase/hooks
--migrations-dir /var/lib/slonbase/migrations --projects-path /var/lib/slonbase/projects
```

A command you run yourself needs the same flags for the directories it uses, or it looks in the
working directory. For example:

```sh
sudo -u slonbase slonbase --config /etc/slonbase/config.toml \
  --migrations-dir /var/lib/slonbase/migrations migrate list
```

Pass the flag for each directory the command uses: `--migrations-dir` for `migrate`,
`--storage-path` for `types` and `import-pocketbase`, and `--projects-path` for `project` and
for `--project`. See [installation](installation.md#check-that-it-works).

## serve

```
slonbase serve [--setup-token <token>]
```

Starts the server. It is what runs when you give no command: it applies pending migrations, loads
the hooks and serves the API and the dashboard on `--bind`.

| Option | Environment variable | |
|---|---|---|
| `--setup-token <token>` | `SLONBASE_SETUP_TOKEN` | Use this one-time setup token (at least 32 characters) instead of a generated one. See [first-run setup](installation.md#first-run-setup). |

## setup

```
slonbase setup --email <email> --password <password>
```

Sets up without the web wizard: initialises the database and creates the first superuser. A
`--database-url` given here is saved to the config file.

| Option | Environment variable | |
|---|---|---|
| `--email <email>` | `SLONBASE_SUPERUSER_EMAIL` | Email of the first superuser (required) |
| `--password <password>` | `SLONBASE_SUPERUSER_PASSWORD` | Password (required); prefer the environment variable, which stays out of your shell history |
| | `SLONBASE_SETUP_DATABASE_URL` | The database URL to use and save to the config file, as `--database-url` does, without showing its password in the process list. `--database-url` overrides it, and it overrides `SLONBASE_DATABASE_URL`, which `setup` uses but doesn't save |

## health

```
slonbase health
```

Exits 0 when the server on `server.bind` answers as healthy, and otherwise exits with an error.
It is meant for container health checks. It fails while the server starts or
can't reach the database. See [monitoring](deployment.md#monitoring).

## config

```
slonbase config show
slonbase config get <key>
slonbase config set <key> [value]
slonbase config unset <key>
slonbase config validate
```

Reads and changes the [server configuration](configuration.md#server-configuration) without
editing the file by hand. Application settings (mail, S3, logs and so on) aren't part of it: change
those in the dashboard. Keys are written as `section.key`, such as `server.bind`.

| Command | What it does |
|---|---|
| `show` | Lists every setting, its value, and whether it comes from the file, from a flag or environment variable, or is the default |
| `get` | Prints one setting |
| `set` | Changes one setting in the file, and creates the file if there is none |
| `unset` | Removes a setting from the file, which gives it its default |
| `validate` | Checks the configuration, addresses and CA files as a start of the server would, without connecting to anything |

```sh
slonbase config set server.bind 0.0.0.0:8090
slonbase config set storage.s3_allow_hosts '["minio.internal"]'
slonbase config set database.url          # asks for it, without showing what you type
```

`set` and `unset` change only that key: comments and the rest of the file stay, as do its owner
and permissions (a file that holds a secret is closed to other users of the machine). A value
the server would refuse is refused, and nothing is written. Restart slonbase to apply a change.

Secrets (`database.url`, `database.listen_url`, `server.sql_console_url`, `server.encryption_key`
and `backups.encryption_key`) are masked by `show` and `get`, and `set` doesn't take them as an
argument: type them when asked, or pipe them in (`set database.url < url.txt`). Changing
`server.encryption_key` here doesn't re-encrypt anything: use [`rekey`](#rekey).

The commands work on the file named by `--config` or `SLONBASE_CONFIG`. Without either they use
the first of `./slonbase.toml`, `/etc/slonbase/config.toml` (wherever the Linux packages made
`/etc/slonbase`) and `~/slonbase/slonbase.toml` (the installer on a Mac), and say which one. As
root, a `./slonbase.toml` that belongs to another user is refused. They see the environment
of your shell, not of the running service. On a package install, use `sudo`:

```sh
sudo slonbase config show
```

The service's path flags and what `/etc/default/slonbase` sets still win over the file there, and
the commands say so.

## superuser

```
slonbase superuser upsert <email> <password>
slonbase superuser update <email> <password>
slonbase superuser delete <email>
slonbase superuser otp <email>
```

Manages superusers directly in the database, using the database of the config.

| Command | What it does |
|---|---|
| `upsert` | Creates a superuser, or sets the password of the one with this email |
| `update` | Sets the password of an existing superuser, and signs out its sessions |
| `delete` | Deletes a superuser. The last one can't be deleted |
| `otp` | Prints a one-time password for signing in when emails can't be sent, for example to pass multi-factor auth. One-time passwords must be on for `_superusers` |

A password given as an argument shows in your shell history and the process list.

## import-pocketbase

```
slonbase import-pocketbase [--no-settings] <source>
```

Imports a PocketBase installation: collections, records with their password hashes, superusers,
OAuth2 links, files and settings. `<source>` is a `pb_data` directory (with `data.db`) or a
PocketBase backup zip. Run it with the server stopped, against a database without those
collections. See [migrating from PocketBase](migrating-from-pocketbase.md#importing-the-data).

| Option | |
|---|---|
| `--no-settings` | Don't import PocketBase's settings (SMTP, S3, ...) |

## import-records

```
slonbase import-records [--format csv|ndjson] [--atomic] [--realtime] <collection> <file>
```

Loads the records of a file into a collection, as the [bulk import API](api/data.md#bulk-import)
does, printing each row that fails. It exits with an error when one did. The server may be
running.

| Option | |
|---|---|
| `--format` | `csv` or `ndjson` (default: by the file's extension) |
| `--atomic` | Load nothing if any row fails |
| `--realtime` | Publish a realtime event for each record |

## migrate

```
slonbase migrate up
slonbase migrate down [count]
slonbase migrate create <name>
slonbase migrate collections
slonbase migrate history-sync
slonbase migrate list
```

Applies, reverts and writes JavaScript [migrations](migrations.md) in `--migrations-dir`.

| Command | What it does |
|---|---|
| `up` | Applies the pending migrations (the server also does when it starts) |
| `down [count]` | Reverts the last applied migrations; `count` defaults to 1 |
| `create <name>` | Writes a new, blank migration file; `name` is what it does, for the file name (for example `add_posts`) |
| `collections` | Writes a migration that recreates every collection as it is now |
| `history-sync` | Forgets applied migrations whose files were deleted |
| `list` | Lists the migration files and whether they're applied |

## types

```
slonbase types [--out <path>]
```

Writes the type definitions of the hook API and of each collection's records, for completion and
checks in an editor. See [types for your editor](extending.md#types-for-your-editor).

| Option | |
|---|---|
| `--out <path>` | Where to write them. Default: `types.d.ts` next to the storage directory |

## project

```
slonbase project list
slonbase project create <name> --email <email> --password <password> [--own-role] [--connect <url>]
slonbase project hosts <name> [hosts...] [--clear]
slonbase project delete <name> [--confirm <name>] [--no-backup]
```

Manages [projects](projects.md): further installations, each in its own database.

| Command | What it does |
|---|---|
| `list` | Lists the projects |
| `create <name>` | Creates a project: a new database on the same server, with its first superuser. The name is lowercase letters, digits and dashes, starting with a letter and not ending with a dash; the project is served at `/p/{name}/` |
| `hosts <name> [hosts...]` | Shows the host names a project is served on besides `/p/{name}/`, or, given host names (for example `shop.example.com`), replaces them |
| `delete <name>` | Backs the project up, then drops its database |

| Option | Command | Environment variable | |
|---|---|---|---|
| `--email <email>` | `create` | `SLONBASE_SUPERUSER_EMAIL` | Email of the project's first superuser (required) |
| `--password <password>` | `create` | `SLONBASE_SUPERUSER_PASSWORD` | Password of the project's first superuser (required); prefer the environment variable |
| `--own-role` | `create` | | Give the project a PostgreSQL role of its own, owning its database. Needs `CREATEROLE` |
| `--connect <url>` | `create` | `SLONBASE_PROJECT_DATABASE_URL` | Connect an existing database, on any PostgreSQL server, instead of creating one on the main server, for example `postgres://user:password@db2.internal:5432/shop`. Deleting the project later leaves that database as it is |
| `--clear` | `hosts` | | Remove all host names |
| `--confirm <name>` | `delete` | | The project's name again; it is asked for when missing |
| `--no-backup` | `delete` | | Don't back the project up first |

See [projects](projects.md#command-line).

## rekey

```
slonbase rekey [--to <key>]
```

Re-encrypts the settings and the token signing secret of the main installation and of every
project, from the current encryption key (or none) to another one (or none, to store them
unencrypted). Stop every instance first, and start them with the new key. See
[encrypting the settings](configuration.md#encrypting-the-settings).

| Option | Environment variable | |
|---|---|---|
| `--to <key>` | `SLONBASE_NEW_ENCRYPTION_KEY` | The new key (32 to 1024 characters; 32 is PocketBase's format). Leave it out to remove the encryption |

## backup keygen

```
slonbase backup keygen [--out <path>]
```

Makes an offline key pair for [backups](configuration.md#backups). It writes the identity file,
the secret half, which belongs away from the server, and prints the recipient (`slonbase1…`) to
set as `backups.recipient` (`SLONBASE_BACKUPS_RECIPIENT`). New backups are then encrypted for it,
and only the identity file can decrypt them, quantum computers included.

| Option | |
|---|---|
| `--out <path>` | Where to write the identity file. It must not exist yet. Default: `slonbase-backup-identity.txt` |

## decrypt-backup

```
slonbase decrypt-backup [--identity <file>] <input> <output>
```

Decrypts an encrypted backup into its zip archive. A backup encrypted with a passphrase is
decrypted with the backups encryption key (`--backups-encryption-key`,
`SLONBASE_BACKUPS_ENCRYPTION_KEY` or `backups.encryption_key`). A backup encrypted for an offline
key needs its identity file.

| Argument or option | |
|---|---|
| `<input>` | The encrypted backup |
| `<output>` | Where to write the archive |
| `--identity <file>` | The identity file (from `slonbase backup keygen`) of a backup encrypted for an offline key |

The command doesn't touch the database, so it works on any machine that has the backup and the
key.
