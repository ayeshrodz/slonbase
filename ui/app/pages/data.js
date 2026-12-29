// The data workspace: the collections panel and a collection's tabs. Schema, rules,
// indexes, auth options and settings edit one draft, saved from the floating save bar.
import { html, useState, useEffect, useLayoutEffect, useRef, useMemo, useStore, navigate, route, match, cx, lazy } from "../lib/core.js";
import { api, enc } from "../lib/api.js";
import { app, loadCollections, upsertCollection, removeCollection, collectionByName, retryCollections } from "../lib/state.js";
import { useUnsaved } from "../lib/guard.js";
import { Icon } from "../lib/icons.js";
import { mergeCollection } from "../lib/merge.js";
import { Button, Tabs, CollectionGlyph, CopyButton, Empty, Modal, SheetHead, Field, Input, NumberInput, TextArea, Switch, Select, Segmented, Callout, LoadFailed, toast, confirmDialog, Menu } from "../lib/ui.js";
import { DataOverview, groupCollections } from "./collections.js";
import { Records } from "./records.js";
import { Schema } from "./schema.js";
import { Rules } from "./rules.js";
import { Indexes } from "./indexes.js";
import { AuthOptions } from "./auth-options.js";
const ApiDocs = lazy(() => import("./api-docs.js"), "ApiDocs");

function clone(v) {
  return JSON.parse(JSON.stringify(v));
}

// The collections, grouped, in the sidebar (main.js): a filter, and a way to add one. The groups
// start closed (a long list would push the rest of the sidebar out of sight), and the one that
// holds the open collection opens by itself. What a person opens or closes is kept per browser.
const GROUPS_KEY = "slonbase.sidebar.groups";
const ALL_CLOSED = { general: true, auth: true, system: true };
function storedGroups() {
  try {
    const stored = JSON.parse(localStorage.getItem(GROUPS_KEY) || "null");
    if (stored && typeof stored === "object") return { ...ALL_CLOSED, ...stored };
  } catch {}
  return { ...ALL_CLOSED };
}

export function CollectionTree({ active, onNavigate }) {
  const collections = useStore(app, (s) => s.collections);
  const locked = useStore(app, (s) => s.hideControls);
  const [query, setQuery] = useState("");
  const [closed, setClosed] = useState(storedGroups);
  const q = query.trim().toLowerCase();
  const visible = collections.filter((c) => !q || c.name.toLowerCase().includes(q));
  const groups = groupCollections(visible);
  const toggle = (id) => {
    const next = { ...closed, [id]: !closed[id] };
    setClosed(next);
    try {
      localStorage.setItem(GROUPS_KEY, JSON.stringify(next));
    } catch {}
  };
  // opening a collection (from a card, a link, the palette) shows where it is
  useEffect(() => {
    const open = collections.find((c) => c.name === active || c.id === active);
    if (!open) return;
    const group = open.system ? "system" : open.type === "auth" ? "auth" : "general";
    setClosed((now) => (now[group] ? { ...now, [group]: false } : now));
    // eslint-disable-next-line react-hooks/exhaustive-deps -- only when another collection is opened or one comes or goes, not when a group is closed by hand
  }, [active, collections.length]);
  return html`<div class="tree" aria-label="Collections">
    <div class="tree-head side-label">
      <a class="section-title" href="#/data" onClick=${onNavigate}>Collections</a>
      <span class="spacer"></span>
      ${!locked &&
      html`<a class="icon-btn sm" href="#/data?new=1" aria-label="New collection" data-tip="New collection" onClick=${onNavigate}>
        <${Icon} name="plus" size=${15} />
      </a>`}
    </div>
    ${collections.length > 6 &&
    html`<label class="tree-filter side-label">
      <${Icon} name="search" size=${14} />
      <input placeholder="Filter" value=${query} onInput=${(e) => setQuery(e.target.value)} aria-label="Filter collections" />
    </label>`}
    ${groups.map(
      (g) =>
        (g.items.length > 0 || (g.id === "general" && !q)) &&
        html`<div class="tree-group">
          <button
            class=${cx("tree-group-title side-label", { closed: closed[g.id] && !q })}
            aria-expanded=${!closed[g.id] || !!q}
            onClick=${() => toggle(g.id)}
          >
            <${Icon} name="chevronDown" size=${12} /> ${g.title}<span class="spacer"></span><span class="tree-count">${g.items.length}</span>
          </button>
          ${(!closed[g.id] || q) &&
          html`<div class="tree-items">
            ${g.items.map(
              (c) => html`<a
                href=${"#/data/" + enc(c.name)}
                class=${cx("coll-item", { on: c.name === active || c.id === active })}
                aria-current=${c.name === active || c.id === active ? "page" : undefined}
                data-tip=${c.name}
                onClick=${onNavigate}
              >
                <${CollectionGlyph} collection=${c} />
                <span class="grow ellipsis side-label">${c.name}</span>
              </a>`
            )}
            ${g.id === "general" && g.items.length === 0 && html`<div class="small faint side-label" style="padding:4px 10px">No collections yet.</div>`}
          </div>`}
        </div>`
    )}
  </div>`;
}

