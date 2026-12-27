#!/usr/bin/env node
// Builds the documentation site from docs/*.md and CHANGELOG.md: one page per guide, with a
// sidebar, an outline of the page, search and the dashboard's fonts (IBM Plex Sans, JetBrains Mono). No dependencies beyond
// Node (the Markdown parser is vendored in scripts/vendor).
//
//   node scripts/build-docs.mjs <output directory>     # e.g. site-out/docs
//   node scripts/build-docs.mjs --test                 # checks of the builder itself
//
// The Pages workflow (.github/workflows/repo.yml) publishes it at /docs/ next to the project's
// page. Links between guides become links between pages; links to other files in the
// repository go to GitHub.
import fs from "node:fs";
import { files as diagrams } from "./docs/diagrams.mjs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { execFileSync } from "node:child_process";
import { Marked } from "./vendor/marked.esm.js";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const REPO = "https://github.com/ayeshrodz/slonbase";
const testing = process.argv[2] === "--test";
const out = path.resolve((!testing && process.argv[2]) || "site-out/docs");

// the guides, in reading order. A page's name is its path under docs/ without ".md" (so it may
// be in a folder, as "api/records"), and its address under /docs/.
const SECTIONS = [
  { title: "Get started", pages: ["quickstart", "installation"] },
  { title: "Build your app", pages: ["web-app", "realtime-api"] },
  { title: "SDKs", pages: ["sdks", "sdks/javascript", "sdks/python"] },
  { title: "API reference", pages: ["api", "api/records", "api/filtering", "api/auth", "api/files", "api/realtime", "api/collections", "api/fields", "api/data", "api/operations"] },
  { title: "Extend the server", pages: ["extending", "automations", "migrations", "rust"] },
  { title: "Operate", pages: ["configuration", "deployment", "scaling", "platforms", "cli", "dashboard", "projects"] },
  { title: "Compare", pages: ["slonbase-and-pocketbase", "migrating-from-pocketbase", "slonbase-vs-supabase", "slonbase-vs-firebase", "slonbase-vs-appwrite", "slonbase-vs-postgrest", "benchmarks"] },
  { title: "About", folded: true, pages: ["about", "features", "demo", "design", "security", "security-review", "stability", "changelog", "licensing", "privacy"] },
];
const SHORT = {
  sdks: "Overview",
  "sdks/javascript": "JavaScript",
  "sdks/python": "Python",
  about: "About",
  features: "Features",
  demo: "Live demo",
  licensing: "License",
  privacy: "Privacy",
  quickstart: "Quickstart",
  "web-app": "Web app guide",
  "realtime-api": "Realtime API guide",
  "slonbase-and-pocketbase": "slonbase and PocketBase",
  "slonbase-vs-supabase": "slonbase vs Supabase",
  "slonbase-vs-firebase": "slonbase vs Firebase",
  "slonbase-vs-appwrite": "slonbase vs Appwrite",
  "slonbase-vs-postgrest": "slonbase vs PostgREST",
  benchmarks: "Benchmarks",
  installation: "Installation",
  configuration: "Configuration",
  dashboard: "The dashboard",
  deployment: "Production",
  scaling: "Scaling",
  platforms: "Hosting platforms",
  cli: "Command line",
  api: "Overview",
  "api/records": "Records",
  "api/filtering": "Filters and rules",
  "api/auth": "Sign-in",
  "api/files": "Files",
  "api/realtime": "Realtime",
  "api/collections": "Collections",
  "api/fields": "Fields and indexes",
  "api/data": "Places, vectors, time",
  "api/operations": "Operations API",
  extending: "JavaScript hooks",
  rust: "Rust library",
  automations: "Automations",
  migrations: "Migrations",
  projects: "Projects",
  "migrating-from-pocketbase": "Migrating from PocketBase",
  design: "Design",
  security: "Threat model",
  "security-review": "Security review",
  stability: "Stability",
  changelog: "Changelog",
};
const BLURB = {
  sdks: "slonbase's client libraries for JavaScript and Python: what each has, and the other clients that work.",
  "sdks/javascript": "Install and use the slonbase JavaScript SDK: sign-in, records, files, realtime, errors and TypeScript types.",
  "sdks/python": "Install and use the slonbase Python SDK: sign-in, records, files, realtime and errors, blocking or with asyncio.",
  about: "What slonbase is, who it is for, what it is not, and who builds it.",
  licensing: "slonbase is licensed under Apache 2.0: what you can do, the trademark policy, the contributor agreement and what stays free.",
  privacy: "What slonbase collects (nothing) and how this website counts visits, with consent.",
  features: "Everything it does: data and API, auth, realtime, files, dashboard, projects, scale and operations.",
  demo: "Try the slonbase dashboard in your browser, with the demo sign-in, what you can do there and what the demo switches off.",
  "web-app": "Build a task app with slonbase's JavaScript SDK: sign-up, API rules, protected files and live updates, in three files.",
  quickstart: "From a bare Linux server to a working backend with an API, sign-in and realtime in five minutes.",
  "realtime-api": "Make a PostgreSQL table, get a REST API for it, and see every change live in the browser, also when it is made in SQL.",
  "slonbase-and-pocketbase": "Like PocketBase, but want PostgreSQL instead of SQLite? What slonbase and PocketBase share, how they differ and how to move an app.",
  "slonbase-vs-supabase": "slonbase and self-hosted Supabase side by side: what you run, memory, projects, access rules, sign-in and realtime, and which to choose.",
  "slonbase-vs-firebase": "An open-source, self-hosted Firebase alternative on PostgreSQL: how slonbase and Firebase differ in data, rules, cost and offline use.",
  "slonbase-vs-appwrite": "slonbase and self-hosted Appwrite side by side: what you run, the database, permissions, functions and projects, and which to choose.",
  "slonbase-vs-postgrest": "A whole backend platform against a lean REST layer, with measured differences.",
  benchmarks: "Throughput, latency and footprint against PocketBase and PostgREST, with the method and caveats.",
  installation: "Install slonbase on Linux with one command, or with Docker, .deb and .rpm packages, a binary, or the experimental macOS and Windows builds.",
  dashboard: "A guide to the admin dashboard: each page, the command palette, the SQL console, settings, roles and API keys.",
  configuration: "Every slonbase server option, environment variable and application setting: database, storage, backups, mail, logs, rate limits and security.",
  deployment: "Run slonbase in production: TLS and reverse proxies, several instances behind a load balancer, PostgreSQL tuning, backups and monitoring.",
  scaling: "Run several slonbase instances and projects: five tested layouts with diagrams, the PostgreSQL connection budget, PgBouncer, upgrades and limits.",
  platforms: "Deploy slonbase on Render, Railway, Fly.io, Coolify and Dokploy, step by step, with a PostgreSQL database for each.",
  cli: "Every command and option of the slonbase binary, with what to pass on a package install.",
  api: "The slonbase REST and realtime API: collections, records, sign-in, filters and rules, files, batch requests and realtime subscriptions.",
  "api/records": "The records API: list and search, view, create, update, delete, upsert, batch, aggregates and history, with examples in JavaScript, Python and curl.",
  "api/filtering": "The filter and API rule language: operators, fields, dates, functions, sorting, expanding relations and choosing fields.",
  "api/auth": "Register and sign in users with a password, OAuth2 or a one-time password, keep them signed in, verify emails, reset passwords and revoke sessions.",
  "api/files": "Upload files with records, show them with URLs and thumbnails, and protect them with file tokens.",
  "api/realtime": "Subscribe to records as they are created, updated and deleted, send your own messages, and keep a list up to date.",
  "api/collections": "Create, change, import and delete collections through the API, with the field types and API rules.",
  "api/fields": "How each field type is stored, auth and view collections, generated fields, constraints, indexes and full-text search.",
  "api/data": "Places and shapes, vector search, time series with TimescaleDB, materialized views and bulk import.",
  "api/operations": "Settings, roles and API keys, scheduled jobs, automations, email templates, the SQL console, health and projects through the API.",
  extending: "Extend slonbase with JavaScript hooks, routes and cron jobs, and a query builder, with no build step.",
  rust: "Embed slonbase in your own Rust program: native hooks, routes and cron jobs, and the records API of the library.",
  automations: "Automations that run on a schedule or when a record changes: find records, check conditions, send email templates and signed webhooks, call your functions.",
  migrations: "Manage schema changes as code with slonbase migrations in JavaScript, each in a transaction, applied on start with automigrate.",
  projects: "Run several isolated backends from one slonbase installation, each with its own users, collections, settings and PostgreSQL database.",
  "migrating-from-pocketbase": "Move a PocketBase app to slonbase and PostgreSQL: import the data with password hashes, keep your hooks and SDKs, and what differs.",
  design: "How slonbase works inside, the decisions behind it and the roadmap: collections as tables, the filter compiler, realtime and scale-out.",
  security: "What slonbase protects and trusts, how authorization, tokens, rate limits and the SQL console are enforced and tested, and how to check a deployment.",
  "security-review": "The security reviews of slonbase's authentication and request handling, the findings, and the fixes that followed.",
  stability: "What stays compatible between slonbase releases: the API, configuration, your data, hooks and migrations, under Semantic Versioning.",
  changelog: "Every slonbase release and what changed in it, with upgrade notes for each version.",
};

