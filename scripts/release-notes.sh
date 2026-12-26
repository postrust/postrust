#!/usr/bin/env bash
# Print a release's notes: its section of CHANGELOG.md, without the heading.
#
#   scripts/release-notes.sh 4.0.1
#
# Fails when there is no such section, or when it has no `### Upgrading`: what
# somebody has to do to take the release, or that there is nothing to do.
# .github/workflows/release.yml runs this before it publishes anything.
set -euo pipefail
cd "$(dirname "$0")/.."

version=${1:?usage: scripts/release-notes.sh <version>}

notes=$(tr -d '\r' < CHANGELOG.md | awk -v heading="## $version" '
    /^## / { inside = ($0 == heading); next }
    inside
')

if ! grep -q '[^[:space:]]' <<<"$notes"; then
    echo "error: CHANGELOG.md has no '## $version' section" >&2
    exit 1
fi
if ! grep -qx '### Upgrading' <<<"$notes"; then
    echo "error: the $version section of CHANGELOG.md has no '### Upgrading'" >&2
    exit 1
fi
printf '%s\n' "$notes"
