# Migrating from PocketBase

slonbase implements PocketBase's API, so most apps move over by pointing PocketBase's SDK at the new URL.
`slonbase import-pocketbase` brings over the data.

## What is tested

The compatibility is tested, not just intended. In CI, the official PocketBase JavaScript SDK
runs the same tests against PocketBase 0.43 and against slonbase, a differential runner sends
both servers the same requests and compares the answers, and an import check imports a real
PocketBase 0.43 backup and reads it back through the SDK (see [compat/](../compat/)). Data from
PocketBase 0.23 and later, and the Dart SDK (which calls the same API), are expected to work but
are not tested in CI. If you find something that behaves differently from PocketBase and isn't
listed on this page, [open an issue](https://github.com/ayeshrodz/slonbase/issues).

## Importing the data

```sh
slonbase setup --database-url 'postgres://...' --email you@example.com   # once
slonbase import-pocketbase /path/to/pb_data      # or a PocketBase backup .zip
slonbase serve
```

Add `--no-settings` to leave PocketBase's settings out. The importer reads PocketBase 0.23+
data (`data.db` and `storage/`) without changing it, and
brings over:
- collections with their ids, fields, rules, indexes and auth options (OAuth2 providers,
  templates, MFA/OTP settings);
- records with their ids and timestamps, including password hashes, so users sign in with their
  passwords as before (both use bcrypt; with `security.password_hash = "argon2id"` or the hardened
  profile, an imported hash still verifies and is hashed again with Argon2id at the user's next
  sign-in, in the background: a password longer than 71 bytes stays bcrypt, and so does a hash
  whose rewrite fails, which is logged);
- superusers (except emails slonbase already has), OAuth2 account links, files (thumbnails are
  made again on request) and settings: the `meta`, `smtp`, `s3`, `backups`, `batch`,
  `rateLimits`, `trustedProxy` and `logs` sections.

It does not bring over PocketBase's request logs or its own state (the multi-factor, one-time
password and known-device records of `_mfas`, `_otps` and `_authOrigins`): of PocketBase's system
collections, only the superusers and the OAuth2 account links are imported.

The `pb_data` directory may be read-only: when SQLite can't read the database where it is, a
copy is read, made beside slonbase's backups, where a backup zip is extracted too.

Stop PocketBase first, and import into an installation that doesn't have those collections yet.
Things it can't carry over are reported instead of failing the import:
- view collections whose queries use SQLite-only SQL (`strftime`, ...): recreate them with a
  PostgreSQL query;
- rules slonbase can't evaluate (a back-relation, the `:changed` modifier, ...): the rule is
  left `null`, so only superusers have that access (for `authRule`, nobody can sign in; an
  `mfa.rule` asks everyone for the second factor) until you write it again;
- indexes PostgreSQL refuses, and fields whose names begin with an underscore, with their
  values. A field whose index is refused no longer signs anyone in; an auth collection left with
  none of its identity fields has password sign-in turned off (with MFA, which needs two methods,
  `authRule` is left `null` instead);
