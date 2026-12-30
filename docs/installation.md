# Installation

slonbase is a single binary. It needs a **PostgreSQL 15 or newer** server, which it doesn't
bundle: use one on the same machine, another machine, or a managed service (Amazon RDS, Google
Cloud SQL, Azure, Supabase, Neon, ...). Everything slonbase creates lives in two schemas,
`_slonbase` (system tables) and `slonbase` (your collections), so the database can be shared with
other applications. PostgreSQL 14 is not supported: slonbase 2.8.0 and later refuse to start with
it; 2.7.x still runs on it.

So an installation has two parts: **a database** (a PostgreSQL server, a role slonbase logs in
as, and an empty database owned by it) and **slonbase** (the program, which creates its tables
in that database and a first superuser who signs in to the dashboard). The quick install below
does both in one command; the step-by-step section does the same by hand.

Release builds are static Linux binaries for x86_64 (amd64) and aarch64 (arm64), with
`.deb` and `.rpm` packages and a Docker image. From 2.7.0 there are also **experimental** archives
for [macOS](#macos) (Apple silicon) and [Windows](#windows) (x64): a `.tar.gz` and a `.zip`, not
signed, that you check against the release's checksums. Other platforms can
[build from source](#from-source).

- [Quick install](#quick-install-on-linux-and-macos): one command, on Linux and macOS
- [Step by step on Linux](#step-by-step-on-linux): the same, by hand
- [Docker Compose](#docker-compose) and [Docker](#docker)
- [Hosting platforms](platforms.md): Render, Railway, Fly.io, Coolify, Dokploy
- [Plain binary](#plain-binary), [macOS](#macos), [Windows](#windows) and [from source](#from-source)
- [First-run setup](#first-run-setup)
- [Check that it works](#check-that-it-works) and [troubleshooting](#troubleshooting)
- [Upgrading](#upgrading) and [uninstalling](#uninstalling)

## Quick install on Linux and macOS

On a fresh Debian, Ubuntu, Fedora, RHEL, Rocky or Alma server (amd64 or arm64, with systemd), or
on a Mac with Apple silicon and [Homebrew](https://brew.sh/) (see [macOS](#macos) for what differs):

```sh
curl -fsSL https://slonbase.com/install.sh | sudo sh
```

(Prefer to read it first? `curl -fsSLO https://slonbase.com/install.sh`, look at it, then
`sudo sh install.sh`. It is one shell script.)

If it stops partway (a network failure, a typo in the email), run it again. The role it created
and its generated password are kept in `/var/lib/slonbase-install/install.env` (readable by root only)
until setup succeeds, and the rerun continues from there. The script removes the folder once it has
created the first superuser itself. If you finish the setup in the browser instead (no email given),
the folder stays until you run the script again after the wizard has finished, or remove it with
`sudo rm -rf /var/lib/slonbase-install`.

On a PostgreSQL server that was already there with the `credcheck` extension, which by default
refuses hashed passwords, the script stops, because it doesn't send its role's password in clear
text. Allow hashed passwords and run it again:

```sh
sudo -u postgres psql -c 'ALTER SYSTEM SET credcheck.encrypted_password_allowed = on' \
                      -c 'SELECT pg_reload_conf()'
```

or make the role and database yourself, and give their URL in `SLONBASE_DATABASE_URL`.

After [its questions](#what-it-asks), on Linux it:

1. adds the signed apt or dnf repository and installs the `slonbase` package, so that
   `apt upgrade` and `dnf upgrade` keep it current (first, so that a failed download changes
   nothing in PostgreSQL);
2. installs PostgreSQL from your distribution, if the machine has none. Before it installs
   anything it looks up which version the distribution would give you. If that is older than 15
   (Ubuntu 22.04's is 14: see [PostgreSQL](#1-postgresql)) it offers 18 from postgresql.org, where
   that has packages for the system, and when it asks nothing it stops, unless `SLONBASE_PG_VERSION=18` is set. On RHEL 8 and 9 it enables the
   `postgresql:16` module first. It checks the running server again afterwards;
3. creates a PostgreSQL role `slonbase` and an empty database `slonbase` owned by it, with a
   generated password (it never changes an existing role's password or touches an existing
   database; if the names are taken it stops and tells you how to choose others). On Red Hat's
   family it adds password logins on localhost for that role and database only, ahead of the
   default `ident` lines, and keeps the original file as `pg_hba.conf.slonbase.bak`;
4. creates the first superuser, with your password or a generated one (without an email, you do
   that in the browser instead), saves the database connection in
   `/etc/slonbase/config.toml` (readable only by the `slonbase` user) and starts the service;
5. prints how to reach the dashboard, the email, and a generated password (shown once).

The service listens on `127.0.0.1:8090`, so from your own computer open a tunnel and then
<http://127.0.0.1:8090/_/>:

```sh
ssh -L 8090:127.0.0.1:8090 you@your-server
```

To serve it on a domain with HTTPS, put a reverse proxy in front: see
[deployment](deployment.md#reverse-proxy).

### What it asks

On a new install, run from a terminal, the script asks before it installs anything. Enter takes the
recommended answer, on Linux and macOS alike:

1. **The database:** PostgreSQL on this machine, or the URL of a database you already have.
2. **The PostgreSQL version,** when none is installed: the system's (your distribution's, or 16
   with Homebrew), or 18. Where the distribution ships another version, choosing 18 adds
   [postgresql.org's package repository](https://www.postgresql.org/download/linux/).
3. **The first superuser:** an email, and a password of at least 10 characters or a generated one.
4. **A summary.** Answer `n` and nothing is installed.

Settings, as environment variables before `sudo` (use `sudo env NAME=value sh`). A setting you
give is not asked for. A password or database URL given this way shows in the process list and in
sudo's log, so prefer typing it when asked:

| Variable | |
|---|---|
| `SLONBASE_YES=1` | ask nothing and take the defaults, for scripts that run with a terminal |
| `SLONBASE_EMAIL`, `SLONBASE_PASSWORD` | the first superuser (the password is generated if left out). With `SLONBASE_EMAIL` set, nothing is asked |
| `SLONBASE_PG_VERSION` | the PostgreSQL to install when there is none: `18`, or the system's own version |
| `SLONBASE_DATABASE_URL` | use this PostgreSQL database and install none here, e.g. a managed one: `postgres://user:pass@db.example.com:5432/app?sslmode=require` |
| `SLONBASE_DB_USER`, `SLONBASE_DB_NAME` | the names of the role and database it creates (both `slonbase`) |
| `SLONBASE_BASE_URL`, `SLONBASE_PACKAGE` | another repository, or a local `.deb` or `.rpm` file |

Without a terminal (a provisioning script, say), with `SLONBASE_EMAIL` set or with `SLONBASE_YES=1`, it
asks nothing and takes the defaults. Without `SLONBASE_EMAIL` it then
installs everything but the superuser, and prints the one-time link of the setup wizard instead. Running
it again on a machine that is already set up only installs the newest package.

## Step by step on Linux

What the quick install does, one command at a time, for when you want to choose each step. All
commands run on the server.

### 1. PostgreSQL

Skip this if you have a server already (then you only need step 2 on it, or a managed
database's connection URL).

**Debian, Ubuntu:**

```sh
sudo apt update
sudo apt install postgresql
```

Check the version it would install first: `apt-cache policy postgresql` (Debian 12 and Ubuntu
24.04 give 15 and 16). **Ubuntu 22.04 gives 14, which slonbase refuses.** There, add PostgreSQL's
own repository from [postgresql.org](https://www.postgresql.org/download/linux/ubuntu/) and
install `postgresql-17` (or another 15 or newer) from it, or use a database elsewhere. On such a
system the [one-command installer](#what-it-asks) offers PostgreSQL 18 from the same repository,
or installs it when `SLONBASE_PG_VERSION=18` is set; otherwise it stops before installing
anything.

**Fedora, RHEL, Rocky, Alma:**

```sh
sudo dnf module enable postgresql:16      # RHEL 8 and 9 only; the default stream is too old
sudo dnf install postgresql-server
sudo postgresql-setup --initdb
sudo systemctl enable --now postgresql
```

Check that it runs and is new enough (the number is 150000 or more):

```sh
sudo -u postgres psql -tAc 'SHOW server_version_num'
```

Red Hat's family allows only "ident" logins on localhost by default, which have no password.
In the file shown by `sudo -u postgres psql -tAc 'SHOW hba_file'`, change `ident` to
`scram-sha-256` on the two `host ... 127.0.0.1/32` and `::1/128` lines, then
`sudo systemctl reload postgresql`.

### 2. A role and a database for slonbase

```sh
PW=$(openssl rand -hex 24); echo "$PW"      # keep it: it goes into the connection URL
sudo -u postgres psql -c "CREATE ROLE slonbase LOGIN" \
                      -c "CREATE DATABASE slonbase OWNER slonbase"
sudo -u postgres psql -c '\password slonbase'   # enter it twice
```

`\password` hashes the password before sending it. Written into `CREATE ROLE ... PASSWORD`, it
would reach the server as typed, and could end up in its log. A server with the `credcheck`
extension refuses a hashed password ("password type is not a plain text") unless
`credcheck.encrypted_password_allowed` is `on`.

The role needs to create schemas and tables in its own database; owning the database is enough,
and it does **not** need to be a PostgreSQL superuser. The connection URL is then

```
postgres://slonbase:<the password>@127.0.0.1:5432/slonbase?sslmode=disable
```

(`sslmode=disable` is fine on the same machine. For a database on another machine use
`sslmode=require`, and a password without `@`, `:` or `/`, or percent-encoded.)

Try it before going on:

```sh
PGPASSWORD="$PW" psql -h 127.0.0.1 -U slonbase slonbase -c 'select 1'
```

### 3. Install slonbase

**Debian, Ubuntu:**

```sh
curl -fsSL https://slonbase.com/slonbase.gpg | sudo tee /usr/share/keyrings/slonbase.gpg > /dev/null
curl -fsSL https://slonbase.com/slonbase.list | sudo tee /etc/apt/sources.list.d/slonbase.list
sudo apt update && sudo apt install slonbase
```

**Fedora, RHEL, Rocky, Alma:**

```sh
sudo curl -fsSL -o /etc/yum.repos.d/slonbase.repo https://slonbase.com/slonbase.repo
sudo dnf install slonbase            # accept the signing key when asked
```

The `.rpm` recommends `postgresql-server` 15 or newer, and `dnf` installs recommended packages by
default, so the command above installs a PostgreSQL server on the machine. To use a database
elsewhere instead, add `--setopt=install_weak_deps=False` to `dnf install`. (The `.deb` recommends
`postgresql` 15 or newer, which `apt install slonbase` also installs where the distribution has
one, and not on Ubuntu 22.04; add `--no-install-recommends` to skip it.)

The repositories carry the newest three versions of every [supported release line](https://github.com/ayeshrodz/slonbase/blob/main/SECURITY.md#supported-versions)
(today 2.8.x). To install an older one, or a package file
instead of the repository, download the `.deb` or `.rpm` for your architecture from the
[releases page](https://github.com/ayeshrodz/slonbase/releases), check it against `SHA256SUMS`
(`sha256sum --ignore-missing -c SHA256SUMS`, or see [Verify a download](#verify-a-download)) and install it with `sudo apt install ./slonbase_<version>_amd64.deb`
or `sudo dnf install ./slonbase-<version>-1.x86_64.rpm`.

The package installs a hardened systemd service and starts it, in **setup mode** (nothing is
configured yet). It installs:

| Path | |
|---|---|
| `/usr/bin/slonbase` | the binary |
| `/usr/lib/systemd/system/slonbase.service` | the service (user `slonbase`), enabled and started on install |
| `/etc/default/slonbase` | the service's environment (listen address, log level), `root:slonbase` `0640` |
| `/etc/slonbase/config.toml` | the config file, written by the setup (`0600`), with the folders below |
| `/var/lib/slonbase/` | `storage/` (files), `backups/`, `hooks/`, `migrations/` and `projects/`, each created inside it when first used |

### 4. Set it up

Either **in the browser**: get the one-time link and open it through an SSH tunnel (the service
listens on `127.0.0.1:8090` only):

```sh
sudo journalctl -u slonbase | grep "setup?token"       # prints http://127.0.0.1:8090/_/setup?token=...
ssh -L 8090:127.0.0.1:8090 you@your-server              # on your computer, then open the link
```

enter the connection URL from step 2, then the first superuser's email and a password.

Or **from the command line**, with no browser:

```sh
sudo systemctl stop slonbase
sudo -u slonbase env SLONBASE_SUPERUSER_PASSWORD='choose-a-password' slonbase setup \
    --config /etc/slonbase/config.toml \
    --storage-path /var/lib/slonbase/storage --backups-path /var/lib/slonbase/backups \
    --hooks-dir /var/lib/slonbase/hooks --migrations-dir /var/lib/slonbase/migrations \
    --projects-path /var/lib/slonbase/projects \
    --database-url "postgres://slonbase:$PW@127.0.0.1:5432/slonbase?sslmode=disable" \
    --email you@example.com
sudo systemctl start slonbase
```

### 5. Check it, then secure it

[Check that it works](#check-that-it-works). Then, before real use: put a reverse proxy with
HTTPS in front ([deployment](deployment.md#reverse-proxy)), set the application's public address
in Settings, and set up [backups](deployment.md#backups).

To reach the service from other machines without a proxy (only on a network you trust), set
`SLONBASE_BIND=0.0.0.0:8090` in `/etc/default/slonbase` and `sudo systemctl restart slonbase`.

## Docker Compose

The quickest way if you have Docker and don't want to set up PostgreSQL yourself.
[`compose.yaml`](../compose.yaml) runs slonbase and PostgreSQL 17 together (the database, role and
password are created for you):

```sh
mkdir slonbase && cd slonbase
curl -fsSLO https://raw.githubusercontent.com/ayeshrodz/slonbase/main/compose.yaml
echo "POSTGRES_PASSWORD=$(openssl rand -hex 24)" > .env   # URL-safe, see .env.example for the rest
docker compose up -d
docker compose logs slonbase | grep "setup?token"
```

The first start takes a few seconds: if no link is printed yet, run the last line again.

Compose publishes port 8090 on every network interface of the host. On a server that is open to
the internet, publish it on the loopback address only (`"127.0.0.1:8090:8090"` under `ports:` in
`compose.yaml`) and put a reverse proxy in front, or close the port in the firewall. Until the
first superuser exists, the token in the setup link is all that protects the setup wizard.

Open the printed link (the token in it is required) to create the first superuser. Data lives in
two volumes: `pgdata` (the database) and `slonbase_data` (`/data`: files, backups, hooks and the
config file).

`SLONBASE_VERSION` in `.env` pins a release (`2.8.7`); the default is `latest`. When the image
can't be pulled, or with `docker compose up --build`, Compose builds it from a checkout of the
repository (run it there).

## Docker

The image `ghcr.io/ayeshrodz/slonbase` (amd64 and arm64) contains only the binary. It runs as an
unprivileged user (65532), listens on `0.0.0.0:8090`, keeps everything under the `/data` volume,
and has a health check (`slonbase health`).

```sh
docker run -d --name slonbase -p 8090:8090 -v slonbase_data:/data \
  -e SLONBASE_DATABASE_URL='postgres://user:pass@db.example.com:5432/app?sslmode=require' \
  ghcr.io/ayeshrodz/slonbase:2.8.7
docker logs slonbase 2>&1 | grep "setup?token"
```

Without `SLONBASE_DATABASE_URL` the setup wizard asks for the connection and saves it in
`/data/slonbase.toml`. JavaScript hooks go in `/data/hooks`.

## Plain binary

```sh
curl -LO https://github.com/ayeshrodz/slonbase/releases/download/v2.8.7/slonbase-2.8.7-linux-amd64.tar.gz
tar xzf slonbase-2.8.7-linux-amd64.tar.gz
./slonbase serve      # starts in setup mode and prints the setup link
```

By default it listens on `127.0.0.1:8090` and keeps its config (`slonbase.toml`) and data
(`slonbase_data/`, `slonbase_hooks/`) in the current directory; see
[configuration](configuration.md).

## macOS

**Experimental.** slonbase is built for Apple silicon (M1 and later) and is **not signed or
notarized** (that needs a paid Apple developer account). On an Intel Mac, use [Docker](#docker) or
[build from source](#from-source).

With [Homebrew](https://brew.sh/) installed, run this from your own account:

```sh
curl -fsSL https://slonbase.com/install.sh | sudo sh
```

This install is meant for development on your own Mac. For a server, use Linux, where slonbase
runs as a user of its own:

- slonbase runs as **your** account, so its hooks and anyone who takes over the server can reach
  what you can;
- Homebrew's PostgreSQL lets every local account connect without a password, so on a shared Mac
  others can read the database;
- the download is checked against the release's `SHA256SUMS`, which catches a damaged file but not
  a release that was tampered with (the Linux packages are signed).

It downloads the newest release that has a macOS archive, checks it against `SHA256SUMS`, and:

- installs PostgreSQL 16 (or 18, if you choose it) with Homebrew, unless a `postgresql@15` or newer is already installed,
  and starts it (a server already on port 5432 is used when it is Homebrew's, else the script
  stops and asks for `SLONBASE_DATABASE_URL`);
- creates a role and a database for slonbase;
- puts `slonbase` in `/usr/local/bin`, and keeps the configuration (`slonbase.toml`) and the data
  in `~/slonbase`;
- creates the first superuser, and starts slonbase with a launchd agent, which starts it when you
  log in and restarts it if it stops.

Run the same command to upgrade; back up first ([Upgrading](#upgrading)). It doesn't replace a
newer version with an older one, or an agent that starts another copy of slonbase. An agent it
finds is kept, with any environment variables you added to it.

To remove it: `launchctl bootout gui/$(id -u)/slonbase`, then delete
`~/Library/LaunchAgents/slonbase.plist` and `/usr/local/bin/slonbase`. `~/slonbase` holds your
files and backups; the database stays in PostgreSQL ([Uninstalling](#uninstalling)).

### Installing by hand on macOS

Releases from 2.7.0 carry the archive when its build succeeds: check the release's assets before
you download.

You need a PostgreSQL 15 or newer first. With [Homebrew](https://brew.sh/):

```sh
brew install postgresql@16 && brew services start postgresql@16
"$(brew --prefix postgresql@16)/bin/createdb" slonbase   # an empty database, owned by you
```

Then download, check and start slonbase (`V` is the version, such as `2.8.7`):

```sh
V=2.8.7
curl -fsSLO https://github.com/ayeshrodz/slonbase/releases/download/v$V/slonbase-$V-macos-arm64.tar.gz
curl -fsSLO https://github.com/ayeshrodz/slonbase/releases/download/v$V/SHA256SUMS
grep "macos-arm64.tar.gz" SHA256SUMS | shasum -a 256 -c     # must say: OK
tar xzf slonbase-$V-macos-arm64.tar.gz
./slonbase serve                                            # prints the setup link
```

In the setup wizard use the database URL `postgres://YOUR-MAC-USER@localhost:5432/slonbase?sslmode=disable`
(Homebrew's PostgreSQL trusts local connections, so there is no password). `whoami` prints the
user name. The config (`slonbase.toml`) and the data are kept in the current directory.

- **"Cannot be opened because the developer cannot be verified".** macOS marks files downloaded
  with a browser. A file downloaded with `curl`, as above, isn't marked. After you have checked
  the checksum, you can clear the mark with `xattr -d com.apple.quarantine slonbase`, or allow it in
  System Settings → Privacy & Security → *Open Anyway*.
- **Is this the file the project built?** The checksum above matches the file to `SHA256SUMS`;
  with the [GitHub CLI](https://cli.github.com/), `gh attestation verify slonbase-$V-macos-arm64.tar.gz
  --repo ayeshrodz/slonbase` also shows that GitHub Actions built it from this repository (see
  [verify a download](#verify-a-download)).

### Running it in the background on macOS

Finish the setup wizard first, so that `slonbase.toml` exists, and stop the `slonbase serve`
you started for it (Ctrl+C), so the address is free. Then a launchd agent starts
slonbase when you log in and restarts it if it stops. Save this as
`~/Library/LaunchAgents/slonbase.plist`, with `/Users/you/slonbase` replaced by the folder that
holds `slonbase` and `slonbase.toml`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>slonbase</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/you/slonbase/slonbase</string>
    <string>serve</string>
  </array>
  <key>WorkingDirectory</key><string>/Users/you/slonbase</string>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>/Users/you/slonbase/slonbase.log</string>
  <key>StandardErrorPath</key><string>/Users/you/slonbase/slonbase.log</string>
</dict>
</plist>
```

```sh
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/slonbase.plist   # start it now and at login
launchctl kickstart -k gui/$(id -u)/slonbase                              # restart it (after an upgrade)
launchctl bootout gui/$(id -u)/slonbase                                   # stop it
```

If PostgreSQL isn't up yet when you log in, slonbase exits and launchd starts it again a few
seconds later.

## Windows

**Experimental, for development.** Run production servers on Linux. The archive is built for x64 Windows (10, 11 and Server 2019 or newer; Windows
on Arm runs it through its emulation) and is **not signed**, so Windows may ask before it runs it,
and you check the download yourself, as below. Releases from 2.7.0 carry the archive when
its build succeeds: check the release's assets before you download.

You need a PostgreSQL 15 or newer first, for example from
[postgresql.org](https://www.postgresql.org/download/windows/) or
`winget install PostgreSQL.PostgreSQL.16`. In its `psql` shell, make a role and an empty database
for slonbase:

```sql
CREATE ROLE slonbase LOGIN;
CREATE DATABASE slonbase OWNER slonbase;
\password slonbase
```

(With the `credcheck` extension, see the note on hashed passwords in the Linux step 2 above.)

Then, in PowerShell, download, check and start slonbase (`$v` is the version, such as `2.8.7`):

```powershell
$v = "2.8.7"
$base = "https://github.com/ayeshrodz/slonbase/releases/download/v$v"
Invoke-WebRequest "$base/slonbase-$v-windows-amd64.zip" -OutFile slonbase.zip
Invoke-WebRequest "$base/SHA256SUMS" -OutFile SHA256SUMS
Select-String "windows-amd64.zip" SHA256SUMS      # the expected checksum
(Get-FileHash slonbase.zip -Algorithm SHA256).Hash # must be the same, in any case
Expand-Archive slonbase.zip -DestinationPath slonbase
cd slonbase
.\slonbase.exe serve                               # prints the setup link
```

In the setup wizard use the database URL
`postgres://slonbase:a-long-password@localhost:5432/slonbase?sslmode=disable`. The config
(`slonbase.toml`) and the data are kept in the current directory.

- **"Windows protected your PC" (SmartScreen).** Windows marks files downloaded with a browser.
  A file downloaded with `Invoke-WebRequest`, as above, isn't marked. After you have checked the
  checksum, choose *More info → Run anyway*, or clear the mark with `Unblock-File .\slonbase.exe`.
- **Is this the file the project built?** The checksum above matches the file to `SHA256SUMS`;
  with the [GitHub CLI](https://cli.github.com/), `gh attestation verify ..\slonbase.zip
  --repo ayeshrodz/slonbase` (run from the extracted folder) also shows that GitHub Actions built it from this repository (see
  [verify a download](#verify-a-download)).
- **What differs from Linux.** The dashboard's storage page doesn't show the free disk space.
  slonbase can't set the `0600` mode on the config file (it holds the database password), so keep
  it in a folder only you can read, such as your user profile. PostgreSQL is reached over TCP (no
  Unix sockets).

### Running it as a Windows service

`slonbase.exe` is a console program, so it runs as a service through a service wrapper such as
[NSSM](https://nssm.cc/) (`winget install NSSM.NSSM`). Finish the setup wizard first, so that
`slonbase.toml` exists, and stop the `slonbase.exe serve` you started for it (Ctrl+C), so the
address is free. Then, in an administrator PowerShell, with `C:\slonbase` the folder that
holds `slonbase.exe` and `slonbase.toml`:

```powershell
nssm install slonbase C:\slonbase\slonbase.exe serve
nssm set slonbase AppDirectory C:\slonbase
nssm set slonbase AppStdout C:\slonbase\slonbase.log
nssm set slonbase AppStderr C:\slonbase\slonbase.log
nssm set slonbase AppStopMethodConsole 40000          # wait up to 40 s after Ctrl+C
nssm set slonbase DependOnService postgresql-x64-16   # the name of your PostgreSQL service
nssm start slonbase
```

NSSM stops it with Ctrl+C. slonbase then stops accepting connections and gives open requests
up to five seconds to finish, then running jobs, backups and restores up to 30 seconds; the 40
seconds above let it do that before NSSM ends the process. The
service runs as LocalSystem unless you choose an account (`nssm set slonbase ObjectName`); that
account needs to read and write the folder. `sc.exe create` alone does not work, because it
expects a program written as a service.

## From source

Rust 1.89 or newer:

```sh
git clone https://github.com/ayeshrodz/slonbase && cd slonbase
cargo build --release --locked
./target/release/slonbase serve
```

`--no-default-features` leaves out the JavaScript engine (no `*.pb.js` hooks, a smaller binary).
`docker build .` builds the image from source.

## First-run setup

On first start slonbase has no database configured, so it starts in **setup mode** and prints a
one-time link. The token in it is required, so nobody else who can reach the port can take over
the installation. The wizard:

1. asks for the PostgreSQL connection and tests it (version, permissions, existing installs);
2. creates the system tables in the `_slonbase` schema;
3. creates the first superuser;
4. saves the connection in the config file (`0600`) and switches to normal mode without a
   restart.

When the database URL comes from the environment or a flag (as with Docker Compose), the wizard
skips step 1. When there is no configuration file and no database URL (flag or environment
variable) at start, the process runs with the limits of a new installation on hook code (60
seconds, 128 MB, unless `--hooks-timeout`, `--hooks-memory` or their environment variables set
them) until it restarts. If the wizard then connects to an installation that already exists, the
file it saves has no hook limits, so after the next restart hooks run with the limits that file
sets (none unless you set `hooks.timeout_seconds` and `hooks.memory_limit_mb`, which the settings
warnings report). Restart once after connecting to an existing installation, and set the limits
in the file if you want them. Pointing a new server at a database that already has a slonbase installation
requires signing in as one of its superusers.

The database role needs to create schemas and tables in its database: the owner of the database
is enough; it doesn't need to be a PostgreSQL superuser.

Once set up, slonbase never returns to setup mode. If the database goes down, requests fail with
`503` while it reconnects.

**Headless setup** skips the wizard:

```sh
SLONBASE_SUPERUSER_PASSWORD='...' slonbase setup \
    --database-url 'postgres://user:pass@host:5432/db' --email you@example.com
```

For the packages, run it as the service user, with the folder flags of [step 4](#4-set-it-up) so
the file records the service's folders:

```sh
sudo -u slonbase env SLONBASE_SUPERUSER_PASSWORD=... slonbase setup \
  --config /etc/slonbase/config.toml ...
```

**Lost superuser access?** On the server, `slonbase superuser upsert you@example.com 'new password'`
creates or resets a superuser, and `slonbase superuser otp you@example.com` prints a one-time
password for signing in when MFA is on and emails can't be sent. Pass the same `--config` (or
environment) the server uses; for the packages:
`sudo -u slonbase slonbase superuser upsert you@example.com 'new password' --config /etc/slonbase/config.toml`.
For a project (`--project <name>`), also pass `--projects-path /var/lib/slonbase/projects`: the
packaged service gets its folders from flags, which the configuration file written by setup doesn't
repeat, so a command without them looks for the project's files in the wrong place.

## Check that it works

```sh
curl -s http://127.0.0.1:8090/api/health               # {"code":200,"message":"API is healthy.",...}
sudo systemctl status slonbase                         # active (running); packages
sudo journalctl -u slonbase -n 50                      # its log
```

Then open <http://127.0.0.1:8090/_/> (through the SSH tunnel if the server is remote) and sign
in with the superuser's email and password. The overview shows the installation; **Health** in
the sidebar checks the database, storage and settings.

## Verify a download

Every release lists the SHA-256 of each file in `SHA256SUMS`:

```sh
sha256sum --ignore-missing -c SHA256SUMS                    # Linux
grep "macos-arm64.tar.gz" SHA256SUMS | shasum -a 256 -c    # macOS
```

On Windows, [`Get-FileHash`](#windows) prints the checksum to compare.

Releases after 2.5.1 also carry **attestations**, signed by GitHub, that say which workflow,
commit and run built each file, and a **software bill of materials**
(`slonbase-<version>.spdx.json`, SPDX 2.3): every Rust crate and bundled library in the binary,
with its version, license and checksum, for vulnerability scanners. With the
[GitHub CLI](https://cli.github.com/):

```sh
# this file was built by slonbase's release workflow, from this repository
gh attestation verify slonbase_<version>_amd64.deb --repo ayeshrodz/slonbase
# the same for the container image
gh attestation verify oci://ghcr.io/ayeshrodz/slonbase:<version> --repo ayeshrodz/slonbase
# the SBOM attached to a file
gh attestation verify slonbase_<version>_amd64.deb --repo ayeshrodz/slonbase \
  --predicate-type https://spdx.dev/Document/v2.3
```

The apt and dnf repositories are signed with the key published at
<https://slonbase.com/slonbase.asc> (fingerprint `9569 7FA7 3AFB AC43 E649 62F1 C7DF 885C 74BB 3942`).

## Troubleshooting

| You see | Usually |
|---|---|
| The wizard says it can't connect | The URL is wrong, or PostgreSQL isn't running (`sudo systemctl status postgresql`), or on a Red Hat system the localhost logins still use `ident` (step 1). Test the URL with `psql 'postgres://...'` first. |
| `password authentication failed for user "slonbase"` | The password in the URL is not the role's. Reset it with `sudo -u postgres psql -c '\password slonbase'` and enter the new URL. |
| `the database user lacks the CREATE privilege on this database` (or `permission denied for database` or `for schema`) | The role doesn't own the database: `sudo -u postgres psql -c 'ALTER DATABASE slonbase OWNER TO slonbase'`. |
| `database "slonbase" does not exist` | Step 2 wasn't done, or the name in the URL differs. |
| `address already in use` | Another program uses port 8090: change `SLONBASE_BIND` in `/etc/default/slonbase`. |
| The setup link is lost | `sudo journalctl -u slonbase \| grep "setup?token"`, or restart the service for a new token, or use the headless setup. |
| Setup mode is back after an upgrade | The config file wasn't found: the packages use `/etc/slonbase/config.toml`; a plain binary uses `slonbase.toml` in its working directory. |
| The password is forgotten | See *Lost superuser access* above. |
| Nothing answers from another machine | The service listens on `127.0.0.1` only (by design): use a tunnel or a reverse proxy. |

## Upgrading

Back up first (a slonbase backup, a database dump, or both; see
[deployment](deployment.md#backups)). If several instances share one database, stop all of them
before the steps below and start them afterwards: a migration runs at the first start,
and rolling upgrades aren't supported (the notes for 2.7.1 and 2.7 below say why). Then:

- **Compose:** `docker compose pull && docker compose up -d` (or set `SLONBASE_VERSION`).
- **Docker:** run the new tag with the same volume and environment.
- **Packages:** `sudo apt update && sudo apt upgrade` or `sudo dnf upgrade` with the
  [repositories](#3-install-slonbase) (an installation from a package file
  can add them at any time), or install the new `.deb`/`.rpm` file. The service restarts with
  the new version, and `/etc/default/slonbase` and `/etc/slonbase/config.toml` are kept.
- **Binary:** replace the file and restart.

**Before upgrading from 2.7.x to 2.8.0**, make sure the PostgreSQL server is 15 or newer
(`SHOW server_version_num` is 150000 or more): 2.8.0 doesn't start against 14. Upgrade the server
first (`pg_upgrade`, or a dump and restore into a new server); 2.7.x keeps running on 14 until
then.

A new version applies its system migrations on start, in one transaction under an advisory lock,
so several instances starting at once apply them once, and a failed migration changes nothing.
Downgrading after a migration isn't supported: restore the backup instead. Every change is tested
for upgrades in place from the first release (0.1.0) and from the previous one: CI seeds the
old release with data, starts the new build on it, and checks the data, files, settings, old
passwords and tokens, rules, realtime and backups (`compat/upgrade/run.sh`).

**To 2.8:** stop every instance before starting the new version, and read the notes of each release
after yours in the [changelog](../CHANGELOG.md). These points need a look at your own installation:

- **2.8.0:** PostgreSQL 15 or newer is required (above), and a statement ends after 30 seconds
  unless `database.statement_timeout` says otherwise (migrations, schema changes, imports and
  backups are exempt). Coming from a release before 2.7.5 (or 2.6.3 on 2.6), check rules that use
  `@request.context` or `@request.body`, and clients that write hidden fields.
- **2.8.2:** rules that compare with a missing or empty value match differently, and a JavaScript
  hook on a change that doesn't call `e.next()` now stops the change (validate hooks excepted).
- **2.8.3:** the first start remakes the indexes on email and date fields, which takes time on large
  tables, and stops if two email addresses of a collection now count as one. Check rules that
  compare dates or use `@collection`, OAuth2 providers on private networks, and cron schedules.
  Admins can no longer change where mail and links go, or download backups; owners can. Check
  JavaScript hooks and migrations, and `SLONBASE_*` switches set to `false`, which now override the
  config file.
- **2.8.4:** a backslash in a quoted filter text is an escape. Check stored rules and filters that
  hold one, custom `id` patterns, and `tcp_user_timeout` in the database URL. Code that expands a
  back-relation over a unique relation field now gets one record, not a list.
- **2.8.5:** a rule with a back-relation is refused, and one saved before must be changed. Check
  rules that use `strftime()` or `@request.body.x:length`, clients that sign users in (a busy
  server answers `503`), and OAuth2 sign-ups where an email is required. GitHub sign-in needs
  access to the account's email list. If your PostgreSQL logs may hold a role's password, change
  it as the [changelog](../CHANGELOG.md) says.

**To 2.7.1:** if several instances share one database, stop all of them before you start the new
version: 2.7.1 adds one migration (it stores what each instance reports on Health), and rolling
upgrades aren't supported (see [several instances](deployment.md#several-instances)). A single
instance needs nothing more than the steps above.

**To 2.7:** stop every instance before starting the new version (2.7 stores settings and job
schedules in a form 2.6 doesn't read, so the two must not run side by side). Nothing else needs
doing: what worked on 2.6 works the same way on 2.7.

- **Configuration:** every new setting is off or keeps the old behaviour by default:
  `hooks.timeout_seconds` and `hooks.memory_limit_mb` (limits of hook code), `server.dev`
  (development mode). The connection budget is the same as 2.6's: the connections
  `database.job_connections` reserves for background jobs (2, or 1 of a project's) are part of
  `max_connections`, and requests use them too while no job runs.
- **Cron jobs** made in the dashboard become automations of one step, with their schedules,
  history and settings; `/api/crons` answers as before.
- **Failure notices:** a notice webhook keeps its address. An `https://` one is signed from its
  next save (its receiver may check the signature or ignore it); an `http://` one is sent
  unsigned, as before.
- **A job that calls an `http://` address with a credential header** keeps running; saving a
  change to it needs an `https://` address (or no such header).
- **Rust embedders:** `HooksConfig`, `ServerConfig` and `DatabaseConfig` have new fields; build them
  with `..Default::default()`.

The changelog's **Upgrading** section for 2.7.0 lists the same points.

**Several instances, to 1.7:** upgrade them all together (stop the old ones, then start the
new). Instances before 1.7 rely on a notification sent with each write to deliver realtime
events, which 1.7 no longer sends (see [several instances](deployment.md#several-instances)).

### Trying a release candidate

Before some releases, a release candidate (such as `2.8.0-rc.1`) is published on the
[releases page](https://github.com/ayeshrodz/slonbase/releases) as a pre-release. It is never in
the apt and dnf repositories and never the image's `latest`, so nothing upgrades to it on its own:
installing it is a choice. Try it on a copy of a real installation (restore a backup into a
spare server, say) rather than on the one people depend on, and back up first as for any upgrade.

- **Packages:** download the `.deb` or `.rpm` for your architecture from the candidate's
  release page, check it against its `SHA256SUMS`, and install it over the installed version
  with `sudo apt install ./slonbase_2.8.0-rc.1_amd64.deb` or
  `sudo dnf install ./slonbase-2.8.0-rc.1-1.x86_64.rpm`. The service restarts with it, and the
  configuration is kept.
- **Docker:** use the candidate's tag (`ghcr.io/ayeshrodz/slonbase:2.8.0-rc.1`, or
  `SLONBASE_VERSION=2.8.0-rc.1` with Compose).
- **Binary:** replace the file with the one from the candidate's archive and restart; candidates can have
  [macOS](#macos) and [Windows](#windows) archives too (see the candidate's assets).

Afterwards, `sudo apt upgrade` or `sudo dnf upgrade` moves an installation from the repositories
on to the release when it comes out (the package's version, `2.8.7~rc.1`, sorts before
`2.8.7`), and to a later candidate only if you install it the same way. Going back to the
previous release is the same as after any upgrade: restore the backup.

## Uninstalling

- **Packages:** `sudo apt remove slonbase` / `sudo dnf remove slonbase`. The config and
  `/var/lib/slonbase` are kept (`apt purge` removes them). To remove the repository too:
  `sudo rm /etc/apt/sources.list.d/slonbase.list /usr/share/keyrings/slonbase.gpg` or
  `sudo rm /etc/yum.repos.d/slonbase.repo`.
- **Docker:** remove the container and, if you no longer need it, the `/data` volume.

slonbase never drops the database. To remove its data from PostgreSQL:
`DROP SCHEMA slonbase CASCADE; DROP SCHEMA _slonbase CASCADE;`.
