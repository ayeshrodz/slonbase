// What people do on the dashboard, with real key presses and two places changing the same
// things: number and list inputs, saving a page loaded before something else changed, and the
// ways a superuser signs in. Run by check.mjs after the screen checks (it changes settings and
// collections).

import net from "node:net";

// a mail server that keeps what it is sent: the text of each message
async function mailbox() {
  const messages = [];
  const server = net.createServer((socket) => {
    let buffer = "";
    let data = null;
    socket.on("error", () => {});
    socket.write("220 localhost ESMTP\r\n");
    socket.on("data", (chunk) => {
      buffer += chunk.toString("latin1");
      let end;
      while ((end = buffer.indexOf("\r\n")) >= 0) {
        const line = buffer.slice(0, end);
        buffer = buffer.slice(end + 2);
        if (data) {
          if (line === ".") {
            // (quoted-printable, as far as a code and an id need)
            messages.push(data.join("\n").replace(/=\n/g, "").replace(/=3D/g, "="));
            data = null;
            socket.write("250 OK\r\n");
          } else data.push(line);
        } else if (/^DATA/i.test(line)) {
          data = [];
          socket.write("354 go on\r\n");
        } else if (/^QUIT/i.test(line)) socket.end("221 bye\r\n");
        else socket.write("250 OK\r\n");
      }
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  return { port: server.address().port, messages, close: () => server.close() };
}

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
    const listed = page.waitForResponse((r) => r.url().includes("/api/collections?"));
    // (a sign-in that fails is reported by the wait below, not as an unhandled rejection)
    listed.catch(() => {});
    await page.click("button[type=submit]");
    await page.waitForSelector(".sidebar");
    // the dashboard has its list of collections: answered later, it could already have what a
    // check then changes elsewhere
    await (await listed).finished();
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

  await open("an API key's expiry", async (page) => {
    await signIn(page);
    await visit(page, "/settings/users");
    await page.getByRole("button", { name: "New key", exact: true }).click();
    await page.getByLabel("Name").fill("nightly");
    const days = page.getByLabel("Expires after (days)");
    await days.fill("");
    await page.getByRole("button", { name: "Create key" }).click();
    await page.getByText("Must be between 0 (never) and 3650.").first().waitFor();
    expect((await call("GET", "/api/team")).apiKeys.length === 0, "API key: an empty expiry made a key that never expires");
    await days.fill("30");
    await page.getByRole("button", { name: "Create key" }).click();
    await page.getByText("Copy the key now").waitFor();
    const [key] = (await call("GET", "/api/team")).apiKeys;
    expect(Boolean(key.expires), "API key: 30 days made a key that never expires");
    await call("DELETE", `/api/team/keys/${key.id}`);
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
    // text typed the moment an editor opens stays (entered here as soon as the input is there)
    await group.getByRole("button", { name: "Password reset" }).waitFor();
    const kept = await page.evaluate(async () => {
      const group = [...document.querySelectorAll(".mail-group")].find((g) => g.querySelector(".mail-group-label").textContent === "members");
      [...group.querySelectorAll("button")].find((b) => b.textContent.includes("Password reset")).click();
      await new Promise((resolve) => queueMicrotask(resolve));
      const subject = document.querySelector(".mail-editor input");
      subject.value = "Typed at once";
      subject.dispatchEvent(new Event("input", { bubbles: true }));
      await new Promise((resolve) => setTimeout(resolve, 300));
      return subject.value;
    });
    expect(kept === "Typed at once", `mail editor: text typed as it opened was replaced by "${kept}"`);
    for (const template of ["Verification", "One-time password"]) {
      await group.getByRole("button", { name: template }).click();
      // (the text typed above isn't saved: leaving it is confirmed)
      if (template === "Verification") await page.getByRole("button", { name: "Discard changes" }).click();
      await page.getByLabel("Subject").fill(`${template} for members`);
      // (the button is disabled while it saves too: the answer says when it is done)
      await Promise.all([
        page.waitForResponse((r) => r.request().method() === "PATCH"),
        page.getByRole("button", { name: "Save template" }).click(),
      ]);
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

  await call("POST", "/api/collections", { name: "drafts", fields: ["a", "b", "c"].map((name) => ({ name, type: "text" })) });
  await open("saving from a stale page: the order of the fields and their errors", async (page) => {
    await signIn(page);
    await visit(page, "/data/drafts/schema");
    const options = async (name) => (await fieldCard(page, name)).getByRole("button", { name: "Options" }).click();
    const save = page.getByRole("button", { name: "Save changes" });
    const saveMine = async () => {
      await save.click();
      await page.getByRole("dialog").getByRole("button", { name: "Save my changes" }).click();
      await page.getByRole("dialog").waitFor({ state: "hidden" });
    };
    const own = async () => (await fieldNames("drafts")).filter((name) => ["a", "b", "c"].includes(name)).join();
    await options("a");
    // reordered elsewhere: an edit of one field here keeps that order
    const { fields } = await collection("drafts");
    const field = (name) => fields.find((f) => f.name === name);
    await call("PATCH", "/api/collections/drafts", { fields: [field("id"), field("c"), field("a"), field("b")] });
    await page.getByLabel("Help text").fill("The first");
    await saveMine();
    await save.waitFor({ state: "hidden" });
    expect((await own()) === "c,a,b", `stale editor: saving an edit put the fields in the order ${await own()}`);
    // a field removed elsewhere shifts the numbers of those sent: the error stays on its field
    await page.waitForFunction(() => [...document.querySelectorAll(".field-name-input")].map((i) => i.value).join() === "id,c,a,b");
    await options("b");
    const stored = await collection("drafts");
    await call("PATCH", "/api/collections/drafts", { fields: stored.fields.filter((f) => f.name !== "c") });
    await page.getByLabel("Pattern").fill("(");
    await saveMine();
    await page.locator(".field-card .chip.danger").waitFor();
    expect((await (await fieldCard(page, "b")).locator(".chip.danger").count()) === 1, "stale editor: a refused field's error is shown on another field");
  });

  await open("saving from a stale page: a field added twice, and discarding", async (page) => {
    await signIn(page);
    await visit(page, "/data/drafts/schema");
    await page.getByRole("button", { name: "Add field" }).click();
    await page.locator(".type-tile", { hasText: "Plain text" }).click();
    await page.getByRole("dialog").waitFor({ state: "hidden" });
    const { fields } = await collection("drafts");
    await call("PATCH", "/api/collections/drafts", { fields: [...fields, { name: "text", type: "text" }] });
    const save = page.getByRole("button", { name: "Save changes" });
    await save.click();
    await page.getByRole("dialog").getByRole("button", { name: "Save my changes" }).click();
    await save.waitFor({ state: "hidden" });
    expect((await fieldNames("drafts")).filter((name) => name === "text").length === 1, "stale editor: a field added on both sides isn't stored once");

    // renamed elsewhere, then discarded, with the answer held back
    await (await fieldCard(page, "a")).getByRole("button", { name: "Options" }).click();
    await page.getByLabel("Help text").fill("Not kept");
    await call("PATCH", "/api/collections/drafts", { name: "papers" });
    let release;
    const held = new Promise((resolve) => (release = resolve));
    await page.route("**/api/collections/*", async (route) => {
      if (route.request().method() === "GET") await held;
      await route.continue();
    });
    await page.getByRole("button", { name: "Discard" }).click();
    await page.locator("[inert] .field-card").first().waitFor();
    release();
    await page.getByRole("heading", { name: "papers" }).waitFor();
    expect(page.url().includes("/data/papers/"), `stale editor: after "Discard" the page is at ${page.url()}`);
    await page.locator("[inert]").waitFor({ state: "detached" });
  });

  await open("saving from a stale page: two new fields of a name added elsewhere", async (page) => {
    await signIn(page);
    await visit(page, "/data/papers/schema");
    for (let i = 0; i < 2; i++) {
      await page.getByRole("button", { name: "Add field" }).click();
      await page.locator(".type-tile", { hasText: "Plain text" }).click();
      await page.getByRole("dialog").waitFor({ state: "hidden" });
      await page.locator(".field-name-input").last().fill("twice");
    }
    const { fields } = await collection("papers");
    await call("PATCH", "/api/collections/papers", { fields: [...fields, { name: "twice", type: "text", max: 7 }] });
    await page.getByRole("button", { name: "Save changes" }).click();
    const saved = page.waitForResponse((r) => r.request().method() === "PATCH");
    await page.getByRole("dialog").getByRole("button", { name: "Save my changes" }).click();
    expect((await saved).status() === 400, "stale editor: two new fields of one name were saved as one");
    const stored = (await collection("papers")).fields.filter((f) => f.name === "twice");
    expect(stored.length === 1 && stored[0].max === 7, `stale editor: the field added elsewhere is now ${JSON.stringify(stored)}`);
  });

  await open("import with Replace after a collection was added", async (page) => {
    await signIn(page);
    await visit(page, "/settings/transfer");
    const all = (await call("GET", "/api/collections?perPage=500")).items.filter((c) => !c.system);
    const file = [...all, { name: "imported", type: "base", fields: [] }];
    await page.getByRole("button", { name: "Replace" }).click();
    // pasting loads the collections again: the new one is added only once that is answered, so
    // that the plan on screen lacks it (the page was idle before, and doesn't become so again)
    const asked = page.waitForRequest((r) => r.url().includes("/api/collections?"));
    await page.getByLabel("The collections to import, as JSON").fill(JSON.stringify(file));
    await (await asked).response();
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

  // ------------------------------------------------------------------ signing in

  // a provider that answers at once, and a server that trades its code when told to (both
  // stood in for)
  const fakeProvider = async (page, status, json) => {
    let release;
    const held = new Promise((resolve) => (release = resolve));
    const provider = { name: "fake", displayName: "Fake", authURL: `${base}/api/health?redirect=`, codeVerifier: "verifier" };
    const answer = (status, json) => (route) => route.fulfill({ status, json });
    await page.route("**/_superusers/auth-methods", answer(200, { password: { enabled: true }, otp: { enabled: true }, oauth2: { enabled: true, providers: [provider] } }));
    await page.route("**/api/realtime", (route) =>
      route.request().method() === "POST"
        ? route.fulfill({ status: 204 })
        : route.fulfill({ contentType: "text/event-stream", body: 'event: PB_CONNECT\ndata: {"clientId":"c"}\n\nevent: @oauth2\ndata: {"code":"x"}\n\n' })
    );
    await page.route("**/_superusers/auth-with-oauth2", async (route) => {
      await held;
      await route.fulfill({ status, json });
    });
    await page.reload();
    // answers, and waits until the page has had time to act on it
    return async () => {
      const answered = page.waitForResponse("**/_superusers/auth-with-oauth2");
      release();
      await answered;
      await page.waitForTimeout(300);
    };
  };
  await open("sign-in with OAuth2, then MFA", async (page) => {
    const answer = await fakeProvider(page, 401, { mfaId: "mfa" });
    await page.getByRole("button", { name: "Continue with Fake" }).click();
    // (longer than the check for a closed window takes to notice)
    await page.waitForTimeout(1500);
    await answer();
    await page.getByRole("button", { name: "Email me a code" }).waitFor();
  });
  await open("sign-in with OAuth2 given up for a code", async (page) => {
    const answer = await fakeProvider(page, 401, { mfaId: "mfa" });
    await page.getByRole("button", { name: "Continue with Fake" }).click();
    await page.getByRole("button", { name: "I have a code from the command line" }).click();
    await page.getByLabel("One-time password").fill("12345678");
    await answer();
    const kept = await page.getByLabel("One-time password").inputValue({ timeout: 1000 }).catch(() => "");
    expect(kept === "12345678", "sign-in given up: a late refusal of the provider replaced the code being entered");
  });

  await call("POST", "/api/collections", { name: "shortcuts", fields: [{ name: "title", type: "text" }] });
  await open("shortcut keys act on what is shown now", async (page) => {
    await signIn(page);
    await visit(page, "/data/shortcuts/settings");
    await page.getByLabel("Name").fill("shortcut_keys");
    // (pressed as soon as the other tab is drawn, before a frame has passed)
    await page.evaluate(
      () =>
        new Promise((done) => {
          const tab = [...document.querySelectorAll('[role="tab"]')].find((t) => t.textContent.includes("API rules"));
          new MutationObserver((_, observer) => {
            if (tab.getAttribute("aria-selected") !== "true") return;
            observer.disconnect();
            window.dispatchEvent(new KeyboardEvent("keydown", { key: "s", ctrlKey: true, cancelable: true }));
            done();
          }).observe(tab, { attributes: true });
          tab.click();
        }),
    );
    await page.waitForFunction(() => location.hash.startsWith("#/data/shortcut_keys"));
    expect(page.url().endsWith("/data/shortcut_keys/rules"), `shortcut keys: Ctrl+S after a change of tab leads to ${page.url().split("#")[1]}`);
    // F fits the diagram as the button does, also once the legend (which takes room) is hidden
    await visit(page, "/diagram");
    const camera = async (act) => {
      await act();
      await page.waitForTimeout(1000); // the camera moves there
      return page.locator(".dg-world").getAttribute("transform");
    };
    await page.locator(".dg-nodes > g").first().waitFor();
    await camera(() => page.getByRole("button", { name: "Hide the legend" }).click());
    const byKey = await camera(() => page.keyboard.press("f"));
    const byButton = await camera(() => page.getByRole("button", { name: "Fit to view" }).click());
    expect(byKey === byButton, `shortcut keys: F fits the diagram to "${byKey}", its button to "${byButton}"`);
  });

  const mail = await mailbox();
  const { smtp, security } = await call("GET", "/api/settings");
  await call("PATCH", "/api/settings", { smtp: { ...smtp, enabled: true, host: "127.0.0.1", port: mail.port, tls: false }, security: { ...security, authEmailInterval: 5 } });
  const superuser = async (name) => {
    const address = `${name}@example.com`;
    await call("POST", "/api/collections/_superusers/records", { email: address, password, passwordConfirm: password });
    return address;
  };
  const users = [await superuser("mfa"), await superuser("codes"), await superuser("cli"), await superuser("back"), await superuser("late"), await superuser("second")];
  const signInOptions = (patch) => call("PATCH", "/api/collections/_superusers", patch);
  const otp = { enabled: true, duration: 300, length: 8 };
  // the code and its id of the newest email to `address`
  const received = async (page, address, after) => {
    for (let waited = 0; waited < 10000; waited += 100) {
      const message = mail.messages.slice(after).find((m) => m.includes(address));
      if (message) return message;
      await page.waitForTimeout(100);
    }
    throw new Error(`no email to ${address}`);
  };
  // the default template says the code; the id is in the answer to the request for it
  const codeIn = (message) => {
    const found = /<(?:strong|b)>\s*(\d{8})\s*</.exec(message) || /\b(\d{8})\b/.exec(message.slice(message.indexOf("\n\n")));
    if (!found) throw new Error("no code in the email");
    return found[1];
  };
  try {
    await signInOptions({ otp, mfa: { enabled: true, duration: 600, rule: "" } });
    await open("sign-in with MFA", async (page) => {
      // (sent before the page has heard how superusers sign in: the answer is held back)
      await page.route("**/_superusers/auth-methods", async (route) => {
        await new Promise((resolve) => setTimeout(resolve, 2000));
        await route.continue();
      });
      await page.reload();
      const before = mail.messages.length;
      await page.fill("input[type=email]", users[0]);
      await page.fill("input[type=password]", password);
      await page.click("button[type=submit]");
      await page.getByLabel("One-time password").fill(codeIn(await received(page, users[0], before)));
      await page.getByRole("button", { name: "Verify and sign in" }).click();
      await page.waitForSelector(".sidebar");
    });

    await open("sign-in given up for another account", async (page) => {
      let release;
      const held = new Promise((resolve) => (release = resolve));
      await page.route("**/_superusers/request-otp", async (route) => {
        await held;
        await route.continue();
      });
      await page.fill("input[type=email]", users[3]);
      await page.fill("input[type=password]", password);
      await page.click("button[type=submit]");
      await page.getByRole("button", { name: "Use another account" }).click();
      const answered = page.waitForResponse("**/_superusers/request-otp");
      release();
      await answered;
      await page.waitForTimeout(300);
      expect((await page.locator("input[type=password]").count()) === 1, "sign-in given up: the abandoned code step comes back");
    });

    // the first factor, then a provider as the second, given up while its code is traded
    await open("sign-in with OAuth2 as the second step, given up", async (page) => {
      // (a session that works, so that taking it would show)
      const answer = await fakeProvider(page, 200, { token, record: { id: "late", email } });
      await page.fill("input[type=email]", users[5]);
      await page.fill("input[type=password]", password);
      await page.click("button[type=submit]");
      // (on the second step: the provider's button is on the first screen too)
      await page.getByRole("button", { name: "Use another account" }).waitFor();
      await page.getByRole("button", { name: "Continue with Fake" }).click();
      await page.getByRole("button", { name: "Use another account" }).click();
      await answer();
      expect((await page.locator(".sidebar").count()) === 0, "sign-in given up: the provider's late answer signs in");
    });

    await signInOptions({ mfa: { enabled: false }, passwordAuth: { enabled: false, identityFields: ["email"] } });
    await open("sign-in with codes only", async (page) => {
      await page.getByRole("button", { name: "Email me a code" }).waitFor();
      expect((await page.locator("input[type=password]").count()) === 0, "sign-in with codes only: the page asks for a password");
      const before = mail.messages.length;
      await page.fill("input[type=email]", users[1]);
      await page.getByRole("button", { name: "Email me a code" }).click();
      await page.getByLabel("One-time password").fill(codeIn(await received(page, users[1], before)));
      await page.getByRole("button", { name: "Verify and sign in" }).click();
      await page.waitForSelector(".sidebar");
    });

    await signInOptions({ passwordAuth: { enabled: true, identityFields: ["email"] } });
    await open("sign-in with a code, given up", async (page) => {
      let release;
      const held = new Promise((resolve) => (release = resolve));
      await page.route("**/_superusers/auth-with-otp", async (route) => {
        await held;
        await route.continue();
      });
      const before = mail.messages.length;
      const made = await api("POST", "/api/collections/_superusers/request-otp", { email: users[4] });
      const code = codeIn(await received(page, users[4], before));
      await page.getByRole("button", { name: "I have a code from the command line" }).click();
      await page.getByLabel("Code id").fill(made.json.otpId);
      await page.getByLabel("One-time password").fill(code);
      await page.getByRole("button", { name: "Verify and sign in" }).click();
      await page.getByRole("button", { name: "Use another account" }).click();
      expect(await page.getByRole("button", { name: "Sign in", exact: true }).isEnabled(), "sign-in given up: the form stays busy with the abandoned request");
      const answered = page.waitForResponse("**/_superusers/auth-with-otp");
      release();
      expect((await answered).status() === 200, "sign-in given up: the code wasn't good");
      await page.waitForTimeout(300);
      expect((await page.locator(".sidebar").count()) === 0, "sign-in given up: the late answer signs in");
    });

    // as `slonbase superuser otp` makes one: a code this page didn't ask for, with its own id
    await open("sign-in with a code from the command line", async (page) => {
      const before = mail.messages.length;
      const made = await api("POST", "/api/collections/_superusers/request-otp", { email: users[2] });
      const code = codeIn(await received(page, users[2], before));
      await page.getByRole("button", { name: "I have a code from the command line" }).click();
      await page.getByLabel("Code id").fill(made.json.otpId);
      await page.getByLabel("One-time password").fill(code);
      await page.getByRole("button", { name: "Verify and sign in" }).click();
      await page.waitForSelector(".sidebar");
    });
  } finally {
    await signInOptions({ mfa: { enabled: false }, otp: { enabled: false }, passwordAuth: { enabled: true, identityFields: ["email"] } });
    mail.close();
  }
}
