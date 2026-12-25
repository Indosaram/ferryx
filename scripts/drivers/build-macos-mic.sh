#!/bin/bash
# Signs, notarizes and staples FerryxMic.driver and stores it as the signed macOS package that
# scripts/drivers/stage-mic-drivers.mjs bundles into Ferryx.app (Contents/Resources/drivers/macos).
#
# Runs on the release Mac that holds the Developer ID identity and the notarytool keychain profile
# (docs/releases/LOCAL_RELEASE_RUNBOOK.md, "Virtual microphone drivers"); never on CI.
#
# Usage:
#   scripts/drivers/build-macos-mic.sh --identity "Developer ID Application: ..." \
#     --notary-profile FerryxNotary [--bundle <prebuilt FerryxMic.driver>] [--out <dir>]
#   scripts/drivers/build-macos-mic.sh --build-only <dir>
# Without --bundle the driver is built here with drivers/macos/FerryxMic/build.sh (cmake, Xcode).
# --build-only only builds, on any Mac (the Darwin build host): it needs no identity and leaves
# FerryxMic.driver and FerryxMic.driver.source-tree.txt, the git tree it was built from, in <dir>.
# --bundle takes that bundle, copied back unchanged with the record beside it, and re-signs it here;
# a bundle without the record, or built from another tree than HEAD's drivers/macos, is refused.
# Defaults: FERRYX_MAC_SIGNING_IDENTITY, FERRYX_NOTARY_PROFILE, out = src-tauri/resources/drivers/macos/signed.
# The output directory is replaced only after every step succeeded.
set -euo pipefail

die() { echo "build-macos-mic: $*" >&2; exit 1; }

repo=$(cd "$(dirname "$0")/../.." && pwd)
identity=${FERRYX_MAC_SIGNING_IDENTITY:-}
profile=${FERRYX_NOTARY_PROFILE:-}
bundle_in=""
build_only=""
out=$repo/src-tauri/resources/drivers/macos/signed

while [ $# -gt 0 ]; do
  case "$1" in
    --identity) [ $# -ge 2 ] || die "--identity needs a value"; identity=$2; shift 2 ;;
    --notary-profile) [ $# -ge 2 ] || die "--notary-profile needs a value"; profile=$2; shift 2 ;;
    --bundle) [ $# -ge 2 ] || die "--bundle needs a value"; bundle_in=${2%/}; shift 2 ;;
    --build-only) [ $# -ge 2 ] || die "--build-only needs a value"; build_only=${2%/}; shift 2 ;;
    --out) [ $# -ge 2 ] || die "--out needs a value"; out=${2%/}; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done

# The git tree of drivers/macos at HEAD; fails when the checkout has uncommitted changes to it.
# Untracked files count, also inside the libASPL submodule: CMake compiles every libASPL/src/*.cpp.
committed_source_tree() {
  local dirty
  dirty=$(git -C "$repo" status --porcelain --untracked-files=normal -- drivers/macos) || die "git status failed in $repo"
  [ -z "$dirty" ] || die "drivers/macos has uncommitted changes; commit them so the signed package pairs with its source:
$dirty"
  git -C "$repo" rev-parse HEAD:drivers/macos
}

# Builds the driver in $1 and refuses the result when the source changed meanwhile.
build_driver() {
  FERRYXMIC_BUILD_DIR=$1 bash "$repo/drivers/macos/FerryxMic/build.sh"
  local after
  after=$(committed_source_tree)
  [ "$after" = "$source_tree" ] || die "drivers/macos changed during the build; build again"
}

source_tree=$(committed_source_tree)
if [ -n "$build_only" ]; then
  mkdir -p "$build_only"
  build_only=$(cd "$build_only" && pwd)
  rm -f "$build_only/FerryxMic.driver.source-tree.txt"
  build_driver "$build_only"
  echo "$source_tree" >"$build_only/FerryxMic.driver.source-tree.txt"
  echo "FERRYXMIC_BUILD_OK $build_only/FerryxMic.driver"
  exit 0
fi

if [ "${GITHUB_ACTIONS:-}" = true ] || [ -n "${CI:-}" ]; then
  die "refusing to sign or notarize on CI: release signing runs only on the release Mac (LOCAL_RELEASE_RUNBOOK.md)"
fi
if [ -n "$bundle_in" ]; then
  record=$bundle_in.source-tree.txt
  [ -f "$record" ] || die "no record of the driver source of $bundle_in: $record is missing (build the bundle with --build-only)"
  built_from=$(<"$record")
  [ "$built_from" = "$source_tree" ] \
    || die "$bundle_in was built from drivers/macos tree $built_from, but HEAD has $source_tree: build the current driver"
fi
[ "$(uname -s)" = Darwin ] || die "needs macOS (codesign, notarytool, stapler)"
[ -n "$identity" ] || die "no signing identity: pass --identity or set FERRYX_MAC_SIGNING_IDENTITY"
case "$identity" in
  "Developer ID Application: "*) ;;
  *) die "identity '$identity' is not a Developer ID Application identity" ;;
