#!/bin/sh
set -eu

commit=${1:?Expected a release commit SHA}
repo=${GITHUB_REPOSITORY:-runpockets/pockets}
endpoint="repos/$repo/actions/workflows/ci.yml/runs?event=push&branch=main&head_sha=$commit&per_page=1"
passed=$(gh api "$endpoint" --jq '.workflow_runs[0] | select(.status == "completed" and .conclusion == "success") | .head_sha')
if [ "$passed" != "$commit" ]; then
  echo "Release blocked. Push $commit to main and wait for CI to pass." >&2
  echo "https://github.com/$repo/actions/workflows/ci.yml" >&2
  exit 1
fi
echo "CI passed for $commit on main."
