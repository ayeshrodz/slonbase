// Runs the examples of the API reference (docs/api/*.md) against a running server:
//
//   node run.mjs <server URL> [page.md ...]
//
// The `js`, `py` and `sh` blocks between `<!-- tabs -->` comments run in the order of the page, one
// language after the other, each on the data of seed.mjs made anew. A JavaScript block without an
// import, and a Python block that does not import `Slonbase`, gets a client `sb` signed in as the
// user; `$TOKEN` in a shell block is that user's token. Python blocks run with $PYTHON (or python3),
// which needs requirements.txt. A page with `<!-- as: superuser -->` signs in as the superuser
// instead. `<!-- no-run: why -->` before a tab group leaves it out, and is printed.
import fs from "node:fs";
import path from "node:path";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { fileURLToPath } from "node:url";
import { seed, signIn, SUPERUSER, USER } from "./seed.mjs";

const run = promisify(execFile);
const here = path.dirname(fileURLToPath(import.meta.url));
const docs = path.resolve(here, "../../../docs/api");
const [base, ...only] = process.argv.slice(2);
if (!base) {
  console.error("usage: node run.mjs <server URL> [page.md ...]");
  process.exit(2);
}
const pages = (only.length ? only : fs.readdirSync(docs).filter((f) => f.endsWith(".md")).sort());
const work = fs.mkdtempSync(path.join(here, ".run-"));
// (Python runs in `work`, so a relative path to it is read from where the runner was started)
const python = process.env.PYTHON?.includes("/") ? path.resolve(process.env.PYTHON) : process.env.PYTHON || "python3";
let failed = 0;
let ran = 0;
// (a file the examples upload)
fs.writeFileSync(path.join(work, "cover.png"), "not really a picture");

for (const page of pages) {
  const text = fs.readFileSync(path.join(docs, page), "utf8");
  const superuser = text.includes("<!-- as: superuser -->");
  const [collection, who] = superuser ? ["_superusers", SUPERUSER] : ["users", USER];
  const groups = [...text.matchAll(/(<!-- no-run: ([^>]*?) -->\s*)?<!-- tabs -->([\s\S]*?)<!-- \/tabs -->/g)];
  // a page with tabs and no block to run means the markers or fence languages no longer match
  if (text.includes("<!-- tabs -->") && !groups.some(([, , , group]) => /^```(js|py|sh)\b/m.test(group))) {
    failed++;
    console.error(`FAILED: ${page}: it has tabs, but no js, py or sh block the runner knows`);
  }
  // one pass for each language, on fresh data: a page's two forms of a write do the same one
  for (const language of ["js", "py", "sh"]) {
    await seed(base);
    const token = await signIn(base, collection, who);
    const blocks = groups.flatMap(([, , why, group]) => [...group.matchAll(/^```(js|py|sh)\b[^\n]*\n([\s\S]*?)^```/gm)].map(([, lang, code]) => ({ lang, code, why })));
    for (const { lang, code, why } of blocks.filter((b) => b.lang === language)) {
      if (why) {
        console.log(`not run: ${page}: ${why}`);
        continue;
      }
      ran++;
      // (an example's second server, as where collections move to, is this one too)
      const source = code.replaceAll("http://localhost:8090", base).replaceAll("https://new.example.com", base);
      try {
        if (lang === "js") {
          const file = path.join(work, `${ran}.mjs`);
          const preamble = source.includes('from "slonbase"')
            ? ""
            : `import Slonbase from "slonbase";\nconst sb = new Slonbase(${JSON.stringify(base)});\nawait sb.collection(${JSON.stringify(collection)}).authWithPassword(${JSON.stringify(who.email)}, ${JSON.stringify(who.password)});\n`;
          fs.writeFileSync(file, `${preamble}${source}\nprocess.exit(0);\n`);
          await run("node", [file], { timeout: 30000 });
        } else if (lang === "py") {
          const file = path.join(work, `${ran}.py`);
          const preamble = /^from slonbase import .*\bSlonbase\b/m.test(source)
            ? ""
            : `from slonbase import Slonbase\nsb = Slonbase(${JSON.stringify(base)})\nsb.collection(${JSON.stringify(collection)}).auth_with_password(${JSON.stringify(who.email)}, ${JSON.stringify(who.password)})\n`;
          fs.writeFileSync(file, `${preamble}${source}`);
          await run(python, [file], { timeout: 30000, cwd: work });
        } else {
          // (an answer of 400 and above fails the block)
          const script = `set -euo pipefail\ncurl() { command curl --fail-with-body -sS "$@"; }\n${source}`;
          await run("bash", ["-c", script], { timeout: 30000, cwd: work, env: { ...process.env, TOKEN: token } });
        }
      } catch (err) {
        failed++;
        console.error(`FAILED: ${page}\n${code}\n${(err.stdout || "") + (err.stderr || err.message)}`.slice(0, 2000));
      }
    }
  }
}
fs.rmSync(work, { recursive: true, force: true });
console.log(`${ran} examples run, ${failed} failed`);
if (!ran) console.error("FAILED: no example was run");
process.exit(failed || !ran ? 1 : 0);
