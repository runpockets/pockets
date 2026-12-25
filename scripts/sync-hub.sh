#!/bin/sh
set -eu

# Keep the standalone runpockets/pockets-hub repository in sync with the
# canonical Hub templates, docs, workflows, and validator under hub/.
# Never overwrites catalog.json in pockets-hub.

HUB_FILES="
.gitignore
README.md
package.json
package-lock.json
scripts/validate-catalog.mjs
scripts/validate-catalog.test.mjs
.github/PULL_REQUEST_TEMPLATE.md
.github/ISSUE_TEMPLATE/submit-pocket.yml
.github/workflows/validate-catalog.yml
.github/workflows/submission-ack.yml
"

usage() {
  cat <<'EOF' >&2
Usage:
  sh scripts/sync-hub.sh --check [--dir <path> | --remote] [--commit <sha>]
  sh scripts/sync-hub.sh [--dir <path>] [--push] [--commit-msg <message>]

Modes:
  --check             Exit non-zero if canonical hub/ files differ from pockets-hub.
  (default)           Copy canonical hub/ files into the local pockets-hub checkout
                      (never touches catalog.json) and run its validator tests.

Options:
  --dir <path>        Local pockets-hub checkout (default: $POCKETS_HUB_DIR or ../pockets-hub).
  --remote            Compare against live GitHub main ($POCKETS_HUB_REPO or runpockets/pockets-hub).
  --commit <sha>      Read source hub/ files from a specific git commit instead of the working tree.
  --push              In sync mode, commit canonical changes on main and push to origin.
  --commit-msg <msg>  Custom commit subject when used with --push.
EOF
  exit 2
}

mode="sync"
target_dir="${POCKETS_HUB_DIR:-}"
use_remote=0
source_commit=""
do_push=0
commit_msg=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --check)
      mode="check"
      shift
      ;;
    --remote)
      use_remote=1
      shift
      ;;
    --dir)
      [ "$#" -ge 2 ] || usage
      target_dir="$2"
      shift 2
      ;;
    --commit)
      [ "$#" -ge 2 ] || usage
      source_commit="$2"
      shift 2
      ;;
    --push)
      do_push=1
      shift
      ;;
    --commit-msg)
      [ "$#" -ge 2 ] || usage
      commit_msg="$2"
      shift 2
      ;;
    -h|--help)
      usage
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage
      ;;
  esac
done

root=$(git rev-parse --show-toplevel)
hub_repo="${POCKETS_HUB_REPO:-runpockets/pockets-hub}"
hub_branch="${POCKETS_HUB_BRANCH:-main}"
scratch=$(mktemp -d "${TMPDIR:-/tmp}/pockets-hub-sync.XXXXXXXX")
trap 'rm -rf "$scratch"' EXIT

is_listed_file() {
  candidate="$1"
  for listed in $HUB_FILES; do
    if [ "$listed" = "$candidate" ]; then
      return 0
    fi
  done
  return 1
}

