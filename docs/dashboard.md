# The dashboard

The dashboard is slonbase's admin interface. It is served by the server itself, at `/_/` (and at
`/p/{name}/_/` for a [project](projects.md)). Everything it does goes through the API, so a
superuser can do the same from a script.

![The overview: counts, recent traffic, the collections and the health of the installation](assets/screenshots/overview-light.png)

## Signing in

Sign in with the email and password of a superuser. The first superuser is made when you install
(see the [quick start](quickstart.md)) or at `/_/setup`, which asks for the setup token the server
prints (see [the platform setups](platforms.md)). The page offers what the `_superusers`
collection's sign-in options allow.

- **One-time passwords:** with password sign-in off, the page emails a code. A code made with
  `slonbase superuser otp <email>` is entered with the id the command prints: choose "I have a
  code from the command line".
- **MFA:** when multi-factor auth is on for superusers, the first method is followed by a second
  one: after a password, a one-time password sent by email.
- **OAuth2:** a button for each provider set on the `_superusers` collection, in a pop-up
  window.
- **Forgot?** sends a link by email that opens a page to choose a new password. It answers the
  same whether or not the address belongs to a superuser.

A session is renewed while the dashboard is open. When it ends all the same (revoked, or expired
while the computer slept) the sign-in page says so, and a page with unsaved changes is kept
behind it until you sign in again. Closing an editor, leaving a page, signing out or closing
the tab asks before unsaved changes are discarded. The sign-in page can be changed under
[Settings → Login screen](#branding-and-the-sign-in-page).

## Moving around

The sidebar lists the pages below. The **Superusers** collection and **Settings** are also in the
menu of your account (bottom left), where you sign out. The sidebar folds to its icons, and the
choice is kept per browser. The theme switch (light, dark or the system's) is at the bottom.

| Page | What it is for |
|---|---|
| [Overview](#overview) | Counts, requests and the state of the installation at a glance |
| [Data](#data) | Collections, records, schema and API rules |
| [Diagram](#diagram) | The collections and their relations, drawn |
| [Logs](#logs) | The request log and the application's own messages |
| [SQL](#sql-console) | The SQL console |
| [Automations](#automations) | Scheduled and record-triggered jobs, and email templates |
| [Health](#health) | Checks of the installation |
| [Projects](#projects) | Every installation this one hosts (main installation only) |
| [Settings](#settings) | Everything else |

A status bar along the bottom shows whether the server answers, the PostgreSQL version and the
round trip to the database, the address to point clients at, and the slonbase version. In
[development mode](extending.md#development-mode) a banner says so.

### The command palette

Press Ctrl+K (⌘K on a Mac), or choose **Search** in the sidebar. Type to find a page, a
collection or its schema, a project, or an action: New collection, Backups, Mail settings, File
storage, Rate limits, Toggle theme, Sign out. Arrow keys move, Enter opens, Esc closes.

### Projects in the sidebar

When the installation hosts projects, a switcher under the logo moves between the main
installation and each project. Each project has its own dashboard and its own sign-in; see
[Projects](projects.md). A project's dashboard has no Projects page.

## Overview

The first page: the number of collections and records, errors and requests in the last day, the
round trip to the database, the collections with their record counts, and a short list of health
checks (the database, the checks of [Health](#health), the last backup, errors in the last 24
hours) that link to where they are fixed. Request and error counts leave out the dashboard's own
calls; see [what the dashboard's figures count](configuration.md#what-the-dashboards-figures-count).
Counts of large tables are estimates, and marked as such.

## Data

**Data** lists the collections as cards, grouped (base, auth and system
collections). The sidebar has the same list with a filter, and a button to add a collection: base,
auth or view. Open a collection to get its tabs:

| Tab | What it does | See |
|---|---|---|
| Records | A grid with a filter, sort, columns, paging and live updates. Select records to delete them. A record opens in a drawer; its menu can copy it as JSON, duplicate it and, for an auth collection, impersonate the record (copying a token). | [Filters and API rules](api.md#filters-and-api-rules) |
| Schema | Fields, with their types and options; drag to reorder; system fields are locked. | [Collections](api.md#collections) |
| API rules | One rule for each of list, view, create, update and delete: superusers only, anyone, or a filter expression. | [Filters and API rules](api.md#filters-and-api-rules) |
| Sign-in | Auth collections only: password, one-time passwords, OAuth2 providers, MFA and token lifetimes. | [Sign-in](api.md#sign-in) |
| Indexes | The indexes of the collection (not for views). | [Collections](api.md#collections) |
| API | The endpoints of the collection, with examples to copy. | [API](api.md) |
| Settings | The collection's name and other settings; delete it. | |

Changes to the schema, the rules, the sign-in options, the indexes and the settings of a
collection are one draft, saved from the bar that appears at the bottom. Only what you edited is
saved; when the collection changed since the page loaded it, the dashboard says what changed and
asks first.

![The records of a collection](assets/screenshots/records-light.png)

![A collection's API rules](assets/screenshots/rules-light.png)

With **Hide schema controls** on (Settings → Application), the tabs that change a collection
(Schema, API rules, Sign-in, Indexes and Settings) are hidden. It is a way to stop edits from the
dashboard of a production installation; it doesn't limit the API.

## Diagram

Every collection with its fields, and its relations as curves, laid out with referenced collections
to the left. Drag the background or scroll to pan, Ctrl+scroll (⌘+scroll on a Mac) or the + and −
buttons to zoom, and press F to fit the view. Hover or select a collection to follow its relations;
double-click to open it. Drag a collection to arrange it by hand. **Export** saves a PNG or an SVG.

## Logs

The request log, with filters for all entries, errors, 4xx and warnings, and the application's
own messages (from hooks, jobs and emails). Open an entry for its details. What is logged, and
for how long, is set in [Settings → Logs](#settings) and described in
[configuration](configuration.md#logs).

## SQL console

A schema browser and a history of your queries beside an editor, with the results below, which
can be exported as CSV, TSV, JSON or XLSX. Ctrl+Enter runs the query, or the selection if there is
one.

The console is **off** unless the server starts with `--sql-console`. It then runs reads only;
`--sql-console-writes` lets it change data. The page says which mode it is in, with the timeout
and the most rows it returns. Only owners can use it. It can read every table, the password
hashes and the signing secret, so see [the SQL console](configuration.md#sql-console) before
turning it on.

![The SQL console](assets/screenshots/sql-light.png)

## Automations

Two tabs. **Automations** lists the jobs made in the dashboard, the jobs hook files register with
`cronAdd()`, and the automatic backup. A job made in the dashboard runs on a schedule or when a
record changes, goes through steps (find records, change a record, send an email or a webhook,
call a URL, run a hook function, run SQL), and keeps a history. **Run now** starts one at once.
**Templates** is the library of emails the steps can send, with a preview.

The pages explain what the steps do: see [Automations](automations.md). Jobs registered by hook
files also appear under Settings → Extensions (see [Settings](#settings)).

## Health

The state of the installation right now, refreshed every 10 seconds: a list of checks, each with
what to do about it; this instance and the database with its connection pool; storage and
backups; and the other instances sharing the database. The checks are listed in
[deployment](deployment.md#the-health-page).

![Health](assets/screenshots/health-light.png)

## Projects

On the main installation only: every installation it hosts, side by side, with live figures. Create
a project, give it host names, change its settings, restart it or delete it (with a backup first,
if you ask). The page is described in [the command center](projects.md#the-command-center).

## Settings

Settings are grouped in a menu on the left. A page of settings is one draft: a bar appears when
something is unsaved, to save or discard it, and the menu marks the pages with unsaved changes.

| Page | What it holds | See |
|---|---|---|
| Application | The application's name and address, hide schema controls, and the look of this workspace: color mode (per browser) and accent | [configuration](configuration.md#application-settings) |
| Branding | Images (logos, icons, backgrounds), and which one is the logo, the logo on dark backgrounds and the browser icon | [below](#branding-and-the-sign-in-page) |
| Login screen | The layout and wording of the sign-in page | [below](#branding-and-the-sign-in-page) |
| Team | Superusers with their roles, and API keys | [below](#team-roles-and-api-keys) |
| App users | The auth collections your application signs its users in with, and the OAuth2 redirect URL to register with providers | [Sign-in](api.md#sign-in) |
| Mail | The sender, the SMTP server, and the email designer | [below](#the-email-designer) |
| File storage | The disk or S3 bucket for files, upload limits, thumbnails and token lifetimes | [configuration](configuration.md#file-storage-in-s3) |
| Backups | Create, upload, download, restore and delete backups; the schedule, what to keep, encryption, S3; the history of backup runs; the time zone for schedules | [configuration](configuration.md#backups) |
| Logs | What the request log keeps | [configuration](configuration.md#logs) |
| Security & limits | Rate limits, CORS, superuser IPs, the trusted proxy, HTTPS only, batch requests and maintenance mode | [configuration](configuration.md#rate-limits) |
| Import & export | Collections' schemas as JSON (no records) and the settings (without secrets); an import shows what it would change, collection by collection (rules with their old and new value), before it is applied, and asks to confirm what it deletes | [Migrating from PocketBase](migrating-from-pocketbase.md) |
| Extensions | What this instance has loaded (hook files and their handlers, routes and cron jobs, step functions, the kinds of background jobs, settings sections), and the settings pages that hook files declare with `settingsAdd()`, which admins and owners edit there | [Extending](extending.md#what-an-instance-has-loaded) |

![Settings](assets/screenshots/settings-light.png)

### Branding and the sign-in page

**Branding** keeps the images. Pick which one is the logo, the logo for dark backgrounds and the
browser icon; an image in use can't be deleted. The application's name (Application) is used in
the browser tab, the sidebar, the sign-in page and emails.

**Login screen** sets how the sign-in page looks, with a live preview of the real page:

- the layout: the form beside a panel (split), in a card (centered), or alone (minimal);
- the background of the centered and minimal layouts: plain, a grid, or one of the images;
- the heading, the line under it, a logo of its own, and a notice shown above the form;
- up to three links under the form (`https:` or `mailto:`);
- whether to show "powered by slonbase" when the application has a name of its own.

### The email designer

**Mail** has the sender and the SMTP server (with **Send a test**), and below them the emails
slonbase sends. Choose an email to edit: the layout around every email, or the subject and HTML
body of each message of each auth collection (verification, password reset, email change, one-time
password, new sign-in alert). A preview, rendered by the server, shows what would be sent. Emails of
[automations](automations.md#email-templates) are made under Automations → Templates and use the
same layout.

### Team, roles and API keys

**Team** lists the superusers that can sign in to the dashboard and their roles. A superuser
without a role is an owner. A table shows what each role can do, as the server enforces it.

| Role | Can |
|---|---|
| Owner | Everything, including the team, restores and the SQL console |
| Admin | Run the installation: settings, backups, projects and keys, but not the team, backup downloads, restores, the SQL console, or where mail goes, the mail layout, the application URL, the proxy headers, the superuser IPs and where backups are kept |
| Developer | Build: collections, records and files, and run automations; the rest only to look at |
| Viewer | Look at everything, change nothing |

The exact rules are in [Roles](api.md#roles).

**API keys** are for scripts, CI and servers. A key has a name, a role (up to your own), an expiry
in days (0 for none) and, if you like, a list of IP addresses or ranges it may be used from. The
key is shown once. Send it as `Authorization: Bearer <key>`. Whatever its role, a key can't
restore or upload a backup, use the SQL console, change members' roles or superusers, or make or
delete keys, and it can't change where mail goes, the mail layout, the application URL, the proxy headers, the
superuser IPs or where backups are kept.
