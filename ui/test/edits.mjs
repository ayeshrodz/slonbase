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

  const signIn = async (page, as = email) => {
    await page.waitForLoadState("networkidle");
    await page.fill("input[type=email]", as);
    await page.fill("input[type=password]", password);
    const listed = page.waitForResponse((r) => r.url().includes("/api/collections?"));
    // (a sign-in that fails is reported by the wait below, not as an unhandled rejection)
    listed.catch(() => {});
    await page.click("button[type=submit]");
    await page.waitForSelector(".sidebar");
    // the dashboard has its list of collections: answered later, it could already have what a
    // check then changes elsewhere
    await (await listed).finished();
  };
  const open = async (name, run, as) => {
    if (only && !name.includes(only)) return;
    const context = await browser.newContext({ viewport, bypassCSP: true, reducedMotion: "reduce" });
    // interception is on from the start: switched on by a later route, a request sent straight
    // after (by a key press, which waits for nothing) can get past it
    await context.route("**/*", (route) => route.fallback());
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    page.on("pageerror", (e) => errors.push(`${name}: ${e}`));
    try {
      await page.goto(base + "/_/");
      await signIn(page, as);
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


  // ------------------------------------------------------------------ a slow save
  const [one, two] = await make("slow", undefined, [{ title: "one" }, { title: "two" }]);
  // closes the editor with Escape, discarding what it asks about
  const leaveEditor = async (page) => {
    await page.keyboard.press("Escape");
    const discard = button(page, "Discard changes");
    await discard.or(page.locator(".app:not(:has(.record-fields))")).first().waitFor({ timeout: 2000 }).catch(() => {});
    if (await discard.count()) await discard.click();
    await page.locator(".record-fields").waitFor({ state: "detached" });
  };
  await open("slow save: another record opened meanwhile", async (page) => {
    await visit(page, `/data/slow/records/${one.id}`);
    await input(page, "title").fill("one, saved");
    const held = await hold(page, `**/api/collections/slow/records/${one.id}`, "PATCH");
    await button(page, "Save").click();
    await leaveEditor(page);
    await visit(page, `/data/slow/records/${two.id}`);
    await input(page, "title").fill("two, typed");
    const answered = page.waitForResponse((r) => r.request().method() === "PATCH");
    held.release();
    await answered;
    await page.waitForTimeout(500);
    expect((await page.locator(".record-fields").count()) === 1, "slow save: its end closed another record's editor");
    expect((await input(page, "title").inputValue({ timeout: 1000 }).catch(() => "")) === "two, typed", "slow save: the other record's edits are gone");
    expect(page.url().endsWith(two.id), `slow save: it left the page at ${page.url()}`);
    await page.getByRole("cell", { name: "one, saved" }).waitFor({ timeout: 3000 }).catch(() => failures.push("slow save: the list doesn't show what was saved"));
  });
  await open("slow save: typing during it", async (page) => {
    await visit(page, `/data/slow/records/${two.id}`);
    const title = input(page, "title");
    await title.fill("two, saved");
    const held = await hold(page, `**/api/collections/slow/records/${two.id}`, "PATCH");
    await button(page, "Save and keep editing").click();
    // either the form is locked until the save ends, or what is typed stays
    const typed = await title
      .click({ timeout: 1000 })
      .then(() => page.keyboard.type(" and more"))
      .then(() => title.inputValue())
      .catch(() => "");
    held.release();
    await button(page, "Save and keep editing").and(page.locator(":not(.loading)")).waitFor();
    await page.waitForTimeout(300);
    const shown = await title.inputValue();
    expect(typed === "two, saved" || typed === "" || shown === typed, `slow save: "${typed}" typed during it was replaced by "${shown}"`);
    await title.fill("two, again", { timeout: 2000 });
  });


  // ------------------------------------------------------------------ leaving unsaved edits
  await make("kept", [{ name: "title", type: "text" }, { name: "body", type: "text" }], [{ title: "kept" }]);
  const keep = async (page, how) => {
    const stay = button(page, "Keep editing");
    await stay.waitFor({ timeout: 2000 }).catch(() => failures.push(`leaving: ${how} doesn't ask`));
    if (await stay.count()) await stay.click();
    await stay.waitFor({ state: "detached" });
  };
  await open("leaving: the record editor", async (page) => {
    await visit(page, "/data/kept/records");
    await rows(page).first().click();
    await input(page, "title").fill("edited");
    for (const [how, leave] of [
      ["Escape", () => page.keyboard.press("Escape")],
      ["a click beside it", () => page.mouse.click(20, 400)],
      ["Cancel", () => button(page, "Cancel").click()],
      ["the close button", () => page.getByRole("dialog").getByRole("button", { name: "Close" }).click()],
      ["the browser's back button", () => page.goBack()],
      ["another page", () => page.evaluate(() => (location.hash = "#/logs"))],
    ]) {
      await leave();
      await keep(page, how);
      expect((await input(page, "title").inputValue({ timeout: 1000 }).catch(() => "")) === "edited", `leaving: ${how} loses the edit`);
    }
    const prevented = () => page.evaluate(() => !window.dispatchEvent(new Event("beforeunload", { cancelable: true })));
    expect(await prevented(), "leaving: closing the tab doesn't ask");
    await page.keyboard.press("Escape");
    await button(page, "Discard changes").click();
    await page.locator(".record-fields").waitFor({ state: "detached" });
    expect(!(await prevented()), "leaving: closing the tab asks with nothing unsaved");
    // a new record without input closes at once
    await button(page, "New record").click();
    await page.locator(".record-fields").waitFor();
    await page.keyboard.press("Escape");
    await page.locator(".record-fields").waitFor({ state: "detached", timeout: 2000 });
  });
  await open("leaving: the collection editor", async (page) => {
    await visit(page, "/data/kept/settings");
    const name = page.locator(".card", { hasText: "General" }).locator("input").first();
    await name.fill("renamed");
    await page.locator(".side-nav").getByRole("link", { name: "Overview" }).click();
    await keep(page, "leaving a collection's settings");
    expect((await name.inputValue({ timeout: 1000 }).catch(() => "")) === "renamed", "leaving: the collection's edit is gone");
    await page.locator(".side-nav").getByRole("link", { name: "Overview" }).click();
    await button(page, "Discard changes").click();
    await page.waitForFunction(() => location.hash === "#/");
  });
  await open("leaving: settings and mail templates", async (page) => {
    await visit(page, "/settings/general");
    const name = page.getByLabel("Application name");
    await name.fill("Renamed");
    await page.locator(".side-nav").getByRole("link", { name: "Logs" }).click();
    await keep(page, "leaving the settings");
    expect((await name.inputValue({ timeout: 1000 }).catch(() => "")) === "Renamed", "leaving: the settings' edit is gone");
    await button(page, "Discard").click();
    await visit(page, "/settings/mail");
    const group = page.locator(".mail-group").first();
    await group.getByRole("button", { name: "Verification" }).click();
    await page.getByLabel("Subject").fill("Not saved yet");
    await group.getByRole("button", { name: "Password reset" }).click();
    await keep(page, "choosing another email");
    await page.locator(".side-nav").getByRole("link", { name: "Logs" }).click();
    await keep(page, "leaving an email template");
    expect((await page.getByLabel("Subject").inputValue({ timeout: 1000 }).catch(() => "")) === "Not saved yet", "leaving: the template's edit is gone");
  });
  await open("leaving: an automation", async (page) => {
    await visit(page, "/automations");
    await button(page, "New automation").click();
    await page.getByRole("dialog").locator("input").first().fill("Not saved yet");
    await page.keyboard.press("Escape");
    await keep(page, "closing an automation");
    await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).click();
    await button(page, "Discard changes").click();
    await page.locator(".sheet.drawer").waitFor({ state: "detached" });
  });
  await open("leaving: signing out", async (page) => {
    await visit(page, "/settings/general");
    await page.getByLabel("Application name").fill("Renamed");
    await page.getByRole("button", { name: "Account" }).click();
    await page.getByRole("button", { name: "Sign out" }).click();
    await keep(page, "signing out");
    expect((await page.locator(".sidebar").count()) === 1, "leaving: signed out after all");
  });

  await open("a removed field across tabs", async (page) => {
    await visit(page, "/data/kept/schema");
    const card = page.locator(".field-card").nth(2);
    await card.getByRole("button", { name: "Remove" }).click();
    const warning = page.getByText("Removing a field deletes its column");
    await warning.waitFor();
    await page.getByRole("tab", { name: "API rules" }).click();
    await page.getByRole("tab", { name: /Schema/ }).click();
    expect((await warning.count()) === 1, "removed field: the warning is gone after a change of tab");
    await button(page, "Restore").click({ timeout: 2000 });
    await button(page, "Save changes").waitFor({ state: "detached", timeout: 2000 }).catch(() => failures.push("removed field: restoring leaves the draft changed"));
  });

  // (an auth collection has every endpoint the tab can show; only one is open at a time)
  await call("POST", "/api/collections", { name: "accounts", type: "auth" });
  await open("the API tab shows slonbase's SDK", async (page) => {
    await visit(page, "/data/accounts/schema");
    await page.getByRole("tab", { name: "API", exact: true }).click();
    // (the tab loads on first use)
    await page.getByText("Call these endpoints").waitFor();
    expect((await page.locator("body").innerText()).includes("new Slonbase("), "API tab: no slonbase client");
    const rows = page.locator(".endpoint:has(.method)");
    const count = await rows.count();
    expect(count >= 10, `API tab: ${count} endpoints of an auth collection`);
    for (let i = 0; i < count; i++) {
      const code = page.locator("pre.code");
      if (i > 0) await rows.nth(i).click();
      const example = await code.innerText();
      expect(/\bsb\.(collection|realtime)\b/.test(example) && !/PocketBase|\bpb\./.test(example), `API tab: the example of endpoint ${i + 1} isn't for slonbase's SDK: ${example.slice(0, 60)}`);
    }
  });

  await open("leaving: discarding the settings keeps an email template's edits", async (page) => {
    await visit(page, "/settings/general");
    await page.getByLabel("Application name").fill("Not kept");
    await visit(page, "/settings/mail");
    await page.locator(".mail-group").first().getByRole("button", { name: "Verification" }).click();
    await page.getByLabel("Subject").fill("Still being written");
    await page.locator(".savebar", { hasText: "Unsaved settings" }).getByRole("button", { name: "Discard" }).click();
    expect((await page.getByLabel("Subject").inputValue({ timeout: 1000 }).catch(() => "")) === "Still being written", "leaving: discarding the settings drops the email template's edits");
  });
  await open("leaving: the back button keeps the history", async (page) => {
    await visit(page, "/");
    await visit(page, "/data/kept/records");
    await rows(page).first().click();
    await input(page, "title").fill("edited");
    for (const [how, leave] of [
      ["back", () => page.goBack()],
      ["back again", () => page.goBack()],
      ["a link", () => page.evaluate(() => (location.hash = "#/logs"))],
    ]) {
      await leave();
      await keep(page, how);
      await page.waitForTimeout(200);
    }
    await page.goBack();
    await button(page, "Discard changes").click();
    await page.waitForFunction(() => location.hash === "#/data/kept/records").catch(() => failures.push("history: discarding doesn't go back to the list"));
    await page.goBack();
    await page.waitForTimeout(500);
    const hash = await page.evaluate(() => location.hash);
    expect(hash === "#/", `history: the entry before the list is ${hash}`);
  });
  await open("leaving: a hook file's settings page", async (page) => {
    await page.route("**/api/extensions/settings", (route) =>
      route.fulfill({ json: [{ name: "shop", title: "Shop", fields: [{ name: "greeting", type: "text", label: "Greeting" }], values: { greeting: "hello" } }] })
    );
    await visit(page, "/settings/extensions");
    const greeting = page.getByLabel("Greeting");
    await greeting.fill("changed");
    await page.locator(".side-nav").getByRole("link", { name: "Logs" }).click();
    await keep(page, "leaving a hook file's settings");
    expect((await greeting.inputValue({ timeout: 1000 }).catch(() => "")) === "changed", "leaving: the hook file's settings are gone");
    await greeting.fill("hello");
    await page.locator(".side-nav").getByRole("link", { name: "Logs" }).click();
    await page.getByRole("heading", { name: "Logs" }).waitFor({ timeout: 2000 });
  });
  await open("leaving: a copy of an edited record", async (page) => {
    await visit(page, "/data/kept/records");
    await rows(page).first().click();
    await input(page, "title").fill("for the copy");
    await page.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Duplicate" }).click();
    await button(page, "Discard changes").click();
    await page.getByRole("heading", { name: "New kept record" }).waitFor();
    await button(page, "Keep editing").waitFor({ state: "detached" });
    await page.keyboard.press("Escape");
    await keep(page, "closing a copy that holds the edits");
    expect((await input(page, "title").inputValue({ timeout: 1000 }).catch(() => "")) === "for the copy", "leaving: the copy with the edits is closed away");
  });

  await open("leaving: a question keeps the shortcuts", async (page) => {
    const writes = [];
    page.on("request", (r) => r.method() === "PATCH" && writes.push(r.url()));
    const shortcuts = async (keys, what) => {
      const stay = button(page, "Keep editing");
      await stay.waitFor();
      for (const key of keys) await page.keyboard.press(key);
      await page.waitForTimeout(500);
      expect(!writes.length, `question: a shortcut saves ${what} while it asks`);
      expect((await stay.count()) === 1, `question: a shortcut answers it over ${what}`);
      await keep(page, what);
    };
    await visit(page, "/data/kept/records");
    await rows(page).first().click();
    await input(page, "title").fill("not to be saved");
    await page.keyboard.press("Escape");
    await shortcuts(["Control+Enter", "Control+s"], "the record editor");
    await page.keyboard.press("Escape");
    await button(page, "Discard changes").click();
    await page.locator(".record-fields").waitFor({ state: "detached" });
    await visit(page, "/data/kept/settings");
    await page.locator(".card", { hasText: "General" }).locator("input").first().fill("renamed");
    await page.locator(".side-nav").getByRole("link", { name: "Overview" }).click();
    await shortcuts(["Control+s"], "the collection editor");
  });
  await open("leaving: back after an entry of the same address", async (page) => {
    await visit(page, "/data/kept/settings");
    await page.getByRole("tab", { name: "Settings" }).click();
    await page.goBack();
    await page.waitForTimeout(200);
    await visit(page, "/data/ruled/rules");
    await page.locator(".rule-card", { hasText: "Create" }).getByRole("button", { name: "Everyone" }).click();
    await page.goBack();
    await keep(page, "going back past an entry of the same address");
    await page.waitForTimeout(200);
    const hash = await page.evaluate(() => location.hash);
    expect(hash === "#/data/ruled/rules", `history: after "Keep editing" the address is ${hash}`);
  });
  await call("PATCH", "/api/collections/kept", { listRule: "" });
  await open("leaving: discarding a rule", async (page) => {
    await visit(page, "/data/kept/rules");
    const card = page.locator(".rule-card", { hasText: "List & search" });
    await card.getByRole("button", { name: "Custom" }).click();
    await button(page, "Discard").click();
    await button(page, "Save changes").waitFor({ state: "detached" });
    expect((await card.locator("textarea").count()) === 0, "discard: a rule stays on Custom");
  });
  await open("a removed field's edits", async (page) => {
    await visit(page, "/data/kept/schema");
    const card = page.locator(".field-card").nth(2);
    const name = card.getByLabel("Field name");
    await name.fill("renamed");
    await card.getByRole("button", { name: "Remove" }).click();
    await page.getByRole("tab", { name: "API rules" }).click();
    await page.getByRole("tab", { name: /Schema/ }).click();
    await button(page, "Restore").click({ timeout: 2000 });
    const restored = await page.locator(".field-card").nth(2).getByLabel("Field name").inputValue();
    expect(restored === "renamed", `removed field: restored as "${restored}", without its edits`);
  });
  await open("leaving: the settings for the old cron jobs address", async (page) => {
    await visit(page, "/settings/general");
    await page.getByLabel("Application name").fill("Renamed");
    await page.evaluate(() => (location.hash = "#/settings/crons"));
    await keep(page, "the old address of the cron jobs");
  });

  // a session revoked while a record is being edited
  const other = "leaver@example.com";
  const leaver = await call("POST", "/api/collections/_superusers/records", { email: other, password, passwordConfirm: password });
  const revoke = () => call("POST", `/api/collections/_superusers/records/${leaver.id}/revoke-tokens`, {});
  await open("session ended", async (page, context) => {
    await visit(page, "/data/kept/records");
    await rows(page).first().click();
    await input(page, "title").fill("typed before the end");
    await revoke();
    // (the status bar asks every 30 seconds, and is the first to hear)
    await page.getByText("Your session ended").waitFor({ timeout: 35000 });
    // the pages behind don't hear the shortcuts
    const sent = [];
    page.on("request", (r) => r.method() !== "GET" && r.url().includes("/kept/records") && sent.push(`${r.method()} ${r.headers().authorization ? "signed in" : "as a guest"}`));
    const shortcuts = async (where) => {
      await page.keyboard.press("Control+Enter");
      await page.keyboard.press("Escape");
      await page.keyboard.press("Control+k");
      await page.waitForTimeout(500);
      expect(!sent.length, `session ended: a shortcut ${where} sends ${sent}`);
      expect((await button(page, "Keep editing").count()) === 0 && (await page.locator(".palette").count()) === 0, `session ended: a shortcut ${where} reaches the pages`);
    };
    await page.mouse.click(5, 5);
    await shortcuts("on the sign-in form");
    await page.getByRole("link", { name: "Forgot?" }).click();
    await button(page, "Keep editing").waitFor();
    await page.waitForTimeout(300);
    await page.keyboard.press("Control+Enter");
    await page.keyboard.press("Escape");
    await button(page, "Keep editing").waitFor({ state: "detached", timeout: 2000 }).catch(async () => {
      failures.push("session ended: Escape doesn't close a question");
      await button(page, "Keep editing").click();
      await button(page, "Keep editing").waitFor({ state: "detached" });
    });
    expect(!sent.length, `session ended: a shortcut over a question sends ${sent}`);
    // another account signs in, in another tab
    const second = await context.newPage();
    await second.goto(base + "/_/");
    await signIn(second);
    await second.waitForSelector(".sidebar");
    await page.getByText("made with another account").waitFor({ timeout: 4000 });
    await shortcuts("under another account");
    await button(page, "Sign in with the other account").click();
    await second.close();
    await page.fill("input[type=email]", other);
    await page.fill("input[type=password]", password);
    await button(page, "Sign in").click();
    await page.getByText("Your session ended").waitFor({ state: "detached" });
    expect((await input(page, "title").inputValue({ timeout: 2000 }).catch(() => "")) === "typed before the end", "session ended: the draft is gone");
    await button(page, "Save").click();
    await page.locator(".record-fields").waitFor({ state: "detached" });
    expect((await call("GET", "/api/collections/kept/records")).items[0].title === "typed before the end", "session ended: the draft can't be saved");
    // with nothing to lose, the sign-in page says so
    await revoke();
    await page.evaluate(() => (location.hash = "#/logs"));
    await page.getByText("Your session ended").waitFor({ timeout: 4000 });
    expect((await page.locator(".sidebar").count()) === 0, "session ended: the pages stay with nothing unsaved");
  }, other);


  // ------------------------------------------------------------------ signing out during a refresh
  const signOut = async (page) => {
    await page.getByRole("button", { name: "Account" }).click();
    await page.getByRole("button", { name: "Sign out" }).click();
    await page.locator("input[type=password]").waitFor();
  };
  const stored = (page) => page.evaluate(() => localStorage.getItem("slonbase.auth"));
  // (a token this short is renewed as soon as the dashboard opens)
  const { authToken } = await call("GET", "/api/collections/_superusers");
  await call("PATCH", "/api/collections/_superusers", { authToken: { duration: 1800 } });
  try {
    for (const tabs of [1, 2]) {
      await open(`refresh and sign-out, ${tabs} tab(s)`, async (page, context) => {
        const second = tabs === 2 ? await context.newPage() : page;
        if (tabs === 2) {
          await second.goto(base + "/_/");
          await second.waitForSelector(".sidebar");
        }
        const held = await hold(page, "**/_superusers/auth-refresh", "POST");
        await page.reload();
        await page.waitForSelector(".sidebar");
        for (let i = 0; i < 40 && !held.seen; i++) await page.waitForTimeout(100);
        expect(held.seen > 0, "refresh: none was started");
        await signOut(second);
        const answered = page.waitForResponse("**/_superusers/auth-refresh");
        held.release();
        await answered;
        await page.waitForTimeout(500);
        expect((await page.locator(".sidebar").count()) === 0, `refresh: its answer signs back in (${tabs} tab(s))`);
        expect((await stored(page)) === null, `refresh: its answer is stored after the sign-out (${tabs} tab(s))`);
      });
    }
    await open("a sign-out in another tab", async (page, context) => {
      const second = await context.newPage();
      await second.goto(base + "/_/");
      await second.waitForSelector(".sidebar");
      await signOut(second);
      await page.locator("input[type=password]").waitFor({ timeout: 3000 }).catch(() => failures.push("refresh: another tab stays signed in after a sign-out"));
    });
  } finally {
    await call("PATCH", "/api/collections/_superusers", { authToken });
  }


  // ------------------------------------------------------------------ settings saved by others
  const settings = () => call("GET", "/api/settings");
  const saveSettings = async (page) => {
    await button(page, "Save settings").click();
    await button(page, "Save settings").waitFor({ state: "detached" });
  };
  await open("settings changed elsewhere", async (page) => {
    await visit(page, "/settings/general");
    const name = page.getByLabel("Application name");
    await name.fill("Named here");
    await call("PATCH", "/api/settings", { meta: { senderName: "Set elsewhere" } });
    await saveSettings(page);
    const { meta } = await settings();
    expect(meta.appName === "Named here" && meta.senderName === "Set elsewhere", `settings: saving undid a change made elsewhere (${meta.appName}, ${meta.senderName})`);

    // what an import changes is in the form, and stays after the next save
    await visit(page, "/settings/transfer");
    const exported = await settings();
    exported.meta.appName = "From a file";
    await page.locator(".card", { hasText: "Every setting" }).locator("input[type=file]").setInputFiles({ name: "s.json", mimeType: "application/json", buffer: Buffer.from(JSON.stringify(exported)) });
    await button(page, "Apply").click();
    await page.getByText("Settings applied").waitFor();
    await visit(page, "/settings/general");
    expect((await name.inputValue()) === "From a file", `settings: after an import the form shows "${await name.inputValue()}"`);
    await page.getByLabel("Application URL").fill("https://example.com");
    await saveSettings(page);
    expect((await settings()).meta.appName === "From a file", "settings: a save after an import undid it");

    // Discard drops what was typed into a list, and leaving drops a previewed accent
    await visit(page, "/settings/security");
    const excluded = page.getByLabel("Never limit these IPs");
    const before = await excluded.inputValue();
    await excluded.fill(before + " , ,");
    await page.locator(".card", { hasText: "Maintenance" }).locator(".switch").first().click();
    await button(page, "Discard").click();
    expect((await excluded.inputValue()) === before, `settings: "Discard" leaves "${await excluded.inputValue()}" in a list`);
    await visit(page, "/settings/general");
    const accent = () => page.evaluate(() => document.documentElement.dataset.accent);
    const saved = await accent();
    await page.locator(".accent-card[data-accent=ocean]").click();
    await page.evaluate(() => (location.hash = "#/logs"));
    await button(page, "Discard changes").click();
    await page.getByRole("heading", { name: "Logs" }).waitFor();
    expect((await accent()) === saved, `settings: the previewed accent stays after leaving (${await accent()})`);
  });

  await open("settings: an accent picked while another is saved", async (page) => {
    await visit(page, "/settings/general");
    const accent = () => page.evaluate(() => document.documentElement.dataset.accent);
    await page.locator(".accent-card[data-accent=ocean]").click();
    const held = await hold(page, "**/api/settings", "PATCH");
    await button(page, "Save settings").click();
    await page.locator(".accent-card[data-accent=rose]").click();
    const answered = page.waitForResponse((r) => r.request().method() === "PATCH");
    held.release();
    await answered;
    await page.waitForTimeout(300);
    expect((await accent()) === "rose", `settings: the picked accent is rose, the shown one ${await accent()}`);
  });
  await open("settings: an import chosen while a save is under way", async (page) => {
    await visit(page, "/settings/general");
    await page.getByLabel("Application name").fill("Saved first");
    const exported = await settings();
    exported.meta.appName = "Imported after";
    let release;
    const gate = new Promise((resolve) => (release = resolve));
    let held = false;
    await page.route("**/api/settings", async (route) => {
      if (route.request().method() === "PATCH" && !held) {
        held = true;
        await gate;
      }
      await route.fallback();
    });
    await button(page, "Save settings").click();
    await page.evaluate(() => (location.hash = "#/settings/transfer"));
    await page.locator(".card", { hasText: "Every setting" }).locator("input[type=file]").setInputFiles({ name: "s.json", mimeType: "application/json", buffer: Buffer.from(JSON.stringify(exported)) });
    await button(page, "Apply").waitFor();
    release();
    await page.getByText("Settings saved").waitFor();
    await button(page, "Apply").click();
    await page.getByText("Settings applied").waitFor();
    await page.waitForTimeout(300);
    expect((await page.locator(".savebar", { hasText: "Unsaved settings" }).count()) === 0, "settings: an import leaves the values of an earlier save as unsaved edits");
  });

  await open("settings: a file applied while a save is under way", async (page) => {
    await visit(page, "/settings/general");
    await page.getByLabel("Application name").fill("Saved late");
    const exported = await settings();
    exported.meta.appName = "Applied later";
    let release;
    const gate = new Promise((resolve) => (release = resolve));
    let held = false;
    await page.route("**/api/settings", async (route) => {
      if (route.request().method() === "PATCH" && !held) {
        held = true;
        await gate;
      }
      await route.fallback();
    });
    await button(page, "Save settings").click();
    await page.evaluate(() => (location.hash = "#/settings/transfer"));
    await page.locator(".card", { hasText: "Every setting" }).locator("input[type=file]").setInputFiles({ name: "s.json", mimeType: "application/json", buffer: Buffer.from(JSON.stringify(exported)) });
    await button(page, "Apply").click();
    await page.waitForTimeout(500);
    release();
    await page.getByText("Settings applied").waitFor();
    await page.waitForTimeout(300);
    const name = (await settings()).meta.appName;
    expect(name === "Applied later", `settings: a file applied during a save ends as "${name}"`);
    expect((await page.locator(".savebar", { hasText: "Unsaved settings" }).count()) === 0, "settings: a late save answer shows the applied file as unsaved edits");
  });

  await call("PATCH", "/api/settings", { meta: { appName: "slonbase", appURL: "http://localhost:8090", accentColor: "" } });
  await call("POST", "/api/projects", { name: "uiedits", superuserEmail: email, superuserPassword: password });
  try {
    await open("a project's settings changed elsewhere", async (page) => {
      await visit(page, "/projects");
      await page.locator(".cc-card-name", { hasText: "uiedits" }).click();
      await page.getByRole("tab", { name: "Settings" }).click();
      const form = page.locator(".cc-settings");
      const name = form.locator(".field", { hasText: "Name" }).first().locator("input");
      await name.fill("Named here");
      await call("PATCH", "/api/projects/uiedits/settings", { meta: { senderName: "Set elsewhere" } });
      await page.keyboard.press("Escape");
      await keep(page, "closing a project's settings");
      await page.getByRole("tab", { name: "Overview" }).click();
      await keep(page, "another tab of a project");
      await form.getByRole("button", { name: "Save" }).click();
      await page.getByText("Saved uiedits").waitFor();
      const { meta } = await call("GET", "/api/projects/uiedits/settings");
      expect(meta.appName === "Named here" && meta.senderName === "Set elsewhere", `project settings: saving undid a change made elsewhere (${meta.appName}, ${meta.senderName})`);
    });
  } finally {
    await call("DELETE", "/api/projects/uiedits?confirm=uiedits&backup=false");
  }


  // ------------------------------------------------------------------ what an import would change
  await call("POST", "/api/collections", { name: "planned", fields: [{ name: "title", type: "text" }, { name: "extra", type: "text" }, { name: "count", type: "text" }], viewRule: "title != ''" });
  await call("POST", "/api/collections", { name: "voters", type: "auth" });
  await call("POST", "/api/collections", { name: "coded", type: "auth", passwordAuth: { enabled: false, identityFields: ["email"] }, otp: { enabled: true } });
  await call("POST", "/api/collections", { name: "logged", fields: [{ name: "title", type: "text" }], history: { rule: "", retentionDays: 30 } });
  await open("the import plan", async (page) => {
    await visit(page, "/settings/transfer");
    const planned = await call("GET", "/api/collections/planned");
    const voters = await call("GET", "/api/collections/voters");
    const box = page.getByLabel("The collections to import, as JSON");
    const row = (name) => page.locator(".import-plan tr", { has: page.locator("td b", { hasText: new RegExp(`^${name}$`) }) });
    const plan = async (list) => {
      await box.fill(JSON.stringify(list));
      await page.waitForLoadState("networkidle");
    };
    // as exported: nothing changes, with or without ids
    await plan([planned, voters]);
    // (the dashboard may still be loading its collections: until then each reads as new)
    await row("voters").filter({ hasText: "no change" }).waitFor().catch(() => {});
    expect((await row("planned").innerText()).includes("no change"), `import plan: an export reads as a change: ${await row("planned").innerText()}`);
    expect((await row("voters").innerText()).includes("no change"), `import plan: an auth export reads as a change: ${await row("voters").innerText()}`);
    for (const rule of ["listRule", "viewRule", "createRule", "updateRule", "deleteRule", "authRule", "manageRule"]) {
      const name = ["authRule", "manageRule"].includes(rule) ? "voters" : "planned";
      await plan([{ name, [rule]: "id = 'new'" }]);
      const text = await row(name).innerText();
      expect(text.includes(rule) && text.includes("id = 'new'"), `import plan: a changed ${rule} reads "${text}"`);
    }
    await plan([{ name: "planned", viewRule: "" }]);
    let text = await row("planned").innerText();
    expect(text.includes("title != ''") && text.includes("everyone"), `import plan: an opened rule doesn't show old and new: "${text}"`);
    // no ids: fields are matched by name, as the server does; one renamed by id keeps its data
    const [id, title, extra, count] = planned.fields;
    await plan([{ name: "planned", fields: [id, { ...title, name: "heading" }, { name: "count", type: "number" }] }]);
    text = await row("planned").innerText();
    expect(text.includes("title → heading"), `import plan: a rename by id reads "${text}"`);
    expect(text.includes("text → number"), `import plan: a change of type reads "${text}"`);
    expect(/− extra \(with (its|their) data\)/.test(text), `import plan: a removed field reads "${text}"`);
    await plan([{ id: "pbc_elsewhere", name: "PLANNED", fields: [id, { name: "title", type: "text" }] }]);
    text = await row("PLANNED").innerText();
    expect(text.includes("− extra, count"), `import plan: a collection matched by name reads "${text}"`);
    await button(page, "Import").click();
    const dialog = page.getByRole("dialog");
    await dialog.waitFor({ timeout: 3000 }).catch(() => failures.push("import plan: removing data isn't confirmed"));
    expect((await dialog.innerText({ timeout: 1000 }).catch(() => "")).includes("extra"), "import plan: the confirmation doesn't name the removed field");
    await dialog.getByRole("button", { name: "Cancel" }).click({ timeout: 1000 }).catch(() => {});
    expect((await call("GET", "/api/collections/planned")).fields.length === 4, "import plan: cancelled, but imported");
    // everything else a definition says is compared too
    await plan([{ name: "voters", otp: { ...voters.otp, enabled: true } }]);
    expect((await row("voters").innerText()).includes("otp"), "import plan: a changed sign-in option reads as no change");
    // a key left out of an option is what the server takes for it, not a blank
    await plan([{ name: "coded", passwordAuth: { identityFields: ["email"] } }]);
    expect((await row("coded").innerText()).includes("passwordAuth"), "import plan: password sign-in turned on reads as no change");
    // a history rule left out means superusers only, and a period for one that is off deletes
    await plan([{ name: "logged", history: { retentionDays: 30 } }]);
    expect((await row("logged").innerText()).includes("history"), "import plan: a history closed to everyone reads as no change");
    await plan([{ name: "planned", history: { retentionDays: 7 } }]);
    await button(page, "Import").click();
    await dialog.waitFor({ timeout: 3000 }).catch(() => {});
    expect((await dialog.innerText({ timeout: 1000 }).catch(() => "")).includes("history older than 7 days"), "import plan: history turned on with a period isn't named as a loss");
    await dialog.getByRole("button", { name: "Cancel" }).click({ timeout: 1000 }).catch(() => {});
    // a skipped definition isn't an unchanged one
    await plan([{ name: "_elsewhere", system: true }]);
    text = await page.locator(".card", { has: box }).innerText();
    expect(text.includes("skipped") && !text.includes("unchanged"), "import plan: a skipped collection is counted as unchanged");
  });


  // ------------------------------------------------------------------ late answers, long lists, large numbers
  const [apples] = await make("fruit", undefined, [{ title: "apple" }, { title: "banana" }]);
  await make("baskets", [{ name: "label", type: "text" }, { name: "fruit", type: "relation", collectionId: (await call("GET", "/api/collections/fruit")).id, maxSelect: 1 }], [{ label: "one" }]);
  // answers the requests whose address has `first` only after those that follow
  const address = (request) => decodeURIComponent(request.url().replace(/\+/g, " "));
  const late = async (page, pattern, first) => {
    let release;
    const gate = new Promise((resolve) => (release = resolve));
    await page.route(pattern, async (route) => {
      if (address(route.request()).includes(first)) await gate;
      await route.fallback();
    });
    return async () => {
      const answered = page.waitForResponse((r) => address(r).includes(first));
      release();
      await answered;
      await page.waitForTimeout(300);
    };
  };
  await open("late answers: the relation picker", async (page) => {
    await visit(page, "/data/baskets/records");
    await rows(page).first().click();
    await page.locator(".record-fields").waitFor();
    await page.locator(".record-fields button", { hasText: "Pick" }).click();
    const search = page.getByPlaceholder("Search", { exact: true });
    const picker = page.locator(".picker-list");
    await picker.getByText("banana").waitFor();
    const release = await late(page, "**/api/collections/fruit/records*", '~ "apple"');
    await search.fill("apple");
    await page.waitForTimeout(500);
    await search.fill("banana");
    await picker.getByText("apple").waitFor({ state: "detached" });
    await release();
    expect((await picker.innerText()).includes("banana") && !(await picker.innerText()).includes("apple"), `late answers: the picker shows ${await picker.innerText()}`);
    await page.route("**/api/collections/fruit/records*", (route) => route.fulfill({ status: 500, json: { message: "The search broke." } }));
    await search.fill("cherry");
    await page.waitForTimeout(800);
    expect((await picker.innerText()).includes("The search broke."), `late answers: a failed search reads "${await picker.innerText()}"`);
  });
  await open("late answers: the logs", async (page) => {
    await visit(page, "/logs");
    const filter = page.locator(".filter-box input");
    const release = await late(page, "**/api/logs?*", "987654");
    await filter.fill("data.status = 987654");
    await filter.press("Enter");
    await page.waitForTimeout(300);
    await filter.fill("");
    await filter.press("Enter");
    await page.waitForTimeout(500);
    await release();
    expect((await page.locator("table.grid tbody tr").count()) > 0, "late answers: the logs show an earlier search");
  });

  await open("a long list of collections", async (page) => {
    // (the server is asked for pages of 3, as it would be past 500)
    await page.route("**/api/collections?*", (route) => route.fallback({ url: route.request().url().replace("perPage=500", "perPage=3") }));
    await page.reload();
    await page.waitForSelector(".sidebar");
    await page.evaluate(() => (location.hash = "#/data/ruled/records"));
    await rows(page).first().waitFor({ timeout: 4000 }).catch(() => failures.push("long list: a collection past the first page reads as missing"));
  });

  // protected files, once the token that read them has expired
  const { fileToken } = await call("GET", "/api/collections/_superusers");
  await call("PATCH", "/api/collections/_superusers", { fileToken: { duration: 12 } });
  try {
    await make("vault", [{ name: "title", type: "text" }, { name: "photo", type: "file", maxSelect: 1, protected: true }]);
    const form = new FormData();
    const pixel = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==", "base64");
    form.append("title", "first");
    form.append("photo", new Blob([pixel], { type: "image/png" }), "pixel.png");
    await fetch(base + "/api/collections/vault/records", { method: "POST", headers: { authorization: token }, body: form });
    await open("protected thumbnails", async (page) => {
      await visit(page, "/data/vault/records");
      const thumb = page.locator("img.thumb");
      const loaded = () => thumb.evaluate((img) => img.complete && img.naturalWidth > 0);
      await page.waitForFunction(() => document.querySelector("img.thumb")?.naturalWidth > 0);
      const src = await thumb.getAttribute("src");
      await page.waitForTimeout(13000);
      await button(page, "Refresh").click();
      await page.waitForTimeout(1500);
      expect((await thumb.getAttribute("src")) !== src && (await loaded()), "protected thumbnails: the token isn't renewed with the list");
    });
  } finally {
    await call("PATCH", "/api/collections/_superusers", { fileToken });
  }

  // integers beyond what JavaScript holds exactly
  const big = "9007199254740993";
  await call("POST", "/api/collections", { name: "ledger", fields: [{ name: "title", type: "text" }, { name: "serial", type: "number", storage: "bigint" }, { name: "meta", type: "json" }] });
  const raw = async (url, init = {}) => (await fetch(base + url, { ...init, headers: { authorization: token, "content-type": "application/json" } })).text();
  await raw("/api/collections/ledger/records", { method: "POST", body: `{"title":"big","serial":${big},"meta":{"id":12345678901234567}}` });
  await open("large integers", async (page) => {
    await visit(page, "/data/ledger/records");
    await rows(page).first().waitFor();
    expect((await rows(page).first().innerText()).includes(big), `large integers: the list shows ${await rows(page).first().innerText()}`);
    await page.locator(".col-actions").nth(1).click();
    expect((await input(page, "serial").inputValue()) === big, `large integers: the editor shows ${await input(page, "serial").inputValue()}`);
    expect((await input(page, "meta").inputValue()).includes("12345678901234567"), `large integers: the JSON shows ${await input(page, "meta").inputValue()}`);
    await page.getByRole("button", { name: "More" }).click();
    await page.getByRole("button", { name: "Duplicate" }).click();
    await page.getByRole("heading", { name: "New ledger record" }).waitFor();
    await input(page, "title").fill("copy");
    await button(page, "Create record").click();
    await page.locator(".record-fields").waitFor({ state: "hidden" });
    const copy = await raw("/api/collections/ledger/records?filter=" + encodeURIComponent("title='copy'"));
    expect(copy.includes(`"serial":${big}`) && copy.includes('"id":12345678901234567'), `large integers: the copy is ${copy}`);
    // typed into JSON, kept too
    await rows(page).filter({ hasText: "copy" }).locator(".col-actions").click();
    await input(page, "meta").fill('{"id": 98765432109876543}');
    await button(page, "Save").click();
    await page.locator(".record-fields").waitFor({ state: "hidden" });
    const saved = await raw("/api/collections/ledger/records?filter=" + encodeURIComponent("title='copy'"));
    expect(saved.includes('"id":98765432109876543') && saved.includes(`"serial":${big}`), `large integers: the edited record is ${saved}`);
  });

  // ------------------------------------------------------------------ what doesn't load
  const broken = async (page, pattern) => {
    const state = { failing: true };
    await page.route(pattern, (route) => (state.failing && route.request().method() === "GET" ? route.fulfill({ status: 500, json: { message: "It broke.", data: {} } }) : route.fallback()));
    return state;
  };
  const retry = async (page, what, state, shown) => {
    const again = button(page, "Try again");
    await again.waitFor({ timeout: 3000 }).catch(() => failures.push(`${what}: no "Try again"`));
    if (!(await again.count())) return;
    state.failing = false;
    await again.click();
    await shown.waitFor({ timeout: 3000 }).catch(() => failures.push(`${what}: nothing after "Try again"`));
  };

  // no placeholder stays; other requests of the page may still be out, so theirs get time to go
  const settled = (page, without) =>
    page
      .locator(".overview .skeleton")
      .first()
      .waitFor({ state: "detached", timeout: 3000 })
      .catch(() => failures.push(`the overview: placeholders are left without ${without}`));

  const [flaky] = await make("flaky", undefined, [{ title: "once" }]);
  await open("a record that doesn't load", async (page) => {
    const state = await broken(page, new RegExp(`/api/collections/flaky/records/${flaky.id}(\\?|$)`));
    await visit(page, `/data/flaky/records/${flaky.id}`);
    await retry(page, "a record", state, page.locator(".record-fields"));
  });
  await open("an overview without its status", async (page) => {
    await visit(page, "/data");
    const state = await broken(page, "**/api/system/status*");
    await visit(page, "/");
    await retry(page, "the overview", state, page.locator(".hero-chart .area-chart"));
  });
  await open("settings that don't load", async (page) => {
    const state = await broken(page, "**/api/settings");
    await visit(page, "/settings/general");
    await retry(page, "the settings", state, page.getByLabel("Application name"));
  });

  await open("an overview without its figures", async (page) => {
    await visit(page, "/data");
    const status = await broken(page, "**/api/system/status*");
    await visit(page, "/");
    await button(page, "Try again").waitFor({ timeout: 3000 }).catch(() => {});
    await settled(page, "its status");
    status.failing = false;
    const counts = await broken(page, "**/api/collections/meta/counts*");
    await visit(page, "/data");
    await visit(page, "/");
    await page.waitForTimeout(300);
    await settled(page, "the counts");
    await retry(page, "the record counts", counts, page.locator(".coll-row-count", { hasText: /^\d/ }).first());
  });
  await open("collections that don't load", async (page) => {
    const state = await broken(page, /\/api\/collections\?/);
    await page.reload();
    await page.waitForSelector(".sidebar");
    await page.waitForTimeout(500);
    await settled(page, "the collections");
    await retry(page, "the collections", state, page.locator(".coll-row").first());
    state.failing = true;
    await page.evaluate(() => (location.hash = "/data/flaky/records"));
    await page.reload();
    await page.waitForSelector(".sidebar");
    await retry(page, "a link to a collection", state, rows(page).first());
  });
  await open("a record list that doesn't load", async (page) => {
    const state = await broken(page, "**/api/collections/flaky/records?*");
    await visit(page, "/data/flaky/records");
    await retry(page, "the record list", state, rows(page).first());
  });

  // ------------------------------------------------------------------ thumbnails
  await call("POST", "/api/collections", { name: "shots", fields: [{ name: "title", type: "text" }, { name: "images", type: "file", maxSelect: 4 }] });
  const png = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==", "base64");
  const upload = async (title, files) => {
    const form = new FormData();
    form.set("title", title);
    for (const [name, data, type] of files) form.append("images", new Blob([data], { type }), name);
    const res = await fetch(base + "/api/collections/shots/records", { method: "POST", headers: { authorization: token }, body: form });
    if (res.status >= 300) throw new Error(`upload: ${res.status} ${await res.text()}`);
  };
  for (const n of [1, 2, 3]) await upload(`photos ${n}`, [1, 2, 3].map((i) => [`p${i}.png`, png, "image/png"]));
  await upload("drawing", [["d.svg", '<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"/>', "image/svg+xml"]]);
  await open("thumbnails", async (page) => {
    const files = await hold(page, "**/api/files/**");
    await visit(page, "/");
    await page.evaluate(() => (location.hash = "/data/shots/records"));
    await rows(page).first().waitFor();
    await page.waitForTimeout(700);
    expect(files.seen > 0 && files.seen <= 2, `thumbnails: ${files.seen} asked for at once`);
    expect((await rows(page).filter({ hasText: "drawing" }).locator("img.thumb").count()) === 0, "thumbnails: one is asked of an SVG file");
    const asked = files.seen;
    await rows(page).filter({ hasText: "photos 1" }).locator(".col-actions").click();
    await page.locator(".record-fields").waitFor({ timeout: 3000 }).catch(() => failures.push("thumbnails: the record waits behind them"));
    files.release();
    await page.waitForTimeout(500);
    const list = await page.locator("tbody img.thumb[src]").count();
    expect(list <= asked, `thumbnails: ${list - asked} more asked for while a record is open`);
    await page.keyboard.press("Escape");
    await page.waitForFunction(() => document.querySelectorAll("tbody img.thumb[src]").length === 9, null, { timeout: 5000 }).catch(() => failures.push("thumbnails: the list doesn't fill after the record is closed"));
  });
}
