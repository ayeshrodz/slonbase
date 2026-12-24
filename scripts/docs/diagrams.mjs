#!/usr/bin/env node
// The guides' diagrams: each drawn once, written for the light and the dark theme as
// docs/assets/diagrams/<name>-light.svg and <name>-dark.svg. The documentation site shows the one
// that matches its theme.
//
//   node scripts/docs/diagrams.mjs

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const OUT = path.join(path.dirname(fileURLToPath(import.meta.url)), "../../docs/assets/diagrams");

// pale fills, one hue for each kind of thing
const THEMES = {
  light: {
    paper: "#ffffff", ink: "#1f2328", muted: "#59636e", edge: "#8a94a0",
    client: ["#eaf2fb", "#7ea9d8"], server: ["#e6f3ec", "#6fae8b"], data: ["#f0ecfa", "#a58fd4"],
    warn: ["#fcf2df", "#d4a653"], stop: ["#fbe9e8", "#d98783"],
  },
  dark: {
    paper: "#121821", ink: "#eef2f7", muted: "#a7b0bc", edge: "#7b8794",
    client: ["#182a3d", "#5c8fc4"], server: ["#172f26", "#58a37c"], data: ["#272240", "#9880d0"],
    warn: ["#332a16", "#bd9342"], stop: ["#361f22", "#c5706d"],
  },
};

const esc = (s) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

/** A box: a title and up to a few lines under it. */
const box = (x, y, w, h, kind, title, ...lines) => (t) => {
  const [fill, stroke] = t[kind];
  const top = y + h / 2 - (lines.length * 18) / 2 + 5;
  return `<rect x="${x}" y="${y}" width="${w}" height="${h}" rx="10" fill="${fill}" stroke="${stroke}" stroke-width="1.4"/>`
    + `<text x="${x + w / 2}" y="${top}" text-anchor="middle" font-size="15" font-weight="600" fill="${t.ink}">${esc(title)}</text>`
    + lines.map((l, i) => `<text x="${x + w / 2}" y="${top + 19 * (i + 1)}" text-anchor="middle" font-size="12.5" fill="${t.muted}">${esc(l)}</text>`).join("");
};

/** An arrow along points, with a label at (lx, ly). */
const arrow = (points, label, lx, ly, anchor = "middle") => (t) =>
  `<polyline points="${points}" fill="none" stroke="${t.edge}" stroke-width="1.5" stroke-linejoin="round" marker-end="url(#head)"/>`
  + (label ? `<text x="${lx}" y="${ly}" text-anchor="${anchor}" font-size="12.5" fill="${t.ink}">${esc(label)}</text>` : "");

/** A numbered step of a conversation between two lanes. */
const step = (n, from, to, y, label, kind) => (t) => {
  const dir = to > from ? 1 : -1;
  const [fill, stroke] = t[kind];
  return `<line x1="${from + 6 * dir}" y1="${y}" x2="${to - 8 * dir}" y2="${y}" stroke="${t.edge}" stroke-width="1.5" marker-end="url(#head)"/>`
    + `<circle cx="${from + 20 * dir}" cy="${y - 14}" r="10" fill="${fill}" stroke="${stroke}" stroke-width="1.3"/>`
    + `<text x="${from + 20 * dir}" y="${y - 10}" text-anchor="middle" font-size="11.5" font-weight="700" fill="${t.ink}">${n}</text>`
    + `<text x="${(from + to) / 2 + 10 * dir}" y="${y - 9}" text-anchor="middle" font-size="12.5" fill="${t.ink}">${esc(label)}</text>`;
};
const lane = (x, top, bottom) => (t) =>
  `<line x1="${x}" y1="${top}" x2="${x}" y2="${bottom}" stroke="${t.edge}" stroke-width="1" stroke-dasharray="4 5" opacity="0.7"/>`;

