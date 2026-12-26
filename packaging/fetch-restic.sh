#!/usr/bin/env sh
# Downloads the official restic program that Pockets uses for encrypted backups
# and checks it against the checksum pinned here.
# Usage: sh packaging/fetch-restic.sh <rust target> <output file>
#
# When changing VERSION, copy the checksums from the SHA256SUMS file of that
# restic release.
set -eu

VERSION="0.20.0"
case "$1" in
  aarch64-apple-darwin)
    PLATFORM="darwin_arm64"
    EXPECTED="0962c515acd9fb6937a658e9d8505200f72a6a0c6a2d334c0290b8002377dfb7"
    ;;
  x86_64-apple-darwin)
    PLATFORM="darwin_amd64"
    EXPECTED="21f0070ef2bc6f3da2e33c070628e3e026e5237ba5fcddb1f9e0e8cabdd809d5"
    ;;
  aarch64-unknown-linux-gnu)
    PLATFORM="linux_arm64"
    EXPECTED="1188daded239bccb5952a01d2ad33e77a0d3dc34f9d9fc1e7fdda618d44938ef"
    ;;
  x86_64-unknown-linux-gnu)
    PLATFORM="linux_amd64"
    EXPECTED="0ccd9fa7885074a24603b051e01bf9bd8b5e45d6a1791e9d9887e9e9372107f7"
    ;;
  *) echo "No restic build is pinned for $1" >&2; exit 1 ;;
esac
OUTPUT="$2"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT
curl -fsSL --retry 3 \
  "https://github.com/restic/restic/releases/download/v${VERSION}/restic_${VERSION}_${PLATFORM}.bz2" \
  -o "$TMP_DIR/restic.bz2"
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "$TMP_DIR/restic.bz2" | awk '{print $1}')"
else
  ACTUAL="$(shasum -a 256 "$TMP_DIR/restic.bz2" | awk '{print $1}')"
fi
if [ "$ACTUAL" != "$EXPECTED" ]; then
  echo "Checksum mismatch for restic $VERSION ($PLATFORM)" >&2
  exit 1
fi
bunzip2 "$TMP_DIR/restic.bz2"
install -m 0755 "$TMP_DIR/restic" "$OUTPUT"
