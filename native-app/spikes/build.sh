#!/usr/bin/env bash
# Builds the spikes as their own app (com.ferryx.mobile.next.term) with scripts/build-release.sh:
#   spikes/build.sh android|ios-simulator [arguments...]
# The entry point and app id are swapped for the length of the build only.
set -euo pipefail
cd "$(dirname "$0")/.."
saved=$(mktemp -d)
cp index.ts app.config.ts "$saved/"
trap 'cp "$saved/index.ts" "$saved/app.config.ts" .; rm -rf "$saved"' EXIT
printf 'import "./spikes";\n' >index.ts
sed 's/"com\.ferryx\.mobile\.next", name: "Ferryx Next"/"com.ferryx.mobile.next.term", name: "Ferryx Term"/' "$saved/app.config.ts" >app.config.ts
grep -q 'com.ferryx.mobile.next.term' app.config.ts || { echo "spikes/build: the development app id was not found" >&2; exit 1; }
bash scripts/build-release.sh "$@"
