// The schema editor: fields as cards that can be reordered, configured and removed.
import { html, useState, useRef, useEffect, useStore, cx } from "../lib/core.js";
import { Icon, FIELD_TYPES, fieldMeta } from "../lib/icons.js";
import { Button, IconButton, Field, Input, TextArea, NumberInput, ListInput, Switch, Modal, SheetHead, Menu, Callout, Select } from "../lib/ui.js";
import { app } from "../lib/state.js";

function defaults(type) {
  const base = { id: "", name: "", type, system: false, hidden: false, presentable: false, help: "" };
  const extra = {
    text: { min: 0, max: 0, pattern: "", autogeneratePattern: "", required: false, primaryKey: false },
    editor: { maxSize: 0, convertURLs: false, required: false },
    number: { min: null, max: null, onlyInt: false, required: false },
    bool: { required: false },
    email: { exceptDomains: [], onlyDomains: [], required: false },
    url: { exceptDomains: [], onlyDomains: [], required: false },
    date: { min: "", max: "", required: false },
    autodate: { onCreate: true, onUpdate: false },
    select: { values: [], maxSelect: 1, required: false },
    file: { maxSelect: 1, maxSize: 0, mimeTypes: [], thumbs: [], protected: false, required: false },
    relation: { collectionId: "", cascadeDelete: false, minSelect: 0, maxSelect: 1, required: false },
    json: { maxSize: 0, required: false },
    password: { min: 8, max: 0, pattern: "", cost: 0, required: false },
    geoPoint: { required: false },
    vector: { dimensions: 1536, metric: "cosine", required: false },
    geography: { shape: "", required: false },
  };
  return { ...base, ...(extra[type] || {}) };
}

function ValuesEditor({ values, onChange }) {
  const [text, setText] = useState("");
  const add = () => {
    const v = text.trim();
    if (v && !values.includes(v)) onChange([...values, v]);
    setText("");
  };
  return html`<div class="stack tight">
    <div class="chips">
      ${values.map(
        (v) => html`<span class="chip accent">${v}<button type="button" aria-label="Remove" onClick=${() => onChange(values.filter((x) => x !== v))}><${Icon} name="close" size=${12} /></button></span>`
      )}
      ${values.length === 0 && html`<span class="small faint">No values yet</span>`}
    </div>
    <div class="row">
      <${Input} value=${text} onInput=${setText} placeholder="Add a value and press Enter" onKeyDown=${(e) => {
        if (e.key === "Enter") {
          e.preventDefault();
          add();
        }
      }} />
      <${Button} size="sm" icon="plus" onClick=${add}>Add</${Button}>
    </div>
  </div>`;
}

const GENERATABLE = ["text", "number", "bool", "date"];