// What a view query would give, before saving: its fields and a sample of its rows
// (POST /api/collections/meta/dry-run-view, nothing is saved).
function ViewPreview({ query }) {
  const [state, setState] = useState(null); // null, "busy", { fields, sample } or { error }
  const run = async () => {
    setState("busy");
    try {
      setState(await api.post("/api/collections/meta/dry-run-view", { query }));
    } catch (err) {
      const fields = err.fieldErrors ? err.fieldErrors() : {};
      setState({ error: fields.query || err.message });
    }
  };
  const columns = state && state.fields ? state.fields.slice(0, 8) : [];
  return html`<div class="view-preview">
    <div class="row">
      <${Button} size="sm" icon="play" loading=${state === "busy"} disabled=${!query.trim()} onClick=${run}>Preview</${Button}>
      <span class="small muted">Runs the query read-only and shows what the view would hold. Nothing is saved.</span>
    </div>
    ${state && state.error && html`<${Callout} kind="danger">${state.error}</${Callout}>`}
    ${state &&
    state.fields &&
    html`<div class="stack tight enter">
      <div class="row wrap" style="gap:6px">
        ${state.fields.map((f) => html`<span class="chip outline"><b>${f.name}</b> <span class="muted">${f.type}</span></span>`)}
      </div>
      ${state.sample.length === 0
        ? html`<div class="small muted">The query returns no rows yet.</div>`
        : html`<div class="grid-wrap" style="max-height:280px;min-height:0">
            <table class="grid">
              <thead><tr>${columns.map((f) => html`<th>${f.name}</th>`)}</tr></thead>
              <tbody>
                ${state.sample.map(
                  (r) => html`<tr style="cursor:default">${columns.map((f) => html`<td class=${f.name === "id" ? "mono small" : ""}>${cell(r[f.name])}</td>`)}</tr>`
                )}
              </tbody>
            </table>
          </div>`}
      <div class="tiny faint">${state.sample.length} of up to 10 rows${state.fields.length > columns.length ? ` · ${state.fields.length - columns.length} more columns not shown` : ""}</div>
    </div>`}
  </div>`;
}

function cell(v) {
  if (v === null || v === undefined || v === "") return html`<span class="faint">—</span>`;
  if (typeof v === "object") return JSON.stringify(v);
  return String(v);
}

// TimescaleDB, where the database has a version slonbase takes: { version, compression }, or
// null (asked each time a form that offers it opens: the answer is one query, and a failed one
// is no reason to hide it later).
function useTimescale() {
  const [info, setInfo] = useState(null);
  useEffect(() => {
    let live = true;
    api
      .get("/api/collections/meta/time-series")
      .then((r) => live && setInfo(r.timescaledb && r.timescaledb.supported ? r.timescaledb : null))
      .catch(() => {});
    return () => (live = false);
  }, []);
  return info;
}

