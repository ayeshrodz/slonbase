// ESLint on the dashboard and the hooks runtime (eslint.config.js), with the unused imports of
// lint-unused.txt let through, each by its file and name. `npm run lint` runs it.
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { ESLint } from "eslint";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "../..");

const allowed = new Set(
  readFileSync(path.join(here, "lint-unused.txt"), "utf8")
    .split("\n")
    .filter((line) => line && !line.startsWith("#")),
);
const eslint = new ESLint({ cwd: root, overrideConfigFile: path.join(here, "eslint.config.js") });
const results = await eslint.lintFiles(["ui/app", "src/js"]);

const unused = new Set();
let problems = 0;
for (const result of results) {
  const file = path.relative(root, result.filePath).split(path.sep).join("/");
  for (const message of result.messages) {
    const name = message.ruleId === "no-unused-vars" && /^'([^']+)'/.exec(message.message)?.[1];
    const entry = `${file} ${name}`;
    // (once each: a second binding of an allowed name in the same file is a problem)
    if (name && allowed.has(entry) && !unused.has(entry)) {
      unused.add(entry);
      continue;
    }
    console.log(`${file}:${message.line}:${message.column}  ${message.message}  ${message.ruleId ?? ""}`);
    problems++;
  }
}
for (const entry of allowed) {
  if (!unused.has(entry)) {
    console.log(`ui/test/lint-unused.txt: "${entry}" is no longer needed: remove the line`);
    problems++;
  }
}
if (problems) {
  console.log(`\n${problems} problem(s)`);
  process.exit(1);
}
