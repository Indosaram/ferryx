#!/usr/bin/env bash
# Refreshes the standby's root-only (0700) staged canonical TLS cache on a schedule, so renewed
# ACME certificates are available at promotion time without exposing private keys to the standby
# relay process. The new copy is complete before it is renamed into place: tar accepts a stream cut
# between two files, so the receiver compares a digest of every file name and content first.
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
if [[ -z "$(find "$TLS_DIR" -type f -print -quit)" ]]; then
  echo "ferryx-tls-stage-sync: $TLS_DIR is empty; keeping the staged cache" >&2
  exit 1
fi

# Runs on the standby inside single quotes, so it must not contain any.
remote_script='
set -euo pipefail
staged="$1"; digest="$2"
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
if [ "$(cd "$tmp" && find . -type f -exec sha256sum {} + | LC_ALL=C sort | sha256sum)" != "$digest" ]; then
  echo "ferryx-tls-stage-sync: incomplete copy; keeping the staged cache" >&2
  exit 1
fi
chown -R root:root "$tmp"
find "$tmp" -type d -exec chmod 0700 {} +
find "$tmp" -type f -exec chmod 0600 {} +
if [ -e "$staged" ]; then
  mv "$staged" "$prev"
fi
mv "$tmp" "$staged"
'

digest="$(cd "$TLS_DIR" && find . -type f -exec sha256sum {} + | LC_ALL=C sort | sha256sum)"
tar -C "$TLS_DIR" -cf - . | ssh "$STANDBY_SSH" "sudo bash -c '$remote_script' -- '$STAGED_DIR' '$digest'"
echo "ferryx-tls-stage-sync: staged $STANDBY_SSH:$STAGED_DIR (0700)"
