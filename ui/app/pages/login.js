// Superuser sign-in (a password, a one-time password or OAuth2, as `_superusers` allows, with a
// second of them when MFA is on) and password reset.
import { html, useState, useRef, useEffect, navigate, useStore, cx } from "../lib/core.js";
import { api, session, ApiError, PROJECT, BASE } from "../lib/api.js";
import { Logo, Icon } from "../lib/icons.js";
import { app } from "../lib/state.js";
import { branding, logoFor } from "../lib/branding.js";
import { Button, Field, Input, Callout, toast, useAutofocus } from "../lib/ui.js";

const SU = "/api/collections/_superusers";

// the sign-in page's code panel: the PocketBase SDK, unchanged, against slonbase (one entry a line,
// since templates fold newlines in markup)
const kw = (t) => html`<span class="c-kw">${t}</span>`;
const str = (t) => html`<span class="c-str">${t}</span>`;
const fn = (t) => html`<span class="c-fn">${t}</span>`;
const CODE = [
  html`<span class="c-cm">// the PocketBase SDK, unchanged</span>`,
  html`${kw("import")} PocketBase ${kw("from")} ${str('"pocketbase"')};`,
  "",
  html`${kw("const")} pb = ${kw("new")} ${fn("PocketBase")}(${str('"https://api.example.com"')});`,
  "",
  html`${kw("const")} tasks = ${kw("await")} pb.${fn("collection")}(${str('"tasks"')})`,
  html`  .${fn("getList")}(1, 30, { filter: ${str('"done = false"')} });`,
  "",
  html`pb.${fn("collection")}(${str('"tasks"')}).${fn("subscribe")}(${str('"*"')}, (e) => {`,
  html`  console.${fn("log")}(e.action, e.record.id);`,
  "});",
];

// The sign-in page's frame, laid out as Settings → Login screen says: the form beside the code
// panel (split), in a card (centered) or alone (minimal). `primary` pages (signing in) take
// the configured title; `preview` (the settings' live preview) gives the branding to show.
export function AuthFrame({ children, title, subtitle, primary = false, preview = null }) {
  const ref = useRef();
  useAutofocus(preview ? { current: null } : ref);
  const live = useStore(branding);
  useStore(app, (s) => s.theme);
  const b = preview || live;
  const l = b.login;
  const dark = document.documentElement.dataset.theme === "dark";
  const logo = l.logo || logoFor(b, dark);
  const layout = ["split", "centered", "minimal"].includes(l.layout) ? l.layout : "split";
  const heading = (primary && l.title) || title;
  const sub = primary && l.subtitle ? l.subtitle : subtitle;
  const custom = b.appName && b.appName !== "slonbase";
  const bg = layout !== "split" && l.background === "asset" && l.backgroundImage ? { backgroundImage: `url("${l.backgroundImage}")` } : null;
  return html`<div class=${cx("auth-page", "layout-" + layout, { "bg-grid": layout !== "split" && l.background === "grid", "bg-image": !!bg, preview: !!preview })} style=${bg} ref=${ref}>
    ${layout === "split" &&
    html`<aside class="auth-art" aria-hidden="true">
      <div class="auth-art-brand"><${Logo} size=${30} /><span class="brand-name">slon<b>base</b></span></div>
      <div class="auth-art-copy">
        <h2>Your whole backend, built on PostgreSQL.</h2>
        <div class="code-window">
          <div class="code-window-bar"><i></i><i></i><i></i><span>app.js</span></div>
          <pre>${CODE.map((line, i) => html`${i ? "\n" : ""}${line}`)}</pre>
        </div>
      </div>
      <div class="auth-art-foot mono"><span class="c-prompt">$</span> slonbase serve · PostgreSQL 15+ · one binary</div>
    </aside>`}
    <div class="auth-form">
      <div class="auth-brand">
        ${logo ? html`<img class="auth-logo" src=${logo} alt=${b.appName || "Logo"} />` : html`<${Logo} size=${28} />`}
        ${!logo && html`<span class="brand-name">${custom ? html`<span class="brand-custom">${b.appName}</span>` : html`slon<b>base</b>`}</span>`}
        ${PROJECT && html`<span class="chip outline mono">${PROJECT}</span>`}
      </div>
      <div class="stack loose">
        <div class="stack tight">
          <h1>${heading}</h1>
          ${sub && html`<p class="muted">${sub}</p>`}
        </div>
        ${primary && l.notice && html`<${Callout} kind="info"><span class="pre-line">${l.notice}</span></${Callout}>`}
        ${children}
      </div>
      <div class="auth-foot">
        <div class="row"><${Icon} name="shield" size=${14} /> <span>${PROJECT ? html`Superuser access to the project <b>${PROJECT}</b>.` : custom ? html`Superuser access to <b>${b.appName}</b>.` : "Superuser access to this slonbase installation."}</span></div>
        ${(l.footerLinks || []).length > 0 &&
        html`<nav class="auth-links" aria-label="Links">${l.footerLinks.map((x) => html`<a href=${x.url} target="_blank" rel="noopener noreferrer">${x.label}</a>`)}</nav>`}
        ${l.showPoweredBy !== false && custom && html`<div class="auth-powered mono">powered by slon<b>base</b></div>`}
      </div>
    </div>
  </div>`;
}

