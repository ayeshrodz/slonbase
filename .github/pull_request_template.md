## What and why

<!-- What does this change, and what problem does it solve? Link the issue if there is one.
     GitHub closes only the issue right after each keyword, so write one per issue:
     "Fixes #1. Fixes #2." (not "Fixes #1 and #2"). Use "Refs #3" when the issue is only partly fixed. -->

## How it was tested

<!-- Tests added or run: cargo test, the compat suite (against PocketBase too, for API behavior), by hand. -->

## Checklist

- [ ] `cargo fmt --all --check` and `cargo clippy --all-targets --locked -- -D warnings` pass
- [ ] Each commit is signed off (`git commit -s`, see [signing off](https://github.com/ayeshrodz/slonbase/blob/main/CONTRIBUTING.md#signing-off-your-commits))
- [ ] Tests cover the change
- [ ] Docs and `CHANGELOG.md` ("Unreleased") are updated for user-visible changes