esac
[ -n "$profile" ] || die "no notarytool keychain profile: pass --notary-profile or set FERRYX_NOTARY_PROFILE"
for tool in codesign ditto lipo plutil spctl xcrun shasum git bun; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool not found"
done
# What a later checkout must still have for the signed driver to stay valid.
build_inputs=$(bun "$repo/scripts/drivers/stage-mic-drivers.mjs" --macos-build-inputs "$source_tree")
identities=$(security find-identity -v -p codesigning)
grep -Fq "\"$identity\"" <<<"$identities" \
  || die "identity '$identity' is not in the keychain (or its private key is missing)"

work=$(mktemp -d "${TMPDIR:-/tmp}/ferryxmic-sign.XXXXXX")
trap 'rm -rf "$work"' EXIT

if [ -z "$bundle_in" ]; then
  build_driver "$work/build"
  bundle_in=$work/build/FerryxMic.driver
fi
[ "$(basename "$bundle_in")" = FerryxMic.driver ] || die "expected a bundle named FerryxMic.driver, got $bundle_in"
[ -f "$bundle_in/Contents/Info.plist" ] && [ -f "$bundle_in/Contents/MacOS/FerryxMic" ] \
  || die "$bundle_in is not a FerryxMic driver bundle (missing Contents/Info.plist or Contents/MacOS/FerryxMic)"

bundle=$work/stage/FerryxMic.driver
mkdir -p "$work/stage"
ditto "$bundle_in" "$bundle"
archs=$(lipo -archs "$bundle/Contents/MacOS/FerryxMic")
[ "$archs" = arm64 ] || die "FerryxMic must be arm64 only (lipo -archs: $archs)"

codesign --force --options runtime --timestamp --sign "$identity" "$bundle"
codesign --verify --strict --deep --verbose=2 "$bundle"
details=$(codesign -dv --verbose=4 "$bundle" 2>&1)
grep -q "^Authority=Developer ID Application: " <<<"$details" || die "signature has no Developer ID authority"
grep -Eq '^CodeDirectory .*flags=0x[0-9a-f]+\([^)]*runtime' <<<"$details" || die "signature lacks the hardened runtime"

ditto -c -k --keepParent "$bundle" "$work/FerryxMic.zip"
submit=$(xcrun notarytool submit "$work/FerryxMic.zip" --keychain-profile "$profile" --wait --output-format plist)
status=$(plutil -extract status raw -o - - <<<"$submit")
submission=$(plutil -extract id raw -o - - <<<"$submit")
if [ "$status" != Accepted ]; then
  xcrun notarytool log "$submission" --keychain-profile "$profile" >&2
  die "notarization $submission ended with status '$status'"
fi
xcrun stapler staple "$bundle"
xcrun stapler validate "$bundle"
assessment=$(spctl -a -vv -t install "$bundle" 2>&1)
echo "$assessment"
grep -q "source=Notarized Developer ID" <<<"$assessment" || die "Gatekeeper does not accept $bundle as Notarized Developer ID"

# The manifest the staging gate checks: every file of the signed bundle with its sha256.
files_json=""
while IFS= read -r rel; do
  sum=$(shasum -a 256 "$work/stage/$rel" | cut -d' ' -f1)
  files_json+="${files_json:+,}
    \"$rel\": \"$sum\""
done < <(cd "$work/stage" && find FerryxMic.driver -type f | LC_ALL=C sort)
version=$(plutil -extract CFBundleVersion raw -o - "$bundle/Contents/Info.plist")
cat >"$work/stage/ferryxmic-signed.json" <<EOF
{
  "schema": 1,
  "platform": "macos",
  "signing": "developer-id-notarized",
  "driverVersion": "$version",
  "sourceTree": "$source_tree",
  "buildInputs": "$build_inputs",
  "notarySubmission": "$submission",
  "signedAt": "$(date -u +%Y-%m-%dT%H:%M:%SZ)",
  "files": {$files_json
  }
}
EOF

rm -rf "$out.new"
mkdir -p "$(dirname "$out")"
ditto "$work/stage" "$out.new"
rm -rf "$out"
mv "$out.new" "$out"
echo "FERRYXMIC_SIGNED_OK $out"
