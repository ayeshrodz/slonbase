// The overview: counts, recent traffic and the collections at a glance.
import { html, useState, useEffect, useStore, navigate, useLoader } from "../lib/core.js";
import { api, qs, enc, session, BASE } from "../lib/api.js";
import { app, retryCollections } from "../lib/state.js";
import { Icon } from "../lib/icons.js";
import { Button, CollectionGlyph, CopyButton, CountUp, Skeleton, LoadFailed } from "../lib/ui.js";
import { plural, relativeTime } from "../lib/format.js";

// the errors that need looking at, as the Health page counts them: a request the server failed
// (5xx), or an error outside requests (a hook, a job, an email); a 401 or 403 is the caller's
const ERRORS = "level >= 8 && (data.type != 'request' || data.status >= 500)";

function greeting() {
  const h = new Date().getHours();
  return h < 5 ? "Working late" : h < 12 ? "Good morning" : h < 18 ? "Good afternoon" : "Good evening";
}

export function Overview() {
  const collections = useStore(app, (s) => s.collections);
  const loaded = useStore(app, (s) => s.collectionsLoaded);
  const unloaded = useStore(app, (s) => !s.collectionsLoaded && s.collectionsError);
  // the records of every collection, counted in one request
  const counted = useLoader(() => api.get("/api/collections/meta/counts"), [collections.length]);
  const counts = counted.data?.counts || {};
  const estimated = counted.data?.estimated || [];
  const [backups, setBackups] = useState(null);
  const loading = useLoader(() => api.get("/api/system/status"), []);
  const status = loading.data ?? null;
  const [filter, setFilter] = useState("");
  // request logging off: the request figures would be zeros that mean nothing
  const logsOff = !!status && status.logging && status.logging.enabled === false;

  // the request figures come with the status (the Health page's too), so both agree
  useEffect(() => {
    api.get("/api/backups").then(setBackups).catch(() => setBackups([]));
  }, []);

  const user = collections.filter((c) => !c.system);
  const totalRecords = Object.entries(counts)
    .filter(([id]) => user.some((c) => c.id === id))
    .reduce((sum, [, n]) => sum + (n || 0), 0);
  const someEstimated = user.some((c) => estimated.includes(c.id));
  const hourly = buildHours(status ? status.logs.requestsPerHour : []);
  const requests = status ? status.logs.requests24h : 0;
  const max = Math.max(1, ...hourly.map((h) => h.total));
  const errors = status ? status.logs.errors24h : null;
  const partial = status && status.logging ? status.logging.partial : "";
  const countsLoaded = Object.keys(counts).length > 0 || (loaded && !user.length);
  const lastBackup = backups && backups.length ? backups.slice().sort((a, b) => (a.modified < b.modified ? 1 : -1))[0] : null;
  const name = (session.record && session.record.email || "").split("@")[0];

  const issues = status ? status.checks.filter((c) => c.status === "warn" || c.status === "error").length : null;
  const largest = Math.max(1, ...user.map((c) => counts[c.id] || 0));
  const apiUrl = location.origin + BASE + "/api/";
  const today = new Date().toLocaleDateString(undefined, { weekday: "long", month: "long", day: "numeric" });

  return html`<div class="page overview enter">
    <section class="hero card">
      <div class="hero-text">
        <div class="eyebrow"><span class=${"dot " + (issues || loading.error ? "warn" : "live")}></span> ${loading.error ? "Status not loaded" : issues ? plural(issues, "thing") + " to look at" : "All systems running"} · ${today}</div>
        <h1>Overview</h1>
        <p class="muted">${greeting()}${name ? `, ${name}` : ""}. Point the SDK or any HTTP client at:</p>
        <div class="endpoint"><span class="endpoint-method">REST</span><span class="endpoint-url">${apiUrl}</span><${CopyButton} text=${apiUrl} label="Copy the API URL" /></div>
        <div class="row wrap hero-actions">
          <${Button} icon="plus" variant="primary" onClick=${() => navigate("/data?new=1")}>New collection</${Button}>
          <${Button} icon="terminal" onClick=${() => navigate("/sql")}>SQL console</${Button}>
          <${Button} icon="archive" variant="ghost" onClick=${() => navigate("/settings/backups")}>Backups</${Button}>
        </div>
      </div>
      <div class="hero-chart">
        <div class="row hero-chart-head">
          <div>
            <div class="small muted" title="Requests to the API that the server answered. The dashboard's own calls, its files and successful health checks are not counted.">Requests, last 24 hours</div>
            <div class="hero-total">${loading.error ? html`<span class="muted">—</span>` : status === null ? html`<${Skeleton} width="80px" height=${30} />` : logsOff ? html`<span class="muted">Not logged</span>` : html`<${CountUp} value=${requests} />`}</div>
          </div>
          <span class="spacer"></span>
          <a class="small" href=${logsOff ? "#/settings/logs" : "#/logs"}>${logsOff ? "Turn on logging" : "Open logs"} <${Icon} name="arrowRight" size=${13} /></a>
        </div>
        ${loading.error
          ? html`<${LoadFailed} error=${loading.error} onRetry=${loading.reload} />`
          : status === null
          ? html`<${Skeleton} height=${150} />`
          : logsOff
          ? html`<div class="muted small" style="padding:48px 0;text-align:center">Request logging is off, so traffic isn't counted. Keep logs for at least a day in Settings → Logs to see requests here.</div>`
          : html`<${AreaChart} hours=${hourly} max=${max} total=${requests} />`}
        ${!logsOff && partial && html`<div class="tiny faint" style="margin-top:6px">Counts what is logged: ${partial}. <a href="#/settings/logs">Settings → Logs</a></div>`}
      </div>
    </section>

    <div class="metrics">
      ${[
        { label: "Collections", value: unloaded ? "—" : loaded ? user.length : undefined, raw: !!unloaded, icon: "data", to: "/data", color: "var(--tone-1)" },
        { label: someEstimated ? "Records (approx.)" : "Records", value: unloaded || counted.error ? "—" : countsLoaded ? totalRecords : undefined, raw: !!(unloaded || counted.error), icon: "table", to: "/data", color: "var(--tone-2)" },
        { label: "Errors (24h)", value: loading.error ? "—" : errors ?? undefined, raw: !!loading.error, icon: "warning", to: "/logs?filter=" + encodeURIComponent(ERRORS), color: errors ? "var(--danger)" : "var(--tone-3)" },
        { label: "Database round trip", value: loading.error ? "—" : status ? status.database.latencyMs : undefined, suffix: loading.error ? "" : " ms", icon: "server", to: "/health", color: "var(--tone-4)", raw: true },
      ].map(
        (s, i) => html`<a class="card metric" href=${"#" + s.to} style=${{ "--i": i, "--c": s.color }}>
          <span class="metric-icon"><${Icon} name=${s.icon} size=${17} /></span>
          <span class="metric-label">${s.label}</span>
          <span class="metric-value">${s.value === undefined ? html`<${Skeleton} width="60px" height=${26} />` : s.raw ? s.value + (s.suffix || "") : html`<${CountUp} value=${s.value} />`}</span>
        </a>`
      )}
    </div>

    <div class="overview-grid">
      <section class="card">
        <div class="card-head">
          <h3 class="grow">Collections</h3>
          <span class="muted small">${loaded ? plural(user.length, "collection") : ""}</span>
          <a class="small" href="#/diagram">Diagram <${Icon} name="arrowRight" size=${13} /></a>
        </div>
        ${unloaded
          ? html`<${LoadFailed} error=${unloaded} onRetry=${retryCollections} />`
          : !loaded
          ? html`<div class="card-body stack">${[0, 1, 2].map(() => html`<${Skeleton} height=${34} />`)}</div>`
          : user.length === 0
          ? html`<div class="empty">
              <div class="empty-art"><${Icon} name="data" size=${28} /></div>
              <h3>No collections yet</h3>
              <p class="small">Collections hold your records. Create one to define its fields and API rules.</p>
              <${Button} variant="primary" icon="plus" onClick=${() => navigate("/data?new=1")}>Create a collection</${Button}>
            </div>`
          : html`${user.length > 10 &&
            html`<div class="coll-filter"><input class="input" value=${filter} onInput=${(e) => setFilter(e.target.value)} placeholder="Filter collections" aria-label="Filter collections" /></div>`}
            ${counted.error && html`<${LoadFailed} error=${counted.error} onRetry=${counted.reload} />`}
            <div class="coll-rows" tabindex="0" role="region" aria-label="Collections">
              ${user
                .filter((c) => !filter.trim() || c.name.toLowerCase().includes(filter.trim().toLowerCase()))
                .sort((a, b) => (counts[b.id] || 0) - (counts[a.id] || 0))
                .map(
                  (c, i) => html`<a class="coll-row" href=${"#/data/" + enc(c.name)} style=${{ "--i": i }}>
                    <${CollectionGlyph} collection=${c} size=${32} />
                    <div class="coll-row-name">
                      <div class="ellipsis">${c.name}</div>
                      <div class="tiny muted">${c.type === "auth" ? "Auth" : c.type === "view" ? "View" : "Base"} · ${plural(c.fields.length, "field")}</div>
                    </div>
                    <div class="coll-row-bar" aria-hidden="true"><span style=${{ width: Math.max(2, ((counts[c.id] || 0) / largest) * 100) + "%" }}></span></div>
                    <div class="coll-row-count" title=${estimated.includes(c.id) ? "A large table: counted from PostgreSQL's estimate" : undefined}>${counts[c.id] == null ? "…" : (estimated.includes(c.id) ? "~" : "") + (counts[c.id] || 0).toLocaleString()}</div>
                    <${Icon} name="chevronRight" size=${16} class="faint" />
                  </a>`
                )}
            </div>`}
      </section>

      <section class="card">
        <div class="card-head">
          <h3 class="grow">Health</h3>
          <a class="small" href="#/health">Details <${Icon} name="arrowRight" size=${13} /></a>
        </div>
        <div class="checklist">
          <${Check} ok=${true} title="API and database" detail=${status ? status.database.latencyMs + " ms round trip" : "answering"} />
          <${Check}
            ok=${issues === 0}
            title="Checks"
            detail=${loading.error ? "not loaded" : issues === null ? "…" : issues ? plural(issues, "thing") + " to look at" : "all good"}
            href="#/health"
          />
          <${Check}
            ok=${!!lastBackup}
            title="Last backup"
            detail=${backups === null ? "…" : lastBackup ? relativeTime(lastBackup.modified) : "none yet"}
            href="#/settings/backups"
          />
          <${Check} ok=${!errors} danger=${!!errors} title="Errors, last 24 hours" detail=${loading.error ? "not loaded" : errors ?? "…"} href=${"#/logs?filter=" + encodeURIComponent(ERRORS)} />
        </div>
      </section>
    </div>
  </div>`;
}

function Check({ ok, danger, title, detail, href }) {
  const body = html`<span class=${"check-dot " + (ok ? "ok" : danger ? "danger" : "warn")}>
      <${Icon} name=${ok ? "check" : "warning"} size=${13} />
    </span>
    <span class="grow">${title}</span>
    <span class="muted small">${detail}</span>`;
  return href ? html`<a class="check-row" href=${href}>${body}</a>` : html`<div class="check-row">${body}</div>`;
}

// Requests per hour as a smooth area, with the hour under the pointer.
function AreaChart({ hours, max, total }) {
  const [hover, setHover] = useState(null);
  const W = 600;
  const H = 150;
  const step = W / (hours.length - 1);
  const pts = hours.map((h, i) => [i * step, H - 6 - (h.total / max) * (H - 22)]);
  // a Catmull-Rom curve through the points, as cubic Béziers
  let line = `M${pts[0][0]},${pts[0][1]}`;
  for (let i = 0; i < pts.length - 1; i++) {
    const [p0, p1, p2, p3] = [pts[i - 1] || pts[i], pts[i], pts[i + 1], pts[i + 2] || pts[i + 1]];
    const c1 = [p1[0] + (p2[0] - p0[0]) / 6, Math.min(H - 6, p1[1] + (p2[1] - p0[1]) / 6)];
    const c2 = [p2[0] - (p3[0] - p1[0]) / 6, Math.min(H - 6, p2[1] - (p3[1] - p1[1]) / 6)];
    line += ` C${c1[0]},${c1[1]} ${c2[0]},${c2[1]} ${p2[0]},${p2[1]}`;
  }
  const area = `${line} L${W},${H} L0,${H} Z`;
  const h = hover === null ? null : hours[hover];
  return html`<div class="area-chart" role="img" aria-label=${`${total} requests in the last 24 hours`} onPointerLeave=${() => setHover(null)}>
    <svg viewBox=${`0 0 ${W} ${H}`} preserveAspectRatio="none">
      <defs>
        <linearGradient id="area-fill" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="var(--accent)" stop-opacity="0.28" />
          <stop offset="100%" stop-color="var(--accent)" stop-opacity="0" />
        </linearGradient>
      </defs>
      <path d=${area} fill="url(#area-fill)" />
      <path d=${line} fill="none" stroke="var(--accent)" stroke-width="2" vector-effect="non-scaling-stroke" stroke-linejoin="round" />
    </svg>
    <div class="area-cols">
      ${hours.map((_, i) => html`<span onPointerEnter=${() => setHover(i)} class=${hover === i ? "on" : ""}></span>`)}
    </div>
    ${h &&
    html`<div class="area-tip" style=${{ left: `${(hover / (hours.length - 1)) * 100}%` }}>
      <b>${h.total.toLocaleString()}</b> <span class="muted">${h.label}</span>
    </div>`}
    <div class="row tiny faint area-axis"><span>24 h ago</span><span>12 h ago</span><span>now</span></div>
  </div>`;
}

// The 24 rolling hours the server counted, oldest first, the last one ending now: what each
// bar is called is how long ago it ended, so no time zone is involved.
function buildHours(perHour) {
  const now = Date.now();
  return Array.from({ length: 24 }, (_, i) => {
    const ago = 23 - i;
    const end = new Date(now - ago * 3600000);
    return {
      total: (perHour && perHour[i]) || 0,
      label: ago === 0 ? "the last hour" : `${ago + 1}–${ago} hours ago`,
      axis: end.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" }),
    };
  });
}
