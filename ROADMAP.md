# Roadmap

What comes next for slonbase, and where help is welcome. What has been built so far is in the
[design notes](docs/design.md#roadmap) and the [changelog](CHANGELOG.md).

Before starting on anything here, say in its issue that you're taking it (or open one), so nobody
does the same work twice. For a larger change, describe the approach in the issue first.
[CONTRIBUTING.md](CONTRIBUTING.md) has the setup and what a pull request needs.

## Open work

**2.9.0: the inside of the code.** Smaller modules with clearer boundaries, less repeated code, and
limits that are fixed today made configurable, with their present values as the defaults. The API,
configuration and data stay compatible, as [stability](docs/stability.md) promises. The work is
laid out in the [2.9.0 plan](docs/plans/2.9.0.md). Its
[milestone](https://github.com/ayeshrodz/slonbase/milestone/6) also holds:

- [#563](https://github.com/ayeshrodz/slonbase/issues/563): a realtime client that reconnects
  continues where it stopped.
- [#603](https://github.com/ayeshrodz/slonbase/issues/603): a command to change the password of a
  project's own database role.

## Ways to help without a big change

- **Compatibility reports.** Try an app built for PocketBase against slonbase and report what
  differs. A failing test in [`compat/`](compat/) is the best report there is.
- **The differential runner.** [`compat/diff/`](compat/diff) sends PocketBase and slonbase the same
  requests and compares the answers. It doesn't cover file uploads or realtime events yet.
- **macOS and Windows.** Their builds are experimental (see the
  [installation guide](docs/installation.md#macos)); reports of what works and what doesn't help.
- **Documentation.** Corrections, examples and guides, in [`docs/`](docs/). These need no Rust.
- **Reviews.** Reading open pull requests and trying them is welcome too.