// titles that say what the page is about, for search results
const SEO_TITLE = {
  sdks: "slonbase SDKs for JavaScript and Python",
  "sdks/javascript": "slonbase JavaScript and TypeScript SDK",
  "sdks/python": "slonbase Python SDK",
  about: "About slonbase: an open-source backend platform on PostgreSQL",
  licensing: "slonbase license: Apache 2.0, free to use, modify and host",
  privacy: "slonbase privacy: no telemetry, and analytics only with consent",
  features: "slonbase features: API, auth, realtime and files on PostgreSQL",
  demo: "slonbase live demo: try the dashboard in your browser",
  quickstart: "Quickstart: a self-hosted backend on PostgreSQL in five minutes",
  "realtime-api": "Build a REST and realtime API on PostgreSQL",
  "web-app": "Build a web app with sign-in, files and live updates",
  "api/records": "Records API: list, search, create and update · slonbase",
  "api/filtering": "Filters and access rules for the REST API · slonbase",
  "api/auth": "Authentication API: passwords, OAuth2, OTP, MFA · slonbase",
  "api/files": "File upload and storage API · slonbase",
  "api/realtime": "Realtime API: subscribe to PostgreSQL changes · slonbase",
  "api/collections": "Collections API: create and change tables · slonbase",
  "api/fields": "Field types, views and indexes on PostgreSQL · slonbase",
  "api/data": "Vector search, PostGIS and time series API · slonbase",
  "api/operations": "Operations API: settings, jobs, keys and logs · slonbase",
  "slonbase-and-pocketbase": "PocketBase alternative on PostgreSQL: slonbase compared",
  "slonbase-vs-supabase": "slonbase vs Supabase: self-hosted backends on PostgreSQL",
  "slonbase-vs-firebase": "slonbase vs Firebase: an open-source, self-hosted alternative",
  "slonbase-vs-appwrite": "slonbase vs Appwrite: self-hosted backends compared",
  "slonbase-vs-postgrest": "slonbase vs PostgREST: a backend platform or a REST layer",
  benchmarks: "slonbase benchmarks against PocketBase and PostgREST",
  "migrating-from-pocketbase": "Migrate from PocketBase to PostgreSQL with slonbase",
  installation: "Install slonbase on Linux, Docker, macOS or Windows",
  configuration: "slonbase configuration: options, variables and settings",
  dashboard: "The slonbase dashboard: a guide to the admin interface",
  deployment: "Run slonbase in production: TLS, proxies, scaling and backups",
  scaling: "Scale slonbase: several instances, PgBouncer and connections",
  platforms: "Deploy slonbase on Render, Railway, Fly.io, Coolify and Dokploy",
  cli: "Command line reference: every slonbase command and option",
  api: "slonbase API reference: REST, filters, auth, files and realtime",
  extending: "Extend slonbase with JavaScript hooks, routes and cron jobs",
  rust: "slonbase as a Rust library: native hooks, routes and cron jobs",
  automations: "slonbase automations: workflows, email and signed webhooks",
  migrations: "slonbase migrations: schema changes as code",
  stability: "slonbase stability promise and versioning",
  design: "How slonbase works: design notes and roadmap",
  security: "slonbase threat model and security hardening",
  "security-review": "slonbase security reviews and fixes",
  changelog: "slonbase changelog: every release",
  projects: "Many backends in one installation: slonbase projects",
};
const SITE = (process.env.SITE_URL || "https://slonbase.com").replace(/\/$/, "");
const lastModified = (file) => {
  try {
    const d = execFileSync("git", ["log", "-1", "--format=%cI", "--", file], { cwd: ROOT, stdio: ["ignore", "pipe", "ignore"] }).toString().trim();
    if (d) return d.slice(0, 10);
  } catch {}
  return new Date().toISOString().slice(0, 10);
};

