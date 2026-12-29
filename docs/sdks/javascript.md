# JavaScript SDK

The client for JavaScript and TypeScript has no dependencies and works in browsers, Node 22.12 or
later, Bun and Deno. This page shows the everyday calls; the [API reference](../api.md) explains
what each one does on the server.

## Install

```sh
npm install slonbase
```

Without a build step, load it from a CDN. In a module script:

```js
import Slonbase from "https://cdn.jsdelivr.net/npm/slonbase@0.4.1/+esm";
```

Or with a plain script tag, which defines `Slonbase`:

```html
<script src="https://cdn.jsdelivr.net/npm/slonbase@0.4.1"></script>
```

## Connect and sign in

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://localhost:8090");
await sb.collection("users").authWithPassword("ann@example.com", "secret123");

sb.authStore.record; // who is signed in, or null
sb.authStore.isValid;
sb.authStore.clear(); // sign out
```

Every later call sends the token. In a browser the sign-in is kept in local storage, one for each
server. On a server, make a client for each request, so that one user's sign-in is never another's.
A program of your own can use an [API key](../api.md#signing-requests) in place of a user:

```js
sb.authStore.save(process.env.SLONBASE_API_KEY);
```

[Sign-in](../api/auth.md) covers registration, OAuth2, one-time passwords and email links.

## Records

```js
const posts = sb.collection("posts");

const page = await posts.getList(1, 20, {
  filter: sb.filter("status = {:status}", { status: "live" }),
  sort: "-created",
  expand: "author",
});
const all = await posts.getFullList({ sort: "title" });
for await (const each of posts.iterate()) console.log(each.title); // one after another, for very many
const first = await posts.getFirstListItem('title = "Hello"'); // a 404 error when there is none

const post = await posts.create({ title: "Hello", status: "draft" });
await posts.getOne(post.id, { expand: "author" });
await posts.update(post.id, { status: "live" });
await posts.delete(post.id);
```

Put every value that comes from a person through `sb.filter()`, which quotes it. A value that ends
with a backslash, or that is `undefined`, is refused with a `TypeError`. To look for empty fields,
pass `null`.

Several writes that all apply, or none, once batch requests are turned on in the settings:

```js
const batch = sb.createBatch();
batch.collection("posts").create({ title: "One" });
batch.collection("posts").create({ title: "Two" });
await batch.send();
```

More in [records](../api/records.md) and [filters and rules](../api/filtering.md).

## Files

Give a `File` or `Blob` as the value of a file field:

```js
const file = new File(["some bytes"], "cover.txt", { type: "text/plain" });
const post = await sb.collection("posts").create({ title: "With a file", cover: file });

const url = sb.files.getURL(post, post.cover);
```

A protected file needs a short-lived token: `sb.files.getToken()`, passed to `getURL` as
`{ token }`. See [files](../api/files.md).

## Realtime

```js
const stop = await sb.collection("posts").subscribe("*", (e) => {
  console.log(e.action, e.record.title); // create, update or delete
});

// later
await stop();
```

A lost connection comes back by itself, but what happened in between isn't sent again: load your
data anew in `sb.realtime.onReconnect`. Node has no built-in `EventSource`, which the SDK doesn't
need there: it reads the stream with `fetch`. See [realtime](../api/realtime.md).

## Errors

A request that fails rejects with a `SlonbaseError`:

```js
try {
  await sb.collection("posts").create({});
} catch (err) {
  err.status; // 400, or 0 when there was no answer
  err.message;
  err.fieldErrors; // { title: { code: "validation_required", message: "Cannot be blank." } }
}
```

A request cancels an earlier one with the same method and path that has no answer yet, which suits
a search box. That goes for writes such as `create` too, and the server may already have applied
the cancelled one. Its promise rejects with `err.isAbort` set. To run two side by side, give each
`{ requestKey: null }`. `upsert`, imports and `slonbase/admin` calls are never cancelled this way.

A read is tried up to two times again when the network fails or the server is busy. Writes are never
sent twice. There is no time limit unless you set one:

```js
const sb = new Slonbase("http://localhost:8090", { timeout: 10_000, retries: 0 });
```

## TypeScript

Have the types of your collections written for you, then give them to the client:

```sh
export SLONBASE_API_KEY=sb_...   # Settings, Team; the role "viewer" is enough
npx slonbase types --url http://localhost:8090 --out slonbase-types.ts
```

```ts
import Slonbase from "slonbase";
import type { Schema } from "./slonbase-types";

const sb = new Slonbase<Schema>("http://localhost:8090");
const page = await sb.collection("posts").getList(1, 20);
page.items[0]?.title; // string
```

## Managing a server

`slonbase/admin` is a second import, so that apps in a browser don't load it. The client must be
signed in as a superuser or use an API key, whose role says what it may do. Making API keys needs a
signed-in admin or owner: a key can't make another.

```js
import { admin } from "slonbase/admin";

const ops = admin(sb);
const status = await ops.system.getStatus();
const runs = await ops.jobs.getRuns({ limit: 10 });
```

The [operations API](../api/operations.md) lists what a server offers.

## Moving from PocketBase's SDK

The methods have the names and arguments of PocketBase's, so most apps change the import and the
class name. The [migration guide](../migrating-from-pocketbase.md) has the rest.