function NewCollection({ onClose, initialType = "base" }) {
  const [name, setName] = useState("");
  const [type, setType] = useState(initialType);
  const [query, setQuery] = useState("SELECT id, created FROM posts");
  const [series, setSeries] = useState("");
  const [engine, setEngine] = useState("native");
  const timescaledb = useTimescale();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const submit = async (e, close) => {
    e.preventDefault();
    setBusy(true);
    setError("");
    try {
      const scaffolds = await api.get("/api/collections/meta/scaffolds");
      const body = clone(scaffolds[type] || { type, fields: [] });
      delete body.id;
      body.name = name.trim();
      if (type === "base" && series) {
        body.fields = [...(body.fields || []), { name: "created", type: "autodate", onCreate: true, onUpdate: false }];
        body.timeSeries = { field: "created", interval: series, retentionDays: 0 };
        if (timescaledb && engine === "timescaledb") body.timeSeries.engine = engine;
      }
      if (type === "view") {
        body.viewQuery = query;
        body.fields = [];
        body.listRule = body.viewRule = null;
      }
      const created = await api.post("/api/collections", body);
      upsertCollection(created);
      toast(`Created “${created.name}”.`);
      close();
      navigate(`/data/${enc(created.name)}/schema`);
    } catch (err) {
      const fields = err.fieldErrors ? err.fieldErrors() : {};
      setError(fields.name || fields.viewQuery || Object.values(fields)[0] || err.message);
    } finally {
      setBusy(false);
    }
  };
  const types = [
    { value: "base", label: "Base" },
    { value: "auth", label: "Auth" },
    { value: "view", label: "View" },
  ];
  const describe = {
    base: "Records with your own fields — posts, products, anything.",
    auth: "Users who can sign in: email, password, OAuth2, OTP and MFA.",
    view: "Read-only records from a SQL query; fields come from its columns.",
  };
  return html`<${Modal} size=${type === "view" ? "mid" : "narrow"} onClose=${onClose}>
    ${(close) => html`<form onSubmit=${(e) => submit(e, close)}>
      <${SheetHead} title="New collection" icon="data" onClose=${close} />
      <div class="sheet-body stack">
        <${Field} label="Name" error=${error} help="Letters, numbers and underscores, e.g. posts">
          <${Input} value=${name} onInput=${setName} autofocus placeholder="posts" class="mono" required />
        </${Field}>
        <div class="field">
          <span class="label">Type</span>
          <${Segmented} value=${type} onChange=${setType} options=${types} />
          <span class="help">${describe[type]}</span>
        </div>
        ${type === "base" &&
        html`<${Field} label="Time series" help="For events and readings: the table is partitioned by time, so old records can be dropped at once. This can't be changed later.">
          <${Select} value=${series} onChange=${setSeries} options=${[{ value: "", label: "No" }, { value: "day", label: "A partition a day" }, { value: "week", label: "A partition a week" }, { value: "month", label: "A partition a month" }]} />
        </${Field}>`}
        ${type === "base" &&
        series &&
        timescaledb &&
        html`<${Field} label="Kept by" help=${`TimescaleDB ${timescaledb.version} is installed: its hypertables make chunks as records come${timescaledb.compression ? ", and can compress old ones" : ""}.`}>
          <${Select} value=${engine} onChange=${setEngine} options=${[{ value: "native", label: "PostgreSQL partitions" }, { value: "timescaledb", label: "TimescaleDB hypertable" }]} />
        </${Field}>`}
        ${type === "view" &&
        html`<${Field} label="Query" help="A SELECT returning an id column; collections are tables by their names (FROM posts). Needs the SQL console (--sql-console).">
          <${TextArea} code rows=${5} value=${query} onInput=${setQuery} />
        </${Field}>
        <${ViewPreview} query=${query} />`}
      </div>
      <div class="sheet-foot">
        <span class="spacer"></span>
        <${Button} variant="ghost" onClick=${close}>Cancel</${Button}>
        <${Button} variant="primary" type="submit" loading=${busy} disabled=${!name.trim()}>Create</${Button}>
      </div>
    </form>`}
  </${Modal}>`;
}

const TABS = (c, locked) =>
  [
    { id: "records", label: "Records", icon: "table" },
    !locked && { id: "schema", label: "Schema", icon: "columns", badge: c.fields.filter((f) => !f.system).length },
    !locked && { id: "rules", label: "API rules", icon: "shield" },
    !locked && c.type === "auth" && { id: "auth", label: "Sign-in", icon: "key" },
    !locked && (c.type !== "view" || c.materialized) && { id: "indexes", label: "Indexes", icon: "zap", badge: c.indexes.length },
    { id: "api", label: "API", icon: "code" },
    !locked && { id: "settings", label: "Settings", icon: "settings" },
  ].filter(Boolean);

