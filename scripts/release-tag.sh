#!/bin/sh
set -eu

if [ "$#" -ne 1 ] || ! printf '%s\n' "$1" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'; then
  echo "Usage: npm run release:tag -- vX.Y.Z" >&2
  exit 1
fi

commit=$(git rev-parse --verify HEAD)
sh scripts/require-ci.sh "$commit"
if [ -f scripts/sync-hub.sh ] && git cat-file -e "$commit:hub/scripts/validate-catalog.mjs" 2>/dev/null; then
  if [ -n "${POCKETS_HUB_DIR:-}" ]; then
    sh scripts/sync-hub.sh --check --commit "$commit"
  else
    sh scripts/sync-hub.sh --check --remote --commit "$commit"
  fi
fi
git tag -a "$1" "$commit" -m "Release $1"
echo "To publish, run git push origin refs/tags/$1"
