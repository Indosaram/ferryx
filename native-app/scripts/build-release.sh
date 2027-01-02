#!/usr/bin/env bash
# Builds the unsigned release app from a clean prebuild, with its JavaScript embedded as Hermes
# bytecode, on Bun alone. Nothing here holds or needs a signing key.
#
#   scripts/build-release.sh <android | ios | ios-simulator>
#
# Output, under dist/release/<platform>/: the artifacts, symbols/ for this build and build.json.
# The build fails when two clean prebuilds differ, on a secret in an artifact and on an artifact
# over its size budget (scripts/release/). Environment:
#   FERRYX_APP_VARIANT        development (default) or release, see app.config.ts
#   FERRYX_APP_ID_SUFFIX      appended to the development app id
#   FERRYX_BUILD_NUMBER       refused unless above every published build
#   FERRYX_CRASH_QA=1         adds the crash and hang triggers; never publish such a build
#   FERRYX_PUSH_QA=1          lets adb hand the app a push (modules/ferryx-push/qa); never publish it
# Android needs JAVA_HOME and ANDROID_HOME, which scripts/provision-linux-build-host.sh installs;
# iOS needs Xcode and CocoaPods. Both need cargo for modules/ferryx-core, and Android needs cargo-ndk.
set -euo pipefail
cd "$(dirname "$0")/.."
platform=${1:?usage: build-release.sh <android|ios|ios-simulator>}
case "$platform" in
  android) native=android ;;
  ios | ios-simulator) native=ios ;;
  *) echo "build-release: unknown platform $platform" >&2; exit 2 ;;
esac
if [ "${FERRYX_CRASH_QA:-}${FERRYX_PUSH_QA:-}" != "" ] && [ "${FERRYX_APP_VARIANT:-}" = release ]; then
  echo "build-release: crash and push QA are not for the release variant" >&2
  exit 2
fi

# React Native and Expo start "node" by that name from Gradle, CocoaPods and Xcode phases. Give them
# Bun under that name, at a fixed path because Xcode and Gradle record it. A script and not a link to
# bun, which is what `bun --bun` makes: Bun started as "node" drops the first argument after --eval
# (seen in 1.4.5 and 1.5.0), and autolinking passes its arguments that way.
shim="$PWD/.bun-node"
mkdir -p "$shim"
printf '#!/bin/sh\nexec "%s" "$@"\n' "$(command -v bun)" >"$shim/node"
chmod +x "$shim/node"
export PATH="$shim:$PATH" NODE_BINARY="$shim/node" CI=1 EXPO_NO_TELEMETRY=1 NODE_ENV=production LANG=en_US.UTF-8
# A non-login shell on a Mac lacks Homebrew's bin, which also holds a real node: link pod alone.
if [ "$native" = ios ] && ! command -v pod >/dev/null; then ln -sf /opt/homebrew/bin/pod "$shim/pod"; fi
[ "$(node -p 'Boolean(process.versions.bun)')" = true ] || { echo "build-release: node is not Bun" >&2; exit 1; }
echo "build-release: node is Bun $(bun --version)"

# The first bytes of Hermes bytecode; a plain JavaScript bundle would still run, only slower to start.
require_hermes() {
  local magic
  magic=$(head -c 4 | od -An -tx1 | tr -d ' \n')
  cat >/dev/null # the rest, so that the writer does not fail on a closed pipe
  [ "$magic" = c61fbc03 ] || { echo "build-release: the bundle in $1 is not Hermes bytecode" >&2; exit 1; }
  echo "build-release: Hermes bundle embedded in $1"
}

# react-native-webrtc is pinned to these artifacts (patches/); a changed one stops the build.
require_sha256() {
  [ -f "$2" ] && echo "$1  $2" | shasum -a 256 -c - >/dev/null || { echo "build-release: $2 is not the pinned WebRTC" >&2; exit 1; }
}

# An unpatched install builds and then loses data channels under load, so it does not build.
bun modules/ferryx-core/buildChecks.js patch

number=$(bun scripts/release/version-code.mjs "${FERRYX_BUILD_NUMBER:-}")
export FERRYX_ANDROID_VERSION_CODE="$number" FERRYX_IOS_BUILD_NUMBER="$number"
echo "build-release: build number $number, ${FERRYX_APP_VARIANT:-development} variant"

out="$PWD/dist/release/$platform"
symbols="$out/symbols"
rm -rf "$out"
mkdir -p "$symbols"

bash modules/ferryx-core/scripts/build-core.sh "$native"

# Two clean prebuilds; the second one is what gets built.
bun scripts/release/config-check.mjs "$native"

require_file() {
  [ -s "$1" ] || { echo "build-release: missing $1" >&2; exit 1; }
}
# keep <built artifact> <name> [budget]
keep() {
  cp -R "$1" "$out/$2"
  bun scripts/release/inspect.mjs "$out/$2" ${3:+--budget "$3"}
}

