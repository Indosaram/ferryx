#!/usr/bin/env bash
# Builds the release app as the device checks, in a checkout that is thrown away afterwards: it
# replaces index.ts and widens metro.config.js in place.
#
#   [FERRYX_QA_HOST=<test peer address>] qa/build.sh <android|ios|ios-simulator> <peer public key>
#
# A real iPhone has no loopback to the peer: set FERRYX_QA_HOST to the LAN address the peer listens on,
# then sign and install the archive with scripts/sign/device.mjs.
set -euo pipefail
platform=${1:?usage: build.sh <android|ios-simulator> <peer key>}
key=${2:?the public key that \`test-peer keygen\` printed}
cd "$(dirname "$0")/../../.."
# It rewrites tracked files, so only a throwaway checkout will do: detached and unchanged.
if git symbolic-ref -q HEAD >/dev/null || [ -n "$(git status --porcelain --untracked-files=no)" ]; then
  echo "qa/build.sh: run this in a detached, clean worktree made for it (git worktree add --detach)" >&2
  exit 1
fi
wrong=$(head -c 32 /dev/urandom | base64)
printf '{ "host": "%s", "peerKey": "%s", "wrongKey": "%s", "directPort": 18970, "impostorPort": 18971 }\n' "${FERRYX_QA_HOST:-127.0.0.1}" "$key" "$wrong" \
  >modules/ferryx-core/qa/config.json
# The app is only the checks.
printf '%s\n' 'import { registerRootComponent } from "expo";' \
  'import { Checks } from "./modules/ferryx-core/qa/checks";' 'registerRootComponent(Checks);' >index.ts
printf '%s\n' 'module.exports.watchFolders.push(path.join(__dirname, "../packages/remote-core/src"));' >>metro.config.js
export FERRYX_APP_VARIANT=core
bash scripts/build-release.sh "$platform"
# A phone installs only signed apps; any key does for the checks, which are removed after a run.
if [ "$platform" = android ]; then
  bun scripts/release/sign-android.mjs --key local --out dist/release/android/ferryx-checks.apk dist/release/android/ferryx-unsigned.apk
fi
