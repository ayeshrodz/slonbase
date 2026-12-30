# Features

What slonbase does, by area, with a link to the guide for each. slonbase is a self-hosted backend
platform on PostgreSQL: one Rust binary, with the dashboard built in.

## Data and API

- **Collections as real tables.** Base, auth and view collections with 16 field types, indexes
  (unique, partial and expression ones too) and relations. Each collection is a table in the
  `slonbase` schema: query it with SQL, join it, replicate it. See the [API guide](api.md).
- **A REST API** with filtering, sorting, paging, `expand` for relations, field selection,
  batch requests in one transaction and clear, field-level validation errors.
- **One filter language** for queries and for access rules, compiled to parameterized SQL that
  uses your indexes: relation paths, `@request.*`, `@collection.*`.
- **View collections** from an SQL query, with a live preview while you write it, or
  [materialized](api/data.md#materialized-views): stored, and refreshed on a schedule or on demand.
- **Places, vectors and time series:** sort by what is nearest, find similar records with pgvector,
  and split readings by day, week or month ([guide](api/data.md)).
- **Full-text search,** [aggregates](api/records.md#group-and-total-records), cursor pages, upserts
  by a unique key and [bulk import](api/data.md#bulk-import).
- **[Record history](api/records.md#record-history),** turned on per collection: what each record
  held before and after a change, and which signed-in account or API key made it.
- **Generated fields, exact numbers and constraints** that PostgreSQL enforces
  ([fields](api/fields.md)).
- **Migrations** in JavaScript, each in a transaction, with automigrate ([migrations](migrations.md)).

## Authentication and access

- Password, **OAuth2** (dozens of providers and any OpenID Connect provider), one-time passwords
  and multi-factor sign-in; verification, password reset and email change; new-device alerts and
  impersonation.
- **Roles for superusers:** Owner, Admin, Developer and Viewer, checked on every request, and
  **API keys** for scripts and CI, each with a role, an expiry date and allowed IP addresses.
- **Per-collection API rules,** lockout after failed sign-ins, rate limits with a tester that says
  which rule a request would meet, CORS, superuser IP restrictions and a maintenance mode.

## Realtime

- Subscriptions over SSE with per-subscriber rules, filters and `expand`.
- **Events for every change to a table, whoever makes it:** the API, your own SQL, an auth flow
  or another program. A trigger on each table announces the write.
- **[Topics of your own](api/realtime.md),** sent from SQL or a hook.

## Files

- File fields on disk or any S3-compatible bucket, with thumbnails, protected files and byte
  ranges; Settings shows where files are, how much room there is and what they take.

## The dashboard

- Live record grids, a record editor in a drawer, a schema editor and diagram, API rules, an API
  preview per collection, request logs and the health of the installation.
- **An SQL console** that only reads unless you allow writes, with limits, a schema browser,
  per-installation history and exports.
- **A command center for many projects:** requests per minute, errors, latency, data and
  configuration of every installation on a server (or several), side by side.
- **Make it yours:** thirteen named accents or a colour of your own, light and dark mode, the
  application's name and logo everywhere, **a sign-in page you lay out yourself** and **an email
  designer** with a layout, placeholders and a live preview. Each project has its own.

## Projects and scale

- **Many projects, one server:** each project is an isolated installation with its own users,
  superusers, collections, settings and files, in a PostgreSQL database of its own, on the main
  server or another ([projects](projects.md)).
- **Several instances on one database,** behind any load balancer, with no sticky sessions, and optionally behind PgBouncer. Tested layouts, the connection budget and limits are in the [scaling guide](scaling.md).
  Realtime, schema changes, settings and rate limits are shared through PostgreSQL
  ([deployment](deployment.md)).

## Operations

- Request logs, Prometheus metrics, and a health page.
- **Backups** on a schedule or on demand, to disk or S3, optionally **encrypted**, with one-click
  restore, and **a history of every backup and automation run**: when, how long, how it ended.
- **[Automations](automations.md):** schedules with steps that pass data on (find records, send
  an email template to each, change them, call a URL), made in the dashboard with no code, with
  retries that continue where a run failed. They run on a schedule or **when a record
  changes**, can send **signed webhooks**, and can run functions of hook files.
- **Email templates** sent by automations, from hook files, or by other systems through the API.
- For hook files: **type definitions** for your editor (`slonbase types`), a **development
  mode**, **settings pages** a hook file declares, and time and memory limits on handlers.
- A one-command **installer**, `.deb` and `.rpm` packages from signed repositories, a Docker image
  and Compose file, and setups for Render, Railway, Fly.io, Coolify and Dokploy
  ([installation](installation.md), [platforms](platforms.md)).
- Upgrades tested in place from the first release and from the previous one, and a
  [stability promise](stability.md).

## Extending

- **JavaScript hooks,** routes, cron jobs, migrations and a query builder, with no build step;
  PocketBase's hooks run as they are ([extending](extending.md)).
- **A Rust library API** to embed slonbase in your own program.

## Compatibility

- **[slonbase's JavaScript SDK](https://github.com/slonbase/js-sdk)** for browsers, Node, Bun and Deno, with TypeScript types,
  types generated from your collections (`npx slonbase types`) and `slonbase/admin` for managing a server.
  See the [JavaScript SDK guide](sdks/javascript.md).
- **[slonbase's Python SDK](https://github.com/slonbase/python-sdk)** (`pip install slonbase`, Python 3.10 or later), with a blocking and an asyncio client
  and `sb.admin` for managing a server.
  See the [Python SDK guide](sdks/python.md).
- The **PocketBase JavaScript SDK** works against slonbase's API (tested in CI against PocketBase
  0.43; the Dart SDK uses the same API and is expected to work, but isn't tested), and
  `slonbase import-pocketbase` brings over an existing PocketBase installation, password hashes
  included ([migrating](migrating-from-pocketbase.md), [slonbase and PocketBase](slonbase-and-pocketbase.md)).

## Requirements

PostgreSQL 15 or newer (not bundled), and Linux on x86_64 or aarch64 for the release builds
(experimental archives for development on macOS with Apple silicon and Windows on x64 are there too, see
[installation](installation.md#macos)).
The [quickstart](quickstart.md) takes a bare server to a working backend in a few minutes.
