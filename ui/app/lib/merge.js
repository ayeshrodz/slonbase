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

// Fields are matched by id (one added both here and there, by name and type): those added since
// stay, those removed since stay removed unless they were edited here. The order is the stored
// one, unless the fields were reordered here.
function mergeFields(base, mine, theirs, conflicts) {
  const was = new Map(base.map((f) => [f.id, f]));
  const now = new Map(theirs.map((f) => [f.id, f]));
  // a field added here that was added there too takes the stored id: sent as two, it is refused
  const added = theirs.filter((f) => !was.has(f.id));
  // (each stored one once: a second field of that name stays new, and the server refuses it)
  mine = mine.map((field) => {
    const i = field.id ? -1 : added.findIndex((f) => f.type === field.type && f.name.toLowerCase() === field.name.toLowerCase());
    return i < 0 ? field : { ...field, id: added.splice(i, 1)[0].id };
  });
  // what each field of `mine` and `theirs` becomes, by id (a field new here by itself)
  const results = new Map();
  const keyOf = (field) => field.id || field;
  for (const field of mine) {
    const before = field.id ? was.get(field.id) : undefined;
    const current = field.id ? now.get(field.id) : undefined;
    if (before && current) {
      results.set(keyOf(field), merge(before, field, current, `field "${field.name}"`, conflicts));
    } else if (before && same(before, field)) {
      continue;
    } else if (current && !before) {
      // (added on both sides: what this one says of it wins)
      if (Object.keys(field).some((key) => key in current && !same(field[key], current[key]))) conflicts.push(`field "${field.name}"`);
      results.set(keyOf(field), { ...current, ...field });
    } else {
      if (before) conflicts.push(`field "${field.name}"`);
      results.set(keyOf(field), current || field);
    }
  }
  const kept = new Set(mine.map((f) => f.id));
  for (const field of theirs) {
    if (kept.has(field.id)) continue;
    const before = was.get(field.id);
    if (!before) results.set(keyOf(field), field);
    else if (!same(before, field)) conflicts.push(`field "${before.name}" (removed here)`);
  }
  const here = reordered(base, mine);
  if (here && reordered(base, theirs) && reordered(mine, theirs)) conflicts.push("the order of the fields");
  const [first, second] = here ? [mine, theirs] : [theirs, mine];
  return weave(first.map(keyOf), second.map(keyOf), results).map((key) => results.get(key));
}

// whether the fields that `from` and `to` both have are in another order in `to`
function reordered(from, to) {
  const ids = (list, other) => list.map((f) => f.id).filter((id) => id && other.some((f) => f.id === id));
  return !same(ids(from, to), ids(to, from));
}

// The kept keys in the order of `first`, with those only `second` has put after the one they
// follow there, or at the end when nothing of `first` comes after them.
function weave(first, second, kept) {
  const out = first.filter((key) => kept.has(key));
  const inFirst = new Set(out);
  second.forEach((key, i) => {
    if (!kept.has(key) || inFirst.has(key)) return;
    const atEnd = !second.slice(i + 1).some((k) => inFirst.has(k));
    const after = second.slice(0, i).reverse().find((k) => out.includes(k));
    out.splice(atEnd ? out.length : out.indexOf(after) + 1, 0, key);
  });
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
