// A collection's indexes (stored as CREATE INDEX statements, like PocketBase).
import { html, useState } from "../lib/core.js";
import { Icon } from "../lib/icons.js";
import { Button, IconButton, Field, Input, Select, Switch, Modal, SheetHead, Check, Empty, Callout, TextArea } from "../lib/ui.js";

const METHODS = ["btree", "gin", "gist", "brin", "hash"];

// The text inside the parenthesis at `open` and what follows its closing one, skipping quoted
// text and nested parentheses (an item may be `lower(title)`).
function parenthesized(sql, open) {
  const items = [];
  let depth = 0;
  let quote = "";
  let start = open + 1;
  for (let i = open; i < sql.length; i++) {
    const c = sql[i];
    if (quote) {
      if (c === quote) quote = "";
    } else if (c === "'" || c === '"' || c === "`") quote = c;
    else if (c === "(") depth++;
    else if (c === ")" || (c === "," && depth === 1)) {
      if (c === ")" && --depth > 0) continue;
      items.push(sql.slice(start, i).trim());
      start = i + 1;
      if (c === ")") return { items: items.filter(Boolean), rest: sql.slice(i + 1).trim() };
    }
  }
  return null;
}

export function parseIndex(sql) {
  const m = /^\s*CREATE\s+(UNIQUE\s+)?INDEX\s+(?:IF NOT EXISTS\s+)?[`"]?([^`"\s]+)[`"]?\s+ON\s+[`"]?[^`"\s(]+[`"]?\s*(?:USING\s+(\w+)\s*)?\(/i.exec(sql || "");
  const list = m && parenthesized(sql, m[0].length - 1);
  if (!list) return { unique: false, name: "", method: "btree", columns: [], rest: "", raw: sql };
  return {
    unique: !!m[1],
    name: m[2],
    method: (m[3] || "btree").toLowerCase(),
    // plain names lose their quotes, anything else is shown as written
    columns: list.items.map((c) => c.replace(/^[`"](\w+)[`"]/, "$1")),
    rest: list.rest.replace(/;$/, ""),
    raw: sql,
  };
}

function build(collection, { unique, name, method, columns, rest }) {
  // quotes the field an item starts with (`created DESC`); expressions are quoted already
  const cols = columns.map((c) => c.replace(/^\w+(?=$| )/, "`$&`")).join(", ");
  const using = method === "btree" ? "" : `USING ${method} `;
  return `CREATE ${unique ? "UNIQUE " : ""}INDEX \`${name}\` ON \`${collection}\` ${using}(${cols})${rest ? " " + rest : ""}`;
}

function IndexEditor({ draft, initial, onSave, onClose }) {
  const [unique, setUnique] = useState(initial ? initial.unique : false);
  const [columns, setColumns] = useState(initial ? initial.columns : []);
  const [method, setMethod] = useState(initial ? initial.method : "btree");
  const [name, setName] = useState(initial ? initial.name : "");
  // the picker only knows plain columns: an index with expressions is edited as a statement
  const [raw, setRaw] = useState(!!initial && initial.columns.some((c) => !/^\w+( (asc|desc))?$/i.test(c)));
  const [rawText, setRawText] = useState(initial ? initial.raw : "");
  const autoName = `idx_${draft.name}_${columns.join("_") || "x"}`.slice(0, 60);
  const fields = draft.fields.map((f) => f.name).filter((n) => n !== "id");
  const toggle = (c) => setColumns(columns.includes(c) ? columns.filter((x) => x !== c) : [...columns, c]);
  const sql = raw
    ? rawText
    : build(draft.name, { unique: unique && method === "btree", name: name || autoName, method, columns, rest: initial ? initial.rest : "" });
  return html`<${Modal} size="narrow" onClose=${onClose}>
    ${(close) => html`
      <${SheetHead} title=${initial ? "Edit index" : "New index"} icon="zap" onClose=${close} />
      <div class="sheet-body stack">
        ${raw
          ? html`<${Field} label="Statement"><${TextArea} code rows=${4} value=${rawText} onInput=${setRawText} /></${Field}>`
          : html`
              <div class="field">
                <span class="label">Columns (in order)</span>
                <div class="picker-list" style="max-height:220px">
                  ${fields.map(
                    (f) => html`<div class=${"picker-item" + (columns.includes(f) ? " on" : "")} onClick=${() => toggle(f)}>
                      <${Check} checked=${columns.includes(f)} onChange=${() => toggle(f)} />
                      <code class="grow">${f}</code>
                      ${columns.includes(f) && html`<span class="chip accent">${columns.indexOf(f) + 1}</span>`}
                    </div>`
                  )}
                </div>
              </div>
              <${Field} label="Method" help="btree suits equality and ranges; gin suits JSON, multiple values and text search; brin suits large tables written in order.">
                <${Select} value=${method} onChange=${setMethod} options=${METHODS} />
              </${Field}>
              ${method === "btree" && html`<${Switch} checked=${unique} onChange=${setUnique} label="Unique values" />`}
              <${Field} label="Name"><${Input} class="mono" value=${name} placeholder=${autoName} onInput=${setName} /></${Field}>
            `}
        <pre class="code" style="white-space:pre-wrap">${sql}</pre>
        <a class="small" href="#" onClick=${(e) => {
          e.preventDefault();
          if (!raw) setRawText(sql);
          setRaw(!raw);
        }}>${raw ? "Use the column picker" : "Write the statement myself"}</a>
      </div>
      <div class="sheet-foot">
        <span class="spacer"></span>
        <${Button} variant="ghost" onClick=${close}>Cancel</${Button}>
        <${Button} variant="primary" disabled=${!raw && columns.length === 0} onClick=${() => {
          onSave(sql);
          close();
        }}>${initial ? "Update" : "Add index"}</${Button}>
      </div>
    `}
  </${Modal}>`;
}

export function Indexes({ draft, setDraft, errors }) {
  const [editing, setEditing] = useState(null); // index number or "new"
  const list = draft.indexes || [];
  const save = (sql) => {
    const next = editing === "new" ? [...list, sql] : list.map((x, i) => (i === editing ? sql : x));
    setDraft({ ...draft, indexes: next });
  };
  const errorKeys = Object.keys(errors).filter((k) => k.startsWith("indexes"));
  return html`<div class="stack page-narrow">
    <div class="row">
      <div class="grow small muted">Indexes speed up filters and sorting; unique indexes reject duplicates.</div>
      <${Button} variant="primary" icon="plus" onClick=${() => setEditing("new")}>New index</${Button}>
    </div>
    ${errorKeys.length > 0 && html`<${Callout} kind="danger">${errors[errorKeys[0]]}</${Callout}>`}
    ${list.length === 0
      ? html`<div class="card"><${Empty} icon="zap" title="No indexes">Add one for the fields you filter or sort by most.</${Empty}></div>`
      : html`<div class="stack tight">
          ${list.map((sql, i) => {
            const idx = parseIndex(sql);
            return html`<div class="card" style=${{ "--i": i, padding: "12px 14px" }}>
              <div class="row">
                <span class="field-type-badge"><${Icon} name="zap" size=${15} /></span>
                <div class="grow">
                  <div class="row" style="gap:8px"><code><b>${idx.name || "index"}</b></code>${idx.unique && html`<span class="chip accent">unique</span>`}${idx.method !== "btree" && html`<span class="chip outline">${idx.method}</span>`}</div>
                  <div class="chips" style="margin-top:4px">${idx.columns.map((c) => html`<span class="chip outline mono">${c}</span>`)}</div>
                </div>
                <${IconButton} icon="edit" label="Edit" onClick=${() => setEditing(i)} />
                <${IconButton} icon="trash" label="Remove" onClick=${() => setDraft({ ...draft, indexes: list.filter((_, j) => j !== i) })} />
              </div>
            </div>`;
          })}
        </div>`}
    ${editing !== null &&
    html`<${IndexEditor}
      draft=${draft}
      initial=${editing === "new" ? null : parseIndex(list[editing])}
      onSave=${save}
      onClose=${() => setEditing(null)}
    />`}
  </div>`;
}
