# A PocketBase alternative on PostgreSQL

PocketBase stores its data in SQLite, and its author
[doesn't plan to add other databases](https://github.com/pocketbase/pocketbase/discussions/14).
slonbase is for people who like PocketBase's way of working and want PostgreSQL underneath: an
existing PocketBase app can move over with its data, its JavaScript SDK and most of its hooks.

PocketBase is an open-source backend in a single Go binary, with SQLite inside. It inspired
slonbase, and slonbase keeps its API shape so that PocketBase's client SDKs, hooks and data carry
over. Beyond that they are different programs: slonbase is a separate codebase in Rust, built for
PostgreSQL, with its own dashboard and a wider set of features. This page says what is shared,
what differs, and which to pick.

## What is shared

- **The API's shape:** routes, filter and sort syntax, response and error formats, realtime
  protocol. The PocketBase JavaScript SDK works against slonbase and is tested against it in CI
  (PocketBase 0.43); the Dart SDK uses the same API and is expected to work, but isn't tested.
- **JavaScript hooks and migrations:** most `pb_hooks` and `pb_migrations` files run unchanged.
- **The data model:** collections of base, auth and view types, with the same field types and rules.
- **A migration path:** `slonbase import-pocketbase` brings over collections, records, files,
  settings and password hashes. See [migrating](migrating-from-pocketbase.md).

A test suite written with PocketBase's JavaScript SDK runs against both servers in CI (PocketBase
0.43), and a differential runner sends both the same requests and compares the answers. The runner
doesn't yet cover file uploads or realtime events; the SDK suite does. Data from PocketBase 0.23
and later is expected to import, but only 0.43 is tested. The exact differences, and what the
importer does and doesn't bring over, are in [migrating](migrating-from-pocketbase.md).

## What differs

| | slonbase | PocketBase |
|---|---|---|
| Database | PostgreSQL 15+ (yours, or managed) | SQLite, inside the process |
| Your data | Real tables: SQL, replicas, `pg_dump`, reporting tools | A SQLite file |
| Data features | Also vectors, PostGIS shapes, time series, materialized views, record history, aggregates, full-text search and bulk import | Plain fields, `geoPoint` and views |
| Instances | Any number on one database, behind any load balancer | One |
| Projects | Many isolated projects in one installation, with a command center | One installation per process |
| Realtime | Every change to a table, including SQL and other programs | Changes made through the app |
| Dashboard | Its own: SQL console, designers for emails and the sign-in page, branding, command center | Its own, simpler |
| Team | Roles (Owner, Admin, Developer, Viewer) and API keys | Superusers |
| Operations | Job history, encrypted backups, lockout, rate-limit tester, metrics | Backups, logs |
| Extending | JavaScript hooks, or Rust | JavaScript hooks, or Go |
| Deleting a record that others require | Goes through when its cascades remove every record that needs it through a required (or `minSelect`) relation; refused when one outside the cascade does | Refused when a record that the same delete's cascades remove later still needs it through such a relation, so the result depends on the order the cascades run in |
| Moving parts | One binary and a PostgreSQL server | One binary |

## Which to choose

**Choose slonbase** when you want a backend on PostgreSQL: SQL access to your data, several
instances, managed databases and replicas, many projects in one place, or the speed of
PostgreSQL's planner on lists and filters (see the [benchmarks](benchmarks.md)).

**Choose PocketBase** when you want zero moving parts: one file with SQLite inside, nothing else to
run, one small app on one small machine, or you extend it in Go.

## Moving an app over

```sh
slonbase import-pocketbase /path/to/pb_data
```

This imports collections, records, files, settings and password hashes, so your users keep their
passwords. Read [migrating from PocketBase](migrating-from-pocketbase.md) first: it covers the
differences that can matter to an app, and how to try the move on a copy.

Comparing more than these two? See slonbase next to [Supabase](slonbase-vs-supabase.md),
[Firebase](slonbase-vs-firebase.md), [Appwrite](slonbase-vs-appwrite.md) and
[PostgREST](slonbase-vs-postgrest.md).

slonbase is an independent project and isn't affiliated with PocketBase, a project by Gani
Georgiev.
