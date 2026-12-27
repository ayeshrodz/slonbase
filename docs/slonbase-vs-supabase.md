# slonbase vs Supabase

Both are open-source backends on PostgreSQL, with an API, sign-in, files, realtime and a
dashboard. Supabase is a set of services around a database, offered as a hosted platform that you
can also run yourself. slonbase is one program that you host. This page compares **self-hosted**
Supabase with slonbase, and says when the hosted one is the better answer.

## The short answer

- Want somebody else to run it, need phone sign-in or SAML, or write your access rules in SQL?
  **Supabase.**
- Want to host it yourself on a small server, with many projects in one installation?
  **slonbase.**

## Side by side

| | slonbase | Supabase, self-hosted |
|---|---|---|
| What you run | One binary and a PostgreSQL server | [A Docker Compose stack](https://supabase.com/docs/guides/self-hosting/docker): API gateway, Auth, PostgREST, Realtime, Storage, imgproxy, postgres-meta, Edge Runtime, Studio, a pooler and PostgreSQL |
| Memory | A process of [tens of megabytes](benchmarks.md#footprint) when idle, and PostgreSQL's own | [4 GB at least, 8 GB or more recommended](https://supabase.com/docs/guides/self-hosting/docker), for all components, PostgreSQL included |
| Projects | Many in one installation, each with its own database and users | One [per installation](https://supabase.com/docs/guides/self-hosting) |
| Hosted service | No | Yes, with a free plan |
| Your data | Tables in PostgreSQL 15 or newer, yours or managed | Tables in the PostgreSQL that comes with it |
| Access rules | Rules per collection, in a [filter language](api/filtering.md) | PostgreSQL's row-level security, in SQL |
| Sign-in | Passwords, OAuth2, one-time codes by email, multi-factor | Those, and also magic links, phone, SAML, anonymous users, Web3 wallets and, as an experiment, passkeys |
| Realtime | Record changes and topics of your own, over Server-Sent Events | Database changes, broadcast messages and presence, over WebSockets |
| API | REST | REST, and GraphQL once its extension is turned on |
| Your own code | JavaScript hooks, routes and cron jobs inside the server; or Rust | Edge Functions on Deno, and PostgreSQL functions |
| Official clients | [SDKs](sdks.md) for JavaScript and Python | JavaScript, Flutter, Swift, Kotlin, Python and C# |
| License | Apache 2.0 | Apache 2.0 for the main repository; each component has its own open-source license |

Supabase's column is from its own documentation, read in December 2026. The two sizes in the
memory row aren't the same measurement: one is a process measured in our benchmark, the other is
a recommendation for a whole server. We haven't benchmarked Supabase, so there are no speed
figures here.

## What working with them is like

**Access rules.** In Supabase you write row-level security policies in SQL, and PostgreSQL enforces
them for whoever connects under those roles. In slonbase a rule is a short expression on a
collection, checked by the server for each API request:

```text
@request.auth.id != "" && author = @request.auth.id
```

That is quicker to write and read, but it protects the API only. A program that connects to
PostgreSQL directly is limited by its database role, not by slonbase's rules.

**The schema.** Supabase serves the tables you already have. slonbase makes its own table for each
collection, in the `slonbase` schema. You can query those with SQL. With the
[SQL console](configuration.md#sql-console) turned on, a view collection can also show other tables
of the same database, read-only, but slonbase doesn't take over an existing schema.

## Which to choose

**Choose Supabase** when you want a hosted platform, SQL policies on an existing schema, presence,
GraphQL, phone or SAML sign-in, or an official client for Flutter, Swift or Kotlin.

**Choose slonbase** when you host the backend yourself and want little to run and update: one
program on a small server, several isolated projects from one dashboard, and your own choice of
PostgreSQL server.

There is no importer from Supabase. The [quickstart](quickstart.md) and the
[live demo](demo.md) are the quickest ways to see whether slonbase fits.

slonbase is an independent project and isn't affiliated with Supabase.
