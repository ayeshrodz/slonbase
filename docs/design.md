# slonbase design

This document records what slonbase is, the decisions behind it, and the plan. Update it when a
decision changes.

## Goals

- **A complete backend on PostgreSQL**, with the quick, all-in-one developer experience
  PocketBase made popular: collections defined at runtime, an auto-generated REST API, filtering
  and access rules, auth, realtime, files, hooks, an admin dashboard. Running on PostgreSQL makes
  the data ordinary tables and lets several instances share it.
- **A single small binary** with low memory use and predictable latency (its size and memory
  are measured in the [benchmarks](benchmarks.md)).
- **Rock-solid operation**: safe startup ordering, safe concurrent instances, no data-loss paths,
  clear errors.
- **Easy to install**: Docker Compose, `.deb`/`.rpm` packages, or a plain binary.

## Non-goals

- Bundling PostgreSQL. The database is always external; slonbase connects to it.
- Supporting databases other than PostgreSQL.

## Why a new project instead of a PocketBase fork

slonbase is its own codebase, written from scratch in Rust. PocketBase inspired it, and its API
stays compatible with PocketBase's SDKs, but no PocketBase code is used.


PocketBase's SQL is written for SQLite throughout (JSON functions, `PRAGMA`s, `sqlite_master`,
`_rowid_`, type affinity), and upstream changes those files constantly (for example
`core/base.go` changed in 41 commits between mid-2024 and late 2026). A fork that edits them
falls behind quickly. [thewandererbg/pgbase](https://github.com/thewandererbg/pgbase), a direct
PocketBase-on-PostgreSQL fork, is an example: it is still based on PocketBase 0.27 while upstream
is at 0.43.

Building fresh lets the design use PostgreSQL properly instead of emulating SQLite.

## Language and stack

**Rust**, as a single language: no garbage-collector pauses, low memory, strong compile-time
guarantees, and small static binaries.

| Concern | Choice |
|---|---|
| HTTP | `axum` on `tokio`, `tower` middleware |
| PostgreSQL | `tokio-postgres` + `deadpool-postgres` (tables are defined at runtime, so `sqlx`'s compile-time checks wouldn't help) |
| TLS | `rustls` with Mozilla roots (`webpki-roots`), plus an optional CA file |
| Passwords | `bcrypt` (cost 10 unless a password field says otherwise), compatible with PocketBase hashes for migrations; Argon2id when `security.password_hash` asks for it (and with the hardened profile) |
| Config | TOML file + env vars + flags (`clap`) |

Later phases added `image` (thumbnails), `lettre` (mail), `reqwest` (OAuth2 and a small
built-in S3 client) and an embedded JavaScript engine (`rquickjs`, QuickJS) for hooks and
migrations.

## SDK compatibility

slonbase's REST API keeps the routes, filter syntax and response and error shapes of PocketBase's,
so apps built with PocketBase's client SDKs work unchanged, and slonbase can be tested by sending
the same requests to both servers and comparing responses (the [compat suite](../compat/)). Errors already use
PocketBase's `{"status", "message", "data"}` shape and `/api/health` its `{"code", "message",
"data"}` shape.

## Architecture

### Layers

The crate is being arranged in layers: a module may use its own layer and the layers listed above
it in this table. CI checks that imports follow this (`scripts/check-structure.py`, which lists the
modules of every layer), and `.github/structure-baseline` lists the imports that don't yet. The list
only gets shorter.

The table shows where the code is going, not only where it is. `base`, `sql`, `schema` and `ops` are
not modules of their own yet, and some of what is listed is still to be done, such as one lexer for
SQL, records free of the web framework, and settings that don't know what their sections hold. The
order can change where the code shows that it is wrong.

| Layer | Is to hold |
|---|---|
| `base` | errors, ids, dates, IP ranges, crypto, retry, lock keys, file system |
| `sql` | identifiers, literals, table references, row order, one lexer |
| `db` | pools, query helpers, transactions, error classes, TLS |
| `config`, `settings` | reading, storing and publishing, with no knowledge of what a section holds |
| `schema` | collections, fields, indexes, views, applying changes |
| `filter` | parsing and compiling filters and sorts |
| `core` | the running instance: registry, settings, ledger, cluster messages |
| `records` | reading and writing records and files, without the web framework |
| `auth` | sign-in, tokens, OTP, MFA, OAuth2, roles |
| `outbound` | HTTP client, mail, webhooks, object storage |
| `jobs` | queue, runs, schedules, job and step kinds |
| `ops` | backups, import, projects, status, logs, metrics |
| `realtime`, `hooks`, `js` | subscriptions, extension points, the JavaScript runtime |
| `http` | routes, middleware, extractors, the dashboard's files |
| `app`, `cli` | put everything together |

### Startup state machine

```text
Starting ──(no database configured, or no superuser yet)──▶ Setup ──(setup completed)──▶ Ready
    └──────────────────────(installed)──────────────────────────────────────────────────▲
```

- **Starting**: the HTTP server is already listening (health checks answer `503`) while the
  database is checked and migrated. Unreachable databases are retried with backoff (1s up to
  30s), so slonbase can start before its database.
- **Setup**: only the setup wizard and its API are available, behind a one-time token.
- **Ready**: normal operation. Never returns to `Setup`; a database outage makes requests fail
  with `503` while the pool reconnects. Falling back to setup would let an attacker who can
  break the database connection take the server over.

### First-run setup security

- The setup token (256 bits, random) is printed to the logs or journal. Every setup API call
  requires it in the `X-Setup-Token` header, compared in constant time. The wizard strips it
  from the address bar after loading.
- Setup completion is serialized by a lock, and the first superuser is created inside a
  transaction with an advisory lock, so racing requests or instances can't create two.
- Connecting to a database that already contains an installation requires signing in as one of
  its superusers, so a new server can't silently attach to someone else's data.
- When the database URL comes from a flag or env var, the wizard can't replace it, and nothing
  is written to the config file.
- The config file is written atomically (temp file, fsync, rename) with `0600` permissions,
  since it contains the database password.

### Database layout

- System tables live in the **`_slonbase` schema**, so slonbase can share a database with other
  applications. Startup refuses a `_slonbase` schema it didn't create.
- User collections are **real typed tables** in their own schema: `jsonb`,
  `timestamptz`, `boolean`, numeric types, with GIN indexes for JSON. PostgreSQL's transactional
  DDL means a failed schema change rolls back completely.
- Record ids keep PocketBase's 15-character `[a-z0-9]` format. Unlike pgbase (which sorts and
  counts by `ctid`, a physical row address that changes on updates), default ordering will use a
  stable column.
- Emails are compared case-insensitively through `lower(email COLLATE "C")` indexes: only the
  case of ASCII letters is ignored, as in PocketBase. The database locale's `lower()` also folds
  some other letters into ASCII ones (the Kelvin sign into `k`), and pgbase's ICU collation at
  level 1 ignores accents, which would make `josé@` and `jose@` collide.

### Migrations

All pending system migrations run in **one transaction** holding a transaction-level advisory
lock (`pg_advisory_xact_lock`). Several instances starting at once apply them exactly once, and
a failed migration leaves the database unchanged. A database migrated by a newer slonbase is
refused, so an accidental downgrade can't damage it.

> **The phases below are history.** The sections from Phase 1 to Phase 5 record how each part was
> designed and built, release by release, and some of what they say was changed later. Where a
> later section or a guide says otherwise (the [API guide](api.md),
> [configuration](configuration.md)),
> the later one is current.

### Phase 1: collections and records

**Storage.** Collection definitions are stored as PocketBase-format JSON in
`_slonbase.collections`. Each collection is a table in the `slonbase` schema with one column per
field, plus a hidden `_seq` identity column (indexed) that gives a stable insertion order for
default sorting and pagination:

| Field | Column |
|---|---|
| `text`, `editor`, `email`, `url`, single `select`/`relation` | `TEXT NOT NULL DEFAULT ''` |
| `number` | `DOUBLE PRECISION NOT NULL DEFAULT 0` |
| `bool` | `BOOLEAN NOT NULL DEFAULT FALSE` |
| `date`, `autodate` | `TIMESTAMPTZ` (NULL when empty, returned as `""`) |
| multiple `select`/`relation` | `JSONB NOT NULL DEFAULT '[]'` (array of strings) |
| `json` | `JSONB` |
| `id` | `TEXT PRIMARY KEY` |

**Schema changes** run the DDL and the metadata update in one transaction under the schema
advisory lock. Fields are matched by id, so renames keep the data (a submitted field with no
id the collection has takes that of the field of the same name; see the
[API guide](api/fields.md)). Renames go through temporary
names, so two fields can swap names. Switching a select or relation between single and multiple
values converts the column in place. Changing a field's type is rejected, as in PocketBase.
Before validating a change, the registry is reloaded from the database, so changes made by
other instances are seen.

**Indexes** are accepted as PocketBase `CREATE INDEX` strings but parsed into a strict subset:
columns, a few expressions, index methods such as `gin`, operator classes, `COLLATE NOCASE`,
`INCLUDE` and conditions (`WHERE`), listed in the [API guide](api/fields.md#indexes). The SQL that
runs is regenerated with quoted identifiers, never passed through.

**Filters and rules** are parsed once into an AST and compiled per request into parameterized
SQL. All values are bound as `text` parameters with explicit casts, never inlined. SQLite (and so
PocketBase) compares mixed types loosely, but PostgreSQL rejects mixed-type comparisons, so the
compiler gives each comparison one type:
- A literal is converted to the column's type when possible: `views > '10'` compares numbers,
  `created > '2024-01-01'` compares timestamps.
- Otherwise both sides are compared as text.
- JSON values compare as numbers through `_slonbase.to_num()`, which returns NULL instead of
  failing on non-numbers.
- Text ordering uses `COLLATE "C"`, matching SQLite's byte order.
- Multi-valued fields follow PocketBase: plain operators must match all items, `?` operators any
  item, and an empty list behaves like `[""]`. A list on its own (not `:each`, nor a path
  through several records) is read as a whole by `~` (any item), `!~` (no item) and `"[]"`.
  Two lists, one of them from the request, are compared as arrays (two lists on their own) or
  pair by pair (two lists of items); one of each matches nothing, as in PocketBase. In pairs,
  `=` and `~` never hold on a list without items.
- An empty value of the request is not ordered against a number or bool: it is no bound or limit.
  A literal `""` of the rule is (the number is the lower).
- An empty date is below every date, as PocketBase's `""` is: `<` and `<=` add the case of the
  empty side to the comparison (the related record must exist, and an empty value of the request
  adds nothing). That case is an `OR`, which keeps an index from reading the comparison as a
  range, so it is left out where the date can't be empty: an autodate set on create (rows older
  than the field are the exception, and aren't matched), a time-series time field, and a field
  the same conjunction asks to be non-empty. Not in check constraints, nor in the filters of stored jobs, which delete and
  change what they match.
- A missing operand (`Val::Null`: `null`, a request value that isn't there) makes every
  comparison but `=` and `!=` false. A stored NULL is SQL's: `""` asks for it with `IS NULL`
  (except on JSON paths), and two columns or paths that may be NULL are compared so that two
  empty values are equal. Check constraints keep comparing columns as they are, and so do the
  items of a list on its own, so that an empty list gains nothing from a missing value.
- `mfa.rule` is the one rule that protects by holding. It holds when this reading of it holds,
  or the reading of releases up to 2.8.1 does, and when a part of it can't be followed.

A test runs every combination of field type, literal kind and operator (over 12,000 filters)
against PostgreSQL and requires that none fails with a database error.

**Rules.** `null` means superusers only (403), `""` anyone, anything else a filter:
- List requests apply it as an extra condition.
- View, update and delete return 404 when the rule hides the record.
- Create inserts the record, checks the rule against it in the same transaction, and rolls back
  with 400 on failure.
- Superusers bypass rules and see hidden fields. Others can't filter or sort by hidden fields.

**Writes** run in transactions:
- Updates lock the row (`FOR UPDATE`).
- Relation ids are checked to exist.
- Unique index violations become `Value must be unique.` field errors.

Deleting a record handles the relation fields pointing to it:
- `cascadeDelete` fields delete the referencing records (recursively, with cycle protection).
- Optional fields drop the id.
- Required fields that would become empty block the delete.

**Superuser auth.** HS256 JWTs signed with the installation secret (generated once in
`_slonbase.params`) plus the user's `token_key`, valid for one day. Invalid tokens make the
request a guest request, as in PocketBase.

**Differences from PocketBase so far:**
- Field names can't start with `_` (reserved for internal columns).
- `autogeneratePattern` takes any regular expression, as in PocketBase, and values are random
  strings it matches (`[charset]{n}`, the common form, has a fast path). As in PocketBase,
  anchors and word boundaries are refused, unbounded repetitions stop at 6, `.` gives letters
  and digits, and a pattern is tried ten times against the field's own limits when the
  collection is saved. Other large classes (`[^...]`, `\W`) give printable ASCII characters
  from the class, where PocketBase can give any character, control characters included.

Relation paths, `expand`, `@collection`, auth and view collections, file fields and multipart
bodies, all missing in this phase, came in later phases (below).

### Phase 2: auth

**Auth collections** (`"type": "auth"`) get PocketBase's system fields:
- `password`: a bcrypt hash, never returned.
- `tokenKey`: a random 50-character key, never returned.
- `email`, `emailVisibility`, `verified`.

They also get its auth options: `authRule`, `manageRule`, `passwordAuth`, token durations and
email templates, plus `oauth2`, `otp` and `mfa` (see below). The auth alert option sends an email
when a record signs in from a
new device (see [configuration](configuration.md#auth-alerts)). A collection's type can't change,
and
system fields can't be removed or renamed.

**Indexes.** PocketBase's email index is partial (`WHERE email != ''`), which the index subset of
this
phase didn't allow (partial indexes came later), so auth collections get two system-managed unique
indexes that aren't listed
in `indexes`:
- `lower(email COLLATE "C") WHERE email <> ''` (ASCII case-insensitive, empty emails allowed)
- `tokenKey`

**Identity fields** other than `email` must have a unique index, so a login can't match several
records.

**Tokens** are HS256 JWTs. The signing key is derived from:
- the installation secret
- the collection id
- the token type (`auth`, `verification`, `passwordReset`, `emailChange`)
- the record's `tokenKey`

A verification token can't be used as an auth token. Changing the password, resetting it, or
changing the email rotates `tokenKey`, which signs out every session and makes reset and email
change tokens single-use. Impersonation tokens (superusers only) aren't refreshable.

**Records API for auth collections:**
- Creating a record requires `password` and `passwordConfirm`.
- Only superusers and managers can change `verified` or `email` directly. Others must use the
  email change flow.
- Changing a password requires `oldPassword` unless you're a superuser or a manager.
- Emails are returned only to superusers, to the record itself, to managers, or when
  `emailVisibility` is on. This is evaluated in SQL per row.
- `@request.auth.*` resolves to the signed-in record's values, except `password` and `tokenKey`,
  which are always null. Secret fields can't be filtered or sorted by anyone.

**Sign-in** compares against a real dummy bcrypt hash when no record matches, so unknown
identities take as long to reject as wrong passwords. Requests that start a flow by email
(verification, password reset) always return 204 and send the email in the background, so they
don't reveal which emails exist.

**Settings** (`meta`: app name, URL and sender; `smtp`) are stored in `_slonbase.params`. The SMTP
password is never returned by the API, and an empty password in an update keeps the stored one.
Mail goes through `lettre` with rustls (no OpenSSL), or to the log when SMTP is disabled.

Auth alerts, rate limits on sign-in attempts (on by default for new installations since
0.4.2) and the confirmation pages behind the email links (`/_/#/auth/...`, served by the
dashboard) came later.

