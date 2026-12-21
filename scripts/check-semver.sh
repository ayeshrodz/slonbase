#!/usr/bin/env bash
# Checks that the Rust crate's supported interface (src/lib.rs: what is not `#[doc(hidden)]`)
# still has everything the latest release of this major version has, with cargo-semver-checks.
# The crate isn't published, so the baseline is a revision: the newest stable release tag of the
# major version named in .github/semver-baseline, which names the first release that carries the
# marking. Until that release exists there is nothing to compare with and the check passes.
set -euo pipefail

cd "$(dirname "$0")/.."
first=$(sed -e 's/#.*//' -e '/^[[:space:]]*$/d' .github/semver-baseline | head -n 1 | tr -d '[:space:]')
if [ -z "$first" ]; then
  echo "::error::.github/semver-baseline names no release"
  exit 1
fi

git fetch --quiet --tags origin || true
if ! git rev-parse -q --verify "refs/tags/$first" > /dev/null; then
  echo "::notice::The baseline release $first does not exist yet, so the Rust interface isn't checked until it does (.github/semver-baseline)"
  exit 0
fi

# the newest stable release of the same major version: what 2.x code has been able to use
major=${first%%.*}
baseline=$(git tag --list "$major.*" --sort=-version:refname | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | head -n 1)
echo "Comparing the supported interface with $baseline"
cargo semver-checks --baseline-rev "$baseline"
