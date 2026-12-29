// Times the work a release may change under the surface, which run.sh's scenarios don't reach:
// writes of a wide record, creates with and without a hook, a delete with referring records,
// thumbnails, an expand over three relations, an automation over 1,000 rows and a list with an
// enrich hook. See README.md.
//
//   ADMIN_DATABASE_URL=postgres://... SLONBASE_BIN=../target/release/slonbase node paths.mjs
//
// Writes results/paths.json and prints a table. PATHS_BASELINE names an earlier results file
// to compare with. BENCH_RUNS (3), BENCH_DURATION (10s), BENCH_WARMUP (2s), SERVER_CPUS (0-2),
// LOAD_CPUS (3), PG_PIDS and HEY_BIN are as in run.sh.
import { execFile, execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import { promisify } from "node:util";
import zlib from "node:zlib";
import { api, start, stop, sleep, bin } from "./lib.mjs";

const run = promisify(execFile);
const runs = Number(process.env.BENCH_RUNS || 3);
const duration = process.env.BENCH_DURATION || "10s";
const warmup = process.env.BENCH_WARMUP || "2s";
const serverCpus = process.env.SERVER_CPUS || "0-2";
const loadCpus = process.env.LOAD_CPUS || "3";
const hey = process.env.HEY_BIN || "hey";
const open = { listRule: "", viewRule: "", createRule: "", updateRule: "", deleteRule: "" };

const hooks = {
  "bench.pb.js": `
onRecordCreate((e) => { e.record.set("title", e.record.get("title") + "!"); e.next(); }, "hooked");
onRecordEnrich((e) => { e.record.withCustomData(true); e.record.set("shout", e.record.get("title").toUpperCase()); e.next(); }, "enriched");
`,
};

const median = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];

async function must(promise, what) {
  const res = await promise;
  if (res.status >= 300) throw new Error(`${what}: ${res.status} ${res.text}`);
  return res.body;
}

function pin(pid, cpus) {
  try {
    execFileSync("taskset", ["-a", "-cp", cpus, String(pid)], { stdio: "ignore" });
  } catch {
    // (PostgreSQL's processes are usually another user's, as in run.sh)
  }
}

function cpusOf(pid) {
  try {
    return /Cpus_allowed_list:\s*(\S+)/.exec(fs.readFileSync(`/proc/${pid}/status`, "utf8"))[1];
  } catch {
    return "";
  }
}

const createCollection = (server, name, fields, type = "base") =>
  must(api(server, "POST", "/api/collections", { name, type, ...open, fields }), name);

const createRecord = (server, collection, body) =>
  must(api(server, "POST", `/api/collections/${collection}/records`, body), `a record of ${collection}`);

async function insert(server, collection, bodies) {
  const made = [];
  for (let i = 0; i < bodies.length; i += 100) {
    const requests = bodies
      .slice(i, i + 100)
      .map((body) => ({ method: "POST", url: `/api/collections/${collection}/records`, body }));
    const results = await must(api(server, "POST", "/api/batch", { requests }), `seeding ${collection}`);
    made.push(...results.map((r) => r.body));
  }
  return made;
}

// ------------------------------------------------------------------ under load

