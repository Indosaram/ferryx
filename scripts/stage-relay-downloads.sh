#!/bin/sh
# Stage an already assembled release. The destination is FERRYX_DOWNLOADS_DIR.
# Usage: sh scripts/stage-relay-downloads.sh /path/to/publish 2026.1112.3 /srv/ferryx/downloads
set -eu
[ "$#" -eq 3 ] || { echo "Usage: $0 PUBLISH_DIR VERSION DOWNLOADS_DIR" >&2; exit 2; }
source_dir="$1"
version="$2"
destination="$3"
case "$version" in
  ""|*[!0-9.]*|.*|*.|*..*) echo "Invalid numeric dotted version" >&2; exit 2 ;;
esac
# Require a fresh destination: operators switch FERRYX_DOWNLOADS_DIR only after this succeeds.
[ ! -e "$destination" ] || { echo "Destination already exists; use a new release directory" >&2; exit 1; }
mkdir -p "$destination"
trap 'rm -rf "$destination"' EXIT INT TERM
count=0
for name in ferryx-cli ferryx-cli-linux-amd64 ferryx-cli-linux-amd64.tar.gz ferryx-cli-linux-amd64-headless ferryx-cli-linux-arm64 ferryx-cli-darwin-arm64 ferryx-cli-darwin-arm64.tar.gz ferryx-cli-darwin-amd64 ferryx-cli-darwin-amd64.tar.gz ferryx-cli-darwin-universal ferryx-cli-windows-amd64.exe; do
  if [ -f "$source_dir/$name" ] && [ ! -L "$source_dir/$name" ]; then
    cp "$source_dir/$name" "$destination/$name"
    count=$((count + 1))
  fi
done
[ "$count" -gt 0 ] || { echo "No CLI artifacts in publish directory" >&2; exit 1; }
(
  cd "$destination"
  for file in ferryx-cli*; do
    if command -v sha256sum >/dev/null 2>&1; then
      sha256sum "$file"
    else
      shasum -a 256 "$file"
    fi
  done > SHA256SUMS
  printf '%s\n' "$version" > VERSION
)
trap - EXIT INT TERM
printf 'Staged %s artifacts in %s; set FERRYX_DOWNLOADS_DIR to this directory and restart the relay.\n' "$count" "$destination"
