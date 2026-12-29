#!/usr/bin/env bash
# Publishes the crates to crates.io. Safe to run again: a published version is skipped.
#
# Needs `cargo login` or CARGO_REGISTRY_TOKEN. Run
# `cargo publish -p gheppio-embed -p gheppio --dry-run --locked` first: it builds the packages, which this
# script therefore doesn't repeat.
set -euo pipefail
cd "$(dirname "$0")/.."

# in this order, because gheppio depends on gheppio-embed
crates=(gheppio-embed gheppio)

meta=$(cargo metadata --no-deps --format-version 1 --locked)
publishable=$(jq -r '[.packages[] | select(.publish != []) | .name] | sort | join(" ")' <<<"$meta")
if [ "$publishable" != "gheppio gheppio-embed" ]; then
  echo "error: only gheppio and gheppio-embed should be publishable, found: $publishable" >&2
  exit 1
fi

for crate in "${crates[@]}"; do
  version=$(jq -r --arg c "$crate" '.packages[] | select(.name == $c) | .version' <<<"$meta")
  body=$(mktemp)
  code=$(curl -sS --retry 3 -A gheppio-release -o "$body" -w '%{http_code}' "https://index.crates.io/gh/ep/$crate")
  case $code in
    200)
      if jq -e --arg v "$version" -s 'any(.[]; .vers == $v)' "$body" >/dev/null; then
        echo "$crate $version is already published"
        continue
      fi
      ;;
    404) ;;
    *) echo "error: the crates.io index answered $code" >&2; exit 1 ;;
  esac
  cargo publish -p "$crate" --locked --no-verify # waits until the crate can be used
done