async function seedLoad(server) {
  const text = (name) => ({ name, type: "text" });
  const number = (name) => ({ name, type: "number" });
  const wide = [];
  for (let i = 0; i < 20; i++) wide.push(text(`t${i}`));
  for (let i = 0; i < 10; i++) wide.push(number(`n${i}`));
  for (let i = 0; i < 5; i++) wide.push({ name: `b${i}`, type: "bool" });
  for (let i = 0; i < 5; i++) wide.push({ name: `j${i}`, type: "json" });
  await createCollection(server, "wide", wide);
  const values = Object.fromEntries(
    wide.map((f) => [
      f.name,
      f.type === "text" ? "some ordinary text of a field" : f.type === "number" ? 42 : f.type === "bool" ? true : { a: [1, 2] },
    ]),
  );
  const record = await createRecord(server, "wide", values);

  await createCollection(server, "plain", [text("title")]);
  await createCollection(server, "hooked", [text("title")]);

  const relation = (name, to) => ({ name, type: "relation", collectionId: to.id, maxSelect: 1 });
  const targets = {};
  for (const name of ["authors", "categories", "editors"]) {
    const collection = await createCollection(server, name, [text("name")]);
    targets[name] = { collection, rows: await insert(server, name, Array.from({ length: 50 }, (_, i) => ({ name: `${name} ${i}` }))) };
  }
  await createCollection(server, "articles", [
    text("title"),
    relation("author", targets.authors.collection),
    relation("category", targets.categories.collection),
    relation("editor", targets.editors.collection),
  ]);
  const pick = (name, i) => targets[name].rows[i % 50].id;
  await insert(
    server,
    "articles",
    Array.from({ length: 1000 }, (_, i) => ({
      title: `Article ${i}`,
      author: pick("authors", i),
      category: pick("categories", i * 7),
      editor: pick("editors", i * 13),
    })),
  );
  const expanded = await must(api(server, "GET", "/api/collections/articles/records?perPage=1&expand=author,category,editor"), "the expand");
  if (!["author", "category", "editor"].every((name) => expanded.items[0]?.expand?.[name])) {
    throw new Error("the relations weren't expanded");
  }
  const hooked = await createRecord(server, "hooked", { title: "check" });
  if (hooked.title !== "check!") throw new Error("the create hook didn't run");
  await createCollection(server, "enriched", [text("title")]);
  await insert(server, "enriched", Array.from({ length: 1000 }, (_, i) => ({ title: `Row ${i}` })));
  const sample = await must(api(server, "GET", "/api/collections/enriched/records?perPage=1"), "the enriched list");
  if (!sample.items[0]?.shout) throw new Error("the enrich hook didn't run");
  return record.id;
}

function loadScenarios(wideId) {
  const records = "/api/collections";
  return [
    // (one client, so that writes of one row don't just wait for each other; the field changes
    // with every request)
    ["update one field of a wide record (1 client)", "PATCH", `${records}/wide/records/${wideId}`, `{"n3+":1}`, 1],
    ["create without a hook", "POST", `${records}/plain/records`, `{"title":"bench"}`],
    ["create with a hook", "POST", `${records}/hooked/records`, `{"title":"bench"}`],
    ["list 30, expand three relations", "GET", `${records}/articles/records?perPage=30&expand=author,category,editor`, ""],
    ["list 30 with an enrich hook", "GET", `${records}/enriched/records?perPage=30`, ""],
  ];
}

async function load(server, [name, method, path, body, clients = 32]) {
  const args = ["-c", String(clients), "-m", method, "-cpus", "1"];
  if (body) args.push("-T", "application/json", "-d", body);
  const measure = async (time) =>
    (await run("taskset", ["-c", loadCpus, hey, "-z", time, ...args, `${server.base}${path}`])).stdout;
  await measure(warmup);
  const report = await measure(duration);
  const failed = [...report.matchAll(/\[([1345]\d\d)\]\s+(\d+)/g)];
  if (failed.length || report.includes("Error distribution:")) {
    throw new Error(`${name}: some requests failed\n${report}`);
  }
  return {
    rps: Number(/Requests\/sec:\s+([\d.]+)/.exec(report)[1]),
    p99: Number(/99%+ in ([\d.]+) secs/.exec(report)?.[1] ?? NaN) * 1000,
  };
}

// ------------------------------------------------------------------ timed

/** The median milliseconds of deleting a record that 100 others refer to (and keep). */
async function deletes(server, round) {
  const parents = await createCollection(server, `parents${round}`, [{ name: "name", type: "text" }]);
  const ids = (await insert(server, parents.name, Array.from({ length: 20 }, (_, i) => ({ name: `p${i}` })))).map((r) => r.id);
  for (const child of [`notes${round}`, `links${round}`]) {
    await createCollection(server, child, [
      { name: "name", type: "text" },
      { name: "parent", type: "relation", collectionId: parents.id, maxSelect: 1 },
    ]);
    await insert(
      server,
      child,
      Array.from({ length: 1000 }, (_, i) => ({ name: `c${i}`, parent: ids[i % ids.length] })),
    );
  }
  const times = [];
  for (const id of ids) {
    const started = performance.now();
    await must(api(server, "DELETE", `/api/collections/${parents.name}/records/${id}`), "delete");
    times.push(performance.now() - started);
  }
  for (const child of [`notes${round}`, `links${round}`]) {
    const url = `/api/collections/${child}/records?perPage=1&filter=${encodeURIComponent('parent != ""')}`;
    const left = await must(api(server, "GET", url), child);
    if (left.totalItems !== 0) throw new Error(`${left.totalItems} of ${child} still refer to a deleted record`);
  }
  return median(times);
}

