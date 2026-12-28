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

The SDKs reconnect by themselves, but **they don't ask for the events sent while you were away**.
Load your data again after a reconnect (in Python, give `subscribe()` an `on_reconnect`
function). The server also ends a stream when it can't be sure the client has received everything,
as after a restart, a crash or a failover of PostgreSQL. A client that talks to the API itself can
[resume its stream](#resuming-a-stream) instead.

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
| `lastEventId` | string | Optional: [resume](#resuming-a-stream) from there, or `""` to start. |

Send the `Authorization` header here: it decides what the stream receives. Answers `204`, or with
`lastEventId`, `200` and what became of it.

### Resuming a stream

A client can pick up where it left off. Send `lastEventId` with the first subscription of every
connection, `""` the first time:

```json
{ "clientId": "f10xbspq8bd3...", "subscriptions": ["posts/*"], "lastEventId": "" }
```

The `id` of every later event of a record or a custom topic is then the stream's position: an
opaque text. Keep the last one you got. About every 30 seconds an event named `PB_POSITION` (its
data is `{}`) brings a new one, so listen for it too. (`PB_CONNECT` still carries the client id.)

After reconnecting, subscribe with that position as `lastEventId`. The answer says what follows:

```json
{ "resumed": true }
```

| Answer | Meaning |
|---|---|
| `"resumed": true` | The events you missed follow on the stream, oldest first, then the new ones. Your data is complete once they are applied. |
| `"resumed": false` | They can't all be sent again: load your data again. |
| `"lastEventId"` | With the first subscription, when no event is about to be sent: the position to keep from now. |

Only `"resumed": true` says that nothing is missing: an earlier version of slonbase ignores
`lastEventId` and answers with no body. After `false`, keep no newer position until you have
loaded your data again. Until a subscription is answered, keep the position you had: a connection
that drops first may not have had what you missed.

Only events that the subscriptions and your access rules allow are sent. The rules and your
account are checked as they are now; each record is as it was at the time of its event. An event
can arrive a second time, so apply events by record id. A stream can't be resumed when:

- events have been removed since the position (they are kept for five minutes), or it is older
  than that;
- more than 200 events of the subscribed collections are missed (whether or not you may see
  them; of collections and custom
  topics only superusers may read none count for others, and of custom topics only those you
  subscribe to), or they make more than 256
  messages or 8 MiB, or can't be prepared within three seconds;
- more live events than can wait arrive while they are prepared (the stream goes on with them),
  or so many streams resume at once that yours gets no turn within those seconds;
- the position was given to another account, or to a guest and you are now signed in;
- the database has been restored, recovered to an earlier time, failed over or restarted since;
- the database server doesn't say which it is (slonbase asks `pg_control_system()` and
  `pg_walfile_name()`);
- the stream already has subscriptions. (A connection that has unsubscribed from everything can
  resume with its next subscription.)

A database transaction left open for more than five minutes, anywhere in the PostgreSQL server,
also keeps streams from being resumed until it ends.

Messages a hook sends to a client, including `@oauth2`, carry no `id` and are not sent again.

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
concerned. A client that reconnects should load its data again, as after any lost connection,
unless it [resumes its stream](#resuming-a-stream).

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
