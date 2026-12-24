// Accessibility and screenshot checks of the dashboard, against a freshly set-up slonbase:
//
//   node check.mjs <base url> [--update]
//
// SB_EMAIL / SB_PASSWORD: a superuser of that installation. It seeds a small, fixed data set
// (no dates, fixed ids), then on each main screen, in light and dark:
// - runs axe-core (WCAG 2 A and AA) and fails on serious or critical violations;
// - compares a screenshot with baselines/<screen>-<theme>.png, both shrunk 4x (so text
//   anti-aliasing, which differs between machines, averages out), and fails when more than
//   MAX_DIFF of the pixels differ (the actual and diff images go to out/).
// --update writes the baselines instead. The overview is checked by axe only: its chart and
// greeting change with the time of day.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright";
import pixelmatch from "pixelmatch";
import { PNG } from "pngjs";
import { flows } from "./flows.mjs";
import { edits } from "./edits.mjs";
import { toCsv } from "../app/lib/export.js";

const here = path.dirname(fileURLToPath(import.meta.url));
const base = (process.argv[2] || "http://127.0.0.1:8090").replace(/\/$/, "");
const update = process.argv.includes("--update");
const email = process.env.SB_EMAIL || "admin@example.com";
const password = process.env.SB_PASSWORD || "admin-password-1";
const MAX_DIFF = Number(process.env.UI_MAX_DIFF || 0.02);
// screenshots are compared at a quarter of their size (each pixel the average of 4x4): text
// anti-aliasing differs between machines' font stacks, layout and colour changes don't average out
const SCALE = 4;
// font rendering pinned as far as Chromium allows
const LAUNCH_ARGS = (process.env.UI_LAUNCH_ARGS || "--font-render-hinting=none --disable-lcd-text --disable-font-subpixel-positioning").split(" ").filter(Boolean);
const VIEWPORT = { width: 1280, height: 800 };
const axeSource = fs.readFileSync(path.join(here, "node_modules/axe-core/axe.min.js"), "utf8");
const baselines = path.join(here, "baselines");
const out = path.join(here, "out");
fs.mkdirSync(baselines, { recursive: true });
fs.mkdirSync(out, { recursive: true });