function CollectionSettings({ draft, setDraft, collection }) {
  const [refreshing, setRefreshing] = useState(false);
  const hypertable = draft.timeSeries && draft.timeSeries.engine === "timescaledb";
  const timescaledb = useTimescale();
  const remove = async () => {
    const ok = await confirmDialog({
      title: `Delete “${collection.name}”?`,
      message: "Its table and every record and file in it are deleted. This can't be undone.",
      confirm: "Delete collection",
      danger: true,
      typed: collection.name,
    });
    if (!ok) return;
    try {
      await api.delete(`/api/collections/${enc(collection.id)}`);
      removeCollection(collection.id);
      toast(`Deleted “${collection.name}”.`);
      navigate("/data");
    } catch (err) {
      toast.error(err);
    }
  };
  const truncate = async () => {
    const ok = await confirmDialog({
      title: `Delete every record of “${collection.name}”?`,
      message: "Cascading relations and files are deleted too.",
      confirm: "Delete all records",
      danger: true,
      typed: collection.name,
    });
    if (!ok) return;
    try {
      await api.delete(`/api/collections/${enc(collection.id)}/truncate`);
      toast("All records deleted.");
    } catch (err) {
      toast.error(err);
    }
  };
  const setHistory = (history) => {
    // (null turns it off; a collection that never had it is left without the key)
    const next = { ...draft, history };
    if (!history && !collection.history) delete next.history;
    setDraft(next);
  };
  const refreshView = async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      await api.post(`/api/collections/${enc(collection.id)}/refresh`);
      toast("The view has been refreshed.");
    } catch (err) {
      toast.error(err);
    } finally {
      setRefreshing(false);
    }
  };
  const duplicate = async () => {
    const copy = clone(collection);
    delete copy.id;
    delete copy.created;
    delete copy.updated;
    copy.name = collection.name + "_copy";
    copy.indexes = [];
    // an exclude constraint's name, like an index's, is unique among all collections
    copy.constraints = (copy.constraints || []).filter((k) => k.type !== "exclude");
    copy.fields = copy.fields.map((f) => ({ ...f, id: "" }));
    try {
      const created = await api.post("/api/collections", copy);
      upsertCollection(created);
      toast(`Created “${created.name}”.`);
      navigate(`/data/${enc(created.name)}/schema`);
    } catch (err) {
      toast.error(err);
    }
  };
  return html`<div class="stack loose enter page-narrow">
    <div class="card">
      <div class="card-head"><h3>General</h3></div>
      <div class="card-body stack">
        <${Field} label="Name" help=${collection.system ? "System collections can't be renamed." : "Renaming keeps records, but clients using the old name break."}>
          <${Input} class="mono" value=${draft.name} disabled=${collection.system} onInput=${(v) => setDraft({ ...draft, name: v })} />
        </${Field}>
        <div class="row small muted">ID <code>${collection.id}</code><${CopyButton} text=${collection.id} /></div>
      </div>
    </div>
    ${draft.timeSeries &&
    html`<div class="card">
      <div class="card-head"><h3>Time series</h3><span class="small muted">${hypertable ? "A TimescaleDB hypertable" : "Partitioned"} by <code>${draft.timeSeries.field}</code>, one ${hypertable ? "chunk" : "partition"} a ${draft.timeSeries.interval}</span></div>
      <div class="card-body stack">
        <${Field} label="Keep records for (days)" help=${`Older ${hypertable ? "chunks" : "partitions"} are dropped, without events or history. 0 keeps records for good.`}>
          <${NumberInput} min="0" value=${draft.timeSeries.retentionDays} onInput=${(v) => setDraft({ ...draft, timeSeries: { ...draft.timeSeries, retentionDays: v } })} />
        </${Field}>
        ${hypertable &&
        ((timescaledb && timescaledb.compression) || draft.timeSeries.compressAfterDays > 0) &&
        html`<${Field} label="Compress after (days)" help="Chunks whose records are all older are compressed. A field's type can't change, nor a computed field be added, while it is on. 0 turns it off, decompressing the table.">
          <${NumberInput} min="0" value=${draft.timeSeries.compressAfterDays || 0} onInput=${(v) => setDraft({ ...draft, timeSeries: { ...draft.timeSeries, compressAfterDays: v } })} />
        </${Field}>`}
      </div>
    </div>`}
    ${collection.type !== "view" &&
    !collection.system &&
    html`<div class="card">
      <div class="card-head"><h3>History</h3><span class="small muted">What records held before and after each change, and who made it</span></div>
      <div class="card-body stack">
        <${Switch} checked=${!!draft.history} onChange=${(v) => setHistory(v ? { rule: null, retentionDays: 0 } : null)} label="Keep the history of changes" />
        ${draft.history &&
        html`<div class="row wrap" style="align-items:flex-start;gap:12px">
          <${Field} label="Keep for (days)" help="0 keeps changes for good.">
            <${NumberInput} min="0" value=${draft.history.retentionDays} onInput=${(v) => setHistory({ ...draft.history, retentionDays: v })} />
          </${Field}>
          <${Field} label="Who else can read it" help="A rule applied to the record. Empty: only superusers.">
            <${Input} class="mono" value=${draft.history.rule || ""} onInput=${(v) => setHistory({ ...draft.history, rule: v.trim() ? v : null })} placeholder="owner = @request.auth.id" />
          </${Field}>
        </div>`}
      </div>
    </div>`}
    ${collection.type === "view" &&
    html`<div class="card">
      <div class="card-head"><h3>View query</h3><span class="small muted">Fields are rebuilt from its columns when you save</span></div>
      <div class="card-body stack">
        <${TextArea} code rows=${8} value=${draft.viewQuery || ""} onInput=${(v) => setDraft({ ...draft, viewQuery: v })} />
        <span class="help small muted">Return an <code>id</code> column. Collections are tables by their names, e.g. <code>FROM posts</code>.</span>
        <${ViewPreview} query=${draft.viewQuery || ""} />
        <${Switch} checked=${draft.materialized} onChange=${(v) => setDraft({ ...draft, materialized: v })} label="Materialized: keep the rows until refreshed" />
        ${draft.materialized &&
        html`<div class="row wrap" style="align-items:flex-end;gap:12px">
          <${Field} label="Refresh schedule" help="A cron expression, e.g. */15 * * * *. Empty: only when you ask.">
            <${Input} class="mono" value=${draft.refreshCron || ""} onInput=${(v) => setDraft({ ...draft, refreshCron: v })} placeholder="@hourly" />
          </${Field}>
          ${collection.materialized && html`<${Button} icon="refresh" loading=${refreshing} onClick=${refreshView}>Refresh now</${Button}>`}
        </div>`}
      </div>
    </div>`}
    ${!collection.system &&
    html`<div class="card" style="border-color:color-mix(in srgb,var(--danger),transparent 70%)">
      <div class="card-head"><h3 style="color:var(--danger)">Danger zone</h3></div>
      <div class="card-body stack">
        <div class="row"><div class="grow"><b>Duplicate</b><div class="small muted">A new collection with the same fields and rules, without records.</div></div><${Button} icon="copy" onClick=${duplicate}>Duplicate</${Button}></div>
        ${collection.type !== "view" && html`<div class="row"><div class="grow"><b>Delete all records</b><div class="small muted">Empties the collection; the schema stays.</div></div><${Button} variant="danger-ghost" icon="trash" onClick=${truncate}>Truncate</${Button}></div>`}
        <div class="row"><div class="grow"><b>Delete the collection</b><div class="small muted">Removes the table, its records and files.</div></div><${Button} variant="danger" icon="trash" onClick=${remove}>Delete</${Button}></div>
      </div>
    </div>`}
  </div>`;
}

