# Realtime

Subscribe to a collection or a single record and your app is told about every create, update and
delete as it happens. Changes are announced however they are made: by the API, a hook, the SQL
console or another program writing to the database.

<!-- tabs -->

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://localhost:8090");
await sb.collection("users").authWithPassword("ann@example.com", "secret123");
```

```py
from slonbase import Slonbase

sb = Slonbase("http://localhost:8090")
sb.collection("users").auth_with_password("ann@example.com", "secret123")
```

<!-- /tabs -->

![A change, however it is made, is written to PostgreSQL, which tells every slonbase instance, and each sends it to the subscribers whose rules allow it](../assets/diagrams/realtime-light.svg)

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

```py
posts = sb.collection("posts")

# every record of the collection
with posts.subscribe() as events:
    posts.update("post00000000001", {"views+": 1})
    for event in events:
        print(event.action, event.record.title)  # "create", "update" or "delete"
        break

# one record only
with posts.subscribe("post00000000001") as events:
    posts.update("post00000000001", {"views+": 1})
    for event in events:
        print(event.record.views)
        break
# leaving a `with` block ends its subscription
```

<!-- /tabs -->

In JavaScript, `await` the subscription before you rely on it: until it returns, changes aren't
delivered. In Python a subscription is a loop over the events, on once the `with` line has run;
the loop holds its thread until you leave it.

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

```py
posts = sb.collection("posts")

with posts.subscribe(
    filter='status = "live"', expand="author", fields="id,title,expand.author.name"
) as events:
    posts.update("post00000000001", {"views+": 1})
    for event in events:
        print(event.record.expand.author.name)
        break
```

<!-- /tabs -->

## Who receives an event

The same rules as for reading. A subscription to `*` follows the collection's `listRule`, and
one to a record follows `viewRule`. A client only receives the records its signed-in user may
see, so sign in before subscribing.

## Keeping a list up to date

Subscribe first and then load, so that nothing changes unseen between the two. Load again on
every event:

<!-- tabs -->

```js
let posts = [];
let loads = 0;
async function load() {
  const mine = ++loads;
  const list = await sb.collection("posts").getFullList({ sort: "-created", requestKey: null });
  if (mine === loads) posts = list; // a load that started later has newer data
}

await sb.collection("posts").subscribe("*", load);
await load();
await sb.collection("posts").update("post00000000001", { "views+": 1 }); // a change, to see it arrive
```

```py
posts = sb.collection("posts")
records = []


def load():
    global records
    records = posts.get_full_list(sort="-created")


with posts.subscribe(on_reconnect=load) as events:
    load()
    posts.update("post00000000001", {"views+": 1})  # a change, to see it arrive
    for event in events:
        load()
        break  # leave this out to keep following
```

<!-- /tabs -->

**A record that stops matching the rule, or your subscription's `filter`, sends no event.** It
stays on screen until something else makes the list load again. So load again after your own
change to a record that may no longer be visible to you; where others' changes can hide records,
also reload now and then.

## Lost connections

The SDKs reconnect by themselves, but **events sent while you were away are not sent again**.
Load your data again after a reconnect (in Python, give `subscribe()` an `on_reconnect`
function). The server also ends a stream when it can't be sure the
client has received everything. That happens when PostgreSQL has
restarted, has recovered from a crash or has failed over, too. (Noticing a crash recovery needs
`pg_stat_wal`, which any role can read unless that was taken away. slonbase has to be restarted
after the right is given back.)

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

Send the `Authorization` header here: it decides what the stream receives. Answers `204`, or `503`
right after a start while the server can't read events yet: send it again.

## How delivery works

Topics are `posts/*` and `posts/{id}`, optionally with `filter`, `expand` and `fields` options.
A client may hold at most 1000 subscriptions, each topic at most 2500 characters and without
line breaks. Each
subscriber only receives events its list or view rule allows. Changes are announced through
PostgreSQL `LISTEN/NOTIFY`, so they reach the subscribers of every instance sharing the database
(see [several instances](../deployment.md#several-instances)). A server can also cap open streams
(`realtime_max_connections`, `realtime_max_connections_per_ip`) and close idle or old ones
(`realtime_idle_timeout_seconds`, `realtime_max_timeout_seconds`); see
[the server configuration](../configuration.md#server-configuration). A client that doesn't keep up
(512 events or 32 MiB waiting for it) is disconnected, and counts towards the caps until its
connection has ended; on Linux, a connection that takes nothing for
`response_write_timeout_seconds` (60) is closed, which a client reading very slowly (around 1 KB/s)
can be too.

Every change of a collection table is announced, whatever makes it: the records API, auth flows
(verifying an email, resetting a password), hooks and migrations writing SQL, the SQL console,
or other programs writing to the tables. A trigger on each table writes the event in the
change's transaction, so rolled-back changes are never announced. A session can skip events for
a bulk load with `SET slonbase.realtime = off`.

While a stream stays open, its client has not missed an event it subscribed to. When the database
can't be reached, delivery waits and tries again, for up to 30 seconds at each step. After that, or
when events are known to be lost (events are kept for five minutes), the server ends the streams
concerned. A client that reconnects should load its data again, as after any lost connection:
events are not sent again.

A subscription whose own access check runs past `database.statement_timeout`, or waits that long
for a lock (a costly filter), has its client's stream ended too. It delays delivery meanwhile:
events are sent in order, so the ones behind it wait while the checks run, usually for about two
statement timeouts, since a client's own checks are made one at a time and none after the one that
ends its stream. Several such clients, or one that keeps reconnecting, add to the delay. Events are
kept for five minutes: should delivery fall further behind than that, every stream that may have
missed one is ended.

The checks made for one client alone also have 30 seconds for an event, all together, so that many
subscriptions that each stay under the statement timeout can't hold delivery for minutes. A client
whose checks take longer has its stream ended.

## Custom realtime topics

Besides record changes, clients can receive messages on topics of your own: subscribe to
`custom/<name>` (with slonbase's JavaScript SDK, `sb.topic("room-1").subscribe(onMessage)`; with
its Python SDK, `with sb.topic("room-1").subscribe() as messages:`, then loop over `messages`;
with PocketBase's, `pb.realtime.subscribe("custom/room-1", onMessage)`), and publish from SQL or a
[hook](../extending.md):

```sql
SELECT _slonbase.publish('room-1', '{"typing": "ann"}');
```

```js
$app.realtime().publish("room-1", { typing: "ann" }) // or $app.publish(...)
```

A message is sent when the transaction that published it commits, to the subscribers on every
instance, and not at all if it is rolled back. A name is up to 100 letters, digits, `_`, `.`,
`:` or `-`, and a message at most 64 KiB of JSON. Messages are not kept for clients that are not
connected. While there is a collection called `custom`, its record topics keep `custom/<id>` and
nothing published is sent.

Who receives a topic is set in **Settings → Security → Realtime topics**, or by the settings API:

```json
{ "realtime": { "topics": [
  { "name": "news", "rule": "" },
  { "name": "user-*", "rule": "@request.auth.id = @request.query.match" }
] } }
```

A rule works as an API rule, checked for each message: `""` lets anyone in, `null` nobody but
superusers, and so does leaving a topic unlisted. It can read `@request.auth.*`,
`@collection.*`, `@request.query.topic` (the name) and `@request.query.match` (what a final `*`
stood for); the closest entry applies. Clients publish through a route of your own in a hook,
which decides who may send what.
