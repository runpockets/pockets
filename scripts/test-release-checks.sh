#!/bin/sh
set -eu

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
success=$response
response=$(printf '{"workflow_runs":[{"head_sha":"%s","status":"queued","conclusion":null}]}' "$expected")
reject git push -q origin refs/tags/v1.0.0
grep -q 'Release blocked' "$scratch/output"
response=$success
git push -q origin refs/tags/v1.0.0
