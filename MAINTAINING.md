# Maintaining slonbase

For the maintainer. A contributor doesn't need anything on this page (see
[CONTRIBUTING.md](CONTRIBUTING.md)).

## How slonbase is developed

The maintainer develops slonbase by pair programming with AI agents, which help write, test and
review the code. The maintainer sets the direction, decides what is merged and is responsible for
all of it. Every change goes through the process below, however it was written.

## How changes reach `main`

Every change arrives by pull request and merges only when CI passes (squash merge, branch deleted
afterwards). `main` is protected by a ruleset:

- pull request required, with two checks and conversations resolved: `CI passed` (see "How much
  CI runs" below for why it is one check and not one per job) and `dco` (every commit signed off,
  see "Sign-offs (DCO)" below);
- no force pushes, no deletion, linear history;
- code owner review for the paths in `.github/CODEOWNERS` once there is a second maintainer
  (while the maintainer is the only one, the required number of approving reviews is 0, because
  nobody could approve their own pull request);
- CI runs on pull requests and on `main`, not on every branch push (a branch with an open pull
  request would otherwise run twice, and the cancelled duplicate counts as a failed required
  check, `CI passed` and `dco` alike). To test a branch without a pull request, such as a backport before its tag, run CI by
  hand: Actions, CI, Run workflow, on that branch;
- release tags (`v*`) can't be deleted or moved (creating them stays open, because the Release
  workflow creates the tag with the workflow token, which a ruleset can't exempt).

The checklist at the end of this page lists the steps for setting this up on GitHub.

### Sign-offs (DCO)

Contributions are accepted under Apache 2.0 with a sign-off on every commit (CONTRIBUTING.md,
"Signing off your commits"); there is no CLA. `.github/workflows/dco.yml` is the required check
`dco`: it reads the commit messages of a pull request through the API (it runs no code from the
pull request) and fails when a commit has no `Signed-off-by: Name <email>` line, or when the API
can't list every commit. Pull requests by the maintainer and by bots skip it, and a skipped job
passes a required check. Things to know:

- The check is on the pull request's commits, which GitHub keeps. The squash commit on `main`
  carries the pull request title only (see the checklist below), so `main` itself has no
  sign-off lines; the pull request is the record.
- A contributor's first workflow run waits for the maintainer's approval (Settings, Actions), and
  `dco` stays pending, which blocks the merge, until it is approved.
- A pull request that fails it is fixed by its author with the commands in CONTRIBUTING.md; don't
  merge one without a sign-off, and don't bypass the ruleset for it.

### How much CI runs

A change waits only for the checks that can fail because of it. Job `plan` in
`.github/workflows/ci.yml` reads the changed files (`scripts/ci-plan.sh`, which has its own
tests: `scripts/ci-plan.sh --test`) and picks one of three:

| Change | Runs | About |
|---|---|---|
| Only documentation, the project page, benchmarks, the other workflows or the root Markdown files | `lint` (shellcheck, actionlint, the docs build, the token and figure checks) and `site` | 3 minutes |
| Code: anything not listed above, including a file nobody classified | everything except `audit`, with the tests on PostgreSQL 15 and 18 | 5 minutes |
| A release (a version in `Cargo.toml` with no tag yet), the nightly run, a run started by hand, or a change to CI itself, `Cargo.toml`, `Cargo.lock`, `migrations/` | everything, on PostgreSQL 15, 16, 17 and 18, and `audit` | 6 minutes |

The tests run with `cargo nextest` (`.config/nextest.toml`), in parallel across the test programs,
which is about twice as fast on a CI runner as `cargo test`; documentation examples run with
`cargo test --doc`. A skipped job isn't a failure: the job `CI passed` (the required check for
the code; the other is `dco`) fails when a job that ran failed, or when `plan` or `lint` didn't pass. Adding a job to
`ci.yml` means adding it to the `needs` of `CI passed` too.

To run everything on a branch (before a release, or for a change you want checked on every
PostgreSQL): Actions, CI, Run workflow. A release always gets everything, because the Release
workflow only publishes after CI passes on the `main` commit that bumps the version.

## Rust interface check

