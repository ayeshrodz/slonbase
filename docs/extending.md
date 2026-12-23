# Extending slonbase

slonbase is extended with [JavaScript hooks](#javascript-hooks): `*.pb.js` files that need no
build step. To embed slonbase in your own program with native hooks and routes, see the
[Rust library](rust.md).

## JavaScript hooks

Put `*.pb.js` files in the hooks directory: `slonbase_hooks` by default, `/data/hooks` in Docker,
or `/var/lib/slonbase/hooks` for the packages. slonbase loads them on start and restarts when
they change. Changed files are loaded on the side first: if they wouldn't start (a syntax error,
an invalid cron expression, a route that clashes), the error is logged, the hooks loaded before
keep running, and the files are watched further. Only what runs while loading is checked: a broken
module that a handler `require()`s fails that handler. At a start, such a file is an error that stops
the server (or leaves a [project](projects.md) answering 503). The JavaScript API is compatible with PocketBase's, so hooks written for PocketBase
mostly work as they are (see [what's different](migrating-from-pocketbase.md#javascript-hooks)). The engine
is [QuickJS](https://bellard.org/quickjs/) (ES2023); there's no Node.js API or npm.

```js
// slonbase_hooks/main.pb.js
onRecordCreateRequest((e) => {
  e.record.set("status", "draft");
  e.next(); // validates and saves the record
}, "posts");

onRecordAfterCreateSuccess((e) => {
  console.log("new post", e.record.id);
  e.next();
}, "posts");

routerAdd("GET", "/api/hello/{name}", (e) => {
  const posts = $app.findRecordsByFilter("posts", "status = {:s}", "-created", 10, 0, { s: "draft" });
  return e.json(200, { hello: e.request.pathValue("name"), drafts: posts.length });
}, $apis.requireAuth());

cronAdd("cleanup", "0 3 * * *", () => {
  $app.db().newQuery("DELETE FROM posts WHERE status = {:s}").bind({ s: "spam" }).execute();
});
```

### What's available

**Hooks:**

| Hook | When it runs |
|---|---|
| `onRecord{Create,Update,Delete,View}Request`, `onRecordsListRequest` | Around record API requests. `e.record` is the record as it would be written (on create with the fields' defaults), casts and modifiers applied (files of a multipart upload aren't in it yet), and `e.realIP()` the caller's address. A handler can change `e.record`, throw, or answer itself instead of calling `e.next()`. Without `e.next()` and without an answer nothing is written and no records are sent: the response is an empty 200 (204 for a delete). |
| `onRecord{Create,Update,Delete}` | Model hooks: every write (API, batches, `$app.save`, the Rust record service), inside its transaction, before the record is written. A handler that doesn't call `e.next()` cancels the write, which fails. |
| `onRecordValidate` | Every create and update, after the built-in validation passed. Changes made to `e.record` here aren't stored |
| `onRecord{Create,Update,Delete}Execute` | The write itself, after validation, inside its transaction: `e.next()` writes the record, and code after it sees it as written. Field changes before `e.next()` are written (checked like the request's; files and passwords can't change here). Throwing, before or after `e.next()`, rolls the write back; a handler that doesn't call `e.next()` cancels it, and the write fails. Cascaded deletes run them too. |
| `onRecordAfter{Create,Update,Delete}Success` | After the change is committed, in the background |
| `onRecordAfter{Create,Update,Delete}Error` | After a write failed, in the background: `e.record` (what a create would have written, or the stored record with an update's data), `e.error` (an `ApiError`). Validation and hook errors count, and so do writes a failed transaction undid (the other requests of a failed batch). Requests the rules refuse don't. |
| `onCollection{Create,Update,Delete}`, `onCollectionAfter{Create,Update,Delete}Success` | Changes through the collections API, imports included |
| `onCollectionValidate`, `onCollection{Create,Update,Delete}Execute`, `onCollectionAfter{Create,Update,Delete}Error` | Collection changes through the API (an import runs `onCollectionValidate` for each collection it creates or updates, and, when it fails, the error hooks, but not the execute hooks; see below): after validation, around the schema change (`e.next()` applies it), and after a failure (`e.error`). Changes to `e.collection` in these are ignored; make them in `onCollectionCreate`. A collection hook can save, delete or import other collections (`$app.save(collection)`): that change runs inside the one that ran the hook. The outer change then checks the collections again, and fails rather than save over a collection the hook changed under it. In an import, the validate hook sees each definition as submitted, merged over the stored collection and after its `onCollectionCreate`/`onCollectionUpdate`, before the import validates it (a view's fields aren't inferred yet, and new fields have no ids), and a failed import runs the error hooks with the import's error, for the collections it got to: those whose definitions were read before the failure, or all it was to create, update or delete when it fails after its hooks ran. Restoring a backup from a collection hook is refused. Collection changes a hook makes are not written to [automigrate](migrations.md#automigrate) files. |
| `onModel{Create,Update,Delete,Validate}`, `onModel{Create,Update,Delete}Execute`, `onModelAfter{Create,Update,Delete}{Success,Error}` | The record and collection hooks above for any model: `e.model` is the record or the collection. Tags are collection names, and `"_collections"` for collections; untagged handlers see both. They run inside the record or collection hooks' `e.next()`, as in PocketBase. |
| `onRecordAuthRequest` | Every sign-in, token refresh and impersonation, before the MFA check. A handler can change `e.record` (in the response only), `e.token` and `e.meta` (`e.authMethod` says how the record signed in), or throw. |
| `onRecordAuthWithPasswordRequest`, `onRecordAuthWithOAuth2Request`, `onRecordAuthWithOTPRequest`, `onRecordAuthRefreshRequest` | Around each sign-in. `e.record` is null when no record matched the identity, and a handler can set it, to find records its own way. Password: `e.identity`, `e.identityField`, `e.password`; OAuth2: `e.providerName`, `e.oauth2User`, `e.createData`, `e.isNewRecord`; OTP: `e.otp`. |
| `onRecordRequestOTPRequest`, `onRecordRequest{Verification,PasswordReset,EmailChange}Request`, `onRecordConfirm{Verification,PasswordReset,EmailChange}Request` | Around the email flows. `e.password` is the one-time password about to be sent, `e.newEmail` the new address. A handler that doesn't call `e.next()` skips the action (and the email). |
| `onRecordEnrich` | Every record sent to a client: in responses, batches, auth responses, expanded relations and realtime messages. `e.record.set()` adds keys, `hide()` and `unhide()` change which fields are sent (superusers always get every field). `hide()` and `unhide()` work in record request, view, list and auth hooks too; what an enrich handler hides or shows comes after them. A realtime event whose record a handler refuses, or fails on, isn't sent to that subscriber. |
| `onMailerSend`, `onMailerRecord{Verification,PasswordReset,EmailChange,OTP,AuthAlert}Send` | Before an email is sent |
| `onRealtimeConnectRequest` | A realtime connection being opened: `e.client` (`id()`, `subscriptions()`, `get("auth")`), `e.idleTimeout`, `e.maxTimeout` (nanoseconds, like Go's durations; 0, the default, means none). Throw to refuse it. Unlike PocketBase, `e.next()` returns once the connection is open, not when it closes. |
| `onRealtimeSubscribeRequest` | A client setting its subscriptions: change `e.subscriptions` (topic strings) or throw |
| `onRealtimeMessageSend` | Every message to a realtime client, `PB_CONNECT` included: `e.message.name`, `e.message.data` (JSON text; `toString()` works as in PocketBase). Skip it by not calling `e.next()`; throwing closes the connection. |
| `onFileDownloadRequest` | A file download (can be limited to collections): `e.record`, `e.fileField`, `e.servedPath` (a storage key), `e.servedName`, `e.thumbError`. Change what's served, throw, or answer yourself. |
| `onFileTokenRequest` | A protected-file token request (can be limited to the caller's collection): `e.record` (the caller), `e.token` |
| `onSettingsListRequest`, `onSettingsUpdateRequest` | The settings API: `e.settings` (secrets masked); `e.oldSettings` and `e.newSettings` (what's saved, validated like the request) |
| `onSettingsReload` | After the settings changed (here, on another instance, after a restore), once for each change on each instance, and once at startup, in the background: `e.settings` |
| `onBackupCreate`, `onBackupRestore` | Every backup (the API, automatic backups, `$app.createBackup`) and restore: `e.name` can be changed; `e.exclude` is accepted but ignored (backups always hold the database and the files). Throw to cancel. |
| `onCollectionsListRequest` | The collections list (superusers): `e.collections` (`Collection` objects, the same array as `e.result.items`), `e.result` (the page) |
| `onCollectionViewRequest`, `onCollectionDeleteRequest` | One collection: `e.collection` |
| `onCollectionCreateRequest`, `onCollectionUpdateRequest` | `e.collection`, what's saved (change it, or throw); after `e.next()`, as saved |
| `onCollectionsImportRequest` | `e.collectionsData` (the imported definitions), `e.deleteMissing` |
| `onBatchRequest` | A batch: `e.batch` (the requests, each with `method`, `url`, `headers`, `body`). Change them, throw, or answer yourself; each request still runs its own record hooks. |
| `onBootstrapClear` | When the server stops, with `onTerminate` |
| `onTerminate` | When the server stops, after it stopped taking requests: `e.isRestart` (a restart after the hook files changed). Handlers get at most 5 seconds. |
| `onBootstrap`, `onServe` | Once the app is ready, after the pending [migrations](migrations.md) and before it answers requests (`onServe` is the same hook) |
| `routerAdd(method, path, handler, ...middlewares)` | A custom route. Middlewares: `$apis.requireAuth(...collections)`, `requireSuperuserAuth()`, `requireSuperuserOrOwnerAuth(param)`, `requireGuestOnly()`. A route added twice, or one that clashes with another (`/a/{id}` and `/a/{name}`) or with a built-in one, is an error that stops the files from loading. |
| `routerUse(handler)` | Middleware around every request; `e.next()` continues, and throws when the rest of the request fails with an error (catch it, or put what has to run either way in `try`/`finally`) |
| `cronAdd(id, expression, fn)`, `cronRemove(id)` | Scheduled jobs, read on the clocks of the `schedule.timezone` setting (UTC by default; Settings → Backups → Time zone). With both the day of the month and the day of the week set, a day has to match both, as in PocketBase. They run on one instance per minute and show in the dashboard. A job doesn't run twice at once, and jobs of the code take all of an instance's background workers but one. A run that waited more than 10 minutes for a worker, or whose job was still running, is not made: the history shows it as skipped, with the reason. A run is waited for up to an hour: one that takes longer is recorded as failed. For a plain chore, such as deleting old records or calling a URL, you can make an [automation](automations.md) instead, with no hook file; `cronAdd` is for anything that needs code. |

As in PocketBase, `e.record` has its id in the create model hooks and `isNew()` is true until the
record is created. In every hook of a write, `e.record.original()` is the record as stored before
it (empty for a new one), also after `e.next()` and in after-success and after-error hooks.
`e.next()` runs the rest of the chain once: a second call returns the first result and logs a
warning. When a record create, update or delete request hook throws after `e.next()`, the write is
committed already: the error is logged and the request answered as written, but with only the
record's `id`, `collectionId` and `collectionName`, as the handler may not have got to what it
hides or changes. (In a batch it isn't committed yet, and the batch fails. Model hooks roll the
write back, and view, list and sign-in hooks refuse.)

Record and file hooks take collection names (or ids) after the handler to limit them to
those collections.

**Globals:**

- `$app`: `findRecordById`, `findRecordsByIds`, `findRecordsByFilter`, `findFirstRecordByFilter`,
  `findFirstRecordByData`, `findAuthRecordByEmail`, `countRecords`, `findCollectionByNameOrId`,
  `findAllCollections`, `save` and `delete` (of records, collections and, for `save`, the
  settings), `importCollections`, `db()` and `recordQuery(collection)` (see [SQL](#sql)),
  `settings()`, `newMailClient().send(...)` (see [mail](#mail-from-hooks)), `createBackup(name)` and `restoreBackup(name)` (an optional context argument first is
  accepted and ignored), `logger()` (the console) and `isBootstrapped()`.
- `Collection`, `Field` (and `TextField`, `NumberField`, ...), `unmarshal`: collection
  definitions, as in [migrations](migrations.md#whats-available).
- `Record`: `new Record(collection)`, `get`/`set`/`getString`/`getInt`/`getBool`/...,
  `email()`, `setPassword`, `validatePassword`, `hide`/`unhide`, and tokens:
  `newAuthToken`, `newStaticAuthToken(duration)` (in nanoseconds, as a Go duration: 0 uses the
  collection's), `newVerificationToken`, `newPasswordResetToken`, `newEmailChangeToken(newEmail)`, `newFileToken`. As in
  PocketBase, `set()` takes modifiers: `tags+` / `+tags` / `tags-` on select, relation and file
  fields, `views+` / `views-` on numbers, `code:autogenerate` on text fields; `set("expand", ...)`
  and `get("expand")` are the expand, and other keys are kept as given. A hook's record holds
  every value (`get` reads hidden fields and private addresses too), but its JSON form
  (`e.json(200, record)`, `publicExport()`, `JSON.stringify(record)`) leaves out, as PocketBase
  does, the `hidden` fields and the email of an auth record whose `emailVisibility` is off, for
  superusers and the record's owner too: `record.unhide("field")` and
  `record.ignoreEmailVisibility(true)` put them back.
- `$mails`: `sendRecordVerification($app, record)`, `sendRecordPasswordReset`,
  `sendRecordChangeEmail(app, record, newEmail)`, `sendRecordOTP(app, record, otpId, password)`,
  `sendRecordAuthAlert(app, record, info)`: the emails the auth endpoints send, with the
  collection's templates.
- `$dbx`: query expressions (see [SQL](#sql)).
- `$template`: Go templates, rendered to HTML (see [below](#templates)).
- `$filesystem`: `fileFromBytes`, `fileFromPath`, `fileFromURL` (`http(s)` only); in routes,
  `e.findUploadedFiles(key)` returns a multipart request's files. Files are limited to 32 MiB.
  With `hooks.files_dir` set, `fileFromPath` reads only inside it (or the hooks directory);
  without it any path can be read, as in PocketBase.
- `$http.send({url, method, headers, body, timeout})`: the timeout is in seconds (120 by
  default, and at most 300).
- `$security`: `randomString`, `randomStringWithAlphabet`, `randomStringByRegex`,
  `pseudorandomString`, `sha256`, `sha512`, `md5`, `hs256` and `equal`.
- `$os.readFile(path)`, `$os.dirFS(path)`, `e.fileFS(fs, name)` and `$filepath`
  (`join`, `clean`, `base`, `dir`, `ext`, `toSlash`, `fromSlash`, `isAbs`, `walkDir`, `glob`):
  read-only access to files, **only inside the directory set with `hooks.files_dir`** (off
  unless it is set; relative paths are read from it, and a path that leads out of it, by `..` or
  a link, is refused). It is what server-rendered page frameworks such as PocketPages need.
  `e.fileFS` sends a file with its type from the extension; a name never leaves the directory
  of the `dirFS`.
- `$os.getenv`, `console.log/info/warn/error`, and `require()` for modules in the hooks
  directory.
- `toString`, `toBytes(value, maxBytes)` and `readerToString` (text is UTF-8; readers are
  strings or bytes here), and `nullString()`, `nullInt()`, ... for nullable `DynamicModel`
  columns.
- Errors: `BadRequestError`, `NotFoundError`, `ForbiddenError`, `UnauthorizedError` and
  `ApiError(status, message, data)` become API errors with that status. Other errors answer 400
  and are logged.

### Request values and the store

`e.set(key, value)` and `e.get(key)` keep a value for the rest of a request, from a `routerUse`
middleware to the route and the record hooks, and `$app.store()` (`get`, `set`, `has`, `remove`,
`removeAll`, `getAll`, `length`, `getOrSet`) for as long as the hooks are loaded. Both keep JSON
values. Each request of a batch starts from what `routerUse` handlers set, and doesn't see what the
others set. `e.bindBody(target)` reads the body into an object; a `DynamicModel` takes its declared
fields.

### Mail from hooks

A mail sent with `$app.newMailClient().send(...)` or changed in `onMailerSend` has recipients, a
subject and a body. `cc`, `bcc`, `headers`, attachments and a `from` other than the sender of the
settings can't be sent and are an error, and so is a second recipient added in `onMailerSend`.
Mail is sent as HTML: a `text` on its own keeps its lines, a `text` beside `html` is an error.
The send of `newMailClient` sends one mail to each recipient.

### SQL

`$app.db()` is a query builder, and `$dbx` its expressions (the same API as PocketBase's dbx).
They write PostgreSQL. Unqualified names are collections (tables in the `slonbase` schema), then tables in
`public`.

```js
const rows = arrayOf(new DynamicModel({ title: "", total: 0 }));
$app.db()
  .select("title", "count(*) as total")
  .from("posts")
  .where($dbx.and($dbx.hashExp({ status: "published" }), $dbx.like("title", "news")))
  .groupBy("title")
  .orderBy("total DESC")
  .limit(10)
  .all(rows);

// records, with their field types
const records = $app.recordQuery("posts").where($dbx.in("status", "draft", "review")).all();

$app.db().newQuery("DELETE FROM {{posts}} WHERE [[status]] = {:s}").bind({ s: "spam" }).execute();
```

- Queries: `select(...cols)` with `andSelect`, `distinct`, `from`, `where`/`andWhere`/`orWhere`,
  `innerJoin`/`leftJoin`/`rightJoin`, `groupBy`, `having`, `orderBy`, `limit`, `offset`,
  `union`, `bind`, then `build()`, `all(result)`, `one(result)` (throws when there's no row) or
  `column()`. `newQuery(sql)` takes SQL with `{:name}` parameters, `{{table}}` and `[[column]]`.
- Writes: `insert(table, cols)`, `upsert(table, cols, ...conflictColumns)`,
  `update(table, cols, where)`, `delete(table, where)`, then `execute()`. These skip record
  hooks and validation; use `$app.save()` for records.
- Schema: `createTable`, `dropTable`, `renameTable`, `truncateTable`, `addColumn`,
  `dropColumn`, `renameColumn`, `alterColumn`, `createIndex`, `createUniqueIndex`,
  `dropIndex`, `addPrimaryKey`, `addForeignKey` and their drops. New tables go to the
  `slonbase` schema unless you name another (`public.my_table`).
- `$dbx`: `exp(sql, params)`, `hashExp({col: value})` (`null` is `IS NULL`, a list is `IN`),
  `not`, `and`, `or`, `in`, `notIn`, `like`, `orLike`, `notLike`, `orNotLike` (with
  `.match(left, right)` and `.escape(...)`), `exists`, `notExists`, `between`, `notBetween`.

### Transactions

Model hooks (`onRecordCreate`, `onRecordValidate`, `onRecordCreateExecute` and the like) belong
to the write that runs them: what they do through `$app` happens in the write's transaction. They
see its uncommitted rows, and what they write is committed with it, or undone when the write (or
the batch it is part of) fails. That is the database: a backup such a hook makes, like an email
or an HTTP call, is not taken back (see below). Elsewhere, every `$app.save()` and `$app.delete()` in a handler
commits on its own. To make several writes apply together, run them in `$app.runInTransaction`:

```js
$app.runInTransaction((txApp) => {
  txApp.save(order);
  txApp.save(invoice);
  if (!stockIsEnough) throw new Error("not enough stock"); // neither record is kept
});
```

Everything `fn` does through `$app` or `txApp` (saves, deletes, finds, `$app.db()` queries) runs
in one transaction. It commits when `fn` returns and rolls back, with the error thrown again, when
`fn` throws; files written meanwhile are removed on a rollback. `fn` must be synchronous: an `async`
function is refused with a `TypeError` before it runs, and a plain function that returns a
promise is refused after it ran, and, in the call that owns the transaction, rolled back (what the
promise does later runs outside the transaction; in a nested call it only throws). A
transaction is rolled back if a handler ends (or is stopped) without finishing it. A call inside
another `runInTransaction` joins it (a throw of the inner call that the outer function catches
keeps what the inner call wrote), and migrations always run in one transaction already. Saving, importing or deleting a
collection inside it (`$app.save(collection)`, `$app.importCollections(...)`, `$app.delete(collection)`) is done as
a migration does it: the collection hooks (`onCollection*`) and the SQL console's policy checks
don't run, and the change is published when the transaction commits. If the collections were
changed elsewhere after the transaction started, that call fails (and the transaction rolls
back unless the function catches it) rather than write over the change; what the transaction
already staged is kept. A
transaction holds a database connection until `fn` returns, so keep `fn` short: no `sleep`, no
HTTP calls. At most half of the API's connections to the database (`database.max_connections`
less the few kept for background jobs, or `projects.max_connections` in a project, 4 by default:
3 for the API, so one transaction) run transactions of hooks at once, so they can't take the whole
pool; other requests and the job connections share the rest, and when they are busy a request can
still wait for a connection. With a single API connection there is no room for one, and the call
throws. A call that finds no place free waits for one for as long as the hook's time limit
(`hooks.timeout_seconds`, 30 seconds without one) and then throws "Too many
`$app.runInTransaction` calls are running".

A save in the transaction runs the database calls of its model hooks (`onRecordCreate`,
`onRecordUpdate`, `onRecordValidate` and the like) in the same transaction,
so they see its uncommitted rows and don't wait for the locks it holds; the handlers that run
after a save succeeded (`onRecordAfterCreateSuccess`, ...) run once the transaction commits. A
call that waits for a lock another request holds keeps its connection while it waits: set
`database.statement_timeout` (30 seconds by default) so that it fails at some point, and
`hooks.db_wait_seconds` to bound every database call of a transaction, the handlers it runs
included. Past it the call throws, the transaction is rolled back, and the calls after it throw
too. A call that fails and is caught leaves nothing behind: its writes are undone, and so are the
files it stored.

Only what goes through the transaction's connection is undone on a rollback: records, collections,
settings and `$app.db()` queries, and the files that saves stored. `$app.createBackup()` and the
like use connections of their own, so a backup made in `fn` stays when `fn` throws and doesn't
hold the writes `fn` hasn't committed (after `fn` changed a collection, making or restoring a backup
is an error); emails, HTTP calls and anything else outside the database
aren't taken back either.

#### What `runInTransaction` guarantees

- **Writes are all or nothing.** What `fn` writes through `$app` or `txApp` (records, collections,
  settings, `$app.db()` queries) is kept together when `fn` returns and the commit is confirmed,
  and undone together when `fn` throws or the transaction ends early.
- **A file this call stored is never deleted when a committed row may refer to it.** The files a
  call stored are removed when it is rolled back, also when the rollback of a transaction that
  timed out is not confirmed yet and COMMIT was never sent. They are kept when COMMIT may have
  taken effect (it was sent and no answer came, or the transaction was ended while it waited):
  a file may be left without a row, never a row without its file. This is about the writes of
  the call itself: a
  different request that makes a record with the same id again while the call removes the
  files of the one it deleted can lose its files, as it can after a plain delete (which commits
  and then removes the record's files).
- **Time is bound where you bound it.** With `hooks.db_wait_seconds` set, no database call of the
  transaction waits longer than that, its COMMIT included (a deferred trigger that waits for a
  lock, say): past it the call starts ending the transaction, and throws. Before COMMIT was sent
  the server is told to end the session; once it was, the connection is only dropped (a session
  that may have finished the commit, and may have been handed to someone else by a pooler, is
  not ended), and the outcome is "not known"; the error says whether the transaction was rolled back, is not
  confirmed yet, or may have been committed ("not known"). The setting is where ending starts,
  not the longest the call can take: it can wait up to 5 seconds more for the session to end,
  and the transaction's task up to 10. Without it, and without `database.statement_timeout`, a
  call waits for as long as the lock it waits for is held.
- **What the transaction changed in memory is published after the commit, and not before.**
  Collections and settings are installed (and the cached list totals dropped after a
  `TRUNCATE`) once the commit is confirmed. When it is not known whether it took effect, they are read from the database
  again. A collection written in `fn` is refused when the stored collections differ from the
  ones the transaction started with (another request or instance changed them): it is checked
  under the lock that serializes collection changes.
- **What is outside it.** Collection saves, imports and deletes in `fn` don't run the
  collection hooks (`onCollection*`) or the SQL console's policy checks, as in a migration.
  SQL that begins, ends or splits the transaction (`BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`,
  `RELEASE`, `PREPARE TRANSACTION`) is refused in `$app.db()`: the transaction is the call's own.
  `fn` can't be `async`; a plain function that returns a promise is rolled back only in the
  call that owns the transaction. In a call nested in another, that throws the `TypeError`
  and, if the outer function catches it, what the inner call wrote is committed with the rest
  (as for any error the outer function catches). Backups, emails, HTTP calls and anything else
  outside the database are not taken back.

### Templates

`$template` renders Go's `html/template` language:

```js
routerAdd("GET", "/hello/{name}", (e) => {
  const html = $template
    .loadFiles(`${__hooks}/views/layout.html`, `${__hooks}/views/hello.html`)
    .render({ name: e.request.pathValue("name") });
  return e.html(200, html);
});
```

The first file is rendered, and it usually uses blocks the others `define`
(`{{template "content" .}}`). `loadString(text)` works the same for a single template, and
`$template.addFuncs({ upper: (s) => s.toUpperCase() })` adds functions templates can call.
Everything printed is HTML-escaped, except what `raw` returns. Unlike Go, the escaping doesn't
depend on where the value is: inside `<script>` or a URL, use the `js` and `urlquery`
functions.

### How it runs

- **Runtimes:** each of the `--hooks-pool` runtimes (10 by default) loads every file, so
  top-level code runs once per runtime. Keep state in the database rather than in variables.
  When all of them are busy, extra runtimes start, and they stop again when idle. Handlers can
  nest: a `routerUse` handler waits while the route runs, and the route may run a model hook.
- **Model hooks** run before the record is written, inside its transaction. Changes to
  `e.record` are written; throwing, or not calling `e.next()`, cancels the write. Their `$app`
  calls (finds, saves, deletes, `$app.db()`) run in the same transaction and use no other
  database connection; a statement of theirs is bounded by `database.statement_timeout`, not by
  `hooks.db_wait_seconds`. Two exceptions: the hooks of a cascade that a collection truncate
  runs are in its transaction, which has no statement timeout; and a write saved inside
  `$app.runInTransaction` is part of that call's transaction, so `hooks.db_wait_seconds` bounds
  its hooks' calls too (a `runInTransaction` called by a model hook joins the write's
  transaction instead, and adds no bound). Saving, deleting or importing collections from a hook
  waits for the schema lock and changes the schema without the statement timeout, so in a record
  write neither setting ends that wait. This holds for JavaScript hooks: the record service calls a Rust
  model hook makes (`core.save_record` and the others) still run on connections of their own,
  outside the write. A field the handlers don't change is written as it was sent, so `views+`
  still counts from the stored value: check a final number in `onRecordUpdateExecute`. The
  record is written once the
  handlers return, so code after `e.next()` still sees it unsaved; use
  `onRecordAfter*Success` for work after the write. Don't write the same record through `$app`
  from its own model hook; change `e.record` instead. Records deleted by a cascade run
  `onRecordDelete` too, and a handler's error cancels the whole delete.
- **Validation hooks** run after the built-in validation passed. Throw (e.g. a
  `BadRequestError` with field data) to reject the record.
- **Collection hooks** see `e.collection`, a `Collection` with the collection's JSON. Create and update handlers
  may change it before it's validated and applied. Except in `onCollectionValidate`, a handler that
  doesn't call `e.next()` cancels the change.
- **Errors:** a handler refuses by throwing or by returning an error (`return e.forbiddenError()`).
  An `async` handler is waited for: its rejection refuses too, and one whose promise never settles
  fails.
- **Mail hooks** see `e.message` (`to`, `subject`, `html`) and, for auth emails, `e.record` and
  `e.kind`. A handler that doesn't call `e.next()` skips the email.
- **Files:** uploaded and `$filesystem` files can be set on a file field before
  `$app.save(record)`. When they're mixed with stored file names, the names are kept and the
  files are appended.
- **Limits:** a handler's own code may run for `hooks.timeout_seconds` (no limit by default;
  60 is a sensible value). What
  it waits for is not counted: `e.next()`, a query, an HTTP request and `sleep` have limits of
  their own (`database.statement_timeout`, 30 seconds by default, ends a query that waits for a
  lock, so it can't hold a runtime indefinitely). One that runs longer is stopped and its request
  fails.
  A cron job has an hour, a function run as an automation's step five minutes. Each runtime may
  use `hooks.memory_limit_mb` of memory (no limit by default; 128 is a sensible value). A
  runtime whose handler was stopped,
  or that ran out of memory, is replaced by a fresh one. Set either to `0` for no limit. A new
  installation starts with 60 seconds and 128 MB; a configuration that exists is never changed,
  and slonbase logs a warning at start when hooks run with neither limit. A database call
  from a hook that waits for a lock holds its runtime until the lock is released; set
  `database.statement_timeout`, which the database enforces for every statement, writes
  included. `hooks.db_wait_seconds` also makes a **read** from a hook (find, count, auth tokens)
  fail in the hook after that many seconds (no limit by default); writes and raw SQL are not
  bounded by it, since a write that is dropped may still commit. A statement that
  `database.statement_timeout` cancels is rolled back by PostgreSQL and reaches the hook as an error (a raw query's carries the database's message, "canceling statement due to statement timeout"), so a committed write
  is never reported as a timeout. The statements that PostgreSQL cannot run in a transaction
  (`CREATE INDEX CONCURRENTLY`, `DROP INDEX CONCURRENTLY`, `REINDEX ... CONCURRENTLY`) are the
  exception: one that times out can leave an invalid index behind, which has to be dropped or
  rebuilt before the statement is tried again. Only a lost connection leaves the outcome unknown: the commit
  may have happened before or after it dropped.
- **Network calls:** `$http.send` and `$filesystem.fileFromURL` reach what the server can reach,
  as in PocketBase, and hook files are the operator's. When a hook builds an address from data
  (a user's URL), set `hooks.guard_http = true`: calls to this server or to private networks
  (loopback, private, link-local and metadata addresses, also through redirects and DNS) are
  then refused, except to the hosts in `hooks.allow_hosts` (an internal service, by name or
  address). A guarded call is not sent through an outbound proxy from the environment (the
  proxy would resolve the name itself). Migration files are not guarded. It is off by default, so hooks that call internal
  services keep working.
- **Reloading:** when the hook files change, slonbase restarts itself. It's the same process,
  re-executed with the same arguments, after up to 5 seconds for open requests. Turn this off
  with `hooks.watch = false`.

### Limits and what a hook can read

Hook files run with the server's privileges and are written by the people who deploy the
instance. They are as trusted as the slonbase process itself.

- **No limit by default.** With `hooks.timeout_seconds` and `hooks.memory_limit_mb` at `0`, a
  handler that loops or allocates without end is not stopped. A new installation's configuration
  file sets 60 seconds and 128 MB; an installation configured only by flags or environment
  variables keeps `0` until you set them. slonbase never changes them, and lists the missing
  limits as a warning on the Health page and in the log at start.

  ```toml
  [hooks]
  timeout_seconds = 60
  memory_limit_mb = 128
  ```

  The same settings are `--hooks-timeout` / `SLONBASE_HOOKS_TIMEOUT` and `--hooks-memory` /
  `SLONBASE_HOOKS_MEMORY`. Raise them if a handler legitimately needs more.
- **`$os.getenv(name)` reads any environment variable of the process**, including the database
  URL (`SLONBASE_DATABASE_URL`, with its password) and any other secret the process was started
  with. It is not limited to variables you set for hooks. Don't run hook files you haven't read,
  and don't log what `$os.getenv` returns. To keep a secret out of reach, don't put it in the
  environment of the slonbase process.

See [security](security.md) for what slonbase trusts.

### Beyond handlers

A hook file can also give the dashboard things to use:

```js
// a function automations run as a step (Automations, "Run a hook function")
automationStep("score", (input, context) => ({ score: input.total > 1000 ? "high" : "normal" }));

// a settings page under Settings, Extensions
settingsAdd("billing", {
  title: "Billing",
  fields: [
    { name: "currency", label: "Currency", type: "select", options: ["EUR", "USD"], default: "EUR" },
    { name: "limit", label: "Limit", type: "number", default: 10 },
    { name: "apiKey", label: "API key", type: "secret", required: true },
  ],
});
routerAdd("GET", "/api/billing/currency", (e) => e.json(200, { currency: $app.settings().ext("billing").currency }));

// an email template of the dashboard, sent from code
onRecordAfterCreateSuccess((e) => {
  $templates.send("welcome_template_id", e.record.email(), { name: e.record.get("name") });
  e.next();
}, "users");
```

- **Step functions** are described in [automations](automations.md#functions-of-hook-files).
- **Settings pages:** field types are `text`, `textarea`, `number`, `bool`, `select` and
  `secret`. The values are stored with the settings (encrypted with them, in backups, the same
  on every instance). Developers see the pages, admins and owners change them
  (`GET /api/extensions/settings`, `PATCH /api/extensions/settings/{name}`); a `secret` is never
  sent back. `$app.settings().ext(name)` gives the values, with each field's `default` while
  nothing is saved.

### What an instance has loaded

**Settings → Extensions** in the dashboard shows what the instance that answered has loaded
(`GET /api/extensions`, developers and up): the hook files, each handler with its event and
collections, the routes with their method and path, the cron jobs registered by code, the step
functions, the kinds of background jobs its workers run and the settings pages. Open one of those pages there to fill in its values. With
several instances, each shows its own; they load the same files when they share a hooks
directory.

### Types for your editor

`slonbase types` writes `types.d.ts` (next to the storage directory: `slonbase_data/types.d.ts`
by default; `--out` to choose) with the hook API and a type for the records of each collection.
Put this at the top of a hook file:

```js
/// <reference path="../slonbase_data/types.d.ts" />
```

and an editor completes `$app.findRecordById("orders", id).get("total")` and marks a field name
that doesn't exist. Run it again after changing collections, or let development mode do it. To
write the types of a project's collections, add `--project <name>`.

### Development mode

`slonbase --dev` (or `SLONBASE_DEV=true`, or `dev = true` under `[server]`) is for working on hook files and collections on your
own machine:

- `types.d.ts` is rewritten whenever the collections change.
- The SQL that runs is logged, with its values (to the server's output; `RUST_LOG`, when set,
  decides what is logged instead).
- An error's answer tells a **superuser** its details (`details`: the JavaScript error and its
  stack, a database error), which are otherwise only in the logs. Nobody else sees them.
- The dashboard shows a banner on every page.

It is not for production: the logs then hold the values of every statement. Started with an
address other than this machine's, the server says so loudly in its log.

Build with `--no-default-features` to leave the JavaScript engine out.