### Phase 3: OAuth2, OTP and MFA

These follow PocketBase's endpoints and options, so the SDKs' `authWithOAuth2`, `requestOTP`,
`authWithOTP` and MFA flows work. State lives in three `_slonbase` tables (`external_auths`,
`otps`, `mfas`) that reference the collection with `ON DELETE CASCADE`; a record's rows are
deleted with the record, and expired OTPs and MFA sessions are pruned by the listener.

**OTP.** `request-otp` answers `{"otpId"}` for any email, and does the work for registered ones
(bcrypt hash, insert, email) in the background, so neither the answer nor its timing reveals
which emails exist. Only the hash is stored. An OTP is single-use (deleted with a `DELETE` whose
row count decides a race), expires after `otp.duration`, and takes a limited number of wrong
passwords, counted by client address (see [the API](api.md)). A record can have at most 9 active
OTPs; further requests return the latest id without a new email. Signing in with an OTP marks the record verified when it went to its email. The
email template gets `{OTP}` and `{OTP_ID}`.

**MFA.** When `mfa.enabled` and the record matches `mfa.rule` (empty: every record), a sign-in
with one method (`password`, `otp` or `oauth2`) answers `401 {"mfaId"}` instead of a token.
Signing in with a *different* method and that `mfaId` (body or query string) returns the token.
An MFA session is bound to its record, expires after `mfa.duration`, and is single-use. MFA
requires at least two enabled methods. Token refresh and impersonation don't ask for it.

**OAuth2.** Presets for Google, Apple, GitHub, GitLab, Discord, Microsoft, Facebook, Bitbucket,
Twitch, Spotify, Patreon, Kakao, X (`twitter`), Box, Gitea/Forgejo (`gitea`, gitea.com by
default), Gitee, Instagram (`instagram2`), Lark, Linear, LiveChat, mailcow (no default URLs),
monday.com, Notion, Planning Center, Strava, Trakt, WakaTime and Yandex, and `oidc`, `oidc2`,
`oidc3` for any OpenID Connect provider (configured URLs). Any preset's URLs can be overridden
(e.g. self-hosted GitLab or Forgejo). Linear and monday.com are read with a GraphQL query;
Trakt and Notion get the headers their APIs want; Linear's authorization doesn't do PKCE, so
it's off by default there and no verifier is sent.
- `auth-methods` lists each provider with a fresh `state` and PKCE pair (`S256`, on unless
  `pkce: false`) and an `authURL` ending in `redirect_uri=` for the client to complete.
- `auth-with-oauth2` exchanges the code (client secret in the form body, or with HTTP Basic
  authentication for Bitbucket, X and Notion, which want that; 15 s timeout, 1 MiB response limit) and fetches the provider's user, then picks the record: the linked one, else
  the signed-in record of the collection (linking a new provider to it), else the one with the
  provider's email, else a new one.
- **Only verified emails are used**, since an email links the provider account to an existing
  record: OIDC/Google need `email_verified`, Discord `verified`, Patreon `is_email_verified`,
  Kakao `is_email_valid` and `is_email_verified`; GitHub asks for the emails list and takes the
  public email if it is verified there, else the verified primary one (none if the list may not be
  read, and the sign-in fails if the request fails otherwise); Bitbucket asks for the
  confirmed primary one; Twitch returns only verified emails.
  GitLab needs `confirmed_at` and Notion `email_verified`. Gitea and Gitee ask for the verified
  primary email; LiveChat needs `email_verified`, monday.com `is_verified` and WakaTime
  `is_email_confirmed`. A mailcow account's email is its own mailbox. Box, Facebook, Linear,
  Microsoft, Spotify, VK and Yandex addresses aren't known to be verified, so they're ignored;
  Strava, Trakt, Instagram, Lark, Planning Center and X give none. Bitbucket, Box, Linear,
  monday.com, mailcow and Planning Center accounts that aren't active can't sign in.
- An existing **unverified** record with the provider's email may belong to someone who signed up
  with an address they don't own: unless it's the signed-in record, its password is replaced
  with a random one and its token key rotated (signing out every session) before it's marked
  verified. PocketBase does the same but also verifies records whose email differs from the
  provider's; slonbase doesn't.
- New records are created through the records API as a guest, so the create rule, validation and
  realtime events apply. `createData` and the `mappedFields` (`id`, `name`, `username`,
  `avatarURL`) fill the record; an avatar mapped to a file field is downloaded (5 MiB limit) and
  checked against the field's types. The record is verified when the provider gave an email.
- The response adds `meta` (`id`, `name`, `username`, `email`, `avatarURL`, `isNew`, `rawUser`,
  `accessToken`, `refreshToken`, `expiry`).
- Client secrets are never returned by the collections API; an empty `clientSecret` in an update
  keeps the stored secret of the provider with the same name.
- `/api/oauth2-redirect` (GET, or POST for `form_post`) passes `{state, code, error}` to the
  realtime client whose id is the `state` and that subscribed to `@oauth2` (the SDKs' popup
  flow). When that client isn't connected to this instance, the message goes through
  `pg_notify` to the others.
- Linked accounts: `GET /api/collections/{c}/records/{id}/external-auths` and
  `DELETE .../external-auths/{provider}` (the record itself or superusers), PocketBase's
  pre-0.23 endpoints. The `_externalAuths` collection of PocketBase 0.23 is also exposed, as a
  system collection (see "Phase 4a").

The HTTP client is `reqwest` with rustls and ring, using the Mozilla roots (like the database and
SMTP connections), so the binary stays OpenSSL-free and works in a `scratch` image.

Superusers can use OTP and MFA like any auth collection (the dashboard's sign-in asks for the
code); `slonbase superuser otp <email>` issues an OTP without email (stored like a sent one,
single use), so MFA can't lock out an installation without SMTP.

**OpenID Connect without a user info URL** reads the user from the token response's
`id_token`, validated as PocketBase validates it:

- the audience (`aud`, a string or a list) must include the client id;
- `exp`, `nbf` and `iat`, when present, must hold within 5 minutes of leeway;
- with the `issuers` extra option (a list, or space-separated), `iss` must be one of them;
- with the `jwksURL` extra option, the signature is verified with the key of the token's `kid`
  from that key set, whose `alg` must be the token's: RSA (`RS256`/`384`/`512`,
  `PS256`/`384`/`512`) or Ed25519 (`EdDSA`), with `ring`.

Without `jwksURL` the signature isn't checked: the token came straight from the provider's token
endpoint over TLS, which OpenID Connect allows to stand in for it. With a user info URL, the user
comes from that endpoint and the `id_token` isn't used.

**Sign in with Apple** follows PocketBase's provider. Apple has no user info endpoint, so the
user always comes from the `id_token`, with stricter checks than OIDC's: `exp` is required,
`iss` must be `https://appleid.apple.com` and the signature is always verified with Apple's
keys (`https://appleid.apple.com/auth/keys`). The sign-in URL asks for
`response_mode=form_post`. Apple sends the user's name only once, with that first POSTed
redirect (`user`), so `/api/oauth2-redirect` keeps it for a minute by authorization code in
the unlogged `_slonbase.oauth2_names` table (migration 13), and the sign-in with that code
takes it. It's in PostgreSQL rather than memory because the redirect and the sign-in may reach
different instances. The client secret Apple wants is a signed JWT: see the generator below.

VK came in 1.9. It sends an address with the token response, which isn't used; the `email`
scope is still asked for, as PocketBase does. `oidc` covers the providers that speak OpenID Connect.

### Phase 3: realtime and multi-instance sync

**Protocol.** `GET /api/realtime` opens a Server-Sent Events stream whose first event is
`PB_CONNECT` with a client id. `POST /api/realtime` sets that client's subscriptions:
- Topics are `collection/*` (or the legacy `collection`) and `collection/{id}`, optionally with
  `?options={"query": {...}, "headers": {...}}`.
- `query` can hold `filter` and `fields`.
- Events are named after the subscription string and carry `{"action", "record"}`, so
  PocketBase's SDK `subscribe()` works unchanged.
- The subscribe request's auth becomes the client's auth. A guest client may become
  authenticated, but switching to another user is rejected (403).

