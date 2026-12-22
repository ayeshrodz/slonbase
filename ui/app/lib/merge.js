// Puts the edits of a collection (`mine`, made from `base`) on top of the collection as it is
// stored now (`theirs`), so that saving a page loaded earlier doesn't undo what changed since.

export const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

const isObject = (v) => v !== null && typeof v === "object" && !Array.isArray(v);
const keys = (...objects) => [...new Set(objects.flatMap((o) => Object.keys(o || {})))];
// stamps of the server's own
const STAMPS = ["created", "updated"];

// The merged collection, and:
// - body: what to send, the top-level keys edited here (PATCH replaces each as a whole);
// - theirs: what changed since `base`, for the person to read;
// - conflicts: what both changed, where the edit made here wins.
export function mergeCollection(base, mine, theirs) {
  const conflicts = [];
  const merged = { ...theirs };
  const body = {};
  const changedThere = [];
  for (const key of keys(base, mine, theirs)) {
    if (STAMPS.includes(key)) continue;
    if (!same(base[key], theirs[key])) changedThere.push(key === "fields" ? describeFields(base.fields, theirs.fields) : key);
    if (same(mine[key], base[key])) continue;
    merged[key] = key === "fields" ? mergeFields(base.fields, mine.fields, theirs.fields, conflicts) : merge(base[key], mine[key], theirs[key], key, conflicts);
    body[key] = merged[key];
  }
  return { body, theirs: changedThere, conflicts };
}

function merge(base, mine, theirs, path, conflicts) {
  if (same(mine, base)) return theirs;
  if (same(theirs, base) || same(mine, theirs)) return mine;
  if (isObject(base) && isObject(mine) && isObject(theirs)) {
    const out = {};
    for (const key of keys(theirs, mine)) out[key] = merge(base[key], mine[key], theirs[key], `${path}.${key}`, conflicts);
    return out;
  }
  conflicts.push(path);
  return mine;
}

// Fields are matched by id: those added since stay, those removed since stay removed unless they
// were edited here.
function mergeFields(base, mine, theirs, conflicts) {
  const was = new Map(base.map((f) => [f.id, f]));
  const now = new Map(theirs.map((f) => [f.id, f]));
  const out = [];
  for (const field of mine) {
    const before = field.id ? was.get(field.id) : undefined;
    const current = field.id ? now.get(field.id) : undefined;
    if (before && current) {
      out.push(merge(before, field, current, `field "${field.name}"`, conflicts));
    } else if (before && same(before, field)) {
      continue;
    } else {
      if (before) conflicts.push(`field "${field.name}"`);
      out.push(current || field);
    }
  }
  const kept = new Set(mine.map((f) => f.id));
  for (const field of theirs) {
    if (kept.has(field.id)) continue;
    const before = was.get(field.id);
    if (!before) out.push(field);
    else if (!same(before, field)) conflicts.push(`field "${before.name}" (removed here)`);
  }
  return out;
}

function describeFields(base, theirs) {
  const was = new Map(base.map((f) => [f.id, f]));
  const now = new Map(theirs.map((f) => [f.id, f]));
  const parts = [
    ["added", theirs.filter((f) => !was.has(f.id))],
    ["removed", base.filter((f) => !now.has(f.id))],
    ["changed", theirs.filter((f) => was.has(f.id) && !same(was.get(f.id), f))],
  ]
    .filter(([, list]) => list.length)
    .map(([verb, list]) => `${verb} ${list.map((f) => f.name).join(", ")}`);
  return parts.length ? `fields (${parts.join("; ")})` : "the order of the fields";
}
