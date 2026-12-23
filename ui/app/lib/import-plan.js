// What `PUT /api/collections/import` would change, worked out as the server applies it: a
// definition is matched by id, then by name, its keys replace the stored ones (those it lacks
// stay), and its fields are matched by id, then by name.
export const RULES = ["listRule", "viewRule", "createRule", "updateRule", "deleteRule", "authRule", "manageRule"];

const isObject = (v) => v !== null && typeof v === "object" && !Array.isArray(v);

// what a property left out means too
const blank = (v) => v === undefined || v === null || v === false || v === "" || v === 0 || (Array.isArray(v) ? !v.length : isObject(v) && Object.values(v).every(blank));

// what the server takes for a key left out of these options, where that isn't a blank value
const DEFAULTS = { passwordAuth: { enabled: true, identityFields: ["email"] }, authAlert: { enabled: true }, history: { rule: null } };

// Whether two values of the property `key` say the same
function alike(a, b, key) {
  // (a rule of null is nobody, of "" everyone; no smallest or largest number isn't 0)
  if (key === "rule" && a !== undefined && b !== undefined) return a === b;
  if ((key === "min" || key === "max") && (a === 0 || b === 0)) return a === b;
  if (a === undefined || b === undefined) return blank(a ?? b);
  if (Array.isArray(a)) return Array.isArray(b) && a.length === b.length && a.every((x, i) => alike(x, b[i]));
  if (isObject(a) && isObject(b)) return Object.keys({ ...a, ...b }).every((k) => alike(a[k], b[k], k));
  return JSON.stringify(a) === JSON.stringify(b);
}

const named = (list, name) => list.find((x) => String(x.name).toLowerCase() === String(name || "").trim().toLowerCase());

// The stored collection a definition replaces, and the definition as the import takes it:
// PocketBase's system collections give only their settings, and the ones there aren't are
// skipped (null).
function target(collections, definition) {
  let next = definition;
  if (definition.system === true) {
    if (!named(collections, definition.name)?.system) return null;
    const { id, fields, indexes, type, system, ...settings } = definition;
    next = settings;
  }
  const current = collections.find((c) => next.id && c.id === next.id) || named(collections, next.name);
  return { current, next };
}

// the stored field each submitted one is, by id and then by name
function matchFields(stored, submitted) {
  const claimed = new Set(submitted.map((f) => f.id));
  return submitted.map((field) => {
    const byId = field.id && stored.find((f) => f.id === field.id);
    if (byId) return [byId, field];
    const byName = named(stored, field.name);
    if (!byName || claimed.has(byName.id)) return [undefined, field];
    claimed.add(byName.id);
    return [byName, field];
  });
}

const several = (field) => (field.maxSelect || 0) > 1;

// whether fewer days of something are kept (0: for good)
const shorter = (before, after) => after > 0 && (!before || after < before);

function diff(current, next) {
  const out = { added: [], changed: [], removed: [], rules: [], other: [], indexes: false, loses: [] };
  const view = current.type === "view";
  if (Array.isArray(next.fields)) {
    const pairs = matchFields(current.fields, next.fields);
    for (const [before, after] of pairs) {
      if (!before) {
        out.added.push(after.name);
        continue;
      }
      const renamed = before.name !== after.name;
      const retyped = after.type !== undefined && before.type !== after.type;
      const { id, name, type, ...then } = before;
      const { id: _id, name: _name, type: _type, ...now } = after;
      if (renamed || retyped || !alike(then, now)) {
        out.changed.push(`${renamed ? `${before.name} → ${after.name}` : after.name}${retyped ? ` (type ${before.type} → ${after.type})` : ""}`);
      }
      if (!view && several(before) && !several(after)) out.loses.push(`all but one value of ${before.name}`);
    }
    const kept = pairs.map(([before]) => before).filter(Boolean);
    out.removed = current.fields.filter((f) => !f.system && !kept.includes(f)).map((f) => f.name);
    if (!view) out.loses.push(...out.removed.map((name) => `the field ${name}`));
    const order = current.fields.filter((f) => kept.includes(f));
    if (order.some((f, i) => f !== kept[i])) out.other.push("field order");
  }
  for (const key of Object.keys(next)) {
    if (["id", "created", "updated", "fields"].includes(key)) continue;
    if (RULES.includes(key)) {
      const [from, to] = [current[key] ?? null, next[key] ?? null];
      if (from !== to) out.rules.push({ key, from, to });
    } else if (key === "indexes") {
      out.indexes = !alike(current.indexes || [], next.indexes || []);
    } else if ((key === "history" && !current[key] !== !next[key]) || !alike(current[key], DEFAULTS[key] && isObject(next[key]) ? { ...DEFAULTS[key], ...next[key] } : next[key], key)) {
      out.other.push(key === "name" ? `name ${current.name} → ${next.name}` : key);
    }
  }
  if (next.timeSeries && shorter(current.timeSeries?.retentionDays, next.timeSeries.retentionDays)) out.loses.push(`records older than ${next.timeSeries.retentionDays} days`);
  // (rows from before history was turned off are still there to be deleted)
  if (next.history && shorter(current.history?.retentionDays, next.history.retentionDays)) out.loses.push(`history older than ${next.history.retentionDays} days`);
  out.same = !out.indexes && [out.added, out.changed, out.removed, out.rules, out.other].every((list) => !list.length);
  return out;
}

// what importing `list` over `collections` would do; "replace" deletes the others
export function planImport(collections, list, mode) {
  const matched = new Set();
  const rows = list.map((definition) => {
    const found = target(collections, definition);
    if (!found) return { name: definition.name, type: definition.type || "base", status: "skip", diff: null };
    const { current, next } = found;
    if (current) matched.add(current.id);
    return {
      name: definition.name,
      type: current?.type || definition.type || "base",
      status: current ? "update" : "create",
      diff: current ? diff(current, next) : null,
    };
  });
  const removed = mode === "replace" ? collections.filter((c) => !c.system && !matched.has(c.id)) : [];
  return { rows, removed };
}