**Outbox.** Every record create, update and delete inserts a row into `_slonbase.events` in
the same transaction, stamped with the writing transaction's id (`xid xid8`, migration 15).
- Rolled-back changes are never announced.
- Every change of a collection table is announced, whatever makes it (see "Changes outside the
  records API" below); cascading deletes and the reference updates they cause too.
- Secret fields are stripped from stored events.
- Events are pruned after five minutes.

**Reading the outbox (1.7).** Before 1.7 each event's transaction also called
`pg_notify('slonbase', 'event:<id>')`. PostgreSQL takes one global lock on its notification
queue at commit for any transaction that notified, so every write committed one at a time:
pgbench measured 352 inserts per second with the trigger and its NOTIFY against 7,108 with the
trigger alone (32 clients, the same machine). 1.7 takes the notification out of the write:
- Each instance's poller remembers a snapshot (`pg_current_snapshot()`) and reads the events
  of transactions that weren't visible in it, in the same statement that takes the next
  snapshot: those in progress then (`xid = ANY(pg_snapshot_xip(prev))`) and those that started
  after (`xid >= pg_snapshot_xmax(prev)`), two index lookups. A transaction that commits late
  (with a smaller id than events already read) is still read once, and no event is read
  twice, whatever the commit order. (1.7 asked for `xid >= xmin AND NOT visible`, which is
  the same set, but scanned every event committed since the oldest open transaction began:
  a transaction left open for minutes made each read go through minutes of events. Event ids
  can't stand in for transaction ids, either: a soak test showed transactions taking their
  event's id before their own.)
- A write through the API wakes the local poller at once. Other instances hear of it through
  one coalesced `changed` notification, sent outside the write transaction, at most every 5 ms,
  and only while there are other live instances.
- The pool's connections set `slonbase.notify = off`, which the trigger reads; other programs
  (psql, a worker) don't, so their writes still notify. A commit through slonbase that may
  have run SQL writes (a hook's `$app.db()` in a transaction) wakes the poller and the
  announcer too. As a fallback for a lost notification, each poller also reads every 500 ms
  after activity, backing off to every 5 s while idle (1.8; before, every 500 ms always:
  about 170,000 queries a day per idle instance).

**Forwarded subscriptions.** A `POST /api/realtime` for a client whose stream is on another
instance is stored in `_slonbase.realtime_forwards` and announced (`forward:{id}:{instance}:{client}`).
The instance holding the client runs it with the original headers, authenticating its
`Authorization` itself, and writes the response back (`forwarded:{id}:1`); the others answer
`forwarded:{id}:0`. The forwarder relays the response, or answers 404 once every other live
instance said no (or after 5 seconds). Live instances come from `_slonbase.instances`, a
heartbeat every 20 seconds from each listener (and a `instance` notification when one starts,
so the others count it at once). Alone, an instance doesn't forward at all.

The heartbeat row also carries `info` (migration 25), a small JSON object an instance reports
about itself: host name, version, uptime in seconds, resident memory, pool use, realtime clients
and whether it gets back its own notifications. Health lists the instances seen in the last ten
minutes (rows are deleted after ten); those seen in the last 60 seconds are `live`, the ones
that count for forwarding, rate limits and the checks. The age comes from the database's clock
(`now() - seen`), so a browser's or a server's clock being off can't make a live instance look
silent. A live instance that reports `sync: "broken"` raises the *Another instance isn't
receiving changes* check on the others.

**Shared rate limits.** The guard counts requests in memory while `other_instances()` is 0,
and otherwise with one upsert per request on the unlogged `_slonbase.rate_limits` table (the
same fixed windows), falling back to memory if the database can't be reached.

**Shared email throttle.** The one-per-minute limit on requested auth emails (per account and
kind) is always counted in the database: one upsert on the unlogged `_slonbase.mail_sent`
table (migration 14) that claims the email only if the last one is a minute old, and returns
what was sent last otherwise (an OTP request answers with the code already sent). These
requests are rare, so there's no in-memory path while alone; memory is only the fallback when
the database can't be reached.

**Listener.** Every instance holds one dedicated connection that runs `LISTEN slonbase`. The
channel carries `changed` (new events: read them), `collections` and `settings` notifications
(sent when those change, so all instances reload them) and the forwarding messages above.

**Delivery.** The poller hands event ids to a delivery task, which reads them in batches (up to
500, one query) and checks the subscribers' rules and renders the messages for up to 8 events at
once, then sends them in event order, so each client still sees a record's create before its
update. (Delivering one event at a time, as before, fell behind under sustained writes; the soak
test found it.)

If the listener's connection drops, it reconnects with backoff, reloads collections and
settings, and wakes the poller, whose snapshot still covers what happened meanwhile (within the
five minutes events are kept), as long as it is the same database that hasn't restarted. A test
ends the listener's connection mid-stream to check this.

**A stream that stays open has missed nothing.** A step of the delivery that fails because the
database is unavailable (no connection, a lost one, a timeout) is tried again for up to 30
seconds, holding up the events behind it; then the clients concerned are disconnected, all of
them if the events couldn't be read. They are disconnected as well when events are gone before
they were read: a row missing from a batch, or a poller that couldn't read for nearly the five
minutes events are kept. And they are when PostgreSQL has restarted, has recovered from a crash or
is another server, as after a failover: it may use transaction ids again, so the poller's snapshot
says nothing there. Every read of events says where it was made, to notice this. (A crash recovery
goes unnoticed where `pg_stat_wal` can't be read.) A check that fails
for another reason (a filter that can't be evaluated) is made for each subscriber alone and counts
as "no" for that one.

**Access checks.** Each subscriber is checked against:
- the `listRule` (collection topics) or `viewRule` (record topics)
- the topic's `filter`
- email visibility (auth collections)

All checks for an event run in one SQL query against a one-row table built from the event's
record values, so delete events can be checked after the row is gone. The query covers up to
50 subscribers.

Hidden fields go only to superusers, and secrets go to no one. A client whose buffer (512
events) fills up is disconnected.

`expand` in a subscription's options is applied to each event with the subscriber's auth and
rules for the related records (the same expansion as the records API).

**Changes outside the records API.** The outbox row (and, for connections other than slonbase's own, a `changed` notification) is
written by an
`AFTER INSERT OR UPDATE OR DELETE ... FOR EACH ROW` trigger on every collection table
(`_slonbase.record_change`, system migration 10), not by the API, so SQL from hooks,
migrations and the SQL console, and other programs produce events too. The trigger's arguments
are the collection id, its secret columns (dropped from the event) and its date columns
(formatted with the API's `to_char`, so events carry exactly what the API returns; a test
compares them). The collection DDL recreates the trigger when those
columns change; migration 10 adds it to existing tables from the stored definitions.
The function reads its arguments by position (`TG_ARGV[n]`), so the two sides must agree on
them: to change it, give the new argument in `trigger_arguments` (src/collections/schema.rs)
and read it in the function with `coalesce`, in a new migration that defines the function
again, so that a trigger made before the change keeps working. The start of the server
compares each collection's trigger with what `realtime_trigger` gives now and makes again
those that differ (in their arguments, their events, a `WHEN` condition or `UPDATE OF` columns, their function, or by being disabled) or are missing (`reconcile_realtime_triggers_with`, under the schema lock,
one catalog query when none differs; it covers the trigger on each collection's own table, not the copies PostgreSQL makes on the partitions of a time series; a failure is logged and the start goes on), so existing collections follow without being saved. A
test reads the newest migration that defines the function and fails when it reads more or
fewer arguments than `trigger_arguments` gives. Restores
and PocketBase imports set `slonbase.realtime = off` for their transaction.

### Phase 3: relation paths and expand

**Relation paths** in filters and rules (`author.org.name`) compile to correlated subqueries
over the related tables, never JOINs, so they can't duplicate rows or skew counts.
- If every hop is single-valued, the path is a scalar subquery.
- If any hop or the final field is multi-valued, the path is a set compared with the usual
  all/any (`?`) semantics.
- A missing related record behaves like a single empty value, so `author.name = null` and
  `author.name = ""` match records without an author; `~`, `!~` and ordering don't match them.
- Paths can end in a JSON path (`author.meta.key`) and have up to 6 hops.
- `@request.body.relation.field` paths start from the submitted ids in the same way (a relation
  that wasn't sent is missing).
- `@request.auth.relation.field` paths start from the caller's relation value, bound as a
  parameter (a JSON array for multiple relations), and then join like a record's path. A guest,
  or a caller whose collection doesn't have the field, gets null. When a rule is saved there is
  no caller, so the path is compiled against every auth collection that has the field.
- Back-relations are not supported in filters and rules, and are refused rather than read as a
  missing value: a rule that uses one can't be saved, and one stored by an earlier release
  refuses what it is for (a `manageRule` lets nobody manage).
- The related collections' API rules don't apply (as in PocketBase), but their hidden fields stay
  hidden from non-superusers, and secrets are never reachable.
- Rules that use paths are validated against the related collections when saved.

**Expand** runs after the main query:
- It loads each relation level with one query per path for all records, using `id IN (...)` and
  the related collection's `viewRule`.
- Back-relations (`{collection}_via_{field}`) use the source collection's `listRule`.
- Expanded records get the same field and email visibility as a direct request.
- It works on list, view, create and update responses, up to 6 levels and 5,000 related records
  per path.
- Unknown or forbidden paths are skipped silently, as in PocketBase.
- `fields=...,expand` keeps the expanded records, and `expand.author.name` picks in them.
- Once a path's relation field resolves, every record gets an `expand` object, empty if
  nothing was found, and a multiple relation with nothing found gets no key, as PocketBase
  answers (slonbase left `expand` out and gave `[]` before 1.6).

**The `fields` parameter** (`picker.rs`) is a port of PocketBase's `tools/picker`, checked
against PocketBase itself (see below):
- It's a middleware on every successful JSON answer, as PocketBase applies it in `e.JSON()`;
  lists pick their items in place and mark the answer, which saves parsing it again. Batch
  requests apply their own URL's `fields` to their bodies, and realtime to each record (one that
  can't be parsed sends the record whole, as PocketBase).
- PocketBase's tokenizer, `fields` parsing (a name keeps the spaces before its `:`), its
  argument reading (spf13/cast's `ToInt`: `0x10`, `0b11`, `010` octal, `1_0`, `12.7` is 12;
  `strconv.ParseBool` for the ellipsis) and its picking rules are reproduced, the quirks too:
  a field naming the key itself wins over deeper paths, a path into a non-object keeps the
  value, and `*` fills in the keys no field names.
- Fields are kept sorted, so the fields matching a key are a range: a crafted `fields` with
  thousands of entries over a 1,000-record page costs ~19 ms, where scanning them all for each
  key took ~160 ms.
- A `fields` that can't be parsed is a 400, as PocketBase answers, but a request that changes
  something gets it before it runs: PocketBase makes the change, then answers 400. Batch
  requests' own `fields` are checked when the batch is read, before its transaction.

**Excerpts** (`excerpt.rs`) port PocketBase's `excerpt` modifier: the HTML is parsed with
html5ever (an HTML5 parser, as Go's `x/net/html`) into a small arena DOM, and the text is
gathered with the same rules: excluded elements (`script`, `style`, `svg`, `img`, form
controls, `template`, ...), a space around every non-inline element, runs of `[\t\n\f\r ]`
collapsed, the early stop past `max+2` bytes (so multi-byte text gets shorter excerpts, as in
PocketBase), the cut at `max` characters and the `...`. Go's int overflow for a huge `max`
(nothing is gathered) is reproduced too.
- Nesting is bounded as in Go's `x/net/html`, which refuses a document once its stack of open
  elements passes 512: an element deeper than 512 (`html`, `body` and 510 `div`s are fine,
  511 aren't) fails the excerpt, and the answer is then sent unpicked, all of it, as
  PocketBase does. The parser is fed 16 KiB at a time and stops at once: HTML5 tree
  construction takes time quadratic in the nesting, and a stored 400,000-deep document would
  otherwise hold a CPU for minutes on every request for its excerpt.
- The text is gathered with an explicit stack rather than recursion, and excerpts are made on
  a blocking thread, off the async workers.

The excerpts were compared with PocketBase 0.40.5's on a corpus of editor output and corner
cases plus 5,300 random documents (tags of every kind, misnested and unclosed, entities,
comments, Unicode, odd whitespace) at 8 settings each: 42,400 excerpts, all the same but one
document's. There, `<template>` before any body content then a `<frameset>` inside the body,
Go's parser drops the text: it resets `frameset-ok` when it implies the `<body>`, which the
HTML spec doesn't (`x/net/html` v0.39 `afterHeadIM`); html5ever follows the spec and keeps
it. `compat/tests/excerpts.json` holds PocketBase's excerpts of the corpus and 300 of the
documents, and the compatibility suite checks slonbase against them in CI.

A sweep runs relation-path operands against every operator and value kind in PostgreSQL to check
the generated SQL is always accepted.

### Phase 3: files

**File fields** (`maxSelect`, `maxSize`, `mimeTypes`, `thumbs`, `protected`) store file names
(`{snake_case_name}_{random}.{ext}`, capitals in a row staying one word). The files live at `{collectionId}/{recordId}/{name}` in
storage, and thumbnails at `{collectionId}/{recordId}/thumbs_{name}/{size}_{name}`. Keys are
validated part by part, so path traversal is impossible. Storage is the local filesystem (atomic
writes with a temp file and rename) or an S3 bucket (see below).

**Uploads** are multipart. JSON bodies are capped at 2 MiB and multipart requests at 128 MiB.
Each file is checked against `maxSize` (default 5 MiB) and `mimeTypes`. The MIME type comes from
the content: magic bytes, SVG sniffing, then text vs binary. The file name only refines the type
between text formats, so a text file named `x.png` is rejected by an `image/png` field.

**Files stay consistent with the database:**
- New files are written before the database transaction, and removed again if it fails.
- Files replaced or removed by an update are deleted only after commit, with their thumbnails.
- Deleting a record deletes the files of every deleted record, cascades included.
- The files a write is to remove after its commit are recorded in the write's own transaction
  (`_slonbase.file_removals`: a row per replaced file, and per deleted record of a collection
  with file fields) and its rows deleted once they are removed. A write that is stopped in
  between (the client left, a timeout, the process died), or whose COMMIT got no answer but did
  happen, leaves its rows, and the cleanup that runs every minute removes the files of those a
  minute old, keeping what a record that exists again names. A write that runs longer than that
  may have its rows taken meanwhile, which does no harm: removals are idempotent and check the
  record under its lock. The table is not part of a backup and a restore leaves it alone: a row
  that names a file the restored record names is dropped without removing the file.
- The files of dropped collections and removed file fields are still removed only inline, after
  the commit.
- Deleting a collection deletes its files.

**A client that leaves** doesn't stop a write. The server drops a request when its connection
closes, so once a request that writes records or collections, signs in with OAuth2, confirms an
account change, manages a project, or makes or restores a backup has reached its handler, what is
left of it goes on in a task of its own if the client leaves (`detach.rs`), and is still logged
and counted. A heavy write keeps its turn until it ends, and a stop waits for it. Before the
handler, and while a password write waits for its turn, the request goes with its client, so
abandoned requests don't queue up.

**Serving** (`/api/files/...`):
- Images, video, audio and PDF are served inline. Everything else is an attachment (as in
  PocketBase).
- Every file gets `Content-Security-Policy: default-src 'none'; ...; sandbox` and `nosniff`, so an
  uploaded HTML or SVG file can't run scripts.
- Public files are cached for 30 days.
- Protected files need a file token (`POST /api/files/token`, a separate token type) and the
  record's `viewRule`. They're served with `private, no-store`.
- Thumbnails are allowed for `100x100` and the field's `thumbs` sizes only (any other size is
  answered with the original and `X-Thumb-Error`, as PocketBase's `200` with the original). They're
  generated once, off the async threads, with decoding limits (12,000 px, 256 MiB) against
  decompression bombs; a few at a time (by the CPUs), and one request makes a thumbnail that
  many ask for. A picture is reduced by averaging to twice the size the final filter needs (a
  48-megapixel photo took 1.3 s, with Lanczos alone, and takes 0.4 s) and turned as its EXIF
  orientation says; a JPEG, GIF or PNG keeps its type and a WebP becomes a JPEG (a PNG with
  transparency).

Single byte ranges (`Range: bytes=a-b`, `a-`, `-n`) are answered with `206` (seeking on disk,
a `Range` GET on S3), with the type sniffed from the file's start like a full response; several
ranges or `If-Range` get the whole file, an unsatisfiable range `416`.

**Removed file fields:** when a collection change removes a file field, its stored files (and
their thumbnails) are deleted after the change commits, so they don't stay in storage with
nothing pointing at them. The file names are read in the change's transaction, just before
the column is dropped (`store::apply_in`), for every path that changes collections: the API,
imports, hooks and migrations. Renaming a field keeps its files (fields are matched by id).
PocketBase leaves such files in storage.

### Phase 3: S3 storage

**Configuration** is PocketBase's `s3` settings section (`enabled`, `bucket`, `region`,
`endpoint`, `accessKey`, `secret`, `forcePathStyle`), stored with the other settings in the
database. Changing it switches the storage of every instance: they reload settings on the
`settings` notification. The secret is masked like the SMTP password. Enabling S3 doesn't move
existing files (neither does PocketBase). `POST /api/settings/test/s3` writes, reads and deletes a
test object with the saved settings and reports the S3 error.

**The client** is built in (`src/s3.rs`, a few hundred lines) instead of the AWS SDK, which would
add many dependencies and megabytes: AWS Signature Version 4 over the shared `reqwest`/rustls
client, so it works in the `scratch` image.
- Operations: PutObject (with the payload's SHA-256 signed; hashed off the async threads above
  1 MiB), GetObject streamed to the client, HeadObject for thumbnails, DeleteObject,
  ListObjectsV2 with pagination and DeleteObjects in batches of 1,000 for record and collection
  deletes.
- Virtual-hosted (`{bucket}.{host}`) or path-style (`{endpoint}/{bucket}`) URLs.
- One retry after a failure before the answer (no connection, one dropped, a timeout) or a 5xx
  (every request can be repeated). When the completion of a multipart upload fails, the object
  and its size are checked first: S3 may have carried it out and lost the answer.
- A connect timeout, and a 5-minute total limit except for downloads, which stream and end when
  no bytes come for 60 seconds, and for the single upload of a file from disk, which may take as
  long as S3 goes on taking it (60 seconds without progress, then 5 minutes for the answer).
- Signing is tested against AWS's published examples; the client and the file flows are tested
  against MinIO (in CI) and s3s-fs.

A misconfigured S3 storage fails every file operation with its error rather than falling back to
the local directory, so files never end up somewhere unexpected.

**Private CAs:** `server.http_ca_file` (`--http-ca-file`) adds a PEM bundle's certificates to
the Mozilla roots of the shared outbound HTTP client, so it covers S3, OAuth2 providers, JWKS
and hooks' `$http`. It's read at startup and applies to the whole process.

**Multipart uploads:** `put_file` (backups, and any file from disk) uploads files over 64 MiB in
16 MiB parts (larger when a file would need more than 10,000), each read into memory and sent,
and retried, on its own; then `CompleteMultipartUpload` (whose 200 can carry an error). A
failure aborts the upload. Tested against a mock server and, in CI, MinIO.

**Presigned downloads:** with `s3.presignedDownloads`, `serve` does everything up to the
download hook as usual (record, rule and file token checks, thumbnail generation), then reads
the file's first 8 KiB from the bucket for its type (a 404 there is a 404 here; an empty file
falls back to a size check) and answers 302 with a SigV4 query-signed GET URL
(`UNSIGNED-PAYLOAD`, only `host` signed). `response-content-type`,
`response-content-disposition` and `response-cache-control` are signed in, so the bucket sends
what `serve` would. Public files are signed at the start of the hour for two hours, so the URL
(and the browser's cache of the download) is stable for an hour and the redirect is cached for
ten minutes; protected files are signed at the start of the minute for five minutes, and the
redirect is `private, no-store`. Signing is tested against AWS's query-parameter example, and the
flow against MinIO in CI (tampering with a signed parameter gets a 403 from the bucket).

### Phase 4a: admin dashboard

**The UI** was first PocketBase's dashboard, embedded unchanged to prove the API compatible; it
has since been replaced by slonbase's own (see "Dashboard redesign" below).

**System collections.** The UI manages superusers and linked accounts through the records API,
so like PocketBase they're collections: `_superusers` (auth) and `_externalAuths` (base). They're
created after the SQL migrations; rows of the private tables earlier versions used are moved in
the same transaction (superusers get new token keys, signing them out once). Superuser auth is
ordinary record auth, so OTP, MFA and password reset work for superusers too.

**API added for the UI:** the full settings model (merged recursively like PocketBase, with the
SMTP password and both S3 secrets masked and kept when left empty), `test/email` (sent
synchronously so SMTP errors are reported), scaffolds (without the auth email index, which
slonbase manages itself), the OAuth2 provider list, collection import (validated against the
registry as it will be, applied in one transaction), truncate, and crons (the jobs' list and a run now; the dashboard could make its own jobs from 2.6).

**The SQL console** is off by default: on SQLite PocketBase's console can only touch its own
database file, but on PostgreSQL it runs with the role's privileges, which for a superuser role
include reading server files and running programs. When enabled (`--sql-console`), read queries
run in read-only transactions (`--sql-console-writes` lets it change data too), and every query
has a 30 second statement timeout and returns at most 1,000 rows unless it asks for more (5,000 at
most).

**The Apple client secret generator** (`POST /api/settings/apple/generate-client-secret`,
superusers, as in PocketBase) signs the ES256 JWT Apple takes as a client secret, from the
team id, key id and `.p8` private key (`ring`), valid for up to 15,777,000 seconds (~6 months).
The dashboard's Apple provider form uses it. (Logs, backups, the Geo Point field, view
collections and slonbase's own dashboard came later.)

### Phase 4b: logs

PocketBase keeps logs in a second SQLite database so writing them doesn't contend with the data.
slonbase keeps them in `_slonbase.logs`, an **unlogged** table (no write-ahead log, so cheap
writes; emptied after a database crash and not replicated, which is acceptable for logs), and
never writes them on the request path:
- A middleware builds the entry after the response is ready (method, URL, status, execution time,
  user agent, referer, the caller's auth collection, optionally its id, and IPs) and queues it.
  The auth extractor fills in the caller through a request extension; error responses carry
  their message and internal details in a response extension.
- A background task writes the queue in batches (up to 500 entries or every 500 ms) with one
  `INSERT ... SELECT unnest(...)`. A full queue (10,000 entries, e.g. while the database is down)
  drops new entries rather than slowing requests.
- A `tracing` layer installed by the binary forwards warnings (level 4) and errors (level 8),
  with their fields, to the same queue.
- Levels and fields follow PocketBase (`data.status`, `data.auth`, `data.execTime`, ...), so the
  dashboard's views and filters work. Filters and sorts compile with the records' compiler,
  against the table described as a collection; `@rowid` sorts by an identity column.
- Settings: `maxDays` (0 disables logging, warnings and errors included; older entries are deleted every minute), `minLevel`,
  `logIP`, `logAuthId`. Dashboard files and successful health checks aren't logged.
- `remoteIP` is the connection's address; `userIP` comes from the first `trustedProxy` header
  with an address (rightmost of a list, or leftmost with `useLeftmostIP`).

- `maxDataSize` (0: 16 KiB) limits an entry's serialized `data`, as in PocketBase: a larger
  entry keeps the attributes that fit whole, in order, and gets `"__pb_truncated__": true`
  (PocketBase's marker, so its tools recognize it). Messages are cut at 8,000 bytes. It's
  applied when an entry is queued, so it covers requests, warnings and errors, and hooks'
  logger alike.

### Phase 4c: rate limits and superuser IPs

One middleware applies both, inside the logger (so rejections are logged). It resolves the
caller once and leaves it in a request extension for the auth extractor, so enabling it doesn't
verify tokens twice.

**Rate limits** match PocketBase:
- Labels, most specific first: `{collection}:{action}` and `*:{action}` for collection endpoints
  (the action names are PocketBase's, derived from the method and path rather than per-route
  bindings), then `METHOD /path` and `/path`. Rules match exactly, or as path prefixes when their
  label ends in `/`; the audience (`""`, `@guest`, `@auth`) must fit the caller.
- Fixed windows per rule and client IP; collection rules count per collection and endpoint.
- Superusers and `excludedIPs` aren't limited; changing the rules resets the counters, and idle
  counters are pruned by the listener.
- Counters are in memory while an instance is alone (like PocketBase, which runs as one). With
  several instances they're shared through PostgreSQL (see "Shared rate limits" under realtime):
  one round trip per limited request, paid only by setups that run more than one instance.

**Superuser IPs:** with a non-empty `superuserIPs`, requests with a superuser token and any
request to the `_superusers` collection (sign-in, OTP, password reset, records) get `403` from
other addresses, and a superuser's file token from them counts as a guest's. The client address
is the trusted proxy header's when configured, else the connection's.

### Phase 4d: backups

PocketBase zips its data directory. slonbase's data is in PostgreSQL, and `pg_dump` isn't an
option (not in the `scratch` image, and it must match the server's major version), so slonbase
exports what it owns itself:
- **What's in a backup:** a manifest (format version, last migration, slonbase version, the
  tables and their columns), the `collections` and `params` system tables (collections, settings,
  the auth secret), every collection's table, and the local storage files when files aren't in S3.
  Short-lived state (realtime events, OTPs, MFA sessions, logs) is left out.
- **Export:** `COPY (SELECT ...) TO STDOUT` in the text format (portable across PostgreSQL
  versions), all in one repeatable-read read-only transaction, so the backup is a consistent
  snapshot; records in `_seq` order so a restore keeps their order. Tables go to temporary files,
  which are zipped off the async threads (deflate, already-compressed files stored).
- **Storage:** the backups directory (`--backups-path`) or the `backups.s3` bucket. Archives are
  streamed to and from S3, never held in memory.
- **Restore:** the archive's manifest is checked (format, and not newer than this version's
  migrations), entries are extracted with zip-slip protection, then one transaction drops the
  collection tables, reloads the system tables with `COPY FROM STDIN`, recreates the tables from
  the restored collections and loads their data. Local files are swapped in by renaming the
  directory. Missing system collections are created, and every instance reloads collections,
  settings and the auth secret (a `restored` notification) and drops its realtime clients.
- **Locking:** a backup or restore holds the instance's lock and a PostgreSQL advisory lock of a
  transaction kept open on one connection (a session lock wouldn't work through a pooler in
  transaction mode), so only one runs across all instances; the health check reports `canBackup` to superusers
  like PocketBase.
- **Schedule:** `backups.cron` is a 5-field cron expression read on the clocks of
  `schedule.timezone` (UTC by default; an IANA name, with the time zone database built into the
  binary, since the release image has no `/usr/share/zoneinfo`), checked every 20 seconds. At a
  daylight saving change a job at a fixed hour runs once (right after the change if its time was
  skipped, the first time if its hour is repeated, as Vixie cron does), and a job in every hour
  keeps to the clock.
  Each scheduled minute is queued once in the job queue (see
  [Services, the job queue and the settings' sections](#services-the-job-queue-and-the-settings-sections)),
  so one instance runs it; a failed backup is tried again after 1, 5 and 15 minutes. Automatic backups beyond `cronMaxKeep` are deleted, oldest first.
- Downloads need an owner's file token (and an allowed IP); uploads are streamed to disk, have no
  size limit, and must contain a valid manifest (one encrypted for an offline key is checked when
  it's restored: the server can't open it before).

**Encryption at rest** (`backups.recipient` or `backups.encryption_key`, `src/backup_crypt.rs`):
the finished zip is sealed before it's stored, streaming, in 64 KiB chunks with AES-256-GCM
(`ring`). Format 2 (since 2.7.3): the header is the magic `SLONBENC`, the format, a mode, the mode's
fields and a random 7-byte nonce prefix. In passphrase mode the fields are the Argon2id cost
(memory, passes, lanes; 64 MiB and 3 by default; when read, at most 256 MiB, 8 passes and 4
lanes, and 1 GiB times passes in all) and a random 16-byte salt, and the key is Argon2id of the
passphrase. One key derivation runs at a time in the process, so concurrent backups, uploads and
restores can't add up their memory. In recipient mode they are the
recipient's 8-byte fingerprint, an ephemeral X25519 public key and an ML-KEM-768 ciphertext (both
from `aws-lc-rs`), and the key is HKDF-SHA256 of the two shared secrets, with the ephemeral key,
the recipient's X25519 key and its fingerprint as context: the backup stays secret while either
X25519 or ML-KEM holds, as in X-Wing. Recipients (`slonbase1…`) and identity files
(`SLONBASE-IDENTITY-1-…`) are base64url with an algorithm byte and a 4-byte checksum, so a typo is
caught. Format 1 (before 2.7.3: PBKDF2-HMAC-SHA256, the iterations and a salt in the header) is
still read. The header is authenticated with every chunk, and a chunk's nonce is the prefix, its
number and a last-chunk flag, so reordering, dropping, truncating or changing anything fails. Encrypted backups keep their `.zip` names
(clients expect them) and are recognized by their magic: restores decrypt them into the temporary
directory first, and so do uploads, except those encrypted for an offline key: they're stored as
they are, once they're long enough to hold a header and a chunk, and their manifest is checked at
restore. The key is configuration, not a setting, so it's never inside
the backups it protects. (PocketBase backups aren't restored as backups, but
`slonbase import-pocketbase` takes a PocketBase backup zip.)

### Phase 4e: batch requests

`POST /api/batch` follows PocketBase: `{"requests": [{"method", "url", "headers", "body"}]}` as
JSON, or multipart with the JSON in `@jsonPayload` and files named `requests.{index}.{field}`;
responses are `[{"status", "body"}]`, and a failure answers `400` with
`data.requests.{index}` holding the failing request's error.
- The record handlers' work is split into `create_in`/`update_in`/`delete_in`, which run in a
  caller's transaction; single requests and batches use the same code. What a write did is
  recorded in the transaction's ledger (`src/ledger.rs`): new files are removed if the transaction
  fails, replaced and deleted files once it commits. The record API, batches, imports,
  truncates, the account flows (verification, password reset, email change, OAuth2 and OTP
  sign-in), JavaScript transactions, SQL from hooks, the SQL console and the settings store apply
  their ledgers the same way once their transactions end; time-series retention and the
  collections API apply their own effects, and revoking tokens is one plain statement with nothing
  to apply.
  Realtime events go to the outbox in the same transaction (the tables' trigger writes them), so
  they're delivered only if the whole batch commits.
- `PUT .../records` is an upsert (an update when the body's `id` exists).
- The batch's `Authorization` is used for every request (theirs are ignored), and rules apply per
  request. The whole batch is limited by `batch.timeout`; dropping the transaction rolls it back.
- Request hooks run per request. Their chains need `'static` closures, which can't borrow the
  transaction, so the batch's connection and transaction live in a task of their own and a
  hook's `next` sends its write there as a job (one at a time, in order; reads for upserts and for
  the current record that update/delete hooks see go the same way, so they see the batch's earlier
  writes). The batch commits with a final message; an error, a timeout or a hook's failure drops
  the channel (aborting the task on timeout), which rolls back. A hook's own `e.response` becomes
  that request's `{"status", "body"}`.
- Difference from PocketBase: `expand` is applied after the commit, so expanded relations show the
  batch's final state rather than the state at that request.

### Geo Point fields and view collections

- `geoPoint` is stored as `JSONB NOT NULL DEFAULT '{"lon":0,"lat":0}'`; input may use numbers or
  numeric strings, coordinates are range-checked, and a required point can't be `0, 0` (like
  PocketBase). The filter language gained function calls: `geoDistance()` compiles to the
  haversine formula (km), and `field.lon` / `field.lat` read the coordinates as numbers.
- A view collection is a PostgreSQL view over its query. On create or update the query is
  prepared (`SELECT * FROM (query) _q LIMIT 0`, in a transaction that's rolled back) to read the
  result columns, which become fields by type (numbers, booleans, dates, JSON for arrays and JSON,
  text otherwise); fields with the same names keep their ids and display options. The view casts
  every column to its field's storage, so records are read by the same code as tables. Views are
  read-only (create/update/delete rules are null and writes are refused), have no indexes, and
  sort by `id` where tables use their insertion order. Unqualified names resolve to collections
  (`search_path = slonbase, public` in the creating transaction), so PocketBase queries work.
- Stability: views are real PostgreSQL views, so a view can't be stale or half-broken at read
  time. Any change to a table drops the other view collections first and recreates them from
  their queries after it (re-inferring their fields), in the same transaction: table changes
  never fail because of PostgreSQL's view dependencies, views follow column type changes, and a
  change that would break a view (removing a column it reads) is refused as a whole, naming the
  view. Collection changes apply views last (and drop them first), as do backup restores, which
  recreate views from their definitions. Rows with a NULL id are left out, single-record reads
  take one row (so duplicate ids can't fail them), and at startup a view collection whose
  PostgreSQL view is missing is recreated.
- Security: a view query runs with the role's privileges on every read, the same exposure as the
  SQL console, so creating or changing one requires `--sql-console`.

### Dashboard, 1.7

- One sidebar replaces the top bar and the collections panel: the sections, the collections
  grouped (base, auth, system; a filter past six), a three-way theme switch and the account
  menu. It folds to icons (kept per browser, names in tooltips) and becomes a drawer below
  920px, under a small bar with the menu, the wordmark and search.
- Warm, muted tokens: paper and stone neutrals, a sage accent (`#4f7a6c`; the earlier defaults
  and PocketBase's still mean "the theme's own"), earthy status colors, and a warm charcoal
  dark theme. Surfaces are told apart by soft shadows and hairlines rather than borders.
- Tabs are a segmented row of pills with a raised active one; the records grid has no outer
  border, a translucent sticky header and taller rows; the record editor is a drawer on the
  right (`Modal size="drawer"`), so the list stays in view.
- The overview leads with a hero: the greeting, the day's state and actions, beside the
  requests of the last 24 hours as a smooth area chart (a Catmull-Rom curve through the hours,
  hover for each hour). Below: four metric tiles, the collections ranked by their records with
  a bar for their share, and a health checklist.
- The sign-in page is split: a sage panel with what slonbase is, beside the form.

### Dashboard redesign (0.x)

- Its own design: a top navigation bar with an underline indicator, a collections panel,
  collection pages with tabs (records, schema, rules, sign-in, indexes, API docs, settings) that
  edit one draft saved from a floating save bar, records edited in a centered sheet with a
  metadata column, a ⌘K command palette, and an overview page.
- Visual language: neutral surfaces (warm off-white or near-black), borders rather than shadows,
  small radii, solid ink primary buttons, outlined chips, a monochrome logo and collection marks,
  and a single muted accent (slate by default, `meta.accentColor` to change it) used only for
  focus, links and selection. Status colors are muted and appear as text or dots. No gradients.
- Motion is quiet: short fades and 4px rises for pages and lists, sliding underlines for the
  navigation and tabs, a sliding thumb for segmented controls, switch transitions, and sheet and
  toast fades. It respects `prefers-reduced-motion`. Entrance animations use
  `animation-fill-mode: backwards`: a transform that stays applied would make the element the
  containing block of `position: fixed` descendants, so overlays are also rendered into `<body>`
  through a portal.
- No build step: plain ES modules with Preact and htm vendored (~17 KB), embedded by `build.rs`
  and gzipped. Every file is revalidated with an ETag (an FNV hash computed at build time) since
  names aren't hashed. `SLONBASE_DEV_UI_DIR=ui/app` serves the files from disk while working on
  them. The Content-Security-Policy allows only the dashboard's own scripts.
- The pages behind email links (`#/auth/confirm-verification/{token}`, password reset, email
  change) and superuser password reset live in the same app, since emails link to `/_/#/auth/...`.

### Phase 5a: Rust extensions

- `slonbase::cli::run(Extensions)` is the whole command line; the binary passes no extensions.
  `Extensions` holds `Hooks` and an `axum::Router<Arc<App>>` merged into the server's routes.
- A hook is `Fn(E, Next<E>) -> Future<Result<E, ApiError>>`; `next.run(e)` runs the remaining
  handlers and then the action (a `'static` closure owning everything it needs), so hooks can work
  before and after the action, or skip it. Handlers can be limited to collections (id or name).
- Request hooks wrap the record handlers. For updates and deletes, the record the hook sees is
  loaded with the caller's rule first (404 otherwise, so hooks never see records the caller can't
  touch); for updates it's merged with the request body, and only keys that differ from the stored
  record are written. Batch requests run request hooks too (see "Phase 4e").
- After-success hooks get every change of a transaction (recorded in the ledger, including
  cascades and relations cleared by a delete) once it commits, from `Ledger::apply`, which starts
  them before it removes any file. They're local to the instance that made the change, unlike
  realtime events, so each change runs them once. A record-by-record truncate keeps only the
  changes some after-success hook reads, and once those pass 1 MiB it writes them to an unlinked
  temporary file next to the backups (one JSON line each, secrets left out), read back for the
  hooks after the commit, so its memory doesn't grow with the collection; the record ids it walks
  are still held (about 200 bytes a record). The cascade of a single record's delete does the
  same, and the file is confirmed on disk before the commit (a disk that can't take it fails the
  delete with a 500 and deletes nothing). What is bounded is the records the delete removes and
  those whose reference it clears (the rows of a relation that doesn't cascade are read as the
  statement that clears them returns them, for the truncate too); the ids of the
  records walked are still held. The bound is per delete, not per transaction: a batch or
  JavaScript transaction holds up to 1 MiB, and one open file once it spills, for each such
  delete until it commits. The ledger keeps each spool with the number of changes
  noted before it, so the hooks of a batch or a JavaScript transaction still get its changes in
  order, and a savepoint's rewind, a rollback, or a commit whose outcome is not known drops the
  spool unread. A delete that an after-error hook for updates or deletes is registered for (it
  is told what the delete undid) keeps its changes in memory instead.
- Cron jobs are checked by the listener's 20-second tick; each matching minute is queued once per
  job in the job queue, and a worker of one instance runs it (the function registered under the
  job's id on that instance).
- The record service (`Core::save_record` and friends) runs with `RequestAuth::system`, a
  superuser without a record, through the same `create_in`/`update_in`/`delete_in`. Filter
  placeholders (`{:name}`) are turned into literal tokens by the tokenizer, so values can't change
  the expression.

### Phase 5b: JavaScript hooks

- QuickJS through `rquickjs` (pure C, compiled with `cc`; prebuilt bindings cover the musl
  targets), behind the default `js` feature. The API is PocketBase's JSVM API, implemented in
  `src/js/prelude.js` on top of three natives: `__native_call(name, argsJson)`,
  `__native_next(stateJson)` and `__native_log`. Values cross as JSON, which keeps the binding
  small and the API in one JavaScript file.
- `hooks.pool_size` threads each own a runtime that evaluated the prelude and every `*.pb.js`
  file, so handler `i` is the same function in every runtime. The first runtime reports the
  registrations, which become ordinary Rust hooks, axum routes (`{path...}` becomes `{*path}`)
  and cron jobs.
- A handler runs on one thread. `e.next()` sends the event state to the async side, which runs the
  rest of the chain and the action and answers on a channel; the thread blocks meanwhile. Natives
  block on the tokio runtime handle (the threads aren't runtime threads, so `block_on` is allowed).
  If the request is dropped, the reply channel closes and `e.next()` throws.
- Database access: `$app` maps to the record service; `$app.db().newQuery()` binds `{:name}`
  placeholders as SQL literals (text dollar-quoted with a tag it doesn't contain) and reads rows
  with `WITH _q AS (...) SELECT json_agg(_q)`, which also works for `INSERT ... RETURNING`.
  Each query runs with `search_path = slonbase, public` (in a transaction of its own, or with
  the caller's path restored after). `$dbx` and the query builder are JavaScript in the
  prelude, a port of dbx's PostgreSQL builder: they produce SQL text with `{:pN}` parameters,
  so all binding stays in one place. `$app.recordQuery()` wraps the built query as
  `SELECT <the record columns> FROM (<query>) t`, to read rows as records.
- Errors: `ApiError` and its subclasses keep their status, message and data; other exceptions answer
  400 "Something went wrong..." and are logged with their stack.
- `routerUse` handlers are `Hooks::on_request` handlers, a layer inside the guard (so rate limits
  and IP rules apply first) around the whole router. JSON and form bodies (up to 32 MiB) are read
  for `e.requestInfo()` and handed on as a fresh body; other bodies stream through unread, so
  uploads aren't buffered twice. A handler's own response wins; otherwise the router's, with the
  handler's `setHeader` headers added. Without handlers the layer is a pass-through.
- The pool grows: handlers nest (middleware → route → `$app.save` → model hook), and with every
  runtime waiting on another a fixed pool would deadlock. Each job counts as queued until a runtime
  takes it; when fewer runtimes are idle than jobs are queued, an extra runtime starts (up to 256
  in all) and stops after 30 s without work.
- Model hooks (`on_record_create`/`_update`/`_delete`) run in `create_in`/`update_in`/`delete_in`,
  so every write path has them. Handlers get the record (the body over the defaults, or over the
  current values; never the token key or a password hash) and their changes are merged back into
  the body, which then goes through the usual validation, so a hook can't store what the API
  wouldn't. Update and delete read the record for the hook without `FOR UPDATE` and take the row
  lock afterwards: a handler that writes the record through another connection doesn't wait on
  its own transaction (that read is a moment older than the locked one).
- The database calls of a JavaScript model hook run in the write's transaction. The write lends
  it (`js::lend`): a `TxHandle` over the borrowed transaction, whose jobs are served while the
  write is awaited, and which the handlers find as they find a `runInTransaction`'s. What the
  calls stored or changed is added to the write's ledger once it ends, whatever the outcome.
- `on_record_validate` runs in the write functions once the record's own validation passed, on
  the final values (no secrets); its changes are ignored, an error rejects the write.
- Execute hooks (`on_record_create_execute`, ...) wrap the statement that writes the record
  (with the create rule check and the realtime event). Hook actions are `'static`, so they can't
  hold the transaction: the action sends the record over a oneshot channel to the write, which
  runs in the caller's future, and waits for its result; `tokio::join!` polls the handlers and
  the write together. A failed statement always fails the write (the transaction is aborted
  anyway), and a write whose `next` never ran fails with "cancelled by a hook". Changes the
  handlers made go through `apply_body` and `validate` again.
- `onModel*` exist only in JavaScript: the prelude registers each handler on the record hook
  (tags other than `_collections`) and the collection hook (no tags, or `_collections`) with a
  builder that picks the event's shape and adds `e.model`. These registrations are sent after
  all others, so they run inside the record and collection handlers' `next`, as PocketBase's
  record hooks (priority -99) wrap its model hooks.
- After-error hooks: `create_in`/`update_in`/`delete_in` record a failed write (not 403/404,
  which PocketBase rejects before its save) in the ledger, and `Ledger::apply` reports those, plus
  the writes of a transaction that failed, in a background task once it rolled back. Updates and
  deletes report the stored record (read then), with an update's data applied.
- Collection hooks run in the collections API under the schema lock: the handlers get the full
  serialization (the one updates merge into), and what they return is parsed and goes through
  `validate::prepare` like the request, with the id kept. Imports run them for each collection they
  create, update or delete, and `on_collection_validate` for each they create or update. The
  after-success hooks get the saved collection (secrets masked) in a background task. The API's
  changes also run the execute hooks around `store::apply` (no channel needed: the change runs on
  its own connection, so the action owns it), and the after-error hooks. A failed import runs
  the after-error hooks (with the import's error) for the collections it got to: those whose
  definitions were read before the failure, or all of them once its hooks ran. Its validate hook
  runs on the definition as merged over the stored collection, before `tx::import` prepares it.
- Mail: every email goes through `Core::send_mail_for`/`send_mail_now`, which run `on_mailer_send`
  around the mailer; auth emails pass their kind and record (without the password hash and token
  key). Handlers scoped to collections only see auth emails of those; the per-kind JavaScript hooks
  are `on_mailer_send` handlers that skip other kinds without entering JavaScript.
- Watching: the server polls a fingerprint of the hooks directory (paths, sizes and mtimes; hidden
  entries and `node_modules` skipped) every second; after a change settles it shuts down
  gracefully (at most 5 s, as realtime streams never end on their own), waits up to 30 s for the
  running jobs and a backup or restore, and `exec`s itself with the
  same arguments, keeping its PID for systemd and Docker.
- Files: a route's multipart uploads and `$filesystem` files (`fileFromBytes`, `fileFromPath`,
  `fileFromURL`) live in the running
  job's thread-local map, by token; JavaScript sees `{_upload, name, originalName, size}`. When
  `$app.save()` meets such values in a field, the native side turns them into `field+` uploads
  (after the kept names) for the record service, so they follow the usual file rules
  (`maxSize`, `mimeTypes`, cleanup if the save fails). The map is cleared when the job ends.

### `@collection` lookups and new device alerts

- `@collection.name[:alias].path` in rules and filters: each distinct `name:alias` becomes a
  `LEFT JOIN name __cN ON TRUE` inside one `EXISTS (SELECT 1 FROM (SELECT 1) __one ... WHERE expr)`
  around the whole expression, so it's true when some combination of rows matches, and the
  `(SELECT 1)` row keeps parts of the expression that don't use the lookup working when the
  other collection is empty. Paths can go through relations of the looked-up collection. At
  most 6 lookups per expression, to bound the joins.
- Sign-ins (password, OTP, OAuth2, after MFA) record a device in `_slonbase.auth_origins`: a
  SHA-256 of the client IP (trusted proxy aware) and user agent, plus a hash of the record's
  token key. Rows with another key hash are dropped first, so anything that rotates the key (a
  password change, a reset) forgets the devices without hooks in each of those paths. A new
  device sends `authAlert.emailTemplate` (`{ALERT_INFO}`: time, IP, user agent) unless it's the
  record's first known device. The last 5 are kept; a failure here is logged and never blocks
  the sign-in. Unlike PocketBase, origins aren't a `_authOrigins` collection yet.

### `strftime()` in filters

PocketBase's filters expose SQLite's `strftime(format, [time-value, modifiers...])`, so filters
and rules written for it use SQLite's time values, modifiers and format codes. slonbase
reproduces them exactly rather than mapping to PostgreSQL's date functions, whose results differ
(SQLite's month arithmetic overflows into the next month, numbers are Julian days, invalid input
gives NULL, and so on):

- `_slonbase.strftime(format, value, modifiers, now_ms)` (migration 12) is a PL/pgSQL port of
  SQLite's `date.c`: a time is a Julian day in milliseconds and/or its fields, with SQLite's
  parsing, rounding, error handling and printf. `localtime` and `utc` take the server's zone to
  be UTC. `now` is the request's time. It is checked against SQLite 3.53 (the version PocketBase
  0.40 bundles) on tens of thousands of random cases; `tests/strftime_cases.tsv` keeps a
  sample of SQLite's results for CI.
- That function costs ~50 µs a row, so date fields with the common format codes and modifiers
  (`+N days|hours|minutes|seconds|months|years`, `start of ...`, `weekday N`) compile to
  `to_char()` and interval arithmetic instead (~0.6 µs a row), guarded to years 2-9999 where
  both calendars agree, with the function as the fallback. `tests/strftime_date_cases.tsv`
  checks that both give SQLite's results.
- NULL results are `''`, as in PocketBase. Multi-valued relation paths give multi-valued
  results (`strftime('%Y', tags.created) ?= '2024'`).

### PocketBase import

- `slonbase import-pocketbase` opens PocketBase's `data.db` read-only with `rusqlite` (SQLite
  bundled, so nothing to install) on a blocking thread; a backup zip is extracted to a
  temporary directory first. Nothing in the PocketBase data is written.
- The schema goes through the collections import (`import_definitions`, shared with
  `PUT /api/collections/import`): `_collections` rows become PocketBase's API JSON (the row's
  columns over its `options`), base and auth collections in one transaction, then each view on
  its own, so a view with SQLite-only SQL is reported and skipped instead of failing everything.
  The CLI process runs with the SQL console on: the operator already holds the database.
- Records are read in `rowid` order (chunks of 500) and inserted with multi-row `INSERT`s, one
  transaction per collection, values converted by field type (0/1 booleans, JSON text for
  multi-value fields, ...) and written with the usual casts. Hooks, validation and realtime
  events are skipped on purpose: this is a copy of data that was valid in PocketBase. Superusers
  and `_externalAuths` rows use `ON CONFLICT DO NOTHING`.
- Files are copied (read and put, never moved) under the same keys; thumbnails and
  `.attrs` files are left out. Settings (a JSON blob in `_params`) go through the settings
  update, section by section of a known list.
- Two general fixes came out of it: indexes may be partial (PocketBase's auth collections have
  `... WHERE email != ''`; the condition is parsed and re-emitted, columns compared with
  literals only), and JSON numbers round-trip exactly (`serde_json`'s `float_roundtrip`;
  without it `23.400000000000002` read back as `23.4`).

### Services, the job queue and the settings' sections

Features are built from three things that know nothing about the features using them. A new
feature registers with them and leaves the request path (records, auth, rules, realtime) alone.

- **Services** (`src/services`): one interface each for what a feature does on a user's behalf.
  `outbound` sends HTTP requests to addresses a user typed in (public addresses only, no
  redirects to private ones), `mail` sends email to addresses a user typed in (a limit on
  recipients, no header injection), `sql` runs statements under the SQL console's policy, and
  `access` says whose permissions apply (a role, or the system for scheduled work an owner set
  up). A failure says whether trying again could help (`Failure::transient` or `permanent`), and
  may name the wait.
- **The job queue** (`src/queue.rs`, `_slonbase.jobs`): background work as rows.
  - A job has a kind, a reference, a payload and a number of attempts. What runs a kind is
    registered when the core is loaded (`Handlers::register`); the queue knows no feature.
  - Every instance runs workers. A worker claims the next due job with
    `FOR UPDATE SKIP LOCKED` and holds it with a 90-second lease; the instance renews the leases
    of all its running jobs every 20 seconds in one statement, on the workers' pool or, when the
    running jobs hold all of it, on the API's. A lease that runs out (the instance stopped) frees
    the job for another attempt, or fails it when none is left. An instance never takes a job it
    is itself still running.
  - A job queued with a `dedupe` key exists once: a cron job's key is its id and the minute, so
    it runs once a minute across instances.
  - A handler that fails with a retryable failure is queued again for later (the wait the
    failure names, or 30 seconds doubling up to 5 minutes) until its attempts are used. The
    waiting job is a row, so retries survive restarts.
  - Workers use a reserve of connections of their own (`database.job_connections`: 2 by default,
    1 when `max_connections` is below 8, so 1 for a project), carved out of `max_connections`,
    and `Core::db()` answers with it inside a job, so background work never waits on, or
    takes, a connection of the API. A worker with nothing to do holds no connection and asks
    nothing of the database until a job is queued or due; it looks every 10 minutes for jobs
    left by instances that stopped. Finished jobs are deleted after a week.
  - Kinds today: `cron.user` (a run of a dashboard job; one history row however many attempts,
    found again through `job_runs.queue_job`), `cron.notice` (one failure or recovery notice to
    one address or the webhook, 3 attempts), `cron.hook` (a run of a job registered by code),
    `backup.auto` (the automatic backup, 4 attempts) and `template.send` (an email of a template
    sent through the API). A scheduled run that waited more than 10
    minutes before its first attempt is dropped.
- **The settings' sections** (`settings::SECTIONS`): each top-level key of the settings is a
  section with a row of its own in `_slonbase.params` (`settings:<section>`, sealed like the
  rest when there is an encryption key). The table says which sections are private (changed
  through an API of their own, never sent by `/api/settings`) and which values are secrets
  (never sent back, kept when an update leaves them empty); storage, the API's representation
  and the merging of updates all go by it. A change takes an advisory lock, reads the stored
  settings, validates the whole and writes only the sections that differ, so changes made at
  the same time are applied one after the other. Settings stored as one value (`settings`, up
  to 2.6) are read as they are, a section's own row counting over them, and converted at the
  first start or the first save (a restored backup).

- **Automations** (`src/automations.rs`) are the first feature built on all three. An
  automation is a dashboard job of type `steps`: the job's schedule, retries, notices, history,
  roles and storage (the private `cronJobs` section) are unchanged, and the type's work is to
  run the steps. Each step goes through a service (records, `outbound`, `mail`, `sql`) or the
  template library, so it inherits that service's rules.
  - Data flows by name through Jinja expressions (`src/templating.rs`, on `minijinja` without
    its loader: no include, no import, a work limit and an output limit). A filter takes data
    only through bound parameters and an SQL statement is run as saved, so neither is ever
    built from data.
  - What the finished steps produced is kept with the run (`job_runs.state`, never shown by the
    API and cleared when the run ends), after every step and every item of a repeated step. An
    attempt that follows a failed one reads it and continues at the step and item that failed.
  - The history keeps each step's numbers, never rows or responses.
  - Email templates (`src/templates.rs`) live in the private `templates` settings section, so
    they are sealed, backed up and synchronized like the rest. Values are HTML-escaped in the
    body and a subject must come to one line.

`GET /api/extensions` (Settings, Extensions) lists what an instance has loaded: hook files,
handlers and routes, cron jobs registered by code, the queue's kinds and the settings' sections.

### Events: automations started by a record's change

`src/events.rs`, `src/origin.rs`, migration 23.

- **The source is the realtime outbox.** Every change of a collection table is already written
  to `_slonbase.events` by a trigger, in the change's transaction, with its transaction id. An
  automation with `trigger.type = "record"` is started from those rows, so changes by any writer
  count and rolled-back ones never do. Nothing new is written per change, except for updates
  of watched collections, which also record the names of the fields that changed (`changed`; the
  trigger looks the collection up in `_slonbase.event_watchers`, one index probe per update).
- **A durable cursor.** `_slonbase.event_cursor` holds a transaction snapshot: changes visible
  in it were dispatched. One pass, under an advisory lock so one instance dispatches at a time,
  reads the changes not visible in the snapshot (the query realtime's poller uses), inserts a
  queued job for each automation they start, and stores the new snapshot, all in one
  transaction. So a change is turned into runs exactly once whatever stops in between, and
  transactions that commit out of order are neither skipped nor read twice (event ids don't
  follow commit order; snapshots do).
- **Boundaries are written with the settings.** `settings::modify` calls `events::reconcile`
  in the transaction that saves the settings (when who watches, or the pause, changed), under
  the dispatcher's lock: the save and these happen together or not at all, and no pass runs
  across them. It writes who watches and since when (`event_watchers`: a change older than an
  automation's `since` is not its own, however late a pass comes), creates the cursor with the
  first watcher and removes it with the last, keeps every pause of the last day (a change made
  in one is not run, even when it is read after later pauses), and stores a fingerprint of the
  watchers. A pass goes
  by its instance's copy of the settings, and only dispatches when that copy's fingerprint is
  the stored one: an instance that has yet to hear of a save stands back instead of moving
  the cursor past changes meant for an automation it doesn't know. The dispatcher runs the
  same reconciliation from the stored settings when it starts and when it finds a mismatch,
  which covers a restore and settings changed by other means.
- **Pruning.** The outbox is pruned after five minutes as before, except rows the cursor has
  not passed, which stay up to a day. Without an automation of this kind there is no cursor, no
  pass and no database work: the dispatcher only waits to be told the settings changed.
- **Runs** are queued jobs of the same kind as scheduled runs (`cron.user`, payload
  `trigger: "record"` with the change), so retries, the history, notices and the kept state of
  a retry are the same code. They are not exclusive per automation: each change has its run.
- **Loops end by construction.** A run executes inside `origin::scope(chain)`, where the chain
  is the automations the change came through plus this one. Every transaction that writes
  records (the record service, the SQL console's, the JavaScript natives', the transaction task
  of `runInTransaction`) calls `origin::mark`, which sets `slonbase.origin` for the transaction;
  the trigger copies it into the event. The chain is a task-local, handed to a JavaScript
  runtime's thread with the job it runs. The dispatcher starts no automation that is already in
  an event's chain and nothing for a chain of three. What a run causes through another server
  is not marked; the limit of 1000 waiting runs per automation bounds it.
- **Bounds:** 5000 changes per pass, 1000 waiting runs per automation; what is dropped is
  logged and, per automation, recorded in its history.

### Signed webhooks, limits on JavaScript, extension settings

- **Webhooks** (`src/services/webhook.rs`) follow Standard Webhooks: HMAC-SHA256 over
  `id.timestamp.body` with a server-made `whsec_` secret, https only, through the guarded
  outbound request. The delivery id is derived from the run, the step and the item, so retries
  repeat it. A secret is stored with its step (the settings row is sealed) and never leaves the
  server after the answer that made it; rotation keeps the previous one for 24 hours.
- **JavaScript limits** (`src/js/mod.rs`): QuickJS's interrupt handler checks a deadline per job
  (handlers: `hooks.timeout_seconds`; cron jobs: an hour; step functions: five minutes). The
  deadline moves by the time a handler waits in `e.next()` and in native calls, so it bounds
  the time JavaScript runs. Each runtime has a memory limit. A
  runtime that was interrupted or ran out of memory is dropped and a fresh one started in its
  place, since its globals are in a state nobody chose.
- **Extension settings** are a private section of the settings (`extensions`: values by page),
  so storage, sealing, backups and synchronization between instances are the settings'. A page's
  form is declared by code at load (`Hooks::settings`, `settingsAdd`) and never stored.
- **Type definitions** (`src/js/types.rs`): a hand-written declaration of the hook API
  (`src/js/types.d.ts`; a test checks every hook of the prelude is declared) followed by a
  record type per collection generated from the registry.

### Performance

Where the time goes was measured, not guessed: CPU split between slonbase and PostgreSQL
under load (`/proc` ticks per process), instruction profiles of the server (callgrind on the
`profiling` build profile), and `EXPLAIN ANALYZE` and pgbench on the database side.

- **Allocator.** The release binaries are static musl builds, and musl's allocator serializes
  threads on every allocation: the 1.2.0 binary answered lists at a quarter of the speed of
  the same code built for glibc, with slonbase at 250% CPU and PostgreSQL idle. The binary
  (`src/main.rs`, not the library) uses mimalloc.
- **Prepared statements** (`db::TextQuery`). PostgreSQL parsing and planning every query was
  most of its work for small queries: pgbench runs a lookup by id 2.7× faster prepared.
  Queries now run as statements prepared once per connection, but only SQL seen before
  (`seen_before`: a process-wide set of SQL hashes), so one-off SQL (a filter typed once, or
  an attacker's stream of distinct filters) runs unprepared as before and can't fill the
  caches; each connection keeps at most 256 statements, and every connection's are dropped
  when collections change. A statement whose result type changed under it (a table altered by
  another program) is dropped and the query run unprepared. List pages pass `LIMIT` and
  `OFFSET` (or a cursor's values) as parameters, so every page of a list shares a statement.
  Lookups whose SQL only depends on the collection (the auth record of a token) use deadpool's
  cache directly.
- **Cursor pages** (`records::cursor`). `OFFSET` reads and drops every row before the page, so a
  list asked with `cursor` starts after the last record's sort values instead: the first key's
  bound on its own (`a >= $1 AND (...)`) lets an index on it start the scan there. When that key
  has its `NULL`s after the values, they're asked for by a second query once the first runs
  out, since an `OR a IS NULL` would make the scan start at the beginning. A page asks for one
  row more than it holds, which says whether there is another. The cursor holds the values as
  text with their `pg_typeof` type names, sealed with AES-256-GCM under a key derived from the
  installation secret (HMAC-SHA256 with the label `slonbase list cursor v1`); the associated
  data is the collection id, whether the caller is a superuser, the caller's auth collection and
  record ids (empty for a guest), and the `sort`. What a sort orders by and which records the
  caller can list depend on who asks (hidden fields, list rules on `@request.auth`, emails shown
  to their owner and managers), so a cursor opens only for the caller who made it. Rules that
  read the request's headers, query or body can't be bound this way: a cursor is meant for the
  same request. The values are
  bound as parameters, but the type names are inlined as casts: the only exception to "never
  inlined" above, safe because only this server can write a cursor that opens. Changing the
  secret ends every cursor.
- **List totals** (`count_cache`). `count(*)` visits every matching row (2.4 ms for 10,000,
  against 0.3 ms for the page itself), so totals are kept between requests: keyed by the exact
  count SQL and parameters (the rule's, so the caller's id), valid while the generations
  they were counted at are current, and at most 5 s. Each collection has a generation, and an
  entry holds those of the collections its SQL reads (its own, and those its rule and filter
  join), so a busy collection doesn't drop the totals of the others. A collection's generation
  moves on every change any instance or program makes to it (the new outbox events the poller
  reads, which `changed` notifications wake it for), and at once on this instance's own
  commits (`Hooks::committed`, auth updates). Records imported with their events off move it
  here at once and on the other instances by a `counts:<collection id>` notification. The
  generation of all data moves on changes that
  don't say where: collection changes, restores and imports, SQL a hook ran in a transaction,
  and SQL the triggers don't see (the SQL console, and `TRUNCATE` from hooks), which the other
  instances hear of by a `counts` notification. They're read before counting, so a write
  committed during the count leaves the entry stale, not wrong. Not cached: view collections (their query may read any
  table), counts touching a view, and SQL that depends on the request's time (`@now` and the
  other date macros, `strftime()`: `Params::time_dependent`). Bounded to 4,096 entries and 8 KiB
  keys.
- **Lists written from the rows.** When nothing changes records on the way out (no list or
  enrich hooks, no `expand`, no `fields`), `access::RecordRow` serializes each row as
  `output_record` would build it, without a map per record (the maps, their keys' hashing and
  the copy into the response were a third of a list's instructions). A test compares both
  paths byte for byte over every field type. Hidden emails are removed keeping the other
  fields' order (`shift_remove`; it was a swap before).
- **The dashboard** is served under `/_/v/{build hash}/`, cached for a year as immutable,
  since a new build has another hash; `index.html` (revalidated) links its files there and
  preloads every module (`modulepreload`), so the first load fetches them in parallel instead
  of as each import is found, and later loads only revalidate the page. Pages most visits
  never open (the diagram, Logs, Health, the SQL console, Projects, the API docs) load when
  first shown (`lazy()` in `core.js`), and the build leaves them out of the preloads.
- **In the dashboard,** a list seen before is shown at once from memory while the fresh one
  loads (`remembered` in `api.js`: 40 responses, this tab only, cleared when the signed-in
  account changes); record pages over 80 rows draw the rows in view and 15 on each side, with
  spacer rows for the rest (`useRowWindow`); deletes and saves show in the table before the
  server answers, and a refused delete puts the rows back.

- **Writes, 1.7.** A create through the API ran as fast as pgbench's insert with the
  realtime trigger, and that was the limit: the trigger's `pg_notify` made commits take
  PostgreSQL's notification-queue lock one at a time (pgbench, 32 clients: 352 inserts/s
  with the NOTIFY, 7,108 without it). The outbox is now read from snapshots (see "Reading the
  outbox" under realtime), so writes commit in parallel again; one coalesced notification
  tells the other instances, if there are any.
- **Creates in one round trip, 1.8.** A create through the API sent BEGIN, its INSERT and
  COMMIT (pgbench on the same machine: 16,911 transactions/s that way, 28,406 single
  INSERTs). When nothing can undo the INSERT once it ran (no execute hook around it, no create
  rule checked against the inserted record), it runs without a transaction, which is the
  same thing in one round trip (`creates_without_transaction`). Updates keep theirs: they lock
  the current row to apply modifiers (`views+`). Deletes can cascade.
- **Compression, 1.7** (`server::compress_json`). JSON answers are built in memory, so the
  whole body is gzipped in one pass (level 1, zlib-rs, a compressor kept per thread and reset)
  and sent with its `Content-Length`: a 30-record page goes from 14.5 KB to 2.2 KB for about
  25 µs. The first version used tower-http's streaming `CompressionLayer` (miniz, level 4,
  brotli or gzip) and cost lists 22% of their throughput on the benchmark; this one costs
  about 8%. Measured on that page: miniz at level 4, 218 µs; zlib-rs at level 2, 48 µs
  (1.7 KB); Rust's brotli 64 µs at quality 1 (1.8 KB) and 180 µs at quality 4 (1.5 KB), so
  brotli isn't offered. Never compressed, against BREACH (a page that reflects attacker text
  next to a secret leaks it through the compressed length): answers on the sign-in,
  refresh, impersonation, file token, setup and Apple client secret paths, and any JSON
  answer containing `"token"` (one scan of the bytes), which covers custom routes that sign
  users in. Files and `no-transform` answers are left alone.

### Tried and left out

- **PostgreSQL building list responses.** A prototype (in 1.2's cycle) had PostgreSQL write each
  record's JSON for lists without hooks, `expand` or `fields`, and sent the rows as they came.
  On the benchmark (`bench/`, alternating builds), plain lists of 30 got about 15–20% faster;
  sorted, filtered and signed-in lists about 5%, within the run-to-run noise. Not worth a
  second serializer that every field type would have to match byte for byte (PostgreSQL also
  writes some numbers differently, `1e+21` against `1e21`). Writing the JSON in Rust straight
  from the rows (above) gets most of the gain with the same bytes.

## Configuration

Precedence: flags > environment variables > config file > defaults. Unknown keys in the config
file are rejected, so typos fail loudly. Values from flags or env vars are never written back to
the file.

**Encryption at rest** (`server.encryption_key`, `src/secrets.rs`). The settings' sections (one
row each, see "Services, the job queue and the settings' sections") and the `auth_secret` row of
`_slonbase.params` are stored as `{"sealed": base64}`: AES-256-GCM with
the key's 32 bytes, a random 96-bit nonce before the ciphertext and tag, which is PocketBase's
`security.Encrypt` layout, so a PocketBase import with the same key opens its settings (CI
imports from a real PocketBase with `PB_ENCRYPTION`). Every read and write of those rows takes
the core's key. On start with a key, plain rows are sealed (with a compare-and-set, so instances
starting together don't fight); a sealed row without the key, or one the key can't open, is a
`KeyError`, which stops startup rather than being retried. A restore checks, inside its
transaction, that the restored rows open with the installation's key, and rolls back otherwise.
OAuth2 client secrets in collection definitions are stored as `{"sealed": ...}` in place of the
string (`secrets::seal_collection`, applied by `store`'s `_with` functions, which every caller
passes the key to; the forms without it remain for library users), so a definition can't be
read as a collection unopened; projects' role passwords are stored as `sealed:<base64>`
(`seal_text`). Plain ones are sealed on start (`seal_plain_rows`), and a restore checks the
collections' secrets too. `slonbase rekey` rewrites all of it, in the main database and every
project's, in one transaction each.

## Distribution

- **Static musl binaries** for `amd64` and `arm64`, cross-compiled in CI with `cross`.
- **`.deb` and `.rpm`** built with nfpm (`packaging/nfpm.yaml`). They contain:
  - a hardened systemd unit
  - a dedicated `slonbase` system user
  - `/etc/slonbase` (config) and `/var/lib/slonbase` (data)
  - `/etc/default/slonbase` for environment settings

  The `.deb` recommends `postgresql` but doesn't require it, so remote databases work without
  installing a local server. Purging removes the config and local data, never the database.
- **Docker**: `Dockerfile` builds from source (used by Compose). Releases use
  `packaging/Dockerfile.release`, which copies the CI-built binaries into a `scratch` image, so
  multi-arch images need no emulation.
- **Releases**: bumping the `Cargo.toml` version on main makes one. When CI passes on main and
  that version has no tag, `release.yml` tags the commit and publishes a GitHub release
  (packages, tarballs, `SHA256SUMS`), `ghcr.io/ayeshrodz/slonbase` and the apt and dnf
  repositories. Pushing a `v*` tag by hand works too; it must match the `Cargo.toml` version.
- **apt and dnf repositories**, signed with the key in the `REPO_GPG_PRIVATE_KEY` secret and
  hosted on GitHub Pages (`scripts/build-repo.sh`: `apt-ftparchive`, `createrepo_c`,
  `rpmsign`). Each release rebuilds them, so users get updates with `apt upgrade` or
  `dnf upgrade`.

## Testing

Behaviour is checked against real software, not mocks: PostgreSQL for everything that touches the
database, and PocketBase for everything that claims to match it. What each test covers is in the
test files; how and when they run is in [the CI workflow](../.github/workflows/ci.yml).

- **Unit tests** sit beside the code in `src/`.
- **Integration tests** (`tests/`) run against a real PostgreSQL
  (`SLONBASE_TEST_DATABASE_URL`), and each test creates and drops its own database. Tests that
  need more (an S3-compatible server, the pgvector, PostGIS and TimescaleDB extensions) run when
  the matching environment variable is set, which CI does.
- **Compatibility suite** (`compat/`): the official `pocketbase` SDK against a slonbase server and
  against a PocketBase release. Both have to pass the same assertions, so an expectation only
  stays if PocketBase meets it too, and the deliberate differences are left out of the shared
  ones. It also holds differential runs (the same requests sent to both servers, answers
  compared), the import of a PocketBase backup and upgrades from earlier slonbase releases. See
  [compat/README.md](../compat/README.md).
- **PostgreSQL versions**: every supported major version, 15 (the oldest) to 18, runs the whole
  suite for a release, every night, a run started by hand, and a change to CI itself, the
  dependencies or the migrations. Other code changes run it on the oldest and the newest
  (`scripts/ci-plan.sh` decides).
- **Benchmarks** (`bench/`) compare slonbase, PocketBase and PostgREST on the same data and
  workloads: [bench/README.md](../bench/README.md).
- **Soak tests** (`soak/`) run sustained mixed traffic on two instances sharing a database:
  [soak/README.md](../soak/README.md).
- **Smoke test** (`scripts/e2e-smoke.mjs`): a built binary is set up and used the way a person
  would, on each platform it is released for.
- **Installer tests** (`scripts/installer-test/`) install the `.deb` and `.rpm` packages in
  containers and upgrade them.
- **Fleet tests** (`scripts/fleet-test/`) run several instances on one database behind a
  balancer: [scripts/fleet-test/README.md](../scripts/fleet-test/README.md).

## Roadmap

What comes next, and where help is welcome: the [roadmap](../ROADMAP.md). What has been built so
far, in order:

0. **Foundation** (done): server, config, setup mode and wizard, system migrations, packaging,
   CI and releases.
1. **Collections** (done): schema management, CRUD, filter/sort/pagination, API rules,
   superuser auth.
2. **Auth** (done): superusers and auth collections, password sign-in, verification, password
   reset, email change, impersonation, settings and mail; OAuth2, OTP and MFA (done).
3. **Realtime** (done: `LISTEN/NOTIFY` outbox, multi-instance sync), **relation paths and
   expand** (done), **files** (done: local or S3 storage, thumbnails, protected files).
4. **Admin dashboard** (done: system collections, settings; now slonbase's own UI), **logs**,
   **rate limits**, **backups** and the **batch API** (done).
5. **Extensibility** (done): Rust library API (hooks, routes, cron jobs, record service) and
   JavaScript hooks with PocketBase's API.
6. **Operations** (done in 0.6): realtime triggers on every table (changes from any source),
   subscriptions forwarded between instances, shared rate limits, `@request.auth` relation
   paths, Prometheus metrics, upgrade tests from every release.
7. **Parity details** (done in 0.7): `strftime()` in filters, deleting files when a file field is
   removed, OIDC `id_token` validation, Sign in with Apple and its client secret generator,
   the request log's `maxDataSize`.
8. **Hardening** (done in 0.8): S3 multipart uploads and a custom CA, backup encryption at rest,
   soak tests (and the realtime delivery fix they led to), a Health page and a schema diagram in
   the dashboard.
9. **1.0** (done): a documentation site, a [stability promise](stability.md) for the API,
   configuration and on-disk format, and setups for hosting platforms (Render's is one click; the
   Coolify, Dokploy and Railway ones are ready for their catalogs, see `deploy/README.md`).
10. **1.1** (done): a security review of the whole platform, with its fixes. **1.2** (done):
    presigned S3 downloads, Bitbucket, Twitch, Spotify, Patreon, Kakao and X sign-in, and the
    auth email throttle shared by the instances. **1.3** (done): the settings and the signing
    secret encrypted at rest, and lists 5 to 8 times faster (see [performance](#performance)).
11. **1.4–1.6** (done): fifteen more OAuth2 providers (every PocketBase preset but VK), any
    regular expression as an autogenerate pattern, and PocketBase's `fields` picker with
    nested paths and HTML excerpts, compared against PocketBase's own output.
12. **1.7** (done): a redesigned dashboard; writes that commit in parallel (the outbox read by
    snapshot instead of a NOTIFY per write); gzip for JSON answers; previews of view
    collections; a differential runner against PocketBase in CI.
13. **1.8** (done): a security review of what 1.7 added (see the
    [security reviews](security-review.md#what-17-added-180)), creates in one round trip, and
    an outbox reader that costs less when idle and isn't slowed by long transactions.
14. **1.9** (done): a health check that shares its database probe for a second and cheaper
    single-record reads; view fields copied from their source collections (and view records'
    files served), as PocketBase does; the VK provider, the last PocketBase preset; the
    differential runner over auth flows, batch requests and error codes; and accessibility and
    screenshot checks of the dashboard in CI.
15. **1.10** (done): the dashboard redesigned as a developer tool: IBM Plex Sans and JetBrains
    Mono, a status bar, neutral GitHub-like colours, flat buttons and far less motion.
16. **1.11** (done): a command center for every project in the main installation, projects
    on other PostgreSQL servers, and an SQL console that only reads unless allowed to write, with
    limits, a schema browser and exports.
17. **2.0** (done): Settings revamped so that every setting does something: appearance with
    named accents, the application's name and images used everywhere, a sign-in page of your
    own, an email designer with a layout and new placeholders, the jobs' history (backups and
    cron jobs), encrypted backups shown as such, storage facts, CORS, maintenance and HTTPS
    only, log settings, import diffs, roles for superusers and API keys.
18. **2.1** (done): lockout after failed sign-ins, the interval between auth emails, file size
    and thumbnail settings and token lifetimes in Settings, and a rate-limit tester.
19. **2.1.1** (done): batches and uploads take turns so the dashboard stays usable during bulk imports,
    and the overview and Health say when request logging is off.
20. **2.1.2** (done): a dashboard whose parts can be told apart (layered surfaces in both themes,
    controls in the accent colour, the mail preview below its editor, a scrolling overview list).
21. **2.1.3** (done): a leaner release pipeline: packages built once, one CI build shared by the
    jobs that run it, the source image built only when its inputs change, and apt and dnf
    repositories that keep the five newest versions (the Pages artifact had outgrown 1 GB).
22. **2.2** (done): the site on its own domain, <https://slonbase.com>, and an installation that
    starts from a bare Linux server: `install.sh` installs PostgreSQL if needed, creates its role
    and database, installs the package and creates the first superuser.
23. **2.3** (done): several instances tested for real (behind a balancer, behind PgBouncer with
    `database.listen_url`, projects on other servers), Health checks for a fleet, and a
    [scaling guide](scaling.md).
24. **2.4 and 2.5** (done): security hardening after an outside review: the sign-in lockout on
    by default, configuration warnings, a realtime stream that ends with its session, and an
    explicit role decision for every API route (see the
    [security reviews](security-review.md)).
25. **2.6** (done): cron jobs made in the dashboard (clean up records, call a URL, send an email,
    run SQL), with retries and failure notices.
26. **2.7** (done): [automations](automations.md) of up to 20 steps on a schedule or when a
    record changes, email templates and signed webhooks; time, memory and network limits for
    hooks; types and a development mode for hook authors; a two-level Data page and a Health
    page per instance; experimental macOS and Windows archives.
27. **2.8** (done): data beyond plain fields ([places, vectors, time series, materialized views
    and bulk import](api/data.md)); record history, aggregates, upserts, cursor pages and
    full-text search; generated fields, exact numbers and constraints; custom realtime topics;
    PostgreSQL 15 as the oldest version. Its patch releases carry the fixes of a review of the
    whole code (2.8.2 and 2.8.3), and an API reference and illustrated guides (2.8.4).
