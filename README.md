<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg">
    <img alt="slonbase" src="docs/assets/banner-light.svg" width="640">
  </picture>
</p>

<p align="center">
  <strong>An open-source backend you host yourself:</strong> a REST and realtime API, sign-in, files,<br>
  hooks and an admin dashboard for many projects, in one Rust binary.
</p>

<p align="center">
  <a href="https://github.com/ayeshrodz/slonbase/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/ayeshrodz/slonbase/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/ayeshrodz/slonbase/releases"><img alt="Release" src="https://img.shields.io/github/v/release/ayeshrodz/slonbase?display_name=tag&sort=semver&color=4f7a6c"></a>
  <a href="https://github.com/ayeshrodz/slonbase/pkgs/container/slonbase"><img alt="Docker image" src="https://img.shields.io/badge/ghcr.io-slonbase-4f7a6c?logo=docker&logoColor=white"></a>
  <img alt="PostgreSQL 15+" src="https://img.shields.io/badge/PostgreSQL-15%2B-336791?logo=postgresql&logoColor=white">
  <img alt="Rust" src="https://img.shields.io/badge/Rust-1.89%2B-b7410e?logo=rust&logoColor=white">
  <a href="LICENSE"><img alt="Apache 2.0 license" src="https://img.shields.io/badge/license-Apache--2.0-4f7a6c"></a>
</p>

<p align="center">
  <a href="https://slonbase.com/">Website</a> ·
  <a href="https://slonbase.com/docs/">Documentation</a> ·
  <a href="https://demo.slonbase.com/_/">Live demo</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#how-it-compares">Comparisons</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="ROADMAP.md">Roadmap</a>
</p>

<p align="center">
  <img alt="A short tour of the slonbase dashboard: signing in, the overview, then a collection's records in the live grid" src="docs/assets/demo.webp" width="900">
</p>

You define your data in a dashboard, and slonbase gives you the API, accounts, access rules,
realtime updates and file storage for it. Every collection is a real table in a PostgreSQL database
you own, so SQL, `pg_dump`, replicas and reporting tools work on it as they always have.

- **Realtime for every change**, whether it came from the API, your SQL or another program. Each
  subscriber gets only what the rules allow.
- **Many projects in one installation**, each with its own database, users, settings and files.
- **Several instances on one database**, behind any load balancer, with no sticky sessions.
- **One program to run** beside PostgreSQL 15 or newer, on your own server or a managed one.
- **Compatible with PocketBase:** its JavaScript SDK works as it is, most hooks run unchanged, and an
  importer brings the data over.

## Quick start

**On a Linux server** (Debian, Ubuntu, Fedora, RHEL, Rocky or Alma), or a Mac with Apple silicon:

```sh
curl -fsSL https://slonbase.com/install.sh | sudo sh
```

This installs PostgreSQL if the machine has none, creates the database, installs slonbase from its
signed package repository and creates your first superuser. It asks a few questions first (Enter
takes the recommended answer), then prints the dashboard's address, and the password if it
generated one; without an email you create the superuser in the browser. If the machine has no PostgreSQL and its distribution
offers one older than 15, as Ubuntu 22.04 does, it offers 18 from postgresql.org, where that has
packages for the system. When it asks nothing (no terminal, `SLONBASE_EMAIL` or `SLONBASE_YES=1`), it stops before installing
anything, unless `SLONBASE_PG_VERSION=18` is set.

