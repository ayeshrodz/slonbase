# slonbase vs Appwrite

Both are open-source backends you can host yourself, with sign-in, a database, files, realtime and
a dashboard for several projects. Appwrite covers more ground, including functions in many
languages, messaging and website hosting, and runs as a set of containers. slonbase does less, in
one program, and gives you the PostgreSQL tables themselves.

## The short answer

- Want functions in many languages, SMS and push messages, website hosting, or a hosted service?
  **Appwrite.**
- Want one program beside a PostgreSQL that you can query with SQL? **slonbase.**

## Side by side

| | slonbase | Appwrite, self-hosted |
|---|---|---|
| What you run | One binary and a PostgreSQL server | [A Docker Compose stack](https://appwrite.io/docs/advanced/self-hosting/installation): the API, console, realtime, workers and schedulers, a database, Redis and more |
| Server | A process of [tens of megabytes](benchmarks.md#footprint) when idle, and PostgreSQL's own needs | At least 2 CPU cores, 4 GB of memory and 2 GB of swap ([requirements](https://appwrite.io/docs/advanced/self-hosting/installation)) |
| Hosted service | No | Yes, with a free plan |
| Database | PostgreSQL 15 or newer, yours or managed | [PostgreSQL by default](https://appwrite.io/docs/advanced/self-hosting), or MariaDB or MongoDB |
| SQL on your data | Yes: every collection is a table, and the dashboard has an [SQL console](configuration.md#sql-console) you can turn on | [Through Appwrite's API, not SQL](https://appwrite.io/docs/products/databases); managed databases with SQL are part of its cloud |
| Access rules | Rules per collection, in a [filter language](api/filtering.md) | [Permissions](https://appwrite.io/docs/advanced/security/permissions) for users, teams and roles, on tables, rows and files |
| Sign-in | Passwords, OAuth2, one-time codes by email, multi-factor | Those, and also SMS, magic links, passkeys, LDAP and anonymous sessions |
| Your own code | JavaScript hooks, routes and cron jobs inside the server; or Rust | [Functions](https://appwrite.io/docs/products/functions/runtimes) in isolated runtimes: Node.js, Python, Go, PHP, Dart and others |
| Messages | Email, with templates and a designer | Email, SMS and push |
| Website hosting | No: put the site's files behind a web server or a CDN | Sites deployed from Git, server-rendered ones too |
| Projects | Many in one installation, each with a database of its own | Many, in [one organization](https://appwrite.io/docs/advanced/self-hosting) |
| Official clients | [SDKs](sdks.md) for JavaScript and Python | Web, Flutter, Apple, Android, React Native and Unity, and ten server languages |
| License | Apache 2.0 | BSD 3-Clause |

Appwrite's column is from its own documentation, read in December 2026. The server row compares a
process measured in our benchmark with a requirement for a whole server, so read it as an
indication. We haven't benchmarked Appwrite, so there are no speed figures here.

## What working with them is like

**Access.** In Appwrite you grant read, update and delete to users, teams or roles, on a table or
on single rows. In slonbase one rule describes who may see which records, from the data itself:

```text
@request.auth.id != "" && members ?= @request.auth.id
```

**Data.** Appwrite stores your rows in its database and offers them through its API. In slonbase the
table is yours to use as well: join it in a report, replicate it, or change it from another
program, and subscribers are told about the change.

## Which to choose

**Choose Appwrite** when you want its wider set of products, functions in the language you already
use, native mobile SDKs, or its cloud.

**Choose slonbase** when you want fewer parts to run, SQL on your own PostgreSQL, and rules that
follow the data.

There is no importer from Appwrite. The [quickstart](quickstart.md) and the
[live demo](demo.md) are the quickest ways to see whether slonbase fits.

slonbase is an independent project and isn't affiliated with Appwrite.
