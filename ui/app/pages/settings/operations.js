// Settings → Backups, and what ran: the history of backups and automations (/api/jobs/runs).
import { html, useState, useEffect, cx } from "../../lib/core.js";
import { api, qs, enc, getFileToken, BASE } from "../../lib/api.js";
import { Icon } from "../../lib/icons.js";
import { Button, IconButton, Field, Input, NumberInput, Select, Switch, Skeleton, Empty, Segmented, toast, confirmDialog } from "../../lib/ui.js";
import { bytes, formatDate, formatDateIn, relativeTime, timeZones, browserTimeZone } from "../../lib/format.js";
import { Card } from "./shared.js";
import { S3Fields, TestS3 } from "./storage.js";
import { useMyRole, OwnerNote } from "./team.js";

// the text of a file the user picks (at most `max` bytes), or null when none is. The input is
// kept in the page while the dialog is open: some browsers drop a detached one before it fires.
const pickText = (max = 64 * 1024) =>
  new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.accept = ".txt,text/plain";
    input.hidden = true;
    const done = (text) => {
      input.remove();
      resolve(text);
    };
    input.onchange = () => {
      const file = input.files && input.files[0];
      if (!file) return done(null);
      if (file.size > max) {
        toast.error("That file is too large to be an identity file.");
        return done(null);
      }
      file.text().then(done, () => done(null));
    };
    input.addEventListener("cancel", () => done(null));
    document.body.append(input);
    input.click();
  });

export const ms = (n) => (n == null ? "—" : n < 1000 ? `${n} ms` : n < 60000 ? `${(n / 1000).toFixed(1)} s` : `${Math.round(n / 60000)} min`);

export function StatusChip({ status }) {
  const kind = status === "ok" ? "ok" : status === "error" ? "danger" : "warn";
  const label = { ok: "Succeeded", error: "Failed", skipped: "Skipped" }[status] || "Running";
  return html`<span class=${"chip " + kind}>${label}</span>`;
}

// the latest runs of a kind of job (or of one job)
// What a run did, in a few words, from the result a job type recorded
function runSummary(meta) {
  if (!meta) return "";
  const n = (v, one, many) => `${v} ${v === 1 ? one : many}`;
  // an automation: how far its steps got
  if (Array.isArray(meta.steps)) return `${n(meta.steps.length, "step", "steps")}${meta.stoppedAt ? `, ended at “${meta.stoppedAt}”` : ""}`;
  if (meta.deleted != null) return `Deleted ${n(meta.deleted, "record", "records")}${meta.collection ? ` from ${meta.collection}` : ""}`;
  if (meta.sent != null) return `Sent ${n(meta.sent, "email", "emails")}`;
  if (meta.status != null) return `HTTP ${meta.status}`;
  if (meta.rows != null) return `${n(meta.rows, "row", "rows")}${meta.affectedRows ? `, ${meta.affectedRows} changed` : ""}`;
  return "";
}

