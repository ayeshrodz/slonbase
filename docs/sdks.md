# SDKs

slonbase has its own client libraries for JavaScript and Python. Both speak the same HTTP API
that this reference describes, so anything an SDK does you can also do with a plain request.

| | [JavaScript and TypeScript](sdks/javascript.md) | [Python](sdks/python.md) |
|---|---|---|
| Install | `npm install slonbase` | `pip install slonbase` |
| Runs on | browsers, Node 22.12 or later, Bun, Deno | Python 3.10 or later |
| Records, batch, upsert | yes | yes |
| Every record, one after another | `iterate()` | `iterate()` |
| Search, nearest, totals, history | yes | yes |
| Sign-in: password, one-time password, OAuth2 code | yes | yes |
| OAuth2 in one call | a popup window, in browsers | the web browser, for desktop and command line apps |
| Realtime | callbacks | loops over events, blocking or asyncio |
| Types of your collections | `npx slonbase types` | no |
| Server management (projects, team, automations) | `slonbase/admin` | `sb.admin` |
| Source and changelog | [js-sdk](https://github.com/slonbase/js-sdk) | [python-sdk](https://github.com/slonbase/python-sdk) |

These pages describe version 0.4.0 of the JavaScript package and 0.3.0 of the Python one. Upgrade
from earlier versions: these two fix security problems. Use them with slonbase 2.8.4 or later, as
on an older server a filter doesn't find a value that has a backslash. Before 1.0, a minor version
of an SDK can change its methods: read its changelog before you upgrade.

## The same call in three ways

<!-- tabs -->

```js
const page = await sb.collection("posts").getList(1, 20, { sort: "-created" });
```

```py
page = sb.collection("posts").get_list(1, 20, sort="-created")
```

```sh
curl "http://localhost:8090/api/collections/posts/records?page=1&perPage=20&sort=-created"
```

<!-- /tabs -->

The Python methods have the JavaScript names written as Python does: `getFirstListItem` is
`get_first_list_item`, and options such as `expand` are keyword arguments.

## Other clients

PocketBase's [JavaScript SDK](https://ganigeorgiev.com/pocketbase/js-sdk) works with slonbase and
is [tested](../compat/) against it in CI. Its
[Dart SDK](https://ganigeorgiev.com/pocketbase/dart-sdk), for Flutter, is expected to work but
isn't tested. They don't have the methods for what slonbase adds, such as search and history.

From any other language, use an HTTP client: start with the [API overview](api.md).
