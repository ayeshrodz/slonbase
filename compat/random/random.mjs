// Random input against a running server: nothing it answers may be a server error.
//
//   node random.mjs <url>      RANDOM_REQUESTS (20000) requests from RANDOM_SEED (1)
//
// The server needs the superuser COMPAT_EMAIL / COMPAT_PASSWORD, --sql-console (for views) and an
// empty database. See run.sh.
import * as g from "./grammar.mjs";

const base = process.argv[2];
const requests = Number(process.env.RANDOM_REQUESTS || 20000);
const seed = Number(process.env.RANDOM_SEED || 1);
const EMAIL = process.env.COMPAT_EMAIL || "admin@example.com";
const PASSWORD = process.env.COMPAT_PASSWORD || "admin-password-1";
const r = g.random(seed);

const failures = [];
const statuses = {};
const tokens = { guest: undefined };

async function send(who, method, path, body) {
  const headers = { "content-type": "application/json" };
  if (tokens[who]) headers.authorization = tokens[who];
  let status, json;
  try {
    const res = await fetch(base + path, { method, headers, body: body && JSON.stringify(body) });
    status = res.status;
    const text = await res.text();
    try { json = JSON.parse(text); } catch { json = text; }
  } catch (err) {
    // (a server that is gone fails everything from here on)
    console.error(`no answer to ${method} ${path}: ${err.cause?.message ?? err.message}`);
    process.exit(1);
  }
  statuses[status] = (statuses[status] || 0) + 1;
  // (a statement stopped for taking too long is the server's limit at work)
  const slow = status === 503 && /took too long|timed? ?out/i.test(json?.message ?? "");
  if (status >= 500 && !slow) failures.push({ status, who, method, path, body });
  return { status, json };
}

/** A request of the set-up, which must succeed. */
async function must(method, path, body) {
  const res = await send("superuser", method, path, body);
  if (res.status >= 300) throw new Error(`${method} ${path}: ${res.status} ${JSON.stringify(res.json)}`);
  return res.json;
}

const signIn = async (collection, identity, password) =>
  (await must("POST", `/api/collections/${collection}/auth-with-password`, { identity, password })).token;

const records = "/api/collections/things/records";
const anyone = () => r.pick(["guest", "user", "superuser"]);
const list = (collection, query) => `/api/collections/${collection}/records?${new URLSearchParams(query)}`;

// ---------------------------------------------------------------------------
// set-up

tokens.superuser = await signIn("_superusers", EMAIL, PASSWORD);
await must("PATCH", "/api/settings", { batch: { enabled: true, maxRequests: 50 }, rateLimits: { enabled: false } });
await must("POST", "/api/collections", { name: "members", type: "auth" });
await must("POST", "/api/collections/members/records", { email: "member@example.com", password: PASSWORD, passwordConfirm: PASSWORD });
tokens.user = await signIn("members", "member@example.com", PASSWORD);
const others = await must("POST", "/api/collections", g.others());
await must("POST", "/api/collections", g.things(others.id));
for (const view of g.views()) await must("POST", "/api/collections", view);

// a filter that is accepted while there is nothing to filter must not fail on what is stored
const early = [];
for (let i = 0; i < requests / 20; i++) {
  const who = anyone();
  const path = list("things", { filter: g.filter(r) });
  if ((await send(who, "GET", path)).status === 200) early.push({ who, path });
}

const ids = [];
for (let i = 0; i < 4; i++) {
  ids.push((await must("POST", "/api/collections/others/records", { title: `t${i}`, n: i, tags: i % 2 ? ["a"] : [] })).id);
}
const written = [];
const create = async (who, body) => {
  const res = await send(who, "POST", records, body);
  if (res.status === 200) written.push(res.json.id);
  return res;
};
for (let i = 0; i < 300; i++) await create("superuser", g.tiny(i));
for (let i = 0; i < 500; i++) await create(anyone(), g.body(r, ids));
// (a failure is counted and the run goes on)
await create("superuser", { text: "after the tiny points", spot: { lon: 10, lat: 20 } });

for (const { who, path } of early) {
  const res = await send(who, "GET", path);
  if (res.status !== 200) failures.push({ status: res.status, who, method: "GET (accepted before there were records)", path });
}

// ---------------------------------------------------------------------------
// random requests

