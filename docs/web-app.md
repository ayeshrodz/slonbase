# Build a web app: tasks with sign-in, files and live updates

A complete app in three files and no build step. Each user signs up, keeps a task list only they
can see, attaches files to tasks, and sees changes from their other windows at once.

![The finished app: a task list with a finished task, an attachment and delete buttons](assets/guides/web-app-tasks.png)

![Your app calls slonbase over HTTP; slonbase checks the API rules and keeps the data in PostgreSQL and the files on disk or S3](assets/diagrams/how-it-works-light.svg)

You need a running slonbase with its superuser ([quickstart](quickstart.md)), at
`http://127.0.0.1:8090`, and Node 22.12 or later for the setup script.

## 1. Make the collections

A new installation has no users yet. This script makes the two collections the app needs: `users`,
who sign in, and `tasks`, which belong to them.

```sh
mkdir tasks-app && cd tasks-app
npm install slonbase
```

Save this as `setup.mjs`:

```js
import Slonbase from "slonbase";

const sb = new Slonbase("http://127.0.0.1:8090");
await sb.collection("_superusers").authWithPassword(process.env.ADMIN_EMAIL, process.env.ADMIN_PASSWORD);

// the people who sign in: anyone may register, and each sees only their own account
const self = '@request.auth.id != "" && id = @request.auth.id';
const users = await sb.collections.create({
  name: "users",
  type: "auth",
  listRule: self,
  viewRule: self,
  createRule: "",
  updateRule: self,
  deleteRule: self,
});
const signedIn = '@request.auth.id != ""';
const mine = `${signedIn} && owner = @request.auth.id`;

await sb.collections.create({
  name: "tasks",
  type: "base",
  listRule: mine,
  viewRule: mine,
  createRule: `${signedIn} && @request.body.owner = @request.auth.id`,
  // and a task can't be handed to someone else
  updateRule: `${mine} && (@request.body.owner:isset = false || @request.body.owner = @request.auth.id)`,
  deleteRule: mine,
  fields: [
    { name: "title", type: "text", required: true, max: 200 },
    { name: "done", type: "bool" },
    { name: "owner", type: "relation", collectionId: users.id, maxSelect: 1, required: true, cascadeDelete: true },
    { name: "attachment", type: "file", maxSelect: 1, maxSize: 5242880, protected: true },
    { name: "created", type: "autodate", onCreate: true },
  ],
});
console.log("created the users and tasks collections");
```

Run it once, with your superuser's email and password:

```sh
ADMIN_EMAIL=you@example.com ADMIN_PASSWORD='your password' node setup.mjs
```

The rules are the app's security, checked by the server for every request:

| Rule | In words |
|---|---|
| list, view, delete | only the task's owner |
| create | only signed in, and only as yourself |
| update | only the owner, who can't give the task away |

