#!/usr/bin/env bash
# Fetches specification/a2a.proto at the commit recorded in spec/PIN.
#
# Usage: scripts/sync_proto.sh [--check] [DEST]   (default: a2a-pb/proto/a2a.proto)
#   --check   leave DEST alone and fail if it does not match the pin (CI)
# Reads from a local A2A clone when A2A_SPEC_DIR is set, else from GitHub.
# DEST is left untouched when it already matches the pin.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
check=false
if [ "${1:-}" = --check ]; then
  check=true
  shift
fi
dest=${1:-$root/a2a-pb/proto/a2a.proto}
commit=$(sed -n 's/^commit=//p' "$root/spec/PIN")
if ! [[ $commit =~ ^[0-9a-f]{40}$ ]]; then
  echo "spec/PIN: expected a commit=<full sha> line" >&2
  exit 1
fi

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
if [ -n "${A2A_SPEC_DIR:-}" ]; then
  git -C "$A2A_SPEC_DIR" show "$commit:specification/a2a.proto" >"$tmp"
else
  curl --fail --silent --show-error --location --retry 3 --output "$tmp" \
    "https://raw.githubusercontent.com/a2aproject/A2A/$commit/specification/a2a.proto"
fi

if [ -f "$dest" ] && cmp -s "$tmp" "$dest"; then
  echo "$dest already matches ${commit:0:12}"
elif $check; then
  echo "$dest does not match spec/PIN (${commit:0:12}); run scripts/sync_proto.sh" >&2
  diff -u "$tmp" "$dest" | head -n 40 >&2 || true
  exit 1
else
  mkdir -p "$(dirname "$dest")"
  cp "$tmp" "$dest"
  echo "$dest updated to ${commit:0:12}"
fi
