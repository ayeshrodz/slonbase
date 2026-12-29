// What the random run sends: collections of every field type, and filters, sorts and values
// drawn from them. All of it comes from one seeded generator, so a seed replays a run.

export function random(seed) {
  let x = seed % 2147483647 || 1;
  const next = () => ((x = (x * 48271) % 2147483647) / 2147483647);
  const pick = (a) => a[Math.floor(next() * a.length)];
  const some = (a, most) => Array.from({ length: 1 + Math.floor(next() * most) }, () => pick(a));
  return { next, pick, some, chance: (p) => next() < p };
}

const open = { listRule: "", viewRule: "", createRule: "", updateRule: "", deleteRule: "" };

export const others = () => ({
  name: "others",
  type: "base",
  ...open,
  fields: [
    { name: "title", type: "text" },
    { name: "n", type: "number" },
    { name: "tags", type: "select", values: ["a", "b"], maxSelect: 2 },
  ],
});

export const things = (othersId) => ({
  name: "things",
  type: "base",
  ...open,
  fields: [
    { name: "text", type: "text" },
    { name: "num", type: "number" },
    { name: "flag", type: "bool" },
    { name: "mail", type: "email" },
    { name: "link", type: "url" },
    { name: "rich", type: "editor" },
    { name: "day", type: "date" },
    { name: "one", type: "select", values: ["x", "y"], maxSelect: 1 },
    { name: "many", type: "select", values: ["x", "y", "z"], maxSelect: 3 },
    { name: "doc", type: "json" },
    { name: "pic", type: "file", maxSelect: 1 },
    { name: "spot", type: "geoPoint" },
    { name: "rel", type: "relation", collectionId: othersId, maxSelect: 1 },
    { name: "rels", type: "relation", collectionId: othersId, maxSelect: 5 },
    { name: "made", type: "autodate", onCreate: true },
  ],
  indexes: [
    "CREATE INDEX i_text ON things (text)",
    "CREATE INDEX i_nocase ON things (text COLLATE NOCASE)",
    "CREATE INDEX i_num ON things (num, day)",
    "CREATE INDEX i_many ON things USING gin (many)",
    "CREATE INDEX i_doc ON things USING gin (doc)",
    "CREATE INDEX i_spot ON things USING gist (spot)",
  ],
});

/** Views over `things`: one computed on each request, one stored and indexed. */
export const views = () => [
  { name: "seen", type: "view", listRule: "", viewRule: "", viewQuery: "SELECT id, text, num, day, spot FROM things" },
  {
    name: "kept",
    type: "view",
    materialized: true,
    listRule: "",
    viewRule: "",
    viewQuery: "SELECT id, text, num, spot FROM things",
    indexes: ["CREATE INDEX i_kept ON kept USING gist (spot)"],
  },
];

const fields = [
  "id", "collectionName", "text", "num", "flag", "mail", "link", "rich", "day", "one", "many",
  "doc", "doc.a", "doc.a.b", "doc.0", "pic", "spot", "spot.lon", "spot.lat", "rel", "rels", "made",
  "rel.title", "rel.n", "rel.tags", "rels.title", "rels.n", "rel.things_via_rel.num",
  "rels.things_via_rel.rels.n", "@collection.others.title", "@collection.others.tags",
  "@collection.others:alias.n", "@collection.things.rel.n",
];
const modifiers = ["", "", "", "", ":lower", ":length", ":each", ":isset", ":changed"];
const macros = [
  "@now", "@yesterday", "@tomorrow", "@todayStart", "@monthEnd", "@yearStart", "@second",
  "@weekday", "@request.auth.id", "@request.auth.email", "@request.auth.verified",
  "@request.method", "@request.context", "@request.query.x", "@request.headers.host",
  "@request.body.text", "@request.body.num",
];
const strings = [
  "''", "'x'", "'%'", "'_'", "'a\\'b'", '"q"', "'2026-01-01'", "'2026-13-45 99:99'", "'é✓𝄞'",
  "'\u0000'", "'{\"a\":1}'", "'[1]'", "'1e999'", "'1e-999'", "'10\u00a0'", "'+262000-01-01'",
  "'-5000-01-01'", "'0000-01-01'", `'${"z".repeat(3000)}'`, "'x\\\\'", "'$1'", "'?'",
  "'{\"lon\":1e999}'", "'$.a ? (@.datetime() > \"2026-01-01\".datetime())'", "'$[*] ? (@ > 1)'",
];
const numbers = [
  "0", "1", "-1", "1.5", "1e308", "1e-308", "1e999", "99999999999999999999", "-0", "0x1", ".5",
  "1.", "319.69", "144.32", "1e-300", "null", "true", "false",
];
const operators = ["=", "!=", ">", ">=", "<", "<=", "~", "!~", "?=", "?!=", "?>", "?<", "?~", "?!~"];
const formats = ["'%Y'", "'%Y-%m-%d'", "'%s'", "'%J'", "'%q'", "''", "'%%%'", "'%f'"];
const shifts = ["'start of month'", "'+1 day'", "'+999999999 years'", "'unixepoch'", "'bad'"];

