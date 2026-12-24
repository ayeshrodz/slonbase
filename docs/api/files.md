# Files

A `file` field stores uploads with a record. You upload them with the record, and download them
from a URL built from the record and the file's name. The examples use the `cover` field of
`posts`.

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://localhost:8090");
await sb.collection("users").authWithPassword("ann@example.com", "secret123");
```

## Upload

Send the record as `multipart/form-data` when you [create](records.md#create-a-record) or
[update](records.md#update-a-record) it. The SDK does this when a value is a `File` or `Blob`.

<!-- tabs -->

```js
// in a browser: const file = document.querySelector("input[type=file]").files[0];
const file = new File(["..."], "cover.png");

const post = await sb.collection("posts").update("post00000000001", { cover: file });
console.log(post.cover); // the stored name, such as "cover_b8k2m1x9qz.png"
```

```sh
curl -X PATCH http://localhost:8090/api/collections/posts/records/post00000000001 \
  -H "Authorization: $TOKEN" \
  -F "cover=@cover.png"
```

<!-- /tabs -->

Each upload is stored under a new name, made of the original one and a random ending, so a
file's URL never shows old content.

A field that holds several files takes more forms:

| Key | What it does |
|---|---|
| `photos` | Replaces the files. Names of files to keep can be mixed with new ones. |
| `photos+` | Adds to the files. |
| `+photos` | Adds in front. |
| `photos-` | Removes the named files. |

The field's options limit what is accepted: `maxSize` (5 MiB by default), `maxSelect` and
`mimeTypes`. The type is read from the file's content, not its name. A refused file answers
`400` with the reason under the field's name.

## Show and download

<!-- tabs -->

```js
await sb.collection("posts").update("post00000000001", { cover: new File(["..."], "cover.png") });
const post = await sb.collection("posts").getOne("post00000000001");

const url = sb.files.getURL(post, post.cover);
const thumb = sb.files.getURL(post, post.cover, { thumb: "100x100" });
const download = sb.files.getURL(post, post.cover, { download: true });
console.log(url);
```

```sh
curl -X PATCH http://localhost:8090/api/collections/posts/records/post00000000001 \
  -H "Authorization: $TOKEN" -F "cover=@cover.png" -o post.json
name=$(sed 's/.*"cover":"\([^"]*\)".*/\1/' post.json)
curl "http://localhost:8090/api/files/posts/post00000000001/$name" -o downloaded.png
```

<!-- /tabs -->

In a web page, use the URL as it is: `<img src={url}>`.

### GET /api/files/{collection}/{record}/{filename}

| Path parameter | Type | Description |
|---|---|---|
| `collection` | string | The collection's name or id. |
| `record` | string | The record's id. |
| `filename` | string | The name stored in the record's file field. |

| Query parameter | Type | Description |
|---|---|---|
| `thumb` | string | A resized copy of an image, such as `100x100`. |
| `download` | boolean | `1` makes a browser save the file instead of showing it. |
| `token` | string | A file token, for [protected files](#protected-files). |

It answers with the file, and serves byte ranges (`Range`), so audio and video can be played
while they load.

## Thumbnails

`thumb=WxH` asks for a smaller copy of a PNG, JPEG, GIF or WebP image. It is made on the first
request and kept.

| `thumb` | Result |
|---|---|
| `100x100` | fills the box and crops the middle |
| `100x100t`, `100x100b` | crops keeping the top, or the bottom |
| `100x100f` | fits inside the box, no crop |
| `0x300`, `300x0` | one side fixed, proportions kept |

Only `100x100` and the sizes listed in the field's `thumbs` option are made. **Any other size
returns the original file**, with the reason in the `X-Thumb-Error` header, so declare the
sizes your app uses. More in [thumbnails](../api.md#thumbnails).

## Protected files

Mark a file field as `protected` and its files are served only to people who may view the
record. Since an `<img>` can't send your sign-in token, ask for a short-lived file token and put
it in the URL.

<!-- tabs -->

```js
const token = await sb.files.getToken();
const post = await sb.collection("posts").getOne("post00000000001");
const url = sb.files.getURL(post, "cover.png", { token });
```

```sh
curl -X POST http://localhost:8090/api/files/token \
  -H "Authorization: $TOKEN"
```

<!-- /tabs -->

### POST /api/files/token

Needs a signed-in user.

<!-- tabs -->

```json 200
{ "token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9..." }
```

<!-- /tabs -->

Ask for a new token when you render a page, not once for the whole session: it lasts 3 minutes
unless the collection says otherwise.

## Delete

Set the field to an empty value, or remove names with `field-`. Deleting a record deletes its
files.

<!-- tabs -->

```js
await sb.collection("posts").update("post00000000001", { cover: null });
```

```sh
curl -X PATCH http://localhost:8090/api/collections/posts/records/post00000000001 \
  -H "Authorization: $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"cover": ""}'
```

<!-- /tabs -->

## Where files are kept

On the server's disk, or in an S3-compatible bucket: see
[file storage](../configuration.md#file-storage-in-s3).
