#!/usr/bin/env bash
set -euo pipefail

root=/var/lib/rancher/k3s/storage/capitonic-archives
trap 'echo "Ingester archive check failed at $root (line $LINENO)" >&2' ERR
mountpoint -q /var/lib/rancher
test "$(realpath -m "$root")" = "$root"
test ! -L "$root"

case "${1:-check}" in
  provision)
    if [[ ! -d "$root" || $(stat -c '%u:%g:%a' "$root") != 0:10003:2775 ]]; then
      install -d -o 0 -g 10003 -m 2775 -- "$root"
    fi
    ;;
  check) ;;
  *) exit 64 ;;
esac

cd "$root"
test "$(stat -c '%u:%g:%a' .)" = 0:10003:2775
setpriv --reuid=10003 --regid=10003 --clear-groups sh -c 'test -w . && test -x .'
