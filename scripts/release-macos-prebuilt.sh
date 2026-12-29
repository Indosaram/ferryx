#!/usr/bin/env bash
# Darwin build-host half of a split macOS release (FERRYX_MACOS_PREBUILT in scripts/lib/release-platforms.mjs).
#
# Compiles a release plan's macOS outputs on a Darwin build host so the coordinator only signs,
# notarizes and packages them. It runs the same commands as the macbook stage of
# release-local build (version stamp, frozen UI install, LGPL FFmpeg, the app bundle,
# and the headless binaries), unsigned and without any
# signing secret. The executables keep their debug info: the coordinator archives the dSYMs from
# them and strips what ships.
#
# Usage: bash scripts/release-macos-prebuilt.sh <commit-sha> <tag> <source-date-epoch> <out-dir>
# Produces <out-dir>/{release/<bin>, release/ferryx-cli-x86_64, dsyms/<bin>.dSYM, bundle/macos/Ferryx.app,
# ffmpeg-payload/aarch64-apple-darwin, prebuilt-receipt.json}. Run from a clean checkout of <commit-sha> with the ghostty submodule.
set -euo pipefail

[[ $# == 4 ]] || { echo "Usage: $0 <commit-sha> <tag> <source-date-epoch> <out-dir>" >&2; exit 2; }
commit=$1
tag=$2
epoch=$3
out=$4
[[ $(uname -sm) == "Darwin arm64" ]] || { echo "release-macos-prebuilt: needs an arm64 Darwin host" >&2; exit 2; }
[[ $(git rev-parse HEAD) == "$commit" ]] || { echo "release-macos-prebuilt: checkout is not $commit" >&2; exit 2; }
[[ -z $(git status --porcelain --untracked-files=no) ]] || { echo "release-macos-prebuilt: checkout is dirty" >&2; exit 2; }
[[ -f src-tauri/vendor/ghostty/build.zig ]] || { echo "release-macos-prebuilt: ghostty submodule missing" >&2; exit 2; }
[[ ! -e $out ]] || { echo "release-macos-prebuilt: $out already exists" >&2; exit 2; }
: "${CARGO_TARGET_DIR:?set CARGO_TARGET_DIR to a private target directory}"
mkdir -p "$CARGO_TARGET_DIR" "$out/release" "$out/bundle/macos" "$out/ffmpeg-payload"

# One Ferryx build at a time on a host with scripts/lib/cargo-host-lock.pl installed. Taken before
# the target lock, in the same order as the script that runs this one.
if [[ -x $HOME/.local/bin/ferryx-build-lock ]]; then "$HOME/.local/bin/ferryx-build-lock" hold $$; fi

# One release at a time owns CARGO_TARGET_DIR, from the prune below to the last copy into $out.
# The release build script that runs this one holds the lock already (its pid is our parent's);
# run on its own, this script takes it, waiting up to an hour for another release.
source "$(dirname "${BASH_SOURCE[0]}")/lib/cargo-target-lock.sh"
run_tmp=""
trap 'ferryx_unlock_cargo_target; [[ -z $run_tmp ]] || rm -rf "$run_tmp"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
target_lock="${CARGO_TARGET_DIR%/}.lock"
if [[ $(cat "$target_lock/pid" 2>/dev/null || true) != "$PPID" ]]; then
  ferryx_lock_cargo_target "$target_lock" 3600
fi
run_tmp=$(mktemp -d "${TMPDIR:-/tmp}/ferryx-prebuilt.XXXXXX")

# Unsigned: the coordinator owns the Developer ID, notary profile and updater key.
unset APPLE_SIGNING_IDENTITY APPLE_API_KEY APPLE_API_KEY_PATH APPLE_API_ISSUER APPLE_ID APPLE_PASSWORD \
  TAURI_SIGNING_PRIVATE_KEY TAURI_SIGNING_PRIVATE_KEY_PATH TAURI_SIGNING_PRIVATE_KEY_PASSWORD
export SOURCE_DATE_EPOCH=$epoch CARGO_PROFILE_RELEASE_STRIP=none CARGO_PROFILE_RELEASE_DEBUG=1
# Size the job count from memory (one job per 3 GiB, at least 2, at most the core count): a
# fixed 2 left ~9,600 sccache misses compiling two at a time on a 12-core host, while one job
# per core would let thin-LTO links (16 CGUs) exceed an 18 GB host's memory. The 3 GiB per job
# is an estimate, not a measured peak RSS; set CARGO_BUILD_JOBS if a link runs out of memory.
if [[ -z ${CARGO_BUILD_JOBS:-} ]]; then
  mem_gib=$(( $(sysctl -n hw.memsize) / 1073741824 ))
  cores=$(sysctl -n hw.ncpu)
  jobs=$(( mem_gib / 3 ))
  (( jobs > cores )) && jobs=$cores
  (( jobs < 2 )) && jobs=2
  CARGO_BUILD_JOBS=$jobs
fi
export CARGO_BUILD_JOBS
echo "release-macos-prebuilt: CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS" >&2
# webrtc-audio-processing links whatever abseil pkg-config finds. Hide Homebrew's, whose dylibs no
# user's Mac has, so it builds its bundled static copy.
export PKG_CONFIG_LIBDIR=/usr/lib/pkgconfig
triple=aarch64-apple-darwin
rel="$CARGO_TARGET_DIR/$triple/release"

# Prune stale (>3d) build/deps artifacts in the shared cargo-target if free space is below 25 GiB,
# so long release compiles do not hit ENOSPC mid-codegen.
avail_kb=$(df -Pk "$CARGO_TARGET_DIR" | awk 'NR==2 {print $4}')
if [[ "${avail_kb:-0}" -lt 26214400 ]]; then
  find "$rel/build" -mindepth 2 -maxdepth 2 -type d -mtime +2 -exec rm -rf {} + 2>/dev/null || true
  find "$rel/deps" -mindepth 1 -maxdepth 1 -mtime +2 -exec rm -rf {} + 2>/dev/null || true
  find "$CARGO_TARGET_DIR/release/build" -mindepth 2 -maxdepth 2 -type d -mtime +2 -exec rm -rf {} + 2>/dev/null || true
fi

bun scripts/sync-version.mjs --tag "$tag"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' src-tauri/Cargo.toml | head -1)
bun install --cwd ui --frozen-lockfile
ffmpeg_cache="${FERRYX_FFMPEG_CACHE:-$HOME/ferryx-releases/ffmpeg-cache}"
overlay_json=$(bun -e '
import { prepareMacosFfmpeg } from "./scripts/lib/release-platforms.mjs";
const r = prepareMacosFfmpeg({ sourceDir: process.cwd(), cacheRoot: process.argv[1] });
console.log(JSON.stringify({ ffmpegDir: r.env.FFMPEG_DIR, overlay: r.overlay }));
' "$ffmpeg_cache")
export FFMPEG_DIR=$(bun -e 'console.log(JSON.parse(process.argv[1]).ffmpegDir)' "$overlay_json")
overlay=$(bun -e 'console.log(JSON.parse(process.argv[1]).overlay)' "$overlay_json")
# Without the updater key the bundler cannot sign the updater archive; the coordinator builds and
# signs that archive itself, so the bundler is told not to make one.
bundle_overlay="$run_tmp/bundle-overlay.json"
bun -e '
import { readFileSync, writeFileSync } from "node:fs";
const c = JSON.parse(readFileSync(process.argv[1], "utf8"));
c.bundle = { ...(c.bundle ?? {}), createUpdaterArtifacts: false };
writeFileSync(process.argv[2], JSON.stringify(c));
' "$overlay" "$bundle_overlay"

# Build the desktop app bundle first (single tauri build pass — unsigned prebuilt does not need a
# separate pre-codesign --no-bundle pass, and running it before ferryx-cli prevents tauri's
# `cargo build --bins` from overwriting the headless ferryx-cli binary).
# The bundle overlay empties beforeBuildCommand (FFMPEG_DIR already points at the staged payload),
# so the frontend that hook would have built is built here.
bun run --cwd ui build
export FERRYX_ENGINE_STAGED=1
bun scripts/browser-engine/stage-engine.mjs --target macos-aarch64
# The FerryxMic driver ships only from the verified, notarized package; without one the payload is
# emptied and the app carries no driver (scripts/drivers/stage-mic-drivers.mjs).
bun scripts/drivers/stage-mic-drivers.mjs --target "$triple"
# The bundle overlay empties beforeBuildCommand, so the bundled Bun + fap-drivers are fetched here.
bun scripts/fetch-fap.mjs --target "$triple" --prune
rm -rf "$rel/bundle/macos/Ferryx.app"
bun tauri build --target "$triple" --bundles app -c "$bundle_overlay"
cargo build --manifest-path src-tauri/Cargo.toml --release --no-default-features --features cli-full,remote-desktop --target "$triple" --bin ferryx-cli
# ferryx-cli for Intel Macs reached over SSH: the one x86_64 macOS artifact (AGENTS.md "macOS Is
# arm64 Only"). It keeps cli-full while leaving out remote-desktop, which would need an x86_64
# FFmpeg build that the same rule forbids.
cargo build --manifest-path src-tauri/Cargo.toml --release --no-default-features --features cli-full --target x86_64-apple-darwin --bin ferryx-cli
cargo build --manifest-path crates/ferryx-account/Cargo.toml --release --target "$triple" --bin ferryx-account
cargo build --manifest-path crates/ferryx-relay/Cargo.toml --release --target "$triple" --bin ferryx-relay
# crates/ferryx-rd resolves openssl-src to a different build-script hash than src-tauri, so keep
# its target directory separate from CARGO_TARGET_DIR (matching Windows and Linux).
rd_target_dir="$CARGO_TARGET_DIR/ferryx-rd"
rd_rel="$rd_target_dir/$triple/release"
cargo build --manifest-path crates/ferryx-rd/Cargo.toml --release -p ferryx-rd-app --features cli --target "$triple" --target-dir "$rd_target_dir" --bin ferryx-rd-client

# The dSYMs are extracted here: each executable's debug map names object files under this host's
# CARGO_TARGET_DIR, so dsymutil cannot rebuild them anywhere else.
mkdir -p "$out/dsyms"
for bin in ferryx ferryx-cli; do
  cp "$rel/$bin" "$out/release/$bin"
  dsymutil "$rel/$bin" -o "$out/dsyms/$bin.dSYM"
done
cp "$rd_rel/ferryx-rd-client" "$out/release/ferryx-rd-client"
dsymutil "$rd_rel/ferryx-rd-client" -o "$out/dsyms/ferryx-rd-client.dSYM"
cp "$CARGO_TARGET_DIR/x86_64-apple-darwin/release/ferryx-cli" "$out/release/ferryx-cli-x86_64"
dsymutil "$CARGO_TARGET_DIR/x86_64-apple-darwin/release/ferryx-cli" -o "$out/dsyms/ferryx-cli-x86_64.dSYM"
cp -R "$rel/bundle/macos/Ferryx.app" "$out/bundle/macos/Ferryx.app"
for bin in "$out"/release/* "$out/bundle/macos/Ferryx.app/Contents/MacOS/ferryx"; do
  if otool -L "$bin" | tail -n +2 | grep -vE '^[[:space:]]+(/System/|/usr/lib/|@rpath/|@executable_path/|@loader_path/)'; then
    echo "release-macos-prebuilt: $bin links libraries that only exist on this build host" >&2
    exit 1
  fi
done
grep -q "<string>$version</string>" "$out/bundle/macos/Ferryx.app/Contents/Info.plist"
cp -R "src-tauri/resources/ffmpeg/payload/$triple" "$out/ffmpeg-payload/$triple"
rm -f "$out/ffmpeg-payload/$triple/tauri.bundle.conf.json"
printf '{"commit":"%s","tag":"%s","appVersion":"%s","sourceDateEpoch":%s,"toolchains":{"rust":"%s","bun":"%s","zig":"%s","node":"%s"}}\n' \
  "$commit" "$tag" "$version" "$epoch" \
  "$(rustc --version | awk '{print $2}')" "$(bun --version)" "$(zig version)" "$(node --version 2>/dev/null | tr -d v || echo none)" \
  > "$out/prebuilt-receipt.json"
cat "$out/prebuilt-receipt.json"
