# Quickstart: a self-hosted backend in five minutes

This takes a bare Linux server to a running backend with an API, sign-in, realtime and files, on
your own PostgreSQL. You need a Debian, Ubuntu, Fedora, RHEL, Rocky or Alma server (amd64 or
arm64) and `sudo`. The same command works on a Mac with Apple silicon and Homebrew
([experimental](installation.md#macos), for development). For Docker, see
[installation](installation.md#docker-compose); for development on a Windows machine, the experimental
[Windows](installation.md#windows) archive.

![Your app calls slonbase over HTTP; slonbase checks the API rules and keeps the data in PostgreSQL and the files on disk or S3](assets/diagrams/how-it-works-light.svg)

## 1. Install

```sh
curl -fsSL https://slonbase.com/install.sh | sudo sh
```

It installs PostgreSQL if the machine has none, creates a role and a database for slonbase,
installs slonbase and creates your first superuser. On a new install it first asks a few
questions: Enter takes the recommended answer. See [installation](installation.md) for every step by hand.

The server listens on `127.0.0.1:8090`. From your computer, open a tunnel and then
<http://127.0.0.1:8090/_/>:

```sh
ssh -L 8090:127.0.0.1:8090 you@your-server
```

## 2. Create a collection

Sign in to the dashboard, choose **New collection**, name it `posts` and add the fields `title`
(text) and `published` (bool). Under **API rules**, make the list and view rules public (empty) for
this tryout.

![A collection's fields in the dashboard](assets/screenshots/schema-light.png)

![A collection's API rules in the dashboard](assets/screenshots/rules-light.png)

## 3. Call the API

```sh
curl -s http://127.0.0.1:8090/api/health
curl -s http://127.0.0.1:8090/api/collections/posts/records
```

Creating records needs a token. Sign in as the superuser and send it:

<!-- tabs -->

```sh
TOKEN=$(curl -s -X POST http://127.0.0.1:8090/api/collections/_superusers/auth-with-password \
  -H 'content-type: application/json' \
  -d '{"identity":"you@example.com","password":"your password"}' | jq -r .token)

curl -s -X POST http://127.0.0.1:8090/api/collections/posts/records \
  -H "authorization: $TOKEN" -H 'content-type: application/json' \
  -d '{"title":"Hello, slonbase","published":true}'
```

```js
const base = "http://127.0.0.1:8090";
const post = (path, body, headers = {}) =>
  fetch(base + path, { method: "POST", headers: { "content-type": "application/json", ...headers }, body: JSON.stringify(body) })
    .then(async (response) => {
      const data = await response.json();
      if (!response.ok) throw new Error(`${response.status} ${data.message}`);
      return data;
    });

const { token } = await post("/api/collections/_superusers/auth-with-password", {
  identity: "you@example.com",
  password: "your password",
});
const record = await post("/api/collections/posts/records", { title: "Hello, slonbase", published: true }, { authorization: token });
console.log(record);
```

<!-- /tabs -->

## 4. Use an SDK and realtime

Install [slonbase's JavaScript SDK](https://github.com/slonbase/js-sdk) with `npm install slonbase`. It works in browsers,
Node 22.12 and later, Bun and Deno. PocketBase's JavaScript SDK works against slonbase too.
The [SDK pages](sdks.md) cover both of slonbase's clients, Python's included.

Creating a record needs the token of step 3's superuser, so sign in first:

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://127.0.0.1:8090");
await sb.collection("_superusers").authWithPassword("you@example.com", "your password");

// realtime: this runs for every change to posts, from anywhere
await sb.collection("posts").subscribe("*", (e) => console.log(e.action, e.record.title));

await sb.collection("posts").create({ title: "Live", published: true });
const page = await sb.collection("posts").getList(1, 20, { filter: "published = true" });
```

With TypeScript, the npm package can write the types of your collections. Make an API key under
Settings → Team (the role "viewer" is enough), then:

```sh
export SLONBASE_API_KEY=sb_...   # your key
npx slonbase types --url http://127.0.0.1:8090 --out slonbase-types.ts
```

`new Slonbase<Schema>(url)`, with `Schema` imported from that file, then knows every collection's
fields. This is the npm package's command, for apps: the server's own `slonbase types` writes the
types for [hook files](extending.md#types-for-your-editor).

Because every collection is a table, the same data is one SQL query away:

```sh
sudo -u postgres psql slonbase -c 'select id, title from slonbase.posts'
```

## Next

- [Build a REST and realtime API](realtime-api.md) on a table, and change it from SQL.
- Build a complete app: the [web app guide](web-app.md).
- Put a reverse proxy with HTTPS in front: [deployment](deployment.md#reverse-proxy).
- Add users with an auth collection, and rules to match: the [API guide](api.md).
- Run more than one app from the same server: [projects](projects.md).
- Extend it with JavaScript [hooks](extending.md).