export function JobHistory({ kind, job, refreshKey, names = {}, empty = "Nothing has run yet." }) {
  const [data, setData] = useState(null);
  const [status, setStatus] = useState("");
  const [open, setOpen] = useState(null);
  useEffect(() => {
    api
      .get("/api/jobs/runs" + qs({ kind, job, status: status || undefined, limit: 100 }))
      .then(setData)
      .catch((err) => {
        toast.error(err);
        setData({ items: [], total: 0, ok: 0, errors: 0 });
      });
  }, [kind, job, status, refreshKey]);
  if (!data) return html`<${Skeleton} height=${120} />`;
  return html`<div class="stack">
    <div class="row wrap">
      <span class="small muted">${data.total} run${data.total === 1 ? "" : "s"} · ${data.ok} succeeded · ${data.errors} failed</span>
      <span class="spacer"></span>
      <${Segmented} value=${status} onChange=${setStatus} options=${[{ value: "", label: "All" }, { value: "ok", label: "Succeeded" }, { value: "error", label: "Failed" }]} />
    </div>
    ${data.items.length === 0
      ? html`<${Empty} icon="clock" title="No runs">${empty}</${Empty}>`
      : html`<div class="table-wrap"><table class="table runs-table">
          <thead><tr><th>Started</th><th>Job</th><th>Trigger</th><th>Result</th><th class="num">Took</th><th>Details</th></tr></thead>
          <tbody>
            ${data.items.map(
              (r) => html`<tr key=${r.id} class=${cx({ "row-error": r.status === "error" })} onClick=${() => setOpen(open === r.id ? null : r.id)}>
                <td title=${formatDate(r.started)}><span class="mono small">${formatDate(r.started)}</span><div class="tiny muted">${relativeTime(r.started)}</div></td>
                <td class="mono small">${r.kind === "backup" ? (r.job === "auto" ? "automatic backup" : "backup") : names[r.job] || r.job}</td>
                <td><span class="chip outline">${r.trigger === "schedule" ? "scheduled" : r.trigger}</span></td>
                <td><${StatusChip} status=${r.status} /></td>
                <td class="num mono small">${ms(r.durationMs)}</td>
                <td class="small">
                  ${runSummary(r.meta) && html`<span>${runSummary(r.meta)}</span>`}
                  ${r.meta && r.meta.key && html`<span class="mono">${r.meta.key}</span> · ${bytes(r.meta.size || 0)} ${r.meta.encrypted ? html`· <${Icon} name="lock" size=${12} /> encrypted` : r.meta.encrypted === false ? "· not encrypted" : ""}`}
                  ${(r.status === "error" || r.status === "skipped") && html`<div class=${cx("run-detail", { open: open === r.id })}>${r.detail}</div>`}
                </td>
              </tr>`
            )}
          </tbody>
        </table></div>`}
  </div>`;
}

// When the automatic backup runs next, on the clocks of the saved time zone (and in UTC, which
// every date in the API is in)
function NextRun({ cron, zone }) {
  const [job, setJob] = useState(null);
  useEffect(() => {
    api
      .get("/api/crons")
      .then((jobs) => setJob(jobs.find((j) => j.id === "__pbAutoBackup__") || null))
      .catch(() => setJob(null));
  }, [cron, zone]);
  if (!cron || !job || !job.next) return null;
  const next = job.next;
  const at = job.timezone || "UTC"; // the server's answer
  return html`<span class="small muted row wrap tight"><${Icon} name="clock" size=${13} /> Next: <b>${formatDateIn(next, at)}</b> (${relativeTime(next)})${at !== "UTC" && html` <span class="tiny" title="UTC, which every date in the API is in">= ${formatDateIn(next, "UTC")}</span>`}</span>`;
}

