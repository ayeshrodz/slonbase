<!-- as: superuser -->

# Settings and operations

What a team does to run an installation. These endpoints are for superusers and API keys, within
their [role](#roles). Backups and logs follow PocketBase's API; see the dashboard or
PocketBase's SDK methods `sb.backups` and `sb.logs`, which slonbase's SDKs have too.

For slonbase's own services, its JavaScript SDK has a second import, so that apps in a browser
don't load it. The Python SDK calls them with `sb.send()`:

<!-- tabs -->

```js
import { admin } from "slonbase/admin";

const ops = admin(sb); // sb signed in as a superuser, or with an API key, within its role
const status = await ops.system.getStatus();
const { items } = await ops.jobs.getRuns({ limit: 10 });
```

```py
# sb signed in as a superuser, or with an API key, within its role
status = sb.send("/api/system/status")
runs = sb.send("/api/jobs/runs", query={"limit": 10})["items"]
```

<!-- /tabs -->

It has `ops.team`, `ops.automations`, `ops.jobs`, `ops.templates`, `ops.branding`,
`ops.extensions`, `ops.system` and `ops.projects` (JavaScript only). Making and deleting API
keys (`ops.team`) takes a signed-in superuser: an API key can't do it.

## Roles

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

## Settings

`GET /api/settings` returns the settings by section, as listed under
[application settings](../configuration.md#application-settings), to superusers. Passwords and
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

### GET /api/settings

The settings, as described above. `sb.settings.getAll()`.

### PATCH /api/settings

Changes the sections you send and answers with the saved settings. The sections are `meta`, `smtp`, `s3`, `backups`, `schedule`, `logs`, `batch`, `rateLimits`, `trustedProxy`, `superuserIPs`, `login`, `security`, `mailLayout`, `files` and `realtime`: see [application settings](../configuration.md#application-settings). `sb.settings.update({...})`.

### GET /api/settings/warnings

What in the settings and collections deserves a look, such as a rule open to everyone or a proxy header believed from any client: `{items: [{code, title, message, subject, link}]}`. The Health page shows the same list. slonbase only.

### POST /api/settings/test/email

Sends a test email. Body: `email`, `template` (such as `verification` or `password-reset`) and optionally the auth `collection` the template belongs to. Answers `204`.

### POST /api/settings/test/s3

Checks an S3 setup by writing, reading and deleting a test file. Body: `filesystem`, `storage` (the default) or `backups`. Answers `204`.

### POST /api/settings/apple/generate-client-secret

Makes Sign in with Apple's client secret. Body: `clientId`, `teamId`, `keyId`, `privateKey`, `duration` (seconds).

### GET /api/settings/storage

Where the files are, the free space and what uploads take. slonbase only.

### POST /api/settings/storage/clear-thumbs

Deletes the generated thumbnails of files on disk (`400` with S3); they are made again as they are asked for. slonbase only.

### POST /api/settings/rate-limits/explain

Which rate limit rule a request meets. Body: `method`, `path` and `audience` (`@auth` for a signed-in caller, anything else for a guest). The answer's `rules` lists every rule it counts against, such as both of an upsert's. slonbase only.

### POST /api/settings/mail/preview

An email as it would be sent, with sample values. Body: `collection` and `template`, or `subject`, `body` and `layout`. slonbase only.

## Team and API keys

slonbase only. See [roles](#roles).

### GET /api/team

The superusers with their roles, the API keys, and `capabilities`: which role may do what.

### GET /api/team/me

The caller's own account and role.

### PATCH /api/team/members/{id}

Changes a superuser's role. Body: `role`, one of `owner`, `admin`, `developer`, `viewer`. Owners only; there is always one owner left.

### POST /api/team/keys

Makes an API key. Body: `name`, `role` (default `viewer`, never above your own), `expiresDays` (`0`: never) and `allowedIPs` (addresses or CIDR ranges). Any other field, or a role that doesn't exist, is refused (`400`), so that a misspelled limit can't be left out. The key is in this answer only. Admins and owners, signed in: an API key can't make or revoke keys.

### DELETE /api/team/keys/{id}

Revokes a key: admins their own, owners any. Signed in, not with an API key.

## Scheduled jobs and automations

The fields of a job, and who sees its settings, are in
[automations through the API](../automations.md#through-the-api).

### GET /api/crons

Every scheduled job (those of hooks, the automatic backup and the ones made in the dashboard) with its schedule in words, next run and last run. `sb.crons.getFullList()`.

### POST /api/crons/{id}

Runs a job now. Only owners may run an SQL job. Answers `204`. `sb.crons.run(id)`.

### POST /api/crons

Makes a job. Body: `name`, `expression`, `type`, `enabled`, `config`, and optionally `retries`, `retryDelaySeconds`, `notify`, `copyOf`. Admins and owners; the ids of these jobs start with `user:`. slonbase only.

### PATCH /api/crons/{id}

Changes a job made through the API or the dashboard. Admins and owners. slonbase only.

### DELETE /api/crons/{id}

Deletes such a job. Admins and owners. slonbase only.

### POST /api/cron-preview

Checks a job without saving it: its schedule in words, the next runs and, for a cleanup, how many records match now. slonbase only.

### GET /api/automations

The same answer as `GET /api/crons`: every job. The [automations](../automations.md) are those whose `type` is `steps`. slonbase only.

### POST /api/automations

Body as for `POST /api/crons`, with `type` `steps`. Admins and owners. slonbase only.

### PATCH /api/automations/{id}

Changes one. Admins and owners. slonbase only.

### DELETE /api/automations/{id}

Deletes one. Admins and owners. slonbase only.

### POST /api/automations/{id}

Runs one now. slonbase only.

### GET /api/jobs/runs

What backups, jobs and automations did, newest first. Query: `kind` (`backup` or `cron`), `job` (its id), `status` (`running`, `ok`, `error`, `skipped`) and `limit` (50, at most 200). Each run has its `trigger` and, for an automation, the `meta` of its steps. slonbase only.

## Email templates

A template is `{name, description, subject, body, sample}`: the subject and body use Jinja syntax,
and `sample` is data to preview with. slonbase only.

### GET /api/templates

The templates. Everyone on the team may read them.

### POST /api/templates

Makes one. Admins and owners.

### PATCH /api/templates/{id}

Changes one. Admins and owners.

### DELETE /api/templates/{id}

Deletes one; not one that an automation sends. Admins and owners.

### POST /api/templates/preview

Renders `subject`, `body` and `data` to `{subject, html}` without saving or sending. Developers and up.

### POST /api/templates/{id}/test

Sends the saved template to `email`, with `data` or its sample. Admins and owners. Answers `204`.

### POST /api/templates/{id}/send

Sends the template to `to` (one address or up to 10), rendered with `data` (at most 64 KB). It is checked at once and sent in the background, each address up to 3 tries: `202` with `{id, queued, duplicate}`. An `Idempotency-Key` header queues nothing the second time (for 7 days); the same key with other addresses or data is refused with `422`. At most 100 emails a minute per caller (`429` beyond). Developers, admins and owners.

## SQL console

Off unless the server is started with it: see
[the SQL console](../configuration.md#sql-console). slonbase only.

### GET /api/sql

Whether the console is on, whether it may write, and its limits.

### POST /api/sql

Runs a statement. Body: `query`, and optionally `maxRows`. Owners signed in as themselves.

## Branding and extensions

slonbase only.

### GET /api/extensions

What the instance has loaded: `hooks` (`files`, `handlers` with their `event` and `collections`, `routes` with `method` and `path`), `cronJobs`, `jobKinds`, `settingsSections`, `stepFunctions` and `settingsPages`. Developers, admins and owners.

### GET /api/extensions/settings

The settings pages hook files declared with `settingsAdd`: `[{name, title, fields, values}]`. Developers and up.

### PATCH /api/extensions/settings/{name}

Saves the `values` of one page. A `secret` field comes back as `••••••••`, and sending that mask keeps the saved value. Admins and owners.

### GET /api/branding/assets

The installation's images. Superusers.

### POST /api/branding/assets

Uploads one, as multipart `file`.

### PATCH /api/branding/assets/{id}

Renames one.

### DELETE /api/branding/assets/{id}

Deletes one.

### GET /api/branding/assets/{id}

The image itself, for anyone: sign-in pages and emails show them.

## Health and status

### GET /api/health

Whether the server is up: `200` with `{code, message, data}`, and `503` while it is starting or can't reach the database. `sb.health.check()`.

### GET /api/system/status

The installation's status and checks, for the dashboard's Health page (superusers); `logs` has the requests, errors and warnings of the last 24 hours (`requests24h`, and `requestsPerHour`: 24 counts, oldest first), which are read from the log at most every 10 seconds unless `?fresh=true` asks for them anew; `logging` says what the figures leave out: `enabled`, `partial` (why they count less than every request, in words) and `dropped` (log entries this instance could not write); see [what the dashboard's figures count](../configuration.md#what-the-dashboards-figures-count). `instances` lists every instance seen in the last ten minutes with `id`, `host`, `version`, `uptimeSeconds`, `memoryBytes`, `pool` (`inUse`, `max`), `realtimeClients`, `sync` (`ok`, `broken` or `unknown`: whether changes from the other instances reach it), `ageSeconds`, `live` (reported in the last minute) and `current` (the one that answered); `checks` are the Health page's checks. slonbase only.

### GET /api/collections/meta/counts

How many records each collection has: `counts` by collection id, and `estimated`, the ids counted from PostgreSQL's estimate. slonbase only.

## Projects

Several isolated backends from one installation, for superusers of the main one. See
[projects](../projects.md) and [the command center](../projects.md#the-command-center). slonbase
only.

### GET /api/projects

The projects.

### POST /api/projects

Makes one. Body: `name`, `superuserEmail`, `superuserPassword`, `ownRole`, and `databaseUrl` to connect an existing database (owners only).

### GET /api/projects/{name}

One project.

### PATCH /api/projects/{name}

Sets its `hosts`.

### DELETE /api/projects/{name}

Removes it. Query: `confirm` (the project's name) and `backup` (`true` by default). Owners only.

### GET /api/projects/overview

The figures of every installation.

### GET /api/projects/{name}/settings

A project's settings.

### PATCH /api/projects/{name}/settings

Changes them.

### POST /api/projects/{name}/restart

Restarts its app.

## Backups

A backup is a zip of the database and, when they are on disk, the files. The API is
PocketBase's: `sb.backups` in the SDK. See [backups](../configuration.md#backups).

### GET /api/backups

The backups, with each one's `key`, `size` and `modified` time.

### POST /api/backups

Makes a backup now. An optional `name` ending in `.zip` (lowercase letters, digits, `_`, `-`) names it. Answers `204`.

### POST /api/backups/upload

Adds a backup made elsewhere, sent as multipart `file`.

### GET /api/backups/{key}

Downloads one. It takes an owner's [file token](files.md#protected-files) in `?token=`.

### POST /api/backups/{key}/restore

Replaces the installation's data with the backup's and restarts. Owners only. A backup encrypted
for an offline key takes `{"identity": "<the identity file's text>"}`, used for this restore
only; other backups need no body.

### DELETE /api/backups/{key}

Deletes one.

## Logs

The request log, for superusers: `sb.logs` in the SDK.

### GET /api/logs

A list, with `page`, `perPage`, `filter`, `sort` and `skipTotal`. New entries arrive all the
time and push older ones to later pages, so a program that reads the whole log should page by
`cursor`, as with [record lists](records.md#cursor-pages): an empty one for the first page, then
each answer's `cursor` until it is `""`. A cursor is slonbase only.

### GET /api/logs/{id}

One entry.

### GET /api/logs/stats

Entries per hour (UTC); `filter` narrows them.

### DELETE /api/logs

Deletes the log entries. slonbase only.

## First run and metrics

These serve the dashboard's setup page and monitoring.

### GET /api/setup

Whether the installation still needs its first-run setup.

### POST /api/setup/database/test

Tries a database connection during setup.

### POST /api/setup/complete

Finishes setup, with the one-time setup code.

### GET /metrics

Prometheus metrics, on the separate address of `--metrics-bind`. It isn't authenticated: see
[monitoring](../deployment.md).
