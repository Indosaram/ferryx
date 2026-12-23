#!/usr/bin/env bash
# Refreshes the standby's root-only (0700) staged canonical TLS cache on a schedule, so renewed
# ACME certificates are available at promotion time without exposing private keys to the standby
# relay process. The new copy is complete before it is renamed into place.
#
# Usage: ferryx-tls-stage-sync.sh <tls-cache-dir> <account-data-dir> <standby-ssh> <staged-dir>
set -euo pipefail

if [[ $# -ne 4 ]]; then
  echo "usage: ferryx-tls-stage-sync.sh <tls-cache-dir> <account-data-dir> <standby-ssh> <staged-dir>" >&2
  exit 2
fi
TLS_DIR="$1"
ACCOUNT_DATA_DIR="$2"
STANDBY_SSH="$3"
STAGED_DIR="$4"

if [[ -f "$ACCOUNT_DATA_DIR/standby.readonly" ]]; then
  echo "ferryx-tls-stage-sync: standby.readonly present; skipping TLS staging" >&2
  exit 0
fi
if [[ -z "$(find "$TLS_DIR" -mindepth 1 -maxdepth 1 -print -quit)" ]]; then
  echo "ferryx-tls-stage-sync: $TLS_DIR is empty; keeping the staged cache" >&2
  exit 1
fi

# Runs on the standby inside single quotes, so it must not contain any.
remote_script='
set -euo pipefail
staged="$1"
tmp="$(mktemp -d "$staged.tmp.XXXXXXXX")"
prev="$tmp.prev"
cleanup() {
  if [ ! -e "$staged" ] && [ -e "$prev" ]; then
    mv "$prev" "$staged"
  fi
  rm -rf "$tmp" "$prev"
}
trap cleanup EXIT
tar -C "$tmp" -xf -
chown -R root:root "$tmp"
find "$tmp" -type d -exec chmod 0700 {} +
find "$tmp" -type f -exec chmod 0600 {} +
if [ -e "$staged" ]; then
  mv "$staged" "$prev"
fi
mv "$tmp" "$staged"
'

tar -C "$TLS_DIR" -cf - . | ssh "$STANDBY_SSH" "sudo bash -c '$remote_script' -- '$STAGED_DIR'"
echo "ferryx-tls-stage-sync: staged $STANDBY_SSH:$STAGED_DIR (0700)"
