# Changelog

All notable changes to slonbase are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/): since 1.0, breaking changes wait for a major version
(see [stability](docs/stability.md)). Before 1.0, a minor version (0.x) could contain breaking
changes, listed in its **Upgrading** section.

## [Unreleased]

### Added

- **Configuration commands.** `slonbase config show`, `get`, `set`, `unset` and `validate` read
  and change the server's configuration without editing the file by hand. Secrets are masked,
  comments stay, and a value the server would refuse isn't written (#659).
- **One-command install on macOS.** `curl -fsSL https://slonbase.com/install.sh | sudo sh` now
  works on a Mac with Apple silicon and Homebrew: it sets up PostgreSQL, installs slonbase and
  starts it with a launchd agent. Run it again to upgrade. It is experimental and for development:
  run production servers on Linux, as the docs now say for macOS and Windows.
- **The installer asks step by step.** On a new install with a terminal, `install.sh` asks where
  the database goes, which PostgreSQL to install (the system's, or 18), and for the first
  superuser's email and password, then shows a summary and installs nothing until you confirm.
  Without a terminal, with `SLONBASE_EMAIL` set (as scripts do) or with `SLONBASE_YES=1`, it asks
  nothing and takes the defaults. `SLONBASE_PG_VERSION` chooses the version.

### Changed

- `setup` keeps the comments and layout of a config file that exists, changing only what it has
  to, and keeps its owner and permissions where it can.
- A config file that doesn't parse is reported with the line number, without quoting the line,
  which may hold a password.
- A `database.statement_timeout` over 2147483 seconds, which PostgreSQL refuses on every
  connection, is refused at start.
- A new installation gets the hook limits also when its config file exists already, names no
  database and sets neither limit.

### Fixed

- The installer no longer pulls in the distribution's PostgreSQL server on a Red Hat family machine
  that already has one, and then starts it instead.
- The installer's `psql` can't prompt for a password, or read it from the piped script.

## [2.8.7] - 2026-12-29

**Fixes for a `strftime()` regression from 2.8.6, for failing project migrations, and for
restarting and deleting projects.** Before you upgrade, check rules that use `jsonPath()` with a
variable such as `$min`: that comparison now lets nothing through (in an `mfa.rule` it holds), and
the collection can't be changed or imported until the rule is rewritten.

<!-- site-highlights
Filters and rules: strftime() compared with numbers no longer answers 500 on views.
Projects: A failing migration no longer hangs creating or deleting a project.
Several instances: Restarting a project restarts it on every instance.
-->

### Changed

- The docs say what a backup leaves out, and how to rebuild a server with projects from its
  backups (#634).
- The SDK guides describe the JavaScript SDK 0.4.1 and the Python SDK 0.3.2, which fix security
  problems: upgrade your apps, and the version in the address if you load the SDK from a CDN.

### Fixed

- **Numbers compared with `strftime()`**: since 2.8.6, a filter or rule such as
  `year >= strftime('%Y', 'now')` answered 500 on a view collection, and where it also read a
  case-insensitive field (#642). On such a field, `code = strftime(...)` also ignores case again,
  whichever side the function is on.
- **`jsonPath()` with a variable (#641)**, such as `$min`, was accepted while there were no records
  and failed once there were. It is now refused in filters and in rules being saved. In a rule
  saved by an earlier release, the comparison with such a path now lets nothing through (in an
  `mfa.rule` it holds), the rest of the rule reads as before, and the collection can't be changed
  or imported until the rule is rewritten.
- **A project whose migration fails (#646):** creating or connecting it now answers with the error,
  and deleting it with a backup now works. Both never answered, and no other project could be
  created or deleted meanwhile.
- **List cursors (#651):** the next page's query takes only a type name from each value of a
  cursor, and refuses any other cursor. Making one at all needs the installation's auth secret.
- **First superuser from the command line (#607):** a server that waits to be set up now starts
  within a few seconds of `slonbase superuser upsert`, or of a setup made on another instance.
- **Restarting a project (#628)** restarts it on every instance, not only the one that answered.
- **Deleting a project (#637)** waits a moment for a connection PostgreSQL won't let slonbase end,
  and names who is connected if it stays.
- **Dashboard (#629):** App users counts a collection again when the page learns of its new name.
- **Realtime right after a start (#625):** a subscription made before the server had first read
  the events could miss one written just then. It now waits for that read, and is answered 503 if
  it takes more than 3 seconds.

## [2.8.6] - 2026-12-29

**Security fixes for stored values that made requests fail, and streams that end after a database
failover.** Read the Security section before you upgrade: map indexes are made again at the first
start, and an earlier release no longer starts on the upgraded database.

<!-- site-highlights
Filters and rules: A stored value no longer makes filtered lists or API rules answer 500.
Map indexes: Points very close to 0 no longer make writes or restores fail.
Realtime: Streams end after a database failover, so that clients load their data again.
-->

### Security

- **A stored value fails no request.** A value that only looks like a number, such as `"1e999"` or
  a number followed by a space PostgreSQL doesn't read, made numeric filters and API rules on its
  field answer 500, and coordinates very close to 0, or a latitude beyond 90 in a number or JSON
  field, did the same to `geoDistance()` and `@nearest`. On a collection with a map index, a few
  hundred points very close to 0 made most later writes fail, and a restore of them failed. Whoever
  may write a record could store any of these. Map indexes are made again at the first start, which
  takes as long as building them does; stored values are not changed. An index that can't be made
  then (another statement holds the table) is named in a warning and made at a later start.
- **Filters that answered 500 or 400.** `strftime()` of a value or modifier out of range, or of a
  case-insensitive field; a date or number out of range given to a filter; and `jsonPath()` with
  a method such as `.datetime()` over a stored value it can't take.

The upgrade adds a database migration, so an earlier release no longer starts on the upgraded
database.

### Fixed

- **Realtime after a failover (#620):** PostgreSQL can use transaction ids again after one, and
  events could then be left out without a word. The streams now end when the database has restarted,
  has recovered from a crash or is another one, so that clients reconnect and load their data again.
  (Noticing a crash recovery needs `pg_stat_wal`, which any role can read unless that was taken
  away.)
- **Dashboard shortcut keys:** Ctrl/⌘ S after renaming a collection and changing tab led to the
  tab you had left, and F on the diagram left room for a legend that was hidden.

## [2.8.5] - 2026-12-28

**Security fixes for sign-in, API rules and database passwords, and a steadier dashboard.** The
Logs page and cascaded deletes read less, and stored backups are synced to disk. Read the Upgrading
and Security sections first: some sign-ins and rules behave differently.

<!-- site-highlights
OAuth2: An email from a provider is used only when known to be verified. Box, Facebook, Linear, VK and Yandex no longer give one.
Rules: A rule naming a back-relation is refused, and one saved before has to be changed.
Sign-ins: Password hashing has one limit, so a burst of sign-ins leaves CPU time for other requests.
Dashboard: A slow page offers to try again instead of loading forever, and the Logs page reads less.
Before upgrading: Check rules with back-relations, strftime() or :length, OAuth2 sign-ups that require an email, and database logs that may hold passwords.
-->

### Upgrading

- **Rules with a back-relation.** A rule with a name such as `@request.auth.comments_via_user.id`
  can't be saved any more, and one saved before must be changed: until then, what it governs
  fails for all but superusers (an `authRule` stops that collection's sign-ins and token
  refreshes, a `manageRule` lets nobody manage, a realtime topic is left to superusers). A second
  factor's rule (`mfa.rule`) with one asks everyone for the second factor; if a superuser has
  none to use, `slonbase superuser otp <email>` prints a one-time password (with one-time
  passwords on for `_superusers`), and a migration can turn MFA off. Such rules are listed in the
  log at startup and under the warnings in the dashboard; `@collection` looks the records up
  instead.
- **`strftime()` without a time.** Rows with an empty or invalid time no longer match `<`, `<=`,
  `>`, `>=`, `~` or `!~` on its result (an empty date is still below it). To keep the rows with an
  empty date, put the comparison in parentheses with that case: `(strftime('%Y', due) < "2000" ||
  due = "")`.
- **`@request.body.x:length`.** An empty value of a single-value field that holds text, a date, a
  choice, a relation, a file or a password satisfies no comparison with it. To forbid sending a
  field, use `@request.body.x:isset = false`; to require a value, `:length > 0` or `!= ""`. The
  same holds for an empty text sent under a name that isn't a field.
- **Sign-ins on a busy server.** A request that waits more than 5 seconds for its turn to hash or
  check a password is answered `503` with `Retry-After`, and counts neither against the sign-in
  lockout nor against a one-time password's attempts. `request-otp` answers so too when too many
  codes wait, and hooks can get the error from `validatePassword` or from `$app.save` of a
  password. Clients that sign users in should treat it as "try again".
- **OAuth2 emails.** Box, Facebook, Linear, VK and Yandex no longer give the account's email, and
  Notion and GitLab only a verified one. Accounts already linked keep signing in. A first sign-in
  without an email has to send one in `createData` where `email` is required. To link an existing
  account, verify it, sign in to it, then sign in with the provider. To check links made before,
  look through `_externalAuths` for Box, Facebook, GitHub, GitLab, Linear, Notion, VK and Yandex.
- **GitHub sign-in** needs access to the account's email list for any email: give a GitHub App
  the "Email addresses" account permission, and include `user:email` if your app passes its own
  `scopes`. If GitHub fails to answer that request, for example because of a rate limit, the
  sign-in fails, for linked accounts too.
- **Projects with their own role.** A server that only accepts passwords in clear text (Neon, or
  one with the `credcheck` extension's default settings) now refuses to create one; existing ones
  are not affected. The install script stops on such a `credcheck` server and says what to do.
- **Database passwords in old logs.** PostgreSQL logs written before this release can hold the
  password of a project's own role, of the role the install script made, or of a role made with the
  `CREATE ROLE ... PASSWORD` statement the guides gave (the SQL console's login included). If your
  logs record such statements, change those passwords with psql's `\password`, and give slonbase the
  new one. For a project's own role, slonbase keeps the password in the main database: with
  statement logging off and psql's history off (`\set HISTFILE /dev/null`), run `UPDATE
  _slonbase.projects SET role_password = '<new password>' WHERE name = '<project>';` there too (with
  an encryption key, it is encrypted at the next start), then restart every slonbase instance.

### Security

- **A rule that uses a back-relation is refused.** Rules and filters don't support them; one that
  names one, also through `@request.auth`, is now refused rather than evaluated.
- **An empty text has no `@request.body.x:length`.** It counted 1, so `:length > 0` accepted an
  empty value. `false` and `0` are values and still count 1.
- **Nothing is ordered against `strftime()` of what isn't a time**, and `~` and `!~` don't match it.
  It was an empty text, so `strftime('%Y', due) < "2000"` held for an empty date. `= ""` still
  matches it, and an empty date is still below it.
- **An OAuth2 email is used only when it is known to be verified.** It links a sign-in to an
  existing account. GitLab's needs `confirmed_at`, Notion's `email_verified`, and GitHub's is read
  from the account's verified email list.
- **Password hashing has one limit**: at most one bcrypt or Argon2id hash per CPU (32 at most) at a
  time, one-time passwords included, so that sign-ins leave CPU time for other requests. A turn more
  is kept for superusers' sign-ins, and `$app.save` of a password shares the API writes' limit on
  database connections.
- **The statement that creates a database role no longer holds its password.** A project's own
  role and the install script's role get the SCRAM-SHA-256 verifier, and the installation guide
  uses psql's `\password`. slonbase still saves a project role's password in the main database;
  set an encryption key, so that only the encrypted value is sent
  (see [projects](docs/projects.md)).

### Added

- **Guides for the JavaScript and Python SDKs** (JavaScript 0.4.0, Python 0.3.0), and Python
  examples beside the JavaScript ones in the API reference.

### Fixed

- A stored backup is synced to disk before it is listed, so a power loss right after can't leave
  it empty or cut short (#579).
- On S3, a server or proxy that ignores the `Range` header no longer makes a partial download carry
  the whole file: the part asked for is cut out of it (#580).
- The Logs page no longer sorts the whole log to show its newest entries (#575).
- Open tabs share the status figures read from the log, which are kept for 10 seconds, instead of
  each reading a day of entries; the Overview and the status bar send one request (#577).
  `GET /api/system/status?fresh=true` reads them anew, as the Health page's Refresh does.
- Deleting a record that others refer to reads each referring table once less, unless the
  table's collection has a create or update execute hook (#576).
- The dashboard no longer shows a loading placeholder forever: a read is given up after a minute,
  and the Overview, the record editor and its history, the settings and the relation picker offer
  **Try again** (#578).
- A list's thumbnails are asked for two at a time and wait while a record is open, so that the
  record isn't held up behind them. SVG, AVIF and BMP files show a file icon in lists instead of
  being sent whole.

## [2.8.4] - 2026-12-26

**A security fix for quoted filter texts, lists asked for in a request body, and new docs.** The
log also pages by cursor, a `429` says when to try again, and record ids and API keys are checked
more strictly. Read the Upgrading and Security sections first: several changes affect how existing
values are read.

<!-- site-highlights
Filters: A backslash in a quoted text is now an escape, as in PocketBase. If you quote values yourself, escape backslashes too.
Lists: Long filters and vectors can be sent in a request body, and the log pages by cursor.
Refusals: A 429 says when to try again, and a new API key with a misspelled limit is refused.
Docs: A full API reference, a web app guide, diagrams and screenshots, in the look of the website.
Before upgrading: Check saved filters that hold backslashes, custom id patterns and tcp_user_timeout.
-->

### Upgrading

- Escape backslashes in filter values you quote yourself, and check saved rules, view filters,
  check constraints, job and automation filters and realtime topic rules that hold one (see
  Security). A few stored filters no longer parse.
- Multiply a `tcp_user_timeout` set in the database URL by 1000: it is now read in milliseconds.
- Code that expands a back-relation over a unique relation field now reads a record, not a list
  (#556).
- Check custom `id` patterns: new ids with characters such as `/`, or Windows' device names, are
  refused, and an `autogeneratePattern` that makes such ids has to be changed (#552).
- Scripts that make API keys are refused if they send a field or role that doesn't exist (#560).
- A hook file or extension with a route at `/api/collections/{collection}/query` or
  `.../aggregate` keeps it, and that list can't be asked for in a body there. A route that only
  reached those paths through a parameter or wildcard may no longer receive them: see Added
  (#562).

### Security

- **A backslash in a quoted filter text is an escape, as in PocketBase.** Before, only a
  backslash before the closing quote was one, so a value ending in a backslash, quoted by an SDK's
  `filter()`, didn't end where the SDK closed it, and could change the rest of the filter. API
  rules still applied. Upgrade if your code puts people's input into filters.
  - If you quote values yourself, or with a client that escapes only quotes, escape backslashes
    as well.
  - slonbase's own SDKs (JavaScript 0.3.0, Python 0.1.0 and later) stay safe, but write other
    backslashes as they are: until they are updated, a value such as `C:\new` or `a\\b` no
    longer finds itself.
  - Stored filters that hold `\\`, `\n`, `\t`, `\r`, or a backslash before the other kind of quote
    now read as they do in PocketBase: check saved rules, view filters, check constraints, job
    and automation filters and realtime topic rules.
  - A few stored filters no longer parse, such as a quote after two backslashes (`"a\\"b"`):
    a collection with such a rule answers `500` to those the rule applies to until it is
    rewritten.
- **A `~` pattern with `%` that ends in a backslash** no longer answers 500: the backslash is
  matched as it is.

### Added

- **Lists can be asked for in a request body** (#562): `POST /api/collections/{collection}/query`,
  and `POST` to `.../aggregate`, take the parameters of the `GET` as JSON, up to 1 MB. For long
  filters and vectors, and values that shouldn't be in an access log. Roles, rules, hooks and
  rate limits treat it as the `GET`. A hook file or extension that already has a route at one of
  these paths keeps it, and that list can't be asked for in a body there. A route that only
  reached them through a parameter or wildcard no longer receives requests of any method to
  `.../query`, or `POST`s to `.../aggregate`.
- **`GET /api/logs` pages by `cursor`**, as record lists do, so reading the log page by page
  gets each entry once (#564).
- **A `429` says when to try again**, in `Retry-After` (seconds): rate limit rules, locked-out
  sign-ins and templates sent over their limit. Pages of another origin can read the header, of
  the maintenance answer too (#561).
- **A web app guide**, a complete task app with sign-in, API rules, protected files and live
  updates.
- **Diagrams and dashboard screenshots** in the guides and the API reference, in the reader's theme.

### Changed

- **The documentation looks like the rest of the website**: the same navigation, width, headings
  and footer. Code sits on a soft slate with pale syntax colours, each request method has its own
  colour, and responses show their status.
- **A full API reference** replaces the one long API page and its table of endpoints: a page each
  for records, filters and rules, sign-in, files, realtime, collections, fields, places and
  time series, and operations. Records, filters, sign-in, files, realtime and collections have
  examples in JavaScript and curl. CI runs the examples against the server. Old links into the API page
  still arrive on the website.
- **The documentation site's sidebar is arranged by task**: get started, the API reference,
  extending the server, operating it, and the rest under About. Search results are grouped the
  same way. The quickstart shows its first write with curl and with JavaScript.
- **slonbase's own JavaScript SDK is the one shown first**, in the guides, the website and the
  dashboard's examples ([slonbase/js-sdk](https://github.com/slonbase/js-sdk), `npm install
  slonbase`). PocketBase's SDKs work as before, and the migration guide shows moving on from them.
  The JavaScript SDK can write TypeScript types from your collections (`npx slonbase types`, not
  the server's `slonbase types` for hook files), and there is a
  [Python SDK](https://github.com/slonbase/python-sdk). CI also runs the compatibility suite with
  the JavaScript SDK.
- **`tcp_user_timeout` in the database URL is now in milliseconds**, as in libpq; it was read as
  seconds. Multiply a value you set by 1000 before upgrading. Without one, nothing changes.
- **Expanding a back-relation over a unique relation field gives one record**, not a list, as in
  PocketBase (#556). Code that reads a list there needs to read the record.

### Fixed

- **A project being restarted, or picked up from another instance, could start while the server
  was stopping.** A stop now ends such starts and lets no new one begin.
- **A new API key with a misspelled limit is refused** (#560). `POST /api/team/keys` ignored a
  field it didn't know, such as `expires` for `expiresDays`, and made the key without the limit.
  It now answers `400` for any other field and for a role that doesn't exist. Check keys you made
  with your own requests: the dashboard shows each key's expiry and addresses. The dashboard no
  longer takes an emptied "Expires after (days)" for never.
- **Record ids PocketBase refuses are refused** (#552). With an id pattern of its own, a
  collection took ids with characters such as `/`, which put one record's files inside another's
  folder: deleting record `a` also deleted the files of record `a/b`. As in PocketBase, those
  characters and Windows' device names are now refused when a record is created
  (`import-pocketbase` keeps the ids it finds), and so is an `autogeneratePattern` that would
  make them. A collection already saved with such a pattern can't create records without an
  `id`, or be changed, until the pattern is fixed: check custom `id` patterns before upgrading.
  Ids already stored stay as they are: if files were uploaded to records with `/` in their ids,
  don't delete the record named by the part before the `/` without copying them first.

## [2.8.3] - 2026-12-24

**Security fixes, and fixes across the server and dashboard.** Fixes in sign-in, roles, access
rules, OAuth2 and realtime connections, and for many defects that could lose edits, files or
work. Read the Upgrading, Security and Changed sections first: stop every instance before you
start this version, and several fixes change behaviour.

<!-- site-highlights
Sign-in: One-time codes are harder for others to use up, and account recovery can't be skipped with a lookalike email address.
Roles and network: Only owners change where mail and links go and download backups, and OAuth2 providers are reached on public addresses unless listed.
Access rules: An @collection lookup that finds no record no longer passes for a value, so some rules match fewer records.
Dates: An empty date now counts as earlier than any date, so some rules and hooks match more records.
Dashboard: Unsaved edits are no longer lost without a question, and saving settings no longer undoes changes made elsewhere.
Before upgrading: Stop every instance first, and check your rules, hooks and cron schedules.
-->

### Security

Read these before upgrading: several change what a request, a rule or a role may do.

- **One-time codes are harder for others to use up, and end when the account is recovered.** Wrong
  attempts are counted by client address. The address that asked for a code has 5; every other
  address has 3, and together they have one for each 20,000 codes of the password's length, at
  least 15 and at most 95. A pending code stops working when the account's tokens are revoked or
  its password or address changes. Behind a reverse proxy, set the trusted proxy headers. An
  identity field now needs a unique index over every record that has a value; a saved collection is
  held to this once its identity fields or indexes change.
- **Email addresses differ unless only the case of their ASCII letters does.** The database's
  locale folded some other letters into ASCII ones, so account recovery could be skipped for
  lookalike addresses. The unique email indexes are rebuilt at the upgrade; the server doesn't
  start, and names the records, if two addresses then count as one.
- **OAuth2 providers are reached on public addresses only.**
  **Action may be needed:** list a provider on a private network in `server.oauth2_allow_hosts`.
  Requests to unlisted providers no longer use `HTTP_PROXY` or `HTTPS_PROXY`; list the hosts if the
  server needs the proxy to reach them.
- **Only owners change where mail and links go.** Admins can no longer change the mail settings,
  the mail layout, the application URL, the proxy headers, the addresses superusers may sign in
  from or where backups are kept. An API key with a limit that can't be read, and an impersonation
  with a `duration` that isn't a whole number, are refused. The dashboard adds a superuser and its
  role in one request. Viewers no longer see why a job made in the dashboard failed (the error of a
  SQL job can quote the database), in the run history or the logs.
- **Only owners download backups,** which hold the signing secrets.
  **Action may be needed:** an Admin can no longer download one; sign in as an owner.
- **Realtime clients that don't read their stream stay within the limits.** At most 512 events or
  32 MiB wait for a client, and it counts until its connection ends. On Linux, a connection that
  takes nothing for 60 seconds is closed (`server.response_write_timeout_seconds`), which a client
  reading very slowly can be too.
- **The view rule of a protected file sees the download's query and headers.** **Check such
  rules:** conditions on them were evaluated as empty.
- **A refused create no longer says what else was wrong.** Field errors are given only where the
  create rule holds for the submitted values. Verification and password reset emails are sent after
  the answer, so it doesn't show whether the account exists.
- **Rate limits longer than an hour are kept for their whole window.** With several instances they
  started again every hour, and `authEmailInterval` above an hour was shortened to one.
- **CSV and TSV exports guard every value starting with a minus sign unless it is a number.**
- **An `@collection` lookup without a row no longer passes for a value.** `!= ""` and `!= null` on
  one of its columns don't match, nor do `=` with a value, `!= ""`, `:length != 0` and ordering
  comparisons on one of its lists (`@collection.teams.roles = "admin"` held while there was no
  team). `!=` no longer holds between its column and an empty value, also a plain field's, with
  `:lower` or for an email. So do `!= ""` on a `geoPoint` and `= 0` and ordering comparisons with
  the `:length` of a text or JSON value, also through the lookup's relations. A JSON field is
  otherwise compared as before. **Check such rules:** they now match fewer records.

### Changed

- **An empty date is below every date in filters and rules, as in PocketBase.** `<` and `<=` (and
  `>` and `>=` the other way round) now match a record without a date: `publishAt <= @now`
  includes the records that have none, in API filters, API rules, realtime subscriptions and
  hooks' queries. **Check your rules and hooks before upgrading:** some rules now show or allow
  more, and a hook that deletes or changes what such a filter finds now reaches those records.
  Write `publishAt != "" && publishAt <= @now` to leave them out. **Speed:** an index can't
  read `publishAt <= @now` as a range any more (which matters when paging back by date);
  with `publishAt != "" &&` beside it, it can. An `autodate` set on create, such as `created`,
  is compared as before: records from before the field was added have no value and aren't
  matched, unlike in PocketBase. Unchanged: check constraints,
  the date of a related record that isn't there, an empty value the request gives, and the
  filters of cron cleanup jobs and automations.

### Fixed

- **A project that is restarting no longer holds up the others.** While a restart waited for a
  project whose database couldn't be reached (up to 30 seconds), projects couldn't be created or
  deleted, and changes to them weren't followed.
- **Dashboard: deleting a selection removes only records that are shown (#508).** A change of
  sort order or page size, or a record leaving the list, now unselects it, and emptying the last
  page shows the one before.
- **Dashboard: an emptied custom rule stays custom, and invalid JSON is an error (#510).**
  Clearing a rule to type another switched it to "Everyone" and closed its editor. A record with
  invalid text in a JSON field was saved with its last valid value: nothing is saved now.
- **Dashboard: one record per save (#506).** A double click, a repeated Enter or a held
  shortcut during a slow save created the record several times. Buttons that are loading are now
  disabled everywhere.
- **Dashboard: a slow save no longer closes another record or replaces what was typed (#507).**
  The end of a save affects only the editor it was started from, and the form is locked while
  it runs.
- **Dashboard: unsaved edits are no longer lost without a question (#505).** Closing an editor,
  leaving a page, signing out or closing the tab now asks. When the session ends the page says
  so, and unsaved edits are kept until you sign in again. A removed field's warning and its
  Restore button stay across a change of tab.
- **Dashboard: signing out stays signed out (#517).** A session renewal still under way signed
  the dashboard back in. Other tabs now follow a sign-out.
- **Dashboard: saving settings no longer undoes changes made elsewhere (#509).** Whole sections
  were sent, so a value another administrator had changed meanwhile (CORS origins, maintenance
  mode) was put back. Only the changed keys are sent now, lists still whole. The form shows
  imported settings at once, "Discard" clears typed list text, and a previewed accent goes when
  you leave the page.
- **Dashboard: the import plan shows changed rules and deleted data (#469).** It could say a
  collection doesn't change while the import changed `authRule` or `manageRule`, or removed a
  field. It now matches fields by id and then name, as the server does, compares every property,
  shows each rule's old and new value, and asks to confirm when data would be deleted.
- **Dashboard: late answers, expired file tokens, long lists and large numbers (#511).** A slow
  earlier search no longer replaces the current one in the relation picker or the logs, and a
  failed one shows its error. Thumbnails of protected files get a fresh token with each load of
  the list. Collections past the first 500 are loaded too. Integers beyond JavaScript's exact
  range are shown and saved as they are, so "Duplicate" copies them unrounded.
- Dashboard: a password typed as the sign-in page appears no longer lands in the email field,
  which took the focus back.
- **The record editor's image preview loads a thumbnail, not the whole file (#459).** The
  dashboard asked for the preview of an image at a size the file field doesn't list, and the
  server answers that with the original file, so opening a record with photos waited for each of
  them to download in full. The preview now uses `100x100`, which every file field has, or
  `200x140` when the field lists it.
- Relations stay whole when writes and deletes meet: a record can no longer be saved with a
  relation to a record whose delete hadn't committed yet, a cascade delete no longer removes a
  record that was moved to another parent meanwhile, and deleting several records that the same
  records name no longer ends in a deadlock (409). A write that adds a relation now locks the
  related record until it commits, so its delete waits for it (#473). The delete hooks of a
  record that cascades come back to (they form a cycle) run once.
- Reading or writing while a field changes between single and multiple values, or on an instance
  that hasn't seen such a change yet, answers 409 (try again). Before, the connection was dropped,
  the write was answered 500, or a list was stored as text in the single field (#474).
- Files no record refers to are no longer kept in storage: a single-file field that is sent
  several files stores only the last, and lowering a file field's `maxSelect` to 1 removes the
  files it drops (#483).
- A file input left empty in an HTML form is an empty value, as in PocketBase. Before, it was
  stored as an empty file, in place of the existing one on update, satisfied a required field and
  was refused by a field with allowed types (#484).
- A NUL character in a text or JSON value, or a date outside the years 1 to 9999, is answered
  400 (on the field, or on the filter) instead of 500. `import-pocketbase` leaves the NUL
  characters out, or the date empty, says which record and field, and goes on (a record that
  this would make the same as another where values must be unique is left out and reported);
  before, it stopped there (#475).
- With several instances, a relation can no longer be added to a collection while another
  instance deletes it: the later of the two answers 409 (#489).
- Saving a table collection no longer runs the query of every materialized view again (and makes
  its readers wait) unless a table is deleted or renamed, or its fields change (#482).
- A JSON field sent as a string of JSON in a JSON body (`"{\"a\":1}"`, `"[1]"`, `"1"`,
  `"true"`, `"null"`, a quoted string) is decoded, as in forms and in PocketBase. Upgrading: a
  client that sends such a string to store the text itself now stores the decoded value; values
  stored before stay as they are (#478).
- Records that lose a reference because its target was deleted now have their `onUpdate`
  autodate fields set, so that clients that sync by `updated` see the change (#502).
- Upserts (`PUT`) of the same new id that arrive together all succeed: one creates the record,
  the others update it. Before, they were answered `validation_not_unique` (#486).
- A collection named `import` can be viewed, changed and deleted by name, and a project named
  `overview` changed and deleted. New projects can't be named `overview`, and fields can't be
  named `xmin`, `xmax`, `cmin`, `cmax`, `ctid` or `tableoid`, which answered 500 (#487).
- As in PocketBase, the first of a repeated query parameter is used (before, the last), and
  `skipTotal` and `download` accept `1`, `t`, `T`, `TRUE`, `true` and `True` (#480).
- Records without a date sort below every date, as in PocketBase: first by `sort=date`, last by
  `sort=-date` (before, the other way round). **Upgrading:** stop every instance first, not one
  by one: indexes on date fields are made again to match at the first start. An instance isn't
  ready until they are, and their tables can't be read or written meanwhile, so give health
  checks and start timeouts room on large tables. The log names an index that "could not be made
  again"; restart to try it again. Those of a materialized
  view follow when the view is next made again. Text still sorts by the database's collation,
  which [filters don't use](docs/api.md) (#479).
- **During a database outage requests answer 503, and signed-in callers aren't treated as
  guests (#498).** A connection that couldn't be made or was lost is answered `503`
  ("The database is unavailable; try again.") instead of `500`. When a token or API key can't
  be checked for that reason, the answer is that `503` too: before, the caller counted as a
  guest, so a valid session got a `401`, and a collection open to guests answered with a
  guest's view. `/api/health` takes its connection as requests do, the jobs' reserve included.
- **Realtime requests forwarded between instances keep their credentials (#488).** A subscribe
  request made with an API key was treated as a guest's when another instance held the stream,
  and with three or more instances one that took over two seconds answered `404` although it was
  applied. A subscription with a line break is now refused with `400`: the first event sent for
  it ended the stream.
- **S3 uploads may take longer than 60 seconds, and `$http.send` follows its `timeout`
  (#520).** An upload to S3 that took longer always failed, and `$http.send` stopped waiting
  after 60 seconds whatever `timeout` said. An upload of a backup now ends only when S3 takes
  nothing more for 60 seconds. A file that can't be stored before its write is no longer
  transferred again while the write holds a database connection.
- **A dropped S3 connection is tried again, and a finished multipart upload is no longer
  reported as failed (#519).**
- **No stray files from thumbnails and failed writes (#521).** A thumbnail that was being made
  while its file was deleted or replaced stayed in storage, as did the files of a failed write
  when removing them failed too. Such removals are now repeated by the cleanup.
- **`f` thumbnails don't enlarge, and capitals in file names stay together, as in PocketBase
  (#522).** A thumbnail size with `f` now leaves a smaller picture at its size (clear the
  thumbnails to make existing ones again), and `IMG_1.png` is stored as `img_1_….png` instead
  of `i_m_g_1_….png`. Names already stored don't change.
- **Unknown URLs get the usual 404 (#500).** On the main installation, a URL that matches no
  route was answered with an empty body and left out of the logs. It now gets the JSON error,
  headers and log entry of any other request.
- **Requests no longer hang when the database host disappears (#524).** A host that vanished
  without closing its connections, as in a failover, left requests on pooled connections
  without an answer. Connections now set `tcp_user_timeout` and keepalives of 10 seconds,
  unless the database URL sets them.
- **Connections opened by a burst are closed again (#529).** The pool handed out the connection
  that had waited longest, so light traffic kept them all in use.
- **Scheduled jobs run without the listening connection (#525).** With a `listen_url` that
  couldn't be reached, an instance ran no scheduled backups, cron jobs or cleanups, and Health
  showed nothing. They now run regardless, going by the stored settings, and Health shows a sync
  error meanwhile.
- **A retried mail job writes to each address once (#495).** A mail job stopped at the first
  failure and was retried from the start, so the addresses before it got the message again. Each
  address is now tried, those reached are remembered, and an address the server refuses for good
  (an SMTP 5xx answer) is not retried, for mail jobs and for the email steps of automations.
- **Cron expressions with both day fields set need both to match, as in PocketBase (#496).**
  They ran when either the day of the month or the day of the week matched. **After upgrading,
  such schedules run on fewer days**: `0 0 13 * 5` now means Friday the 13th only. To keep the
  old days, make two jobs that can't both run on one day: `0 0 13 * *`, and
  `0 0 1-12,14-31 * 5` for the other Fridays. The dashboard also no longer describes an uneven
  step such as `*/45` as "every 45 minutes".
- **One client's realtime checks can't hold up delivery for minutes.** A client with many
  subscriptions, each checked for just under the statement timeout, delayed events until they
  were pruned. The checks made for one client alone now have 30 seconds for an event; a client
  whose checks take longer has its stream ended and should reconnect and load its data again.
- **One very large change no longer stops the record automations (#526).** The pending changes
  were read as one JSON value, which failed past 256 MB until they were removed a day later.
  They are now read a batch at a time, and a failure to dispatch is logged as a warning.
- **A stop waits for after-success hooks, emails and one-time passwords (#528).** Hooks and
  emails still being run or sent for requests already answered, and one-time passwords still
  being made, were cut off without a log line. A stop or restart now waits for them within the
  same time as for jobs, and logs what is left.
- **Slow jobs no longer hold up all background work (#527).** A cron job of the code doesn't run
  twice at once, and such jobs take all of an instance's background workers but one. A queued job
  wakes the other instances. A run that isn't made, because the previous one is still going or
  because it waited more than 10 minutes, now appears in the history with the status `skipped`
  and the reason.
- **A restore whose commit gets no answer keeps the restored files (#471).** When the connection
  to the database failed just as a restore committed, the files staged for it were removed,
  leaving the restored records without their files. The database is now asked whether the restore
  committed, once its transaction has ended: if it did, the restore is finished and succeeds.
- **`rekey` that can't finish no longer leaves two keys in use for good (#472).** It now checks
  that every database can be reached and its secrets read before changing any, names what was
  changed if it stops part-way, and can be run again with the same current key to finish. It
  connects to one project at a time, and passes over a project whose unfinished deletion left no
  database to use.
- **"Clear thumbnails" keeps the files of ids that begin with `thumbs_` (#485).** A collection or
  record with such an id, which a client can choose, was taken for a thumbnail folder and its
  files were deleted. They no longer count as thumbnails in the storage figures either.
- **A project whose database can't be dropped is no longer lost (#501).** It was removed from the
  list first, so a failed drop left a database that slonbase couldn't remove and a name that
  couldn't be used again. The project is now kept and served again, the answer (400) gives
  PostgreSQL's reason, and the deletion can be repeated. A deletion
  that was interrupted can be repeated too, and a running server settles it, moving the
  project's files aside as a deletion does.
- **The packaged service and `compose.yaml` allow a stop to finish (#497).** They ended slonbase
  after 30 and 10 seconds, while a stop may take 35: both now allow 40, as do the Windows service
  instructions (keep your own limit at 40 seconds or more). Queued jobs now start only once the
  application is ready, so none runs where a stop wouldn't wait for it, and a second stop signal
  is heard from the first on.
- **SQL console: writing statements run with writes on (#481).** A `WITH ... INSERT`, a `SELECT`
  of a function that writes, `SELECT ... INTO`, `SELECT ... FOR UPDATE` and `EXPLAIN ANALYZE` of a
  write were refused; they now run once and commit, in SQL cron jobs and automations too. With
  writes on, a `SELECT` or `WITH` now runs to the end, so a large read can take longer. A script's
  large result is no longer held in memory.
- **A PostgreSQL server with translated messages (`lc_messages`) behaves like an English one
  (#481).** Console scripts failed, reads could answer 500 after a table was altered outside
  slonbase, and a record breaking an exclude constraint's range answered 500.
- **`import-pocketbase` imports what it can and names the rest (#476).** A rule slonbase can't
  evaluate, or a field name beginning with an underscore, ended the whole import without saying
  which collection. Such a rule is now left so that it grants the least (`null`, superusers
  only), such a field is left out, as is an index PostgreSQL refuses (and signing in with a field
  that lost its index; a collection left with none of its identity fields has password sign-in
  off, or with MFA no sign-in at all), and the report names each.
- **`import-pocketbase` works in the container image and with a read-only `pb_data` (#477).** It
  extracts a backup zip beside slonbase's backups and no longer needs a temporary directory, and
  reads a copy of a database it can't open where it is.
- **`false` turns a switch of the configuration file off (#499).** `SLONBASE_SQL_CONSOLE=false`,
  `SLONBASE_SQL_CONSOLE_WRITES=false`, `SLONBASE_DEV=false` and `SLONBASE_NO_COMPRESSION=false`
  were ignored, so the file's setting stood. After upgrading they override it: check for such a
  variable if you rely on the file. The flags still work without a value.
- **`slonbase superuser upsert`, `update` and `delete` find an address written in another case
  (#492),** as sign-in does.
- **A malformed `database.listen_url` or a database from a newer slonbase are no longer reported
  as unreachable (#490).** The first ends the start with an error naming the setting (it was
  retried for ever); the second has its own message in the log and the service status.
- **A file deleted while a backup runs no longer fails it (#491).** The backup answered 500; the
  file is now left out and the number of such files logged. The docs say when files are read.
- **Log retention (#494).** A very large `logs.maxDays` deleted every log or stopped the cleanup:
  more than 36500 is now refused on save, and a larger stored value counts as that. With
  `maxDays` 0 the application's warnings and errors are no longer stored either (they were kept
  for ever); they still go to the process's output.
- **A release whose image wasn't published can be recovered (#503).** Running the Release
  workflow by hand for an existing tag did nothing and reported success. It now takes an
  `image_tag` input that builds only the images from the release's published archives, after
  checking their checksums, and a run with nothing to do says so (see `MAINTAINING.md`).
- **An automatic backup is no longer reported as failed, and made again, when only removing old
  ones fails (#493).** The failure to remove them is logged.
- **Saving a hook file with an error no longer ends the server (#512).** Changed files are loaded
  on the side before they replace the running hooks. When they don't load, the error is logged,
  the hooks loaded before keep running and the files are watched further; a start with a broken
  file still fails.
- **Documentation and help corrected (#504, #518).** Among other things: expanded back-relations
  go by the list rule, only an owner revokes another superuser's tokens, a restore doesn't sign
  everyone out, and `security.hsts` is off by default.
- **A failed asynchronous migration is no longer recorded as applied (#514).** A migration that is
  an `async` function or returns a promise is refused, as PocketBase refuses it: remove the
  `async` from migrations that have not been applied everywhere (a new installation runs them
  all). `onBootstrap` and `onServe` handlers, and `on_ready` in Rust, now run after the pending
  migrations.
- **Record hooks as in PocketBase (#513).** **Hooks behave differently after upgrading:** the
  create model hooks have the record's id, `isNew()` is true while a record being created is
  validated, a second `e.next()` returns the first result (with a warning) instead of failing,
  and a record create, update or delete request hook that throws after `e.next()` is logged and
  the request answered as written, as the write is committed already (batches still fail, and
  roll back), with only the record's `id` and collection.
  `e.requestInfo` in `onRecordEnrich` has PocketBase's properties (and can still be called).
  `record.original()` is new: the record as stored before the write, in every hook of it (in an
  after-error hook, as the failed change found it, also in a batch).
- **Hook APIs that answered differently from PocketBase (#515).** **Hooks and routes behave
  differently after upgrading:** `$apis.requireSuperuserAuth()` answers 403 (not 401) to a
  signed-in caller who isn't a superuser, and `requireSuperuserOrOwnerAuth` 401 to a guest; mail
  with `cc`, `bcc`, `headers`, attachments or another `from`, and a second recipient added in
  `onMailerSend`, or a `text` beside `html`, is an error instead of being left out; `$http.send` without a `timeout` (or 0)
  waits 120 seconds, not 1; a repeated query parameter has its first value; `record.clone()`
  copies nested values; a `Date` set on a date field is stored; `$app.countRecords` takes `$dbx`
  expressions; a module that failed in `require()` is loaded again; a raw query may end in a
  `--` comment. In `routerUse`, `e.next()` now throws when the rest of the request fails with an
  error (before, it returned as for a success), so the code after it is skipped: put what has to
  run either way, such as an audit log or a count of refused sign-ins, in `try`/`finally`.
- Hooks have `e.set`/`e.get`, `e.bindBody`, `$app.store()` and `record.original()`, and the
  migration guide lists what PocketBase's hook API has that slonbase's hasn't (#516).

### Upgrading

- Stop every instance before you start this version, not one by one: migrations run, and the
  indexes on email and date fields (#479) are made again at the first start, locking their tables.
  Give health checks and start timeouts room on large tables.
- The server doesn't start if two email addresses of a collection now count as one; the message
  names the records (see Security).
- Check rules, filters and hooks that compare dates (an empty date now matches `<` and `<=`, #479)
  or read `@collection` lookups (see Security).
- Admins can no longer change where mail and links go or download backups. A provider on a private
  network, or one reached through a proxy, has to be listed in `server.oauth2_allow_hosts`.
- Behind a reverse proxy, set the trusted proxy headers: wrong one-time code attempts are counted
  by client address (see Security).
- Record hooks, hook APIs and migrations behave as in PocketBase: check yours (#513, #514, #515).
- A cron expression with both day fields set runs on fewer days (#496), a `SLONBASE_*` switch set
  to `false` now overrides the configuration file (#499), and a JSON field sent as a string of JSON
  is decoded (#478).

## [2.8.2] - 2026-12-23

**Security fixes, and fixes for data loss.** Nine security fixes in access rules, request handling and JavaScript hooks, and fixes for what a schema change, a backup or a dashboard save could lose. Read the Security section before upgrading: several fixes change behavior.

<!-- site-highlights
Access rules: Comparisons with a missing or empty value no longer match by accident. Check your rules before upgrading, as some now match differently.
Server safety: Nested function calls and slow request bodies can no longer exhaust the server.
JavaScript hooks: Guards that didn't call e.next() now stop the change, and hooks respect hidden fields.
Schema changes: Importing or saving a collection without field ids keeps its values, and renamed fields keep their indexes and constraints.
Backups and restores: A collection change can no longer empty a table in a running backup, and a client that disconnects no longer stops a restore part-way.
Dashboard: Saving from an old page no longer removes fields, number inputs store what you type, and superusers with MFA can sign in.
-->

### Security

Read these before upgrading: several change what a rule, a filter or a hook does.

- **Rules that compare with a missing or empty value (GHSA-5v5f-8hgq-c9v2).** A comparison with a
  value that isn't there no longer matches, except with `=` and `!=`. `date != ""` and
  `relation.field != ""` are no longer true for empty values, an empty value from the request is
  no longer a limit or a level (`amount <= @request.auth.limit` matches nothing when `limit` is
  empty), and `@request.body.<relation>.<field>` reads the submitted record. `mfa.rule` sees the
  request's query, headers and body, and asks for the second factor when in doubt: a request
  value can add the requirement and never waive it.
  **Check your rules, some now match more:** `multi ~ x` matches when any item contains `x`;
  `date = ""` and `relation.field = ""` match the empty ones; two values that are both empty
  are equal, so `team = @request.auth.team.id` now gives a signed-in user without a team the
  records without one (add `@request.auth.team != ""` where that isn't wanted); a number or bool
  orders below a text that isn't a number, unless that text is an empty value from the request;
  `multi = "[]"` matches empty lists; and rules
  comparing two lists answer instead of failing. Cron cleanup and automation filters follow the
  same rules, so they may act on different records.
  **Action may be needed:** a saved rule that compares two whole lists with `~` or an ordering
  operator, nests a function call inside another, or uses `:isset`, `:length`, `:lower` or
  `:each` through a submitted relation, no
  longer matches (`mfa.rule` asks for the second factor), and has to be changed before its
  collection can be saved or imported (a stored nested call answers 500 until then, to all but
  superusers). Check constraints keep their old behaviour until they are made again; after
  that, comparisons with missing values follow the new one.
- **A record with an empty relation no longer makes an auth collection unreadable
  (GHSA-85w5-c2xf-6939).** A manage rule through such a relation made the request fail for
  signed-in users. It now counts as not managing.
- **Function calls in filters and rules are bounded (GHSA-3m26-w86p-9v47).** A small filter of
  nested calls could exhaust the server's memory. A function can no longer be nested inside
  another function.
- **Slow request bodies no longer hold the server up (GHSA-jwp9-g527-hvc8).** A body that is
  idle for 30 seconds or arrives slower than 1 KB/s is refused with 408
  (`server.request_body_timeout_seconds`, `server.request_body_min_bytes_per_second`), upload
  memory is taken as the bytes arrive, and a write waits for its turn only once its body is here.
- **Instances no longer keep rules that were changed elsewhere (GHSA-wp3c-qqfw-xj43).** An
  instance that missed the notification kept applying the old collections and signing secret.
  Every instance now compares them with the database every 5 seconds.
- **Deeply nested values in JavaScript hooks no longer crash the server (GHSA-j7h9-jqqq-wwvg).**
  They raise a `RangeError`.
- **A project whose hooks fail to load is no longer served without them (GHSA-mh8f-7jw7-jfx6).**
  It answers 503, and creating or connecting one is refused. Adding the same route twice with
  `routerAdd` is a load error.
- **Hooks show what an API response would show (GHSA-2qxc-jxqr-694g).** JSON made by hooks and
  routes leaves out hidden fields and private emails; use `record.unhide(...)` or
  `record.ignoreEmailVisibility(true)` where you need them. `hide` and `unhide` apply to
  responses, what `onRecordEnrich` marks takes precedence, a realtime event that the hook
  refuses isn't sent, and `e.realIP()` works.
- **Hooks that guard a change are no longer passed over (GHSA-fggq-3rxg-c552).** A record,
  model or collection create, update or delete hook that doesn't call `e.next()` now fails the
  change (validate hooks excepted, as in PocketBase), a view, list, create or update request hook without it sends an empty 200, a returned
  error or a rejected promise refuses, and hooks see values as they will be written.

### Fixed

- **Dashboard: saving from a page loaded earlier no longer removes fields and collections added
  since (#466).** Mail templates and token lifetimes send only the option that changed. The
  collection editor sends only what was edited, and when the collection changed since it was
  loaded it says what changed and asks before saving on top of it. An import is planned from
  the current collections, and an untouched lifetime input saves nothing.
- **Dashboard: number inputs store what is typed, and comma-separated inputs can be typed into
  (#467).** Typing `19.99` or `-5` key by key could store `9919` or `5`; check values entered
  that way, including map coordinates and field limits.
- **Dashboard: superusers can sign in with MFA on, and with one-time passwords only (#468).** The
  sign-in page follows the collection's sign-in options, and takes the code and id that
  `slonbase superuser otp` prints.
- **A collection saved or imported without its field ids keeps its values (#461).** A field sent
  without an `id`, or with the id of another installation, was taken for a new field: its column
  and stored files were deleted and the request answered success. It is now the existing field of
  the same name and type. After upgrading, an import that gives an existing name another type is
  refused with a 400; a save still replaces the field, as before.
- **Indexes, constraints and generated fields follow a field name that moves (#463).** When a
  save exchanged two field names, or gave a removed or renamed field's name to another, they
  stayed on the old column or were lost with it, so uniqueness and checks weren't enforced and a
  backup could not be restored. After upgrading, the start makes the affected ones again; this
  builds indexes, which takes a while on large tables. One that the records already break is left
  as it is, with a warning in the log naming it: correct the records and restart. A restore
  refused for such records names the collection and the constraint. View
  collections that read a repaired generated column are made again, as a change of a
  collection's fields already does, so privileges granted or revoked on them outside slonbase
  have to be set again (default privileges, as the SQL console's role has, are not affected).
- **A collection change during a backup no longer empties it in the backup (#462).** A change
  that rewrote a table left it without rows in the archive, one that exchanged field names
  exchanged their values, and the backup reported success. Collection changes now wait until the
  backup has copied the database. A hook or migration transaction that changed a collection can
  no longer call `$app.createBackup()` or `$app.restoreBackup()`, which would wait for itself:
  it gets an error.
- A file field sent with a name the record doesn't have (a stale name, a URL) is refused with
  400 `validation_invalid_file`, as in PocketBase. Before, the request succeeded and removed the
  files that weren't named. Clients and hooks that relied on unknown names being ignored now get
  an error. The order of the names sent for a multiple file field is now kept (#465).
- The `$app` calls of JavaScript model hooks run in the transaction of the write they belong to,
  for single writes, batches and cascaded deletes, and no longer take a second connection (which
  could exhaust the pool, or make a cascade wait for itself). Upgrading: what such a hook writes
  is now undone when the write or its batch fails (an audit row saved in `onRecordCreate` before
  the hook throws is not kept), and its after-success hooks run once the write has committed.
  `hooks.db_wait_seconds` doesn't apply to these calls; `database.statement_timeout` does (#464).
- A client that disconnects (a closed tab, a proxy's time limit) no longer stops a write, a
  backup or a restore part-way: a restore could be left with the restored database and the old
  files, a backup unfinished, uploaded files with no record, and a committed write without its
  after-success hooks. Such work now runs to its end, and a stop waits for it. A request that
  hasn't begun its work (waiting for its turn) is still dropped with its client (#470).
- Realtime events are no longer lost without a sign when the database fails briefly or the
  connection pool is busy: delivery tries again, and when events can't be delivered (or were
  removed before they could be) the streams concerned are closed, so that clients reconnect and
  load their data again. A subscription whose filter makes its access check run past
  `database.statement_timeout` now has its stream ended (#523).

## [2.8.1] - 2026-12-21

**A safer stop, no stray files, and metrics for background work.** Fixes for what could be lost when a server stops or a request is cut off, for two instances changing a collection at once, and for a few smaller problems, with metrics for the job queue and the backups.

<!-- site-highlights
Safer stops: A stop or restart waits for running jobs and for a restore, and a restore that was cut off before its files were put in place is finished when the server starts again.
No stray files: Files of a write that was cancelled or cut off after it was saved are cleaned up and not left in storage.
Schema changes: Two instances changing a collection at the same time no longer overwrite each other; the later change is told to try again.
Background metrics: The length of the job queue, the age of its oldest job, the runs that failed or were retried and the last successful backup are in the metrics, for alerts.
Rolling updates: A scheduled cron run is no longer lost while an update reaches the instances one by one.
Rust interface: The documentation now says which part of the Rust crate is supported, and CI checks it.
-->

### Added

- **Metrics for the job queue and the backups (#442).** `/metrics` now has
  `slonbase_queue_jobs{kind,state}`, `slonbase_queue_oldest_job_age_seconds{kind}`,
  `slonbase_queue_runs_total{kind,outcome}`, `slonbase_backup_last_success_timestamp_seconds`
  and `slonbase_backup_last_run_success`, so a stuck queue or a backup that is more than a day
  old can be alerted on. See [deployment](docs/deployment.md) for example alert rules.

### Documentation

- **The Rust crate's supported interface is stated (#444).** `Extensions` and the modules
  `app`, `auth`, `cli`, `core`, `hooks` and `realtime`, which the [Rust library](docs/rust.md)
  guide uses, are the supported interface. The other modules are hidden from the crate's
  documentation and aren't covered by 2.x compatibility, so they can change in any release.
  CI checks the supported interface against the newest release of the major version, from this
  release on (see [stability](docs/stability.md#the-rust-crate)).

- **What a hook can read, and how to limit it (#441).** The hooks guide has a section on the
  default of no time or memory limit and the settings that set them, and says that
  `$os.getenv` reads every environment variable of the process, including the database URL.

### Fixed

- **The realtime triggers of existing collections follow the trigger function after an upgrade
  (#437).** The trigger on each collection's table passes the function its configuration by
  position, and a collection's trigger was made again only when the collection was saved. At
  start, the triggers are now compared with what each collection calls for, and those that
  differ or are missing are made again (logged, with their number).
- **Two instances changing a collection at once no longer overwrite each other (#433).** A
  change was checked against the collection as the instance had read it, before the schema lock
  was taken, so a change another instance made in between was overwritten. The change is now
  checked again against what is stored once the lock is held, and refused with a `409` (send it
  again) when the collection was changed or deleted meanwhile.
- **A stop waits for running jobs and for a restore (#435).** A stop or restart now waits up to
  30 seconds for the jobs that are running and for a backup or restore, and takes no new job
  meanwhile; a second signal ends the wait. Give the service at least 35 seconds before it is
  killed (`stop_grace_period`, `terminationGracePeriodSeconds`). A job that is still running then
  is run again by another instance if it has attempts left (up to 90 seconds later), and is
  marked failed otherwise. A restore that stopped before its files were put in place is finished
  at the next start; before, the database was restored and the files were not.
- **A pooler that drops slonbase's startup options is reported for the notify option too (#443).**
  Behind PgBouncer with `ignore_startup_parameters = options`, `slonbase.notify = off` never
  reached the database, so every write sent a notification from the trigger as well as being
  announced by slonbase, and writes queued on PostgreSQL's notify lock, with no warning (the
  statement timeout already had one). Startup now checks it and logs what to set: `ALTER ROLE
  <role> SET slonbase.notify = 'off'`.
- **Deadlocks and serialization failures answer 409 (#436).** When PostgreSQL ended a
  transaction because of a concurrent one, the API answered 500. It now answers 409 with a
  message saying the request can be sent again, and logs a warning. A request that finds no
  free database connection in time answers 503 instead of 500. An automation's step that fails
  this way is tried again, as it is for a server error.
- **A cron job's run isn't lost on an instance that doesn't have the job (#434).** During a
  rolling deploy, an instance that doesn't have a job registered by code (the previous version)
  could take its run and mark it done without running it. From this version on, an instance that
  lacks the job leaves the run in the queue for one that has it, trying again every 15 seconds.
  A scheduled run that no instance takes within ten minutes is dropped, with a warning; a manual
  run is given up after fifteen minutes. The instances being replaced have to be on this
  version for it to apply, so it protects the deploys after the one that installs it.
- **Files of a stopped write are no longer left in storage (#432).** The files a delete, an
  update or a truncate removes are recorded in the write's own transaction, and removed by the
  cleanup (which runs every minute, for rows a minute old) if the request was cut short after
  its commit (the client left, a timeout, a shutdown). A write whose commit got no answer but did
  commit now has its files removed the same way, a minute later, instead of staying.

## [2.8.0] - 2026-12-20

**Places, vectors, time series and record history.** New field types and collection kinds for geographic and vector data, time series and materialized views, a history of every change to a record, custom realtime topics, aggregates, bulk import, and more filter and index options. It also carries the fixes for GHSA-r642-rwxx-37wj (read the Security section before upgrading: several fixes change behavior), and requires PostgreSQL 15 or newer.

<!-- site-highlights
Places: Keep locations and areas on a record, sort by what is nearest, and find records inside or close to a shape (areas and lines need PostGIS).
Vector fields: Store embeddings and find the most similar records, for search by meaning (needs pgvector).
Time series: Collections for readings and events that are split by day, week or month and drop old data by themselves, on TimescaleDB too.
Record history: Keep every change of a record, before and after, and who made it, for as long as you choose.
Live topics: Send your own messages to subscribed clients from SQL or a hook.
Materialized views: Keep a view's rows stored and refreshed on a schedule or on demand, so heavy reports stay fast.
-->

### Added

- **Places (#342).** `geoPoint` fields sort with `@nearest()` and take a GiST index that narrows
  `geoDistance()` filters. With PostGIS, a `geography` field holds GeoJSON points, lines and
  areas, filtered with `geoWithin()`, `geoIntersects()` and `geoDWithin()`.
- **Vector fields (#340).** With pgvector, a `vector` field with `vectorDistance()` filters, a
  `@nearest()` sort and `hnsw`/`ivfflat` indexes.
- **Time-series collections (#350).** A collection made with `timeSeries` is partitioned by day,
  week or month, with old partitions dropped after `retentionDays`.
- **TimescaleDB time series (#350).** Where the database has TimescaleDB, a time series made
  with `"engine": "timescaledb"` is a hypertable, and `compressAfterDays` compresses its old
  chunks (with TimescaleDB's community edition). A compressed series takes no unique index.
  PostgreSQL's partitioning stays the default.
- **Custom realtime topics (#345).** Clients subscribe to `custom/<name>`; SQL
  (`_slonbase.publish`) and hooks (`$app.realtime().publish`) publish to it, and the
  `realtime.topics` setting says who receives.
- **Record history (#346).** A collection with `history` keeps every change of its records, before
  and after, with who made it, readable by rule and pruned after `retentionDays`.
- **Materialized views (#347).** A view collection can keep its rows (`materialized`), refreshed
  on a cron schedule or on demand.
- **Aggregates (#338).** `GET /api/collections/{collection}/aggregate` gives counts, sums,
  averages and extremes, grouped by fields and time spans, over what the caller can list.
- **Bulk import (#352).** `POST /api/collections/{collection}/import` and
  `slonbase import-records` load CSV or NDJSON with `COPY`, reporting the rows that fail.
- **Generated fields (#351).** A text, number, bool or date field with a `generated`
  expression is computed from the other fields by PostgreSQL.
- **Exact numbers (#348).** A number field with `storage: "bigint"` or `"decimal"` keeps every
  digit; decimals are strings in JSON, and input that wouldn't fit is refused.
- **Time-ordered ids (#348).** A text field with `autogenerate: "uuidv7"` fills empty values
  with UUIDv7, so ids sort by creation.
- **Cursor pagination (#339).** A record list asked with `?cursor=` answers with a `cursor` for
  the next page, which starts after the last record rather than after a number of rows. Deep
  pages stay fast and don't shift while records are added. `page` works as before.
- **Full-text search (#337).** An index declared as
  `USING gin (fts('english', title, body))` is searched with `fts('title,body', 'words')` in
  filters and rules, with stemming and web-search syntax, and `sort=-@rank` orders the matches
  by relevance.
- **JSON filter functions, and sorting by paths (#341).** Filters and rules take
  `jsonContains()`, `jsonPath()` and `jsonType()`, and a GIN index on the field serves the first
  two. `sort` takes paths in JSON fields (`meta.price`), relation paths to one value
  (`-author.name`) and whole JSON fields.
- **Upsert by a unique key (#343).** `PUT /api/collections/{collection}/records` updates or
  creates a record, on its own as in a batch, and `?onConflict=sku` matches by the fields of a
  unique index rather than by `id` (on an auth collection, `?onConflict=email`), under the
  update or create rule and hooks.
- **Check and exclusion constraints (#344).** A collection's `constraints` hold rules across
  fields (`end > start`) and across records (no overlapping bookings of a room), enforced by
  PostgreSQL for every write and reported as field errors.
- **Index methods, operator classes and expression indexes (#336).** A collection's `indexes`
  take `USING gin`, `gist`, `brin` and `hash`, `lower(field)`, JSON paths, `COLLATE NOCASE`,
  operator classes such as `jsonb_path_ops` and `gin_trgm_ops`, and `INCLUDE`. PocketBase schemas
  with `COLLATE NOCASE` now import, and an identity field indexed that way (with no condition, or
  only `field != ''`) signs in with any case. JSON paths in filters are now written into the
  SQL, so that such an index serves them.
- **Case-insensitive text fields (#349).** A text field with `caseInsensitive` is compared,
  sorted and kept unique without regard to case, by PostgreSQL itself.

### Changed

- **Dashboard roles are matched to request paths more exactly.** A write under the superusers
  collection that isn't one of an account's own routes (signing in, OTPs, password resets,
  verification, email changes, ending sessions) now needs the owner's role, as other writes to
  the superusers do; this includes refreshing a view of the superusers collection
  (`/api/collections/_superusers/refresh`), and truncating or importing that collection, which
  was refused only by its handler. A collection whose name only starts with `_superusers` is an
  ordinary collection, so writes to it follow the ordinary data roles; this loosens what it
  needed before. A path that starts with `/api/collections` but not `/api/collections/`, as a
  route added by an extension might, is no longer taken for a data request, so writes to it
  need the admin role. API keys can't make file tokens, including by a path with a trailing
  slash or percent-encoding.
- **`geoDistance()` of a missing place is null (#342).** A coordinate that is null, because a
  relation is empty or a view's outer join found no row, used to count as 20015 km away, so a
  filter or rule such as `geoDistance(venue.location.lon, venue.location.lat, 23.32, 42.69) > 10`
  matched records with no venue. `<`, `<=`, `>` and `>=` no longer match them, as in
  PocketBase; `= null` finds them.
- **Security fixes go to the newest 2.x release; 2.7 and older are no longer supported.** Each minor
  release used to get security fixes until three months after the next one. Now the newest
  release of the current major gets them, and upgrading within a major, which never breaks what
  works, is how to receive them. When 3.0.0 comes out, the newest 2.x keeps getting security
  fixes for three months. A minor or patch release no longer stops supporting a PostgreSQL
  version or platform unless its own project already has, after a release that warns about it
  (as with PostgreSQL 14); anything else waits for a major. 2.6 ended on December 15, 2026, and
  2.7 ends with this release: upgrade to 2.8.0 or later. See
  [stability](docs/stability.md#security-fixes).
- **A restore that a view or foreign key of yours stops now says which one (#329).** A
  restore drops the collection tables, so an object outside slonbase that depends on one makes
  it fail, with nothing changed. The answer was a generic server error; it is now a 400 with
  PostgreSQL's detail, which names the dependent object. The deployment guide says what a
  restore does with changes made in SQL.

- **Realtime delivery makes far fewer database round trips (#324).** Each event read every
  signed-in subscriber's account and rendered every subscriber's `expand`, one after the other,
  so a thousand signed-in clients cost about a thousand round trips per write. The accounts are
  now read in one query per auth collection, access checks and renders run several at a time,
  and subscribers who would get the same message (the same topic, and the same account or none)
  share one rendering. What each subscriber receives is unchanged.
- **Membership filters can use an index (#325).** `tags ?= "x"`, `members ?= @request.auth.id`,
  `members.id ?= "x"` and back-relation expands read every row's list. They now ask first whether
  the list contains the value, which a `USING gin` index on the field answers. Add the index to
  the collection to benefit; results are unchanged.
- **Truncates and cascades that need nothing done record by record are one statement
  (#237).** Truncating a collection deleted its records one by one, each with its own
  statements and its full record kept in memory until the commit, and so did the cascade to
  the records of a deleted parent. When no hook sees the deletes of a collection's records and
  no relation refers to it, its records now go by one `DELETE` (an auth collection's sign-in
  data by one statement per table), only their ids are kept, and a truncated collection with
  no file field has its files' folder removed at once rather than per record. Each deleted
  record still sends its realtime event. Collections with delete hooks or relations to them
  are deleted record by record, as before.

- **An update converts the row as it was once, in the realtime trigger (#310).** The trigger that
  writes realtime events converted the old row to JSON twice to tell a secret-only update, and
  once per column when it listed the changed columns for `record.updated` automations. It does it
  once (migration 28).
- **The command center reads the logs once per installation (#236).** `GET
  /api/projects/overview` scanned the last 24 hours of logs three times per project (the totals
  and latency, the requests per minute, the requests per hour). One pass now gives the same
  figures, so a busy fleet is less likely to pass the overview's 4 s limit and show a healthy
  project as degraded.
- **A write keeps the cached list totals of the other collections (#236).** A list's total
  was counted again after any write to any collection, so a busy collection (sessions, events)
  had every other list count all its rows on each request. Each collection now has its own
  generation, and a total is dropped by the writes to the collections it reads: its own, and
  those its rule and filter join. Changes that don't say where (SQL run by a hook or the SQL
  console, truncates, imports, restores, collection changes) still drop them all. Instances
  before this one keep dropping every total on any write.

- **A warning when the SQL console's role can be switched back (#217).** With
  `server.sql_console_role` set, `server.sql_console_writes` on and no `server.sql_console_url`,
  a script run in the console can undo the role with `RESET ROLE` or `set_config('role', ...)`.
  That was documented as a guard against mistakes; slonbase now also says so at startup and in
  the dashboard's configuration warnings, and points to `--sql-console-url` (a login of its own),
  which a statement can't leave. The docs also say that, with only a login set, a collections
  import's new view queries are not checked against a role.

- **PostgreSQL 15 or newer is required.** PostgreSQL 14, deprecated in 2.7.4, is now refused at
  start: slonbase does not start against a 14 server. It keeps answering "Starting", logs
  "PostgreSQL 14.x is not supported (15 or newer is required)" at every try, says what to do in an
  error line, and starts by itself once the server is upgraded. CI no longer tests on it. Upgrade
  the server before upgrading slonbase (`pg_upgrade`, or a dump and restore into a new server);
  versions 2.7.x keep working with 14. The installer, the dashboard, the site and the guides say
  15+ now.
- **A statement ends after 30 seconds by default (#220).** `database.statement_timeout` was `0`
  (no limit), so a client's heavy filter (two `@collection` lookups without conditions of their
  own, on large tables) could hold a pooled connection, and the database's CPU, until it ended.
  It is now `30`. Migrations (JavaScript ones too), schema changes (index builds, also those a
  hook makes in `$app.runInTransaction`, whose other statements stay bounded), imports of a
  schema or of PocketBase data, backups, restores, emptying a collection and the hourly cleanups
  are exempt. A request whose statement is ended is answered `503` ("The database took too long
  to answer this request.") and logged as a warning, not as an internal error. A wait for a lock
  counts toward the limit. Set it to `0` to keep no limit, or higher if a view of yours reads for
  longer. Behind PgBouncer, which drops the startup option that carries it, set it on the role;
  slonbase warns at startup when the database doesn't apply it. The startup warning about a
  timeout of `0` named milliseconds; it is in seconds (#305).
- **The installer installs a local package file without its recommended packages on Debian and
  Ubuntu.** A `.deb` given with `SLONBASE_PACKAGE` brought in the packages it recommends, so on
  Ubuntu 22.04 PostgreSQL 14; the installer installs PostgreSQL itself, when it is wanted.

### Fixed

- **History records what made a verification, a password reset, an email change, a provider
  sign-in or a one-time password sign-in.** These changes to an account were made outside the
  path every other record write takes, so a change an automation's request made through them
  carried neither its chain nor who asked for it. They now begin their transaction as other
  writes do; what they changed, the cached totals and the realtime readers are told as before.
- **A truncate that hooks see record by record keeps its memory bounded (#354).** The deleted
  records the after-success hooks receive go to a temporary file past 1 MiB, and records no hook
  reads aren't kept. Still one transaction; the hooks get the same records, once, after the
  commit.
- **A delete of one record that cascades to many keeps its memory bounded (#423).** The records
  the cascade deletes or changes, which the after-success hooks receive, go to a temporary file in
  the backups directory past 1 MiB, as for a truncate (#354), and are read back for the hooks after
  the commit, once and in order. A disk that can't take the file now fails the delete with a 500
  before it commits. The rows whose reference the delete clears are read as the database returns
  them, not all at once (a truncate gains this too). The ids of the records walked are still
  held. The bound is per delete, not per transaction: a batch holds up to 1 MiB for each such
  delete until it commits. With an after-error hook for updates or deletes registered, the changes
  are still held in memory.
- **A record write whose commit gets no answer keeps its files (#417).** When the connection
  failed after the server had received COMMIT, a create, update, delete or truncate through the
  REST API, or the Rust API's `save_record` and `delete_record`, was treated as failed and removed
  the files it had stored, although it may have committed, leaving the record pointing at files
  that were gone. Like batches and JavaScript transactions, such a write now removes nothing, runs
  no hooks, and answers that whether it was committed is not known. The files an update replaced
  and those of the records a write deleted stay too, as they do for a batch: if the write did
  commit, they remain as orphans.
  A commit that is answered with an error that ends the session (a connection exception, such
  as the one a pooler sends when it loses its backend, a server shutdown, or any fatal error) now
  counts as not known too, for batches and JavaScript transactions as well: only a refusal the
  server answers with (a deferred constraint, say) is a failure that is known.
- **A collection import runs the validate hook (#334).** `onCollectionValidate` now runs for each
  collection an import (`PUT /api/collections/import`, `import-pocketbase`,
  `$app.importCollections`, `$app.save(collection)` in a hook or route) creates or updates, after
  that collection's `onCollectionCreate`/`onCollectionUpdate`. A handler that throws fails the
  import, and changes it makes to `e.collection` are ignored. Unlike for a single change, the
  handler sees the definition as submitted, merged over the stored collection, before the import
  validates it: a view's fields aren't inferred yet and new fields have no ids.
- **A failed collection import reaches the after-error hooks (#334).** When an import fails, the
  `onCollectionAfter{Create,Update,Delete}Error` hooks now run, with the import's error (not one
  about the collection), for the collections it got to: those whose definitions were read before
  the failure, and all it was to create, update or delete when it fails after its hooks ran (in
  the database, say). A failure before the first definition is read reports nothing. This includes
  the views `import-pocketbase` skips with a warning.
- **A truncate no longer waits for its own database connection.** It kept its connection while
  the files of the records it deleted were removed, which takes connections of its own, so on a
  small pool (one connection, say) it stalled until the pool timeout and left the files behind.
  It now gives its connection back first.
- **A write that uploads files no longer holds a database connection while they transfer
  (#326).** A create or update with files, batches included, opened its transaction and took the
  record's file lock before it stored the files one by one, so slow uploads to S3 could take the
  whole pool. The files are now stored first, a few at a time, and the connection is taken only
  for the write. An update the update rule refuses, or a request with an invalid body, still
  stores nothing; a write that fails inside its transaction (a relation that isn't there, a hook
  that refuses it, a batch that is rolled back) now uploads its files and then deletes them,
  where it uploaded nothing before. A batch's uploads count toward its time limit. If the files
  can't be stored first, the write stores them inside its transaction, as before, and fails there
  if they still can't be, so its after-error hooks run.
- **`HEAD` requests count against rate limits (#391).** A `HEAD` of a list, a record, a file or
  a collection's auth methods now counts against the `list`, `view`, `file` and
  `listAuthMethods` rules, as its `GET` does, and a rule written for `GET /path` applies to its
  `HEAD`. The dashboard's rule tester takes `HEAD` too.
- **The installer retries package downloads that fail (#392).** A mirror that answered with a 404
  or was briefly unreachable stopped `install.sh`. It now tries the download twice more, with the
  package lists refreshed in between; other package manager errors still stop it at once.
- **Removing a rate-limit rule or a login-screen link in the dashboard keeps the other rows'
  errors on their rows (#393).** After a save refused for a rule or a link, removing one above
  it moved the rows up but not their errors, so another row was marked. The removed row's
  errors now go with it.
- **Removing or moving an automation's step in the dashboard keeps the steps' errors on their
  steps (#407).** The errors of a refused save or check are kept by a step's place, and removing
  a step above one left them where they were, on another step, until the automation was checked
  again. They now move with their steps, and a removed step's errors go with it.
- **Each field of a rate-limit rule shows its own error in the dashboard (#408).** Only a
  rule's label was marked; an error on its audience, its number of requests or its seconds
  showed only in the notice, without saying which rule. Each field now shows its error under it.
- **A collection can't be named after an index (#395).** Tables and indexes share one namespace
  in PostgreSQL, but a new or renamed collection was only checked against the other collections
  and exclude constraints, so naming it after another collection's index passed validation and
  failed in the database. It is now refused on `name`, also in an import or a migration.
- **An import without realtime events no longer leaves other instances' totals stale (#411).**
  Records imported with `realtime` off record no event, so the other instances kept serving
  cached list totals of the collection without them until those expired. The importing
  instance now tells them to drop the collection's totals.
- **A restore makes views after the views they read (#394).** It dropped and made view
  collections in the order they were created, so a view whose query was changed to read a later
  view, or a view read by a later one, stopped the restore. Each view is now made after the
  views it reads and dropped before them. A backup with a view that can't be made is refused
  with that view's error, and nothing is changed.
- **Nor after an index or sequence PostgreSQL made for another collection (#409).** PostgreSQL
  names a table's primary key index `<table>_pkey` and the sequence of its `_seq` column
  `<table>__seq_seq` (shortened to 63 bytes for a long name), so a collection named
  `posts_pkey` beside `posts` passed validation and failed in the database. Such a name is now
  refused on `name`.
- **A burst of sign-ups no longer takes every database connection (#327).** A write that sets a
  password held its connection while it waited for a CPU to hash it. Such writes, batches
  included, now hold at most half of the pool; the others wait without a connection. A write
  to a collection with a password field whose `onRecordCreate` or `onRecordUpdate` hook (or, in
  a batch or an upsert, request hook) could set one counts as such a write.
- **The dashboard's logs page no longer counts every matching log on each load (#328).** It asked
  for a total only to decide whether to show "Load more", which took longer as the logs grew.
  When the matching logs fill the last page exactly, "Load more" loads nothing once more before
  it goes away.
- **A non-ASCII space in an index definition no longer drops the request (#321).** A collection
  index with a multi-byte whitespace character such as U+00A0 (common in text copied from web
  pages) before its `WHERE` panicked while the condition was located, and the client saw a reset
  connection. The index is now parsed, with the space read as whitespace.
- **A hook transaction that times out in a nested save answers the timeout (#303).** When a
  model hook's own `$app.save` inside `$app.runInTransaction` ran out of `hooks.db_wait_seconds`
  before the outer save did, the outer save failed on the transaction the timeout had just ended,
  and the call answered a generic 500 instead of the error that names `hooks.db_wait_seconds`.
  A call that fails after a timeout ended its transaction now answers that timeout.

- **`onSettingsReload` runs once for each change (#320).** The instance that saved the
  settings ran the hooks twice, the second time on hearing its own notice, and every instance
  ran them again each minute when it read the settings anew. They now run when the settings
  differ from the ones held, and after a save through the instance. After a restore, the other
  instances run them too.
- **A hook transaction that timed out behind PgBouncer is ended through the direct connection
  (#301).** When a `$app.runInTransaction` passed `hooks.db_wait_seconds`, its session was ended
  from a new connection to `database.url`. Behind a full pooler, often the reason the transaction
  waited, that connection waited too, so the call reported the rollback as not confirmed and the
  session kept its locks. With `database.listen_url` set (as the PgBouncer setup advises), the
  session is ended through it, or through `database.url` when its role may not end it. A
  `listen_url` that isn't a usable URL now stops the start with an error, where the listener
  only logged it and retried.
- **A file token sent under a percent-encoded key is kept out of the request log (#323).**
  `?%74oken=...` was served like `?token=...`, and logged with the token in clear.
- **A project restart that takes longer than 30 seconds goes on starting (#304).** The restart
  waited for the new app's start for 30 seconds and then dropped it, so a project whose start was
  slow (a long migration, a database that answered late) stayed "starting" (503) until the next
  restart. The start now runs in a task of its own and goes on after the wait (the project
  answers 503 until it is ready), and is stopped if the project is restarted again or deleted
  first. The old app's idle connections are also closed once the new one takes over.
- **A realtime subscription gets no event from before it was made (#355).** Events are
  delivered shortly after the commit, so a topic added in between received the earlier write.
  A new topic now gets what commits after it was subscribed, as in PocketBase; topics the
  client already had are unaffected.
- **What a backup or restore cut short by a crash left behind is removed (#322).** A killed
  process left its scratch folder, with a full copy of the data, in the backups directory for
  good. Such folders, and the files a restore staged beside the storage directory, are now
  removed at startup and before the next backup or restore.
- **A record made again with the id of one just deleted keeps its files (#300).** The files of a
  deleted record are removed after the delete commits, except the ones a record there by then
  names. A create with the same id that stored its upload before that read and committed after it
  lost the upload. A write that stores files now holds a lock on the record until it commits (a
  create with uploads always runs in a transaction for it), and the removal takes it before it
  reads what to keep.

- **The installer no longer leaves PostgreSQL 14 installed.** On a system whose PostgreSQL package
  is older than 15 (Ubuntu 22.04 gives 14), `install.sh` installed it and then stopped at its
  version check. It now looks up the version first, and stops before installing anything, with
  the same advice (PostgreSQL's own repository, or `SLONBASE_DATABASE_URL`). The `.deb` and
  `.rpm` now recommend PostgreSQL 15 or newer, so `apt install slonbase` on Ubuntu 22.04 no longer
  pulls in 14.
- **`$app.runInTransaction` in a hook runs `fn` in one transaction.** It only called `fn`, so
  each save committed on its own and an error after the first left it saved. Now the writes
  commit together, or roll back when `fn` throws. The model hooks of a save in it run their
  database calls in the same transaction, so a hook that saves a row the transaction holds no
  longer waits for it forever. Only half of the API's database connections run such
  transactions at once, `hooks.db_wait_seconds` bounds each call in one (the transaction is
  rolled back past it), and a save that fails and is caught leaves no row, file, collection or
  settings change behind. Settings are saved as the settings API does, a `TRUNCATE` drops the
  cached list totals at commit, and a password or token is read from the record as the
  transaction has it. An `async` function is refused with a `TypeError` before it runs (a plain function that
  returns a promise is rolled back after it ran, in the call that owns the transaction; in a
  nested call it throws, and the outer function may catch it). The commit is bound by
  `hooks.db_wait_seconds` too (the point where ending starts, not the longest the call can take),
  and ended with the call when it waits for a lock; a commit that was cut short once sent,
  or whose connection failed, is reported as not known, and no file is removed then (nor when the
  outcome of a rollback is unconfirmed after COMMIT was sent). A file is
  only removed when no committed row may refer to it: a record deleted and made again in the
  call, or a collection made again with the same id, keeps the files of its last version.
  Saving a collection in it runs no collection hooks, and fails if the collections were changed
  elsewhere since it started (checked under the lock that serializes collection changes).
  Settings saved in a migration or in such a transaction are checked as the settings API checks
  them: the logo, favicon and background must name assets that exist.
  **Upgrading:** a migration that sets one of them to a missing asset id now fails, where it was
  stored before; correct the id (or upload the asset first) before the migration runs.
  `$app.db()` in a migration or in `runInTransaction` now refuses `BEGIN`, `COMMIT`, `ROLLBACK`,
  `SAVEPOINT`, `RELEASE` and `PREPARE TRANSACTION` (it would end the migration's own transaction).
  It is documented in the extending guide, with what it guarantees.
- **Connecting a project to a database on PostgreSQL 14 says why it can't.** The dashboard
  answered "Something went wrong" (a server error); it now answers that the URL's server, with
  its version, is not supported (15 or newer is required), before anything is started for it.
- **Dashboard dialogs (#309).** Closing a confirmation opened over another dialog no longer lets
  the page behind it scroll, and Escape closes only the dialog on top (it closed both); confirming
  plays the dialog's exit animation instead of removing it at once; a copy button whose clipboard access the browser refuses (plain `http`, or permission
  denied) says so instead of showing "Copied"; each open dialog is labelled by its own title for
  screen readers (two open ones shared one id); and a menu or popover closed by an outside click
  runs its latest handler, not the one of an earlier render.
- **Request limits and maintenance mode (#307).** A record update with uploads (`PATCH`, multipart)
  now waits its turn among the heavy writes, as a create always did. A batch is held to its own
  limit, `batch.maxBodySize`, and no longer cut off at `security.maxUploadMb` when that is smaller.
  During maintenance, a superuser's API key gets through as a sign-in does, the superusers
  collection is recognised by a percent-encoded name too, and a superuser's credentials are checked
  once per request instead of twice. A `413` for a request that is too large and the maintenance
  `503` are now logged with their error message, like other refusals.
- **Projects and the fleet overview answer `401` without credentials (#308).** They answered `403`,
  unlike every other endpoint that needs a superuser. A viewer is also recognised by the stored
  role when a request's role wasn't resolved on the way in, so what a viewer isn't shown stays
  hidden.
- **Deleting a record no longer fails on a minimum that the same delete resolves (#253).** A relation with
  a minimum (`required` or `minSelect`) blocked the delete when it would be left short, even if
  another cascade of that delete removed the referring record anyway, so the result depended on
  the order of the collections (sibling cascades, a record two levels down that an ancestor
  requires, and two records that need each other). The minimums are now judged against what
  remains once the cascades have removed their records, so such deletes go through. A record that
  the delete does not remove still keeps its minimum, and the delete is refused; one that another
  request moves out of the cascade during the delete is judged by what it refers to by then. The
  records that go are not touched before their delete hooks run, so a hook may still save its
  record: such a record keeps its references until it goes (its hook sees them unchanged), and
  realtime sends its delete without an update first. Hooks run in the same order as before.

### Security

- **Access rules and account recovery (GHSA-r642-rwxx-37wj).** The fixes below, up to the
  dependency update, belong to one advisory. Read them before upgrading: several change behavior.
- **Another spelling of a field name no longer writes the field.** A body key such as `Role` or
  `Verified` set the field while rules and the other checks looked for `role` and `verified`, so
  a user could mark themselves verified, change their email or password outside those flows, or
  write a hidden field. Keys now name fields exactly, as in PocketBase. A client, hook or
  automation that relied on the case not mattering has to spell field names as they are.
- **`@request.body` in create and update rules covers modifier keys and uploads.**
  A rule saw the body as the client sent it, so `@request.body.role:isset = false` did not stop
  `role:autogenerate`, `credits+`, `roles+` or a file sent for the field, and
  `@request.body.price <= 100` let the string `" 1000"` through. Rules now see every field the
  body or an upload sets in the form it will be stored in, also in batch requests, and request
  hooks see `field:autogenerate` already resolved. A rule that relied on the old behavior now
  refuses such a write.
- **App users can't write hidden fields.** A create or update stored what
  a caller other than a superuser sent for a hidden field, although they can't read it. It is now
  ignored, in single and batch requests, uploads and OAuth2 `createData` included. An auth record's
  `password` stays writable, and hooks still set hidden fields. A client that relied on writing one
  has to go through a hook or a superuser.
- **`@request.context` says what a rule is checked for.** It was always
  `"default"`, so a rule such as `@request.context != "realtime"` or `!= "oauth2"` never refused
  anything. It is now `expand`, `realtime`, `protectedFile`, `batch`, `oauth2`, `otp` or
  `password` where those apply, as in PocketBase, and hooks find it in `requestInfo().context` (in
  Rust, `RequestInfo::context`, a new public field: build the struct with `RequestInfo::new`).
  Review rules that use it: they now take effect.
- **Linked OAuth2 accounts don't survive an account's recovery.** Someone who
  signed up with another person's email could link their own provider account to the record, and
  still sign in with it after the owner took the account over. As in PocketBase, marking a record
  verified (by password reset, email verification, one-time password, email change, an OAuth2
  sign-in with the same email, or a superuser or manager) now removes the accounts linked while it
  was unverified and, if there were any, signs the record out everywhere. An OAuth2 sign-in keeps
  its own link. Users link other providers again after verifying.
- **A password or session from before an account was verified no longer survives a
  one-time-password sign-in.** Someone who signed up with another person's email kept a working
  password after the owner signed in with a one-time password. Such a sign-in now signs the record
  out everywhere, and replaces the password unless MFA applies to every record (enabled, with no
  rule) or the password was that sign-in's first factor. Verifying by email link replaces it when password sign-in is off. Superusers are
  unaffected. Users who signed up with a password and first signed in with a one-time password set
  a new one through a password reset.
- **A sign-in request opened before a recovery can't link an account afterwards.** An OAuth2
  sign-in made with a session checks it again, with the record locked, before linking the provider.
- **`lettre` updated to 0.11.26**, which fixes RUSTSEC-2026-0665 to -0669. The ones that reach
  slonbase's email (the message builder and the SMTP transport): line breaks in SMTP command
  arguments could inject SMTP commands, CR and LF in custom header names could inject headers, and
  converting line endings took quadratic time. The other two (`FileTransport::read`, and MIME
  boundaries on wasm32) are in parts slonbase doesn't build. The dependency audit in CI flags them.
- **2.5 and 2.4 are no longer supported.** Their end of support is brought forward to December 12,
  2026: they don't get the fixes above, and the apt and dnf repositories stop carrying their
  packages. Upgrade to 2.6.3 or later.

## [2.7.5] - 2026-12-12

**Security fixes for access rules and account recovery.** This release fixes
GHSA-r642-rwxx-37wj. Several of the fixes change behavior: read them before upgrading.

### Security

- **Access rules and account recovery (GHSA-r642-rwxx-37wj).** The fixes below, up to the
  dependency update, belong to one advisory. Read them before upgrading: several change behavior.
- **Another spelling of a field name no longer writes the field.** A body key such as `Role` or
  `Verified` set the field while rules and the other checks looked for `role` and `verified`, so
  a user could mark themselves verified, change their email or password outside those flows, or
  write a hidden field. Keys now name fields exactly, as in PocketBase. A client, hook or
  automation that relied on the case not mattering has to spell field names as they are.
- **`@request.body` in create and update rules covers modifier keys and uploads.**
  A rule saw the body as the client sent it, so `@request.body.role:isset = false` did not stop
  `role:autogenerate`, `credits+`, `roles+` or a file sent for the field, and
  `@request.body.price <= 100` let the string `" 1000"` through. Rules now see every field the
  body or an upload sets in the form it will be stored in, also in batch requests, and request
  hooks see `field:autogenerate` already resolved. A rule that relied on the old behavior now
  refuses such a write.
- **App users can't write hidden fields.** A create or update stored what
  a caller other than a superuser sent for a hidden field, although they can't read it. It is now
  ignored, in single and batch requests, uploads and OAuth2 `createData` included. An auth record's
  `password` stays writable, and hooks still set hidden fields. A client that relied on writing one
  has to go through a hook or a superuser.
- **`@request.context` says what a rule is checked for.** It was always
  `"default"`, so a rule such as `@request.context != "realtime"` or `!= "oauth2"` never refused
  anything. It is now `expand`, `realtime`, `protectedFile`, `batch`, `oauth2`, `otp` or
  `password` where those apply, as in PocketBase, and hooks find it in `requestInfo().context` (in
  Rust, `RequestInfo::context`, a new public field: build the struct with `RequestInfo::new`).
  Review rules that use it: they now take effect.
- **Linked OAuth2 accounts don't survive an account's recovery.** Someone who
  signed up with another person's email could link their own provider account to the record, and
  still sign in with it after the owner took the account over. As in PocketBase, marking a record
  verified (by password reset, email verification, one-time password, email change, an OAuth2
  sign-in with the same email, or a superuser or manager) now removes the accounts linked while it
  was unverified and, if there were any, signs the record out everywhere. An OAuth2 sign-in keeps
  its own link. Users link other providers again after verifying.
- **A password or session from before an account was verified no longer survives a
  one-time-password sign-in.** Someone who signed up with another person's email kept a working
  password after the owner signed in with a one-time password. Such a sign-in now signs the record
  out everywhere, and replaces the password unless MFA applies to every record (enabled, with no
  rule) or the password was that sign-in's first factor. Verifying by email link replaces it when password sign-in is off. Superusers are
  unaffected. Users who signed up with a password and first signed in with a one-time password set
  a new one through a password reset.
- **A sign-in request opened before a recovery can't link an account afterwards.** An OAuth2
  sign-in made with a session checks it again, with the record locked, before linking the provider.
- **`lettre` updated to 0.11.26**, which fixes RUSTSEC-2026-0665 to -0669. The ones that reach
  slonbase's email (the message builder and the SMTP transport): line breaks in SMTP command
  arguments could inject SMTP commands, CR and LF in custom header names could inject headers, and
  converting line endings took quadratic time. The other two (`FileTransport::read`, and MIME
  boundaries on wasm32) are in parts slonbase doesn't build. The dependency audit in CI flags them.

## [2.7.4] - 2026-12-08

**Security fixes, and PostgreSQL 14 deprecated.** Answers that carry a new secret are never compressed, long Argon2id passwords are brought up to the configured cost, and HSTS covers the dashboard as well as the API. PostgreSQL 14 is deprecated: this release still runs on it and logs a warning, and 2.8.0 will refuse it. The installer leaves PostgreSQL out on Fedora and RHEL when given a database, and a new `config.toml` keeps the folders the setup ran with.

### Security

- **`serde_json` updated to 1.0.157**, which fixes RUSTSEC-2026-0649: deserializing a `RawValue` from
  a map skipped JSON validation. The dependency audit in CI flags it.
- **The configuration warnings check the OAuth2 providers of `_superusers` too.** An OpenID Connect
  provider without `extra.jwksURL`, or with a plain `http://` URL, was reported for every auth
  collection except the superusers, which were skipped altogether. Their rules stay fixed, so the
  open-rule checks still skip them.
- **Argon2id hashes of long passwords are brought up to the configured cost.** After a correct
  sign-in a hash is rewritten when it is bcrypt, or Argon2id with less memory or fewer passes than
  the setting, but a password over 71 bytes was skipped in both cases. The cut-off is only needed
  for bcrypt, which reads 72 bytes, so it now applies to bcrypt hashes alone. The docs say that
  bcrypt hashes of such passwords stay bcrypt until the password is changed.
- **The answers that carry a new secret are never compressed.** `POST /api/team/keys` returns the
  new key's secret, and saving a cron job or an automation (`/api/crons`, `/api/automations`)
  returns the signing secret of its failure webhook. A long `allowedIPs` list or statement made
  such an answer large enough to be gzipped, which the API reference says never happens to answers
  that carry a secret.

### Deprecated

- **PostgreSQL 14 is deprecated.** It reached end of life in November 2026. 2.7.x still starts
  on it and logs a warning when it connects. slonbase 2.8.0 will refuse to start with it:
  upgrade the server to PostgreSQL 15 or newer first, with `pg_upgrade` or a dump and restore.

### Changed

- **A subcommand's `--help` puts the server options under their own heading.** What the command
  itself takes comes first (`slonbase project create --help`), then "Server options".

### Fixed

- **Health lists the trusted-proxy warning once.** With `trustedProxy.headers` set and no
  `trustedProxy.peers`, the Health page showed the same warning twice, under two titles. It now
  shows the one that `GET /api/settings/warnings` lists.
- **The installer no longer installs PostgreSQL on Fedora and RHEL when you give it a database.**
  With `SLONBASE_DATABASE_URL` set, `site/install.sh` now installs the package without weak
  dependencies, so the `.rpm`'s recommended `postgresql-server` stays out, as the `.deb`'s
  `postgresql` already did.
- The error for a started-with-encrypted-settings-and-no-key now reads "the token signing secret
  is encrypted" (it said "are").
- `serve` logs "slonbase listening" after the first attempt to reach the database, whether that
  succeeded or not, instead of right after binding. A missing or wrong encryption key is found
  by that attempt, so a server that exits with that error no longer logs it; with a database
  that is down, though, the line can still come before the key check (the key error then
  follows once the database answers). With a database that doesn't answer, the line can come up
  to the connect timeout (10 seconds) later; `/api/health` answers from the start.
- `site/install.sh` checked `SLONBASE_DB_USER` and `SLONBASE_DB_NAME` twice, accepting capital
  letters the first time and refusing them the second. It checks once, for `a-z`, `0-9` and `_`.
- `scripts/fleet-test/run.sh` reads the database port from `FLEET_ADMIN_URL`, so it works with
  PostgreSQL in Docker on another host port.
- The package repositories' workflow also runs when `CHANGELOG.md` or `Cargo.toml` change (the
  docs build reads them), and its `/packages/` page links to the installation guide.
- The site checks also cover `/docs/` and `/docs/api/`. That found three problems on those pages,
  fixed here: docs buttons 42 px high (44 px now), low contrast of the "New in" label, and long
  code in table cells that couldn't wrap on a phone.
- **`security.hsts` also applies to the dashboard.** With the setting on and an `https://`
  application URL, `Strict-Transport-Security` was added to the answers of `/api/` only, so `/`
  and the dashboard under `/_/` had none. It is now on the dashboard and the site as well as the
  API. The configuration guide says what the header contains
  (`max-age=31536000; includeSubDomains`) and that it needs an `https://` application URL. A
  project served under a path of the main host (`/p/<name>/`) doesn't send it.
- **A new `config.toml` keeps the folders the setup ran with.** The packaged service passes
  its folders (`/var/lib/slonbase/...`) as flags, but the file the setup wrote held relative
  `slonbase_data/...` paths, so `slonbase --config /etc/slonbase/config.toml migrate` or
  `project delete`, run by hand, acted on other folders than the service. The setup now writes
  the storage, backups, hooks, migrations and projects folders a flag or an environment variable
  gave it, as absolute paths (a folder nobody gave stays the relative default), and fills in the
  ones a `config.toml` that exists already doesn't set (what it sets stays). A file written by an
  earlier version is not changed: pass the flags, or edit it.

## [2.7.3] - 2026-12-07

**Post-quantum TLS, backups only you can decrypt, and a broad round of security fixes.** Connections out use hybrid post-quantum key exchange, backups can be encrypted for an offline key, and Argon2id passwords are available, all under a new `[security]` section. API keys can no longer restore backups, run SQL or change members and the mail, proxy and backup settings, the SQL console can run on a login of its own, the `_superusers` rules are locked, and sealed secrets are bound to their field. Hooks, uploads, templates, realtime and the installer gain limits and checks. Read Upgrading first: with a long encryption key, stop every instance before starting this version.

<!-- release-type: full -->

### Added

- **Post-quantum TLS for slonbase's connections out.** The connections to PostgreSQL, SMTP, S3,
  OAuth2 providers and webhooks offer the hybrid X25519MLKEM768 key exchange first (X25519 with
  ML-KEM-768), so a recording of them can't be decrypted later by a quantum computer. Servers
  without it connect as before, with no extra round trip. The new `[security]` section chooses:
  `tls_key_exchange = "hybrid"` (the default), `"pq_required"` or `"classical"`, and
  `profile = "balanced"` (the default) or `"hardened"`, which requires post-quantum key exchange
  (and then TLS to a database or SMTP server on another machine: `sslmode=prefer` is taken as
  `require`, and STARTTLS is required). The Health page shows what slonbase's own connection to
  the database negotiates (PostgreSQL 18 with OpenSSL 3.5 offers it), and warns when a database
  on another machine is reached without TLS. TLS now uses aws-lc-rs instead of ring: throughput is unchanged, and the binary is
  about 2.5 MB larger.
- **Backups only an offline key can decrypt.** `slonbase backup keygen` writes an identity file
  and prints a recipient; with `backups.recipient` (`SLONBASE_BACKUPS_RECIPIENT`) set, new backups
  are encrypted for it with X25519 combined with ML-KEM-768, so the stored backups can't be read
  without the identity, by the server or whoever takes it over, nor by a quantum computer later,
  as long as the identity stays off the server. Restoring asks for the identity file in the
  dashboard (used once, never stored), takes `{"identity"}` in
  `POST /api/backups/{key}/restore`, and `slonbase decrypt-backup --identity` decrypts one
  offline: if the server may no longer be trusted, decrypt offline rather than give it the
  identity. A backup's archive is still plain on the server's disk while it is made, and a
  restore's while it is applied. `security.require_backup_encryption` (on with the hardened profile) refuses to write
  an unencrypted backup. Passphrase-encrypted backups now derive their key with Argon2id instead
  of PBKDF2; older backups still restore, and an encrypted backup takes no longer to make.
  A backup header's Argon2id cost is capped (256 MiB, 8 passes, 4 lanes, 1 GiB-passes in all) and
  one key derivation runs at a time, so a crafted upload can't exhaust memory. The restore body,
  which may hold the identity, is never shown to `routerUse` hooks.

- **Argon2id passwords, opt-in.** `security.password_hash = "argon2id"` (`--password-hash`,
  `SLONBASE_PASSWORD_HASH`; on with the hardened profile) writes new passwords as `$argon2id$`
  hashes (OWASP's 19 MiB, 2 passes, 1 lane; `argon2_memory_mib`, `argon2_iterations` and
  `argon2_parallelism` tune it), which are far slower to guess on GPUs than bcrypt. Both formats
  are always verified, PocketBase's bcrypt hashes keep working, and an account's bcrypt hash is
  rewritten as Argon2id in the background after its owner signs in (no one is signed out). One
  verification per CPU runs at a time, so a burst of sign-ins can't exhaust memory. One-time
  codes stay on bcrypt. The default is unchanged (bcrypt, so nothing costs more unless you ask),
  and a PocketBase or an older slonbase can't verify `$argon2id$` hashes: see
  [password hashes](docs/security.md#password-hashes) before turning it on.

### Security

- **An API key, an owner's too, can't open a way in outside its limits (Refs #250).** A key may
  expire and be limited to some addresses, but an owner's key could still restore a backup (the
  whole installation, its accounts and keys included), add a backup file to restore, change a
  member's role, run SQL (the SQL console, a view's query, an SQL job or an automation's SQL
  step: they read the signing secret and the password hashes), and change the application URL (the links in password-reset mails), the proxy headers, the
  addresses superusers may sign in from, or where backups are kept. These are now refused for any
  key, in the guard (the paths) and in the settings handler (the fields), with a test for each.
  Anything that used a key for them has to use a signed-in owner instead. The table of what a key
  may do on each route (`KEY_POLICY`) records the decisions.

- **The `_superusers` rules stay superusers-only for every caller (#251).** The collection's API
  rules can no longer be set to anything but null (a rule such as `createRule = ""` would let
  guests create superuser accounts), and rules an earlier version let be set are ignored on
  load, so installations that had them are closed on upgrade. The same goes for the collection's
  `manageRule` (it would let a request change other superusers' email and password), and for the
  create and update rules of `_externalAuths`, which would let a request link its own provider
  account to any record. The sign-in rule (`authRule`) stays configurable. A collection snapshot
  imported through the API that carries open rules for these collections now fails with a 400,
  and a pending migration that does the same fails at startup (the app stays starting, with the
  error as its status, and retries); either has to be edited; the stored values stay until the collection is next saved, which does not
  matter at runtime. The rules page shows `_superusers` as superusers-only.

- **The SQL console can run on a login of its own (#217).** `server.sql_console_url`
  (`--sql-console-url`, `SLONBASE_SQL_CONSOLE_URL`) is a connection URL for a PostgreSQL login
  with only the privileges the console should have. The console's statements and the checks of a
  view's query (`dry-run-view`, creating or changing a view) run on connections of that login,
  which a statement can't leave: `RESET ROLE` and `set_config('role', ...)` undo `SET ROLE`, not a
  login. `sql_console_role` stays, and is still what a collections import checks its new view
  queries with; the docs say which of the two guards against mistakes and which against an
  owner. A hosted project never uses the main installation's login (its console follows
  `sql_console_role`), and a malformed URL stops startup instead of retrying.

- **Hardening of four smaller things (#230).** An SVG upload is checked by element name, so
  `<svg:script>`, an `<set>` followed by a tab or a newline, and `data:image/svg+xml` inside it are
  refused; the hook file natives (`$os.readFile`, the template reader) open a file once and read at
  most the limit; the placeholders of a mail template (`{APP_LOGO}`, `{APP_URL}` and the others) are
  filled in the template and the layout, never in what the data brought, and `{APP_URL}` is
  escaped.
- **The workflows take their inputs through the environment (#238).** `soak.yml` and
  `package.yml` no longer put `${{ inputs.* }}` in a shell script (the minutes and the version are
  checked), the CLA workflow's permissions are the job's rather than the file's, and its
  allowlist no longer matches every account that starts with `bot`.
- **A null email is an email change (#224).** On an auth collection whose email is optional,
  `PATCH` with `{"email": null}` cleared the email without the check that guards changing it and
  without rotating the token key. A null, or anything that isn't a string, now counts as a change.
- **Asking for a sign-in code twice doesn't tell known emails from unknown (#225).** A known
  email got the first code's id back when asked again within `security.authEmailInterval`, an
  unknown one a fresh id each time. Unknown emails are throttled the same way now, and so is a
  record that already has the most codes active (it used to hand back the last id then).
- **An upsert in a batch doesn't say whether an id exists (#226).** `PUT` in `POST /api/batch`
  updates an existing record only if the caller may update it, as a record they may not update
  looks like one that isn't there.
- **S3 requests don't go through a proxy from the environment (#227).** `HTTP_PROXY` and
  `HTTPS_PROXY` made the proxy resolve the host, past the check that keeps S3 endpoints off
  private and metadata addresses. S3 connections are direct now, as webhooks already are. When
  **Upgrading:** when the server's only way out is an egress proxy, allow the S3 endpoint
  through the firewall first; storage and backups to S3 do not connect otherwise.
- **`POST /api/realtime` is checked before it is forwarded (#228).** In a deployment of several
  instances, a request with an id that `connect` could not have made, or subscriptions that
  don't parse, is answered where it arrives instead of being written to the database and sent to
  the other instances; only `clientId` and `subscriptions` are forwarded, with the request's
  headers but not its cookies.
- **Connecting a project's database checks its owner first (#229).** For a database that already
  holds an installation, the superuser's role is read before anything is migrated or started
  there, so someone who isn't an owner changes nothing in it. This holds when the installation's
  settings are sealed by an encryption key, and settings that can't be read refuse the
  connection.
- **`expand` is bounded (#219).** One `expand` names at most 24 relations, and a request that
  would put more than 50,000 records in the answer (counting each copy, which a path back and
  forth between two collections multiplies at every step) is refused with a 400 instead of being
  built. Ids are de-duplicated with a set rather than a list scan. The copies a level would make
  are counted before any is made, so a refused `expand` costs its queries and not the copies.
  An event of a realtime subscription gets a far smaller budget (8 relations, 2,000 records),
  shared by all the topics of a client: one that asks for more by itself is sent its events
  without `expand` from then on (remembered on the client, so subscribing again doesn't undo
  it), and once a client's topics have used the budget for an event the rest of them go without,
  so one client can't slow the delivery for everyone else.
- **The installer's saved state can't be used against it (#223).** The role's generated password
  was kept in `/etc/slonbase/install.env`, in a folder the `slonbase` user owns, and read back by
  root on a rerun. It is now in `/var/lib/slonbase-install/` (root only, refused if it isn't), a
  symbolic link or a password that isn't hexadecimal stops the script, the `CREATE ROLE`
  statement is sent on `psql`'s standard input with the (hexadecimal) password, never on a command
  line, and the folder is removed once the script has created the first superuser, or on the next
  run once slonbase is configured (the final notes say so when setup is finished in the browser).
- **The console role is documented as a guard against mistakes (#217).** A statement on slonbase's
  own connection can still switch back with `RESET ROLE`; the configuration page now says so, as
  the security page did. Confining it for real needs a separate login for the console, which is
  not part of this release.
- **An API key can't make accounts that outlive it (#218).** An owner's key, which may expire
  and be limited to some addresses, could still impersonate a superuser (a token with neither
  limit) or write the superusers and their OAuth2 links. It is now refused both in the guard and
  where the write happens; reading is unchanged. The same goes for changing the definition of
  the superusers or the OAuth2 links, directly or by an import: an open `createRule` there would
  let anyone make an account, and OTP or OAuth2 there is another way to a token the key's limits
  don't follow. Nor can a key change the mail settings (`smtp`, the sender): a superuser's
  password reset needs no sign-in and goes out by mail, so a key that named the mail server could
  read the link and sign in as the superuser. That holds for a project's settings, changed from
  the main installation, too.
- **A batch request can't set what a proxy sets (#221).** A request in the body of
  `POST /api/batch` could replace a header of the outer request, or add `X-Forwarded-*`,
  `Forwarded`, `X-Real-IP` and the like, which rules and hooks read as
  `@request.headers.*`. Those are now ignored, however they are spelt (`x_forwarded_user` is
  the same key as `X-Forwarded-User`), and so are the headers an authenticating proxy adds
  (`Remote-User`, `X-Auth-Request-*`, and the like) and those of `trustedProxy.headers`; other
  headers still work.
- **Heavy writes wait after the guard, and a batch is read within its limit (#222).** A request
  refused for its credentials, address or rate no longer takes a turn for `POST /api/batch` or a
  multipart form. A batch that's off is refused before its body is read, `batch.max_body_size`
  holds for a body without a length, and a collection without file fields no longer holds an
  upload in memory before it is refused.
- **A client's filter joins at most two collections (#220).** Each `@collection` alias in a
  client's filter is another join, which on a collection anyone may list multiplies the rows to
  look at; the limit was six. Rules written by superusers keep six. `database.statement_timeout`
  stays 0 by default, so a long migration or a large delete isn't cut short on upgrade; the
  docs now recommend 30 to 60 seconds for a public API.

- **Sealed secrets belong to the place they were sealed for.** With an encryption key longer
  than 32 characters, a sealed value (the settings, the token signing secret, an OAuth2 client
  secret, a project's role password or database URL) is now written as `v3.…` and authenticates
  where it belongs: the param, the collection and provider, or the project and column. Someone
  with write access to the database but not the key can no longer copy a `v3.…` value over
  another field and have slonbase decrypt it there. Values written before (`v2.…`, and
  PocketBase's format for a key of exactly 32 characters) are read as before, in any context,
  and `slonbase rekey --to <key>` rewrites every value as `v3.…`: with the current key, if it is
  longer than 32 characters, to upgrade in place. A 32-character key keeps PocketBase's format,
  which has no room for this. A `v2.…` value someone saved before the rekey still opens in any
  field, so if you suspect one was copied, change the key (`rekey --to <a new longer key>`)
  rather than upgrading in place.
  **Upgrading:** an older slonbase can't read `v3.…` values, so on an installation with a longer
  key, stop every instance before starting this version (no rolling upgrade). To go back to an
  older version, run `slonbase rekey --to <a key of 32 characters>` with this one first.

- **Hooks can't probe for files outside their directories.** `$template.loadFiles`,
  `$os.readFile` and `dirFS` gave a missing file a different error ("No such file") from one
  outside the hooks directory or `hooks.files_dir`, so a hook could tell which files exist
  elsewhere. Both now get the same answer. (Found because macOS has no `/etc/hostname`.)

- **Hook handlers waiting on handlers could deadlock the runtime pool**
  ([#195](https://github.com/ayeshrodz/slonbase/issues/195)). A handler waiting in `e.next()` or a
  nested `$app.save` holds a runtime, so enough chains at once left every runtime waiting for a
  runtime. The pool now counts how deeply handlers are nested and keeps the last runtimes for the
  deeper ones, so some chain can always finish; a chain more than 16 levels deep fails with an
  error instead of waiting. Nothing changes for chains that were working.
- **Realtime had no connection limits** ([#196](https://github.com/ayeshrodz/slonbase/issues/196)).
  New settings, off unless set: `server.realtime_max_connections`,
  `server.realtime_max_connections_per_ip`, `server.realtime_idle_timeout_seconds` and
  `server.realtime_max_timeout_seconds`.
- **A project's admin could point the S3 endpoint at a private address**
  ([#199](https://github.com/ayeshrodz/slonbase/issues/199)). **Upgrading:** an S3 endpoint on a
  private address (MinIO on `127.0.0.1` or the internal network, say) now needs its host listed in
  the new `storage.s3_allow_hosts` setting of the configuration file. Public endpoints need
  nothing.
- **`$filesystem.fileFromPath` read any file** ([#204](https://github.com/ayeshrodz/slonbase/issues/204)).
  With `hooks.files_dir` set it stays inside that directory (or the hooks directory), like the
  other file functions; without it nothing changes.
- **The package scripts followed a symlink as root** ([#182](https://github.com/ayeshrodz/slonbase/issues/182)).
  `/etc/slonbase` belongs to the service user, which could replace `config.toml` with a link and
  have the installer change the owner and mode of its target. The post-install script now leaves a
  link alone and never follows one.
- **The installer put passwords in the process list** ([#202](https://github.com/ayeshrodz/slonbase/issues/202)).
  The generated database password and the first superuser's password were command-line arguments,
  readable by any local user while the installer ran. They now go in on standard input and in the
  environment. `slonbase setup` reads `SLONBASE_SETUP_DATABASE_URL` for this (saved to the
  configuration, like `--database-url`).
- **A template filter could use gigabytes of memory** ([#200](https://github.com/ayeshrodz/slonbase/issues/200)).
  Chaining `| tojson` on a string with backslashes doubled it at every step, and the limits
  checked the result only at the end. `tojson` now refuses an input or a result over the output
  limit (512 KB).
- **`$http.send` read a response without a limit** ([#194](https://github.com/ayeshrodz/slonbase/issues/194)).
  A response is now read as it arrives, up to 64 MB.
- **S3 requests followed redirects and could reach a cloud metadata address**
  ([#199](https://github.com/ayeshrodz/slonbase/issues/199)). The S3 endpoint is set by whoever may
  change the settings, a project's admin included. Its requests no longer follow redirects
  (they are signed for one host), the endpoint can't be a link-local or metadata-service address
  (`169.254.0.0/16`, `fe80::/10`, `fd00:ec2::/32`, Alibaba's), and a name that resolves only to
  one is refused. Private addresses still work (MinIO and the like), and the bodies of S3
  answers are read up to 16 MB.
- **`$template.loadFiles` could read any file** ([#204](https://github.com/ayeshrodz/slonbase/issues/204)).
  A path a hook built from a request (absolute, or with `..`) was read as it was. It must now
  resolve, links included, inside the hooks directory or `hooks.files_dir`, as `require` does.
- **A bound value ending in `$sb` could end its SQL literal early in a hook query**
  ([#203](https://github.com/ayeshrodz/slonbase/issues/203)). The dollar-quote tag is now chosen
  so it can't be completed by the end of the text.

- **A client could grow the server's memory with made-up HTTP methods**
  ([#188](https://github.com/ayeshrodz/slonbase/issues/188)). Every distinct method name got its
  own request counter for the life of the process. Methods other than the standard ones are now
  counted as `OTHER`, and the number of counters is capped.
- **`?fields=` read stored `.json` files into memory and changed them**
  ([#189](https://github.com/ayeshrodz/slonbase/issues/189)). Downloading a `.json` file with a
  `fields` parameter buffered all of it without a limit and returned a cut-down copy. Files are
  now served as stored, and the API's own answers are only read into memory up to 64 MiB.
- **Per-collection rate limits could be skipped, and a client could fill the limiter's memory, by
  varying the record id or file name**
  ([#193](https://github.com/ayeshrodz/slonbase/issues/193)). A rule such as `posts:view` or
  `*:file` counted each record id or file name apart. It now counts one endpoint of a
  collection per client.
- **Realtime: the same subscription sent many times was checked for every copy**
  ([#196](https://github.com/ayeshrodz/slonbase/issues/196)). Repeated topics are now one
  subscription.
- **Thumbnails of files that can't have one read the whole file under a shared lock**
  ([#197](https://github.com/ayeshrodz/slonbase/issues/197)). The type and size are now checked
  from the first bytes before the file is read or a decoding slot taken, an image over 100 MiB
  is served as it is, and a file that can't be resized is remembered (bounded) so asking again
  costs nothing.
- **Crafted HTML could make `:excerpt` take quadratic time**
  ([#201](https://github.com/ayeshrodz/slonbase/issues/201)). Many flat siblings next to a
  `<table>` made the parser look through its whole list for each one. The lookups now start from
  the end, and a tree that still takes too much work to build is refused like one nested too
  deeply.

- **An admin could bind the main installation's host name to a project**
  ([#185](https://github.com/ayeshrodz/slonbase/issues/185)). Projects are dispatched by host
  before the main routes run, and only other projects' host names were refused, so an admin could
  create a project and give it the host the dashboard is served on, taking over every request
  to it. A project can no longer take the host of the installation's app URL, or the host the
  request was made to.
- **Filters could read hidden fields of the signed-in user** ([#190](https://github.com/ayeshrodz/slonbase/issues/190)).
  A client's `filter`, `sort` or realtime filter on `@request.auth.<field>` could test a hidden
  field of the caller's own record, a prefix at a time. Hidden fields now read as null there
  (rules written by a superuser still read them), as do secret fields.

- **A password could be changed without the old one through a field modifier**
  ([#187](https://github.com/ayeshrodz/slonbase/issues/187)). Sending `password+`, `+password` or
  `password-` instead of `password` skipped the `oldPassword` and `passwordConfirm` checks (on
  update and on sign-up) while still setting the password and ending the account's sessions. A
  modifier on a password field is now refused.
- **Realtime streams outlived the session that opened them**
  ([#186](https://github.com/ayeshrodz/slonbase/issues/186)). A stream kept receiving events
  after its API key was deleted or expired, or its token expired, and the check for revoked
  tokens used the first session of an account it met for all of that account's streams. Rules
  also kept reading the account as it was when the stream opened, so a role or membership taken
  away had no effect on it. Each event now checks each stream's own credential and reads the
  account as it is.
- **An API key could make a key that doesn't expire**
  ([#198](https://github.com/ayeshrodz/slonbase/issues/198)). An expiring or address-limited
  admin or owner key could create (or delete) keys, and so replace itself with an unlimited one.
  API keys can no longer create or delete API keys; use a dashboard sign-in for that.
- **Failed sign-ins from an IPv6 address were counted per address, not per network**
  ([#191](https://github.com/ayeshrodz/slonbase/issues/191)). `loginLockout` now counts a client
  per /64 like the rate limits do, so a client with a whole /64 can't start over after every
  attempt.

- **A crafted backup could read files from the server or run extra SQL when restored**
  ([#183](https://github.com/ayeshrodz/slonbase/issues/183),
  [#184](https://github.com/ayeshrodz/slonbase/issues/184)). A backup's manifest named each
  table's data file as a path that was joined onto the extracted folder unchecked, so a path
  like `../../etc/passwd` could load a host file into a table, and a restored view's query went
  to PostgreSQL without the checks the API applies, so a second statement in it ran. Restoring
  and uploading now refuse a table file that isn't inside the archive's `db/` folder or isn't a
  regular file, and a view query that isn't a single `SELECT`, before anything is replaced.
  Only an owner can restore a backup, so this matters if you restore backups you didn't make.

- **A restricted dashboard role could make itself an owner with a percent-encoded collection
  name** ([#181](https://github.com/ayeshrodz/slonbase/issues/181)). The request guard checked
  roles against the path as written, while the router decodes the collection in it, so a
  developer or admin (or their API key) could create, change or delete owners, or sign in as one,
  through `/api/collections/%5Fsuperusers/...`, and write `_externalAuths` the same way. The guard
  now decodes the collection and reads it by name before any check, and record writes and
  impersonation check the role again where they happen. Upgrade, then review your superusers for
  accounts you don't recognise.
- **The superusers' IP allowlist, rate limits and upload caps could be skipped the same way**
  ([#192](https://github.com/ayeshrodz/slonbase/issues/192)), by anyone: signing in to
  `%5Fsuperusers` from outside `superuserIPs`, or getting round a collection's rate-limit rule.
  A collection segment that isn't valid once decoded is now refused with 400.

### Changed

- **The project page's release card says what kind of update a release is**, with a label beside
  its version: a security update, a feature update, a full release or a maintenance update, worked
  out from the release's notes (a release's changelog section can name its type with
  `<!-- release-type: ... -->`). The card's list is centred in its panel and more spaced.

### Fixed

- **A mail subject shows a record's fields as they are (#252).** `{RECORD:field}` (and
  `{ALERT_INFO}`) was HTML-escaped in a subject too, so a name like `Smith & Co` showed as
  `Smith &amp; Co`. Bodies stay escaped. In a subject a value is one line of plain text: control
  and bidi characters and line separators become spaces, runs of spaces one, at most 200
  characters. The sign-in details of `{ALERT_INFO}` drop `{` and `}`, so they can't bring in a
  placeholder.
- **A relation's minimum no longer blocks a delete that another relation to the same record
  would cascade (#253).** The relations that delete their records are handled first, so a record
  one of them removes doesn't block the delete through the minimum of another relation to the
  deleted record. A required relation between two records that are both removed by the cascade
  can still depend on which is deleted first. The deletes a cascade makes (and their hooks and
  realtime events) now come before a blocking minimum of another relation, so a block rolls them
  back after a hook with an outside effect may have run.

- **A required relation holds when the two records share an id (#231).** Deleting a record
  referenced by a required relation of another collection was allowed when the referencing record
  had the same id (a `profiles` record with its user's id, say) and blanked the required field.
  The exclusion is for a collection that refers to itself only. A multiple relation with
  `minSelect` above one now also blocks the delete that would take it below its minimum.
- **A routerUse or mail hook that catches `e.next()` answers (#232).** `try { e.next() } catch`
  in a `routerUse` handler, `onMailerSend` or an after-error hook answered with a 500 ("the request
  was lost") instead of the handler's own response; they keep their event now.
- **A run's detail can hold a NUL (#233).** The text an automation, SQL, HTTP or JS step
  failed with was written to the job runs as it came, and PostgreSQL refuses a NUL in text: the
  run stayed "running". It is stripped and cut to 4000 characters, as the queue's already was.
- **Indexes for what the cleanup and the log page read (#235).** `_slonbase.logs (_seq)`, and
  the timestamps the cleanup deletes by (`rate_limits`, `realtime_forwards`, `mail_sent`), so
  neither scans its table; a sort by `@rowid` no longer adds a second, redundant sort key.
- **The dashboard lets go of what it opens (#234).** The realtime reconnect timer is cancelled
  when the page goes away, the previews of files not uploaded yet are revoked, the click-outside
  listener can't be left behind when its component unmounts first, and an icon's title is escaped.

- **Settings → File storage showed out-of-date figures.** The upload size and the per-collection
  table were measured at most every five minutes, so a new upload took that long to appear. They now
  follow uploads and deletions within a couple of seconds, and the page refreshes them while it is
  open. Files changed by other means (a restore, a copy by hand) show within a minute. The disk
  figure is labelled as the server's disk, which all projects share; the upload figures are the
  project's own, from its own storage directory.
- **The project page's release card was empty for a release without an "Added" section**, such as
  one of security fixes. It now lists the headlines of the release's security fixes, changes or
  fixes (the first of them with at least three) when "Added" has fewer.

### Upgrading

- With an encryption key longer than 32 characters, stop every instance before you start this
  version: it writes sealed secrets as `v3.…`, which an older slonbase can't read, so there is no
  rolling upgrade. To go back to an older version, run `slonbase rekey --to <a key of 32
  characters>` with this one first.
- API keys, an owner's too, are refused (403) what could open a way in outside their limits:
  restoring a backup or adding one to restore, changing a member's role, running SQL (the SQL
  console, a view's query, an SQL job or an automation's SQL step), writing the superusers or
  their OAuth2 links, and changing the mail settings, the application URL, the proxy headers, the
  addresses superusers may sign in from, or where backups are kept. A script that used a key for
  one of these needs a signed-in owner.
- The API rules of `_superusers` (and its `manageRule`) and the create and update rules of
  `_externalAuths` that an earlier version let be set are ignored on load. A collection snapshot
  or a migration that sets them fails.
- A backup made by this version with a recipient, or with a passphrase (now derived with
  Argon2id), can't be restored by an older slonbase; backups made before still restore here. A
  password saved as `$argon2id$` (only with `security.password_hash = "argon2id"`) can't be
  verified by an older slonbase or by PocketBase.
- TLS for connections out now uses aws-lc-rs instead of ring. Nothing to change; the binary is
  about 2.5 MB larger.

## [2.7.2] - 2026-11-30

**Security fixes for restricted roles, and fixes to settings, hooks and filters.** Developers and admins can no longer link an OAuth2 account to a superuser or write a view's query, connecting an existing database and deleting SQL automations take an owner, and checked outbound requests never go through a proxy. Two settings saves at once no longer undo each other, idle JavaScript runtimes stop, and several filters, rules and hook responses are corrected. The website now links a live demo.

### Security

- **Developers and admins could link an OAuth2 account to a superuser.** They could write records
  of `_externalAuths`, and a link to a superuser signs in as that superuser. Writing those records
  is now an owner's, as writing superusers is (by name, by id and in a batch); every role still
  reads them. Changing the collection itself is an owner's by every route too: an import that
  changes `_externalAuths` (opening its rules, say) needs the role that changing it directly
  does, as for any collection the import replaces. No system collection can be truncated now,
  whatever the role. A superuser of any role can still unlink their own account from a provider,
  but not with an API key.
- **A view's query is an owner's, like the SQL console.** It runs SQL as slonbase's database role,
  which reads every table. With the console on, a developer or an admin could create a view,
  change a view's query, import one or try one with `dry-run-view`; these now take an owner. A
  view's rules stay theirs to change. With a console role set (`--sql-console-role`), the view
  queries a request writes are checked against that role, as the console's statements run as it:
  `dry-run-view` runs the query as the role, and creating a view, changing its query or importing
  one through the API runs the new query as the role (for no rows) and refuses it if the role may
  not read the tables and views it names. Saved views are still read as slonbase's role, views
  saved before keep working and their rules still change, and imports by the server itself
  (hooks, `import-pocketbase`) are unchanged. As for the console, the role is a guard against
  mistakes, not a boundary against owners.
- **Connecting a database that already holds an installation checks its owner's credentials.**
  `POST /api/projects` with a `databaseUrl` attached an existing installation without checking
  the superuser credentials sent with it, unlike the first-run setup. They are now checked, the
  superuser must be an owner there, and connecting a database from another server takes an
  owner on the main installation.
- **SQL automations are an owner's to delete and to preview from**, as they are to make, change,
  run and read. `DELETE /api/crons/{id}` and `POST /api/cron-preview` refused nothing to admins.
- **No proxy from the environment for checked outbound requests.** Jobs, automation steps,
  webhooks and failure notices connect only to the addresses their SSRF check approved; a proxy
  from `HTTP_PROXY` or `HTTPS_PROXY`, which resolves names itself, is no longer used for them, as
  it already wasn't for `$http.send`. A templated address is taken as having a fixed origin only
  when no `{{`, `{%` or `{#` comes before the path.
- **Viewers no longer see the database servers, databases, roles and mail host** in the project
  list and the Command Center's overview, as they already didn't in the settings.
- **Sign-in lockout counts an account, whichever identity is typed.** Its email and its username
  share one count, and confirming an email change, which checks the password, is counted and
  locked out the same way.
- **`/etc/default/slonbase` is `root:slonbase` `0640`.** It may hold keys and a database URL; it was
  readable by every local user. Upgrades tighten a file kept from an earlier version; systemd
  reads it as root, so the service is unaffected.
- **`import-pocketbase` extracts a backup within limits**: the free disk space and 2,000,000 files,
  as slonbase's own backups are restored.

### Changed

- **A live demo is linked from the website and the README**, with a new guide, "Live demo"
  (`docs/demo.md`): the demo's sign-in, what can be tried there and what the demo deployment
  switches off. The restrictions belong to that deployment, not to the software.
- **No realtime event, and no `record.updated` automation, for an update of secret fields only**
  (a password reset of a verified account, signing out everywhere): nothing that is seen changed,
  so subscribers aren't told it happened. An update that changes nothing still writes one, as
  before. A new migration changes the trigger.
- **A manage rule that is a condition** now lets the managers it allows create verified records
  (only an empty rule did), and lets them filter by an email hidden by `emailVisibility`, as they
  see it in records. As in PocketBase, the manage rule still applies in addition to the view and
  update rules, not instead of them.
- **A hidden email is `''` in a filter**, as the record shows it: `email = ''` matches it and
  `email != ''` doesn't (it was NULL, which answered neither).
- **`--sql-console-role` is described as what it is**: a guard against mistakes, since a statement
  can switch back to slonbase's role with `RESET ROLE`.

### Fixed

- **The collection cards on the Data page underlined all their text when the pointer was over
  them.** The whole card is a link, and the dashboard's link style applied to everything in it;
  the card now only lifts and takes its accent border, as the Overview cards do.
- **Two settings saves at once could undo one another.** `PATCH /api/settings` saved every
  section as it was read before the lock, so a change to another section, on this instance or
  another, could be put back. It now applies what the request sent (and what a hook changed of
  it) to the settings as they are under the lock, and the dashboard sends only the sections that
  changed. Every save also listed the automatic backups to prune them; that now happens when
  `backups.cronMaxKeep` changes.
- **Extra JavaScript runtimes never stopped.** After a burst of hooks, up to 252 threads and
  runtimes stayed for the life of the process; they now stop after 30 seconds without work.
- **`e.blob()` corrupted binary responses** (each byte above `0x7f` became two). Bytes, a
  `Uint8Array` or an `ArrayBuffer` are now sent as they are.
- **Verifying an account or changing its email left `updated` as it was**, and its realtime event
  waited for the next poll. `updated` now moves, and the event goes out at once; this applies to
  OTP and OAuth2 sign-ins that verify an account too.
- **Locations through relations and `@request.auth`**: `venue.location.lon` and
  `@request.auth.home.lat` work in filters and rules, so `geoDistance` can compare them.
- **Empty lists of related records in filters.** A related record with an empty select, file or
  relation list was left out: `authors.tags = 'rust'` held when one author had no tags. An empty
  list now counts as `[""]`, as for the record's own fields.
- **Maintenance mode broke the dashboard's sign-in screen**: its branding, OAuth2 sign-in and the
  superusers collection by id are now open during maintenance.
- **A negative number bound in `$app.db().newQuery().bind()`** after a minus started a `--`
  comment; it is now written in parentheses.
- **Restarting a project closes its old database listener at once**, not when it next woke.
- **Raising `security.maxUploadMb` now raises the in-memory upload budget**, which was sized once,
  from the first upload after the start.
- **Nested block comments in the SQL console** are skipped as PostgreSQL does.
- **The Command Center's req/min** fell by half at the start of every minute: it is now the last
  whole minute.
- The dashboard drops its file token when the session ends or changes account.

### Upgrading

- A new migration (26) replaces the record trigger; it runs at the first start of this version.
- Roles: developers and admins who wrote `_externalAuths` records, or view queries, need an owner
  for that now. An admin connecting a database from another server needs an owner too.
- A server that relied on `HTTP_PROXY` or `HTTPS_PROXY` for its jobs' or automations' requests now
  connects directly; allow those hosts through your firewall instead.

## [2.7.1] - 2026-11-25

**Accurate figures, a clearer Data page and better thumbnails.** The dashboard's request and record figures now count what the server answered, Data opens on a grouped page of the collections, a photo's thumbnail is upright and says why when the original is served instead, and Health shows each instance that shares the database and how it is doing.

### Added

- **`X-Thumb-Error`: why a thumbnail wasn't served.** For a size that isn't one of the field's
  `thumbs`, a file that isn't a PNG, JPEG, GIF or WebP (an HEIC photo, say) or one that can't be
  decoded, the original is served with status `200` as before (PocketBase's behavior), and this
  header now says why and which sizes there are, so a client app can tell. File answers also
  carry `Cross-Origin-Resource-Policy: cross-origin`, so a page that isolates itself (COEP) can
  show them, and CORS exposes `X-Thumb-Error`, `Content-Range`, `Accept-Ranges` and
  `Content-Disposition` to scripts of other origins. See
  [thumbnails](docs/api/files.md#thumbnails).
- **Health says when the request figures are partial.** *Not every request is counted* when
  `logs.minLevel` is above 0 or `logs.excludePaths` is set, and *Some log entries were dropped*
  when the logs' queue overflowed (the database took them too slowly), with the number. The
  Overview also notes it under its graph. `GET /api/system/status` has `logging.partial` and
  `logging.dropped`, `logs.requestsPerHour`; the figures are described in
  [configuration](docs/configuration.md#what-the-dashboards-figures-count).
- **Health tells the instances sharing a database apart, and how each is doing.** Each instance
  reports its host name (a container's id, a pod's name), version, uptime, memory, pool use and
  realtime clients with its 20-second heartbeat, and Health → Instances shows them, so you can
  tell a second instance from the first and see that it is healthy. An instance that reports it
  doesn't receive the others' changes (a pooler in transaction mode between it and PostgreSQL)
  raises *Another instance isn't receiving changes* on the others too. `instances` in
  `GET /api/system/status` has `host`, `version`, `uptimeSeconds`, `memoryBytes`, `pool`,
  `realtimeClients`, `sync`, `live` and `ageSeconds`. A new migration adds the column the
  heartbeat writes it to; instances of an older version leave it empty. The
  [scaling guide](docs/scaling.md#how-instances-find-each-other) now says how instances find each
  other (nothing to configure but the same database), what each must share, how to read the
  card, and what to check when Health lists only one.

### Changed

- **Data opens on a page of the collections, grouped, before a collection.** Each collection is a
  card with its type, how many records and fields it has, who may list it (superusers only, anyone,
  or by a rule) and when its schema last changed; General, Auth and System are groups you can close
  (System starts closed), and a filter finds one by name. A card opens the collection, as before
  (records, schema, rules...), and a link above its title goes back. The records come from one
  request for all of them (`GET /api/collections/meta/counts`), exact up to 200,000 rows a table
  and then PostgreSQL's estimate, marked `~`; it costs one query however many collections there are.
  `/data` used to open the first collection.
- **The sidebar's groups of collections (General, Auth and System) start closed**, so a long list
  doesn't push Settings out of view; the group of the collection you open opens by itself, and
  what you open or close is remembered in the browser.
- **The automation editor opens as a panel from the right, like the record editor.** It used to be a
  floating window whose backdrop scrolled with the form; now the page stays in view and in place
  beside it, and the Cancel and Save buttons stay at the bottom while the form scrolls. Nothing
  about the form itself changed.
- **Thumbnails are made faster, and a WebP photo's is a JPEG.** A picture is averaged down to twice
  the size needed before the final resize, so a 48-megapixel photo takes about 0.4 s to make a
  thumbnail instead of 1.3 s, and 40 new thumbnails of 12-megapixel photos asked for at once
  took 1.4 s instead of 3.9 s. Requests for one new thumbnail wait for one to be made instead of
  each decoding the picture. A WebP photograph's thumbnail used to be a PNG ten to fifteen times as
  large as a JPEG (a WebP with transparency is still a PNG); JPEG thumbnails are saved at quality
  82. No action is needed: existing thumbnails keep being served.
- **An instance that stops reporting stays on Health for ten minutes**, greyed with how long it
  has been silent, instead of vanishing after a minute: a crashed instance is now visible as one.
  The checks and `slonbase_instances` still count only the ones that reported in the last minute.

### Fixed

- **Thumbnails of photos taken with a phone were sideways.** A JPEG from a phone is stored as the
  sensor saw it, with its metadata saying how to turn it, and thumbnails ignored it. They are turned
  as the metadata says now. A thumbnail made before this keeps the way it was made: Settings →
  Storage → *Clear thumbnails* makes them again as they are asked for.
- **The dashboard's request figures count the requests the server answered, not the dashboard's
  own pages.** The Overview's graph and total, Health and the command center counted every
  logged request, and opening the dashboard logs about a dozen of its own (the Overview alone
  made up to 40 more to count records), so on a quiet installation the figures followed whoever
  looked at the dashboard. A request the dashboard's pages make is now logged with `"dashboard":
  true` and left out of those figures (the Logs page still lists it); the dashboard's files,
  the revalidation of them (`304`) and the redirect from `/` to it are not logged any more (a
  failure still is, and a page a hook serves at `/` is). Nothing else about the logs changes.
- **The Overview's request graph showed no requests in time zones that are half an hour off UTC**
  (Sri Lanka, India, Nepal, Newfoundland, South Australia, …), and the Logs page's chart too: the
  server groups by hour in UTC and the browser looked for its own local hours. The Overview
  now reads its 24 hours from the same answer as Health (rolling hours, so the bars add up to
  the total), and the Logs chart looks for UTC hours.
- **The same figure is the same everywhere.** The command center counted the superusers'
  records in its total of records while counting collections without the system ones (so a fresh
  installation had 1 record and no collection); it no longer counts the system collections'.
  The Overview's total of records covered only the first 40 collections, and the rows of the
  others kept showing "…"; one request (`GET /api/collections/meta/counts`) now counts them all.
  The Overview's "Server errors" and the command center's errors are one figure, the one Health
  has (a failed request, or an error outside requests), and are called *Errors*.
- **Health could show an instance as seen minutes ago while it was running.** The age was worked
  out against the browser's clock, which can differ from the server's, and a tab that had been in
  the background kept showing what it last read. The server now gives the age by the database's
  clock, and Health reads again as soon as the tab is shown.

### Upgrading

- One migration runs when slonbase starts (it adds what each instance reports on Health). Instances
  that share a database should all be on the new version: stop them, then start the new one, as for
  any upgrade with a migration.
- Existing thumbnails keep being served. *Settings → Storage → Clear thumbnails* makes them again
  with the new orientation handling.

## [2.7.0] - 2026-11-23

**Automations, templates and safer hooks.** Automations of up to 20 steps that run on a schedule or when a record changes, email templates and signed webhooks, opt-in limits and guards for hook code, type definitions and a development mode, and experimental archives for macOS and Windows.

### Added

- **Automations.** A schedule with up to 20 steps, where each step can use what the steps before
  it produced: find records, continue only if something holds, send an email template (once, or
  once for each record), create, update or delete records, call a URL, run SQL. Made in the
  dashboard under Automations (a page of its own, with the history of everything that ran) or
  through `/api/automations`; see [automations](docs/automations.md).
  - Data is passed on in Jinja expressions (`{{ steps.overdue.count }}`, `{{ item.email }}`). A
    filter takes data only through its `{:name}` parameters and an SQL statement is run as
    saved, so data can't change what either does.
  - A retry continues at the step, the item and the address that failed, so an email that was
    sent is not sent again (unless the server stops, or the database can't be written, in the
    instant between sending it and noting it).
  - The history shows what each step came to in numbers, never what was read.

- **Email templates.** Emails written once (a subject and an HTML body in Jinja syntax) and sent
  by automations with the data of each run, under Automations, Templates: an editor with a live
  preview against sample data, and a test send. Values are escaped, and the body is put in the
  mail layout.

- **Automations that run when a record changes.** Instead of a schedule, an automation can
  start when a record of a collection is created, updated or deleted, whatever made the change
  (the API, a hook, SQL, another program), optionally only if an expression holds. Its steps see
  the change as `trigger` (`action`, `record`, and the `changed` fields of an update). Each
  change starts each automation once, also across instances and restarts; a change an
  automation makes doesn't start it again, and a chain of automations is at most three long.
  See [automations](docs/automations.md#when-a-record-changes).

- **Signed webhooks.** A "Send a signed webhook" step posts JSON to an `https://` address with a
  [Standard Webhooks](https://www.standardwebhooks.com/) signature (`webhook-id`,
  `webhook-timestamp`, `webhook-signature`), so its receiver can verify it. The secret is made
  by the server and shown once; replacing it keeps the old one signing for 24 hours. The webhook
  for failure notices is signed the same way when it is `https://`.

- **Functions of hook files as steps.** `automationStep("name", (input, context) => …)` in a
  hook file registers a function that a "Run a hook function" step runs; what it returns is the
  step's result.

- **Templates sent through the API and from code.** `POST /api/templates/{id}/send` (developers,
  admins and owners; API keys work) queues a template to up to 10 addresses, with an
  `Idempotency-Key` and a limit of 100 emails a minute per caller; `$templates.send(id, to,
  data)` does it from a hook file.

- **Settings pages for extensions.** `settingsAdd(name, { title, fields })` in a hook file
  declares a form the dashboard draws under Settings, Extensions. The values are stored with
  the settings (encrypted with them, in backups, the same on every instance) and read with
  `$app.settings().ext(name)`.

- **Type definitions.** `slonbase types` writes `types.d.ts` with the hook API and a type for
  the records of each collection, for completion and checks in an editor.

- **Development mode.** `--dev` keeps `types.d.ts` up to date, logs the SQL that runs, tells
  superusers the details of errors and shows a banner in the dashboard. Not for production.

- **Extensions page.** Settings, Extensions shows what the instance has loaded: the hook files
  with their handlers and routes, the cron jobs registered by code, the kinds of background jobs
  its workers run and the sections of the settings (`GET /api/extensions`, developers and up).

- **Configuration warnings.** Settings that are valid and allowed, and need something more to
  be safe, now show as checks on the Health page (and in `GET /api/settings/warnings`, and in
  the log at start): `trustedProxy.headers` without `trustedProxy.peers`, an OpenID Connect
  provider without `extra.jwksURL`, and an empty `manageRule`, `updateRule` or `deleteRule` on
  a collection that holds user accounts. Nothing changes in what slonbase does.

- **`extra.requireSignature` for OpenID Connect providers.** With it set to `true`, a provider
  without `extra.jwksURL` is refused when saved and when a token arrives, so an `id_token` is
  never trusted without its signature being checked. Providers without it behave as before.

- **Account lockout across addresses (opt-in).** `security.loginLockout.accountAttempts` (0, off,
  by default) also counts an account's failed password sign-ins from every address together, so
  a guesser who changes address for each try gets locked out too. Superusers are never locked
  out this way. It is off for existing installations, whose lockout is unchanged.

- **Guarded network calls from hooks (opt-in).** `hooks.guard_http = true` refuses what
  `$http.send` and `$filesystem.fileFromURL` would send to this server or to a private network,
  also through redirects, except to the hosts in `hooks.allow_hosts`. Off by default, so hooks
  that call internal services are unchanged.

- **A bounded wait for database reads from hooks (opt-in).** `hooks.db_wait_seconds` makes a
  read from a hook that waits (for a row lock, say) fail in the hook after that many seconds,
  instead of holding its JavaScript runtime. Writes are bounded by `database.statement_timeout`.
  Off by default.

- **A longer encryption key derives a key per value (opt-in).** A `server.encryption_key` of
  more than 32 characters (`openssl rand -base64 48`) is no longer the AES key itself: each value
  is sealed under its own key, derived with HKDF-SHA256 and a random salt. A key of exactly 32
  characters keeps PocketBase's scheme, unchanged. `slonbase rekey --to <key>` moves an
  installation between the two and rotates the key.

- **Stored templates and automations are checked again.** One that would not be saved under
  today's rules (a stricter limit, a renamed collection or field) is listed on the Health page
  and in `GET /api/settings/warnings`, with what fails, instead of only failing when it runs.
  The check runs at start and when the settings or the collections change, and changes
  nothing.

- **Read-only files for hooks (opt-in), for server-rendered pages.** With `hooks.files_dir` set,
  hooks can use `$os.readFile`, `$os.dirFS`, `e.fileFS` and `$filepath` (`join`, `dir`, `base`,
  `ext`, `toSlash`, `walkDir`, `glob`, ...), the APIs frameworks such as
  [PocketPages](https://github.com/benallfree/pocketpages) use. Reads stay inside that directory
  (`..` and links that lead out are refused); without the setting the calls fail and nothing
  else changes.

- **Hook code without a time or memory limit is reported (#107):** an installation that has hook files and neither `hooks.timeout_seconds` nor `hooks.memory_limit_mb` set (for example one whose database URL is fixed by a flag or an environment variable, so setup writes no configuration file) now lists "Hook code runs without a time or memory limit" in `GET /api/settings/warnings` and the dashboard, next to the startup log message. Nothing changes for an installation that sets either limit.

- **Experimental archives for macOS (Apple silicon) and Windows (x64).** Releases from 2.7.0 (and
  the release candidates after the fourth) carry `slonbase-<version>-macos-arm64.tar.gz` and
  `slonbase-<version>-windows-amd64.zip`, listed in `SHA256SUMS` and attested like the Linux
  files. They are not signed: the [installation guide](docs/installation.md#macos) says what
  each system asks and how to check a download. Each archive is unpacked and used (set up, sign
  in, a collection with a file, a hook, the dashboard) before it is published, and the test
  suite runs on both systems every week; a failure of these builds never holds back a release.
  What differs on Windows: no free disk space on the storage page, no `0600` mode on the config
  file, and no Unix sockets for PostgreSQL.

- **What a project costs, measured.** [projects](docs/projects.md#what-a-project-costs) lists the
  memory, threads and database connections of 1 to 50 projects, with and without hooks, and how
  long a cascading delete and a batch take, with the scripts in `bench/` that produced them.

- **`systemctl status` shows when slonbase is waiting for the database.** After the fifth failed
  attempt to connect at start, the service's status line says `database not ready` with the
  target it tries (never the password) and the last error, and clears when it connects. The
  packaged unit sets `NotifyAccess=main` for it; nothing else about the service changes. A
  drop-in to start a local PostgreSQL together with slonbase is described in
  [deployment](docs/deployment.md#systemd).

- **OAuth2 providers with plain `http://` URLs are listed in the warnings** (`oauth2PlainHttp`),
  and `extra.httpsOnly` (`true`) makes any provider refuse a redirect from `https://` to
  `http://` on its token, key set and user requests. Off unless set: providers keep following
  redirects as before.

### Changed

- **Background jobs run from a durable queue.** Scheduled and manual
  runs of every cron job (the dashboard's and the ones hooks register) and the automatic backup
  are now rows in a queue (`_slonbase.jobs`) that every instance's workers share: a run queued
  by an instance that then stops is picked up by another, and a scheduled job is still queued
  once a minute however many instances there are. A run counts as going while the queued job
  that runs it does, so a run an instance left behind (one that 2.6 was running when it was
  stopped for the upgrade included) never holds up the job's next run, and the history says it
  was interrupted. Every installation, the main one and each project, prunes its job history
  and queue on its own hour.
- **Jobs and API requests don't take each other's connections, within the same budget.** Of
  `database.max_connections`, 2 are reserved for background jobs while they run (1 of a project's
  4; `database.job_connections` sets how many, 0 turns it off): while the jobs fit in the reserve,
  a long job doesn't take a connection an API request needs, and a busy API doesn't make a job
  wait for one. A job that finds the reserve in use for two seconds takes whichever connection
  frees first, possibly one of the API's, which requests then wait for. While no job runs, API
  requests use the reserved connections too. An instance opens no more connections than
  before (`18 + 5 × projects`); see the [connection budget](docs/scaling.md#the-connection-budget).
- **Retries survive a restart.** A failed run that is to be tried again waits in the queue, not
  in the memory of the instance that ran it: the retry happens after a restart too, and on
  whichever instance is free. A run is still one line of the history however many attempts it
  takes. The same holds for the automatic backup's retries (after 1, 5 and 15 minutes).
- **Failure and recovery notices are delivered one by one, and tried again.** Each address and
  the webhook get their notice as a queued job of their own, tried up to 3 times; one that can't
  be delivered no longer leaves the others unsent.
- **A run of a cron job registered by code is waited for up to an hour.** One that takes longer
  is recorded as failed, so a job that hangs can't hold up the installation's other background
  work.
- **A scheduled run that waited more than 10 minutes is dropped.** When the workers were busy or
  no instance was up, the minutes that were missed are not run one after the other afterwards.
- **Settings are stored a section a row.** Each section of the settings (`meta`, `smtp`,
  `backups`, ...) is a row of its own in `_slonbase.params` (`settings:<section>`), and a change
  writes only the sections it changes. `/api/settings` is unchanged. Settings stored as one value
  are converted at the first start, and read as they are from a backup made by an earlier
  version.

- **JavaScript handlers can have a time limit and runtimes a memory limit.** Both are off
  unless set: `hooks.timeout_seconds` (the time JavaScript itself runs, not what it waits for
  in `e.next()`, queries, HTTP requests or `sleep`) and `hooks.memory_limit_mb`. A handler that
  runs longer is stopped and its request fails; the runtime is replaced. A cron job registered
  by code is now really stopped after its hour, where before it was only no longer waited for.
- **A failure notice's `https://` webhook is signed.** One saved with an `http://` address is
  sent as before, unsigned.
- **Cron jobs are automations.** A cron job made in Settings, Cron jobs is an automation of one
  step: it runs as before and keeps its id and history, and `/api/crons` is unchanged. The
  dashboard lists them under Automations; the old page's address leads there.

- **A credential header can only be saved with an `https://` address.** A job or step that
  calls a URL can't be saved with a header that carries a credential (`Authorization`, `Cookie`, or a name
  with `auth`, `token`, `api-key`, `secret`, `password`, `session`, `signature` or `credential`
  in it) and an `http://` address, since the request would carry it unencrypted. A job saved
  before keeps running as it is (see Upgrading). Other headers, such as `Content-Type`, may still
  go to `http://`.
- **Limits on hook code for new installations.** A configuration file that setup creates now
  starts with `hooks.timeout_seconds = 60` and `hooks.memory_limit_mb = 128`. Existing
  configuration files are not changed. slonbase also logs a warning at start when hooks run
  without limits, and when hooks exist and `database.statement_timeout` is 0.
- **Uploads use bounded memory.** A file larger than the biggest limit of the collection's file
  fields is read and dropped as it arrives instead of being held whole (it fails its field's
  size check with the same error), and the uploads in memory share a budget of 8 times
  `security.maxUploadMb` (at least 512 MB), so several large uploads at once don't add up
  without end. Uploads within their limits are unaffected.
- **A viewer no longer sees the infrastructure in `GET /api/settings`.** The SMTP host, user
  name and local name, the S3 bucket, endpoint and access key (of storage and of backups),
  `trustedProxy.peers` and `superuserIPs` come back empty for the viewer role; the keys stay, and
  everything else is as before. Other roles are unchanged. What a viewer can read is listed
  with the roles in the API documentation.
- The documentation now says that collection changes made from hooks (`$app.save(collection)`,
  `$app.delete(collection)`, `$app.importCollections(...)`) are not written to automigrate
  files, and what to do instead.
- The documentation says how many JavaScript runtimes (threads) a project with hooks starts
  (`hooks.pool_size`, 10 by default, each project its own) and when to lower it.
- **An unreachable database is reported as an error (#116):** while the database cannot be reached at start, the service stays `active (running)` and retries (1, 2, 4, 8, 16, then every 30 seconds). After five failed attempts, and every twenty after that, slonbase now logs an error that names the user, host, port and database (never the password) and says to check that PostgreSQL is running and that `database.url` is right. It still connects by itself as soon as it can, with no restart.

### Fixed

- A new instance no longer misses a change of the collections or the settings that was committed
  between its start-up reading and the moment its connection began to listen: the listener
  reads them once when it first connects, as it does after a reconnect. Before, such an instance
  kept the old collections until the next change (seen in tests on a slow machine; rare in use).
- A job run that lost its lease to another attempt (for example while the database was out of
  reach for longer than the lease) can no longer record its end over that attempt, or renew its
  lease: finishing and renewing are tied to the attempt that holds the job (a job that was
  ended elsewhere stays as it was), and so are the writes to a run's entry in the history. A
  run learns that its lease is gone through `Job::lease_lost`.
- Files kept in S3 behind a server or proxy that doesn't send a `Content-Length` are served
  without one (chunked), not with a length of 0 that cut the download off, and a backup
  download the same. The size of such an object is read from the total in the answer to a
  request for its first byte, and when no answer says it, the check fails and doesn't report 0.
- Two owners deleting each other at the same moment can no longer leave an installation without an
  owner: the check that one remains and the delete are one step, and changing an owner's role
  is too. This holds across several instances behind one database as well: a database-wide
  lock serializes changes to the owners, and it is taken on the transaction that checks and
  writes (checked against the roles as stored), so it is released with that transaction, needs
  no connection of its own, and works with any pool size and through a pooler in transaction
  mode. A change that can't get it within 30 seconds is refused with a conflict instead of
  waiting for ever.
- A batch of requests deleting superusers is held to the same rule as deleting them one at a
  time: it can no longer delete every owner.
- A cron expression with a step past the end of its range (`5/4294967291 * * * *`) is one run
  and not an overflow, and a schedule that doesn't exist (`99 99 * * 0`) is not described.
- An `autogeneratePattern` of a negated class (`[^0-9]{5}`) gives characters outside it, and
  `[^\n0-9]` no longer gives digits.
- A log entry written by application code with an odd `status` or `execTime` can no longer
  make Health or the projects overview fail, and a partitioned table of the `slonbase` schema
  is counted once in the overview's records.
- Job queue: a job whose lease ran out on its last attempt is no longer claimed once more, an
  instance no longer wakes every half second for a lease it is renewing itself, and a job that
  ended keeps its lease renewed until its end is recorded (a database error at that moment made
  it run again 90 seconds later). A job whose handler stopped unexpectedly ends its run in the
  history then, instead of staying "running" until the job's next run called it interrupted.
- A realtime subscribe request forwarded to another instance leaves nothing behind when its
  client gives up, and one the other instance couldn't run answers with an error and not "client
  not found".
- Setup: after a failing migration a second `POST /api/setup/complete` is refused at once and
  can't start another core.
- Cron jobs: copying a job of SQL (`copyOf`) takes an owner, like making one; two jobs renamed
  to one name at the same time can't both be saved; the answer to a change is the job as stored.
- An email template's subject without expressions is held to the 200 characters a rendered
  subject may have when it is saved, instead of saving and then failing to render. A subject with
  expressions may still be up to 300 characters, since what it renders to can be shorter.
- A schedule's `*/1` means the same as `*`: in a day field it no longer turns a weekly or monthly
  schedule (`0 0 */1 * 1`, `0 0 1 * */1`) into a daily one, and in the hour field the job keeps
  the clock's rhythm when daylight saving time changes, like `*`. Larger steps (`*/2`) still
  restrict their field.
- The job history (`GET /api/jobs/runs`) reads its runs and its totals from one snapshot, so a
  run that starts while the list is read is counted only if it is also listed.
- A collection hook (`onCollectionCreate`, `onCollectionUpdate`, `onCollectionDelete`,
  `onCollectionValidate` and the execute hooks) that saves, deletes or imports another
  collection no longer leaves the request waiting forever: that change runs inside the one that
  ran the hook. The outer change checks the collections again afterwards and fails, rather than
  save over a collection a hook changed under it. Other collection changes still wait their turn,
  and restoring a backup from a collection hook is refused instead of waiting.
- An automation's **Find records** step checks its sort against the collection when the
  automation is previewed or saved, as it already did for the filter, so an unknown sort field is
  reported on the step instead of failing when the automation runs.
- Importing collections: a column that a view reads can be renamed (or dropped) in the same
  import that updates the view's query, also when a new view reads the updated one; a view of
  the import is no longer refused for being made again from its old query in between (it is
  rebuilt from it only when that still works). Views that read other views are dropped and made
  again in the order PostgreSQL allows, where a change to a table failed for some of them,
  depending on the order of their ids.
- A partial index whose condition names a column the collection doesn't have is refused as a
  validation error on `indexes`, not a server error from the database, and the flag of a system
  field can't be cleared by an update (which then allowed renaming or removing the field).
- A failure notice that could not be queued because the database refused the write for a moment
  is tried again (after 1, 2, 4, 8 and 15 seconds) instead of only being logged. (The retries of
  a job itself are carried by the queue, which records them until it succeeds.)
- Importing collections: imports whose final set of views is valid no longer fail on the order the
  views are written in or on views the import leaves out. A new view that reads an existing view
  the import re-points is made after it, and a view the import doesn't mention that reads a view
  it changes (or a table) is dropped and made again from its own query, instead of refusing the
  import.
- **The settings an instance holds can no longer go back to an older version (#120):** every change that is written to the settings now also raises a revision stored with them (the `settingsRevision` parameter, in the same transaction), and an instance publishes settings, whether it just wrote them or read them after another instance's change, only if their revision is not older than the one it holds. Before, a snapshot read just before a change (a role being demoted, say) could reach an instance's copy after it and give the old value back until the next change. An instance also reads the settings again once a minute and, if the database holds an older revision than it does (the database was restored from a backup outside the instance), takes the database's state, so such a restore applies within a minute without a restart. Nothing to do on upgrade: settings stored before have revision 0, and the first change after it writes the first number.

### Security

- **Rate limits.** An IPv6 client is counted per /64 network (the smallest a provider assigns one
  subscriber), so a client can't start over with a new counter by changing the last 64 bits of its
  address. When the table of counters is full of running windows, the oldest tenth is dropped to
  make room, instead of leaving new clients uncounted.
- Restoring a backup reads at most 64 MiB of its manifest (a manifest lists the tables and columns), and refuses a larger one.
- `lettre` (the SMTP client) is updated to 0.11.24, which fixes RUSTSEC-2026-0562: a panic on an
  `EHLO` reply line of only white space, which a mail server could use to stop the task that
  sends mail.

### Upgrading

- Viewers see less in `GET /api/settings` (see Changed): a dashboard or script that reads the
  SMTP host, the S3 details or the proxy addresses with a viewer's token gets empty values; use
  a developer or admin token for that.
- Nothing to do for hooks or failure notices: the new limits are off unless set, and notice
  webhooks keep their addresses (an `https://` one is signed from its next save, and its
  receiver may verify the signature or ignore it).
- Rust embedders: `HooksConfig` has two new fields (`timeout_seconds`, `memory_limit_mb`) and
  `ServerConfig` one (`dev`); build them with `..Default::default()`.
- A job that calls an `http://` address with a credential header keeps running as it is; to
  save a change to it, move it to `https://` (or drop the header).
- Stop every instance before starting the new version, as for every upgrade: this version
  changes how settings and job schedules are stored, and an instance of 2.6 doesn't read the
  new form.
- The configuration file setup writes names the new
  settings only when they are set, so going back to 2.6 by restoring a backup keeps a file 2.6
  reads.
- The connection budget is unchanged (`18 + 5 × projects` per instance): the connections reserved
  for jobs are part of `database.max_connections`. While a job runs, API requests have 14 of the
  16 (3 of a project's 4); set `database.job_connections = 0` to keep all of them for requests and
  let jobs take theirs as they come, as before. Rust embedders building `DatabaseConfig` also use
  `..Default::default()` for its new field.

## [2.6.3] - 2026-12-12

**Security fixes for access rules and account recovery.** This release fixes
GHSA-r642-rwxx-37wj. Several of the fixes change behavior: read them before upgrading.

### Security

- **Access rules and account recovery (GHSA-r642-rwxx-37wj).** The fixes below, up to the
  dependency update, belong to one advisory. Read them before upgrading: several change behavior.
- **Another spelling of a field name no longer writes the field.** A body key such as `Role` or
  `Verified` set the field while rules and the other checks looked for `role` and `verified`, so
  a user could mark themselves verified, change their email or password outside those flows, or
  write a hidden field. Keys now name fields exactly, as in PocketBase. A client, hook or
  automation that relied on the case not mattering has to spell field names as they are.
- **`@request.body` in create and update rules covers modifier keys and uploads.**
  A rule saw the body as the client sent it, so `@request.body.role:isset = false` did not stop
  `role:autogenerate`, `credits+`, `roles+` or a file sent for the field, and
  `@request.body.price <= 100` let the string `" 1000"` through. Rules now see every field the
  body or an upload sets in the form it will be stored in, also in batch requests, and request
  hooks see `field:autogenerate` already resolved. A rule that relied on the old behavior now
  refuses such a write.
- **App users can't write hidden fields.** A create or update stored what
  a caller other than a superuser sent for a hidden field, although they can't read it. It is now
  ignored, in single and batch requests, uploads and OAuth2 `createData` included. An auth record's
  `password` stays writable, and hooks still set hidden fields. A client that relied on writing one
  has to go through a hook or a superuser.
- **`@request.context` says what a rule is checked for.** It was always
  `"default"`, so a rule such as `@request.context != "realtime"` or `!= "oauth2"` never refused
  anything. It is now `expand`, `realtime`, `protectedFile`, `batch`, `oauth2`, `otp` or
  `password` where those apply, as in PocketBase, and hooks find it in `requestInfo().context` (in
  Rust, `RequestInfo::context`, a new public field: build the struct with `RequestInfo::new`).
  Review rules that use it: they now take effect.
- **Linked OAuth2 accounts don't survive an account's recovery.** Someone who
  signed up with another person's email could link their own provider account to the record, and
  still sign in with it after the owner took the account over. As in PocketBase, marking a record
  verified (by password reset, email verification, one-time password, email change, an OAuth2
  sign-in with the same email, or a superuser or manager) now removes the accounts linked while it
  was unverified and, if there were any, signs the record out everywhere. An OAuth2 sign-in keeps
  its own link. Users link other providers again after verifying.
- **A password or session from before an account was verified no longer survives a
  one-time-password sign-in.** Someone who signed up with another person's email kept a working
  password after the owner signed in with a one-time password. Such a sign-in now signs the record
  out everywhere, and replaces the password unless MFA applies to every record (enabled, with no
  rule) or the password was that sign-in's first factor. Verifying by email link replaces it when password sign-in is off. Superusers are
  unaffected. Users who signed up with a password and first signed in with a one-time password set
  a new one through a password reset.
- **A sign-in request opened before a recovery can't link an account afterwards.** An OAuth2
  sign-in made with a session checks it again, with the record locked, before linking the provider.
- **`serde_json` and `url` updated** for RUSTSEC-2026-0649, -0650, -0659 (`serde_json`) and
  RUSTSEC-2026-0592 (`url`).
- **`lettre` updated to 0.11.26**, which fixes RUSTSEC-2026-0665 to -0669. The ones that reach
  slonbase's email (the message builder and the SMTP transport): line breaks in SMTP command
  arguments could inject SMTP commands, CR and LF in custom header names could inject headers, and
  converting line endings took quadratic time. The other two (`FileTransport::read`, and MIME
  boundaries on wasm32) are in parts slonbase doesn't build. The dependency audit in CI flags them.

## [2.6.2] - 2026-11-11

### Security

- **Cron job settings are only shown to those who can change them.** `GET /api/crons` returned
  every job's settings to every role: an SQL statement, an email's text and addresses, a
  cleanup filter, a URL. Viewers and developers now see that a job exists, its schedule and how it
  went, and admins see the settings of every job except the SQL statement, which only owners
  see (as only owners can change it).
- **Only owners can run an SQL job by hand.** "Run now" on a job of type *Run SQL* needed only the
  developer role, which let a developer start a saved statement with the SQL console's reach.
  Developers and admins still run every other type.
- **The history no longer keeps what a called URL answered.** A *Call a URL* run recorded the
  first 2 KB of the response body, readable by every role through the jobs' history. It now
  records the status and the size. The content of runs recorded before this change is no longer
  shown either.
- **Headers stay on the origin they were meant for.** The headers of a *Call a URL* job were
  dropped on a redirect to another host, but kept on a redirect to another port or from https
  to http. They are now sent only to the same scheme, host and port.
- **A job's name can't carry line breaks or other control characters.** The name is used in the
  subject of failure notifications.
- **An email job can run at most every 5 minutes.** A schedule such as `* * * * *` would have
  mailed its recipients every minute.

### Fixed

- **Settings saved at the same time no longer overwrite each other.** Cron jobs, API keys, roles
  and the other settings were saved by writing back a whole copy read earlier, so two saves
  made close together (for example several jobs created at once, or a job saved while another
  setting changed) kept only the last one. Saves now read the stored settings under a lock and
  apply each change on top of them, on every instance.

### Security

- **Updated the bundled SQLite used by `slonbase import-pocketbase`** (`rusqlite` 0.41.1 /
  `libsqlite3-sys` 0.39.1, SQLite 3.54.1) for CVE-2026-119375 (`RUSTSEC-2026-0459`). Building
  from source now requires **Rust 1.89 or newer** (was 1.88).

### Fixed

- **Lowering the number of automatic backups to keep takes effect immediately.** The limit
  (`backups.cronMaxKeep`) was only enforced after the next automatic backup, so lowering it left
  the older automatic backups in place until the next scheduled run. It is now also enforced
  when the setting is saved. Only automatic backups count towards the limit and are deleted by
  it; manual backups are never deleted, and the setting's help text now states this.

## [2.6.1] - 2026-11-09

### Security

- **A saved header value no longer follows a job to another address.** Editing a *Call a URL*
  job keeps its saved header values (shown hidden), but if the URL changes you now have to type
  the values again, so re-pointing a job can't send a saved `Authorization` header elsewhere.
  The same applies to a copy.

### Added

- **Start a cron job from an example.** The New job form has a row of examples that fill it in:
  delete records older than 30 days, ping a URL every 5 minutes (with two retries), a weekly
  email reminder, and (for owners, with the SQL console on) `ANALYZE` every Sunday. Nothing is
  saved until you press Make job.
- **Pause all cron jobs.** A "Pause all" switch on the Cron jobs page (setting
  `schedule.pauseJobs`, so every instance follows it) stops the jobs made in the dashboard from
  running on their schedule, for a maintenance window. "Run now" still works, a banner says
  they are paused, and jobs registered in hook files and the automatic backup are not affected.
  Resuming within the same minute still runs what is due.
- **Switch a cron job on or off, or duplicate it, from the list.** Each job made in the dashboard
  has an On/Off switch in the Cron jobs table (switching off always works, whatever else about
  the job has changed; switching on checks it again) and a Duplicate button that opens the
  editor with a copy ("Copy of …"), keeping the saved header values and webhook of the original
  (`copyOf` in `POST /api/crons`).
- **Cron jobs can tell you when they fail.** Set an email list (up to 10 addresses, through the
  mail settings) and/or a webhook (a public URL that gets a JSON `POST` with `event`, `job`,
  `error`, `attempts` and `at`) on a job. You get one message when it starts failing, after its
  retries, and one when it works again, not one every minute while it keeps failing. Runs you
  start with "Run now" don't send anything. A notice that can't be sent never fails the job. The
  webhook URL is treated like a header value: shown hidden after saving and kept when you edit
  the job. The API field is `notify` (`emails`, `webhook`).
- **Cron jobs made in the dashboard can retry.** A job can be set to try again up to 5 times when
  a run fails, waiting longer each time (the first wait is yours, 1 to 300 seconds; each next one
  is twice as long, at most 5 minutes). All tries are one run in the history, which says how many
  were made (`meta.attempts`, "after 3 attempts" in the failure). A failure that retrying can't
  fix, such as email not being set up, the SQL console being off or a refused address, isn't
  retried. The API fields are `retries` and `retryDelaySeconds`.

### Changed

- **Cron job history shows names and what a run did.** The History table listed a job's id
  (`user:a1b2c3…`) and left Details empty for the jobs made in the dashboard. It now shows the
  job's name and a summary of the run: records deleted, emails sent, the HTTP status, rows read
  or changed.

## [2.6.0] - 2026-11-09

You can make cron jobs in the dashboard now: Settings → Cron jobs → New job.

### Added

- **Cron jobs made in the dashboard.** Until now Settings → Cron jobs only listed the backup and
  the jobs a hook file registers with `cronAdd()` (as in PocketBase). Admins and owners can now
  make a job there, with a schedule (in the time zone of Settings → Backups) and a type. The
  first type is **Clean up records**: delete the records of a collection that match a filter
  (the API rules' syntax) and/or are older than some days, at most so many per run, with their
  files and cascades as when you delete them yourself. The editor shows the schedule in words,
  the next runs and how many records match right now. Jobs run once a minute they're due, on
  one instance, never twice at once, with a time limit, and their runs and results (how many
  were deleted) are in the history like the others. Developers can still run any job now. The
  API is `POST /api/crons`, `PATCH`/`DELETE /api/crons/{id}` and `POST /api/cron-preview`.
- **Cron job type: Call a URL.** A webhook or a health ping on a schedule: GET, POST, PUT, PATCH
  or DELETE with headers and a body, a time limit, and an optional status that counts as
  success (any 2xx by default). The status and the start of the answer are in the history.
  Only public addresses can be called: this server, private networks and cloud metadata
  addresses are refused when you save and again when it runs (every redirect is checked too, and
  a redirect to another host drops the headers). Header values (an `Authorization` token) are
  shown hidden after saving and kept when you edit the job.
- **Cron job types: Send an email and Run SQL.** *Send an email* sends a plain-text message to up
  to 10 addresses through the mail settings (SMTP has to be on; the editor says so otherwise).
  *Run SQL* runs a statement under exactly the SQL console's policy: the console must be on
  (`--sql-console`), it only changes data when writes are allowed (`--sql-console-writes`), and it
  runs as the console's role with its time limits. SQL jobs can only be made or changed by
  owners; the history records what a run did (rows, rows affected), not the rows it read.

## [2.5.3] - 2026-11-08

Schedules that can run on your own time zone, and a roles table that matches what is enforced.

### Fixed

- **Listing backups no longer fails (500) while a backup is being finished.** The list read the
  size of a file that had just been renamed from its temporary name, and the request failed;
  files that vanish while the folder is read are now skipped.
- **Schedules can be read on your own clocks.** Cron expressions (the automatic backup and the
  cron jobs of hooks) were always read in UTC, so `0 3 * * *` set on a machine in Auckland ran at
  16:00 there. The new `schedule.timezone` setting (Settings → Backups → Time zone, with a button
  for the browser's own zone) is `UTC` (the default, so **no existing schedule moves**) or a named zone such as
  `Pacific/Auckland`; it works the same on native installs and in Docker. Daylight saving time is handled the way Vixie cron does: a
  job at a fixed hour runs once when its time is skipped or repeated, and a job in every hour
  keeps to the clock. The dashboard shows each next run in that zone and in UTC.
- **The roles table in the dashboard was wrong about the SQL console.** Under Settings → Team it
  said developers could read with it; it has been for owners only since 2.4.0. The table is now
  computed by the server from the rules that enforce roles (`capabilities` in `GET /api/team`),
  so it can't disagree with them, and shows what each role can do in one clear matrix (one role
  at a time on a phone). The role pickers were also made readable on narrow screens.

### Changed

- **A new set of controls in the dashboard.** Buttons, fields, selects, switches and segmented
  controls are flat and a little rounder, in the same muted palette: a solid fill and a hairline
  border, no gradient or shadow. Checkboxes and radios use the tick of the project page: a soft
  accent fill with the mark drawn in, in the table's select-all, the export picker and the role
  chooser alike. Light and dark use the same shapes, and an installation's own accent colour
  still drives them.
- **Fixed on Settings → Login screen:** the Background control was narrower than its buttons, so
  "Image" stuck out of it; and the preview of the centered and minimal layouts showed a tiny card
  on a large empty background, and now draws the card closer.

### Packaging and project

- CI now runs the test suite on PostgreSQL 18 too (14 to 18), so "PostgreSQL 14 or newer" is
  tested on every major version, not only up to 17.

## [2.5.2] - 2026-11-08

**Safer releases and installs:** a software bill of materials and attestations with every
release, an installer that can be run again after a failure, a signing key only one job can use,
pinned workflow actions, and refreshed dependencies.

### Packaging and project

- **Every archive, package and container image now carries `LICENSE`, `NOTICE` and
  `THIRD-PARTY-LICENSES.md`** (the dashboard's libraries and fonts in full, and every Rust crate
  with its license and source). A check runs before anything is published.
- **The minimum Rust version is 1.88**, not 1.87: dependencies already needed it. CI now builds
  with the version `Cargo.toml` promises.
- **The installer can be run again after a failure.** It installs the slonbase package before
  creating anything in PostgreSQL, keeps the role's generated password in
  `/etc/slonbase/install.env` (root only) until setup succeeds, and a rerun reuses the role
  instead of stopping at "the role already exists". On Red Hat's family it adds password logins
  for its own role and database only, instead of switching every localhost rule to passwords.
  CI runs it in clean Ubuntu, Debian and Fedora containers: a failed package, a rerun after a
  failed setup, an upgrade that keeps the configuration, and a service that starts.
- **The apt and dnf repositories keep every supported line.** Instead of the five newest
  versions, they keep the newest three of each line that still gets fixes (2.5.x, and 2.4.x
  until February 7, 2027), so a 2.4 backport stays installable from the repositories however
  many 2.5 releases follow. `packaging/supported-lines.txt` lists the lines; CI checks it agrees
  with `SECURITY.md`.
- **Releases carry a software bill of materials and attestations.** Each release publishes
  `slonbase-<version>.spdx.json` (SPDX 2.3: the Rust crates and bundled libraries in the binary,
  with versions, licenses and checksums), and GitHub-signed attestations of where every archive,
  package and the container image were built and what they contain. Check them with
  `gh attestation verify` (see [Verify a download](docs/installation.md#verify-a-download)).
- **Releases are made with a pull request.** Actions → Prepare release opens "Release
  <version>": the version in `Cargo.toml`, the changelog section and its compare links (missing
  since 2.2.0, now rebuilt), the version pins in the docs and the home page, and, for a new
  minor, the supported lines and SECURITY.md's table. Merging it releases.
- **Every GitHub Action the workflows use is pinned to a commit**, with its version in a comment
  (`actions/checkout@3d3c42e… # v7.0.1`), so a moved tag can't change what runs in CI or in a
  release. Dependabot keeps the pins current.
- **The package signing key is used by one job only.** The Package repositories workflow signs
  the apt and dnf repositories in a job of its own, in the `package-signing` environment, and
  builds the page and the docs in another job that has no secrets. It also refuses to sign with
  any key but the published one, so a wrong secret fails the run instead of breaking
  `apt update` for everyone.
- **The support policy says what happens when minors come quickly:** each minor release keeps
  getting security fixes until three months after the next one came out, however many follow
  (2.4 until February 7, 2027, even if 2.6 comes sooner); fixes for an older line ship as its
  patch versions, never with features; there are no long-term support releases.
- Dependencies refreshed within their current versions (47 crates, among them `zip` 9.4,
  `flate2`, `encoding_rs`, `rustix` and the ICU crates); `cargo audit` reports nothing.
- The home page's binary install command no longer shows 2.2.0 when GitHub's API can't be reached.
- Home page layout: the deployment-layout tabs fit their content and sit centered over the
  diagram; on phones, the developer-experience section is centered like the others, and the
  "Choose … when" comparison cards stack in one column instead of three squeezed ones.
- The security policy supports 2.5.x and 2.4.x (until February 7, 2027); `SUPPORT.md`,
  `MAINTAINING.md`, `CODEOWNERS` and Dependabot configuration are new.

### Security

- **More tests, no problem found:** every OAuth2 provider preset is well formed (https endpoints, no
  credentials in URLs), and the upgrade test now carries a project across the upgrade and checks
  its data, its superuser and its separation from the main installation.

## [2.5.1] - 2026-11-07

A query time limit for slow views and heavy filters, and tests on PostgreSQL 14 to 17.

### Security

- **`database.statement_timeout`:** seconds after which PostgreSQL ends a query of slonbase's
  connections (0, the default: never; backups and restores are exempt). A view that is slow to read
  or a heavy filter no longer has to hold a pooled connection for as long as it runs.
- **More tests, no problem found:** imports that change schemas (type changes, dropped columns,
  invalid collections, dropped referenced collections) and failed replacements of uploaded files.
  CI now runs the tests on PostgreSQL 14, 15, 16 and 17.

## [2.5.0] - 2026-11-07

Following up the two audits: an open realtime stream now ends with its session, every API route
needs a deliberate role decision, and more tests that hold the line. See
[the security reviews](docs/security-review.md#following-up-the-audits-250).

### Security

- **A first OAuth2 sign-in that loses a race no longer leaves a record behind:** if linking the
  provider fails after the record was created, the record is removed.
- **Tests that hold the line, no problem found:** credentials of one installation (main, projects,
  tokens, API keys) mean nothing in another; hostile upload file names stay inside storage;
  backup extraction never writes outside its directory (zip-slip, absolute names, symlinks).
- **An open realtime stream no longer outlives its session.** A client subscribes with its token once and keeps
  receiving events; ending that session (revoking its tokens, changing its password) or deleting
  the account didn't stop the stream until the client disconnected. Each delivery now checks that the
  account still exists with the same token key, and closes the streams of those that don't. Found
  by a new test (`open_streams_follow_rights_changes`) that also checks a tightened rule stops
  the events. A test now also guards the role rules: every API route needs a deliberate
  decision in `roles.rs` (`POLICY`), so a new route can't be left out of the role checks unnoticed.

## [2.4.1] - 2026-11-07

Follow-up to 2.4.0's security hardening: a trusted proxy list, a bounded rate limiter, and tests that
were checked to fail when the protection they cover is removed.

### Security

- **The in-memory rate limiter stays bounded under a flood of distinct clients.** Before, once
  200,000 counters were all still running, every request rescanned the whole map (CPU) and new
  clients kept being added (memory). Now it sweeps at most once a second and, while full, doesn't
  track new clients (those already counted stay limited). Found by a test that hung.
- **`trustedProxy.peers`:** the addresses (IPs or CIDR ranges) of the proxies allowed to set the
  forwarded-address headers. When it is set, a request from any other address has its headers
  ignored, so a client can't forge its address to dodge rate limits and lockouts; trusted hops are
  skipped from the right. Health warns when headers are trusted but no peers are listed.
- **Tests that can fail:** the SQL console test expected a 403, which a console that is switched off
  also returns, so it would have passed with the role check removed; it now runs with the console on
  and fails without the check. Backup retries and the file swap of a restore (the old files must
  stay if it fails) are tested too.

## [2.4.0] - 2026-11-07

**Security hardening: safer defaults, checks that say when a setup is weak, and tests that hold
every path to the same rules.** Prompted by an outside review of the code.

### Upgrading

- **The sign-in lockout is now on, everywhere:** 10 failed password sign-ins per identity and
  address in 15 minutes. Installations that had it at 0 (the old default) are switched on once,
  at the first start of 2.4; turn it off again in Settings, Security, if you really need to
  (Health will warn).

### Security

- **Rate limits keep their total when the database fails.** With several instances, requests are
  counted in PostgreSQL; if that failed, each instance counted on its own, so three instances
  allowed three times the limit, and only a debug log said so. Now each instance counts its
  share of each limit (the limit divided by the live instances), the failure is logged as a
  warning, and Health reports it.
- **Health has security checks:** slonbase connecting as a PostgreSQL superuser, the lockout
  off, rate limits off or recently degraded, and an application URL without https.
- **The SQL console can run as a role of its own:** `--sql-console-role`
  (`SLONBASE_SQL_CONSOLE_ROLE`, `server.sql_console_role`) runs its statements with
  `SET LOCAL ROLE`, so it can have fewer privileges than slonbase, such as read-only access
  (see [configuration](docs/configuration.md#server-configuration)).
- **One test for every way to reach a record:** `tests/authz_matrix.rs` checks that list, view,
  counts, filters (through relations and `@collection`), forward and back `expand`, protected
  files, realtime, update, delete and batch all agree with the same rules, for a guest and two
  users.
- **Generated filter tests:** thousands of filters full of SQL and filter metacharacters are
  compiled, checking that a client's value never reaches the SQL text, only parameters, and
  20,000 random inputs that the parser and compiler never panic.
- **A restricted dashboard role could reach what it forbids by another route** ([GHSA-8g53-r6rc-fm83](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-8g53-r6rc-fm83); reported by two
  outside reviews, reproduced with tests before fixing; see the
  [security reviews](docs/security-review.md)). A developer could create a superuser (which
  starts as an owner) through the superusers collection's *id* or through a *batch*; a read-only
  *API key* could change its owner's password; an *import* could carry the superusers
  collection; the *SQL console* was open to developers and admins, and reads every table.
  Roles now apply to a collection however it is addressed, to every request in a batch and an
  import, API keys can't change the account they belong to, and the SQL console is for owners.
- Backups extract within the free disk space and a limit of entries, and a failed automatic
  backup is retried; a restore stages the files before the database changes; CI runs on pull
  requests and fails, rather than skips, without its database.
- A [threat model](docs/security.md): what slonbase protects and trusts, how each boundary is
  enforced and tested, and how to check a deployment. `SECURITY.md` invites independent review.

## [2.3.1] - 2026-11-07

**slonbase is now licensed under the Apache License 2.0.**

### Changed

- **License: Apache 2.0** (was MIT) for everything released from this version on, with an
  explicit patent grant. Versions up to and including 2.3.0 were released under MIT and remain
  available under it. The dependencies are all under permissive licenses. See
  [license and contributing terms](docs/licensing.md).
- **Contributions need a signed [CLA](CLA.md):** a bot asks on a first pull request. Contributors
  keep their copyright; the agreement licenses their work under Apache 2.0 and lets the
  maintainer license it under other terms in future. Everything released under Apache 2.0 stays
  under it; the maintainer may one day offer separately licensed commercial features or hosted
  services, which the CLA makes possible.

### Added

- [`NOTICE`](NOTICE) (third-party notices), a [trademark policy](TRADEMARKS.md) for the name and
  logo, a [license guide](docs/licensing.md), and the license named in the package metadata, the
  README, the site, `llms.txt` and the structured data.

## [2.3.0] - 2026-11-07

**Several instances, tested properly.** Running slonbase as a fleet, behind a balancer, behind
PgBouncer and with projects on other servers, was run for real (`scripts/fleet-test`, also in CI),
which found problems that are fixed here, and a [scaling guide](docs/scaling.md) now says what
works, what was measured and where the limits are.

### Added

- **`database.listen_url`** (`--database-listen-url`, `SLONBASE_DATABASE_LISTEN_URL`): a direct
  connection for `LISTEN/NOTIFY`, so slonbase works behind PgBouncer in transaction mode. Without
  it, behind such a pooler, instances started and answered requests but stopped sharing schema
  changes, settings, realtime events and rate limits, with no error.
- **Health checks for a fleet:** **sync** (each instance sends itself a notification every minute
  and shows an error, naming a transaction-mode pooler and the fix, if it doesn't arrive) and
  **connections** (PostgreSQL's connections in use against its limit, a warning from 80% and an
  error from 95%, since several instances and projects multiply them).
- **Sign out everywhere:** `POST /api/collections/{collection}/records/{id}/revoke-tokens` gives a
  record a new token key, so every token it holds stops working on every instance; a user may
  call it for themselves, a superuser for anyone. The dashboard's record menu has the action.
  (Tokens are stateless, so there is no per-device logout, as in PocketBase.)
- **[Scaling and deployment topologies](docs/scaling.md):** five layouts with diagrams (one
  instance; projects on several servers; a load balancer; PgBouncer; managed failover), the
  connection budget N × (18 + 5 × projects) with measured numbers, what is shared and what is per
  instance, sessions and sign-out across instances, upgrades, nginx, HAProxy and PgBouncer
  recipes, and the limits.
- **`scripts/fleet-test`:** several instances behind a balancer with no affinity, checking tokens,
  schema and settings propagation, shared rate limits, realtime forwarding and projects, run in
  CI directly and through PgBouncer.

### Changed

- **Idle project pools release their connections** after two minutes, so many projects don't each
  hold a few connections for nothing.
- **Pooler-safe session state:** the backup lock is a transaction lock on a dedicated connection,
  and the SQL console's and JavaScript hooks' `SET`s are `SET LOCAL` inside a transaction, so
  nothing leaks onto the next user of a pooled connection (a leak that was possible even without a
  pooler).
- A realtime subscribe request that was forwarded to an instance that has died answers after two
  seconds instead of five.
- The website's scale-out section and the documentation say what was tested, including the
  limits (connections, local files, no rolling upgrades).

### Website, documentation and discovery

#### Added

- **Easier to find, for search engines and for AI assistants:** a sitemap, a `robots.txt` that
  welcomes search and AI crawlers, canonical addresses and Open Graph cards on every page,
  structured data (software, FAQ, breadcrumbs, articles), a 404 page, `llms.txt` and
  `llms-full.txt` with every guide also served as Markdown (`/docs/<page>.md`), and an IndexNow
  ping on each deploy.
- New guides: [About](docs/about.md), [Features](docs/features.md), a five-minute
  [quickstart](docs/quickstart.md), [slonbase and PocketBase](docs/slonbase-and-pocketbase.md),
  [slonbase vs PostgREST](docs/slonbase-vs-postgrest.md) and the [benchmarks](docs/benchmarks.md).

#### Changed

- **slonbase is described as what it is now:** a backend platform on PostgreSQL (many projects,
  roles and API keys, an SQL console, designers, scale-out), compatible with the PocketBase SDKs,
  not "PocketBase's API on PostgreSQL". The README, the site, the package descriptions and the
  documentation lead with that.
- The documentation site uses the dashboard's colours, and passes the accessibility checks.

- **A new look for <https://slonbase.com>,** built from the dashboard's own colours, type and
  components, with a screencast of the real dashboard, every dashboard screen (the command
  center for projects, the SQL console, settings and the email designer included) and the
  benchmark numbers of 2.2.
- **Benchmarks of 2.2.0** against PocketBase 0.40.6 and PostgREST 16.5, with memory, binary size
  and start-up time (`bench/`; the runs are kept in `bench/published/2.2.0`). The binary is 22 MB
  on disk (10 MB to download), not the 8 MB the page said.
- The dashboard screenshots are taken, and the tour recorded, by `scripts/demo/run.sh`, from a
  seeded demo installation.

## [2.2.0] - 2026-11-07

**slonbase.com, and an installation that starts from a bare server.**

### Added

- **`install.sh`:** `curl -fsSL https://slonbase.com/install.sh | sudo sh` takes a Debian,
  Ubuntu, Fedora, RHEL, Rocky or Alma server to a working instance: it installs PostgreSQL when
  there is none (a 14 or newer; on RHEL 8 and 9 it enables the 16 stream and moves localhost
  logins from `ident` to passwords), creates a role and a database for slonbase with a generated
  password (never touching an existing role or database), adds the signed repository, installs
  the package and creates the first superuser. It prints each step and the sign-in at the end,
  takes its choices from environment variables (`SLONBASE_EMAIL`, `SLONBASE_DATABASE_URL`, ...)
  and is safe to run again. It is checked with ShellCheck in CI.
- **A guide from zero:** the installation guide starts with that command, then does each step by
  hand (PostgreSQL, the role and database, the package, the setup), and ends with a check that
  it works and a troubleshooting table. Docker and Docker Compose are their own sections.

### Changed

- **The project lives at <https://slonbase.com>** (the apt and dnf repositories, the docs and the
  page). Old `github.io` addresses redirect, so existing repository entries keep working.
- The documentation, README, site and every dashboard screenshot are brought up to date with the
  current release (the screenshots were from 2.0, before the layered surfaces); the package's
  post-install message says that a database is needed and points at the installer.

## [2.1.3] - 2026-11-07

**A leaner release pipeline.** The same binary as 2.1.2; only how it is built and published
changed.

### Changed

- **The apt and dnf repositories keep the five newest versions.** They carried every release,
  and their GitHub Pages deployment grew past the 1 GB limit, so publishing 2.1.2 to them
  timed out. Older versions stay on their [release pages](https://github.com/ayeshrodz/slonbase/releases)
  as `.deb`, `.rpm` and `.tar.gz` files and as Docker images.
- Releases build their packages once, and update the repositories once. CI no longer builds the
  packages or the image from source on every push (the release does, before it publishes), and
  its jobs that run slonbase share a single build.

## [2.1.2] - 2026-11-07

**A dashboard whose parts you can tell apart.**

### Changed

- **Layered surfaces.** The light theme's page is a soft grey with white cards, inputs and
  tables on it, and darker wells (table heads, code) in them; the sidebar is a step darker than
  the page; cards have a faint shadow. In the dark theme the cards and inputs are lighter than
  the page, and table heads lighter again. Before, the page and the cards were the same white
  (or the same black) and only hairlines told them apart.
- **Controls follow the accent.** Checkboxes, radio buttons and sliders take the installation's
  accent (they were always the browser's colour), as does the endpoint's method label.
  Status colours stay green, amber and red whatever the accent.
- **Settings → Mail: the preview is below the editor,** as wide as it, instead of beside it in
  half the width.
- **The overview's collections scroll** inside their card (with a filter once there are more
  than ten) instead of making the page as long as the list.

## [2.1.1] - 2026-11-07

**A dashboard that stays usable during bulk imports, and honest about logging.**

### Fixed

- **A bulk import made the dashboard laggy.** A batch holds a database connection for its whole
  transaction, and a project's pool is small (4 by default), so a few import workers took every
  connection and the dashboard's own requests waited behind them. Batches and uploads now take
  turns, using all but one connection of the pool; the rest wait, instead of failing on the
  pool's timeout, and one connection is always free for everything else.
- **The overview showed a confident low request count when request logging was off.** Requests
  are counted from the request logs, so with logging off (`logs.maxDays` of 0, as an import
  script may set) it counted nothing. The overview now says "Not logged" and links to the
  setting, Health warns, and the command center shows "No logs" on the installation.
- **Settings → Application had two save buttons** for the accent: its own, and the settings
  bar's. The accent is saved with the bar, like everything else; Reset preview stays.
- **App users → New auth collection** opened the dialog with the Base type. It starts with
  Auth now.

## [2.1.0] - 2026-11-06

**The rest of 2.0's plan: files, sign-in protection and a rate-limit tester.**

### Added

- **Lockout after failed sign-ins** (`security.loginLockout`): an identity that fails
  `attempts` password sign-ins from one address within `minutes` gets `429` until the window
  ends, even with the right password; a success clears the count. Shared by every instance.
  Off by default.
- **The interval between auth emails is a setting** (`security.authEmailInterval`, 60 seconds
  by default, 5 to 86,400): verification, password reset, email change and one-time
  passwords, per account.
- **Files:** `files.defaultMaxSize` sets the largest file for file fields without a size of
  their own (it was always 5 MB), and `files.thumbs` turns thumbnails off (the original file
  is served instead). Settings → File storage shows both, and each auth collection's session
  and protected-file token lifetimes; Team shows the superusers'.
- **A rate-limit tester:** Settings → Security & limits says which rule a request would meet
  (`POST /api/settings/rate-limits/explain`), with the same matcher the guard uses.

## [2.0.0] - 2026-11-06

**Settings in which every setting does something.** The Settings page is rebuilt: an
appearance with named accents, the application's name and images used everywhere, a sign-in
page of your own, an email designer, roles for superusers and API keys, a history of what
backups and cron jobs did, CORS, maintenance, and more of logs, storage and import. Each
installation (the main one and every project) has its own.

### Upgrading

Nothing needs doing: existing settings and superusers carry over. What behaves differently:

- **The API sends CORS headers**, allowing pages on any site, as PocketBase does; slonbase sent
  none before, so browsers refused cross-origin calls. To allow only some sites, list them in
  Settings → Security & limits (`security.allowedOrigins`).
- **Emails are put in a layout** (the logo, a card, the application's name and address), unless
  a template is a whole HTML document of its own. Turn it off, or change it, in Settings → Mail
  (`mailLayout.enabled`).
- **Every superuser is an owner** until you give them another role, so nobody loses access.
- **Two migrations** add `_slonbase.assets` (images, included in backups) and
  `_slonbase.job_runs` (the jobs' history). A backup made with 2.0 can't be restored by 1.x.
- `GET /api/crons` items have more fields (`description`, `next`, `kind`, `lastRun`);
  `GET /api/backups` items have `encrypted` and `auto`.
- The default accent is `sage` (the colour the dashboard already had); saved colours stay.
- For the Rust library API: `RequestAuth` has a `role` field, and `logs::cleanup` takes the
  maximum number of entries.

### Added

- **Settings, reorganized.** Sections are grouped (Workspace, Delivery, Operations,
  Protection, Data), with a dot on those with unsaved changes. Links to a section (from Health's
  checks, the command palette) keep working.
- **Appearance.** Settings → Application has cards for the color mode (system, light, dark;
  kept per browser) and thirteen named accents (Sage, Slate, Mauve, Clay, Sand, Teal, Ocean,
  Indigo, Rose, Forest, Amber, Plum, Graphite), each with a light and a dark tone that stay
  readable (WCAG AA) in either theme, or a color of your own, with a preview to try them before
  saving. The accent is the installation's: it applies before the first paint, on the sign-in
  page too, and each project has its own.
- **The application's name means something.** It names the browser tab (`Logs · Acme`), the
  sidebar and the sign-in page, besides emails.
- **Branding: images and logos.** Each installation keeps a library of images (PNG, JPEG,
  WebP, GIF, ICO or SVG, up to 2 MB, up to 100) at `/api/branding/assets`, and chooses its logo,
  its logo on dark backgrounds and its browser icon from it. Anyone may view an image (the
  sign-in page and emails show them); only superusers upload, rename or delete them, and an
  image the settings use can't be deleted. They live in the database, so they go with backups.
- **A sign-in page of your own.** Settings → Login screen sets its layout (beside the code
  panel, in a card, or alone), background (plain, a grid or an image), heading, line under it,
  logo, a notice (plain text), up to three links (`https:` or `mailto:`) and whether
  "powered by slonbase" shows, with a live preview of the real page.
- **A history of what ran.** Automatic and manual backups and cron jobs (hooks' `cronAdd` and
  the backups' schedule) record each run: when, what started it, how long it took, how it
  ended (with the error when it failed) and, for backups, the file, its size and whether it's
  encrypted. The last 500 runs of each job are kept (`GET /api/jobs/runs`).
- **Backups say whether they're encrypted** (`encrypted`, from the file's first bytes, in
  `GET /api/backups`) and whether they're automatic; the page filters them and shows when the
  next automatic one runs.
- **Cron jobs, at a glance:** each job's schedule in words ("every day at 03:00"), its next run
  and how its last run went (`GET /api/crons` has `description`, `next` and `lastRun`), with
  its history.
- **File storage shows where files are:** the directory on the server (or the bucket), the free
  space there, what the uploads take (measured in the background, by collection) and
  thumbnails, which can be cleared (`GET /api/settings/storage`).
- **CORS.** Pages on other sites may call the API, as with PocketBase; Settings → Security &
  limits can restrict that to some origins (`security.allowedOrigins`). Until now, slonbase
  sent no CORS headers, so browsers refused such calls.
- **More of Security & limits:** maintenance (the API answers 503 with your message to all but
  superusers and health checks), HTTPS only (`Strict-Transport-Security`, when the application
  URL is https), and the largest request (128 MB by default, now a setting).
- **More of Logs:** paths not to log (unless they fail on the server), slow requests logged as
  warnings whatever the minimum level, and a maximum number of entries.
- **Import & export:** choose which collections to export (system ones too, indented or not, to
  copy or download); an import shows, collection by collection, the fields added, changed and
  removed, the rules and indexes it changes, and what Replace would delete; and the settings
  can be exported and applied elsewhere (without passwords, secrets or images).

- **An email designer.** Settings → Mail edits the layout around every email and each auth
  collection's messages (verification, password reset, email change, one-time password, new
  sign-in alert) as HTML, with buttons to insert placeholders, a live preview of what the
  server would send (desktop or phone width, in a sandboxed frame that runs nothing), and a
  test send from the collection's own template (the dashboard used to always send the
  superusers').
- **A layout around every email** (`mailLayout`, on by default): the logo, a card in the
  accent's color, the application's name and address. A template that's a whole HTML
  document of its own isn't wrapped.
- **New placeholders in emails:** `{APP_LOGO}` (the logo, or the application's name),
  `{APP_LOGO_URL}`, `{ACCENT}` and `{RECORD:field}` (the recipient's fields, escaped; hidden
  fields, the password and the token key stay empty). `POST /api/settings/mail/preview`
  renders an email with sample values.

- **Roles for superusers.** Each superuser of an installation is an owner (everything, as
  before), an admin (everything but the team, restores and deleting projects), a developer
  (collections, records, files, the SQL console when it only reads, cron jobs) or a viewer
  (looks at everything but backups' files, changes nothing). Roles are checked for every
  request, extensions' routes included; everyone may still sign in, refresh their session and
  change their own password. There's always an owner. Settings → Team lists the superusers,
  adds them and changes their roles (`GET /api/team`, `GET /api/team/me`,
  `PATCH /api/team/members/{id}`).
- **API keys** (`sb_…`, sent as a bearer token): for scripts, CI and servers, each acts for the
  superuser who made it, with a role up to theirs, and optionally an expiry date and IPs it
  works from. Only a hash is kept; the key is shown once. They can't make file tokens
  (`POST /api/team/keys`, `DELETE /api/team/keys/{id}`).
- **Signing in to the dashboard with OAuth2:** the sign-in page shows a button per provider
  set up on `_superusers`; only existing superusers whose verified email matches get in.
- **App users:** Settings → App users shows the auth collections your application signs its
  users in with: how many users, which ways to sign in are on, which OAuth2 providers are
  configured, and the redirect URL to register with providers.

### Security

- **Uploaded images can't run anything.** An image's type comes from its bytes, not from what
  the upload says it is. SVG images with scripts, event handlers, animations, embedded
  documents, DTDs or links outside the file are refused, and every image is served with
  `X-Content-Type-Options: nosniff` and a sandboxing `Content-Security-Policy`.
- **Backups' files are for owners and admins**, however the request is made (with a file token
  too).

## [1.11.1] - 2026-11-06

**Each installation keeps its own SQL history, and every page has the same width.**

### Fixed

- **The SQL console's history was shared between the main installation and its projects.**
  Projects under the main installation's address share its browser storage, so queries run in
  one showed up in the history of every other. The history, the row limit and a collection's
  hidden columns are now kept per installation; the main installation keeps the history it has.
- **Pages had different widths:** the Projects page and the SQL console were wider (1,600px)
  than the other pages (1,320px), and a collection's pages (1,480px) in between. Every page is
  now up to 1,440px wide with the same margins; forms (API preview, rules, indexes, auth
  options) keep a readable 900px column inside it, and the records grid still uses the whole
  width.

## [1.11.0] - 2026-11-05

**A command center for every project, and an SQL console you can trust.** The main
installation's Projects page shows and controls every installation it hosts, live; projects can
connect a database on any PostgreSQL server; and the SQL console only reads unless allowed to
write, with limits, a schema browser and exports.

### Security

- **The SQL console only reads unless it's told it may write.** With `--sql-console` alone it
  now runs one read statement at a time (`SELECT`, `WITH`, `SHOW`, `EXPLAIN`, `VALUES`,
  `TABLE`) in a read-only transaction; `--sql-console-writes` (`SLONBASE_SQL_CONSOLE_WRITES=true`,
  `server.sql_console_writes`) lets it change data, as before. If you used the console to
  write, add that setting. Before, a read could end its read-only transaction and write after
  it (`SELECT 1; COMMIT; DELETE ...`), since several statements ran as one.
- **Console queries have limits:** rows are read through a cursor (1,000 by default, at most
  5,000 and 16 MB), statements stop after 30 seconds (it was 3 minutes) and after 5 seconds
  waiting for a lock, queries are at most 20,000 characters, two run at a time per instance,
  and each runs on a connection of its own that is closed afterwards. A query asking for a
  large table used to be read whole into memory before being cut to 1,000 rows.

### Added

- **A command center for projects.** The main installation's Projects page shows every
  installation it hosts, the main one included, updated every 5 seconds: fleet totals (running,
  requests, server errors, the slowest p95, data, records, realtime clients), requests per
  minute over the last hour with a line per installation, how traffic, storage and records
  divide between them, and a card (or a sortable table row) per installation with its
  sparkline, numbers, connections, database size and round trip, and configuration at a glance.
  A drawer per installation has its charts, its settings (application, sender, SMTP, backup
  schedule, log retention, rate limits), its connection, and restart, host names and delete.
  Projects have no such page: only the main installation sees and controls them all.
  `GET /api/projects/overview`, `GET/PATCH /api/projects/{name}/settings` and
  `POST /api/projects/{name}/restart` are the API behind it.
- **Projects on other PostgreSQL servers.** A project can connect an existing database by URL
  (`"databaseUrl"` in `POST /api/projects`, `slonbase project create --connect`, or **Connect a
  database** in the dashboard) instead of creating one on the main server. A database that
  already holds a slonbase installation keeps its data and superusers. The URL is stored
  encrypted with the settings key and never sent back; deleting the project leaves the
  database as it is. ([details](docs/projects.md#databases-on-other-servers))
- **A proper SQL console.** A table browser with each collection's columns (click to insert,
  or query a table in one click), an editor with line numbers, highlighting, Tab and
  Ctrl+/ (comment), the rows to fetch, and results below it: row numbers, column types, NULLs,
  a cell viewer, and errors that point at their line and column. Results export as Excel
  (`.xlsx`), CSV, TSV or JSON, or copy as CSV or JSON. `GET /api/sql` says whether the console
  may write, and its limits.

### Fixed

- **`slonbase rekey` with projects that have their own role.** It re-sealed the main database
  first and then read the projects' role passwords with the old key, so changing the key failed
  for those projects; it now reads them first.
- **Collections by their names in the SQL console.** `SELECT * FROM clients` works: the console
  searches the `slonbase` schema, where collections' tables are, before `public`.
- **The Health page's errors check no longer counts refused requests.** A 401 from an expired
  session or a 403 from the disabled SQL console is logged at the error level (as PocketBase
  logs it), but isn't something to fix; the check now counts server errors (5xx) and errors
  outside requests (hooks, crons, mail), and its link opens just those in the logs.

## [1.10.0] - 2026-11-05

**A dashboard that looks like the developer tool it is.** New type (IBM Plex Sans and
JetBrains Mono, with condensed capitals for titles), a status bar, the API URL on the
overview, neutral GitHub-like colours, flat buttons and far less motion.

### Changed

- **The dashboard, redesigned as a developer tool.**
  - Type in the manner of IBM's and JetBrains' tools: IBM Plex Sans for the interface, and in
    its condensed width, semibold and in capitals, for titles; JetBrains Mono for small-capital
    labels over sections, columns and figures, and for ids, collection names, numbers and code.
    They replace Ubuntu Sans and ship with the dashboard (168 KB). The wordmark stays
    lowercase.
  - A status bar along the bottom, as in an editor: whether the server answers, the PostgreSQL
    version and round trip, the API base and the version, refreshed every 30 seconds. The
    overview shows the API URL to point clients at, with a copy button, and the sign-in page
    shows the PocketBase SDK at work.
  - Neutral, GitHub-like colours: white and `#f6f8fa` in light, `#0d1117` ink, hairline
    borders and GitHub's status colours in dark; tighter corners, no decorative glow. The
    current item in the sidebar and tabs has a hairline and an accent marker.
  - Buttons are flat and exact: a hairline, a colour change on hover and a darker press, a
    2px focus outline; nothing lifts, scales or shines.
  - Far less motion: no page or title entrances, staggered lists, springy icons, pointer
    spotlight on cards, counting numbers or growing bars. Menus, dialogs, drawers and toasts
    still fade in briefly, and a changed row still flashes.
  - Still no serious or critical axe (WCAG 2 AA) violation on any checked screen, in either
    theme.
  - The documentation site and the project page use the same fonts, and the README's
    screenshots show the new dashboard.

## [1.9.0] - 2026-11-04

**Closer to PocketBase, and checked against it.** View fields are copies of their source
fields, as PocketBase makes them; VK completes PocketBase's sign-in presets; six answers that
differed from PocketBase's now match; health checks and single-record reads cost less; and the
dashboard passes an accessibility check, kept in CI with screenshot comparisons.

### Added

- **View fields copied from their sources.** A view column taken from a collection is a copy of
  that field: a select keeps its values, a relation its collection, a file field its options,
  and a collection's `id` under another name is a relation to it. Where each column comes from
  is PostgreSQL's own column origin, so joins, subqueries and CTEs work without parsing the
  query. Computed columns still get a field of their type (`count(*)` is now a whole number).
  Options set on the view's fields are kept, a hidden source stays hidden, and an auth
  collection's password hash is hidden text.
- **Files of view records.** A view record's file is served from the record it came from (the
  one with the same id, or else the one whose field holds that file name), after the view's
  rule and its own field are checked.
- **Sign in with VK**, the last of PocketBase's OAuth2 presets: every one is now there.
- **Dashboard checks in CI.** On a fresh install with a fixed data set, axe-core (WCAG 2 A and
  AA) runs on the sign-in page, overview, records, record editor, schema, rules and settings
  in both themes, and their screenshots are compared with committed baselines
  ([ui/test](ui/test/README.md)).

### Changed

- **Cheaper health checks.** The database probe is shared for a second: requests in that
  second (or while a probe runs) get its outcome instead of each running a query. An outage
  still shows within a second. 1.43 times the requests per second of 1.8 on the
  [benchmark](bench/README.md) (1.47 in alternating runs), now 1.14 times PocketBase's.
- **Cheaper single-record reads.** A record with nothing to change it on the way out (no view or
  enrich hooks, no `expand`) is written straight from its row, as lists are, and the column
  list is built in one buffer: about 136,600 instructions instead of 172,000, 1.13 times the
  requests per second with 32 clients in alternating runs, and 1.08 times with one.
- **Readable text everywhere in the dashboard.** Muted and small print, chips, statuses and links
  now reach a 4.5:1 contrast in light and dark mode (some were at 2.5 to 4.4:1), while fills,
  dots and charts keep their colours; the page-size select has a label.

### Fixed

Found by the [differential runner](compat/README.md#differential-runs), which now also covers sign-up, sign-in,
confirm tokens, rules for signed-in users, batches and error codes; now as PocketBase answers:

- A sign-in without identity or password names the missing fields (`validation_required`)
  instead of a bare 400.
- `auth-methods` also sends `authProviders`, `usernamePassword` and `emailPassword`, which
  older SDKs read.
- An invalid verification, password reset or email change token gets
  `validation_invalid_token` on `token`.
- Changing an email directly without manage rights gets `validation_values_mismatch`.
- A missing related record is reported together with the other field errors, not only once
  everything else is valid.
- Previewing a view whose query isn't a SELECT is a plain 400, as for queries the database
  refuses.
- A debug-only assertion in local storage panicked when the storage path itself contained `..`
  (release builds weren't affected).

## [1.8.0] - 2026-11-03

**Safer 1.7, and faster creates.** A security review of what 1.7 added, with three fixes;
records are created in one round trip (1.31 times as fast as in 1.7 on the benchmark); and the
realtime outbox reader is cheaper when idle and unaffected by long transactions.

### Security

From a review of what 1.7 added ([details](docs/security-review.md#what-17-added-180)):

- **View previews close their connection afterwards.** A previewed query that took a
  session-level advisory lock (`pg_advisory_lock()`) left it held on a pooled connection after
  the read-only transaction rolled back. Only superusers can preview, with the SQL console
  enabled.
- **More answers left uncompressed.** Besides `"token"`, any JSON answer with a key such as
  `accessToken`, `refresh_token`, `idToken`, `secret`, `clientSecret`, `password` or `apiKey` is
  never gzipped, so a custom route that signs users in is safe from BREACH whatever it calls its
  token.
- **A transaction left open no longer slows realtime.** The outbox reader scanned every event
  committed since the oldest open transaction began, on every read; it now looks up only the
  transactions it hasn't seen finish (two index lookups), whatever is left open.

### Changed

- **Creates in one round trip.** A create without an execute hook around it and without a
  create rule checked against the new record runs without BEGIN and COMMIT, which add two
  round trips and nothing else: 3,831 creates per second against 2,929 for 1.7.0 on the
  [benchmark](bench/README.md) (1.18 times in alternating runs on the same database), and 1.37
  times PocketBase's (1.72 times with asynchronous commits). Updates and deletes keep their
  transaction.
- **Realtime costs less when idle.** Each instance reads the outbox every 500 ms after
  activity, backing off to every 5 s while nothing happens (it was every 500 ms always); writes
  and notices still wake it at once. A commit that may have run SQL writes (a hook's
  `$app.db()` in a transaction) wakes it and the other instances too.

## [1.7.0] - 2026-11-03

**A new dashboard, and writes that commit in parallel.** The dashboard is redesigned from the
sidebar up; creating records is 1.64 times as fast as in 1.6; JSON answers are compressed;
view queries are previewed before they're saved; and every push is compared with PocketBase.

### Added

- **Previews of view collections.** `POST /api/collections/meta/dry-run-view` returns the
  fields and first rows a view's query would give, without saving it; the dashboard's view
  editor shows them as you type. It needs the SQL console (like saving a view), runs the query
  read-only with a 15-second limit, and refuses queries that can't make a view (PostgreSQL's
  error, or empty or repeated ids) with the reason.
- **Compressed JSON answers**: gzip, for answers over 1 KB, when the client accepts it. A page
  of 30 records goes from 14.5 KB to 2.2 KB for about 25 µs of CPU. Answers carrying a token or
  a secret are never compressed, so they can't be guessed from the compressed length (BREACH):
  sign-ins, refreshes, impersonation, file tokens, setup, Apple client secrets, and any JSON
  answer with a `"token"` key (a custom route's sign-in, say). `--no-compression` (or
  `server.compression = false`) turns it off.
- **A differential runner** (`compat/diff/run.sh`), run in CI on every push: PocketBase 0.40.5
  and slonbase side by side, the same seed and requests, the answers compared as JSON, plus
  1,000 fuzzed HTML documents through both servers' `:excerpt`.

### Changed

- **A redesigned dashboard.** One sidebar holds the sections, the collections (with a filter
  once there are many), the theme switch (light, dark or the system's) and the account; it
  folds to icons and becomes a drawer on small screens. The top bar and the separate
  collections panel are gone. A warm, muted palette (paper and stone neutrals, a sage accent,
  a charcoal dark theme) with soft shadows in place of borders; pill tabs; a calmer records
  grid; records open in a drawer beside the list instead of a dialog over it. The overview
  shows the day's traffic as a chart next to the greeting, the collections ranked by their
  records, and a health checklist; the sign-in page has a panel about slonbase beside the
  form. The default accent is now sage; an accent picked in the settings is kept.
- **Writes commit in parallel.** Realtime events used to be announced with a `pg_notify` in
  every write transaction, and PostgreSQL commits notifying transactions one at a time. Each
  instance now reads new events from the outbox by transaction snapshot (migration 15 adds
  each event's transaction id), woken at once by its own writes; other instances get one
  coalesced notification, sent outside the writes, and every instance also checks every
  500 ms. Creating records is 1.64 times as fast as in 1.6 ([benchmarks](bench/README.md)).
  Writes from other programs still reach realtime subscribers, as before.

### Upgrading

- **Several instances on one database: upgrade them all together** (stop the old ones, then
  start the new). Instances before 1.7 wait for the per-write notifications that 1.7 no longer
  sends, so they would miss realtime events written through a 1.7 instance.
- A reverse proxy that compresses responses itself should leave slonbase's uncompressed
  answers alone (see [deployment](docs/deployment.md#reverse-proxy)).

## [1.6.0] - 2026-11-02

**Fields and excerpts, as in PocketBase.** The `fields` parameter picks nested paths on every
JSON answer and makes plain-text excerpts of HTML, matching PocketBase's output; JavaScript
`record.set()` takes PocketBase's modifiers.

### Added

- **The `fields` parameter, as in PocketBase**: nested paths (`expand.author.name`,
  `meta.tags.label`), `*` for every key at a level (`*,expand.author.id`), and the
  `:excerpt(max, withEllipsis?)` modifier for plain-text excerpts of HTML
  (`fields=id,title,body:excerpt(200,true)`), on every successful JSON answer (auth, settings,
  collections, batch requests and custom routes too, where only records' top-level keys were
  picked before) and on realtime records. Excerpts match PocketBase's: compared on 5,300
  random HTML documents, and checked in CI against PocketBase's own excerpts of a corpus.
  HTML nested more than 512 elements deep can't be excerpted, as in PocketBase (whose parser
  stops there): the answer is then sent unpicked, and a hostile document costs a bounded
  amount of work.
- **Modifiers in JavaScript `record.set()`**, as in PocketBase: `tags+`, `+tags`, `tags-`,
  `views+`, `views-` and `code:autogenerate`, so `record.get()` sees the result; and
  `set("expand", ...)` / `get("expand")`.
- `$security.randomStringByRegex(pattern)` in JavaScript.

### Changed

- A `fields` parameter that can't be parsed (`body:excerpt(0)`, `id,(title`) gets a 400, as in
  PocketBase, where slonbase ignored it. A request that changes something gets it before the
  change is made (PocketBase makes the change, then answers 400).

### Fixed

- Expanding a relation gives every record an `expand` object, empty when nothing was found,
  and a multiple relation with nothing found no key, as PocketBase answers (`expand` was left
  out, and such relations were `[]`).

## [1.5.0] - 2026-11-02

**Autogenerate patterns, as in PocketBase.** A text field's `autogeneratePattern` takes any
regular expression, and the `field:autogenerate` modifier appends a generated value.

### Added

- **Any regular expression as `autogeneratePattern`**, as in PocketBase: `INV-[0-9]{6}`,
  `(draft|post)_[a-z0-9]{8}`, `\d{4}-\d{4}` and so on, where only `[charset]{n}` patterns
  were accepted before, so collections from PocketBase that use them import as they are. A
  pattern that can produce values the field refuses (too long, not matching its `pattern`) is
  reported when the collection is saved.
- **The `field:autogenerate` modifier** for text fields: the given value followed by one
  generated from the field's pattern, on create and update.

## [1.4.0] - 2026-11-01

**Every PocketBase sign-in provider but one.** Fifteen more OAuth2 providers, so slonbase now has
all of PocketBase's presets except VK.

### Added

- **15 more OAuth2 providers**, for the same presets as PocketBase: Box, Gitea/Forgejo
  (`gitea`), Gitee, Instagram (`instagram2`), Lark, Linear, LiveChat, mailcow, monday.com
  (`monday`), Notion, Planning Center (`planningcenter`), Strava, Trakt, WakaTime and Yandex,
  each with its logo in the dashboard. As with the others, only emails the provider has
  verified link accounts, and accounts the provider reports as inactive can't sign in.

### Fixed

- The PKCE verifier is only sent with the code when the provider uses PKCE (`pkce: false`
  turned off the challenge but still sent the verifier, which some providers refuse).

## [1.3.2] - 2026-11-01

**Every stored secret encrypted.** With an encryption key, OAuth2 client secrets and projects'
database role passwords are now encrypted in the database too, like the settings and the token
signing secret.

### Security

- **Encryption at rest covers every stored secret.** With an encryption key
  (`SLONBASE_ENCRYPTION_KEY`), OAuth2 client secrets in auth collections and the passwords of
  projects' own database roles are now stored encrypted too, besides the settings and the
  token signing secret: a database dump or a backup no longer reveals them. Existing ones are
  encrypted on the next start with the key, `slonbase rekey` covers them, and a restore checks
  that this installation's key opens them.

### Upgrading

- With an encryption key set, the first instance of this version to start encrypts the client
  secrets, which earlier versions can't read: upgrade every instance together (stop them all,
  then start the new version), not one at a time. Without a key, nothing changes.

## [1.3.1] - 2026-11-01

**A snappier dashboard.** Lists you've seen show at once, long pages scroll smoothly, deletes
are immediate, and rarely used pages load only when opened. Nothing changes in the API.

### Changed

- **A snappier dashboard.**
  - **Lists show at once:** a list you've seen shows instantly while the fresh one loads
    (kept in the tab's memory, forgotten when the signed-in account changes).
  - **Long pages scroll smoothly:** record pages go up to 500 rows, and pages over 80 draw only
    the rows in view and around them.
  - **Deletes are immediate:** deleted records go at once, and come back if the server
    refuses; saved values show in the table right away.
  - **Rarely used pages load when opened:** the schema diagram, Logs, Health, the SQL console,
    Projects and the API docs no longer download on the first visit.

## [1.3.0] - 2026-11-01

**Faster everywhere, and encrypted secrets.** Lists are 5 to 8 times faster than in 1.2 and
single records 2.85 times, with the dashboard cached between builds; and the settings and the
token signing secret can be stored encrypted in the database.

### Added

- **The settings and the token signing secret can be encrypted in the database**
  (`SLONBASE_ENCRYPTION_KEY`, `--encryption-key` or `server.encryption_key`: 32 characters,
  AES-256-GCM). A database dump, a read-only role or a backup then reveals neither the
  settings' secrets (SMTP password, S3 keys) nor the secret every token is signed with.
  Existing installations are encrypted on the first start with a key, and tokens stay valid.
  Without the key, or with another one, slonbase refuses to start and says why; a restore the
  key can't read is refused. `slonbase rekey --to <key>` changes the key (or removes it) for the
  main installation and every project. The format is PocketBase's `PB_ENCRYPTION`, so an
  import with the same key brings PocketBase's encrypted settings along. See
  [encrypting the settings](docs/configuration.md#encrypting-the-settings).

### Performance

Lists are 5 to 8 times faster than in 1.2, single records 2.85 times, on the same machine and
data; against PocketBase 0.40.5, lists are 3.3 to 5.3 times faster at about a tenth of its p99
latency ([benchmarks](bench/README.md)). What changed:

- **A fast allocator in the release binaries.** They're static musl builds, whose allocator
  serializes threads on every allocation; the binary now uses mimalloc (programs using slonbase
  as a library keep choosing their own).
- **Prepared statements** for SQL that repeats, once per connection, so PostgreSQL stops
  parsing and planning the same queries. SQL seen once runs as before, so a stream of distinct
  filters can't fill the caches; each connection keeps at most 256, dropped when collections
  change. List pages pass their limit and offset as parameters, so pages share a statement.
- **List totals are kept until data changes.** Counting every matching row was most of a
  list's cost. A total is reused only for the same query and caller, while no data changed
  (from any instance or program: the realtime triggers report every change), and for 5 s at
  most; never for view collections or filters on the time (`@now`, `strftime()`).
- **Lists are written straight from the rows** when no hook, `expand` or `fields` changes them:
  the same bytes, without building a map per record.
- **The dashboard is cached for good** between builds: a repeat visit loads 2 files instead of
  revalidating 33, and the page preloads every module.

### Fixed

- A list hiding emails (`emailVisibility`) no longer moves another field into the email's
  place in each record; the fields keep their order.

### Upgrading

- No migrations. Set the encryption key only once every instance runs this version: older ones
  can't read encrypted settings.

## [1.2.0] - 2026-10-31

**Downloads from the bucket, and six more sign-ins.** File downloads can come straight from S3
through short-lived signed URLs; Bitbucket, Twitch, Spotify, Patreon, Kakao and X join the
OAuth2 providers; and the auth email throttle from 1.1.0 now holds across instances.

### Added

- **Six more OAuth2 providers:** Bitbucket, Twitch, Spotify, Patreon, Kakao and X (`twitter`),
  with their logos in the dashboard. As with the others, only emails the provider verifies are
  used: Spotify's aren't verified and X gives none, so signing up with those needs an email
  from the client (`createData.email`, unverified), as with Microsoft. Bitbucket and X get the
  client's credentials with HTTP Basic authentication, as they require, and X needs PKCE (on by
  default).
- **Downloads straight from S3** (`s3.presignedDownloads`, off by default): file requests are
  answered with a redirect to a short-lived signed URL of the bucket, after slonbase's usual
  checks (protected files, thumbnails, the download hook), so file bytes no longer pass through
  the server. The bucket answers with the same type, disposition and caching. See
  [configuration](docs/configuration.md#file-storage-in-s3).

### Changed

- **The auth email throttle holds across instances.** The verification, password reset, email
  change and OTP request endpoints send each account at most one email of each kind per minute
  (since 1.1.0); the count is now kept in PostgreSQL, so instances sharing a database share it
  too, as they do the rate limits. Before, each instance counted on its own. (If the database
  can't be reached, an instance counts in memory.)

### Upgrading

- Replace the binary or the image; system migration 14 runs on start and adds the
  `_slonbase.mail_sent` table (unlogged). Nothing else changes until you turn on
  `s3.presignedDownloads` or configure a new provider.

## [1.1.0] - 2026-10-30

**A security release.** A review of the whole platform, with a dependency audit and attacks on a
running server, found six problems, all fixed here (the details are in the
[security review](docs/security-review.md#the-platform-110)). The serious one: a client's filter
could read, one yes-or-no answer at a time, records of collections it isn't allowed to list and
emails that accounts hide. Upgrade soon.

### Security

- **Filters only see what the client may list (high).** In a client's filter or sort, relation
  paths (`author.email`) and `@collection` lookups apply the related collection's list rule, and
  a collection only superusers can list contributes nothing. An auth record's `email` counts as
  empty unless the record shows it (`emailVisibility`) or it's the caller's own. Before, a guest
  could read a superusers-only collection's values through a public collection related to it,
  and hidden emails through relations, lookups or a listable auth collection. API rules still
  reach every collection.
- **No more inbox flooding (medium).** The verification, password reset, email change and OTP
  request endpoints send each account at most one email of each kind per minute, whoever asks.
  A repeated OTP request answers with the id of the code already sent.
- **Thumbnails are generated a few at a time (medium)**, so parallel requests for thumbnails of
  large images can't exhaust the memory.
- **Protective headers on every response (low):** `X-Content-Type-Options: nosniff`,
  `X-Frame-Options: SAMEORIGIN` and `Referrer-Policy: strict-origin-when-cross-origin`, and a
  content security policy on the setup page that allows only its own script.
- **The health check no longer describes database errors (low)**, which could name internal
  hosts; the details are in the logs.
- **The request log redacts secrets in URLs (low):** file and download tokens, and OAuth2 codes.
- The dashboard links a URL field's value only when it's an `http` or `https` URL, and reads rich
  text with an inert parser.

### Upgrading

- No system migrations or configuration changes.
- These fixes tighten what clients can do, as [stability](docs/stability.md) allows for
  security fixes. A client filter that reached through a relation or `@collection` into a
  collection the client can't list now matches as if that collection were empty, and filtering
  or sorting by other accounts' hidden emails no longer works. If an app relied on either,
  make the related collection listable to those clients (its list rule), or do the lookup in a
  hook or with a superuser.
- A client asking for the same kind of email again within a minute gets the usual answer, but
  no new email.
- `GET /api/health` answers `Starting.` or `Database unavailable.` without details.

## [1.0.2] - 2026-10-30

**The 1.1.0 security fixes, for 1.0.** For installations staying on 1.0 for now: the fixes of
1.1.0, and nothing else (the details are in the
[security review](docs/security-review.md#the-platform-110)). The serious one: a client's filter
could read, one yes-or-no answer at a time, records of collections it isn't allowed to list and
emails that accounts hide. Upgrade soon, to this release or to 1.1.0.

### Security

- **Filters only see what the client may list (high).** In a client's filter or sort, relation
  paths (`author.email`) and `@collection` lookups apply the related collection's list rule, and
  a collection only superusers can list contributes nothing. An auth record's `email` counts as
  empty unless the record shows it (`emailVisibility`) or it's the caller's own. Before, a guest
  could read a superusers-only collection's values through a public collection related to it,
  and hidden emails through relations, lookups or a listable auth collection. API rules still
  reach every collection.
- **No more inbox flooding (medium).** The verification, password reset, email change and OTP
  request endpoints send each account at most one email of each kind per minute, whoever asks.
  A repeated OTP request answers with the id of the code already sent.
- **Thumbnails are generated a few at a time (medium)**, so parallel requests for thumbnails of
  large images can't exhaust the memory.
- **Protective headers on every response (low):** `X-Content-Type-Options: nosniff`,
  `X-Frame-Options: SAMEORIGIN` and `Referrer-Policy: strict-origin-when-cross-origin`, and a
  content security policy on the setup page that allows only its own script.
- **The health check no longer describes database errors (low)**, which could name internal
  hosts; the details are in the logs.
- **The request log redacts secrets in URLs (low):** file and download tokens, and OAuth2 codes.
- The dashboard links a URL field's value only when it's an `http` or `https` URL, and reads rich
  text with an inert parser.

### Upgrading

- No system migrations or configuration changes.
- These fixes tighten what clients can do, as [stability](docs/stability.md) allows for
  security fixes. A client filter that reached through a relation or `@collection` into a
  collection the client can't list now matches as if that collection were empty, and filtering
  or sorting by other accounts' hidden emails no longer works. If an app relied on either,
  make the related collection listable to those clients (its list rule), or do the lookup in a
  hook or with a superuser.
- A client asking for the same kind of email again within a minute gets the usual answer, but
  no new email.
- `GET /api/health` answers `Starting.` or `Database unavailable.` without details.

## [1.0.1] - 2026-10-28

**A fix for the Projects page.** The main installation's dashboard listed no projects on its
Projects page when there were some. Nothing else changes; upgrade by replacing the binary or
the image.

### Fixed

- **The dashboard's Projects page shows the projects again.** With at least one project, the
  page stayed empty below its description (the project switcher listed them, and the projects
  themselves worked): drawing a project's card failed on a name clash in the page's code.

## [1.0.0] - 2026-10-28

**slonbase 1.0.** A stability promise: within 1.x, upgrades don't break the API, configuration,
your data and backups, hooks, migrations or the Rust library, and a breaking change waits for
2.0. A documentation site with search, at ayeshrodz.github.io/slonbase/docs. And a dashboard
with new typography, set in Ubuntu Sans with one type scale, and micro-interactions throughout.

### Added

- **The stability promise** ([docs/stability.md](docs/stability.md)): what 1.0 keeps compatible
  within 1.x (the API, configuration, your data and backups, hooks and migrations, the Rust
  library, metrics), what it doesn't (the dashboard, message wording, slonbase's own tables),
  how deprecations and upgrades work, and which PostgreSQL versions and releases are supported.
- **A documentation site** at [ayeshrodz.github.io/slonbase/docs](https://ayeshrodz.github.io/slonbase/docs/):
  every guide and the changelog, with a sidebar, an outline that follows the reading position,
  search over every section (`/` or ⌘K), copyable code, and light and dark themes. It's built
  from `docs/` on each change, and the build fails on a link to a missing page or heading.
- **Platform templates ready for their catalogs** ([deploy/README.md](deploy/README.md)): the
  Coolify and Dokploy setups with their logos and catalog entries, the pull requests to submit
  them, and the steps to publish a Railway template.

### Changed

- **The dashboard's typography and motion:** it ships its fonts (Ubuntu Sans and Ubuntu Sans
  Mono, variable), so it looks the same everywhere instead of falling back to the system font,
  and every size and weight comes from one scale. The project's page, the documentation site and
  the setup wizard use the same fonts. Numbers line up in tables and stats, and code shows
  exactly what's typed (no `!=` drawn as `≠`). New
  micro-interactions: pages and titles settle in, cards light up their border under the pointer
  and lift, a pill follows the pointer across the navigation, indicators glide, primary buttons
  catch a sheen, icons respond (arrows nudge, plus turns, refresh spins), switches stretch,
  checkboxes draw their tick, menus and toasts arrive softly (toasts show their time left), and
  the live dot ripples. All of it is off when the system asks for reduced motion.
- The security policy: from 1.0, the previous minor release also gets security fixes, for three
  months after the next one comes out.

### Upgrading

- From 0.8, nothing to do: no system migrations, no configuration changes. Upgrades from older
  releases apply their migrations on start, as before; read their **Upgrading** sections.
- From here on, upgrades within 1.x don't break what [stability](docs/stability.md) covers.

## [0.8.0] - 2026-10-28

**Hardening, and a look at your schema.** Soak testing several instances that share a
database found that realtime delivery fell behind under sustained writes; it now keeps up (from
a p50 of 7 s, and growing, to 13 ms). Backups can be encrypted at rest, large files reach S3 in
parts, and S3 servers with a private CA work. The dashboard gains a Health page, with checks of
the installation and what to do about each, and an interactive diagram of the collections and
their relations.

### Added

- **A schema diagram in the dashboard** (`#/diagram`, in the top navigation and the Data panel):
  every collection with its fields, types, required and unique fields and record counts, and its
  relations as curves from the field to the collection it points at, with one-or-many ends,
  optional relations dashed and cascade deletes marked. Laid out automatically by dependency
  (referenced collections to the left) and arranged by hand from there, kept per browser. Hover or
  select a collection to light up its relations; the side panel lists what it references, what
  references it and its API rules, with links to its records, schema and rules. Find a collection
  or field, show every field, only the keys or only the names, include the system collections,
  tidy up the layout, pan, zoom, fit and use the minimap, and export it as PNG or SVG.
- **A Health page in the dashboard** (`#/health`, linked from the overview): checks of the
  installation with what to do about each (no recent backup, SMTP off, a local application URL,
  rate limits off, several instances with local file storage, errors in the last day, a slow
  database or a full connection pool), this instance's memory and realtime clients, the database's
  round trip, size, migrations and connection pool (with sparklines over the visit), the other
  instances sharing the database, and files and backups. Refreshed every 10 seconds, from the new
  `GET /api/system/status` (superusers).
- **Soak tests** (`soak/`): sustained mixed traffic on several instances sharing a database,
  failing on request errors, missed or late realtime events, memory growth, latency drift or
  leaked connections. CI runs them weekly.
- **A custom CA for S3 and other outbound HTTPS:** `--http-ca-file` (`SLONBASE_HTTP_CA_FILE`,
  `server.http_ca_file`) trusts a PEM bundle's certificates besides the public roots, for S3
  servers (and OAuth2 providers) with certificates from a private CA.
- **Encrypted backups:** with a backups encryption key (`SLONBASE_BACKUPS_ENCRYPTION_KEY`,
  `backups.encryption_key`), new backups are encrypted with AES-256-GCM before they're stored,
  locally or in S3, and anything changed or cut short fails to restore. Restores and uploads
  decrypt them; a plain backup uploaded to such an installation is stored encrypted.
  `slonbase decrypt-backup` turns one back into its zip.
- **Multipart S3 uploads:** files over 64 MiB, such as backups, are uploaded in parts, each
  retried on its own, so large backups no longer depend on one long request and can pass the
  5 GiB a single S3 upload allows. A failed upload is aborted, leaving no parts behind.

### Fixed

- **Realtime keeps up with sustained writes:** events were checked and sent one at a time, so
  under heavy writes their delivery fell seconds behind, and further each minute. They're now
  read in batches and checked several at a time (still in order for each client): in the soak
  test, from a p50 of 7 s (and growing) to 13 ms.

### Upgrading

- No system migrations this time, and nothing changes until you opt in.
- Backup encryption is off unless a key is set. With a key, new and uploaded backups are stored
  encrypted, and existing plain backups still restore. Keep the key somewhere other than the
  server: encrypted backups can't be restored without it.

## [0.7.0] - 2026-10-27

**Parity details, and Sign in with Apple.** Filters and rules gain `strftime()`, reproduced
exactly from SQLite (PocketBase's) and checked against it on tens of thousands of cases, while
staying fast on date fields. Sign in with Apple, with its client secret generator, and OpenID
Connect providers read from a validated `id_token`. Removing a file field deletes its files,
and `logs.maxDataSize` works. Also a new identity: slonbase now describes itself as what it is,
a backend built from scratch for PostgreSQL.

### Added

- **`strftime()` in filters and rules:** `strftime(format, [time-value, modifiers...])`
  formats a date as SQLite's strftime does, as in PocketBase, e.g.
  `strftime('%Y-%m', created) = '2026-01'`. Every format code, time value and modifier
  behaves as in SQLite 3.53 (PocketBase 0.40's), checked against it on tens of thousands of
  cases. On date fields the common formats compile to PostgreSQL's `to_char()`, so filtering
  stays fast. Function calls now take up to 10 arguments.
- **`logs.maxDataSize` works:** log entries whose data is larger keep the attributes that fit
  and are marked with `"__pb_truncated__": true`, as in PocketBase (16 KiB when it's 0), and
  messages are cut at 8,000 bytes. The dashboard's log settings have the field. Values below 0
  are rejected.
- **Sign in with Apple:** an `apple` OAuth2 provider, as in PocketBase. The user comes from
  Apple's `id_token`, verified with Apple's keys, and the name Apple sends only with the first
  redirect is kept for the sign-in (in the database, so it works across instances).
  `POST /api/settings/apple/generate-client-secret` signs the client secret Apple requires, and
  the dashboard's Apple provider form has a generator for it.
- **OpenID Connect sign-in from the `id_token`:** an `oidc` provider without a user info URL
  reads the user from the token response's `id_token`, as in PocketBase. The audience and
  times are checked; the `jwksURL` extra option verifies the signature (RSA or Ed25519 keys)
  and `issuers` limits the accepted issuers. The dashboard's provider form has both.
- **Removing a file field deletes its files:** when a collection change (through the API, an
  import, a hook or a migration) removes a file field, the field's stored files and their
  thumbnails are deleted once the change commits. Before, they stayed in storage with nothing
  referring to them (as they do in PocketBase). Renaming a field keeps them.

### Changed

- **slonbase on its own terms:** the README, the landing page, the docs, the package
  descriptions and `slonbase --help` now describe slonbase as what it is, a backend built from
  scratch for PostgreSQL ("Your whole backend, built on PostgreSQL"), rather than as
  PocketBase's API on another database. Compatibility with the PocketBase SDKs, hooks and
  migrations is unchanged, and is described in one place for people moving an app over.
- The docs are up to date with 0.6 (the design document's roadmap, stale version notes).
- OpenID Connect providers no longer need a user info URL (they're read from the `id_token`
  without one).

### Upgrading

- Two system migrations run on the first start: the `strftime()` functions, and a small
  unlogged table for the name Apple sends with its first redirect. Back up first, as for every
  upgrade.
- Removing a file field from a collection now deletes the field's stored files. Before, they
  were left in storage (with no way to reach them once the column was gone).
- Log entries larger than `logs.maxDataSize` (16 KiB by default) are now truncated, and messages
  are cut at 8,000 bytes.

## [0.6.0] - 2026-10-26

**Realtime for every change, and many instances behind any load balancer.** Realtime events now
come from the database itself, so changes made outside the records API (SQL, auth flows, other
programs) reach subscribers. Several instances can sit behind a plain round-robin load
balancer: realtime subscriptions find the client's instance, and rate limits are shared.
Also `@request.auth` relation paths, Prometheus metrics, and an upgrade test in CI.

### Added

- **Realtime for every change**, not only the records API's: auth flows (verifying an email,
  resetting a password, changing an email), SQL from hooks, migrations and the SQL console, and
  other programs writing to the collection tables now reach subscribers. A trigger on each
  table writes the event in the change's transaction (rolled-back changes still send nothing);
  existing tables get it when the upgrade runs. `SET slonbase.realtime = off` skips events in a
  session, for bulk loads.
- **Several instances behind any load balancer:** realtime no longer needs client affinity
  (a subscribe request reaching another instance than the client's stream is forwarded to it
  through PostgreSQL), and rate limits count the requests of all instances (in an unlogged
  table, only while more than one instance is live).
- **`@request.auth` relation paths** in rules and filters, as in PocketBase:
  `@request.auth.team.owner = @request.auth.id`, `@request.auth.groups.name ?= 'editors'`,
  `@request.auth.team.settings.open = true`. Checked against PocketBase.
- **Prometheus metrics** at `/metrics` on their own address (`--metrics-bind`, off by default):
  requests and durations by route pattern, database pool use, realtime clients and events,
  instances. See [monitoring](https://github.com/ayeshrodz/slonbase/blob/v0.6.0/docs/deployment.md#monitoring).
- CI tests upgrades in place from 0.1.0 and from the previous release.

### Fixed

- Email fields accept what PocketBase accepts: underscores inside domain labels
  (`a@my_host.example`) and a trailing dot; they now reject labels that start or end with `-`,
  empty labels (`x..com`) and IP addresses, as PocketBase does.

### Upgrading

- Two system migrations run on the first start: a realtime trigger on every collection table
  (each table is locked for a moment while it's added) and the tables for instances, forwarded
  subscriptions and shared rate limits. Back up first, as for every upgrade.
- Subscribers may get events they didn't before: for changes made with SQL or by other
  programs, and for auth flows such as email verification. Bulk SQL writes now produce one event
  per row; use `SET slonbase.realtime = off` in that session to skip them.
- With several instances, rate limits now apply across them, so a client gets the configured
  limit once, not once per instance. Raise the limits if you sized them for that.
- Records with an email that PocketBase rejects (such as `a@-x.com`) fail validation the next
  time they're saved.

## [0.5.0] - 2026-10-26

**Every PocketBase hook:** slonbase now has every hook PocketBase's JavaScript declares, from
the realtime and file hooks to `onModel*` and the execute and after-error hooks, plus the
`$dbx` query builder. The compatibility suite runs the same hooks and queries in PocketBase
and slonbase and checks they behave alike (48 tests). The few intended differences are listed
in [the migration guide](https://github.com/ayeshrodz/slonbase/blob/v0.5.0/docs/migrating-from-pocketbase.md).

### Added

- **Realtime, file, settings, backup and terminate hooks**, in JavaScript and Rust:
  `onRealtimeConnectRequest`, `onRealtimeSubscribeRequest`, `onRealtimeMessageSend`,
  `onFileDownloadRequest`, `onFileTokenRequest`, `onSettingsListRequest`,
  `onSettingsUpdateRequest`, `onSettingsReload`, `onBackupCreate`, `onBackupRestore` and
  `onTerminate`, with PocketBase's event properties. The compatibility suite runs the same
  handlers in PocketBase and slonbase. See the [differences](https://github.com/ayeshrodz/slonbase/blob/v0.5.0/docs/migrating-from-pocketbase.md)
  for the two that behave differently.
- **Collection request and batch hooks:** `onCollectionsListRequest`, `onCollectionViewRequest`,
  `onCollectionCreateRequest`, `onCollectionUpdateRequest`, `onCollectionDeleteRequest`,
  `onCollectionsImportRequest` and `onBatchRequest`, also checked against PocketBase.
- **Execute and after-error hooks:** `onRecordCreateExecute`, `onRecordUpdateExecute` and
  `onRecordDeleteExecute` wrap the write itself (code after `e.next()` runs after it, in the
  transaction); `onRecordAfterCreateError`, `onRecordAfterUpdateError` and
  `onRecordAfterDeleteError` report failed writes, including ones a failed batch undid. The
  collection versions (`onCollectionCreateExecute`, `onCollectionAfterCreateError`, ...),
  `onCollectionValidate` and `onBootstrapClear` too. Checked against PocketBase.
- **Generic model hooks:** `onModelCreate`, `onModelUpdate`, `onModelDelete`,
  `onModelValidate`, their `Execute` versions and `onModelAfter{Create,Update,Delete}{Success,Error}`,
  for records and collections (`e.model`), in PocketBase's order. With these, slonbase has every
  hook PocketBase's JavaScript has.
- `toBytes`, `readerToString` and `nullString()`/`nullInt()`/... for `DynamicModel` columns.
- **`$dbx` and the query builder:** `$app.db()` has PocketBase's dbx builder (`select`,
  `where`, joins, `groupBy`, `union`, `insert`, `upsert`, `update`, `delete`, the schema
  methods), `$dbx` its expressions, and `$app.recordQuery(collection)` reads records with it.
  The compatibility suite runs the same queries on PocketBase and slonbase.
- `$app.createBackup(name)` and `$app.restoreBackup(name)`.
- Realtime connections can have an idle and a maximum timeout, set by a connect hook.

### Changed

- `$app.db().newQuery()` runs with the search path `slonbase, public`, so unqualified names
  find collections first, then tables in `public`. A query naming a `public` table that
  shares its name with a collection now reads the collection; qualify it (`public.name`).
- `{{name}}` and `[[name]]` in `newQuery()` SQL are quoted as names, as in PocketBase.

### Fixed

- `$app.db().newQuery()` finds collections by their unqualified names (`SELECT * FROM posts`),
  as the extending guide's example does; they needed the `slonbase.` schema before.
- `$app.db().newQuery()` is faster: it compiled its regular expressions on every call.
- `toString()` of bytes decodes UTF-8 (it read them as Latin-1, so non-ASCII text came out
  garbled).

## [0.4.2] - 2026-10-26

New installations start with rate limits on, and dependencies with security advisories are
updated. Upgrading is recommended.

### Security

- Updated dependencies with RustSec advisories: `rustls` 0.23.46 (four advisories, among them
  a ServerHello downgrade and a decompression bomb), `rustls-webpki` 0.103.16 and
  `webpki-roots`/`webpki-root-certs` 1.0.11 (distrusted certificate authorities), `ctutils`
  0.4.6 (non-constant-time comparisons) and `tokio` 1.54.1 (unsound `AsyncFd` constructors).
- CI runs `cargo audit`, and a release waits for it, so a dependency with a known advisory
  can't be released.

### Changed

- **New installations start with rate limits on**, with the default rules (`*:auth` 2 requests
  per 3 seconds, `*:create` 20 per 5 seconds, `/api/batch` 3 per second, `/api/` 300 per 10
  seconds). PocketBase starts with them off. Existing installations, and imports from
  PocketBase, keep their setting.

## [0.4.1] - 2026-10-23

A security release: everyone on 0.4.0 should upgrade. It also adds ready-made setups for
hosting platforms.

### Security

Fixes from a [review of the authentication code](docs/security-review.md):

- The OTP attempt limit (5 wrong passwords) held for guesses sent one at a time only: guesses
  sent at the same time could all be checked. Each guess now takes an attempt before it's
  checked.
- Behind a proxy that adds its own `X-Forwarded-For` line rather than appending to the client's
  (e.g. HAProxy's `option forwardfor`), a client could choose the IP address that rate limits,
  `superuserIPs` and logs see. Every line of a trusted proxy header is now read.
- OAuth2 avatar downloads only reach public addresses (or the provider's own hosts), so a user
  who can set their avatar URL at the provider can't make slonbase fetch internal addresses.

### Added

- Ready-made setups for hosting platforms ([docs/platforms.md](docs/platforms.md)): a Render
  Blueprint (`render.yaml`, with a Deploy to Render button), Fly.io (`deploy/fly/`), Coolify and
  Dokploy templates (`deploy/coolify/`, `deploy/dokploy/`), and the steps for Railway.

## [0.4.0] - 2026-10-21

**Hooks parity:** most of what `pb_hooks` files use is now there: PocketBase's auth request
hooks, `onRecordEnrich`, `$template`, `$mails` and the record token methods. The
compatibility suite runs the same hooks in PocketBase and slonbase and checks they behave
alike.

### Added

- **Auth request hooks**, from JavaScript and Rust (`Hooks::on_record_auth_request`, ...):
  - `onRecordAuthRequest`: every sign-in, token refresh and impersonation, before the MFA
    check. Handlers can change the record in the response, `e.token` and `e.meta`, or throw.
  - `onRecordAuthWithPasswordRequest`, `onRecordAuthWithOAuth2Request`,
    `onRecordAuthWithOTPRequest` and `onRecordAuthRefreshRequest`, with the hook's data
    (`e.identity`, `e.password`, `e.oauth2User`, `e.createData`, `e.otp`, ...). Handlers can
    find the record their own way.
  - `onRecordRequestOTPRequest`, and the request and confirm hooks of verifications, password
    resets and email changes. A handler that doesn't call `e.next()` skips the action.
- **`onRecordEnrich`**: every record sent to a client (responses, batches, auth responses,
  expanded relations, realtime messages). Handlers can add keys and `hide()` or `unhide()`
  fields.
- **`$template`**: Go's `html/template` language, with `loadFiles()`, `loadString()` and
  `addFuncs()`. Output is HTML-escaped, but not by context like Go's: use `js` and `urlquery`
  inside scripts and URLs.
- **`$mails`**: `sendRecordVerification`, `sendRecordPasswordReset`, `sendRecordChangeEmail`,
  `sendRecordOTP` and `sendRecordAuthAlert`.
- Record token methods: `newVerificationToken()`, `newPasswordResetToken()`,
  `newEmailChangeToken()`, `newFileToken()` and `newStaticAuthToken()`.

### Fixed

- A panic in a JavaScript native function fails that call instead of stopping its runtime.

### Upgrading from 0.3

Install the new version as usual. Nothing changes in the database, and hooks written for 0.3
keep working.

## [0.3.0] - 2026-10-20

**Migrations:** slonbase runs JavaScript migrations, PocketBase's `pb_migrations` included, so
collections can live in code and reach every installation the same way. Each migration runs
in a transaction of its own. See
[docs/migrations.md](https://github.com/ayeshrodz/slonbase/blob/v0.3.0/docs/migrations.md).

### Added

- **JavaScript migrations**, compatible with PocketBase's `pb_migrations`: `*.js` files in the
  migrations directory (`--migrations-dir`, `slonbase_migrations` by default) that call
  `migrate(up, down)`.
  - The server applies pending migrations when it starts. Each runs in a transaction of its
    own, so a failing migration changes nothing; the server then waits, with the error as its
    status, and tries again.
  - Several instances apply each migration once. The applied list is kept in the database and
    in backups.
  - `slonbase migrate up|down|create|collections|history-sync|list`, with `--project`.
  - Automigrate (`--automigrate`, off by default) writes a migration for each collection
    change made in the dashboard or with the collections API.
  - PocketBase's own migration files, automigrate output and snapshots run as they are, and
    `import-pocketbase` marks PocketBase's applied migrations as applied.
- In hooks and migrations, `$app.save()` and `$app.delete()` take collections (and `save` the
  settings) as well as records, with `new Collection({...})`, `new Field({...})` (and
  `TextField`, `NumberField`, ...), `collection.fields.add/addAt/removeById/...`,
  `unmarshal()`, `$app.importCollections()` and `$app.findAllCollections()`.

### Fixed

- Importing collections (the dashboard's import or the API) creates view collections whose
  queries read tables created by the same import, and accepts PocketBase's exports with its
  system collections.

### Upgrading from 0.2

Install the new version as usual (with the package repositories, `apt upgrade` or
`dnf upgrade`).

- System migration 9 (the list of applied JavaScript migrations) applies on start.
- Nothing runs until there are migration files. The packages look for them in
  `/var/lib/slonbase/migrations`, the Docker image in `/data/migrations`, and projects in
  `<projects.path>/<name>/migrations`.
- Backups made with 0.2 restore as before; they leave the list of applied migrations alone.

## [0.2.1] - 2026-10-20

Package repositories, so `apt upgrade` and `dnf upgrade` bring new versions, and a new look
for the dashboard. Nothing changes in the database or the API.

### Added

- Signed apt and dnf repositories at https://ayeshrodz.github.io/slonbase/, updated with every
  release, so `apt upgrade` and `dnf upgrade` install new versions. They have every release since 0.1.0.
  See [installation](https://github.com/ayeshrodz/slonbase/blob/v0.2.1/docs/installation.md#debian-ubuntu-fedora-rhel-packages).

### Changed

- The dashboard has a new palette: cool neutrals, a muted indigo accent for buttons, tabs and
  charts, and muted colors for collections, field types, select values and status. Light and
  dark themes both. A custom dashboard accent from the settings still applies.

## [0.2.0] - 2026-10-19

**Projects:** one slonbase installation can now host several isolated projects. Each project is
a complete installation of its own, with its own collections, superusers, settings, files,
backups, logs and hooks, in a PostgreSQL database of its own on the same server. PocketBase has
no equivalent. See [docs/projects.md](https://github.com/ayeshrodz/slonbase/blob/v0.2.0/docs/projects.md).

### Added

- **Projects**, served under `/p/<name>/`, API and dashboard included. Point the SDK at
  `https://example.com/p/<name>`.
  - Superusers of the main installation create and delete them from the dashboard's Projects
    page, `slonbase project create|list|delete`, or `/api/projects`.
  - Creating a project makes its database, slonbase's system tables in it and its first
    superuser. If a step fails, everything is removed again.
  - Deleting a project asks for its name again and backs it up first. The backup is kept with
    the project's files.
  - Every instance on the main database serves every project, and changes reach all of them
    within moments.
- **Host names** for projects (`shop.example.com`), set from the dashboard,
  `slonbase project hosts` or `PATCH /api/projects/{name}`. Requests are routed by their
  `Host` header.
- **An own database role** for a project, as an option: a PostgreSQL role that owns the
  project's database, which the project connects with and nobody else can.
- Changing a project's hook files restarts only that project.
- A project switcher in the dashboard's top bar, and projects in the command palette.
- `--project <name>` runs `superuser` and `import-pocketbase` on a project, for example to
  move a PocketBase app into one.
- The `projects.path` (`--projects-path`, `SLONBASE_PROJECTS_PATH`) and
  `projects.max_connections` settings.

### Upgrading from 0.1

Install the new version as usual (see
[upgrading](https://github.com/ayeshrodz/slonbase/blob/v0.2.0/docs/installation.md#upgrading)).

- Two system migrations (7 and 8) apply automatically on start.
- The packages and the Docker image keep projects in `/var/lib/slonbase/projects` and
  `/data/projects`.
- Creating projects needs the database role to have `CREATEDB`, and `CREATEROLE` for projects
  with an own role: `ALTER ROLE slonbase CREATEDB CREATEROLE;`. Nothing changes until you
  create a project.
- The main installation opens one more `LISTEN` connection to its database, and each project
  adds up to `projects.max_connections` (4) plus one.

## [0.1.0] - 2026-10-17

The first release: a PocketBase-compatible backend on PostgreSQL.

### Server and setup

- A single static binary for Linux (amd64, arm64). It needs a PostgreSQL 14+ server, which isn't
  bundled.
- A first-run setup wizard (behind a one-time token) that tests the connection, creates the
  system schema and the first superuser, and switches to normal mode without a restart. Headless
  setup is available with `slonbase setup`.
- Configuration through flags, `SLONBASE_*` environment variables and a TOML file. Application
  settings live in the database and apply to every instance at once.
- System migrations run in one transaction under an advisory lock.
- Graceful stops and restarts that don't wait on realtime connections.
- Packages: `.deb` and `.rpm` with a hardened systemd service, a `.tar.gz`, and a multi-arch
  Docker image at `ghcr.io/ayeshrodz/slonbase`. Docker Compose runs it together with PostgreSQL.
- Commands: `serve`, `setup`, `health`, `superuser upsert|update|delete|otp`, and
  `import-pocketbase`.

### Collections and records

- Base, auth and view collections. Each is stored as a real PostgreSQL table in the `slonbase`
  schema.
- Field types: text, editor, number, bool, email, url, date, autodate, select, json, relation,
  file, geoPoint, password.
- Indexes, including unique and partial (`WHERE`) indexes.
- PocketBase's records API: list (paging, sorting, filters, `fields`, `skipTotal`), view,
  create, update, delete.
- API rules and filters with PocketBase's syntax:
  - relation paths, `@request.*`, `@collection.*` lookups, date macros and JSON paths;
  - the `:each`, `:length`, `:lower` and `:isset` modifiers, and `geoDistance`.
- `expand` for relations and back-relations, up to 6 levels, checked against each collection's
  rules.
- Batch requests (`/api/batch`) that run in one transaction.
- Collection import and export, and truncating a collection.
- PocketBase's validation error codes.

### Auth

- Superusers (`_superusers`) and auth collections.
- Sign-in methods:
  - password;
  - OAuth2: Google, GitHub, GitLab, Discord, Microsoft, Facebook and OpenID Connect, with PKCE;
  - one-time passwords;
  - MFA.
- Email verification, password reset and email change, plus impersonation.
- New-device sign-in alerts.

### Realtime and files

- Realtime subscriptions using PocketBase's SSE protocol. They support filters, `expand` and
  `fields`, and respect each subscriber's rules. Events reach every instance through PostgreSQL
  `LISTEN/NOTIFY`.
- File fields:
  - stored on disk or in any S3-compatible bucket;
  - MIME detection from content, and thumbnails;
  - protected files with file tokens;
  - HTTP range requests.

### Operations

- The admin dashboard at `/_/`: collections, the record grid and editor, the schema editor,
  rules, API previews, logs, the SQL console (off by default), and settings.
- Request and error logs, kept in PostgreSQL.
- Rate limits, superuser IP restrictions, and trusted proxy headers.
- Backups (manual and cron, on disk or in S3) and restores that apply to every instance.
- SMTP mail with PocketBase's templates.

### Extending

- JavaScript hooks (`*.pb.js`) with PocketBase's JSVM API:
  - record request, model, validation and after-success hooks;
  - collection and mail hooks;
  - `routerAdd` and `routerUse`, `cronAdd`;
  - `$app`, `$http`, `$security`, `$filesystem` and `$os`.
- A pool of QuickJS runtimes, with a restart when the hook files change.
- A Rust library API: hooks, routes, cron jobs and a record service, for building a custom
  binary.

### Migration

- `slonbase import-pocketbase` imports PocketBase 0.23+ data (a `pb_data` directory or a backup
  zip) without changing it:
  - collections, records, password hashes, superusers and OAuth2 links;
  - files and settings.

### Compatibility and performance

- A compatibility suite runs the official PocketBase JavaScript SDK against slonbase and against
  PocketBase 0.40.5 in CI.
- Benchmarks against PocketBase are in [bench/README.md](https://github.com/ayeshrodz/slonbase/blob/main/bench/README.md).

[Unreleased]: https://github.com/ayeshrodz/slonbase/compare/v2.8.7...HEAD
[2.8.7]: https://github.com/ayeshrodz/slonbase/compare/v2.8.6...v2.8.7
[2.8.6]: https://github.com/ayeshrodz/slonbase/compare/v2.8.5...v2.8.6
[2.8.5]: https://github.com/ayeshrodz/slonbase/compare/v2.8.4...v2.8.5
[2.8.4]: https://github.com/ayeshrodz/slonbase/compare/v2.8.3...v2.8.4
[2.8.3]: https://github.com/ayeshrodz/slonbase/compare/v2.8.2...v2.8.3
[2.8.2]: https://github.com/ayeshrodz/slonbase/compare/v2.8.1...v2.8.2
[2.8.1]: https://github.com/ayeshrodz/slonbase/compare/v2.8.0...v2.8.1
[2.8.0]: https://github.com/ayeshrodz/slonbase/compare/v2.7.5...v2.8.0
[2.7.5]: https://github.com/ayeshrodz/slonbase/compare/v2.7.4...v2.7.5
[2.7.4]: https://github.com/ayeshrodz/slonbase/compare/v2.7.3...v2.7.4
[2.7.3]: https://github.com/ayeshrodz/slonbase/compare/v2.7.2...v2.7.3
[2.7.2]: https://github.com/ayeshrodz/slonbase/compare/v2.7.1...v2.7.2
[2.7.1]: https://github.com/ayeshrodz/slonbase/compare/v2.7.0...v2.7.1
[2.7.0]: https://github.com/ayeshrodz/slonbase/compare/v2.6.3...v2.7.0
[2.6.3]: https://github.com/ayeshrodz/slonbase/compare/v2.6.2...v2.6.3
[2.6.2]: https://github.com/ayeshrodz/slonbase/compare/v2.6.1...v2.6.2
[2.6.1]: https://github.com/ayeshrodz/slonbase/compare/v2.6.0...v2.6.1
[2.6.0]: https://github.com/ayeshrodz/slonbase/compare/v2.5.3...v2.6.0
[2.5.3]: https://github.com/ayeshrodz/slonbase/compare/v2.5.2...v2.5.3
[2.5.2]: https://github.com/ayeshrodz/slonbase/compare/v2.5.1...v2.5.2
[2.5.1]: https://github.com/ayeshrodz/slonbase/compare/v2.5.0...v2.5.1
[2.5.0]: https://github.com/ayeshrodz/slonbase/compare/v2.4.1...v2.5.0
[2.4.1]: https://github.com/ayeshrodz/slonbase/compare/v2.4.0...v2.4.1
[2.4.0]: https://github.com/ayeshrodz/slonbase/compare/v2.3.1...v2.4.0
[2.3.1]: https://github.com/ayeshrodz/slonbase/compare/v2.3.0...v2.3.1
[2.3.0]: https://github.com/ayeshrodz/slonbase/compare/v2.2.0...v2.3.0
[2.2.0]: https://github.com/ayeshrodz/slonbase/compare/v2.1.3...v2.2.0
[2.1.3]: https://github.com/ayeshrodz/slonbase/compare/v2.1.2...v2.1.3
[2.1.2]: https://github.com/ayeshrodz/slonbase/compare/v2.1.1...v2.1.2
[2.1.1]: https://github.com/ayeshrodz/slonbase/compare/v2.1.0...v2.1.1
[2.1.0]: https://github.com/ayeshrodz/slonbase/compare/v2.0.0...v2.1.0
[2.0.0]: https://github.com/ayeshrodz/slonbase/compare/v1.11.1...v2.0.0
[1.11.1]: https://github.com/ayeshrodz/slonbase/compare/v1.11.0...v1.11.1
[1.11.0]: https://github.com/ayeshrodz/slonbase/compare/v1.10.0...v1.11.0
[1.10.0]: https://github.com/ayeshrodz/slonbase/compare/v1.9.0...v1.10.0
[1.9.0]: https://github.com/ayeshrodz/slonbase/compare/v1.8.0...v1.9.0
[1.8.0]: https://github.com/ayeshrodz/slonbase/compare/v1.7.0...v1.8.0
[1.7.0]: https://github.com/ayeshrodz/slonbase/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/ayeshrodz/slonbase/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/ayeshrodz/slonbase/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/ayeshrodz/slonbase/compare/v1.3.2...v1.4.0
[1.3.2]: https://github.com/ayeshrodz/slonbase/compare/v1.3.1...v1.3.2
[1.3.1]: https://github.com/ayeshrodz/slonbase/compare/v1.3.0...v1.3.1
[1.3.0]: https://github.com/ayeshrodz/slonbase/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/ayeshrodz/slonbase/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/ayeshrodz/slonbase/compare/v1.0.2...v1.1.0
[1.0.2]: https://github.com/ayeshrodz/slonbase/compare/v1.0.1...v1.0.2
[1.0.1]: https://github.com/ayeshrodz/slonbase/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/ayeshrodz/slonbase/compare/v0.8.0...v1.0.0
[0.8.0]: https://github.com/ayeshrodz/slonbase/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/ayeshrodz/slonbase/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/ayeshrodz/slonbase/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/ayeshrodz/slonbase/compare/v0.4.2...v0.5.0
[0.4.2]: https://github.com/ayeshrodz/slonbase/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/ayeshrodz/slonbase/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/ayeshrodz/slonbase/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/ayeshrodz/slonbase/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/ayeshrodz/slonbase/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/ayeshrodz/slonbase/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/ayeshrodz/slonbase/releases/tag/v0.1.0