// The time zone the schedule is read in (backups and the cron jobs of hooks): 03:00 means 03:00
// on its clocks. UTC until changed, as in PocketBase.
function TimeZoneField({ s }) {
  const zone = s.draft.schedule.timezone;
  const mine = browserTimeZone();
  const names = timeZones();
  if (!names.includes(zone)) names.push(zone);
  return html`<div class="span-all">
    <${Field} label="Time zone" error=${s.errors["schedule.timezone"]} help="The schedule above, your automations, and the cron jobs of your hooks, are read on this zone's clocks. UTC is the default; pick a zone, or use your device's, if the schedule should follow local clocks. Daylight saving is handled for you.">
      <div class="row wrap tight">
        <${Select} class="tz-select" aria-label="Time zone" value=${zone} onChange=${(v) => s.set("schedule.timezone", v)} options=${names} />
        ${zone !== mine && html`<button type="button" class="chip selectable outline" onClick=${() => s.set("schedule.timezone", mine)}>Use this device's: ${mine}</button>`}
        ${zone !== "UTC" && html`<button type="button" class="chip selectable outline" onClick=${() => s.set("schedule.timezone", "UTC")}>UTC</button>`}
      </div>
    </${Field}>
  </div>`;
}

export function Backups({ s }) {
  const [list, setList] = useState(null);
  const [busy, setBusy] = useState("");
  const [canBackup, setCanBackup] = useState(true);
  const [filter, setFilter] = useState("all");
  const [tab, setTab] = useState("files");
  const role = useMyRole();
  const [refresh, setRefresh] = useState(0);
  const load = () =>
    api
      .get("/api/backups")
      .then((l) => setList(l.sort((a, b) => (a.modified < b.modified ? 1 : -1))))
      .catch((err) => {
        toast.error(err);
        setList([]);
      });
  useEffect(() => {
    load();
    api.get("/api/health").then((h) => setCanBackup(h.data.canBackup !== false)).catch(() => {});
  }, []);
  const after = () => {
    load();
    setRefresh((n) => n + 1);
  };
  const create = async () => {
    setBusy("create");
    try {
      await api.post("/api/backups", {});
      toast("Backup created.");
    } catch (err) {
      toast.error(err);
    } finally {
      setBusy("");
      after();
    }
  };
  const upload = async (file) => {
    if (!file) return;
    const form = new FormData();
    form.append("file", file);
    setBusy("upload");
    try {
      await api.post("/api/backups/upload", form);
      toast("Backup uploaded.");
      load();
    } catch (err) {
      toast.error(err);
    } finally {
      setBusy("");
    }
  };
  const download = async (key) => {
    try {
      const token = await getFileToken();
      window.open(`${BASE}/api/backups/${enc(key)}${qs({ token })}`, "_blank");
    } catch (err) {
      toast.error(err);
    }
  };
  const restore = async (key) => {
    // one encrypted for an offline key needs its identity file, used for this restore only
    const offline = (list || []).some((b) => b.key === key && b.encryption === "recipient");
    const ok = await confirmDialog({
      title: "Restore this backup?",
      message:
        "Everything — collections, records, files, settings and images — is replaced with the backup. Indexes, triggers, columns and other changes you made to collection tables in SQL are not kept. Everyone is signed out." +
        (offline ? " It's encrypted for an offline key: pick its identity file next. The file is used for this restore only, and never stored." : ""),
      confirm: offline ? "Pick the identity file" : "Restore",
      danger: true,
      typed: "restore",
    });
    if (!ok) return;
    let body;
    if (offline) {
      const identity = await pickText();
      if (!identity) return;
      body = { identity };
    }
    setBusy(key);
    try {
      await api.post(`/api/backups/${enc(key)}/restore`, body);
      toast("Backup restored. Sign in again.", "info");
      setTimeout(() => location.reload(), 1200);
    } catch (err) {
      // what's wrong with the identity file, when that's it
      const field = err && err.fieldErrors ? err.fieldErrors().identity : null;
      toast.error(field || err);
      // how it's encrypted may have been unknown (null) when the list was read: read it again
      load();
    } finally {
      setBusy("");
    }
  };
  const remove = async (key) => {
    if (!(await confirmDialog({ title: `Delete ${key}?`, confirm: "Delete", danger: true }))) return;
    try {
      await api.delete(`/api/backups/${enc(key)}`);
      toast("Backup deleted.");
      load();
    } catch (err) {
      toast.error(err);
    }
  };
  const d = s.draft;
  const shown = (list || []).filter((b) => filter === "all" || (filter === "auto" ? b.auto : !b.auto));
  const total = (list || []).reduce((n, b) => n + b.size, 0);
  const unencrypted = (list || []).filter((b) => b.encrypted === false).length;
  return html`<div class="stack loose">
    <${Card}
      title="Backups"
      subtitle=${list ? `${list.length} · ${bytes(total)} · the database, files and images in one zip` : "The database, files and images in one zip"}
      icon="archive"
      actions=${html`<div class="row">
        <label class="btn sm"><${Icon} name="upload" size=${15} /><span>${busy === "upload" ? "Uploading…" : "Upload"}</span><input type="file" accept=".zip" hidden onChange=${(e) => upload(e.target.files[0])} /></label>
        <${Button} size="sm" variant="primary" icon="plus" loading=${busy === "create"} disabled=${!canBackup} onClick=${create}>Create backup</${Button}>
      </div>`}
    >
      <div class="row wrap">
        <${Segmented} value=${tab} onChange=${setTab} options=${[{ value: "files", label: "Backups" }, { value: "history", label: "History" }]} />
        <span class="spacer"></span>
        ${tab === "files" && html`<${Segmented} value=${filter} onChange=${setFilter} options=${[{ value: "all", label: "All" }, { value: "auto", label: "Automatic" }, { value: "manual", label: "Manual" }]} />`}
      </div>
      ${tab === "history"
        ? html`<${JobHistory} kind="backup" refreshKey=${refresh} empty="Automatic and manual backups show up here once they run." />`
        : list === null
        ? html`<${Skeleton} height=${48} />`
        : shown.length === 0
        ? html`<${Empty} icon="archive" title="No backups here">Create one now, or schedule them below.</${Empty}>`
        : html`<div class="stack tight">
            ${unencrypted > 0 &&
            html`<div class="small muted row"><${Icon} name="unlock" size=${14} /> ${unencrypted} not encrypted: encrypt new ones for an offline key (<code>slonbase backup keygen</code>, then <code>SLONBASE_BACKUPS_RECIPIENT</code>) or with a passphrase (<code>SLONBASE_BACKUPS_ENCRYPTION_KEY</code>).</div>`}
            ${shown.map(
              (b, i) => html`<div class="backup-row" style=${{ "--i": i }}>
                <span class=${cx("backup-lock", { on: b.encrypted })} title=${b.encrypted ? "Encrypted" : b.encrypted === false ? "Not encrypted" : "Unknown"}>
                  <${Icon} name=${b.encrypted ? "lock" : "unlock"} size=${15} />
                </span>
                <div class="grow">
                  <div class="row tight"><span class="mono small ellipsis">${b.key}</span>${b.auto && html`<span class="chip outline">automatic</span>`}${b.encryption === "recipient" ? html`<span class="chip ok" title="Only its identity file, kept offline, can decrypt it">offline key</span>` : b.encrypted ? html`<span class="chip ok">encrypted</span>` : b.encrypted === false ? html`<span class="chip warn">not encrypted</span>` : null}</div>
                  <div class="tiny muted">${bytes(b.size)} · ${formatDate(b.modified)} · ${relativeTime(b.modified)}</div>
                </div>
                ${role === "owner" && html`<${IconButton} icon="download" label="Download" onClick=${() => download(b.key)} />`}
                <${Button} size="sm" icon="undo" loading=${busy === b.key} onClick=${() => restore(b.key)}>Restore</${Button}>
                <${IconButton} icon="trash" label="Delete" onClick=${() => remove(b.key)} />
              </div>`
            )}
          </div>`}
    </${Card}>
    <${Card} title="Schedule" subtitle=${`Automatic backups (cron syntax, on ${d.schedule.timezone} time)`} icon="clock" actions=${html`<${NextRun} cron=${s.saved.backups.cron} zone=${s.saved.schedule.timezone} />`}>
      <div class="grid-2">
        <${Field} label="Schedule" error=${s.errors["backups.cron"]} help=${`e.g. 0 3 * * * for every day at 03:00 ${d.schedule.timezone === "UTC" ? "UTC" : "(" + d.schedule.timezone + ")"} — empty turns it off`}>
          <${Input} class="mono" value=${d.backups.cron} onInput=${(v) => s.set("backups.cron", v)} placeholder="0 3 * * *" />
        </${Field}>
        <${Field} label="Keep" help="How many automatic backups to keep: older ones are deleted (also when you lower this). Manual backups are never deleted."><${NumberInput} min="1" value=${d.backups.cronMaxKeep} onInput=${(v) => s.set("backups.cronMaxKeep", v)} /></${Field}>
        <${TimeZoneField} s=${s} />
      </div>
      <div class="chips">
        ${[
          ["Daily 03:00", "0 3 * * *"],
          ["Every 6 hours", "0 */6 * * *"],
          ["Weekly", "0 3 * * 0"],
          ["Off", ""],
        ].map(([label, cron]) => html`<button type="button" class=${"chip selectable " + (d.backups.cron === cron ? "accent" : "outline")} onClick=${() => s.set("backups.cron", cron)}>${label}</button>`)}
      </div>
    </${Card}>
    <${Card} title="Store backups in S3" icon="cloud" actions=${html`<${Switch} checked=${d.backups.s3.enabled} onChange=${(v) => s.set("backups.s3.enabled", v)} label=${d.backups.s3.enabled ? "On" : "Off"} />`}>
      <${OwnerNote} />
      ${d.backups.s3.enabled && html`<${S3Fields} s=${s} path="backups.s3" errors=${s.errors} /><div class="row"><span class="spacer"></span><${TestS3} filesystem="backups" disabled=${s.dirty} /></div>`}
    </${Card}>
  </div>`;
}


// ---------------------------------------------------------------------------------------------