/** A PNG of `width` x `height` pixels that doesn't compress to nothing. */
function png(width, height, seed) {
  const chunk = (type, data) => {
    const out = Buffer.alloc(12 + data.length);
    out.writeUInt32BE(data.length, 0);
    out.write(type, 4, "latin1");
    data.copy(out, 8);
    out.writeUInt32BE(zlib.crc32(out.subarray(4, 8 + data.length)), 8 + data.length);
    return out;
  };
  const header = Buffer.alloc(13);
  header.writeUInt32BE(width, 0);
  header.writeUInt32BE(height, 4);
  header.set([8, 2, 0, 0, 0], 8); // 8 bits, RGB
  const raw = Buffer.alloc(height * (1 + width * 3));
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const at = y * (1 + width * 3) + 1 + x * 3;
      raw[at] = (x + seed * 11) & 255;
      raw[at + 1] = (y + seed * 7) & 255;
      raw[at + 2] = (x * y + seed) & 255;
    }
  }
  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    chunk("IHDR", header),
    chunk("IDAT", zlib.deflateSync(raw)),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}

/** The milliseconds 30 thumbnails take, six at a time: first made, then served again. */
async function thumbnails(server, round) {
  const name = `photos${round}`;
  await createCollection(server, name, [
    { name: "photo", type: "file", maxSelect: 1, maxSize: 20_000_000, thumbs: ["200x200"] },
  ]);
  const urls = [];
  for (let i = 0; i < 30; i++) {
    const form = new FormData();
    form.set("photo", new Blob([png(1600, 1200, i)], { type: "image/png" }), `photo${i}.png`);
    const res = await fetch(`${server.base}/api/collections/${name}/records`, {
      method: "POST",
      headers: { authorization: server.token },
      body: form,
    });
    if (!res.ok) throw new Error(`upload: ${res.status} ${await res.text()}`);
    const record = await res.json();
    urls.push(`${server.base}/api/files/${name}/${record.id}/${record.photo}?thumb=200x200`);
  }
  const all = async () => {
    const queue = [...urls];
    const started = performance.now();
    await Promise.all(
      Array.from({ length: 6 }, async () => {
        for (let url = queue.pop(); url; url = queue.pop()) {
          const res = await fetch(url);
          const failed = res.headers.get("x-thumb-error");
          if (!res.ok || failed) throw new Error(`thumbnail: ${res.status} ${failed ?? ""}`);
          const image = Buffer.from(await res.arrayBuffer());
          // (a PNG's width and height)
          if (image.readUInt32BE(16) !== 200 || image.readUInt32BE(20) !== 200) throw new Error("not a 200x200 thumbnail");
        }
      }),
    );
    return performance.now() - started;
  };
  const made = await all();
  const served = [];
  for (let i = 0; i < 5; i++) served.push(await all());
  return { made, served: median(served) };
}

/** The seconds an automation takes that finds 1,000 records and changes each. */
async function automation(server, round) {
  const name = `tasks${round}`;
  await createCollection(server, name, [{ name: "done", type: "bool" }]);
  await insert(server, name, Array.from({ length: 1000 }, () => ({ done: false })));
  await must(
    api(server, "POST", "/api/automations", {
      name: `bench ${round}`,
      expression: "0 0 1 1 *",
      type: "steps",
      enabled: true,
      config: {
        steps: [
          { name: "found", type: "query", config: { collection: name, filter: "done = false", limit: 1000 } },
          {
            name: "change",
            type: "write",
            forEach: "steps.found.rows",
            config: { action: "update", collection: name, id: "{{ item.id }}", data: { done: true } },
          },
        ],
      },
    }),
    "the automation",
  );
  const jobs = await must(api(server, "GET", "/api/automations"), "the automations");
  const job = (jobs.items ?? jobs).find((j) => j.name === `bench ${round}`);
  const started = performance.now();
  await must(api(server, "POST", `/api/automations/${encodeURIComponent(job.id)}`), "run");
  const open = `/api/collections/${name}/records?perPage=1&filter=${encodeURIComponent("done = false")}`;
  while (performance.now() - started < 300_000) {
    const runs = await must(api(server, "GET", `/api/jobs/runs?job=${encodeURIComponent(job.id)}`), "the runs");
    const last = (runs.items ?? runs)[0];
    if (last && ["ok", "success", "succeeded"].includes(last.status)) {
      const seconds = (performance.now() - started) / 1000;
      const left = await must(api(server, "GET", open), "what is left");
      if (left.totalItems !== 0) throw new Error(`the automation left ${left.totalItems} records`);
      return seconds;
    }
    if (last && ["error", "failed"].includes(last.status)) throw new Error(`the run failed: ${JSON.stringify(last)}`);
    await sleep(50);
  }
  throw new Error("the automation didn't finish");
}

