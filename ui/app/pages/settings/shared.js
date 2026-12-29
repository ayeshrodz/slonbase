// What the settings sections share: their card, and the draft of the settings they edit.
import { html, useState, useEffect, useMemo, useRef } from "../../lib/core.js";
import { api, BASE } from "../../lib/api.js";
import { app } from "../../lib/state.js";
import { Icon } from "../../lib/icons.js";
import { toast } from "../../lib/ui.js";
import { applyAccent, applyBranding, brandingFromSettings } from "../../lib/branding.js";

export function clone(v) {
  return JSON.parse(JSON.stringify(v));
}

export function Card({ title, subtitle, icon, children, actions, class: cls = "" }) {
  return html`<div class=${"card enter " + cls}>
    <div class="card-head">
      ${icon && html`<span class="field-type-badge"><${Icon} name=${icon} size=${16} /></span>`}
      <div class="grow"><h3>${title}</h3>${subtitle && html`<div class="small muted">${subtitle}</div>`}</div>
      ${actions}
    </div>
    ${[].concat(children).some(Boolean) && html`<div class="card-body stack">${children}</div>`}
  </div>`;
}

const isObject = (v) => v !== null && typeof v === "object" && !Array.isArray(v);

// What `draft` changes in `saved`: objects key by key, as the server merges them, anything else
// (a list, whole).
export function changes(saved, draft) {
  return Object.fromEntries(
    Object.entries(draft)
      .filter(([key, value]) => JSON.stringify(value) !== JSON.stringify(saved[key]))
      .map(([key, value]) => [key, isObject(value) && isObject(saved[key]) ? changes(saved[key], value) : value])
  );
}

// `target` with the changes of `patch`, merged the same way
function withChanges(target, patch) {
  const next = clone(target);
  for (const [key, value] of Object.entries(patch)) next[key] = isObject(value) && isObject(next[key]) ? withChanges(next[key], value) : value;
  return next;
}

// the settings: one draft the sections edit, saved together from the save bar
export function useSettings() {
  const [saved, setSaved] = useState(null);
  const [draft, setDraft] = useState(null);
  const [errors, setErrors] = useState({});
  const [saving, setSaving] = useState(false);
  // counts the discards: keys the inputs that keep their own text (lists), to start them over
  const [version, setVersion] = useState(0);
  const [loadError, setLoadError] = useState(null);
  const load = () => {
    setLoadError(null);
    const before = latest.current;
    api
      .get("/api/settings")
      .then((s) => {
        // settings stored while this was on its way are newer
        if (latest.current !== before) return;
        setSaved(s);
        setDraft(clone(s));
      })
      .catch(setLoadError);
  };
  useEffect(() => {
    load();
    // an accent that was only previewed goes with the page
    return () => applyBranding();
  }, []);
  const dirty = useMemo(() => saved && JSON.stringify(saved) !== JSON.stringify(draft), [saved, draft]);
  // the draft's accent stays previewed when settings are stored under it (their branding is
  // applied then)
  const accent = draft?.meta.accentColor;
  useEffect(() => {
    if (draft) applyAccent(accent);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- the draft's accent is all that is read, and saved arrives with the draft
  }, [saved, accent]);
  // the settings as the server has them now, after they were stored here; the draft keeps what
  // it changes from `base`
  const stored = (res, base) => {
    latest.current = res;
    setSaved(res);
    setDraft((d) => (d && base ? withChanges(res, changes(base, d)) : clone(res)));
    applyBranding(brandingFromSettings(res, BASE));
    app.set({ hideControls: !!res.meta.hideControls });
  };
  // one write at a time, so that an earlier answer can't pass for a later state
  const queue = useRef(Promise.resolve());
  const inTurn = (write) => {
    const done = queue.current.then(write);
    queue.current = done.catch(() => {});
    return done;
  };
  // Saves only the keys that were changed here: what others changed meanwhile, in the same
  // section too, isn't put back as it was loaded.
  const save = async () => {
    const sent = draft;
    setSaving(true);
    setErrors({});
    try {
      const changed = changes(saved, sent);
      await inTurn(async () => stored(await api.patch("/api/settings", changed), sent));
      toast("Settings saved.");
      return true;
    } catch (err) {
      setErrors(err.fieldErrors ? err.fieldErrors() : {});
      toast.error(err);
      return false;
    } finally {
      setSaving(false);
    }
  };
  // a change made outside the draft (an imported file), over what is saved by then
  const latest = useRef(saved);
  latest.current = saved;
  const apply = (patch) => inTurn(async () => stored(await api.patch("/api/settings", patch), latest.current));
  const set = (path, value) => {
    setDraft((d) => {
      const next = clone(d);
      const keys = path.split(".");
      let obj = next;
      for (const k of keys.slice(0, -1)) obj = obj[k];
      obj[keys[keys.length - 1]] = value;
      return next;
    });
  };
  // removes the `i`th item of the list at `path`, and moves the errors of the items after it
  // with them
  const removeAt = (path, i) => {
    setDraft((d) => {
      const next = clone(d);
      const keys = path.split(".");
      let obj = next;
      for (const k of keys.slice(0, -1)) obj = obj[k];
      obj[keys[keys.length - 1]].splice(i, 1);
      return next;
    });
    setErrors((errs) => {
      const next = {};
      for (const [key, err] of Object.entries(errs)) {
        const m = key.startsWith(path + ".") && key.slice(path.length + 1).match(/^(\d+)(.*)$/);
        if (!m) next[key] = err;
        else if (Number(m[1]) > i) next[`${path}.${Number(m[1]) - 1}${m[2]}`] = err;
        else if (Number(m[1]) < i) next[key] = err;
      }
      return next;
    });
  };
  // which sections of the draft differ from the saved settings
  const changed = (section) => saved && draft && JSON.stringify(saved[section]) !== JSON.stringify(draft[section]);
  return {
    loadError,
    load,
    saved,
    draft,
    set,
    removeAt,
    setDraft,
    dirty,
    changed,
    save,
    apply,
    version,
    saving,
    errors,
    reset: () => {
      // (the errors were about the draft)
      setErrors({});
      setDraft(clone(saved));
      setVersion((n) => n + 1);
      applyBranding(brandingFromSettings(saved, BASE));
    },
  };
}
