#!/bin/sh
# Fake Podman. All state lives in the temporary directory next to this script.
set -eu
cd "$(dirname "$0")"
echo "$*" >> events
case "$1 $2" in
 "ps "*) echo '[]';;
 "network ls"|"secret ls"|"images "*) exit 0;;
 "volume ls")
    if test -f offline; then exit 1; fi
    printf '['
    comma=""
    for v in pockets-project-*; do
      test -f "$v" || continue
      printf '%s{"Name":"%s"}' "$comma" "$v"
      comma=","
    done
    echo ']';;
 "volume inspect") printf '[{"Name":"%s","Labels":{"dev.pockets.managed":"project-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}]\n' "$3";;
 "volume export") cat "$3";;
 "volume create") for key in "$@"; do :; done; touch "$key";;
 "volume rm") mv "$3" "removed-$3";;
 "volume import")
    cat > "$3"
    if test -f fail-import && test "$3" = "$(cat fail-import)"; then
        echo 'simulated failure' >&2
        exit 1
    fi;;
 *) echo "Unexpected command: $*" >&2; exit 2;;
esac