Each starts with `@request.auth.id != ""`, so that a guest matches nothing. The attachment field is
`protected`: its files are served only to someone who may view the task. See
[API rules](api/filtering.md#api-rules) for the language.

![A request passes the collection's API rule before it reaches any record](assets/diagrams/rules-light.svg)

## 2. The page

Save this as `index.html`: a form to sign in, and the list, which stays hidden until then.

```html
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Tasks</title>
  <style>
    body { font: 16px/1.5 system-ui, sans-serif; max-width: 34rem; margin: 3rem auto; padding: 0 1rem; color: #1f2328; }
    input, button { font: inherit; padding: .5rem .7rem; border: 1px solid #c9d1d9; border-radius: 8px; }
    button { background: #4f7a6c; border-color: #4f7a6c; color: white; cursor: pointer; }
    button.quiet { background: none; border-color: #c9d1d9; color: inherit; }
    form { display: flex; flex-wrap: wrap; gap: .5rem; }
    ul { list-style: none; padding: 0; }
    li { display: flex; align-items: center; gap: .7rem; padding: .6rem 0; border-bottom: 1px solid #e1e6eb; }
    li span { flex: 1; }
    li.done span { text-decoration: line-through; color: #59636e; }
    #error { color: #a03c38; }
    [hidden] { display: none !important; }
  </style>
</head>
<body>
  <h1>Tasks</h1>
  <p id="error" role="alert"></p>

  <form id="sign-in">
    <input name="email" type="email" placeholder="Email" aria-label="Email" required>
    <input name="password" type="password" placeholder="Password" aria-label="Password" minlength="8" required>
    <button>Sign in</button>
    <button class="quiet" name="register" value="yes">Create account</button>
  </form>

  <main id="app" hidden>
    <form id="add">
      <input name="title" placeholder="What needs doing?" aria-label="Task" required>
      <input name="attachment" type="file" aria-label="Attachment">
      <button>Add</button>
    </form>
    <ul id="list"></ul>
    <button class="quiet" id="sign-out">Sign out</button>
  </main>

  <script type="module" src="app.js"></script>
</body>
</html>
```

![The sign-in form of the app](assets/guides/web-app-sign-in.png)

## 3. The code

`app.js` imports slonbase's JavaScript SDK straight into the browser, so there is nothing to build:
[jsDelivr](https://www.jsdelivr.com/) serves the npm package, `@0.3.0` pins its version and `+esm`
asks for it as a browser module. With a bundler such as Vite, run `npm install slonbase` and write
`import Slonbase from "slonbase"` instead, which also keeps a third party out of the code that
handles sign-ins. The [JavaScript SDK guide](sdks/javascript.md) lists the calls.

Save this as `app.js`:

```js
import Slonbase from "https://cdn.jsdelivr.net/npm/slonbase@0.3.0/+esm";

const sb = new Slonbase("http://127.0.0.1:8090");
const $ = (selector) => document.querySelector(selector);

// show what the server says, field by field; each new action clears the last message
const clear = () => ($("#error").textContent = "");
function fail(err) {
  const fields = Object.entries(err.fieldErrors ?? {}).map(([name, e]) => `${name}: ${e.message}`);
  $("#error").textContent = [err.message, ...fields].join(" ");
}

// sign in, or create the account first
$("#sign-in").addEventListener("submit", async (event) => {
  event.preventDefault();
  clear();
  const form = new FormData(event.target);
  const email = form.get("email");
  const password = form.get("password");
  const button = event.submitter;
  button.disabled = true; // one attempt at a time
  try {
    if (button.name === "register") {
      await sb.collection("users").create({ email, password, passwordConfirm: password });
    }
    await sb.collection("users").authWithPassword(email, password);
    event.target.reset();
  } catch (err) {
    fail(err);
  } finally {
    button.disabled = false;
  }
});

$("#sign-out").addEventListener("click", () => sb.authStore.clear());

// add a task; a chosen file goes with it
$("#add").addEventListener("submit", async (event) => {
  event.preventDefault();
  clear();
  const form = new FormData(event.target);
  if (!form.get("attachment").size) form.delete("attachment");
  form.set("owner", sb.authStore.record.id);
  const button = event.submitter;
  button.disabled = true; // until it is saved, so that it isn't sent twice
  try {
    await sb.collection("tasks").create(form);
    event.target.reset(); // only once it is saved: a refused task stays to be corrected
  } catch (err) {
    fail(err);
  } finally {
    button.disabled = false;
  }
});

// draw the list: the rules make sure it holds only this user's tasks
let loads = 0;
async function load() {
  const mine = ++loads;
  const tasks = await sb.collection("tasks").getFullList({ sort: "created", requestKey: null });
  const token = await sb.files.getToken({ requestKey: null }); // for the protected attachments
  if (mine !== loads) return;
  $("#list").replaceChildren(...tasks.map((task) => row(task, token)));
}

function row(task, token) {
  const item = document.createElement("li");
  item.classList.toggle("done", task.done);

  const box = document.createElement("input");
  box.type = "checkbox";
  box.checked = task.done;
  box.setAttribute("aria-label", `Done: ${task.title}`);
  box.addEventListener("change", () => {
    clear();
    sb.collection("tasks").update(task.id, { done: box.checked }, { requestKey: null }).catch(fail);
  });

  const title = document.createElement("span");
  title.textContent = task.title;
  item.append(box, title);

  if (task.attachment) {
    const link = document.createElement("a");
    link.href = sb.files.getURL(task, task.attachment, { token });
    link.textContent = "file";
    item.append(link);
  }

  const remove = document.createElement("button");
  remove.className = "quiet";
  remove.textContent = "Delete";
  remove.addEventListener("click", () => {
    clear();
    sb.collection("tasks").delete(task.id, { requestKey: null }).catch(fail);
  });
  item.append(remove);
  return item;
}

// follow the sign-in: show the right screen, and listen for changes while signed in
async function start() {
  const signedIn = sb.authStore.isValid;
  $("#sign-in").hidden = signedIn;
  $("#app").hidden = !signedIn;
  $("#error").textContent = "";
  await sb.collection("tasks").unsubscribe();
  $("#list").replaceChildren();
  if (!signedIn) return;
  await sb.collection("tasks").subscribe("*", () => load().catch(fail));
  await load();
}

sb.realtime.onReconnect = () => sb.authStore.isValid && load().catch(fail);
sb.authStore.onChange(() => start().catch(fail));
start().catch(fail);
```

What to notice:

- **Signing in** returns a token that the SDK keeps in the browser's storage and sends with every
  request, so a reload stays signed in. `sb.authStore.onChange` redraws the screen when it changes.
- **A file** goes with its record: a `FormData` is sent as `multipart/form-data`.
- **`requestKey: null`:** the SDK cancels an earlier request like the one you make, which suits a
  search box. Here each change to a task and each load should finish.
- **Protected files** need a short-lived token in their address, as a link can't send headers.
- **Live updates:** every event loads the list again. That stays correct without tracking which
  records came or went, and `loads` keeps a slow, older load from replacing a newer one.
- **No filter by owner** in the code: the list rule already returns only this user's tasks.

![A change, however it is made, is written to PostgreSQL, which tells every slonbase instance, and each sends it to the subscribers whose rules allow it](assets/diagrams/realtime-light.svg)

## 4. Run it

The app is plain files, so any web server does:

```sh
python3 -m http.server 5173
```

Open <http://127.0.0.1:5173/> and choose **Create account** (a password of at least 8 characters).
Open a second window: it is signed in already, as the browser keeps the sign-in. Change something in
one and the other follows. In a private window, create another account: it sees none of these
tasks.

## Before you publish it

- **HTTPS.** Put slonbase behind a [reverse proxy](deployment.md#reverse-proxy), and change the
  address in `app.js`.
- **Origins.** Any website may call the API by default. To allow only yours, list it in
  `security.allowedOrigins`, one of the [application settings](configuration.md#application-settings).
- **Email.** Set up a mail server in the settings before you rely on verification or password
  reset, and see [sign-in](api/auth.md).
- **Serve your own copy of the SDK** instead of the CDN's, or bundle it with your build.

## When something fails

| What you see | Why |
|---|---|
| `400` with field messages | a value isn't valid: `err.fieldErrors` names each field |
| `400` without them, on create | the create rule refuses it, for example another user's `owner` |
| `404` on a record that exists | the rule hides it from this user |
| `429` | too many failed sign-ins (that email, from your address, waits some minutes), or a rate limit you turned on |
| An attachment link stops working | its token lasts a few minutes: reload the list for a new one |

## Next

- [Records](api/records.md): paging, searching, batches.
- [Sign-in](api/auth.md): OAuth2, one-time passwords, password reset.
- [TypeScript types](quickstart.md#4-use-an-sdk-and-realtime) from your collections.
