#!/bin/sh
set -eu
unset POCKETS_RELEASE_NOTES_FILE

# Exercise real pushes without touching the developer's refs or GitHub.
root=$(git rev-parse --show-toplevel)
scratch=$(mktemp -d "${TMPDIR:-/tmp}/pockets-tests.XXXXXXXX")
trap 'rm -rf "$scratch"' EXIT
git init -q --bare "$scratch/remote"
git init -q -b main "$scratch/local"
cd "$scratch/local"
git config user.name Test
git config user.email test@example.org
git config commit.gpgsign false
git config tag.gpgsign false
git config core.hooksPath "$root/.githooks"
git remote add origin "$scratch/remote"
mkdir scripts src
cp "$root/scripts/require-ci.sh" "$root/scripts/release-tag.sh" scripts/
ln -s "$root/node_modules" node_modules
printf '[package]\nname = "test-app"\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
echo 'fn main() {}' > src/main.rs
echo 'const value = 1;' > app.js
git add scripts src Cargo.toml app.js
git commit -qm clean
clean=$(git rev-parse HEAD)

reject() {
  if "$@" > "$scratch/output" 2>&1; then
    echo "Expected failure: $*" >&2
    exit 1
  fi
}

git push -q origin main
echo 'const value=2' > app.js
git commit -qam 'bad JS'
git restore --source="$clean" app.js
reject git push -q origin main
grep -q app.js "$scratch/output"
echo 'fn main( ) { }' > src/main.rs
git commit -qam 'bad Rust'
reject git push -q origin main
grep -q main.rs "$scratch/output"
git restore --source="$clean" src/main.rs
git commit -qam fixed
git push -q origin main

# Use the same query as gh api on a fixture containing the latest run.
cat > "$scratch/gh" <<'EOF'
#!/bin/sh
set -eu
[ "$2" = "repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs?event=push&branch=main&head_sha=$expected&per_page=1" ]
printf '%s\n' "$response" | jq -r "$4"
EOF
chmod +x "$scratch/gh"
export PATH="$scratch:$PATH" GITHUB_REPOSITORY=example/app
expected=$(git rev-parse HEAD)
export expected response
response='{"workflow_runs":[]}'
reject sh scripts/release-tag.sh v1.0.0
for result in failure cancelled; do
  response=$(printf '{"workflow_runs":[{"head_sha":"%s","status":"completed","conclusion":"%s"}]}' "$expected" "$result")
  reject sh scripts/release-tag.sh v1.0.0
done
response=$(printf '{"workflow_runs":[{"head_sha":"%s","status":"completed","conclusion":"success"}]}' "$clean")
reject sh scripts/release-tag.sh v1.0.0
test -z "$(git tag -l)"
response=$(printf '{"workflow_runs":[{"head_sha":"%s","status":"completed","conclusion":"success"}]}' "$expected")
sh scripts/release-tag.sh v1.0.0
test "$(git rev-parse 'v1.0.0^{commit}')" = "$expected"
test "$(git tag -l --format='%(contents)' v1.0.0)" = "Release v1.0.0"
success=$response
response=$(printf '{"workflow_runs":[{"head_sha":"%s","status":"queued","conclusion":null}]}' "$expected")
reject git push -q origin refs/tags/v1.0.0
grep -q 'Release blocked' "$scratch/output"
response=$success
git push -q origin refs/tags/v1.0.0

# Verify hub/ sync checks, catalog.json preservation, push reminder, and release gate.
cp "$root/scripts/sync-hub.sh" scripts/
mkdir -p hub/scripts hub/.github/ISSUE_TEMPLATE hub/.github/workflows
for rel in \
  .gitignore \
  README.md \
  package.json \
  package-lock.json \
  scripts/validate-catalog.mjs \
  scripts/validate-catalog.test.mjs \
  .github/PULL_REQUEST_TEMPLATE.md \
  .github/ISSUE_TEMPLATE/submit-pocket.yml \
  .github/workflows/validate-catalog.yml \
  .github/workflows/submission-ack.yml
do
  cp "$root/hub/$rel" "hub/$rel"
done
git add scripts/sync-hub.sh hub
git commit -qm 'add canonical hub files'
git push -q origin main > "$scratch/hub-push" 2>&1
grep -q 'modifies canonical hub/ files' "$scratch/hub-push"

git init -q --bare "$scratch/hub-remote"
git init -q -b main "$scratch/pockets-hub"
git -C "$scratch/pockets-hub" config user.name Test
git -C "$scratch/pockets-hub" config user.email test@example.org
git -C "$scratch/pockets-hub" config commit.gpgsign false
git -C "$scratch/pockets-hub" remote add origin "$scratch/hub-remote"
printf '{"version":1,"pockets":[{"repo":"example/live-entry"}]}\n' > "$scratch/pockets-hub/catalog.json"
printf 'node_modules\n' > "$scratch/pockets-hub/.gitignore"
ln -s "$root/node_modules" "$scratch/pockets-hub/node_modules"
git -C "$scratch/pockets-hub" add catalog.json .gitignore
git -C "$scratch/pockets-hub" commit -qm 'initial live catalog'
git -C "$scratch/pockets-hub" push -q origin main

export POCKETS_HUB_DIR="$scratch/pockets-hub"
expected=$(git rev-parse HEAD)
response=$(printf '{"workflow_runs":[{"head_sha":"%s","status":"completed","conclusion":"success"}]}' "$expected")

# Out-of-sync pockets-hub blocks --check and release tagging.
reject sh scripts/sync-hub.sh --check --dir "$scratch/pockets-hub"
grep -q 'out of sync' "$scratch/output"
reject sh scripts/release-tag.sh v1.0.1
grep -q 'out of sync' "$scratch/output"

# Syncing copies canonical files, runs validator tests, preserves live catalog.json, and pushes cleanly.
sh scripts/sync-hub.sh --dir "$scratch/pockets-hub" --push
grep -q '"repo":"example/live-entry"' "$scratch/pockets-hub/catalog.json"
sh scripts/sync-hub.sh --check --dir "$scratch/pockets-hub"
export POCKETS_RELEASE_NOTES_FILE="$scratch/notes for users.md"
reject sh scripts/release-tag.sh v1.0.1
echo 'Draft' > "$POCKETS_RELEASE_NOTES_FILE"
reject sh scripts/release-tag.sh v1.0.1
test -z "$(git tag -l v1.0.1)"
printf '%s\n' '- Queue multiple updates.' '- Choose a branch in Updates.' > "$POCKETS_RELEASE_NOTES_FILE"
sh scripts/release-tag.sh v1.0.1
test "$(git tag -l --format='%(contents)' v1.0.1)" = "$(printf 'Release v1.0.1\n\n'; cat "$POCKETS_RELEASE_NOTES_FILE")"
git push -q origin refs/tags/v1.0.1