function confirmChanged(collection, theirs, conflicts) {
  const both = conflicts.length ? ` Both of you changed ${conflicts.join(", ")}: your version replaces the other one.` : "";
  return confirmDialog({
    title: `“${collection.name}” changed since you opened it`,
    message: `Changed meanwhile: ${theirs.join(", ")}. Your changes are saved on top, and the rest stays as it is now.${both}`,
    confirm: "Save my changes",
    danger: conflicts.length > 0,
  });
}

// The server numbers `fields.N.` errors by the list that was sent, which after a merge is not the
// draft's: they are renumbered for the editor's cards (-1: a field the draft doesn't have).
function draftErrors(errors, sent, draft) {
  return Object.fromEntries(
    Object.entries(errors).map(([key, message]) => [
      key.replace(/^fields\.(\d+)\./, (_, n) => {
        const field = sent[n] || {};
        // (by name for a field the draft has no id for: one added here)
        const byId = draft.findIndex((f) => field.id && f.id === field.id);
        return `fields.${byId >= 0 ? byId : draft.findIndex((f) => !f.id && f.name === field.name)}.`;
      }),
      message,
    ])
  );
}

function CollectionView({ collection, tab, recordId }) {
  const [draft, setDraft] = useState(() => clone(collection));
  const [saving, setSaving] = useState(false);
  const [errors, setErrors] = useState({});
  // the draft starts over when the stored collection changes, not when the view appears: that
  // effect runs a moment later, over what may already have been typed
  const started = useRef(collection.updated);
  useEffect(() => {
    if (started.current === collection.updated) return;
    started.current = collection.updated;
    setDraft(clone(collection));
    setErrors({});
    // eslint-disable-next-line react-hooks/exhaustive-deps -- only when the stored collection changes: a new object alone keeps the draft
  }, [collection.updated]);
  const dirty = useMemo(() => JSON.stringify(draft) !== JSON.stringify(collection), [draft, collection]);
  // the draft lasts as long as this collection is shown (one deleted meanwhile has none)
  useUnsaved(
    () => dirty && !!collectionByName(collection.id),
    (path) => {
      const to = match("/data/:collection?/:tab?/:record?", path);
      return !(to && to.collection && collectionByName(to.collection)?.id === collection.id);
    }
  );
  const locked = useStore(app, (s) => s.hideControls);
  const collections = useStore(app, (s) => s.collections);
  const tabs = TABS(collection, locked);
  const active = tabs.some((t) => t.id === tab) ? tab : "records";

  // one save at a time, also while it asks
  const busy = useRef(false);
  // the collection may have changed since this page loaded it (someone else, another tab, a
  // script): only what was edited here is sent, on top of what is stored now, and after asking
  const save = async () => {
    if (busy.current) return;
    busy.current = true;
    setSaving(true);
    setErrors({});
    let sent = draft;
    try {
      const url = `/api/collections/${enc(collection.id)}`;
      const stored = await api.get(url);
      const { body, theirs, conflicts } = mergeCollection(collection, draft, stored);
      if (stored.updated !== collection.updated && theirs.length && !(await confirmChanged(collection, theirs, conflicts))) return;
      sent = { ...draft, ...body };
      const saved = await api.patch(url, body);
      upsertCollection(saved);
      toast("Changes saved.");
      if (saved.name !== collection.name) navigate(`/data/${enc(saved.name)}/${active}`, true);
    } catch (err) {
      const fields = err.fieldErrors ? err.fieldErrors() : {};
      setErrors(draftErrors(fields, sent.fields, draft.fields));
      const key = Object.keys(fields)[0];
      if (key) {
        const m = /^fields\.(\d+)\.(.+)$/.exec(key);
        const where = m ? `${(sent.fields[Number(m[1])] || {}).name || "field"} → ${m[2]}` : key === "viewQuery" ? "Query" : key;
        toast.error(`${where}: ${fields[key]}`);
      } else {
        toast.error(err);
      }
    } finally {
      busy.current = false;
      setSaving(false);
    }
  };

  // drops the edits, and shows the collection as it is stored now: nothing can be edited until
  // it is here, or it would replace what was typed meanwhile
  const [discarding, setDiscarding] = useState(false);
  // counts the discards: the tabs start over, with what they keep of their own
  const [discards, setDiscards] = useState(0);
  // the removed saved fields as they were edited, by id, for Restore
  const removedFields = useRef(new Map());
  const discard = async () => {
    setDiscards((n) => n + 1);
    setDraft(clone(collection));
    setErrors({});
    setDiscarding(true);
    try {
      const stored = await api.get(`/api/collections/${enc(collection.id)}`);
      started.current = stored.updated;
      setDraft(clone(stored));
      upsertCollection(stored);
      if (stored.name !== collection.name) navigate(`/data/${enc(stored.name)}/${active}`, true);
    } catch {
    } finally {
      setDiscarding(false);
    }
  };

  // (set as the page is drawn, not a moment later: a key pressed right after a change of tab is
  // for that tab)
  useLayoutEffect(() => {
    const fn = (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key === "s" && dirty) {
        e.preventDefault();
        if (!e.repeat) save();
      }
    };
    window.addEventListener("keydown", fn);
    return () => window.removeEventListener("keydown", fn);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- save() is new on every render; what it reads is listed
  }, [dirty, draft, collection, active]);

  const props = { draft, setDraft, collection, errors };
  return html`<div class="enter" key=${collection.id}>
    <a class="coll-back small" href="#/data"><${Icon} name="chevronLeft" size=${13} /> Collections</a>
    <div class="coll-header">
      <${CollectionGlyph} collection=${collection} />
      <div class="grow">
        <div class="row" style="gap:8px">
          <h1>${collection.name}</h1>
          <span class=${"chip " + (collection.type === "auth" ? "accent" : "outline")}>${collection.type}</span>
          ${collection.system && html`<span class="chip warn"><${Icon} name="lock" size=${12} /> system</span>`}
        </div>
        <div class="small muted row" style="gap:4px">${collection.id}<${CopyButton} text=${collection.id} label="Copy id" /></div>
      </div>
      <select class="input mobile-only" style="width:auto" aria-label="Collection" value=${collection.name} onChange=${(e) => navigate(`/data/${enc(e.target.value)}`)}>
        ${collections.map((c) => html`<option value=${c.name} selected=${c.id === collection.id}>${c.name}</option>`)}
      </select>
    </div>
    ${locked && html`<div style="margin-bottom:14px"><${Callout} icon="lock">Schema editing is locked in Settings → Application.</${Callout}></div>`}
    <${Tabs} tabs=${tabs} active=${active} onChange=${(id) => navigate(`/data/${enc(collection.name)}/${id}`)} />
    <div key=${`${active}:${discards}`} class="enter" inert=${discarding}>
      ${active === "records" && html`<${Records} collection=${collection} recordId=${recordId} />`}
      ${active === "schema" && html`<${Schema} ...${props} removedFields=${removedFields.current} />`}
      ${active === "rules" && html`<${Rules} ...${props} />`}
      ${active === "auth" && html`<${AuthOptions} ...${props} />`}
      ${active === "indexes" && html`<${Indexes} ...${props} />`}
      ${active === "api" && html`<${ApiDocs} collection=${collection} />`}
      ${active === "settings" && html`<${CollectionSettings} ...${props} />`}
    </div>
    ${dirty &&
    active !== "records" &&
    html`<div class="savebar">
      <${Icon} name="edit" size=${16} />
      <span class="grow">Unsaved changes to <b>${collection.name}</b></span>
      <${Button} variant="ghost" size="sm" icon="undo" onClick=${discard}>Discard</${Button}>
      <${Button} variant="primary" size="sm" loading=${saving} onClick=${save}>Save changes</${Button}>
    </div>`}
  </div>`;
}