The `slonbase` crate's supported interface (`Extensions` and the visible modules in
`src/lib.rs`; see [stability](docs/stability.md#the-rust-crate)) is checked in CI by the job
`Rust interface`, which runs `scripts/check-semver.sh`: `cargo semver-checks` compares it with
the newest stable release of the same major version. The crate isn't published, so the baseline
is a revision: `.github/semver-baseline` names the first release that carries the marking, and
the script compares with the newest `vX.Y.Z` tag of that major version (so a supported item
added in a minor release is protected from the next one on). When the file names a release that
isn't tagged yet, as at the start of a new major version, the job prints a notice and passes.

Change `.github/semver-baseline` only for a new major version, to the first release of it.
When the check fails, the change breaks the supported interface: either it is meant for the
next major version (hold it back until then), or restore compatibility. Don't change the
baseline, or hide a module, to make the check pass. A new module is internal until it is made
visible on purpose in `src/lib.rs` and added to the stability page.

## Releasing

Maintainers release with a pull request:

1. **Actions → Prepare release → Run workflow**, with the version (`2.5.2`, or a candidate such
   as `2.6.0-rc.1`, see [release candidates](#release-candidates); the branch is `main`, or an
   older line's branch for a backport). It runs `scripts/prepare-release.py`, which
   - sets the version in `Cargo.toml` (and `Cargo.lock`);
   - turns the "Unreleased" entries of `CHANGELOG.md` into the version's section and rebuilds
     the compare links (it refuses an empty section);
   - for a release on the newest line, updates the version pins in the docs and the home page;
   - for a new minor or major, makes its line the supported one in
     `packaging/supported-lines.txt` and rewrites SECURITY.md's table: a new minor replaces the
     previous line of its major, a new major gives the previous major's line an end date (three
     months from now, see the [support policy](SECURITY.md#supported-versions));

   then pushes `release/v<version>`, opens a "Release <version>" pull request and starts CI on
   it. (Opening it needs Settings → Actions → General → "Allow GitHub Actions to create and
   approve pull requests"; without it, the run's summary links to open it by hand.)
2. Review the pull request: the release notes, and the home page's highlight text if the release
   deserves new wording. Edit on the branch if needed.
3. Merge it.

Bumping the version on `main` is also a release: when CI passes on `main` and `Cargo.toml` has a
version without a tag, the **Release** workflow tags that commit and releases it. It checks that
the changelog has the version's section, builds the packages once (amd64 and arm64), publishes
the GitHub release, with those notes, and the Docker image (built from the packages' binaries).
Before the packages are uploaded, the amd64 tarball's binary (the static musl build the release
ships, which the debug-build tests never run) is unpacked and used by `scripts/e2e-smoke.mjs`
against a PostgreSQL service; a binary that can't start or answer fails the build. The arm64
binary is only checked for the files it ships, since the workflow has no arm64 runner. The same step runs on a pull request that changes the workflow or the scripts it uses,
and when the Package workflow is started by hand (Actions, Package, Run workflow), so it can be
tried before a release.
Alongside them it builds the experimental **macOS (Apple silicon) and Windows (x64) archives**
(`.github/workflows/package-desktop.yml`, a `.tar.gz` and a `.zip` with the licenses): each is
unpacked and used by `scripts/e2e-smoke.mjs` before it is uploaded, and it can be started by hand
(Actions → Package (macOS and Windows) → Run workflow) to try the archives of any commit. They
are not signed (that needs paid Apple and Windows certificates), so the docs tell people to check
the checksum and the attestation. They never hold back a release: when they fail, the Linux
packages are published without them, and the release notes list only the files that exist. The
**Other platforms** workflow (`.github/workflows/platforms.yml`) builds and tests the project on
macOS and Windows once a week and on a change to itself; it isn't part of CI.
With the packages it publishes an SBOM (`scripts/sbom.py`: SPDX, from `Cargo.lock` and the
dashboard's vendored files) and attests every file and the image (build provenance, and the
SBOM for the archives and packages; `gh attestation verify` checks them). When a vendored file
in `ui/app/vendor/` or a font changes, update its entry in `scripts/sbom.py`; CI fails until
then. Last, it starts the **Package repositories** workflow, which rebuilds the apt and dnf
repositories from the packages of the supported releases: the newest three versions of each
line in `packaging/supported-lines.txt`, and always the newest release (the Pages artifact is
limited to 1 GB; older packages stay on their release pages) and publishes them on GitHub Pages at
<https://slonbase.com>, with the project's page (`site/index.html` and `site/install.sh`, using
the images in `docs/assets/`) at the root and the documentation site at `/docs/`. It also runs
when the page or the docs change on `main`. CI doesn't build packages or the source image on
every push: the Release does, before it publishes anything, and the **Docker** workflow builds
the image from source only when its inputs change.

The screenshots in `docs/assets/screenshots/` and the tour video on the page come from
`scripts/demo/run.sh` (it seeds a demo installation, takes the screenshots and records and encodes
the tour; see the script's header for what it needs; `PUBLISH=1` copies them into `docs/assets`).
After a release that changes how the dashboard looks, run the **Media** workflow (Actions, Media,
Run workflow): it records them from main and opens a pull request to review. The page's opening
animation is HTML and CSS in `site/index.html` (`#anim`), so it needs no recording. The benchmark
behind the page's numbers is in `bench/`.

The documentation site is built from `docs/*.md` and `CHANGELOG.md` by
`scripts/build-docs.mjs` (Node, no dependencies). To preview it, build it next to the page and
serve the folder:

```sh
mkdir -p /tmp/site && cp -r site/. /tmp/site && cp -r docs/assets /tmp/site/assets
node scripts/build-docs.mjs /tmp/site/docs && python3 -m http.server -d /tmp/site 8000
```

The project page, its 404 page and the documentation share the dashboard's design tokens:
`node scripts/build-tokens.mjs` copies them from `ui/app/app.css` into each (CI fails when they
are out of date, or when a colour is written outside them). The release pill, the release cards and the version-dependent install commands of the project
page are filled at deploy time by `scripts/build-site.mjs` from the releases (a release candidate
newer than the release gets a Preview card and switch); the page refreshes them from GitHub's API
with the same rules (`site/release.js`). A release card carries a label beside the version, the kind of
update it is, worked out from the release's notes: *Security update* (a "Security" section and fewer than
three headlines under "Added"), *Feature update* (three or more under "Added"), *Full release* (both),
else *Maintenance update*. To name the type yourself, put `<!-- release-type: security -->` (or `feature`,
`full`, `maintenance`) anywhere in the release's changelog section: it is invisible in the notes.
`site/test/run.sh` checks the pages on
phones, a tablet and desktops in both themes (CI runs it too).

The build fails on a link to a page or heading that doesn't exist (CI runs it). A new guide goes
in `SECTIONS` at the top of the script, with its sidebar name in `SHORT` and its description in
`BLURB` (and a search title in `SEO_TITLE` if it needs one); the build fails on a guide in
`docs/` that isn't listed or described.

The repositories need, once:

1. a signing key without a passphrase, kept as the `REPO_GPG_PRIVATE_KEY` secret of the
   `package-signing` environment (Settings → Environments), not as a repository secret: only the
   workflow's `sign` job runs in that environment, so the page and docs build never see the key.
   Limit the environment's deployment branches to `main`.

   ```sh
   gpg --batch --passphrase '' --quick-gen-key "slonbase packages <you@example.com>" rsa4096 sign never
   gpg --armor --export-secret-keys "slonbase packages" | gh secret set REPO_GPG_PRIVATE_KEY --env package-signing
   ```

   Keep a copy of the key somewhere safe. A new key means every user has to download the
   public key again. The workflow refuses any key but the one users trust (fingerprint
   `95697FA73AFBAC43E64962F1C7DF885C74BB3942`, published at https://slonbase.com/slonbase.asc);
   after a deliberate key change, or in a fork, set the repository variable
   `REPO_KEY_FINGERPRINT` to the new fingerprint.
2. Settings → Pages → Source: **GitHub Actions**.
3. The custom domain, once: Settings → Pages → Custom domain `slonbase.com`, then **Enforce
   HTTPS** when the certificate is ready. At the registrar (Namecheap, with its default
   *BasicDNS* nameservers, under Advanced DNS) delete the parking records, then add `A` records
   for host `@` to `185.199.108.153`, `185.199.109.153`, `185.199.110.153` and
   `185.199.111.153`, optionally `AAAA` records to `2606:50c0:8000::153` to `8003::153`, and
   a `CNAME` for host `www` to `ayeshrodz.github.io.` (a `www` that fails GitHub's check is
   usually a missing record, or custom nameservers). To keep the domain from being claimed by
   someone else, also verify it in the account settings (Pages → Add a domain). The address the
   `.list` and `.repo` files carry comes from the repository variable `SITE_URL` (default
   `https://slonbase.com`), which a fork sets to its own.

The workflow can also be run by hand (Actions → Package repositories → Run workflow), for
example after editing a release.

## Statistics

**Website visits** are counted with Google Analytics 4, behind a consent banner (`site/analytics.js`, described for visitors in `docs/privacy.md`). The script does nothing until the deploy is given a measurement ID:

1. In Google Analytics, create a property and a *web* data stream for `https://slonbase.com`. The stream's page shows the measurement ID, `G-` and ten characters. Leave Google signals off (Admin → Data collection and modification → Data collection).
2. In the repository, Settings → Secrets and variables → Actions → *Variables* → New repository variable `GA_MEASUREMENT_ID` with that ID. It is public, so a variable, not a secret.
3. Run the *Package repositories* workflow (Actions → Run workflow): a changed variable does not start a deploy by itself.

Events sent besides page views: `install_copy` and `install_tab` (with the platform), `download_click` (a link to a release file) and `github_click`. In Google Analytics, mark `install_copy` and `download_click` as key events (Admin → Events) to see them in the reports. They show intent: what people copy or click, not what they install.

**Downloads** are counted by GitHub per release file. The *Downloads* workflow writes the totals by platform and by release to its run summary every Monday, and on demand. The install script, the apt and dnf repositories (served from GitHub Pages) and Docker pulls (the package page on GitHub) are not counted per install; the software itself has no telemetry, by design.

## Workflow actions

Every action in `.github/workflows/` is pinned to a full commit SHA with its version in a
comment (`uses: actions/checkout@<sha> # v7.0.1`): a tag can be moved, a commit can't. Dependabot
(weekly, grouped) updates the pin and the comment together. When you add an action, pin it the
same way (`git ls-remote https://github.com/<owner>/<repo> refs/tags/<version>` gives the
commit). `dtolnay/rust-toolchain` is pinned to its `stable` branch's commit; the Rust version
itself still comes from the `stable` channel when the job runs.

## PocketBase in CI

The compatibility, import and differential jobs download one PocketBase release
(`POCKETBASE_VERSION` in `.github/workflows/ci.yml`, three jobs) and check it against
`POCKETBASE_SHA256`, the zip's hash from that release's `checksums.txt`. When you change the
version, change the hash with it (`sha256sum pocketbase_<version>_linux_amd64.zip`, compared
with the release's `checksums.txt`).

## When a release fails halfway

The release publishes in order: GitHub release and tag, then the container image, then the
package repositories. If the image fails after the tag exists, re-running the workflow doesn't
skip anything by itself, because the tag is the marker. To resume:

1. Open the failed **Release** run, and use **Re-run failed jobs**. The jobs that already
   succeeded keep their artifacts, and the failed one runs again.
2. If the run is too old to re-run, start **Release** by hand (Actions, Release, Run workflow)
   on `main` with `image_tag` set to the release's tag (e.g. `v2.8.1`). It builds only the
   image, from the release's published archives after checking them against `SHA256SUMS`, and
   then updates the package repositories. Without `image_tag`, a run for a released version does
   nothing and says so.
3. A release page with no image yet is safe to leave for a day: the packages and checksums
   are already complete, and `latest` of the image only moves when its job succeeds.

A pre-release (a version with a suffix such as `2.6.0-rc.1`) is published as a GitHub
pre-release and never becomes `latest`, for the release page or for the image, and it stays out
of the apt and dnf repositories (`scripts/supported-releases.py` skips it), so no installation
upgrades to it unless someone chooses it.

### Release candidates

Before a release worth trying out first (a new minor with migrations, say), release a candidate:
**Prepare release** with `2.7.0-rc.1`. The script sets the version and copies the "Unreleased"
notes into a `[2.7.0-rc.1]` section, which the candidate's release page shows; the notes stay
under "Unreleased", and the pins, the home page and the supported lines are left as they are.
Merging the pull request publishes the candidate. Fixes go in as usual, and another candidate is
`2.7.0-rc.2`.

When a candidate holds up, prepare the release (`2.7.0`) as any other: its candidates' sections
are dropped (the release's section has every note), the pins move from the release before the
candidates, and a new minor's line replaces the previous one.
`scripts/test-prepare-release.py` checks all of this on a copy of the files (CI runs it).

## Checklist: repository settings

Settings, General: allow squash merging only, default commit message "pull request title" (the
description of a pull request, and the message of a single commit, then stay out of the commit
that lands on `main`), automatically delete head branches, allow auto-merge.
Settings, Rules, Rulesets: the `main` ruleset above (its required status checks are `CI passed`
and `dco`, both from GitHub Actions), and a tag ruleset for `v*`.
Settings, Actions, General: workflow permissions read-only by default; require approval for
workflows from outside collaborators; only allow actions from GitHub and the ones listed.
Settings, Environments: `release` (the tag and package publication, with the maintainer as
required reviewer) and `pages` (deployment only from `main`).
Settings, Advanced Security: private vulnerability reporting, Dependabot alerts, secret scanning
and push protection.
