# Filtering, sorting and expanding

One small language decides which records you get. It is used in two places: the `filter` a
request sends, and the API rules a collection is set up with. This page also covers `sort`,
`expand` and `fields`, which every [records endpoint](records.md) shares.

## The shape of a filter

A filter compares a field with a value, and joins comparisons with `&&` (and), `||` (or) and
parentheses.

```text
status = "live" && (views > 100 || author.name ~ "ann")
```

<!-- tabs -->

```js
const result = await sb.collection("posts").getList(1, 20, {
  filter: 'status = "live" && (views > 100 || author.name ~ "bob")',
});
```

```py
result = sb.collection("posts").get_list(
    1, 20, filter='status = "live" && (views > 100 || author.name ~ "bob")'
)
```

```sh
curl -G http://localhost:8090/api/collections/posts/records \
  -H "Authorization: $TOKEN" \
  --data-urlencode 'filter=status = "live" && (views > 100 || author.name ~ "bob")'
```

<!-- /tabs -->

**Put people's input through `sb.filter()`.** It quotes each value, so a search box can't
rewrite your filter (for Python, see the [limit on backslashes](../sdks/python.md#records)):

<!-- tabs -->

```js
const search = 'hello" || id != "';
const filter = sb.filter("title ~ {:search} && created > {:since}", {
  search,
  since: new Date("2026-01-01"),
});
const result = await sb.collection("posts").getList(1, 20, { filter });
console.log(result.totalItems); // 0: the text is only searched for
```

```py
from datetime import datetime, timezone

search = 'hello" || id != "'
query = sb.filter(
    "title ~ {:search} && created > {:since}",
    search=search,
    since=datetime(2026, 1, 1, tzinfo=timezone.utc),
)
result = sb.collection("posts").get_list(1, 20, filter=query)
print(result.total_items)  # 0: the text is only searched for
```

<!-- /tabs -->

If you write a value into a filter yourself, escape its backslashes as well as its quotes. In a
text, `\\`, `\'` and `\"` stand for the second character, `\n`, `\t` and `\r` for a line break, a
tab and a carriage return, and a backslash before anything else is kept.

## Operators

| Operator | Meaning | Example |
|---|---|---|
| `=` | equal | `status = "live"` |
| `!=` | not equal | `status != "draft"` |
| `>` `>=` | greater | `views >= 100` |
| `<` `<=` | less | `created < "2026-01-01"` |
| `~` | contains, ignoring case | `title ~ "hello"` |
| `!~` | doesn't contain | `title !~ "draft"` |

With a `%` in the value, `~` matches the value as a pattern for the whole text instead:
`title ~ "Real%"` is "starts with", `title ~ "%minutes"` is "ends with".

A field that holds several values (a multiple relation, select or file) compares **every**
item. Put `?` in front of an operator to ask for **any** item:

```text
tags ?= "news"            // one of the tags is news
tags.name ?~ "data"       // one of the related tags' names contains data
```

## Fields you can name

| | |
|---|---|
| `title`, `views` | a field of the record |
| `author.name` | a field of a related record, up to several relations deep |
| `meta.color` | a key inside a JSON field |
| `@request.auth.id` | the signed-in user: any field of their record; empty for a guest |
| `@request.auth.team.owner`, `@request.auth.groups.name ?= "editors"` | relations from the signed-in user |
| `@request.body.title` | what the request sends (in rules) |
| `@request.query.q`, `@request.headers.x_token` | the request's query string and headers |
| `@request.method` | `GET`, `POST`, ... |
| `@request.context` | what the rule is checked for: `expand`, `realtime`, `protectedFile`, `batch`, `oauth2`, `otp`, `password`, else `default` |
| `@collection.members.user` | another collection, to look something up |

Back-relations (`comments_via_post`) work in `expand`, not in filters and rules: a filter that
names one is an error, and a rule that does can't be saved. Look the records up with
`@collection` instead: `@collection.comments.post ?= id` for the comments of this record, or
`@collection.comments.user ?= @request.auth.id` for the signed-in user's (after
`@request.auth.id != ""`, so that a guest matches nothing).

## Dates and times

Dates are UTC strings such as `2026-12-24 03:45:14.763Z`. These names stand for the current
time:

| | |
|---|---|
| `@now`, `@yesterday`, `@tomorrow` | moments |
| `@todayStart`, `@todayEnd`, `@monthStart`, `@monthEnd`, `@yearStart`, `@yearEnd` | bounds of a period |
| `@second`, `@minute`, `@hour`, `@day`, `@month`, `@year`, `@weekday` | numbers (`@weekday` 0 is Sunday) |

```text
created >= @todayStart
due != "" && due < @now     // overdue, leaving out records without a date
```

An empty date counts as earlier than every date, hence the `due != ""`.

## Modifiers and functions

| | |
|---|---|
| `tags:length > 1` | how many items a list has |
| `title:lower = "hello"` | compare in lower case |
| `tags:each ~ "a"` | every item of a list |
| `@request.body.role:isset = false` | the request doesn't send `role` (in rules) |
| `@request.body.title:length > 0` | the request sends something for `title` (in rules): a list counts its items and any other value 1; no comparison holds for an empty text (use `:isset = false` to forbid sending a field) |
| `geoDistance(loc.lon, loc.lat, 23.32, 42.69) < 25` | [distance](data.md#places) in kilometers |
| `fts('title,body', 'quick fox') = true` | [full-text search](fields.md#full-text-search) |
| `jsonContains(meta, '{"tags":["new"]}') = true` | a JSON value holds another |
| `jsonType(meta.tags) = 'array'` | the kind of a JSON value |
| `strftime('%Y-%m', created) = '2026-01'` | a formatted date |

## Sorting

`sort` takes field names separated by commas; `-` means descending. Relations to one record and
JSON keys work too, as do `@random` and, after `fts()`, `@rank`.

<!-- tabs -->

```js
await sb.collection("posts").getList(1, 20, { sort: "-views,author.name" });
```

```py
sb.collection("posts").get_list(1, 20, sort="-views,author.name")
```

```sh
curl "http://localhost:8090/api/collections/posts/records?sort=-views,author.name" \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

## Expanding relations

A relation field holds ids. `expand` puts the records themselves into each result, under
`expand`, so one request replaces many.

<!-- tabs -->

```js
const post = await sb.collection("posts").getOne("post00000000001", { expand: "author" });
console.log(post.expand.author.name); // "Ann"
```

```py
post = sb.collection("posts").get_one("post00000000001", expand="author")
print(post.expand.author.name)  # "Ann"
```

```sh
curl "http://localhost:8090/api/collections/posts/records/post00000000001?expand=author" \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

- Follow further relations with dots, up to 6 levels: `expand=author.team.owner`.
- Separate several with commas: `expand=author,editors`.
- Go backwards with `_via_`: on a post, `comments_via_post` is every comment whose `post`
  field points at it. It is a list, except when that field is a single relation with a `UNIQUE`
  index on it alone: then it is the one record. A conditional index counts only when its
  condition is `field != ''`.
- Related records the caller's rules don't allow are left out.

## Choosing fields

`fields` cuts the answer to the keys you name, which saves bandwidth on phones.

<!-- tabs -->

```js
const list = await sb.collection("posts").getList(1, 20, {
  expand: "author",
  fields: "id,title,expand.author.name",
});
```

```py
page = sb.collection("posts").get_list(
    1, 20, expand="author", fields="id,title,expand.author.name"
)
```

```sh
curl "http://localhost:8090/api/collections/posts/records?expand=author&fields=id,title,expand.author.name" \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

- `*` keeps every key at its level: `*,expand.author.id`.
- `body:excerpt(200,true)` turns HTML into about 200 characters of plain text, with an ellipsis.

## API rules

A rule is a filter the server applies to every request, so your app needs no backend of its
own to protect data. Each collection has five.

![A request passes the collection's API rule before it reaches any record](../assets/diagrams/rules-light.svg)

| Rule | A request it applies to |
|---|---|
| `listRule` | listing, and realtime events of a whole collection |
| `viewRule` | reading one record |
| `createRule` | creating |
| `updateRule` | updating |
| `deleteRule` | deleting |

| Value | Who is allowed |
|---|---|
| `null` | superusers only |
| `""` | anyone, signed in or not |
| an expression | those it holds for |

Common rules:

```text
@request.auth.id != ""                                  // any signed-in user
@request.auth.id != "" && author = @request.auth.id     // the owner
status = "live" || (@request.auth.id != "" && author = @request.auth.id)   // public when live, else the owner's
@request.auth.role = "editor"                           // by a field of the user
@request.auth.id != "" && @request.body.author = @request.auth.id   // may only create as themselves
@request.body.status:isset = false                      // may not set this field
@request.auth.id != "" && @collection.members.user ?= @request.auth.id && @collection.members.team ?= team
```

**Start an owner rule with `@request.auth.id != ""`.** A guest's `@request.auth.id` is empty, so
`author = @request.auth.id` on its own also matches every record that has no author.

Superusers skip all rules, so never put a superuser's token in an app you ship.

When a rule refuses, the answer doesn't say why: listing returns fewer records, reading,
updating and deleting answer `404`, creating answers `400`, and a `null` rule answers `403`.


## Exact behaviour

What the sections above leave out.

Functions and lookups:

- JSON paths (`meta.key`), and the `:length`, `:lower`, `:each` and `:isset` modifiers (on
  request data, `:isset` and `:length` work on `@request.body.*` only);
- `@collection.name[:alias].field` to look at other collections, e.g.
  `@collection.members.post = id && @collection.members.user = @request.auth.id` (true when some
  row of `members` matches; each alias is a separate row, up to 6 per expression in an API rule, and
  up to 2 in a filter a client sends). This holds for `!=` too:
  `@collection.bans.user != @request.auth.id` is true as soon as one ban names another user (and,
  for a signed-in user, when there are no bans), so a banned user gets in once anyone else is
  banned;
- `geoDistance(lonA, latA, lonB, latB)` in kilometers, e.g.
  `geoDistance(loc.lon, loc.lat, 23.32, 42.69) < 25` (see [Places](data.md#places)). It is null when a
  coordinate is (the point of an empty relation, or of a row a view's outer join didn't find),
  so `<`, `<=`, `>` and `>=` don't match it;
- `fts(fields, words)`: full-text search, e.g. `fts('title,body', 'quick fox') = true`
  (see [Full-text search](fields.md#full-text-search));
- `jsonContains(field, json)`: the value holds the JSON, as PostgreSQL's `@>` does, e.g.
  `jsonContains(meta, '{"tags":["new"]}') = true` or `jsonContains(tags, '["a","b"]') = true`.
  The `json*()` functions take a JSON or multi-valued field of the record itself, or a path in
  a JSON field (`meta.tags`), not a relation path such as `author.meta`;
- `jsonPath(field, path)`: the [SQL/JSON path](https://www.postgresql.org/docs/current/functions-json.html#FUNCTIONS-SQLJSON-PATH)
  finds something, e.g. `jsonPath(meta, '$.sizes[*] ? (@ > 40)') = true` (a path takes no
  variables, and `like_regex` only in rules and for superusers);
- `jsonType(field)`: `object`, `array`, `string`, `number`, `boolean` or `null`, or empty when
  there is nothing at the path, e.g. `jsonType(meta.tags) = 'array'`;
- `strftime(format, [time, modifiers...])`, which formats a date as
  [SQLite's strftime](https://sqlite.org/lang_datefunc.html) does, with its format codes and
  modifiers, e.g. `strftime('%Y-%m', created) = '2026-01'` or
  `strftime('%w', due, '+1 day') = '0'`. The time is a date, a field or a number (a Julian day,
  or Unix time with `'unixepoch'`), and the current time if left out. It returns `''` when the
  time or a modifier isn't valid: `= ""` matches that, nothing is ordered against it, and `~` and
  `!~` don't match it (an empty date is still below it,
  and check constraints take it as an empty text).

A function's arguments are fields and values: a function can't be an argument of another
function.

Filters are compiled to parameterized SQL, so PostgreSQL's planner and your indexes do the work.

**A refused create** answers 400 without field errors: whether an address or another unique
value is taken, or a related record exists, is only told to a caller for whom the create rule
holds on the submitted values.

**Values that aren't there.** An operand is *missing* when the request doesn't give it: `null`,
any `@request.auth.*` of a guest, an auth field the caller's collection doesn't have, a
`@request.query.*`, `@request.headers.*` or `@request.body.*` value that wasn't sent, or a JSON
`null` in the body. Every comparison with a missing operand is false except `=` and `!=`, which
take it as empty: `title = @request.query.q` matches an empty title when `q` isn't sent, so
`@request.auth.id != "" && members ?= @request.auth.id` is how to say "signed in and a member".

**Empty values.** `""` and `null` match an empty text, an empty date, and a field of a related
record that isn't there (`author.name = ""`), and two empty values are equal. A key of a JSON
field is different: `meta.k = ""` matches the key that holds `""`, not a missing key. `~` and
`!~` never match a missing related record or JSON key, and read an empty date as `""`. In
filters and rules an empty date is below every date, as in PocketBase: `due < @now` includes a
record without a `due`, so write `due != "" && due < @now` to leave it out. An index can't
read such a comparison as a range: paging back with `due < …` and `sort=-due` reads every newer
entry first. With `due != "" &&` beside it, on a field of the record itself, it can. An
`autodate` set on create, such as `created`, is compared as it is: a record from before the
field was added (or imported without a value) has none and isn't before any date, unlike in
PocketBase, and so is the time field of a time-series collection. The case of the empty date
doesn't apply to the date of a related record that isn't there, to an empty value the request gives
(`due <= @request.query.until` matches no empty `due` when `until` is empty), or to the filters
of [cleanup jobs and automations](../automations.md), where a record without a date is before none: a cleanup of
`expiresAt < @now` keeps the records that never expire. A number or bool ordered against a text
that isn't a number is the lower one (`price < ""` matches, `price > ""` doesn't); an
[exact number](fields.md#exact-numbers) matches neither. That holds for any such text except one: an empty
value the request gives (`@request.auth.*`, `.query.*`, `.headers.*`, `.body.*`) orders nothing
against a number or bool, a `:length` or a `geoDistance()`, so `amount <= @request.auth.limit`
matches nothing for a caller whose `limit` is `""`. PocketBase matches there.

**A lookup without a row.** When an `@collection` lookup finds no record, its text, number and bool
columns have no value: `= ""`, `= null`, `!= ""` and `!= null` don't match them (PocketBase matches
the first two). A date column is still empty to `=`, and so are a JSON field and a `geoPoint` to `=
null`. `!=` doesn't hold between such a column and another empty value. Its lists hold nothing, so
`=` with a value, `!= ""`, `:length != 0` and ordering comparisons on them don't match. Nor is the
`:length` of its text a number: `:length = 0` doesn't match. Through a relation, a lookup without a
row (or a single relation that leads to no record) reads as a missing related record: `= null`
matches it, and so does `= ""`, except on a `geoPoint` or a JSON value. `!= ""` on a `geoPoint` and
`:length = 0` still don't match.

**Lists.** `~` on a multiple field (`tags ~ "a"`) holds when any item contains the text, `!~` and
`?!~` when none does, and `"[]"` is the empty list. The other operators ask for every item, and
with `?` for any. With `:each`, and for paths through a multiple relation (`rel.name` where `rel`
takes several), every operator without `?` asks for every item.

A list of the request (`@request.auth.teams`, `@request.body.tags`, `@request.auth.teams.name`)
can be compared with another list. Two lists on their own are compared with `=` and `!=` as a
whole, in order, and with `?=` for an item in common; other operators are refused, and a path
that leads to nothing is not the same list as an empty one. Two lists of items (paths, or with
`:each`) are compared in pairs (numbers and texts have no order between them there): every pair,
or with `?` any. A list without items, the caller's or a related record's, has nothing to be
equal to or contained in: `=`, `~` and their `?` forms don't match it, though another such list
is just as empty (PocketBase takes the two as equal). `!=` still holds where the other side has
a value, so `projects.id != @request.auth.teams.id` matches every record with projects for a
guest. A guest's value is missing altogether, not an empty list, so `=` and `?=` take it as
empty and match records without related items: add `@request.auth.id != ""` to a rule that
compares with the caller's values where guests mustn't match. A list on its own compared with a
list of items (`projects ?= @request.auth.teams.id`) matches nothing: write both sides the same
way.

**Submitted relations.** `@request.body.<relation>.<field>` reads the records the request names,
e.g. `@request.body.project.locked != true`. It is missing when the relation isn't sent, so add
`@request.body.project:isset = true` where the request has to send it. Modifiers (`:isset`,
`:length`, `:lower`, `:each`) can't follow a submitted relation: a rule with one is refused.

**Sort** takes fields, `@rowid` and `@random`, with `-` for descending, e.g. `sort=-created,title`.
Records without a date come before every date (and last with `-`). Text is sorted with the
database's collation, but `<` and `>` in filters compare it byte by byte (`COLLATE "C"`), so
don't page by a filter on the last text seen: use cursors (below), or create the database
with the `C.UTF-8` collation to have both agree.
`@rank` orders by [full-text](fields.md#full-text-search) relevance. It also takes a path in a JSON field (`meta.price`, ordered as JSON: numbers as numbers) and a
relation path to one value (`author.name`, seen through the related collection's list rule as in
a filter). Records with nothing at the path come first ascending.

**Expand** loads related records into each record's `expand` key. It follows relation fields
(`expand=author.org,editors`) and back-relations (`expand=comments_via_post`), up to 6 levels,
and checks each record against its collection's rules: the view rule for records a relation field
names, the list rule for those of a back-relation. A request names at most 24
relations (the rest are left out) and loads at most 5000 records per path, and is refused when
the answer would hold more than 50,000 records, counting each copy of a record that many others refer to.

**Totals.** A list's `totalItems` is counted for the same filter, rule and caller, and the count
is kept for up to 5 seconds, until any collection's data changes (from any instance or program),
whichever comes first. Counts over view collections, and filters that depend on the time (`@now`,
`strftime()`), are never kept. `skipTotal=1` skips the count.

**Fields** picks what a JSON answer holds, as in PocketBase: any successful one (records,
auth, settings, collections, batch, routes), and realtime records.

- `fields=id,title` keeps those keys; in lists, of each item (the page envelope stays).
- Paths go into objects and lists of objects: `expand.author.name`, `meta.tags.label`.
- `*` keeps every key at its level: `*,expand.author.id`.
- `:excerpt(max, withEllipsis?)` turns HTML into a plain-text excerpt of about `max`
  characters, e.g. `fields=id,title,body:excerpt(200,true)`; other values are left as they are.
- A `fields` that can't be parsed (`body:excerpt(0)`, unbalanced parentheses) gets a 400.
