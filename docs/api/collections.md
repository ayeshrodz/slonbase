<!-- as: superuser -->

# Collections

A collection is a table of records with its fields, indexes and API rules. You normally make
them in the [dashboard](../dashboard.md); this API does the same, for setup scripts and tools.

Every endpoint here needs a superuser. **Never put a superuser's password or token in an app you
ship**: run this from your own machine or server.

<!-- tabs -->

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://localhost:8090");
await sb.collection("_superusers").authWithPassword("admin@example.com", "admin-password-1");
```

```py
from slonbase import Slonbase

sb = Slonbase("http://localhost:8090")
sb.collection("_superusers").auth_with_password("admin@example.com", "admin-password-1")
```

<!-- /tabs -->

## List and view collections

<!-- tabs -->

```js
const page = await sb.collections.getList(1, 30, { sort: "name" });
const posts = await sb.collections.getOne("posts");
console.log(posts.fields.map((f) => `${f.name}: ${f.type}`));
```

```py
page = sb.collections.get_list(1, 30, sort="name")
posts = sb.collections.get_one("posts")  # a dict
print([f"{f['name']}: {f['type']}" for f in posts["fields"]])
```

```sh
curl "http://localhost:8090/api/collections?sort=name" -H "Authorization: $TOKEN"
curl http://localhost:8090/api/collections/posts -H "Authorization: $TOKEN"
```

<!-- /tabs -->

### GET /api/collections

Takes `page`, `perPage`, `sort`, `filter` and `fields`, as a [record list](records.md#list-and-search-records) does.

### GET /api/collections/{collection}

`{collection}` is the name or the id.

## Create a collection

<!-- tabs -->

```js
await sb.collections.create({
  name: "tasks",
  type: "base",
  listRule: '@request.auth.id != "" && owner = @request.auth.id',
  viewRule: '@request.auth.id != "" && owner = @request.auth.id',
  createRule: '@request.auth.id != "" && owner = @request.auth.id',
  updateRule: '@request.auth.id != "" && owner = @request.auth.id',
  deleteRule: '@request.auth.id != "" && owner = @request.auth.id',
  fields: [
    { name: "title", type: "text", required: true },
    { name: "done", type: "bool" },
    { name: "owner", type: "relation", collectionId: (await sb.collections.getOne("users")).id, maxSelect: 1 },
    { name: "created", type: "autodate", onCreate: true },
  ],
});
```

```py
owns = '@request.auth.id != "" && owner = @request.auth.id'
users = sb.collections.get_one("users")

sb.collections.create(
    {
        "name": "tasks",
        "type": "base",
        "listRule": owns,
        "viewRule": owns,
        "createRule": owns,
        "updateRule": owns,
        "deleteRule": owns,
        "fields": [
            {"name": "title", "type": "text", "required": True},
            {"name": "done", "type": "bool"},
            {"name": "owner", "type": "relation", "collectionId": users["id"], "maxSelect": 1},
            {"name": "created", "type": "autodate", "onCreate": True},
        ],
    }
)
```

```sh
curl http://localhost:8090/api/collections \
  -H "Authorization: $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name": "tasks", "type": "base", "fields": [{"name": "title", "type": "text", "required": true}, {"name": "done", "type": "bool"}]}'