export function DataWorkspace({ collection: name, tab, record }) {
  const collections = useStore(app, (s) => s.collections);
  const loaded = useStore(app, (s) => s.collectionsLoaded);
  const unloaded = useStore(app, (s) => !s.collectionsLoaded && s.collectionsError);
  const { query } = useStore(route);
  const [creating, setCreating] = useState(false);
  useEffect(() => {
    if (query.new) setCreating(true);
  }, [query.new]);
  useEffect(() => {
    if (!loaded) loadCollections().catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps -- once, as the workspace opens
  }, []);

  const collection = name && collections.find((c) => c.name === name || c.id === name);

  return html`<div class="workspace">
    <section class="workspace-main">
      ${collection
        ? html`<${CollectionView} key=${collection.id} collection=${collection} tab=${tab || "records"} recordId=${record} />`
        : loaded && name
        ? html`<${Empty} icon="search" title="Collection not found">There's no collection named “${name}”.</${Empty}>`
        : unloaded && name
        ? html`<${LoadFailed} error=${unloaded} onRetry=${retryCollections} />`
        : !name
        ? html`<${DataOverview} onNew=${() => setCreating(true)} />`
        : null}
    </section>
    ${creating &&
    html`<${NewCollection}
      initialType=${query.new === "auth" ? "auth" : "base"}
      onClose=${() => {
        setCreating(false);
        if (query.new) navigate(location.hash.replace(/^#/, "").replace(/[?&]new=(1|auth)/, ""), true);
      }}
    />`}
  </div>`;
}
