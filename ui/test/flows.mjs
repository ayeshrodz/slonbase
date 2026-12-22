// What people do on the dashboard, with real key presses and two places changing the same
// things: number and list inputs, saving a page loaded before something else changed, and the
// ways a superuser signs in. Run by check.mjs after the screen checks (it changes settings and
// collections).

export async function flows({ browser, base, api, email, password, viewport, failures, errors }) {
  const login = await api("POST", "/api/collections/_superusers/auth-with-password", { identity: email, password });
  const token = login.json.token;
  const call = async (method, url, body) => {
    const res = await api(method, url, body, token);
    if (res.status >= 300) throw new Error(`${method} ${url}: ${res.status} ${JSON.stringify(res.json)}`);
    return res.json;
  };
  const expect = (ok, message) => ok || failures.push(message);
  const collection = (name) => call("GET", `/api/collections/${name}`);
  const fieldNames = async (name) => (await collection(name)).fields.map((f) => f.name);
  // (rate limits off: this signs in often, and the settings are saved as a whole section)
  const { rateLimits } = await call("GET", "/api/settings");
  await call("PATCH", "/api/settings", { rateLimits: { ...rateLimits, enabled: false } });

  const open = async (name, run) => {
    const context = await browser.newContext({ viewport, bypassCSP: true, reducedMotion: "reduce" });
    const page = await context.newPage();
    page.setDefaultTimeout(10000);
    page.on("pageerror", (e) => errors.push(`${name}: ${e}`));
    try {
      await page.goto(base + "/_/");
      await run(page);
    } catch (err) {
      failures.push(`${name}: ${String(err).split("\n")[0]}`);
    }
    await context.close();
  };
  const signIn = async (page) => {
    // (idle now, before the dashboard's live connections: later waits are for this load)
    await page.waitForLoadState("networkidle");
    await page.fill("input[type=email]", email);
    await page.fill("input[type=password]", password);
    await page.click("button[type=submit]");
    await page.waitForSelector(".sidebar");
  };
  const visit = async (page, hash) => {
    await page.goto(`${base}/_/#${hash}`);
    await page.waitForLoadState("networkidle");
  };
  // one key at a time: setting the whole value at once hides what a key by key rewrite does
  const type = async (input, text) => {
    await input.click();
    await input.press("Control+a");
    await input.pressSequentially(text, { delay: 20 });
  };

  // a field's card in the schema editor (an input's value isn't an attribute to select by)
  const fieldCard = async (page, name) => {
    const names = page.locator(".field-name-input");
    await names.first().waitFor();
    return page.locator(".field-card").nth((await names.evaluateAll((inputs) => inputs.map((input) => input.value))).indexOf(name));
  };
  const hasField = (page, name) => page.waitForFunction((n) => [...document.querySelectorAll(".field-name-input")].some((input) => input.value === n), name);

  await call("POST", "/api/collections", {
    name: "probes",
    fields: [
      { name: "amount", type: "number" },
      { name: "place", type: "geoPoint" },
      { name: "upload", type: "file", maxSelect: 1 },
    ],
  });
  const probe = await call("POST", "/api/collections/probes/records", { amount: 1 });

  await open("number inputs", async (page) => {
    await signIn(page);
    const stored = () => call("GET", `/api/collections/probes/records/${probe.id}`);
    for (const [text, lon] of [["19.99", "-73.98"], ["-12.05", "0.5"], ["0.5", "-0.05"], ["-5", "12.5"]]) {
      await visit(page, `/data/probes/records`);
      await page.locator("tbody tr[data-row]").first().click();
      const amount = page.locator(".record-fields .field", { hasText: "amount" }).locator("input");
      const longitude = page.getByLabel("Longitude");
      await type(amount, text);
      await type(longitude, lon);
      expect((await amount.inputValue()) === text, `number inputs: "${text}" typed shows "${await amount.inputValue()}"`);
      expect((await longitude.inputValue()) === lon, `number inputs: longitude "${lon}" typed shows "${await longitude.inputValue()}"`);
      await page.getByRole("button", { name: "Save", exact: true }).click();
      await page.locator(".record-fields").waitFor({ state: "hidden" });
      const record = await stored();
      expect(record.amount === Number(text), `number inputs: "${text}" typed is stored as ${record.amount}`);
      expect(record.place.lon === Number(lon), `number inputs: longitude "${lon}" typed is stored as ${record.place.lon}`);
    }
    // an emptied input shows what will be saved once it is left
    await visit(page, `/data/probes/records`);
    await page.locator("tbody tr[data-row]").first().click();
    const amount = page.locator(".record-fields .field", { hasText: "amount" }).locator("input");
    await amount.click();
    await amount.press("Control+a");
    await amount.press("Backspace");
    expect((await amount.inputValue()) === "", "number inputs: an emptied input is filled while it has the focus");
    await page.getByLabel("Longitude").click();
    expect((await amount.inputValue()) === "0", `number inputs: an emptied input shows "${await amount.inputValue()}" once left, not the 0 it saves`);
  });

  await open("list inputs", async (page) => {
    await signIn(page);
    await visit(page, "/data/probes/schema");
    await (await fieldCard(page, "upload")).getByRole("button", { name: "Options" }).click();
    const types = page.getByLabel("Allowed types");
    await type(types, "image/png, image/jpeg");
    expect((await types.inputValue()) === "image/png, image/jpeg", `list inputs: the allowed types typed show "${await types.inputValue()}"`);
    await page.getByRole("button", { name: "Save changes" }).click();
    await page.getByRole("button", { name: "Save changes" }).waitFor({ state: "hidden" });
    const upload = (await collection("probes")).fields.find((f) => f.name === "upload");
    expect(upload.mimeTypes.join("|") === "image/png|image/jpeg", `list inputs: the allowed types are stored as ${JSON.stringify(upload.mimeTypes)}`);

    await visit(page, "/settings/security");
    const excluded = page.getByLabel("Never limit these IPs");
    const before = await excluded.inputValue();
    await type(excluded, "127.0.0.1, 10.0.0.0/8");
    expect((await excluded.inputValue()) === "127.0.0.1, 10.0.0.0/8", `list inputs: the IPs typed show "${await excluded.inputValue()}"`);
    await page.getByRole("button", { name: "Discard" }).click();
    expect((await excluded.inputValue()) === before, `list inputs: "Discard" leaves "${await excluded.inputValue()}"`);
  });

  await call("POST", "/api/collections", {
    name: "members",
    type: "auth",
    otp: { enabled: true, duration: 300, length: 8 },
    authToken: { duration: 90 },
  });

  // each page is loaded, then something else is added elsewhere, then the page saves
  await open("saving from a stale page: mail and token lifetimes", async (page) => {
    await signIn(page);
    await visit(page, "/settings/mail");
    const addField = async (name) => {
      const c = await collection("members");
      await call("PATCH", "/api/collections/members", { fields: [...c.fields, { name, type: "text" }] });
    };
    await addField("phone");
    const member = await call("POST", "/api/collections/members/records", { email: "member@example.com", password: "member-password", passwordConfirm: "member-password", phone: "555-0100" });
    const group = page.locator(".mail-group", { has: page.locator(".mail-group-label", { hasText: /^members$/ }) });
    for (const template of ["Verification", "One-time password"]) {
      await group.getByRole("button", { name: template }).click();
      await page.getByLabel("Subject").fill(`${template} for members`);
      await page.getByRole("button", { name: "Save template" }).click();
      await page.getByRole("button", { name: "Save template" }).and(page.locator(":disabled")).waitFor();
    }
    let c = await collection("members");
    expect(c.verificationTemplate.subject === "Verification for members", "stale mail page: the template wasn't saved");
    expect(c.otp.emailTemplate.subject === "One-time password for members", "stale mail page: the one-time password's template wasn't saved");
    expect(c.otp.enabled && c.otp.duration === 300, `stale mail page: saving a template changed the one-time password options to ${JSON.stringify({ ...c.otp, emailTemplate: undefined })}`);
    expect((await fieldNames("members")).includes("phone"), "stale mail page: saving a template dropped a field added since");

    await visit(page, "/settings/storage");
    const session = page.getByLabel("members: Session in minutes");
    await session.waitFor();
    await addField("city");
    const sent = [];
    page.on("request", (r) => r.method() === "PATCH" && sent.push(r.url()));
    await session.focus();
    await session.blur();
    await page.waitForTimeout(500);
    expect(sent.length === 0, "token lifetimes: leaving an untouched input saves");
    c = await collection("members");
    expect(c.authToken.duration === 90, `token lifetimes: leaving an untouched input made 90 seconds ${c.authToken.duration}`);
    await session.fill("30");
    await session.blur();
    await page.getByText("Saved.", { exact: true }).waitFor();
    c = await collection("members");
    expect(c.authToken.duration === 1800, `token lifetimes: 30 minutes are stored as ${c.authToken.duration} seconds`);
    expect((await fieldNames("members")).includes("city"), "stale storage page: saving a lifetime dropped a field added since");
    const record = await call("GET", `/api/collections/members/records/${member.id}`);
    expect(record.phone === "555-0100", "stale page: the added field's value is gone");
  });

  await open("saving from a stale page: the collection editor", async (page) => {
    await signIn(page);
    await visit(page, "/data/members/schema");
    const c = await collection("members");
    await call("PATCH", "/api/collections/members", { fields: [...c.fields, { name: "nickname", type: "text" }], viewRule: "id = @request.auth.id" });
    // a change of the fields, here, on top of the other one
    await (await fieldCard(page, "phone")).getByRole("button", { name: "Options" }).click();
    await page.getByLabel("Help text").fill("Mobile number");
    const save = page.getByRole("button", { name: "Save changes" });
    await save.click();
    const dialog = page.getByRole("dialog");
    await dialog.waitFor();
    const asked = await dialog.innerText();
    expect(asked.includes("nickname") && asked.includes("viewRule"), `stale editor: the question doesn't say what changed: ${asked}`);
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await dialog.waitFor({ state: "hidden" });
    expect(!(await collection("members")).fields.find((f) => f.name === "phone").help, "stale editor: cancelling saved");
    await save.click();
    await dialog.getByRole("button", { name: "Save my changes" }).click();
    await save.waitFor({ state: "hidden" });
    const after = await collection("members");
    const names = after.fields.map((f) => f.name);
    expect(names.includes("nickname"), "stale editor: saving dropped a field added since");
    expect(after.viewRule === "id = @request.auth.id", "stale editor: saving put back a rule changed since");
    expect(after.fields.find((f) => f.name === "phone").help === "Mobile number", "stale editor: the change made here wasn't saved");
    // the page now shows what is stored
    await hasField(page, "nickname");
  });

  await open("import with Replace after a collection was added", async (page) => {
    await signIn(page);
    await visit(page, "/settings/transfer");
    const all = (await call("GET", "/api/collections?perPage=500")).items.filter((c) => !c.system);
    const file = [...all, { name: "imported", type: "base", fields: [] }];
    await page.getByRole("button", { name: "Replace" }).click();
    await page.getByLabel("The collections to import, as JSON").fill(JSON.stringify(file));
    await page.waitForLoadState("networkidle");
    await call("POST", "/api/collections", { name: "invoices", fields: [{ name: "total", type: "number" }] });
    const run = page.getByRole("button", { name: "Import", exact: true });
    await run.click();
    // the new plan is shown before anything is done
    await page.locator(".import-plan", { hasText: "invoices" }).waitFor();
    await run.click();
    const dialog = page.getByRole("dialog");
    await dialog.waitFor();
    expect((await dialog.innerText()).includes("invoices"), "stale import: the confirmation doesn't name the collection added since");
    await dialog.getByRole("button", { name: "Cancel" }).click();
    expect((await api("GET", "/api/collections/invoices", undefined, token)).status === 200, "stale import: a collection added since was deleted");
  });
}
