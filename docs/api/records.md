# Records

Every collection gets the same set of endpoints for its records: list and search them, read,
create, update and delete one, and group them. This page uses a `posts` collection with a
`title`, a `status`, a `views` number, an `author` relation to `users` and a `cover` file.

The examples use slonbase's [JavaScript](../sdks/javascript.md) and [Python](../sdks/python.md) SDKs, and `curl`:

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

In the `curl` examples `$TOKEN` is the `token` that
[signing in](auth.md#sign-in-with-a-password) returns. Leave the `Authorization` header out to call an
endpoint as a guest.

**Who may do what** is decided by the collection's API rules, one for each action: `listRule`,
`viewRule`, `createRule`, `updateRule` and `deleteRule`. A rule of `null` allows superusers
only, `""` allows anyone, and an expression allows those it holds for. See
[filters and rules](filtering.md).

![The records of a collection in the dashboard](../assets/screenshots/records-light.png)

## List and search records

Returns one page of the records the caller may see, filtered and sorted.

<!-- tabs -->

```js
// one page: page 1, 20 records each
const page = await sb.collection("posts").getList(1, 20, {
  filter: 'status = "live" && views > 10',
  sort: "-views,title",
  expand: "author",
});
console.log(page.totalItems, page.items[0].expand.author.name);

// every record that matches, fetched in batches
const all = await sb.collection("posts").getFullList({ sort: "title" });

// the first match, or a 404 error
const post = await sb.collection("posts").getFirstListItem(
  sb.filter("title ~ {:words}", { words: "realtime" }),
);
```

```py
# one page: page 1, 20 records each
page = sb.collection("posts").get_list(
    1,
    20,
    filter='status = "live" && views > 10',
    sort="-views,title",
    expand="author",
)
print(page.total_items, page.items[0].expand.author.name)

# every record that matches, fetched in batches
everything = sb.collection("posts").get_full_list(sort="title")

# the first match, or a 404 error
post = sb.collection("posts").get_first_list_item(
    sb.filter("title ~ {:words}", words="realtime")
)
```

```sh
curl -G http://localhost:8090/api/collections/posts/records \
  -H "Authorization: $TOKEN" \
  --data-urlencode 'filter=status = "live" && views > 10' \
  --data-urlencode 'sort=-views,title' \
  --data-urlencode 'expand=author' \
  --data-urlencode 'perPage=20'
```

<!-- /tabs -->

Use `sb.filter()` whenever a value comes from a person: it quotes the value, so it can't
change what the filter means (for Python, see the [limit on backslashes](../sdks/python.md#records)).

### GET /api/collections/{collection}/records

| Path parameter | Type | Description |
|---|---|---|
| `collection` | string | The collection's name or id. |

| Query parameter | Type | Description |
|---|---|---|
| `page` | number | The page to return. Default `1`. |
| `perPage` | number | Records on a page. Default `30`, at most `1000`. |
| `filter` | string | Which records to return, such as `status = "live"`. See [filtering](filtering.md). |
| `sort` | string | Fields to order by, separated by commas. `-` in front means descending: `-created,title`. `@random` shuffles. |
| `expand` | string | Relations to load into each record's `expand`, such as `author` or `comments_via_post`. See [expanding relations](filtering.md#expanding-relations). |
| `fields` | string | Which keys to return, such as `id,title,expand.author.name`. See [choosing fields](filtering.md#choosing-fields). |
| `skipTotal` | boolean | `1` skips counting: `totalItems` and `totalPages` are `-1`, and the request is faster. |
| `cursor` | string | Pages by position instead of by number. See [cursor pages](#cursor-pages). |

<!-- tabs -->

```json 200
{
  "page": 1,
  "perPage": 20,
  "totalItems": 2,
  "totalPages": 1,
  "items": [
    {
      "collectionId": "pbc_iwpc0zmcmx",
      "collectionName": "posts",
      "id": "post00000000001",
      "title": "Hello, slonbase",
      "status": "live",
      "views": 120,
      "author": "ann000000000001",
      "cover": "",
      "created": "2026-12-24 03:45:14.763Z",
      "updated": "2026-12-24 03:45:14.763Z"
    }
  ]
}
```

```json 400
{
  "status": 400,
  "message": "Invalid filter parameters: expected a right operand.",
  "data": {}
}
```

```json 403
{
  "status": 403,
  "message": "Only superusers can perform this action.",
  "data": {}
}
```

<!-- /tabs -->

A list rule that matches nothing answers `200` with no items. `403` means the rule is `null`.

### Cursor pages

`page` skips rows, so deep pages get slower, and records move between pages as others are
added. For a feed or a "load more" button, page by cursor: ask for the first page with an
empty `cursor`, then pass each answer's `cursor` to get the next, until it is `""`.

<!-- tabs -->

```js
let cursor = "";
do {
  const page = await sb.collection("posts").getList(1, 2, { sort: "-created", skipTotal: true, cursor });
  page.items.forEach((post) => console.log(post.title));
  cursor = page.cursor;
} while (cursor);
```

```py
# get_list() has no cursor option, so ask with send(): the page is a dict
cursor = ""
while True:
    page = sb.send(
        "/api/collections/posts/records",
        query={"sort": "-created", "perPage": 2, "skipTotal": True, "cursor": cursor},
    )
    for post in page["items"]:
        print(post["title"])
    cursor = page["cursor"]
    if not cursor:
        break
```

```sh
curl "http://localhost:8090/api/collections/posts/records?sort=-created&perPage=2&skipTotal=1&cursor=" \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

Keep the same `sort` and `filter` for every page. A cursor works only for the caller, collection
and `sort` it was made for, and stops working if the installation's token secret changes. With
`cursor`, `page` is ignored, and `@random` and `@nearest()` orders are refused. Records added or
removed meanwhile neither repeat nor hide any.

### POST /api/collections/{collection}/query

slonbase only. The same list, with its parameters in a JSON body instead of the address. Use it
for a long filter or a vector (an address over 64 KB is refused, and a proxy may refuse one over
8 KB), or for values that shouldn't end up in a proxy's access log.

```sh
curl http://localhost:8090/api/collections/posts/query \
  -H "Authorization: $TOKEN" -H "Content-Type: application/json" \
  -d '{"filter": "title != \"\"", "sort": "-created", "perPage": 10, "expand": "author"}'
```

The parameters and the answer are those of the list above; each is a string, a number or a
boolean, at most 64 KB except `filter`, `sort` and `cursor`, and `null` leaves it out. None go in the address (`400`). The body is at most 1 MB, and the limits on a filter stay as
they are. It is a read in every way: the list rule, hooks, roles and API keys treat it as the
`GET`, rules see `@request.method = "GET"` and the body as `@request.query`, and rate limit
rules count it as `list`. A rule written for `GET /api/collections/posts/records` applies to it,
and one written for the `POST` (`POST /api/collections/posts/query`, or `POST /api/`) is a further
limit on it.

[Aggregates](#post-apicollectionscollectionaggregate) take their parameters the same way.

A hook file or extension with a route of its own, for any method, at
`/api/collections/{collection}/query` or `.../aggregate` keeps the path: its route answers as
what it is, and that list can't be asked for in a body on that server, which logs a warning when
it starts. At `query` the parameter can have any name; at `aggregate` it must be `{collection}`,
as before.

## View a record

<!-- tabs -->

```js
const post = await sb.collection("posts").getOne("post00000000001", { expand: "author" });
```

```py
post = sb.collection("posts").get_one("post00000000001", expand="author")
```

```sh
curl "http://localhost:8090/api/collections/posts/records/post00000000001?expand=author" \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

### GET /api/collections/{collection}/records/{id}

| Path parameter | Type | Description |
|---|---|---|
| `collection` | string | The collection's name or id. |
| `id` | string | The record's id. |

| Query parameter | Type | Description |
|---|---|---|
| `expand` | string | [Relations](filtering.md#expanding-relations) to load. |
| `fields` | string | [Keys](filtering.md#choosing-fields) to return. |

<!-- tabs -->

```json 200
{
  "collectionId": "pbc_iwpc0zmcmx",
  "collectionName": "posts",
  "id": "post00000000001",
  "title": "Hello, slonbase",
  "status": "live",
  "views": 120,
  "author": "ann000000000001",
  "cover": "",
  "created": "2026-12-24 03:45:14.763Z",
  "updated": "2026-12-24 03:45:14.763Z"
}
```

```json 404
{
  "status": 404,
  "message": "The requested resource wasn't found.",
  "data": {}
}
```

<!-- /tabs -->

A record the view rule doesn't allow is also `404`, so a caller can't tell it exists.

## Create a record

<!-- tabs -->

```js
const post = await sb.collection("posts").create({
  title: "My first post",
  status: "draft",
  author: sb.authStore.record.id,
  // in a browser, use a file from an <input type="file">
  cover: new File(["..."], "cover.png"),
});
console.log(post.id);
```

```py
from slonbase import FileUpload

post = sb.collection("posts").create(
    {
        "title": "My first post",
        "status": "draft",
        "author": sb.auth_store.record.id,
        # a Path or an open file works too
        "cover": FileUpload("cover.png", b"..."),
    }
)
print(post.id)
```

```sh
curl http://localhost:8090/api/collections/posts/records \
  -H "Authorization: $TOKEN" \
  -F "title=My first post" \
  -F "status=draft" \
  -F "author=ann000000000001" \
  -F "cover=@cover.png"
```

<!-- /tabs -->

### POST /api/collections/{collection}/records

Send JSON, or `multipart/form-data` when the record has files. The SDK chooses for you.

| Body parameter | Type | Description |
|---|---|---|
| the collection's fields | by field | A value for each field to set. Required fields must be given. |
| `id` | string | Optional. 15 characters of `a-z` and `0-9` unless the collection's `id` field says otherwise; made for you if left out. |
| `password`, `passwordConfirm` | string | Required in an auth collection. |

It takes the `expand` and `fields` query parameters.

<!-- tabs -->

```json 200
{
  "collectionId": "pbc_iwpc0zmcmx",
  "collectionName": "posts",
  "id": "cnpfu2ttagko0yu",
  "title": "My first post",
  "status": "draft",
  "views": 0,
  "author": "ann000000000001",
  "cover": "cover_b8k2m1x9qz.png",
  "created": "2026-12-24 03:46:03.303Z",
  "updated": "2026-12-24 03:46:03.303Z"
}
```

```json 400
{
  "status": 400,
  "message": "Failed to create record.",
  "data": {
    "title": { "code": "validation_required", "message": "Cannot be blank." }
  }
}
```

<!-- /tabs -->

A `400` with an empty `data` means the create rule doesn't allow the record.

### Showing errors in a form

The SDKs raise a `SlonbaseError`. `fieldErrors` (`field_errors` in Python) holds what was wrong
with each field.

<!-- tabs -->

```js
try {
  await sb.collection("posts").create({ title: "", author: sb.authStore.record.id });
} catch (err) {
  console.log(err.status, err.fieldErrors.title?.message); // 400 Cannot be blank.
}
```

```py
from slonbase import SlonbaseError

try:
    sb.collection("posts").create({"title": "", "author": sb.auth_store.record.id})
except SlonbaseError as error:
    title = error.field_errors.get("title")
    print(error.status, title and title.message)  # 400 Cannot be blank.
```

<!-- /tabs -->

## Update a record

Only the fields you send change.

<!-- tabs -->

```js
await sb.collection("posts").update("post00000000001", {
  status: "live",
  "views+": 1, // adds to what is stored, safe when many clients do it at once
});
```

```py
sb.collection("posts").update(
    "post00000000001",
    {
        "status": "live",
        "views+": 1,  # adds to what is stored, safe when many clients do it at once
    },
)
```

```sh
curl -X PATCH http://localhost:8090/api/collections/posts/records/post00000000001 \
  -H "Authorization: $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"status": "live", "views+": 1}'
```

<!-- /tabs -->

### PATCH /api/collections/{collection}/records/{id}

| Body parameter | Type | Description |
|---|---|---|
| a field | by field | The new value. |
| `field+`, `+field` | | Adds: a number is added; items are appended (`+field`: put first) to a multiple relation, file or select. |
| `field-` | | Removes: a number is subtracted; the named items or files are taken out. |

It takes the `expand` and `fields` query parameters, and answers like [view](#view-a-record):
`200` with the record, `400` for a value that isn't valid, and `404` when there is no such
record or the update rule doesn't allow it.

## Delete a record

<!-- tabs -->

```js
await sb.collection("posts").delete("post00000000004");
```

```py
sb.collection("posts").delete("post00000000004")
```

```sh
curl -X DELETE http://localhost:8090/api/collections/posts/records/post00000000004 \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

### DELETE /api/collections/{collection}/records/{id}

Answers `204` with no body. Deleting a record also deletes its files. A record that another
one requires through a relation can't be deleted (`400`); a relation with cascade delete
removes the referring records too. When an after-success hook is to receive the records a
cascade removes and they pass 1 MiB, they are kept in a file in the backups directory meanwhile:
without free disk of about their size the delete answers `500` and removes nothing.

## Create or update (upsert)

Updates the record with the body's `id`, or creates it. With `onConflict`, records are matched
by the fields of a unique index instead, which suits data synced from another system.
slonbase only.

<!-- tabs -->

```js
await sb.collection("posts").upsert({ id: "post00000000001", title: "Hello again", author: sb.authStore.record.id });
// by the fields of a unique index instead: upsert(body, { onConflict: ["sku"] })
```

```py
sb.collection("posts").upsert(
    {"id": "post00000000001", "title": "Hello again", "author": sb.auth_store.record.id}
)
# by the fields of a unique index instead: upsert(body, on_conflict="sku")
```

```sh
curl -X PUT http://localhost:8090/api/collections/posts/records \
  -H "Authorization: $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"id": "post00000000001", "title": "Hello again", "author": "ann000000000001"}'
```

<!-- /tabs -->

### PUT /api/collections/{collection}/records

| Query parameter | Type | Description |
|---|---|---|
| `onConflict` | string | The fields of a unique index, such as `sku` or `shop,code`. Without it, records are matched by `id`. |

The request is then an update or a create, with that rule, those hooks and those realtime
events. It answers as they do.

With `onConflict`:

- The fields must be exactly those of a unique index (`onConflict=shop,code`), of text or number
  type and not [generated](fields.md#generated-fields); a `COLLATE NOCASE` index, or one on a
  [case-insensitive](fields.md#case-insensitive-text) field, matches in any case. A partial index counts only if its condition is `field != ''` on
  one of them. Hidden fields are for superusers only. An index covers each field once: one on
  `(a, lower(a))` isn't a key of `a,b`.
- On an auth collection, `onConflict=email` matches the email in any case. A record whose email
  the caller may not see (not theirs, not `emailVisibility`, not one they manage) counts as
  absent, as it does in a filter.
- The body must give each of them a value that isn't empty. An `id` in it is ignored when a
  record is found: the update's rules and hooks don't see it as `@request.body.id`.
- The request then is an update or a create: that rule, those hooks and events. A record the
  caller may not update counts as absent, so the create fails on the taken value.
- Two upserts of one key at the same time make one record.
- It counts against the rate limits of a create and of an update (`products:create` and
  `products:update`, sharing their counters), and once against a rule both meet (`/api/`).
- It waits its turn among the heavy writes, as a batch does.

## Batch: several writes at once

Runs creates, updates, upserts and deletes in one transaction: all of them apply, or none. A
superuser turns it on first, under Settings (`batch.enabled`).

<!-- tabs -->

```js
const batch = sb.createBatch();
batch.collection("posts").create({ title: "One", author: sb.authStore.record.id });
batch.collection("posts").update("post00000000001", { "views+": 1 });
batch.collection("posts").delete("post00000000003");
const results = await batch.send(); // [{ status, body }, ...]
```

```py
batch = sb.create_batch()
batch.collection("posts").create({"title": "One", "author": sb.auth_store.record.id})
batch.collection("posts").update("post00000000001", {"views+": 1})
batch.collection("posts").delete("post00000000003")
results = batch.send()  # [{"status": ..., "body": ...}, ...]
```

```sh
curl http://localhost:8090/api/batch \
  -H "Authorization: $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"requests": [
    {"method": "POST", "url": "/api/collections/posts/records", "body": {"title": "One", "author": "ann000000000001"}},
    {"method": "PATCH", "url": "/api/collections/posts/records/post00000000001", "body": {"views+": 1}},
    {"method": "DELETE", "url": "/api/collections/posts/records/post00000000003"}
  ]}'
```

<!-- /tabs -->

### POST /api/batch

| Body parameter | Type | Description |
|---|---|---|
| `requests` | array | Each with `method`, `url` and, for writes, `body` (and optionally `headers`). |

Every request runs with the batch's sign-in and its own rule. To send files, use
`multipart/form-data`: the JSON goes in `@jsonPayload`, and a file is named
`requests.0.cover`.

<!-- tabs -->

```json 200
[
  { "status": 200, "body": { "id": "mye3tqnzf3088o5", "title": "One" } },
  { "status": 200, "body": { "id": "post00000000001", "views": 121 } },
  { "status": 204, "body": null }
]
```

```json 403
{
  "status": 403,
  "message": "Batch requests are not allowed.",
  "data": {}
}
```

<!-- /tabs -->

A request that fails undoes the whole batch; the error names it under `data.requests.{index}`.
The limits (`maxRequests` 50, `timeout` 3 seconds, `maxBodySize`) are settings.

Each request's `Authorization` header is ignored: all run with the batch's sign-in and the
request hooks, and headers a reverse proxy sets (the forwarding ones, `Host`) can't be
overridden. A request may carry `?fields=` in its URL. The answer lists a `{"status", "body"}`
for each request, in order. A batch that outlasts `timeout` commits nothing (`400`).
`maxBodySize` 0 means 128 MiB, which is also its most.

## Group and total records

Counts, sums, averages and extremes over the records the caller may list, without fetching
them. slonbase only.

<!-- tabs -->

```js
const { items } = await sb.collection("posts").aggregate({
  aggregate: ["count()", "sum(views) as views"],
  groupBy: ["status"],
  filter: "views >= 0",
  sort: "-views",
});
console.log(items); // [{ status: "live", count: 2, views: 165 }, ...]
```

```py
result = sb.collection("posts").aggregate(
    ["count()", "sum(views) as views"],
    group_by="status",
    filter="views >= 0",
    sort="-views",
)
print(result.items)  # [{"status": "live", "count": 2, "views": 165}, ...]
```

```sh
curl -G http://localhost:8090/api/collections/posts/aggregate \
  -H "Authorization: $TOKEN" \
  --data-urlencode 'groupBy=status' \
  --data-urlencode 'aggregate=count(), sum(views) as views' \
  --data-urlencode 'sort=-views'
```

<!-- /tabs -->

### GET /api/collections/{collection}/aggregate

| Query parameter | Type | Description |
|---|---|---|
| `aggregate` | string | Any of `count()` (the default), `count_distinct(f)`, `sum(n)`, `avg(n)`, `min(f)`, `max(f)`. Name a column with `as`. |
| `groupBy` | string | Up to 5 expressions, such as `status,date_trunc(month,created)`: a field, `date_trunc(unit, date)` (`minute` to `year`) or `date_bin(15 minutes, date)`. |
| `filter` | string | Which records to count, as in a list. |
| `sort` | string | Columns of the answer, `-` for descending. Groups are ascending by default. |
| `page`, `perPage` | number | Pages of groups: 30 by default, at most 1000. |

<!-- tabs -->

```json 200
{
  "page": 1,
  "perPage": 30,
  "items": [
    { "status": "live", "count": 2, "views": 165 },
    { "status": "draft", "count": 2, "views": 0 }
  ]
}
```

<!-- /tabs -->

The list rule applies as it does to a list, so people only total what they can read, and rate
limit rules for `list` count it too. No total of groups is counted.

The columns of the answer:

- A column is named after its field (`created`) or function and field (`sum_amount`), or `as` a
  name; a group of a field called `count` needs `as` unless `aggregate` is given. Times are UTC.
- Text is ordered byte by byte, as filters compare it, by `sort` and `min`/`max`. A total too
  large for its type answers 400.
- Sums, least and greatest of a `decimal` field are strings; `avg` is a double. Over no records,
  `count` and `count_distinct` are 0 and the others `null`.
- Only fields holding one value, and shown to the caller in lists, can be used: hidden fields and
  the `email` of auth collections are the superusers'.
- Where a list or enrich hook can change what a list shows, only superusers can aggregate.

### POST /api/collections/{collection}/aggregate

slonbase only. The same totals, with the parameters above in a JSON body, as a
[list in a body](#post-apicollectionscollectionquery) takes them.

```sh
curl http://localhost:8090/api/collections/posts/aggregate \
  -H "Authorization: $TOKEN" -H "Content-Type: application/json" \
  -d '{"aggregate": "count(), sum(views) as views", "groupBy": "status"}'
```

## Record history

A collection with history turned on keeps what each record held before and after every change,
and who made it. slonbase only.

<!-- tabs -->

```js
await sb.collection("posts").update("post00000000001", { title: "Hello, world" });
const history = await sb.collection("posts").getHistory("post00000000001");
console.log(history.items[0].before.title, "->", history.items[0].after.title);
```

```py
sb.collection("posts").update("post00000000001", {"title": "Hello, world"})
history = sb.collection("posts").get_history("post00000000001")
print(history.items[0].before.title, "->", history.items[0].after.title)
```

```sh
curl http://localhost:8090/api/collections/posts/records/post00000000001/history \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

### GET /api/collections/{collection}/records/{id}/history

Answers like a list, newest first, with `page` and `perPage`. The collection's `history.rule`
says who besides superusers may read it, applied to the record as it is now.

<!-- tabs -->

```json 200
{
  "page": 1,
  "perPage": 30,
  "totalItems": 1,
  "totalPages": 1,
  "items": [
    {
      "id": 12,
      "action": "update",
      "created": "2026-12-24 03:46:03.312Z",
      "actor": { "type": "record", "collectionId": "_pb_users_auth_", "id": "ann000000000001" },
      "before": { "id": "post00000000001", "title": "Hello, slonbase" },
      "after": { "id": "post00000000001", "title": "Hello, world" }
    }
  ]
}
```

<!-- /tabs -->

Turn it on in the collection's definition. `rule` says who besides superusers may read (`null`: nobody, `""`: anyone), `retentionDays` how long changes are kept (`0`: for good). `history: null` stops recording; views
and system collections have none.

```json
{ "history": { "rule": "@request.auth.id != \"\" && owner = @request.auth.id", "retentionDays": 90 } }
```

- Every write is recorded, however it is made (the API, hooks, a bulk import, another program on
  the database), except what a change of the collection itself does and a restore. A change of
  secrets only (a password reset) and a write that changes nothing are not.
- `actor` is who the request was signed in as (`record`, `superuser` or `apiKey`), and `null`
  when nobody was: an anonymous request, a confirmation link, a cron job, another program.
- After a record is deleted, only superusers can read its history; if its id is used again,
  others see only what came after the latest delete. Since a delete while `history` is off
  leaves no entry, they also see only what came after `history` was last turned on, and since a
  removal in SQL that runs no row trigger (a `TRUNCATE`) leaves none either, only what came
  after the record's latest create. Others see only the fields a read would show them now (an
  account's email included, by its current `emailVisibility`), and not which superuser or key
  made a change. They can't read it where a record view or enrich hook could change what a read
  shows.
- An insert in SQL that runs no history trigger (with `slonbase.history` set to `off`, or the
  trigger disabled) leaves no create either. When a record is removed and its id inserted again
  so that neither leaves an entry, nothing tells the two records apart, and others also see the
  earlier record's history. Only someone with direct access to the database can do that: keep
  the history trigger on when you write records in SQL.
- Renaming a field renames it in the history too, and removing one removes what it held.
  Deleting the collection deletes its history. Backups include it.

