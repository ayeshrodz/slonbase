# Places, vectors and time series

Data that plain fields don't cover: points and shapes on a map, embeddings, rows that arrive
over time, slow reports and large imports. All of it is slonbase's own.

## Places

A `geoPoint` field holds `{ "lon": …, "lat": … }`, filtered with `geoDistance()`.

- `sort=@nearest(loc,[23.32,42.69])` lists the closest to a place (longitude, latitude) first,
  and last the records without a point (an empty one is `{"lon": 0, "lat": 0}`). With slonbase's
  JavaScript SDK: `sb.collection("places").nearest("loc", { lon: 23.32, lat: 42.69 })`; with the
  Python one: `sb.collection("places").nearest("loc", {"lon": 23.32, "lat": 42.69})`.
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
`sb.filter('geoIntersects(area, {:g}) = true', { g: JSON.stringify(geometry) })` (in Python,
`g=geometry`, with a `dict`). Edges follow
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
  `sb.filter('vectorDistance(embedding, {:v}) < 0.4', { v: JSON.stringify(vector) })` (in Python,
  `v=vector`, with a list).
- `sort=@nearest(embedding,[0.1,0.2,…])` lists the closest first (`-@nearest(…)`, the
  farthest), records without a vector last. Records at the same distance are in no particular
  order. A long vector makes a long URL: check your proxy's limit. With slonbase's JavaScript
  SDK, and with the Python one: `sb.collection("docs").nearest("embedding", vector)`.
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

### GET /api/collections/meta/time-series

Whether the database has TimescaleDB, and whether it compresses. Superusers.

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
- Ids must be unique. Such a view can have [indexes](fields.md#indexes); rules work as for any view, and
  like views it sends no realtime events. A change elsewhere that would take away a field one of
  its indexes uses is refused: change the indexes first.
- It is filled again when it is made again: when its query or indexes change, when any
  collection's fields change, and after a backup is restored. A slow query makes those slow.

### POST /api/collections/{collection}/refresh

Runs the view's query again. Superusers. In slonbase's JavaScript and Python SDKs:
`sb.collection("totals").refresh()`.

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

### POST /api/collections/{collection}/import

Loads the request's CSV or NDJSON body, as described above. Superusers. In slonbase's JavaScript
SDK: `sb.collection("posts").importRecords(data, { format: "csv", atomic: true })`; `data` can
also be a list of objects, without `format`. In the Python SDK:
`sb.collection("posts").import_records(data, format="csv", atomic=True)`, where `data` is a text,
bytes, a `Path`, an open file or records (without `format`).