// Signing in with an OAuth2 provider, as the PocketBase SDK does: the provider in a popup,
// which redirects to /api/oauth2-redirect; the server hands the code over realtime ("@oauth2",
// to this page's connection, named in `state`), and the code is traded for a session.
function oauth2SignIn(provider, mfaId) {
  return new Promise((resolve, reject) => {
    const redirectURL = location.origin + BASE + "/api/oauth2-redirect";
    const popup = window.open("", "slonbase-oauth2", "width=520,height=680");
    if (!popup) return reject(new Error("Allow pop-ups to sign in with " + provider.displayName + "."));
    const source = new EventSource(BASE + "/api/realtime");
    let done = false;
    const finish = (fn, value) => {
      if (done) return;
      done = true;
      source.close();
      clearInterval(watch);
      fn(value);
    };
    const watch = setInterval(() => popup.closed && finish(reject, new Error("The sign-in window was closed.")), 600);
    source.addEventListener("PB_CONNECT", async (e) => {
      const { clientId } = JSON.parse(e.data);
      try {
        await api.post("/api/realtime", { clientId, subscriptions: ["@oauth2"] }, { noAuth: true });
        const url = new URL(provider.authURL + encodeURIComponent(redirectURL));
        url.searchParams.set("state", clientId);
        popup.location.href = url.toString();
      } catch (err) {
        popup.close();
        finish(reject, err);
      }
    });
    source.addEventListener("@oauth2", async (e) => {
      // the provider has answered: closing its window, or the connection, is no failure now
      clearInterval(watch);
      source.close();
      try {
        const msg = JSON.parse(e.data);
        popup.close();
        if (msg.error || !msg.code) throw new Error(msg.error || "The provider didn't sign you in.");
        const res = await api.post(
          "/api/collections/_superusers/auth-with-oauth2",
          { provider: provider.name, code: msg.code, codeVerifier: provider.codeVerifier, redirectURL, mfaId },
          { noAuth: true }
        );
        finish(resolve, res);
      } catch (err) {
        finish(reject, err);
      }
    });
    source.onerror = () => finish(reject, new Error("Lost the connection to the server."));
  });
}

// which ways `_superusers` can sign in, a password until the server says otherwise; and `load`,
// for what must not go by that guess: the server's answer, or null when there is none
function useAuthMethods() {
  const [methods, setMethods] = useState({ password: true, otp: false, providers: [] });
  const request = useRef();
  const load = () =>
    (request.current =
      request.current ||
      api
        .get(`${SU}/auth-methods`, { noAuth: true })
        .then((m) => {
          const known = {
            password: !!(m.password && m.password.enabled),
            otp: !!(m.otp && m.otp.enabled),
            providers: (m.oauth2 && m.oauth2.enabled && m.oauth2.providers) || [],
          };
          setMethods(known);
          return known;
        })
        .catch(() => {
          request.current = null;
          return null;
        }));
  useEffect(() => {
    load();
  }, []);
  return [methods, load];
}