# Catch newly added tracked files under hub/ (other than catalog.json) so they
# cannot silently drift out of HUB_FILES.
check_unlisted_hub_files() {
  if [ -n "$source_commit" ]; then
    tracked=$(git -C "$root" ls-tree -r --name-only "$source_commit" -- hub/ 2>/dev/null || true)
  else
    tracked=$(git -C "$root" ls-files hub/ 2>/dev/null || true)
  fi
  unlisted=0
  for path in $tracked; do
    rel=${path#hub/}
    case "$rel" in
      catalog.json|*/node_modules/*|node_modules/*) continue ;;
    esac
    if ! is_listed_file "$rel"; then
      echo "Unlisted canonical Hub file in pockets: hub/$rel (add it to HUB_FILES in scripts/sync-hub.sh)." >&2
      unlisted=1
    fi
  done
  if [ "$unlisted" -ne 0 ]; then
    exit 1
  fi
}

read_source_file() {
  rel="$1"
  out="$2"
  mkdir -p "$(dirname "$out")"
  if [ -n "$source_commit" ]; then
    git -C "$root" show "$source_commit:hub/$rel" > "$out"
  else
    cp "$root/hub/$rel" "$out"
  fi
}

fetch_remote_file() {
  rel="$1"
  out="$2"
  mkdir -p "$(dirname "$out")"
  raw_base="${POCKETS_HUB_RAW_BASE:-https://raw.githubusercontent.com/$hub_repo/$hub_branch}"
  if command -v curl >/dev/null 2>&1; then
    http_code=$(curl -sS -L -o "$out" -w '%{http_code}' "$raw_base/$rel" 2>/dev/null || echo "000")
    case "$http_code" in
      200) return 0 ;;
      404) return 2 ;;
      *)
        echo "Could not reach $raw_base/$rel (HTTP $http_code)." >&2
        exit 1
        ;;
    esac
  elif command -v gh >/dev/null 2>&1; then
    if gh api -H "Accept: application/vnd.github.raw+json" "repos/$hub_repo/contents/$rel?ref=$hub_branch" > "$out" 2>/dev/null; then
      return 0
    fi
    return 2
  else
    echo "Checking remote pockets-hub requires curl or gh." >&2
    exit 1
  fi
}

check_unlisted_hub_files

if [ "$mode" = "check" ]; then
  if [ "$use_remote" -eq 0 ] && [ -z "$target_dir" ]; then
    if [ -d "$root/../pockets-hub" ] && [ -f "$root/../pockets-hub/catalog.json" ]; then
      target_dir="$root/../pockets-hub"
    else
      use_remote=1
    fi
  fi

  if [ "$use_remote" -eq 0 ]; then
    if [ ! -d "$target_dir" ] || [ ! -f "$target_dir/catalog.json" ]; then
      echo "Invalid pockets-hub checkout: $target_dir (missing catalog.json)." >&2
      exit 1
    fi
    target_label="$target_dir"
  else
    target_label="$hub_repo@$hub_branch"
  fi

  drifted=""
  for rel in $HUB_FILES; do
    src="$scratch/src/$rel"
    dst="$scratch/dst/$rel"
    if ! read_source_file "$rel" "$src" 2>/dev/null; then
      echo "Missing canonical source file: hub/$rel" >&2
      exit 1
    fi
    if [ "$use_remote" -eq 1 ]; then
      rc=0
      fetch_remote_file "$rel" "$dst" || rc=$?
      if [ "$rc" -eq 2 ]; then
        drifted="$drifted $rel(missing)"
        continue
      elif [ "$rc" -ne 0 ]; then
        exit "$rc"
      fi
    else
      if [ ! -f "$target_dir/$rel" ]; then
        drifted="$drifted $rel(missing)"
        continue
      fi
      dst="$target_dir/$rel"
    fi
    if ! cmp -s "$src" "$dst"; then
      drifted="$drifted $rel"
    fi
  done

  if [ -n "$drifted" ]; then
    echo "Pockets Hub is out of sync with hub/ ($target_label):" >&2
    for item in $drifted; do
      echo "  - $item" >&2
    done
    echo "Run 'npm run hub:sync' to update pockets-hub (catalog.json is preserved)." >&2
    exit 1
  fi

  echo "Pockets Hub is in sync ($target_label)."
  exit 0
fi

# Sync mode
if [ "$use_remote" -eq 1 ]; then
  echo "--remote can only be used with --check." >&2
  exit 2
fi
if [ -z "$target_dir" ]; then
  target_dir="$root/../pockets-hub"
fi
if [ ! -d "$target_dir" ] || [ ! -f "$target_dir/catalog.json" ] || [ ! -d "$target_dir/.git" ]; then
  echo "Expected a local pockets-hub Git checkout at: $target_dir" >&2
  echo "Pass --dir <path> or set POCKETS_HUB_DIR." >&2
  exit 1
fi

if [ "$do_push" -eq 1 ]; then
  branch=$(git -C "$target_dir" symbolic-ref --short HEAD 2>/dev/null || true)
  if [ "$branch" != "$hub_branch" ]; then
    echo "Refusing --push: $target_dir is on branch '${branch:-detached}', expected '$hub_branch'." >&2
    exit 1
  fi
  if [ -n "$(git -C "$target_dir" status --porcelain)" ]; then
    echo "Refusing --push: $target_dir has uncommitted changes. Commit or stash them first." >&2
    exit 1
  fi
fi

changed=0
for rel in $HUB_FILES; do
  src="$scratch/src/$rel"
  read_source_file "$rel" "$src"
  dst="$target_dir/$rel"
  mkdir -p "$(dirname "$dst")"
  if [ ! -f "$dst" ] || ! cmp -s "$src" "$dst"; then
    cp "$src" "$dst"
    echo "Updated $rel"
    changed=1
  fi
done

if command -v node >/dev/null 2>&1; then
  node --test "$target_dir/scripts/validate-catalog.test.mjs"
fi

if [ "$changed" -eq 0 ]; then
  echo "Pockets Hub ($target_dir) is already in sync."
  exit 0
fi

if [ "$do_push" -eq 1 ]; then
  short_sha=$(git -C "$root" rev-parse --short "${source_commit:-HEAD}")
  subject="${commit_msg:-sync(hub): update canonical validator and docs from pockets ($short_sha)}"
  # Stage only canonical HUB_FILES so catalog.json is never touched.
  for rel in $HUB_FILES; do
    git -C "$target_dir" add -- "$rel"
  done
  git -C "$target_dir" commit -m "$subject"
  git -C "$target_dir" push origin "$hub_branch"
else
  echo ""
  echo "Synced canonical hub/ files into $target_dir (catalog.json untouched):"
  git -C "$target_dir" status -s
  echo "Review and push from $target_dir, or re-run with --push."
fi
