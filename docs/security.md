# Threat model and hardening

What slonbase protects, what it trusts, and how to check a deployment. It's written for people
deploying slonbase and for anyone reviewing its security: if you find a way around anything
below, please [report it privately](https://github.com/ayeshrodz/slonbase/security/policy).

## What slonbase trusts

| Who or what | Trusted with | Not trusted with |
|---|---|---|
| **Clients** (browsers, apps, anyone on the network) | Nothing: every request is checked | Filters, sorts, `expand`, file names, uploads, headers, tokens |
| **App users** (records of auth collections) | What the collection's API rules allow them | Anything else, including other users' records and hidden fields |
| **Superusers** | The installation's data, schema and settings, within their role (owner, admin, developer, viewer) | Other projects' data, unless they're superusers there too |
| **Hooks and migrations** (JavaScript files on disk) | Everything the server can do | (They're your code: deploy them like code. They can read the whole environment of the process, including the database URL, with `$os.getenv`; see [limits and what a hook can read](extending.md#limits-and-what-a-hook-can-read)) |
| **The PostgreSQL role** slonbase connects with | Its database | Should not be a PostgreSQL superuser |
| **Your reverse proxy** | The client's address, but only when `trustedProxy` is set (and, with `trustedProxy.peers`, only on connections from the listed addresses) | Headers, when `trustedProxy` isn't set or the connection isn't from a listed proxy |

## The boundaries, and what enforces them

**Authorization.** Each collection has list, view, create, update and delete rules in one filter
language, compiled to SQL. The same compiled rule applies on every path a record can take:

- list and view, and the counts in list responses;
- filters and sorts sent by a client: they can only reach records and fields the client could
  list, through relations and `@collection` too;
- `expand`, forward and back (`*_via_*`);
- protected files (served with a short-lived file token, checked against the view rule);
- realtime events (each subscriber gets only the records it may view);
- update, delete and batch requests.

`tests/authz_matrix.rs` checks all of these paths against one set of rules on every change, so a
path that disagrees fails CI.

**Injection.** A client's values reach PostgreSQL only as parameters, never as SQL text. Field
and collection names are checked against the schema and quoted. A generated test compiles
thousands of filters full of SQL and filter metacharacters and checks that none reaches the SQL
(`src/filter/compile.rs`).

**Authentication.** Tokens are HMAC-SHA256 signed with a key made from the installation's secret,
the collection, the token's kind and the record's own token key, and every request checks the
record in the database. So changing a password, deleting the record or
`POST .../records/{id}/revoke-tokens` ("sign out everywhere") ends all of its tokens at once, on
every instance. That database lookup is deliberate: a cache would delay revocation. Collections,
with their rules, are kept in memory: another instance is told of a change and applies it within
milliseconds, and each instance also compares what it holds (the signing secret too) with the
database every 5 seconds, so a notice that was missed, or a read that failed, delays a changed
rule by seconds while the instance can reach the database.
Passwords are hashed with bcrypt, or with Argon2id if you turn it on (`security.password_hash`, see
[password hashes](#password-hashes)); OTPs and MFA are available; an encryption key seals the
signing secret and the settings' secrets at rest.

**Abuse.** Rate limits (on for new installations) count per address, shared by the instances
through PostgreSQL. If the shared count fails, each instance counts its share of the limit until
it works again, so the total still holds, and Health shows it. The sign-in lockout (on by
default since 2.4) counts failed password sign-ins per identity and address. Auth emails are
throttled per account. At most one password hash per CPU is computed at a time, so sign-ins
leave the rest of the server its share; a request that waits more than 5 seconds for its turn is
answered `503`, its password unchecked and uncounted (slonbase only).

**Transport and browsers.** slonbase doesn't terminate TLS: run it behind a proxy that does, and
set an https application URL (Health warns otherwise). Responses carry protective headers; CORS
allows any origin by default (as PocketBase), and can be narrowed.

**Superuser tools.** The SQL console is off by default; when on, it only reads unless writes are
allowed too, and it can run as a separate, restricted PostgreSQL role
(`--sql-console-role`). A view's query is checked against that role when it is tried or when a
request creates or changes it; saved views are read as slonbase's role. That role guards against mistakes, not against the owners who use the
console: on slonbase's own connection, a statement can switch back with `RESET ROLE`. Hooks run with the server's privileges, by design. An automation's
*Run SQL* step (or a cron job of that type) is the console on a schedule: owners only, only with the console on, writes only
when the console allows them, as the console's role and with its limits. A view's query runs SQL
too: writing one, or trying one, is also an owner's, and so is writing the links of accounts to
OAuth2 providers (`_externalAuths`), since a link to a superuser signs in as them. That covers
the collection itself: an import is checked, definition by definition, as a direct change of the
collection it replaces. A superuser of any role can unlink their own account from a provider.

**Outbound calls.** The token, user info and key requests to OAuth2 providers reach public
addresses only, unless the configuration lists the provider's host
([OAuth2 providers on private networks](configuration.md#oauth2-providers-on-private-networks)).
The OAuth2 avatar download and the *Call a URL* and *Send a signed
webhook* steps of automations (and cron jobs of those types) only reach public addresses: every address a name resolves to must be public (no loopback, private,
link-local or metadata address), the connection goes to the addresses just checked, and each
redirect is checked the same way (the same goes for the webhook that reports a failing automation). Only admins and owners can
make such a step; header values are
stored with the other private settings and shown hidden.

## Configuration warnings

Some settings are valid and documented, and are only safe with something more. slonbase lists
them on the dashboard's Health page, in `GET /api/settings/warnings` and in the log at start. They
change nothing by themselves. The checks of OAuth2 providers cover every auth collection,
`_superusers` included:

- **`trustedProxy.headers` without `trustedProxy.peers`:** any client can send those headers and
  choose the address that rate limits and sign-in lockouts see. Name your proxies in
  `trustedProxy.peers`, unless only the proxy can reach slonbase.
- **An OpenID Connect provider without `extra.jwksURL`:** the `id_token` is trusted because it
  comes straight from the provider's token endpoint, as OpenID Connect allows when that endpoint
  is reached over TLS, and its signature is not checked. Use an `https://` `tokenURL` (slonbase
  does not require it by default, and does not stop the provider's redirects from leaving TLS, so
  make sure the token endpoint and any redirect it answers with use HTTPS), and set `extra.jwksURL` to check the signature too. With
  `extra.requireSignature` set to `true`, slonbase refuses the provider unless `jwksURL` is set,
  and requires `tokenURL`, `jwksURL` and `userInfoURL` to be `https://`. A provider with a
  `userInfoURL` takes the user from that endpoint, **not** from the signed token, so leave
  `userInfoURL` empty to rely on the signature for sign-in. With `requireSignature`, the token,
  `jwksURL` and `userInfoURL` requests also refuse a redirect to a URL that isn't `https://`.
- **An OAuth2 provider with an `http://` URL, or whose redirects leave `https://`:** the
  warnings list a provider whose `authURL`, `tokenURL`, `userInfoURL` or `extra.jwksURL` is plain
  `http://` (`oauth2PlainHttp`), since what it exchanges is not encrypted. Providers follow
  redirects as in every earlier release, including a redirect from `https://` to `http://`. Set
  `extra.httpsOnly` to `true` on a provider to refuse such a redirect on its token, key set and
  user requests (it is on for providers with `requireSignature`); nothing changes for a provider
  that doesn't set it.
- **An empty `manageRule`, `updateRule` or `deleteRule` on a collection that holds accounts:**
  as in PocketBase, an empty rule allows everyone, guests included (on an auth collection, an
  empty `manageRule` lets a guest create records with `verified = true`). A `null` rule keeps it
  to superusers.

- **Hook code without a time or memory limit:** with hook files present and both
  `hooks.timeout_seconds` and `hooks.memory_limit_mb` at 0, a hook that loops or allocates
  without end is not stopped. New installations set 60 seconds and 128 MB, but an installation
  whose database URL is fixed by a flag or an environment variable has no setup-written
  configuration file, so it keeps 0 until you set them (in the file, or with `--hooks-timeout`
  and `--hooks-memory`). slonbase lists it on the Health page and never changes the limits.

- **Classical key exchange for connections out** (`tlsClassical`): with
  `security.tls_key_exchange = "classical"`, the connections to PostgreSQL, SMTP, S3 and OAuth2
  providers don't use post-quantum key exchange. See [post-quantum readiness](#post-quantum-readiness).

- **Backups refused** (`backupsRefused`): `security.require_backup_encryption` is on (it is with
  the hardened profile) and neither `backups.recipient` nor `backups.encryption_key` is set, so
  new backups and unencrypted uploads are refused (uploads already encrypted for an offline key
  are still accepted). Run `slonbase backup keygen` and set the recipient it prints.

- **A stored template or automation that no longer passes its checks:** validation runs when
  one is saved, so a rule that became stricter (or a collection or field an automation uses that
  was renamed) only shows when it runs. slonbase checks them again as the installation starts and
  when the settings or the collections change, and lists what no longer validates, with the
  fields that fail, on the Health page. It never changes or switches anything off.

Two rule semantics catch people out, and slonbase keeps PocketBase's for compatibility:

- An `updateRule` is checked against the record **before** the update, with the request's body
  as `@request.body`. A rule that must constrain the **new** value has to say so, for example
  `@request.auth.id = id && @request.body.role:isset = false`. In create and update rules, every
  field the body or an upload sets is in `@request.body` under its own name, in the form it will be
  stored in, whether it came as a plain value, a modifier (`role:autogenerate`, `credits+`,
  `+tags`) or a file, so one condition covers every way of setting it. (A new file's name there carries
  another random suffix than the stored one.)
- An empty rule is open to everyone; leave a rule `null` to keep it to superusers.

## Post-quantum readiness

A quantum computer large enough to run Shor's algorithm would break RSA and elliptic-curve
cryptography. None is known to exist, and NIST plans to retire those algorithms by 2035. Data
recorded now could still be decrypted then ("harvest now, decrypt later"), so what matters today
is what is recorded or kept for long:

- **Connections out** (PostgreSQL, SMTP, S3, OAuth2 providers, webhooks) use the hybrid
  X25519MLKEM768 key exchange by default, wherever the server offers it, and
  `security.tls_key_exchange = "pq_required"` refuses a server that doesn't (see
  [configuration](configuration.md#security-profile-and-post-quantum-tls)). The Health page
  shows what the database connection negotiated.
- **Visitors' connections** are your reverse proxy's TLS; recent Caddy, nginx and HAProxy builds
  offer X25519MLKEM768.
- **Backups**, the data kept longest, can be encrypted for an offline key (`backups.recipient`,
  from `slonbase backup keygen`) with X25519 combined with ML-KEM-768. The server holds only the
  public half, so neither someone who takes it over nor a quantum computer later can read the
  backups it made, as long as the identity file stays out of their reach: a restore through the
  dashboard or the API hands it to the server for that restore, so for a server you no longer
  trust, decrypt with `slonbase decrypt-backup --identity` on a machine you do. The restore
  request's body is never read for `routerUse` hooks, so a hook can't see or log the identity. Passphrase-encrypted backups derive their key with Argon2id, which makes
  guessing the passphrase slow on GPUs and dedicated hardware too (see
  [configuration](configuration.md#backups)).
- **What slonbase stores** uses symmetric cryptography, which quantum computers only weaken by
  half (Grover's algorithm): 256-bit AES-GCM for encrypted settings and backup contents, HMAC-SHA256 for
  tokens, bcrypt or Argon2id for passwords. RSA and elliptic curves appear only where others choose them: the
  signatures of OAuth2 providers' tokens and the certificates of the servers slonbase connects
  to, which authenticate a connection as it happens and protect nothing stored.

Changing these costs some performance, so it's left to `[security]`: the `balanced` profile has
what costs nothing measurable, and `hardened` adds the rest.

## Password hashes

New passwords are hashed with bcrypt (cost 10 for records, 12 for superusers), PocketBase's
choice, so data moves to and from PocketBase unchanged. `security.password_hash = "argon2id"`
(on with the hardened profile) writes Argon2id (`$argon2id$v=19$m=19456,t=2,p=1$…`, OWASP's
minimum) instead: its memory use makes guessing a stolen hash much slower on GPUs and custom
hardware than bcrypt's 4 KiB working set does, which is what the AI-assisted cracking of leaked
hashes relies on. Both formats are always verified.

- **Migration is gradual.** A bcrypt hash is rewritten as Argon2id once, in the background,
  after its owner signs in correctly. Accounts nobody uses stay on bcrypt. Users aren't signed
  out, and their tokens stay valid (the rewrite is a plain `UPDATE` of the hash, with no hooks
  and no token key change). A bcrypt hash of a password longer than 71 bytes stays bcrypt until
  the password is changed or reset: bcrypt reads only the first 72 bytes, so such a hash also
  matches other passwords that start the same, and storing the password the user typed under
  Argon2id could replace the real one. An Argon2id hash is never held back by length.
- **Unknown identities.** A sign-in with an identity that doesn't exist verifies against a dummy
  hash, so that "no such account" takes as long as "wrong password". While accounts are still
  being migrated the dummy uses the configured algorithm, so the time of an unknown identity and
  of a not-yet-migrated account differ (about as much as bcrypt and Argon2id do): an attacker
  who can measure it can tell which accounts exist and which have signed in since the switch.
  Until every account you care about has signed in, treat account existence as visible, as it
  already is through sign-up and password reset in most applications, and keep the sign-in
  lockout and rate limits on.
- **Cost under load.** With the default cost a verification holds 19 MiB for its duration and
  takes about 24 ms on one core of a 4-core test machine, where bcrypt cost 10 takes about 59 ms
  (cost 12, the superusers', about 229 ms): the default Argon2id is cheaper in CPU than the
  default bcrypt, but not in memory. One hash per CPU (32 at most) is computed at a time, with a
  turn more kept for superusers' sign-ins, and the others queue. Each takes the memory its own hash
  asks for, up to 256 MiB for a hash stored by someone else (see below), so the bound is the CPU
  count plus one, times the largest accepted cost, not times 19 MiB, and not times the current
  `argon2_memory_mib` either: a hash keeps the cost it was written with until it is rewritten.
  A rewrite happens at a sign-in when the hash is bcrypt, or has less memory or fewer passes
  than the setting; it uses the whole current setting, so it can lower one parameter while
  raising another. A hash with at least the setting's memory and passes is never rewritten.
  Raising `argon2_memory_mib` or `argon2_iterations` raises both costs in proportion. Keep the
  sign-in lockout and rate limits on.
- **Hashes asking too much are refused.** A hash stored in the database (an import, an
  `UPDATE`) that asks for more than 256 MiB, 10 passes or 16 lanes, or more than 1 GiB of memory times passes
  (256 MiB for 4 passes), isn't verified, so a planted hash can't be used to exhaust memory or
  time. The settings are held to the same product, so a hash this slonbase writes is one it
  verifies.
- **Going back.** `bcrypt` again works: Argon2id hashes stay verifiable by this slonbase. A
  PocketBase, or any other program that reads only bcrypt, can't verify `$argon2id$` hashes:
  keep `bcrypt` if you may move back, or have those users reset their password.
- **One-time codes** (OTP) stay on bcrypt: they are short-lived and attempt-limited.
- **One limit on hashing.** At most one hash per CPU is computed at a time, bcrypt or Argon2id,
  one-time codes included. A request that has waited 5 seconds for its turn is answered `503`
  with `Retry-After`: nothing was checked, so it counts neither against the sign-in lockout nor
  against a code's attempts. One turn more is kept for superusers' sign-ins, so that a flood
  of other accounts' sign-ins doesn't keep them out. It doesn't help against a flood aimed at the
  superusers' sign-in itself, which anyone can call: limit who may with `superuserIPs`, and keep
  the rate limits and the lock-out on. At most eight one-time codes per CPU wait to be made; `request-otp`
  beyond that waits for a place, and gets the same `503` whether or not the address is known.
- **Hashing and database connections.** A password that is set is hashed inside the write's
  transaction, after the hooks and checks that settle what is stored. So that these writes
  can't take the whole pool while they wait for a turn, at most half of it is held by them at a
  time: API writes, batches, and `$app.save` of a password outside another write, which gives up
  as busy after 5 seconds without a place. A save made from inside a
  write, or in `$app.runInTransaction`, uses the connection that is held already. A batch's
  passwords wait for their turns once between them, at most 5 seconds and less than the
  batch's time limit. A save whose password only a model hook sets isn't counted in that
  half.

Measured on 4 cores (release build; throughput with 160 verifications queued at once):

| Hash | One verification | Verifications per second |
|---|---|---|
| bcrypt, cost 10 (records) | 59 ms | 70 |
| bcrypt, cost 12 (superusers) | 229 ms | 17 |
| Argon2id, 19 MiB, 2 passes, 1 lane | 24 ms | 164 |

## Known limits

Past issues are listed, with their advisories, in the [security reviews](security-review.md) and in
[SECURITY.md](https://github.com/ayeshrodz/slonbase/blob/main/SECURITY.md#published-advisories).

Found by reviews, and what they mean in practice:

- **Trusted proxy headers are believed from any connection unless you list your proxies.** Set
  `trustedProxy.peers`; without it, slonbase believes the headers it names from whoever connects,
  and Health warns.
- **OIDC providers without a key set** (`jwksURL`) are trusted over HTTPS for the ID token's
  signature and issuer. Use a provider with a key set.
- **Backups aren't encrypted unless you set a recipient or a key** (Health warns;
  `security.require_backup_encryption` refuses them instead). Their files are read from the
  storage after all the tables have been copied, so a file uploaded or deleted during a backup can
  be missing from it or extra in it (deleted ones are counted in the log); the database is
  consistent, the file set is that of a later moment, which can be minutes later for a large
  database. A restored record can then name a file that isn't there.
- **A restore commits the database, then swaps the files in.** The files are staged beside the
  storage first, so only two renames on one file system follow the commit; a crash in between
  leaves the new database with the old files, and the backup can be restored again.
- **A first OAuth2 sign-in creates the record, marks it verified and links the provider in
  separate steps.** If linking fails (two sign-ins of the same new account racing), the record
  made for it is removed again; a failure of the later steps (marking it verified) leaves a
  record the next sign-in with the same verified email picks up.
- **CORS allows every origin by default** (`*`, as PocketBase does). That is safe here because
  tokens travel in the `Authorization` header, never in cookies, so a page on another origin
  can't use a visitor's session. Limit it in Settings, Security, to the origins of your apps if
  you want browsers to refuse the rest.
- **A query time limit.** A view that is slow to read, or a heavy filter, would run until it ends
  and hold a pooled connection meanwhile: `database.statement_timeout` ends a statement after 30
  seconds by default, answered `503`. The work that takes as long as the data is large is exempt:
  migrations (JavaScript ones too), schema changes (index builds, in a hook's transaction too),
  imports, backups, restores,
  emptying a collection and the hourly cleanups. A wait for a lock counts too: while a schema
  change rebuilds a table, a request that reads it fails after 30 seconds instead of waiting
  for the change to end. Set it to `0` for no limit, or higher if a view legitimately reads for
  longer. Behind PgBouncer it needs setting on the role (see [scaling](scaling.md)).
- **Projects need `CREATEDB`** on the main installation's PostgreSQL role. Connect existing
  databases instead (`databaseUrl`) if you want a role without it.

## What slonbase doesn't protect against

- A compromised server, configuration file or PostgreSQL role: they hold the keys.
- Rules you write: `""` lets anyone in. Review them, and use the rules' dry run in the
  dashboard.
- Denial of service by sheer volume: rate limits slow a single address, not a botnet. Put a
  proxy or a CDN in front for that.
- Your hooks' code.

## Checking a deployment

1. Open **Health** in the dashboard. Its security checks flag a superuser database role, rate
   limits or the lockout turned off, an application URL without https, and shared rate limits
   that failed recently.
2. Go through the [security checklist](deployment.md#security-checklist).
3. Keep slonbase up to date: security fixes ship as patch releases (see
   [SECURITY.md](https://github.com/ayeshrodz/slonbase/blob/main/SECURITY.md)).

## Reviews so far

The [security reviews](security-review.md) list what was checked, what was found and fixed, and
the tests that keep each fix in place. Independent reviews are welcome, and credited.