function signedIn(res) {
  session.set(res.token, res.record);
  navigate(location.hash.replace(/^#/, "") || "/", true);
}

// `begin` is called as a sign-in starts, and gives what to do with its outcome
function OAuth2Buttons({ providers, mfaId, alone, begin }) {
  const [busy, setBusy] = useState("");
  if (!providers.length) return null;
  const go = async (p) => {
    setBusy(p.name);
    const outcome = begin();
    try {
      outcome.signedIn(await oauth2SignIn(p, mfaId));
    } catch (err) {
      outcome.refused(err);
    } finally {
      setBusy("");
    }
  };
  return html`<div class="stack tight oauth2-buttons">
    ${!alone && html`<div class="or-line"><span>or</span></div>`}
    ${providers.map(
      (p) => html`<${Button} class="block" icon="key" loading=${busy === p.name} onClick=${() => go(p)}>Continue with ${p.displayName}</${Button}>`
    )}
    <div class="tiny muted">Only for existing superusers with the same, verified email.</div>
  </div>`;
}

// `kept`: shown over pages that still hold unsaved edits, which `onDiscard` gives up
export function Login({ kept = false, onDiscard }) {
  const [methods, loadMethods] = useAuthMethods();
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [code, setCode] = useState("");
  const [otpId, setOtpId] = useState("");
  const [sentTo, setSentTo] = useState("");
  // the step moved to: "password", "email" (ask for a code), "code" or "oauth2"
  const [step, setStep] = useState("");
  // the second step of MFA: the id of the sign-in, and how it began
  const [mfa, setMfa] = useState(null); // { id, by }
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [shake, setShake] = useState(0);
  // An answer may arrive after the person has moved on. `attempt` counts every new try or change
  // of step: an error or a next step is acted on only for the latest. `account` counts "Use
  // another account" and leaving the page: a session is taken only if neither happened since.
  const attempt = useRef(0);
  const account = useRef(0);
  useEffect(() => () => account.current++, []);
  const view = step || (methods.password ? "password" : methods.otp ? "email" : "oauth2");

  const fail = (err) => {
    setError(err.message || "Failed to sign in.");
    setShake((n) => n + 1);
  };
  const requestCode = async () => {
    const asked = attempt.current;
    const sent = await api.post(`${SU}/request-otp`, { email }, { noAuth: true });
    if (asked !== attempt.current) return;
    // (an id typed while the email was on its way is for another code: it stays)
    setOtpId((typed) => typed || sent.otpId);
    setSentTo(email);
    setStep("code");
    toast("We emailed you a one-time password.", "info");
  };
  // a first method that MFA asks a second one after: on to another method
  const secondStep = async (id, by) => {
    const asked = attempt.current;
    setMfa({ id, by });
    setError("");
    setOtpId("");
    setSentTo("");
    setCode("");
    // (the form may be sent before the page has heard which ways there are; with no answer at
    // all, both of the dashboard's are offered)
    const known = (await loadMethods()) || { password: true, otp: true };
    if (asked !== attempt.current) return;
    if (by !== "otp" && known.otp) {
      // (an OAuth2 sign-in doesn't say whose it is, and a user name is no address)
      if (by !== "password" || !email.includes("@")) return setStep("email");
      // the step is there also when the email can't be sent, for a code made on the server
      setStep("code");
      await requestCode().catch((err) => asked === attempt.current && fail(err));
    } else {
      setStep(by !== "password" && known.password ? "password" : "oauth2");
    }
  };
  // an answer asking for a second method, or an error
  const refused = async (err, by) => {
    const id = !mfa && err instanceof ApiError && err.status === 401 && err.response.mfaId;
    if (id) await secondStep(id, by);
    else fail(err);
  };

  // a new try, or another step: what was asked for before is no longer waited for
  const moveOn = () => {
    setBusy(false);
    return ++attempt.current;
  };
  // what to do with the outcome of a sign-in that starts now
  const begin = (by) => {
    const asked = moveOn();
    const of = account.current;
    return {
      signedIn: (res) => of === account.current && signedIn(res),
      refused: async (err) => asked === attempt.current && (await refused(err, by)),
      current: () => asked === attempt.current,
    };
  };

  const submit = async (e) => {
    e.preventDefault();
    const outcome = begin(view === "code" ? "otp" : "password");
    setBusy(true);
    setError("");
    const mfaId = mfa ? mfa.id : undefined;
    try {
      if (view === "email") {
        await requestCode();
      } else if (view === "code") {
        outcome.signedIn(await api.post(`${SU}/auth-with-otp`, { otpId: otpId.trim(), password: code.trim(), mfaId }, { noAuth: true }));
      } else {
        outcome.signedIn(await api.post(`${SU}/auth-with-password`, { identity: email, password, mfaId }, { noAuth: true }));
      }
    } catch (err) {
      await outcome.refused(err);
    } finally {
      if (outcome.current()) setBusy(false);
    }
  };
  const restart = () => {
    account.current++;
    moveOn();
    setMfa(null);
    setStep("");
    setError("");
    setCode("");
    setOtpId("");
    setSentTo("");
  };

  const titles = {
    password: mfa ? ["One more step", "Now sign in with your password."] : ["Welcome back", "Sign in with your superuser account."],
    email: mfa ? ["One more step", "We'll email you a one-time password."] : ["Welcome back", "We'll email you a one-time password to sign in with."],
    code: sentTo ? ["Check your inbox", `Enter the one-time password sent to ${sentTo}.`] : ["Enter your code", "A one-time password and its id."],
    oauth2: mfa ? ["One more step", "Confirm it's you with one of these."] : ["Welcome back", "Sign in with your superuser account."],
  };
  const [title, subtitle] = titles[view];
  const first = !mfa && (view === "password" || view === "email");

  return html`<${AuthFrame} primary=${first} title=${title} subtitle=${subtitle}>
    ${(kept || session.ended) &&
    html`<${Callout} kind="warn">Your session ended. Sign in again${kept ? " to go on: your unsaved changes are still here" : ""}.</${Callout}>`}
    ${view !== "oauth2" &&
    html`<form class=${"stack" + (shake ? " shake" : "")} key=${`${view}-${shake}`} onSubmit=${submit}>
      ${error && html`<${Callout} kind="danger">${error}</${Callout}>`}
      ${(view === "password" || view === "email") &&
      html`<${Field} label="Email">
        <${Input} type="email" value=${email} onInput=${setEmail} autofocus required autocomplete="username" placeholder="you@example.com" />
      </${Field}>`}
      ${view === "password" &&
      html`<${Field} label="Password" extra=${html`<a class="small" href="#/request-password-reset">Forgot?</a>`}>
        <${Input} type="password" value=${password} onInput=${setPassword} required autocomplete="current-password" />
      </${Field}>`}
      ${view === "code" &&
      html`<${Field} label="Code id" help="Filled in for an emailed code; slonbase superuser otp prints its own">
          <${Input} class="mono" value=${otpId} onInput=${setOtpId} required autocomplete="off" />
        </${Field}>
        <${Field} label="One-time password">
          <${Input} value=${code} onInput=${setCode} required autofocus inputmode="numeric" autocomplete="one-time-code" class="mono" style="letter-spacing:.3em;font-size:var(--text-xl);text-align:center" />
        </${Field}>`}
      <${Button} variant="primary" size="lg" class="block" loading=${busy} type="submit" iconRight="arrowRight">
        ${view === "email" ? "Email me a code" : view === "code" ? "Verify and sign in" : "Sign in"}
      </${Button}>
      ${methods.otp &&
      view !== "code" &&
      (!mfa || mfa.by !== "otp") &&
      html`<${Button} variant="ghost" onClick=${() => {
        moveOn();
        setError("");
        setStep("code");
      }}>I have a code from the command line</${Button}>`}
    </form>`}
    ${view === "oauth2" && error && html`<${Callout} kind="danger">${error}</${Callout}>`}
    ${(!mfa || mfa.by !== "oauth2") && html`<${OAuth2Buttons} key=${account.current} providers=${methods.providers} mfaId=${mfa ? mfa.id : undefined} alone=${view === "oauth2"} begin=${() => begin("oauth2")} />`}
    ${(mfa || step) && html`<${Button} variant="ghost" onClick=${restart}>Use another account</${Button}>`}
    ${kept && html`<${Button} variant="ghost" onClick=${onDiscard}>Discard my changes and leave the page</${Button}>`}
  </${AuthFrame}>`;
}

export function PasswordResetRequest() {
  const [email, setEmail] = useState("");
  const [busy, setBusy] = useState(false);
  const [sent, setSent] = useState(false);
  const submit = async (e) => {
    e.preventDefault();
    setBusy(true);
    try {
      await api.post(`${SU}/request-password-reset`, { email }, { noAuth: true });
      setSent(true);
    } catch (err) {
      toast.error(err);
    } finally {
      setBusy(false);
    }
  };
  return html`<${AuthFrame} title="Reset your password" subtitle="We'll email you a link to choose a new one.">
    ${sent
      ? html`<${Callout} kind="ok">If <b>${email}</b> belongs to a superuser, a reset link is on its way.</${Callout}>`
      : html`<form class="stack" onSubmit=${submit}>
          <${Field} label="Email"><${Input} type="email" value=${email} onInput=${setEmail} required autofocus /></${Field}>
          <${Button} variant="primary" size="lg" class="block" loading=${busy} type="submit">Send reset link</${Button}>
        </form>`}
    <a href="#/" class="small row"><${Icon} name="chevronLeft" size=${14} /> Back to sign in</a>
  </${AuthFrame}>`;
}

export function PasswordResetConfirm({ token }) {
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [busy, setBusy] = useState(false);
  const [errors, setErrors] = useState({});
  const submit = async (e) => {
    e.preventDefault();
    setBusy(true);
    try {
      await api.post(`${SU}/confirm-password-reset`, { token, password, passwordConfirm: confirm }, { noAuth: true });
      toast("Password changed. You can sign in now.");
      navigate("/", true);
    } catch (err) {
      setErrors(err.fieldErrors ? err.fieldErrors() : {});
      toast.error(err);
    } finally {
      setBusy(false);
    }
  };
  return html`<${AuthFrame} title="Choose a new password">
    <form class="stack" onSubmit=${submit}>
      <${Field} label="New password" error=${errors.password}><${Input} type="password" value=${password} onInput=${setPassword} required autofocus /></${Field}>
      <${Field} label="Confirm" error=${errors.passwordConfirm}><${Input} type="password" value=${confirm} onInput=${setConfirm} required /></${Field}>
      <${Button} variant="primary" size="lg" class="block" loading=${busy} type="submit">Save password</${Button}>
    </form>
  </${AuthFrame}>`;
}