async function api(method, url, body, token) {
  const res = await fetch(base + url, {
    method,
    headers: { "content-type": "application/json", ...(token ? { authorization: token } : {}) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  return { status: res.status, json: text ? JSON.parse(text) : null };
}

async function seed() {
  const login = await api("POST", "/api/collections/_superusers/auth-with-password", { identity: email, password });
  if (login.status !== 200) throw new Error(`sign-in failed: ${JSON.stringify(login.json)}`);
  const token = login.json.token;
  if ((await api("GET", "/api/collections/projects", undefined, token)).status === 200) return;
  const projects = await api("POST", "/api/collections", {
    id: "pbc_projects001", name: "projects", listRule: "", viewRule: "",
    fields: [{ name: "name", type: "text", required: true, presentable: true }],
  }, token);
  if (projects.status !== 200) throw new Error(`projects: ${JSON.stringify(projects.json)}`);
  const tasks = await api("POST", "/api/collections", {
    id: "pbc_tasks000001", name: "tasks", listRule: "", viewRule: "", createRule: "@request.auth.id != ''",
    fields: [
      { name: "title", type: "text", required: true, max: 120 },
      { name: "status", type: "select", values: ["backlog", "todo", "in progress", "review", "done"], maxSelect: 1 },
      { name: "labels", type: "select", values: ["bug", "feature", "docs", "infra", "design"], maxSelect: 3 },
      { name: "project", type: "relation", collectionId: "pbc_projects001", maxSelect: 1 },
      { name: "priority", type: "number", onlyInt: true },
      { name: "done", type: "bool" },
      { name: "notes", type: "editor" },
    ],
  }, token);
  if (tasks.status !== 200) throw new Error(`tasks: ${JSON.stringify(tasks.json)}`);
  const names = ["Mobile app", "Platform", "Website", "Billing"];
  for (const [i, name] of names.entries()) {
    const r = await api("POST", "/api/collections/projects/records", { id: `project0000000${i}`, name }, token);
    if (r.status !== 200) throw new Error(`project: ${JSON.stringify(r.json)}`);
  }
  const titles = ["Ship it on Postgres", "Dark mode for settings", "Fix a crash on cold start", "Push notification preferences",
    "Offline sync for drafts", "Mentions in comments", "Bulk edit tasks", "Audit log", "Weekly digest email", "Two-factor sign-in"];
  const statuses = ["done", "todo", "review", "backlog", "in progress"];
  const labels = [["feature"], ["bug", "infra"], ["docs"], ["design"], []];
  for (const [i, title] of titles.entries()) {
    const r = await api("POST", "/api/collections/tasks/records", {
      id: `task0000000000${i}`, title, status: statuses[i % 5], labels: labels[i % 5],
      project: `project0000000${i % 4}`, priority: (i % 4) + 1, done: i % 3 === 0, notes: `<p>Notes for ${title}.</p>`,
    }, token);
    if (r.status !== 200) throw new Error(`task: ${JSON.stringify(r.json)}`);
  }
}

// what changes from run to run, hidden from screenshots
const MASK = `
  *, *::before, *::after { transition: none !important; animation: none !important; caret-color: transparent !important; }
  .live-dot, .spinner, [aria-busy="true"] { visibility: hidden !important; }
`;

// `png` at 1/SCALE of its size, each pixel the average of a SCALE x SCALE block
function shrink(png) {
  const width = Math.floor(png.width / SCALE);
  const height = Math.floor(png.height / SCALE);
  const out = new PNG({ width, height });
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const sum = [0, 0, 0, 0];
      for (let dy = 0; dy < SCALE; dy++) {
        for (let dx = 0; dx < SCALE; dx++) {
          const i = ((y * SCALE + dy) * png.width + x * SCALE + dx) * 4;
          for (let c = 0; c < 4; c++) sum[c] += png.data[i + c];
        }
      }
      const o = (y * width + x) * 4;
      for (let c = 0; c < 4; c++) out.data[o + c] = Math.round(sum[c] / (SCALE * SCALE));
    }
  }
  return out;
}

async function check(page, name, { screenshot = true } = {}, theme, failures) {
  await page.addScriptTag({ content: axeSource });
  const violations = await page.evaluate(async () => {
    const result = await window.axe.run(document, { runOnly: ["wcag2a", "wcag2aa"] });
    return result.violations
      .filter((v) => v.impact === "serious" || v.impact === "critical")
      .map((v) => `${v.impact} ${v.id}: ${v.nodes.slice(0, 3).map((n) => n.target.join(" ")).join(", ")}`);
  });
  for (const v of violations) failures.push(`${name} (${theme}): ${v}`);
  if (!screenshot) return;
  await page.addStyleTag({ content: MASK });
  await page.mouse.move(VIEWPORT.width - 2, VIEWPORT.height - 2);
  await page.waitForTimeout(300);
  const file = `${name}-${theme}.png`;
  const shot = await page.screenshot();
  if (process.env.UI_SAVE_ALL) fs.writeFileSync(path.join(out, file), shot);
  if (update || !fs.existsSync(path.join(baselines, file))) {
    fs.writeFileSync(path.join(baselines, file), shot);
    console.log(`wrote baselines/${file}`);
    return;
  }
  const expected = PNG.sync.read(fs.readFileSync(path.join(baselines, file)));
  const actual = PNG.sync.read(shot);
  if (expected.width !== actual.width || expected.height !== actual.height) {
    failures.push(`${name} (${theme}): screenshot is ${actual.width}x${actual.height}, baseline ${expected.width}x${expected.height}`);
    fs.writeFileSync(path.join(out, file), shot);
    return;
  }
  const [e, a] = [shrink(expected), shrink(actual)];
  const diff = new PNG({ width: a.width, height: a.height });
  const differing = pixelmatch(e.data, a.data, diff.data, a.width, a.height, { threshold: 0.1 });
  const ratio = differing / (a.width * a.height);
  console.log(`${name} (${theme}): ${violations.length} accessibility problems, ${(ratio * 100).toFixed(2)}% of pixels differ`);
  if (ratio > MAX_DIFF) {
    failures.push(`${name} (${theme}): ${(ratio * 100).toFixed(2)}% of the pixels differ from the baseline`);
    fs.writeFileSync(path.join(out, file), shot);
    fs.writeFileSync(path.join(out, `diff-${file}`), PNG.sync.write(diff));
  }
}

await seed();
const browser = await chromium.launch({ args: LAUNCH_ARGS });
const failures = [];

// what a spreadsheet would run as a formula gets an apostrophe; numbers stay numbers
for (const [value, exported] of [
  ["-5", "-5"],
  ["-.5", "-.5"],
  ["-1.5e-3", "-1.5e-3"],
  ["-1+1", "'-1+1"],
  ["-2*A1", "'-2*A1"],
  ["-.A1", "'-.A1"],
  ["-x", "'-x"],
  ["=1", "'=1"],
]) {
  const cell = toCsv([{ name: "v" }], [[value]]).split("\r\n")[1];
  if (cell !== exported) failures.push(`export: ${value} is written as ${cell}`);
}
const errors = [];
for (const theme of ["light", "dark"]) {
  // (the dashboard's CSP rightly refuses injected scripts; axe is the test's own)
  const context = await browser.newContext({ viewport: VIEWPORT, colorScheme: theme, bypassCSP: true, reducedMotion: "reduce" });
  const page = await context.newPage();
  page.on("pageerror", (e) => errors.push(`${theme}: ${e}`));
  await page.goto(base + "/_/");
  await page.evaluate((t) => localStorage.setItem("slonbase.theme", t), theme);
  await page.reload();
  await page.waitForSelector("input[type=password]");
  await page.waitForTimeout(500);
  await check(page, "sign-in", {}, theme, failures);
  await page.fill("input[type=email]", email);
  await page.fill("input[type=password]", password);
  await page.click("button[type=submit]");
  await page.waitForSelector(".sidebar");
  const screens = [
    ["overview", "#/", { screenshot: false }],
    ["collections", "#/data", { screenshot: false }],
    ["health", "#/health", { screenshot: false }],
    ["records", "#/data/tasks/records", {}],
    ["schema", "#/data/tasks/schema", {}],
    ["rules", "#/data/tasks/rules", {}],
    ["settings", "#/settings", {}],
    // accessibility only
    ["branding", "#/settings/branding", { screenshot: false }],
    ["login screen", "#/settings/login", { screenshot: false }],
    ["backups", "#/settings/backups", { screenshot: false }],
    ["security", "#/settings/security", { screenshot: false }],
    ["automations", "#/automations", { screenshot: false }],
    ["templates", "#/automations/templates", { screenshot: false }],
    ["storage", "#/settings/storage", { screenshot: false }],
    ["logs settings", "#/settings/logs", { screenshot: false }],
    ["import", "#/settings/transfer", { screenshot: false }],
    ["extensions", "#/settings/extensions", { screenshot: false }],
    ["mail", "#/settings/mail", { screenshot: false }],
    ["team", "#/settings/users", { screenshot: false }],
    ["app users", "#/settings/app-users", { screenshot: false }],
  ];
  for (const [name, hash, options] of screens) {
    await page.goto(`${base}/_/${hash}`);
    await page.waitForLoadState("networkidle");
    await page.waitForTimeout(800);
    await check(page, name, options, theme, failures);
  }
  // the automation editor, started by a record's change, with the steps that have forms of
  // their own (accessibility only)
  await page.goto(`${base}/_/#/automations`);
  await page.waitForLoadState("networkidle");
  await page.getByRole("button", { name: "New automation" }).click();
  await page.waitForSelector(".sheet-body");
  await page.getByLabel("Runs").selectOption("record");
  await page.getByRole("button", { name: "Send a signed webhook" }).click();
  await page.getByRole("button", { name: "Run a hook function" }).click();
  await page.waitForTimeout(800);
  await check(page, "automation editor", { screenshot: false }, theme, failures);
  // (closed: leaving with it filled in asks first)
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Discard changes" }).click();
  await page.locator(".sheet.drawer").waitFor({ state: "detached" });
  // a record open in the drawer
  await page.goto(`${base}/_/#/data/tasks/records`);
  await page.waitForSelector("tbody tr[data-row]");
  await page.locator("tbody tr[data-row]").first().click();
  await page.waitForTimeout(800);
  await check(page, "editor", {}, theme, failures);
  // the errors of a failed save go when the changes are discarded, and stay with their
  // topics when one before them is removed
  if (theme === "light") {
    try {
      await page.goto(`${base}/_/#/settings/security`);
      await page.waitForLoadState("networkidle");
      const card = page.locator(".card", { hasText: "Realtime topics" });
      const add = card.getByRole("button", { name: "Add topic" });
      const save = page.getByRole("button", { name: "Save settings" });
      const nameOf = (n) => card.locator(".field", { has: page.getByLabel(`Topic ${n}: name`) });
      await add.click();
      await page.getByLabel("Topic 1: name").fill("saved");
      await save.click();
      await save.waitFor({ state: "hidden", timeout: 10000 });
      await page.getByLabel("Topic 1: name").fill("");
      await save.click();
      await nameOf(1).locator(".error").waitFor({ timeout: 10000 });
      await page.getByRole("button", { name: "Discard" }).click();
      if (await card.locator(".error").count()) failures.push("realtime topics: errors stay after the changes are discarded");
      for (const name of ["", "next"]) {
        await add.click();
        await page.getByLabel(/^Topic \d+: name$/).last().fill(name);
      }
      await save.click();
      await nameOf(2).locator(".error").waitFor({ timeout: 10000 });
      await card.getByRole("button", { name: "Remove" }).first().click();
      if (!(await nameOf(1).locator(".error").count())) failures.push("realtime topics: the blank name's error went when the topic before it was removed");
      if (await nameOf(2).locator(".error").count()) failures.push("realtime topics: removing a topic moved another's error onto the topic after it");
      // (the settings as they were)
      await page.getByRole("button", { name: "Discard" }).click();
      await card.getByRole("button", { name: "Remove" }).first().click();
      await save.click();
      await save.waitFor({ state: "hidden", timeout: 10000 });
    } catch (err) {
      failures.push(`realtime topics: ${String(err).split("\n")[0]}`);
    }
    // the same for the rate-limit rules (after the ones there are: ours are "first", a blank
    // label and "next")
    try {
      const card = page.locator(".card", { hasText: "Requests per IP, per rule" });
      const save = page.getByRole("button", { name: "Save settings" });
      const label = (n) => page.getByLabel(`Rule ${n}: label`);
      const invalid = (n) => label(n).evaluate((el) => el.classList.contains("invalid"));
      const count = await card.getByLabel(/^Rule \d+: label$/).count();
      for (const name of ["first", "", "next"]) {
        await card.getByRole("button", { name: "Add rule" }).click();
        await card.getByLabel(/^Rule \d+: label$/).last().fill(name);
      }
      await save.click();
      await label(count + 2).and(page.locator(".invalid")).waitFor({ timeout: 10000 });
      await card.locator(".row", { has: label(count + 1) }).getByRole("button", { name: "Remove" }).click();
      if (!(await invalid(count + 1))) failures.push("rate limits: the blank label's error went when the rule before it was removed");
      if (await invalid(count + 2)) failures.push("rate limits: removing a rule moved another's error onto the rule after it");
      await page.getByRole("button", { name: "Discard" }).click();
    } catch (err) {
      failures.push(`rate limits: ${String(err).split("\n")[0]}`);
    }
    // each field of a rule shows its own error (an audience the select doesn't offer is put in
    // as a user of an older dashboard or the API could have it)
    try {
      const card = page.locator(".card", { hasText: "Requests per IP, per rule" });
      const save = page.getByRole("button", { name: "Save settings" });
      await card.getByRole("button", { name: "Add rule" }).click();
      const n = await card.getByLabel(/^Rule \d+: label$/).count();
      const audience = page.getByLabel(`Rule ${n}: audience`);
      await audience.evaluate((el) => el.add(new Option("@nobody", "@nobody")));
      await audience.selectOption("@nobody");
      await page.getByLabel(`Rule ${n}: max requests`).fill("0");
      await page.getByLabel(`Rule ${n}: per seconds`).fill("0");
      await save.click();
      const errorOf = (field) => card.locator(".field", { has: page.getByLabel(`Rule ${n}: ${field}`) }).locator(".error");
      await page.getByLabel(`Rule ${n}: label`).and(page.locator(".invalid")).waitFor({ timeout: 10000 });
      for (const [field, message] of [["label", "Cannot be blank."], ["audience", "Must be empty, @guest or @auth."], ["max requests", "Must be at least 1."], ["per seconds", "Must be at least 1."]]) {
        const shown = (await errorOf(field).count()) ? await errorOf(field).innerText() : "";
        if (shown !== message) failures.push(`rate limits: the ${field} of a rule shows "${shown}", not its error "${message}"`);
      }
      if (await card.locator(".row", { hasNot: page.getByLabel(`Rule ${n}: label`) }).locator(".error").count()) failures.push("rate limits: errors show on other rules than the one refused");
      await page.getByRole("button", { name: "Discard" }).click();
    } catch (err) {
      failures.push(`rate-limit fields: ${String(err).split("\n")[0]}`);
    }
    // and for the login screen's links (at most three: these are "first", a blank label and
    // "next", after removing any there are)
    try {
      await page.goto(`${base}/_/#/settings/login`);
      await page.waitForLoadState("networkidle");
      const card = page.locator(".card", { hasText: "Up to three, under the form" });
      const save = page.getByRole("button", { name: "Save settings" });
      const rows = card.locator(".row.top");
      const failed = (n) => rows.nth(n - 1).locator(".error").count();
      while (await rows.count()) await rows.first().getByRole("button", { name: "Remove the link" }).click();
      for (const name of ["first", "", "next"]) {
        await card.getByRole("button", { name: "Add a link" }).click();
        const row = rows.last();
        await row.locator("input").first().fill(name);
        await row.locator("input").nth(1).fill("https://example.com");
      }
      await save.click();
      await rows.nth(1).locator(".error").waitFor({ timeout: 10000 });
      await rows.first().getByRole("button", { name: "Remove the link" }).click();
      if (!(await failed(1))) failures.push("login links: the blank label's error went when the link before it was removed");
      if (await failed(2)) failures.push("login links: removing a link moved another's error onto the link after it");
      await page.getByRole("button", { name: "Discard" }).click();
    } catch (err) {
      failures.push(`login links: ${String(err).split("\n")[0]}`);
    }
    // an automation's step errors stay with their steps when one before them is removed or
    // they are moved (the check as it is made is held back, so it can't put them right)
    const held = [];
    try {
      await page.goto(`${base}/_/#/automations`);
      await page.waitForLoadState("networkidle");
      await page.getByRole("button", { name: "New automation" }).click();
      await page.waitForSelector(".sheet-body");
      const cards = page.locator(".step-card");
      for (let i = 0; i < 3; i++) {
        await page.getByRole("button", { name: "Continue only if" }).click();
        await cards.nth(i).getByLabel("Expression").fill("true");
      }
      const nameOf = (n) => cards.nth(n - 1).locator(".field", { has: page.locator(".label", { hasText: /^Called$/ }) });
      await nameOf(2).locator("input").fill("Not a name");
      await nameOf(2).locator(".error").waitFor({ timeout: 10000 });
      await page.route("**/api/cron-preview", (route) => held.push(route));
      await cards.nth(0).getByRole("button", { name: "Remove step" }).click();
      if (!(await nameOf(1).locator(".error").count())) failures.push("automation steps: the bad name's error went when the step before it was removed");
      if (await nameOf(2).locator(".error").count()) failures.push("automation steps: removing a step moved another's error onto the step after it");
      await cards.nth(0).getByRole("button", { name: "Move down" }).click();
      if (!(await nameOf(2).locator(".error").count()) || (await nameOf(1).locator(".error").count())) failures.push("automation steps: moving a step left its error where it was");
    } catch (err) {
      failures.push(`automation steps: ${String(err).split("\n")[0]}`);
    } finally {
      await page.keyboard.press("Escape");
      await page.unroute("**/api/cron-preview");
      for (const route of held) await route.abort().catch(() => {});
    }
  }
  await context.close();
}
// A time zone that is off by half an hour: the hours the server groups by (UTC) are not the
// browser's local hours there, and the overview and logs charts found no requests at all. The
// requests the seeding made are in the last 24 hours, so both must show some.
{
  const context = await browser.newContext({ viewport: VIEWPORT, timezoneId: "Asia/Kolkata", bypassCSP: true, reducedMotion: "reduce" });
  const page = await context.newPage();
  page.on("pageerror", (e) => errors.push(`Asia/Kolkata: ${e}`));
  try {
    await page.goto(base + "/_/");
    await page.waitForSelector("input[type=password]");
    // (sign-ins are rate limited, 2 in 3 seconds: when one is refused, wait the window out)
    for (let attempt = 0; attempt < 4; attempt++) {
      await page.fill("input[type=email]", email);
      await page.fill("input[type=password]", password);
      await page.click("button[type=submit]");
      if (await page.waitForSelector(".sidebar", { timeout: 6000 }).then(() => true, () => false)) break;
      await page.waitForTimeout(3500);
    }
    await page.goto(`${base}/_/#/`);
    await page.waitForSelector(".hero-total", { timeout: 15000 });
    await page.waitForFunction(() => /\d/.test(document.querySelector(".hero-total").textContent), null, { timeout: 15000 });
    const requests = Number((await page.locator(".hero-total").innerText()).replace(/\D/g, "") || 0);
    if (!(requests > 0)) failures.push(`overview in Asia/Kolkata: ${requests} requests in the last 24 hours, the seeding made some`);
    // the list shows "Load more", not a page count: counting every matching log on each load
    // takes the server longer as the logs grow
    const listed = page.waitForRequest((r) => new URL(r.url()).pathname === "/api/logs", { timeout: 15000 });
    await page.goto(`${base}/_/#/logs`);
    if (new URL((await listed).url()).searchParams.get("skipTotal") !== "1") failures.push("logs: the list asks the server to count every matching log");
    await page.waitForSelector(".bars", { timeout: 15000 });
    const entries = Number((await page.locator(".bars").locator("xpath=..").locator("b").first().innerText()).replace(/\D/g, "") || 0);
    if (!(entries > 0)) failures.push(`logs in Asia/Kolkata: ${entries} entries in the last 48 hours, the seeding made some`);
    // 120 matching logs: "Load more" is there after each full page of 50 and gone after the
    // short last one. The server stores request logs in batches, a moment after the request.
    for (let i = 0; i < 120; i++) await api("GET", `/api/collections/load-more-probe-${i}`);
    const admin = (await api("POST", "/api/collections/_superusers/auth-with-password", { identity: email, password })).json.token;
    const probes = `/api/logs?perPage=1&filter=${encodeURIComponent("data.url ~ 'load-more-probe'")}`;
    for (let waited = 0; (await api("GET", probes, undefined, admin)).json.totalItems < 120; waited += 250) {
      if (waited >= 15000) throw new Error("the 120 probe requests were not logged within 15 s");
      await page.waitForTimeout(250);
    }
    await page.fill(".filter-box input", "data.url ~ 'load-more-probe'");
    await page.click(".filter-box button[type=submit]");
    const more = page.getByRole("button", { name: "Load more" });
    const rows = () => page.locator("tbody tr").count();
    await more.waitFor({ timeout: 15000 });
    if ((await rows()) !== 50) failures.push(`logs: ${await rows()} rows after the first page, expected 50`);
    await more.click();
    await page.waitForFunction(() => document.querySelectorAll("tbody tr").length === 100, null, { timeout: 15000 });
    await more.waitFor({ timeout: 15000 });
    await more.click();
    await more.waitFor({ state: "hidden", timeout: 15000 });
    const last = await rows();
    // (the list's own requests match the filter too, a few more than the 120)
    if (!(last >= 120 && last < 150)) failures.push(`logs: ${last} rows after the last page, expected 120 to 149`);
  } catch (err) {
    const seen = (await page.locator("body").innerText().catch(() => "")).replace(/\s+/g, " ").slice(0, 200);
    failures.push(`Asia/Kolkata: ${String(err).split("\n")[0]} (at ${page.url()}: ${seen})`);
  }
  await context.close();
}
// The shared overlays and hooks (lib/ui.js, lib/core.js), driven directly in the page: the
// modules are imported from where the page loaded them, so they share its Preact.
{
  const context = await browser.newContext({ viewport: VIEWPORT, bypassCSP: true });
  const page = await context.newPage();
  page.on("pageerror", (e) => errors.push(`components: ${e}`));
  await page.goto(base + "/_/");
  await page.waitForSelector("input[type=password]");
  try {
    const problems = await page.evaluate(async () => {
      const main = document.querySelector("script[type=module]").src;
      const ui = await import(new URL("lib/ui.js", main).href);
      const { html, render, useRef, useState, useClickOutside } = await import(new URL("lib/core.js", main).href);
      const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
      const mount = (vnode) => {
        const host = document.createElement("div");
        document.body.append(host);
        render(vnode, host);
        return () => {
          render(null, host);
          host.remove();
        };
      };
      const out = [];

      // a confirmation over an open modal: confirming plays the exit animation and answers true,
      // and the page stays locked until the last modal closes
      let closeOuter;
      const unmountOuter = mount(html`<${ui.Modal} onClose=${() => unmountOuter()}>
        ${(close) => ((closeOuter = close), html`<p>outer</p>`)}
      </${ui.Modal}>`);
      await wait(50);
      const answer = ui.confirmDialog({ title: "Sure?" });
      await wait(100);
      const buttons = [...document.querySelectorAll(".sheet-foot button")];
      buttons[buttons.length - 1].click();
      // a 0 ms timer runs before the 180 ms one that ends the animation, however slow the machine
      await wait(0);
      if (document.querySelectorAll(".backdrop.closing").length !== 1) out.push("confirmDialog: confirming removed the dialog without its exit animation");
      if ((await answer) !== true) out.push("confirmDialog: confirming didn't answer true");
      await wait(400);
      if (document.body.style.overflow !== "hidden") out.push("Modal: closing a confirmation over an open modal unlocked the page's scroll");
      closeOuter();
      await wait(400);
      if (document.body.style.overflow !== "") out.push("Modal: the page's scroll is still locked after every modal closed");
      // cancelling answers false
      const cancelled = ui.confirmDialog({ title: "Sure?" });
      await wait(100);
      document.querySelector(".sheet-foot button").click();
      if ((await cancelled) !== false) out.push("confirmDialog: cancelling didn't answer false");
      await wait(400);
      // Escape over a modal closes only the confirmation on top (answering false)
      let outerClosed = false;
      const unmountUnder = mount(html`<${ui.Modal} onClose=${() => (outerClosed = true)}><p>under</p></${ui.Modal}>`);
      await wait(50);
      const escaped = ui.confirmDialog({ title: "Sure?" });
      await wait(100);
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
      if ((await escaped) !== false) out.push("confirmDialog: Escape didn't answer false");
      await wait(400);
      if (outerClosed) out.push("Modal: Escape on a confirmation also closed the modal under it");
      unmountUnder();
      if (document.body.style.overflow !== "") out.push("Modal: the page's scroll is still locked after every modal closed");

      // a clipboard that refuses: no "Copied", and no unhandled rejection
      let unhandled = 0;
      const onUnhandled = (e) => {
        unhandled++;
        e.preventDefault();
      };
      window.addEventListener("unhandledrejection", onUnhandled);
      const clipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: () => Promise.reject(new Error("denied")) } });
      const unmountCopy = mount(html`<${ui.CopyButton} text="x" />`);
      document.querySelector(".icon-btn[aria-label=Copy]").click();
      await wait(100);
      if (document.querySelector(".icon-btn[aria-label=Copied]")) out.push("CopyButton: says Copied when the clipboard refused");
      if (unhandled) out.push("CopyButton: the clipboard's refusal is an unhandled rejection");
      window.removeEventListener("unhandledrejection", onUnhandled);
      unmountCopy();
      // a copy still pending when the button goes: nothing is scheduled once it completes
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: () => wait(50) } });
      const unmountPending = mount(html`<${ui.CopyButton} text="x" />`);
      await wait(50); // (its effects run after the first paint, as before any real click)
      document.querySelector(".icon-btn[aria-label=Copy]").click();
      unmountPending();
      const schedule = window.setTimeout;
      let lateTimers = 0;
      window.setTimeout = (fn, ms, ...rest) => {
        if (ms === 1400) lateTimers++;
        return schedule(fn, ms, ...rest);
      };
      await wait(100);
      window.setTimeout = schedule;
      if (lateTimers) out.push("CopyButton: a copy that completed after the button went scheduled its reset timer");
      if (clipboard) Object.defineProperty(navigator, "clipboard", clipboard);
      else delete navigator.clipboard;

      // two open sheets: each dialog is labelled by its own title
      const unmountSheets = mount(html`
        <${ui.Modal} onClose=${() => {}}><${ui.SheetHead} title="First" /></${ui.Modal}>
        <${ui.Modal} onClose=${() => {}}><${ui.SheetHead} title="Second" /></${ui.Modal}>`);
      await wait(50);
      const ids = [...document.querySelectorAll(".sheet-head h2")].map((h) => h.id);
      if (new Set(ids).size !== ids.length) out.push(`SheetHead: two open sheets share the title id ${ids[0]}`);
      for (const dialog of document.querySelectorAll("[role=dialog]")) {
        const title = document.getElementById(dialog.getAttribute("aria-labelledby") || "");
        if (!title || !dialog.contains(title)) out.push("Modal: a sheet isn't labelled by its own title");
      }
      unmountSheets();
      if (document.body.style.overflow !== "") out.push("Modal: the page's scroll is still locked after the sheets closed");
      // a dialog whose title is replaced stays labelled
      const titleHost = document.createElement("div");
      document.body.append(titleHost);
      const sheetWith = (...titles) => html`<${ui.Modal} onClose=${() => {}}>${titles.map((t) => html`<${ui.SheetHead} key=${t} title=${t} />`)}</${ui.Modal}>`;
      render(sheetWith("Old", "New"), titleHost);
      await wait(50);
      render(sheetWith("New"), titleHost);
      await wait(50);
      const labelled = document.querySelector("[role=dialog]");
      if (!document.getElementById(labelled.getAttribute("aria-labelledby") || "")) out.push("Modal: a dialog lost its label when one of its titles went");
      render(null, titleHost);
      titleHost.remove();

      // the handler of the latest render runs, also when `active` didn't change
      const seen = [];
      function Probe() {
        const ref = useRef();
        const [count, setCount] = useState(0);
        useClickOutside(ref, () => seen.push(count), true);
        return html`<button ref=${ref} id="probe" onClick=${() => setCount(count + 1)}>more</button>`;
      }
      const unmountProbe = mount(html`<${Probe} />`);
      await wait(20);
      document.getElementById("probe").click();
      await wait(20);
      document.body.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
      if (seen.join() !== "1") out.push(`useClickOutside: an outside click ran the handler of an earlier render (it saw ${seen.join() || "nothing"}, not 1)`);
      unmountProbe();

      // the preview of a stored image asks for a size the server makes (a size the field doesn't
      // list is answered with the whole original file): 100x100, or 200x140 when it is listed
      const inputs = await import(new URL("pages/field-inputs.js", main).href);
      const previewSrc = async (thumbs) => {
        const unmountFile = mount(
          html`<${inputs.FileInput}
            field=${{ name: "photo", maxSelect: 1, thumbs, protected: false }}
            record=${{ id: "r1", collectionId: "c1", photo: "a.jpg" }}
            state=${{}}
            onChange=${() => {}}
          />`
        );
        await wait(20);
        const src = document.querySelector(".file-tile img.preview")?.getAttribute("src") || "";
        unmountFile();
        return src;
      };
      const plain = await previewSrc([]);
      if (!plain.includes("thumb=100x100")) out.push(`FileInput: a field with no listed thumbnail sizes previews with ${plain || "no image"}, not thumb=100x100`);
      const listed = await previewSrc(["200x140"]);
      if (!listed.includes("thumb=200x140")) out.push(`FileInput: a field that lists 200x140 previews with ${listed || "no image"}, not thumb=200x140`);
      return out;
    });
    failures.push(...problems);
  } catch (err) {
    failures.push(`components: ${String(err).split("\n")[0]}`);
  }
  await context.close();
}
await flows({ browser, base, api, email, password, viewport: VIEWPORT, failures, errors });
await edits({ browser, base, api, email, password, viewport: VIEWPORT, failures, errors });
await browser.close();
for (const e of errors) failures.push(`page error: ${e}`);
if (failures.length) {
  console.error(`\n${failures.length} problem(s):\n- ${failures.join("\n- ")}`);
  process.exit(1);
}
console.log(update ? "baselines written" : "dashboard checks passed");
