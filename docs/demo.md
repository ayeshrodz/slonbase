# Live demo

Try the dashboard without installing anything: <https://demo.slonbase.com/_/>

This page describes the hosted demo. It runs on a separate deployment, with a separately
maintained build that adds the restrictions below. Released slonbase, the code in this repository,
doesn't have them, apart from two defaults that you can change in its settings: batch requests are
off and rate limits are on (see [configuration](configuration.md#batch-requests)).

| | |
|---|---|
| **Address** | <https://demo.slonbase.com/_/> |
| **Email** | `demo@slonbase.com` |
| **Password** | `demo-slonbase` |

The sign-in form is filled in with these when you open the demo, so choose **Sign in**.

## What it is

The demo is a slonbase installation on PostgreSQL, with a few demo-only restrictions added
around it (below), and a small bookshop as its data: authors, books, categories, customers, orders
and order items, so the **Diagram** has relations to show.

Everyone who visits signs in to the same installation with the same account, so what you create is
visible to other visitors. **The data is reset every three hours** (and sooner if the demo fills up),
back to the bookshop. Don't enter anything personal or anything you wouldn't publish.

## What you can try

- Browse the collections on the **Data** page: the live records grid, filters and sorting, the record
  editor, a collection's schema and API rules, and the **Diagram** of how they relate.
- Create, change and delete collections and their records, within the limits below.
- Run `SELECT` queries in the **SQL** console, and look at the **Overview** and **Health** pages.
- Call the REST API of the demo with the token you get from signing in, as you would on your own
  installation (see [the API reference](api.md)).

## Limits

The demo is shared and open to anyone, so it is small:

- up to **10 collections** of your own, with at most **100 records** in each, **16 fields** and **3
  indexes** per collection;
- requests are small (JSON up to 64 KB, uploads up to 1 MB), and a page of records is at most 200;
- requests are rate limited, as on a new installation: heavy use is answered with `429` and can lead to a
  temporary block.

## What is switched off

| Area | In the demo |
|---|---|
| **Settings** | You can read them, not change them (mail, storage, security and the rest). |
| **Email** | The demo sends none, so password resets and email verification don't work. |
| **Team and superusers** | The accounts, API keys and the `_superusers` and `_externalAuths` collections can't be read or changed, so the demo account's email and password stay as they are. Impersonating a user is off. |
| **Logs** | The request logs and their statistics are not available. |
| **Backups** | You can't list, make, download or restore a backup. |
| **Projects** | You can't create or connect a project. |
| **Automations and email templates** | You can look at the pages, but not create or change a job, an automation or a template. |
| **Hooks and extensions** | The extensions page is not available. |
| **Importing collections** | Not available, and neither is emptying a collection. Batch requests (`/api/batch`) are off, as they are by default. |
| **View collections** | You can't create or change a view or try a view query. |
| **SQL console** | One `SELECT` (or `WITH`) statement of up to 2,000 characters, with a 3-second limit and a restricted PostgreSQL role. Statements that could tie up the shared server are refused. This is a guard for a public demo, not a security boundary, so treat everything in the demo as public. See [the SQL console's role](configuration.md#sql-console). |

A request the demo refuses answers `403` with "This isn't allowed in the demo site."

## Run your own

The demo shows the dashboard and the API. Released slonbase has none of these restrictions, so on an
installation of your own you can use all of it, with your own data: the [quickstart](quickstart.md)
takes a Linux server to a working backend in five minutes, and [installation](installation.md) covers
Docker, packages, and the experimental macOS and Windows builds for development.