function TypeOptions({ field, set, collections, collectionId, errs = {} }) {
  const n = (key, label, help, attrs = {}) => html`<${Field} label=${label} help=${help} error=${errs[key]}>
    <${NumberInput} value=${field[key]} onInput=${(v) => set({ [key]: v })} ...${attrs} />
  </${Field}>`;
  const t = (key, label, help, attrs = {}) => html`<${Field} label=${label} help=${help} error=${errs[key]}>
    <${Input} class=${attrs.mono ? "mono" : ""} value=${field[key] ?? ""} onInput=${(v) => set({ [key]: v })} placeholder=${attrs.placeholder} />
  </${Field}>`;
  const l = (key, label, help, placeholder) => html`<${Field} label=${label} help=${help} error=${errs[key]}>
    <${ListInput} value=${field[key]} onChange=${(v) => set({ [key]: v })} placeholder=${placeholder} />
  </${Field}>`;
  switch (field.type) {
    case "text":
      return html`<div class="grid-2">
        ${n("min", "Min length")}${n("max", "Max length", "0 for no limit")}
        ${t("pattern", "Pattern", "A regular expression the value must match", { mono: true, placeholder: "^[a-z]+$" })}
        ${t("autogeneratePattern", "Autogenerate", "A regular expression new values are generated from when empty, e.g. INV-[0-9]{6}", { mono: true })}
        ${!field.primaryKey && !(field.system && field.name === "tokenKey") && html`<div class="field"><span class="label">Case</span><${Switch} checked=${field.caseInsensitive} onChange=${(v) => set({ caseInsensitive: v })} label="Ignore case (equality, unique indexes, sorting)" /></div>`}
        <div class="field"><span class="label">Generator</span><${Switch} checked=${field.autogenerate === "uuidv7"} onChange=${(v) => set({ autogenerate: v ? "uuidv7" : "" })} label="Time-ordered UUIDs when empty" /></div>
      </div>`;
    case "editor":
      return html`<div class="grid-2">${n("maxSize", "Max size (bytes)", "0 for the default")}
        <div class="field"><span class="label">URLs</span><${Switch} checked=${field.convertURLs} onChange=${(v) => set({ convertURLs: v })} label="Convert to relative" /></div></div>`;
    case "number":
      return html`<div class="stack"><div class="grid-3">${n("min", "Min", "", { empty: null, step: "any" })}${n("max", "Max", "", { empty: null, step: "any" })}
        <div class="field"><span class="label">Integers</span><${Switch} checked=${field.onlyInt} onChange=${(v) => set({ onlyInt: v })} label="Only integers" /></div></div>
      <div class="grid-3">
        <${Field} label="Storage" help="Fixed once the field is saved" error=${errs.storage}>
          <${Select} value=${field.storage || ""} options=${[{ value: "", label: "Float" }, { value: "bigint", label: "64-bit integer" }, { value: "decimal", label: "Exact decimal" }]}
            onChange=${(v) => set(v === "decimal" ? { storage: v, precision: 18, scale: 2 } : { storage: v, precision: 0, scale: 0 })} />
        </${Field}>
        ${field.storage === "decimal" && html`${n("precision", "Digits", "In all, up to 36")}${n("scale", "Decimals", "After the point")}`}
      </div></div>`;
    case "geography":
      return html`<${Field} label="Shape" help="A saved field can only be widened to any shape" error=${errs.shape}>
        <${Select} value=${field.shape || ""} options=${[{ value: "", label: "Any" }, ...["Point", "LineString", "Polygon", "MultiPoint", "MultiLineString", "MultiPolygon"].map((v) => ({ value: v, label: v }))]} onChange=${(v) => set({ shape: v })} />
      </${Field}>`;
    case "vector":
      return html`<div class="grid-2">${n("dimensions", "Dimensions", "As many numbers as your model returns; fixed once saved", { min: 1 })}
        <${Field} label="Distance" help="What vectorDistance() and @nearest measure" error=${errs.metric}>
          <${Select} value=${field.metric || "cosine"} options=${[{ value: "cosine", label: "Cosine" }, { value: "l2", label: "Euclidean (L2)" }, { value: "ip", label: "Inner product" }]} onChange=${(v) => set({ metric: v })} />
        </${Field}></div>`;
    case "email":
    case "url":
      return html`<div class="grid-2">${l("onlyDomains", "Only domains", "Comma separated", "example.com")}${l("exceptDomains", "Except domains", "Comma separated")}</div>`;
    case "date":
      return html`<div class="grid-2">${t("min", "Earliest", "", { placeholder: "2025-01-01 00:00:00.000Z" })}${t("max", "Latest")}</div>`;
    case "autodate":
      return html`<div class="row wrap" style="gap:22px">
        <${Switch} checked=${field.onCreate} onChange=${(v) => set({ onCreate: v })} label="Set on create" />
        <${Switch} checked=${field.onUpdate} onChange=${(v) => set({ onUpdate: v })} label="Set on update" />
      </div>`;
    case "select":
      return html`<div class="stack">
        <${Field} label="Values" error=${errs.values}><${ValuesEditor} values=${field.values || []} onChange=${(v) => set({ values: v })} /></${Field}>
        <div class="grid-2">${n("maxSelect", "Max selected", "More than 1 allows several values", { min: 1 })}</div>
      </div>`;
    case "file":
      return html`<div class="grid-2">
        ${n("maxSelect", "Max files", "", { min: 1 })}${n("maxSize", "Max size per file (bytes)", "0 for the default (Settings → File storage; 5 MB at first)")}
        ${l("mimeTypes", "Allowed types", "Empty allows any", "image/png, image/jpeg")}
        ${l("thumbs", "Thumbnail sizes", "e.g. 100x100, 0x300", "100x100")}
        <div class="field"><span class="label">Access</span><${Switch} checked=${field.protected} onChange=${(v) => set({ protected: v })} label="Protected (needs a file token)" /></div>
      </div>`;
    case "relation":
      return html`<div class="grid-2">
        <${Field} label="Collection" error=${errs.collectionId}>
          <${Select}
            value=${field.collectionId}
            onChange=${(v) => set({ collectionId: v })}
            options=${[{ value: "", label: "Choose a collection" }, ...collections.map((c) => ({ value: c.id, label: c.id === collectionId ? `${c.name} (itself)` : c.name }))]}
          />
        </${Field}>
        ${n("maxSelect", "Max records", "More than 1 stores a list", { min: 1 })}
        ${n("minSelect", "Min records")}
        <div class="field"><span class="label">On delete</span><${Switch} checked=${field.cascadeDelete} onChange=${(v) => set({ cascadeDelete: v })} label="Delete this record too" /></div>
      </div>`;
    case "json":
      return html`<div class="grid-2">${n("maxSize", "Max size (bytes)", "0 for the default")}</div>`;
    case "password":
      return html`<div class="grid-3">${n("min", "Min length")}${n("max", "Max length")}${n("cost", "bcrypt cost", "For bcrypt hashes; 0 for 10")}</div>`;
    default:
      return null;
  }
}