const read = async () => {
  const query = { filter: g.filter(r) };
  if (r.chance(0.3)) query.sort = g.sort(r);
  if (r.chance(0.15)) query.expand = g.expand(r);
  if (r.chance(0.1)) query.fields = r.pick(["*", "id", "expand.rel.*", "text:excerpt(5)", "doc.a", "*:excerpt(3)"]);
  if (r.chance(0.05)) query[r.pick(["page", "perPage"])] = r.pick(["0", "-1", "99999999999999999999", "x"]);
  if (r.chance(0.08)) query.cursor = "";
  const collection = r.chance(0.85) ? "things" : r.pick(["seen", "kept"]);
  if (r.chance(0.05)) return send(anyone(), "POST", `/api/collections/${collection}/query`, query);
  if (r.chance(0.08)) {
    const q = { aggregate: r.pick(["count()", "sum(num)", "max(day)", "avg(rel.n)", "min(text)"]), filter: query.filter };
    if (r.chance(0.5)) q.groupBy = r.pick(["one", "flag", "rel", "day", "doc.a", "spot"]);
    return send(anyone(), "GET", `/api/collections/${collection}/aggregate?${new URLSearchParams(q)}`);
  }
  const who = anyone();
  const res = await send(who, "GET", list(collection, query));
  if (res.status === 200 && res.json.cursor) await send(who, "GET", list(collection, { ...query, cursor: res.json.cursor }));
};

const write = async () => {
  const who = anyone();
  const body = g.body(r, ids);
  const id = written.length ? r.pick(written) : "missingrecordid1";
  const p = r.next();
  if (p < 0.4) return create(who, body);
  if (p < 0.65) return send(who, "PATCH", `${records}/${id}`, body);
  if (p < 0.72) return send(who, "DELETE", `${records}/${id}`);
  if (p < 0.82) return send(who, "PUT", records, { ...body, id });
  const requests = [
    { method: "POST", url: records, body },
    { method: "PATCH", url: `${records}/${id}`, body: g.body(r, ids) },
  ];
  return send(who, "POST", "/api/batch", { requests });
};

/** A random API rule, then requests it has to decide. */
const rules = async () => {
  const rule = g.filter(r);
  const name = r.pick(["listRule", "viewRule", "createRule", "updateRule", "deleteRule"]);
  const set = await send("superuser", "PATCH", "/api/collections/things", { [name]: rule });
  if (set.status !== 200) return;
  for (let i = 0; i < 4; i++) await (r.chance(0.5) ? read() : write());
  if (written.length) await send(anyone(), "GET", `${records}/${r.pick(written)}`);
  await must("PATCH", "/api/collections/things", { [name]: "" });
};

for (let i = 0; i < requests; i++) {
  const p = r.next();
  await (p < 0.72 ? read() : p < 0.97 ? write() : rules());
}

// ---------------------------------------------------------------------------
// what was stored survives a change of types, a refresh, and a backup and restore

for (const [name, type] of [["text", "number"], ["num", "text"], ["day", "text"], ["doc", "text"]]) {
  const current = await must("GET", "/api/collections/things");
  const fields = current.fields.map((f) => (f.name === name ? { name, type, id: f.id } : f));
  // (a refusal is an answer; a failure is counted by `send`)
  await send("superuser", "PATCH", "/api/collections/things", { fields, indexes: [] });
  for (let i = 0; i < 50; i++) await read();
}
await send("superuser", "POST", "/api/collections/kept/refresh");

await must("POST", "/api/backups", { name: "random.zip" });
await must("POST", "/api/backups/random.zip/restore");
let back = false;
for (let i = 0; i < 600 && !back; i++) {
  await new Promise((done) => setTimeout(done, 500));
  const res = await fetch(`${base}/api/collections/things/records?perPage=1`).catch(() => null);
  back = res?.status === 200;
}
if (!back) failures.push({ status: "not back", method: "restore", path: "random.zip" });
tokens.superuser = await signIn("_superusers", EMAIL, PASSWORD);
await create("superuser", { text: "after the restore", spot: { lon: 1, lat: 1 } });

console.log(`seed ${seed}: ${Object.entries(statuses).map(([s, n]) => `${n} × ${s}`).join(", ")}`);
for (const f of failures.slice(0, 30)) console.log(`FAIL ${f.status} ${f.who ?? ""} ${f.method} ${decodeURIComponent(f.path.replace(/\+/g, " ")).slice(0, 300)} ${f.body ? JSON.stringify(f.body).slice(0, 200) : ""}`);
console.log(failures.length ? `${failures.length} failed (RANDOM_SEED=${seed} replays them)` : "ok");
process.exit(failures.length ? 1 : 0);