```

<!-- /tabs -->

### POST /api/collections

| Body parameter | Type | Description |
|---|---|---|
| `name` | string | Letters, digits and `_`; unique. |
| `type` | string | `base`, `auth` (has accounts) or `view` (a read-only SQL query). |
| `fields` | array | The [fields](#field-types). `id` is added for you. |
| `listRule`, `viewRule`, `createRule`, `updateRule`, `deleteRule` | string or null | The [API rules](filtering.md#api-rules). Left out: superusers only. |
| `indexes` | array | `CREATE INDEX` statements. See [indexes](fields.md#indexes). |

<!-- tabs -->

```json 200
{
  "id": "pbc_6pndxu29bj",
  "name": "tasks",
  "type": "base",
  "system": false,
  "fields": [
    { "id": "text3208210256", "name": "id", "type": "text", "primaryKey": true },
    { "id": "textqnz61j9vv7", "name": "title", "type": "text", "required": true },
    { "id": "booleae164c9nz", "name": "done", "type": "bool" }
  ],
  "indexes": [],
  "listRule": null,
  "viewRule": null,
  "createRule": null,
  "updateRule": null,
  "deleteRule": null
}
```

```json 400
{
  "status": 400,
  "message": "Failed to create collection.",
  "data": {
    "name": { "code": "validation_invalid", "message": "The collection name must be unique (case insensitive)." }
  }
}
```

<!-- /tabs -->

### GET /api/collections/meta/scaffolds

The defaults of each collection type, to start a definition from (`sb.collections.getScaffolds()`).

### GET /api/collections/meta/oauth2-providers

The OAuth2 providers you can turn on. slonbase only.

## Field types

`text`, `editor`, `number`, `bool`, `email`, `url`, `date`, `autodate`, `select`, `relation`,
`file`, `json`, `geoPoint`, `geography` and `vector`. Their options and how each is stored are in
[fields, views and indexes](fields.md).

## Update a collection

Send the parts that change. **A field left out of `fields` is removed with its data**, so start
from the collection as it is.

<!-- tabs -->

```js
const posts = await sb.collections.getOne("posts");
await sb.collections.update("posts", {
  fields: [...posts.fields, { name: "summary", type: "text" }],
});
```

```py
posts = sb.collections.get_one("posts")
sb.collections.update(
    "posts", {"fields": [*posts["fields"], {"name": "summary", "type": "text"}]}
)
```

```sh
curl -X PATCH http://localhost:8090/api/collections/posts \
  -H "Authorization: $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"listRule": "status = \"live\""}'
```

<!-- /tabs -->

### PATCH /api/collections/{collection}

A field keeps its data when it keeps its `id`, so you can rename it safely.

## Empty or delete a collection

<!-- tabs -->

```js
await sb.collections.create({ name: "scratch", type: "base" });
await sb.collections.truncate("scratch"); // every record
await sb.collections.delete("scratch"); // the collection itself
```

```py
sb.collections.create({"name": "scratch", "type": "base"})
sb.collections.truncate("scratch")  # every record
sb.collections.delete("scratch")  # the collection itself
```

<!-- /tabs -->

### DELETE /api/collections/{collection}/truncate

Deletes every record. Answers `204`. System collections are refused. Where a delete hook is
registered or a relation refers to the collection, it runs record by record and needs free disk
in the backups directory of about the size of the records the after-success hooks receive.

### DELETE /api/collections/{collection}

Deletes the collection, its records and files. Answers `204`; `400` while another collection has
a relation to it.

## Move collections between servers

Export the definitions from one server and import them into another, in one transaction. Here `sb`
is signed in to the first, and a second client to the one they move to.

<!-- tabs -->

```js
const all = await sb.collections.getFullList();

const target = new Slonbase("https://new.example.com");
await target.collection("_superusers").authWithPassword("admin@example.com", "admin-password-1");
await target.collections.import(all, false); // true also deletes collections that aren't in the list
```

```py
everything = sb.collections.get_full_list()

target = Slonbase("https://new.example.com")
target.collection("_superusers").auth_with_password("admin@example.com", "admin-password-1")
# delete_missing=True also deletes collections that aren't in the list
target.collections.import_collections(everything, delete_missing=False)
```

<!-- /tabs -->

### PUT /api/collections/import

| Body parameter | Type | Description |
|---|---|---|
| `collections` | array | Collection definitions. |
| `deleteMissing` | boolean | Delete collections and fields that aren't listed. |

It is one transaction, and each definition needs the role that changing its collection directly
would.

For schema changes you want in version control, use [migrations](../migrations.md).
