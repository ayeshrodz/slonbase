# Fields, views and indexes

What a [collection](collections.md) is made of: how each field type is stored, auth and view
collections, generated fields, constraints, indexes and full-text search.

Collections are `base`, `auth` or `view`. Each base and auth collection is a real PostgreSQL table
in the `slonbase` schema (`TEXT`, `DOUBLE PRECISION`, `BOOLEAN`, `TIMESTAMPTZ`, `JSONB` columns),
so other tools can query it directly.

A `hidden` field is for superusers only: it is left out of the answers anyone else gets, and what
they send for it when creating or updating a record is ignored. An auth record's `password` stays
theirs to set.
As in PocketBase, the keys of a body name fields exactly: `Title` is not `title`, and is ignored.

**Field types** (every field also has a `name` and, as in PocketBase, `required`, `hidden`,
`presentable` and the like where they apply):

| Type | Options | Stored as |
|---|---|---|
| `text` | `min`, `max` (0: no limit), `pattern`, `autogeneratePattern`, `primaryKey` | `TEXT` |
| `editor` | `maxSize`, `convertURLs` | `TEXT` |
| `number` | `min`, `max`, `onlyInt`, `storage` (see [Exact numbers](#exact-numbers)) | `DOUBLE PRECISION` |
| `bool` | | `BOOLEAN` |
| `email`, `url` | `onlyDomains`, `exceptDomains` | `TEXT` |
| `date` | `min`, `max` | `TIMESTAMPTZ` |
| `autodate` | `onCreate`, `onUpdate` | `TIMESTAMPTZ` |
| `select` | `values`, `maxSelect` | `TEXT`, or `JSONB` when `maxSelect` is above 1 |
| `json` | `maxSize` | `JSONB` |
| `relation` | `collectionId`, `cascadeDelete`, `minSelect`, `maxSelect` | `TEXT`, or `JSONB` when `maxSelect` is above 1 |
| `file` | `maxSelect`, `maxSize` (0: the default, 5 MiB), `mimeTypes`, `thumbs`, `protected` | `TEXT`, or `JSONB` when `maxSelect` is above 1 |
| `geoPoint` | | `JSONB`, as `{"lon", "lat"}` |
| `password` (auth collections) | `min`, `max`, `pattern`, `cost` | `TEXT` (the hash) |
| `geography`, `vector` | see [Places](data.md#places) and [Vector fields](data.md#vector-fields) | |

**Changing fields.** A field's values belong to its `id`: a field sent with another `name` is
renamed and keeps them, and a field left out of `fields` is removed with them. A field sent without
an `id`, or with one the collection doesn't have (a definition written by hand, or exported by
another installation), is the existing field of the same name and type, and keeps its values and
files. With another type it is a new field in place of the old one, whose values are lost, except
in an import (`PUT /api/collections/import`, `app.importCollections`), which refuses it.

**Relations of large collections.** A relation field has no index of its own. Deleting a record
looks up everything that refers to it, and without an index each lookup reads the whole table: add
one in `indexes` for each relation field of a large collection, for example
`CREATE INDEX idx_comments_post ON comments (post)`, or for a multiple relation a GIN index,
`CREATE INDEX idx_posts_tags ON posts USING gin (tags)`.

**Record bodies** set fields by name. `tags+` / `+tags` append / prepend to a multi-valued field
and `tags-` removes from it; `views+` / `views-` add to / subtract from a number. A text field's
`autogeneratePattern` (any regular expression, e.g. `INV-[0-9]{6}`) fills it on create when
empty, and `code:autogenerate` (text fields only) sets it to the given value followed by a generated
one.

A new record's `id` names the folder of its files, so as in PocketBase it can't have any of
``. / \ | " ' ` < > : ? * % $``, a space, a tab or a line break, or be a device name of Windows
(`CON`, `NUL`, `COM1`, ...), when the `id` field has a pattern other than the default
`^[a-z0-9]+$`.

With `"autogenerate": "uuidv7"` a value left empty is a time-ordered UUID (version 7) instead,
and `code:autogenerate` appends one: ids then sort by creation and keep the index compact. On
the `id` field, PocketBase's default length (15) and pattern (`^[a-z0-9]+$`) are widened to
hold them (36, `^[a-z0-9-]+$`); a length or pattern of the collection's own is kept, and refused
if it can't hold a UUID. Ids already there stay as they are, and relations need no change. Ids
made by one server process are strictly increasing; across processes they
are ordered to the millisecond.

**Auth collections** add the `password`, `tokenKey`, `email`, `emailVisibility` and `verified`
system fields, and auth options: `authRule`, `manageRule`, `passwordAuth`, `oauth2`,
`otp`, `mfa`, `authAlert`, token durations, and email templates. Users sign up by creating a
record with `password` and `passwordConfirm`, or through OAuth2.

**View collections** are read-only records from a SQL query, e.g.
`SELECT author AS id, count(*) AS posts FROM posts GROUP BY author`. A view's fields come from
the query's columns, and list/view rules,
filters, sorting and expand work as usual. A column taken from a collection is a copy of that
field (a select keeps its values, a relation its collection, a file field its options), found
through PostgreSQL's own record of where each column comes from, so joins, subqueries and CTEs
work too; a collection's `id` under another name is a relation to it. Other columns get a field
for their type (`count(*)` is a whole number). Options you set on a view's fields (presentable,
hidden, help) are kept when its query changes; a hidden source field stays hidden, and an auth
collection's password hash is hidden text. A view record's files are served from the record
they came from, after the view's own rule is checked. The query runs with the database role's privileges,
and a `SELECT` can call any function the role may use, so creating or changing a view requires
the SQL console to be enabled (`--sql-console`), and with `--sql-console-role` set the query is
also checked against that role (see [the SQL console](../configuration.md#sql-console)). Existing
views keep working without it.

Before saving a view, `POST /api/collections/meta/dry-run-view` (below) with `{"query": "SELECT ..."}`
returns the fields slonbase would make of it and its first rows, `{"fields": [...], "sample":
[...]}`, which is what the dashboard's view editor shows as you type. The query runs read-only
(it can't change data, even through a function, unless the database has an extension that
connects elsewhere, like `dblink`) on a connection that's closed afterwards, with a
15-second limit, and a query that can't
make a view (PostgreSQL refuses it, or its rows have empty or repeated ids) gets a 400 with
the reason.

### POST /api/collections/meta/dry-run-view

Body: `query`. Answers with the view's `fields` and a `sample` of its rows, without saving it. Owners signed in as themselves (not an API key), with the SQL console on.

**System collections:** superusers are records of the `_superusers` auth collection, and linked
OAuth2 accounts are records of `_externalAuths`, so both are managed with the
records API (writing either is an owner's). System collections can't be renamed, deleted or
truncated, and the last owner can't be deleted.

A provider account linked to a record whose email isn't verified may belong to someone other than
the owner of that email. So when the record becomes verified, by whichever means, the accounts
linked before are removed and the record is signed out everywhere (an OAuth2 sign-in that verifies
it keeps its own link).
A one-time-password sign-in that verifies a record always signs it out everywhere, and replaces its
password unless MFA applies to every record (enabled, with no rule) or the password was that
sign-in's first factor. Under an MFA rule, a sign-in started with the one-time password needs a
password reset before the password can be the second factor. Verifying by email link
replaces the password while password sign-in is off.

**Indexes** are given as `CREATE [UNIQUE] INDEX` statements, including partial
indexes with a `WHERE` clause; see [Indexes](#indexes).

**A name that moves to another field.** Indexes, constraints and generated fields name fields.
When one save gives a name to another field (two fields exchange their names, or one is renamed
or removed and another takes its name), those that read it are made again on the field that has
the name now, and the save is refused if the records break them. A start of the server does the
same for any that PostgreSQL holds differently from the collection's definition; one that the
records break is left as it is and reported in the log.

## Generated fields

A `text`, `number`, `bool` or `date` field with a `generated` expression is computed from the
record's other fields by PostgreSQL itself (a `GENERATED ALWAYS AS (…) STORED` column), so it is
right whatever writes the record. It is read like any field (filters, sorting, indexes, rules,
realtime) and what a request sends for it is ignored.

```json
{ "name": "total", "type": "number", "storage": "decimal", "precision": 12, "scale": 2,
  "generated": "price * qty" }
```

| | |
|---|---|
| Values | field names, numbers, `'text'` or `"text"` (`\'` for a quote), `true`, `false` |
| Operators | `+ - * / %`, `= != < <= > >=`, `&& \|\| !`, parentheses |
| Text | `concat(a, b, …)`, `lower`, `upper`, `trim`, `length`, `slug` |
| Numbers | `round(n)`, `round(n, decimals)`, `floor`, `ceil`, `abs`, `min(a, b, …)`, `max(a, b, …)` |
| Other | `if(condition, then, else)`, `year(date)`, `month(date)`, `day(date)` (UTC) |

- It reads fields of one value: not files, JSON, points, multiple values or other generated
  fields. Dividing by zero gives 0.
- A hidden field, or the `email` of an auth collection, can only be read by a hidden field.
- Adding one computes it for every record; changing its expression computes it again. A field
  that already holds values can't become generated, and one that stops being generated keeps its
  values.
- Renaming a field it reads needs the expression changed in the same save.

## Exact numbers

A `number` field is a double, which rounds money and integers beyond 2^53. Its `storage` option
(fixed once the field exists) keeps every digit instead:

| `storage` | Column | JSON |
|---|---|---|
| `"bigint"` | `BIGINT` | integer |
| `"decimal"`, with `precision` (up to 36) and `scale` | `NUMERIC(precision, scale)` | string: `"12.30"` |

- Send numbers or strings. A JSON integer keeps every digit, but a JSON number with a point or
  an exponent is read as a double, here as by most clients: one of more than 15 significant
  digits may already be rounded (`1.00000000000000001` arrives as `1`), and one of 2^53 or more
  is refused. Send such values, and money, as strings. More decimals than `scale`, or a number
  too large for the column, is refused rather than rounded.
- `amount+` and `amount-` add exactly.
- Filters and rules compare exactly. A number written in a filter is a double, so quote one of
  more than 15 digits: `total = "9007199254740993"`. A rule sees `@request.body.total` as the
  number it is stored as (`null` and `""` as 0), however it was sent, and a value from the
  request that isn't a number is treated as empty, as a missing value is (only `!=` holds for
  it): neither is ever compared as text.
- A view keeps the type of a column it selects as it is; computed columns, such as `sum()`, are
  doubles.
- `precision` can be raised later. In JavaScript, a `bigint` beyond 2^53 is rounded by
  `JSON.parse`; use `decimal` with `scale: 0` to receive it as a string.

## Case-insensitive text

A `text` field with `"caseInsensitive": true` ignores case everywhere, because PostgreSQL itself
compares it that way (with an ICU non-deterministic collation): `=`, `!=`, ordering comparisons,
sorting, unique indexes, sign-in by it and SQL. `Ann` and `ANN` can't both be in a unique field;
accents still differ. `~` ignores case on every text field as before, though a trigram index on a
case-insensitive field isn't used by it. PostgreSQL must be built with ICU (its official packages
and images are).

[Constraints](#constraints) that read the field compare it the same way: `Room 1` and `room 1`
are one room to an exclude constraint.

Turning the option on rewrites the column and rebuilds its indexes and constraints; it is refused
while a unique index covers values that differ only in case, or while records would then break a
constraint. The id and an auth collection's `tokenKey` can't
ignore case.

The option is on `text` fields only. An `email` field compares as it is, so a unique index meant
to ignore case uses `lower(field)` or `COLLATE NOCASE` (see [Indexes](#indexes)); an auth
collection's own `email` already has one.

## Constraints

A collection's `constraints` are rules across fields or records that PostgreSQL itself enforces,
so they hold for the API, hooks, batches, imports and SQL alike:

```json
"constraints": [
  {"name": "ends_later", "type": "check", "expression": "end > start"},
  {"name": "one_booking", "type": "exclude", "equal": ["room"], "overlap": ["start", "end"],
   "message": "The room is taken then."}
]
```

- **`check`**: an expression written like a filter, over the record's own fields and literals
  (`discount <= price`, `tags:length < 4`). It can't read other records, the request, the time or
  JSON fields, and can't call functions. A comparison with an empty date doesn't break it,
  except one that asks for a date (`end != ""` or `end != null`).
- **`exclude`**: refuses two records with the same `equal` fields whose ranges overlap, from the
  first `overlap` field up to, not including, the second (two dates or two numbers), as for
  bookings. A record with an empty start or end date, or an empty `equal` text field, isn't
  compared, and a `caseInsensitive` text field is the same in any case. Numbers are never empty: an
  unset one is 0, and a range from 5 to an unset end is refused as ending before it starts. With
  `equal` fields it needs PostgreSQL's `btree_gist` extension: run `CREATE EXTENSION btree_gist` in
  the database first (and where a backup is restored).

A name is 1 to 60 letters, digits or `_`, unique within the collection, and a collection has at
most 16 constraints. PostgreSQL builds an index for an exclude constraint, named after it, so its
name can't be that of a collection, an index or another collection's exclude constraint, and
doesn't start with `_`.

A record that breaks one is refused with `validation_constraint` on the fields it reads, with
`message` if given (`validation_invalid_range` for a range that ends before it starts). Adding a
constraint that existing records break is refused. Saving one checks every record, and writes
wait until it is done.

## Indexes

```text
CREATE [UNIQUE] INDEX name ON collection [USING method] (item, ...) [INCLUDE (field, ...)]
    [WHERE condition]
```

| Part | What it takes |
|---|---|
| `method` | `btree` (the default), `gin`, `gist`, `brin` or `hash`; `hnsw` or `ivfflat` for a [vector field](data.md#vector-fields) |
| `item` | a field, `lower(field)`, `(field->>'key')` or `JSON_EXTRACT(field, '$.a.b')`, then optionally `COLLATE NOCASE`, an operator class and `ASC` or `DESC` |
| full text | `fts('english', title, body)`, the only item of a `gin` index |
| operator class | `jsonb_ops`, `jsonb_path_ops`, `gin_trgm_ops`, `gist_trgm_ops`, `text_pattern_ops`; on a vector field it always follows the field's `metric`, so leave it out |
| `condition` | fields compared with literals, combined with `AND`, `OR`, `NOT` and parentheses |

An expression is used by the filters and rules that compute the same thing:

| Index | Serves |
|---|---|
| `(email)` | `email = "x"` |
| `USING gin (members)`, a field with multiple values | `members ?= "x"`, `members = "x"`, `members.id ?= "x"`, expanding `posts_via_members` |
| `(lower(title))`, `(title COLLATE NOCASE)` | `title:lower = "x"` |
| `(meta->>'sku')` | `meta.sku = "x"` (comparisons with text; a number is converted first and isn't served) |
| `USING gin (title gin_trgm_ops)` | `title ~ "x"` |
| `USING brin (created)` | ranges of `created` on a large table written in order |

`USING gin (field)` takes a JSON field or one with multiple values; to index one with
`btree`, index a path of it. `gin_trgm_ops` and `gist_trgm_ops` come with PostgreSQL's `pg_trgm`
extension: run `CREATE EXTENSION pg_trgm` in the database first (a backup restored elsewhere
needs it there too). Only `btree` indexes can be unique.

A unique index with `COLLATE NOCASE` refuses values that differ only in case, and an identity
field with one signs in with any case, as in PocketBase. (slonbase folds every letter's case;
PocketBase folds ASCII only.) A partial index does this only when its condition is
`field != ''`: with another one, such as `verified = TRUE`, two accounts can differ only in
case, so the identity is matched exactly.

An identity field needs a unique index over every record that has a value (no condition, or only
`field != ''`), so two accounts can't share a name. A collection saved with another index keeps
working, and is held to this once its identity fields or indexes change.

Indexes are built when the collection is saved, and writes to it wait until they are.

## Full-text search

Declare a full-text index over text and editor fields, in the collection's `indexes`:

```text
CREATE INDEX posts_search ON posts USING gin (fts('english', title, body))
```

The first argument is a PostgreSQL
[text search configuration](https://www.postgresql.org/docs/current/textsearch-configuration.html)
(`english`, `french`, `simple` and so on), which decides how words are stemmed and which are too
common to count. Then filter and rank:

```text
filter=fts('title,body', 'quick -brown "fox jumps"') = true
sort=-@rank
```

With slonbase's JavaScript SDK, `sb.collection("posts").search("quick fox", { in: ["title", "body"] })`
lists the matches, the best first; with the Python one,
`sb.collection("posts").search("quick fox", ["title", "body"])`.

`fts()` names the fields of an index, in any order; only one full-text index can cover a set of
fields, and it can't have a `WHERE` condition. The words are a string literal, not a field or a
`@request.*` value, and are read as a
[web search](https://www.postgresql.org/docs/current/textsearch-controls.html#TEXTSEARCH-PARSING-QUERIES):
quotes for a phrase, `or`, and `-` to exclude; any text is accepted, and none matches nothing.
`@rank` orders by how well a record matches the filter's `fts()` calls, where words of the first
four fields of the index weigh most to least, and those of the rest as the fourth. It is
computed for every match, so keep it for searches that don't match most of a large table.

Rules can search too, and apply to searches as to any request. A hidden field can be searched
by superusers only. Password fields and an auth collection's `email` and `tokenKey` can't be indexed.
