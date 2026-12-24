# Realtime

Subscribe to a collection or a single record and your app is told about every create, update and
delete as it happens. Changes are announced however they are made: by the API, a hook, the SQL
console or another program writing to the database.

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://localhost:8090");
await sb.collection("users").authWithPassword("ann@example.com", "secret123");
```

## Subscribe to records

<!-- tabs -->

```js
// every record of the collection
const unsubscribe = await sb.collection("posts").subscribe("*", (e) => {
  console.log(e.action, e.record.title); // "create", "update" or "delete"
});

// one record only
await sb.collection("posts").subscribe("post00000000001", (e) => {
  console.log(e.record.views);
});

await sb.collection("posts").update("post00000000001", { "views+": 1 });

await unsubscribe(); // this listener
await sb.collection("posts").unsubscribe(); // everything on this collection
```

<!-- /tabs -->

`await` the subscription before you rely on it: until it returns, changes aren't delivered.

## Filtering and expanding events

The options of a [list](records.md#list-and-search-records) work here too, so a client receives
only what it needs.

<!-- tabs -->

```js
await sb.collection("posts").subscribe("*", (e) => console.log(e.record.expand?.author?.name), {
  filter: 'status = "live"',
  expand: "author",
  fields: "id,title,expand.author.name",
});
await sb.collection("posts").update("post00000000001", { "views+": 1 });
```

<!-- /tabs -->

## Who receives an event

The same rules as for reading. A subscription to `*` follows the collection's `listRule`, and
one to a record follows `viewRule`. A client only receives the records its signed-in user may
see, so sign in before subscribing.

## Keeping a list up to date

Load once, then apply the events:

<!-- tabs -->

```js
let posts = await sb.collection("posts").getFullList({ sort: "-created" });

await sb.collection("posts").subscribe("*", ({ action, record }) => {
  if (action === "create") posts = [record, ...posts];
  if (action === "update") posts = posts.map((p) => (p.id === record.id ? record : p));
  if (action === "delete") posts = posts.filter((p) => p.id !== record.id);
});
```

<!-- /tabs -->

## Lost connections

The SDK reconnects by itself, but **events sent while you were away are not sent again**. Load
your data again after a reconnect. The server also ends a stream when it can't be sure the
client has received everything.

## Custom topics

Send your own messages, such as "Ann is typing", on topics under `custom/`. Set who may listen
under Settings → Security → Realtime topics, then subscribe:

<!-- no-run: needs a topic in the settings and a hook that publishes -->
<!-- tabs -->

```js
await sb.realtime.subscribe("custom/room-1", (message) => console.log(message));
```

<!-- /tabs -->

Publish from a [hook](../extending.md) or from SQL:

```js
$app.realtime().publish("room-1", { typing: "ann" });
```

```sql
SELECT _slonbase.publish('room-1', '{"typing": "ann"}');
```

See [custom realtime topics](../api.md#custom-realtime-topics) for the rules and limits.

## Without the SDK

Realtime uses Server-Sent Events. Open the stream, then tell the server what the connection
subscribes to.

### GET /api/realtime

Opens the stream. Its first event is `PB_CONNECT`, with the connection's `clientId`. Every later
event is named after the topic and carries `{"action", "record"}`.

```text
id: f10xbspq8bd3...
event: PB_CONNECT
data: {"clientId":"f10xbspq8bd3..."}

id: f10xbspq8bd3...
event: posts/*
data: {"action":"update","record":{"id":"post00000000001","title":"Hello, slonbase"}}
```

### POST /api/realtime

| Body parameter | Type | Description |
|---|---|---|
| `clientId` | string | From the `PB_CONNECT` event. |
| `subscriptions` | array | The topics, such as `posts/*` or `posts/{id}`. It replaces the earlier list. |

Send the `Authorization` header here: it decides what the stream receives. Answers `204`.
