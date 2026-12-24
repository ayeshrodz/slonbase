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

```sh
curl -G http://localhost:8090/api/collections/posts/records \
  -H "Authorization: $TOKEN" \
  --data-urlencode 'filter=status = "live" && (views > 100 || author.name ~ "bob")'
```

<!-- /tabs -->

**Put people's input through `sb.filter()`.** It quotes each value, so a search box can't
rewrite your filter:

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

<!-- /tabs -->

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
| `comments_via_post.text` | records of `comments` whose `post` points here |
| `@request.auth.id` | the signed-in user: any field of their record; empty for a guest |
| `@request.body.title` | what the request sends (in rules) |
| `@request.query.q`, `@request.headers.x_token` | the request's query string and headers |
| `@collection.members.user` | another collection, to look something up |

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
| `geoDistance(loc.lon, loc.lat, 23.32, 42.69) < 25` | [distance](../api.md#places) in kilometers |
| `fts('title,body', 'quick fox') = true` | [full-text search](../api.md#full-text-search) |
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

```sh
curl "http://localhost:8090/api/collections/posts/records/post00000000001?expand=author" \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

- Follow further relations with dots, up to 6 levels: `expand=author.team.owner`.
- Separate several with commas: `expand=author,editors`.
- Go backwards with `_via_`: on a post, `comments_via_post` is every comment whose `post`
  field points at it.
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
author = @request.auth.id                               // the owner
status = "live" || author = @request.auth.id            // public when live, else the owner's
@request.auth.role = "editor"                           // by a field of the user
@request.body.author = @request.auth.id                 // may only create as themselves
@request.body.status:isset = false                      // may not set this field
@collection.members.user ?= @request.auth.id && @collection.members.team ?= team
```

Superusers skip all rules, so never put a superuser's token in an app you ship.

When a rule refuses, the answer doesn't say why: listing returns fewer records, reading,
updating and deleting answer `404`, creating answers `400`, and a `null` rule answers `403`.

The exact handling of missing and empty values, of lists and of lookups is described under
[filters and API rules](../api.md#filters-and-api-rules).
