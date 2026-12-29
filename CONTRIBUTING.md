# Contributing to slonbase

Thanks for your interest! Bug reports, fixes, documentation and compatibility reports are all
welcome.

## Your first contribution

- **Pick something:** issues labelled
  [`help wanted`](https://github.com/ayeshrodz/slonbase/issues?q=is%3Aissue+is%3Aopen+label%3A%22help+wanted%22)
  or [`good first issue`](https://github.com/ayeshrodz/slonbase/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22),
  or an item in the [roadmap](ROADMAP.md). Say in the issue that you're taking it, so nobody
  does it twice. For a larger change, describe your plan in the issue first.
- **You don't need the whole setup to start.** Documentation (`docs/`, `README.md`) needs no Rust
  at all. The dashboard (`ui/`) is plain ES modules with no JavaScript build step. For Rust code,
  `cargo build` and `cargo test` without a database run the unit tests; the database is only for
  the integration tests.
- **Not sure about something?** Open a draft pull request or ask in
  [Discussions](https://github.com/ayeshrodz/slonbase/discussions). If you can't run a check
  this page asks for (the PocketBase comparison, for example), say so in the pull request and the
  maintainer will help.

## What fits slonbase

slonbase is a PocketBase-compatible backend that needs only PostgreSQL beside it. How to start
depends on the change:

| Change | How to start |
|---|---|
| A small fix, documentation, a test | Open the pull request. If there is an issue for it, say there first that you're taking it. |
| A difference from PocketBase, or a bug you won't fix yourself | Open an issue. A failing test in [`compat/`](compat/) helps most. |
| New behaviour: a feature, an option, a change to the API or the hooks | Open an issue or a [discussion](https://github.com/ayeshrodz/slonbase/discussions) first, so the approach is agreed before you write code. |
| A separate tool: an SDK, an integration, a server or app that uses slonbase's API | Give it its own repository, and tell us about it in a discussion. If it fits, it may be moved to [github.com/slonbase](https://github.com/slonbase). |

A security problem is the exception to all of this: report it privately ([SECURITY.md](SECURITY.md))
before you write anything public, a pull request included.

Some changes are unlikely to be accepted, however well they are written: ones that break an app
using the PocketBase SDKs, ones that need another service to run slonbase, and ones that add a
build step to the dashboard. If you think one is worth it anyway, start a discussion.

## Reporting bugs

Open an issue with the slonbase version (`slonbase --version`), the PostgreSQL version, how you
run it, and the steps to reproduce. For a difference from PocketBase's behavior, say what
PocketBase does. A failing test in [`compat/`](compat/) is the best report there is.

Security problems go through [SECURITY.md](SECURITY.md), not public issues.

## Development setup

You need Rust 1.89 or newer and a C compiler (for the TLS and JavaScript engine crates),
and for most tests a PostgreSQL server where a role can create databases:

```sh
cargo build
cargo test                                   # unit tests; integration tests skip without a database
export SLONBASE_TEST_DATABASE_URL='postgres://postgres:postgres@127.0.0.1:5432/postgres?sslmode=disable'
cargo test                                   # everything: each test creates and drops its own database
```

The S3 tests also need an S3-compatible server (MinIO works):
`SLONBASE_TEST_S3_ENDPOINT=http://127.0.0.1:9000 SLONBASE_TEST_S3_ACCESS_KEY=... SLONBASE_TEST_S3_SECRET=... cargo test`.
The TimescaleDB tests need a server with it preloaded (the `timescale/timescaledb` image works),
named by `SLONBASE_TEST_TIMESCALEDB_DATABASE_URL`.

The SQL behind filters, sorts and schema changes is stored in `tests/fixtures/filter_sql/` and
`tests/fixtures/schema_sql/`, and unit tests compare it. After a change to it on purpose, or
after adding a case, run `UPDATE_FIXED_SQL=1 cargo test --lib` to write the results, and review
the difference.

The compatibility suite runs the official PocketBase SDK against a running server, and is
expected to pass against both slonbase and PocketBase:

```sh
(cd compat && npm ci)
cargo build && DATABASE_URL='postgres://...an empty database...' compat/run.sh slonbase
POCKETBASE_BIN=/path/to/pocketbase compat/run.sh pocketbase
```

The dashboard is plain ES modules in [`ui/`](ui/), embedded into the binary at build time, with no
build step. See [ui/README.md](ui/README.md).

## Pull requests

- Keep them focused: one change per pull request, with tests.
- Run what CI runs:

  ```sh
  cargo fmt --all --check
  cargo clippy --all-targets --locked -- -D warnings
  cargo test         # or: cargo nextest run && cargo test --doc  (cargo install cargo-nextest; about twice as fast)
  cargo audit        # known vulnerabilities in dependencies (cargo install cargo-audit)
  python3 scripts/check-structure.py           # layers, long functions and files (see below)
  node scripts/build-docs.mjs /tmp/docs        # when you change docs/: links and headings
  (cd ui/test && npm ci && npm run lint)       # when you change ui/app or src/js: see below
  DATABASE_URL='postgres://...' ui/test/run.sh  # when you change the dashboard (ui/); see the script
  ```

  Run in parallel, the tests open more connections than PostgreSQL's default allows: give the test
  server `max_connections = 400`, as CI does.

  CI also runs the compatibility suites in `compat/` against PocketBase, shellcheck on the
  shell scripts and the installer and upgrade tests; see `.github/workflows/ci.yml`. A change to
  documentation or the project page runs only the checks for those; a change to code runs the tests
  on PostgreSQL 15 and 18, and a release runs everything on all four (MAINTAINING.md, "How much
  CI runs").

- The API stays compatible with the PocketBase SDKs. When a change touches behavior the SDKs see,
  add a test to `compat/` for it, and run that test against PocketBase too.
- Update the docs (`docs/`, `README.md`) and add a line to `CHANGELOG.md` under
  "Unreleased" for user-visible changes.
- Write commit messages that say what changed and why.
- Use whatever tools help you, coding assistants included. You are the author of what you send:
  understand every line of it, test it yourself and answer review comments in your own words. A
  pull request whose author can't explain it may be closed.

Please follow the [code of conduct](CODE_OF_CONDUCT.md).

## Structure check

`scripts/check-structure.py` (Python 3, no packages) keeps three rules for the code in `src/`:

- A module uses only its own layer and the layers below it. The layers are listed, lowest first,
  in `LAYERS` in the script. A new top-level module goes into one of them.
- A function has at most 100 lines, not counting comments, blank lines and unit tests.
- A file has at most 1,200 lines, everything included.

Code that already breaks a rule is listed in `.github/structure-baseline`, and CI fails on
anything new. It also fails on a line that is no longer needed: when you fix one, delete it from
the file (the check names it), so the list only gets shorter. If you move or rename listed code,
`--write` makes the file again; look at the diff before you commit it. `--report` prints the
figures and everything over the limits.

## JavaScript check

`npm run lint` in `ui/test` runs [ESLint](https://eslint.org) on the dashboard (`ui/app`, without
`vendor`) and on the hooks runtime (`src/js/*.js`). It looks for mistakes, not style: undefined
and unused names, and Preact hooks that don't list what they depend on. Where a hook leaves a
dependency out on purpose, say why on an `eslint-disable-next-line` line.

The unused imports there already are listed in `ui/test/eslint-suppressions.json`
([#590](https://github.com/ayeshrodz/slonbase/issues/590)). Like the structure check's list, it
only gets shorter: when you remove one, run `npm run lint -- --prune-suppressions` and commit
the file.

## Signing off your commits

slonbase is licensed under the [Apache License 2.0](LICENSE), and contributions are accepted under
the same license (section 5 of the license). There is no contributor license agreement to sign:
you keep your copyright, and your work stays under Apache 2.0.

Instead, each commit carries a sign-off: a line saying you wrote the change or otherwise have the
right to submit it under the project's license, as the
[Developer Certificate of Origin](https://developercertificate.org) describes. `git commit -s`
adds it:

```text
Signed-off-by: Your Name <you@example.com>
```

Forgot it? Rebase your branch on slonbase's `main` with `--signoff`, which adds it to every
commit, then push with `--force-with-lease`:

```sh
git branch before-signoff
git fetch https://github.com/ayeshrodz/slonbase main
git rebase --signoff FETCH_HEAD
git diff before-signoff HEAD   # must print nothing before you push
git push --force-with-lease
```

(Use slonbase's `main`, not your fork's: a commit already on your fork's `main` isn't replayed
otherwise.) A rebase doesn't keep merge commits, so an edit that only a merge commit holds is
dropped: compare the result with `before-signoff` before you push. Any output means the rebase
dropped an edit. (Signing off changes only commit messages, so the comparison prints nothing
otherwise.)

A required check, `dco`, lists any commit of your pull request that has no sign-off, and a pull
request can't be merged until it passes. Some things to expect:

- **Your first pull request:** GitHub holds the checks of a first-time contributor until a
  maintainer approves the run, so `dco` and `CI passed` show as pending for a while. Nothing is
  wrong; a maintainer will approve them.
- **Merging:** pull requests are squash-merged, so the commit that lands on `main` carries the pull
  request's title. The sign-offs are checked on your pull request's commits, which GitHub keeps.
- **Maintainer and bot pull requests** skip the check.

See [license and contributing terms](docs/licensing.md).

## How decisions are made

slonbase has one maintainer, [Ayesh Rodrigo](https://github.com/ayeshrodz), who decides what goes
in, merges pull requests, publishes releases and handles security reports. One person having the
last word keeps the project consistent. It doesn't mean decisions are made out of sight:

- Features, bugs and design questions are discussed in public, in issues, discussions and pull
  requests. Security reports are the exception ([SECURITY.md](SECURITY.md)).
- Anyone may argue for or against a change. What counts is the argument: what users need,
  compatibility with PocketBase and what it costs to keep working.
- A "no" comes with its reason, and can be raised again when something has changed.
- If you have heard nothing on your issue or pull request for a week, comment again.

### From contributor to co-maintainer

There are no forms and no fixed numbers, and nobody has to go further than they want to: a single
pull request is welcome.

1. **Contributor.** A pull request, a good bug report or an answer to someone's question.
2. **Reviewer.** After several good changes in one area, such as the dashboard, the documentation
   or filters, you may be asked to review pull requests there and to help sort new issues.
3. **Co-maintainer.** A reviewer whose judgement the project has come to rely on may be invited to
   merge changes in their areas.

Releases, security reports and the final say stay with the maintainer. You can step back at any
time.

## Releases and maintaining

Releases, the package signing key, GitHub Pages and the domain are the maintainer's to run: see
[MAINTAINING.md](MAINTAINING.md). A pull request never needs any of it.
