# Roadmap

What comes next for slonbase, and where help is welcome. What has been built so far is in the
[design notes](docs/design.md#roadmap) and the [changelog](CHANGELOG.md).

Before starting on anything here, say in its issue that you're taking it (or open one), so nobody
does the same work twice. For a larger change, describe the approach in the issue first.
[CONTRIBUTING.md](CONTRIBUTING.md) has the setup and what a pull request needs.

## Open work

**2.8.5: fixes.** The bugs in its
[milestone](https://github.com/ayeshrodz/slonbase/milestone/5):

- [#575](https://github.com/ayeshrodz/slonbase/issues/575),
  [#576](https://github.com/ayeshrodz/slonbase/issues/576) and
  [#577](https://github.com/ayeshrodz/slonbase/issues/577): fewer and cheaper queries for the log
  pages, record deletes and the dashboard's status request.
- [#578](https://github.com/ayeshrodz/slonbase/issues/578): dashboard placeholders that stay when a
  request is slow or fails.
- [#579](https://github.com/ayeshrodz/slonbase/issues/579): stored backups synced to disk.
- [#580](https://github.com/ayeshrodz/slonbase/issues/580): partial downloads from S3 servers that
  ignore ranges.

**2.9.0: the inside of the code.** Smaller modules with clearer boundaries, less repeated code, and
limits that are fixed today made configurable, with their present values as the defaults. The API,
configuration and data stay compatible, as [stability](docs/stability.md) promises.

**Later**

- [#563](https://github.com/ayeshrodz/slonbase/issues/563): a realtime client that reconnects
  continues where it stopped.

## Ways to help without a big change

- **Compatibility reports.** Try an app built for PocketBase against slonbase and report what
  differs. A failing test in [`compat/`](compat/) is the best report there is.
- **The differential runner.** [`compat/diff/`](compat/diff) sends PocketBase and slonbase the same
  requests and compares the answers. It doesn't cover file uploads or realtime events yet.
- **macOS and Windows.** Their builds are experimental (see the
  [installation guide](docs/installation.md#macos)); reports of what works and what doesn't help.
- **Documentation.** Corrections, examples and guides, in [`docs/`](docs/). These need no Rust.
- **Reviews.** Reading open pull requests and trying them is welcome too.
