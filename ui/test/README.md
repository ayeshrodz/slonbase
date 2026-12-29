# Dashboard checks

`npm run lint` checks the JavaScript without a server or a browser (see "JavaScript check" in
[CONTRIBUTING.md](../../CONTRIBUTING.md#javascript-check)).

`run.sh` starts a fresh slonbase, seeds a small fixed data set and runs `check.mjs` on the
dashboard's main screens (sign-in, overview, records, a record in the editor, schema, API rules,
settings), in light and dark:

- **Accessibility:** [axe-core](https://github.com/dequelabs/axe-core) with the WCAG 2 A and AA
  rules. A serious or critical violation (text contrast below 4.5:1, a control without a label,
  ...) fails the check.
- **Screenshots:** each screen is compared with `baselines/<screen>-<theme>.png`, both shrunk
  4x so text anti-aliasing (which differs between machines' fonts) averages out; more than 2% of
  the pixels differing (`UI_MAX_DIFF`) fails it, and the screenshot and a diff image go to `out/` (CI uploads
  them). Moving parts (animations, the live dot) are hidden; the overview is checked by axe only.

Then, once, it drives the shared overlays and hooks (`app/lib/ui.js`, `app/lib/core.js`) in the
page:

- **Components:** a confirmation over an open modal (its exit animation, its answer, Escape
  closing only the top one, the page's scroll lock), a copy button whose clipboard refuses, the
  title that labels each dialog, and `useClickOutside` running the latest handler.

Last, `flows.mjs` does what people do, with real key presses and, where it matters, a second
change made through the API while a page is open: typing into number and list inputs, saving a
page loaded before something else changed, and signing in as `_superusers` can be set up to (it
stands in for the mail server to read the codes). `edits.mjs` then holds requests back and
revokes sessions, to check that unsaved edits aren't lost, saved twice or saved over another
record's.

```sh
cd ui/test && npm ci && npx playwright install chromium
DATABASE_URL='postgres://...an empty database...' ./run.sh            # check
DATABASE_URL='postgres://...an empty database...' ./run.sh --update   # after a deliberate change
```

When a change to the dashboard is deliberate, update the baselines with `--update` and commit
them with the change (or take the screenshots CI uploaded, when it renders differently from
your machine).
