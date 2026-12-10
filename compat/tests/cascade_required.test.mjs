// Deleting a record is refused when a record outside its cascades still needs, through a required
// relation, a record the delete removes, and nothing is deleted. (When the cascades remove every
// record that needs it, slonbase lets the delete through where PocketBase refuses it, so that case
// is not here: it is a documented difference, tested in tests/cascade_required.rs.)
import { test, before, after } from "node:test";
import assert from "node:assert/strict";
import { admin, uid, failure } from "./lib.mjs";

let pb;
const xs = uid("xs");
const bs = uid("bs");
const cs = uid("cs");

before(async () => {
  pb = await admin();
  const x = await pb.collections.create({ name: xs, type: "base", fields: [] });
  const b = await pb.collections.create({
    name: bs,
    type: "base",
    fields: [{ name: "x", type: "relation", collectionId: x.id, maxSelect: 1, cascadeDelete: true }],
  });
  // a c goes with its x, and needs a b (the bs go with the x as well)
  await pb.collections.create({
    name: cs,
    type: "base",
    fields: [
      { name: "x", type: "relation", collectionId: x.id, maxSelect: 1, cascadeDelete: true },
      { name: "b", type: "relation", collectionId: b.id, maxSelect: 1, required: true },
    ],
  });
});

after(async () => {
  for (const name of [cs, bs, xs]) {
    await pb.collections.delete(name).catch(() => {});
  }
});

test("a record outside the cascade that needs a removed one refuses the delete", async () => {
  const x = await pb.collection(xs).create({});
  const other = await pb.collection(xs).create({});
  const b = await pb.collection(bs).create({ x: x.id });
  const outside = await pb.collection(cs).create({ x: other.id, b: b.id });
  const err = await failure(pb.collection(xs).delete(x.id));
  assert.equal(err.status, 400);
  // nothing went
  await pb.collection(xs).getOne(x.id);
  await pb.collection(bs).getOne(b.id);
  assert.equal((await pb.collection(cs).getOne(outside.id)).b, b.id);
});
