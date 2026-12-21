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

**The Rust library.** The supported interface of the `slonbase` crate (see [Rust library](rust.md)
and [below](#the-rust-crate)). The minimum supported Rust version can rise in a minor release,
announced in the changelog.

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

## The Rust crate

The supported interface of the `slonbase` crate is `Extensions` and these modules, which the
[Rust library](rust.md) guide uses: `app`, `auth`, `cli`, `core`, `hooks` and `realtime`.
Within a major version, a change that breaks code written against them waits for the next one.

Every other module is internal. It is `pub` only because the `slonbase` binary and the tests
use it, it is hidden from the crate's documentation (`#[doc(hidden)]`), and it can change or go
away in any release.

Some types of internal modules appear in the signatures of the supported ones: `Collection`,
`ApiError`, `RequestInfo`, `Settings`, `Storage`, `Logger`, `Mailer` and `mail::Message`, among
others. A supported module promises that you can use what it gives you (call a method, read a
field of an event, return an error from a hook), and such a type can still be named by its path
when your code needs to. That path, and anything of the type you don't reach through a
supported module, is internal: it may move or change in a release, and the Rust library guide
doesn't use any of them by name.

CI checks the supported interface with `cargo semver-checks` against the baseline release named
in `.github/semver-baseline`, and reports a change that removes or alters something in it. The
baseline is the first release that carries the marking, so the check starts once that release
is tagged (see
[MAINTAINING](https://github.com/ayeshrodz/slonbase/blob/main/MAINTAINING.md#rust-interface-check)).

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
  still runs on it (see [below](#supported-environments-over-time)). CI runs the tests on 15
  and 18 for every code change, and on every version from 15 to 18 for every release and every
  night. Support for a version can end in a minor
  release once the PostgreSQL project's ends, announced a release ahead; otherwise only in a new
  major version.
- **Platforms:** Linux on x86-64 and ARM64, as packages, binaries and the Docker image. The macOS
  (Apple silicon) and Windows (x64) archives are experimental: they are built and smoke-tested
  for every release, but not covered by this promise yet.

## Security fixes

Security fixes go to the newest release of the current major version, and ship as its next
release. An older minor of the same major doesn't get them: upgrading to the newest release of
the major is always safe (see [upgrades](#upgrades)), and CI checks it on every change. When a
new major version comes out, the newest minor of the previous major keeps getting security fixes
for three months: 2.x is supported until three months after 3.0.0. Those fixes are released as
patch versions of that minor (2.9.4), never with new features. There are no long-term support
releases. See [the security policy](../SECURITY.md) for the supported versions and for reporting
a vulnerability.

## Supported environments over time

A minor or patch release never stops supporting an environment (a PostgreSQL version, a
platform), so the upgrade within a major that the policy above relies on is always possible.
Dropping one takes a new major version. The one exception is an environment its own project no
longer supports: it can be dropped in a minor release, after at least one release that logs a
deprecation warning on it. PostgreSQL 14, past its end of life in November 2026, deprecated in
2.7.4 and refused from 2.8.0, is such a case.
