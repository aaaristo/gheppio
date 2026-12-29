#!/usr/bin/env bash
# Publishes the `gheppio` crate to crates.io. Safe to run again: a published version is skipped.
#
# Needs `cargo login` or CARGO_REGISTRY_TOKEN. Run `cargo publish -p gheppio --dry-run --locked`
# first: it builds the package, which this script therefore doesn't repeat.
set -euo pipefail
cd "$(dirname "$0")/.."

meta=$(cargo metadata --no-deps --format-version 1 --locked)
publishable=$(jq -r '.packages[] | select(.publish != []) | .name' <<<"$meta")
if [ "$publishable" != gheppio ]; then
  echo "error: only gheppio should be publishable, found: $publishable" >&2
  exit 1
fi
version=$(jq -r '.packages[] | select(.name == "gheppio") | .version' <<<"$meta")

body=$(mktemp)
code=$(curl -sS --retry 3 -A gheppio-release -o "$body" -w '%{http_code}' https://index.crates.io/gh/ep/gheppio)
case $code in
  200)
    if jq -e --arg v "$version" -s 'any(.[]; .vers == $v)' "$body" >/dev/null; then
      echo "gheppio $version is already published"
      exit 0
    fi
    ;;
  404) ;;
  *) echo "error: the crates.io index answered $code" >&2; exit 1 ;;
esac
cargo publish -p gheppio --locked --no-verify