On a Mac it needs [Homebrew](https://brew.sh/) and is
[experimental](docs/installation.md#macos), for development: it installs the release's binary, not a
package.

slonbase then listens on the machine itself only. On a Linux server the script shows the SSH tunnel that opens the
dashboard on your computer, and the [production guide](docs/deployment.md#reverse-proxy) covers HTTPS
on your own domain.

**With Docker**, together with a PostgreSQL server:

```sh
mkdir slonbase && cd slonbase
curl -fsSLO https://raw.githubusercontent.com/ayeshrodz/slonbase/main/compose.yaml
echo "POSTGRES_PASSWORD=$(openssl rand -hex 24)" > .env
docker compose up -d
docker compose logs slonbase | grep "setup?token"
```

Open the printed link to create your first superuser. If nothing is printed yet, wait a few seconds
and run the last line again. The dashboard is then at
`http://localhost:8090/_/` and the API at `http://localhost:8090/api/`.

**Other ways to install**

| Way | Where |
|---|---|
| Hosting platforms | [Render](docs/platforms.md#render), [Railway](docs/platforms.md#railway), [Fly.io](docs/platforms.md#flyio), [Coolify](docs/platforms.md#coolify) and [Dokploy](docs/platforms.md#dokploy), with a PostgreSQL database (on Fly.io you create it separately) |
| Packages | Signed [apt and dnf repositories](docs/installation.md#3-install-slonbase), for x86_64 and aarch64 |
| Binaries | On the [releases](https://github.com/ayeshrodz/slonbase/releases) page: static ones for Linux, and experimental ones, for development, for [macOS](docs/installation.md#macos) (Apple silicon) and [Windows](docs/installation.md#windows) (x64) |
| Your own PostgreSQL | Any server from version 15, managed ones included: see [installation](docs/installation.md) |

To look around first, open the [live demo](https://demo.slonbase.com/_/): the sign-in form is already
filled in ([what you can try](docs/demo.md)).

## Use it from your app

There are SDKs for [JavaScript and TypeScript](docs/sdks/javascript.md) (`npm install slonbase`) and
[Python](docs/sdks/python.md) (`pip install slonbase`), and any HTTP client works. With a `users` and
a `posts` collection:

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://localhost:8090");
await sb.collection("users").authWithPassword("ann@example.com", "secret123");

// a filtered page of records, each with its author
const posts = await sb.collection("posts").getList(1, 20, {
  filter: "published = true",
  expand: "author",
});

// every change from now on, whoever makes it
await sb.collection("posts").subscribe("*", (e) => console.log(e.action, e.record.title));
```

The same data is a table, so this reaches the subscriber above as well:

```sql
UPDATE slonbase.posts SET title = 'Edited in SQL' WHERE id = 'post00000000001';
```

New to slonbase? The [quickstart](docs/quickstart.md) makes a first collection, and the
[web app guide](docs/web-app.md) builds a small app with sign-up, files and live updates.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/how-it-works-dark.svg">
    <img alt="Your app sends requests to slonbase, which keeps records in PostgreSQL, one table per collection, and files on disk or S3" src="docs/assets/diagrams/how-it-works-light.svg" width="760">
  </picture>
</p>

## Features

| Area | What you get |
|---|---|
| **[Data and API](docs/api.md)** | Base, auth and view collections with 16 field types. Filters, sorting, relations, full-text search, totals, upserts, and batches in one transaction |
| **[Vectors, places, time](docs/api/data.md)** | Vector search with pgvector, places and shapes, time series, materialized views, bulk import, and an optional [history of each record](docs/api/records.md#record-history) |
| **[Sign-in](docs/api/auth.md)** | Passwords, OAuth2 (Google, Apple, GitHub, Microsoft and many more, or any OpenID Connect provider), one-time codes, multi-factor, email flows |
| **[Access rules](docs/api/filtering.md)** | One rule per action on each collection, in the same small language as filters, compiled to parameterized SQL |
| **[Realtime](docs/api/realtime.md)** | Subscriptions to a collection, a record or a filter, and topics of your own, sent from SQL or a hook |
| **[Files](docs/api/files.md)** | On disk or any S3-compatible bucket, with thumbnails, protected files and byte ranges |
| **[Hooks](docs/extending.md)** | JavaScript for requests, records, routes and cron jobs, with no build step, type definitions for your editor, and time and memory limits. Or embed slonbase as a [Rust library](docs/rust.md) |
| **[Automations](docs/automations.md)** | Steps made in the dashboard that run on a schedule or when a record changes: find and change records, send email templates, call signed webhooks |
| **[Dashboard](docs/dashboard.md)** | Records, schema, rules, logs, health and an SQL console. An email designer and a sign-in page with your own name, colours and logo |
| **[Projects](docs/projects.md)** | Isolated backends side by side, watched from one command center |
| **[Team access](docs/dashboard.md)** | Owner, Admin, Developer and Viewer roles, and API keys with a role, an expiry date and allowed addresses |

The [feature list](docs/features.md) has all of it.

## Screenshots

| Records | Schema |
|---|---|
| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/records-dark.webp"><img alt="A collection's records in a live grid" src="docs/assets/screenshots/records-light.webp"></picture> | <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/schema-dark.webp"><img alt="The schema editor: a collection's fields" src="docs/assets/screenshots/schema-light.webp"></picture> |
| **API rules** | **SQL console** |
| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/rules-dark.webp"><img alt="A collection's API rules" src="docs/assets/screenshots/rules-light.webp"></picture> | <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/sql-dark.webp"><img alt="The SQL console: tables and columns, a highlighted query and its results" src="docs/assets/screenshots/sql-light.webp"></picture> |
| **Projects** | **Automations** |
| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/projects-dark.webp"><img alt="Every project side by side: requests per minute, errors, latency and data" src="docs/assets/screenshots/projects-light.webp"></picture> | <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/automation-editor-dark.webp"><img alt="An automation being edited: its schedule and its first step" src="docs/assets/screenshots/automation-editor-light.webp"></picture> |

<details>
<summary>More of the dashboard</summary>

| Overview | Record editor |
|---|---|
| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/overview-dark.webp"><img alt="The overview: requests, collections and health" src="docs/assets/screenshots/overview-light.webp"></picture> | <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/editor-dark.webp"><img alt="A record open in the drawer beside the grid" src="docs/assets/screenshots/editor-light.webp"></picture> |
| **Logs** | **Email designer** |
| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/logs-dark.webp"><img alt="The request logs" src="docs/assets/screenshots/logs-light.webp"></picture> | <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/mail-dark.webp"><img alt="The email designer: the layout and each template, with a live preview" src="docs/assets/screenshots/mail-light.webp"></picture> |
| **Schema diagram** | **Appearance** |
| <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/diagram-dark.webp"><img alt="The schema diagram: every collection with its fields and relations" src="docs/assets/screenshots/diagram-light.webp"></picture> | <picture><source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/settings-dark.webp"><img alt="Appearance settings: colour mode, accents and a preview" src="docs/assets/screenshots/settings-light.webp"></picture> |

</details>

## How it compares

Each page puts the two side by side and says when the other one is the better choice.

| Next to | In short |
|---|---|
| [PocketBase](docs/slonbase-and-pocketbase.md) | The same way of working, on PostgreSQL instead of SQLite. PocketBase has fewer moving parts |
| [Supabase](docs/slonbase-vs-supabase.md) | Both on PostgreSQL. slonbase is one program with many projects; Supabase is a set of services, with a hosted option |
| [Firebase](docs/slonbase-vs-firebase.md) | Your own server and SQL, against a hosted platform with offline data and push messages |
| [Appwrite](docs/slonbase-vs-appwrite.md) | Fewer parts and your own tables, against a wider set of products |
| [PostgREST](docs/slonbase-vs-postgrest.md) | A whole backend, against a lean REST layer over a schema you manage |

## Moving from PocketBase

```sh
slonbase import-pocketbase /path/to/pb_data     # or a backup .zip
```

This brings over collections, records, files, settings and password hashes, so nobody has to reset a
password. Most `pb_hooks` and `pb_migrations` files run unchanged, and so does code that uses
PocketBase's JavaScript SDK: one test suite runs against slonbase and PocketBase 0.43 in CI, and
another check sends both the same requests and compares the answers ([compat/](compat/)). The Dart
SDK uses the same API and is expected to work, but isn't tested.

Read the [migration guide](docs/migrating-from-pocketbase.md) before you start: it lists what differs.

## Performance

The same machine, the same data and the same HTTP requests, each server at its defaults
(PostgREST with a pool of 16; [method, raw runs and how to repeat them](bench/README.md)):

<!-- bench:summary-async -->
| Scenario | slonbase 2.7 req/s | PocketBase 0.40.6 req/s | PostgREST 16.5 req/s | p99 ms (slonbase / PocketBase / PostgREST) |
|---|--:|--:|--:|--:|
| Health check | 13,003 | 11,570 | 12,325 | 5.3 / 10.7 / 5.8 |
| View one record | 6,217 | 4,835 | 1,848 | 9.9 / 41.7 / 29.0 |
| List 30 records | 2,254 | 513 | 1,371 | 23.8 / 185 / 31.8 |
| List 30, filtered | 2,067 | 57.4 | 1,214 | 25.6 / 820 / 35.0 |
| List 30, expand a relation | 1,209 | 372 | n/a | 38.2 / 254 / n/a |
| Create a record | 2,575 | 2,457 | 1,436 | 18.5 / 58.7 / 29.6 |
<!-- bench:end -->

<!-- bench:notes -->
32 clients, medians of 5 runs of 10s on one machine (11th Gen Intel Core i5-1135G7 @ 2.40GHz, 8 CPUs, 15 GB). slonbase was ahead of PocketBase in 7 of 10 scenarios, up to 36× (filtered lists); level on creating records and sign-in, which bcrypt bounds; behind on single-record reads from one client (0.5×). PostgREST is a leaner program that does much less (no sign-in, files, realtime or dashboard): a 14 MB process against slonbase's 41 MB.
<!-- bench:end -->

These are one machine's numbers; compare within the table, and measure your own workload. Writes use
PostgreSQL's default durability, which waits for the disk at every commit; PocketBase's SQLite
settings don't ([why it matters](docs/deployment.md#postgresql)).

## In production

- **Run it on Linux:** the packages, the binaries or the Docker image. The macOS and Windows builds
  are for development.
- **Stable within a major version.** slonbase follows Semantic Versioning: the API, configuration,
  data, hooks and migrations keep working ([stability](docs/stability.md)). A fix can still change
  how something behaves, so read the [upgrade notes](docs/installation.md#upgrading) first. CI
  upgrades a database from the first release and from the previous one.
- **Backups** on demand or on a schedule you set, to disk or S3, optionally encrypted, and restored
  from the dashboard. Take one before every upgrade.
- **Monitoring:** a health page, request logs and Prometheus metrics
  ([production guide](docs/deployment.md)).
- **Scaling:** tested layouts for several instances, PgBouncer and projects on other servers
  ([scaling](docs/scaling.md)).
- **Verifiable releases:** signed packages, checksums, build attestations and a list of every
  component ([how to check them](docs/installation.md#verify-a-download)).
- **Security fixes** go to the newest release. The [security policy](SECURITY.md) says how to report
  a problem privately, and the [threat model](docs/security.md) what slonbase protects.

## Documentation

Everything is at **[slonbase.com/docs](https://slonbase.com/docs/)**, with search. Good places to
start:

| Build | Run | Understand |
|---|---|---|
| [Quickstart](docs/quickstart.md) | [Installation](docs/installation.md) | [Features](docs/features.md) |
| [Web app guide](docs/web-app.md) | [Configuration](docs/configuration.md) | [Design](docs/design.md) |
| [Realtime API guide](docs/realtime-api.md) | [Production](docs/deployment.md) | [Security](docs/security.md) |
| [API reference](docs/api.md) | [Scaling](docs/scaling.md) | [Stability](docs/stability.md) |
| [SDKs](docs/sdks.md) | [Hosting platforms](docs/platforms.md) | [Benchmarks](docs/benchmarks.md) |
| [Hooks](docs/extending.md) and [migrations](docs/migrations.md) | [Command line](docs/cli.md) | [Changelog](CHANGELOG.md) |

## Contributing

Bug reports, ideas, documentation and code are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) has the
setup and what a pull request needs, the [roadmap](ROADMAP.md) says what comes next, and issues
labelled [`help wanted`](https://github.com/ayeshrodz/slonbase/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22)
are a good place to start. For a question, see [getting help](SUPPORT.md).

```sh
cargo test      # the unit tests; CONTRIBUTING.md has the ones that need PostgreSQL
```

slonbase is built and maintained by [Ayesh Rodrigo](https://ayesh.dev/). If it is useful to you, a
star helps other people find it.

## License

[Apache License 2.0](LICENSE): free to use, change, host and sell services around. The name and logo
are covered by the [trademark policy](TRADEMARKS.md). Contributions stay under the same license, with
a sign-off on each commit and no contributor agreement to sign
([license and contributing terms](docs/licensing.md)). Third-party notices are in [NOTICE](NOTICE).

slonbase is an independent project inspired by [PocketBase](https://pocketbase.io). It isn't
affiliated with or endorsed by PocketBase or its author, and it wouldn't exist without their work.
