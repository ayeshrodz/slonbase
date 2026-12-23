// Unsaved and unseen work: what a person can lose, or do twice, while requests are under way,
// pages are left and sessions end. Run by check.mjs after the flows (it makes collections of
// its own and changes settings).

export async function edits({ browser, base, api, email, password, viewport, failures, errors, only }) {
  const login = await api("POST", "/api/collections/_superusers/auth-with-password", { identity: email, password });
  const token = login.json.token;
  const call = async (method, url, body) => {
    const res = await api(method, url, body, token);
    if (res.status >= 300) throw new Error(`${method} ${url}: ${res.status} ${JSON.stringify(res.json)}`);
    return res.json;
  };
  const expect = (ok, message) => ok || failures.push(message);
  // (rate limits off: these sign in often)
  await call("PATCH", "/api/settings", { rateLimits: { enabled: false } });

  const signIn = async (page) => {
    await page.waitForLoadState("networkidle");
    await page.fill("input[type=email]", email);
    await page.fill("input[type=password]", password);
    await page.click("button[type=submit]");
    await page.waitForSelector(".sidebar");
  };
  const open = async (name, run) => {
    if (only && !name.includes(only)) return;
    const context = await browser.newContext({ viewport, bypassCSP: true, reducedMotion: "reduce" });
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    page.on("pageerror", (e) => errors.push(`${name}: ${e}`));
    try {
      await page.goto(base + "/_/");
      await signIn(page);
      await run(page, context);
    } catch (err) {
      failures.push(`${name}: ${String(err).split("\n")[0]}`);
    }
    await context.close();
  };
  // (within the page, as a link does: the dashboard isn't loaded again)
  const visit = async (page, hash) => {
    await page.evaluate((h) => (location.hash = h), hash);
    await page.waitForLoadState("networkidle");
  };
  // holds back the requests that match until released; `seen` counts them
  const hold = async (page, pattern, method) => {
    const held = { seen: 0 };
    let release;
    const gate = new Promise((resolve) => (release = resolve));
    await page.route(pattern, async (route) => {
      if (method && route.request().method() !== method) return route.fallback();
      held.seen++;
      await gate;
      await route.fallback();
    });
    held.release = release;
    return held;
  };
  const make = async (name, fields = [{ name: "title", type: "text" }], records = []) => {
    await call("POST", "/api/collections", { name, fields });
    const made = [];
    for (const record of records) made.push(await call("POST", `/api/collections/${name}/records`, record));
    return made;
  };
  const total = async (name) => (await call("GET", `/api/collections/${name}/records`)).totalItems;
  const rows = (page) => page.locator("tbody tr[data-row]");
  const input = (page, name) => page.locator(".record-fields .field", { hasText: name }).locator("input, textarea").first();
  const button = (page, name) => page.getByRole("button", { name, exact: true });

  // ------------------------------------------------------------------ a selection
  await make("picked", undefined, Array.from({ length: 25 }, (_, i) => ({ title: `t${String(i).padStart(2, "0")}` })));
  await open("selection", async (page) => {
    await visit(page, "/data/picked/records");
    const bar = page.locator(".bulkbar");
    const selectFirst = async () => {
      await rows(page).first().getByRole("checkbox").click();
      await bar.waitFor();
    };
    const cleared = async (after) => {
      await bar.waitFor({ state: "detached", timeout: 3000 }).catch(() => {});
      expect((await bar.count()) === 0, `selection: kept after ${after}`);
      if (await bar.count()) await bar.getByRole("button", { name: "Clear" }).click();
    };
    await selectFirst();
    await page.locator("th.sortable", { hasText: "title" }).click();
    await cleared("a change of sort order");
    await selectFirst();
    await page.getByLabel("Records per page").selectOption("20");
    await cleared("a change of page size");
    // a record that leaves the page (someone else deletes it) isn't deleted later with the rest
    await selectFirst();
    const first = (await call("GET", "/api/collections/picked/records?sort=title&perPage=1")).items[0];
    await call("DELETE", `/api/collections/picked/records/${first.id}`);
    await cleared("the record left the list");
    // the last page, emptied
    await button(page, "2").click();
    await page.waitForFunction(() => document.querySelectorAll("tbody tr[data-row]").length === 4);
    await page.getByRole("checkbox", { name: "Select all" }).click();
    await bar.getByRole("button", { name: "Delete" }).click();
    await page.getByRole("dialog").getByRole("button", { name: "Delete" }).click();
    await page.waitForFunction(() => document.querySelectorAll("tbody tr[data-row]").length === 20, null, { timeout: 5000 }).catch(() => {});
    expect((await rows(page).count()) === 20, "selection: the last page emptied doesn't go to the one before");
    expect((await page.getByText("No records yet").count()) === 0, "selection: an emptied last page reads as an empty collection");
  });

  // ------------------------------------------------------------------ rules and JSON
  await make("ruled", [{ name: "meta", type: "json" }], [{ meta: { a: 1 } }]);
  await call("PATCH", "/api/collections/ruled", { listRule: "id != ''" });
  await open("emptied rule", async (page) => {
    await visit(page, "/data/ruled/rules");
    const card = page.locator(".rule-card", { hasText: "List & search" });
    const rule = card.locator("textarea");
    await rule.click();
    await rule.press("Control+a");
    await rule.press("Backspace");
    expect((await rule.count()) === 1, "emptied rule: its editor closes");
    expect((await card.getByRole("button", { name: "Custom" }).getAttribute("class")) === "on", "emptied rule: another choice is selected");
    expect(/everyone|anyone/i.test(await card.locator(".rule-open").innerText({ timeout: 1000 }).catch(() => "")), "emptied rule: nothing says it is open to everyone");
    await rule.pressSequentially("id = 'x'", { timeout: 2000 });
    await button(page, "Save changes").click();
    await button(page, "Save changes").waitFor({ state: "hidden" });
    expect((await call("GET", "/api/collections/ruled")).listRule === "id = 'x'", "emptied rule: the new rule isn't stored");
    await card.getByRole("button", { name: "Everyone" }).click();
    expect((await rule.count()) === 0, "emptied rule: Everyone keeps the editor");
  });
  await open("invalid JSON", async (page) => {
    await visit(page, "/data/ruled/records");
    await rows(page).first().click();
    const meta = input(page, "meta");
    const writes = [];
    page.on("request", (r) => ["POST", "PATCH"].includes(r.method()) && r.url().includes("/records") && writes.push(r.url()));
    await meta.fill('{"a": 2,}');
    await button(page, "Save").click({ timeout: 2000 });
    await page.waitForTimeout(400);
    expect(writes.length === 0, "invalid JSON: the record is saved anyway");
    expect((await page.locator(".record-fields .error", { hasText: "JSON" }).count()) === 1, "invalid JSON: the field has no error");
    await meta.fill('{"a": 2}');
    await button(page, "Save").click();
    await page.locator(".record-fields").waitFor({ state: "hidden" });
    expect((await call("GET", "/api/collections/ruled/records")).items[0].meta.a === 2, "invalid JSON: the corrected value isn't stored");
  });


  // ------------------------------------------------------------------ saving once
  await make("once");
  for (const [how, save] of [
    ["two clicks", async (page) => {
      const create = button(page, "Create record");
      await create.click();
      await create.click({ force: true, timeout: 1000 }).catch(() => {});
      expect(await create.isDisabled(), "saving once: the button of a running save is active");
    }],
    ["a repeated shortcut", async (page) => {
      await page.keyboard.press("Control+Enter");
      await page.keyboard.press("Control+Enter");
      await page.keyboard.press("Control+Enter");
    }],
    ["a repeated Enter", async (page) => {
      await input(page, "title").press("Enter");
      await page.keyboard.press("Enter");
    }],
  ]) {
    await open(`saving once: ${how}`, async (page) => {
      await visit(page, "/data/once/records/new");
      await input(page, "title").fill(how);
      const held = await hold(page, "**/api/collections/once/records", "POST");
      await save(page);
      await page.waitForTimeout(300);
      held.release();
      await page.locator(".record-fields").waitFor({ state: "hidden" });
      await page.waitForLoadState("networkidle");
      const made = (await call("GET", "/api/collections/once/records")).items.filter((r) => r.title === how).length;
      expect(held.seen === 1 && made === 1, `saving once: ${how} sent ${held.seen} requests and made ${made} records`);
    });
  }

}
