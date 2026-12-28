# slonbase vs Firebase

Firebase is Google's hosted app platform. slonbase is an open-source backend you run on your own
server, with your data in PostgreSQL. They overlap on sign-in, a database with live updates, files
and access rules; they differ on who runs it, how data is stored and how much comes with it.

## The short answer

- Want no server to look after, or need push messages, offline data and crash reports for a
  mobile app? **Firebase.**
- Want an open-source backend on your own server, with relational data you can query in SQL?
  **slonbase.**

## Side by side

| | slonbase | Firebase |
|---|---|---|
| Who runs it | You, on any Linux server | Google |
| Self-hosting | Yes, that is the only way | No: the [Emulator Suite](https://firebase.google.com/docs/emulator-suite) is for development and isn't meant to be used as a self-hosted version |
| Source | Open source, Apache 2.0 | A proprietary service, with open-source client SDKs |
| Data | Tables, relations and constraints in PostgreSQL | [Firestore](https://firebase.google.com/docs/firestore): documents in collections. Realtime Database: one JSON tree. [SQL Connect](https://firebase.google.com/docs/sql-connect): a managed PostgreSQL on Cloud SQL, through GraphQL |
| SQL access | Yes, to your own database | With SQL Connect; Firestore isn't an SQL database |
| Access rules | Rules per collection, in a [filter language](api/filtering.md) | [Security Rules](https://firebase.google.com/docs/rules) for Firestore, Realtime Database and Cloud Storage; an `@auth` directive on each SQL Connect operation |
| Sign-in | Passwords, OAuth2, one-time codes by email, multi-factor | Passwords, email links, OAuth providers, phone and anonymous; multi-factor, SAML and OpenID Connect with the Identity Platform upgrade |
| Realtime | Subscriptions to a collection or a record, with a filter | Listeners on documents and queries, and [subscriptions to SQL Connect queries](https://firebase.google.com/docs/sql-connect/realtime) |
| Offline data in the client | No | Yes, [kept in the app by its SDKs](https://firebase.google.com/docs/firestore) |
| Your own code | JavaScript hooks, routes and cron jobs inside the server | Cloud Functions |
| Push messages, analytics, crash reports | No | Yes |
| Cost | Your server; no charge per request | [A free allowance, then by use](https://firebase.google.com/pricing): for Firestore, mainly by documents read, written and deleted, and also storage and traffic |

Firebase's column is from its own documentation, read in December 2026. Prices and limits change;
check its pricing page.

## What working with them is like

**Data.** In Firestore you shape documents around the screens that read them, and often keep a copy
of a value where it is needed. In slonbase you make collections with relations, and ask for the
related records with the list:

```js
const posts = await sb.collection("posts").getList(1, 20, {
  filter: 'published = true && author.name ~ "ann"',
  expand: "author",
});
```

**Cost.** Firestore costs nothing while an app is small and follows its use after that. A server
costs the same whether it is busy or idle, and you look after it: updates, backups and monitoring
are yours. [Running in production](deployment.md) says what that takes.

## Which to choose

**Choose Firebase** when you want nothing to operate, when the app has to work offline, or when you
need its messaging, analytics and crash reporting for Android and iOS.

**Choose slonbase** when the data has to stay on your own servers, when it is relational and you
want SQL, or when you want a bill that doesn't follow the number of reads.

There is no importer from Firebase: data moves by exporting it and
[importing CSV or NDJSON](api/data.md#bulk-import) into collections, and the app's data code is
rewritten for the new SDK. To try slonbase first, start with the [quickstart](quickstart.md) or the
[web app guide](web-app.md).

slonbase is an independent project and isn't affiliated with Firebase or Google.
