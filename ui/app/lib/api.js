// The API client: JSON requests with the superuser token, errors as ApiError.
import { parse, stringify } from "./exact.js";

// set by /_/context.js: the project this dashboard manages, the path it's served under and
// the main installation's dashboard (on another host when the project has a host name)
const CONTEXT = window.SLONBASE_CONTEXT || {};
// "" for the main installation or a project on its own host name, "/p/{name}" for a project
// under the main installation's (the dashboard is at BASE + "/_/")
export const BASE = CONTEXT.base ?? location.pathname.replace(/\/_(\/.*)?$/, "");
// the project this dashboard manages, or null for the main installation
export const PROJECT = CONTEXT.project ?? (BASE.startsWith("/p/") ? decodeURIComponent(BASE.slice(3)) : null);
// the main installation's dashboard
const MAIN_DASHBOARD = CONTEXT.main || "/_/";
// each project has its own superusers, so its own session
const MAIN_TOKEN_KEY = "slonbase.auth";
const TOKEN_KEY = MAIN_TOKEN_KEY + BASE;

// A localStorage key for this installation: projects under the main installation share its
// origin, so what belongs to one (SQL history, hidden columns) is keyed by its path. The main
// installation's keys are unchanged ("slonbase.{name}").
export const scopedKey = (name) => `slonbase.${name}${BASE}`;

export class ApiError extends Error {
  constructor(status, message, data, response) {
    super(message || "Request failed.");
    this.status = status;
    this.data = data || {};
    // the whole answer, for what it says beside `data` (the `mfaId` of a 401)
    this.response = response || {};
  }
  // field errors as { field: message }
  fieldErrors() {
    const out = {};
    const walk = (obj, prefix) => {
      for (const [key, value] of Object.entries(obj || {})) {
        if (value && typeof value === "object" && "message" in value && "code" in value) {
          out[prefix + key] = value.message;
        } else if (value && typeof value === "object") {
          walk(value, prefix + key + ".");
        }
      }
    };
    walk(this.data, "");
    return out;
  }
}

function readAuth() {
  try {
    return JSON.parse(localStorage.getItem(TOKEN_KEY) || "null");
  } catch (_) {
    return null;
  }
}

let auth = readAuth();
// the file token of the signed-in account: kept for 100 seconds or until shortly before it
// expires, whichever is sooner, and dropped with the session
let fileToken = { value: "", until: 0 };
// counts the changes of account, so a file token asked for by one isn't kept for the next
let accountChanges = 0;
const listeners = new Set();

// Responses kept in this tab's memory, shown at once while fresh ones load (a list visited
// before). Forgotten when the signed-in account changes, and capped.
const recent = new Map();
const MAX_RECENT = 40;
export const remembered = {
  get: (key) => recent.get(key),
  set(key, value) {
    recent.delete(key);
    recent.set(key, value);
    if (recent.size > MAX_RECENT) recent.delete(recent.keys().next().value);
  },
};

// the status request that is out, shared by those who ask meanwhile (see `systemStatus`)
let statusRequest = null;

// whether the last session ended on its own, not by signing out here
let ended = false;
// whether this tab's session is in the storage it shares with the other tabs
let stored = !!auth;

// Takes `next` as this tab's session: another account (or none) mustn't see what the one before
// loaded, nor use its file token.
function adopt(next) {
  if (!next || !auth || !next.record || !auth.record || auth.record.id !== next.record.id) {
    recent.clear();
    statusRequest = null;
    fileToken = { value: "", until: 0 };
    accountChanges++;
  }
  auth = next;
  if (auth) ended = false;
  listeners.forEach((fn) => fn(auth));
}

// another tab signed in, signed out or renewed the session: this one follows
window.addEventListener("storage", (e) => {
  if (e.key !== TOKEN_KEY && e.key !== null) return;
  const next = readAuth();
  if ((next ? next.token : "") === session.token) return;
  stored = !!next;
  if (!next) ended = true;
  adopt(next);
});

