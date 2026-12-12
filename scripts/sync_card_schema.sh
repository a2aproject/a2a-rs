#!/usr/bin/env bash
# Regenerates a2acli/schema/a2a.json from the vendored a2a-pb/proto/a2a.proto
# with upstream's own generator (scripts/proto_to_json_schema.sh) at the
# commit in spec/PIN, so the bundle matches what the A2A docs site publishes.
#
# Usage: scripts/sync_card_schema.sh [--check] [DEST]   (default: a2acli/schema/a2a.json)
#   --check   leave DEST alone and fail if it differs from a fresh build
# Needs protoc, jq, python3 and bufbuild's protoc-gen-jsonschema
# (go install github.com/bufbuild/protoschema-plugins/cmd/protoc-gen-jsonschema@latest).
# Reads upstream's scripts from a local A2A clone when A2A_SPEC_DIR is set,
# else from GitHub. Run scripts/sync_proto.sh first after a pin bump.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
check=false
if [ "${1:-}" = --check ]; then
  check=true
  shift
fi
dest=${1:-$root/a2acli/schema/a2a.json}
commit=$(sed -n 's/^commit=//p' "$root/spec/PIN")
if ! [[ $commit =~ ^[0-9a-f]{40}$ ]]; then
  echo "spec/PIN: expected a commit=<full sha> line" >&2
  exit 1
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/specification" "$tmp/scripts"
cp "$root/a2a-pb/proto/a2a.proto" "$tmp/specification/a2a.proto"
for script in proto_to_json_schema.sh clean_schema_names.py; do
  if [ -n "${A2A_SPEC_DIR:-}" ]; then
    git -C "$A2A_SPEC_DIR" show "$commit:scripts/$script" >"$tmp/scripts/$script"
  else
    curl --fail --silent --show-error --location --retry 3 --output "$tmp/scripts/$script" \
      "https://raw.githubusercontent.com/a2aproject/A2A/$commit/scripts/$script"
  fi
done

# a2a-pb/proto carries the google/api protos a2a.proto imports.
GOOGLEAPIS_DIR="$root/a2a-pb/proto" bash "$tmp/scripts/proto_to_json_schema.sh" "$tmp/a2a.json"

if [ -f "$dest" ] && cmp -s "$tmp/a2a.json" "$dest"; then
  echo "$dest already matches ${commit:0:12}"
elif $check; then
  echo "$dest does not match spec/PIN (${commit:0:12}); run scripts/sync_card_schema.sh" >&2
  diff -u "$dest" "$tmp/a2a.json" | head -n 40 >&2 || true
  exit 1
else
  cp "$tmp/a2a.json" "$dest"
  echo "$dest updated to ${commit:0:12}; set SCHEMA_A2A_VERSION in a2acli/src/card_schema.rs to match"
fi
