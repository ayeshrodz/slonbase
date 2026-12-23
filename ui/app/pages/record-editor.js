// The record sheet: every field, auth options, and actions.
import { html, useState, useEffect, useLayoutEffect, useRef, match } from "../lib/core.js";
import { api, enc, qs } from "../lib/api.js";
import { Icon } from "../lib/icons.js";
import { Button, IconButton, Field, Input, Switch, Modal, SheetHead, Skeleton, Menu, Callout, CopyButton, toast, confirmDialog } from "../lib/ui.js";
import { formatDate, relativeTime, recordLabel } from "../lib/format.js";
import { FieldInput } from "./field-inputs.js";
import { stringify } from "../lib/exact.js";
import { useUnsaved, mayDrop } from "../lib/guard.js";

// a record to start a new one from (Duplicate)
let pendingCopy = null;

const AUTH_SPECIAL = ["email", "emailVisibility", "verified", "password", "tokenKey"];

function blank(c) {
  const r = {};
  for (const f of c.fields) {
    if (f.type === "bool") r[f.name] = false;
    else if (f.type === "number") r[f.name] = 0;
    else if (f.type === "json") r[f.name] = null;
    else if ((f.type === "select" || f.type === "relation" || f.type === "file") && f.maxSelect > 1) r[f.name] = [];
    else if (f.type === "geoPoint") r[f.name] = { lat: 0, lon: 0 };
    else r[f.name] = "";
  }
  return r;
}

// What a history entry's update changed, field by field.
function changedFields(entry) {
  const names = Object.keys({ ...entry.before, ...entry.after });
  return names.filter((n) => JSON.stringify(entry.before?.[n]) !== JSON.stringify(entry.after?.[n]));
}

function RecordHistory({ collection: c, recordId, saved }) {
  const [entries, setEntries] = useState(null);
  const [error, setError] = useState(null);
  useEffect(() => {
    // a later request (after another save) replaces this one: its answer is dropped
    let current = true;
    api
      .get(`/api/collections/${enc(c.name)}/records/${enc(recordId)}/history` + qs({ perPage: 20 }))
      .then((res) => {
        if (!current) return;
        setEntries(res);
        setError(null);
      })
      .catch((err) => current && setError(err));
    return () => {
      current = false;
    };
  }, [recordId, saved]);
  const who = (actor) => (actor ? `${actor.type === "record" ? "user" : actor.type === "apiKey" ? "API key" : "superuser"} ${actor.id || ""}` : "not signed in");
  const show = (value) => (value === undefined ? "—" : stringify(value));
  return html`<div class="meta-item" style="margin-top:14px">
    <span class="k">History</span>
    ${error
      ? html`<span class="small muted">${error.message}</span>`
      : !entries
      ? html`<${Skeleton} height=${40} />`
      : !entries.items.length
      ? html`<span class="small faint">No changes recorded.</span>`
      : entries.items.map(
          (e) => html`<details key=${e.id} class="small">
            <summary>${e.action} · ${relativeTime(e.created)}</summary>
            <div class="tiny faint">${formatDate(e.created)} · ${who(e.actor)}</div>
            ${e.action === "update" &&
            changedFields(e).map(
              (n) => html`<div class="tiny" style="word-break:break-all"><b>${n}</b>: <span class="faint">${show(e.before?.[n])}</span> → ${show(e.after?.[n])}</div>`
            )}
          </details>`
        )}
    ${entries && entries.totalItems > entries.items.length && html`<span class="tiny faint">${entries.totalItems - entries.items.length} older not shown.</span>`}
  </div>`;
}

