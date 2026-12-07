# Roadmap

What comes next for slonbase, and where help is welcome. What has been built so far is in the
[design notes](docs/design.md#roadmap) and the [changelog](CHANGELOG.md).

Before starting on anything here, say in its issue that you're taking it (or open one), so nobody
does the same work twice. For a larger change, describe the approach in the issue first.
[CONTRIBUTING.md](CONTRIBUTING.md) has the setup and what a pull request needs.

## Open work

**Security**

- [#220](https://github.com/ayeshrodz/slonbase/issues/220): bound the cost of `@collection`
  filters that join many collections, and give queries a default statement timeout.
- [#217](https://github.com/ayeshrodz/slonbase/issues/217): an SQL console that a statement can't
  switch out of (in review in [#257](https://github.com/ayeshrodz/slonbase/pull/257)).

**API keys**

- [#250](https://github.com/ayeshrodz/slonbase/issues/250): decide, route by route, what an API
  key may do on the routes that are still open to an owner's key.
- [#259](https://github.com/ayeshrodz/slonbase/issues/259): make the key policy test catch a
  check that is still in the source but no longer runs (request-level tests in
  `tests/roles_bypass.rs`).

**Data integrity**

- [#253](https://github.com/ayeshrodz/slonbase/issues/253): when a record is deleted, check
  relation minimums against everything the cascade removes, not one relation at a time.

**Performance**

- [#237](https://github.com/ayeshrodz/slonbase/issues/237): cascade deletes and collection
  truncation without N+1 queries or unbounded buffering.
- [#236](https://github.com/ayeshrodz/slonbase/issues/236): cheaper count caching and log scans for
  the projects overview.

## Ways to help without a big change

- **Compatibility reports.** Try an app built for PocketBase against slonbase and report what
  differs. A failing test in [`compat/`](compat/) is the best report there is.
- **macOS and Windows.** Their builds are experimental (see the
  [installation guide](docs/installation.md#macos)); reports of what works and what doesn't help.
- **Documentation.** Corrections, examples and guides, in [`docs/`](docs/). These need no Rust.
- **Reviews.** Reading open pull requests and trying them is welcome too.