- the superuser address allowlist (`superuserIPs`), which the import doesn't copy: set it again
  after the import, because while it is empty slonbase accepts superusers from any address
  ([configuration](configuration.md#trusted-proxy-and-superuser-ips));
- settings encrypted with `PB_ENCRYPTION`, unless slonbase runs with the same value as its
  encryption key (`SLONBASE_ENCRYPTION_KEY`), in which case the import brings them along
  ([encrypting the settings](configuration.md#encrypting-the-settings)); otherwise set them again
  in the dashboard;
- files kept in S3 by PocketBase: copy them to slonbase's storage under the same
  `{collectionId}/{recordId}/` keys.

Records are written directly: hooks and realtime events don't run for them. The import is
tested end to end in CI against the PocketBase release (`compat/import/run.sh`).


The command prints a report: what was imported, and each thing it couldn't carry over, with
the reason.

## Pointing your app at slonbase

First, keep PocketBase's SDK and change only the URL:

```js
const pb = new PocketBase("https://new.example.com");   // the only change for most apps
```

PocketBase's JavaScript SDK is tested against slonbase in CI; the Dart SDK uses the same API but
isn't tested. Tokens issued by PocketBase aren't valid on slonbase, so users sign in again.
Their passwords keep working.

Then, recommended for JavaScript and TypeScript apps, move to
[slonbase's own SDK](https://github.com/slonbase/js-sdk) (`npm install slonbase`). It has the method names and arguments of
PocketBase's JavaScript SDK 0.29:

```js
import Slonbase from "slonbase";

const sb = new Slonbase("https://new.example.com");
```

What differs is listed in [its README](https://github.com/slonbase/js-sdk#moving-from-pocketbase). An app that already used
PocketBase's SDK with slonbase keeps its users signed in with
`new Slonbase(url, new LocalAuthStore("pocketbase_auth"))`. For Dart, stay with PocketBase's Dart SDK.

For Python, [slonbase's SDK](https://github.com/slonbase/python-sdk) (`pip install slonbase`) has PocketBase's method
names written in snake_case (`getFirstListItem` is `get_first_list_item`). PocketBase has no official Python SDK. See
the [Python SDK guide](sdks/python.md).

## JavaScript hooks

Copy `pb_hooks/*.pb.js` to slonbase's hooks directory. The [extending guide](extending.md) lists
everything that's available. The differences to watch for:

- **SQL is PostgreSQL.** Queries through `$app.db()` (`newQuery`, the query builder,
  `$dbx.exp`) and in view collections run on PostgreSQL, so SQLite-specific SQL (`strftime`,
  `json_extract`, `datetime('now')`, ...) needs porting. The builder's own SQL (`select`,
  `$dbx.hashExp`, `insert`, ...) is written for PostgreSQL, and `upsert` works. Collections are tables in the `slonbase` schema, named after the collection.
- **`onModel*` hooks see records and collections.** PocketBase also runs them for its internal
  models (logs, `_mfas`, `_otps`, `_authOrigins`); slonbase keeps those in its own tables,
  outside the hooks. Any hook missing from slonbase fails with a `ReferenceError` when the file
  loads, so you'll know right away.
- **Record writes run in a transaction**, so throwing in `onRecordCreateExecute` after
  `e.next()` rolls the insert back; PocketBase's records API keeps it. A handler that doesn't
  call `e.next()` fails the write (model and collection hooks, too), where PocketBase skips it
  and answers as if it happened.
- **After-error hooks run in the background**, after the rollback, like the after-success
  hooks; their errors are logged and don't change the response.
- **`onRealtimeConnectRequest`'s `e.next()` returns once the connection is open**, where
  PocketBase's returns when it closes. Code after it runs at connect time.
- **Realtime connections have no idle or maximum timeout** unless a connect handler sets
  `e.idleTimeout` or `e.maxTimeout`, or the server sets `server.realtime_idle_timeout_seconds`
  and `server.realtime_max_timeout_seconds` for all of them (PocketBase closes them after 5
  minutes idle and 30 minutes in all; the SDKs reconnect either way). See
  [the server configuration](configuration.md#server-configuration).
- **`$template` escapes everything the same way**, where Go escapes by context (inside
  `<script>`, URLs, ...). Use `js` and `urlquery` there.
- **File reads are off until you choose a directory.** `$os.readFile`, `$os.dirFS` and
  `e.fileFS` read only inside `hooks.files_dir`; PocketBase's hooks can read any file the
  process can. Set it to the directory your hooks read from (templates, fixtures) before
  moving them over.
- **Handlers can have time and memory limits.** `hooks.timeout_seconds` and
  `hooks.memory_limit_mb` stop a handler that runs too long or uses too much memory; a new
  installation made with `slonbase setup` starts with 60 seconds and 128 MB. A hook that does
  slow work (a large import, a long export) may need a higher limit or a cron job, which has
  an hour. See [how hooks run](extending.md#how-it-runs).
- **Outbound calls can be guarded.** With `hooks.guard_http = true`, `$http.send` refuses
  this server and private networks except the hosts in `hooks.allow_hosts`. It is off by
  default, as in PocketBase.
- **Mail from hooks has recipients, a subject and a body.** `cc`, `bcc`, `headers`,
  attachments, a `from` other than the configured sender and a `text` beside `html` are an
  error, as is adding a recipient in `onMailerSend`.
- **`$http.send` waits 300 seconds at most** (120 by default). The time it waits doesn't
  count towards the handler's time limit.
- **`e.requestInfo` in `onRecordEnrich` can also be called** (`e.requestInfo()`), as earlier
  releases of slonbase had it.
- **The engine is QuickJS** rather than Goja. It's standard JavaScript (ES2023), with no Go types.
- Go extensions (`main.go`) can't be carried over. slonbase's equivalent is its
  [Rust library](rust.md).

### What PocketBase has and slonbase hasn't

A hook that uses one of these fails when that line runs, so search your hooks for them.

| PocketBase | In slonbase |
| --- | --- |
| Record: `getRaw`, `setRaw`, `setIfFieldExists`, `replaceModifiers` | `get`, `set` (which applies `+` and `-` modifiers), `collection().fields` |
| Record: `tokenKey`, `setTokenKey`, `refreshTokenKey`, `setRandomPassword` | hooks never see the token key; `setPassword` with `$security.randomString(30)` changes it too |
| Record: `fresh` | `$app.findRecordById` reads the stored record |
| Record: `getUploadedFiles`, `getUnsavedFiles`, `findFileFieldByFile`, `baseFilesPath` | `e.findUploadedFiles` in request hooks and routes; `collection().fields` |
| Record: `getGeoPoint`, `getInt64`, `unmarshalJSONField`, `setExpand`, `mergeExpand` | `get`, `getInt`; read relations with `$app.findRecordsByIds` |
| Record: `customData`, `fieldsData`, `dbExport`, `pk`, `lastSavedPK`, `markAsNotNew`, `tableName`, `marshalJSON`, `unmarshalJSON`, `postScan`, `hookTags`, `ignoreUnchangedFields` | `id`, `publicExport()`, `toJSON()`, `load()`, `withCustomData`; the others are Go internals |
| Events: `setCookie`, `status`, `stream`, `xml`, `getAll`, `setAll`, `flush`, `written`, `isTLS`, `e.response` | `e.setHeader` (for a cookie, `Set-Cookie`), `e.json`, `e.string`, `e.html`, `e.blob` with the status, `e.get`/`e.set` |
| `$app.findAllRecords` | `$app.recordQuery(collection).all(records)`, `findRecordsByFilter` |
| `$app.findAuthRecordByToken` | `e.auth` of a request with that token |
| `$app.canAccessRecord`, `expandRecord`, `expandRecords`, `saveNoValidate`, `unsafeWithoutHooks`, `validate` | none: check access in the hook, read relations with `findRecordsByIds`, use `save` |
| `$app.subscriptionsBroker` | `$app.publish`, `$app.realtime()` |
| `$app.cron` | `cronAdd`, `cronRemove` |
| `$app`: collection and table helpers (`truncateCollection`, `saveView`, `deleteView`, `tableColumns`, `tableInfo`, `hasTable`, `syncRecordTableSchema`, `isCollectionNameUnique`, ...) | the collections API and migrations; SQL through `$app.db()` |
| `$app`: external auths, auth origins, OTPs, MFAs, logs (`findAllExternalAuthsByRecord`, `findOTPById`, `deleteOldLogs`, ...) | the records, logs and settings APIs |
| `$app`: `dataDir`, `isDev`, `restart`, `bootstrap`, `reloadSettings`, `newFilesystem`, `newBackupsFilesystem`, `auxDB`, `concurrentDB`, `nonconcurrentDB`, `withContext`, `txInfo`, the migration runners | none (`$app.db()` for SQL, `$app.createBackup` for backups) |
| `$security`: `createJWT`, `parseJWT`, `parseUnverifiedJWT`, `encrypt`, `decrypt`, `hs512`, `pseudorandomStringWithAlphabet` | `$security.hs256` and `equal` to sign and compare; the record's `new...Token` methods; `randomStringWithAlphabet` |
| `$apis`: `bodyLimit`, `gzip`, `static`, `enrichRecord`, `enrichRecords`, `recordAuthResponse`, `skipSuccessActivityLog` | bodies are limited and JSON answers gzipped already; slonbase serves no `pb_public` directory, so put static files behind a web server or a CDN |
| `$os`: `exec`, `cmd`, `args`, `exit`, `writeFile`, `remove`, `mkdir`, `readDir`, `stat`, ... (only `getenv`, `readFile`, `dirFS` are there) | none: hooks don't run programs or write files |
| `$filepath`: `match`, `rel`, `split`, `splitList`, `walk` | `glob`, `walkDir`, `base`, `dir` |
| `$filesystem`: `fileFromMultipart`, `local`, `s3` | `e.findUploadedFiles`, `fileFromBytes`, `fileFromPath` |
| `DateTime`, `Timezone` | JavaScript's `Date` (a date field takes one) |
| `ValidationError` | `new BadRequestError(message, { field: { code, message } })` |
| `Middleware`, `Cookie`, `FormData`, `Context`, `TimeoutContext`, `Command`, `FieldsList`, `SubscriptionMessage`, the `...Form` types | a plain function for a middleware, an object body for `$http.send`, `collection.fields` |

A value of `e.set` or `$app.store()` is kept as JSON (`e.get` in the handler that set it returns
the object itself), and `$app.store().getOrSet` isn't atomic.

## Migrations

Copy `pb_migrations/*.js` to slonbase's migrations directory: PocketBase's migration files,
automigrate output and snapshots run as they are (see [migrations](migrations.md)). The import
marks PocketBase's applied migrations as applied, so they don't run again.

## Other differences

| | PocketBase | slonbase |
|---|---|---|
| Database | Embedded SQLite | Your PostgreSQL 15+ server (not bundled) |
| Instances | One | Any number on one database, behind any load balancer ([several instances](deployment.md#several-instances)) |
| Your data | SQLite file | PostgreSQL tables you can query, replicate and back up with the usual tools |
| Write durability | `synchronous = NORMAL` | `synchronous_commit = on` by default ([details](deployment.md#postgresql)) |
| Backups | Zip with the SQLite file | Zip in slonbase's own format, plus any PostgreSQL backup tool |
| Settings encryption | `PB_ENCRYPTION` | `SLONBASE_ENCRYPTION_KEY`, in the same format; it also covers the token signing secret ([encrypting the settings](configuration.md#encrypting-the-settings)) |
| Migrations | Go/JS migrations, automigrate | [JS migrations](migrations.md) and automigrate; Go migrations aren't supported |
| Rate limits | Per process, off on new installations | Shared by all the instances on one database (counted in PostgreSQL), on for new installations (an import keeps PocketBase's setting) |
| Dashboard | PocketBase's | slonbase's own, with the same features |

A few answers differ on purpose:

- **Emails are unique without regard to case** in auth collections (`Ann@example.com` and
  `ann@example.com` are the same address); PocketBase compares them as written.
- **Settings have more sections.** `GET /api/settings` also returns `login`, `security`,
  `mailLayout`, `files`, `schedule` and `realtime`, which PocketBase doesn't have.
- **OAuth2 sign-in doesn't use the email from Box, Facebook, Linear, VK or Yandex**, which isn't
  known to be verified, and uses Notion's only when Notion says it is. Accounts already linked
  keep signing in. GitHub's public email is used only when the account's email list shows it
  verified. See [providers](api/auth.md#providers).
- **OAuth2 sign-in verifies a record only when its email is the provider's** (compared without
  regard to case). An unverified record that matches is marked verified and, unless you are
  signed in as that record, its password is replaced with a random one and its sessions end. A
  record with another email isn't marked verified; the [design notes](design.md#phase-3-oauth2-otp-and-mfa)
  say PocketBase does mark it.
- **`=` and `!=` on a multiple field** compare its items (`members = "x"`: every item is `x`;
  `members ?= "x"`: one is), and `members = ""` or `= null` matches an empty list. PocketBase
  compares the field's whole JSON text, so there these match nothing (or everything, for `!=`).
  For the same reason a guest's `rooms = @request.auth.rooms` matches records with no rooms
  here, and none in PocketBase.
- **Expanded back-relations** (`expand=comments_via_post`) are checked against the list rule of
  their collection, where PocketBase uses the view rule. Records a relation field names are checked
  against the view rule on both.
- **A bool field compared with `""`** reads it as false (`active = ""` matches the false
  ones); PocketBase matches none.
- **Comparing `created` with a date.** An `autodate` set on create has no value on a record
  from before the field was added (or imported without one), and such a record isn't before any
  date; in PocketBase `""` is. Fill the values to have them matched.
- **Sorting text** uses the database's collation, while `<` and `>` in filters compare byte by
  byte; PocketBase does both byte by byte. A client that pages by a filter on the last text it
  saw can skip or repeat records: use `cursor`, or create the database with the `C.UTF-8`
  collation.
- **An empty value of the request isn't ordered against a number.** `amount <=
  @request.auth.limit` matches nothing when `limit` is `""`; in PocketBase every number is below
  it, so the same rule there matches every record.
- **A list without items equals nothing in a comparison of two lists.** `members.tags ?=
  @request.auth.teams.tags` doesn't match because a caller's team and a record's member both
  have no tags, nor `projects.id ?= @request.auth.teams.id` because neither has any; PocketBase
  matches both.
- **Lists at the end of two paths** (`members.tags ?= @request.auth.teams.tags`) are compared
  item by item; PocketBase compares each record's whole list.
- **A rule with `:lower` or `:each` on a submitted relation**
  (`@request.body.project.name:lower`) is refused.
- **`json.key = null`** also matches a key that holds `""`.
- **A number field given something that isn't a number** (`"x"`): PocketBase stores 0, slonbase
  refuses it with a validation error on that field.
- **Computed view columns** (`count(*)`, `a + b`, `CASE ...`) get a field of their PostgreSQL
  type (number, text, bool, date) where PocketBase often gives a JSON field. Columns taken
  straight from a collection are copies of its fields in both.

Error messages and validation codes follow PocketBase (e.g. `validation_required`,
`validation_min_text_constraint`), so form errors in your UI keep working.

## Questions

- **Which PocketBase version?** CI tests 0.43. The importer is meant for 0.23 and later data;
  if it can't read the collections of an older `data.db`, it stops with an error that says so.
- **Something differs from PocketBase.** If it isn't on this page, it is a bug in slonbase or
  a gap in these notes: [open an issue](https://github.com/ayeshrodz/slonbase/issues).
- **Which to choose?** See [slonbase and PocketBase](slonbase-and-pocketbase.md).
