# Files

A `file` field stores uploads with a record. You upload them with the record, and download them
from a URL built from the record and the file's name. The examples use the `cover` field of
`posts`.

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

![A file is uploaded with its record and served by address; a protected file needs a short-lived file token](../assets/diagrams/files-light.svg)

## Upload

Send the record as `multipart/form-data` when you [create](records.md#create-a-record) or
[update](records.md#update-a-record) it. The SDKs do this when a value is a file: a `File` or
`Blob` in JavaScript; a `Path`, an open file or a `FileUpload` in Python.

<!-- tabs -->

```js
// in a browser: const file = document.querySelector("input[type=file]").files[0];
const file = new File(["..."], "cover.png");

const post = await sb.collection("posts").update("post00000000001", { cover: file });
console.log(post.cover); // the stored name, such as "cover_b8k2m1x9qz.png"
```

```py
from slonbase import FileUpload

# from disk: file = Path("cover.png")
file = FileUpload("cover.png", b"...")

post = sb.collection("posts").update("post00000000001", {"cover": file})
print(post.cover)  # the stored name, such as "cover_b8k2m1x9qz.png"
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

A list of names keeps those files in the order sent, and an empty value removes all. A name that isn't one of the record's files is refused with `validation_invalid_file`, and nothing changes. Other fields are sent as form values, or as JSON in `@jsonPayload`.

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

```py
from slonbase import FileUpload

sb.collection("posts").update("post00000000001", {"cover": FileUpload("cover.png", b"...")})
post = sb.collection("posts").get_one("post00000000001")

url = sb.files.get_url(post, post.cover)
thumb = sb.files.get_url(post, post.cover, thumb="100x100")
download = sb.files.get_url(post, post.cover, download=True)
print(url)

content = sb.files.download(post, post.cover)  # the file itself, as bytes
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
| `100x100f` | fits inside the box, no crop, never enlarged |
| `0x300`, `300x0` | one side fixed, proportions kept |

For a client app:

- **Declare the sizes you use.** A size is served only when it is `100x100` or one of the file
  field's `thumbs` (Data → the collection → Schema), so that nobody can make a thumbnail of every
  size. For any other size the answer is `200` with the **original** file, as PocketBase's is, and
  the header `X-Thumb-Error` says why (for example `the size "64x64" is not one of this field's
  thumbs (100x100, 300x200)`). Check for the header when a thumbnail looks too large; scripts of another origin may read it.
  With `s3.presignedDownloads` on, the answer is a redirect to the bucket and the header is on
  that redirect only: a browser follows the redirect without showing its headers to a script
  (`fetch` with `redirect: "manual"` gives an opaque response). Read it with a client that
  doesn't follow redirects (`curl -i`), or leave the setting off when a page's script needs it.
- **Limits:** at most 4000 pixels a side, and an image of more than 100 MiB is served as it is
  (`X-Thumb-Error` says it is too large to be resized).
- **What comes out:** a JPEG stays a JPEG, a GIF a (still) GIF, a PNG a PNG, and a WebP a JPEG,
  or a PNG when it has transparency. A photograph is turned as its metadata says, so a picture
  taken with a phone held upright is upright. A file that isn't one of those types (an HEIC photo
  from an iPhone, an SVG, a PDF) is served as it is, with `X-Thumb-Error` saying so; resize it
  before the upload, or store a JPEG next to it.
- **The first request makes the thumbnail**, in a few tens of milliseconds for a photo of a few
  megapixels and about half a second for one of 48; later requests read it from storage. Requests
  for the same new thumbnail wait for one to be made. A few thumbnails are made at the same time
  (by the number of CPUs), so a page that asks for hundreds new ones at once is answered as they
  are made.
- **Protected files** are served when the view rule of the record holds for the download: for
  the account of the file token (`?token=`), and the request's `@request.query.*` and
  `@request.headers.*`.
- **Caching:** public files and their thumbnails are served with `Cache-Control: max-age=2592000,
  stale-while-revalidate=86400` (protected ones with `private, no-store`), `Access-Control-Allow-Origin`
  and `Cross-Origin-Resource-Policy: cross-origin`, so an app on another origin can show them, also
  from a page that isolates itself. A file's name changes with its content, so a cached copy
  of the file is never stale. A thumbnail keeps its URL when *Clear thumbnails* makes it again,
  so a cached one can show the previous image for up to 30 days.
- A thumbnail is deleted with its file. To make them again (after changing how they are made), use
  Settings → Storage → *Clear thumbnails*; they are generated again as they are asked for.

## Protected files

Mark a file field as `protected` and its files are served only to people who may view the
record. Since an `<img>` can't send your sign-in token, ask for a short-lived file token and put
it in the URL.

<!-- tabs -->

```js
await sb.collection("posts").update("post00000000001", { cover: new File(["..."], "cover.png") });
const token = await sb.files.getToken();
const post = await sb.collection("posts").getOne("post00000000001");
const url = sb.files.getURL(post, post.cover, { token });
```

```py
from slonbase import FileUpload

sb.collection("posts").update("post00000000001", {"cover": FileUpload("cover.png", b"...")})
token = sb.files.get_token()
post = sb.collection("posts").get_one("post00000000001")
url = sb.files.get_url(post, post.cover, token=token)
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
files, and removing a file field from a collection deletes that field's files.

<!-- tabs -->

```js
await sb.collection("posts").update("post00000000001", { cover: null });
```

```py
sb.collection("posts").update("post00000000001", {"cover": None})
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

