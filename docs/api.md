# API

slonbase serves a REST API for your collections, auth and files, and a realtime stream of their
changes. The dashboard's API preview shows the endpoints of each of your collections, with
examples. Use any HTTP client, or [slonbase's JavaScript SDK](https://github.com/slonbase/js-sdk) (`npm install slonbase`)
or its [Python SDK](https://github.com/slonbase/python-sdk) (`pip install slonbase`).
PocketBase's [JavaScript SDK](https://ganigeorgiev.com/pocketbase/js-sdk) works too: a [test suite](../compat/) runs it against
slonbase and PocketBase 0.43 in CI. For Dart, use PocketBase's [Dart SDK](https://ganigeorgiev.com/pocketbase/dart-sdk), which is
expected to work but isn't tested.

```js
import Slonbase from "slonbase";

const sb = new Slonbase("https://app.example.com");
await sb.collection("users").authWithPassword("ann@example.com", "secret");
const posts = await sb.collection("posts").getList(1, 20, { filter: 'status = "live"', expand: "author" });
sb.collection("posts").subscribe("*", (e) => console.log(e.action, e.record));
```

## Endpoints

The first column says where an endpoint comes from. **PB** is PocketBase's own API: the same
path, body and answer, which slonbase's SDK and PocketBase's call. **SB** is slonbase's own, with no
counterpart in PocketBase (so PocketBase's SDKs have no method for it). **PB+** is a PocketBase endpoint
that slonbase extends, with extra sections, fields or actions that PocketBase doesn't have; the
description says which. See [slonbase and PocketBase](slonbase-and-pocketbase.md).

| | Endpoint | Description |
|---|---|---|
| PB | `POST /api/collections/{collection}/auth-with-password` | Sign in (`{"identity", "password"}`), returns `{token, record}`; use `_superusers` for superusers |
| PB | `POST /api/collections/{collection}/auth-with-oauth2` | Sign in with an OAuth2 provider (`{"provider", "code", "codeVerifier", "redirectURL", "createData"}`) |
| PB | `POST /api/collections/{collection}/request-otp`, `auth-with-otp` | Sign in with a one-time password sent by email |
| PB | `GET/POST /api/oauth2-redirect` | OAuth2 redirect for the SDKs' popup flow (`authWithOAuth2({provider})`) |
| PB | `GET /api/collections/{collection}/records/{id}/external-auths`, `DELETE .../{provider}` | PocketBase's pre-0.23 endpoints, kept for older SDKs (current SDKs read the `_externalAuths` collection instead): linked OAuth2 accounts, and unlinking one (by the record itself or a superuser: a superuser of any role unlinks their own account, only an owner another superuser's) |
| PB | `POST /api/collections/{collection}/auth-refresh` | A new token for a valid one |
| PB | `GET /api/collections/{collection}/auth-methods` | Available sign-in methods |
| PB | `POST /api/collections/{collection}/request-verification`, `confirm-verification` | Email verification |
| PB | `POST /api/collections/{collection}/request-password-reset`, `confirm-password-reset` | Password reset by email |
| PB | `POST /api/collections/{collection}/request-email-change`, `confirm-email-change` | Email change (signed in) |
| PB | `POST /api/collections/{collection}/impersonate/{id}` | A non-refreshable token for any record (superusers); `duration` is a whole number of seconds, up to a year |
| SB | `POST /api/collections/{collection}/records/{id}/revoke-tokens` | Signs a record out everywhere: gives it a new token key, so every token it holds stops working on every instance. The record itself, or a superuser. A superuser's tokens are revoked by that superuser or an owner |
| PB+ | `GET/PATCH /api/settings` | Settings (superusers; [how they are read and changed](#settings)): `meta`, `smtp`, `s3`, `backups`, `schedule`, `logs`, `batch`, `rateLimits`, `trustedProxy`, `superuserIPs`, `login`, `security`, `mailLayout`, `files` and `realtime` (see [application settings](configuration.md#application-settings)). Roles, API keys, automations, templates and the values of extension settings pages are kept with them but have their own endpoints below |
| SB | `GET /api/settings/warnings` | What in the settings and collections deserves a look (a proxy header believed from any client, a rule open to everyone, hooks without limits, ...): `{items: [{code, title, message, subject, link}]}`, the same list the Health page shows and the log has at start. Superusers |
| PB | `POST /api/settings/test/email` | Send a test email of a template |
| PB | `POST /api/settings/test/s3` | Check the S3 settings by writing, reading and deleting a test file |
| PB | `POST /api/settings/apple/generate-client-secret` | Sign in with Apple's client secret (`{"clientId", "teamId", "keyId", "privateKey", "duration"}`), superusers |
| PB | `GET /api/files/{collection}/{record}/{filename}` | Download a file (`thumb=100x100`, `download=1`, `token=` for protected files) |
| PB | `POST /api/files/token` | A short-lived token for protected files |
| PB | `GET /api/realtime`, `POST /api/realtime` | Realtime: an SSE stream, and setting its subscriptions (`posts/*`, `posts/{id}`) |
| PB | `GET/POST /api/collections`, `GET/PATCH/DELETE /api/collections/{idOrName}` | Manage collections (superusers) |
| PB | `PUT /api/collections/import` | Create, update (and with `deleteMissing`, delete) collections in one transaction; each definition needs the role that changing its collection directly does |
| PB | `DELETE /api/collections/{collection}/truncate` | Delete every record of a collection (not a system collection, whatever the role). When a delete hook is registered or a relation refers to the collection, it runs record by record: it needs the backups directory (made if missing) and free disk in it about the size of the records the after-success hooks receive |
| SB | `GET /api/collections/{collection}/aggregate` | Counts, sums, averages and extremes of the records the caller can list, grouped by fields and time spans (see [aggregates](#aggregates)) |
| SB | `POST /api/collections/{collection}/import` | Load many records from CSV or NDJSON with `COPY` (superusers; see [bulk import](#bulk-import)) |
| SB | `POST /api/collections/{collection}/refresh` | Run a materialized view's query again (superusers; see [materialized views](#materialized-views)) |
| PB | `GET /api/collections/meta/scaffolds` | The defaults of each collection type, for the dashboard |
| SB | `GET /api/collections/meta/oauth2-providers` | The OAuth2 providers the dashboard offers |
| SB | `GET /api/collections/meta/time-series` | Whether the database has TimescaleDB for time series, and whether it compresses (see [time series](#with-timescaledb)) |
| SB | `POST /api/collections/meta/dry-run-view` | A view query's fields and first rows, without saving it (`{"query"}`, needs the SQL console) |
| SB | `GET /api/sql` | Whether the SQL console is on, whether it may write, and its limits |
| SB | `POST /api/sql` | The SQL console (when enabled): `{"query", "maxRows"?}` |
| PB | `GET /api/logs`, `GET /api/logs/{id}`, `GET /api/logs/stats` | Logs (filter, sort, per-hour stats), superusers |
| SB | `DELETE /api/logs` | Deletes every stored log entry (superusers) |
| PB+ | `GET/POST /api/backups`, `POST /api/backups/upload`, `GET/DELETE /api/backups/{key}`, `POST /api/backups/{key}/restore` | Backups (download with an owner's file token). Restoring a backup encrypted for an offline key takes its identity: `{"identity": "..."}` (see [backups](configuration.md#backups)) |
| PB+ | `GET /api/crons`, `POST /api/crons/{id}` | Scheduled jobs (hooks', the automatic backup and the ones made in the dashboard), with their schedule in words, next run and last run; the second runs one now. See [automations through the API](automations.md#through-the-api) for who sees a job's settings |
| SB | `POST /api/crons`, `PATCH /api/crons/{id}`, `DELETE /api/crons/{id}` | Make, change and delete a cron job of the dashboard (`{name, expression, type, enabled, config, retries?, retryDelaySeconds?, notify?, copyOf?}`; the fields are in [automations through the API](automations.md#through-the-api)). Admins and owners; their ids start with `user:` |
| SB | `POST /api/cron-preview` | Checks a job without saving it: its schedule in words, the next runs and, for a cleanup, how many records match now |
| SB | `GET /api/automations`, `POST /api/automations`, `PATCH /api/automations/{id}`, `DELETE /api/automations/{id}`, `POST /api/automations/{id}` | [Automations](automations.md): the same jobs as `/api/crons`, with the same roles and fields; an automation is a job of `type` `steps`. Its steps, triggers, secrets and run `meta` are in [automations through the API](automations.md#through-the-api) |
| SB | `GET /api/templates`, `POST /api/templates`, `PATCH /api/templates/{id}`, `DELETE /api/templates/{id}` | Email templates: `{name, description, subject, body, sample}` (Jinja syntax; `sample` is data to preview with). Everyone on the team reads them; admins and owners change them. One that an automation sends can't be deleted |
| SB | `POST /api/templates/preview`, `POST /api/templates/{id}/test` | The first renders `{subject, body, data}` to `{subject, html}` without saving or sending (developers and up); the second sends the saved template to `{email}` with `{data}` or its sample (admins and owners) |
| SB | `POST /api/templates/{id}/send` | Sends the template to `{to}` (one address or up to 10) rendered with `{data}` (at most 64 KB). Checked at once, sent in the background (each address up to 3 tries): `202` with `{id, queued, duplicate}`. An `Idempotency-Key` header queues nothing the second time (7 days); a key is the caller's own, and the same key with other addresses or data is refused with `422`. At most 100 emails a minute per caller (`429` beyond). Developers, admins and owners |
| SB | `GET /api/jobs/runs` | What backups, cron jobs and automations did, newest first: filter by `kind` (`backup`, or `cron` for cron jobs and automations), `job` (its id), `status` (`running`, `ok`, `error` or `skipped`), and `limit` (50, at most 200); each run has its `trigger` and, for an automation, the `meta` of its steps. Superusers |
| SB | `GET /api/extensions` | What the instance has loaded: `hooks` (`files`, `handlers` with their `event` and `collections`, `routes` with `method` and `path`), `cronJobs` registered by code, `jobKinds` (the kinds of background jobs its workers run) `settingsSections`, `stepFunctions` (what `automationStep` registered) and `settingsPages`. Developers, admins and owners |
| SB | `GET /api/extensions/settings`, `PATCH /api/extensions/settings/{name}` | The settings pages hook files declared with `settingsAdd`: `[{name, title, fields, values}]` (developers and up), and saving `{values}` of one (admins and owners). A `secret` field comes back as `••••••••`, and the mask keeps the saved value |
| SB | `GET /api/settings/storage`, `POST /api/settings/storage/clear-thumbs` | Where files are, the free space and what uploads take; delete generated thumbnails |
| SB | `POST /api/settings/rate-limits/explain` | Which rate-limit rule a request meets (`{method, path, audience}`), superusers; `rules` has each one it counts against (an upsert's create and update rules) |
| SB | `POST /api/settings/mail/preview` | An email as it would be sent, with sample values (`{collection, template}` and/or `{subject, body, layout}`) |
| SB | `GET/POST /api/branding/assets`, `PATCH/DELETE /api/branding/assets/{id}` | The installation's images (superusers; upload as multipart `file`) |
| SB | `GET /api/branding/assets/{id}` | An image, for anyone (sign-in pages and emails show them) |
| SB | `GET /api/team`, `GET /api/team/me`, `PATCH /api/team/members/{id}` | Superusers and their roles (owners change roles); `GET /api/team` also lists `capabilities`, which roles may do what, as the rules below enforce it |
| SB | `POST /api/team/keys`, `DELETE /api/team/keys/{id}` | API keys (the key is in the answer, once) |
| PB | `POST /api/batch` | Several record creates, updates, upserts (`PUT`) and deletes in one transaction; off until you enable `batch` in the settings (see [batch requests](#batch-requests)) |
| PB | `GET/POST /api/collections/{collection}/records` | List (`page`, `perPage`, `sort`, `filter`, `expand`, `fields`, `skipTotal`) and create records |
| SB | `PUT /api/collections/{collection}/records` | [Upsert](#upsert) by `id` or by a unique index |
| PB | `GET/PATCH/DELETE /api/collections/{collection}/records/{id}` | View, update and delete a record. A delete that cascades while an after-success hook reads the records it removes keeps them in a temporary file in the backups directory (made if missing) once they pass 1 MiB: that needs free disk about their size, and a delete that can't write it answers 500 and deletes nothing. With an after-error hook for updates or deletes registered, the changes stay in memory and need no disk. The bound is per delete, not per transaction, and the ids of the records walked are still held (see design.md) |
| PB | `GET /api/health` | Health check |
| SB | `GET /api/system/status` | The installation's status and checks, for the dashboard's Health page (superusers); `logs` has the requests, errors and warnings of the last 24 hours (`requests24h`, and `requestsPerHour`: 24 counts, oldest first), and `logging` says what the figures leave out: `enabled`, `partial` (why they count less than every request, in words) and `dropped` (log entries this instance could not write); see [what the dashboard's figures count](configuration.md#what-the-dashboards-figures-count). `instances` lists every instance seen in the last ten minutes with `id`, `host`, `version`, `uptimeSeconds`, `memoryBytes`, `pool` (`inUse`, `max`), `realtimeClients`, `sync` (`ok`, `broken` or `unknown`: whether changes from the other instances reach it), `ageSeconds`, `live` (reported in the last minute) and `current` (the one that answered); `checks` are the Health page's checks |
| SB | `GET /api/collections/meta/counts` | How many records each collection has, in one answer (`counts` by collection id, and `estimated` for the ids of tables counted from PostgreSQL's estimate), for the dashboard's overview (superusers) |
| SB | `GET/POST /api/projects`, `GET/PATCH/DELETE /api/projects/{name}` | Projects (superusers of the main installation; see [projects](projects.md)) |
| SB | `GET /api/projects/overview`, `GET/PATCH /api/projects/{name}/settings`, `POST /api/projects/{name}/restart` | The command center: every installation's numbers, a project's settings, a restart (see [projects](projects.md#the-command-center)) |

Send the token as `Authorization: Bearer <token>` (or just the token). An API key
(`sb_…`, Settings → Team) goes the same way: it acts for the superuser who made it, with its own
role.

### Roles

Each superuser of an installation has a role (Settings → Team); one without is an owner, as
every superuser was before 2.0.

| Role | May |
|---|---|
| owner | everything |
| admin | everything but superusers and roles, downloading and restoring backups, deleting projects, the SQL console and the settings listed below as owners only |
| developer | read everything but backups' files and the settings of cron jobs and automations; write collections, records and files; run cron jobs (not SQL jobs) |
| viewer | read, with these limits: no backups' files; `GET /api/settings` without the details of the servers and addresses behind it (the SMTP host, user name and local name, the S3 bucket, endpoint and access key of storage and backups, `trustedProxy.peers` and `superuserIPs` come back empty; what is on or off, and passwords and secrets, as for everyone); cron jobs without their settings, and failed jobs made in the dashboard without their error |

A viewer can still read `GET /api/logs` (request logs, with addresses and paths) and
`GET /api/team` (the other superusers' emails and roles). Give the role to people who may see
those, or use `developer`/`admin` only where they need more.

Only owners change where mail goes (`smtp`, the sender), the layout around the emails
(`mailLayout`), the application URL, the proxy headers
(`trustedProxy`), `superuserIPs` and where backups are kept (`backups.s3`): each of them leads to
another superuser's account or data.

An owner adds a superuser with its role in one request:
`POST /api/collections/_superusers/records?role=developer`.

Every superuser may sign in, refresh their session and change their own password. A request
the role doesn't allow gets `403`. There's always at least one owner.

The role applies however a request is made: a collection's id means the same as its name, and
each request inside a batch or an import is held to the role too (a batch that contains one the
role forbids fails, and nothing in it is committed). **API keys** act for their superuser with at
most their own role. They never change the credentials of that account, and only a key with the
owner role may end its sessions (`revoke-tokens`): a read-only key can't take over the account it
belongs to. A key, an owner's too, may expire and be
limited to some addresses, so it can't do what would open a way in without those limits: write
the superusers or their OAuth2 links, impersonate a user, restore a backup or add one to restore,
change a member's role, run SQL by any route (the **SQL console**, a view's query, an SQL job or an
automation's SQL step: they read every table, password hashes and the signing secret included, and
are for owners signed in as themselves), or change the settings above that are for owners.

```sh
# create a collection anyone can read and add to
curl -X POST localhost:8090/api/collections -H "Authorization: $TOKEN" -H 'content-type: application/json' \
  -d '{"name": "todos", "fields": [{"name": "text", "type": "text", "required": true},
       {"name": "done", "type": "bool"}], "listRule": "", "createRule": ""}'

curl -X POST localhost:8090/api/collections/todos/records -H 'content-type: application/json' -d '{"text": "buy milk"}'
curl "localhost:8090/api/collections/todos/records?filter=done=false&sort=-text"
```

## Places

A `geoPoint` field holds `{ "lon": …, "lat": … }`, filtered with `geoDistance()`.

- `sort=@nearest(loc,[23.32,42.69])` lists the closest to a place (longitude, latitude) first,
  and last the records without a point (an empty one is `{"lon": 0, "lat": 0}`).
- A GiST index of the field, `CREATE INDEX i ON places USING gist (loc)`, narrows filters such
  as `geoDistance(loc.lon, loc.lat, 23.32, 42.69) < 25` to a box around the place before
  measuring. It serves a `<` or `<=` (or the same written the other way round) with the place
  and the distance given as numbers.

With the [PostGIS](https://postgis.net) extension in the database (`CREATE EXTENSION postgis`),
a `geography` field holds points, lines and areas as [GeoJSON](https://datatracker.ietf.org/doc/html/rfc7946)
geometries, longitude and latitude on WGS 84:

```json
{ "name": "area", "type": "geography", "shape": "Polygon" }
```

`shape` limits the field to `Point`, `LineString`, `Polygon`, `MultiPoint`, `MultiLineString` or
`MultiPolygon`; leave it empty for any of them. Coordinates are kept to 9 decimals; altitudes and
geometry collections aren't accepted.

- `geoWithin(area, '{…}') = true`: the value lies in the geometry (its boundary included).
- `geoIntersects(area, '{…}') = true`: they touch or overlap.
- `geoDWithin(area, '{…}', 500) = true`: they are within 500 meters of each other.
- `sort=@nearest(area,[23.32,42.69])`: the closest to a place first.
- `CREATE INDEX i ON zones USING gist (area)` serves all four.

The GeoJSON is a string in the filter; with the SDKs,
`sb.filter('geoIntersects(area, {:g}) = true', { g: JSON.stringify(geometry) })`. Edges follow
the shortest way over the globe, so a long edge of an area doesn't follow a parallel.

## Vector fields

With the [pgvector](https://github.com/pgvector/pgvector) extension in the database
(`CREATE EXTENSION vector`), a `vector` field holds an embedding, a list of numbers of a fixed
length, for similarity search:

```json
{ "name": "embedding", "type": "vector", "dimensions": 1536, "metric": "cosine" }
```

`metric` is what distance means: `cosine` (the default), `l2` (Euclidean) or `ip` (inner
product, negated so that smaller is closer). `dimensions` can't change once saved. Records take
and return a list of numbers, or `null`.

- `vectorDistance(embedding, "[0.1,0.2,…]")` in filters and rules is the distance from a vector:
  `filter=vectorDistance(embedding, "[…]") < 0.4`. With the SDKs,
  `sb.filter('vectorDistance(embedding, {:v}) < 0.4', { v: JSON.stringify(vector) })`.
- `sort=@nearest(embedding,[0.1,0.2,…])` lists the closest first (`-@nearest(…)`, the
  farthest), records without a vector last. Records at the same distance are in no particular
  order. A long vector makes a long URL: check your proxy's limit.
- An index makes `@nearest` fast on many records:
  `CREATE INDEX i ON docs USING hnsw (embedding)` (or `ivfflat`); the operator class follows the
  metric. Such indexes are approximate, and leave out records without a vector. slonbase turns
  on pgvector's iterative index scans (0.8 and later) for `@nearest`, so that later pages and
  filtered lists are filled; still, a scan stops after `hnsw.max_scan_tuples` or
  `ivfflat.max_probes`, and with `ivfflat` the results may be slightly out of order.
- Both take only fields of the collection itself, not of related records, and vector fields
  can't be sorted or compared otherwise.

## Time series

A base collection made with `timeSeries` is partitioned by one of its date fields, for events,
readings and the like, which only grow:

```json
{ "name": "readings", "type": "base",
  "timeSeries": { "field": "created", "interval": "day", "retentionDays": 30 },
  "fields": [
    { "name": "value", "type": "number" },
    { "name": "created", "type": "autodate", "onCreate": true }
  ] }
```

Records are used as any others: the same API, rules and realtime. PostgreSQL keeps each `day`,
`week` (from Monday, UTC) or `month` in a partition of its own, so filtering by the time reads
only those it needs, and `retentionDays` (`0`: keep everything) removes old records by dropping
partitions, at once and without bloat. Partitions are made ahead of time, and a record outside
all of them still goes in: an hourly job gives it one of its own.

What partitioning asks in return:

- `timeSeries` is set when the collection is made: it can't be added or removed later, and only
  `retentionDays` can change.
- The field is a required `date`, or an `autodate` set on create. A record's time can't change.
- Ids are generated, by `uuidv7` or a pattern that is a single character class repeated, such
  as the default `[a-z0-9]{15}`, carrying at least 64 random bits (the default has 77); a
  pattern with fixed text, such as `INV-[a-z0-9]{15}`, is refused. Requests, imports and hooks
  can't choose an id. (SQL can; keeping its ids unique is then up to it.)
- A unique index includes the time field, so an upsert's `onConflict` names it too.
- No exclude constraints: PostgreSQL would hold one within each partition only. Check
  constraints hold in every partition.
- No file fields, and no relation fields pointing at it: records dropped for their age go with
  no file cleanup, cascades, realtime events or history entries.

### With TimescaleDB

Where the database has the [TimescaleDB](https://github.com/timescale/timescaledb) extension,
2.16 or later (`shared_preload_libraries = 'timescaledb'` in the server's configuration, then
`CREATE EXTENSION timescaledb` in the database, in a schema on the search path such as
`public`), a time series can be kept in a TimescaleDB hypertable instead, and its old records
compressed:

```json
"timeSeries": { "field": "created", "interval": "day", "retentionDays": 365,
                "engine": "timescaledb", "compressAfterDays": 7 }
```

- `engine` is `native` (the default: PostgreSQL's own partitioning, as above) or `timescaledb`.
  It is chosen when the collection is made, and can't change. Everything above holds for both.
- TimescaleDB makes a chunk for each `day`, `7 days` or `month` (which it takes as 30 days) as
  records come, aligned as it aligns them rather than on Mondays or the first of the month.
  `retentionDays` drops whole chunks with `drop_chunks`, from slonbase's hourly job.
- `compressAfterDays` (`0`: never) has the hourly job compress the chunks whose records are all
  older than that, up to 10 chunks a run, each in a transaction of its own: a table with months
  of old chunks is compressed over the next hours. While a chunk is being compressed, reads of
  its records wait for it. Compressed records are read, changed and deleted as any others (a
  changed one is kept uncompressed until the next run compresses its chunk again). To change
  or delete one, slonbase first takes it out of its compressed batch with an update that
  changes nothing, which triggers of your own on the table see as one more `UPDATE`. A
  compressed time series takes no unique index: TimescaleDB can't change a field of one in a
  compressed chunk. Emptying the collection decompresses every compressed record, past
  TimescaleDB's limit of 100,000 a transaction
  (`timescaledb.max_tuples_decompressed_per_dml_transaction`). Fields
  can be added, renamed and removed; but TimescaleDB can't change the type of a field of a
  compressed table, or add a computed field to it. Set `compressAfterDays` to `0` in the same
  change, which decompresses the table first (and may take a while on a large one), and set it
  again after.
- A backup restores into a database with TimescaleDB; one without it refuses the backup and is
  left as it was. Restored chunks are compressed again at the next hourly run.
- `GET /api/collections/meta/time-series` tells superusers whether the database has
  TimescaleDB, its version, whether that version is supported and whether it compresses
  (`{ "timescaledb": null }` without it). The dashboard offers the engine only where it can be
  used. With an older TimescaleDB, the engine is refused, saying so.

TimescaleDB comes in two editions with different licenses. slonbase uses hypertables,
`show_chunks` and `drop_chunks`, which the Apache-2.0 edition has, so the `timescaledb` engine
and `retentionDays` work with either. Compression is only in the community edition, under the
[Timescale License](https://github.com/timescale/timescaledb/blob/main/tsl/LICENSE-TIMESCALE)
(TSL): `SHOW timescaledb.license` says `timescale` there and `apache` in the Apache-2.0 one
(which some hosted PostgreSQL services ship). Where it is `apache`, `compressAfterDays` is
refused. The TSL sets conditions on how the community edition may be used, among them on
offering it as a service and on who may define the database schema; slonbase's superusers
define tables. Read [the license](https://github.com/timescale/timescaledb/blob/main/tsl/LICENSE-TIMESCALE)
for its exact terms before using compression, in particular before giving
superuser access to people outside your organization, or use the Apache-2.0 edition. slonbase
itself doesn't ship TimescaleDB, and its own license is unchanged.

## Custom realtime topics

Besides record changes, clients can receive messages on topics of your own: subscribe to
`custom/<name>` (with slonbase's JavaScript SDK, `sb.topic("room-1").subscribe(onMessage)`; with
PocketBase's, `pb.realtime.subscribe("custom/room-1", onMessage)`), and publish from SQL or a hook:

```sql
SELECT _slonbase.publish('room-1', '{"typing": "ann"}');
```

```js
$app.realtime().publish("room-1", { typing: "ann" }) // or $app.publish(...)
```

A message is sent when the transaction that published it commits, to the subscribers on every
instance, and not at all if it is rolled back. A name is up to 100 letters, digits, `_`, `.`,
`:` or `-`, and a message at most 64 KiB of JSON. Messages are not kept for clients that are not
connected. While there is a collection called `custom`, its record topics keep `custom/<id>` and
nothing published is sent.

Who receives a topic is set in **Settings → Security → Realtime topics**, or by the settings API:

```json
{ "realtime": { "topics": [
  { "name": "news", "rule": "" },
  { "name": "user-*", "rule": "@request.auth.id = @request.query.match" }
] } }
```

A rule works as an API rule, checked for each message: `""` lets anyone in, `null` nobody but
superusers, and so does leaving a topic unlisted. It can read `@request.auth.*`,
`@collection.*`, `@request.query.topic` (the name) and `@request.query.match` (what a final `*`
stood for); the closest entry applies. Clients publish through a route of your own in a hook,
which decides who may send what.

## Record history

A collection with `history` keeps what each record held before and after every change, and who
made it:

```json
{ "history": { "rule": "owner = @request.auth.id", "retentionDays": 90 } }
```

`rule` says who besides superusers may read it (`null`: nobody else, `""`: anyone), applied to
the record as it is now; `retentionDays` how long changes are kept (`0`: for good). Set
`history` to `null` to stop recording. Views and system collections have none.

`GET /api/collections/{collection}/records/{id}/history?page=1&perPage=30` answers like a list,
newest first:

```json
{ "id": 12, "action": "update", "created": "2026-01-02 03:04:05.000Z",
  "actor": { "type": "record", "collectionId": "_pb_users_auth_", "id": "a1b2c3d4e5f6g7h" },
  "before": { "id": "…", "title": "one" }, "after": { "id": "…", "title": "two" } }
```

- Every write is recorded, however it is made (the API, hooks, a bulk import, another program on
  the database), except what a change of the collection itself does and a restore. A change of
  secrets only (a password reset) and a write that changes nothing are not.
- `actor` is who the request was signed in as (`record`, `superuser` or `apiKey`), and `null`
  when nobody was: an anonymous request, a confirmation link, a cron job, another program.
- After a record is deleted, only superusers can read its history; if its id is used again,
  others see only what came after the latest delete. Since a delete while `history` is off
  leaves no entry, they also see only what came after `history` was last turned on, and since a
  removal in SQL that runs no row trigger (a `TRUNCATE`) leaves none either, only what came
  after the record's latest create. Others see only the fields a read would show them now (an
  account's email included, by its current `emailVisibility`), and not which superuser or key
  made a change. They can't read it where a record view or enrich hook could change what a read
  shows.
- An insert in SQL that runs no history trigger (with `slonbase.history` set to `off`, or the
  trigger disabled) leaves no create either. When a record is removed and its id inserted again
  so that neither leaves an entry, nothing tells the two records apart, and others also see the
  earlier record's history. Only someone with direct access to the database can do that: keep
  the history trigger on when you write records in SQL.
- Renaming a field renames it in the history too, and removing one removes what it held.
  Deleting the collection deletes its history. Backups include it.

## Materialized views

A view collection with `"materialized": true` keeps the rows of its query instead of running it
on every read (`CREATE MATERIALIZED VIEW`), for reports that are slow to compute:

```json
{ "name": "totals", "type": "view", "materialized": true, "refreshCron": "*/15 * * * *",
  "viewQuery": "SELECT min(id) AS id, shop, sum(amount) AS total FROM sales GROUP BY shop" }
```

- The rows are as of the last refresh: on the `refreshCron` schedule (one instance runs it), and
  by `POST /api/collections/{collection}/refresh` (superusers). Reads go on during a refresh and
  see the old rows until it is done. A scheduled refresh that comes while another refresh of the
  view is still running is skipped; one asked for waits for it.
- Ids must be unique. Such a view can have [indexes](#indexes); rules work as for any view, and
  like views it sends no realtime events. A change elsewhere that would take away a field one of
  its indexes uses is refused: change the indexes first.
- It is filled again when it is made again: when its query or indexes change, when any
  collection's fields change, and after a backup is restored. A slow query makes those slow.

## Aggregates

`GET /api/collections/{collection}/aggregate` counts and adds up the records a caller could
list: the list rule and `filter` apply as they do there, and rate limit rules for `list` count
it too.

```
/api/collections/orders/aggregate?groupBy=status,date_trunc(month,created)
    &aggregate=count(),sum(amount) as total&filter=amount>0&sort=-total
```

```json
{ "page": 1, "perPage": 30, "items": [
  { "status": "paid", "created": "2031-01-01 00:00:00.000Z", "count": 12, "total": "940.50" } ] }
```

| Parameter | |
|---|---|
| `aggregate` | `count()` (the default), `count_distinct(f)`, `sum(n)`, `avg(n)`, `min(f)`, `max(f)` |
| `groupBy` | up to 5 fields, `date_trunc(unit, date)` (`minute` … `year`) or `date_bin(15 minutes, date)` |
| `filter` | as for a list |
| `sort` | names of the answer's columns, `-` for descending; groups ascending by default |
| `page`, `perPage` | pages of groups (30 by default, at most 1000); no total is counted |

- A column is named after its field (`created`) or function and field (`sum_amount`), or `as` a
  name; a group of a field called `count` needs `as` unless `aggregate` is given. Times are UTC.
- Text is ordered byte by byte, as filters compare it, by `sort` and `min`/`max`. A total too
  large for its type answers 400.
- Sums, least and greatest of a `decimal` field are strings; `avg` is a double. Over no records,
  `count` and `count_distinct` are 0 and the others `null`.
- Only fields holding one value, and shown to the caller in lists, can be used: hidden fields and
  the `email` of auth collections are the superusers'.
- Where a list or enrich hook can change what a list shows, only superusers can aggregate.

## Bulk import

`POST /api/collections/{collection}/import?format=csv|ndjson` (superusers) loads many records
with PostgreSQL's `COPY`, reading the body as it arrives: it isn't held in memory and the upload
size limit doesn't apply. The format can also be said by the content type (`text/csv`,
`application/x-ndjson`). The same load from the command line:

```sh
slonbase import-records posts posts.csv
```

- **CSV** has a header naming fields. Lists (multiple select and relation), JSON and points are
  written as JSON in their cell. **NDJSON** has one record object per line.
- Each row is checked as a new record is. `id` and the `created`/`updated` dates are kept when
  given. Relations must point at records that exist or are earlier in the input; a row naming
  one that fails, fails too. A row larger than 8 MB fails without being read.
- Rows that fail are reported and the others are loaded; with `atomic=true` (`--atomic`) any
  failure loads nothing. The import is one transaction: nothing of a request that is cut off is
  kept.
- No hooks or API rules run (there is no option to run hooks), and no realtime events are sent
  unless `realtime=true` (`--realtime`).
- Views, auth collections, system collections and file fields can't be imported into.

```json
{ "imported": 998, "failed": 2,
  "errors": [{ "row": 7, "data": { "code": { "code": "validation_not_unique", "message": "…" } } }] }
```

`row` counts records from 1, without the CSV header; all failures are counted and the 1000 with
the lowest `row` are listed.

## Collections

Collections are `base`, `auth` or `view`. Each base and auth collection is a real PostgreSQL table
in the `slonbase` schema (`TEXT`, `DOUBLE PRECISION`, `BOOLEAN`, `TIMESTAMPTZ`, `JSONB` columns),
so other tools can query it directly.

A `hidden` field is for superusers only: it is left out of the answers anyone else gets, and what
they send for it when creating or updating a record is ignored. An auth record's `password` stays
theirs to set.
As in PocketBase, the keys of a body name fields exactly: `Title` is not `title`, and is ignored.

**Field types** (every field also has a `name` and, as in PocketBase, `required`, `hidden`,
`presentable` and the like where they apply):

| Type | Options | Stored as |
|---|---|---|
| `text` | `min`, `max` (0: no limit), `pattern`, `autogeneratePattern`, `primaryKey` | `TEXT` |
| `editor` | `maxSize`, `convertURLs` | `TEXT` |
| `number` | `min`, `max`, `onlyInt`, `storage` (see [Exact numbers](#exact-numbers)) | `DOUBLE PRECISION` |
| `bool` | | `BOOLEAN` |
| `email`, `url` | `onlyDomains`, `exceptDomains` | `TEXT` |
| `date` | `min`, `max` | `TIMESTAMPTZ` |
| `autodate` | `onCreate`, `onUpdate` | `TIMESTAMPTZ` |
| `select` | `values`, `maxSelect` | `TEXT`, or `JSONB` when `maxSelect` is above 1 |
| `json` | `maxSize` | `JSONB` |
| `relation` | `collectionId`, `cascadeDelete`, `minSelect`, `maxSelect` | `TEXT`, or `JSONB` when `maxSelect` is above 1 |
| `file` | `maxSelect`, `maxSize` (0: the default, 5 MiB), `mimeTypes`, `thumbs`, `protected` | `TEXT`, or `JSONB` when `maxSelect` is above 1 |
| `geoPoint` | | `JSONB`, as `{"lon", "lat"}` |
| `password` (auth collections) | `min`, `max`, `pattern`, `cost` | `TEXT` (the hash) |
| `geography`, `vector` | see [Places](#places) and [Vector fields](#vector-fields) | |

**Changing fields.** A field's values belong to its `id`: a field sent with another `name` is
renamed and keeps them, and a field left out of `fields` is removed with them. A field sent without
an `id`, or with one the collection doesn't have (a definition written by hand, or exported by
another installation), is the existing field of the same name and type, and keeps its values and
files. With another type it is a new field in place of the old one, whose values are lost, except
in an import (`PUT /api/collections/import`, `app.importCollections`), which refuses it.

**Record bodies** set fields by name. `tags+` / `+tags` append / prepend to a multi-valued field
and `tags-` removes from it; `views+` / `views-` add to / subtract from a number. A text field's
`autogeneratePattern` (any regular expression, e.g. `INV-[0-9]{6}`) fills it on create when
empty, and `code:autogenerate` (text fields only) sets it to the given value followed by a generated
one.

A new record's `id` names the folder of its files, so as in PocketBase it can't have any of
``. / \ | " ' ` < > : ? * % $``, a space, a tab or a line break, or be a device name of Windows
(`CON`, `NUL`, `COM1`, ...), when the `id` field has a pattern other than the default
`^[a-z0-9]+$`.

With `"autogenerate": "uuidv7"` a value left empty is a time-ordered UUID (version 7) instead,
and `code:autogenerate` appends one: ids then sort by creation and keep the index compact. On
the `id` field, PocketBase's default length (15) and pattern (`^[a-z0-9]+$`) are widened to
hold them (36, `^[a-z0-9-]+$`); a length or pattern of the collection's own is kept, and refused
if it can't hold a UUID. Ids already there stay as they are, and relations need no change. Ids
made by one server process are strictly increasing; across processes they
are ordered to the millisecond.

**Auth collections** add the `password`, `tokenKey`, `email`, `emailVisibility` and `verified`
system fields, and auth options: `authRule`, `manageRule`, `passwordAuth`, `oauth2`,
`otp`, `mfa`, `authAlert`, token durations, and email templates. Users sign up by creating a
record with `password` and `passwordConfirm`, or through OAuth2.

**View collections** are read-only records from a SQL query, e.g.
`SELECT author AS id, count(*) AS posts FROM posts GROUP BY author`. A view's fields come from
the query's columns, and list/view rules,
filters, sorting and expand work as usual. A column taken from a collection is a copy of that
field (a select keeps its values, a relation its collection, a file field its options), found
through PostgreSQL's own record of where each column comes from, so joins, subqueries and CTEs
work too; a collection's `id` under another name is a relation to it. Other columns get a field
for their type (`count(*)` is a whole number). Options you set on a view's fields (presentable,
hidden, help) are kept when its query changes; a hidden source field stays hidden, and an auth
collection's password hash is hidden text. A view record's files are served from the record
they came from, after the view's own rule is checked. The query runs with the database role's privileges,
and a `SELECT` can call any function the role may use, so creating or changing a view requires
the SQL console to be enabled (`--sql-console`), and with `--sql-console-role` set the query is
also checked against that role (see [the SQL console](configuration.md#sql-console)). Existing
views keep working without it.

Before saving a view, `POST /api/collections/meta/dry-run-view` with `{"query": "SELECT ..."}`
returns the fields slonbase would make of it and its first rows, `{"fields": [...], "sample":
[...]}`, which is what the dashboard's view editor shows as you type. The query runs read-only
(it can't change data, even through a function, unless the database has an extension that
connects elsewhere, like `dblink`) on a connection that's closed afterwards, with a
15-second limit, and a query that can't
make a view (PostgreSQL refuses it, or its rows have empty or repeated ids) gets a 400 with
the reason.

**System collections:** superusers are records of the `_superusers` auth collection, and linked
OAuth2 accounts are records of `_externalAuths`, so both are managed with the
records API (writing either is an owner's). System collections can't be renamed, deleted or
truncated, and the last owner can't be deleted.

A provider account linked to a record whose email isn't verified may belong to someone other than
the owner of that email. So when the record becomes verified, by whichever means, the accounts
linked before are removed and the record is signed out everywhere (an OAuth2 sign-in that verifies
it keeps its own link).
A one-time-password sign-in that verifies a record always signs it out everywhere, and replaces its
password unless MFA applies to every record (enabled, with no rule) or the password was that
sign-in's first factor. Under an MFA rule, a sign-in started with the one-time password needs a
password reset before the password can be the second factor. Verifying by email link
replaces the password while password sign-in is off.

**Indexes** are given as `CREATE [UNIQUE] INDEX` statements, including partial
indexes with a `WHERE` clause; see [Indexes](#indexes).

**A name that moves to another field.** Indexes, constraints and generated fields name fields.
When one save gives a name to another field (two fields exchange their names, or one is renamed
or removed and another takes its name), those that read it are made again on the field that has
the name now, and the save is refused if the records break them. A start of the server does the
same for any that PostgreSQL holds differently from the collection's definition; one that the
records break is left as it is and reported in the log.

### Generated fields

A `text`, `number`, `bool` or `date` field with a `generated` expression is computed from the
record's other fields by PostgreSQL itself (a `GENERATED ALWAYS AS (…) STORED` column), so it is
right whatever writes the record. It is read like any field (filters, sorting, indexes, rules,
realtime) and what a request sends for it is ignored.

```json
{ "name": "total", "type": "number", "storage": "decimal", "precision": 12, "scale": 2,
  "generated": "price * qty" }
```

| | |
|---|---|
| Values | field names, numbers, `'text'` or `"text"` (`\'` for a quote), `true`, `false` |
| Operators | `+ - * / %`, `= != < <= > >=`, `&& \|\| !`, parentheses |
| Text | `concat(a, b, …)`, `lower`, `upper`, `trim`, `length`, `slug` |
| Numbers | `round(n)`, `round(n, decimals)`, `floor`, `ceil`, `abs`, `min(a, b, …)`, `max(a, b, …)` |
| Other | `if(condition, then, else)`, `year(date)`, `month(date)`, `day(date)` (UTC) |

- It reads fields of one value: not files, JSON, points, multiple values or other generated
  fields. Dividing by zero gives 0.
- A hidden field, or the `email` of an auth collection, can only be read by a hidden field.
- Adding one computes it for every record; changing its expression computes it again. A field
  that already holds values can't become generated, and one that stops being generated keeps its
  values.
- Renaming a field it reads needs the expression changed in the same save.

### Exact numbers

A `number` field is a double, which rounds money and integers beyond 2^53. Its `storage` option
(fixed once the field exists) keeps every digit instead:

| `storage` | Column | JSON |
|---|---|---|
| `"bigint"` | `BIGINT` | integer |
| `"decimal"`, with `precision` (up to 36) and `scale` | `NUMERIC(precision, scale)` | string: `"12.30"` |

- Send numbers or strings. A JSON integer keeps every digit, but a JSON number with a point or
  an exponent is read as a double, here as by most clients: one of more than 15 significant
  digits may already be rounded (`1.00000000000000001` arrives as `1`), and one of 2^53 or more
  is refused. Send such values, and money, as strings. More decimals than `scale`, or a number
  too large for the column, is refused rather than rounded.
- `amount+` and `amount-` add exactly.
- Filters and rules compare exactly. A number written in a filter is a double, so quote one of
  more than 15 digits: `total = "9007199254740993"`. A rule sees `@request.body.total` as the
  number it is stored as (`null` and `""` as 0), however it was sent, and a value from the
  request that isn't a number is treated as empty, as a missing value is (only `!=` holds for
  it): neither is ever compared as text.
- A view keeps the type of a column it selects as it is; computed columns, such as `sum()`, are
  doubles.
- `precision` can be raised later. In JavaScript, a `bigint` beyond 2^53 is rounded by
  `JSON.parse`; use `decimal` with `scale: 0` to receive it as a string.

### Case-insensitive text

A `text` field with `"caseInsensitive": true` ignores case everywhere, because PostgreSQL itself
compares it that way (with an ICU non-deterministic collation): `=`, `!=`, ordering comparisons,
sorting, unique indexes, sign-in by it and SQL. `Ann` and `ANN` can't both be in a unique field;
accents still differ. `~` ignores case on every text field as before, though a trigram index on a
case-insensitive field isn't used by it. PostgreSQL must be built with ICU (its official packages
and images are).

[Constraints](#constraints) that read the field compare it the same way: `Room 1` and `room 1`
are one room to an exclude constraint.

Turning the option on rewrites the column and rebuilds its indexes and constraints; it is refused
while a unique index covers values that differ only in case, or while records would then break a
constraint. The id and an auth collection's `tokenKey` can't
ignore case.

The option is on `text` fields only. An `email` field compares as it is, so a unique index meant
to ignore case uses `lower(field)` or `COLLATE NOCASE` (see [Indexes](#indexes)); an auth
collection's own `email` already has one.

### Constraints

A collection's `constraints` are rules across fields or records that PostgreSQL itself enforces,
so they hold for the API, hooks, batches, imports and SQL alike:

```json
"constraints": [
  {"name": "ends_later", "type": "check", "expression": "end > start"},
  {"name": "one_booking", "type": "exclude", "equal": ["room"], "overlap": ["start", "end"],
   "message": "The room is taken then."}
]
```

- **`check`**: an expression written like a filter, over the record's own fields and literals
  (`discount <= price`, `tags:length < 4`). It can't read other records, the request, the time or
  JSON fields, and can't call functions. A comparison with an empty date doesn't break it,
  except one that asks for a date (`end != ""` or `end != null`).
- **`exclude`**: refuses two records with the same `equal` fields whose ranges overlap, from the
  first `overlap` field up to, not including, the second (two dates or two numbers), as for
  bookings. A record with an empty start or end date, or an empty `equal` text field, isn't
  compared, and a `caseInsensitive` text field is the same in any case. Numbers are never empty: an
  unset one is 0, and a range from 5 to an unset end is refused as ending before it starts. With
  `equal` fields it needs PostgreSQL's `btree_gist` extension: run `CREATE EXTENSION btree_gist` in
  the database first (and where a backup is restored).

A name is 1 to 60 letters, digits or `_`, unique within the collection, and a collection has at
most 16 constraints. PostgreSQL builds an index for an exclude constraint, named after it, so its
name can't be that of a collection, an index or another collection's exclude constraint, and
doesn't start with `_`.

A record that breaks one is refused with `validation_constraint` on the fields it reads, with
`message` if given (`validation_invalid_range` for a range that ends before it starts). Adding a
constraint that existing records break is refused. Saving one checks every record, and writes
wait until it is done.

### Indexes

```text
CREATE [UNIQUE] INDEX name ON collection [USING method] (item, ...) [INCLUDE (field, ...)]
    [WHERE condition]
```

| Part | What it takes |
|---|---|
| `method` | `btree` (the default), `gin`, `gist`, `brin` or `hash` |
| `item` | a field, `lower(field)`, `(field->>'key')` or `JSON_EXTRACT(field, '$.a.b')`, then optionally `COLLATE NOCASE`, an operator class and `ASC` or `DESC` |
| full text | `fts('english', title, body)`, the only item of a `gin` index |
| operator class | `jsonb_ops`, `jsonb_path_ops`, `gin_trgm_ops`, `gist_trgm_ops`, `text_pattern_ops` |
| `condition` | fields compared with literals, combined with `AND`, `OR`, `NOT` and parentheses |

An expression is used by the filters and rules that compute the same thing:

| Index | Serves |
|---|---|
| `(email)` | `email = "x"` |
| `USING gin (members)`, a field with multiple values | `members ?= "x"`, `members = "x"`, `members.id ?= "x"`, expanding `posts_via_members` |
| `(lower(title))`, `(title COLLATE NOCASE)` | `title:lower = "x"` |
| `(meta->>'sku')` | `meta.sku = "x"` (comparisons with text; a number is converted first and isn't served) |
| `USING gin (title gin_trgm_ops)` | `title ~ "x"` |
| `USING brin (created)` | ranges of `created` on a large table written in order |

`USING gin (field)` takes a JSON field or one with multiple values; to index one with
`btree`, index a path of it. `gin_trgm_ops` and `gist_trgm_ops` come with PostgreSQL's `pg_trgm`
extension: run `CREATE EXTENSION pg_trgm` in the database first (a backup restored elsewhere
needs it there too). Only `btree` indexes can be unique.

A unique index with `COLLATE NOCASE` refuses values that differ only in case, and an identity
field with one signs in with any case, as in PocketBase. (slonbase folds every letter's case;
PocketBase folds ASCII only.) A partial index does this only when its condition is
`field != ''`: with another one, such as `verified = TRUE`, two accounts can differ only in
case, so the identity is matched exactly.

An identity field needs a unique index over every record that has a value (no condition, or only
`field != ''`), so two accounts can't share a name. A collection saved with another index keeps
working, and is held to this once its identity fields or indexes change.

Indexes are built when the collection is saved, and writes to it wait until they are.

### Full-text search

Declare a full-text index over text and editor fields, in the collection's `indexes`:

```text
CREATE INDEX posts_search ON posts USING gin (fts('english', title, body))
```

The first argument is a PostgreSQL
[text search configuration](https://www.postgresql.org/docs/current/textsearch-configuration.html)
(`english`, `french`, `simple` and so on), which decides how words are stemmed and which are too
common to count. Then filter and rank:

```text
filter=fts('title,body', 'quick -brown "fox jumps"') = true
sort=-@rank
```

`fts()` names the fields of an index, in any order; only one full-text index can cover a set of
fields, and it can't have a `WHERE` condition. The words are a string literal, not a field or a
`@request.*` value, and are read as a
[web search](https://www.postgresql.org/docs/current/textsearch-controls.html#TEXTSEARCH-PARSING-QUERIES):
quotes for a phrase, `or`, and `-` to exclude; any text is accepted, and none matches nothing.
`@rank` orders by how well a record matches the filter's `fts()` calls, where words of the first
four fields of the index weigh most to least, and those of the rest as the fourth. It is
computed for every match, so keep it for searches that don't match most of a large table.

Rules can search too, and apply to searches as to any request. A hidden field can be searched
by superusers only. Password fields and an auth collection's `email` and `tokenKey` can't be indexed.

## Sign-in

- **Password:** `auth-with-password`, with the identity fields set in `passwordAuth`.
- **OAuth2:** Google, Apple, GitHub, GitLab, Discord, Microsoft, Facebook, Bitbucket, Twitch,
  Spotify, Patreon, Kakao, X (`twitter`), Box, Gitea/Forgejo (`gitea`), Gitee, Instagram
  (`instagram2`), Lark, Linear, LiveChat, mailcow (with your URLs), monday.com (`monday`),
  Notion, Planning Center (`planningcenter`), Strava, Trakt, WakaTime, Yandex, and any OpenID
  Connect provider (`oidc`, `oidc2`, `oidc3` with your URLs), with PKCE (except Linear). An OpenID Connect provider
  without a user info URL is read from its validated `id_token`; set `extra.jwksURL` to verify
  its signature, `extra.requireSignature` (`true`) to refuse the provider without it, and
  `extra.issuers` to accept only some issuers. Any provider can set `extra.httpsOnly` (`true`) to
  refuse redirects from `https://` to `http://` on its requests. Only emails the provider has
  verified are used to find existing records. Client secrets are never returned by the API.
- **OTP:** a numeric code sent with the `otp.emailTemplate` (`{OTP}`, `{OTP_ID}`). It's
  single-use and it expires. Wrong attempts are counted by client address (an IPv6 one by its
  /64). The address that asked for the password has 5. Every other address has 3, and together
  they have one for each 20,000 codes there are, at least 15 and at most 95 (by `otp.length`:
  15 up to 5 digits, 50 for 6, 95 from 7), so a code takes at most 100 wrong guesses, and using
  one up takes 5 addresses or more (32 with the default 8 digits). Keep the default length
  where codes matter. Someone who asks for another's code first is the one with 5, and the
  owner then has 3, out of what others have left. Behind a reverse proxy, set the
  [trusted proxy headers](configuration.md#application-settings): without them every client has
  the proxy's address, and five wrong guesses end a code for everyone. A pending password stops
  working when the account's tokens are revoked or its password or address changes.
- **MFA:** with `mfa.enabled`, the first sign-in answers `401 {"mfaId"}`, and a sign-in with
  another method plus that `mfaId` returns the token. `mfa.rule` limits MFA to some records. It
  is read against the record signing in (also as `@request.auth`), and it holds, asking for the
  second method, when it holds either without the sign-in request's query, headers and body or
  with them. So a request value can add the requirement and never waive it:
  `@request.headers.x_trusted != "s3cr"` holds without the header, so it asks for the second
  method even when the header is sent.

Emails (verification, password reset, email change, OTP, new-device alerts) are sent through the
SMTP server in the settings. While SMTP is disabled, they're written to the log.

## Filters and API rules

Filters and rules share one small expression language:

- operators: `=`, `!=`, `>`, `>=`, `<`, `<=`, `~` (contains), `!~`, and the `?`-prefixed "any of"
  variants for multi-valued fields;
- `&&`, `||` and parentheses;
- relation paths (`author.org.name`, `tags.name ?= 'x'`);
- `@request.*`: `@request.auth.*` (the signed-in record's fields, and relation paths from it:
  `@request.auth.team.owner = @request.auth.id`, `@request.auth.groups.name ?= 'editors'`),
  `@request.body.*`,
  `@request.query.*`, `@request.headers.*`, `@request.method` and `@request.context`, which is
  what the rule is checked for: `expand`, `realtime`, `protectedFile`, `batch`, `oauth2`, `otp`,
  `password`, or `default` for anything else;
- date macros, in UTC: `@now`, `@yesterday`, `@tomorrow`, `@todayStart`, `@todayEnd`,
  `@monthStart`, `@monthEnd`, `@yearStart`, `@yearEnd`; and numbers: `@second`, `@minute`,
  `@hour`, `@weekday` (0 is Sunday), `@day`, `@month`, `@year`;
- JSON paths (`meta.key`), and the `:length`, `:lower`, `:each` and `:isset` modifiers (on
  request data, `:isset` and `:length` work on `@request.body.*` only);
- `@collection.name[:alias].field` to look at other collections, e.g.
  `@collection.members.post = id && @collection.members.user = @request.auth.id` (true when some
  row of `members` matches; each alias is a separate row, up to 6 per expression in an API rule, and
  up to 2 in a filter a client sends);
- `geoDistance(lonA, latA, lonB, latB)` in kilometers, e.g.
  `geoDistance(loc.lon, loc.lat, 23.32, 42.69) < 25` (see [Places](#places)). It is null when a
  coordinate is (the point of an empty relation, or of a row a view's outer join didn't find),
  so `<`, `<=`, `>` and `>=` don't match it;
- `fts(fields, words)`: full-text search, e.g. `fts('title,body', 'quick fox') = true`
  (see [Full-text search](#full-text-search));
- `jsonContains(field, json)`: the value holds the JSON, as PostgreSQL's `@>` does, e.g.
  `jsonContains(meta, '{"tags":["new"]}') = true` or `jsonContains(tags, '["a","b"]') = true`.
  The `json*()` functions take a JSON or multi-valued field of the record itself, or a path in
  a JSON field (`meta.tags`), not a relation path such as `author.meta`;
- `jsonPath(field, path)`: the [SQL/JSON path](https://www.postgresql.org/docs/current/functions-json.html#FUNCTIONS-SQLJSON-PATH)
  finds something, e.g. `jsonPath(meta, '$.sizes[*] ? (@ > 40)') = true` (`like_regex` only in
  rules and for superusers);
- `jsonType(field)`: `object`, `array`, `string`, `number`, `boolean` or `null`, or empty when
  there is nothing at the path, e.g. `jsonType(meta.tags) = 'array'`;
- `strftime(format, [time, modifiers...])`, which formats a date as
  [SQLite's strftime](https://sqlite.org/lang_datefunc.html) does, with its format codes and
  modifiers, e.g. `strftime('%Y-%m', created) = '2026-01'` or
  `strftime('%w', due, '+1 day') = '0'`. The time is a date, a field or a number (a Julian day,
  or Unix time with `'unixepoch'`), and the current time if left out. It returns `''` when the
  time or a modifier isn't valid.

A function's arguments are fields and values: a function can't be an argument of another
function.

A rule of `null` allows superusers only, and `""` allows anyone. Filters are compiled to
parameterized SQL, so PostgreSQL's planner and your indexes do the work.

**A refused create** answers 400 without field errors: whether an address or another unique
value is taken, or a related record exists, is only told to a caller for whom the create rule
holds on the submitted values.

**Values that aren't there.** An operand is *missing* when the request doesn't give it: `null`,
any `@request.auth.*` of a guest, an auth field the caller's collection doesn't have, a
`@request.query.*`, `@request.headers.*` or `@request.body.*` value that wasn't sent, or a JSON
`null` in the body. Every comparison with a missing operand is false except `=` and `!=`, which
take it as empty: `title = @request.query.q` matches an empty title when `q` isn't sent, so
`@request.auth.id != "" && members ?= @request.auth.id` is how to say "signed in and a member".

**Empty values.** `""` and `null` match an empty text, an empty date, and a field of a related
record that isn't there (`author.name = ""`), and two empty values are equal. A key of a JSON
field is different: `meta.k = ""` matches the key that holds `""`, not a missing key. `~` and
`!~` never match a missing related record or JSON key, and read an empty date as `""`. In
filters and rules an empty date is below every date, as in PocketBase: `due < @now` includes a
record without a `due`, so write `due != "" && due < @now` to leave it out. An index can't
read such a comparison as a range: paging back with `due < …` and `sort=-due` reads every newer
entry first. With `due != "" &&` beside it, on a field of the record itself, it can. An
`autodate` set on create, such as `created`, is compared as it is: a record from before the
field was added (or imported without a value) has none and isn't before any date, unlike in
PocketBase, and so is the time field of a time-series collection. The case of the empty date
doesn't apply to the date of a related record that isn't there, to an empty value the request gives
(`due <= @request.query.until` matches no empty `due` when `until` is empty), or to the filters
of [cleanup jobs and automations](automations.md), where a record without a date is before none: a cleanup of
`expiresAt < @now` keeps the records that never expire. A number or bool ordered against a text
that isn't a number is the lower one (`price < ""` matches, `price > ""` doesn't); an
[exact number](#exact-numbers) matches neither. That holds for any such text except one: an empty
value the request gives (`@request.auth.*`, `.query.*`, `.headers.*`, `.body.*`) orders nothing
against a number or bool, a `:length` or a `geoDistance()`, so `amount <= @request.auth.limit`
matches nothing for a caller whose `limit` is `""`. PocketBase matches there.

**A lookup without a row.** When an `@collection` lookup finds no record, its text, number and bool
columns have no value: `= ""`, `= null`, `!= ""` and `!= null` don't match them (PocketBase matches
the first two). A date column is still empty to `=`, and so are a JSON field and a `geoPoint` to `=
null`. `!=` doesn't hold between such a column and another empty value. Its lists hold nothing, so
`=` with a value, `!= ""`, `:length != 0` and ordering comparisons on them don't match. Nor is the
`:length` of its text a number: `:length = 0` doesn't match. Through a relation, a lookup without a
row (or a single relation that leads to no record) reads as a missing related record: `= null`
matches it, and so does `= ""`, except on a `geoPoint` or a JSON value. `!= ""` on a `geoPoint` and
`:length = 0` still don't match.

**Lists.** `~` on a multiple field (`tags ~ "a"`) holds when any item contains the text, `!~` and
`?!~` when none does, and `"[]"` is the empty list. The other operators ask for every item, and
with `?` for any. With `:each`, and for paths through a multiple relation (`rel.name` where `rel`
takes several), every operator without `?` asks for every item.

A list of the request (`@request.auth.teams`, `@request.body.tags`, `@request.auth.teams.name`)
can be compared with another list. Two lists on their own are compared with `=` and `!=` as a
whole, in order, and with `?=` for an item in common; other operators are refused, and a path
that leads to nothing is not the same list as an empty one. Two lists of items (paths, or with
`:each`) are compared in pairs (numbers and texts have no order between them there): every pair,
or with `?` any. A list without items, the caller's or a related record's, has nothing to be
equal to or contained in: `=`, `~` and their `?` forms don't match it, though another such list
is just as empty (PocketBase takes the two as equal). `!=` still holds where the other side has
a value, so `projects.id != @request.auth.teams.id` matches every record with projects for a
guest. A guest's value is missing altogether, not an empty list, so `=` and `?=` take it as
empty and match records without related items: add `@request.auth.id != ""` to a rule that
compares with the caller's values where guests mustn't match. A list on its own compared with a
list of items (`projects ?= @request.auth.teams.id`) matches nothing: write both sides the same
way.

**Submitted relations.** `@request.body.<relation>.<field>` reads the records the request names,
e.g. `@request.body.project.locked != true`. It is missing when the relation isn't sent, so add
`@request.body.project:isset = true` where the request has to send it. Modifiers (`:isset`,
`:length`, `:lower`, `:each`) can't follow a submitted relation: a rule with one is refused.

**Sort** takes fields, `@rowid` and `@random`, with `-` for descending, e.g. `sort=-created,title`.
Records without a date come before every date (and last with `-`). Text is sorted with the
database's collation, but `<` and `>` in filters compare it byte by byte (`COLLATE "C"`), so
don't page by a filter on the last text seen: use cursors (below), or create the database
with the `C.UTF-8` collation to have both agree.
`@rank` orders by [full-text](#full-text-search) relevance. It also takes a path in a JSON field (`meta.price`, ordered as JSON: numbers as numbers) and a
relation path to one value (`author.name`, seen through the related collection's list rule as in
a filter). Records with nothing at the path come first ascending.

**Expand** loads related records into each record's `expand` key. It follows relation fields
(`expand=author.org,editors`) and back-relations (`expand=comments_via_post`), up to 6 levels,
and checks each record against its collection's rules: the view rule for records a relation field
names, the list rule for those of a back-relation. A request names at most 24
relations (the rest are left out) and loads at most 5000 records per path, and is refused when
the answer would hold more than 50,000 records, counting each copy of a record that many others refer to.

**Cursors.** `page` skips rows, so deep pages get slower, and rows move between pages as records
are added or removed. A list asked with `cursor` pages by position instead: ask for the first page
with an empty `cursor`, and pass each answer's `cursor` to get the next, until it is `""`.

```text
GET /api/collections/posts/records?sort=-created&perPage=100&skipTotal=1&cursor=
GET /api/collections/posts/records?sort=-created&perPage=100&skipTotal=1&cursor=nXb3...
```

Every page costs what the first does when the first sort field is indexed, and records added or
removed elsewhere neither repeat nor hide any. A cursor belongs to the caller who made it: it
works only for the same signed-in record (or guest), collection and `sort`, and is meant for the
same request otherwise (send the same `filter`, and what rules read from headers, query or body).
It can't be read or altered, and stops working if the installation's token secret changes.
`page` is ignored, and `@random` and `@nearest()` can't be paged.

**Totals.** A list's `totalItems` is counted for the same filter, rule and caller, and the count
is kept for up to 5 seconds, until any collection's data changes (from any instance or program),
whichever comes first. Counts over view collections, and filters that depend on the time (`@now`,
`strftime()`), are never kept. `skipTotal=1` skips the count.

**Fields** picks what a JSON answer holds, as in PocketBase: any successful one (records,
auth, settings, collections, batch, routes), and realtime records.

- `fields=id,title` keeps those keys; in lists, of each item (the page envelope stays).
- Paths go into objects and lists of objects: `expand.author.name`, `meta.tags.label`.
- `*` keeps every key at its level: `*,expand.author.id`.
- `:excerpt(max, withEllipsis?)` turns HTML into a plain-text excerpt of about `max`
  characters, e.g. `fields=id,title,body:excerpt(200,true)`; other values are left as they are.
- A `fields` that can't be parsed (`body:excerpt(0)`, unbalanced parentheses) gets a 400.

## Compression

JSON answers over 1 KB are gzipped when the client accepts it (`Accept-Encoding`; browsers
and the SDKs do), so a page of 30 records is about a sixth of its size on the wire. Answers
that carry a token or a secret are never compressed, so an attacker who can inject text into a
page can't learn them from the compressed length (BREACH): sign-ins, token refreshes,
impersonation, file tokens, the answer that creates an API key, the ones that save a cron job or
an automation (they carry a webhook's signing secret), setup, Apple client secrets, and any JSON
answer with a `"token"` key, so a custom route that signs users in is covered too. Neither are
files, which are served as stored, nor answers marked `Cache-Control: no-transform`.

Compressing a page of records takes about 25 µs of CPU. Where bandwidth costs nothing (the
clients on the same network, say), `--no-compression` (or `compression = false` in the
`[server]` config) turns it off.

## Files

Files are uploaded with `multipart/form-data` on create and update:

- `avatar` replaces a field's files, `files+` appends, and `files-` (or a list of the names to
  keep) removes.
- A list of names keeps those files in the order sent; an empty value removes all. A name that
  isn't one of the record's files (a stale one, or a URL) is refused with
  `validation_invalid_file`, on create and update, and nothing changes.
- Other fields are sent as form values, or as JSON in `@jsonPayload`.
- Types are detected from the content (never the name) and checked against `mimeTypes`.
- Thumbnails (`?thumb=100x100`, `0x300`, `200x100t`/`b`/`f`) are generated on first request and kept;
  see [thumbnails](#thumbnails) for what a client app should know. An `f` (fit) size never
  enlarges a picture.
- Downloads support byte ranges (`Range`), so audio and video can be streamed.
- Protected files need a file token (`POST /api/files/token`, `?token=`).
- Deleting a record deletes its files, and removing a file field from a collection deletes that
  field's files.

Files are stored under `--storage-path`, or in an S3 bucket
([configuration](configuration.md#file-storage-in-s3)).

### Thumbnails

`GET /api/files/{collection}/{record}/{filename}?thumb=WxH` answers with a resized copy of a PNG,
JPEG, GIF or WebP image. For a client app:

- **Declare the sizes you use.** A size is served only when it is `100x100` or one of the file
  field's `thumbs` (Data → the collection → Schema), so that nobody can make a thumbnail of every
  size. For any other size the answer is `200` with the **original** file, as PocketBase's is, and
  the header `X-Thumb-Error` says why (for example `the size "64x64" is not one of this field's
  thumbs (100x100, 300x200)`). Check for the header when a thumbnail looks too large; scripts of another origin may read it.
  With `s3.presignedDownloads` on, the answer is a redirect to the bucket and the header is on
  that redirect only: a browser follows the redirect without showing its headers to a script
  (`fetch` with `redirect: "manual"` gives an opaque response). Read it with a client that
  doesn't follow redirects (`curl -i`), or leave the setting off when a page's script needs it.
- **Sizes:** `WxH` fills the box and crops the middle, with `t` (top), `b` (bottom) or `f` (fits
  inside, no crop) after it; `0xH` and `Wx0` keep the proportions. At most 4000 pixels a side, and
  an image of more than 100 MiB is served as it is (`X-Thumb-Error` says it is too large to be resized).
- **What comes out:** a JPEG stays a JPEG, a GIF a (still) GIF, a PNG a PNG, and a WebP a JPEG,
  or a PNG when it has transparency. A photograph is turned as its metadata says, so a picture
  taken with a phone held upright is upright. A file that isn't one of those types (an HEIC photo
  from an iPhone, an SVG, a PDF) is served as it is, with `X-Thumb-Error` saying so; resize it
  before the upload, or store a JPEG next to it.
- **The first request makes the thumbnail**, in a few tens of milliseconds for a photo of a few
  megapixels and about half a second for one of 48; later requests read it from storage. Requests
  for the same new thumbnail wait for one to be made. A few thumbnails are made at the same time
  (by the number of CPUs), so a page that asks for hundreds new ones at once is answered as they
  are made.
- **Protected files** are served when the view rule of the record holds for the download: for
  the account of the file token (`?token=`), and the request's `@request.query.*` and
  `@request.headers.*`.
- **Caching:** public files and their thumbnails are served with `Cache-Control: max-age=2592000,
  stale-while-revalidate=86400` (protected ones with `private, no-store`), `Access-Control-Allow-Origin`
  and `Cross-Origin-Resource-Policy: cross-origin`, so an app on another origin can show them, also
  from a page that isolates itself. A file's name changes with its content, so a cached copy
  of the file is never stale. A thumbnail keeps its URL when *Clear thumbnails* makes it again,
  so a cached one can show the previous image for up to 30 days.
- A thumbnail is deleted with its file. To make them again (after changing how they are made), use
  Settings → Storage → *Clear thumbnails*; they are generated again as they are asked for.


## Realtime

Realtime is a Server-Sent Events stream (`GET /api/realtime`) whose subscriptions a client sets
with `POST /api/realtime`; with the SDK, `sb.collection("posts").subscribe("*", ...)`.
Topics are `posts/*` and `posts/{id}`, optionally with `filter`, `expand` and `fields` options.
A client may hold at most 1000 subscriptions, each topic at most 2500 characters and without
line breaks. Each
subscriber only receives events its list or view rule allows. Changes are announced through
PostgreSQL `LISTEN/NOTIFY`, so they reach the subscribers of every instance sharing the database
(see [several instances](deployment.md#several-instances)). A server can also cap open streams
(`realtime_max_connections`, `realtime_max_connections_per_ip`) and close idle or old ones
(`realtime_idle_timeout_seconds`, `realtime_max_timeout_seconds`); see
[the server configuration](configuration.md#server-configuration). A client that doesn't keep up
(512 events or 32 MiB waiting for it) is disconnected, and counts towards the caps until its
connection has ended; on Linux, a connection that takes nothing for
`response_write_timeout_seconds` (60) is closed, which a client reading very slowly (around 1 KB/s)
can be too.

Every change of a collection table is announced, whatever makes it: the records API, auth flows
(verifying an email, resetting a password), hooks and migrations writing SQL, the SQL console,
or other programs writing to the tables. A trigger on each table writes the event in the
change's transaction, so rolled-back changes are never announced. A session can skip events for
a bulk load with `SET slonbase.realtime = off`.

While a stream stays open, its client has not missed an event it subscribed to. When the database
can't be reached, delivery waits and tries again, for up to 30 seconds at each step. After that, or
when events are known to be lost (events are kept for five minutes), the server ends the streams
concerned. A client that reconnects should load its data again, as after any lost connection:
events are not sent again.

A subscription whose own access check runs past `database.statement_timeout`, or waits that long
for a lock (a costly filter), has its client's stream ended too. It delays delivery meanwhile:
events are sent in order, so the ones behind it wait while the checks run, usually for about two
statement timeouts, since a client's own checks are made one at a time and none after the one that
ends its stream. Several such clients, or one that keeps reconnecting, add to the delay. Events are
kept for five minutes: should delivery fall further behind than that, every stream that may have
missed one is ended.

The checks made for one client alone also have 30 seconds for an event, all together, so that many
subscriptions that each stay under the statement timeout can't hold delivery for minutes. A client
whose checks take longer has its stream ended.

## Upsert

`PUT /api/collections/{collection}/records` updates the record with the body's `id`, or creates
one. It also works in a batch.

With `?onConflict=`, records are matched by the fields of a unique index instead, as data synced
from another system usually is:

```text
PUT /api/collections/products/records?onConflict=sku
{"sku": "A-100", "price": 12}
```

- The fields must be exactly those of a unique index (`onConflict=shop,code`), of text or number
  type and not [generated](#generated-fields); a `COLLATE NOCASE` index, or one on a
  [case-insensitive](#case-insensitive-text) field, matches in any case. A partial index counts only if its condition is `field != ''` on
  one of them. Hidden fields are for superusers only. An index covers each field once: one on
  `(a, lower(a))` isn't a key of `a,b`.
- On an auth collection, `onConflict=email` matches the email in any case. A record whose email
  the caller may not see (not theirs, not `emailVisibility`, not one they manage) counts as
  absent, as it does in a filter.
- The body must give each of them a value that isn't empty. An `id` in it is ignored when a
  record is found: the update's rules and hooks don't see it as `@request.body.id`.
- The request then is an update or a create: that rule, those hooks and events. A record the
  caller may not update counts as absent, so the create fails on the taken value.
- Two upserts of one key at the same time make one record.
- It counts against the rate limits of a create and of an update (`products:create` and
  `products:update`, sharing their counters), and once against a rule both meet (`/api/`).
- It waits its turn among the heavy writes, as a batch does.

## Batch requests

`POST /api/batch` runs record creates, updates, upserts and deletes in one transaction: all of
them apply, or none. It is off until `batch.enabled` is set in the settings; while it is off, the
answer is `403` ("Batch requests are not allowed."). The body is

```json
{"requests": [
  {"method": "POST",   "url": "/api/collections/posts/records", "body": {"title": "One"}},
  {"method": "PATCH",  "url": "/api/collections/posts/records/abc123", "body": {"title": "Two"}},
  {"method": "PUT",    "url": "/api/collections/posts/records", "body": {"id": "abc999", "title": "Three"}},
  {"method": "DELETE", "url": "/api/collections/posts/records/def456"}
]}
```

- `PUT` on the records URL is an [upsert](#upsert). A request may also carry `headers`, and a
  `?fields=` in its URL. Its own `Authorization` header is ignored: every request runs with
  the batch's auth and its rules, and with the request hooks. Headers a reverse proxy sets (the
  forwarding ones, `Host`) can't be overridden.
- With `multipart/form-data`, the JSON goes in `@jsonPayload` and the files of a request are
  named `requests.{index}.{field}`.
- The answer is a list with a `{"status", "body"}` for each request, in order. If one fails,
  nothing is committed and the error names it under `data.requests.{index}`. If the batch takes
  longer than the `timeout`, nothing is committed either, and the answer is `400` ("Batch
  transaction failed: the batch took too long.").
- Limits (settings `batch`): `maxRequests` (50), `timeout` in seconds (3) and `maxBodySize`
  (0: 128 MiB, which is also the most it can be set to).

## Settings

`GET /api/settings` returns the settings by section, as listed under
[application settings](configuration.md#application-settings), to superusers. Passwords and
secrets (`smtp.password`, `s3.secret`, `backups.s3.secret`) come back empty, and a viewer also
gets the servers and addresses blank (see [roles](#roles)). The sections that have their own
endpoints (roles, API keys, automations, templates, extension values) are left out.

`PATCH /api/settings` takes an object of sections and answers with the saved settings in the
same shape. A section you send is merged into the stored one key by key (so `{"logs":
{"maxDays": 7}}` leaves the other `logs` keys alone); lists and plain values are replaced as a
whole. A password or secret sent empty, or left out, keeps the stored one. Unknown sections and
the sections that have their own endpoints are ignored. An object section (every one but
`superuserIPs`, a list of addresses) sent as something other than an object gets `400`, and invalid values get `400` with the reasons by key, in `data`, as for
records: `{"data": {"meta": {"appName": {"code": "validation_required", ...}}}}`. As for any
answer, `?fields=` picks what is returned.
