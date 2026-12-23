// Settings → Import & export: collections' schemas (PocketBase's format) and the settings,
// with what an import would change shown, collection by collection, before it's applied.
import { html, useState, useEffect, useStore, useMemo, cx } from "../../lib/core.js";
import { api } from "../../lib/api.js";
import { app, loadCollections } from "../../lib/state.js";
import { Icon } from "../../lib/icons.js";
import { Button, TextArea, Switch, Segmented, Callout, toast, confirmDialog, CollectionGlyph } from "../../lib/ui.js";
import { plural } from "../../lib/format.js";
import { same } from "../../lib/merge.js";
import { planImport } from "../../lib/import-plan.js";
import { download } from "../../lib/export.js";
import { Card } from "./shared.js";

const strip = ({ created, updated, ...c }) => c;

function Export() {
  const collections = useStore(app, (st) => st.collections);
  const [system, setSystem] = useState(false);
  const [pretty, setPretty] = useState(true);
  const candidates = collections.filter((c) => system || !c.system);
  const [picked, setPicked] = useState(null);
  const chosen = picked || new Set(candidates.filter((c) => !c.system).map((c) => c.id));
  const toggle = (id) => {
    const next = new Set(chosen);
    next.has(id) ? next.delete(id) : next.add(id);
    setPicked(next);
  };
  const out = candidates.filter((c) => chosen.has(c.id)).map(strip);
  const json = JSON.stringify(out, null, pretty ? 2 : 0);
  return html`<${Card} title="Export" subtitle="Collections' schemas as JSON (no records), for another installation or PocketBase" icon="download">
    <div class="row wrap">
      <${Switch} checked=${system} onChange=${setSystem} label="Include system collections" />
      <${Switch} checked=${pretty} onChange=${setPretty} label="Indented" />
      <span class="spacer"></span>
      <${Button} size="sm" variant="ghost" onClick=${() => setPicked(new Set(candidates.map((c) => c.id)))}>All</${Button}>
      <${Button} size="sm" variant="ghost" onClick=${() => setPicked(new Set())}>None</${Button}>
    </div>
    <div class="pick-grid">
      ${candidates.map(
        (c) => html`<label class=${cx("pick", { on: chosen.has(c.id) })}>
          <input type="checkbox" checked=${chosen.has(c.id)} onChange=${() => toggle(c.id)} />
          <${CollectionGlyph} collection=${c} size=${20} />
          <span class="ellipsis">${c.name}</span>
          <span class="tiny muted">${c.fields.length}</span>
        </label>`
      )}
    </div>
    <pre class="code" style="max-height:220px" tabindex="0" aria-label="The export">${json}</pre>
    <div class="row">
      <span class="small muted grow">${plural(out.length, "collection")} · ${(json.length / 1024).toFixed(1)} KB</span>
      <${Button} size="sm" icon="copy" disabled=${!out.length} onClick=${() => navigator.clipboard.writeText(json).then(() => toast("Copied."), toast.error)}>Copy</${Button}>
      <${Button} size="sm" variant="primary" icon="download" disabled=${!out.length} onClick=${() => download("slonbase_collections.json", json, "application/json")}>Download JSON</${Button}>
    </div>
  </${Card}>`;
}

// a rule in words where it isn't one
function ruleText(rule, value) {
  if (value === null) return rule === "authRule" || rule === "manageRule" ? "nobody" : "superusers only";
  return value === "" ? "everyone" : html`<code>${value}</code>`;
}

function Change({ diff }) {
  return html`<span class="diff-line">
    ${diff.added.length > 0 && html`<span class="diff-add">+ ${diff.added.join(", ")}</span>`}
    ${diff.changed.length > 0 && html`<span class="diff-change">~ ${diff.changed.join(", ")}</span>`}
    ${diff.removed.length > 0 && html`<span class="diff-remove">− ${diff.removed.join(", ")} (with ${diff.removed.length > 1 ? "their" : "its"} data)</span>`}
    ${diff.rules.map((r) => html`<span class="diff-change">${r.key}: ${ruleText(r.key, r.from)} → ${ruleText(r.key, r.to)}</span>`)}
    ${diff.indexes && html`<span class="diff-change">indexes</span>`}
    ${diff.other.length > 0 && html`<span class="diff-change">${diff.other.join(", ")}</span>`}
    ${diff.loses.length > diff.removed.length && html`<span class="diff-remove">deletes data</span>`}
  </span>`;
}