case "$platform" in
  android)
    gradle_arguments=(--no-daemon --init-script "$PWD/scripts/release/unsigned.gradle"
      -Pandroid.enableMinifyInReleaseBuilds=true -Pandroid.enableShrinkResourcesInReleaseBuilds=true)
    bun scripts/release/shrink-images.mjs android/app/src/main/res
    [ "${FERRYX_CRASH_QA:-}" != 1 ] || gradle_arguments+=(-PferryxCrashQa=true)
    [ "${FERRYX_PUSH_QA:-}" != 1 ] || gradle_arguments+=(-PferryxPushQa=true)
    (cd android && ./gradlew "${gradle_arguments[@]}" :app:assembleRelease :app:bundleRelease)
    build=android/app/build
    apk="$build/outputs/apk/release/app-release-unsigned.apk"
    aab="$build/outputs/bundle/release/app-release.aab"
    map="$build/generated/sourcemaps/react/release/index.android.bundle.map"
    mapping="$build/outputs/mapping/release/mapping.txt"
    for file in "$apk" "$aab" "$map" "$mapping"; do require_file "$file"; done
    # Gradle takes its home from the account, which need not be $HOME.
    require_sha256 b686b7674fd7285ddda369e155ca9663b9787f2b2f470b76691980782e13cd26 \
      "$(find "${GRADLE_USER_HOME:-$(eval echo "~$(id -un)")/.gradle}/caches/modules-2" -name webrtc-155.0.1.aar | head -1)"
    aapt2=$(ls "${ANDROID_HOME:?}"/build-tools/*/aapt2 | sort -V | tail -1)
    "$aapt2" dump permissions "$apk" | bun modules/ferryx-core/buildChecks.js permissions
    bun modules/ferryx-core/buildChecks.js aab "$aab"
    bun modules/ferryx-core/buildChecks.js registrars "$mapping"
    bun scripts/release/network-check.mjs android "$apk" "$aapt2"
    for app in "$apk" "$aab"; do bun modules/ferryx-core/jniChecks.js "$app"; done
    unzip -p "$apk" assets/index.android.bundle | require_hermes "$apk"
    unzip -p "$aab" base/assets/index.android.bundle | require_hermes "$aab"
    cp "$map" "$mapping" "$symbols/"
    # Unstripped, as the linker left them; the packaged copies are stripped.
    libraries=$(echo "$build"/intermediates/merged_native_libs/release/*/out/lib)
    [ -d "$libraries" ] || { echo "build-release: no native libraries under $build" >&2; exit 1; }
    tar -czf "$symbols/native-libraries.tar.gz" -C "$libraries" .
    keep "$apk" ferryx-unsigned.apk
    keep "$aab" ferryx-unsigned.aab android-aab
    ;;
  ios | ios-simulator)
    (cd ios && pod install)
    require_sha256 86a725e5646fd9e99e9593d88a74a5df6fc5e79a0734b02ba288674219a18ec7 \
      ios/Pods/JitsiWebRTC/WebRTC.xcframework/ios-arm64_x86_64-simulator/WebRTC.framework/WebRTC
    require_sha256 4b14b804c86ad5ca8d0ff6e70574ee445d795a35c3f15c5cdf6470a409dd429a \
      ios/Pods/JitsiWebRTC/WebRTC.xcframework/ios-arm64/WebRTC.framework/WebRTC
    workspace=$(echo ios/*.xcworkspace)
    scheme=$(basename "$workspace" .xcworkspace)
    export SOURCEMAP_FILE="$symbols/main.jsbundle.map"
    xcode_arguments=(-workspace "$workspace" -scheme "$scheme" -configuration Release
      -derivedDataPath ios/build ARCHS=arm64 DEBUG_INFORMATION_FORMAT=dwarf-with-dsym)
    if [ "$platform" = ios ]; then
      archive="ios/build/$scheme.xcarchive"
      xcodebuild "${xcode_arguments[@]}" -sdk iphoneos -destination 'generic/platform=iOS' \
        -archivePath "$archive" CODE_SIGNING_ALLOWED=NO archive
      app="$archive/Products/Applications/$scheme.app"
      dsyms="$archive/dSYMs"
    else
      xcodebuild "${xcode_arguments[@]}" -sdk iphonesimulator -destination 'generic/platform=iOS Simulator' build
      dsyms=ios/build/Build/Products/Release-iphonesimulator
      app="$dsyms/$scheme.app"
    fi
    require_hermes "$app" <"$app/main.jsbundle"
    bun scripts/release/network-check.mjs ios "$app"
    require_file "$SOURCEMAP_FILE"
    require_file "$dsyms/$scheme.app.dSYM/Contents/Info.plist"
    (cd "$dsyms" && tar -czf "$symbols/dsym.tar.gz" ./*.dSYM)
    if [ "$platform" = ios ]; then
      # The budget is that of the app users download, not of the archive with its dSYMs.
      bun scripts/release/inspect.mjs "$app" --budget ios-app
      keep "$archive" ferryx-unsigned.xcarchive
    else
      keep "$app" ferryx-simulator.app ios-simulator-app
    fi
    ;;
esac

printf '{"platform":"%s","variant":"%s","buildNumber":%s,"commit":"%s","crashQa":%s}\n' \
  "$platform" "${FERRYX_APP_VARIANT:-development}" "$number" "$(git rev-parse HEAD)" \
  "$([ "${FERRYX_CRASH_QA:-}" = 1 ] && echo true || echo false)" >"$out/build.json"
echo "build-release: $out"
ls -l "$out" "$symbols"