// ------------------------------------------------------------------ run

async function main() {
  const server = await start({ hooks });
  const samples = new Map();
  const sample = (name, unit, value) => {
    if (!samples.has(name)) samples.set(name, { name, unit, values: [] });
    samples.get(name).values.push(value);
  };
  try {
    pin(server.pid, serverCpus);
    const postgres = (process.env.PG_PIDS || "").split(/\s+/).filter(Boolean);
    for (const pid of postgres) pin(pid, serverCpus);
    const unpinned = postgres.filter((pid) => cpusOf(pid) !== serverCpus);
    if (unpinned.length) {
      console.error(`note: PostgreSQL's processes ${unpinned.join(" ")} aren't on CPUs ${serverCpus} (sudo taskset -a -cp ${serverCpus} <pid>)`);
    }
    await must(api(server, "PATCH", "/api/settings", { rateLimits: { enabled: false }, batch: { enabled: true, maxRequests: 100, timeout: 60 } }), "settings");
    const wideId = await seedLoad(server);
    for (let round = 1; round <= runs; round++) {
      // (the creates of the round before would otherwise slow the next ones)
      for (const name of ["plain", "hooked"]) {
        const res = await api(server, "DELETE", `/api/collections/${name}/truncate`);
        if (res.status >= 300) throw new Error(`emptying ${name}: ${res.status} ${res.text}`);
      }
      for (const scenario of loadScenarios(wideId)) {
        console.error(`  [${round}/${runs}] ${scenario[0]}`);
        const { rps, p99 } = await load(server, scenario);
        sample(scenario[0], "req/s", rps);
        sample(`${scenario[0]}, p99`, "ms", p99);
      }
      console.error(`  [${round}/${runs}] deletes, thumbnails, automation`);
      sample("delete a record 100 others refer to", "ms", await deletes(server, round));
      const thumbs = await thumbnails(server, round);
      sample("30 thumbnails, made", "ms", thumbs.made);
      sample("30 thumbnails, served again", "ms", thumbs.served);
      sample("automation over 1,000 rows", "s", await automation(server, round));
    }
    const wide = await must(api(server, "GET", `/api/collections/wide/records/${wideId}`), "the wide record");
    if (!(wide.n3 > 42)) throw new Error("the updates of the wide record changed nothing");
  } finally {
    await stop(server);
  }

  const results = [...samples.values()].map((s) => ({
    ...s,
    median: median(s.values),
    spread: (Math.max(...s.values) - Math.min(...s.values)) / 2,
  }));
  const version = execFileSync(bin, ["--version"], { encoding: "utf8" }).trim();
  const out = { version, cpus: os.cpus().length, cpu: os.cpus()[0].model, runs, duration, results };
  fs.mkdirSync("results", { recursive: true });
  fs.writeFileSync("results/paths.json", `${JSON.stringify(out, null, 2)}\n`);

  const baseline = process.env.PATHS_BASELINE && JSON.parse(fs.readFileSync(process.env.PATHS_BASELINE, "utf8"));
  if (baseline && (baseline.runs !== runs || baseline.duration !== duration)) {
    console.error(`note: the baseline is ${baseline.runs} runs of ${baseline.duration}, this one ${runs} of ${duration}`);
  }
  const show = (n) => (n >= 100 ? Math.round(n).toLocaleString("en-US") : n.toFixed(1));
  console.log(`| Scenario | Unit | ${baseline ? `${baseline.version} | ` : ""}${version} |${baseline ? " Change |" : ""}`);
  console.log(`|---|---|${baseline ? "--:|--:|--:|" : "--:|"}`);
  for (const r of results) {
    const before = baseline?.results.find((b) => b.name === r.name);
    const cells = [r.name, r.unit];
    if (baseline) cells.push(before ? show(before.median) : "n/a");
    cells.push(`${show(r.median)} ±${Math.round((r.spread / r.median) * 100)}%`);
    if (baseline) cells.push(before ? `${(r.median / before.median).toFixed(2)}×` : "n/a");
    console.log(`| ${cells.join(" | ")} |`);
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
