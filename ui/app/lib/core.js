// Preact with htm, a tiny shared store and the hash router.
import { h, render, Fragment, createContext } from "../vendor/preact.js";
import { useState, useEffect, useRef, useMemo, useCallback, useLayoutEffect, useContext } from "../vendor/hooks.js";
import htm from "../vendor/htm.js";

export const html = htm.bind(h);
export { h, render, Fragment, createContext, useState, useEffect, useRef, useMemo, useCallback, useLayoutEffect, useContext };

// ------------------------------------------------------------------ store

export function createStore(initial) {
  let state = initial;
  const listeners = new Set();
  return {
    get: () => state,
    set(update) {
      state = typeof update === "function" ? update(state) : Object.assign({}, state, update);
      listeners.forEach((fn) => fn(state));
    },
    subscribe(fn) {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
  };
}

export function useStore(store, select = (s) => s) {
  const [value, setValue] = useState(() => select(store.get()));
  const selectRef = useRef(select);
  selectRef.current = select;
  useEffect(() => store.subscribe((s) => setValue(selectRef.current(s))), [store]);
  return value;
}

// ------------------------------------------------------------------ pages on demand

// A component whose module loads the first time it's shown (pages most visits never open), so
// the first visit downloads less. `name` is the module's export.
export function lazy(load, name) {
  let Component = null;
  let pending = null;
  return function Lazy(props) {
    const [state, setState] = useState(Component ? "ready" : "loading");
    useEffect(() => {
      if (Component) return;
      let alive = true;
      pending = pending || load().then((m) => (Component = m[name]));
      pending.then(
        () => alive && setState("ready"),
        () => {
          pending = null;
          if (alive) setState("failed");
        }
      );
      return () => {
        alive = false;
      };
    }, []);
    if (Component) return h(Component, props);
    if (state === "failed") {
      return html`<div class="empty"><h3>Couldn't load this page</h3><p class="small">Check the connection, then <a href="" onClick=${() => location.reload()}>reload</a>.</p></div>`;
    }
    return html`<div class="page-loading" aria-busy="true"><span class="spinner"></span></div>`;
  };
}

// ------------------------------------------------------------------ router

function currentRoute() {
  const raw = location.hash.replace(/^#/, "") || "/";
  const [path, query = ""] = raw.split("?");
  return { path, query: Object.fromEntries(new URLSearchParams(query)) };
}

export const route = createStore(currentRoute());
// the address of the page that is shown, and its place in the history (kept in the entry's
// state, which tells going back or forward from going to a new address)
let shown = location.hash;
let position = history.state?.at ?? 0;
history.replaceState({ at: position }, "");

// `block(path)`: null to go there, or a promise of whether to (see guard.js)
let block = () => null;
export function setBlocker(fn) {
  block = fn;
}

function show() {
  shown = location.hash;
  position = history.state.at;
  route.set(currentRoute());
}

// Back or forward between entries of the shown address changes no hash: the page stays, at
// another place
window.addEventListener("popstate", () => {
  if (location.hash === shown && history.state?.at !== undefined) position = history.state.at;
});

window.addEventListener("hashchange", () => {
  // (an entry without a place is a new one: a link, or the hash was set)
  if (history.state?.at === undefined) history.replaceState({ at: position + 1 }, "");
  const at = history.state.at;
  // back on what is shown, after asking: nothing changes
  if (at === position && location.hash === shown) return;
  const ask = block(currentRoute().path);
  if (!ask) return show();
  // Back to what is shown while it asks, by moving through the history, so that no entry is
  // written over; then on to where it was going.
  history.go(position - at);
  ask.then((ok) => ok && history.go(at - position));
});

export function navigate(path, replace = false) {
  const go = () => {
    const target = "#" + path;
    if (replace) history.replaceState({ at: position }, "", target);
    else history.pushState({ at: position + 1 }, "", target);
    show();
  };
  const ask = block(path.split("?")[0] || "/");
  if (ask) ask.then((ok) => ok && go());
  else go();
}

// matches "/collections/:name/:tab?" against a path
export function match(pattern, path) {
  const p = pattern.split("/").filter(Boolean);
  const s = path.split("/").filter(Boolean);
  const params = {};
  for (let i = 0; i < p.length; i++) {
    const optional = p[i].endsWith("?");
    const key = p[i].replace(/^:/, "").replace(/\?$/, "");
    if (p[i].startsWith(":")) {
      if (s[i] === undefined) {
        if (optional) continue;
        return null;
      }
      params[key] = decodeURIComponent(s[i]);
    } else if (p[i] !== s[i]) {
      return null;
    }
  }
  if (s.length > p.length) return null;
  return params;
}

// ------------------------------------------------------------------ helpers

export function cx(...parts) {
  return parts
    .flatMap((p) => (p && typeof p === "object" && !Array.isArray(p) ? Object.keys(p).filter((k) => p[k]) : [p]))
    .filter(Boolean)
    .join(" ");
}

export function useDebounced(value, ms = 250) {
  const [debounced, setDebounced] = useState(value);
  useEffect(() => {
    const t = setTimeout(() => setDebounced(value), ms);
    return () => clearTimeout(t);
  }, [value, ms]);
  return debounced;
}

// runs `load` when deps change and keeps { data, error, loading, reload }
export function useLoader(load, deps) {
  const [state, setState] = useState({ data: undefined, error: null, loading: true });
  const [tick, setTick] = useState(0);
  useEffect(() => {
    let live = true;
    setState((s) => ({ ...s, loading: true, error: null }));
    Promise.resolve()
      .then(load)
      .then(
        (data) => live && setState({ data, error: null, loading: false }),
        (error) => live && setState({ data: undefined, error, loading: false })
      );
    return () => {
      live = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps -- the caller says when to load again
  }, [...deps, tick]);
  return { ...state, reload: () => setTick((t) => t + 1) };
}

export function useKey(handler, deps = []) {
  useEffect(() => {
    const fn = (e) => handler(e);
    window.addEventListener("keydown", fn);
    return () => window.removeEventListener("keydown", fn);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- the caller says when the handler changes
  }, deps);
}

export function useClickOutside(ref, onOutside, active = true) {
  // the latest render's handler: the listener stays while `active` does
  const handler = useRef(onOutside);
  handler.current = onOutside;
  useEffect(() => {
    if (!active) return;
    const fn = (e) => {
      if (ref.current && !ref.current.contains(e.target)) handler.current(e);
    };
    const timer = setTimeout(() => document.addEventListener("mousedown", fn));
    return () => {
      clearTimeout(timer);
      document.removeEventListener("mousedown", fn);
    };
  }, [active, ref]);
}

export const reducedMotion = () => window.matchMedia("(prefers-reduced-motion: reduce)").matches;
