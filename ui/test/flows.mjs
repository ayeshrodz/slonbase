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
}
