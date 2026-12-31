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

case "$platform" in
  android)
    bash modules/ferryx-core/scripts/build-core.sh android
    bun --bun expo prebuild --platform android --clean --no-install
    (cd android && ./gradlew --no-daemon :app:assembleRelease "$@")
    app=android/app/build/outputs/apk/release/app-release.apk
    unzip -p "$app" assets/index.android.bundle | require_hermes "$app"
    ;;
  ios-simulator)
    bash modules/ferryx-core/scripts/build-core.sh ios
    bun --bun expo prebuild --platform ios --clean --no-install
    (cd ios && pod install)
    workspace=$(echo ios/*.xcworkspace)
    scheme=$(basename "$workspace" .xcworkspace)
    xcodebuild -workspace "$workspace" -scheme "$scheme" -configuration Release -sdk iphonesimulator \
      -destination 'generic/platform=iOS Simulator' -derivedDataPath ios/build ARCHS=arm64 "$@" build
    app="ios/build/Build/Products/Release-iphonesimulator/$scheme.app"
    require_hermes "$app" <"$app/main.jsbundle"
    ;;
  *) echo "build-release: unknown platform $platform" >&2; exit 2 ;;
esac