function FieldCard({ field, index, open, onToggle, onChange, onRemove, onRestore, removed, collections, collectionId, errs = {}, drag, fromView }) {
  const error = Object.values(errs)[0];
  const meta = fieldMeta(field.type);
  const set = (patch) => onChange({ ...field, ...patch });
  const locked = field.system || fromView;
  return html`<div
    class=${cx("field-card", { open, removed, dragging: drag.dragging === index, "drop-target": drag.over === index && drag.dragging !== index })}
    draggable=${drag.handle === index}
    onDragStart=${(e) => {
      e.dataTransfer.effectAllowed = "move";
      drag.start(index);
    }}
    onDragOver=${(e) => {
      e.preventDefault();
      drag.enter(index);
    }}
    onDrop=${(e) => {
      e.preventDefault();
      drag.drop(index);
    }}
    onDragEnd=${drag.end}
  >
    <div class="field-card-head">
      <span class="drag-handle" onMouseDown=${() => drag.grab(index)} onMouseUp=${() => drag.grab(null)} title="Drag to reorder"><${Icon} name="grip" size=${16} /></span>
      <span class="field-type-badge tip" data-tip=${meta.label} style=${{ "--c": `var(--tone-${meta.tone || 1})` }}><${Icon} name=${meta.icon} size=${16} /></span>
      <input
        class="field-name-input"
        value=${field.name}
        disabled=${locked || removed}
        title=${fromView ? "Named by the view's query" : undefined}
        placeholder="field_name"
        aria-label="Field name"
        onInput=${(e) => set({ name: e.target.value })}
      />
      ${error && html`<span class="chip danger tip" data-tip=${error}><${Icon} name="warning" size=${12} /> invalid</span>`}
      ${field.required && html`<span class="chip outline">required</span>`}
      ${field.hidden && html`<span class="chip outline"><${Icon} name="eyeOff" size=${11} /> hidden</span>`}
      ${field.presentable && html`<span class="chip outline">presentable</span>`}
      ${field.system && html`<span class="chip warn"><${Icon} name="lock" size=${11} /> system</span>`}
      ${fromView && !field.system && html`<span class="chip outline">${fieldMeta(field.type).label}</span>`}
      ${removed
        ? html`<${Button} size="xs" icon="undo" onClick=${onRestore}>Restore</${Button}>`
        : html`<${IconButton} size="sm" icon=${open ? "chevronUp" : "settings"} label=${open ? "Close options" : "Options"} onClick=${onToggle} />
            ${!locked && html`<${IconButton} size="sm" icon="trash" label="Remove" onClick=${onRemove} />`}`}
    </div>
    ${open &&
    !removed &&
    html`<div class="field-card-body stack">
      <div class="row wrap" style="gap:22px">
        ${field.type !== "autodate" && field.type !== "bool" && !field.primaryKey && html`<${Switch} checked=${field.required} onChange=${(v) => set({ required: v })} label="Required" />`}
        ${!field.primaryKey && html`<${Switch} checked=${field.hidden} onChange=${(v) => set({ hidden: v })} label="Hidden from the API" />`}
        <${Switch} checked=${field.presentable} onChange=${(v) => set({ presentable: v })} label="Presentable" />
      </div>
      ${errs.name && html`<span class="small" style="color:var(--danger)">Name: ${errs.name}</span>`}
      ${!fromView && html`<${TypeOptions} field=${field} set=${set} collections=${collections} collectionId=${collectionId} errs=${errs} />`}
      ${!fromView && !field.system && GENERATABLE.includes(field.type) && html`<${Field} label="Generated from" help="An expression over the other fields, e.g. price * qty. Leave empty for a field that is filled in." error=${errs.generated}>
        <${Input} class="mono" value=${field.generated ?? ""} onInput=${(v) => set({ generated: v, ...(v ? { required: false } : {}) })} />
      </${Field}>`}
      <${Field} label="Help text" help="Shown under the input in the record editor">
        <${Input} value=${field.help} onInput=${(v) => set({ help: v })} />
      </${Field}>
    </div>`}
  </div>`;
}

