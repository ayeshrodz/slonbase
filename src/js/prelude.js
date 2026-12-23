// The JavaScript API of slonbase's hooks (`*.pb.js`), modeled on PocketBase's JSVM.
// It runs once in every runtime before the hook files. The Rust side provides
// __native_call(name, argsJson), __native_next(stateJson) and __native_log(level, message);
// both calls return {"ok": value} or {"err": {status, message, data}} as JSON.
(function (g) {
  "use strict";

  const nativeCall = g.__native_call;
  const nativeNext = g.__native_next;
  const nativeLog = g.__native_log;
  delete g.__native_call;
  delete g.__native_next;
  delete g.__native_log;

  // the constructors of async functions (not globals: taken from functions of those kinds)
  const AsyncFunction = (async () => {}).constructor;
  const AsyncGeneratorFunction = (async function* () {}).constructor;

  // ------------------------------------------------------------------ errors

  class ApiError extends Error {
    constructor(status, message, data) {
      super(message || "Something went wrong while processing your request.");
      this.name = "ApiError";
      this.status = status || 400;
      this.data = data || {};
    }
  }
  class BadRequestError extends ApiError {
    constructor(message, data) {
      super(400, message || "Something went wrong while processing your request.", data);
      this.name = "BadRequestError";
    }
  }
  class UnauthorizedError extends ApiError {
    constructor(message, data) {
      super(401, message || "Missing or invalid authentication.", data);
      this.name = "UnauthorizedError";
    }
  }
  class ForbiddenError extends ApiError {
    constructor(message, data) {
      super(403, message || "You are not allowed to perform this request.", data);
      this.name = "ForbiddenError";
    }
  }
  class NotFoundError extends ApiError {
    constructor(message, data) {
      super(404, message || "The requested resource wasn't found.", data);
      this.name = "NotFoundError";
    }
  }
  class TooManyRequestsError extends ApiError {
    constructor(message, data) {
      super(429, message || "Too Many Requests.", data);
      this.name = "TooManyRequestsError";
    }
  }
  class InternalServerError extends ApiError {
    constructor(message, data) {
      super(500, message || "Something went wrong while processing your request.", data);
      this.name = "InternalServerError";
    }
  }

  function toError(e) {
    const classes = {
      400: BadRequestError,
      401: UnauthorizedError,
      403: ForbiddenError,
      404: NotFoundError,
      429: TooManyRequestsError,
      500: InternalServerError,
    };
    const Class = classes[e.status];
    return Class ? new Class(e.message, e.data) : new ApiError(e.status, e.message, e.data);
  }

  function errorJson(err) {
    if (err instanceof ApiError) {
      return { status: err.status, message: err.message, data: err.data || {} };
    }
    // other errors don't reach the client (like PocketBase), but they're logged
    const text = err && err.stack ? String(err) + "\n" + err.stack : String(err);
    return { status: 400, message: "Something went wrong while processing your request.", data: {}, details: text };
  }

  function unwrap(raw) {
    const res = JSON.parse(raw);
    if (res.err) throw toError(res.err);
    return res.ok;
  }

  function call(name, ...args) {
    return unwrap(nativeCall(name, JSON.stringify(args === undefined ? [] : args)));
  }

  function callNext(state) {
    return unwrap(nativeNext(JSON.stringify(state || {})));
  }

  // ------------------------------------------------------------------ console

  function format(args) {
    return args
      .map((a) => {
        if (typeof a === "string") return a;
        if (a instanceof Error) return String(a);
        try {
          return JSON.stringify(a);
        } catch (_) {
          return String(a);
        }
      })
      .join(" ");
  }
  g.console = {
    log: (...a) => nativeLog("info", format(a)),
    info: (...a) => nativeLog("info", format(a)),
    debug: (...a) => nativeLog("debug", format(a)),
    warn: (...a) => nativeLog("warn", format(a)),
    error: (...a) => nativeLog("error", format(a)),
  };

  // ------------------------------------------------------------------ records

  const NON_FIELDS = ["collectionId", "collectionName", "expand"];

  function clone(v) {
    return v === undefined ? undefined : JSON.parse(JSON.stringify(v));
  }

  // PocketBase's list.ToUniqueStringSlice: a list (or a JSON list in a string, or one string)
  // of non-empty strings, without duplicates
  function uniqueStrings(v) {
    let list = [];
    if (Array.isArray(v)) {
      list = v.map((x) => (x === null || x === undefined ? "" : String(x)));
    } else if (typeof v === "string" && v !== "") {
      list = [v];
      if (v.includes("[")) {
        try {
          const parsed = JSON.parse(v);
          if (Array.isArray(parsed) && parsed.every((x) => typeof x === "string")) list = parsed;
        } catch (_) {}
      }
    }
    return list.filter((x, i) => x !== "" && list.indexOf(x) === i);
  }
  // a file field's names and uploads ({_upload, name, ...}), as a list
  function fileList(v) {
    const list = Array.isArray(v) ? v : v === null || v === undefined || v === "" ? [] : [v];
    return list.filter((x) => x !== null && x !== undefined && x !== "");
  }
  function fileName(x) {
    return typeof x === "string" ? x : (x && x.name) || "";
  }
  // spf13/cast's ToFloat64 and ToString, as PocketBase's setters use them
  function goFloat(v) {
    if (typeof v === "number") return Number.isFinite(v) ? v : 0;
    if (typeof v === "boolean") return v ? 1 : 0;
    // (Go's ParseFloat: no surrounding spaces, no hex without an exponent; else 0)
    if (typeof v === "string" && /^[+-]?(\d+(\.\d*)?|\.\d+)([eE][+-]?\d+)?$/.test(v)) {
      const n = Number(v);
      return Number.isFinite(n) ? n : 0;
    }
    return 0;
  }
  function goString(v) {
    if (v === null || v === undefined) return "";
    if (typeof v === "object") return JSON.stringify(v);
    return String(v);
  }

  // [`Record._rules`] by collection, for the handler that is running
  const collectionRules = new Map();

  class Record {
    // `collection` is a collection from $app.findCollectionByNameOrId() (or its name)
    constructor(collection, data) {
      Object.defineProperty(this, "_c", { value: null, writable: true });
      Object.defineProperty(this, "_ref", { value: null, writable: true });
      Object.defineProperty(this, "_data", { value: {}, writable: true });
      Object.defineProperty(this, "_original", { value: null, writable: true });
      // the stored values where `_original` may hold others (the record of a write's hooks):
      // false for a record being created, null where they aren't known
      Object.defineProperty(this, "_before", { value: undefined, writable: true });
      Object.defineProperty(this, "_expand", { value: {}, writable: true });
      // fields left out of publicExport() (hide), and hidden ones to send (unhide)
      Object.defineProperty(this, "_hidden", { value: new Set(), writable: true });
      Object.defineProperty(this, "_unhidden", { value: new Set(), writable: true });
      Object.defineProperty(this, "_ignoreEmail", { value: false, writable: true });
      // for a record holding what the request's caller sees of it: the keys it came with
      // (null: the whole record). The rest is read when a handler asks for it.
      Object.defineProperty(this, "_shown", { value: null, writable: true });
      Object.defineProperty(this, "_rest", { value: null, writable: true });
      if (typeof collection === "string") {
        this._ref = { id: "", name: collection };
      } else if (collection) {
        this._c = collection;
        this._ref = { id: collection.id, name: collection.name };
      }
      if (data) this.load(data);
    }

    static _stored(data) {
      const ref = { id: data.collectionId || "", name: data.collectionName || "" };
      const record = new Record(null, data);
      record._ref = ref;
      record._original = clone(record._data);
      return record;
    }

    // what was asked of `other`, the record this one takes the place of
    _keepMarks(other) {
      this._hidden = other._hidden;
      this._unhidden = other._unhidden;
      this._ignoreEmail = other._ignoreEmail;
      this._before = other._before;
      return this;
    }
    // `data` as what the caller sees of a stored record
    _partial() {
      this._shown = new Set(Object.keys(this._data));
      return this;
    }
    _withheld(key) {
      if (!this.id || !this._ref) return undefined;
      // (all a caller's view of a record leaves out)
      const rules = this._rules();
      if (!rules.hidden.has(key) && !(rules.auth && key === "email")) return undefined;
      // (what the server already has of it: the record may be gone, or not committed yet. One
      // that can't be found is an error, never a record of empty values)
      if (this._rest === null) {
        this._rest = call("knownRecord", rules.id, this.id) ||
          call("findRecordById", this._ref.name || this._ref.id, this.id) || {};
      }
      return this._rest[key];
    }
    // the collection's hidden fields, and whether it holds auth records
    _rules() {
      const name = this._ref && (this._ref.name || this._ref.id);
      let rules = name && collectionRules.get(name);
      if (!rules) {
        let c = null;
        if (name) {
          try {
            c = this.collection();
          } catch (err) {
            // (a record of no collection hides nothing)
            if (!(err instanceof NotFoundError)) throw err;
          }
        }
        const fields = (c && c.fields) || [];
        rules = {
          id: c ? c.id : "",
          hidden: new Set(fields.filter((f) => f.hidden).map((f) => f.name)),
          auth: !!c && c.type === "auth",
        };
        if (c) collectionRules.set(name, rules);
      }
      return rules;
    }
    collection() {
      if (!this._c && this._ref) this._c = $app.findCollectionByNameOrId(this._ref.name || this._ref.id);
      return this._c;
    }
    get id() {
      return this._data.id || "";
    }
    set id(v) {
      this._data.id = v;
    }
    isNew() {
      return this._original === null;
    }
    // the record as it is stored: before the changes of an update, and empty for a new one
    original() {
      if (this._before === null) {
        throw new Error("original() isn't available: the stored record isn't known here");
      }
      const data = this._before === false ? null : this._before || this._original;
      const record = new Record(this._c || (this._ref && this._ref.name), clone(data || {}));
      record._ref = this._ref;
      record._original = data ? clone(data) : null;
      return record;
    }
    markAsNew() {
      this._original = null;
    }
    get(key) {
      // (as in PocketBase, for backward compatibility)
      if (key === "expand") return this.expand();
      let v = this._data[key];
      if (v === undefined && this._shown) v = this._withheld(key);
      return v === undefined ? null : v;
    }
    // as PocketBase's Record.set: `expand` sets the expand, modifiers (`tags+`, `+tags`,
    // `tags-`, `views+`, `views-`, `code:autogenerate`) change their field, and other keys are
    // stored as given
    set(key, value) {
      if (key === "expand") {
        this._expand = value && typeof value === "object" ? clone(value) : {};
        return;
      }
      const setter = this._modifier(String(key));
      if (setter) setter(value);
      else this._data[key] = this._fieldValue(key, value);
    }
    // a Date of a date field as PocketBase writes dates
    _fieldValue(key, value) {
      if (!(value instanceof Date)) return value;
      let c = null;
      try {
        c = this.collection();
      } catch (_) {}
      const field = ((c && c.fields) || []).find((f) => f.name === key);
      if (!field || (field.type !== "date" && field.type !== "autodate")) return value;
      return Number.isNaN(value.getTime()) ? "" : value.toISOString().replace("T", " ");
    }
    _modifier(key) {
      if (!(key.startsWith("+") || key.endsWith("+") || key.endsWith("-") || key.endsWith(":autogenerate"))) {
        return null;
      }
      let c = null;
      try {
        c = this.collection();
      } catch (_) {
        return null;
      }
      for (const f of (c && c.fields) || []) {
        const name = f.name;
        const current = () => this._data[name];
        const put = (v) => (this._data[name] = v);
        switch (f.type) {
          case "select":
          case "relation": {
            const one = (f.maxSelect || 0) <= 1;
            const norm = (list) => (one ? (list.length ? list[list.length - 1] : "") : list);
            if (key === "+" + name) return (v) => put(norm(uniqueStrings([...uniqueStrings(v), ...uniqueStrings(current())])));
            if (key === name + "+") return (v) => put(norm(uniqueStrings([...uniqueStrings(current()), ...uniqueStrings(v)])));
            if (key === name + "-") {
              return (v) => {
                const remove = uniqueStrings(v);
                put(norm(uniqueStrings(current()).filter((x) => !remove.includes(x))));
              };
            }
            break;
          }
          case "file": {
            const one = (f.maxSelect || 0) <= 1;
            const norm = (list) => (one ? (list.length ? list[list.length - 1] : "") : list);
            if (key === "+" + name) return (v) => put(norm([...fileList(v), ...fileList(current())]));
            if (key === name + "+") return (v) => put(norm([...fileList(current()), ...fileList(v)]));
            if (key === name + "-") {
              return (v) => {
                const remove = fileList(v).map(fileName);
                put(norm(fileList(current()).filter((x) => !remove.includes(fileName(x)))));
              };
            }
            break;
          }
          case "number":
            if (key === name + "+") return (v) => put(goFloat(current()) + goFloat(v));
            if (key === name + "-") return (v) => put(goFloat(current()) - goFloat(v));
            break;
          case "text":
            if (key === name + ":autogenerate") {
              return (v) => {
                let text = goString(v);
                if (f.autogenerate === "uuidv7") text += call("uuidV7");
                else if (f.autogeneratePattern) text += call("randomStringByRegex", f.autogeneratePattern);
                put(text);
              };
            }
            break;
        }
      }
      return null;
    }
    load(data) {
      for (const key of Object.keys(data || {})) {
        if (key === "expand") {
          this._expand = data.expand || {};
        } else if (!NON_FIELDS.includes(key)) {
          this._data[key] = this._fieldValue(key, data[key]);
        }
      }
    }
    getString(key) {
      const v = this.get(key);
      if (v === null) return "";
      return typeof v === "object" ? JSON.stringify(v) : String(v);
    }
    getInt(key) {
      const n = Number(this.get(key));
      return Number.isFinite(n) ? Math.trunc(n) : 0;
    }
    getFloat(key) {
      const n = Number(this.get(key));
      return Number.isFinite(n) ? n : 0;
    }
    getBool(key) {
      const v = this.get(key);
      return v === true || v === 1 || v === "true" || v === "1";
    }
    getStringSlice(key) {
      const v = this.get(key);
      if (Array.isArray(v)) return v.map(String);
      return v === null || v === "" ? [] : [String(v)];
    }
    getDateTime(key) {
      return this.getString(key);
    }
    email() {
      return this.getString("email");
    }
    setEmail(v) {
      this.set("email", v);
    }
    verified() {
      return this.getBool("verified");
    }
    setVerified(v) {
      this.set("verified", !!v);
    }
    emailVisibility() {
      return this.getBool("emailVisibility");
    }
    setEmailVisibility(v) {
      this.set("emailVisibility", !!v);
    }
    setPassword(v) {
      this.set("password", v);
    }
    validatePassword(password) {
      return call("validatePassword", this._ref.name || this._ref.id, this.id, String(password));
    }
    newAuthToken() {
      return call("authToken", this._ref.name || this._ref.id, this.id);
    }
    newStaticAuthToken(duration) {
      // PocketBase takes a Go duration (nanoseconds); 0 uses the collection's
      const seconds = Math.floor(Number(duration || 0) / 1e9);
      return call("recordToken", this._ref.name || this._ref.id, this.id, "staticAuth", seconds);
    }
    newVerificationToken() {
      return call("recordToken", this._ref.name || this._ref.id, this.id, "verification");
    }
    newPasswordResetToken() {
      return call("recordToken", this._ref.name || this._ref.id, this.id, "passwordReset");
    }
    newEmailChangeToken(newEmail) {
      return call("recordToken", this._ref.name || this._ref.id, this.id, "emailChange", String(newEmail));
    }
    newFileToken() {
      return call("recordToken", this._ref.name || this._ref.id, this.id, "file");
    }
    isSuperuser() {
      return this._ref && this._ref.name === "_superusers";
    }
    expandedOne(key) {
      const v = this._expand[key];
      if (!v) return null;
      const one = Array.isArray(v) ? v[0] : v;
      return one ? Record._stored(one) : null;
    }
    expandedAll(key) {
      const v = this._expand[key];
      if (!v) return [];
      return (Array.isArray(v) ? v : [v]).map((r) => Record._stored(r));
    }
    expand() {
      return clone(this._expand);
    }
    // the fields that changed since the record was loaded (all of them for new records)
    _changes() {
      if (this._original === null) return clone(this._data);
      const out = {};
      for (const key of Object.keys(this._data)) {
        if (JSON.stringify(this._data[key]) !== JSON.stringify(this._original[key])) {
          out[key] = clone(this._data[key]);
        }
      }
      out.id = this.id;
      return out;
    }
    _fields() {
      return clone(this._data);
    }
    hide(...names) {
      for (const name of names) {
        this._hidden.add(name);
        this._unhidden.delete(name);
      }
      return this;
    }
    unhide(...names) {
      for (const name of names) {
        this._hidden.delete(name);
        this._unhidden.add(name);
      }
      return this;
    }
    // custom keys set on a record are always exported (PocketBase needs this for them)
    withCustomData(_state) {
      return this;
    }
    ignoreEmailVisibility(state) {
      this._ignoreEmail = !!state;
      return this;
    }
    _exported(keys, left, hide = true) {
      const out = { collectionId: this._ref ? this._ref.id : "", collectionName: this._ref ? this._ref.name : "" };
      for (const key of keys) {
        if (key === "password" || key === "passwordConfirm" || key === "oldPassword") continue;
        if ((hide && this._hidden.has(key)) || left(key)) continue;
        const value = key in this._data ? this._data[key] : this._shown ? this._withheld(key) : undefined;
        if (value !== undefined) out[key] = value;
      }
      if (Object.keys(this._expand).length) out.expand = clone(this._expand);
      return out;
    }
    // as PocketBase: without the hidden fields, and without the address of someone who keeps
    // it private, unless unhidden
    publicExport() {
      const rules = this._rules();
      const keys = new Set([...Object.keys(this._data), ...this._unhidden]);
      if (rules.auth && this._ignoreEmail) keys.add("email");
      return this._exported(keys, (key) => {
        if (this._unhidden.has(key)) return false;
        if (rules.hidden.has(key)) return true;
        return rules.auth && key === "email" && !this.emailVisibility() && !this._ignoreEmail;
      });
    }
    // what is sent for the record a hook leaves: for a partial one, what the caller sees of
    // it, with what was added to it. What was hidden stays in unless `hide`: the server takes
    // it out by the record's marks (superusers see every field)
    _answer(hide = !this.id) {
      if (!this._shown) return this.publicExport();
      const rules = this._rules();
      return this._exported(Object.keys(this._data), (key) => {
        if (this._shown.has(key) || this._unhidden.has(key)) return false;
        return rules.hidden.has(key) || (rules.auth && key === "email");
      }, hide);
    }
    // every value the record holds, but what was hidden
    _raw() {
      return this._exported(Object.keys(this._data), () => false);
    }
    // what `hide`, `unhide` and `ignoreEmailVisibility` asked for, or null
    _marks() {
      const unhide = Array.from(this._unhidden);
      if (this._ignoreEmail) unhide.push("email");
      if (!this._hidden.size && !unhide.length) return null;
      return { id: this.id, hide: Array.from(this._hidden), unhide };
    }
    toJSON() {
      return this.publicExport();
    }
    clone() {
      const r = new Record(this._c || (this._ref && this._ref.name), clone(this._data));
      r._expand = clone(this._expand);
      r._ref = this._ref;
      r._original = clone(this._original);
      r._before = this._before;
      r._shown = this._shown;
      r._hidden = new Set(this._hidden);
      r._unhidden = new Set(this._unhidden);
      r._ignoreEmail = this._ignoreEmail;
      return r;
    }
  }

  // ------------------------------------------------------------------ collections

  // a field of a collection: its JSON definition (`new Field({type: "text", name: "title"})`)
  class Field {
    constructor(data) {
      Object.assign(this, clone(data || {}));
    }
  }
  // typed fields: `new TextField({name: "title"})`
  const fieldClasses = {};
  for (const [name, type] of [
    ["TextField", "text"],
    ["EditorField", "editor"],
    ["NumberField", "number"],
    ["BoolField", "bool"],
    ["EmailField", "email"],
    ["URLField", "url"],
    ["DateField", "date"],
    ["AutodateField", "autodate"],
    ["SelectField", "select"],
    ["FileField", "file"],
    ["RelationField", "relation"],
    ["JSONField", "json"],
    ["GeoPointField", "geoPoint"],
    ["PasswordField", "password"],
  ]) {
    fieldClasses[name] = class extends Field {
      constructor(data) {
        super(data);
        this.type = type;
      }
    };
    Object.defineProperty(fieldClasses[name], "name", { value: name });
  }

  // a collection's list of fields, with PocketBase's FieldsList methods
  function fieldsList(items) {
    const list = (items || []).map((f) => (f instanceof Field ? f : new Field(f)));
    const at = (f) => {
      const byId = f.id ? list.findIndex((x) => x.id === f.id) : -1;
      return byId >= 0 ? byId : list.findIndex((x) => !f.id && x.name === f.name);
    };
    const methods = {
      // replaces the fields with the same id (or name, without an id), or appends them
      add: (...fields) => {
        for (const f of fields) {
          const field = f instanceof Field ? f : new Field(f);
          const i = at(field);
          if (i >= 0) list[i] = field;
          else list.push(field);
        }
      },
      // like add(), but moves the fields to `pos`
      addAt: (pos, ...fields) => {
        if (pos < 0) return methods.add(...fields);
        let p = pos;
        for (const f of fields) {
          const field = f instanceof Field ? f : new Field(f);
          const i = at(field);
          if (i >= 0) list.splice(i, 1);
          list.splice(Math.min(p, list.length), 0, field);
          p++;
        }
      },
      getById: (id) => list.find((f) => f.id === id) || null,
      getByName: (name) => list.find((f) => f.name === name) || null,
      removeById: (id) => {
        const i = list.findIndex((f) => f.id === id);
        if (i >= 0) list.splice(i, 1);
      },
      removeByName: (name) => {
        const i = list.findIndex((f) => f.name === name);
        if (i >= 0) list.splice(i, 1);
      },
      fieldNames: () => list.map((f) => f.name),
      asMap: () => Object.fromEntries(list.map((f) => [f.name, f])),
      clone: () => fieldsList(clone(list)),
    };
    for (const [name, fn] of Object.entries(methods)) Object.defineProperty(list, name, { value: fn });
    return list;
  }

  // a collection definition, as $app.findCollectionByNameOrId() returns and $app.save() takes
  class Collection {
    constructor(data) {
      const d = clone(data || {});
      if (!d.type) d.type = "base";
      Object.assign(this, d);
      this.fields = fieldsList(this.fields);
      if (!Array.isArray(this.indexes)) this.indexes = [];
    }
    isBase() {
      return this.type === "base";
    }
    isAuth() {
      return this.type === "auth";
    }
    isView() {
      return this.type === "view";
    }
    _load(data) {
      for (const key of Object.keys(this)) delete this[key];
      Object.assign(this, new Collection(data));
    }
  }

  // copies the JSON data into a model (a collection, a record or any object)
  function unmarshal(data, target) {
    const d = typeof data === "string" ? JSON.parse(data) : clone(data || {});
    if (target instanceof Record) {
      target.load(d);
    } else {
      Object.assign(target, d);
      if (target instanceof Collection) target.fields = fieldsList(target.fields);
    }
    return target;
  }

  function settingsModel(raw) {
    Object.defineProperty(raw, "_settings", { value: true });
    // the values of a settings page declared with settingsAdd(), with its defaults
    Object.defineProperty(raw, "ext", { value: (name) => call("extSettings", String(name)) });
    return raw;
  }

  // ------------------------------------------------------------------ $app

  function stored(raw) {
    return raw ? Record._stored(raw) : null;
  }

  class DynamicModel {
    constructor(shape) {
      Object.assign(this, shape || {});
    }
  }
  function arrayOf(model) {
    const items = [];
    Object.defineProperty(items, "_model", { value: model });
    return items;
  }

  // ------------------------------------------------------------------ $dbx

  // PocketBase's dbx query builder, writing PostgreSQL. Expressions build SQL with {:name}
  // parameters, which dbQuery binds; names are quoted as dbx quotes them.
  class Expression {
    constructor(build) {
      Object.defineProperty(this, "_build", { value: build });
    }
    build(params) {
      return this._build(params || {});
    }
  }
  // plain objects work as hash expressions
  function buildExp(e, params) {
    if (e === null || e === undefined) return "";
    if (e instanceof Expression) return e._build(params);
    if (typeof e === "object") return hashExp(e)._build(params);
    throw new BadRequestError("Expected a $dbx expression.");
  }
  function param(params, value) {
    const name = "p" + Object.keys(params).length;
    params[name] = value;
    return "{:" + name + "}";
  }
  function quoteSimple(name) {
    name = String(name);
    return name.includes('"') || name === "*" ? name : '"' + name + '"';
  }
  function quoteTable(name) {
    name = String(name);
    if (name.includes("(") || name.includes("{{")) return name;
    return name.split(".").map(quoteSimple).join(".");
  }
  function quoteColumn(name) {
    name = String(name);
    if (name.includes("(") || name.includes("{{") || name.includes("[[")) return name;
    const dot = name.lastIndexOf(".");
    if (dot < 0) return quoteSimple(name);
    return quoteTable(name.slice(0, dot)) + "." + quoteSimple(name.slice(dot + 1));
  }
  const aliasPattern = /(?:\s+as\s+|\s+)([\w\-.]+)$/i;
  function withAlias(name, quote) {
    const m = String(name).match(aliasPattern);
    if (!m) return quote(name);
    return quote(name.slice(0, name.length - m[0].length)) + (quote === quoteTable ? " " : " AS ") + quoteSimple(m[1]);
  }
  function hashExp(data) {
    return new Expression((params) => {
      const parts = [];
      for (const name of Object.keys(data || {}).sort()) {
        const value = data[name];
        if (value === null || value === undefined) {
          parts.push(quoteColumn(name) + " IS NULL");
        } else if (value instanceof Expression) {
          const sql = value._build(params);
          if (sql) parts.push("(" + sql + ")");
        } else if (Array.isArray(value)) {
          const sql = inExp(name, value, false)._build(params);
          if (sql) parts.push(sql);
        } else {
          parts.push(quoteColumn(name) + "=" + param(params, value));
        }
      }
      return parts.join(" AND ");
    });
  }
  function andOr(exps, op) {
    return new Expression((params) => {
      const parts = exps.map((e) => buildExp(e, params)).filter(Boolean);
      return parts.length === 1 ? parts[0] : parts.length ? "(" + parts.join(") " + op + " (") + ")" : "";
    });
  }
  function inExp(col, values, not) {
    return new Expression((params) => {
      if (!values.length) return not ? "" : "0=1";
      const sqls = values.map((v) =>
        v === null || v === undefined ? "NULL" : v instanceof Expression ? v._build(params) : param(params, v),
      );
      if (sqls.length === 1) return quoteColumn(col) + (not ? "<>" : "=") + sqls[0];
      return quoteColumn(col) + (not ? " NOT IN (" : " IN (") + sqls.join(", ") + ")";
    });
  }
  const likeEscape = ["\\", "\\\\", "%", "\\%", "_", "\\_"];
  class LikeExpression extends Expression {
    constructor(col, values, like, or) {
      super((params) => {
        const parts = values.map((value) => {
          value = String(value);
          for (let i = 0; i + 1 < this._escape.length; i += 2) value = value.split(this._escape[i]).join(this._escape[i + 1]);
          value = (this._left ? "%" : "") + value + (this._right ? "%" : "");
          return quoteColumn(col) + " " + like + " " + param(params, value);
        });
        return parts.join(or ? " OR " : " AND ");
      });
      Object.defineProperty(this, "_escape", { value: likeEscape, writable: true });
      Object.defineProperty(this, "_left", { value: true, writable: true });
      Object.defineProperty(this, "_right", { value: true, writable: true });
    }
    escape(...chars) {
      if (chars.length % 2) throw new BadRequestError("LikeExp.Escape must be a slice of even number of strings");
      this._escape = chars;
      return this;
    }
    match(left, right) {
      this._left = !!left;
      this._right = !!right;
      return this;
    }
  }
  function existsExp(e, not) {
    return new Expression((params) => {
      const sql = buildExp(e, params);
      if (!sql) return not ? "" : "0=1";
      return (not ? "NOT EXISTS (" : "EXISTS (") + sql + ")";
    });
  }
  function betweenExp(col, from, to, not) {
    return new Expression((params) => {
      const a = param(params, from);
      const b = param(params, to);
      return quoteColumn(col) + (not ? " NOT BETWEEN " : " BETWEEN ") + a + " AND " + b;
    });
  }
  const $dbx = {
    exp: (sql, params) =>
      new Expression((all) => {
        Object.assign(all, params || {});
        return String(sql);
      }),
    hashExp,
    not: (e) =>
      new Expression((params) => {
        const sql = buildExp(e, params);
        return sql ? "NOT (" + sql + ")" : "";
      }),
    and: (...exps) => andOr(exps, "AND"),
    or: (...exps) => andOr(exps, "OR"),
    in: (col, ...values) => inExp(col, values, false),
    notIn: (col, ...values) => inExp(col, values, true),
    like: (col, ...values) => new LikeExpression(col, values, "LIKE", false),
    orLike: (col, ...values) => new LikeExpression(col, values, "LIKE", true),
    notLike: (col, ...values) => new LikeExpression(col, values, "NOT LIKE", false),
    orNotLike: (col, ...values) => new LikeExpression(col, values, "NOT LIKE", true),
    exists: (e) => existsExp(e, false),
    notExists: (e) => existsExp(e, true),
    between: (col, from, to) => betweenExp(col, from, to, false),
    notBetween: (col, from, to) => betweenExp(col, from, to, true),
    enclose: (e) =>
      new Expression((params) => {
        const sql = buildExp(e, params);
        return sql ? "(" + sql + ")" : "";
      }),
  };

  // fills a result of all()/one(): records for $app.recordQuery(), else plain objects (or the
  // DynamicModel of arrayOf())
  function intoRecord(target, raw) {
    const r = stored(raw);
    target._c = null;
    target._ref = r._ref;
    target._data = r._data;
    target._original = r._original;
    return target;
  }

  class Query {
    constructor(sql, params, records) {
      this.sql = sql;
      this.params = Object.assign({}, params || {});
      Object.defineProperty(this, "_records", { value: records || "" });
    }
    bind(params) {
      Object.assign(this.params, params || {});
      return this;
    }
    _rows() {
      return call("dbQuery", this.sql, this.params, "all", this._records);
    }
    all(result) {
      const rows = this._rows();
      if (this._records) {
        const records = rows.map(stored);
        if (!Array.isArray(result)) return records;
        result.length = 0;
        result.push(...records);
        return result;
      }
      if (Array.isArray(result)) {
        result.length = 0;
        const Model = result._model ? result._model.constructor : DynamicModel;
        for (const row of rows) result.push(Object.assign(Model === Object ? {} : new Model(), row));
        return result;
      }
      return rows;
    }
    one(result) {
      const rows = this._rows();
      if (!rows.length) throw new NotFoundError("sql: no rows in result set");
      if (this._records) return result instanceof Record ? intoRecord(result, rows[0]) : stored(rows[0]);
      if (result && typeof result === "object") return Object.assign(result, rows[0]);
      return rows[0];
    }
    // the first column of each row
    column(result) {
      const values = this._rows().map((row) => Object.values(row)[0]);
      if (!Array.isArray(result)) return values;
      result.length = 0;
      result.push(...values);
      return result;
    }
    execute() {
      return { rowsAffected: call("dbQuery", this.sql, this.params, "execute") };
    }
  }

  class SelectQuery {
    constructor(cols, records) {
      Object.defineProperty(this, "_q", {
        value: {
          selects: cols, distinct: false, option: "", from: [], join: [], where: null,
          groupBy: [], having: null, orderBy: [], union: [], limit: -1, offset: 0,
          params: {}, pre: "", post: "",
        },
      });
      Object.defineProperty(this, "_records", { value: records || "" });
    }
    _set(key, value) {
      this._q[key] = value;
      return this;
    }
    select(...cols) { return this._set("selects", cols); }
    andSelect(...cols) { return this._set("selects", this._q.selects.concat(cols)); }
    distinct(v) { return this._set("distinct", !!v); }
    selectOption(option) { return this._set("option", String(option || "")); }
    from(...tables) { return this._set("from", tables); }
    where(e) { return this._set("where", e); }
    andWhere(e) { return this._set("where", $dbx.and(this._q.where, e)); }
    orWhere(e) { return this._set("where", $dbx.or(this._q.where, e)); }
    join(type, table, on) { return this._set("join", this._q.join.concat([{ type, table, on }])); }
    innerJoin(table, on) { return this.join("INNER JOIN", table, on); }
    leftJoin(table, on) { return this.join("LEFT JOIN", table, on); }
    rightJoin(table, on) { return this.join("RIGHT JOIN", table, on); }
    orderBy(...cols) { return this._set("orderBy", cols); }
    andOrderBy(...cols) { return this._set("orderBy", this._q.orderBy.concat(cols)); }
    groupBy(...cols) { return this._set("groupBy", cols); }
    andGroupBy(...cols) { return this._set("groupBy", this._q.groupBy.concat(cols)); }
    having(e) { return this._set("having", e); }
    andHaving(e) { return this._set("having", $dbx.and(this._q.having, e)); }
    orHaving(e) { return this._set("having", $dbx.or(this._q.having, e)); }
    union(q) { return this._set("union", this._q.union.concat([{ all: false, q }])); }
    unionAll(q) { return this._set("union", this._q.union.concat([{ all: true, q }])); }
    limit(n) { return this._set("limit", Number(n)); }
    offset(n) { return this._set("offset", Number(n)); }
    bind(params) { return this._set("params", Object.assign({}, params || {})); }
    andBind(params) { return this._set("params", Object.assign(this._q.params, params || {})); }
    preFragment(sql) { return this._set("pre", String(sql || "")); }
    postFragment(sql) { return this._set("post", String(sql || "")); }
    build() {
      const q = this._q;
      const params = Object.assign({}, q.params);
      let select = "SELECT " + (q.distinct ? "DISTINCT " : "") + (q.option ? q.option + " " : "");
      select += q.selects.length ? q.selects.map((c) => withAlias(c, quoteColumn)).join(", ") : "*";
      const clauses = [q.pre, select];
      if (q.from.length) clauses.push("FROM " + q.from.map((t) => withAlias(t, quoteTable)).join(", "));
      for (const j of q.join) {
        const on = buildExp(j.on, params);
        clauses.push(j.type + " " + withAlias(j.table, quoteTable) + (on ? " ON " + on : ""));
      }
      const where = buildExp(q.where, params);
      if (where) clauses.push("WHERE " + where);
      if (q.groupBy.length) clauses.push("GROUP BY " + q.groupBy.map(quoteColumn).join(", "));
      const having = buildExp(q.having, params);
      if (having) clauses.push("HAVING " + having);
      if (q.orderBy.length) {
        clauses.push(
          "ORDER BY " +
            q.orderBy
              .map((c) => {
                const m = String(c).match(/\s+(ASC|DESC)$/i);
                return m ? quoteColumn(c.slice(0, c.length - m[0].length)) + " " + m[1] : quoteColumn(c);
              })
              .join(", "),
        );
      }
      // dbx's: an offset without a limit takes the largest one
      const limit = q.limit >= 0 ? String(q.limit) : q.offset > 0 ? "9223372036854775807" : "";
      if (limit) clauses.push("LIMIT " + limit);
      if (q.offset > 0) clauses.push("OFFSET " + q.offset);
      if (q.post) clauses.push(q.post);
      let sql = clauses.filter(Boolean).join(" ");
      if (q.union.length) {
        const unions = q.union.map((u) => {
          const built = u.q instanceof SelectQuery ? u.q.build() : u.q;
          Object.assign(params, built.params);
          return (u.all ? "UNION ALL (" : "UNION (") + built.sql + ")";
        });
        sql = "(" + sql + ") " + unions.join(" ");
      }
      return new Query(sql, params, this._records);
    }
    all(result) { return this.build().all(result); }
    one(result) { return this.build().one(result); }
    column(result) { return this.build().column(result); }
  }

  function columnValues(cols, params) {
    return Object.keys(cols || {})
      .sort()
      .map((name) => {
        const value = cols[name];
        return [quoteColumn(name), value instanceof Expression ? value._build(params) : param(params, value)];
      });
  }
  const quoteColumns = (cols) => cols.map(quoteColumn).join(", ");
  const dbBuilder = {
    newQuery: (sql) => new Query(sql),
    select: (...cols) => new SelectQuery(cols),
    insert: (table, cols) => {
      const params = {};
      const pairs = columnValues(cols, params);
      const sql = pairs.length
        ? "INSERT INTO " + quoteTable(table) + " (" + pairs.map((p) => p[0]).join(", ") + ") VALUES (" + pairs.map((p) => p[1]).join(", ") + ")"
        : "INSERT INTO " + quoteTable(table) + " DEFAULT VALUES";
      return new Query(sql, params);
    },
    upsert: (table, cols, ...constraints) => {
      const q = dbBuilder.insert(table, cols);
      const lines = columnValues(cols, q.params).map((p) => p[0] + "=" + p[1]);
      q.sql += " ON CONFLICT " + (constraints.length ? "(" + quoteColumns(constraints) + ") " : "") + "DO UPDATE SET " + lines.join(", ");
      return q;
    },
    update: (table, cols, where) => {
      const params = {};
      let sql = "UPDATE " + quoteTable(table) + " SET " + columnValues(cols, params).map((p) => p[0] + "=" + p[1]).join(", ");
      const w = buildExp(where, params);
      if (w) sql += " WHERE " + w;
      return new Query(sql, params);
    },
    delete: (table, where) => {
      const params = {};
      let sql = "DELETE FROM " + quoteTable(table);
      const w = buildExp(where, params);
      if (w) sql += " WHERE " + w;
      return new Query(sql, params);
    },
    createTable: (table, cols, ...options) => {
      const columns = Object.keys(cols || {})
        .sort()
        .map((name) => quoteColumn(name) + " " + cols[name]);
      return new Query(["CREATE TABLE " + quoteTable(table) + " (" + columns.join(", ") + ")"].concat(options).join(" "));
    },
    renameTable: (from, to) => new Query("ALTER TABLE " + quoteTable(from) + " RENAME TO " + quoteTable(to)),
    dropTable: (table) => new Query("DROP TABLE " + quoteTable(table)),
    truncateTable: (table) => new Query("TRUNCATE TABLE " + quoteTable(table)),
    addColumn: (table, col, type) => new Query("ALTER TABLE " + quoteTable(table) + " ADD " + quoteColumn(col) + " " + type),
    dropColumn: (table, col) => new Query("ALTER TABLE " + quoteTable(table) + " DROP COLUMN " + quoteColumn(col)),
    renameColumn: (table, from, to) =>
      new Query("ALTER TABLE " + quoteTable(table) + " RENAME COLUMN " + quoteColumn(from) + " TO " + quoteColumn(to)),
    alterColumn: (table, col, type) =>
      new Query("ALTER TABLE " + quoteTable(table) + " ALTER COLUMN " + quoteColumn(col) + " TYPE " + type),
    addPrimaryKey: (table, name, ...cols) =>
      new Query("ALTER TABLE " + quoteTable(table) + " ADD CONSTRAINT " + quoteColumn(name) + " PRIMARY KEY (" + quoteColumns(cols) + ")"),
    dropPrimaryKey: (table, name) => new Query("ALTER TABLE " + quoteTable(table) + " DROP CONSTRAINT " + quoteColumn(name)),
    addForeignKey: (table, name, cols, refCols, refTable, ...options) =>
      new Query(
        ["ALTER TABLE " + quoteTable(table) + " ADD CONSTRAINT " + quoteColumn(name) + " FOREIGN KEY (" + quoteColumns(cols) +
          ") REFERENCES " + quoteTable(refTable) + " (" + quoteColumns(refCols) + ")"].concat(options).join(" "),
      ),
    dropForeignKey: (table, name) => new Query("ALTER TABLE " + quoteTable(table) + " DROP CONSTRAINT " + quoteColumn(name)),
    createIndex: (table, name, ...cols) =>
      new Query("CREATE INDEX " + quoteColumn(name) + " ON " + quoteTable(table) + " (" + quoteColumns(cols) + ")"),
    createUniqueIndex: (table, name, ...cols) =>
      new Query("CREATE UNIQUE INDEX " + quoteColumn(name) + " ON " + quoteTable(table) + " (" + quoteColumns(cols) + ")"),
    dropIndex: (table, name) => new Query("DROP INDEX " + quoteColumn(name)),
  };

  // $app.recordQuery(): a select of the collection's rows, read back as records
  function recordQuery(collection) {
    const name = typeof collection === "string" ? $app.findCollectionByNameOrId(collection).name : collection.name;
    return new SelectQuery([quoteSimple(name) + ".*"], name).from(name);
  }

  // $app.realtime().publish(): to the subscribers of `custom/<topic>`, in the transaction there is
  function publish(topic, data) {
    new Query("SELECT _slonbase.publish({:topic}, {:data}::jsonb)", {
      topic: String(topic),
      data: JSON.stringify(data === undefined ? null : data),
    }).execute();
  }

  class MailerMessage {
    constructor(data) {
      Object.assign(this, { to: [], subject: "", html: "" }, data || {});
    }
  }

  // kept in memory, and shared by the runtimes, for as long as the hooks are loaded (values
  // are kept as JSON)
  const appStore = {
    get: (key) => call("store", "get", String(key)),
    set: (key, value) => {
      call("store", "set", String(key), value === undefined ? null : value);
    },
    has: (key) => call("store", "has", String(key)),
    remove: (key) => {
      call("store", "remove", String(key));
    },
    removeAll: () => {
      call("store", "removeAll");
    },
    getAll: () => call("store", "all"),
    length: () => Object.keys(call("store", "all")).length,
    getOrSet: (key, make) => {
      if (!appStore.has(key)) appStore.set(key, make());
      return appStore.get(key);
    },
  };

  const $app = {
    store: () => appStore,
    findCollectionByNameOrId: (nameOrId) => new Collection(call("collection", collectionName(nameOrId))),
    findAllCollections: (...types) =>
      call("collections")
        .map((c) => new Collection(c))
        .filter((c) => !types.length || types.includes(c.type)),
    // creates or updates collections from their definitions (and with deleteMissing, deletes
    // the other non-system collections)
    importCollections: (collections, deleteMissing) => {
      call("importCollections", JSON.parse(JSON.stringify(collections || [])), !!deleteMissing);
    },
    findRecordById: (collection, id) => {
      const raw = call("findRecordById", collectionName(collection), id);
      if (!raw) throw new NotFoundError("sql: no rows in result set");
      return stored(raw);
    },
    findRecordsByIds: (collection, ids) =>
      (ids || [])
        .map((id) => call("findRecordById", collectionName(collection), String(id)))
        .filter(Boolean)
        .map(stored),
    findRecordsByFilter: (collection, filter, sort, limit, offset, params) =>
      call("findRecordsByFilter", collectionName(collection), filter || "", sort || "", limit || 0, offset || 0, params || {}).map(stored),
    findFirstRecordByFilter: (collection, filter, params) => {
      const raw = call("findRecordsByFilter", collectionName(collection), filter || "", "", 1, 0, params || {})[0];
      if (!raw) throw new NotFoundError("sql: no rows in result set");
      return stored(raw);
    },
    findFirstRecordByData: (collection, field, value) => {
      const raw = call("findRecordsByFilter", collectionName(collection), field + " = {:value}", "", 1, 0, { value })[0];
      if (!raw) throw new NotFoundError("sql: no rows in result set");
      return stored(raw);
    },
    findAuthRecordByEmail: (collection, email) => {
      const raw = call("findRecordsByFilter", collectionName(collection), "email = {:email}", "", 1, 0, { email })[0];
      if (!raw) throw new NotFoundError("sql: no rows in result set");
      return stored(raw);
    },
    // a filter and its params, or $dbx expressions, as PocketBase takes
    countRecords: (collection, ...by) => {
      const [filter, params] = by;
      if (typeof filter === "string" || !by.some((x) => x)) {
        return call("countRecords", collectionName(collection), filter || "", params || {});
      }
      const name = $app.findCollectionByNameOrId(collectionName(collection)).name;
      return new SelectQuery(["count(*) as n"]).from(name).where($dbx.and(...by)).one().n;
    },
    save: (model) => {
      if (model instanceof Collection) {
        model._load(call("saveCollection", JSON.parse(JSON.stringify(model))));
        return;
      }
      if (model && model._settings) {
        const saved = call("saveSettings", JSON.parse(JSON.stringify(model)));
        Object.assign(model, saved);
        return;
      }
      if (!(model instanceof Record)) throw new BadRequestError("$app.save() expects a Record, a Collection or the settings.");
      const saved = call("save", model._ref.name || model._ref.id, model._changes());
      model._data = {};
      model.load(saved);
      model._ref = { id: saved.collectionId, name: saved.collectionName };
      model._original = clone(model._data);
      model._before = undefined;
    },
    delete: (model) => {
      if (model instanceof Collection) {
        call("deleteCollection", model.id || model.name);
        return;
      }
      if (!(model instanceof Record)) throw new BadRequestError("$app.delete() expects a Record or a Collection.");
      call("delete", model._ref.name || model._ref.id, model.id);
    },
    // one transaction for everything `fn` does, rolled back if it throws; inside a migration
    // (or another runInTransaction) everything already runs in one
    runInTransaction: (fn) => {
      // (an async function returns at its first await: what follows would run outside the
      // transaction, and a throw after it would be lost. It is refused before it runs, since
      // what it does up to the first await would otherwise leave a continuation behind that
      // runs after the rollback)
      if (fn instanceof AsyncFunction || fn instanceof AsyncGeneratorFunction) {
        throw new TypeError("$app.runInTransaction expects a synchronous function");
      }
      // (a plain function that returns a promise is caught after it ran: it is rolled back)
      const sync = (result) => {
        if (result && typeof result.then === "function") {
          throw new TypeError("$app.runInTransaction expects a synchronous function");
        }
        return result;
      };
      if (call("txBegin")) return sync(fn($app));
      let result;
      try {
        result = sync(fn($app));
      } catch (e) {
        call("txRollback");
        throw e;
      }
      call("txCommit");
      return result;
    },
    db: () => dbBuilder,
    realtime: () => ({ publish }),
    publish, // (an alias of realtime().publish)
    recordQuery,
    settings: () => settingsModel(call("settings")),
    // the context argument of PocketBase's signature is accepted and ignored
    createBackup: (ctx, name) => {
      call("createBackup", typeof ctx === "string" && name === undefined ? ctx : String(name || ""));
    },
    restoreBackup: (ctx, name) => {
      call("restoreBackup", typeof ctx === "string" && name === undefined ? ctx : String(name || ""));
    },
    newMailClient: () => ({
      send: (message) => {
        checkMail(message);
        call("sendMail", recipients(message), message.subject || "", mailHtml(message));
      },
    }),
    logger: () => g.console,
    isBootstrapped: () => call("isReady"),
  };

  // a mail has recipients, a subject and a body: what would be left out of it is an error
  function checkMail(message) {
    const given = (v) => !!v && (typeof v !== "object" || Object.keys(v).length > 0);
    for (const key of ["cc", "bcc", "headers", "attachments", "inlineAttachments"]) {
      if (given(message[key])) throw new BadRequestError("Mail sent from hooks can't have " + key + ".");
    }
    // (the sender is the one of the settings; naming it is fine)
    const from = typeof message.from === "string" ? { address: message.from } : message.from;
    if (from && (from.address || from.name)) {
      const meta = $app.settings().meta;
      if ((from.address && from.address !== meta.senderAddress) || (from.name && from.name !== meta.senderName)) {
        throw new BadRequestError("Mail sent from hooks can't have another sender than the one of the settings (from).");
      }
    }
  }

  // the addresses of `message.to`: an address or {address}, or a list of them
  function recipients(message) {
    const to = message.to === undefined || message.to === null ? [] : [].concat(message.to);
    return to.map((t) => {
      const address = typeof t === "string" ? t : t && t.address;
      if (!address) throw new BadRequestError("A recipient of the message has no address.");
      return address;
    });
  }
  // mail is sent as HTML: a text on its own keeps its lines, one beside the HTML can't be sent
  function mailHtml(message) {
    const { html, text } = message;
    if (!text) return html || "";
    if (html) throw new BadRequestError("Mail sent from hooks has one body: set html or text, not both.");
    const escaped = String(text).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
    return '<div style="white-space: pre-wrap">' + escaped + "</div>";
  }

  function collectionName(c) {
    return typeof c === "string" ? c : c && (c.name || c.id);
  }

  // ------------------------------------------------------------------ helpers

  const $security = {
    randomString: (n) => call("randomString", n || 0, ""),
    randomStringByRegex: (pattern) => call("randomStringByRegex", String(pattern)),
    randomStringWithAlphabet: (n, alphabet) => call("randomString", n || 0, alphabet || ""),
    pseudorandomString: (n) => call("randomString", n || 0, ""),
    sha256: (text) => call("hash", "sha256", String(text)),
    sha512: (text) => call("hash", "sha512", String(text)),
    md5: (text) => call("hash", "md5", String(text)),
    hs256: (text, secret) => call("hmac", String(text), String(secret)),
    equal: (a, b) => call("equal", String(a), String(b)),
  };

  const $http = {
    send: (options) => {
      const o = Object.assign({ method: "GET", headers: {}, body: "", timeout: 120 }, options || {});
      const body = typeof o.body === "string" ? o.body : JSON.stringify(o.body);
      // (as PocketBase, no timeout given, or 0, is the default one)
      const timeout = o.timeout > 0 ? o.timeout : 120;
      const res = call("http", o.url || "", String(o.method).toUpperCase(), o.headers || {}, body, timeout);
      let json = null;
      try {
        json = res.raw === "" ? null : JSON.parse(res.raw);
      } catch (_) {}
      return { statusCode: res.statusCode, headers: res.headers, raw: res.raw, body: res.raw, json };
    },
  };

  // base64 text of bytes (for a binary response body)
  function bytesBase64(bytes) {
    const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let out = "";
    for (let i = 0; i < bytes.length; i += 3) {
      const a = bytes[i] & 0xff;
      const b = i + 1 < bytes.length ? bytes[i + 1] & 0xff : 0;
      const c = i + 2 < bytes.length ? bytes[i + 2] & 0xff : 0;
      const n = (a << 16) | (b << 8) | c;
      out += alphabet[(n >> 18) & 63] + alphabet[(n >> 12) & 63];
      out += i + 1 < bytes.length ? alphabet[(n >> 6) & 63] : "=";
      out += i + 2 < bytes.length ? alphabet[n & 63] : "=";
    }
    return out;
  }

  // bytes from the base64 text a native gives
  function base64Bytes(text) {
    const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const clean = String(text).replace(/=+$/, "");
    const out = [];
    let bits = 0;
    let value = 0;
    for (let i = 0; i < clean.length; i++) {
      value = (value << 6) | alphabet.indexOf(clean[i]);
      bits += 6;
      if (bits >= 8) {
        bits -= 8;
        out.push((value >> bits) & 0xff);
      }
    }
    return out;
  }

  // read-only files inside hooks.files_dir (off unless it is set)
  const $os = {
    getenv: (name) => call("env", String(name)),
    // the bytes of a file
    readFile: (path) => base64Bytes(call("fsRead", String(path))),
    // a directory to serve files from with e.fileFS
    dirFS: (path) => ({ __dirFS: call("fsResolve", String(path)) }),
  };

  // Go's path/filepath, for slash-separated paths, and the walks that read directories
  const cleanPath = (p) => {
    if (p === "") return ".";
    const rooted = p[0] === "/";
    const out = [];
    for (const part of p.split("/")) {
      if (part === "" || part === ".") continue;
      if (part === "..") {
        if (out.length && out[out.length - 1] !== "..") out.pop();
        else if (!rooted) out.push("..");
      } else out.push(part);
    }
    const joined = out.join("/");
    return rooted ? "/" + joined : joined || ".";
  };
  const globRegex = (segment) => {
    let re = "^";
    for (let i = 0; i < segment.length; i++) {
      const c = segment[i];
      if (c === "*") re += "[^/]*";
      else if (c === "?") re += "[^/]";
      else if (c === "[") {
        const end = segment.indexOf("]", i + 1);
        if (end < 0) throw new Error("syntax error in pattern");
        let set = segment.slice(i + 1, end);
        if (set[0] === "^") set = "^" + set.slice(1);
        re += "[" + set.replace(/\\/g, "\\\\") + "]";
        i = end;
      } else if (c === "\\" && i + 1 < segment.length) re += segment[++i].replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      else re += c.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    }
    return new RegExp(re + "$");
  };
  const $filepath = {
    join: (...parts) => {
      const used = parts.filter((p) => p !== "");
      return used.length ? cleanPath(used.join("/")) : "";
    },
    clean: cleanPath,
    base: (p) => {
      if (p === "") return ".";
      const trimmed = p.replace(/\/+$/, "");
      if (trimmed === "") return "/";
      return trimmed.slice(trimmed.lastIndexOf("/") + 1);
    },
    dir: (p) => {
      const at = p.lastIndexOf("/");
      return cleanPath(p.slice(0, at + 1));
    },
    ext: (p) => {
      for (let i = p.length - 1; i >= 0 && p[i] !== "/"; i--) if (p[i] === ".") return p.slice(i);
      return "";
    },
    toSlash: (p) => p.replace(/\\/g, "/"),
    fromSlash: (p) => p,
    isAbs: (p) => p[0] === "/",
    // calls fn(path, entry, err) for the root and each file and directory under it, in order
    walkDir: (root, fn) => {
      const entry = (name, isDir) => ({ name: () => name, isDir: () => isDir });
      const walk = (path, d) => {
        fn(path, d, null);
        if (!d.isDir()) return;
        let entries;
        try {
          entries = call("fsList", path);
        } catch (err) {
          fn(path, d, err);
          return;
        }
        for (const e of entries) walk($filepath.join(path, e.name), entry(e.name, e.isDir));
      };
      const stat = call("fsStat", String(root));
      walk(String(root), entry($filepath.base(String(root)), stat.isDir));
    },
    // the paths that match a pattern (*, ? and [...] within one name), in order
    glob: (pattern) => {
      const parts = String(pattern).split("/");
      let paths = [parts[0] === "" ? "/" : ""];
      for (let i = parts[0] === "" ? 1 : 0; i < parts.length; i++) {
        const part = parts[i];
        const next = [];
        for (const base of paths) {
          if (!/[*?\[]/.test(part)) {
            const candidate = base === "" ? part : $filepath.join(base, part);
            try {
              call("fsStat", candidate);
              next.push(candidate);
            } catch (_) {}
            continue;
          }
          let entries;
          try {
            entries = call("fsList", base === "" ? "." : base);
          } catch (_) {
            continue;
          }
          const re = globRegex(part);
          for (const e of entries) if (re.test(e.name)) next.push(base === "" ? e.name : $filepath.join(base, e.name));
        }
        paths = next;
      }
      return paths;
    },
  };

  const MIME = {
    ".html": "text/html; charset=utf-8", ".htm": "text/html; charset=utf-8", ".css": "text/css; charset=utf-8",
    ".js": "text/javascript; charset=utf-8", ".mjs": "text/javascript; charset=utf-8",
    ".json": "application/json", ".txt": "text/plain; charset=utf-8", ".xml": "application/xml",
    ".svg": "image/svg+xml", ".png": "image/png", ".jpg": "image/jpeg", ".jpeg": "image/jpeg",
    ".gif": "image/gif", ".webp": "image/webp", ".ico": "image/x-icon", ".avif": "image/avif",
    ".woff": "font/woff", ".woff2": "font/woff2", ".ttf": "font/ttf", ".pdf": "application/pdf",
    ".wasm": "application/wasm", ".map": "application/json", ".md": "text/markdown; charset=utf-8",
  };

  // the auth emails, as the auth endpoints send them (the first argument, the app, is
  // ignored: PocketBase's functions take it)
  const recordRef = (record) => {
    if (!(record instanceof Record)) throw new TypeError("$mails: expected a record");
    return [record._ref.name || record._ref.id, record.id];
  };
  // the email templates of the dashboard (Automations, Templates)
  const $templates = {
    // sends the template to one address or a list, rendered with data; returns how many were sent
    send: (id, to, data) => call("templateSend", String(id), Array.isArray(to) ? to.map(String) : [String(to)], data || {}),
  };

  const $mails = {
    sendRecordVerification: (_app, record) => call("sendRecordMail", "verification", ...recordRef(record)),
    sendRecordPasswordReset: (_app, record) => call("sendRecordMail", "passwordReset", ...recordRef(record)),
    sendRecordChangeEmail: (_app, record, newEmail) => call("sendRecordMail", "emailChange", ...recordRef(record), String(newEmail)),
    sendRecordOTP: (_app, record, otpId, password) => call("sendRecordMail", "otp", ...recordRef(record), String(otpId), String(password)),
    sendRecordAuthAlert: (_app, record, info) => call("sendRecordMail", "authAlert", ...recordRef(record), String(info || "")),
  };

  // Go's html/template (template.js): $template.loadFiles(`${__hooks}/views/page.html`).render(data)
  const $template = g.__newTemplateRegistry((path) => call("readTextFile", String(path)));

  function sleep(ms) {
    call("sleep", ms || 0);
  }

  function isBytes(v) {
    return (Array.isArray(v) || v instanceof Uint8Array) && Array.prototype.every.call(v, (x) => typeof x === "number");
  }
  function utf8Decode(bytes) {
    let latin1 = "";
    for (let i = 0; i < bytes.length; i += 8192) {
      latin1 += String.fromCharCode.apply(null, Array.prototype.slice.call(bytes, i, i + 8192));
    }
    try {
      return decodeURIComponent(escape(latin1));
    } catch (_) {
      return latin1; // not UTF-8
    }
  }
  // bytes (UTF-8 for text), like PocketBase's toBytes; maxBytes limits them
  function toBytes(v, maxBytes) {
    let bytes;
    if (isBytes(v)) {
      bytes = Array.from(v);
    } else {
      const text = typeof v === "string" ? v : toString(v);
      const latin1 = unescape(encodeURIComponent(text));
      bytes = new Array(latin1.length);
      for (let i = 0; i < latin1.length; i++) bytes[i] = latin1.charCodeAt(i);
    }
    return maxBytes > 0 ? bytes.slice(0, maxBytes) : bytes;
  }
  function toString(v) {
    if (typeof v === "string") return v;
    if (isBytes(v)) return utf8Decode(v);
    return v === null || v === undefined ? "" : JSON.stringify(v);
  }
  // readers are strings or bytes here
  function readerToString(reader, maxBytes) {
    return utf8Decode(toBytes(reader, maxBytes));
  }

  // CommonJS modules from the hooks directory: require(`${__hooks}/utils.js`)
  const modules = {};
  function require(path) {
    const resolved = call("resolveModule", String(path));
    if (modules[resolved.path]) return modules[resolved.path].exports;
    const module = { exports: {} };
    modules[resolved.path] = module;
    // (a module that failed is loaded again the next time, not handed out half made)
    try {
      const fn = new Function("module", "exports", "require", "__filename", resolved.source);
      fn(module, module.exports, require, resolved.path);
    } catch (err) {
      delete modules[resolved.path];
      throw err;
    }
    call("keepModule", resolved.path, resolved.source);
    return module.exports;
  }

  // ------------------------------------------------------------------ events

  function responseMethods(e) {
    e._response = null;
    e.json = (status, data) => {
      e._response = { status, json: data === undefined ? null : data, hasJson: true, headers: e._headers };
    };
    e.string = (status, text) => {
      e._response = { status, body: String(text), contentType: "text/plain; charset=utf-8", headers: e._headers };
    };
    e.html = (status, html) => {
      e._response = { status, body: String(html), contentType: "text/html; charset=utf-8", headers: e._headers };
    };
    e.noContent = (status) => {
      e._response = { status: status || 204, body: "", headers: e._headers };
    };
    e.redirect = (status, url) => {
      e._headers.Location = url;
      e._response = { status: status || 302, body: "", headers: e._headers };
    };
    // bytes are sent as they are (as base64 to the server, not as text, which would turn each
    // byte above 0x7f into two); text is sent as UTF-8
    e.blob = (status, contentType, data) => {
      const bytes = data instanceof ArrayBuffer ? new Uint8Array(data) : data;
      e._response = isBytes(bytes)
        ? { status, bodyBase64: bytesBase64(bytes), contentType, headers: e._headers }
        : { status, body: toString(data), contentType, headers: e._headers };
    };
    // serves a file of a directory from $os.dirFS(...), read only
    e.fileFS = (fs, name) => {
      if (!fs || typeof fs.__dirFS !== "string") throw new TypeError("fileFS: expected a filesystem from $os.dirFS");
      const root = fs.__dirFS;
      const path = $filepath.join(root, String(name));
      // (like Go's os.DirFS: a name never leaves the directory)
      if (path !== root && !path.startsWith(root.replace(/\/+$/, "") + "/")) {
        throw new NotFoundError("The requested resource wasn't found.");
      }
      let stat;
      try {
        stat = call("fsStat", path, root);
      } catch (_) {
        throw new NotFoundError("The requested resource wasn't found.");
      }
      if (stat.isDir) throw new NotFoundError("The requested resource wasn't found.");
      const contentType = MIME[$filepath.ext(path).toLowerCase()] || "application/octet-stream";
      e._response = { status: 200, bodyBase64: call("fsRead", path, root), contentType, headers: e._headers };
    };
    e.error = (status, message, data) => new ApiError(status, message, data);
    e.badRequestError = (message, data) => new BadRequestError(message, data);
    e.notFoundError = (message, data) => new NotFoundError(message, data);
    e.forbiddenError = (message, data) => new ForbiddenError(message, data);
    e.unauthorizedError = (message, data) => new UnauthorizedError(message, data);
    e.tooManyRequestsError = (message, data) => new TooManyRequestsError(message, data);
    e.internalServerError = (message, data) => new InternalServerError(message, data);
  }

  function requestEvent(raw) {
    const e = { app: $app };
    e._headers = {};
    responseMethods(e);
    const info = raw.requestInfo || {};
    e.auth = raw.auth ? stored(raw.auth) : null;
    const headers = {};
    for (const key of Object.keys(info.headers || {})) headers[key.toLowerCase()] = info.headers[key];
    const query = info.query || {};
    e.requestInfo = () => ({
      method: info.method,
      query: Object.assign({}, query),
      headers: Object.assign({}, info.headers || {}),
      body: clone(info.body || {}),
      auth: e.auth,
      context: info.context || "default",
    });
    // what is set is there for the request's other handlers too (as JSON: this event's own
    // handler gets the object it set)
    const own = new Map();
    e.set = (key, value) => {
      const name = String(key);
      call("requestSet", name, value === undefined ? null : value);
      // (what was accepted, to tell a later handler's value from changes to the object)
      own.set(name, [value, JSON.stringify(call("requestGet", name)[0])]);
    };
    e.get = (key) => {
      const [kept] = call("requestGet", String(key));
      const [mine, accepted] = own.get(String(key)) || [];
      if (mine !== undefined && (kept === undefined || JSON.stringify(kept) === accepted)) return mine;
      return kept === undefined ? null : kept;
    };
    e.bindBody = (target) => bindBody(target, info.body || {});
    e.hasSuperuserAuth = () => !!(e.auth && e.auth.isSuperuser());
    e.isAuth = () => !!e.auth;
    e.realIP = () => info.realIP || "";
    e.remoteIP = () => info.realIP || "";
    e.request = {
      method: info.method,
      url: {
        path: info.path || "",
        rawQuery: info.rawQuery || "",
        query: () => ({
          get: (k) => (query[k] === undefined ? "" : query[k]),
          has: (k) => query[k] !== undefined,
        }),
        string: () => (info.path || "") + (info.rawQuery ? "?" + info.rawQuery : ""),
      },
      header: {
        get: (name) => headers[String(name).toLowerCase().replace(/-/g, "_")] || headers[String(name).toLowerCase()] || "",
      },
      pathValue: (name) => (info.pathParams || {})[name] || "",
    };
    e.setHeader = (name, value) => {
      e._headers[name] = String(value);
    };
    // files of a multipart request (each usable as a file field value in $app.save)
    e.findUploadedFiles = (key) => clone((info.files || {})[key] || []);
    return e;
  }

  // `e.bindBody`: the body's values into an object. A DynamicModel takes its declared
  // fields, as values of the kind of their defaults.
  function bindBody(target, body) {
    const declared = target instanceof DynamicModel;
    for (const key of Object.keys(declared ? target : body)) {
      if (key === "__proto__" || !Object.prototype.hasOwnProperty.call(body, key)) continue;
      const value = clone(body[key]);
      // (as in PocketBase, a null leaves a declared field as it is)
      if (declared && value === null) continue;
      target[key] = declared ? bound(key, target[key], value) : value;
    }
  }
  function bound(key, kind, value) {
    const text = typeof value === "string";
    if (typeof kind === "string") {
      if (typeof value !== "object") return String(value);
    } else if (typeof kind === "number") {
      const n = text || typeof value === "number" ? Number(value) : NaN;
      if (Number.isFinite(n)) return n;
    } else if (typeof kind === "boolean") {
      if (value === true || value === false) return value;
      if (value === "true" || value === "false") return value === "true";
    } else if (Array.isArray(kind)) {
      if (Array.isArray(value)) return value;
    } else {
      return value;
    }
    throw new BadRequestError("Failed to read the submitted data: " + key + " has the wrong type.");
  }

  function recordRequestEvent(raw) {
    const e = requestEvent(raw);
    e.collection = raw.collection;
    e.record = new Record(raw.collection, raw.record);
    if (raw.stored) e.record._original = clone(e.record._data);
    // (a new record has nothing stored, also once `next` has written it)
    if (raw.original) e.record._before = raw.original;
    else if (!raw.stored) e.record._before = false;
    if (raw.partial) e.record._partial();
    let written = false;
    const state = () => ({
      // (before `next`, a whole record is what will be written)
      record: written || e.record._shown ? e.record._answer() : e.record._fields(),
      marks: e.record._marks(),
    });
    e.next = () => {
      const res = callNext(state());
      written = true;
      e.record = new Record(raw.collection, res.record)._partial()._keepMarks(e.record);
      e.record._original = clone(e.record._data);
    };
    e._state = () => Object.assign(state(), { response: e._response });
    return e;
  }

  function listRequestEvent(raw) {
    const e = requestEvent(raw);
    e.collection = raw.collection;
    e.records = raw.records.map((r) => Record._stored(r)._partial());
    e.result = { page: raw.page, perPage: raw.perPage, totalItems: raw.totalItems, totalPages: raw.totalPages };
    Object.defineProperty(e.result, "items", { get: () => e.records, set: (v) => (e.records = v), enumerable: true });
    const state = () => ({
      records: e.records.map((r) => (r instanceof Record ? r._answer() : r)),
      marks: e.records.map((r) => (r instanceof Record ? r._marks() : null)).filter(Boolean),
      page: e.result.page,
      perPage: e.result.perPage,
      totalItems: e.result.totalItems,
      totalPages: e.result.totalPages,
    });
    e.next = () => {
      const res = callNext(state());
      e.records = res.records.map((r) => Record._stored(r)._partial());
      Object.assign(e.result, { page: res.page, perPage: res.perPage, totalItems: res.totalItems, totalPages: res.totalPages });
    };
    e._state = () => Object.assign(state(), { response: e._response });
    return e;
  }

  function recordEvent(raw) {
    const e = { app: $app, collection: raw.collection, record: Record._stored(raw.record) };
    e.record._before = raw.original === undefined ? null : raw.original;
    e.next = () => {
      callNext({});
    };
    e._state = () => ({});
    return e;
  }

  // after-error hooks: e.error is an ApiError (BadRequestError, ...)
  function recordErrorEvent(raw) {
    const e = recordEvent(raw);
    e.error = toError(raw.error);
    return e;
  }

  // model hooks: e.record is written once the handlers return
  function recordModelEvent(raw) {
    const e = { app: $app, collection: raw.collection, record: new Record(raw.collection, raw.record) };
    if (raw.stored) e.record._original = clone(e.record._data);
    if (raw.original !== null) e.record._before = raw.original;
    e.next = () => {
      const res = callNext({ record: e.record._fields() });
      const original = e.record._original;
      e.record = new Record(raw.collection, res.record)._keepMarks(e.record);
      e.record._original = original;
    };
    e._state = () => ({ record: e.record._fields(), marks: e.record._marks() });
    return e;
  }

  // generic model hooks: the record or collection event, with e.model for its record or
  // collection
  function modelEvent(raw) {
    const isRecord = raw.record !== undefined;
    let e;
    if (isRecord) e = raw.error ? recordErrorEvent(raw) : "stored" in raw ? recordModelEvent(raw) : recordEvent(raw);
    else e = raw.error ? builders.collectionError(raw) : collectionEvent(raw);
    const key = isRecord ? "record" : "collection";
    Object.defineProperty(e, "model", {
      get: () => e[key],
      set: (v) => {
        e[key] = v;
      },
      enumerable: true,
    });
    return e;
  }

  function collectionEvent(raw) {
    const e = { app: $app, collection: new Collection(raw.collection) };
    e.next = () => {
      const res = callNext({ collection: e.collection });
      e.collection = new Collection(res.collection);
    };
    e._state = () => ({ collection: e.collection });
    return e;
  }

  function mailerEvent(raw) {
    const e = { app: $app, message: raw.message, kind: raw.kind };
    if (raw.collection) e.collection = raw.collection;
    if (raw.record) {
      e.record = new Record(raw.collection, raw.record);
      e.record._original = clone(e.record._data);
    }
    e.next = () => {
      checkMail(e.message);
      const to = recipients(e.message);
      if (to.length !== 1) {
        throw new BadRequestError("An email of onMailerSend has one recipient: send another one for the others.");
      }
      const message = { to: [{ address: to[0] }], subject: e.message.subject, html: mailHtml(e.message) };
      const res = callNext({ message });
      e.message = res.message;
    };
    e._state = () => ({});
    return e;
  }

  // a record about to be sent to a client: changes to e.record (set, hide, unhide) are sent
  function enrichEvent(raw) {
    const e = { app: $app, collection: raw.collection, record: Record._stored(raw.record)._partial() };
    const info = raw.requestInfo || {};
    const auth = raw.auth ? stored(raw.auth) : null;
    const requestInfo = () => ({
      method: info.method,
      query: Object.assign({}, info.query || {}),
      headers: Object.assign({}, info.headers || {}),
      body: clone(info.body || {}),
      auth,
      context: info.context || "default",
    });
    // (PocketBase's is an object; slonbase's was a function, and still can be called)
    e.requestInfo = Object.assign(requestInfo, requestInfo());
    const state = () => {
      const marks = e.record._marks();
      return { record: e.record._answer(true), unhide: (marks || { unhide: [] }).unhide, marks };
    };
    e.next = () => {
      const res = callNext(state());
      e.record = Record._stored(res.record)._partial();
    };
    e._state = state;
    return e;
  }

  // auth requests: e.record (null when no record matched) and the hook's own data
  // (e.identity, e.password, e.token, e.meta, e.oauth2User, e.createData, e.newEmail, ...)
  function authRequestEvent(raw) {
    const e = requestEvent(raw);
    e.collection = raw.collection;
    const setRecord = (r) => {
      e.record = r ? new Record(raw.collection, r) : null;
      if (e.record) e.record._original = clone(e.record._data);
    };
    setRecord(raw.record);
    const keys = Object.keys(raw.data || {});
    for (const key of keys) e[key] = clone(raw.data[key]);
    if (e.otp) {
      const otp = e.otp;
      otp.get = (k) => (otp[k] === undefined ? null : otp[k]);
    }
    const state = () => {
      const data = {};
      for (const key of keys) data[key] = e[key];
      const record = e.record instanceof Record ? e.record._fields() : e.record || null;
      const marks = e.record instanceof Record ? e.record._marks() : null;
      return { record, data, marks };
    };
    e.next = () => {
      const res = callNext(state());
      setRecord(res.record);
      for (const key of keys) if (key in res.data) e[key] = res.data[key];
    };
    e._state = () => Object.assign(state(), { response: e._response });
    return e;
  }

  function routeEvent(raw) {
    const e = requestEvent(raw);
    e._state = () => ({ response: e._response });
    return e;
  }

  // `routerUse` middleware: e.next() runs the rest of the request
  function middlewareEvent(raw) {
    const e = requestEvent(raw);
    e.next = () => {
      // (the rest of the request answered with an error: thrown here, and kept to tell it
      // from the handler's own)
      const res = callNext({});
      if (res && res.error) {
        e._passed = toError(res.error);
        throw e._passed;
      }
    };
    e._state = () => ({ response: e._response, headers: e._headers });
    return e;
  }

  // a realtime client (e.client): its id, subscriptions and auth record (e.client.get("auth"))
  function realtimeClient(raw) {
    const values = {};
    return {
      id: () => raw.id,
      subscriptions: () => (raw.subscriptions || []).slice(),
      hasSubscription: (topic) => (raw.subscriptions || []).includes(topic),
      get: (key) => (key === "auth" ? stored(raw.auth) : key in values ? values[key] : null),
      set: (key, value) => {
        values[key] = value;
      },
      unset: (key) => {
        delete values[key];
      },
      _raw: raw,
    };
  }

  // the realtime, file, settings, backup and terminate hooks: the event's values are
  // properties (e.client, e.message, e.subscriptions, e.settings, e.servedPath, ...);
  // changes to them are used by e.next() and the action
  function dataEvent(raw) {
    const e = raw.requestInfo ? requestEvent(raw) : { app: $app, _response: null };
    if (raw.collection) e.collection = raw.collection;
    const keys = Object.keys(raw.data || {});
    const valueIn = (key, v) => {
      if (key === "client" && v) return realtimeClient(v);
      if (key === "record" && v) return Record._stored(v);
      if (key === "collection" && v && !raw.collection) return new Collection(v);
      if (key === "collections" && Array.isArray(v)) return v.map((c) => new Collection(c));
      return clone(v);
    };
    const valueOut = (key, v) => {
      if (key === "client") return v && v._raw ? v._raw : v;
      if (v instanceof Record) return v._raw();
      if (v instanceof Collection) return JSON.parse(JSON.stringify(v));
      if (Array.isArray(v)) return v.map((x) => (x instanceof Collection ? JSON.parse(JSON.stringify(x)) : x));
      return v === undefined ? null : v;
    };
    const load = (data) => {
      for (const key of keys) if (key in data) e[key] = valueIn(key, data[key]);
    };
    const state = () => {
      const data = {};
      for (const key of keys) data[key] = valueOut(key, e[key]);
      return { data };
    };
    // as in PocketBase, a list's result.items are the same objects as e.collections
    const link = () => {
      if (e.result && Array.isArray(e.collections) && Array.isArray(e.result.items)) e.result.items = e.collections;
    };
    load(raw.data || {});
    link();
    e.next = () => {
      load(callNext(state()).data || {});
      link();
    };
    e._state = () => Object.assign(state(), { response: e._response || null });
    return e;
  }

  function simpleEvent() {
    const e = { app: $app, next: () => {} };
    e._state = () => ({});
    return e;
  }

  // a function run as an automation's step: its input, the run's context, and what it returns
  function stepEvent(data) {
    const e = { app: $app, input: data.input, context: data.context || {}, result: null, next: () => {} };
    e._state = () => ({ result: e.result === undefined ? null : e.result });
    return e;
  }

  const builders = {
    step: stepEvent,
    recordRequest: recordRequestEvent,
    recordsList: listRequestEvent,
    record: recordEvent,
    recordError: recordErrorEvent,
    model: modelEvent,
    collectionError: (raw) => {
      const e = { app: $app, collection: new Collection(raw.collection), error: toError(raw.error) };
      e.next = () => {
        callNext({});
      };
      e._state = () => ({});
      return e;
    },
    recordModel: recordModelEvent,
    collection: collectionEvent,
    mailer: mailerEvent,
    auth: authRequestEvent,
    enrich: enrichEvent,
    route: routeEvent,
    middleware: middlewareEvent,
    simple: simpleEvent,
    data: dataEvent,
  };

  // ------------------------------------------------------------------ registration

  function isThenable(v) {
    return !!v && typeof v.then === "function";
  }
  const handlers = [];
  const registrations = [];
  // registered after all others, so they run inside the record and collection hooks' next()
  // (as in PocketBase, where those run first)
  const modelRegistrations = [];

  function register(kind, event, fn, extra) {
    if (typeof fn !== "function") throw new TypeError(kind + ": the handler must be a function");
    handlers.push({ fn, event });
    registrations.push(Object.assign({ kind, index: handlers.length - 1 }, extra || {}));
  }

  function collections(list) {
    return list.map((c) => (typeof c === "string" ? c : c && (c.name || c.id))).filter(Boolean);
  }

  const recordRequestHooks = {
    onRecordCreateRequest: "recordCreateRequest",
    onRecordUpdateRequest: "recordUpdateRequest",
    onRecordDeleteRequest: "recordDeleteRequest",
    onRecordViewRequest: "recordViewRequest",
  };
  for (const name of Object.keys(recordRequestHooks)) {
    g[name] = (fn, ...c) => register(recordRequestHooks[name], "recordRequest", fn, { collections: collections(c) });
  }
  g.onRecordsListRequest = (fn, ...c) => register("recordsListRequest", "recordsList", fn, { collections: collections(c) });
  const modelHooks = {
    onRecordCreate: "recordCreate",
    onRecordUpdate: "recordUpdate",
    onRecordDelete: "recordDelete",
    onRecordCreateExecute: "recordCreateExecute",
    onRecordUpdateExecute: "recordUpdateExecute",
    onRecordDeleteExecute: "recordDeleteExecute",
  };
  for (const name of Object.keys(modelHooks)) {
    g[name] = (fn, ...c) => register(modelHooks[name], "recordModel", fn, { collections: collections(c) });
  }
  g.onRecordValidate = (fn, ...c) => register("recordValidate", "recordModel", fn, { collections: collections(c) });
  const collectionHooks = {
    onCollectionCreate: "collectionCreate",
    onCollectionUpdate: "collectionUpdate",
    onCollectionDelete: "collectionDelete",
    onCollectionAfterCreateSuccess: "collectionAfterCreateSuccess",
    onCollectionAfterUpdateSuccess: "collectionAfterUpdateSuccess",
    onCollectionAfterDeleteSuccess: "collectionAfterDeleteSuccess",
    onCollectionValidate: "collectionValidate",
    onCollectionCreateExecute: "collectionCreateExecute",
    onCollectionUpdateExecute: "collectionUpdateExecute",
    onCollectionDeleteExecute: "collectionDeleteExecute",
  };
  for (const name of Object.keys(collectionHooks)) {
    g[name] = (fn, ...c) => register(collectionHooks[name], "collection", fn, { collections: collections(c) });
  }
  const mailerHooks = {
    onMailerSend: "",
    onMailerRecordVerificationSend: "verification",
    onMailerRecordPasswordResetSend: "passwordReset",
    onMailerRecordEmailChangeSend: "emailChange",
    onMailerRecordOTPSend: "otp",
    onMailerRecordAuthAlertSend: "authAlert",
  };
  for (const name of Object.keys(mailerHooks)) {
    g[name] = (fn, ...c) => register("mailerSend", "mailer", fn, { mail: mailerHooks[name], collections: collections(c) });
  }
  const afterHooks = {
    onRecordAfterCreateSuccess: "recordAfterCreateSuccess",
    onRecordAfterUpdateSuccess: "recordAfterUpdateSuccess",
    onRecordAfterDeleteSuccess: "recordAfterDeleteSuccess",
  };
  for (const name of Object.keys(afterHooks)) {
    g[name] = (fn, ...c) => register(afterHooks[name], "record", fn, { collections: collections(c) });
  }
  const errorHooks = {
    onRecordAfterCreateError: "recordAfterCreateError",
    onRecordAfterUpdateError: "recordAfterUpdateError",
    onRecordAfterDeleteError: "recordAfterDeleteError",
  };
  // onModel*: records (tags are collection names) and collections (the "_collections" tag)
  for (const [action, Action] of [
    ["create", "Create"],
    ["update", "Update"],
    ["delete", "Delete"],
  ]) {
    for (const [suffix, pick] of [
      ["", (kind) => kind],
      ["Execute", (kind) => kind + "Execute"],
      ["AfterSuccess", (kind) => kind.replace(Action, "After" + Action + "Success")],
      ["AfterError", (kind) => kind.replace(Action, "After" + Action + "Error")],
    ]) {
      const name =
        suffix === "AfterSuccess" || suffix === "AfterError"
          ? "onModelAfter" + Action + suffix.slice(5)
          : "onModel" + Action + suffix;
      modelHook(name, pick("record" + Action), pick("collection" + Action));
    }
  }
  modelHook("onModelValidate", "recordValidate", "collectionValidate");
  function modelHook(name, recordKind, collectionKind) {
    g[name] = (fn, ...tags) => {
      if (typeof fn !== "function") throw new TypeError(name + ": the handler must be a function");
      handlers.push({ fn, event: "model" });
      const index = handlers.length - 1;
      const names = collections(tags);
      const records = names.filter((t) => t !== "_collections");
      if (!names.length || records.length) modelRegistrations.push({ kind: recordKind, index, collections: records });
      if (!names.length || names.includes("_collections")) modelRegistrations.push({ kind: collectionKind, index, collections: [] });
    };
  }
  const collectionErrorHooks = {
    onCollectionAfterCreateError: "collectionAfterCreateError",
    onCollectionAfterUpdateError: "collectionAfterUpdateError",
    onCollectionAfterDeleteError: "collectionAfterDeleteError",
  };
  for (const name of Object.keys(collectionErrorHooks)) {
    g[name] = (fn, ...c) => register(collectionErrorHooks[name], "collectionError", fn, { collections: collections(c) });
  }
  for (const name of Object.keys(errorHooks)) {
    g[name] = (fn, ...c) => register(errorHooks[name], "recordError", fn, { collections: collections(c) });
  }
  const authHooks = {
    onRecordAuthRequest: "recordAuthRequest",
    onRecordAuthWithPasswordRequest: "recordAuthWithPasswordRequest",
    onRecordAuthWithOAuth2Request: "recordAuthWithOAuth2Request",
    onRecordAuthRefreshRequest: "recordAuthRefreshRequest",
    onRecordRequestOTPRequest: "recordRequestOTPRequest",
    onRecordAuthWithOTPRequest: "recordAuthWithOTPRequest",
    onRecordRequestVerificationRequest: "recordRequestVerificationRequest",
    onRecordConfirmVerificationRequest: "recordConfirmVerificationRequest",
    onRecordRequestPasswordResetRequest: "recordRequestPasswordResetRequest",
    onRecordConfirmPasswordResetRequest: "recordConfirmPasswordResetRequest",
    onRecordRequestEmailChangeRequest: "recordRequestEmailChangeRequest",
    onRecordConfirmEmailChangeRequest: "recordConfirmEmailChangeRequest",
  };
  for (const name of Object.keys(authHooks)) {
    g[name] = (fn, ...c) => register(authHooks[name], "auth", fn, { collections: collections(c) });
  }
  g.onRecordEnrich = (fn, ...c) => register("recordEnrich", "enrich", fn, { collections: collections(c) });
  // hooks without collection tags
  for (const [name, kind] of Object.entries({
    onRealtimeConnectRequest: "realtimeConnectRequest",
    onRealtimeSubscribeRequest: "realtimeSubscribeRequest",
    onRealtimeMessageSend: "realtimeMessageSend",
    onSettingsListRequest: "settingsListRequest",
    onSettingsUpdateRequest: "settingsUpdateRequest",
    onSettingsReload: "settingsReload",
    onBackupCreate: "backupCreate",
    onBackupRestore: "backupRestore",
    onTerminate: "terminate",
    // the bootstrap state is cleared when the app stops
    onBootstrapClear: "terminate",
    onCollectionsListRequest: "collectionsListRequest",
    onCollectionViewRequest: "collectionViewRequest",
    onCollectionCreateRequest: "collectionCreateRequest",
    onCollectionUpdateRequest: "collectionUpdateRequest",
    onCollectionDeleteRequest: "collectionDeleteRequest",
    onCollectionsImportRequest: "collectionsImportRequest",
    onBatchRequest: "batchRequest",
  })) {
    g[name] = (fn) => register(kind, "data", fn);
  }
  // file hooks, optionally limited to collections
  g.onFileDownloadRequest = (fn, ...c) => register("fileDownloadRequest", "data", fn, { collections: collections(c) });
  g.onFileTokenRequest = (fn, ...c) => register("fileTokenRequest", "data", fn, { collections: collections(c) });
  g.onBootstrap = (fn) => register("ready", "simple", fn);
  g.onServe = (fn) => register("ready", "simple", fn);

  // `next` runs the rest of the chain once: a second call gives what the first one did
  function once(next) {
    let first = null;
    return () => {
      if (first) {
        console.warn("e.next() was called again: the rest of the chain runs only once");
      } else {
        try {
          first = { value: next() };
        } catch (error) {
          first = { error };
        }
      }
      if ("error" in first) throw first.error;
      return first.value;
    };
  }

  function middlewareChain(handler, middlewares) {
    const list = middlewares.map((m) => (typeof m === "function" ? m : m && m.func)).filter(Boolean);
    return (e) => {
      const run = (i) => {
        if (i >= list.length) {
          e.next = () => {};
          return handler(e);
        }
        // what the rest of the chain gave stands for a middleware that returns nothing, so that
        // the error of an async handler isn't lost
        let rest;
        e.next = once(() => {
          rest = run(i + 1);
          if (rest instanceof Error) throw rest;
          return rest;
        });
        const result = list[i](e);
        return result === undefined ? rest : result;
      };
      return run(0);
    };
  }
  g.routerAdd = (method, path, handler, ...middlewares) => {
    if (typeof handler !== "function") throw new TypeError("routerAdd: the handler must be a function");
    const extra = { method: String(method).toUpperCase(), path: String(path), file: g.__file };
    register("route", "route", middlewareChain(handler, middlewares), extra);
  };
  // global middleware for every request (the API, the dashboard and routerAdd routes)
  g.routerUse = (...fns) => {
    for (const m of fns) {
      const fn = typeof m === "function" ? m : m && m.func;
      register("routerUse", "middleware", fn);
    }
  };
  g.cronAdd = (id, expression, fn) => register("cron", "simple", fn, { id: String(id), expression: String(expression) });
  g.cronRemove = (id) => registrations.push({ kind: "cronRemove", id: String(id) });
  // a settings page of the dashboard (Settings, Extensions): { title, fields: [{ name, label,
  // type: "text" | "textarea" | "number" | "bool" | "select" | "secret", help, options,
  // default, required }] }; read with $app.settings().ext(name)
  g.settingsAdd = (name, form) => {
    if (!form || !Array.isArray(form.fields)) throw new TypeError("settingsAdd: the form needs fields");
    registrations.push({ kind: "settings", id: String(name), form: { title: String(form.title || name), fields: form.fields } });
  };
  // a function automations can run as a step: fn(input, context) returns the step's result
  g.automationStep = (name, fn) => {
    if (typeof fn !== "function") throw new TypeError("automationStep: the handler must be a function");
    const step = (e) => {
      const keep = (result) => {
        if (result instanceof Error) return result;
        e.result = result;
      };
      const result = fn(e.input, e.context);
      return isThenable(result) ? result.then(keep) : keep(result);
    };
    register("automationStep", "step", step, { id: String(name) });
  };

  const $filesystem = {
    // a file from a string or an array of bytes, for a file field in $app.save()
    fileFromBytes: (data, name) => call("fileFromBytes", typeof data === "string" ? data : Array.from(data || []), String(name)),
    // a file on the server's disk, or downloaded (http/https)
    fileFromPath: (path) => call("fileFromPath", String(path)),
    fileFromURL: (url) => call("fileFromURL", String(url)),
  };

  const $apis = {
    requireAuth: (...c) => (e) => {
      if (!e.auth) throw new UnauthorizedError("The request requires valid record authorization token.");
      if (c.length && !c.includes(e.auth._ref.name) && !c.includes(e.auth._ref.id)) {
        throw new ForbiddenError("The authorized record is not allowed to perform this action.");
      }
      return e.next();
    },
    requireSuperuserAuth: () => (e) => {
      if (!e.auth) throw new UnauthorizedError("The request requires valid superuser authorization token.");
      if (!e.hasSuperuserAuth()) throw new ForbiddenError("The authorized record is not allowed to perform this action.");
      return e.next();
    },
    requireSuperuserOrOwnerAuth: (param) => (e) => {
      const id = e.request.pathValue(param || "id");
      if (!e.auth) throw new UnauthorizedError("The request requires superuser or record authorization token.");
      if (!e.hasSuperuserAuth() && e.auth.id !== id) {
        throw new ForbiddenError("The authorized record is not allowed to perform this action.");
      }
      return e.next();
    },
    requireGuestOnly: () => (e) => {
      if (e.auth) throw new BadRequestError("The request can be accessed only by guests.");
      return e.next();
    },
  };

  // ------------------------------------------------------------------ migrations

  // a migration file calls migrate(up, down); each gets the app (in the migration's transaction)
  let migration = null;
  g.migrate = (up, down) => {
    if (typeof up !== "function") throw new TypeError("migrate: up must be a function");
    migration = { up, down: typeof down === "function" ? down : null };
  };
  // called by the runtime after evaluating a migration file: runs its up or down function
  g.__runMigration = (direction) => {
    const m = migration;
    migration = null;
    collectionRules.clear();
    try {
      if (!m) throw new Error("the file doesn't call migrate()");
      const fn = direction === "down" ? m.down : m.up;
      // (as in $app.runInTransaction: what follows an await would fail unseen, after the
      // migration was taken for applied; a plain function that returns a promise is rolled back)
      const refuse = () => {
        throw new TypeError("a migration must be synchronous: it can't be an async function or return a promise");
      };
      if (fn instanceof AsyncFunction || fn instanceof AsyncGeneratorFunction) refuse();
      if (fn && isThenable(fn($app))) refuse();
      return JSON.stringify({ ok: null });
    } catch (err) {
      if (err instanceof ApiError) {
        const data = err.data && Object.keys(err.data).length ? " " + JSON.stringify(err.data) : "";
        return JSON.stringify({ err: err.message + data });
      }
      return JSON.stringify({ err: err && err.stack ? String(err) + "\n" + err.stack : String(err) });
    }
  };

  // the {ok}/{err} JSON of a handler that returned `result`: an error it returns counts as
  // thrown
  function outcomeOf(e, result) {
    if (result instanceof Error) return failureOf(e, result);
    try {
      return JSON.stringify({ ok: e._state() });
    } catch (err) {
      return JSON.stringify({ err: errorJson(err) });
    }
  }
  // the answer for a handler that threw `error`: the error of `e.next()` let through leaves
  // the response the rest of the request made
  function failureOf(e, error) {
    if (e && error && error === e._passed) return outcomeOf(e, undefined);
    return JSON.stringify({ err: errorJson(error) });
  }
  let settle = null;
  // called by the runtime: runs handler `index` with the event JSON, returns {ok}/{err} JSON,
  // or null for an async handler, whose answer __settle gives once the pending jobs ran
  g.__dispatch = (index, json) => {
    let e = null;
    try {
      collectionRules.clear();
      const handler = handlers[index];
      e = builders[handler.event](JSON.parse(json));
      if (e.next) e.next = once(e.next);
      const result = handler.fn(e);
      if (!isThenable(result)) return outcomeOf(e, result);
      let settled = null;
      result.then(
        (value) => (settled = { value }),
        (error) => (settled = { error }),
      );
      settle = () => {
        if (!settled) {
          return JSON.stringify({ err: errorJson(new Error("an async handler didn't finish")) });
        }
        if ("error" in settled) return failureOf(e, settled.error);
        return outcomeOf(e, settled.value);
      };
      return null;
    } catch (err) {
      return failureOf(e, err);
    }
  };
  g.__settle = () => {
    const answer = settle;
    settle = null;
    return answer();
  };
  g.__registrations = () => JSON.stringify(registrations.concat(modelRegistrations));

  Object.assign(g, {
    ApiError,
    BadRequestError,
    UnauthorizedError,
    ForbiddenError,
    NotFoundError,
    TooManyRequestsError,
    InternalServerError,
    Record,
    Collection,
    Field,
    ...fieldClasses,
    unmarshal,
    DynamicModel,
    MailerMessage,
    arrayOf,
    $app,
    $dbx,
    $apis,
    $filesystem,
    $security,
    $http,
    $os,
    $filepath,
    $mails,
    $templates,
    $template,
    sleep,
    toString,
    toBytes,
    readerToString,
    // nullable DynamicModel columns: the rows give the values (null when NULL)
    nullString: () => null,
    nullInt: () => null,
    nullFloat: () => null,
    nullBool: () => null,
    nullArray: () => null,
    nullObject: () => null,
    require,
  });
})(globalThis);