export const session = {
  get ended() {
    return ended;
  },
  get token() {
    return auth ? auth.token : "";
  },
  get record() {
    return auth ? auth.record : null;
  },
  set(token, record) {
    const next = token ? { token, record } : null;
    stored = false;
    try {
      if (next) {
        localStorage.setItem(TOKEN_KEY, JSON.stringify(next));
        stored = true;
      } else localStorage.removeItem(TOKEN_KEY);
    } catch (_) {}
    adopt(next);
  },
  clear() {
    ended = false;
    this.set(null);
  },
  // the server no longer takes the token
  end() {
    ended = true;
    this.set(null);
  },
  subscribe(fn) {
    listeners.add(fn);
    return () => listeners.delete(fn);
  },
  // seconds until the token expires (negative when expired)
  expiresIn() {
    if (!auth) return -1;
    try {
      const payload = JSON.parse(atob(auth.token.split(".")[1].replace(/-/g, "+").replace(/_/g, "/")));
      return payload.exp - Date.now() / 1000;
    } catch (_) {
      return -1;
    }
  },
};

// how long a read may take before it is given up, so that nothing shows its placeholder forever
// (writes have none: an import or a backup takes as long as the data is large)
const READ_TIMEOUT = 60_000;
const TOO_SLOW = "The server took too long to answer.";

export async function request(method, path, body, options = {}) {
  const headers = Object.assign({}, options.headers || {});
  if (session.token && !options.noAuth) headers.Authorization = session.token;
  let payload = body;
  if (body !== undefined && !(body instanceof FormData) && typeof body !== "string") {
    headers["Content-Type"] = "application/json";
    payload = stringify(body);
  }
  // (a caller's own signal, to drop a request that was superseded, comes on top of the limit)
  const limit = method === "GET" ? AbortSignal.timeout(READ_TIMEOUT) : null;
  const signal = limit && options.signal ? AbortSignal.any?.([options.signal, limit]) ?? options.signal : (options.signal ?? limit);
  const tooSlow = () => limit?.aborted && !options.signal?.aborted;
  let res;
  try {
    res = await fetch(path.startsWith("/") ? BASE + path : path, { method, headers, body: payload, signal });
  } catch (err) {
    if (tooSlow()) throw new ApiError(0, TOO_SLOW);
    if (err.name === "AbortError") throw err;
    throw new ApiError(0, "Can't reach the server.");
  }
  if (res.status === 204) return null;
  const type = res.headers.get("content-type") || "";
  // (records and their history keep integers JavaScript can't hold exactly)
  const read = /^\/api\/collections\/[^/]+\/records/.test(path) ? parse : JSON.parse;
  const text = await res.text().catch(() => "");
  // (cut short while the answer was still coming: not an empty answer)
  if (tooSlow()) throw new ApiError(0, TOO_SLOW);
  let data = text;
  if (type.includes("application/json")) {
    try {
      data = read(text);
    } catch (_) {
      data = null;
    }
  }
  if (!res.ok) {
    // (only for the session the request was made with: a late answer doesn't end a newer one)
    if (res.status === 401 && !options.noAuth && session.token && headers.Authorization === session.token) {
      session.end();
    }
    const message = data && typeof data === "object" ? data.message : String(data || res.statusText);
    throw new ApiError(res.status, message, data && data.data, data);
  }
  return data;
}

export const api = {
  get: (path, options) => request("GET", path, undefined, options),
  post: (path, body, options) => request("POST", path, body, options),
  patch: (path, body, options) => request("PATCH", path, body, options),
  put: (path, body, options) => request("PUT", path, body, options),
  delete: (path, options) => request("DELETE", path, undefined, options),
};

// GET /api/system/status for the parts of a page that ask at the same moment (the status bar and
// the Overview): one request, one answer. It has a time limit, so that one that never completes
// doesn't stand in for every later one.
export function systemStatus() {
  if (!statusRequest) {
    const signal = AbortSignal.timeout(30_000);
    const mine = api
      .get("/api/system/status", { signal })
      .then((status) => {
        // (an answer whose body stalled and was cancelled comes back empty, not as an error)
        if (signal.aborted) throw new ApiError(0, "The status request timed out.");
        return status;
      })
      .catch((error) => {
        // the limit ran out before an answer came: the server is slow, not out of reach
        if (signal.aborted) throw new ApiError(0, "The status request timed out.");
        throw error;
      })
      .finally(() => {
        if (statusRequest === mine) statusRequest = null;
      });
    statusRequest = mine;
  }
  return statusRequest;
}

