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
  node scripts/build-docs.mjs /tmp/docs        # when you change docs/: links and headings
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

Please follow the [code of conduct](CODE_OF_CONDUCT.md).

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

## Releases and maintaining

Releases, the package signing key, GitHub Pages and the domain are the maintainer's to run: see
[MAINTAINING.md](MAINTAINING.md). A pull request never needs any of it.