const samePlan = (a, b) => same(a.rows, b.rows) && same(a.removed.map((c) => c.id), b.removed.map((c) => c.id));

function Import() {
  const collections = useStore(app, (st) => st.collections);
  const [text, setText] = useState("");
  const [mode, setMode] = useState("merge");
  const [busy, setBusy] = useState(false);
  const [errors, setErrors] = useState(null);
  const parsed = useMemo(() => {
    if (!text.trim()) return { list: null, error: "" };
    try {
      const v = JSON.parse(text);
      const list = Array.isArray(v) ? v : Array.isArray(v.collections) ? v.collections : null;
      if (!list) return { list: null, error: "Expected a list of collections." };
      if (list.some((c) => !c || typeof c !== "object" || !c.name)) return { list: null, error: "Every collection needs a name." };
      return { list, error: "" };
    } catch (err) {
      return { list: null, error: err.message };
    }
  }, [text]);
  const plan = useMemo(() => parsed.list && planImport(collections, parsed.list, mode), [parsed, collections, mode]);
  // the plan is of the collections as they are now, not as the dashboard first loaded them
  useEffect(() => {
    if (parsed.list) loadCollections().catch(() => {});
  }, [parsed]);
  const run = async () => {
    setBusy(true);
    try {
      // they may have changed since the plan was shown: then the new plan is shown instead
      const now = planImport(await loadCollections(), parsed.list, mode);
      if (!samePlan(plan, now)) return toast("The collections changed since this plan was made. Check it and import again.", "info");
      await apply();
    } catch (err) {
      toast.error(err);
    } finally {
      setBusy(false);
    }
  };
  // what the import deletes, named and confirmed
  const losses = () => [
    ...(plan.removed.length ? [`${plural(plan.removed.length, "collection")} with their records: ${plan.removed.map((c) => c.name).join(", ")}.`] : []),
    ...plan.rows.filter((r) => r.diff?.loses.length).map((r) => `From ${r.name}: ${r.diff.loses.join(", ")}.`),
  ];
  const apply = async () => {
    const lost = losses();
    if (lost.length && !(await confirmDialog({ title: "Import and delete data?", message: `This deletes ${lost.join(" ")}`, confirm: "Import and delete", danger: true, typed: "delete" }))) return;
    setErrors(null);
    try {
      await api.put("/api/collections/import", { collections: parsed.list, deleteMissing: mode === "replace" });
      await loadCollections();
      toast("Collections imported.");
      setText("");
    } catch (err) {
      setErrors(err.data && err.data.collections ? err.data.collections : err.data || null);
      toast.error(err);
    }
  };
  const created = plan ? plan.rows.filter((r) => r.status === "create").length : 0;
  const updated = plan ? plan.rows.filter((r) => r.status === "update" && !r.diff.same).length : 0;
  const unchanged = plan ? plan.rows.filter((r) => r.status === "update" && r.diff.same).length : 0;
  return html`<${Card} title="Import" subtitle="Create or update collections from JSON (PocketBase exports work too)" icon="upload">
    <div class="row">
      <label class="btn sm"><${Icon} name="file" size=${15} /><span>Load a file</span><input type="file" accept=".json,application/json" hidden onChange=${async (e) => e.target.files[0] && setText(await e.target.files[0].text())} /></label>
      <span class="spacer"></span>
      <${Segmented} value=${mode} onChange=${setMode} options=${[{ value: "merge", label: "Merge" }, { value: "replace", label: "Replace" }]} />
    </div>
    <div class="small muted">${mode === "merge" ? "Collections in the file are created or updated; the others stay." : "The others are deleted, with their records: the installation ends up with exactly the file's collections."}</div>
    <${TextArea} code rows=${8} value=${text} onInput=${setText} placeholder="Paste the exported JSON" invalid=${!!parsed.error} aria-label="The collections to import, as JSON" />
    ${parsed.error && html`<span class="small" style="color:var(--danger)">${parsed.error}</span>`}
    ${plan &&
    html`<div class="stack tight enter">
      <div class="row wrap">
        <span class="chip ok">+ ${created} new</span>
        <span class="chip warn">~ ${updated} changed</span>
        ${unchanged > 0 && html`<span class="chip outline">${unchanged} unchanged</span>`}
        ${mode === "replace" && html`<span class="chip danger">− ${plan.removed.length} deleted</span>`}
      </div>
      <div class="table-wrap"><table class="table import-plan">
        <thead><tr><th>Collection</th><th>What happens</th></tr></thead>
        <tbody>
          ${plan.rows.map(
            (r) => html`<tr>
              <td><b>${r.name}</b> <span class="tiny muted">${r.type}</span></td>
              <td class="small">
                ${r.status === "create"
                  ? html`<span class="chip ok">new</span>`
                  : r.status === "skip"
                  ? html`<span class="muted">skipped (a system collection this installation doesn't have)</span>`
                  : r.diff.same
                  ? html`<span class="muted">no change</span>`
                  : html`<${Change} diff=${r.diff} />`}
              </td>
            </tr>`
          )}
          ${plan.removed.map((c) => html`<tr><td><b>${c.name}</b></td><td class="small"><span class="diff-remove">deleted, with its records</span></td></tr>`)}
        </tbody>
      </table></div>
      ${errors && html`<${Callout} kind="danger"><pre class="small" style="margin:0;white-space:pre-wrap">${JSON.stringify(errors, null, 2)}</pre></${Callout}>`}
      <div class="row"><span class="spacer"></span><${Button} variant="primary" icon="upload" loading=${busy} disabled=${!created && !updated && !plan.removed.length} onClick=${run}>Import</${Button}></div>
    </div>`}
  </${Card}>`;
}

// the settings, without passwords and secrets, to set up another installation alike
function SettingsTransfer({ onSettings }) {
  const [busy, setBusy] = useState(false);
  const exportSettings = async () => {
    try {
      const s = await api.get("/api/settings");
      download("slonbase_settings.json", JSON.stringify(s, null, 2), "application/json");
    } catch (err) {
      toast.error(err);
    }
  };
  const importSettings = async (file) => {
    if (!file) return;
    setBusy(true);
    try {
      const s = JSON.parse(await file.text());
      if (!s || typeof s !== "object" || !s.meta) throw new Error("That isn't a settings export.");
      if (!(await confirmDialog({ title: "Apply these settings?", message: "They replace this installation's settings, section by section. Passwords and secrets that are empty in the file are kept.", confirm: "Apply" }))) return;
      // images are this installation's own
      if (s.meta) for (const k of ["logo", "logoDark", "favicon"]) delete s.meta[k];
      if (s.login) for (const k of ["logo", "backgroundAsset"]) delete s.login[k];
      if (s.login && s.login.background === "asset") s.login.background = "none";
      onSettings(await api.patch("/api/settings", s));
      toast("Settings applied. Reload to see them everywhere.");
    } catch (err) {
      toast.error(err);
    } finally {
      setBusy(false);
    }
  };
  return html`<${Card} title="Settings" subtitle="Every setting, without passwords and secrets, as JSON" icon="settings">
    <div class="row">
      <span class="small muted grow">Images (Branding) aren't included: upload them on the other installation.</span>
      <label class=${cx("btn sm", { disabled: busy })}><${Icon} name="upload" size=${15} /><span>Apply a file</span><input type="file" accept=".json,application/json" hidden onChange=${(e) => importSettings(e.target.files[0])} /></label>
      <${Button} size="sm" icon="download" onClick=${exportSettings}>Export settings</${Button}>
    </div>
  </${Card}>`;
}

export function Transfer({ onSettings }) {
  return html`<div class="stack loose"><${Export} /><${Import} /><${SettingsTransfer} onSettings=${onSettings} /></div>`;
}
