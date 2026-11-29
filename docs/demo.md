# Live demo

Try the dashboard without installing anything: <https://demo.slonbase.com/_/>

| | |
|---|---|
| **Address** | <https://demo.slonbase.com/_/> |
| **Email** | `demo@slonbase.com` |
| **Password** | `demo-slonbase` |

The sign-in form is filled in with these when you open the demo, so choose **Sign in**.

## What it is

The demo is a real slonbase installation on PostgreSQL, with a small bookshop as its data
(authors, books, categories, customers, orders and order items).
Everyone who visits signs in to the same installation with the same account, so what you create is
visible to other visitors, and the data can change or be cleared at any time. Don't enter anything
personal or anything you wouldn't publish.

## What you can try

- Browse the collections on the **Data** page: the live records grid, filters and sorting, the record
  editor, a collection's schema and API rules, and the **Diagram** of how they relate.
- Create and change collections and their records.
- Run `SELECT` queries in the **SQL** console, and look at the **Overview** and **Health** pages.
- Call the REST API of the demo with the token you get from signing in, as you would on your own
  installation (see [the API reference](api.md)).

## What is switched off

The demo is open to anyone, so the deployment restricts what an account can reach. The software has
no such mode: an installation of your own has none of these limits, and you are the owner of it.

| Area | In the demo |
|---|---|
| **Settings** | You can read them, not change them (mail, storage, security and the rest). |
| **Team and superusers** | The accounts, API keys and the `_superusers` and `_externalAuths` collections can't be read or changed, so the demo account's email and password stay as they are. Impersonating a user is off. |
| **Logs** | The request logs and their statistics are not available. |
| **Backups** | You can't list, make, download or restore a backup. |
| **Projects** | You can't create or connect a project. |
| **Automations and email templates** | You can look at the pages, but not create or change a job, an automation or a template. |
| **Hooks and extensions** | The extensions page is not available. |
| **Importing collections** | Not available, and neither are batch requests (`/api/batch`). |
| **View queries** | Trying a view query (`dry-run-view`) is off. |
| **SQL console** | `SELECT` statements only, run with a restricted PostgreSQL role (see [the SQL console's role](configuration.md#sql-console)). That is a guard for a public demo, not a security boundary, so treat everything in the demo as public. |

A request the demo refuses answers `403` with "This isn't allowed in the demo site."

## Run your own

The demo shows the dashboard and the API. To use all of slonbase, with your own data, install it:
the [quickstart](quickstart.md) takes a Linux server to a working backend in five minutes, and
[installation](installation.md) covers Docker, packages, and the experimental macOS and Windows
archives.