export function qs(params) {
  const search = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value !== undefined && value !== null && value !== "") search.set(key, value);
  }
  const s = search.toString();
  return s ? "?" + s : "";
}

export const enc = encodeURIComponent;

// keeps the token fresh while the dashboard is open
// The projects, listed with the main installation's session: this dashboard's own in the
// main dashboard, or one stored in this browser when managing a project. Null without one.
export async function listProjects() {
  let token = session.token;
  // a project on a host name of its own: the main installation's session is on another origin
  if (PROJECT && !BASE) return null;
  if (PROJECT) {
    try {
      token = (JSON.parse(localStorage.getItem(MAIN_TOKEN_KEY) || "null") || {}).token;
    } catch (_) {
      token = null;
    }
  }
  if (!token) return null;
  try {
    const res = await fetch("/api/projects", { headers: { Authorization: token } });
    return res.ok ? (await res.json()).items : null;
  } catch (_) {
    return null;
  }
}

// the dashboard of a project (or of the main installation, for null)
export function dashboardUrl(project) {
  const main = MAIN_DASHBOARD.replace(/\/_\/$/, "");
  return project ? `${main}/p/${encodeURIComponent(project)}/_/` : MAIN_DASHBOARD;
}

export async function refreshAuth() {
  const asked = session.token;
  if (!asked) return;
  try {
    const res = await api.post("/api/collections/_superusers/auth-refresh");
    // only for the session it was asked for: not after a sign-out, here or in another tab (its
    // news may not have arrived yet: the storage says)
    if (session.token !== asked || (stored && readAuth()?.token !== asked)) return;
    session.set(res.token, res.record);
  } catch (_) {}
}

// a short-lived token for protected files (see getFileToken)
export async function getFileToken() {
  if (fileToken.until > Date.now()) return fileToken.value;
  const asked = accountChanges;
  const res = await api.post("/api/files/token");
  // (the account changed while it was asked for: the token is the previous account's)
  if (asked !== accountChanges) throw new Error("The session changed while a file token was requested.");
  let until = Date.now() + 100_000;
  const exp = tokenExpiry(res.token);
  if (exp) until = Math.min(until, exp - 10_000);
  fileToken = { value: res.token, until };
  return res.token;
}

// when a JWT expires (milliseconds), from its claims; 0 when it can't be read
function tokenExpiry(token) {
  try {
    const part = String(token).split(".")[1].replace(/-/g, "+").replace(/_/g, "/");
    const claims = JSON.parse(atob(part.padEnd(part.length + ((4 - (part.length % 4)) % 4), "=")));
    return typeof claims.exp === "number" ? claims.exp * 1000 : 0;
  } catch (_) {
    return 0;
  }
}

export function fileUrl(record, name, opts = {}) {
  if (!name) return "";
  const params = {};
  if (opts.thumb) params.thumb = opts.thumb;
  if (opts.token) params.token = opts.token;
  if (opts.download) params.download = 1;
  return `${BASE}/api/files/${enc(record.collectionId)}/${enc(record.id)}/${enc(name)}${qs(params)}`;
}

// realtime: one SSE connection, subscriptions by topic
export function realtime(topics, onEvent) {
  let source = null;
  let closed = false;
  let timer = null;
  const connect = () => {
    if (closed) return;
    source = new EventSource(BASE + "/api/realtime");
    source.addEventListener("PB_CONNECT", async (e) => {
      const { clientId } = JSON.parse(e.data);
      try {
        await api.post("/api/realtime", { clientId, subscriptions: topics });
      } catch (_) {}
    });
    for (const topic of topics) {
      source.addEventListener(topic, (e) => {
        try {
          onEvent(topic, parse(e.data));
        } catch (_) {}
      });
    }
    source.onerror = () => {
      source.close();
      if (!closed) timer = setTimeout(connect, 3000);
    };
  };
  connect();
  return () => {
    closed = true;
    clearTimeout(timer);
    if (source) source.close();
  };
}
