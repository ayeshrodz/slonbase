// The data the reference's examples work on, with fixed ids. Made anew before each page.

export const SUPERUSER = { email: "admin@example.com", password: "admin-password-1" };
export const USER = { id: "ann000000000001", email: "ann@example.com", password: "secret123" };
const OTHER = { id: "bob000000000001", email: "bob@example.com", password: "secret123" };
const OWN = "author = @request.auth.id";

export async function api(base, method, path, body, token) {
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = token;
  const res = await fetch(base + path, { method, headers, body: body && JSON.stringify(body) });
  const text = await res.text();
  if (!res.ok) throw new Error(`${method} ${path}: ${res.status} ${text}`);
  return text ? JSON.parse(text) : null;
}

export async function signIn(base, collection, { email, password }) {
  const auth = await api(base, "POST", `/api/collections/${collection}/auth-with-password`, { identity: email, password });
  return auth.token;
}

export async function seed(base) {
  const token = await signIn(base, "_superusers", SUPERUSER);
  const call = (method, path, body) => api(base, method, path, body, token);
  await call("PATCH", "/api/settings", { rateLimits: { enabled: false }, batch: { enabled: true } });
  // what the last page left. A collection another refers to can only go after it, so: in passes
  let mine = (await call("GET", "/api/collections?perPage=200")).items.filter((c) => !c.system);
  while (mine.length) {
    const kept = [];
    for (const c of mine) await call("DELETE", `/api/collections/${c.name}`).catch(() => kept.push(c));
    if (kept.length === mine.length) throw new Error(`can't delete: ${kept.map((c) => c.name)}`);
    mine = kept;
  }
  const autodates = [
    { name: "created", type: "autodate", onCreate: true },
    { name: "updated", type: "autodate", onCreate: true, onUpdate: true },
  ];
  const users = await call("POST", "/api/collections", {
    name: "users",
    type: "auth",
    listRule: "id = @request.auth.id",
    viewRule: "",
    createRule: "",
    updateRule: "id = @request.auth.id",
    deleteRule: "id = @request.auth.id",
    otp: { enabled: true, duration: 180, length: 8 },
    fields: [{ name: "name", type: "text" }, ...autodates],
  });
  await call("POST", "/api/collections", {
    name: "posts",
    type: "base",
    listRule: "",
    viewRule: "",
    createRule: "@request.auth.id != '' && author = @request.auth.id",
    updateRule: OWN,
    deleteRule: OWN,
    history: { rule: OWN, retentionDays: 0 },
    fields: [
      { name: "title", type: "text", required: true, max: 100 },
      { name: "status", type: "select", values: ["draft", "live"], maxSelect: 1 },
      { name: "views", type: "number" },
      { name: "author", type: "relation", collectionId: users.id, maxSelect: 1 },
      { name: "cover", type: "file", maxSelect: 1, maxSize: 5242880 },
      ...autodates,
    ],
  });
  for (const [user, name] of [[USER, "Ann"], [OTHER, "Bob"]]) {
    await call("POST", "/api/collections/users/records", { id: user.id, email: user.email, emailVisibility: true, password: user.password, passwordConfirm: user.password, name });
  }
  for (const [n, title, status, views, author] of [
    [1, "Hello, slonbase", "live", 120, USER],
    [2, "Realtime in five minutes", "live", 45, OTHER],
    [3, "Draft notes", "draft", 0, USER],
    [4, "A post to delete", "draft", 0, USER],
  ]) {
    await call("POST", "/api/collections/posts/records", { id: `post0000000000${n}`, title, status, views, author: author.id });
  }
}