const version = /^version = "([^"]+)"/m.exec(fs.readFileSync(path.join(ROOT, "Cargo.toml"), "utf8"))[1];
const order = SECTIONS.flatMap((s) => s.pages);
{
  // every guide in docs/ is listed above, with a short title and a description: a page missing
  // here would silently not be published (its links would leave the site for GitHub).
  // docs/plans/ holds release plans, which are read in the repository and not on the site
  const listed = new Set(order);
  const missing = fs.readdirSync(path.join(ROOT, "docs"), { recursive: true }).map((f) => f.split(path.sep).join("/")).filter((f) => f.endsWith(".md") && !f.startsWith("plans/")).map((f) => f.slice(0, -3)).filter((slug) => !listed.has(slug));
  const undescribed = order.filter((slug) => !SHORT[slug] || !BLURB[slug] || !SEO_TITLE[slug]);
  // search results cut longer ones short
  const long = order.filter((slug) => (SEO_TITLE[slug] || "").length > 65 || (BLURB[slug] || "").length > 160);
  if (missing.length || undescribed.length || long.length) {
    if (missing.length) console.error(`docs/ pages not listed in SECTIONS: ${missing.join(", ")}`);
    if (undescribed.length) console.error(`pages without a SHORT title, a BLURB or a SEO_TITLE: ${undescribed.join(", ")}`);
    if (long.length) console.error(`pages with a SEO_TITLE over 65 characters or a BLURB over 160: ${long.join(", ")}`);
    process.exit(1);
  }
}
const sectionOf = Object.fromEntries(SECTIONS.flatMap((s) => s.pages.map((p) => [p, s.title])));
const source = (slug) => (slug === "changelog" ? "CHANGELOG.md" : `docs/${slug}.md`);

// ------------------------------------------------------------------ helpers

const escape = (s) => String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
const strip = (html) => html.replace(/<[^>]+>/g, "").replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"').replace(/&#39;/g, "'");

// GitHub's heading ids, so links written for GitHub keep working
function slugger() {
  const seen = new Map();
  return (text) => {
    const base = text
      .toLowerCase()
      .trim()
      .replace(/[^\p{L}\p{N}\s_-]/gu, "")
      .replace(/\s/g, "-");
    const n = seen.get(base) || 0;
    seen.set(base, n + 1);
    return n ? `${base}-${n}` : base;
  };
}

// from a page back to /docs/: one step up for each part of its name
const up = (slug) => (slug ? "../".repeat(slug.split("/").length) : "");

// where a relative link of a guide leads: a page, an anchor, an asset or a file of the repository
function resolveLink(href, fromSlug) {
  const [file, hash] = href.split("#");
  const base = fromSlug === "changelog" ? ROOT : path.dirname(path.join(ROOT, source(fromSlug)));
  const target = path.relative(ROOT, path.resolve(base, file)).split(path.sep).join("/");
  const anchor = hash ? "#" + hash : "";
  if (target === "CHANGELOG.md") return { page: "changelog", anchor };
  const m = /^docs\/([\w\/-]+)\.md$/.exec(target);
  if (m && order.includes(m[1])) return { page: m[1], anchor };
  if (target.startsWith("docs/assets/")) return { asset: target.slice("docs/assets/".length) };
  const kind = fs.existsSync(path.join(ROOT, target)) && fs.statSync(path.join(ROOT, target)).isDirectory() ? "tree" : "blob";
  return { url: `${REPO}/${kind}/main/${target}${anchor}` };
}

