#!/usr/bin/env bash
# Reports how far the spec branch named in spec/PIN has moved past the pinned
# commit, as one GitHub issue labelled `spec-drift`: opened or updated while
# commits touch the spec, closed once the pin catches up. Run weekly by
# .github/workflows/spec-drift.yml.
#
# Usage: scripts/spec_drift.sh [--dry-run] [--pin COMMIT]
#   --dry-run   print the issue instead of calling the GitHub API
#   --pin       compare from COMMIT instead of spec/PIN
# The API calls use gh, so they need GH_TOKEN (and GH_REPO outside a checkout).
# Backticks in the printf formats below are Markdown, not command substitution.
# shellcheck disable=SC2016
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
pin=$(sed -n 's/^commit=//p' "$root/spec/PIN")
branch=$(sed -n 's/^branch=//p' "$root/spec/PIN")
dry_run=false
while [ $# -gt 0 ]; do
  case $1 in
  --dry-run) dry_run=true ;;
  --pin)
    pin=${2:?--pin needs a commit}
    shift
    ;;
  *)
    echo "unknown argument: $1" >&2
    exit 2
    ;;
  esac
  shift
done

upstream=${A2A_SPEC_URL:-https://github.com/a2aproject/A2A.git}
web=https://github.com/a2aproject/A2A
paths=(specification docs/specification.md)
label=spec-drift
title="Spec drift: a2aproject/A2A $branch is ahead of spec/PIN"
max_commits=50

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
repo=$work/A2A
git clone -q --filter=blob:none --no-checkout --single-branch --branch "$branch" "$upstream" "$repo"
# A pin off the branch's history still has to resolve.
git -C "$repo" cat-file -e "$pin^{commit}" 2>/dev/null || git -C "$repo" fetch -q origin "$pin"
pin=$(git -C "$repo" rev-parse "$pin^{commit}")
head=$(git -C "$repo" rev-parse "origin/$branch")

commits=$(git -C "$repo" log --format='%H%x09%cs%x09%s' "$pin..$head" -- "${paths[@]}")

open_issue() {
  gh issue list --label "$label" --state open --json number --jq '.[0].number // empty'
}

if [ -z "$commits" ]; then
  echo "No spec changes on $branch since ${pin:0:12}."
  if ! $dry_run; then
    number=$(open_issue)
    if [ -n "$number" ]; then
      gh issue close "$number" --reason completed
    fi
  fi
  exit 0
fi

ahead=$(git -C "$repo" rev-list --count "$pin..$head")
touching=$(printf '%s\n' "$commits" | wc -l | tr -d ' ')
pin_date=$(git -C "$repo" log -1 --format=%cs "$pin")
head_date=$(git -C "$repo" log -1 --format=%cs "$head")

# Upstream subjects refer to their own issues and people: qualify the
# references and keep mentions from notifying anyone.
qualify() {
  sed -E -e 's/(^|[^A-Za-z0-9/])#([0-9]+)/\1a2aproject\/A2A#\2/g' -e 's/@/\&#64;/g'
}

body=$work/body.md
{
  printf '`spec/PIN` pins a2aproject/A2A at `%s` (%s). `%s` is now at `%s` (%s): %s commits ahead, %s of them touching the spec.\n\n' \
    "${pin:0:8}" "$pin_date" "$branch" "${head:0:8}" "$head_date" "$ahead" "$touching"
  printf 'Compare: %s/compare/%s...%s\n\n' "$web" "$pin" "$head"
  printf '**Changed spec files**\n\n| File | Added | Removed |\n|---|---:|---:|\n'
  git -C "$repo" diff --numstat "$pin" "$head" -- "${paths[@]}" |
    while IFS=$'\t' read -r added removed file; do
      printf '| `%s` | %s | %s |\n' "$file" "$added" "$removed"
    done
  printf '\n**Commits touching the spec**\n\n'
  printf '%s\n' "$commits" | head -n "$max_commits" |
    while IFS=$'\t' read -r sha date subject; do
      printf -- '- [`%s`](%s/commit/%s) %s %s\n' "${sha:0:8}" "$web" "$sha" "$date" "$(printf '%s' "$subject" | qualify)"
    done
  if [ "$touching" -gt "$max_commits" ]; then
    printf -- '- and %s more\n' "$((touching - max_commits))"
  fi
  printf '\nTo bump the pin, follow "Bumping the spec pin" in CONTRIBUTING.md.\n\n'
  printf '<!-- Written by scripts/spec_drift.sh; edits are overwritten on the next run. -->\n'
} >"$body"

if $dry_run; then
  printf '%s\n\n' "$title"
  cat "$body"
  exit 0
fi

number=$(open_issue)
if [ -n "$number" ]; then
  gh issue edit "$number" --title "$title" --body-file "$body"
  echo "Updated issue #$number."
else
  gh label create "$label" --color FBCA04 --force \
    --description "The A2A spec has moved past spec/PIN"
  gh issue create --title "$title" --body-file "$body" --label "$label"
fi
