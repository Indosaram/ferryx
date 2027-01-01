#!/usr/bin/env bash
# Builds the release app with its JavaScript embedded as Hermes bytecode, on Bun alone.
#
#   scripts/build-release.sh android [gradle arguments...]
#   scripts/build-release.sh ios-simulator [xcodebuild arguments...]
#
# FERRYX_APP_VARIANT picks the app id (see app.config.ts). Android needs JAVA_HOME and ANDROID_HOME,
# which scripts/provision-linux-build-host.sh installs; iOS needs Xcode and CocoaPods. Both need cargo
# for modules/ferryx-core, and Android needs cargo-ndk.
set -euo pipefail
cd "$(dirname "$0")/.."
platform=${1:?usage: build-release.sh <android|ios-simulator> [arguments...]}
shift

# React Native and Expo start "node" by that name from Gradle, CocoaPods and Xcode phases. Give them
# Bun under that name, at a fixed path because Xcode and Gradle record it. A script and not a link to
# bun, which is what `bun --bun` makes: Bun started as "node" drops the first argument after --eval
# (seen in 1.4.5 and 1.5.0), and autolinking passes its arguments that way.
shim="$PWD/.bun-node"
mkdir -p "$shim"
printf '#!/bin/sh\nexec "%s" "$@"\n' "$(command -v bun)" >"$shim/node"
chmod +x "$shim/node"
export PATH="$shim:$PATH" NODE_BINARY="$shim/node" CI=1 EXPO_NO_TELEMETRY=1 NODE_ENV=production LANG=en_US.UTF-8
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

case "$platform" in
  android)
    bash modules/ferryx-core/scripts/build-core.sh android
    bun --bun expo prebuild --platform android --clean --no-install
    (cd android && ./gradlew --no-daemon :app:assembleRelease "$@")
    app=android/app/build/outputs/apk/release/app-release.apk
    # Gradle takes its home from the account, which need not be $HOME.
    require_sha256 b686b7674fd7285ddda369e155ca9663b9787f2b2f470b76691980782e13cd26 \
      "$(find "${GRADLE_USER_HOME:-$(eval echo "~$(id -un)")/.gradle}/caches/modules-2" -name webrtc-155.0.1.aar | head -1)"
    aapt2=$(ls "${ANDROID_HOME:?}"/build-tools/*/aapt2 | sort -V | tail -1)
    "$aapt2" dump permissions "$app" | bun modules/ferryx-core/buildChecks.js permissions
    unzip -p "$app" assets/index.android.bundle | require_hermes "$app"
    ;;
  ios-simulator)
    bash modules/ferryx-core/scripts/build-core.sh ios
    bun --bun expo prebuild --platform ios --clean --no-install
    (cd ios && pod install)
    require_sha256 86a725e5646fd9e99e9593d88a74a5df6fc5e79a0734b02ba288674219a18ec7 \
      ios/Pods/JitsiWebRTC/WebRTC.xcframework/ios-arm64_x86_64-simulator/WebRTC.framework/WebRTC
    require_sha256 4b14b804c86ad5ca8d0ff6e70574ee445d795a35c3f15c5cdf6470a409dd429a \
      ios/Pods/JitsiWebRTC/WebRTC.xcframework/ios-arm64/WebRTC.framework/WebRTC
    workspace=$(echo ios/*.xcworkspace)
    scheme=$(basename "$workspace" .xcworkspace)
    xcodebuild -workspace "$workspace" -scheme "$scheme" -configuration Release -sdk iphonesimulator \
      -destination 'generic/platform=iOS Simulator' -derivedDataPath ios/build ARCHS=arm64 "$@" build
    app="ios/build/Build/Products/Release-iphonesimulator/$scheme.app"
    require_hermes "$app" <"$app/main.jsbundle"
    ;;
  *) echo "build-release: unknown platform $platform" >&2; exit 2 ;;
esac