function call(r, depth) {
  const arg = () => operand(r, depth + 1);
  return r.pick([
    () => `strftime(${[r.chance(0.7) ? r.pick(formats) : arg(), arg(), ...(r.chance(0.3) ? [r.pick(shifts)] : [])].join(",")})`,
    () => `geoDistance(spot.lon, spot.lat, ${r.pick(numbers)}, ${r.pick(numbers)})`,
    () => `geoDistance(${arg()}, ${arg()}, ${arg()}, ${arg()})`,
    () => `jsonContains(${r.pick(["doc", "many", "doc.a"])}, ${r.pick(strings)})`,
    () => `jsonPath(doc, ${r.pick(strings)})`,
    () => `jsonType(${r.pick(["doc", "doc.a", "text"])})`,
    () => `fts(${r.pick(["'text'", "'text,rich'"])}, ${r.pick(strings)})`,
  ])();
}

function operand(r, depth = 0) {
  const p = r.next();
  if (p < 0.46) return r.pick(fields) + r.pick(modifiers);
  if (p < 0.56) return r.pick(macros);
  if (p < 0.72) return r.pick(strings);
  if (p < 0.86) return r.pick(numbers);
  return depth < 2 ? call(r, depth) : r.pick(fields);
}

function expression(r, depth) {
  const p = r.next();
  if (depth < 3 && p < 0.1) return `(${expression(r, depth + 1)})`;
  if (depth < 3 && p < 0.28) return expression(r, depth + 1) + r.pick([" && ", " || "]) + expression(r, depth + 1);
  return `${operand(r)} ${r.pick(operators)} ${operand(r)}`;
}

/** A filter, now and then broken on purpose. */
export function filter(r) {
  const s = expression(r, 0);
  if (!r.chance(0.06)) return s;
  const at = Math.floor(r.next() * s.length);
  return s.slice(0, at) + r.pick(["(", ")", "'", "&&", "\\", "//", "\n", ".", ":", "@", "?"]) + s.slice(at);
}

export const sort = (r) =>
  r.some([...fields, "@random", "@rowid", "@rank", "nope"], 2)
    .map((f) => r.pick(["", "-", "+"]) + f)
    .join(",");

export const expand = (r) =>
  r.some(["rel", "rels", "rel.things_via_rel", "rels.things_via_rels.rel", "things_via_rel", "nope", "doc"], 2).join(",");

const values = [
  null, true, false, 0, -1, 1.5, 1e308, -1e308, 1e-300, 9007199254740993, "", " ", "x", "y",
  "nope", "0", "1e999", "1e-999", "10 ", "NaN", "Infinity", "2026-01-01", "0000-01-01 00:00:00",
  "99999-01-01", "-4713-01-01", "10000-01-01T00:00:00+14:00", "2027-01-01T00:00:00+01:00", "\u0000",
  "\ud800", "é✓𝄞", "%_\\", "z".repeat(6000), "a@b.co", "http://x", "[1", [], {}, ["x", "x"],
  ["x", "y", "z", "x"], [null], { lon: 0, lat: 0 }, { lon: 1e-300, lat: 1e-300 },
  { lon: 319.69, lat: 144.32 }, { lon: 1e308, lat: -1e308 }, { lon: "1", lat: null },
  { a: { b: "1e999" } }, { until: "2027-01-01T00:00:00+01:00" },
];
const names = [
  "text", "num", "flag", "mail", "link", "rich", "day", "one", "many", "doc", "pic", "spot", "rel",
  "rels", "made", "nope", "num+", "num-", "many+", "many-", "+many", "rels+", "rels-", "expand",
];

/** A record body: a few fields with awkward values, `ids` being records of `others`. */
export function body(r, ids) {
  const out = {};
  for (const name of r.some(names, 4)) out[name] = r.pick([...values, ids[0], [ids[0], ids[0]]]);
  return out;
}

/** A record body that is accepted. */
export const plain = (r, ids) => ({
  text: r.pick(["a", "b", "é✓𝄞"]),
  num: Math.floor(r.next() * 100),
  day: r.pick(["2026-01-01", "2027-06-30 12:00:00.000Z", ""]),
  doc: { a: { b: r.pick([1, "1e999"]) } },
  rel: r.pick(ids),
  spot: { lon: r.next() * 180, lat: r.next() * 90 },
});

/** Many points too close to 0 to measure, which a map index once couldn't hold. */
export const tiny = (i) => ({ text: `tiny ${i}`, num: i, spot: { lon: (i + 1) * 1e-300, lat: (i + 1) * 1e-300 } });
