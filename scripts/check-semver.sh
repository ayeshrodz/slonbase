#!/usr/bin/env bash
# Checks that the Rust crate's supported interface (src/lib.rs: what is not `#[doc(hidden)]`)
# still has everything the baseline release had, with cargo-semver-checks. The crate isn't
# published, so the baseline is a revision: the tag in .github/semver-baseline. Until that
# release exists there is nothing to compare with and the check passes.
set -euo pipefail

cd "$(dirname "$0")/.."
tag=$(sed -e 's/#.*//' -e '/^[[:space:]]*$/d' .github/semver-baseline | head -n 1 | tr -d '[:space:]')
if [ -z "$tag" ]; then
  echo "::error::.github/semver-baseline names no release"
  exit 1
fi

git fetch --quiet --tags origin || true
if ! git rev-parse -q --verify "refs/tags/$tag" > /dev/null; then
  echo "::notice::The baseline release $tag does not exist yet, so the Rust interface isn't checked until it does (.github/semver-baseline)"
  exit 0
fi

cargo semver-checks --baseline-rev "$tag"
