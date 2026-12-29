#!/usr/bin/env bash
# Checks a release of the Rust CLI. Homebrew builds from the tagged source, so nothing is packaged.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release

BIN=target/release/researchbuddy
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
[[ "$("$BIN" --version)" == "researchbuddy $VERSION" ]]
if [[ "${GITHUB_REF_TYPE:-}" == "tag" && "$GITHUB_REF_NAME" != "v$VERSION" ]]; then
  echo "Tag $GITHUB_REF_NAME does not match version $VERSION in Cargo.toml" >&2
  exit 1
fi
"$BIN" setup --help >/dev/null
"$BIN" start --help | grep -e "--x " >/dev/null
echo "Release checks passed for $VERSION"