function TypePicker({ onPick, onClose, auth }) {
  const types = FIELD_TYPES.filter((t) => t.type !== "password" || auth);
  return html`<${Modal} size="mid" onClose=${onClose}>
    ${(close) => html`
      <${SheetHead} title="Add a field" subtitle="Pick a type — it can't be changed later" icon="plus" onClose=${close} />
      <div class="sheet-body">
        <div class="type-grid">
          ${types.map(
            (t, i) => html`<button class="type-tile" style=${{ "--i": i }} onClick=${() => {
              onPick(t.type);
              close();
            }}>
              <span class="field-type-badge" style=${{ "--c": `var(--tone-${t.tone})` }}><${Icon} name=${t.icon} size=${16} /></span>
              <span><b>${t.label}</b><div class="small muted">${t.hint}</div></span>
            </button>`
          )}
        </div>
      </div>
    `}
  </${Modal}>`;
}

export function Schema({ draft, setDraft, collection, errors, removedFields }) {
  const collections = useStore(app, (s) => s.collections);
  const [open, setOpen] = useState(null);
  const [picking, setPicking] = useState(false);
  const [dragState, setDragState] = useState({ handle: null, dragging: null, over: null });
  const fields = draft.fields;

  const update = (i, field) => setDraft({ ...draft, fields: fields.map((f, j) => (j === i ? field : f)) });
  const add = (type) => {
    const base = defaults(type);
    let name = type === "relation" ? "relation" : type === "file" ? "file" : type;
    let k = 1;
    while (fields.some((f) => f.name === name)) name = `${type}${++k}`;
    base.name = name;
    setDraft({ ...draft, fields: [...fields, base] });
    setOpen(fields.length);
    setTimeout(() => {
      const inputs = document.querySelectorAll(".field-name-input");
      const last = inputs[inputs.length - 1];
      if (last) {
        last.focus();
        last.select();
      }
    }, 60);
  };
  const remove = (i) => {
    if (fields[i].id) removedFields.set(fields[i].id, fields[i]);
    setDraft({ ...draft, fields: fields.filter((_, j) => j !== i) });
  };
  // back where it was among the saved ones, with what had been edited in it
  const restore = (f) => {
    const next = [...fields];
    next.splice(collection.fields.indexOf(f), 0, JSON.parse(JSON.stringify(removedFields.get(f.id) || f)));
    setDraft({ ...draft, fields: next });
  };

  const drag = {
    ...dragState,
    grab: (i) => setDragState((s) => ({ ...s, handle: i })),
    start: (i) => setDragState((s) => ({ ...s, dragging: i })),
    enter: (i) => setDragState((s) => (s.over === i ? s : { ...s, over: i })),
    drop: (i) => {
      const from = dragState.dragging;
      if (from === null || from === i) return;
      const next = [...fields];
      const [moved] = next.splice(from, 1);
      next.splice(i, 0, moved);
      setDraft({ ...draft, fields: next });
      setOpen(null);
    },
    end: () => setDragState({ handle: null, dragging: null, over: null }),
  };

  // The saved fields the draft no longer has stay listed (struck through) until saved. Worked
  // out from the two, so it holds whatever tab was shown meanwhile. (A new field with the name
  // and type of a removed one takes its place, values and all.)
  const stillRemoved = collection.fields.filter(
    (r) => !fields.some((f) => f.id === r.id || (!f.id && f.type === r.type && f.name.toLowerCase() === r.name.toLowerCase()))
  );
  const fieldErrors = (i) => {
    const prefix = `fields.${i}.`;
    const out = {};
    for (const [k, v] of Object.entries(errors)) if (k.startsWith(prefix)) out[k.slice(prefix.length)] = v;
    return out;
  };
  // open the first field with an error
  useEffect(() => {
    const first = Object.keys(errors).find((k) => /^fields\.\d+\./.test(k));
    if (first) setOpen(Number(first.split(".")[1]));
  }, [errors]);

  return html`<div class="page-narrow">
    ${collection.type === "view" &&
    html`<div style="margin-bottom:12px"><${Callout}>A view's fields come from its query (edit it in Settings). Here you can set how they're shown and whether they're hidden.</${Callout}></div>`}
    <div class="row" style="margin:4px 0 14px">
      <div class="grow small muted">${fields.length} fields · drag <${Icon} name="grip" size=${13} /> to reorder · system fields are locked</div>
      ${collection.type !== "view" && html`<${Button} variant="primary" icon="plus" onClick=${() => setPicking(true)}>Add field</${Button}>`}
    </div>
    <div class="stack tight">
      ${fields.map(
        (f, i) => html`<${FieldCard}
          key=${f.id || "new-" + i}
          field=${f}
          index=${i}
          open=${open === i}
          onToggle=${() => setOpen(open === i ? null : i)}
          onChange=${(nf) => update(i, nf)}
          onRemove=${() => remove(i)}
          collections=${collections}
          collectionId=${collection.id}
          errs=${fieldErrors(i)}
          drag=${drag}
          fromView=${collection.type === "view"}
        />`
      )}
      ${stillRemoved.map(
        (f) => html`<${FieldCard} key=${"removed-" + f.id} field=${f} removed onRestore=${() => restore(f)} collections=${collections} drag=${{}} />`
      )}
    </div>
    ${stillRemoved.length > 0 &&
    html`<div style="margin-top:12px"><${Callout} kind="warn">Removing a field deletes its column and data when you save${stillRemoved.some((f) => f.type === "file") ? ", and a file field's stored files too" : ""}.</${Callout}></div>`}
    ${picking && html`<${TypePicker} auth=${collection.type === "auth"} onPick=${add} onClose=${() => setPicking(false)} />`}
  </div>`;
}
