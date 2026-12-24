# Settings and operations

What a team does to run an installation. These endpoints are for superusers and API keys, within
their [role](#roles). Backups and logs follow PocketBase's API; see the dashboard or
PocketBase's SDK methods `sb.backups` and `sb.logs`, which slonbase's SDK has too.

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

### PATCH /api/settings

Settings (superusers; [how they are read and changed](#settings)): `meta`, `smtp`, `s3`, `backups`, `schedule`, `logs`, `batch`, `rateLimits`, `trustedProxy`, `superuserIPs`, `login`, `security`, `mailLayout`, `files` and `realtime` (see [application settings](../configuration.md#application-settings)). Roles, API keys, automations, templates and the values of extension settings pages are kept with them but have their own endpoints below. slonbase adds to PocketBase's endpoint.

### GET /api/settings/warnings

What in the settings and collections deserves a look (a proxy header believed from any client, a rule open to everyone, hooks without limits, ...): `{items: [{code, title, message, subject, link}]}`, the same list the Health page shows and the log has at start. Superusers. slonbase only.

### POST /api/settings/test/email

Send a test email of a template.

### POST /api/settings/test/s3

Check the S3 settings by writing, reading and deleting a test file.

### POST /api/settings/apple/generate-client-secret

Sign in with Apple's client secret (`{"clientId", "teamId", "keyId", "privateKey", "duration"}`), superusers.

### GET /api/settings/storage

### POST /api/settings/storage/clear-thumbs

Where files are, the free space and what uploads take; delete generated thumbnails. slonbase only.

### POST /api/settings/rate-limits/explain

Which rate-limit rule a request meets (`{method, path, audience}`), superusers; `rules` has each one it counts against (an upsert's create and update rules). slonbase only.

### POST /api/settings/mail/preview

An email as it would be sent, with sample values (`{collection, template}` and/or `{subject, body, layout}`). slonbase only.

## Team and API keys

### GET /api/team

### GET /api/team/me

### PATCH /api/team/members/{id}

Superusers and their roles (owners change roles); `GET /api/team` also lists `capabilities`, which roles may do what, as the rules below enforce it. slonbase only.

### POST /api/team/keys

### DELETE /api/team/keys/{id}

API keys (the key is in the answer, once). slonbase only.

## Scheduled jobs and automations

### GET /api/crons

### POST /api/crons/{id}

Scheduled jobs (hooks', the automatic backup and the ones made in the dashboard), with their schedule in words, next run and last run; the second runs one now. See [automations through the API](../automations.md#through-the-api) for who sees a job's settings. slonbase adds to PocketBase's endpoint.

### POST /api/crons

### PATCH /api/crons/{id}

### DELETE /api/crons/{id}

Make, change and delete a cron job of the dashboard (`{name, expression, type, enabled, config, retries?, retryDelaySeconds?, notify?, copyOf?}`; the fields are in [automations through the API](../automations.md#through-the-api)). Admins and owners; their ids start with `user:`. slonbase only.

### POST /api/cron-preview

Checks a job without saving it: its schedule in words, the next runs and, for a cleanup, how many records match now. slonbase only.

### GET /api/automations

### POST /api/automations

### PATCH /api/automations/{id}

### DELETE /api/automations/{id}

### POST /api/automations/{id}

[Automations](../automations.md): the same jobs as `/api/crons`, with the same roles and fields; an automation is a job of `type` `steps`. Its steps, triggers, secrets and run `meta` are in [automations through the API](../automations.md#through-the-api). slonbase only.

### GET /api/jobs/runs

What backups, cron jobs and automations did, newest first: filter by `kind` (`backup`, or `cron` for cron jobs and automations), `job` (its id), `status` (`running`, `ok`, `error` or `skipped`), and `limit` (50, at most 200); each run has its `trigger` and, for an automation, the `meta` of its steps. Superusers. slonbase only.

## Email templates

### GET /api/templates

### POST /api/templates

### PATCH /api/templates/{id}

### DELETE /api/templates/{id}

Email templates: `{name, description, subject, body, sample}` (Jinja syntax; `sample` is data to preview with). Everyone on the team reads them; admins and owners change them. One that an automation sends can't be deleted. slonbase only.

### POST /api/templates/preview

### POST /api/templates/{id}/test

The first renders `{subject, body, data}` to `{subject, html}` without saving or sending (developers and up); the second sends the saved template to `{email}` with `{data}` or its sample (admins and owners). slonbase only.

### POST /api/templates/{id}/send

Sends the template to `{to}` (one address or up to 10) rendered with `{data}` (at most 64 KB). Checked at once, sent in the background (each address up to 3 tries): `202` with `{id, queued, duplicate}`. An `Idempotency-Key` header queues nothing the second time (7 days); a key is the caller's own, and the same key with other addresses or data is refused with `422`. At most 100 emails a minute per caller (`429` beyond). Developers, admins and owners. slonbase only.

## SQL console

### GET /api/sql

Whether the SQL console is on, whether it may write, and its limits. slonbase only.

### POST /api/sql

The SQL console (when enabled): `{"query", "maxRows"?}`. slonbase only.

## Branding and extensions

### GET /api/extensions

What the instance has loaded: `hooks` (`files`, `handlers` with their `event` and `collections`, `routes` with `method` and `path`), `cronJobs` registered by code, `jobKinds` (the kinds of background jobs its workers run) `settingsSections`, `stepFunctions` (what `automationStep` registered) and `settingsPages`. Developers, admins and owners. slonbase only.

### GET /api/extensions/settings

### PATCH /api/extensions/settings/{name}

The settings pages hook files declared with `settingsAdd`: `[{name, title, fields, values}]` (developers and up), and saving `{values}` of one (admins and owners). A `secret` field comes back as `••••••••`, and the mask keeps the saved value. slonbase only.

### GET /api/branding/assets

### POST /api/branding/assets

### PATCH /api/branding/assets/{id}

### DELETE /api/branding/assets/{id}

The installation's images (superusers; upload as multipart `file`). slonbase only.

### GET /api/branding/assets/{id}

An image, for anyone (sign-in pages and emails show them). slonbase only.

## Health and status

### GET /api/health

Health check.

### GET /api/system/status

The installation's status and checks, for the dashboard's Health page (superusers); `logs` has the requests, errors and warnings of the last 24 hours (`requests24h`, and `requestsPerHour`: 24 counts, oldest first), and `logging` says what the figures leave out: `enabled`, `partial` (why they count less than every request, in words) and `dropped` (log entries this instance could not write); see [what the dashboard's figures count](../configuration.md#what-the-dashboards-figures-count). `instances` lists every instance seen in the last ten minutes with `id`, `host`, `version`, `uptimeSeconds`, `memoryBytes`, `pool` (`inUse`, `max`), `realtimeClients`, `sync` (`ok`, `broken` or `unknown`: whether changes from the other instances reach it), `ageSeconds`, `live` (reported in the last minute) and `current` (the one that answered); `checks` are the Health page's checks. slonbase only.

### GET /api/collections/meta/counts

How many records each collection has, in one answer (`counts` by collection id, and `estimated` for the ids of tables counted from PostgreSQL's estimate), for the dashboard's overview (superusers). slonbase only.

## Projects

### GET /api/projects

### POST /api/projects

### GET /api/projects/{name}

### PATCH /api/projects/{name}

### DELETE /api/projects/{name}

Projects (superusers of the main installation; see [projects](../projects.md)). slonbase only.

### GET /api/projects/overview

### GET /api/projects/{name}/settings

### PATCH /api/projects/{name}/settings

### POST /api/projects/{name}/restart

The command center: every installation's numbers, a project's settings, a restart (see [projects](../projects.md#the-command-center)). slonbase only.

## Backups

A backup is a zip of the database and, when they are on disk, the files. The API is
PocketBase's: `sb.backups` in the SDK. See [backups](../configuration.md#backups).

### GET /api/backups

The backups, with each one's `key`, `size` and `modified` time.

### POST /api/backups

Makes a backup now. An optional `name` ending in `.zip` names it.

### POST /api/backups/upload

Adds a backup made elsewhere, sent as multipart `file`.

### GET /api/backups/{key}

Downloads one. It takes a [file token](files.md#protected-files) in `?token=`.

### POST /api/backups/{key}/restore

Replaces the installation's data with the backup's and restarts. An encrypted backup needs
the identity file.

### DELETE /api/backups/{key}

Deletes one.

## Logs

The request log, for superusers: `sb.logs` in the SDK.

### GET /api/logs

A list, with `page`, `perPage`, `filter` and `sort`.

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
