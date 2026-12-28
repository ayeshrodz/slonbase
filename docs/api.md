# API

slonbase serves your data over a REST API, with a realtime stream for changes. Call the API with
[slonbase's JavaScript SDK](https://github.com/slonbase/js-sdk) (`npm install slonbase`) or its
[Python SDK](https://github.com/slonbase/python-sdk) (`pip install slonbase`), with any HTTP client,
or with PocketBase's [JavaScript](https://ganigeorgiev.com/pocketbase/js-sdk) and
[Dart](https://ganigeorgiev.com/pocketbase/dart-sdk) SDKs. The JavaScript one is
[tested](../compat/) against slonbase in CI; the Dart one is expected to work but isn't tested. The
[SDK pages](sdks.md) show how to install and use slonbase's own.

<!-- tabs -->

```js
import Slonbase from "slonbase";

const sb = new Slonbase("https://app.example.com");
await sb.collection("users").authWithPassword("ann@example.com", "secret123");
const posts = await sb.collection("posts").getList(1, 20, { filter: 'status = "live"' });
```

```py
from slonbase import Slonbase

sb = Slonbase("https://app.example.com")
sb.collection("users").auth_with_password("ann@example.com", "secret123")
posts = sb.collection("posts").get_list(1, 20, filter='status = "live"')
```

<!-- /tabs -->

![Your app calls slonbase over HTTP; slonbase checks the API rules and keeps the data in PostgreSQL and the files on disk or S3](assets/diagrams/how-it-works-light.svg)

## Reference

- [Records](api/records.md): list, search, view, create, update, delete, upsert, batch, group and history
- [Filters and rules](api/filtering.md): the filter language, sorting, expanding relations, choosing fields, API rules
- [Sign-in](api/auth.md): register, password, OAuth2, one-time passwords, MFA, email links, sessions
- [Files](api/files.md): upload, download, thumbnails, protected files
- [Realtime](api/realtime.md): subscribe to changes, custom topics
- [Collections](api/collections.md): create and change collections and their fields
- [Fields, views and indexes](api/fields.md): field types, auth and view collections, generated fields, constraints, indexes, search
- [Places, vectors and time series](api/data.md): Geography, embeddings, time series, reports, bulk import
- [Settings and operations](api/operations.md): Settings, roles and API keys, jobs, templates, SQL console, health, projects

## Signing requests

Send the token that [signing in](api/auth.md) returns in the `Authorization` header, with or
without `Bearer`. Without it a request is a guest's. An API key (`sb_...`, made under
Settings → Team) goes the same way: it acts for the superuser who made it, with its own role.

```sh
curl http://localhost:8090/api/collections/posts/records -H "Authorization: $TOKEN"
```

## Errors

Every error is JSON with the HTTP status, a message and, for invalid input, the reason for each
field:

```json
{
  "status": 400,
  "message": "Failed to create record.",
  "data": { "title": { "code": "validation_required", "message": "Cannot be blank." } }
}
```

| Status | Meaning |
|---|---|
| `400` | The request isn't valid, or the create rule refuses it |
| `401` | Sign in first |
| `403` | Not allowed for this caller, such as a `null` rule |
| `404` | No such thing, or a rule hides it |
| `429` | Too many requests: wait, then try again |
| `503` | The server can't take the request now: wait, then try again |

A `429` says in `Retry-After` how many seconds to wait, when the server knows: a rate limit rule,
a locked-out sign-in (the whole length of the lockout) and templates sent over their limit. The
maintenance answer (`503`) has the header too, and so has the `503` of a server with more
passwords to check than it can (see
[password hashes](security.md#password-hashes)). Pages of another origin can read it.

## PocketBase compatibility

Paths, bodies and answers are PocketBase's wherever PocketBase has the endpoint, so its SDKs
work. What slonbase adds is marked "slonbase only" in this reference. See
[slonbase and PocketBase](slonbase-and-pocketbase.md).

## Compression

JSON answers over 1 KB are gzipped when the client accepts it (`Accept-Encoding`; browsers
and the SDKs do), so a page of 30 records is about a sixth of its size on the wire. Answers
that carry a token or a secret are never compressed, so an attacker who can inject text into a
page can't learn them from the compressed length (BREACH): sign-ins, token refreshes,
impersonation, file tokens, the answer that creates an API key, the ones that save a cron job or
an automation (they carry a webhook's signing secret), setup, Apple client secrets, and any JSON
answer with a `"token"` key, so a custom route that signs users in is covered too. Neither are
files, which are served as stored, nor answers marked `Cache-Control: no-transform`.

Compressing a page of records takes about 25 µs of CPU. Where bandwidth costs nothing (the
clients on the same network, say), `--no-compression` (or `compression = false` in the
`[server]` config) turns it off.
