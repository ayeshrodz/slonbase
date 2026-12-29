# Roadmap

Where slonbase is going, and where help is welcome. What has been built so far is in the
[design notes](docs/design.md#roadmap) and the [changelog](CHANGELOG.md).

This page says what we intend, not what we promise: a feature is promised once it is released, and
[stability](docs/stability.md) says what a release then keeps. When we change course, we say so
[below](#changes-to-this-roadmap), with the reason.

Before starting on anything here, say in its issue that you're taking it (or open one), so nobody
does the same work twice. For a larger change, describe the approach in the issue first.
[CONTRIBUTING.md](CONTRIBUTING.md) has the setup and what a pull request needs.

## Next

**2.9.0: a sounder inside.** The code is restructured into smaller modules with clearer boundaries,
with tests that show whether anything behaves differently. The API, configuration and data stay
compatible. The open work is in the
[2.9.0 milestone](https://github.com/ayeshrodz/slonbase/milestone/6).

**3.0.0: a new dashboard, and safer by default.** A new design for the whole dashboard
([#621](https://github.com/ayeshrodz/slonbase/issues/621)), realtime clients that go on where they
stopped ([#563](https://github.com/ayeshrodz/slonbase/issues/563)), and the changes that have to wait
for a major version. The open work is in the
[3.0.0 milestone](https://github.com/ayeshrodz/slonbase/milestone/7).

### What 3.0.0 is expected to change

2.9.0 is meant to show which of these concern your installation
([#619](https://github.com/ayeshrodz/slonbase/issues/619)).

| Change | What to do, already in 2.x | Issue |
|---|---|---|
| `@collection` without `?` holds only when every row matches, as in PocketBase | write `?=` where any row is meant | [#611](https://github.com/ayeshrodz/slonbase/issues/611) |
| Proxy headers are believed only from listed proxies | set `trustedProxy.peers` | [#612](https://github.com/ayeshrodz/slonbase/issues/612) |
| Hooks have 60 seconds and 128 MB unless set otherwise | set `hooks.timeout_seconds` and `hooks.memory_limit_mb` | [#613](https://github.com/ayeshrodz/slonbase/issues/613) |
| `$os.getenv` doesn't give slonbase's own secrets | list every variable the hooks read in `hooks.allow_env` (from 2.9) | [#614](https://github.com/ayeshrodz/slonbase/issues/614) |
| OAuth2 providers need `https`, and an `id_token` needs a signature that is checked | use `https` addresses, set `extra.jwksURL` | [#615](https://github.com/ayeshrodz/slonbase/issues/615) |
| New passwords are hashed with Argon2id, and old ones at the next sign-in | set `security.password_hash` to `bcrypt` if you may go back to PocketBase | [#616](https://github.com/ayeshrodz/slonbase/issues/616) |
| The public fields of `Core` in the Rust crate are private | use the methods (from 2.9) | [#617](https://github.com/ayeshrodz/slonbase/issues/617) |
| The upgrade to 3.0 starts from 2.9, and so does restoring: an older backup is restored on 2.9 first | upgrade to 2.9 and make a new backup | [#618](https://github.com/ayeshrodz/slonbase/issues/618) |

The HTTP API's endpoints, response shapes and error format stay, the PocketBase SDK keeps working,
and an empty rule still means everyone. PostgreSQL 15 stays supported as long as its own project
supports it.

## Changes to this roadmap

**2026-12-29.** The detailed plans for 2.9.0 and 3.0.0 are no longer kept in the repository, and the
2.9.0 plan is being reworked. A release that restructures code can be trusted only if a change of
behaviour would be noticed, so more testing comes before the code moves, and new behaviour in 2.9.0
is kept to a minimum. Plans are now worked out outside the repository, where they can change as we
learn. The work itself stays public, in issues and pull requests, and changes of direction are noted
here.

## Ways to help without a big change

- **Compatibility reports.** Try an app built for PocketBase against slonbase and report what
  differs. A failing test in [`compat/`](compat/) is the best report there is.
- **The differential runner.** [`compat/diff/`](compat/diff) sends PocketBase and slonbase the same
  requests and compares the answers. It doesn't cover file uploads or realtime events yet.
- **macOS and Windows.** Their builds are experimental (see the
  [installation guide](docs/installation.md#macos)); reports of what works and what doesn't help.
- **Documentation.** Corrections, examples and guides, in [`docs/`](docs/). These need no Rust.
- **Reviews.** Reading open pull requests and trying them is welcome too.