// a link in a guide, as it should be on the site (pages live at /docs/<name>/)
function rewriteLink(href, fromSlug) {
  if (/^([a-z]+:|#|\/\/)/i.test(href)) return href;
  const to = resolveLink(href, fromSlug);
  if (to.page) return `${up(fromSlug)}${to.page}/${to.anchor}`;
  if (to.asset) return `${up(fromSlug)}../assets/${to.asset}`;
  return to.url;
}

// ------------------------------------------------------------------ code

const KEYWORDS = {
  js: "const let var function return if else for while of in new await async try catch throw class extends import export from default true false null undefined this typeof",
  py: "and as assert async await break class continue def del elif else except finally for from global if import in is lambda not or pass raise return try while with yield True False None",
  rust: "fn let mut pub use mod struct enum impl trait for in if else match return async await move where self Self crate true false Some None Ok Err",
  sql: "select from where insert into values update set delete create table index unique on and or not null primary key references default alter drop as join left order by limit returning begin commit",
  sh: "sudo cd export echo if then fi for do done in",
  toml: "true false",
  json: "true false null",
  nginx: "server listen location proxy_pass proxy_set_header proxy_http_version proxy_buffering proxy_read_timeout return",
};
const ALIASES = { javascript: "js", ts: "js", python: "py", bash: "sh", shell: "sh", console: "sh", zsh: "sh" };

// a small tokenizer: comments, strings, numbers, keywords, keys and curl's words, enough to make
// examples readable
function highlight(code, lang) {
  lang = ALIASES[lang] || lang;
  const words = new Set((KEYWORDS[lang] || "").split(" ").filter(Boolean));
  const comment = { js: /\/\/[^\n]*|\/\*[\s\S]*?\*\//y, rust: /\/\/[^\n]*/y, py: /#[^\n]*/y, sql: /--[^\n]*/y, sh: /#[^\n]*/y, toml: /#[^\n]*/y, nginx: /#[^\n]*/y }[lang];
  if (!comment && !words.size) return escape(code);
  const string = /"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'|`(?:[^`\\]|\\.)*`/y;
  const number = /\b\d[\d_.]*\b/y;
  const word = /[A-Za-z_$][\w$]*/y;
  let html = "";
  let i = 0;
  const at = (re) => {
    re.lastIndex = i;
    const m = re.exec(code);
    return m && m.index === i ? m[0] : null;
  };
  // what follows a key, and what a shell command line adds
  const colon = /\s*:(?![:/])/y;
  const url = /https?:\/\/[^\s'"\\]+/y;
  const option = /--?[A-Za-z][\w-]*/y;
  const variable = /\$\{?[A-Za-z_]\w*\}?/y;
  const verb = /(?:GET|POST|PATCH|PUT|DELETE)\b/y;
  const isKey = (end) => {
    colon.lastIndex = end;
    // `a ? b : c` has a space before the colon; a key doesn't
    return (lang === "js" || lang === "json") && code[end] === ":" && colon.test(code);
  };
  const starts = () => i === 0 || /\s/.test(code[i - 1]);
  while (i < code.length) {
    let t;
    if (comment && (lang !== "sh" || i === 0 || /\s/.test(code[i - 1])) && (t = at(comment))) html += `<span class="c">${escape(t)}</span>`;
    else if ((t = at(string))) html += `<span class="${isKey(i + t.length) ? "p" : "s"}">${escape(t)}</span>`;
    else if (lang === "sh" && (t = at(url))) html += `<span class="u">${escape(t)}</span>`;
    else if (lang === "sh" && (t = at(variable))) html += `<span class="v">${escape(t)}</span>`;
    else if (lang === "sh" && starts() && (t = at(option))) html += `<span class="o">${escape(t)}</span>`;
    else if (lang === "sh" && /-X\s+$/.test(code.slice(0, i)) && (t = at(verb))) html += `<span class="m ${t.toLowerCase()}">${t}</span>`;
    else if ((t = at(number))) html += `<span class="n">${t}</span>`;
    else if ((t = at(word))) {
      const kw = words.has(lang === "sql" ? t.toLowerCase() : t);
      const call = !kw && code[i + t.length] === "(";
      html += kw ? `<span class="k">${t}</span>` : call ? `<span class="f">${t}</span>` : isKey(i + t.length) ? `<span class="p">${t}</span>` : t;
    } else {
      t = code[i];
      html += escape(t);
    }
    i += t.length;
  }
  return html;
}

// ------------------------------------------------------------------ rendering

// a picture's size, so that the page keeps its place while it loads ("" when it isn't known)
function sizeOf(file) {
  if (!fs.existsSync(file)) return "";
  if (file.endsWith(".png")) {
    const head = fs.readFileSync(file).subarray(0, 24);
    return ` width="${head.readUInt32BE(16)}" height="${head.readUInt32BE(20)}"`;
  }
  const svg = file.endsWith(".svg") && /<svg[^>]*?\swidth="(\d+)" height="(\d+)"/.exec(fs.readFileSync(file, "utf8"));
  return svg ? ` width="${svg[1]}" height="${svg[2]}"` : "";
}

// A picture named `…-light.ext` with a `…-dark.ext` beside it is shown in the theme's own version
// (a WebP copy is served where there is one); it opens full size, as diagrams are small on a phone.
function themedImage(href, slug, alt, title) {
  const attrs = `alt="${escape(alt)}"${title ? ` title="${escape(title)}"` : ""} loading="lazy"`;
  const found = /^(.*)-light\.(svg|png)$/.exec(href);
  const file = (url) => path.join(ROOT, path.dirname(source(slug)), url);
  if (!found || !fs.existsSync(file(`${found[1]}-dark.${found[2]}`))) return `<img src="${escape(rewriteLink(href, slug))}" ${attrs}${sizeOf(file(href))}>`;
  return ["light", "dark"]
    .map((theme) => {
      const full = `${found[1]}-${theme}.${found[2]}`;
      const webp = `${found[1]}-${theme}.webp`;
      const shown = found[2] === "png" && fs.existsSync(file(webp)) ? webp : full;
      return `<a class="figure only-${theme}" href="${escape(rewriteLink(full, slug))}"><img src="${escape(rewriteLink(shown, slug))}" ${attrs}${sizeOf(file(full))}></a>`;
    })
    .join("");
}

// the code bar's name for a block: a response by its status, else its label
const STATUS = { 200: "OK", 204: "No Content", 400: "Bad Request", 401: "Unauthorized", 403: "Forbidden", 404: "Not Found", 429: "Too Many Requests" };

// the tab of a code block among `<!-- tabs -->`: what follows the language, else its name
const LABELS = { js: "JavaScript", ts: "TypeScript", py: "Python", sh: "curl", json: "JSON", sql: "SQL", rust: "Rust", dart: "Dart" };

function render(slug, md = fs.readFileSync(path.join(ROOT, source(slug)), "utf8")) {
  let open = 0;
  let labels = []; // of the code blocks of the group that is open
  const slug_ = slugger();
  const toc = [];
  const sections = []; // for search: [heading, id, text]
  let title = SHORT[slug];
  let titleId = "";
  const marked = new Marked({ gfm: true });
  marked.use({
    renderer: {
      heading({ tokens, depth }) {
        const html = this.parser.parseInline(tokens);
        const text = strip(html);
        if (depth === 1 && !toc.length && title === SHORT[slug]) {
          title = text;
          titleId = slug_(text);
          return "";
        }
        const id = slug_(text);
        // an endpoint (`### GET /api/health`): its method stands out
        const endpoint = /^(GET|POST|PATCH|PUT|DELETE) (\/\S*)$/.exec(text);
        // the changelog's outline is its releases; elsewhere, sections and subsections
        if (depth === 2 || (depth === 3 && slug !== "changelog" && !endpoint)) toc.push({ depth, id, text });
        sections.push({ heading: text, id, text: "" });
        const shown = endpoint
          ? `<span class="method ${endpoint[1].toLowerCase()}">${endpoint[1]}</span> <code>${escape(endpoint[2]).replace(/(?<!&lt;)([/{])/g, "<wbr>$1")}</code>`
          : html;
        return `<h${depth} id="${id}"><a class="anchor" href="#${id}" aria-label="Link to this section">#</a>${shown}</h${depth}>\n`;
      },
      // the code blocks between these comments are shown as tabs (GitHub shows one after another)
      html({ text }) {
        const marker = text.trim();
        if (marker === "<!-- tabs -->") {
          open++;
          labels = [];
          return '<div class="tabs">\n';
        }
        if (marker === "<!-- /tabs -->") {
          open--;
          const repeated = labels.find((l, i) => labels.indexOf(l) !== i);
          if (repeated) throw new Error(`${slug}: two tabs are labelled "${repeated}"`);
          return "</div>\n";
        }
        return text;
      },
      link({ href, title: t, tokens }) {
        const url = rewriteLink(href, slug);
        const ext = /^https?:/.test(url) && !url.startsWith(REPO + "/") ? ' rel="noopener"' : "";
        return `<a href="${escape(url)}"${t ? ` title="${escape(t)}"` : ""}${ext}>${this.parser.parseInline(tokens)}</a>`;
      },
      image({ href, title: t, text }) {
        return themedImage(href, slug, text, t);
      },
      codespan({ text }) {
        // long identifiers wrap at their punctuation, not mid-word
        return `<code>${escape(text).replace(/([,/{(.](?!$))/g, "$1<wbr>")}</code>`;
      },
      code({ text, lang }) {
        const [l, ...rest] = (lang || "").split(/\s+/);
        const label = rest.join(" ") || LABELS[l] || LABELS[ALIASES[l]] || l || "Text";
        if (open) labels.push(label);
        const status = /^[1-5]\d\d$/.test(label) ? label : "";
        // ("curl" is the name of a tab; a block that runs something else is a shell command)
        const other = !rest.length && label === "curl" && !/^\s*curl\b/m.test(text);
        const name = status ? `Response ${status} ${STATUS[status] || ""}`.trim() : other ? "Shell" : label;
        const kind = `data-lang="${escape(ALIASES[l] || l || "text")}"${status ? ` data-status="${status[0]}"` : ""}`;
        return `<div class="code" ${kind} data-label="${escape(label)}"><div class="code-bar"><span class="lang">${escape(name)}</span><button class="copy" type="button" aria-label="Copy">Copy</button></div><pre><code class="lang-${escape(l)}">${highlight(text, l)}</code></pre></div>\n`;
      },
      table(token) {
        // the default rendering, wrapped so wide tables scroll on their own
        const head = token.header.map((c) => `<th${c.align ? ` style="text-align:${c.align}"` : ""}>${this.parser.parseInline(c.tokens)}</th>`).join("");
        const rows = token.rows
          .map((r) => "<tr>" + r.map((c) => `<td${c.align ? ` style="text-align:${c.align}"` : ""}>${this.parser.parseInline(c.tokens)}</td>`).join("") + "</tr>")
          .join("\n");
        return `<div class="table"><table><thead><tr>${head}</tr></thead><tbody>${rows}</tbody></table></div>\n`;
      },
    },
  });
  if (slug === "changelog") {
    // the intro and link references aren't useful on the site
    md = md.replace(/^\[[^\]]+\]: http.*$/gm, "").replace(/^## \[([^\]]+)\]/gm, "## $1");
  }
  let body = marked.parse(md);
  if (open) throw new Error(`${slug}: <!-- tabs --> and <!-- /tabs --> don't pair up`);
  // search text: what follows each heading, up to the next
  const parts = body.split(/<h[1-6] id="/);
  const intro = strip(parts[0]).replace(/\s+/g, " ").trim();
  parts.slice(1).forEach((p, i) => {
    if (sections[i]) sections[i].text = strip(p.slice(p.indexOf(">") + 1)).replace(/\s+/g, " ").trim().slice(0, 600);
  });
  return { title, titleId, body, toc, sections, intro };
}

// ------------------------------------------------------------------ the page

const ICON = {
  search: '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><circle cx="11" cy="11" r="6.5"/><path d="m20 20-4.2-4.2"/></svg>',
  menu: '<svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><path d="M4 7h16M4 12h16M4 17h16"/></svg>',
  theme: '<svg viewBox="0 0 24 24" width="17" height="17" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20 14.5A8 8 0 1 1 9.5 4a6.5 6.5 0 0 0 10.5 10.5Z"/></svg>',
  github: '<svg viewBox="0 0 24 24" width="17" height="17" fill="currentColor"><path d="M12 2a10 10 0 0 0-3.16 19.49c.5.09.68-.22.68-.48v-1.7c-2.78.6-3.37-1.34-3.37-1.34-.45-1.16-1.11-1.47-1.11-1.47-.91-.62.07-.6.07-.6 1 .07 1.53 1.03 1.53 1.03.9 1.52 2.34 1.08 2.91.83.09-.65.35-1.09.63-1.34-2.22-.25-4.55-1.11-4.55-4.94 0-1.09.39-1.98 1.03-2.68-.1-.25-.45-1.27.1-2.64 0 0 .84-.27 2.75 1.02a9.6 9.6 0 0 1 5 0c1.91-1.29 2.75-1.02 2.75-1.02.55 1.37.2 2.39.1 2.64.64.7 1.03 1.59 1.03 2.68 0 3.84-2.34 4.69-4.57 4.93.36.31.68.92.68 1.85v2.75c0 .27.18.58.69.48A10 10 0 0 0 12 2Z"/></svg>',
  arrow: '<svg viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4.5 12h15M14 6.5l5.5 5.5-5.5 5.5"/></svg>',
  back: '<svg viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M19.5 12h-15M10 6.5 4.5 12l5.5 5.5"/></svg>',
};

// The website's navigation and footer, taken from the project page itself, so that the
// documentation is one more page of the same site. Its links are rewritten to work from `prefix`
// (the path to the documentation's root).
const LANDING = fs.readFileSync(path.join(ROOT, "site/index.html"), "utf8");
const landing = (re) => {
  const found = re.exec(LANDING);
  if (!found) throw new Error(`site/index.html has no ${re}`);
  return found[1];
};
const SITE_LINKS = landing(/<nav aria-label="Main" class="links" id="links">([\s\S]*?)<i class="ink"/);
const SITE_FOOTER = landing(/<footer>([\s\S]*?)<\/footer>/);

function fromSite(html, prefix) {
  return html
    .replace(/\n\s*<a [^>]*data-analytics-settings[^>]*>[^<]*<\/a>/, "") // the project page's own control
    .replace(/ id="[^"]*"/g, "")
    .replace(/(href|src)="(?![a-z]+:)([^"]*)"/gi, (_, attr, url) => {
      const docs = /^docs\/(.*)$/.exec(url);
      const to = docs ? `${prefix}${docs[1]}` || "./" : `${prefix}../${url.replace(/^#$/, "")}`;
      return `${attr}="${to}"${docs && !docs[1] ? ' aria-current="true"' : ""}`;
    });
}

function page({ slug, title, description, content, prefix, toc, seoTitle }) {
  const url = `${SITE}/docs/${slug ? slug + "/" : ""}`;
  const docTitle = seoTitle || `${title} · slonbase docs`;
  const ld = [
    { "@context": "https://schema.org", "@type": "BreadcrumbList", itemListElement: [
      { "@type": "ListItem", position: 1, name: "slonbase", item: SITE + "/" },
      { "@type": "ListItem", position: 2, name: "Docs", item: SITE + "/docs/" },
      ...(slug ? [{ "@type": "ListItem", position: 3, name: SHORT[slug], item: url }] : []),
    ] },
    ...(slug ? [{ "@context": "https://schema.org", "@type": "TechArticle", headline: title, description, url, inLanguage: "en",
      dateModified: lastModified(source(slug)),
      author: { "@type": "Person", name: "Ayesh Rodrigo", url: "https://ayesh.dev/" },
      publisher: { "@type": "Organization", name: "slonbase", url: SITE + "/", logo: { "@type": "ImageObject", url: SITE + "/assets/logo.svg" } },
      mainEntityOfPage: url }] : []),
  ];
  const nav = SECTIONS.map(
    (s) => `<details class="nav-group"${!s.folded || s.pages.includes(slug) ? " open" : ""}><summary class="nav-title">${escape(s.title)}</summary>${s.pages
      .map((p) => `<a href="${prefix}${p}/"${p === slug ? ' class="on" aria-current="page"' : ""}>${escape(SHORT[p])}</a>`)
      .join("")}</details>`
  ).join("");
  const outline = toc && toc.length
    ? `<aside class="outline" aria-label="On this page"><div class="nav-title">On this page</div>${toc
        .map((t) => `<a href="#${t.id}" class="d${t.depth}">${escape(t.text)}</a>`)
        .join("")}</aside>`
    : "";
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${escape(docTitle)}</title>
<meta name="description" content="${escape(description)}">
<link rel="canonical" href="${url}">
${slug ? `<link rel="alternate" type="text/markdown" href="${SITE}/docs/${slug}.md">\n` : ""}<meta name="theme-color" content="#eff2f5" media="(prefers-color-scheme: light)">
<meta name="theme-color" content="#0b0f14" media="(prefers-color-scheme: dark)">
<meta property="og:type" content="${slug ? "article" : "website"}">
<meta property="og:site_name" content="slonbase">
<meta property="og:title" content="${escape(docTitle)}">
<meta property="og:description" content="${escape(description)}">
<meta property="og:url" content="${url}">
<meta property="og:image" content="${SITE}/assets/social-preview.png">
<meta name="twitter:card" content="summary_large_image">
<script type="application/ld+json">${JSON.stringify(ld).replace(/</g, "\\u003c")}</script>
<link rel="icon" href="${prefix}../assets/logo.svg" type="image/svg+xml">
<link rel="preload" href="${prefix}fonts/ibm-plex-sans-latin.woff2" as="font" type="font/woff2" crossorigin>
<link rel="stylesheet" href="${prefix}docs.css">
<script>
  try { var t = localStorage.getItem("theme"); } catch (e) {}
  document.documentElement.dataset.theme = t || (matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light");
</script>
</head>
<body data-prefix="${prefix}">
<a class="skip" href="#content">Skip to the guide</a>
<header class="top">
  <div class="wrap">
    <button class="icon-btn menu-btn" aria-label="Menu">${ICON.menu}</button>
    <a class="brand" href="${prefix}../"><img src="${prefix}../assets/logo.svg" alt="" width="26" height="26"><span>slon<b>base</b></span></a>
    <nav class="links" aria-label="Website">${fromSite(SITE_LINKS, prefix)}</nav>
    <span class="spacer"></span>
    <button class="search-btn" aria-label="Search the docs">${ICON.search}<span>Search docs</span><kbd>/</kbd></button>
    <button class="icon-btn" id="theme" aria-label="Dark theme" aria-pressed="false">${ICON.theme}</button>
    <a class="icon-btn" href="${REPO}" aria-label="slonbase on GitHub">${ICON.github}</a>
    <a class="install" href="${prefix}../#install">Install</a>
  </div>
</header>
<div class="layout">
  <nav class="sidebar" id="sidebar" aria-label="Guides">
    <div class="docs-head"><a href="${prefix || "./"}">Documentation</a><a class="version" href="${prefix}changelog/">v${escape(version)}</a></div>
    <div class="site-links">${fromSite(SITE_LINKS, prefix)}</div>
    ${nav}
  </nav>
  <main class="content" id="content">${content}</main>
  ${outline}
</div>
<footer>${fromSite(SITE_FOOTER, prefix)}</footer>
<div class="search" hidden>
  <div class="search-box" role="dialog" aria-label="Search the docs">
    <div class="search-input">${ICON.search}<input placeholder="Search the docs" aria-label="Search the docs" autocomplete="off" spellcheck="false"><kbd>esc</kbd></div>
    <div class="search-results"></div>
  </div>
</div>
<script src="${prefix}docs.js" defer></script>
<script src="/analytics.js" defer></script>
</body>
</html>
`;
}

// ------------------------------------------------------------------ self-test

// node scripts/build-docs.mjs --test: what the pages don't all use yet
if (testing) {
  const { default: assert } = await import("node:assert/strict");
  assert.equal(up(""), "");
  assert.equal(up("quickstart"), "../");
  assert.equal(up("api/records"), "../../");
  assert.equal(rewriteLink("api.md#files", "quickstart"), "../api/#files");
  assert.equal(rewriteLink("assets/logo.svg", "quickstart"), "../../assets/logo.svg");
  order.push("api/records"); // a page in a folder
  assert.equal(rewriteLink("api/records.md", "quickstart"), "../api/records/");
  assert.equal(rewriteLink("../quickstart.md", "api/records"), "../../quickstart/");
  assert.equal(rewriteLink("../../README.md", "api/records"), `${REPO}/blob/main/README.md`);
  assert.equal(absoluteLink("records.md#list", "api/records"), `${SITE}/docs/api/records.md#list`);
  SHORT["api/records"] = "Records";

  const tabs = render("api/records", "<!-- tabs -->\n\n```js\n1\n```\n\n```sh\n2\n```\n\n```json 200\n{}\n```\n\n<!-- /tabs -->\n").body;
  const python = render("api/records", "<!-- tabs -->\n\n```js\n1\n```\n\n```py\nif x is None:  # why\n```\n\n<!-- /tabs -->\n").body;
  assert.match(python, /data-label="Python"/);
  assert.match(python, /<span class="k">None<\/span>[\s\S]*<span class="c"># why<\/span>/);
  assert.match(tabs, /^<div class="tabs">[\s\S]*data-label="JavaScript"[\s\S]*data-label="curl"[\s\S]*data-label="200"[\s\S]*<\/div>\n$/);
  assert.throws(() => render("api/records", "<!-- tabs -->\n\ntext\n"), /pair up/);
  assert.doesNotMatch(render("api/records", "```html\n<!-- tabs -->\n```\n").body, /class="tabs"/);

  assert.match(render("api/records", "```ts\n1\n```\n").body, /data-label="TypeScript"/);
  // the committed diagrams are what their script draws
  for (const [file, svg] of diagrams()) assert.equal(fs.readFileSync(file, "utf8"), svg, `${file}: run node scripts/docs/diagrams.mjs`);
  // a picture with a dark version is shown in the theme's own
  const figure = render("quickstart", "![The records](assets/screenshots/records-light.png)\n").body;
  assert.match(figure, /class="figure only-light" href="\.\.\/\.\.\/assets\/screenshots\/records-light\.png"><img src="[^"]*records-light\.webp"/);
  assert.match(figure, /class="figure only-dark"[^>]*><img src="[^"]*records-dark\.webp"[^>]* width="\d+" height="\d+">/);
  // the website's bar and footer, with links that work from a page of the documentation
  const chrome = fromSite('<a href="#faq">FAQ</a><a href="docs/">Docs</a><a id="x" href="docs/api/">API</a><img src="assets/logo.svg"><a href="https://ayesh.dev/">A</a>', "../");
  assert.equal(chrome, '<a href="../../#faq">FAQ</a><a href="../" aria-current="true">Docs</a><a href="../api/">API</a><img src="../../assets/logo.svg"><a href="https://ayesh.dev/">A</a>');
  assert.match(fromSite(SITE_FOOTER, ""), /class="foot"/);
  assert.doesNotMatch(fromSite(SITE_FOOTER, ""), /data-analytics-settings/);
  // a code bar names its language, or a response and its status
  const answer = render("api/records", "```json 400\n{\"id\": \"a\", \"ok\": true}\n```\n").body;
  assert.match(render("api/records", "```sh\nsudo ls\n```\n").body, /<span class="lang">Shell<\/span>/);
  assert.match(render("api/records", "```sh\ncurl x\n```\n").body, /<span class="lang">curl<\/span>/);
  assert.match(answer, /data-status="4"[\s\S]*<span class="lang">Response 400 Bad Request<\/span>/);
  assert.match(answer, /<span class="p">&quot;id&quot;<\/span>: <span class="s">&quot;a&quot;<\/span>[\s\S]*<span class="k">true<\/span>/);
  assert.equal(highlight("{ sort: a ? b : c }", "js"), '{ <span class="p">sort</span>: a ? b : c }');
  assert.equal(
    highlight("curl -X DELETE http://x/api?a=1 -H $TOKEN", "sh"),
    'curl <span class="o">-X</span> <span class="m delete">DELETE</span> <span class="u">http://x/api?a=1</span> <span class="o">-H</span> <span class="v">$TOKEN</span>',
  );
  assert.throws(() => render("api/records", "<!-- tabs -->\n\n```sh\n1\n```\n\n```bash\n2\n```\n\n<!-- /tabs -->\n"), /two tabs are labelled "curl"/);
  const placeholder = render("api/records", "### GET `/api/files/<id>`\n").body;
  assert.match(placeholder, /&lt;id&gt;<\/code>/);
  const endpoint = render("api/records", "### GET /api/collections/{collection}/records\n");
  assert.match(endpoint.body, /<h3 id="get-apicollectionscollectionrecords">.*<span class="method get">GET<\/span> <code>/);
  assert.deepEqual(endpoint.toc, []); // (the outline lists operations, not their paths)
  assert.doesNotMatch(render("api/records", "### Get the records\n").body, /class="method/);

  // every route of the server, with each of its methods, has an endpoint heading in the reference
  const read = (file) => fs.readFileSync(new URL(`../${file}`, import.meta.url), "utf8");
  const code = ["src/server.rs", "src/metrics.rs"].map((f) => read(f).split("#[cfg(test)]")[0]).join("");
  const norm = (s) => s.replace(/\{[^}]*\}/g, "{}");
  const reference = fs.readdirSync(new URL("../docs/api/", import.meta.url)).map((f) => read(`docs/api/${f}`)).join("");
  const documented = new Set([...reference.matchAll(/^### (GET|POST|PATCH|PUT|DELETE) (\/\S+)/gm)].map((m) => `${m[1]} ${norm(m[2])}`));
  const missing = [];
  // (from each `.route(` to the next one: its path, then the methods its handlers are given to)
  for (const chunk of code.split(/\.route\(\s*(?=")/).slice(1)) {
    const route = /^"([^"]+)"/.exec(chunk)[1];
    if (/^\/(_|p)\//.test(route)) continue; // the dashboard, and projects under a path
    const methods = new Set([...chunk.split(/\n\s*\.(?:merge|fallback|layer\(axum)/)[0].matchAll(/(?<![\w.]|::)(get|post|put|patch|delete)\(|\.(get|post|put|patch|delete)\(|routing::(get|post|put|patch|delete)\(/g)].map((m) => (m[1] || m[2] || m[3]).toUpperCase()));
    // (a fixed path that is also a record of the collection or project of that name keeps the
    // other methods of `.../{name}` there; "/" only redirects to the dashboard)
    if (route === "/") continue;
    const named = { "/api/collections/import": ["PUT"], "/api/projects/overview": ["GET"] }[route];
    for (const method of named || methods) if (!documented.has(`${method} ${norm(route)}`)) missing.push(`${method} ${route}`);
    if (!methods.size) missing.push(`(no method found) ${route}`);
  }
  assert.ok(documented.size > 100 && code.split(".route(").length > 80, "the route check found too few routes or endpoints");
  assert.deepEqual(missing, [], "routes the API reference has no endpoint for");
  console.log("build-docs: ok");
  process.exit(0);
}

// ------------------------------------------------------------------ build

fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });
const index = [];
const rendered = Object.fromEntries(order.map((slug) => [slug, render(slug)]));

order.forEach((slug, i) => {
  const r = rendered[slug];
  const prev = order[i - 1];
  const next = order[i + 1];
  const pager = `<nav class="pager">${prev ? `<a class="prev" href="${up(slug)}${prev}/"><span>${ICON.back} Previous</span><b>${escape(SHORT[prev])}</b></a>` : "<span></span>"}${
    next ? `<a class="next" href="${up(slug)}${next}/"><span>Next ${ICON.arrow}</span><b>${escape(SHORT[next])}</b></a>` : ""
  }</nav>`;
  const content = `<article class="doc">
  <div class="eyebrow">${escape(sectionOf[slug])}</div>
  <h1 id="${r.titleId}">${escape(r.title)}</h1>
  ${r.body}
  <div class="doc-foot"><a href="${REPO}/edit/main/${source(slug)}">Edit this page on GitHub</a></div>
  ${pager}
</article>`;
  const dir = path.join(out, slug);
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, "index.html"), page({ slug, title: r.title, description: BLURB[slug], content, prefix: up(slug), toc: r.toc, seoTitle: SEO_TITLE[slug] }));
  const g = sectionOf[slug];
  index.push({ g, t: r.title, u: `${slug}/`, h: "", x: r.intro.slice(0, 400), s: SHORT[slug] });
  for (const s of r.sections) index.push({ g, t: r.title, u: `${slug}/#${s.id}`, h: s.heading, x: s.text, s: SHORT[slug] });
});

// the start page: every guide, by section
const cards = SECTIONS.map(
  (s) => `<section class="home-section"><h2>${escape(s.title)}</h2><div class="cards">${s.pages
    .map((p) => `<a class="card" href="${p}/"><b>${escape(SHORT[p])}</b><span>${escape(BLURB[p])}</span>${ICON.arrow}</a>`)
    .join("")}</div></section>`
).join("");
// the newest release and its opening sentence, from the changelog (a section may open with a
// summary paragraph, bold or not; without one, the banner still names the version)
const changelog = fs.readFileSync(path.join(ROOT, "CHANGELOG.md"), "utf8");
const newest = /^## \[(\d+\.\d+\.\d+)\][^\n]*\n+([\s\S]*?)(?=^## \[|^\[[^\]]+\]: |(?![\s\S]))/m.exec(changelog);
let lead = "";
if (newest) {
  const first = newest[2].trim().split(/\n\s*\n/)[0] || "";
  if (first && !/^(#|- |\* |\|)/.test(first)) {
    lead = first
      .replace(/\s+/g, " ")
      .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
      .replace(/[*`_]/g, "");
    const bold = /^\*\*([^*]+)\*\*/.exec(first.replace(/\s+/g, " "));
    lead = bold ? bold[1] : lead.split(/(?<=[.:!?])\s/)[0];
    lead = lead.replace(/[.:]$/, "");
  }
}
const whatsNew = newest
  ? `<a class="whats-new" href="changelog/"><b>New in ${escape(newest[1])}</b><span>${escape(lead || "See what changed in this release")}</span>${ICON.arrow}</a>`
  : "";
const home = `<div class="home">
  <div class="eyebrow">Documentation · v${escape(version)}</div>
  <h1>Build on slonbase</h1>
  <p class="lede">Everything about running slonbase and building on it: install it, define collections, call the API from any client, extend it with JavaScript hooks, and run it in production.</p>
  <div class="quick">
    <a class="btn primary" href="quickstart/">Quickstart ${ICON.arrow}</a>
    <a class="btn" href="installation/">Install slonbase</a>
    <a class="btn" href="api/">Read the API</a>
  </div>
  ${whatsNew}
  ${cards}
</div>`;
fs.writeFileSync(path.join(out, "index.html"), page({ slug: "", title: "Documentation", description: "The slonbase documentation: install it, define collections, call the API, extend it with hooks and run it in production.", content: home, prefix: "", toc: null, seoTitle: "slonbase documentation: install, build, extend and run" }));

// ------------------------------------------------------------------ for search engines and assistants

// every guide as Markdown next to its page (/docs/api.md), with its links made absolute: assistants
// read Markdown far better than styled HTML
function absoluteLink(href, fromSlug) {
  if (/^([a-z]+:|#|\/\/)/i.test(href)) return href;
  const to = resolveLink(href, fromSlug);
  if (to.page) return `${SITE}/docs/${to.page}.md${to.anchor}`;
  if (to.asset) return `${SITE}/assets/${to.asset}`;
  return to.url;
}
const markdown = {};
for (const slug of order) {
  const md = fs.readFileSync(path.join(ROOT, source(slug)), "utf8").replace(/(\]\()([^)\s]+)(\))/g, (_, a, href, c) => a + absoluteLink(href, slug) + c);
  markdown[slug] = md;
  fs.mkdirSync(path.dirname(path.join(out, `${slug}.md`)), { recursive: true });
  fs.writeFileSync(path.join(out, `${slug}.md`), md);
}

// the site's root files, when the docs are built into <site>/docs
if (path.basename(out) === "docs") {
  const root = path.dirname(out);
  const urls = [
    [`${SITE}/`, lastModified("site/index.html")],
    [`${SITE}/docs/`, lastModified("scripts/build-docs.mjs")],
    ...order.map((slug) => [`${SITE}/docs/${slug}/`, lastModified(source(slug))]),
    [`${SITE}/packages/`, lastModified("scripts/build-repo.sh")],
  ];
  fs.writeFileSync(
    path.join(root, "sitemap.xml"),
    `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n${urls
      .map(([loc, mod]) => `  <url><loc>${escape(loc)}</loc><lastmod>${mod}</lastmod></url>`)
      .join("\n")}\n</urlset>\n`
  );

  const SUMMARY =
    "slonbase is an open-source backend platform on PostgreSQL: one Rust binary with a REST and realtime API, authentication with roles, file storage, JavaScript hooks and an admin dashboard that manages many projects. It is self-hosted, Apache-2.0-licensed, scales across several instances on one database, has its own SDKs for JavaScript (github.com/slonbase/js-sdk) and Python (github.com/slonbase/python-sdk) and works with the PocketBase SDKs. It is an independent project (not a fork of PocketBase) built and maintained by Ayesh Rodrigo.";
  const optional = new Set(["design", "security-review", "changelog"]);
  const line = (slug) => `- [${SHORT[slug]}](${SITE}/docs/${slug}.md): ${BLURB[slug]}`;
  const groups = SECTIONS.map((g) => ({ title: g.title, pages: g.pages.filter((p) => !optional.has(p)) })).filter((g) => g.pages.length);
  const llms = `# slonbase

> ${SUMMARY}

Key facts: license Apache-2.0; written in Rust; needs PostgreSQL 15 or newer; Linux x86_64 and aarch64 (static binaries, .deb and .rpm packages, a Docker image), with experimental archives for macOS (Apple silicon) and Windows (x64); install with \`curl -fsSL ${SITE}/install.sh | sudo sh\`; current version ${version}. Website: ${SITE}/ . Source: ${REPO} .

${groups.map((g) => `## ${g.title}\n\n${g.pages.map(line).join("\n")}`).join("\n\n")}

## Optional

${[...optional].map(line).join("\n")}
- [Benchmark method and raw results](https://github.com/ayeshrodz/slonbase/tree/main/bench): scripts and the runs behind the numbers
- [Source code](${REPO}): the repository, issues and releases
`;
  fs.writeFileSync(path.join(root, "llms.txt"), llms);
  const full = order.filter((slug) => !optional.has(slug))
    .map((slug) => `<!-- ${SITE}/docs/${slug}/ -->\n${markdown[slug]}`)
    .join("\n\n---\n\n");
  fs.writeFileSync(path.join(root, "llms-full.txt"), `# slonbase documentation\n\n> ${SUMMARY}\n\nThis file is the guides of ${SITE}/docs/ as one document (the design notes, the security review and the changelog are left out: see ${SITE}/llms.txt).\n\n---\n\n${full}\n`);
}

fs.writeFileSync(path.join(out, "search.json"), JSON.stringify(index));
for (const f of ["docs.css", "docs.js"]) fs.copyFileSync(path.join(ROOT, "scripts/docs", f), path.join(out, f));
fs.mkdirSync(path.join(out, "fonts"), { recursive: true });
for (const f of ["ibm-plex-sans-latin.woff2", "ibm-plex-sans-latin-ext.woff2", "jetbrains-mono-latin.woff2", "jetbrains-mono-latin-ext.woff2", "LICENSE-ibm-plex-OFL.txt", "LICENSE-jetbrains-mono-OFL.txt"]) {
  fs.copyFileSync(path.join(ROOT, "ui/app/fonts", f), path.join(out, "fonts", f));
}
// every link between pages, and every #anchor, has to lead somewhere
const broken = [];
const pages = ["index.html", ...order.map((p) => `${p}/index.html`)];
const html = Object.fromEntries(pages.map((p) => [p, fs.readFileSync(path.join(out, p), "utf8")]));
for (const p of pages) {
  for (const [, href] of html[p].matchAll(/href="([^"]+)"/g)) {
    if (/^([a-z]+:|\/\/)/i.test(href)) continue;
    const [file, anchor] = href.split("#");
    const target = path.posix.normalize(path.posix.join(path.posix.dirname(p), file || ""));
    if (target.startsWith("..")) continue; // the project page and its assets
    const page = /\.(css|js|json|svg|woff2|png)$/.test(target) ? target : path.posix.join(target, "index.html").replace(/^\.\//, "");
    if (!fs.existsSync(path.join(out, page))) broken.push(`${p}: ${href} (no such page)`);
    else if (anchor && html[page] && !html[page].includes(`id="${anchor}"`)) broken.push(`${p}: ${href} (no such heading)`);
  }
}
if (broken.length) {
  console.error("broken links:\n  " + broken.join("\n  "));
  process.exit(1);
}
console.log(`built ${order.length} pages and ${index.length} search entries into ${path.relative(process.cwd(), out) || "."}`);
