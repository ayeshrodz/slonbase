# Stability

Since 1.0, slonbase follows [Semantic Versioning](https://semver.org/) for everything this page
lists: within a major version, an upgrade doesn't break what works. A breaking change waits for the next major version, and
the changelog lists it with what to do.

Before 1.0 (0.x), a minor version could break things; each one's **Upgrading** section in the
changelog says what. Upgrading from 0.8 to 1.0 breaks nothing.

## What's covered

**The HTTP API.** The endpoints in the [API guide](api.md), their parameters, the shape of their
responses, and the error format (`status`, `message`, `data`). The filter and sort syntax, the
API rule syntax, field types and their JSON values, tokens, and the realtime protocol. What the
PocketBase JavaScript SDK uses keeps working with them (the Dart SDK uses the same API and is
expected to, but isn't tested).

**Configuration.** Command-line flags, `SLONBASE_*` environment variables, the config file's
keys (see [configuration](configuration.md)), and the application settings (`GET/PATCH
/api/settings`): their names, their meaning and their defaults. A new setting starts with a
default that keeps the old behavior.

**Your data.** Collections are PostgreSQL tables you own; slonbase changes them only when you
change the collection. The `_slonbase` schema is migrated forward on start, by any later release
of the same major version. Files keep their storage layout, locally and in S3. A backup made by a
release restores on any later release of its major version, encrypted ones included.

**JavaScript hooks and migrations.** The globals and hooks in [extending](extending.md#javascript-hooks)
and [migrations](migrations.md), with their arguments and return values. Hooks and migrations
written for 1.0 run on every later release of the same major version.

**The Rust library.** The public API of the `slonbase` crate (see [Rust library](rust.md)).
The minimum supported Rust version can rise in a minor release, announced in the changelog.

**Metrics.** The names and labels of the Prometheus metrics. New metrics and labels can appear.

## What isn't

- **The dashboard.** It changes freely: pages move, controls change, things get redesigned. It
  only uses the public API, so anything it does stays possible through the API.
- **The wording** of log messages, error messages and emails (their meaning stays; the text can
  improve). Match on status codes and fields, not on messages.
- **The `_slonbase` schema's tables.** Read them if you like, but they're slonbase's: they can
  change in any release, and writing to them isn't supported.
- **Anything undocumented**, and anything a guide marks as experimental.
- **Fixes.** When slonbase behaves differently from what the documentation says, the fix is not a
  breaking change, even if something relied on the bug. Security fixes in particular can
  tighten behavior in any release, explained in the changelog.

## What isn't a breaking change

New endpoints, new fields in responses, new optional parameters, new settings (with defaults
that keep the old behavior), new hooks and new globals. Clients should ignore fields they don't
know.

## Deprecations

Something to be removed is first deprecated in a minor release: the changelog says so and what
to use instead, the documentation marks it, and using it logs a warning. It keeps working
until the next major version.

## Upgrades

Upgrade from any release straight to the latest: stop the old version, start the new one, and
its migrations run on start (see [installation](installation.md)). Across a major version (1.x
to 2.x, say), read the **Upgrading** section of the changelog for the releases in between first.
CI upgrades a database from the first release (0.1.0) and from the previous one on every code
change, with data and, where that release has projects, a project (the oldest don't).

Downgrades aren't supported: a newer release can migrate the database in ways an older one
doesn't understand. Take a backup before upgrading, and restore it to go back.

## Supported environments

- **PostgreSQL:** every version the PostgreSQL project still supports, from 15. PostgreSQL 14
  reached end of life in November 2026. slonbase 2.8.0 and later refuse to start with it; 2.7.x
  still runs on it. CI runs the tests on 15 and 18 for every code change, and on every version
  from 15 to 18 for every release and every night. Support for a version can end once the
  PostgreSQL project's ends, announced a release ahead.
- **Platforms:** Linux on x86-64 and ARM64, as packages, binaries and the Docker image. The macOS
  (Apple silicon) and Windows (x64) archives are experimental: they are built and smoke-tested
  for every release, but not covered by this promise yet.

## Security fixes

The latest minor release gets security fixes. Each earlier minor release keeps getting them
until three months after the next minor release came out, however many releases follow in that
time: 2.4 is supported until three months after 2.5.0, even if 2.6.0 comes out sooner. Fixes for
an older line are released as patch versions of that line (2.4.2), never with new features.
There are no long-term support releases. 2.5 and 2.4 were ended early (see
the security policy). See [the security policy](../SECURITY.md)
for reporting a vulnerability.