const DIAGRAMS = {
  "how-it-works": {
    title: "Your app calls slonbase over HTTP; slonbase checks the API rules and keeps the data in PostgreSQL and the files on disk or S3",
    width: 680, height: 300,
    parts: [
      box(10, 100, 160, 90, "client", "Your app", "JavaScript, Python,", "curl, any HTTP"),
      box(260, 60, 180, 170, "server", "slonbase", "REST and realtime API", "sign-in", "API rules", "hooks, automations", "dashboard at /_/"),
      box(530, 55, 140, 80, "data", "PostgreSQL", "one table per", "collection"),
      box(530, 170, 140, 70, "data", "File storage", "disk or S3"),
      arrow("170,130 258,130", "requests", 215, 120),
      arrow("260,165 172,165", "answers", 215, 184),
      arrow("440,95 528,95", "SQL", 485, 85),
      arrow("440,205 528,205", "files", 485, 195),
    ],
  },
  "rules": {
    title: "A request passes the collection's API rule before it reaches any record",
    width: 680, height: 320,
    parts: [
      box(10, 25, 190, 70, "client", "A request", "from a guest or a user"),
      box(250, 25, 180, 70, "warn", "The rule for it", "list, view, create, ..."),
      arrow("200,60 248,60"),
      box(480, 10, 190, 52, "stop", "null", "superusers only: 403"),
      box(480, 72, 190, 52, "server", "\"\" (empty)", "anyone"),
      arrow("430,45 455,45 455,36 478,36"),
      arrow("430,75 455,75 455,98 478,98"),
      box(250, 150, 180, 62, "warn", "An expression", "tried on each record"),
      arrow("340,95 340,148"),
      box(20, 250, 200, 60, "server", "It holds", "the record is served"),
      box(460, 250, 210, 60, "stop", "It doesn't", "left out, 404 or 400"),
      arrow("250,181 120,181 120,248", "true", 180, 172),
      arrow("430,181 565,181 565,248", "false", 500, 172),
    ],
  },
  "sign-in": {
    title: "Signing in returns a token; the app sends it with each request, and the rules see who is asking",
    width: 680, height: 330,
    parts: [
      lane(110, 60, 320), lane(570, 60, 320),
      box(30, 10, 160, 46, "client", "Your app"),
      box(490, 10, 160, 46, "server", "slonbase"),
      step(1, 110, 570, 105, "email and password  →  auth-with-password", "client"),
      step(2, 570, 110, 160, "a token and the user's record", "server"),
      step(3, 110, 570, 225, "any request, with  Authorization: <token>", "client"),
      step(4, 570, 110, 285, "what the rules allow this user", "server"),
    ],
  },
  "realtime": {
    title: "A change, however it is made, is written to PostgreSQL, which tells every slonbase instance, and each sends it to the subscribers whose rules allow it",
    width: 680, height: 330,
    parts: [
      box(10, 20, 190, 56, "client", "The API or a hook"),
      box(10, 92, 190, 56, "client", "SQL, another program"),
      box(260, 45, 170, 80, "data", "PostgreSQL", "a trigger records", "the event"),
      arrow("200,48 230,48 230,70 258,70"),
      arrow("200,120 230,120 230,100 258,100"),
      box(260, 175, 170, 62, "server", "slonbase", "every instance"),
      arrow("345,125 345,173", "NOTIFY", 353, 154, "start"),
      box(490, 140, 180, 56, "client", "Subscriber", "rule allows: gets it"),
      box(490, 222, 180, 56, "stop", "Subscriber", "rule refuses: nothing"),
      arrow("430,195 460,195 460,168 488,168"),
      arrow("430,218 460,218 460,250 488,250"),
      box(170, 282, 350, 36, "warn", "Events missed while offline aren't sent again"),
    ],
  },
  "files": {
    title: "A file is uploaded with its record and served by address; a protected file needs a short-lived file token",
    width: 680, height: 280,
    parts: [
      box(10, 30, 160, 66, "client", "Upload", "multipart/form-data"),
      box(260, 30, 170, 66, "server", "slonbase", "checks size and type"),
      box(520, 30, 150, 66, "data", "Disk or S3", "the file"),
      arrow("170,63 258,63"),
      arrow("430,63 518,63"),
      box(10, 180, 160, 66, "client", "<img src=...>", "/api/files/..."),
      box(260, 180, 170, 66, "warn", "Protected field?", "needs ?token=..."),
      box(520, 180, 150, 66, "server", "The file", "or a thumbnail"),
      arrow("170,213 258,213"),
      arrow("430,213 518,213", "allowed", 475, 203),
    ],
  },
};

export function draw(name, theme) {
  const { title, width, height, parts } = DIAGRAMS[name];
  const t = THEMES[theme];
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${width} ${height}" width="${width}" height="${height}" role="img" aria-label="${esc(title)}" font-family="'IBM Plex Sans', system-ui, sans-serif">`
    + `<title>${esc(title)}</title>`
    + `<defs><marker id="head" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M0 0 10 5 0 10z" fill="${t.edge}"/></marker></defs>`
    + `<rect width="${width}" height="${height}" rx="12" fill="${t.paper}"/>`
    + parts.map((part) => part(t)).join("")
    + "</svg>\n";
}

/** Every file the script writes: [path, content]. */
export const files = () =>
  Object.keys(DIAGRAMS).flatMap((name) => Object.keys(THEMES).map((theme) => [path.join(OUT, `${name}-${theme}.svg`), draw(name, theme)]));

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  fs.mkdirSync(OUT, { recursive: true });
  for (const [file, svg] of files()) fs.writeFileSync(file, svg);
}
