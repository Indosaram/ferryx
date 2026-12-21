#!/bin/bash
# Builds FerryxMic.driver (arm64 only) and the ferryxmic-loopback test tool.
# FERRYXMIC_BUILD_DIR overrides the build directory (default: <this dir>/build).
# FERRYXMIC_CODESIGN_ID signs the bundle with that identity; default is ad-hoc ("-").
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
build=${FERRYXMIC_BUILD_DIR:-$here/build}
aspl=$here/../third_party/libASPL

if [ ! -f "$aspl/CMakeLists.txt" ]; then
  git -C "$here" submodule update --init "$aspl"
fi
command -v cmake >/dev/null 2>&1 || { echo "build.sh: cmake not found" >&2; exit 2; }

cmake -S "$here" -B "$build" -DCMAKE_BUILD_TYPE=Release
cmake --build "$build" --parallel

bundle=$build/FerryxMic.driver
binary=$bundle/Contents/MacOS/FerryxMic
codesign --force --sign "${FERRYXMIC_CODESIGN_ID:--}" "$bundle"
codesign --verify --strict "$bundle"

for f in "$binary" "$build/ferryxmic-loopback"; do
  archs=$(lipo -archs "$f")
  echo "lipo -archs $(basename "$f"): $archs"
  [ "$archs" = arm64 ] || { echo "build.sh: $f is not arm64-only" >&2; exit 1; }
done
echo "built $bundle"
