# Python SDK

The client for Python 3.10 or later, with type hints, in a blocking and an asyncio form. This page
shows the everyday calls; the [API reference](../api.md) explains what each one does on the server.

## Install

```sh
pip install slonbase
```

## Connect and sign in

```py
from slonbase import Slonbase

sb = Slonbase("http://localhost:8090")
sb.collection("users").auth_with_password("ann@example.com", "secret123")

sb.auth_store.record  # who is signed in, or None
sb.auth_store.is_valid
```

`sb.auth_store.clear()` signs out, and `sb.close()` closes the connections; a `with` block does
that for you. A program of your own can use an [API key](../api.md#signing-requests) in place of a
user:

```py
import os

sb = Slonbase("http://localhost:8090")
sb.auth_store.save(os.environ["SLONBASE_API_KEY"])
```

In a web app, make a client for each request or user, so that one's sign-in is never another's.

With asyncio the methods have the same names. Await the ones that send a request, and close the
client with `async with` or `await sb.aclose()`:

```py
import asyncio

from slonbase import AsyncSlonbase


async def main():
    async with AsyncSlonbase("http://localhost:8090") as sb:
        page = await sb.collection("posts").get_list()
        print(page.total_items)


asyncio.run(main())
```

[Sign-in](../api/auth.md) covers registration, one-time passwords and email links.

## Records

```py
posts = sb.collection("posts")

page = posts.get_list(
    1,
    20,
    filter=sb.filter("status = {:status}", status="live"),
    sort="-created",
    expand="author",
)
everything = posts.get_full_list(sort="title")
first = posts.get_first_list_item('title = "Hello"')  # a 404 error when there is none

post = posts.create({"title": "Hello", "status": "draft"})
posts.get_one(post.id, expand="author")
posts.update(post.id, {"status": "live"})
posts.delete(post.id)
```

A record is a `dict` whose fields can also be read as attributes: `post["title"]` or `post.title`.
Put every value that comes from a person through `sb.filter()`, which quotes it. With version 0.2.0
against slonbase 2.8.4, a backslash before another backslash, a quote, `n`, `t` or `r` is read as
an escape, so the filter looks for a different text. A value that ends with a backslash is refused.

Several writes that all apply, or none, once batch requests are turned on in the settings:

```py
batch = sb.create_batch()
batch.collection("posts").create({"title": "One"})
batch.collection("posts").create({"title": "Two"})
batch.send()
```

More in [records](../api/records.md) and [filters and rules](../api/filtering.md).

## Files

Give a `Path` or a `FileUpload` as the value of a file field:

```py
from slonbase import FileUpload

post = sb.collection("posts").create(
    {"title": "With a file", "cover": FileUpload("cover.txt", b"some bytes")}
)

content = sb.files.download(post, post.cover)  # bytes
url = sb.files.get_url(post, post.cover)
```

A protected file needs a short-lived token: `sb.files.get_token()`, passed on as `token=`. See
[files](../api/files.md).

## Realtime

A subscription is a loop over the changes as they happen. The loop holds its thread until you
leave it:

```py
with sb.collection("posts").subscribe(filter='status = "live"') as events:
    for event in events:
        print(event.action, event.record.id)  # create, update or delete
        break
```

With `AsyncSlonbase`, write `async with` and `async for`. A lost connection comes back by itself,
but what happened in between isn't sent again: give `subscribe()` an `on_reconnect` function that
loads your data anew. See [realtime](../api/realtime.md).

## Errors

Every request that fails raises a `SlonbaseError`:

```py
from slonbase import SlonbaseError

try:
    sb.collection("posts").create({})
except SlonbaseError as error:
    print(error.status, error.message)
    print(error.field_errors)  # by field name
```

## Anything else

`send()` calls any endpoint, with the sign-in, and returns the JSON. Use it for your own routes
and for server management, such as the [operations API](../api/operations.md), which needs a superuser
or an API key:

```py
status = sb.send("/api/system/status")
health = sb.send("/api/health", method="GET")
```
