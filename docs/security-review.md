# Security reviews

slonbase's code is reviewed for security before major releases. This page lists what each
review found and fixed, what it checked and found sound, and what it leaves as advice. Every
problem was reproduced, against a running server or with a test, before it was fixed, and the
tests stay in the suite.

To report a problem, see the [security policy](../SECURITY.md).

- [Access rules and account recovery (2.8)](#access-rules-and-account-recovery-28): what rules
  see of a write, hidden fields, the request context, and accounts taken before they are verified.
- [Automations, events and hook files (2.7)](#automations-events-and-hook-files-27): record
  triggers, signed webhooks, templates sent through the API, settings pages and limits of hook
  code.
- [Dashboard cron jobs (2.6)](#dashboard-cron-jobs-26): what the job types can reach, who can see
  and run them, and how settings are saved.
- [Following up the audits (2.5.0)](#following-up-the-audits-250): open streams, route coverage,
  isolation between installations, file names and archives.
- [Defaults and degraded modes (2.4.0)](#defaults-and-degraded-modes-240): rate limits when the
  database fails, the lockout default, the SQL console's privileges, and authorization tests.
- [What 1.7 added (1.8.0)](#what-17-added-180): view previews, response compression and the
  outbox reader.
- [The platform (1.1.0)](#the-platform-110): the data API, files, email, the dashboard and
  everything around them.
- [Authentication (0.4.2)](#authentication-042): tokens and every way of signing in.

## Access rules and account recovery (2.8)

A review of what API rules are given to decide on, and of how an account passes to the owner of
its email. The findings are published together as GHSA-r642-rwxx-37wj. Each was reproduced with a
test before it was fixed.

### 1. What a write sets got past `@request.body` (high)

Create and update rules saw the body as the client sent it, while the write read it differently.
`@request.body.role:isset = false` did not stop `role:autogenerate`, `Role`, `credits+` or a file
upload, and a limit on a number did not stop the same number sent as a string. Spelling a field
differently also got past the checks on `verified`, `email`, `password` and hidden fields. Keys
now name fields exactly, and rules see each field set in the form it will be stored in, resolved
against the row the write locks.

### 2. Hidden fields could be written (medium)

A create or update stored what a client other than a superuser sent for a hidden field. That input
is now ignored wherever it enters. Hooks still set hidden fields.

### 3. `@request.context` was always `default` (medium)

A rule that excluded `realtime`, `expand` or `oauth2` never refused anything. The context is now
set everywhere a rule is checked.

### 4. OAuth2 links outlived an account's recovery (medium)

Someone could sign up with another person's email, link their own provider account, and keep that
sign-in after the owner recovered the account. A record that becomes verified now loses the links
made before and, if it had any, is signed out everywhere. A sign-in request opened before the
recovery could also link an account after it; the session is now checked again with the record
locked.

### 5. A password or session outlived a one-time-password sign-in (medium)

The same setup left a password, or a session, working after the owner signed in with a one-time
password. That sign-in now ends every session and replaces the password, unless MFA applies to
every record or the password was its first factor, as does verifying by email link while password sign-in is off.

### Left as advice

- With password sign-in on, verifying by email link keeps the password and sessions, as
  PocketBase does. An owner who did not sign up should not confirm a verification email, and can
  take the account over with a password reset.
- A request already under way when its session is revoked still completes, apart from linking an
  OAuth2 account.

## Automations, events and hook files (2.7)

Everything 2.7 adds was reviewed against the code before the release: automations of steps,
email templates, automations started by a record's change, signed webhooks, the template send
API, settings pages and step functions of hook files, the limits of hook code and development
mode. The finding below was reproduced with a test before it was fixed.

### 1. An idempotency key was shared between callers (low)

`POST /api/templates/{id}/send` with an `Idempotency-Key` queued nothing when the key had been
used before for the same template, whoever had used it and whatever they had asked for. A second
superuser who used the same key (a key such as `order-1` is easy to share by accident) had their
emails silently dropped while the answer said `duplicate`, and a retry with other addresses or
other data was taken for the first request. A key now belongs to the caller who used it, and the
same key with a different request is refused with `422`, queuing nothing.

### Checked and found sound

- **What a record's change can reach.** The outbox never holds a collection's secret fields
  (password hashes, token keys), nor names them among the changed fields of an update, so neither
  steps nor webhooks see them. System collections and views can't start an automation, and steps
  can't read or write a system collection, so an admin can't reach `_superusers`, `_otps` or
  `_mfas` through an automation either.
- **Data from a record in a step.** A record's values can fill in a step's text, addresses and
  data, but never choose where a request goes (the scheme, host and port are those typed), never
  become SQL (a statement can't be a template), and are escaped in an email's HTML. A subject
  must come to one line, so no header can be added. Rendering is bounded in work and in size.
- **Loops.** What a run writes carries the chain of automations it came through, and no
  automation is started twice in a chain or beyond three, whatever writes in between. The
  chain is set per transaction by the server; an API client has no way to set or clear it.
- **Signed webhooks.** The signature follows Standard Webhooks (checked against its test
  vector); the secret is made by the server, shown once, sealed with the settings and never
  returned again (a masked value keeps it); redirects are not followed; the address is checked
  as every outbound request is (public addresses only, connected to as checked).
- **Templates sent through the API.** Developers and up; up to 10 addresses, each checked; data
  at most 64 KB; rendered and checked before anything is queued; 100 emails a minute per caller,
  counted in the database (shared by instances, refused when the counters can't be read).
- **Settings pages of hook files.** Values are in a private section of the settings (sealed,
  never in `/api/settings`); a secret, and a secret's default, is returned as a mask; values are
  checked against the declared form (type, options, 10 000 characters); developers read, admins
  and owners change.
- **History and queue.** The history keeps counts and statuses, never rows, answers or record
  data; what a run keeps for its next attempt is cleared when it ends and is never returned by
  the API. The job kinds an instance runs are listed for developers; queued payloads are not
  returned at all.
- **Development mode.** Error details are added for superusers only; SQL is logged to the
  process's own output, not to the logs shown in the dashboard; starting it bound beyond
  loopback is logged as an error.
- **Generated type definitions.** Collection and field names, select values and help texts are
  quoted or escaped, so a collection can't break the file out of its types.

### Advice

- An automation started by a record's change runs with the server's reach, so whoever can create
  or change records in its collection decides when it runs and with what data. A step that
  emails an address from the record, say, sends mail for anyone the collection's create rule
  lets in: keep such collections behind a rule or a rate limit.
- A webhook step with no payload chosen sends what the run is about, the changed record with
  it: every field that is not secret (hidden fields and emails whose owner hid them
  included). Choose the payload when the receiver needs less.
- The time and memory limits of hook code are off unless `hooks.timeout_seconds` and
  `hooks.memory_limit_mb` are set, as hook code had no limits before. Set them where hook files
  come from more than one author.

## Dashboard cron jobs (2.6)

Jobs made in Settings → Cron jobs (clean up records, call a URL, send an email, run SQL, with
retries and failure notifications) were reviewed against the code, and every finding below was
reproduced with a test before it was fixed.

### 1. Every role could read every job's settings (medium)

`GET /api/crons` is open to viewers and returned each job's full settings: an SQL statement, an
email's text and recipients, a cleanup filter, a URL and the notification addresses. Settings are
now shown to admins and owners only, and an SQL statement only to owners; viewers and developers
see that a job exists, its schedule and how it went.

### 2. A developer could run a saved SQL statement (medium)

"Run now" needs the developer role, which is right for every type except *Run SQL*: the statement
runs with the SQL console's reach, which is owner-only. Starting an SQL job by hand now needs an
owner too (scheduled runs are unchanged).

### 3. The history kept the content of a called URL's answer (medium)

A *Call a URL* run recorded the first 2 KB of the response body in the history, which every role
can read. A service called with an `Authorization` header can answer with private data. The
history now records the status and the size of the answer, and the content of runs recorded
before is not returned.

### 4. Settings saved at the same time overwrote each other (medium)

Settings were saved by writing back a whole copy read earlier. Twelve jobs created at the same
time left one. Everything that changes settings (jobs, API keys, roles, the settings API) now
goes through one function that reads the stored settings under a row lock and applies the change
on top of them, so concurrent saves, on one instance or several, are applied in turn.

### 5. Headers could leave the origin they were meant for (low)

The headers of a *Call a URL* job were dropped on a redirect to another host, but kept on a
redirect to another port or from https to http. They are now sent only to the same scheme, host
and port.

### 6. Smaller findings fixed in the same pass (low)

- A job name could contain line breaks, and it is used in the subject of failure notifications.
- An email job could run every minute; the minimum interval is 5 minutes.
- Looking up the host of a *Call a URL* job when saving it had no time limit; it gives up after
  5 seconds.

### Checked and found sound

- **Calls to this server and private networks.** Loopback, private, link-local (cloud metadata),
  shared, unique-local and IPv4-mapped IPv6 addresses are refused, including the odd spellings
  (`127.1`, `2130706433`, `0x7f.0.0.1`, `::ffff:127.0.0.1`); every address a name resolves to
  must be public and the connection goes to the addresses that were checked (no DNS rebinding);
  redirects are followed by hand and checked again. This applies to the failure webhook too.
- **Secrets.** Header values and the webhook URL come back masked and never appear in
  `/api/settings`, the jobs list or the history; a saved header is only kept while the URL is
  unchanged; errors carry no URL.
- **Who can change what.** Making and changing jobs is for admins and owners; *Run SQL* jobs are
  owners only, only with the SQL console on, and run through the console's own code path (its
  role, limits and read-only rule). Turning a job into another type counts as a change.
- **Email.** Recipients and subject are checked for control characters (no header injection),
  the body is escaped, at most 10 recipients a job and 50 jobs.
- **Clean up.** Never touches system collections or views, needs a filter or an age, deletes
  through the records service (cascades, files, realtime), and is capped per run.

## Following up the audits (2.5.0)

Two outside audits (27 distinct findings between them) were worked through; the
[advisory](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-8g53-r6rc-fm83) covers
the role bypasses fixed in 2.4.0. This pass added tests first, then fixes where a test failed.

### 1. An open realtime stream outlived its session (low)

A client subscribes once with its token and keeps the stream. Revoking the account's tokens or
deleting it didn't stop the stream: events the account could see kept arriving until it
disconnected. `open_streams_follow_rights_changes` failed with the leaked event; each delivery now
checks that the account still exists with the same token key, and closes the streams of those that
don't. A tightened collection rule already stopped events at once (the test holds that too).

### 2. Role rules had no completeness check (evidence)

The role rules are path patterns, so a new route could be left out of them without a failing
test. `POLICY` in `roles.rs` lists every API route with the lowest role that may use it; a test
reads the routes registered in `server.rs` and fails for a route without an entry or for a
changed answer. Checked by removing an entry and by loosening the console rule.

### 3. Tests that passed for the wrong reason (evidence)

The SQL console test expected 403, which a console that is switched off also returns, so it
passed with the role check removed. It now runs with the console on and fails without the check.
The batch checks had the same flaw and were fixed in 2.4.0. Both were verified by removing the
protection they cover.

### 4. A rate limiter that rescanned itself (low)

With 200,000 counters all still running, every request rescanned the map and new clients kept
being added. A test with 400,000 clients hung; the limiter now sweeps once a second and, while
full, doesn't track new clients.

### 5. A lost OAuth2 sign-in race left a record (low)

If linking the provider failed after the record was created, the record stayed. It's now removed.
Not reproduced by a test: the race needs two requests in the same instant, so this one is
reasoned, not demonstrated.

### 6. A slow view or query had no time limit (low)

A view that takes long to read (a test used `pg_sleep`) ran for its whole duration, twice per list
(the page and the count), holding pooled connections. New `database.statement_timeout` (seconds,
off by default, backups exempt) ends it; the test took 40 s without it and 3 s with 1 s set.
It's off by default so that long migrations and index builds aren't cut. (Since #220 it is 30
seconds by default, and that work lifts it in its own transaction.)

### Checked and found sound

- **Isolation between installations:** the superuser tokens and API keys of the main installation
  and two projects, against every installation (collections, superusers, project commands):
  only the credential's own installation answers.
- **Upload file names:** `../`, backslashes, absolute paths, NUL, CR/LF and encoded dots end up
  inside the record's directory or are refused; nothing is written outside the storage directory.
- **Backup archives:** entries with `..`, absolute names and symlinks never write outside the
  extraction directory.
- **CORS** allows every origin by default, which is safe here (tokens aren't cookies) and is
  documented; **OIDC** without a key set trusts the token endpoint over TLS, also documented.

- **Imports that change schemas:** a text column made a number, a dropped column, a good
  collection beside a bad one, and a dropped referenced collection: never a 500, applied whole
  or not at all, records stay readable.
- **A failed replacement of an uploaded file** (too big, not an image, too many files) changes
  nothing: the old file is still served and no file is left behind.
- **PostgreSQL 15 and 16** join 14 and 17 in the test matrix.

- **OAuth2 providers:** a test walks every provider preset: unique plain names, https endpoints
  (no code or token over plain HTTP), no credentials in a URL, and a user info URL unless the
  provider carries the user in its ID token. The sign-in flows themselves already had tests per
  provider family.
- **Upgrades with a project:** the upgrade test (oldest release and previous release, to this
  build) now creates a project when the old release has them, and checks after the upgrade that
  its data and superuser survive, that it stays separate from the main installation, that the
  main installation's token means nothing in it, and that it is listed as ready.

### Not yet checked

Nothing is open from the two audits. Independent review (see the security policy) is the next
source of findings.

## Defaults and degraded modes (2.4.0)

Prompted by an outside review of the source, which found the design sound and asked for
safer defaults, explicit degraded behaviour and more evidence for authorization.

### 1. Rate limits weakened when the shared counters failed (medium)

With several instances, rate limits are counted in PostgreSQL. When that failed, each instance
counted on its own, so N instances allowed N times the limit, and only a debug log said so.
Each instance now counts its share of the limit (the limit divided by the live instances,
rounded up), logs a warning once a minute, and Health reports the failure for 15 minutes.
Requests aren't refused outright: most limited endpoints need the database anyway, and refusing
everything would turn a database blip into an outage. `src/guard.rs`, with a unit test of the
shares.

### 2. The sign-in lockout was off by default (medium)

Rate limits count per address, so an account could be guessed at slowly from one address. The
lockout is now on by default (10 failed sign-ins per identity and address in 15 minutes) and
was switched on once for existing installations (migration 19, done in Rust because the
settings may be encrypted). It's keyed on identity and address so that nobody elsewhere can
lock a user out. `tests/guard.rs` (`lockout_is_on_by_default_and_upgraded`).

### 3. The SQL console had slonbase's privileges (low)

It's off by default, read-only by default and for superusers only, but it ran with the role
slonbase connects as. `--sql-console-role` now runs it as a separate, restricted role
(`SET LOCAL ROLE`), and Health warns when slonbase connects as a PostgreSQL superuser.

### 4. Authorization had tests per case, not per path (evidence)

`tests/authz_matrix.rs` now checks that list, view, counts, filters (through relations and
`@collection`), forward and back `expand`, protected files, realtime, update, delete and batch
agree with the same rules, for a guest and two users. `src/filter/compile.rs` compiles
thousands of generated filters full of SQL and filter metacharacters and checks that a client's
value only ever reaches PostgreSQL as a parameter, and 20,000 random inputs that the parser and
compiler never panic.

### 5. A restricted dashboard role could reach what it forbids by another route (high)

Published as the security advisory [GHSA-8g53-r6rc-fm83](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-8g53-r6rc-fm83) (CVSS 8.1, High; CWE-863, CWE-269, CWE-200;
affects 2.3.1 and earlier, fixed in 2.4.0).

Two outside reviews of the source reported it; each case was reproduced with a test before it
was fixed (`tests/roles_bypass.rs`, which failed first):

- **Role rules matched URL text.** A developer could create a superuser (which starts as an
  owner) with `POST /api/collections/pbc_3142635823/records`, the superusers collection's id,
  while the same request by name was refused. Role decisions now use the collection's name
  resolved from its id (`roles::canonical_path`).
- **Batch requests skipped the role.** The guard saw `/api/batch`; the requests inside ran as the
  superuser. Each request in a batch is now checked against the role before anything runs.
- **Imports could carry the superusers collection**, which a developer or admin may not change
  directly. Refused.
- **An API key could take over its own owner.** A key acts for its superuser, and every
  superuser may change their own password, so a read-only key could change its owner's password
  or end their sessions. API keys no longer get the things a superuser may do for themselves.
- **The SQL console was open to developers.** It reads every table, including password hashes
  and the signing secret, so a developer with the console on could read what signs tokens. It's
  owners only.

### 6. Smaller findings fixed in the same pass

- Backups extract to at most the free disk space (counted as bytes are written, not as the
  archive declares them) and a bounded number of entries.
- A failed automatic backup is retried (after 1, 5 and 15 minutes) instead of being skipped
  until the next scheduled time.
- A restore stages the restored files beside the storage before the database is restored.
- The in-memory rate limiter drops ended windows past 200,000 counters.
- CI runs on pull requests and fails, rather than skips, when the database isn't there.

### Checked and kept

- **A database lookup on every authenticated request.** It's what makes a password change,
  a deletion or "sign out everywhere" end a token on every instance at once; a cache would
  delay that. Kept, and documented in the [threat model](security.md).

## What 1.7 added (1.8.0)

A review, in November 2026, of the three things 1.7 added that handle untrusted input or
shared state: view previews (`POST /api/collections/meta/dry-run-view`, which runs SQL a
superuser types), gzip compression of JSON answers (whose safety against BREACH depends on
which answers it leaves alone), and the outbox reader that replaced per-write notifications.
It found three problems, which are fixed.

### 1. A previewed query could leave locks on a pooled connection (low)

Previews run in a read-only transaction that's rolled back, which undoes everything a
transaction can undo; but a session-level advisory lock (`SELECT pg_advisory_lock(1)`)
outlives the rollback, and the connection went back to the pool holding it. The dashboard
previews a view as it's typed, so a half-written query could leave locks behind for other
requests to wait on. Only a superuser can preview, and only with the SQL console enabled, so
this was no escalation, but a preview shouldn't change anything. The connection is now closed
after every preview, whatever the query did (`dry_run_view_leaves_no_session_state`).

### 2. A custom route's tokens could be compressed (low)

The answers left uncompressed were those on PocketBase's sign-in, refresh, impersonation,
file token, setup and Apple paths, and any answer with a `"token"` key. A JavaScript route
that signs users in and names its token otherwise (`accessToken`, `refresh_token`) would have
been gzipped, and so exposed to BREACH if a page reflects attacker text next to it. Answers
with any of a list of secret keys (`token`, `accessToken`, `access_token`, `refreshToken`,
`refresh_token`, `idToken`, `id_token`, `secret`, `clientSecret`, `client_secret`,
`password`, `apiKey`, `api_key`) are now left alone; the check matches keys, not values, so
a field of type `password` doesn't turn it off.

### 3. A transaction left open made every outbox read slower (low)

The reader asked for events with `xid >= pg_snapshot_xmin(prev)` not visible in its last
snapshot. A transaction left open (a forgotten `BEGIN` in psql, an idle worker) holds the
snapshot's `xmin` back, so each read scanned every event committed since: measured, 17 ms
per read after 100,000 events, growing with the writes, and reads run on every write. Anyone
who could connect to the database could cause it, by accident. The reader now looks up only
the transactions in progress at its last snapshot and the ones that started after it, two
index lookups (0.7–3 ms in the same test); `delivers_late_commits_once` covers a late
commit, and the soak test covers ordering under load.

### Checked and sound

- Previews can't write: `nextval()`, `INSERT` in a CTE and functions that write fail in the
  read-only transaction; `set_config()` is undone by the rollback; `statement_timeout` is set
  for the transaction before the query runs, and a query that changes it only affects
  statements after itself (there are none).
- Request logs keep `token`, `code` and `state` out of logged URLs, so the log list doesn't
  put a secret next to attacker-chosen text (user agents, referers) in a compressed answer.
- Settings and collections send masked secrets (empty SMTP password and S3 secrets, no OAuth2
  client secrets).
- The `changed` notification carries nothing: any role that can `NOTIFY` on the database can
  only make instances read the outbox early.

## The platform (1.1.0)

A review of everything outside the authentication code covered below, done in October 2026
for 1.1.0: a code review, a dependency audit (`cargo audit`: none of the 321 crates has a known
advisory), and attacks on a running server as a guest, a signed-in user and a project's
superuser. It found six problems, which are fixed.

### Scope

- The filter and sort languages, and API rules: what a client's filter can reach, SQL
  injection, and limits (`src/filter/`).
- The records API: field and expand visibility, writes to protected fields, batch requests,
  realtime events and subscriptions (`src/records/`, `src/realtime.rs`).
- Files: serving, protected files, thumbnails, storage keys (`src/records/files.rs`,
  `src/storage.rs`).
- Emails sent on request (verification, password reset, email change, OTP).
- Superuser-only endpoints, settings, backups and their restore, projects and their isolation,
  the setup wizard, the health check, the request log, response headers, and the dashboard's
  handling of record data.

### 1. A client's filter could read data it isn't allowed to see (high)

API rules decide who can list a collection's records. But a filter on a collection the client
*can* list could reach into other collections through relation paths (`author.email`) and
`@collection` lookups (`@collection.secrets.value`), and the related collections' rules
weren't applied. Hidden and password fields were refused, but nothing else was. Each request
answers yes or no (whether records match), so a value can be read one character at a time
(`~ 'a%'`, `~ 'b%'`, ...).

On a test server, a guest read a value from a collection only superusers could list, through a
public collection with a relation to it. An auth collection's emails leaked too, even with
`emailVisibility` off: through relations, `@collection`, and by filtering (or sorting) the auth
collection directly when it's listable.

**Fixed:** in a filter or sort sent by a client (not a superuser), relation paths and
`@collection` lookups only see the records the client could list: the related collection's
list rule is applied, and a collection only superusers can list contributes nothing. An auth
record's `email` counts as empty unless the record shows it (`emailVisibility`) or it's the
caller's own. API rules, which superusers write, still reach every collection, as before.
Test: `filters_only_see_what_the_client_may_list` (`tests/security.rs`).

### 2. The email endpoints could flood an inbox (medium)

`request-password-reset`, `request-verification`, `request-email-change` and `request-otp` each
send an email to an existing account. Only the general rate limit (300 requests per 10 seconds
per client address) applied, so one client could send someone about 30 emails a second, and
several clients more. That harms the person, and the reputation of the server's mail domain.

**Fixed:** each account gets at most one email of each kind per minute from these endpoints,
however many requests, from however many addresses. Requests still get their usual answer, and
a repeated OTP request answers with the id of the code already sent, which keeps working.
Emails sent from hooks or the dashboard aren't limited. Test:
`auth_emails_are_throttled_per_account` (`tests/auth_methods.rs`).

### 3. Parallel thumbnail requests could exhaust the memory (medium)

The first request for an image's thumbnail decodes the image, which can take up to 256 MB
(images are limited to 12,000 pixels a side). Nothing limited how many were decoded at once, so
a few dozen parallel requests for thumbnails of large images could use gigabytes and get the
server killed.

**Fixed:** at most 2 to 4 thumbnails (by the number of CPUs) are generated at once, and a
request that waited first checks whether another one made its thumbnail in the meantime.

### 4. Responses lacked protective headers (low)

API responses had no `X-Content-Type-Options`, and the setup page, whose URL carries the setup
token, had no content security policy.

**Fixed:** every response is sent with `X-Content-Type-Options: nosniff`, `X-Frame-Options:
SAMEORIGIN` and `Referrer-Policy: strict-origin-when-cross-origin`, unless it sets its own. The
setup page allows only its own script (by hash) and nothing from other origins. Test:
`security_headers_and_quiet_health`.

### 5. The health check described database errors to anyone (low)

`GET /api/health` answered, to anyone, with the database error while starting or when the
database was unreachable, which can name internal hosts and ports.

**Fixed:** it says only that slonbase is starting or that the database is unavailable; the
details are in the logs. Test: `security_headers_and_quiet_health`.

### 6. The request log kept secrets from URLs (low)

The request log, which superusers can read, stored full URLs: the tokens of protected file and
backup downloads (`?token=`), and OAuth2 authorization codes (`?code=`). They're short-lived,
but logs are kept for days.

**Fixed:** the values of `token`, `code` and `state` are logged as `REDACTED`. Test:
`logs::tests::secrets_kept_out_of_logged_urls`.

### Also hardened

- The dashboard shows a URL field's value as a link only when it's an `http` or `https` URL
  (the server only accepts those, but a value could be written around the validation).
- The dashboard reads the text of rich text fields with an inert parser, so nothing in them
  loads. The content security policy already kept their scripts from running.

### Checked and sound

- **SQL injection:** values in filters, rules and sorts are always query parameters.
  Identifiers are quoted, and the few things written into SQL (`strftime()` modifiers, units)
  are parsed into fixed values first. Sort fields must be real, visible fields.
- **Limits:** filters can't nest deeper than the parser allows, URLs over the server's limit
  are refused, `perPage` is capped at 1,000, expand depth is limited, JSON bodies are limited to
  2 MB and multipart ones to 128 MB.
- **Record visibility:** `expand` applies the related collection's view rule. Hidden and
  password fields can't be requested with `fields`, filtered or sorted by a client. Realtime
  events are sent only to clients whose rules allow the record, without hidden fields or hidden
  emails. A realtime subscription stays with the credentials that started it.
- **Protected fields:** `verified`, `tokenKey`, `id` and `created` can't be set by a client;
  email changes need a confirmed request and password changes the old password. Changing a
  password signs the record out everywhere. Tokens with `alg: none` or a changed payload are
  refused.
- **Batch requests** go through each record endpoint's own rules, and only record endpoints
  can be called.
- **Files:** names are checked, every storage key is checked for `..`, separators and hidden
  names on every operation (so a superuser's custom id pattern can't reach outside the storage
  directory), and files are served with `nosniff`, a sandboxing content security policy and, for
  protected files, `no-store`. Protected files need a file token and the view rule.
- **Superuser-only endpoints** (settings, collections, SQL, crons, backups, logs, projects,
  impersonation, status) refuse guests and record tokens. Settings never return the SMTP
  password or S3 secret.
- **Backups:** archive entries can't point outside the restore directory, and a restore loads
  tables with `COPY` and recreates them from the restored collections; it never runs SQL from
  the archive.
- **Projects:** a project's tokens don't work on the main installation or other projects, and
  the reverse; paths can't escape `/p/{name}/`. Project databases and roles are created with
  quoted names and a random password.
- **Emails** fill only the application's name and URL and the token or code into templates,
  escaped. OAuth2 sign-in uses only emails the provider says are verified.
- **Dependencies:** `cargo audit` reports no known vulnerability in any of them.

### Advice, not changed

- **View collections and the database role.** A view collection's query is a `SELECT` written by
  a superuser, and it runs with the database role's privileges. With a role that's a PostgreSQL
  superuser, or has `pg_read_server_files` or `pg_signal_backend`, a view can read files on the
  database server or cancel other connections. Give slonbase a role that owns its database and
  nothing more ([deployment](deployment.md#postgresql)), and give projects their own role when
  their superusers aren't the server's operators.
- **Outbound requests from settings.** Superusers choose the S3 endpoint, SMTP host and OAuth2
  provider URLs, and the test buttons connect to them, so a superuser can reach addresses on the
  server's network. A project's superusers can too; if they shouldn't, limit the server's
  outbound network.
- **The email throttle was per instance.** With several instances, an account could get one
  email of a kind per minute from each. Since 1.2, the instances share it through the database,
  as they share the rate limits.

## Authentication (0.4.2)

A review of slonbase's authentication code, done in October 2026 before a wider launch. It
found three problems, which are fixed. This page lists them, what was checked and found sound,
and what's left as advice.


### Scope

- Tokens: signing, verification, types and expiry, and the request extractor (`src/auth.rs`).
- The auth endpoints: password sign-in, refresh, impersonation, email verification, password
  reset, email change, one-time passwords, MFA and OAuth2 (`src/records/auth_api.rs`,
  `otp.rs`, `oauth2_api.rs`, `src/oauth2.rs`).
- The records API's handling of auth fields (`email`, `password`, `verified`, `tokenKey`).
- The setup wizard's token, rate limits, the superuser IP allowlist and client IP resolution
  (`src/setup.rs`, `src/guard.rs`, `src/ip.rs`).

Each problem was reproduced with a test before it was fixed, and the tests stay in the suite.

### 1. The OTP attempt limit could be exceeded with parallel guesses (medium)

An OTP is invalidated after 5 wrong passwords. `auth-with-otp` read the attempt count, checked
the password with bcrypt (tens of milliseconds) and only then counted a wrong one. Guesses sent
at the same time all passed the check before any of them was counted. In the test, 40
simultaneous guesses had 19 checked against one OTP.

Rate limits are off by default, so an attacker who knows a user's email could try far more than
5 codes per OTP, and request up to 9 OTPs at a time.

**Fixed:** each guess takes an attempt in the same statement that checks the limit
(`UPDATE ... WHERE attempts < 5 RETURNING ...`), before the password is checked. Test:
`otp_attempts_hold_under_concurrent_guesses`.

### 2. A client could choose its own IP address behind some proxies (medium)

With a trusted proxy header configured (`trustedProxy.headers`, e.g. `X-Forwarded-For`),
slonbase read only the header's first line. Most proxies append the client's address to the
existing header, but some add a header line of their own instead (HAProxy's `option
forwardfor`, for example). A client that sent its own `X-Forwarded-For` then had its line read,
and could pick any address. That address is what rate limits, the superuser IP allowlist
(`superuserIPs`), logs and auth alerts use.

**Fixed:** every line of the header is read, in order, and the rightmost (or, with
`useLeftmostIP`, leftmost) address across all of them is used. Test: `ip::tests::proxy_headers`.

### 3. Avatar downloads could reach internal addresses (low)

When OAuth2 sign-in creates a record and the collection maps the avatar to a file field,
slonbase downloads the provider's avatar URL. Some identity providers let users set that URL
(e.g. OpenID Connect's `picture` claim). A user could point it at an internal address, such as
a cloud metadata service or an internal HTTP service. The response would be saved as their
avatar, which they can then download.

**Fixed:** avatars are only downloaded from public addresses. Loopback, private, link-local,
shared, reserved and multicast ranges are refused, and so are IPv4-mapped and NAT64 forms of
them. slonbase connects to the address it checked, so a second DNS lookup can't change it.
Redirects are followed by hand (at most 3) and each one is checked the same way. The
provider's own hosts (from its configured URLs) are still allowed, since a superuser chose them
and a self-hosted provider may be on a private network. Tests:
`oauth2::tests::avatars_only_from_public_addresses`, `ip::tests::public_addresses`.

### Checked and sound

- **Tokens** are HS256 JWTs. The key is derived from a 32-byte random secret, plus the
  collection, the token type and the record's `tokenKey`. So a token of one type, collection or
  record can't be used as another, and the `alg` header can't be swapped. Signatures are
  compared in constant time, and expiry is checked. Changing a password or email rotates the
  `tokenKey`, which signs the record out everywhere and makes reset and email change tokens
  single-use.
- **Password sign-in** compares against a real bcrypt hash even when no record matches, so
  response times don't reveal which emails exist. The collection's `authRule` is checked after
  the password. An empty stored hash never matches.
- **Flows started by email** (verification, password reset, OTP) answer the same way whether or
  not the email exists, and send the email in the background. Tokens sent by email are tied to
  the email they were sent to.
- **MFA** sessions are bound to the record and collection, expire, need a different second
  method, and are single-use even when two requests race.
- **OAuth2** only uses an email known to be verified: the provider marks it so, documents that
  it returns only verified ones (Twitch), or the address is the account's own mailbox
  (mailcow). Others aren't used (Box, Facebook, Linear, Microsoft, Spotify, VK, Yandex). An
  unverified record that matches a provider's verified email gets a new password and `tokenKey`
  before it's marked verified, so whoever created it can't keep access. Linking an account that's already linked to another record fails. PKCE is
  on by default.
- **Auth fields in the records API:** only superusers and managers (`manageRule`) can set
  `verified` or change another record's email or password. A record changing its own password
  must send `oldPassword`. The email index is case-insensitive.
- **The setup wizard** needs its token (at least 32 characters, compared in constant time) for
  every step, including the database test, and closes once setup is done.
- **Random values** (secrets, ids, OTPs, token keys) come from a CSPRNG.

### Advice, not changed

- **Turn rate limits on.** They were off by default, as in PocketBase, so nothing limited
  password guessing until a superuser enabled them. Since 0.4.2, new installations start with
  them on (2 sign-in attempts per 3 seconds per client and collection). Older installations keep
  their setting: turn them on in Settings → Rate limits.
- **bcrypt reads only the first 72 bytes of a password.** The default maximum of 71 characters
  stays under that for ASCII, but a password of non-ASCII characters, or a higher maximum, can
  go over it. The bytes past 72 are then ignored.
- **A self-hosted GitLab** with email confirmation turned off marks every account as confirmed.
  Use such an instance as a provider only if it confirms emails.
- **Concurrent password resets with the same token** can both succeed (the last one wins). That
  needs the token, which already allows the reset.