export function RecordEditor({ collection: c, recordId, onClose, onSaved, onDeleted }) {
  const isNew = recordId === "new";
  const isAuth = c.type === "auth";
  const readonly = c.type === "view";
  // the copy this editor was opened with (Duplicate), and whether it took unsaved edits
  const [copy] = useState(() => {
    const taken = isNew && pendingCopy?.record.collectionId === c.id ? pendingCopy : null;
    if (isNew) pendingCopy = null;
    return taken;
  });
  const [record, setRecord] = useState(() => (isNew ? copy?.record ?? blank(c) : null));
  const [original, setOriginal] = useState(null);
  // what a new record starts from: unchanged, there is nothing to lose
  const [start] = useState(record);
  // counts the saves made while the editor stays open (a record need not have an updated field)
  const [saves, setSaves] = useState(0);
  const [files, setFiles] = useState({});
  const [password, setPassword] = useState("");
  const [passwordConfirm, setPasswordConfirm] = useState("");
  const [changePassword, setChangePassword] = useState(isNew);
  const [errors, setErrors] = useState({});
  // the JSON fields whose text doesn't parse: their value is still the last one that did
  const [broken, setBroken] = useState({});
  const invalid = Object.keys(broken).filter((name) => broken[name]);
  const [saving, setSaving] = useState(false);
  // one save at a time, whatever starts it (a button, Enter or the shortcut); after one that
  // closes the editor, none
  const busy = useRef(false);
  // whether this editor is still the open one: the end of a request doesn't close another
  const shown = useRef(true);
  useEffect(() => () => (shown.current = false), []);
  const [loadError, setLoadError] = useState(null);

  useEffect(() => {
    if (isNew) return;
    const relations = c.fields.filter((f) => f.type === "relation").map((f) => f.name);
    api
      .get(`/api/collections/${enc(c.name)}/records/${enc(recordId)}` + qs({ expand: relations.join(",") }))
      .then((r) => {
        setRecord(r);
        setOriginal(r);
      })
      .catch(setLoadError);
  }, [recordId]);

  const set = (name, value) => setRecord((r) => ({ ...r, [name]: value }));
  const fields = c.fields.filter((f) => !(isAuth && AUTH_SPECIAL.includes(f.name)) && f.type !== "password" && f.type !== "autodate");
  const autodates = c.fields.filter((f) => f.type === "autodate");

  const save = async (keepOpen = false) => {
    if (busy.current) return;
    if (invalid.length) {
      setErrors(Object.fromEntries(invalid.map((name) => [name, "Not valid JSON."])));
      toast.error(`${invalid.join(", ")}: not valid JSON. Nothing was saved.`);
      return;
    }
    busy.current = true;
    // (the form is locked while it saves, so that nothing typed is replaced by what comes back)
    const focused = document.activeElement;
    setSaving(true);
    setErrors({});
    try {
      const data = {};
      for (const f of c.fields) {
        if (f.type === "file" || f.type === "autodate" || f.type === "password") continue;
        if (!isNew && JSON.stringify(record[f.name]) === JSON.stringify(original[f.name])) continue;
        if (f.name === "id" && (!isNew || !record.id)) continue;
        data[f.name] = record[f.name];
      }
      if (isAuth && changePassword && password) {
        data.password = password;
        data.passwordConfirm = passwordConfirm;
      }
      const fileFields = c.fields.filter((f) => f.type === "file" && files[f.name]);
      let body = data;
      if (fileFields.length) {
        body = new FormData();
        for (const f of fileFields) {
          const state = files[f.name];
          if (state.removed && state.removed.length) data[f.name + "-"] = state.removed;
          for (const file of state.added || []) body.append(f.name + "+", file);
        }
        body.append("@jsonPayload", stringify(data));
      }
      const saved = isNew
        ? await api.post(`/api/collections/${enc(c.name)}/records`, body)
        : await api.patch(`/api/collections/${enc(c.name)}/records/${enc(recordId)}`, body);
      toast(isNew ? "Record created." : "Record saved.");
      setFiles({});
      setPassword("");
      setPasswordConfirm("");
      if (!keepOpen || isNew) holder.released = true;
      onSaved(saved, keepOpen, shown.current);
      if (keepOpen && !isNew) {
        setRecord({ ...saved, expand: record.expand });
        setOriginal({ ...saved, expand: record.expand });
        setSaves((n) => n + 1);
        busy.current = false;
      }
    } catch (err) {
      busy.current = false;
      setErrors(err.fieldErrors ? err.fieldErrors() : {});
      toast.error(err);
    } finally {
      setSaving(false);
      // back to where the person was, once the form is unlocked
      if (focused && focused.closest(".record-fields")) setTimeout(() => focused.isConnected && focused.focus());
    }
  };

  const remove = async () => {
    const ok = await confirmDialog({ title: "Delete this record?", message: "Cascading relations and its files are deleted too.", confirm: "Delete", danger: true });
    if (!ok) return;
    try {
      await api.delete(`/api/collections/${enc(c.name)}/records/${enc(recordId)}`);
      toast("Record deleted.");
      holder.released = true;
      onDeleted(shown.current);
    } catch (err) {
      toast.error(err);
    }
  };

  const impersonate = async () => {
    try {
      const res = await api.post(`/api/collections/${enc(c.name)}/impersonate/${enc(recordId)}`, { duration: 3600 });
      await navigator.clipboard.writeText(res.token);
      toast("A one-hour auth token was copied.", "info");
    } catch (err) {
      toast.error(err);
    }
  };

  const revokeTokens = async () => {
    const ok = await confirmDialog({ title: "Sign out everywhere?", message: "Every token this record has been issued stops working, on every instance.", confirm: "Sign out" });
    if (!ok) return;
    try {
      await api.post(`/api/collections/${enc(c.name)}/records/${enc(recordId)}/revoke-tokens`, {});
      toast("Signed out everywhere: its tokens no longer work.", "info");
    } catch (err) {
      toast.error(err);
    }
  };

  const requestVerification = async () => {
    try {
      await api.post(`/api/collections/${enc(c.name)}/request-verification`, { email: record.email });
      toast("Verification email sent.", "info");
    } catch (err) {
      toast.error(err);
    }
  };

  const requestReset = async () => {
    try {
      await api.post(`/api/collections/${enc(c.name)}/request-password-reset`, { email: record.email });
      toast("Password reset email sent.", "info");
    } catch (err) {
      toast.error(err);
    }
  };

  // (set up as the form renders: after an effect's delay, a shortcut pressed straight after
  // typing would save what was there before)
  useLayoutEffect(() => {
    const fn = (e) => {
      if ((e.ctrlKey || e.metaKey) && e.key === "Enter" && record && !readonly) {
        e.preventDefault();
        if (!e.repeat) save(false);
      }
    };
    window.addEventListener("keydown", fn);
    return () => window.removeEventListener("keydown", fn);
  });

  const before = isNew ? start : original;
  const edited =
    !!copy?.edited ||
    invalid.length > 0 ||
    Object.values(files).some((f) => f.added?.length || f.removed?.length) ||
    (changePassword && !!(password || passwordConfirm)) ||
    (!!before && JSON.stringify(record) !== JSON.stringify(before));
  const dirty = isNew || edited;
  // another address than this record's closes the editor
  const holder = useUnsaved(!readonly && edited, (path) => {
    const to = match("/data/:collection/:tab/:record", path);
    return !(to && to.tab === "records" && to.record === recordId && (to.collection === c.name || to.collection === c.id));
  });

  return html`<${Modal} size="drawer" onClose=${onClose} confirmClose=${() => mayDrop([holder])}>
    ${(close) => html`
      <${SheetHead}
        title=${isNew ? `New ${c.name} record` : record ? recordLabel(record, c) : "Loading…"}
        subtitle=${isNew ? "Fill in the fields and create" : html`<span class="mono">${recordId}</span>`}
        onClose=${close}
      >
        ${!isNew && !readonly &&
        html`<${Menu}
          trigger=${(toggle) => html`<${IconButton} icon="more" label="More" onClick=${toggle} />`}
          items=${[
            { icon: "copy", label: "Copy JSON", onClick: () => navigator.clipboard.writeText(stringify(record, null, 2)).then(() => toast("Copied.")) },
            {
              icon: "layers",
              label: "Duplicate",
              onClick: async () => {
                if (!(await mayDrop([holder], "The copy takes your changes; this record stays as it was saved."))) return;
                // (the copy holds the edits, so closing it asks too)
                const carried = edited;
                const copy = { ...record, id: "" };
                // files and unique values aren't copied
                for (const f of c.fields) if (f.type === "file") copy[f.name] = f.maxSelect > 1 ? [] : "";
                if (isAuth) copy.email = "";
                pendingCopy = { record: copy, edited: carried };
                toast("Edit the copy, then create it.", "info");
                location.hash = `#/data/${enc(c.name)}/records/new`;
              },
            },
            isAuth && "-",
            isAuth && { icon: "key", label: "Impersonate (copy token)", onClick: impersonate },
            isAuth && { icon: "logout", label: "Sign out everywhere", onClick: revokeTokens },
            isAuth && !record?.verified && { icon: "mail", label: "Send verification email", onClick: requestVerification },
            isAuth && { icon: "lock", label: "Send password reset email", onClick: requestReset },
            "-",
            { icon: "trash", label: "Delete", danger: true, onClick: remove },
          ]}
        />`}
      </${SheetHead}>
      ${loadError
        ? html`<div class="sheet-body"><${Callout} kind="danger">${loadError.message}</${Callout}></div>`
        : !record
        ? html`<div class="sheet-body stack">${[0, 1, 2, 3].map(() => html`<${Skeleton} height=${58} />`)}</div>`
        : html`<div class="record-layout" inert=${saving}>
            <form class="record-fields stack loose" onSubmit=${(e) => {
              e.preventDefault();
              save();
            }}>
              ${isAuth &&
              html`<div class="card pad stack" style="background:var(--surface-2)">
                <div class="row"><${Icon} name="key" size=${16} /><b>Account</b></div>
                <${Field} label="Email" error=${errors.email} required=${c.fields.find((f) => f.name === "email")?.required}>
                  <${Input} type="email" value=${record.email} invalid=${!!errors.email} onInput=${(v) => set("email", v)} />
                </${Field}>
                <div class="row wrap" style="gap:20px">
                  <${Switch} checked=${record.emailVisibility} onChange=${(v) => set("emailVisibility", v)} label="Public email" />
                  <${Switch} checked=${record.verified} onChange=${(v) => set("verified", v)} label="Verified" />
                </div>
                ${!isNew && html`<${Switch} checked=${changePassword} onChange=${setChangePassword} label="Change password" />`}
                ${changePassword &&
                html`<div class="grid-2 enter">
                  <${Field} label="Password" required=${isNew} error=${errors.password}><${Input} type="password" autocomplete="new-password" value=${password} invalid=${!!errors.password} onInput=${setPassword} /></${Field}>
                  <${Field} label="Confirm password" required=${isNew} error=${errors.passwordConfirm}><${Input} type="password" autocomplete="new-password" value=${passwordConfirm} invalid=${!!errors.passwordConfirm} onInput=${setPasswordConfirm} /></${Field}>
                </div>`}
              </div>`}
              ${fields.map(
                (f) => html`<${FieldInput}
                  key=${f.name}
                  field=${f}
                  value=${record[f.name]}
                  record=${record}
                  isNew=${isNew}
                  error=${errors[f.name]}
                  onChange=${(v) => set(f.name, v)}
                  onInvalid=${(bad) => setBroken((now) => ({ ...now, [f.name]: bad }))}
                  files=${files[f.name]}
                  onFiles=${(state) => setFiles({ ...files, [f.name]: state })}
                />`
              )}
              <button type="submit" hidden></button>
            </form>
            <aside class="record-meta">
              ${!isNew &&
              html`<div class="meta-item"><span class="k">ID</span><span class="row mono small" style="gap:4px">${record.id}<${CopyButton} text=${record.id} /></span></div>`}
              ${autodates.map(
                (f) => html`<div class="meta-item">
                  <span class="k">${f.name}</span>
                  <span class="small">${record[f.name] ? html`${formatDate(record[f.name])}<div class="tiny faint">${relativeTime(record[f.name])}</div>` : html`<span class="faint">on save</span>`}</span>
                </div>`
              )}
              <div class="meta-item"><span class="k">Collection</span><span class="small">${c.name}</span></div>
              ${!isNew &&
              html`<div class="meta-item">
                <span class="k">API</span>
                <code class="tiny" style="word-break:break-all">/api/collections/${c.name}/records/${record.id}</code>
              </div>`}
              ${!isNew && c.history && html`<${RecordHistory} collection=${c} recordId=${recordId} saved=${saves} />`}
              <div class="tiny faint" style="margin-top:18px"><span class="kbd">Ctrl</span> <span class="kbd">↵</span> save</div>
            </aside>
          </div>`}
      ${!readonly &&
      html`<div class="sheet-foot">
        ${dirty && !isNew && html`<span class="small muted row" style="gap:6px"><span class="dot warn"></span>Unsaved changes</span>`}
        <span class="spacer"></span>
        <${Button} variant="ghost" onClick=${close}>Cancel</${Button}>
        ${!isNew && html`<${Button} onClick=${() => save(true)} loading=${saving} disabled=${!dirty}>Save and keep editing</${Button}>`}
        <${Button} variant="primary" onClick=${() => save(false)} loading=${saving} disabled=${!record || !dirty}>${isNew ? "Create record" : "Save"}</${Button}>
      </div>`}
    `}
  </${Modal}>`;
}
